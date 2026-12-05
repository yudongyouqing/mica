//! Export actual DirectWrite + wgpu chrome without opening/focusing a window.
//! cargo run -p mica-render --example titlebar_preview -- output.png --theme "Kanagawa Wave"
#[cfg(not(windows))]
fn main() {
    eprintln!("DirectWrite preview requires Windows");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use mica_core::config::settings::resolve;
    use mica_render::{
        font::dwrite::DwriteRouter,
        frame::{StripExtras, StripMetrics, strip_quads},
        pipeline::{Renderer, create_context},
    };
    let mut args = std::env::args_os().skip(1);
    let output = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("output PNG path required"))?;
    let mut config = "theme = Dracula\nbackground = #0c0c0c".to_owned();
    let mut comparison = false;
    let mut single = false;
    let mut no_highlight = false;
    let mut hover_close = false;
    let mut scale = 1.5;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--theme") => {
                let name = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--theme requires a name"))?;
                config = format!("theme = {}", name.to_string_lossy());
            }
            Some("--comparison") => comparison = true,
            Some("--single") => single = true,
            Some("--no-highlight") => no_highlight = true,
            Some("--hover-close") => hover_close = true,
            Some("--scale") => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--scale requires a number"))?;
                scale = value.to_string_lossy().parse::<f32>()?;
            }
            _ => anyhow::bail!("unknown option: {arg:?}"),
        }
    }
    let mut settings = resolve(&config).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    if no_highlight {
        settings.strip.title_highlight = false;
    }
    let sm = StripMetrics::from_scale_cfg(scale, &settings.strip);
    let families = [
        "Segoe UI",
        "Microsoft YaHei UI",
        "Segoe UI Symbol",
        "Segoe UI Emoji",
        "Segoe Fluent Icons",
    ];
    let router = DwriteRouter::new_ui(
        settings.strip.font_size_pt * scale,
        &families,
        settings.strip.font_weight,
        None,
    )?;
    let (width, height) = if single {
        (1000u32, 80u32)
    } else if comparison {
        (1000u32, 160u32)
    } else {
        (2032u32, 600u32)
    };
    let mut rows = vec![
        (vec![("Mica — yudongyouqing".into(), true)], 1.0),
        (
            vec![
                ("PowerShell 7".into(), false),
                ("构建日志".into(), false),
                ("~/code/mica".into(), true),
                ("ssh · dev-server".into(), false),
                ("docs · configuration".into(), false),
            ],
            1.0,
        ),
        (
            vec![(
                "C:\\Project folder\\项目\\mica\\长目录标题/".repeat(12),
                true,
            )],
            1.0,
        ),
        (vec![("Mica — yudongyouqing".into(), true)], 0.0),
    ];
    if comparison {
        rows = vec![(vec![("Mica — yudongyouqing".into(), true)], 1.0); 2];
    }
    if single {
        rows.truncate(1);
    }
    let mut quads = Vec::new();
    for (index, (titles, focus)) in rows.into_iter().enumerate() {
        let (size, weight) = if comparison && !single && index == 0 {
            (9.5, 400)
        } else {
            (settings.strip.font_size_pt, settings.strip.font_weight)
        };
        let mut row_router =
            DwriteRouter::new_ui(size * scale, &families, weight, Some(router.shared_atlas()))?;
        let mut row_hint = DwriteRouter::new_ui(
            size * scale * 0.875,
            &families,
            weight,
            Some(router.shared_atlas()),
        )?;
        let font = row_router.metrics();
        let titles_view: Vec<(&str, bool)> = titles
            .iter()
            .map(|(s, active)| (s.as_str(), *active))
            .collect();
        let mut row = strip_quads(
            &titles_view,
            &mut row_router,
            &mut row_hint,
            &font,
            &settings.palette,
            &sm,
            StripExtras {
                hover: mica_render::frame::StripHover {
                    tab: hover_close
                        .then(|| titles.iter().position(|(_, active)| *active))
                        .flatten(),
                    caption: hover_close.then_some(mica_render::frame::CaptionBtn::Close),
                    ..Default::default()
                },
                tab_shortcuts: (1..=titles.len()).map(|i| Some(format!("⌃⇧{i}"))).collect(),
                caption_x: Some(width as f32 - 3.0 * sm.caption_w),
                focus,
                ..Default::default()
            },
        );
        for quad in &mut row {
            quad.pos_uv[1] += index as f32 * if comparison { 80.0 } else { 150.0 };
        }
        quads.extend(row);
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let ctx = pollster::block_on(create_context(&instance, None))?;
    let mut renderer = Renderer::new(&ctx, wgpu::TextureFormat::Bgra8Unorm)?;
    renderer.set_clear_color(&settings.palette);
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("titlebar-preview"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    renderer.set_atlas(&router.atlas());
    renderer.begin_frame_offscreen(&view, (width, height));
    renderer.draw_batch(&quads, None);
    renderer.end_frame();
    let stride = (width * 4).div_ceil(256) * 256;
    let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("titlebar-readback"),
        size: u64::from(stride) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("titlebar-copy"),
        });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
        },
        size,
    );
    ctx.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
    ctx.device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_secs(30)),
    })?;
    rx.recv_timeout(std::time::Duration::from_secs(30))??;
    let mapped = buffer.slice(..).get_mapped_range()?;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for row in mapped.chunks_exact(stride as usize) {
        for pixel in row[..(width * 4) as usize].as_chunks::<4>().0 {
            pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    drop(mapped);
    buffer.unmap();
    image::save_buffer(output, &pixels, width, height, image::ColorType::Rgba8)?;
    Ok(())
}
