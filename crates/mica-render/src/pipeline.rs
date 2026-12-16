//! wgpu 30 pipeline: adapter/device setup, dynamic RGBA glyph atlas upload,
//! instanced cell pass. Pure GPU plumbing; instance building lives in frame.rs.

use bytemuck::cast_slice;

use mica_core::config::palette::Palette;

use crate::font::atlas::GlyphAtlas;
use crate::frame::CellInstance;

/// Adapter + device + queue, created once per process (shared across windows via [`SharedGpu`]).
#[derive(Clone)]
pub struct GpuContext {
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

/// Pick an adapter (preferring one that can present to `compatible_surface`)
/// and open a device. Async; drive with `pollster` at the call site.
pub async fn create_context(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> anyhow::Result<GpuContext> {
    // 适配器择优(2026-10-06 真机事故定案):request_adapter(LowPower)
    // 在装了远控虚拟显卡的机器上会随机选中虚拟适配器——表面兼容但呈现
    // 落空,整窗停留在未初始化显存(症状:窗口内容为每次不同的杂色、
    // 残影错位,与渲染逻辑无关;基线构建同样复现)。改为显式枚举:
    // 离散 > 集成 > 其余(VirtualGpu/Cpu 仅兜底),并日志留痕——下次
    // 选卡异常一眼可辨。
    let adapter = {
        let candidates: Vec<wgpu::Adapter> = instance
            .enumerate_adapters(wgpu::Backends::all())
            .await
            .into_iter()
            .filter(|a| compatible_surface.is_none_or(|s| a.is_surface_supported(s)))
            .collect();
        let rank = |a: &wgpu::Adapter| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            _ => 2,
        };
        let best = candidates
            .iter()
            .min_by_key(|a| (rank(a), a.get_info().name.clone()))
            .ok_or_else(|| anyhow::anyhow!("no surface-compatible adapter"))?;
        let info = best.get_info();
        eprintln!(
            "adapter: {} ({:?}, {} {}, backend {:?})",
            info.name, info.device_type, info.driver, info.driver_info, info.backend
        );
        best.clone()
    };
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-render"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        })
        .await?;
    Ok(GpuContext {
        adapter,
        device,
        queue,
    })
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Globals {
    viewport: [f32; 2],
    /// 图集纹理尺寸(纹素):UV 归一移到 shader,实例存纹素坐标——
    /// 页追加式高度增长不改变既有条目采样位置(2026-10-08)
    atlas_size: [f32; 2],
    /// #77 背景图 (alpha, w, h, pad):alpha=0 = 无图;
    /// 有图时标记的终端底混采样图(cover 平铺,alpha 即混合强度
    /// = background-opacity 的图向部分)
    bg: [f32; 4],
    /// Display RGB of the terminal background plus the pane content opacity.
    pane_tint: [f32; 4],
    /// xy = screen-space batch origin offset (px), zw = RGBA8 color atlas dimensions (texels).
    pane_offset_color_atlas: [f32; 4],
}

const INSTANCE_CAPACITY: usize = 4096;
/// 单帧动态 uniform 槽数:32 批足够覆盖 31 分屏 + strip,合并为单 RenderPass + 单次 submit。
const GLOBALS_SLOTS: usize = 32;
/// 单帧内联图像动态 uniform 槽数(#199 P1-5B)。
const IMAGE_UNIFORM_SLOTS: usize = 64;
/// 每窗 GPU 内联图像纹理缓存上限(64 MiB;LRU 淘汰最旧纹理)。
const MAX_GPU_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ImageUniforms {
    /// Destination rectangle in physical pixels: (x, y, w, h).
    rect: [f32; 4],
    /// (viewport_w, viewport_h, pane_opacity, 0.0).
    viewport_opacity: [f32; 4],
    /// Terminal clear RGB (0..1) for unfocused split fading.
    fade_rgb: [f32; 4],
}

struct PendingDraw {
    bind_group: wgpu::BindGroup,
    /// Keeps shared pool textures pinned until this draw batch is submitted.
    _shared_textures: Option<std::sync::Arc<SharedAtlasTextures>>,
    globals_offset: u32,
    instances: std::ops::Range<u32>,
    scissor: Option<(u32, u32, u32, u32)>,
}

struct PendingImageDraw {
    bind_group: wgpu::BindGroup,
    /// Keeps the cached GPU texture alive even if evicted before end_frame submits.
    _texture: wgpu::Texture,
    uniform_offset: u32,
    scissor: Option<(u32, u32, u32, u32)>,
}

enum FrameCmd {
    Cells(PendingDraw),
    Image(PendingImageDraw),
}

struct CachedGpuImage {
    revision: u64,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    bytes: usize,
    touched: u64,
}

/// Immutable pipeline + sampler + placeholder bundle shared across all windows
/// targeting the same `(Device, TextureFormat)`.
struct SharedPipeline {
    pipeline: wgpu::RenderPipeline,
    bgl: wgpu::BindGroupLayout,
    glyph_sampler: wgpu::Sampler,
    bg_sampler: wgpu::Sampler,
    _bg_placeholder: wgpu::Texture,
    bg_placeholder_view: wgpu::TextureView,
    _color_placeholder: wgpu::Texture,
    color_placeholder_view: wgpu::TextureView,
    globals_stride: usize,
    image_pipeline: wgpu::RenderPipeline,
    image_bgl: wgpu::BindGroupLayout,
    image_sampler: wgpu::Sampler,
    image_uniform_stride: usize,
}

impl SharedPipeline {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        // shader 不做 gamma 转换:sRGB swapchain 会把颜色二次编码
        // (深底洗浅、全色偏色)。宁可启动即失败,不可静默偏色。
        assert!(
            !is_srgb(format),
            "surface 格式必须选非 sRGB 变体(见计划 Task 7 执行者必读)"
        );
        let globals_align = device.limits().min_uniform_buffer_offset_alignment.max(1) as usize;
        let globals_size = std::mem::size_of::<Globals>();
        let globals_stride = globals_size.div_ceil(globals_align) * globals_align;

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cells bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: std::num::NonZeroU64::new(globals_size as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cells pl"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::include_wgsl!("cells.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cells pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<CellInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &[
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 8,
                            shader_location: 1,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Uint32x2,
                            offset: 16,
                            shader_location: 2,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Uint32x2,
                            offset: 24,
                            shader_location: 3,
                        },
                    ],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let color_placeholder = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("color glyph placeholder"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        queue.write_texture(
            color_placeholder.as_image_copy(),
            &[255, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let color_placeholder_view =
            color_placeholder.create_view(&wgpu::TextureViewDescriptor::default());
        let glyph_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyphs"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });
        let bg_placeholder = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bg placeholder"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let bg_placeholder_view =
            bg_placeholder.create_view(&wgpu::TextureViewDescriptor::default());
        let bg_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bg image"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });
        let image_uniform_size = std::mem::size_of::<ImageUniforms>();
        let image_uniform_stride = image_uniform_size.div_ceil(globals_align) * globals_align;
        let image_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("inline image bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: std::num::NonZeroU64::new(image_uniform_size as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let image_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("inline image pl"),
            bind_group_layouts: &[Some(&image_bgl)],
            immediate_size: 0,
        });
        let image_shader = device.create_shader_module(wgpu::include_wgsl!("image.wgsl"));
        let image_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("inline image pipeline"),
            layout: Some(&image_pl),
            vertex: wgpu::VertexState {
                module: &image_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &image_shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("inline image sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });
        Self {
            pipeline,
            bgl,
            glyph_sampler,
            bg_sampler,
            _bg_placeholder: bg_placeholder,
            bg_placeholder_view,
            _color_placeholder: color_placeholder,
            color_placeholder_view,
            globals_stride,
            image_pipeline,
            image_bgl,
            image_sampler,
            image_uniform_stride,
        }
    }
}

/// Ref-counted handle to a shared atlas's GPU textures. Any `Renderer` with an
/// active bind or unsubmitted `PendingDraw` holds a clone, preventing concurrent
/// LRU eviction from destroying a texture before another window's frame submits.
struct SharedAtlasTextures {
    mono: wgpu::Texture,
    color: Option<wgpu::Texture>,
    epoch: u64,
}

struct SharedAtlasEntry {
    textures: std::sync::Arc<SharedAtlasTextures>,
    revision: u64,
    color_revision: u64,
    generation: u64,
    touched: u64,
    life: std::sync::Weak<()>,
    _process_permit: crate::font::atlas::BytePermit,
    _color_process_permit: Option<crate::font::atlas::BytePermit>,
}

struct SharedAtlasPool {
    entries: std::collections::HashMap<u64, SharedAtlasEntry>,
    tick: u64,
    next_epoch: u64,
    budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
    upload_scratch: Vec<u8>,
    dirty_rects: Vec<crate::font::atlas::Rect>,
    stats: AtlasStats,
}

impl SharedAtlasPool {
    fn new(budget: std::sync::Arc<crate::font::atlas::ByteBudget>) -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            tick: 0,
            next_epoch: 1,
            budget,
            upload_scratch: Vec::new(),
            dirty_rects: Vec::with_capacity(8),
            stats: AtlasStats::default(),
        }
    }

    fn retire_entry(queue: &wgpu::Queue, entry: SharedAtlasEntry, preserve_color: bool) {
        queue.submit([]);
        queue.on_submitted_work_done(move || {
            if let Ok(textures) = std::sync::Arc::try_unwrap(entry.textures) {
                textures.mono.destroy();
                if !preserve_color && let Some(ct) = textures.color {
                    ct.destroy();
                }
            }
            drop(entry._process_permit);
            drop(entry._color_process_permit);
        });
    }

    fn sweep_dead(&mut self, queue: &wgpu::Queue) {
        let dead: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                e.life.strong_count() == 0 && std::sync::Arc::strong_count(&e.textures) == 1
            })
            .map(|(&id, _)| id)
            .collect();
        for id in dead {
            if let Some(entry) = self.entries.remove(&id) {
                Self::retire_entry(queue, entry, false);
            }
        }
    }

    fn evict_lru(&mut self, queue: &wgpu::Queue) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, e)| std::sync::Arc::strong_count(&e.textures) == 1)
            .min_by_key(|(_, e)| e.touched)
            .map(|(&id, _)| id);
        if let Some(entry) = oldest.and_then(|id| self.entries.remove(&id)) {
            Self::retire_entry(queue, entry, false);
            true
        } else {
            false
        }
    }

    #[allow(clippy::type_complexity)]
    fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        atlas: &GlyphAtlas,
    ) -> Option<(std::sync::Arc<SharedAtlasTextures>, AtlasStats)> {
        let _ = device.poll(wgpu::PollType::Poll);
        self.tick += 1;
        self.sweep_dead(queue);
        let id = atlas.identity();
        let max_dim = device.limits().max_texture_dimension_2d;
        let mut delta = AtlasStats::default();

        let mut old = self.entries.remove(&id);
        let size = wgpu::Extent3d {
            width: atlas.width(),
            height: atlas.height(),
            depth_or_array_layers: 1,
        };
        let same_size = old
            .as_ref()
            .is_some_and(|e| e.textures.mono.size() == size && e.generation == atlas.version());

        let mut entry = if same_size {
            old.take().expect("same size requires entry")
        } else {
            let bytes = atlas.texture().len();
            let valid_size = atlas.width() <= max_dim && atlas.height() <= max_dim;
            let mut permit = valid_size.then(|| self.budget.reserve(bytes)).flatten();
            while permit.is_none() {
                if !self.evict_lru(queue) {
                    break;
                }
                permit = valid_size.then(|| self.budget.reserve(bytes)).flatten();
            }
            if permit.is_none() {
                let _ = device.poll(wgpu::PollType::Poll);
                permit = valid_size.then(|| self.budget.reserve(bytes)).flatten();
            }
            if permit.is_none()
                && let Some(prev) = old.take()
            {
                Self::retire_entry(queue, prev, false);
                let _ = device.poll(wgpu::PollType::Poll);
                permit = valid_size.then(|| self.budget.reserve(bytes)).flatten();
            }
            let permit = permit?;
            let mono = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("shared glyph atlas (R8)"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            delta.texture_creations += 1;
            let mut revision = 0;
            if let Some(prev) = old.as_ref().filter(|e| {
                e.generation == atlas.version()
                    && e.textures.mono.width() == atlas.width()
                    && e.textures.mono.height() <= atlas.height()
            }) {
                let mut encoder =
                    device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                encoder.copy_texture_to_texture(
                    prev.textures.mono.as_image_copy(),
                    mono.as_image_copy(),
                    prev.textures.mono.size(),
                );
                queue.submit([encoder.finish()]);
                revision = prev.revision;
            }
            if revision == 0 {
                let uploaded = upload_plane_rect_raw(
                    queue,
                    &mut self.upload_scratch,
                    &mono,
                    atlas.texture(),
                    atlas.width(),
                    1,
                    crate::font::atlas::Rect {
                        u: 0,
                        v: 0,
                        w: atlas.width(),
                        h: atlas.height(),
                    },
                );
                if uploaded > 0 {
                    delta.uploads += 1;
                    delta.upload_bytes += uploaded;
                }
                revision = atlas.revision();
            }
            let (color, color_revision, color_pp, carried_color) =
                if let Some(prev) = old.as_mut().filter(|e| e.generation == atlas.version()) {
                    let carried = prev.textures.color.is_some();
                    (
                        prev.textures.color.clone(),
                        prev.color_revision,
                        prev._color_process_permit.take(),
                        carried,
                    )
                } else {
                    (None, 0, None, false)
                };
            let epoch = self.next_epoch;
            self.next_epoch += 1;
            if let Some(prev) = old.take() {
                Self::retire_entry(queue, prev, carried_color);
            }
            SharedAtlasEntry {
                textures: std::sync::Arc::new(SharedAtlasTextures { mono, color, epoch }),
                revision,
                color_revision,
                generation: atlas.version(),
                touched: self.tick,
                life: atlas.lifetime(),
                _process_permit: permit,
                _color_process_permit: color_pp,
            }
        };
        if let Some(prev) = old.take() {
            Self::retire_entry(queue, prev, false);
        }

        let mut mono_hit = true;
        if entry.revision != atlas.revision() {
            mono_hit = false;
            self.dirty_rects.clear();
            atlas.dirty_rects_since(entry.revision, &mut self.dirty_rects);
            for idx in 0..self.dirty_rects.len() {
                let rect = self.dirty_rects[idx];
                let uploaded = upload_plane_rect_raw(
                    queue,
                    &mut self.upload_scratch,
                    &entry.textures.mono,
                    atlas.texture(),
                    atlas.width(),
                    1,
                    rect,
                );
                if uploaded > 0 {
                    delta.uploads += 1;
                    delta.upload_bytes += uploaded;
                }
            }
            self.dirty_rects.clear();
            entry.revision = atlas.revision();
        }

        let mut color_hit = true;
        if atlas.color_height() > 0 {
            let color_size = wgpu::Extent3d {
                width: atlas.color_width(),
                height: atlas.color_height(),
                depth_or_array_layers: 1,
            };
            let color_same = entry
                .textures
                .color
                .as_ref()
                .is_some_and(|t| t.size() == color_size);
            if !color_same {
                color_hit = false;
                let color_bytes = atlas.color_texture().len();
                let valid = atlas.color_width() <= max_dim && atlas.color_height() <= max_dim;
                if let Some(cp) = valid.then(|| self.budget.reserve(color_bytes)).flatten() {
                    let new_ct = device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("shared color glyph atlas (RGBA8)"),
                        size: color_size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        usage: wgpu::TextureUsages::COPY_DST
                            | wgpu::TextureUsages::COPY_SRC
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    });
                    delta.texture_creations += 1;
                    let mut crev = 0;
                    if let Some(prev_ct) = entry.textures.color.as_ref().filter(|t| {
                        t.width() == atlas.color_width() && t.height() <= atlas.color_height()
                    }) {
                        let mut encoder = device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                        encoder.copy_texture_to_texture(
                            prev_ct.as_image_copy(),
                            new_ct.as_image_copy(),
                            prev_ct.size(),
                        );
                        queue.submit([encoder.finish()]);
                        crev = entry.color_revision;
                    }
                    if crev == 0 {
                        let uploaded = upload_plane_rect_raw(
                            queue,
                            &mut self.upload_scratch,
                            &new_ct,
                            atlas.color_texture(),
                            atlas.color_width(),
                            4,
                            crate::font::atlas::Rect {
                                u: 0,
                                v: 0,
                                w: atlas.color_width(),
                                h: atlas.color_height(),
                            },
                        );
                        if uploaded > 0 {
                            delta.uploads += 1;
                            delta.upload_bytes += uploaded;
                        }
                        crev = atlas.color_revision();
                    }
                    let mono = entry.textures.mono.clone();
                    let next_epoch = self.next_epoch;
                    self.next_epoch += 1;
                    let old_textures = std::mem::replace(
                        &mut entry.textures,
                        std::sync::Arc::new(SharedAtlasTextures {
                            mono,
                            color: Some(new_ct),
                            epoch: next_epoch,
                        }),
                    );
                    let old_cp = entry._color_process_permit.replace(cp);
                    queue.submit([]);
                    queue.on_submitted_work_done(move || {
                        if let Ok(t) = std::sync::Arc::try_unwrap(old_textures)
                            && let Some(ct) = t.color
                        {
                            ct.destroy();
                        }
                        drop(old_cp);
                    });
                    entry.color_revision = crev;
                }
            }
            if entry.color_revision != atlas.color_revision()
                && let Some(ct) = entry.textures.color.clone()
            {
                color_hit = false;
                self.dirty_rects.clear();
                atlas.color_dirty_rects_since(entry.color_revision, &mut self.dirty_rects);
                for idx in 0..self.dirty_rects.len() {
                    let rect = self.dirty_rects[idx];
                    let uploaded = upload_plane_rect_raw(
                        queue,
                        &mut self.upload_scratch,
                        &ct,
                        atlas.color_texture(),
                        atlas.color_width(),
                        4,
                        rect,
                    );
                    if uploaded > 0 {
                        delta.uploads += 1;
                        delta.upload_bytes += uploaded;
                    }
                }
                self.dirty_rects.clear();
                entry.color_revision = atlas.color_revision();
            }
        }

        if mono_hit && color_hit {
            delta.cache_hits += usize::from(same_size);
        }
        entry.touched = self.tick;
        let out = std::sync::Arc::clone(&entry.textures);
        self.entries.insert(id, entry);

        self.stats.uploads += delta.uploads;
        self.stats.upload_bytes += delta.upload_bytes;
        self.stats.texture_creations += delta.texture_creations;
        self.stats.cache_hits += delta.cache_hits;
        Some((out, delta))
    }
}

