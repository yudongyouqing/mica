//! Append-only RGBA atlas with stable pixel UVs inside a generation.
//! Content revision tracks inserts/growth; layout version changes only at an
//! explicit frame boundary. CPU bitmap capacity has pane/process byte leases.
//! A pinned visible marker handles quota/invalid-size failures without moving
//! old UVs or silently dropping ordinary glyphs.

/// 位图格式:Coverage = 灰度覆盖(进 A 通道);ColorRgba = 彩色原色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphFormat {
    Coverage,
    ColorRgba,
}

/// 待排布的字形位图(RGBA8 非预乘,行主序,每像素 4 字节)。
#[derive(Clone)]
pub struct GlyphBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub format: GlyphFormat,
}

impl GlyphBitmap {
    /// 灰度 coverage(R8 逐像素)→ RGBA:RGB 白、A=coverage。
    pub fn from_coverage(width: u32, height: u32, coverage: Vec<u8>) -> Self {
        assert_eq!(coverage.len(), (width * height) as usize);
        let mut pixels = vec![0u8; coverage.len() * 4];
        for (i, &v) in coverage.iter().enumerate() {
            pixels[i * 4] = 255;
            pixels[i * 4 + 1] = 255;
            pixels[i * 4 + 2] = 255;
            pixels[i * 4 + 3] = v;
        }
        Self {
            width,
            height,
            pixels,
            format: GlyphFormat::Coverage,
        }
    }
}

/// 图集内矩形(像素坐标,UV 换算由消费方做)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub u: u32,
    pub v: u32,
    pub w: u32,
    pub h: u32,
}

use std::collections::VecDeque;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};

pub const PANE_ATLAS_BYTES: usize = 16 * 1024 * 1024;
pub const PROCESS_ATLAS_BYTES: usize = 128 * 1024 * 1024;
pub const WINDOW_GPU_ATLAS_BYTES: usize = 32 * 1024 * 1024;

/// Live owned resource bytes, shared by every window/thread. Reservations precede
/// allocation; Drop returns the quota. This excludes allocator/driver overhead.
///
/// The ledger is a mutex-guarded `(used, epoch)` pair rather than a bare atomic
/// so [`ByteBudget::write_off_leases`] (F7-04 device-loss recovery) can zero the
/// ledger and turn every pre-reset lease into a drop/shrink no-op without racing
/// a concurrent reservation.
pub struct ByteBudget {
    limit: usize,
    ledger: std::sync::Mutex<Ledger>,
}

#[derive(Clone, Copy)]
struct Ledger {
    used: usize,
    epoch: u64,
}

impl ByteBudget {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            ledger: std::sync::Mutex::new(Ledger { used: 0, epoch: 0 }),
        })
    }
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn used(&self) -> usize {
        self.ledger().used
    }
    /// F7-04: forgive every outstanding lease (GPU reset stranded the retire
    /// work-done closures that used to return the bytes). Zeroes the ledger and
    /// bumps the epoch, so permits issued before this call return nothing on
    /// drop/shrink; a permit that grows again adopts the new epoch and only its
    /// post-reset bytes stay accounted.
    pub fn write_off_leases(&self) {
        let mut ledger = self.ledger();
        ledger.used = 0;
        ledger.epoch = ledger.epoch.wrapping_add(1);
    }
    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Option<BytePermit> {
        let mut permit = BytePermit {
            budget: self.clone(),
            bytes: 0,
            epoch: self.ledger().epoch,
        };
        permit.grow(bytes).then_some(permit)
    }
}
pub struct BytePermit {
    budget: Arc<ByteBudget>,
    bytes: usize,
    epoch: u64,
}
impl BytePermit {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn grow(&mut self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut ledger = self.budget.ledger();
        if ledger.epoch != self.epoch {
            // A write-off happened while this permit was alive: its earlier
            // bytes were forgiven, so only post-reset bytes stay accounted.
            self.bytes = 0;
            self.epoch = ledger.epoch;
        }
        let Some(next) = ledger
            .used
            .checked_add(bytes)
            .filter(|&n| n <= self.budget.limit)
        else {
            return false;
        };
        ledger.used = next;
        self.bytes += bytes;
        true
    }
    pub fn shrink(&mut self, bytes: usize) {
        assert!(bytes <= self.bytes);
        if bytes != 0 {
            let mut ledger = self.budget.ledger();
            if ledger.epoch != self.epoch {
                // Forgiven by a write-off: nothing left to return.
                self.bytes = 0;
                return;
            }
            self.bytes -= bytes;
            ledger.used -= bytes;
        }
    }
}
impl Drop for BytePermit {
    fn drop(&mut self) {
        self.shrink(self.bytes);
    }
}

pub fn cpu_atlas_budget() -> Arc<ByteBudget> {
    static BUDGET: OnceLock<Arc<ByteBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ByteBudget::new(PROCESS_ATLAS_BYTES))
        .clone()
}
pub fn gpu_atlas_budget() -> Arc<ByteBudget> {
    static BUDGET: OnceLock<Arc<ByteBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ByteBudget::new(PROCESS_ATLAS_BYTES))
        .clone()
}
#[cfg(windows)]
pub(crate) fn shaping_budget() -> Arc<ByteBudget> {
    static BUDGET: OnceLock<Arc<ByteBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ByteBudget::new(16 * 1024 * 1024))
        .clone()
}
#[cfg(windows)]
pub(crate) fn character_budget() -> Arc<ByteBudget> {
    static BUDGET: OnceLock<Arc<ByteBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ByteBudget::new(32 * 1024 * 1024))
        .clone()
}

#[derive(Clone, Copy)]
struct AtlasEntry {
    hash: u64,
    rect: Rect,
}

const EMPTY_ENTRY: AtlasEntry = AtlasEntry {
    hash: 0,
    rect: Rect {
        u: u32::MAX,
        v: 0,
        w: 0,
        h: 0,
    },
};

#[inline]
fn fx_mix(h: u64, v: u64) -> u64 {
    h.rotate_left(5)
        .wrapping_add(v)
        .wrapping_mul(0x517c_c1b7_2722_0a95)
}

fn hash_coverage_bytes(width: u32, height: u32, coverage: &[u8]) -> u64 {
    let mut h = fx_mix(u64::from(width), u64::from(height));
    h = fx_mix(h, 1);
    let (chunks, rem) = coverage.as_chunks::<8>();
    for &c in chunks {
        h = fx_mix(h, u64::from_le_bytes(c));
    }
    for &b in rem {
        h = fx_mix(h, u64::from(b));
    }
    h
}

fn hash_bitmap(bmp: &GlyphBitmap) -> u64 {
    if bmp.format == GlyphFormat::Coverage {
        let mut h = fx_mix(u64::from(bmp.width), u64::from(bmp.height));
        h = fx_mix(h, 1);
        let (rgba_chunks, _) = bmp.pixels.as_chunks::<32>();
        for c in rgba_chunks {
            let word = u64::from_le_bytes([c[3], c[7], c[11], c[15], c[19], c[23], c[27], c[31]]);
            h = fx_mix(h, word);
        }
        let tail_start = rgba_chunks.len() * 32;
        for px in bmp.pixels[tail_start..].as_chunks::<4>().0 {
            h = fx_mix(h, u64::from(px[3]));
        }
        return h;
    }
    let mut h = fx_mix(u64::from(bmp.width), u64::from(bmp.height));
    h = fx_mix(h, 2);
    let (chunks, rem) = bmp.pixels.as_chunks::<8>();
    for &c in chunks {
        h = fx_mix(h, u64::from_le_bytes(c));
    }
    for &b in rem {
        h = fx_mix(h, u64::from(b));
    }
    h
}
fn index_budget() -> Arc<ByteBudget> {
    static BUDGET: OnceLock<Arc<ByteBudget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| ByteBudget::new(16 * 1024 * 1024))
        .clone()
}

