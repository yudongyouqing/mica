//! Background bitmap decoding. Decoder budgets are separate from GPU atlas budgets.
//!
//! F7-02:decoded results become process-wide shared GPU textures keyed by
//! `(path, mtime, len)` — the same wallpaper in N windows uploads once and
//! occupies VRAM once, charged against a process-level background budget
//! (over-budget loads are rejected and windows fall back to the solid color).

use image::{DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy)]
struct ImageBudget {
    encoded: u64,
    pixels: u64,
    decoded: u64,
    side: u32,
}

const DEFAULT: ImageBudget = ImageBudget {
    encoded: 64 * 1024 * 1024,
    pixels: 64 * 1024 * 1024,
    decoded: 256 * 1024 * 1024,
    side: 32_768,
};

pub(crate) fn load(path: &Path) -> Result<RgbaImage, String> {
    load_with_budget(path, DEFAULT)
}

/// F7-02:进程级背景纹理预算。跨窗共享后,最坏占用与窗数解耦;超限拒绝
/// 并回退纯色,不再让低显存设备随窗数线性翻倍直至 OOM 触发全窗重建。
pub(crate) const MAX_PROCESS_BACKGROUND_BYTES: usize = 128 * 1024 * 1024;

/// 进程级共享背景纹理:`Arc` 即引用计数,最后一个引用离开时回收 VRAM 与
/// 预算租约(`set_background_image(None)`/窗口关闭只释放本窗引用)。
pub(crate) struct SharedBackground {
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    _permit: crate::font::atlas::BytePermit,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BackgroundKey {
    path: PathBuf,
    modified: (u64, u32),
    len: u64,
}

pub(crate) struct BackgroundCache {
    entries: HashMap<BackgroundKey, (Arc<SharedBackground>, u64)>,
    tick: u64,
}

fn background_budget() -> &'static Arc<crate::font::atlas::ByteBudget> {
    static BUDGET: OnceLock<Arc<crate::font::atlas::ByteBudget>> = OnceLock::new();
    BUDGET.get_or_init(|| crate::font::atlas::ByteBudget::new(MAX_PROCESS_BACKGROUND_BYTES))
}

/// 进程级共享状态(L11 两段式):每台设备一份缓存 + 同图解码"门票"表。
/// 测试可注入独立 store + 预算。
#[derive(Default)]
pub(crate) struct BackgroundStore {
    /// 每台设备一份缓存(`wgpu::Device` 可作 Eq/Hash 键)。
    caches: HashMap<wgpu::Device, BackgroundCache>,
    /// 正在解码的 `(path, mtime, len)` → 门票。同图并发首载在门票互斥锁上
    /// 串行:后到者持票后先双查缓存,命中即复用——不重复解码、不重复上传;
    /// 串行只覆盖同图,全局 store 锁全程不覆盖解码。门票随解码退出
    /// (guard Drop)移除,规模以并发在途同图首载数为上界。
    inflight: HashMap<BackgroundKey, std::sync::Arc<Mutex<()>>>,
}

fn background_store() -> &'static Mutex<BackgroundStore> {
    static STORE: OnceLock<Mutex<BackgroundStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(BackgroundStore::default()))
}

/// (缓存条目数, 缓存内纹理字节)测试钩子。
#[cfg(test)]
pub(crate) fn background_cache_stats() -> (usize, usize) {
    let store = background_store().lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = 0;
    let mut bytes = 0;
    for cache in store.caches.values() {
        entries += cache.entries.len();
        for (shared, _) in cache.entries.values() {
            bytes += shared.texture.width() as usize * shared.texture.height() as usize * 4;
        }
    }
    (entries, bytes)
}

/// 取用(或首次构建)共享背景纹理。命中 → 零解码零上传直接复用;
/// 未命中 → 解码(仍在窗口线程,进程级只此一次)+ 记账上传。
pub(crate) fn acquire(
    path: &Path,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    gate: Option<&std::sync::RwLock<()>>,
) -> Result<Arc<SharedBackground>, String> {
    acquire_with(
        path,
        device,
        queue,
        gate,
        background_store(),
        background_budget(),
        load,
    )
}

/// L11:同图解码门票的 RAII 清理——持票者的任何退出路径(成功/解码失败/
/// 预算拒绝/双查命中)都移除进程级 inflight 条目,门票表规模以并发在途
/// 同图首载数为上界。后到者仍持旧门票克隆:取锁后双查直命中,不重复解码。
struct DecodeTicketCleanup<'a> {
    key: BackgroundKey,
    store: &'a Mutex<BackgroundStore>,
}