/// Process-wide shared GPU backend (`wgpu::Instance`, `Adapter`, `Device`, `Queue`),
/// cached per-format `RenderPipeline` / `BindGroupLayout` / samplers, and shared GPU
/// glyph atlas texture pool across all windows and QuickTerminal (#187).
pub struct SharedGpu {
    instance: wgpu::Instance,
    ctx: GpuContext,
    pipelines: std::sync::Mutex<
        std::collections::HashMap<wgpu::TextureFormat, std::sync::Arc<SharedPipeline>>,
    >,
    atlas_pool: std::sync::Arc<std::sync::Mutex<SharedAtlasPool>>,
    atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
    /// Coordinates multi-window `Queue` submissions (read lock, concurrent) with
    /// `Surface::configure` (write lock, exclusive). `wgpu-core` requires the shared
    /// device queue to drain to `QueueEmpty` during `Surface::configure`; without this
    /// gate a sibling window submitting concurrently triggers `GpuWaitTimeout`.
    queue_gate: std::sync::Arc<std::sync::RwLock<()>>,
}

impl SharedGpu {
    pub fn new(instance: wgpu::Instance, ctx: GpuContext) -> Self {
        Self::with_atlas_budget(instance, ctx, crate::font::atlas::gpu_atlas_budget())
    }

    pub fn with_atlas_budget(
        instance: wgpu::Instance,
        ctx: GpuContext,
        atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
    ) -> Self {
        Self {
            instance,
            ctx,
            pipelines: std::sync::Mutex::new(std::collections::HashMap::new()),
            atlas_pool: std::sync::Arc::new(std::sync::Mutex::new(SharedAtlasPool::new(
                atlas_budget.clone(),
            ))),
            atlas_budget,
            queue_gate: std::sync::Arc::new(std::sync::RwLock::new(())),
        }
    }

    /// Configure a window's swapchain surface exclusively against concurrent sibling-window
    /// queue submissions so `wgpu-core`'s wait-for-idle never races into `GpuWaitTimeout`.
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) {
        let _exclusive = self.queue_gate.write().unwrap_or_else(|e| e.into_inner());
        surface.configure(&self.ctx.device, config);
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    pub fn context(&self) -> &GpuContext {
        &self.ctx
    }

    /// Number of compiled per-format pipelines currently cached on this shared device.
    pub fn pipeline_count(&self) -> usize {
        self.pipelines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Number of resident GPU atlases currently held in the shared pool.
    pub fn shared_atlas_count(&self) -> usize {
        self.atlas_pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    fn pipeline_for(&self, format: wgpu::TextureFormat) -> std::sync::Arc<SharedPipeline> {
        let _shared_q = self.queue_gate.read().unwrap_or_else(|e| e.into_inner());
        let mut guard = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(format)
            .or_insert_with(|| {
                std::sync::Arc::new(SharedPipeline::new(
                    &self.ctx.device,
                    &self.ctx.queue,
                    format,
                ))
            })
            .clone()
    }
}

fn upload_plane_rect_raw(
    queue: &wgpu::Queue,
    scratch: &mut Vec<u8>,
    texture: &wgpu::Texture,
    src: &[u8],
    atlas_w: u32,
    bpp: u32,
    rect: crate::font::atlas::Rect,
) -> u64 {
    if rect.w == 0 || rect.h == 0 {
        return 0;
    }
    let bpp = bpp as usize;
    let full_row = atlas_w as usize * bpp;
    let tight_row = rect.w as usize * bpp;
    let offset = (rect.v as usize * atlas_w as usize + rect.u as usize) * bpp;
    let data: &[u8] = if tight_row == full_row {
        &src[offset..]
    } else {
        scratch.clear();
        scratch.reserve(tight_row * rect.h as usize);
        for y in 0..rect.h as usize {
            let row = offset + y * full_row;
            scratch.extend_from_slice(&src[row..row + tight_row]);
        }
        scratch.as_slice()
    };
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: rect.u,
                y: rect.v,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(tight_row as u32),
            rows_per_image: Some(rect.h),
        },
        wgpu::Extent3d {
            width: rect.w,
            height: rect.h,
            depth_or_array_layers: 1,
        },
    );
    u64::from(rect.w) * u64::from(rect.h) * bpp as u64
}

/// 清屏色 = 调色板背景:客户区非 8/16 整数倍时,右/下残余的
/// 不足一格像素会露出清屏色,与背景同色才不显突兀。
fn bg_clear_color(palette: &Palette) -> wgpu::Color {
    wgpu::Color {
        r: f64::from(palette.bg.r) / 255.0,
        g: f64::from(palette.bg.g) / 255.0,
        b: f64::from(palette.bg.b) / 255.0,
        a: 1.0,
    }
}

/// Cumulative counters from the actual wgpu upload/allocation path.
#[derive(Clone, Copy, Debug, Default)]
pub struct AtlasStats {
    pub uploads: usize,
    pub upload_bytes: u64,
    pub texture_creations: usize,
    pub bind_group_creations: usize,
    pub cache_hits: usize,
}
struct AtlasResource {
    texture: wgpu::Texture,
    color_texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    revision: u64,
    color_revision: u64,
    generation: u64,
    touched: u64,
    life: std::sync::Weak<()>,
    _process_permit: crate::font::atlas::BytePermit,
    _window_permit: crate::font::atlas::BytePermit,
    _color_process_permit: Option<crate::font::atlas::BytePermit>,
    _color_window_permit: Option<crate::font::atlas::BytePermit>,
}

type BoundAtlasKey = (u64, u64, u64, u32, u32, u64, u32, u32);

pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    shared_pipeline: std::sync::Arc<SharedPipeline>,
    /// Optional process-wide GPU atlas pool (`Some` for [`Renderer::new_shared`],
    /// `None` for standalone [`Renderer::new`]).
    shared_pool: Option<std::sync::Arc<std::sync::Mutex<SharedAtlasPool>>>,
    /// Shared queue/configure coordinator (`Some` for [`Renderer::new_shared`]).
    queue_gate: Option<std::sync::Arc<std::sync::RwLock<()>>>,
    /// Per-window bind groups referencing textures owned by `shared_pool`,
    /// keyed by `atlas.identity()` and validated against `SharedAtlasTextures::epoch`.
    shared_bind_groups: std::collections::HashMap<u64, (u64, wgpu::BindGroup)>,
    /// Keeps the currently bound shared textures pinned until the frame submits.
    active_shared_textures: Option<std::sync::Arc<SharedAtlasTextures>>,
    /// `set_atlas` 首次调用前为 None;draw 遇到它视为接线错误
    bind_group: Option<wgpu::BindGroup>,
    globals_buf: wgpu::Buffer,
    instance_buf: wgpu::Buffer,
    instance_capacity: usize,
    /// 已绑定图集的快速短路键 `(id, ver, mono_rev, w, h, color_rev, cw, ch)`。
    bound_atlas_key: Option<BoundAtlasKey>,
    /// Most recently bound content revision (diagnostic only).
    atlas_revision: u64,
    /// Actual queue.write_texture atlas uploads, excluding fallback setup.
    atlas_uploads: usize,
    /// Active aliases; stable resources live in the identity cache below.
    atlas_texture: Option<wgpu::Texture>,
    atlas_color_texture: Option<wgpu::Texture>,
    atlas_cache: std::collections::HashMap<u64, AtlasResource>,
    atlas_tick: u64,
    atlas_stats: AtlasStats,
    /// 窄脏矩形上传的紧凑暂存(P2-3):紧步长行拷出,复用容量
    upload_scratch: Vec<u8>,
    /// 多块脏矩形上传暂存(帧间复用)
    dirty_rects: Vec<crate::font::atlas::Rect>,
    atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
    atlas_window_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
    fallback_texture: wgpu::Texture,
    _fallback_permit: Option<crate::font::atlas::BytePermit>,
    _fallback_window_permit: Option<crate::font::atlas::BytePermit>,
    retirement_slot: Option<crate::font::atlas::BytePermit>,
    atlas_degraded: bool,
    last_limit_log: Option<std::time::Instant>,
    clear_color: wgpu::Color,
    base_clear_rgb: [f64; 3],
    surface_alpha: f32,
    /// #77 背景图纹理(持有供 bind group;None = 无图)
    bg_texture: Option<wgpu::Texture>,
    bg_view: Option<wgpu::TextureView>,
    /// #77 当前背景参数(写 globals 的缓存)
    bg_param: [f32; 4],
    /// 帧目标(单 Pass 合批绘制):begin_frame 建立,draw_batch 记录到暂存缓冲,
    /// end_frame 一次性上传 + 单 RenderPass + 单次 queue.submit 后呈现。
    frame: Option<FrameTarget>,
    /// 帧视口尺寸(scissor 钳制用)
    frame_extent: (u32, u32),
    /// 单帧动态 uniform 暂存(按 globals_stride 对齐,帧间复用容量)
    frame_globals: Vec<u8>,
    /// 单帧全批实例暂存(帧间复用容量)
    frame_instances: Vec<CellInstance>,
    /// 单帧内联图像动态 uniform 暂存(#199 P1-5B)
    frame_image_uniforms: Vec<u8>,
    /// 单帧已排队的 cells 批数(触发 GLOBALS_SLOTS 溢出冲刷)
    frame_cell_draws: usize,
    /// 单帧已排队的图像批数(触发 IMAGE_UNIFORM_SLOTS 溢出冲刷)
    frame_image_draws: usize,
    /// 单帧待提交 draw 调用队列(cells 与内联图像按画家序合入单 RenderPass)
    frame_draws: Vec<FrameCmd>,
    /// 内联图像动态 uniform 缓冲
    image_uniform_buf: wgpu::Buffer,
    /// 有界 GPU 内联图像纹理缓存(按 `(pane_id, image_id)` 索引,64 MiB LRU)
    image_cache: std::collections::HashMap<(u64, u32), CachedGpuImage>,
    image_cache_bytes: usize,
    image_cache_tick: u64,
}