struct Shelf {
    y: u32,
    height: u32,
    used_x: u32,
}

/// Stable identity survives growth and generation changes. Layout only changes
/// in prepare_frame, before any row/overlay instances are built.
/// Mono coverage glyphs live in an R8 (1 byte/px) plane; COLR color glyphs live
/// in a lazily allocated RGBA8 (4 bytes/px) plane so monochrome panes use 4× less
/// CPU RAM, GPU VRAM, and texture upload bandwidth.
pub struct GlyphAtlas {
    id: u64,
    life: Arc<()>,
    width: u32,
    height: u32,
    initial_height: u32,
    max_height: u32,
    max_bytes: usize,
    /// R8 mono coverage pixels (`width * height` bytes, 1 B/px).
    data: Vec<u8>,
    permit: BytePermit,
    shelves: Vec<Shelf>,
    // Open-addressed hash table (linear probing, empty sentinel rect.u == u32::MAX):
    // O(1) dedup lookup & insert with exact BytePermit capacity accounting.
    index: Vec<AtlasEntry>,
    index_count: usize,
    index_permit: BytePermit,
    index_max_bytes: usize,
    version: u64,
    revision: u64,
    dirty: VecDeque<(u64, Rect)>,
    /// Lazy RGBA8 plane for COLR color glyphs (0 bytes until first ColorRgba insert).
    color_width: u32,
    color_height: u32,
    color_data: Vec<u8>,
    color_shelves: Vec<Shelf>,
    color_index: Vec<AtlasEntry>,
    color_revision: u64,
    color_dirty: VecDeque<(u64, Rect)>,
    exhausted: bool,
    last_limit_log: Option<std::time::Instant>,
    recovery_key: Option<u64>,
    blocked_extra: Option<usize>,
    failed_available: usize,
    blocked_budget: Option<Arc<ByteBudget>>,
}
impl GlyphAtlas {
    pub fn new(width: u32, height: u32) -> Self {
        Self::try_new(width, height).expect("atlas initial resource budget")
    }
    pub fn try_new(width: u32, height: u32) -> anyhow::Result<Self> {
        Self::with_budget(width, height, PANE_ATLAS_BYTES, cpu_atlas_budget())
    }
    pub fn with_budget(
        width: u32,
        height: u32,
        max_bytes: usize,
        budget: Arc<ByteBudget>,
    ) -> anyhow::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let (width, height) = (width.max(8), height.max(8));
        anyhow::ensure!(
            width <= 8192 && height <= 8192,
            "atlas initial dimensions exceed portable device limit"
        );
        let bytes = Self::mono_byte_len(width, height)
            .ok_or_else(|| anyhow::anyhow!("atlas size overflow"))?;
        anyhow::ensure!(bytes <= max_bytes, "atlas initial pane budget exceeded");
        let permit = budget
            .reserve(bytes)
            .ok_or_else(|| anyhow::anyhow!("process CPU atlas budget exhausted"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(bytes)?;
        data.resize(bytes, 0);
        let mut permit = permit;
        anyhow::ensure!(
            data.capacity() <= max_bytes && permit.grow(data.capacity() - bytes),
            "atlas allocated capacity exceeds resource budget"
        );
        let mut atlas = Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            life: Arc::new(()),
            width,
            height,
            initial_height: height,
            max_height: 8192,
            max_bytes,
            data,
            permit,
            shelves: Vec::new(),
            index: Vec::new(),
            index_count: 0,
            index_permit: index_budget()
                .reserve(0)
                .expect("zero-byte index reservation"),
            index_max_bytes: 2 * 1024 * 1024,
            version: 0,
            revision: 0,
            dirty: VecDeque::new(),
            color_width: 0,
            color_height: 0,
            color_data: Vec::new(),
            color_shelves: Vec::new(),
            color_index: Vec::new(),
            color_revision: 0,
            color_dirty: VecDeque::new(),
            exhausted: false,
            last_limit_log: None,
            recovery_key: None,
            blocked_extra: None,
            failed_available: 0,
            blocked_budget: None,
        };
        atlas.seed_fallback();
        Ok(atlas)
    }
    fn mono_byte_len(width: u32, height: u32) -> Option<usize> {
        (width as usize).checked_mul(height as usize)
    }
    fn color_byte_len(width: u32, height: u32) -> Option<usize> {
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)
    }
    /// 单字形几何超限(宽/高超出图集平面容量或算术溢出):确定的局部事实,
    /// 不是资源耗尽——不得置 exhausted(F8-03:旧实现把两者混为一谈,
    /// 单字形失败也会把整图集标为耗尽,内容一变的帧 fingerprint 变化即
    /// 触发 version+1 全代重置重建风暴)。含 padding 位(同 alloc 判定)。
    fn mono_oversized(width: u32, height: u32, atlas_width: u32, max_height: u32) -> bool {
        width.checked_add(1).is_none_or(|w| w > atlas_width)
            || height.checked_add(1).is_none_or(|h| h > max_height)
    }
    /// 彩色平面几何超限:平面宽度上限 = 图集宽度夹进 [512, 8192]
    /// (与 `alloc_color_rect` 的 max_color_w 一致),高度上限同 mono。
    fn color_oversized(&self, width: u32, height: u32) -> bool {
        let max_color_w = self.width.clamp(512, 8192);
        width.checked_add(1).is_none_or(|w| w > max_color_w)
            || height.checked_add(1).is_none_or(|h| h > self.max_height)
    }
    pub fn identity(&self) -> u64 {
        self.id
    }
    pub fn lifetime(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.life)
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    /// R8 monochrome atlas texels (`width * height` bytes, 1 byte/pixel).
    pub fn texture(&self) -> &[u8] {
        &self.data
    }
    pub fn color_width(&self) -> u32 {
        self.color_width
    }
    pub fn color_height(&self) -> u32 {
        self.color_height
    }
    /// Lazily allocated RGBA8 color glyph texels (`color_width * color_height * 4` bytes).
    pub fn color_texture(&self) -> &[u8] {
        &self.color_data
    }
    pub fn color_revision(&self) -> u64 {
        self.color_revision
    }
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }
    pub fn fallback_rect(&self) -> Rect {
        Rect {
            u: 0,
            v: 0,
            w: 3,
            h: 5,
        }
    }
    fn seed_fallback(&mut self) {
        // A pinned, visible question mark in the R8 mono plane.
        const FALLBACK_COV: [u8; 15] = [255, 255, 255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 0, 255, 0];
        self.blit_coverage(3, &FALLBACK_COV, self.fallback_rect());
        self.shelves.push(Shelf {
            y: 0,
            height: 6,
            used_x: 4,
        });
    }
    fn changed(&mut self, rect: Rect) {
        self.revision += 1;
        self.dirty.push_back((self.revision, rect));
        if self.dirty.len() > 256 {
            self.dirty.pop_front();
        }
    }
    fn color_changed(&mut self, rect: Rect) {
        self.color_revision += 1;
        self.color_dirty.push_back((self.color_revision, rect));
        if self.color_dirty.len() > 256 {
            self.color_dirty.pop_front();
        }
    }
    /// Every consumer tracks its own committed revision. If its bounded journal
    /// history expired (or a generation changed), it must upload the whole image.
    pub fn dirty_since(&self, revision: u64) -> Option<Rect> {
        if revision == self.revision {
            return None;
        }
        if revision > self.revision || self.dirty.front().is_none_or(|(r, _)| revision + 1 < *r) {
            return Some(Rect {
                u: 0,
                v: 0,
                w: self.width,
                h: self.height,
            });
        }
        self.dirty
            .iter()
            .filter(|(r, rect)| *r > revision && rect.w != 0 && rect.h != 0)
            .map(|(_, r)| *r)
            .reduce(|a, b| {
                let u = a.u.min(b.u);
                let v = a.v.min(b.v);
                Rect {
                    u,
                    v,
                    w: (a.u + a.w).max(b.u + b.w) - u,
                    h: (a.v + a.h).max(b.v + b.h) - v,
                }
            })
    }

    /// 收集 `revision` 之后的多块脏矩形(至多 8 块并按面积开销贪心合并),
    /// 避免跨 shelf 的两个零星字形把整张图集打包成一个巨大包围盒上传。
    pub fn dirty_rects_since(&self, revision: u64, out: &mut Vec<Rect>) {
        Self::collect_dirty_rects(
            &self.dirty,
            self.revision,
            revision,
            self.width,
            self.height,
            out,
        );
    }

    /// 收集彩色 RGBA8 图集在 `revision` 之后的多块脏矩形。
    pub fn color_dirty_rects_since(&self, revision: u64, out: &mut Vec<Rect>) {
        if self.color_width == 0 || self.color_height == 0 {
            out.clear();
            return;
        }
        Self::collect_dirty_rects(
            &self.color_dirty,
            self.color_revision,
            revision,
            self.color_width,
            self.color_height,
            out,
        );
    }

    fn collect_dirty_rects(
        journal: &VecDeque<(u64, Rect)>,
        current_rev: u64,
        since_rev: u64,
        width: u32,
        height: u32,
        out: &mut Vec<Rect>,
    ) {
        out.clear();
        if since_rev == current_rev {
            return;
        }
        if since_rev > current_rev || journal.front().is_none_or(|(r, _)| since_rev + 1 < *r) {
            out.push(Rect {
                u: 0,
                v: 0,
                w: width,
                h: height,
            });
            return;
        }
        const MAX_RECTS: usize = 8;
        let union = |a: Rect, b: Rect| -> Rect {
            let u = a.u.min(b.u);
            let v = a.v.min(b.v);
            Rect {
                u,
                v,
                w: (a.u + a.w).max(b.u + b.w) - u,
                h: (a.v + a.h).max(b.v + b.h) - v,
            }
        };
        let area = |r: Rect| u64::from(r.w) * u64::from(r.h);
        for &(r, rect) in journal {
            if r <= since_rev || rect.w == 0 || rect.h == 0 {
                continue;
            }
            let mut merged = false;
            for existing in out.iter_mut() {
                let u = union(*existing, rect);
                if area(u) <= (area(*existing) + area(rect)) * 2 {
                    *existing = u;
                    merged = true;
                    break;
                }
            }
            if !merged {
                if out.len() < MAX_RECTS {
                    out.push(rect);
                } else {
                    let mut best_i = 0;
                    let mut best_waste = u64::MAX;
                    for (idx, existing) in out.iter().enumerate() {
                        let u = union(*existing, rect);
                        let waste = area(u).saturating_sub(area(*existing) + area(rect));
                        if waste < best_waste {
                            best_waste = waste;
                            best_i = idx;
                        }
                    }
                    out[best_i] = union(out[best_i], rect);
                }
            }
        }
    }
    /// Called once at the frame boundary, including hidden-to-visible transitions.
    /// One failed working set gets one retry. Unchanged oversized viewports do not
    /// cause generation/rebuild storms; quota release or changed content retries.
    pub fn prepare_frame(&mut self, fingerprint: u64, max_dimension: u32) -> bool {
        self.max_height = max_dimension.min(8192).max(self.initial_height);
        let budget = self.blocked_budget.as_ref().unwrap_or(&self.permit.budget);
        let available = budget.limit.saturating_sub(budget.used());
        let quota_recovered = self
            .blocked_extra
            .is_some_and(|extra| available >= extra && available > self.failed_available);
        let dimension_changed =
            self.height > self.max_height || self.color_height > self.max_height;
        if !dimension_changed
            && (!self.exhausted || (self.recovery_key == Some(fingerprint) && !quota_recovered))
        {
            return false;
        }
        let initial_bytes =
            Self::mono_byte_len(self.width, self.initial_height).expect("validated dimensions");
        self.data.truncate(initial_bytes);
        self.data.shrink_to_fit();
        self.color_data.clear();
        self.color_data.shrink_to_fit();
        self.color_width = 0;
        self.color_height = 0;
        self.color_shelves.clear();
        self.color_index.clear();
        self.color_dirty.clear();
        self.color_revision = 0;
        let used = self.data.capacity() + self.color_data.capacity();
        if self.permit.bytes() > used {
            self.permit.shrink(self.permit.bytes() - used);
        }
        self.height = self.initial_height;
        self.data.fill(0);
        self.shelves.clear();
        self.index.clear();
        self.index.shrink_to_fit();
        self.index_count = 0;
        self.index_permit.shrink(self.index_permit.bytes());
        self.seed_fallback();
        self.version += 1;
        self.dirty.clear();
        self.changed(Rect {
            u: 0,
            v: 0,
            w: self.width,
            h: self.height,
        });
        self.exhausted = false;
        self.recovery_key = Some(fingerprint);
        self.blocked_extra = None;
        self.failed_available = 0;
        self.blocked_budget = None;
        true
    }
    pub fn insert(&mut self, bmp: &GlyphBitmap) -> Rect {
        if let Some(rect) = self.try_insert(bmp) {
            return rect;
        }
        // F8-03 语义拆分:几何超限(单字形不可表达)只落可见 fallback,
        // 不置 exhausted;仅真实配额/平面尺寸失败才标记,交 frame 边界
        // 按 fingerprint 变化重建回收。
        let oversized = match bmp.format {
            GlyphFormat::Coverage => {
                Self::mono_oversized(bmp.width, bmp.height, self.width, self.max_height)
            }
            GlyphFormat::ColorRgba => self.color_oversized(bmp.width, bmp.height),
        };
        if oversized {
            return self.fallback_rect();
        }
        self.mark_exhausted(bmp.width, bmp.height);
        self.fallback_rect()
    }

    /// 插入彩色 RGBA8 字形到独立的懒分配彩色平面;超额时返回 `None`(调用方可回退单色兜底)。
    pub fn insert_color(&mut self, width: u32, height: u32, pixels: &[u8]) -> Option<Rect> {
        let bmp = GlyphBitmap {
            width,
            height,
            pixels: pixels.to_vec(),
            format: GlyphFormat::ColorRgba,
        };
        let hash = hash_bitmap(&bmp);
        let res = self.try_insert_color_with_hash(&bmp, hash);
        if res.is_none() {
            // F8-03:非法位图/几何超限是局部事实,不置 exhausted;仅真实
            // 配额失败才标记。
            let len_ok = Self::color_byte_len(width, height).is_some_and(|n| n == pixels.len());
            if len_ok && !self.color_oversized(width, height) {
                self.mark_exhausted(width, height);
            }
        }
        res
    }

    /// 直接写入 R8 灰度 coverage 切片:免构造 4× 临时 RGBA `GlyphBitmap`、免 4× 字节哈希。
    pub fn insert_coverage(&mut self, width: u32, height: u32, coverage: &[u8]) -> Rect {
        if let Some(rect) = self.try_insert_coverage(width, height, coverage) {
            return rect;
        }
        if Self::mono_oversized(width, height, self.width, self.max_height) {
            // F8-03:几何超限/非法切片不置 exhausted(仅真实配额失败才触发重建)
            return self.fallback_rect();
        }
        self.mark_exhausted(width, height);
        self.fallback_rect()
    }

    fn mark_exhausted(&mut self, width: u32, height: u32) {
        if !self.exhausted
            && self
                .last_limit_log
                .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
        {
            self.last_limit_log = Some(std::time::Instant::now());
            eprintln!(
                "Mica: atlas {} resource limit ({} bytes, {}x{} glyph); using visible replacement until frame-boundary recovery",
                self.id,
                self.data.len(),
                width,
                height
            );
        }
        self.exhausted = true;
    }

    #[inline]
    fn slot_for(hash: u64, cap: usize) -> usize {
        if cap.is_power_of_two() {
            (hash as usize) & (cap - 1)
        } else {
            (hash as usize) % cap
        }
    }

    fn index_insert_entry(&mut self, entry: AtlasEntry) {
        let cap = self.index.len();
        debug_assert!(cap > 0);
        let mut slot = Self::slot_for(entry.hash, cap);
        loop {
            if self.index[slot].rect.u == u32::MAX {
                self.index[slot] = entry;
                self.index_count += 1;
                return;
            }
            slot += 1;
            if slot == cap {
                slot = 0;
            }
        }
    }

    fn try_insert(&mut self, bmp: &GlyphBitmap) -> Option<Rect> {
        let hash = hash_bitmap(bmp);
        match bmp.format {
            GlyphFormat::Coverage => self.try_insert_with_hash(bmp, hash),
            GlyphFormat::ColorRgba => self.try_insert_color_with_hash(bmp, hash),
        }
    }

    fn same_mono_bitmap(&self, rect: Rect, bmp: &GlyphBitmap) -> bool {
        if rect.w != bmp.width || rect.h != bmp.height {
            return false;
        }
        let w = bmp.width as usize;
        for y in 0..bmp.height as usize {
            let dst = (rect.v as usize + y) * self.width as usize + rect.u as usize;
            let src = y * w * 4;
            let dst_row = &self.data[dst..dst + w];
            let src_row = &bmp.pixels[src..src + w * 4];
            for (&d, px) in dst_row.iter().zip(src_row.as_chunks::<4>().0.iter()) {
                if d != px[3] {
                    return false;
                }
            }
        }
        true
    }

    fn same_color_bitmap(&self, rect: Rect, bmp: &GlyphBitmap) -> bool {
        if rect.w != bmp.width || rect.h != bmp.height {
            return false;
        }
        (0..rect.h).all(|y| {
            let dst = (((rect.v + y) * self.color_width + rect.u) * 4) as usize;
            let src = (y * bmp.width * 4) as usize;
            let len = (rect.w * 4) as usize;
            self.color_data[dst..dst + len] == bmp.pixels[src..src + len]
        })
    }

    fn same_coverage(&self, rect: Rect, width: u32, height: u32, coverage: &[u8]) -> bool {
        if rect.w != width || rect.h != height {
            return false;
        }
        let w = width as usize;
        for y in 0..height as usize {
            let dst = (rect.v as usize + y) * self.width as usize + rect.u as usize;
            let src = y * w;
            if self.data[dst..dst + w] != coverage[src..src + w] {
                return false;
            }
        }
        true
    }

    fn reserve_index_entry(&mut self) -> bool {
        let size = std::mem::size_of::<AtlasEntry>();
        let max_entries = self.index_max_bytes / size;
        if self.index_count >= max_entries {
            return false;
        }
        let cur_cap = self.index.len();
        let need_grow =
            cur_cap == 0 || ((self.index_count + 1) * 4 > cur_cap * 3 && cur_cap < max_entries);
        if !need_grow {
            return true;
        }
        let target = if cur_cap == 0 {
            256.min(max_entries)
        } else {
            (cur_cap * 2).min(max_entries)
        };
        let extra = target.saturating_sub(self.index.capacity()) * size;
        if !self.index_permit.grow(extra) {
            self.blocked_extra = Some(extra);
            self.blocked_budget = Some(self.index_permit.budget.clone());
            self.failed_available = self
                .index_permit
                .budget
                .limit
                .saturating_sub(self.index_permit.budget.used());
            return false;
        }
        let mut next = Vec::new();
        if next.try_reserve_exact(target).is_err() {
            self.index_permit.shrink(extra);
            return false;
        }
        let actual = next.capacity() * size;
        if actual > self.index_max_bytes
            || !self
                .index_permit
                .grow(actual.saturating_sub(self.index_permit.bytes()))
        {
            self.index_permit.shrink(extra);
            return false;
        }
        next.resize(target, EMPTY_ENTRY);
        for entry in self.index.drain(..) {
            if entry.rect.u != u32::MAX {
                let mut slot = Self::slot_for(entry.hash, target);
                while next[slot].rect.u != u32::MAX {
                    slot += 1;
                    if slot == target {
                        slot = 0;
                    }
                }
                next[slot] = entry;
            }
        }
        self.index = next;
        let used_bytes = self.index.capacity() * size;
        if self.index_permit.bytes() > used_bytes {
            self.index_permit
                .shrink(self.index_permit.bytes() - used_bytes);
        }
        true
    }

    fn alloc_rect(&mut self, width: u32, height: u32) -> Option<Rect> {
        let w = width.checked_add(1)?;
        let h = height.checked_add(1)?;
        if w > self.width || h > self.max_height {
            return None;
        }
        loop {
            if let Some(mut rect) =
                Self::try_place_in(&mut self.shelves, self.width, self.height, w, h)
            {
                rect.w = width;
                rect.h = height;
                return Some(rect);
            }
            let next_height = self.height.checked_add(256)?.min(self.max_height);
            if next_height <= self.height {
                return None;
            }
            let bytes = Self::mono_byte_len(self.width, next_height)?;
            let extra = bytes - self.data.len();
            if bytes + self.color_data.capacity() > self.max_bytes {
                return None;
            }
            if !self.permit.grow(extra) {
                self.blocked_budget = Some(self.permit.budget.clone());
                self.blocked_extra = Some(extra);
                self.failed_available = self
                    .permit
                    .budget
                    .limit
                    .saturating_sub(self.permit.budget.used());
                return None;
            }
            if self.data.try_reserve_exact(extra).is_err() {
                self.permit.shrink(extra);
                return None;
            }
            let total_cap = self.data.capacity() + self.color_data.capacity();
            if total_cap > self.max_bytes
                || !self
                    .permit
                    .grow(total_cap.saturating_sub(self.permit.bytes()))
            {
                self.data.shrink_to_fit();
                let used = self.data.capacity() + self.color_data.capacity();
                self.permit.shrink(self.permit.bytes().saturating_sub(used));
                return None;
            }
            let old_height = self.height;
            self.data.resize(bytes, 0);
            self.height = next_height;
            self.changed(Rect {
                u: 0,
                v: old_height,
                w: 0,
                h: 0,
            });
        }
    }

    fn alloc_color_rect(&mut self, width: u32, height: u32) -> Option<Rect> {
        let w = width.checked_add(1)?;
        let h = height.checked_add(1)?;
        let max_color_w = self.width.clamp(512, 8192);
        let target_w = if self.color_width == 0 {
            self.width.min(512).max(w)
        } else {
            self.color_width
        };
        if w > target_w || target_w > max_color_w || h > self.max_height {
            return None;
        }
        loop {
            if self.color_height > 0
                && let Some(mut rect) = Self::try_place_in(
                    &mut self.color_shelves,
                    self.color_width,
                    self.color_height,
                    w,
                    h,
                )
            {
                rect.w = width;
                rect.h = height;
                return Some(rect);
            }
            let step = if self.color_height == 0 {
                self.initial_height.min(256).max(h)
            } else {
                256
            };
            let next_height = self.color_height.checked_add(step)?.min(self.max_height);
            if next_height <= self.color_height {
                return None;
            }
            let bytes = Self::color_byte_len(target_w, next_height)?;
            let extra = bytes - self.color_data.len();
            if self.data.capacity() + bytes > self.max_bytes {
                return None;
            }
            if !self.permit.grow(extra) {
                self.blocked_budget = Some(self.permit.budget.clone());
                self.blocked_extra = Some(extra);
                self.failed_available = self
                    .permit
                    .budget
                    .limit
                    .saturating_sub(self.permit.budget.used());
                return None;
            }
            if self.color_data.try_reserve_exact(extra).is_err() {
                self.permit.shrink(extra);
                return None;
            }
            let total_cap = self.data.capacity() + self.color_data.capacity();
            if total_cap > self.max_bytes
                || !self
                    .permit
                    .grow(total_cap.saturating_sub(self.permit.bytes()))
            {
                self.color_data.shrink_to_fit();
                let used = self.data.capacity() + self.color_data.capacity();
                self.permit.shrink(self.permit.bytes().saturating_sub(used));
                return None;
            }
            let old_height = self.color_height;
            self.color_data.resize(bytes, 0);
            self.color_width = target_w;
            self.color_height = next_height;
            self.color_changed(Rect {
                u: 0,
                v: old_height,
                w: 0,
                h: 0,
            });
        }
    }

    fn try_insert_color_with_hash(&mut self, bmp: &GlyphBitmap, hash: u64) -> Option<Rect> {
        if Self::color_byte_len(bmp.width, bmp.height)? != bmp.pixels.len() {
            return None;
        }
        for entry in &self.color_index {
            if entry.hash == hash && self.same_color_bitmap(entry.rect, bmp) {
                return Some(entry.rect);
            }
        }
        let rect = self.alloc_color_rect(bmp.width, bmp.height)?;
        self.blit_color(bmp, rect);
        self.color_index.push(AtlasEntry { hash, rect });
        self.color_changed(rect);
        Some(rect)
    }

    fn try_insert_coverage(&mut self, width: u32, height: u32, coverage: &[u8]) -> Option<Rect> {
        let expected = (width as usize).checked_mul(height as usize)?;
        if expected != coverage.len() {
            return None;
        }
        let w = width.checked_add(1)?;
        let h = height.checked_add(1)?;
        if w > self.width || h > self.max_height {
            return None;
        }
        let hash = hash_coverage_bytes(width, height, coverage);
        if !self.index.is_empty() {
            let cap = self.index.len();
            let mut slot = Self::slot_for(hash, cap);
            for _ in 0..cap {
                let entry = self.index[slot];
                if entry.rect.u == u32::MAX {
                    break;
                }
                if entry.hash == hash && self.same_coverage(entry.rect, width, height, coverage) {
                    return Some(entry.rect);
                }
                slot += 1;
                if slot == cap {
                    slot = 0;
                }
            }
        }
        if !self.reserve_index_entry() {
            return None;
        }
        let rect = self.alloc_rect(width, height)?;
        self.blit_coverage(width, coverage, rect);
        self.index_insert_entry(AtlasEntry { hash, rect });
        self.changed(rect);
        Some(rect)
    }

    fn try_insert_with_hash(&mut self, bmp: &GlyphBitmap, hash: u64) -> Option<Rect> {
        if Self::color_byte_len(bmp.width, bmp.height)? != bmp.pixels.len() {
            return None;
        }
        let w = bmp.width.checked_add(1)?;
        let h = bmp.height.checked_add(1)?;
        if w > self.width || h > self.max_height {
            return None;
        }
        if !self.index.is_empty() {
            let cap = self.index.len();
            let mut slot = Self::slot_for(hash, cap);
            for _ in 0..cap {
                let entry = self.index[slot];
                if entry.rect.u == u32::MAX {
                    break;
                }
                if entry.hash == hash && self.same_mono_bitmap(entry.rect, bmp) {
                    return Some(entry.rect);
                }
                slot += 1;
                if slot == cap {
                    slot = 0;
                }
            }
        }
        if !self.reserve_index_entry() {
            return None;
        }
        let rect = self.alloc_rect(bmp.width, bmp.height)?;
        self.blit_mono_rgba(bmp, rect);
        self.index_insert_entry(AtlasEntry { hash, rect });
        self.changed(rect);
        Some(rect)
    }
    fn try_place_in(
        shelves: &mut Vec<Shelf>,
        atlas_w: u32,
        atlas_h: u32,
        w: u32,
        h: u32,
    ) -> Option<Rect> {
        for shelf in shelves.iter_mut() {
            if h <= shelf.height && shelf.used_x + w <= atlas_w {
                let r = Rect {
                    u: shelf.used_x,
                    v: shelf.y,
                    w,
                    h,
                };
                shelf.used_x += w;
                return Some(r);
            }
        }
        let bottom = shelves.last().map_or(0, |s| s.y + s.height);
        if bottom + h > atlas_h {
            return None;
        }
        shelves.push(Shelf {
            y: bottom,
            height: h,
            used_x: w,
        });
        Some(Rect {
            u: 0,
            v: bottom,
            w,
            h,
        })
    }
    fn blit_mono_rgba(&mut self, bmp: &GlyphBitmap, r: Rect) {
        let w = bmp.width as usize;
        for y in 0..r.h as usize {
            let dst = (r.v as usize + y) * self.width as usize + r.u as usize;
            let src = y * w * 4;
            let dst_row = &mut self.data[dst..dst + w];
            let src_row = &bmp.pixels[src..src + w * 4];
            for (d, px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0.iter()) {
                *d = px[3];
            }
        }
    }
    fn blit_color(&mut self, bmp: &GlyphBitmap, r: Rect) {
        for y in 0..r.h {
            let dst = (((r.v + y) * self.color_width + r.u) * 4) as usize;
            let src = (y * bmp.width * 4) as usize;
            let span = (r.w * 4) as usize;
            self.color_data[dst..dst + span].copy_from_slice(&bmp.pixels[src..src + span]);
        }
    }
    fn blit_coverage(&mut self, width: u32, coverage: &[u8], r: Rect) {
        let w = width as usize;
        for y in 0..r.h as usize {
            let dst = (r.v as usize + y) * self.width as usize + r.u as usize;
            let src = y * w;
            self.data[dst..dst + w].copy_from_slice(&coverage[src..src + w]);
        }
    }
}