impl std::ops::Drop for DecodeTicketCleanup<'_> {
    fn drop(&mut self) {
        // 阻塞取锁是安全的:调用点(函数尾)的变量逆序 drop 保证此时未持
        // store 锁;store 锁的临界区都是短段,且从不持 store 锁等门票锁
        // (取门票只做 HashMap 操作),无环无死锁。
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.inflight.remove(&self.key);
    }
}

/// L11 两段式 acquire:全局 store 锁只覆盖"查缓存/取门票"与"记账+上传+
/// 入库"两段短临界区,解码+重采样在**锁外**——此前整段持锁(含解码),
/// 大图首载把其他窗口线程的 acquire 全部串行阻塞在这把锁上。同图并发
/// 首载由 per-key 门票串行化:持票后先双查(先到者已入库则直接复用),
/// 不重复解码、不重复上传;不同图互不阻塞。
pub(crate) fn acquire_with(
    path: &Path,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    gate: Option<&std::sync::RwLock<()>>,
    store: &Mutex<BackgroundStore>,
    budget: &Arc<crate::font::atlas::ByteBudget>,
    decode: impl Fn(&Path) -> Result<RgbaImage, String>,
) -> Result<Arc<SharedBackground>, String> {
    let error = |e: &dyn std::fmt::Display| format!("背景图 {}: {e}", path.display());
    let metadata = std::fs::metadata(path).map_err(|e| error(&e))?;
    let modified = metadata
        .modified()
        .map_err(|e| error(&e))?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let key = BackgroundKey {
        path: path.to_path_buf(),
        modified: (modified.as_secs(), modified.subsec_nanos()),
        len: metadata.len(),
    };
    // 段一(短临界区):查缓存命中即走;未命中取同图门票。
    let decode_ticket = {
        let mut store = store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = store.caches.get_mut(device) {
            cache.tick += 1;
            let tick = cache.tick;
            if let Some((shared, touched)) = cache.entries.get_mut(&key) {
                *touched = tick;
                return Ok(shared.clone());
            }
        }
        store.inflight.entry(key.clone()).or_default().clone()
    };
    // 持同图门票(不持全局锁):先到者完成解码+入库后门票才释放,
    // 后到者在段二双查直命中。
    let _decode_gate = decode_ticket.lock().unwrap_or_else(|e| e.into_inner());
    // 门票 RAII 清理:声明于段三的 store 锁 guard 之前 → 逆序 drop 时
    // 必然晚于其释放,清理取锁不会自阻塞。
    let _ticket_cleanup = DecodeTicketCleanup {
        key: key.clone(),
        store,
    };
    // 段二(双查):门票排队期间,同图可能已被先到者入库。
    {
        let mut store = store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = store.caches.get_mut(device) {
            cache.tick += 1;
            let tick = cache.tick;
            if let Some((shared, touched)) = cache.entries.get_mut(&key) {
                *touched = tick;
                return Ok(shared.clone());
            }
        }
    }
    // 锁外解码 + 重采样(F7-02 降级说明:进程级缓存后,同一张图的多窗/
    // 热重载/设备重建路径只解码一次;异步解码留待后续切片)。
    decode_once_note();
    let rgba = decode(path)?;
    let bytes = rgba.len();
    // 段三(短临界区):记账前先淘汰:仅无人引用(强引用计数 1)的 LRU
    // 条目可腾出配额。门票挡住同图并发,本段无需再双查。
    let mut store = store.lock().unwrap_or_else(|e| e.into_inner());
    let mut permit = budget.reserve(bytes);
    while permit.is_none() {
        let mut victim: Option<(wgpu::Device, BackgroundKey)> = None;
        let mut oldest = u64::MAX;
        for (owner, cache) in store.caches.iter() {
            for (k, (shared, touched)) in &cache.entries {
                if Arc::strong_count(shared) == 1 && *touched < oldest {
                    oldest = *touched;
                    victim = Some((owner.clone(), k.clone()));
                }
            }
        }
        let Some((owner, victim_key)) = victim else {
            break;
        };
        if let Some(cache) = store.caches.get_mut(&owner) {
            cache.entries.remove(&victim_key);
        }
        permit = budget.reserve(bytes);
    }
    let Some(permit) = permit else {
        return Err(error(&"超过进程背景纹理预算(128 MiB);已回退纯色"));
    };
    let (w, h) = (rgba.width(), rgba.height());
    let size = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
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
        let _gate = gate.map(|g| g.read().unwrap_or_else(|e| e.into_inner()));
        queue.write_texture(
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
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let shared = Arc::new(SharedBackground {
        texture,
        view,
        _permit: permit,
    });
    let cache = store
        .caches
        .entry(device.clone())
        .or_insert_with(|| BackgroundCache {
            entries: HashMap::new(),
            tick: 0,
        });
    cache.tick += 1;
    let tick = cache.tick;
    cache.entries.insert(key, (shared.clone(), tick));
    Ok(shared)
}

/// 首次同步解码的一次性说明(F7-02 降级承诺:缓存复用后仅首次同步)。
fn decode_once_note() {
    static NOTE: OnceLock<()> = OnceLock::new();
    if NOTE.set(()).is_ok() {
        eprintln!(
            "Mica: background image decodes synchronously on first load only; subsequent loads reuse the process-wide shared texture"
        );
    }
}

fn load_with_budget(path: &Path, budget: ImageBudget) -> Result<RgbaImage, String> {
    let error = |e: &dyn std::fmt::Display| format!("背景图 {}: {e}", path.display());
    let file = File::open(path).map_err(|e| error(&e))?;
    let metadata = file.metadata().map_err(|e| error(&e))?;
    if !metadata.is_file() || metadata.len() > budget.encoded {
        return Err(error(&"文件不是普通文件或超过编码文件大小预算"));
    }
    let mut reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(|e| error(&e))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(budget.side);
    limits.max_image_height = Some(budget.side);
    limits.max_alloc = Some(budget.decoded);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(|e| error(&e))?;
    let (width, height) = decoder.dimensions();
    // Check both original format bytes (including 16-bit formats) and RGBA8
    // conversion before allocating decoded pixels. The codec's internal
    // max_alloc is best-effort, not a bound on all resize/driver memory.
    let pixels = u64::from(width) * u64::from(height);
    if width == 0
        || height == 0
        || pixels > budget.pixels
        || decoder.total_bytes() > budget.decoded
        || pixels.saturating_mul(4) > budget.decoded
    {
        return Err(error(&"超过像素数或解码输出字节预算"));
    }
    // Match ImageReader::decode's accounting: reserve the output before
    // giving the remaining best-effort allocation allowance to the codec.
    limits
        .reserve(decoder.total_bytes())
        .map_err(|e| error(&e))?;
    decoder.set_limits(limits).map_err(|e| error(&e))?;
    let img = DynamicImage::from_decoder(decoder).map_err(|e| error(&e))?;
    let (w, h) = (img.width(), img.height());
    let scale = 4096.0 / w.max(h) as f32;
    Ok(if scale < 1.0 {
        image::imageops::resize(
            &img,
            ((w as f32 * scale) as u32).max(1),
            ((h as f32 * scale) as u32).max(1),
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img.into_rgba8()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn png(w: u32, h: u32) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "mica-background-{}-{}-{}.png",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            RgbaImage::from_pixel(w, h, image::Rgba([12, 34, 56, 255]))
                .save(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn normal_png_preserves_pixels() {
        let input = Fixture::png(2, 2);
        let image = load(&input.0).unwrap();
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(image.get_pixel(0, 0).0, [12, 34, 56, 255]);
    }

    #[test]
    fn encoded_budget_rejects_a_valid_image() {
        let input = Fixture::png(2, 2);
        assert!(
            load_with_budget(
                &input.0,
                ImageBudget {
                    encoded: 8,
                    ..DEFAULT
                }
            )
            .is_err()
        );
    }

    #[test]
    fn pixel_budget_rejects_a_valid_image() {
        let input = Fixture::png(2, 2);
        assert!(
            load_with_budget(
                &input.0,
                ImageBudget {
                    pixels: 3,
                    ..DEFAULT
                }
            )
            .is_err()
        );
    }

    #[test]
    fn decoded_bytes_budget_rejects_a_valid_image() {
        let input = Fixture::png(2, 2);
        assert!(
            load_with_budget(
                &input.0,
                ImageBudget {
                    decoded: 8,
                    ..DEFAULT
                }
            )
            .is_err()
        );
    }

    #[test]
    fn side_budget_rejects_a_valid_image() {
        let input = Fixture::png(2, 2);
        assert!(load_with_budget(&input.0, ImageBudget { side: 1, ..DEFAULT }).is_err());
    }

    #[test]
    fn extreme_aspect_ratio_never_produces_a_zero_sized_texture() {
        let input = Fixture::png(1, 8192);
        assert_eq!(load(&input.0).unwrap().dimensions(), (1, 4096));
    }

    /// F7-02 回归锁:进程级背景纹理预算——超限拒绝并保底纯色(账本不占用);
    /// 淘汰无人引用的 LRU 条目后可继续入库。
    #[test]
    fn background_budget_rejects_then_recovers_via_lru_eviction() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            return; // 无适配器:跳过(与既有设备测试同哲学)
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-background-budget-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .expect("test device");

        let fixture_a = Fixture::png(4, 4);
        let fixture_b = Fixture::png(4, 4);
        let path_a = fixture_a.0.clone();
        let path_b = fixture_b.0.clone();

        let store = std::sync::Mutex::new(BackgroundStore::default());
        // 零预算:直接拒绝,账本不占用(保底纯色)。
        let zero = crate::font::atlas::ByteBudget::new(0);
        assert!(
            acquire_with(&path_a, &device, &queue, None, &store, &zero, load).is_err(),
            "over-budget load must be rejected so the window falls back to solid color"
        );
        assert_eq!(zero.used(), 0);

        // 64 字节预算恰容一张 4x4 RGBA;第二张触发 LRU 淘汰第一张(无人引用)。
        let budget = crate::font::atlas::ByteBudget::new(64);
        let first = acquire_with(&path_a, &device, &queue, None, &store, &budget, load).unwrap();
        assert_eq!(budget.used(), 64);
        drop(first); // 只释放本窗引用;缓存仍持有条目与租约
        assert_eq!(
            budget.used(),
            64,
            "cache retains the entry after the window drops its ref"
        );
        let second = acquire_with(&path_b, &device, &queue, None, &store, &budget, load).unwrap();
        assert_eq!(
            budget.used(),
            64,
            "unreferenced LRU entry evicted to admit the new image"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .caches
                .values()
                .map(|c| c.entries.len())
                .sum::<usize>(),
            1,
            "only the newest image stays cached"
        );
        drop(second);
        assert_eq!(budget.used(), 64, "cache retains the surviving entry");
    }

    /// L11 回归锁:两段式 acquire——同一张图的并发首载只解码一次(计数
    /// 断言),各窗拿到同一共享纹理;解码全程不持进程 store 锁(per-key
    /// 门票串行 + 双查),门票在完成后清理不残留。
    #[test]
    fn background_two_phase_acquire_decodes_once_under_concurrent_first_load() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            return; // 无适配器:跳过(与既有设备测试同哲学)
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mica-background-two-phase-test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .expect("test device");

        let fixture = Fixture::png(4, 4);
        let path = fixture.0.clone();
        let store = std::sync::Arc::new(Mutex::new(BackgroundStore::default()));
        let budget = std::sync::Arc::new(crate::font::atlas::ByteBudget::new(4096));
        let decode_count = std::sync::Arc::new(AtomicUsize::new(0));
        // 注入式解码器:计数 + 产出固定 4x4 RGBA(元数据仍读真实 fixture)
        let decode = {
            let decode_count = decode_count.clone();
            std::sync::Arc::new(move |_p: &Path| -> Result<RgbaImage, String> {
                decode_count.fetch_add(1, Ordering::Relaxed);
                Ok(RgbaImage::from_pixel(4, 4, image::Rgba([9, 8, 7, 255])))
            })
        };

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (store, budget, decode, path) =
                    (store.clone(), budget.clone(), decode.clone(), path.clone());
                let (device, queue) = (device.clone(), queue.clone());
                std::thread::spawn(move || {
                    acquire_with(&path, &device, &queue, None, &store, &budget, &*decode)
                })
            })
            .collect();
        let mut first: Option<Arc<SharedBackground>> = None;
        for handle in handles {
            let shared = handle
                .join()
                .expect("acquire thread")
                .expect("in-budget load");
            match &first {
                None => first = Some(shared),
                Some(first) => assert!(
                    std::sync::Arc::ptr_eq(first, &shared),
                    "all concurrent windows must share one texture"
                ),
            }
        }
        assert_eq!(
            decode_count.load(Ordering::Relaxed),
            1,
            "concurrent first load of one image must decode exactly once"
        );
        let store = store.lock().unwrap();
        assert_eq!(
            store
                .caches
                .values()
                .map(|c| c.entries.len())
                .sum::<usize>(),
            1,
            "exactly one cached entry"
        );
        assert!(
            store.inflight.is_empty(),
            "decode tickets must not leak after completion"
        );
    }
}