/// One process-wide nonblocking retirement pump also services GPU shells which
/// the Win32 driver workaround deliberately forgets at window close.
const MAX_RETIREMENT_CONTEXTS: usize = 32;

struct PendingRetirement {
    device: wgpu::Device,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // Acquired before constructing a Renderer, transferred exactly once at
    // close. Active + queued + polling contexts share this practical bound.
    _slot: crate::font::atlas::BytePermit,
}

fn retirement_slots() -> std::sync::Arc<crate::font::atlas::ByteBudget> {
    static SLOTS: std::sync::OnceLock<std::sync::Arc<crate::font::atlas::ByteBudget>> =
        std::sync::OnceLock::new();
    SLOTS
        .get_or_init(|| crate::font::atlas::ByteBudget::new(MAX_RETIREMENT_CONTEXTS))
        .clone()
}

fn retirement_sender() -> anyhow::Result<&'static std::sync::mpsc::SyncSender<PendingRetirement>> {
    static PUMP: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<PendingRetirement>>> =
        std::sync::OnceLock::new();
    PUMP.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PendingRetirement>(MAX_RETIREMENT_CONTEXTS);
        let worker = std::thread::Builder::new()
            .name("atlas-retirement".into())
            .spawn(move || {
                let mut pending = Vec::with_capacity(MAX_RETIREMENT_CONTEXTS);
                loop {
                    if pending.is_empty() {
                        match rx.recv() {
                            Ok(item) => pending.push(item),
                            Err(_) => return,
                        }
                    }
                    pending.extend(rx.try_iter());
                    pending.retain(|item| {
                        let _ = item.device.poll(wgpu::PollType::Poll);
                        !item.done.load(std::sync::atomic::Ordering::Acquire)
                    });
                    if !pending.is_empty() {
                        match rx.recv_timeout(std::time::Duration::from_millis(20)) {
                            Ok(item) => pending.push(item),
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                }
            });
        match worker {
            Ok(_) => Some(tx),
            Err(error) => {
                eprintln!("Mica: cannot start atlas retirement worker: {error}");
                None
            }
        }
    })
    .as_ref()
    .ok_or_else(|| anyhow::anyhow!("atlas retirement service unavailable"))
}

fn pump_retirement(item: PendingRetirement) {
    let sender = match retirement_sender() {
        Ok(sender) => sender,
        Err(_) => {
            std::mem::forget(item);
            return;
        }
    };
    if let Err(error) = sender.try_send(item) {
        // Every item owns one of the 32 constructor slots, so a failed pump
        // can retain at most 32 items. Never release its slot early, spin,
        // launch a replacement thread, or block the window thread.
        eprintln!("Mica: retirement service unavailable; retaining bounded GPU context");
        let (std::sync::mpsc::TrySendError::Full(item)
        | std::sync::mpsc::TrySendError::Disconnected(item)) = error;
        std::mem::forget(item);
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.release_atlas_resources();
    }
}

/// 一帧的渲染目标:swapchain 纹理视图 + 呈现句柄(离屏测试为 None)。
struct FrameTarget {
    view: wgpu::TextureView,
    present: Option<wgpu::SurfaceTexture>,
    cleared: bool,
}

impl Renderer {
    pub fn new(ctx: &GpuContext, format: wgpu::TextureFormat) -> anyhow::Result<Self> {
        Self::with_atlas_budgets(
            ctx,
            format,
            crate::font::atlas::gpu_atlas_budget(),
            crate::font::atlas::WINDOW_GPU_ATLAS_BYTES,
        )
    }

    /// Create a window renderer backed by a process-wide [`SharedGpu`]: reuses the
    /// shared `Device`, `Queue`, compiled `RenderPipeline`/`BindGroupLayout`/samplers,
    /// and GPU glyph atlas texture pool while keeping per-window `globals_buf` and
    /// `instance_buf` lock-free (#187).
    pub fn new_shared(shared: &SharedGpu, format: wgpu::TextureFormat) -> anyhow::Result<Self> {
        let shared_pipeline = shared.pipeline_for(format);
        Self::from_parts(
            shared.context(),
            shared_pipeline,
            Some(shared.atlas_pool.clone()),
            Some(shared.queue_gate.clone()),
            shared.atlas_budget.clone(),
            crate::font::atlas::WINDOW_GPU_ATLAS_BYTES,
            retirement_slots(),
        )
    }

    fn with_atlas_budgets(
        ctx: &GpuContext,
        format: wgpu::TextureFormat,
        atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
        window_limit: usize,
    ) -> anyhow::Result<Self> {
        Self::with_resource_budgets(ctx, format, atlas_budget, window_limit, retirement_slots())
    }

    fn with_resource_budgets(
        ctx: &GpuContext,
        format: wgpu::TextureFormat,
        atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
        window_limit: usize,
        slots: std::sync::Arc<crate::font::atlas::ByteBudget>,
    ) -> anyhow::Result<Self> {
        let shared_pipeline =
            std::sync::Arc::new(SharedPipeline::new(&ctx.device, &ctx.queue, format));
        Self::from_parts(
            ctx,
            shared_pipeline,
            None,
            None,
            atlas_budget,
            window_limit,
            slots,
        )
    }