#[cfg(test)]
mod tests {
    /// F7-04 回归锁:GPU 重置会搁浅在途退役租约的 work-done 闭包,wgpu 不补发。
    /// `write_off_leases` 必须把账本归零,并让 forgiven 租约在 drop/shrink 时
    /// 不再扣减(也不下溢);写销后的新预约正常记账、正常归还。
    #[test]
    fn write_off_leases_forgives_outstanding_permits() {
        let budget = ByteBudget::new(100);
        let forgiven_a = budget.reserve(40).unwrap();
        let forgiven_b = budget.reserve(30).unwrap();
        assert_eq!(budget.used(), 70);
        budget.write_off_leases();
        assert_eq!(budget.used(), 0, "write-off must reset the ledger");
        drop(forgiven_a);
        drop(forgiven_b);
        assert_eq!(
            budget.used(),
            0,
            "forgiven permits must not resurrect bytes"
        );

        // 写销后新预约恢复正常生命周期。
        let mut fresh = budget.reserve(100).unwrap();
        assert_eq!(budget.used(), 100);
        assert!(budget.reserve(1).is_none(), "limit still enforced");
        fresh.shrink(40);
        assert_eq!(budget.used(), 60);
        drop(fresh);
        assert_eq!(budget.used(), 0);
    }