    fn from_parts(
        ctx: &GpuContext,
        shared_pipeline: std::sync::Arc<SharedPipeline>,
        shared_pool: Option<std::sync::Arc<std::sync::Mutex<SharedAtlasPool>>>,
        queue_gate: Option<std::sync::Arc<std::sync::RwLock<()>>>,
        atlas_budget: std::sync::Arc<crate::font::atlas::ByteBudget>,
        window_limit: usize,
        slots: std::sync::Arc<crate::font::atlas::ByteBudget>,
    ) -> anyhow::Result<Self> {
        retirement_sender()?;
        let retirement_slot = slots
            .reserve(1)
            .ok_or_else(|| anyhow::anyhow!("active/retiring GPU context limit reached"))?;
        let device = &ctx.device;
        let globals_stride = shared_pipeline.globals_stride;
        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: (globals_stride * GLOBALS_SLOTS) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let image_uniform_stride = shared_pipeline.image_uniform_stride;
        let image_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("inline image uniforms"),
            size: (image_uniform_stride * IMAGE_UNIFORM_SLOTS) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let instance_capacity = INSTANCE_CAPACITY;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: (instance_capacity * std::mem::size_of::<CellInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let atlas_window_budget = crate::font::atlas::ByteBudget::new(window_limit);
        let fallback_window_permit = atlas_window_budget
            .reserve(1)
            .expect("fallback window quota");
        let fallback_permit = atlas_budget
            .reserve(1)
            .ok_or_else(|| anyhow::anyhow!("process GPU atlas budget exhausted"))?;
        let fallback_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("atlas budget replacement (R8)"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        {
            let _shared_q = queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            ctx.queue.write_texture(
                fallback_texture.as_image_copy(),
                &[255u8],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(1),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
        Ok(Self {
            device: ctx.device.clone(),
            queue: ctx.queue.clone(),
            shared_pipeline,
            shared_pool,
            queue_gate,
            shared_bind_groups: std::collections::HashMap::new(),
            active_shared_textures: None,
            bind_group: None,
            globals_buf,
            instance_buf,
            instance_capacity,
            bound_atlas_key: None,
            atlas_revision: 0,
            atlas_uploads: 0,
            atlas_texture: None,
            atlas_color_texture: None,
            atlas_cache: std::collections::HashMap::new(),
            atlas_tick: 0,
            atlas_stats: AtlasStats::default(),
            upload_scratch: Vec::new(),
            dirty_rects: Vec::with_capacity(8),
            atlas_budget,
            atlas_window_budget,
            fallback_texture,
            _fallback_permit: Some(fallback_permit),
            _fallback_window_permit: Some(fallback_window_permit),
            retirement_slot: Some(retirement_slot),
            atlas_degraded: false,
            last_limit_log: None,
            clear_color: bg_clear_color(&Palette::DEFAULT),
            base_clear_rgb: {
                let c = bg_clear_color(&Palette::DEFAULT);
                [c.r, c.g, c.b]
            },
            surface_alpha: 1.0,
            bg_texture: None,
            bg_view: None,
            bg_param: [0.0, 1.0, 1.0, 1.0],
            frame: None,
            frame_extent: (0, 0),
            frame_globals: Vec::with_capacity(globals_stride * 4),
            frame_instances: Vec::with_capacity(INSTANCE_CAPACITY),
            frame_image_uniforms: Vec::new(),
            frame_cell_draws: 0,
            frame_image_draws: 0,
            frame_draws: Vec::with_capacity(8),
            image_uniform_buf,
            image_cache: std::collections::HashMap::new(),
            image_cache_bytes: 0,
            image_cache_tick: 0,
        })
    }

    /// 换肤时同步清屏色(app 在 `surface.set_palette` 后调用);
    /// 与格子背景同源,边缘残余像素才不会露出旧主题色。
    pub fn set_clear_color(&mut self, palette: &Palette) {
        let c = bg_clear_color(palette);
        self.base_clear_rgb = [c.r, c.g, c.b];
        self.refresh_clear_color();
    }

    /// Configure per-pixel surface backdrop alpha (`1.0` = opaque, `< 1.0` = premultiplied
    /// translucent background for native Win11 DWM Mica/Acrylic while keeping text opaque).
    pub fn set_surface_alpha(&mut self, alpha: f32) {
        let a = if alpha.is_finite() {
            alpha.clamp(0.05, 1.0)
        } else {
            1.0
        };
        self.surface_alpha = a;
        self.bg_param[3] = a;
        self.refresh_clear_color();
    }

    fn refresh_clear_color(&mut self) {
        let a = f64::from(self.surface_alpha);
        self.clear_color = wgpu::Color {
            r: self.base_clear_rgb[0] * a,
            g: self.base_clear_rgb[1] * a,
            b: self.base_clear_rgb[2] * a,
            a,
        };
    }

    /// Release byte leases even when the app must deliberately forget the driver
    /// shell. Submitted textures and the fallback remain charged until work_done.
    /// Also drops the #77 background-image texture/view — after this call only
    /// the minimal driver shell (device/queue/pipeline handles + small uniform
    /// buffers) stays resident, which is what the exit path deliberately leaks.
    pub fn release_atlas_resources(&mut self) {
        self.flush_pending_draws();
        self.atlas_texture = None;
        self.atlas_color_texture = None;
        self.active_shared_textures = None;
        self.shared_bind_groups.clear();
        self.bind_group = None;
        self.bound_atlas_key = None;
        self.image_cache.clear();
        self.image_cache_bytes = 0;
        // #77 背景图可能是数 MiB 的 GPU 纹理:与图集/图像缓存同批释放
        // (`set_background_image` 可随时重建,Drop 路径无需保留)。
        if let Some(texture) = self.bg_texture.take() {
            texture.destroy();
        }
        self.bg_view = None;
        if let Some(pool) = self.shared_pool.as_ref() {
            let _shared_q = self
                .queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            pool.lock()
                .unwrap_or_else(|e| e.into_inner())
                .sweep_dead(&self.queue);
        }
        for (_, resource) in std::mem::take(&mut self.atlas_cache) {
            self.retire_atlas(resource);
        }
        if let Some(permit) = self._fallback_permit.take() {
            let window_permit = self._fallback_window_permit.take();
            let texture = self.fallback_texture.clone();
            let _shared_q = self
                .queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            self.queue.submit([]);
            self.queue.on_submitted_work_done(move || {
                texture.destroy();
                drop((permit, window_permit));
            });
        } else {
            return;
        }
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed = done.clone();
        self.queue.on_submitted_work_done(move || {
            completed.store(true, std::sync::atomic::Ordering::Release)
        });
        if let Some(slot) = self.retirement_slot.take() {
            pump_retirement(PendingRetirement {
                device: self.device.clone(),
                done,
                _slot: slot,
            });
        }
    }
    pub fn atlas_owned_bytes(&self) -> usize {
        self.atlas_window_budget.used()
    }
    pub fn atlas_stats(&self) -> AtlasStats {
        self.atlas_stats
    }
    pub fn max_atlas_dimension(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }
    fn retire_atlas(&self, resource: AtlasResource) {
        // Pending draw/copy commands may still own this texture. Hold both byte
        // leases until its last submission completes; pressure cannot allocate
        // unbounded retired textures during the same frame.
        self.queue.submit([]);
        self.queue.on_submitted_work_done(move || {
            resource.texture.destroy();
            if let Some(ref ct) = resource.color_texture {
                ct.destroy();
            }
            drop(resource);
        });
    }
    fn evict_atlas(&mut self) -> bool {
        let oldest = self
            .atlas_cache
            .iter()
            .min_by_key(|(_, r)| r.touched)
            .map(|(&id, _)| id);
        if let Some(resource) = oldest.and_then(|id| self.atlas_cache.remove(&id)) {
            self.retire_atlas(resource);
            true
        } else {
            false
        }
    }
    fn reserve_atlas(
        &self,
        bytes: usize,
    ) -> Option<(
        crate::font::atlas::BytePermit,
        crate::font::atlas::BytePermit,
    )> {
        let window = self.atlas_window_budget.reserve(bytes)?;
        let process = self.atlas_budget.reserve(bytes)?;
        Some((process, window))
    }
    /// True atlas identity, generation and committed revision are separate keys.
    /// Cached textures survive pane switches; append-only growth copies old GPU
    /// texels, then uploads only changes after that texture's committed revision.
    pub fn set_atlas(&mut self, atlas: &GlyphAtlas) {
        let id = atlas.identity();
        let key = (
            id,
            atlas.version(),
            atlas.revision(),
            atlas.width(),
            atlas.height(),
            atlas.color_revision(),
            atlas.color_width(),
            atlas.color_height(),
        );
        // 热点快路径:同一图集且版本/修订/尺寸未变、且无已死图集待回收时直接短路,
        // 消除每批/每帧冗余的 device.poll、Vec 扫描与 HashMap 拆装。
        if !self.atlas_degraded
            && self.bind_group.is_some()
            && self.bound_atlas_key == Some(key)
            && (self.shared_pool.is_some()
                || self.atlas_cache.values().all(|r| r.life.strong_count() > 0))
        {
            self.atlas_tick += 1;
            if let Some(res) = self.atlas_cache.get_mut(&id) {
                res.touched = self.atlas_tick;
            }
            self.atlas_stats.cache_hits += 1;
            return;
        }
        if let Some(pool) = self.shared_pool.clone() {
            self.set_atlas_shared(atlas, key, &pool);
            return;
        }
        let _ = self.device.poll(wgpu::PollType::Poll);
        self.atlas_tick += 1;
        self.atlas_revision = atlas.revision();
        // Drop active clones before evicting so permits track live ownership.
        self.atlas_texture = None;
        self.atlas_color_texture = None;
        self.bind_group = None;
        self.bound_atlas_key = None;
        let dead: Vec<_> = self
            .atlas_cache
            .iter()
            .filter(|(_, r)| r.life.strong_count() == 0)
            .map(|(&id, _)| id)
            .collect();
        if !dead.is_empty() {
            self.flush_pending_draws();
        }
        for id in dead {
            if let Some(resource) = self.atlas_cache.remove(&id) {
                self.retire_atlas(resource);
            }
        }
        let mut old = self.atlas_cache.remove(&id);
        let size = wgpu::Extent3d {
            width: atlas.width(),
            height: atlas.height(),
            depth_or_array_layers: 1,
        };
        let same_size = old
            .as_ref()
            .is_some_and(|r| r.texture.size() == size && r.generation == atlas.version());
        let mut resource = if same_size {
            old.take().expect("same size requires resource")
        } else {
            let bytes = atlas.texture().len();
            let valid_size = atlas.width() <= self.max_atlas_dimension()
                && atlas.height() <= self.max_atlas_dimension();
            let mut permits = valid_size.then(|| self.reserve_atlas(bytes)).flatten();
            while permits.is_none() {
                self.flush_pending_draws();
                if !self.evict_atlas() {
                    break;
                }
                permits = valid_size.then(|| self.reserve_atlas(bytes)).flatten();
            }
            // Only quota pressure waits; warm pane switches never synchronise.
            // All retired submissions are already flushed by retire_atlas.
            if permits.is_none() {
                let _ = self.device.poll(wgpu::PollType::Poll);
                permits = valid_size.then(|| self.reserve_atlas(bytes)).flatten();
            }
            if permits.is_none() {
                if let Some(previous) = old.take() {
                    self.flush_pending_draws();
                    self.retire_atlas(previous);
                }
                let _ = self.device.poll(wgpu::PollType::Poll);
                permits = valid_size.then(|| self.reserve_atlas(bytes)).flatten();
            }
            let Some((permit, window_permit)) = permits else {
                if !self.atlas_degraded
                    && self
                        .last_limit_log
                        .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
                {
                    self.last_limit_log = Some(std::time::Instant::now());
                    eprintln!(
                        "Mica: GPU atlas resource limit; visible foreground replacement blocks until quota is released"
                    );
                }
                self.atlas_degraded = true;
                let view = self
                    .fallback_texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                self.bind_group =
                    Some(self.rebuild_bind_group(&view, None, &self.shared_pipeline.glyph_sampler));
                self.atlas_texture = Some(self.fallback_texture.clone());
                self.atlas_color_texture = None;
                return;
            };
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph atlas (R8)"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            self.atlas_stats.texture_creations += 1;
            let mut revision = 0;
            if let Some(previous) = old.as_ref().filter(|r| {
                r.generation == atlas.version()
                    && r.texture.width() == atlas.width()
                    && r.texture.height() <= atlas.height()
            }) {
                let mut encoder = self
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                encoder.copy_texture_to_texture(
                    previous.texture.as_image_copy(),
                    texture.as_image_copy(),
                    previous.texture.size(),
                );
                self.queue.submit([encoder.finish()]);
                revision = previous.revision;
            }
            // New images need the pinned fallback even if revision == 0.
            if revision == 0 {
                self.upload_plane_rect(
                    &texture,
                    atlas.texture(),
                    atlas.width(),
                    1,
                    crate::font::atlas::Rect {
                        u: 0,
                        v: 0,
                        w: atlas.width(),
                        h: atlas.height(),
                    },
                );
                revision = atlas.revision();
            }
            // Preserve existing color texture across mono-only page growth within the same generation.
            let (color_texture, color_revision, color_pp, color_wp) =
                if let Some(prev) = old.as_mut().filter(|r| r.generation == atlas.version()) {
                    (
                        prev.color_texture.take(),
                        prev.color_revision,
                        prev._color_process_permit.take(),
                        prev._color_window_permit.take(),
                    )
                } else {
                    (None, 0, None, None)
                };
            AtlasResource {
                texture,
                color_texture,
                bind_group: None,
                revision,
                color_revision,
                generation: atlas.version(),
                touched: self.atlas_tick,
                life: atlas.lifetime(),
                _process_permit: permit,
                _window_permit: window_permit,
                _color_process_permit: color_pp,
                _color_window_permit: color_wp,
            }
        };
        if let Some(previous) = old.take() {
            self.flush_pending_draws();
            self.retire_atlas(previous);
        }
        self.atlas_degraded = false;
        let mut mono_hit = true;
        if resource.revision != atlas.revision() {
            mono_hit = false;
            let mut rects = std::mem::take(&mut self.dirty_rects);
            atlas.dirty_rects_since(resource.revision, &mut rects);
            for &rect in &rects {
                self.upload_plane_rect(&resource.texture, atlas.texture(), atlas.width(), 1, rect);
            }
            rects.clear();
            self.dirty_rects = rects;
            // write_texture validation succeeded; each renderer commits independently.
            resource.revision = atlas.revision();
        }
        // Sync lazy RGBA8 color plane only when COLR color glyphs exist on this atlas.
        let mut color_hit = true;
        if atlas.color_height() > 0 {
            let color_size = wgpu::Extent3d {
                width: atlas.color_width(),
                height: atlas.color_height(),
                depth_or_array_layers: 1,
            };
            let color_same = resource
                .color_texture
                .as_ref()
                .is_some_and(|t| t.size() == color_size);
            if !color_same {
                color_hit = false;
                let color_bytes = atlas.color_texture().len();
                let valid = atlas.color_width() <= self.max_atlas_dimension()
                    && atlas.color_height() <= self.max_atlas_dimension();
                if let Some((cp, cwp)) = valid.then(|| self.reserve_atlas(color_bytes)).flatten() {
                    let new_ct = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("color glyph atlas (RGBA8)"),
                        size: color_size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        usage: wgpu::TextureUsages::COPY_DST
                            | wgpu::TextureUsages::COPY_SRC
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    });
                    self.atlas_stats.texture_creations += 1;
                    let mut crev = 0;
                    if let Some(prev_ct) = resource.color_texture.as_ref().filter(|t| {
                        t.width() == atlas.color_width() && t.height() <= atlas.color_height()
                    }) {
                        let mut encoder = self
                            .device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                        encoder.copy_texture_to_texture(
                            prev_ct.as_image_copy(),
                            new_ct.as_image_copy(),
                            prev_ct.size(),
                        );
                        self.queue.submit([encoder.finish()]);
                        crev = resource.color_revision;
                    }
                    if crev == 0 {
                        self.upload_plane_rect(
                            &new_ct,
                            atlas.color_texture(),
                            atlas.color_width(),
                            4,
                            crate::font::atlas::Rect {
                                u: 0,
                                v: 0,
                                w: atlas.color_width(),
                                h: atlas.color_height(),
                            },
                        );
                        crev = atlas.color_revision();
                    }
                    if let Some(old_ct) = resource.color_texture.replace(new_ct) {
                        let old_pp = resource._color_process_permit.take();
                        let old_wp = resource._color_window_permit.take();
                        self.flush_pending_draws();
                        self.queue.submit([]);
                        self.queue.on_submitted_work_done(move || {
                            old_ct.destroy();
                            drop((old_pp, old_wp));
                        });
                    }
                    resource._color_process_permit = Some(cp);
                    resource._color_window_permit = Some(cwp);
                    resource.color_revision = crev;
                    resource.bind_group = None;
                }
            }
            if resource.color_revision != atlas.color_revision()
                && let Some(ct) = resource.color_texture.clone()
            {
                color_hit = false;
                let mut rects = std::mem::take(&mut self.dirty_rects);
                atlas.color_dirty_rects_since(resource.color_revision, &mut rects);
                for &rect in &rects {
                    self.upload_plane_rect(
                        &ct,
                        atlas.color_texture(),
                        atlas.color_width(),
                        4,
                        rect,
                    );
                }
                rects.clear();
                self.dirty_rects = rects;
                resource.color_revision = atlas.color_revision();
            }
        }
        if mono_hit && color_hit {
            self.atlas_stats.cache_hits += usize::from(same_size);
        }
        if resource.bind_group.is_none() {
            let view = resource
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let color_view = resource
                .color_texture
                .as_ref()
                .map(|ct| ct.create_view(&wgpu::TextureViewDescriptor::default()));
            resource.bind_group = Some(self.rebuild_bind_group(
                &view,
                color_view.as_ref(),
                &self.shared_pipeline.glyph_sampler,
            ));
            self.atlas_stats.bind_group_creations += 1;
        }
        resource.touched = self.atlas_tick;
        self.atlas_texture = Some(resource.texture.clone());
        self.atlas_color_texture = resource.color_texture.clone();
        self.bind_group = resource.bind_group.clone();
        self.bound_atlas_key = Some(key);
        self.atlas_cache.insert(id, resource);
    }

    fn set_atlas_shared(
        &mut self,
        atlas: &GlyphAtlas,
        key: BoundAtlasKey,
        pool: &std::sync::Arc<std::sync::Mutex<SharedAtlasPool>>,
    ) {
        let id = atlas.identity();
        self.atlas_tick += 1;
        self.atlas_revision = atlas.revision();
        self.atlas_texture = None;
        self.atlas_color_texture = None;
        self.active_shared_textures = None;
        self.bind_group = None;
        self.bound_atlas_key = None;

        let synced = {
            let _shared_q = self
                .queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            pool.lock()
                .unwrap_or_else(|e| e.into_inner())
                .sync(&self.device, &self.queue, atlas)
        };
        let Some((textures, delta)) = synced else {
            if !self.atlas_degraded
                && self
                    .last_limit_log
                    .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
            {
                self.last_limit_log = Some(std::time::Instant::now());
                eprintln!(
                    "Mica: GPU atlas resource limit; visible foreground replacement blocks until quota is released"
                );
            }
            self.atlas_degraded = true;
            let view = self
                .fallback_texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            self.bind_group =
                Some(self.rebuild_bind_group(&view, None, &self.shared_pipeline.glyph_sampler));
            self.atlas_texture = Some(self.fallback_texture.clone());
            self.atlas_color_texture = None;
            return;
        };

        self.atlas_degraded = false;
        self.atlas_uploads += delta.uploads;
        self.atlas_stats.uploads += delta.uploads;
        self.atlas_stats.upload_bytes += delta.upload_bytes;
        self.atlas_stats.texture_creations += delta.texture_creations;
        self.atlas_stats.cache_hits += delta.cache_hits;

        let bg = if let Some((epoch, cached)) = self.shared_bind_groups.get(&id)
            && *epoch == textures.epoch
        {
            cached.clone()
        } else {
            let view = textures
                .mono
                .create_view(&wgpu::TextureViewDescriptor::default());
            let color_view = textures
                .color
                .as_ref()
                .map(|ct| ct.create_view(&wgpu::TextureViewDescriptor::default()));
            let created = self.rebuild_bind_group(
                &view,
                color_view.as_ref(),
                &self.shared_pipeline.glyph_sampler,
            );
            self.atlas_stats.bind_group_creations += 1;
            self.shared_bind_groups
                .insert(id, (textures.epoch, created.clone()));
            if self.shared_bind_groups.len() > 16
                && let Some(pool) = &self.shared_pool
            {
                let pool = pool.lock().unwrap_or_else(|e| e.into_inner());
                self.shared_bind_groups
                    .retain(|k, _| pool.entries.contains_key(k));
            }
            created
        };

        self.atlas_texture = Some(textures.mono.clone());
        self.atlas_color_texture = textures.color.clone();
        self.active_shared_textures = Some(textures);
        self.bind_group = Some(bg);
        self.bound_atlas_key = Some(key);
    }

    fn upload_plane_rect(
        &mut self,
        texture: &wgpu::Texture,
        src: &[u8],
        atlas_w: u32,
        bpp: u32,
        rect: crate::font::atlas::Rect,
    ) {
        let uploaded = upload_plane_rect_raw(
            &self.queue,
            &mut self.upload_scratch,
            texture,
            src,
            atlas_w,
            bpp,
            rect,
        );
        if uploaded > 0 {
            self.atlas_uploads += 1;
            self.atlas_stats.uploads += 1;
            self.atlas_stats.upload_bytes += uploaded;
        }
    }

    /// 用当前 globals 槽 + 给定的单色/彩色图集 view 重建 bind group。
    /// #77:binding 3/4 = 背景图;binding 5 = 彩色字形图集(无图时 1x1 占位)
    fn rebuild_bind_group(
        &self,
        view: &wgpu::TextureView,
        color_view: Option<&wgpu::TextureView>,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let (bg_view, bg_sampler) = self.bg_resources();
        let color_view = color_view.unwrap_or(&self.shared_pipeline.color_placeholder_view);
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cells bg"),
            layout: &self.shared_pipeline.bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.globals_buf,
                        offset: 0,
                        size: std::num::NonZeroU64::new(std::mem::size_of::<Globals>() as u64),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(bg_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(bg_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(color_view),
                },
            ],
        })
    }

    /// #77 背景 (view, sampler) 句柄:有图取真源,无图复用预建 1x1 占位
    fn bg_resources(&self) -> (&wgpu::TextureView, &wgpu::Sampler) {
        (
            self.bg_view
                .as_ref()
                .unwrap_or(&self.shared_pipeline.bg_placeholder_view),
            &self.shared_pipeline.bg_sampler,
        )
    }

    /// #77 设置背景图:解码(png/jpeg/bmp/webp)→ 上传 → 重绑。
    /// opacity 0..1 为图的混合强度;None 关图。长边钳 4096(显存折中)
    pub fn set_background_image(
        &mut self,
        path: Option<&std::path::Path>,
        opacity: f32,
    ) -> Result<(), String> {
        let Some(p) = path else {
            self.bg_texture = None;
            self.bg_view = None;
            self.bg_param = [0.0, 1.0, 1.0, self.surface_alpha];
            self.rebind_after_bg();
            return Ok(());
        };
        let rgba = crate::background::load(p)?;
        let (w, h) = (rgba.width(), rgba.height());
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bg image"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        // wgpu::Queue::write_texture 接受紧凑行步长,无需额外复制补齐
        {
            let _shared_q = self
                .queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            self.queue.write_texture(
                texture.as_image_copy(),
                rgba.as_raw(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(h),
                },
                size,
            );
        }
        self.bg_texture = Some(texture.clone());
        self.bg_view = Some(texture.create_view(&wgpu::TextureViewDescriptor::default()));
        self.bg_param = [
            opacity.clamp(0.0, 1.0),
            w as f32,
            h as f32,
            self.surface_alpha,
        ];
        self.rebind_after_bg();
        Ok(())
    }

    /// #77 bg 变更后重建 bind group(用已存图集 view 与共享 glyph_sampler)
    fn rebind_after_bg(&mut self) {
        self.flush_pending_draws();
        self.bound_atlas_key = None;
        self.shared_bind_groups.clear();
        for resource in self.atlas_cache.values_mut() {
            resource.bind_group = None;
        }
        let Some(tex) = self.atlas_texture.clone() else {
            return;
        };
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let color_view = self
            .atlas_color_texture
            .as_ref()
            .map(|ct| ct.create_view(&wgpu::TextureViewDescriptor::default()));
        let sampler = self.shared_pipeline.glyph_sampler.clone();
        self.bind_group = Some(self.rebuild_bind_group(&view, color_view.as_ref(), &sampler));
    }

    /// 全量重绘一帧(M0 策略,spec Global Constraints)。单批便捷封装:
    /// begin_frame → draw_batch → end_frame;QT 与单 pane 路径用它。
    pub fn draw(
        &mut self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
        instances: &[CellInstance],
    ) {
        if instances.is_empty() {
            return;
        }
        if !self.begin_frame(surface, config) {
            return;
        }
        self.draw_batch(instances, None);
        self.end_frame();
    }