    /// F7-04:被写销的租约再次 grow 时必须切换到新纪元,只把新增部分记账;
    /// 旧行为(纯原子计数)会在此处凭空回加已写销的字节。
    #[test]
    fn stale_permit_grow_adopts_post_write_off_epoch() {
        let budget = ByteBudget::new(100);
        let mut stale = budget.reserve(60).unwrap();
        budget.write_off_leases();
        assert!(stale.grow(20), "grow after a write-off still succeeds");
        assert_eq!(
            budget.used(),
            20,
            "only post-write-off bytes stay accounted"
        );
        assert!(
            !stale.grow(81),
            "post-write-off accounting respects the limit"
        );
        drop(stale);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn recovery_tracks_latest_denied_budget_after_metadata_then_pixel_pressure() {
        let pixels = ByteBudget::new(64 * 320);
        let pixel_blocker = pixels.reserve(64 * 64).unwrap();
        let mut a = GlyphAtlas::with_budget(64, 64, 64 * 320, pixels).unwrap();
        let size = std::mem::size_of::<AtlasEntry>();
        let metadata = ByteBudget::new(size);
        let metadata_blocker = metadata.reserve(size).unwrap();
        a.index_permit = metadata.reserve(0).unwrap();
        a.index_max_bytes = size;
        let glyph = bmp(40, 100, 200);
        a.insert(&glyph);
        assert!(a.prepare_frame(11, 8192));
        a.insert(&glyph);
        assert!(!a.prepare_frame(11, 8192));
        drop(metadata_blocker);
        assert_eq!(
            a.insert(&glyph),
            a.fallback_rect(),
            "index can now fit, but bitmap page still cannot"
        );
        drop(pixel_blocker);
        assert!(
            a.prepare_frame(11, 8192),
            "recovery must now inspect pixel quota rather than the old index quota"
        );
        assert_ne!(a.insert(&glyph), a.fallback_rect());
    }

    #[test]
    fn hash_collisions_compare_full_bitmap_before_reusing_uv() {
        let mut a = GlyphAtlas::new(64, 64);
        let first = bmp(10, 10, 40);
        let second = bmp(10, 10, 90);
        let r1 = a.try_insert_with_hash(&first, 7).unwrap();
        let r2 = a.try_insert_with_hash(&second, 7).unwrap();
        assert_ne!(r1, r2);
        let revision = a.revision();
        assert_eq!(a.try_insert_with_hash(&first, 7), Some(r1));
        assert_eq!(a.try_insert_with_hash(&second, 7), Some(r2));
        assert_eq!(a.revision(), revision);
        assert_eq!(tex_alpha(&a, r1.u, r1.v), 40);
        assert_eq!(tex_alpha(&a, r2.u, r2.v), 90);
    }
    #[test]
    fn metadata_capacity_is_bounded_and_released_with_generation_and_drop() {
        let size = std::mem::size_of::<AtlasEntry>();
        let budget = ByteBudget::new(2 * size);
        let mut a = GlyphAtlas::new(64, 64);
        a.index_permit = budget.reserve(0).unwrap();
        a.index_max_bytes = 2 * size;
        let first = a.insert(&bmp(10, 10, 40));
        a.insert(&bmp(10, 10, 50));
        assert_eq!(budget.used(), a.index.capacity() * size);
        assert_eq!(a.insert(&bmp(10, 10, 60)), a.fallback_rect());
        assert_eq!(tex_alpha(&a, first.u, first.v), 40);
        assert!(a.prepare_frame(1, 8192));
        assert_eq!(budget.used(), 0);
        assert_ne!(a.insert(&bmp(10, 10, 60)), a.fallback_rect());
        drop(a);
        assert_eq!(budget.used(), 0);
        // A live atlas with an unchanged working set also recovers when another
        // atlas releases the *metadata* process quota, not just pixel quota.
        let shared = ByteBudget::new(size);
        let mut active = GlyphAtlas::new(64, 64);
        active.index_permit = shared.reserve(0).unwrap();
        active.index_max_bytes = size;
        let mut other = GlyphAtlas::new(64, 64);
        other.index_permit = shared.reserve(0).unwrap();
        other.index_max_bytes = size;
        other.insert(&bmp(10, 10, 70));
        let glyph = bmp(10, 10, 80);
        assert_eq!(active.insert(&glyph), active.fallback_rect());
        assert!(active.prepare_frame(10, 8192));
        active.insert(&glyph);
        assert!(!active.prepare_frame(10, 8192));
        drop(other);
        assert!(active.prepare_frame(10, 8192));
        assert_ne!(active.insert(&glyph), active.fallback_rect());
        assert_eq!(shared.used(), active.index.capacity() * size);
        drop(active);
        assert_eq!(shared.used(), 0);
    }

    #[test]
    fn repeated_bitmaps_do_not_consume_space_after_router_cache_eviction() {
        let mut a = GlyphAtlas::new(64, 64);
        let glyph = bmp(20, 20, 255);
        let first = a.insert(&glyph);
        let revision = a.revision();
        for _ in 0..10000 {
            assert_eq!(a.insert(&glyph), first);
        }
        assert_eq!(a.revision(), revision);
        assert_eq!(a.height(), 64);
        assert!(!a.exhausted());
    }

    #[test]
    fn process_quota_recovery_requires_enough_newly_available_bytes() {
        let budget = ByteBudget::new(64 * 320);
        let mut a = GlyphAtlas::with_budget(64, 64, 64 * 320, budget.clone()).unwrap();
        let other = GlyphAtlas::with_budget(64, 64, 64 * 320, budget.clone()).unwrap();
        let tall = bmp(40, 100, 255);
        a.insert(&tall);
        assert!(a.prepare_frame(101, 8192));
        a.insert(&tall);
        assert!(!a.prepare_frame(101, 8192));
        drop(other);
        assert!(a.prepare_frame(101, 8192));
        assert_ne!(a.insert(&tall), a.fallback_rect());
    }
    #[test]
    fn static_oversized_panes_cannot_trigger_each_others_rebuilds() {
        let budget = ByteBudget::new(2 * 64 * 320);
        let mut a = GlyphAtlas::with_budget(64, 64, 64 * 320, budget.clone()).unwrap();
        let mut b = GlyphAtlas::with_budget(64, 64, 64 * 320, budget).unwrap();
        for pane in [&mut a, &mut b] {
            for tag in 0..4 {
                pane.insert(&bmp(40, 100, tag));
            }
        }
        for pane in [&mut a, &mut b] {
            assert!(pane.prepare_frame(1, 8192));
            for tag in 0..4 {
                pane.insert(&bmp(40, 100, tag));
            }
        }
        for _ in 0..30 {
            assert!(!a.prepare_frame(1, 8192));
            assert!(!b.prepare_frame(1, 8192));
        }
        assert_eq!((a.version(), b.version()), (1, 1));
    }

    #[test]
    fn device_rebuild_with_lower_dimension_invalidates_layout_at_frame_boundary() {
        let budget = ByteBudget::new(8 * 1024 * 1024);
        let mut a = GlyphAtlas::with_budget(512, 512, 8 * 1024 * 1024, budget).unwrap();
        for n in 0..1000u32 {
            let mut cov = vec![2u8; 40 * 40];
            cov[..4].copy_from_slice(&n.to_le_bytes());
            a.insert_coverage(40, 40, &cov);
        }
        assert!(a.height() > 2048);
        assert!(!a.exhausted());
        assert!(a.prepare_frame(1, 2048));
        assert!(a.height() <= 2048);
        assert_eq!(a.version(), 1);
    }

    #[test]
    fn generations_preserve_uv_until_boundary_and_recover_without_storm() {
        let budget = ByteBudget::new(2 * 64 * 64);
        let mut a = GlyphAtlas::with_budget(64, 64, 64 * 64, budget.clone()).unwrap();
        let other = GlyphAtlas::with_budget(64, 64, 64 * 64, budget.clone()).unwrap();
        let first = a.insert(&bmp(40, 40, 80));
        let revision = a.revision();
        assert_eq!(a.insert(&bmp(40, 40, 90)), a.fallback_rect());
        assert_eq!(a.revision(), revision);
        assert_eq!(tex_alpha(&a, first.u, first.v), 80);
        assert!(a.prepare_frame(101, 8192));
        assert_eq!(a.version(), 1);
        a.insert(&bmp(40, 40, 90));
        a.insert(&bmp(40, 40, 100));
        for _ in 0..30 {
            assert!(!a.prepare_frame(101, 8192));
        }
        assert_eq!(a.version(), 1);
        drop(other);
        assert!(
            !a.prepare_frame(101, 8192),
            "pane limit cannot recover by unrelated process release"
        );
        assert!(
            a.prepare_frame(102, 8192),
            "changed visible working set retries"
        );
        assert_ne!(a.insert(&bmp(20, 20, 100)), a.fallback_rect());
        assert_eq!(budget.used(), a.data.capacity());
        drop(a);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn dirty_history_is_independent_for_consumers_and_bounded() {
        let mut a = GlyphAtlas::new(512, 512);
        a.insert(&bmp(6, 9, 1));
        let revision = a.revision();
        let r = a.insert(&bmp(3, 2, 2));
        assert_eq!(a.dirty_since(revision), Some(r));
        assert_eq!(
            a.dirty_since(revision),
            Some(r),
            "one renderer cannot clear another's dirty state"
        );
        assert_eq!(a.dirty_since(a.revision()), None);
        for n in 0..300u32 {
            a.insert_coverage(4, 1, &n.to_le_bytes());
        }
        assert!(a.dirty.len() <= 256);
        assert_eq!(
            a.dirty_since(revision),
            Some(Rect {
                u: 0,
                v: 0,
                w: a.width(),
                h: a.height()
            })
        );
    }

    #[test]
    fn process_bitmap_budget_repeated_fill_drop_releases_exact_capacity() {
        let budget = ByteBudget::new(64 * 64);
        for _ in 0..20 {
            let a = GlyphAtlas::with_budget(64, 64, 64 * 64, budget.clone()).unwrap();
            assert_eq!(budget.used(), a.data.capacity());
            assert!(GlyphAtlas::with_budget(64, 64, 64 * 64, budget.clone()).is_err());
            drop(a);
            assert_eq!(budget.used(), 0);
        }
    }

    #[test]
    fn atlas_default_stops_at_device_safe_budget() {
        let mut atlas = GlyphAtlas::new(512, 512);
        let mut cov = vec![255u8; 40 * 40];
        for n in 0..10000u32 {
            cov[..4].copy_from_slice(&n.to_le_bytes());
            atlas.insert_coverage(40, 40, &cov);
        }
        assert!(
            atlas.height() <= 8192,
            "unbounded atlas height {}",
            atlas.height()
        );
        assert!(atlas.texture().len() <= 4 * 1024 * 1024);
    }

    use super::*;

    /// 测试位图:A 通道 = tag,RGB 白(灰度字形真实形态)。
    fn bmp(w: u32, h: u32, tag: u8) -> GlyphBitmap {
        GlyphBitmap::from_coverage(w, h, vec![tag; (w * h) as usize])
    }

    fn tex_alpha(a: &GlyphAtlas, x: u32, y: u32) -> u8 {
        a.texture()[(y * a.width() + x) as usize]
    }

    #[test]
    fn inserts_do_not_overlap() {
        let mut a = GlyphAtlas::new(128, 128);
        let r1 = a.insert(&bmp(10, 10, 1));
        let r2 = a.insert(&bmp(20, 12, 2));
        let r3 = a.insert(&bmp(5, 40, 3));
        for (ra, rb) in [(r1, r2), (r1, r3), (r2, r3)] {
            assert!(
                ra.u + ra.w <= rb.u
                    || rb.u + rb.w <= ra.u
                    || ra.v + ra.h <= rb.v
                    || rb.v + rb.h <= ra.v,
                "{ra:?} overlaps {rb:?}"
            );
        }
    }

    /// I2 零填充(M5a/T8):右/下 1px 恒零墨,后续字形从 +1 处起。
    #[test]
    fn insert_pads_zero_border_right_bottom() {
        let mut a = GlyphAtlas::new(64, 64);
        let r1 = a.insert(&bmp(10, 10, 0xff));
        let r2 = a.insert(&bmp(10, 10, 0xfe));
        assert_eq!(r2.u, r1.u + 11, "同 shelf 布局推进 = w+1(含填充)");
        assert_eq!(tex_alpha(&a, r1.u + 10, r1.v), 0, "右侧 padding 零墨");
        assert_eq!(tex_alpha(&a, r1.u, r1.v + 10), 0, "下侧 padding 零墨");
        // 页追加(grow)后填充保持:高字形触发追加页,旧条目原位
        let big = bmp(10, 200, 0xff); // 触发页追加
        let r3 = a.insert(&big);
        assert_eq!(
            tex_alpha(&a, r3.u + r3.w, r3.v),
            0,
            "追加页条目右 padding 零"
        );
        assert_eq!(
            tex_alpha(&a, r1.u + 10, r1.v),
            0,
            "旧条目原位,右 padding 仍零"
        );
        assert_eq!(
            a.texture().len(),
            (a.width() * a.height()) as usize,
            "R8 mono atlas (1 byte/pixel)"
        );
    }

    #[test]
    fn pixels_land_at_their_rect() {
        let mut a = GlyphAtlas::new(64, 64);
        let r = a.insert(&bmp(3, 2, 7));
        for y in 0..r.h {
            for x in 0..r.w {
                assert_eq!(tex_alpha(&a, r.u + x, r.v + y), 7, "coverage 落 A 通道");
            }
        }
    }

    /// 页追加契约(2026-10-08 根治重构):grow 后**条目原位不动**——
    /// 坐标逐位相等 + 内容原样,version 恒 0(无重排信号)。
    /// 这是四连发 bug 类的结构性死亡证明。
    #[test]
    fn growth_appends_page_and_never_moves_entries() {
        let mut a = GlyphAtlas::new(32, 32);
        let r1 = a.insert(&bmp(16, 16, 9));
        let r2 = a.insert(&bmp(16, 10, 6));
        let (v1, rev1) = (a.version(), a.revision());
        // 高度 30 的字形在 32 高图集放不下 → 追加一整页
        let r3 = a.insert(&bmp(16, 30, 5));
        assert_eq!(a.height(), 32 + 256, "追加整页 256");
        assert_eq!(a.version(), v1, "无重排:version 恒不变");
        assert!(a.revision() > rev1);
        // 旧条目坐标逐位不变:内容仍在原坐标即证(r1/r2 的 rect 在
        // 追加前后未被重算——页追加式下 insert 不触碰既有条目)
        for (r, tag) in [(r1, 9u8), (r2, 6u8), (r3, 5u8)] {
            for y in 0..r.h {
                for x in 0..r.w {
                    assert_eq!(tex_alpha(&a, r.u + x, r.v + y), tag, "{r:?} tag{tag}");
                }
            }
        }
        assert!(r3.v + r3.h > 32, "新条目必然伸入追加页(原 32 高放不下)");
    }

    /// 超宽字形守卫(页追加式):宽度恒定,超宽即快败(不静默死循环)。
    /// F8-03:单字形超限是局部事实——可见 fallback 但**不置 exhausted**
    /// (旧实现把"单字形超限"与"图集资源耗尽"混为一谈,本测试曾把该
    /// 错误行为锁死为断言,重建风暴因此被测试固化)。
    #[test]
    fn glyph_wider_than_atlas_has_visible_fallback() {
        let mut a = GlyphAtlas::new(16, 16);
        let rect = a.insert(&bmp(40, 8, 3));
        assert_eq!(rect, a.fallback_rect());
        assert!(!a.exhausted());
        assert!(a.texture().iter().any(|&v| v != 0));
    }

    /// F8-03 回归锁:单字形超限(mono/彩色几何)不得置 exhausted、不得
    /// 触发 frame 边界的全代重置(version 不变),图集容量不受影响。
    /// 真实配额耗尽的重建语义由
    /// `generations_preserve_uv_until_boundary_and_recover_without_storm`
    /// 锁定,两条通道保持互不污染。
    #[test]
    fn oversized_glyph_does_not_mark_generation_exhausted() {
        let mut a = GlyphAtlas::new(16, 16);
        let version = a.version();
        assert_eq!(
            a.insert_coverage(40, 8, &[3; 40 * 8]),
            a.fallback_rect(),
            "mono 几何超限落可见 fallback"
        );
        assert!(!a.exhausted());
        assert!(!a.prepare_frame(7, 8192), "无耗尽即无全代重置");
        assert_eq!(a.version(), version);
        assert_ne!(
            a.insert_coverage(6, 6, &[1; 36]),
            a.fallback_rect(),
            "图集仍正常接收字形"
        );
        // 彩色平面同款:宽度超 max_color_w(512)不置 exhausted
        let px = [7u8, 8, 9, 255].repeat(600 * 8);
        assert_eq!(a.insert_color(600, 8, &px), None, "彩色几何超限返回 None");
        assert!(!a.exhausted());
    }

    /// C1 回归锁:普通插入必须递增 revision(set_atlas 门控靠它重传),
    /// 且不动 version(那是重排信号,动了会白清 dwrite 缓存)。
    #[test]
    fn plain_insert_bumps_revision_without_repack() {
        let mut a = GlyphAtlas::new(64, 64);
        a.insert(&bmp(10, 10, 1));
        a.insert(&bmp(5, 5, 2));
        assert_eq!(a.version(), 0, "未触发 grow,不应发重排信号");
        assert_eq!(a.revision(), 2, "两次写入都算内容修订");
    }

    #[test]
    fn many_inserts_stay_consistent() {
        let mut a = GlyphAtlas::new(64, 64);
        let mut rects = Vec::new();
        for i in 0..200u8 {
            rects.push(a.insert(&bmp((i % 7 + 2) as u32, (i % 5 + 2) as u32, i)));
        }
        assert_eq!(a.texture().len(), (a.width() * a.height()) as usize);
        for (i, r) in rects.iter().enumerate() {
            assert!(
                r.u + r.w <= a.width() && r.v + r.h <= a.height(),
                "#{i} {r:?}"
            );
        }
    }

    #[test]
    #[ignore = "Round 2 atlas bulk insert benchmark"]
    fn bench_atlas_bulk_insert() {
        // 3000 distinct 12x18 coverage glyphs (typical CJK/symbol cold start)
        let glyphs: Vec<Vec<u8>> = (0..3000u32)
            .map(|n| {
                let mut cov = vec![128u8; 12 * 18];
                cov[..4].copy_from_slice(&n.to_le_bytes());
                cov[12 * 9..12 * 9 + 4].copy_from_slice(&n.wrapping_mul(2654435761).to_le_bytes());
                cov
            })
            .collect();
        let iters = 5usize;
        let t0 = std::time::Instant::now();
        let mut last_rev = 0u64;
        for _ in 0..iters {
            let mut a = GlyphAtlas::new(512, 512);
            for cov in &glyphs {
                let bmp = GlyphBitmap::from_coverage(12, 18, cov.clone());
                std::hint::black_box(a.insert(&bmp));
            }
            last_rev = a.revision();
        }
        let ms = t0.elapsed().as_secs_f64() * 1e3 / iters as f64;
        eprintln!("BENCH_ATLAS_INSERT insert_3000_ms={ms:.2} rev={last_rev}");
    }

    #[test]
    #[ignore = "Round 2 atlas direct insert_coverage benchmark"]
    fn bench_atlas_bulk_insert_coverage() {
        let glyphs: Vec<Vec<u8>> = (0..3000u32)
            .map(|n| {
                let mut cov = vec![128u8; 12 * 18];
                cov[..4].copy_from_slice(&n.to_le_bytes());
                cov[12 * 9..12 * 9 + 4].copy_from_slice(&n.wrapping_mul(2654435761).to_le_bytes());
                cov
            })
            .collect();
        let iters = 5usize;
        let t0 = std::time::Instant::now();
        let mut last_rev = 0u64;
        for _ in 0..iters {
            let mut a = GlyphAtlas::new(512, 512);
            for cov in &glyphs {
                std::hint::black_box(a.insert_coverage(12, 18, cov));
            }
            last_rev = a.revision();
        }
        let ms = t0.elapsed().as_secs_f64() * 1e3 / iters as f64;
        eprintln!("BENCH_ATLAS_INSERT_COV insert_3000_ms={ms:.2} rev={last_rev}");
    }

    #[test]
    fn insert_coverage_deduplicates_with_from_coverage_and_splits_distant_dirty_rects() {
        let mut a = GlyphAtlas::new(512, 512);
        let cov = vec![77u8; 10 * 12];
        let r1 = a.insert_coverage(10, 12, &cov);
        let rev = a.revision();
        let r2 = a.insert(&GlyphBitmap::from_coverage(10, 12, cov.clone()));
        assert_eq!(
            r1, r2,
            "insert_coverage and insert(from_coverage) must deduplicate"
        );
        assert_eq!(a.revision(), rev);
        // Distant shelves produce separate dirty rects instead of one giant bbox
        let tall = vec![99u8; 10 * 200];
        let _ = a.insert_coverage(10, 200, &tall);
        let rev2 = a.revision();
        let r_top = a.insert_coverage(8, 5, &[55u8; 40]);
        let r_bot = a.insert_coverage(8, 220, &vec![66u8; 8 * 220]);
        let mut rects = Vec::new();
        a.dirty_rects_since(rev2, &mut rects);
        assert_eq!(rects.len(), 2, "distant dirty rects stay split: {rects:?}");
        assert!(rects.contains(&r_top) && rects.contains(&r_bot));
    }

    #[test]
    fn color_plane_is_lazy_and_isolated_from_r8_mono_plane() {
        let mut a = GlyphAtlas::new(512, 512);
        assert_eq!(
            a.texture().len(),
            512 * 512,
            "R8 mono = 256 KiB (4x smaller)"
        );
        assert_eq!(
            a.color_height(),
            0,
            "color plane stays unallocated until needed"
        );
        assert!(a.color_texture().is_empty());
        let mono_rev = a.revision();
        let px = [255u8, 128, 64, 255].repeat(8 * 8);
        let r1 = a.insert_color(8, 8, &px).unwrap();
        assert_eq!(
            a.revision(),
            mono_rev,
            "color insert must not dirty mono plane"
        );
        assert!(a.color_height() > 0 && a.color_revision() > 0);
        let crev = a.color_revision();
        assert_eq!(
            a.insert_color(8, 8, &px),
            Some(r1),
            "color dedup reuses rect"
        );
        assert_eq!(a.color_revision(), crev);
        let off = ((r1.v * a.color_width() + r1.u) * 4) as usize;
        assert_eq!(&a.color_texture()[off..off + 4], &[255, 128, 64, 255]);
    }
}