    /// 开始一帧(T05 分批绘制):取 swapchain 纹理,建立帧目标。
    /// 返回 false = 本帧跳过(表面过期会顺带重新 configure,下帧恢复)。
    /// begin/end 之间可用 draw_batch 画多批,每批各自绑定图集;
    /// **禁止嵌套**(上一帧未 end_frame 时 debug_assert)。
    pub fn begin_frame(
        &mut self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) -> bool {
        debug_assert!(self.frame.is_none(), "上一帧未 end_frame(禁止嵌套帧)");
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            // 表面过期/丢失:重新 configure 后立即重试取帧一次,避免清黑 swapchain 后空返导致黑屏
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                {
                    let _exclusive = self
                        .queue_gate
                        .as_ref()
                        .map(|g| g.write().unwrap_or_else(|e| e.into_inner()));
                    surface.configure(&self.device, config);
                }
                match surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(texture)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
                    _ => return false,
                }
            }
            _ => return false, // Timeout/Occluded/Validation:跳过本帧
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.frame_extent = (config.width, config.height);
        self.frame = Some(FrameTarget {
            view,
            present: Some(frame),
            cleared: false,
        });
        true
    }

    /// 离屏帧入口(测试/无窗口渲染):直接给目标视图与视口,不呈现。
    pub fn begin_frame_offscreen(&mut self, view: &wgpu::TextureView, extent: (u32, u32)) {
        debug_assert!(self.frame.is_none(), "上一帧未 end_frame(禁止嵌套帧)");
        self.frame_extent = extent;
        self.frame = Some(FrameTarget {
            view: view.clone(),
            present: None,
            cleared: false,
        });
    }

    /// 画一批实例(T05):使用**当前绑定**的图集(set_atlas 已在批间切换),
    /// scissor 钳制到帧视口(None = 全视口)。首批 clear,后续 load——
    /// 分屏各 pane 依次入帧,最后一次 present。
    pub fn draw_batch(
        &mut self,
        instances: &[CellInstance],
        scissor: Option<(u32, u32, u32, u32)>,
    ) {
        self.draw_batch_with_opacity(instances, scissor, 1.0);
    }

    /// Fade a pane's final pixels into the terminal clear color.
    /// 批数据追加到单帧暂存缓冲,在 `end_frame` 合并为单 RenderPass + 单次 submit。
    pub fn draw_batch_with_opacity(
        &mut self,
        instances: &[CellInstance],
        scissor: Option<(u32, u32, u32, u32)>,
        opacity: f32,
    ) {
        self.draw_batch_with_offset_and_opacity(instances, scissor, [0.0, 0.0], opacity);
    }

    /// Translate pane-local instances by `offset` in the vertex shader while
    /// fading pixels by `opacity`, avoiding a per-instance CPU translation pass.
    pub fn draw_batch_with_offset_and_opacity(
        &mut self,
        instances: &[CellInstance],
        scissor: Option<(u32, u32, u32, u32)>,
        offset: [f32; 2],
        opacity: f32,
    ) {
        if self.frame.is_none() {
            return; // 未 begin_frame:静默丢批(与旧 draw 空帧同哲学)
        }
        if self.frame_cell_draws >= GLOBALS_SLOTS {
            self.flush_pending_draws();
        }
        // set_atlas 之前画是接线错误(T7 起先 set_atlas 再画)
        let bind_group = self
            .bind_group
            .clone()
            .expect("set_atlas() must be called before draw_batch()");
        // globals 随批写入独立动态槽位:atlas_size/opacity/offset 可逐批变化,
        // 同帧内多 pane + strip 合并为单次 RenderPass 提交。
        let atlas_w = self
            .atlas_texture
            .as_ref()
            .map(|t| t.width() as f32)
            .unwrap_or(1.0);
        let atlas_h = self
            .atlas_texture
            .as_ref()
            .map(|t| t.height() as f32)
            .unwrap_or(1.0);
        let color_atlas_w = self
            .atlas_color_texture
            .as_ref()
            .map(|t| t.width() as f32)
            .unwrap_or(1.0);
        let color_atlas_h = self
            .atlas_color_texture
            .as_ref()
            .map(|t| t.height() as f32)
            .unwrap_or(1.0);
        let (vp_w, vp_h) = self.frame_extent;
        let globals = Globals {
            viewport: [vp_w as f32, vp_h as f32],
            atlas_size: [atlas_w, atlas_h],
            bg: self.bg_param,
            pane_tint: [
                self.base_clear_rgb[0] as f32,
                self.base_clear_rgb[1] as f32,
                self.base_clear_rgb[2] as f32,
                opacity,
            ],
            pane_offset_color_atlas: [offset[0], offset[1], color_atlas_w, color_atlas_h],
        };
        let globals_offset = self.frame_globals.len() as u32;
        let g_bytes = cast_slice(std::slice::from_ref(&globals));
        self.frame_globals.extend_from_slice(g_bytes);
        let globals_stride = self.shared_pipeline.globals_stride;
        if globals_stride > g_bytes.len() {
            self.frame_globals
                .resize(globals_offset as usize + globals_stride, 0);
        }
        let start = self.frame_instances.len() as u32;
        self.frame_instances.extend_from_slice(instances);
        let end = self.frame_instances.len() as u32;
        self.frame_cell_draws += 1;
        self.frame_draws.push(FrameCmd::Cells(PendingDraw {
            bind_group,
            _shared_textures: self.active_shared_textures.clone(),
            globals_offset,
            instances: start..end,
            scissor,
        }));
    }

    /// Evict least-recently-used GPU inline image textures until `new_bytes` fits inside
    /// `MAX_GPU_IMAGE_BYTES`.
    fn evict_image_cache_for(&mut self, new_bytes: usize) {
        while self.image_cache_bytes.saturating_add(new_bytes) > MAX_GPU_IMAGE_BYTES {
            let Some((&victim, _)) = self
                .image_cache
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
            else {
                break;
            };
            if let Some(old) = self.image_cache.remove(&victim) {
                self.image_cache_bytes = self.image_cache_bytes.saturating_sub(old.bytes);
            }
        }
    }

    /// Drop all cached GPU image textures owned by a closed pane.
    pub fn release_pane_images(&mut self, pane_id: u64) {
        let mut freed = 0usize;
        self.image_cache.retain(|&(pid, _), entry| {
            if pid == pane_id {
                freed = freed.saturating_add(entry.bytes);
                false
            } else {
                true
            }
        });
        self.image_cache_bytes = self.image_cache_bytes.saturating_sub(freed);
    }

    /// Current cached GPU inline image count & byte footprint (diagnostics / tests).
    pub fn image_cache_stats(&self) -> (usize, usize) {
        (self.image_cache.len(), self.image_cache_bytes)
    }

    /// Upload (on cache miss or revision bump) and enqueue a Kitty Graphics / Sixel image quad
    /// in the current frame's single RenderPass (#199 Part 2).
    ///
    /// `dest_px = [x, y, w, h]` in physical pixels; clipped to `scissor` and faded with `opacity`
    /// identically to cell batches.
    pub fn draw_stored_image(
        &mut self,
        pane_id: u64,
        stored: &mica_core::protocol::graphics::StoredImage,
        dest_px: [f32; 4],
        scissor: Option<(u32, u32, u32, u32)>,
        opacity: f32,
    ) {
        if self.frame.is_none() || dest_px[2] <= 0.0 || dest_px[3] <= 0.0 {
            return;
        }
        if self.frame_image_draws >= IMAGE_UNIFORM_SLOTS {
            self.flush_pending_draws();
        }
        let key = (pane_id, stored.id);
        self.image_cache_tick = self.image_cache_tick.wrapping_add(1);
        let tick = self.image_cache_tick;

        let cache_hit = self
            .image_cache
            .get(&key)
            .is_some_and(|entry| entry.revision == stored.revision);

        if !cache_hit {
            if let Some(old) = self.image_cache.remove(&key) {
                self.image_cache_bytes = self.image_cache_bytes.saturating_sub(old.bytes);
            }
            let max_dim = self.device.limits().max_texture_dimension_2d;
            let (width, height, rgba_buf): (u32, u32, std::borrow::Cow<'_, [u8]>) =
                match &stored.payload {
                    mica_core::protocol::graphics::ImagePayload::Rgba8(px) => {
                        (stored.width, stored.height, std::borrow::Cow::Borrowed(px))
                    }
                    mica_core::protocol::graphics::ImagePayload::Png(png_bytes) => {
                        let mut reader = image::ImageReader::with_format(
                            std::io::Cursor::new(png_bytes),
                            image::ImageFormat::Png,
                        );
                        let mut limits = image::Limits::default();
                        limits.max_image_width = Some(max_dim);
                        limits.max_image_height = Some(max_dim);
                        limits.max_alloc = Some(MAX_GPU_IMAGE_BYTES as u64);
                        reader.limits(limits);
                        let Ok(decoded) = reader.decode() else {
                            return;
                        };
                        let rgba = decoded.to_rgba8();
                        (
                            rgba.width(),
                            rgba.height(),
                            std::borrow::Cow::Owned(rgba.into_raw()),
                        )
                    }
                };
            let rgba_slice: &[u8] = &rgba_buf;
            if width == 0 || height == 0 || width > max_dim || height > max_dim {
                return;
            }
            let Some(expected_bytes) = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
            else {
                return;
            };
            if rgba_slice.len() != expected_bytes || expected_bytes > MAX_GPU_IMAGE_BYTES {
                return;
            }
            self.evict_image_cache_for(expected_bytes);
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("inline terminal image"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            {
                let _shared_q = self
                    .queue_gate
                    .as_ref()
                    .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
                self.queue.write_texture(
                    texture.as_image_copy(),
                    rgba_slice,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("inline image bg"),
                layout: &self.shared_pipeline.image_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.image_uniform_buf,
                            offset: 0,
                            size: std::num::NonZeroU64::new(
                                std::mem::size_of::<ImageUniforms>() as u64
                            ),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(
                            &self.shared_pipeline.image_sampler,
                        ),
                    },
                ],
            });
            self.image_cache_bytes = self.image_cache_bytes.saturating_add(expected_bytes);
            self.image_cache.insert(
                key,
                CachedGpuImage {
                    revision: stored.revision,
                    texture,
                    bind_group,
                    bytes: expected_bytes,
                    touched: tick,
                },
            );
        }

        let Some(entry) = self.image_cache.get_mut(&key) else {
            return;
        };
        entry.touched = tick;
        let bind_group = entry.bind_group.clone();
        let texture = entry.texture.clone();

        let (vp_w, vp_h) = self.frame_extent;
        let uniforms = ImageUniforms {
            rect: dest_px,
            viewport_opacity: [vp_w.max(1) as f32, vp_h.max(1) as f32, opacity, 0.0],
            fade_rgb: [
                self.base_clear_rgb[0] as f32,
                self.base_clear_rgb[1] as f32,
                self.base_clear_rgb[2] as f32,
                0.0,
            ],
        };
        let uniform_offset = self.frame_image_uniforms.len() as u32;
        let u_bytes = cast_slice(std::slice::from_ref(&uniforms));
        self.frame_image_uniforms.extend_from_slice(u_bytes);
        let stride = self.shared_pipeline.image_uniform_stride;
        if stride > u_bytes.len() {
            self.frame_image_uniforms
                .resize(uniform_offset as usize + stride, 0);
        }
        self.frame_image_draws += 1;
        self.frame_draws.push(FrameCmd::Image(PendingImageDraw {
            bind_group,
            _texture: texture,
            uniform_offset,
            scissor,
        }));
    }

    /// 把已攒批的 draws(cells + 内联图像)一次性上传并合并进单次 RenderPass + queue.submit。
    fn flush_pending_draws(&mut self) {
        if self.frame.is_none() || self.frame_draws.is_empty() {
            return;
        }
        let (vp_w, vp_h) = self.frame_extent;
        let _shared_q = self
            .queue_gate
            .as_ref()
            .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
        if !self.frame_globals.is_empty() {
            self.queue
                .write_buffer(&self.globals_buf, 0, &self.frame_globals);
        }
        if !self.frame_image_uniforms.is_empty() {
            self.queue
                .write_buffer(&self.image_uniform_buf, 0, &self.frame_image_uniforms);
        }
        if !self.frame_instances.is_empty() {
            let bytes = cast_slice(&self.frame_instances);
            if bytes.len() > self.instance_capacity * std::mem::size_of::<CellInstance>() {
                let new_capacity = self.frame_instances.len().max(self.instance_capacity * 2);
                self.instance_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("instances"),
                    size: (new_capacity * std::mem::size_of::<CellInstance>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.instance_capacity = new_capacity;
            }
            self.queue.write_buffer(&self.instance_buf, 0, bytes);
        }
        let cleared = self.frame.as_ref().map(|f| f.cleared).unwrap_or(false);
        let load = if cleared {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(self.clear_color)
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        {
            let view = self.frame.as_ref().map(|f| &f.view).unwrap();
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cells"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            #[derive(Clone, Copy, PartialEq, Eq)]
            enum ActivePipe {
                None,
                Cells,
                Image,
            }
            let mut active_pipe = ActivePipe::None;
            for cmd in &self.frame_draws {
                let scissor = match cmd {
                    FrameCmd::Cells(d) => d.scissor,
                    FrameCmd::Image(d) => d.scissor,
                };
                if let Some((sx, sy, sw, sh)) = scissor {
                    let x = sx.min(vp_w.saturating_sub(1));
                    let y = sy.min(vp_h.saturating_sub(1));
                    let w = sw.min(vp_w - x);
                    let h = sh.min(vp_h - y);
                    if w > 0 && h > 0 {
                        pass.set_scissor_rect(x, y, w, h);
                    } else {
                        continue;
                    }
                } else if vp_w > 0 && vp_h > 0 {
                    pass.set_scissor_rect(0, 0, vp_w, vp_h);
                }
                match cmd {
                    FrameCmd::Cells(draw) => {
                        if active_pipe != ActivePipe::Cells {
                            pass.set_pipeline(&self.shared_pipeline.pipeline);
                            pass.set_vertex_buffer(0, self.instance_buf.slice(..));
                            active_pipe = ActivePipe::Cells;
                        }
                        pass.set_bind_group(0, &draw.bind_group, &[draw.globals_offset]);
                        if !draw.instances.is_empty() {
                            pass.draw(0..6, draw.instances.clone());
                        }
                    }
                    FrameCmd::Image(draw) => {
                        if active_pipe != ActivePipe::Image {
                            pass.set_pipeline(&self.shared_pipeline.image_pipeline);
                            active_pipe = ActivePipe::Image;
                        }
                        pass.set_bind_group(0, &draw.bind_group, &[draw.uniform_offset]);
                        pass.draw(0..6, 0..1);
                    }
                }
            }
        }
        self.queue.submit([encoder.finish()]);
        if let Some(f) = self.frame.as_mut() {
            f.cleared = true;
        }
        self.frame_globals.clear();
        self.frame_instances.clear();
        self.frame_image_uniforms.clear();
        self.frame_cell_draws = 0;
        self.frame_image_draws = 0;
        self.frame_draws.clear();
    }

    /// 结束一帧:先冲刷全部合批 draws;全空帧也要保证清屏(否则呈现陈旧内容),随后呈现。
    pub fn end_frame(&mut self) {
        self.flush_pending_draws();
        let Some(mut target) = self.frame.take() else {
            return;
        };
        if !target.cleared {
            let _shared_q = self
                .queue_gate
                .as_ref()
                .map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("frame clear"),
                });
            {
                let _ = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("clear only"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target.view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(self.clear_color),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            self.queue.submit([encoder.finish()]);
        }
        if let Some(frame) = target.present.take() {
            // wgpu 30:present 移到了 Queue 上。present 必须在 queue_gate 的
            // 读锁**之外**执行:VSync 阻塞可能持续整个刷新间隔,持读锁期间
            // 兄弟窗口的 `SharedGpu::configure_surface`(写锁)会被拖住,
            // 表现为多窗口下 resize/重建卡顿。本窗口的命令已在上方 submit
            // 完毕,present 自身不产生需要与 configure 互斥的新提交。
            self.queue.present(frame);
        }
    }
}

/// shader 的颜色路径不做 gamma 转换,surface 格式不得为 sRGB 变体
/// (否则硬件二次编码,深色背景被洗浅、全色偏色)。
fn is_srgb(format: wgpu::TextureFormat) -> bool {
    format.is_srgb()
}

#[cfg(test)]
mod tests {
    use super::{GpuContext, Renderer, bg_clear_color, is_srgb};
    use crate::font::atlas::{GlyphAtlas, GlyphBitmap};
    use crate::frame::CellInstance;
    use mica_core::config::palette::Palette;
    use wgpu::TextureFormat;

    #[test]
    fn retiring_context_count_is_bounded_until_completion() {
        use crate::font::atlas::ByteBudget;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(ctx) = pollster::block_on(super::create_context(&instance, None)) else {
            eprintln!("no GPU adapter; retirement resource regression skipped");
            return;
        };
        let slots = ByteBudget::new(1);
        let done = Arc::new(AtomicBool::new(false));
        // Keep a real retirement job incomplete: new Renderers must not grow
        // a queue of device clones while an earlier GPU remains unresponsive.
        super::pump_retirement(super::PendingRetirement {
            device: ctx.device.clone(),
            done: done.clone(),
            _slot: slots.reserve(1).unwrap(),
        });
        let rejected = Renderer::with_resource_budgets(
            &ctx,
            TextureFormat::Rgba8Unorm,
            ByteBudget::new(1024 * 1024),
            1024 * 1024,
            slots.clone(),
        )
        .is_err();
        done.store(true, Ordering::Release);
        wait_quota(&ctx.device, &slots, 0);
        assert!(
            rejected,
            "active + retiring contexts must share the same capacity"
        );

        let mut renderer = Renderer::with_resource_budgets(
            &ctx,
            TextureFormat::Rgba8Unorm,
            ByteBudget::new(1024 * 1024),
            1024 * 1024,
            slots.clone(),
        )
        .unwrap();
        assert_eq!(slots.used(), 1, "released quota must permit a new renderer");
        renderer.release_atlas_resources();
        std::mem::forget(renderer); // same driver-shell workaround as Win32 close
        wait_quota(&ctx.device, &slots, 0);
    }

    #[test]
    fn detects_srgb_swapchain_variants() {
        assert!(is_srgb(TextureFormat::Bgra8UnormSrgb));
        assert!(is_srgb(TextureFormat::Rgba8UnormSrgb));
        assert!(!is_srgb(TextureFormat::Bgra8Unorm));
        assert!(!is_srgb(TextureFormat::Rgba8Unorm));
    }

    /// 清屏色数学(u8/255)随 palette.bg 走——换肤后边缘残余像素同色。
    #[test]
    fn clear_color_follows_palette_bg() {
        let c = bg_clear_color(&Palette::DEFAULT);
        assert_eq!(c.r, f64::from(0x28) / 255.0);
        assert_eq!(c.g, f64::from(0x2c) / 255.0);
        assert_eq!(c.b, f64::from(0x34) / 255.0);
        assert_eq!(c.a, 1.0);
        let mut p = Palette::DEFAULT;
        p.apply_pair("background", "#abcdef").unwrap();
        let c = bg_clear_color(&p);
        assert_eq!(c.r, f64::from(0xab) / 255.0);
        assert_eq!(c.g, f64::from(0xcd) / 255.0);
        assert_eq!(c.b, f64::from(0xef) / 255.0);
    }

    fn wait_quota(device: &wgpu::Device, budget: &crate::font::atlas::ByteBudget, expected: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while budget.used() != expected && std::time::Instant::now() < deadline {
            device.poll(wgpu::PollType::Poll).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(budget.used(), expected, "GPU retirement callback quota");
    }

    fn read_pixels(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::Texture,
        size: wgpu::Extent3d,
    ) -> Vec<u8> {
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (256 * 64 * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("copy"),
        });
        enc.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256 * 4),
                    rows_per_image: Some(64),
                },
            },
            size,
        );
        queue.submit([enc.finish()]);
        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            tx.send(r).unwrap();
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
        rx.recv().unwrap().expect("map");
        let data = slice.get_mapped_range().expect("map range").to_vec();
        buf.unmap();
        data
    }

    fn read_r8_pixels(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::Texture,
        size: wgpu::Extent3d,
    ) -> Vec<u8> {
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback-r8"),
            size: (256 * 64) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("copy-r8"),
        });
        enc.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(64),
                },
            },
            size,
        );
        queue.submit([enc.finish()]);
        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            tx.send(r).unwrap();
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
        rx.recv().unwrap().expect("map");
        let data = slice.get_mapped_range().expect("map range").to_vec();
        buf.unmap();
        data
    }

    /// P2-3 回归:窄脏矩形走紧步长暂存上传,纹素必须逐位落位——
    /// 步长算错会整行错位/垃圾。A 字形经全幅首传(整宽直传路径),
    /// B 字形经窄脏矩形(紧步长路径),双路径同帧回读校验。
    #[test]
    fn dirty_rect_tight_stride_upload_lands_exact_texels() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            return; // 无适配器(headless/CI 限制):跳过,不当作失败
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-render-tight-stride-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .expect("test device");
        let ctx = GpuContext {
            adapter,
            device: device.clone(),
            queue: queue.clone(),
        };
        let mut renderer = Renderer::new(&ctx, TextureFormat::Bgra8Unorm).unwrap();
        let mut atlas = GlyphAtlas::new(256, 64);
        let a = atlas.insert(&GlyphBitmap::from_coverage(8, 8, vec![200; 64]));
        renderer.set_atlas(&atlas); // 首传:revision 0 → 全幅(整宽直传)
        let b = atlas.insert(&GlyphBitmap::from_coverage(8, 8, vec![90; 64]));
        assert_ne!((b.u, b.v), (a.u, a.v), "两字形须落不同槽");
        assert_eq!(renderer.atlas_stats().uploads, 1);
        renderer.set_atlas(&atlas); // 窄脏矩形(w=8 ≠ 256)→ 紧步长暂存路径
        assert_eq!(renderer.atlas_stats().uploads, 2);
        let tex = renderer.atlas_texture.clone().expect("atlas bound");
        let data = read_r8_pixels(
            &device,
            &queue,
            &tex,
            wgpu::Extent3d {
                width: 256,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        let alpha = |x: u32, y: u32| data[(y * 256 + x) as usize];
        for y in 0..8u32 {
            for x in 0..8u32 {
                assert_eq!(alpha(a.u + x, a.v + y), 200, "字形 A(全幅直传)");
                assert_eq!(alpha(b.u + x, b.v + y), 90, "字形 B(紧步长暂存)");
            }
        }
    }

    /// T05 分屏图集归属的像素级回归:左右两批各绑自己的图集(相同 UV
    /// 槽、不同颜色),离屏渲染后回读——左半必须红(A 图集)、右半必须
    /// 蓝(B 图集)。修前形态(全部实例只绑焦点 pane 图集一次绘制)在
    /// 本测试的等价路径是"两批都绑 A":右半会呈红色,断言失败。
    #[test]
    fn split_batches_bind_own_atlas_pixels() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(windows) {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::all()
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            return; // 无适配器:跳过,不当作失败(与既有设备测试同哲学)
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-render-split-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .expect("test device");
        let ctx = GpuContext {
            adapter,
            device: device.clone(),
            queue: queue.clone(),
        };
        let mut renderer = Renderer::new(&ctx, TextureFormat::Bgra8Unorm).unwrap();

        // 两个全新图集,首个彩色插入位相同 → 相同 UV 槽;A 红 B 蓝
        let mk_color_atlas = |rgb: [u8; 3]| {
            let mut a = GlyphAtlas::new(256, 256);
            let px: Vec<u8> = (0..8 * 12)
                .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
                .collect();
            let rect = a.insert_color(8, 12, &px).expect("color slot");
            (a, rect)
        };
        let (atlas_a, rect_a) = mk_color_atlas([255, 0, 0]);
        let (atlas_b, rect_b) = mk_color_atlas([0, 0, 255]);
        assert_eq!(
            (rect_a.u, rect_a.v),
            (rect_b.u, rect_b.v),
            "两图集同槽(等价 UV)"
        );

        let quad = |x: f32, rect: crate::font::atlas::Rect, color: bool| {
            CellInstance::glyph(
                x,
                26.0,
                8.0,
                12.0,
                [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
                CellInstance::pack_rgb([255, 255, 255]),
                0,
                color,
            )
        };

        // 离屏目标 256×64
        let size = wgpu::Extent3d {
            width: 256,
            height: 64,
            depth_or_array_layers: 1,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());

        // 批 1:绑 A,scissor 左半;批 2:绑 B,scissor 右半
        renderer.set_atlas(&atlas_a);
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch(&[quad(12.0, rect_a, true)], Some((0, 0, 128, 64)));
        renderer.set_atlas(&atlas_b);
        renderer.draw_batch(&[quad(140.0, rect_b, true)], Some((128, 0, 128, 64)));
        renderer.end_frame();

        let data = read_pixels(&device, &queue, &target, size);

        let px = |x: usize, y: usize| (data[(y * 256 + x) * 4], data[(y * 256 + x) * 4 + 2]); // (B, R)
        // 左半字形中心:红(B≈0, R≈255)
        let (lb, lr) = px(16, 32);
        assert!(
            lb < 32 && lr > 223,
            "左半必须是 A 图集的红色,得 B={lb} R={lr}"
        );
        // 右半字形中心:蓝(B≈255, R≈0)——修前错绑焦点图集时这里是红
        let (rb, rr) = px(144, 32);
        assert!(
            rb > 223 && rr < 32,
            "右半必须是 B 图集的蓝色,得 B={rb} R={rr}"
        );

        let mut translucent = GlyphAtlas::new(256, 256);
        let mono_rect = translucent.insert(&GlyphBitmap::from_coverage(8, 12, vec![128; 8 * 12]));
        let color_px: Vec<u8> = (0..8 * 12).flat_map(|_| [255, 255, 255, 128]).collect();
        let color_rect = translucent
            .insert_color(8, 12, &color_px)
            .expect("color slot");
        let color_quad = quad(32.0, color_rect, true);
        renderer.set_atlas(&translucent);
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch(&[quad(12.0, mono_rect, false), color_quad], None);
        renderer.end_frame();
        let blended = read_pixels(&device, &queue, &target, size);
        let red = |x: usize| blended[(32 * 256 + x) * 4 + 2];
        assert!(
            red(16).abs_diff(188) <= 1,
            "grayscale blends in linear light"
        );
        assert!(
            red(36).abs_diff(128) <= 1,
            "colored glyph keeps native blend"
        );

        let path = std::env::temp_dir().join(format!("mica-wallpaper-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 255, 255]))
            .save(&path)
            .unwrap();
        let wallpaper = renderer.set_background_image(Some(&path), 1.0);
        std::fs::remove_file(&path).unwrap();
        wallpaper.unwrap();
        let green = CellInstance::pack_rgb([0, 255, 0]);
        let solid = |x| CellInstance::solid(x, 26.0, 8.0, 12.0, green, green);
        let mut terminal_bg = solid(12.0);
        terminal_bg.fg |= u32::from(crate::frame::INST_FLAG_BG_IMAGE) << 24;
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch(&[terminal_bg, solid(32.0)], None);
        renderer.draw_batch(&[solid(52.0)], None);
        renderer.end_frame();
        let pixels = read_pixels(&device, &queue, &target, size);
        let pixel = |x: usize| &pixels[(32 * 256 + x) * 4..(32 * 256 + x + 1) * 4];
        assert_eq!(pixel(16), [255, 0, 255, 255], "terminal cell samples image");
        assert_eq!(pixel(36), [0, 255, 0, 255], "pane rule keeps its fill");
        assert_eq!(pixel(56), [0, 255, 0, 255], "UI overlay keeps its fill");

        let p = Palette::DEFAULT;
        renderer.set_clear_color(&p);
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch_with_opacity(&[terminal_bg, color_quad], None, 0.0);
        renderer.draw_batch(&[solid(52.0)], None);
        renderer.end_frame();
        let faded = read_pixels(&device, &queue, &target, size);
        let pixel = |x: usize| &faded[(32 * 256 + x) * 4..(32 * 256 + x + 1) * 4];
        assert_eq!(pixel(16), [p.bg.b, p.bg.g, p.bg.r, 255], "wallpaper fades");
        assert_eq!(
            pixel(36),
            [p.bg.b, p.bg.g, p.bg.r, 255],
            "colored ink fades"
        );
        assert_eq!(pixel(56), [0, 255, 0, 255], "overlay stays opaque");
        renderer.set_background_image(None, 0.0).unwrap();

        // A pixel-aligned 1:1 glyph must reproduce texels, not resample an
        // inset/shrunken UV domain. Alternating opaque/clear columns reveal blur.
        let mut strokes = GlyphAtlas::new(256, 256);
        let coverage: Vec<u8> = (0..12)
            .flat_map(|_| (0..8).map(|x| if x % 2 == 0 { 255 } else { 0 }))
            .collect();
        let rect = strokes.insert(&GlyphBitmap::from_coverage(8, 12, coverage));
        renderer.set_atlas(&strokes);
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch(&[quad(12.0, rect, false)], None);
        renderer.end_frame();
        let exact = read_pixels(&device, &queue, &target, size);
        for x in 0..8usize {
            let value = exact[(32 * 256 + 12 + x) * 4];
            assert!(
                if x % 2 == 0 { value > 250 } else { value < 5 },
                "1:1 column {x} was blurred to {value}"
            );
        }
        // Keep the original seam protection for non-integer/scaled sprite
        // geometry. Adjacent solid tiles must never sample transparent gutters.
        let tiles: Vec<_> = (0..16)
            .map(|i| {
                let mut tile = quad(12.25 + i as f32 * 7.75, rect_a, true);
                tile.size[0] = 7.75;
                tile
            })
            .collect();
        renderer.set_atlas(&atlas_a);
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_batch(&tiles, None);
        renderer.end_frame();
        let solid = read_pixels(&device, &queue, &target, size);
        for x in 12..136usize {
            let index = (32 * 256 + x) * 4;
            assert!(
                solid[index] < 5 && solid[index + 2] > 250,
                "fractional sprite seam at {x}"
            );
        }

        // Mono-only atlases for R8 VRAM budget tests (256x256 R8 = 65536 bytes each;
        // 1x1 R8 fallback = 1 byte).
        let mut mono_a = GlyphAtlas::new(256, 256);
        let mono_rect_a = mono_a.insert(&GlyphBitmap::from_coverage(8, 12, vec![255; 8 * 12]));
        let mut mono_b = GlyphAtlas::new(256, 256);
        mono_b.insert(&GlyphBitmap::from_coverage(8, 12, vec![200; 8 * 12]));

        // A saturated process still renders ordinary backgrounds and a visible
        // replacement in *green* foreground (magenta*green used to turn black).
        let quota = crate::font::atlas::ByteBudget::new(1);
        let mut limited = Renderer::with_atlas_budgets(
            &ctx,
            TextureFormat::Bgra8Unorm,
            quota.clone(),
            1024 * 1024,
        )
        .unwrap();
        limited.set_atlas(&mono_a);
        assert!(limited.atlas_degraded);
        let background = CellInstance::solid(0.0, 0.0, 256.0, 64.0, 0, 0);
        let foreground = CellInstance::glyph(
            12.0,
            26.0,
            8.0,
            12.0,
            [
                mono_rect_a.u as f32,
                mono_rect_a.v as f32,
                mono_rect_a.w as f32,
                mono_rect_a.h as f32,
            ],
            CellInstance::pack_rgb([0, 255, 0]),
            0,
            false,
        );
        limited.begin_frame_offscreen(&view, (256, 64));
        limited.draw_batch(&[background, foreground], None);
        limited.end_frame();
        let fallback = read_pixels(&device, &queue, &target, size);
        let center = (32 * 256 + 16) * 4;
        assert_eq!(
            &fallback[center..center + 3],
            &[0, 255, 0],
            "fallback glyph must remain visible in green"
        );
        let blank = (32 * 256 + 100) * 4;
        assert_eq!(
            &fallback[blank..blank + 3],
            &[0, 0, 0],
            "blank background must not sample fallback ink"
        );
        assert_eq!(quota.used(), 1);
        limited.release_atlas_resources();
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        wait_quota(&device, &quota, 0);

        // Two windows share a hard logical resource budget, including fallback.
        let quota = crate::font::atlas::ByteBudget::new(256 * 256 + 2);
        let mut owner = Renderer::with_atlas_budgets(
            &ctx,
            TextureFormat::Bgra8Unorm,
            quota.clone(),
            1024 * 1024,
        )
        .unwrap();
        let mut peer = Renderer::with_atlas_budgets(
            &ctx,
            TextureFormat::Bgra8Unorm,
            quota.clone(),
            1024 * 1024,
        )
        .unwrap();
        owner.set_atlas(&mono_a);
        peer.set_atlas(&mono_b);
        assert!(peer.atlas_degraded);
        owner.release_atlas_resources();
        wait_quota(&device, &quota, 1);
        peer.set_atlas(&mono_b);
        assert!(
            !peer.atlas_degraded,
            "unchanged revision retries after another window closes"
        );
        assert!(quota.used() <= 256 * 256 + 2);
        peer.release_atlas_resources();
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        wait_quota(&device, &quota, 0);

        // A single-window LRU repeatedly fills/evicts without escaping either
        // live or in-flight quota; retired leases remain counted until completion.
        let quota = crate::font::atlas::ByteBudget::new(2 * 256 * 256 + 1);
        let mut lru = Renderer::with_atlas_budgets(
            &ctx,
            TextureFormat::Bgra8Unorm,
            quota.clone(),
            256 * 256 + 1,
        )
        .unwrap();
        for _ in 0..10 {
            for atlas in [&mono_a, &mono_b] {
                lru.set_atlas(atlas);
                device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                lru.set_atlas(atlas);
                assert!(!lru.atlas_degraded);
                assert!(lru.atlas_owned_bytes() <= 256 * 256 + 1);
                assert!(quota.used() <= 2 * 256 * 256 + 1);
            }
        }
        lru.release_atlas_resources();
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        wait_quota(&device, &quota, 0);
    }

    /// 无 GPU 也可跑的纯逻辑测试之外的设备冒烟:cells.wgsl 的 naga 校验、
    /// 顶点布局 vs shader location 的一致性、set_atlas 的上传合法性,都要
    /// 真适配器才能验证(wgpu 的校验错误在这里 panic)。无适配器的环境跳过。
    #[test]
    fn pipeline_and_atlas_upload_validate_on_device() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            return; // 无适配器(headless/CI 限制):跳过,不当作失败
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-render-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .expect("test device");
        let ctx = GpuContext {
            adapter,
            device: device.clone(),
            queue: queue.clone(),
        };
        // 非面格式(测试无 surface),非 sRGB 满足构造断言;
        // 管线创建会校验 shader 与 32B 顶点布局的一致性
        let mut renderer = Renderer::new(&ctx, TextureFormat::Bgra8Unorm).unwrap();
        // 256 对齐宽度的图集:set_atlas 走完整纹理创建+直传路径
        let mut atlas = GlyphAtlas::new(256, 256);
        let bmp = GlyphBitmap::from_coverage(8, 12, vec![255; (8 * 12) as usize]);
        let rect = atlas.insert(&bmp);
        assert!(rect.u + rect.w <= atlas.width());
        renderer.set_atlas(&atlas);
        assert_eq!(renderer.atlas_uploads, 1);
        // 重复调用同一图集:无条件路径也必须正常(门控职责在 app 层)
        renderer.set_atlas(&atlas);
        assert_eq!(
            renderer.atlas_uploads, 1,
            "same identity and revision needs no upload"
        );
        // 撞车回归锁(1.0.10 二段修复):两份内容不同、revision 计数相同
        // 的图集——旧的内门按数值相等早退,第二份静默漏传=切标签乱码
        // 的机制本体。现在必须两次都真实上传。
        let mut other = GlyphAtlas::new(256, 256);
        let other_bmp = GlyphBitmap::from_coverage(10, 10, vec![90; 10 * 10]);
        other.insert(&other_bmp);
        assert_eq!(
            other.revision(),
            atlas.revision(),
            "前提:两图集 revision 计数此刻相同"
        );
        renderer.set_atlas(&other);
        renderer.set_atlas(&atlas);
        assert_eq!(
            renderer.atlas_uploads, 2,
            "different identities upload once each"
        );
        // C1 回归锁:普通插入(不触发 grow)version 不动但 revision 递增,
        // 调用方据此触发 set_atlas——本函数无条件消费,永不漏传
        let plain = GlyphBitmap::from_coverage(6, 9, vec![200; (6 * 9) as usize]);
        let before_plain = renderer.atlas_stats();
        atlas.insert(&plain);
        assert_eq!(atlas.version(), 0, "此插入不应触发 grow");
        renderer.set_atlas(&atlas);
        // 直接读私有字段:诊断值随最近一次上传更新
        assert_eq!(renderer.atlas_revision, atlas.revision());
        assert_eq!(renderer.atlas_uploads, 3);
        assert_eq!(
            renderer.atlas_stats().upload_bytes - before_plain.upload_bytes,
            6 * 9
        );
        assert_eq!(
            renderer.atlas_stats().texture_creations,
            before_plain.texture_creations
        );
        // 高 250 的字形在剩余空间放不下 → 页追加(高度 +256,条目原位);
        // set_atlas 走"重建纹理+重传"路径(页追加式,version 恒 0)
        let big = GlyphBitmap::from_coverage(8, 250, vec![128; (8 * 250) as usize]);
        let before_ver = atlas.version();
        atlas.insert(&big);
        assert_eq!(atlas.version(), before_ver, "页追加式无重排信号");
        assert!(atlas.height() > 256, "高度追加");
        let before_growth = renderer.atlas_stats();
        renderer.set_atlas(&atlas);
        assert_eq!(
            renderer.atlas_stats().texture_creations,
            before_growth.texture_creations + 1
        );
        assert_eq!(
            renderer.atlas_stats().upload_bytes - before_growth.upload_bytes,
            8 * 250,
            "growth copies old GPU image; only new glyph pixels cross the CPU/GPU boundary"
        );
        let warm = renderer.atlas_stats();
        for _ in 0..20 {
            renderer.set_atlas(&other);
            renderer.set_atlas(&atlas);
        }
        assert_eq!(
            renderer.atlas_stats().texture_creations,
            warm.texture_creations
        );
        assert_eq!(renderer.atlas_stats().upload_bytes, warm.upload_bytes);
        assert_eq!(
            renderer.atlas_stats().bind_group_creations,
            warm.bind_group_creations
        );
        eprintln!(
            "atlas GPU probe: stats={:?}, owned={} bytes; plain 6x9=54 R8 upload bytes, growth 8x250=2000 R8 bytes, 40 alternating binds=0 bytes/0 allocations",
            renderer.atlas_stats(),
            renderer.atlas_owned_bytes()
        );
        // Swap the same atlas through a different renderer/device-consumer.
        let mut second = Renderer::new(&ctx, TextureFormat::Bgra8Unorm).unwrap();
        second.set_atlas(&atlas);
        let before_second = second.atlas_stats();
        let tiny = GlyphBitmap::from_coverage(2, 2, vec![255; 4]);
        atlas.insert(&tiny);
        renderer.set_atlas(&atlas);
        second.set_atlas(&atlas);
        assert_eq!(
            second.atlas_stats().upload_bytes - before_second.upload_bytes,
            4,
            "dirty state commits independently for each renderer"
        );
        // 换肤路径:构造后的 set_clear_color 更新内部清屏色(读私有字段验证)
        let mut themed = Palette::DEFAULT;
        themed.apply_pair("background", "#abcdef").unwrap();
        renderer.set_clear_color(&themed);
        assert_eq!(renderer.clear_color, bg_clear_color(&themed));
    }

    /// #187 多窗口共享单 `wgpu::Instance` / `Device` / `RenderPipeline` 与 `SharedAtlasPool`:
    /// 两个共享 Renderer 只编译一次管线;图集在 A 上传后,B 直接复用 GPU 纹理(零纹理创建、零上传);
    /// 关闭 A 后 B 仍可正常渲染;彻底释放图集并关闭 B 后共享显存池精确归零。
    #[test]
    fn shared_gpu_reuses_device_pipeline_and_atlas_pool_across_renderers() {
        use super::SharedGpu;
        use crate::font::atlas::ByteBudget;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(windows) {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::all()
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let Ok(ctx) = pollster::block_on(super::create_context(&instance, None)) else {
            return;
        };
        let budget = ByteBudget::new(4 * 1024 * 1024);
        let shared = SharedGpu::with_atlas_budget(instance, ctx.clone(), budget.clone());

        let mut win_a = Renderer::new_shared(&shared, TextureFormat::Bgra8Unorm).unwrap();
        let mut win_b = Renderer::new_shared(&shared, TextureFormat::Bgra8Unorm).unwrap();
        assert_eq!(
            shared.pipeline_count(),
            1,
            "two renderers with same format must share a single compiled RenderPipeline"
        );

        let mut atlas = GlyphAtlas::new(256, 256);
        let rect = atlas.insert(&GlyphBitmap::from_coverage(8, 12, vec![255; 8 * 12]));

        win_a.set_atlas(&atlas);
        assert_eq!(shared.shared_atlas_count(), 1);
        assert_eq!(win_a.atlas_stats().texture_creations, 1);
        assert_eq!(win_a.atlas_stats().uploads, 1);

        // Window B binds the exact same atlas: zero texture creations, zero uploads!
        win_b.set_atlas(&atlas);
        assert_eq!(
            win_b.atlas_stats().texture_creations,
            0,
            "second window must reuse GPU texture from SharedAtlasPool"
        );
        assert_eq!(
            win_b.atlas_stats().uploads,
            0,
            "second window must not re-upload already synced atlas"
        );
        assert_eq!(win_b.atlas_stats().cache_hits, 1);

        // Render offscreen on both windows using the shared atlas and verify pixels.
        let size = wgpu::Extent3d {
            width: 256,
            height: 64,
            depth_or_array_layers: 1,
        };
        let mk_target = || {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("shared-gpu-offscreen"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let target_a = mk_target();
        let target_b = mk_target();
        let view_a = target_a.create_view(&wgpu::TextureViewDescriptor::default());
        let view_b = target_b.create_view(&wgpu::TextureViewDescriptor::default());
        let glyph = CellInstance::glyph(
            12.0,
            26.0,
            8.0,
            12.0,
            [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            CellInstance::pack_rgb([0, 255, 0]),
            0,
            false,
        );

        win_a.begin_frame_offscreen(&view_a, (256, 64));
        win_a.draw_batch(&[glyph], None);
        win_a.end_frame();

        // Release window A while window B is still alive: shared atlas stays intact!
        win_a.release_atlas_resources();
        drop(win_a);
        assert_eq!(
            shared.shared_atlas_count(),
            1,
            "live atlas must remain resident after sibling window closes"
        );

        win_b.begin_frame_offscreen(&view_b, (256, 64));
        win_b.draw_batch(&[glyph], None);
        win_b.end_frame();

        let px_b = read_pixels(&ctx.device, &ctx.queue, &target_b, size);
        let center = (32 * 256 + 16) * 4;
        assert_eq!(
            &px_b[center..center + 3],
            &[0, 255, 0],
            "window B must render cleanly with shared atlas after window A closed"
        );

        // Drop the CPU atlas and release window B: shared pool sweeps to 0 bytes.
        drop(atlas);
        win_b.release_atlas_resources();
        drop(win_b);
        assert_eq!(shared.shared_atlas_count(), 0);
        wait_quota(&ctx.device, &budget, 0);
    }

    /// Inline terminal images (#199 Part 2): verify both raw RGBA8 and PNG payloads
    /// upload, composite at exact pixel coordinates inside a single RenderPass, refresh
    /// on revision bump, and clean up via `release_pane_images`.
    #[test]
    fn inline_image_pass_renders_rgba8_and_png_and_updates_on_revision_bump() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(windows) {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::all()
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let Ok(ctx) = pollster::block_on(super::create_context(&instance, None)) else {
            return;
        };
        let mut renderer = Renderer::new(&ctx, TextureFormat::Bgra8Unorm).unwrap();
        let size = wgpu::Extent3d {
            width: 256,
            height: 64,
            depth_or_array_layers: 1,
        };
        let target = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("inline-image-offscreen"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());

        // 1. Solid red 2x2 RGBA8 image drawn at [8, 8, 16, 16]
        let red = mica_core::protocol::graphics::StoredImage {
            id: 1,
            revision: 1,
            width: 2,
            height: 2,
            payload: mica_core::protocol::graphics::ImagePayload::Rgba8(
                [255u8, 0, 0, 255].repeat(4),
            ),
        };
        // 2. Solid blue 2x2 PNG image drawn at [32, 8, 16, 16]
        let mut png_bytes = Vec::new();
        let mut buf = image::RgbaImage::new(2, 2);
        for px in buf.pixels_mut() {
            *px = image::Rgba([0, 0, 255, 255]);
        }
        buf.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode 2x2 blue png");
        let blue_png = mica_core::protocol::graphics::StoredImage {
            id: 2,
            revision: 1,
            width: 2,
            height: 2,
            payload: mica_core::protocol::graphics::ImagePayload::Png(png_bytes),
        };

        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_stored_image(42, &red, [8.0, 8.0, 16.0, 16.0], None, 1.0);
        renderer.draw_stored_image(42, &blue_png, [32.0, 8.0, 16.0, 16.0], None, 1.0);
        renderer.end_frame();

        let px = read_pixels(&ctx.device, &ctx.queue, &target, size);
        // Bgra8Unorm readback layout is [B, G, R, A] with 256-pixel row stride.
        let p_red = (16 * 256 + 16) * 4;
        assert_eq!(
            &px[p_red..p_red + 3],
            &[0, 0, 255],
            "red RGBA8 pixel in BGRA"
        );
        let p_blue = (16 * 256 + 40) * 4;
        assert_eq!(
            &px[p_blue..p_blue + 3],
            &[255, 0, 0],
            "blue PNG pixel in BGRA"
        );
        assert_eq!(renderer.image_cache_stats().0, 2);

        // Revision bump for same (pane_id=42, image_id=1) replaces texture with green.
        let green = mica_core::protocol::graphics::StoredImage {
            id: 1,
            revision: 2,
            width: 2,
            height: 2,
            payload: mica_core::protocol::graphics::ImagePayload::Rgba8(
                [0u8, 255, 0, 255].repeat(4),
            ),
        };
        renderer.begin_frame_offscreen(&view, (256, 64));
        renderer.draw_stored_image(42, &green, [8.0, 8.0, 16.0, 16.0], None, 1.0);
        renderer.end_frame();
        let px2 = read_pixels(&ctx.device, &ctx.queue, &target, size);
        assert_eq!(
            &px2[p_red..p_red + 3],
            &[0, 255, 0],
            "revision bump must replace cached GPU texture"
        );

        renderer.release_pane_images(42);
        assert_eq!(renderer.image_cache_stats(), (0, 0));
    }
}
