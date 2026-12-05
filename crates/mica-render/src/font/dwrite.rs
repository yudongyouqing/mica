//! DirectWrite 光栅化路由。仅 Windows(开发期以交叉 clippy 验证,真机冒烟在 T7);
//! API 形态对照 windows 0.62.2 生成绑定逐一核实(2026-09-22)。
//!
//! 家族链语义:按序找第一个含该字符的家族;缺家族整条跳过,全缺则 new 报错。
//! 空白字符与全链 miss 都路由到空白 GlyphInfo,不占图集。
//! 光栅化约定:NATURAL_SYMMETRIC + CLEARTYPE_3x1 纹理(每像素 3 字节),
//! 取 R 通道作 8 位灰度 coverage(合 R8 图集);基线原点取 (0,0),
//! 字形 bounds 按基线相对解读,offset_px = ascent + bounds.top。
//! 注意纹理类型必须匹配渲染模式——ALIASED_1x1 在 NATURAL 系下 bounds 恒空。

use std::mem::ManuallyDrop;

use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES,
    DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES, DWRITE_FONT_METRICS, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_GLYPH_IMAGE_FORMATS,
    DWRITE_GLYPH_IMAGE_FORMATS_COLR, DWRITE_GLYPH_METRICS, DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_SCRIPT_ANALYSIS,
    DWRITE_SCRIPT_SHAPES, DWRITE_SHAPING_GLYPH_PROPERTIES, DWRITE_SHAPING_TEXT_PROPERTIES,
    DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TYPOGRAPHIC_FEATURES, DWriteCreateFactory, IDWriteFactory,
    IDWriteFactory4, IDWriteFont, IDWriteFontCollection, IDWriteFontFace, IDWriteTextAnalyzer,
};
use windows::core::{BOOL, HSTRING, Interface};
use windows_numerics::Vector2;

use super::GlyphStyle;
use super::atlas::{GlyphAtlas, GlyphBitmap, GlyphFormat};
use super::metrics::FontMetrics;
use super::router::{BoundedCache, ClusterLayout, GlyphInfo, GlyphRouter};

/// 一个家族的四个样式面(plain/bold/italic/bold_italic;T7 起四态齐备),
/// 构造期即缓存对应 `IDWriteFontFace` 与 `design_units_per_em`,免热路径重复 CreateFontFace。
struct FamilyFaces {
    name: String,
    plain: IDWriteFont,
    plain_face: IDWriteFontFace,
    bold_face: IDWriteFontFace,
    italic_face: IDWriteFontFace,
    bold_italic_face: IDWriteFontFace,
    design_units_per_em: u16,
    /// 'M' 的 advance(design units)——等宽字体即 cell 宽
    max_advance_du: u32,
}

/// 跨 shaping 调用复用的暂存缓冲,消除每次 cache miss 的 9+ 次堆分配。
#[derive(Default)]
struct ShapeScratch {
    text: Vec<u16>,
    cluster_map: Vec<u16>,
    text_props: Vec<DWRITE_SHAPING_TEXT_PROPERTIES>,
    glyph_indices: Vec<u16>,
    glyph_props: Vec<DWRITE_SHAPING_GLYPH_PROPERTIES>,
    advances: Vec<f32>,
    offsets: Vec<DWRITE_GLYPH_OFFSET>,
    u16_bounds: Vec<usize>,
    char_at: Vec<usize>,
}

impl FamilyFaces {
    /// 该家族 plain 面是否含此字符(回退链探测;COM 失败按不含处理)。
    fn has_character(&self, ch: char) -> bool {
        // SAFETY: 常规 COM 调用,无指针出参
        unsafe {
            self.plain
                .HasCharacter(ch as u32)
                .is_ok_and(|b| b.as_bool())
        }
    }
}

/// Collapse the three horizontally offset ClearType samples symmetrically into `out`.
fn grayscale_coverage_into(raw: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let (chunks, _) = raw.as_chunks::<3>();
    out.reserve(chunks.len());
    for &[r, g, b] in chunks {
        out.push(((u16::from(r) + u16::from(g) + u16::from(b) + 1) / 3) as u8);
    }
}

/// Collapse the three horizontally offset ClearType samples symmetrically.
fn grayscale_coverage(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    grayscale_coverage_into(raw, &mut out);
    out
}

type RunCacheBucket = BoundedCache<std::sync::Arc<[char]>, Option<Vec<ClusterLayout>>>;

pub struct DwriteRouter {
    factory: IDWriteFactory,
    factory4: Option<IDWriteFactory4>,
    text_analyzer: Option<IDWriteTextAnalyzer>,
    families: Vec<FamilyFaces>,
    em_size_dip: f32,
    metrics: FontMetrics,
    /// 共享图集(Rc<RefCell>):终端路由与 strip UI 字体路由**共写同一
    /// 图集**——单次 draw 只绑一张纹理的硬约束(2026-10-12 共享图集
    /// 重构;此前每路由私有一份,strip 换 UI 字体必然两张图集)
    atlas: std::rc::Rc<std::cell::RefCell<GlyphAtlas>>,
    /// Generation sentinel; both caches are invalid after frame-boundary reset.
    last_atlas_version: u64,
    /// ASCII (0..128 × 4 样式) 与 UI advance 直映快表:O(1) 数组索引免 HashMap 与 LRU 指针更新;
    /// 图集换代时随 `cache` 同步清空。
    ascii_cache: [[Option<GlyphInfo>; 128]; 4],
    ascii_advance: [f32; 128],
    cache: BoundedCache<(char, u8), GlyphInfo>,
    /// Font-only UI advances; bounded and charged to the shared character budget.
    advance_cache: BoundedCache<char, f32>,
    /// 连字 shaping(M2b/T4):启动探测(主字体对 =>/>= 系列产合成字形)
    /// 不通过则整条 route_run 走 None,行为与 M2a 完全一致
    ligatures: bool,
    /// 按 style_bits(0..4) 分桶的连字缓存:key 为 `Box<[char]>`,支持 `&[char]`
    /// 零分配借用查询;值为 `None` 表示该段无连字(命中零克隆直回退线性逐字)。
    run_caches: [RunCacheBucket; 4],
    shape_scratch: ShapeScratch,
    /// 光栅化复用缓冲(ClearType 3x1 + R8 coverage):消除每次冷字形光栅化的 3 次堆分配。
    raster_raw: Vec<u8>,
    raster_cov: Vec<u8>,
}

/// 缓存键的样式位:bold=bit0,italic=bit1。
fn style_bits(s: GlyphStyle) -> u8 {
    u8::from(s.bold) | (u8::from(s.italic) << 1)
}

fn blank_glyph() -> GlyphInfo {
    GlyphInfo {
        uv: [0.0; 4],
        size_px: [0.0; 2],
        offset_px: [0.0; 2],
        color: false,
    }
}

/// 码点 → glyph index(0 = .notdef)。原始指针形签名(0.62 无 GetGlyphIndicesW)。
fn glyph_index_for(face: &IDWriteFontFace, ch: char) -> anyhow::Result<u16> {
    let code = [ch as u32];
    let mut idx = [0u16];
    // SAFETY: 一进一出,指针与计数严格对应
    unsafe { face.GetGlyphIndices(code.as_ptr(), 1, idx.as_mut_ptr())? };
    Ok(idx[0])
}

/// 已缓存 face → 非零字形索引;.notdef 与 COM 失败都归 None(供 plain 面回退)。
fn cached_face_with_glyph(face: &IDWriteFontFace, ch: char) -> Option<(IDWriteFontFace, u16)> {
    let glyph = glyph_index_for(face, ch).ok()?;
    (glyph != 0).then(|| (face.clone(), glyph))
}

impl DwriteRouter {
    /// 启动期轻量字体度量探测:仅解析首命中家族的 plain 面并记录可用家族名,
    /// 不分配 1 MiB `GlyphAtlas`、不创建粗斜体面、不做连字 COM 探测。
    pub fn measure_metrics(
        font_size_pt: f32,
        families: &[&str],
    ) -> anyhow::Result<(FontMetrics, Vec<String>)> {
        let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)? };
        let mut collection: Option<IDWriteFontCollection> = None;
        // SAFETY: 出参由本侧 Option 承接;checkForUpdates=false 免重扫系统字体注册表
        unsafe { factory.GetSystemFontCollection(&mut collection, false)? };
        let collection = collection.ok_or_else(|| anyhow::anyhow!("no system font collection"))?;

        let em_size_dip = font_size_pt * 96.0 / 72.0;
        let mut names = Vec::new();
        let mut metrics = None;
        for name in families {
            let wide: HSTRING = (*name).into();
            let mut index = 0u32;
            let mut exists = BOOL::default();
            // SAFETY: index/exists 出参由本侧持有
            unsafe { collection.FindFamilyName(&wide, &mut index, &mut exists)? };
            if !exists.as_bool() {
                continue;
            }
            if metrics.is_none() {
                // SAFETY: index 来自 FindFamilyName 的成功探测
                let family = unsafe { collection.GetFontFamily(index)? };
                let plain = unsafe {
                    family.GetFirstMatchingFont(
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                    )?
                };
                let plain_face = unsafe { plain.CreateFontFace()? };
                let mut dm = DWRITE_FONT_METRICS::default();
                unsafe { plain.GetMetrics(&mut dm) };
                let m_idx = [glyph_index_for(&plain_face, 'M')?];
                let mut gm = [DWRITE_GLYPH_METRICS::default()];
                unsafe {
                    plain_face.GetDesignGlyphMetrics(m_idx.as_ptr(), 1, gm.as_mut_ptr(), false)?;
                }
                metrics = Some(FontMetrics::from_dwrite(
                    dm.ascent,
                    dm.descent,
                    dm.lineGap,
                    dm.designUnitsPerEm,
                    em_size_dip,
                    gm[0].advanceWidth,
                ));
            }
            names.push((*name).to_string());
        }
        let metrics =
            metrics.ok_or_else(|| anyhow::anyhow!("no font family resolved from {families:?}"))?;
        Ok((metrics, names))
    }

    /// 共享图集路由(2026-10-12):与既有路由共写同一图集——strip UI
    /// 字体路由与终端路由的绑定方式;单 draw 单纹理的硬约束
    pub fn new_with_atlas(
        font_size_pt: f32,
        families: &[&str],
        atlas: std::rc::Rc<std::cell::RefCell<GlyphAtlas>>,
    ) -> anyhow::Result<Self> {
        let mut r = Self::new_internal(
            font_size_pt,
            families,
            Some(atlas),
            DWRITE_FONT_WEIGHT_NORMAL,
            false,
        )?;
        // 版本哨兵对齐共享图集当前值(其上已有终端字形——不能误清)
        r.last_atlas_version = r.atlas.borrow().version();
        Ok(r)
    }

    /// 图集句柄(Rc 克隆)——窗口内建兄弟路由用
    pub fn shared_atlas(&self) -> std::rc::Rc<std::cell::RefCell<GlyphAtlas>> {
        std::rc::Rc::clone(&self.atlas)
    }

    pub fn new(font_size_pt: f32, families: &[&str]) -> anyhow::Result<Self> {
        Self::new_internal(
            font_size_pt,
            families,
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            false,
        )
    }
    /// Select a real UI font weight; terminal constructors retain regular faces.
    pub fn new_ui(
        font_size_pt: f32,
        families: &[&str],
        weight: u16,
        atlas: Option<std::rc::Rc<std::cell::RefCell<GlyphAtlas>>>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (100..=900).contains(&weight),
            "UI font weight must be 100..900"
        );
        let mut router = Self::new_internal(
            font_size_pt,
            families,
            atlas,
            DWRITE_FONT_WEIGHT(i32::from(weight)),
            true,
        )?;
        router.last_atlas_version = router.atlas.borrow().version();
        Ok(router)
    }
    fn new_internal(
        font_size_pt: f32,
        families: &[&str],
        atlas: Option<std::rc::Rc<std::cell::RefCell<GlyphAtlas>>>,
        normal_weight: DWRITE_FONT_WEIGHT,
        is_ui: bool,
    ) -> anyhow::Result<Self> {
        // SAFETY: 工厂创建,T 由 turbofish 指定
        let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)? };
        let factory4 = factory.cast::<IDWriteFactory4>().ok();
        let text_analyzer = unsafe { factory.CreateTextAnalyzer().ok() };
        let mut collection: Option<IDWriteFontCollection> = None;
        // SAFETY: 出参由本侧 Option 承接;checkForUpdates=false 免每次新建标签/分屏重扫系统字体注册表
        unsafe { factory.GetSystemFontCollection(&mut collection, false)? };
        let collection = collection.ok_or_else(|| anyhow::anyhow!("no system font collection"))?;

        let em_size_dip = font_size_pt * 96.0 / 72.0;
        let mut resolved = Vec::new();
        let mut head_dm = None;
        for name in families {
            let wide: HSTRING = (*name).into();
            let mut index = 0u32;
            let mut exists = BOOL::default();
            // SAFETY: index/exists 出参由本侧持有
            unsafe { collection.FindFamilyName(&wide, &mut index, &mut exists)? };
            if !exists.as_bool() {
                continue; // 回退链语义:家族缺失就跳过
            }
            // SAFETY: index 来自 FindFamilyName 的成功探测
            let family = unsafe { collection.GetFontFamily(index)? };
            let pick = |weight: DWRITE_FONT_WEIGHT, style: DWRITE_FONT_STYLE| unsafe {
                family.GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, style)
            };
            let plain = pick(normal_weight, DWRITE_FONT_STYLE_NORMAL)?;
            let bold = pick(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL)?;
            // SAFETY: IDWriteFont::CreateFontFace 无额外前提;构造期缓存避免热路径重复建 COM 对象
            let plain_face = unsafe { plain.CreateFontFace()? };
            let bold_face = unsafe { bold.CreateFontFace()? };
            // UI 顶栏仅使用常规/粗体(活跃标签),跳过 italic/bold_italic COM 字体面创建
            let (italic_face, bold_italic_face) = if is_ui {
                (plain_face.clone(), bold_face.clone())
            } else {
                let italic = pick(normal_weight, DWRITE_FONT_STYLE_ITALIC)?;
                let bold_italic = pick(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_ITALIC)?;
                unsafe { (italic.CreateFontFace()?, bold_italic.CreateFontFace()?) }
            };
            let mut dm = DWRITE_FONT_METRICS::default();
            // SAFETY: GetMetrics 无 Result,只填充本侧结构体
            unsafe { plain.GetMetrics(&mut dm) };
            // 等宽判定用的 'M' advance(design units)
            let m_idx = [glyph_index_for(&plain_face, 'M')?];
            let mut gm = [DWRITE_GLYPH_METRICS::default()];
            // SAFETY: 一组度量出参,计数 1
            unsafe { plain_face.GetDesignGlyphMetrics(m_idx.as_ptr(), 1, gm.as_mut_ptr(), false)? };
            let max_advance_du = gm[0].advanceWidth;
            head_dm.get_or_insert(dm); // 首个家族的度量是格子尺寸的来源
            resolved.push(FamilyFaces {
                name: (*name).to_string(),
                plain,
                plain_face,
                bold_face,
                italic_face,
                bold_italic_face,
                design_units_per_em: dm.designUnitsPerEm.max(1),
                max_advance_du,
            });
        }
        if resolved.is_empty() {
            anyhow::bail!("no font family resolved from {families:?}");
        }
        let head_dm = head_dm.expect("resolved families checked non-empty");
        let metrics = FontMetrics::from_dwrite(
            head_dm.ascent,
            head_dm.descent,
            head_dm.lineGap,
            head_dm.designUnitsPerEm,
            em_size_dip,
            resolved[0].max_advance_du,
        );
        // 连字探测(D16):UI 路由不需要编程连字,跳过探测省去全部 COM shaping 往返;
        // 终端路由探测全家族(链中任一支持连字即启用)。
        let mut shape_scratch = ShapeScratch::default();
        let ligature_family = if is_ui {
            None
        } else {
            text_analyzer.as_ref().and_then(|analyzer| {
                resolved.iter().find(|f| {
                    probe_ligatures(analyzer, &f.plain_face, em_size_dip, &mut shape_scratch)
                })
            })
        };
        let ligatures = ligature_family.is_some();
        if let Some(f) = ligature_family {
            eprintln!("ligatures: enabled for {}", f.name);
        }
        let shaping_budget = super::atlas::shaping_budget();
        Ok(Self {
            factory,
            factory4,
            text_analyzer,
            families: resolved,
            ligatures,
            em_size_dip,
            metrics,
            // 512 固定宽:覆盖 400pt 级极端字形且守卫不触发;行距对齐
            // 512*4=2048 % 256==0 ✓。页追加式下宽度永不再变(u 稳定)
            atlas: match atlas {
                Some(atlas) => atlas,
                None => std::rc::Rc::new(std::cell::RefCell::new(GlyphAtlas::try_new(512, 512)?)),
            },
            last_atlas_version: 0,
            ascii_cache: [[None; 128]; 4],
            ascii_advance: [f32::NAN; 128],
            cache: BoundedCache::new(1024 * 1024, 8192, super::atlas::character_budget()),
            advance_cache: BoundedCache::new(16 * 1024, 256, super::atlas::character_budget()),
            run_caches: std::array::from_fn(|_| {
                BoundedCache::new(512 * 1024, 256, shaping_budget.clone())
            }),
            shape_scratch,
            raster_raw: Vec::new(),
            raster_cov: Vec::new(),
        })
    }

    fn replacement(&mut self) -> GlyphInfo {
        let rect = self.atlas.borrow_mut().insert(&GlyphBitmap {
            width: u32::MAX,
            height: u32::MAX,
            pixels: Vec::new(),
            format: GlyphFormat::Coverage,
        });
        GlyphInfo {
            uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            size_px: [self.metrics.cell_width, self.metrics.line_height],
            offset_px: [0.0, 0.0],
            color: false,
        }
    }
    fn raster_dimensions_ok(w: u32, h: u32) -> bool {
        w < 512 && h < 8192 && w.checked_mul(h).is_some_and(|n| n <= 512 * 512)
    }
    fn sync_generation(&mut self) {
        let version = self.atlas.borrow().version();
        if version != self.last_atlas_version {
            self.ascii_cache = [[None; 128]; 4];
            self.cache.clear();
            for rc in &mut self.run_caches {
                rc.clear();
            }
            self.last_atlas_version = version;
        }
    }
    #[cfg(test)]
    fn run_cache_len(&self) -> usize {
        self.run_caches.iter().map(BoundedCache::len).sum()
    }
    #[cfg(test)]
    pub(crate) fn enable_ligatures_for_test(&mut self) {
        self.ligatures = true;
    }
    /// Must precede building grid, strip and overlay for this atlas.
    pub fn prepare_frame(&mut self, fingerprint: u64, max_dimension: u32) -> bool {
        let changed = self
            .atlas
            .borrow_mut()
            .prepare_frame(fingerprint, max_dimension);
        self.sync_generation();
        changed
    }
    pub fn needs_resource_recovery(&self) -> bool {
        self.atlas.borrow().exhausted()
    }

    pub fn font_size_pt(&self) -> f32 {
        self.em_size_dip * 72.0 / 96.0
    }

    pub fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    pub fn atlas(&self) -> std::cell::Ref<'_, GlyphAtlas> {
        self.atlas.borrow()
    }

    /// app 每帧比对此修订号,变了才 `Renderer::set_atlas`——内容变更
    /// (普通 insert 或 grow)都得重传,与是否重排无关。
    pub fn atlas_revision(&self) -> u64 {
        self.atlas.borrow().revision()
    }

    /// Layout generation: app must fully rebuild row instances when it changes.
    /// Append-only growth changes content revision, never existing pixel UVs.
    pub fn atlas_version(&self) -> u64 {
        self.atlas.borrow().version()
    }

    pub fn families_in_use(&self) -> Vec<String> {
        self.families.iter().map(|f| f.name.clone()).collect()
    }

    fn family_for(&self, ch: char) -> Option<&FamilyFaces> {
        self.families.iter().find(|f| f.has_character(ch))
    }

    /// 真光栅化:失败(None)由 route 落空白兜底并同样进缓存。
    fn rasterize(&mut self, ch: char, style: GlyphStyle) -> Option<GlyphInfo> {
        if matches!(ch, ' ' | '\u{0}') {
            return Some(blank_glyph());
        }
        let family = self.family_for(ch)?;
        // 样式面候选级联(T7):bold+italic 先专面,miss 降级保样式优先级
        // italic > bold(斜体信息比粗细更难从字形回推);再 miss 回退 plain
        let candidates: &[&IDWriteFontFace] = match (style.bold, style.italic) {
            (true, true) => &[
                &family.bold_italic_face,
                &family.italic_face,
                &family.bold_face,
            ],
            (true, false) => &[&family.bold_face],
            (false, true) => &[&family.italic_face],
            _ => &[],
        };
        let mut hit = None;
        for f in candidates {
            if let Some(pair) = cached_face_with_glyph(f, ch) {
                hit = Some(pair);
                break;
            }
        }
        // 全部样式面 miss(如斜体面缺 CJK)→ 回退家族 plain 面;
        // plain 也 miss(None)即全链空白,交 route 兜底
        let (face, glyph) = match hit {
            Some(pair) => pair,
            None => cached_face_with_glyph(&family.plain_face, ch)?,
        };

        // 彩色路径(M2b/T3):ASCII 字形不含 COLR 彩色图层,直接跳过免 COM 失败往返;
        // 非 ASCII 走 COLR 探测(缓存兜底)。
        if !ch.is_ascii()
            && let Some(info) = self.rasterize_color(&face, glyph)
        {
            return Some(info);
        }

        let em = self.em_size_dip;
        let offset = DWRITE_GLYPH_OFFSET {
            advanceOffset: 0.0,
            ascenderOffset: 0.0,
        };
        let mut run = DWRITE_GLYPH_RUN {
            // ManuallyDrop:结构体要求;分析完成后手动 take 释放引用计数
            fontFace: ManuallyDrop::new(Some(face)),
            fontEmSize: em,
            glyphCount: 1,
            glyphIndices: &glyph,
            glyphAdvances: &em, // 分析器只用索引渲染形状;advance 由度量侧决定格子
            glyphOffsets: &offset,
            isSideways: BOOL::default(),
            bidiLevel: 0,
        };
        // 基线原点取 (0,0):bounds 的"基线相对 vs 绝对"两种语义在原点为 0 时数值重合
        // SAFETY: run 各指针均指向本侧存活数据;pixelsPerDip=1 ⇒ DIP 即像素;
        // DEFAULT 非法于此调用(MSDN),对称灰度 AA 正合 R8 图集
        let analysis = unsafe {
            self.factory.CreateGlyphRunAnalysis(
                &run,
                1.0,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                0.0,
                0.0,
            )
        };
        // SAFETY: 无论成败先取回 face 所有权——错误路径同样不漏引用计数
        // (run 之后不再使用)
        drop(unsafe { ManuallyDrop::take(&mut run.fontFace) });
        let analysis = analysis.ok()?;

        // SAFETY: 常规查询。纹理类型必须匹配渲染模式:NATURAL_SYMMETRIC 下
        // ALIASED_1x1 的 bounds 恒空(每字符都落空白兜底 → 全屏无墨,黑屏);
        // CLEARTYPE_3x1 每像素 3 字节,取 R 通道即 8 位灰度 coverage
        let bounds = unsafe {
            analysis
                .GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1)
                .ok()?
        };
        let (w, h) = (
            (bounds.right - bounds.left).max(0),
            (bounds.bottom - bounds.top).max(0),
        );
        if w == 0 || h == 0 {
            return Some(blank_glyph()); // 空字形(如组合符单发)不占图集
        }
        let (w, h) = (w as u32, h as u32);
        if !Self::raster_dimensions_ok(w, h) {
            return Some(self.replacement());
        }
        let raw_len = w as usize * h as usize * 3; // 3x1:RGB 亚像素
        self.raster_raw.clear();
        self.raster_raw.resize(raw_len, 0);
        // SAFETY: 缓冲恰好 bounds 大小 × 3 字节/像素
        unsafe {
            analysis
                .CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut self.raster_raw)
                .ok()?
        };
        grayscale_coverage_into(&self.raster_raw, &mut self.raster_cov);
        let rect = self
            .atlas
            .borrow_mut()
            .insert_coverage(w, h, &self.raster_cov);
        // 字形相对格左上:水平 = bounds.left;垂直 = ascent + bounds.top(top 为负 = 基线上方)
        // UV = 纹素坐标(2026-10-08 页追加式):shader 用 globals.atlas_size
        // 归一——高度追加不再改变既有条目的采样位置
        Some(GlyphInfo {
            uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            size_px: [w as f32, h as f32],
            offset_px: [bounds.left as f32, self.metrics.ascent + bounds.top as f32],
            color: false,
        })
    }

    /// 连字合成字形光栅化:单 glyph run(advance=总宽),灰度同款路径。
    /// 失败兜底 blank(该连字不显示,好过崩)。
    fn rasterize_ligature(
        &mut self,
        face: &IDWriteFontFace,
        glyph: u16,
        advance: f32,
    ) -> GlyphInfo {
        // SAFETY: 与 rasterize 同款 run/analysis/bounds/texture 序
        unsafe {
            let glyphs = [glyph];
            let advances = [advance];
            let offsets = [DWRITE_GLYPH_OFFSET {
                advanceOffset: 0.0,
                ascenderOffset: 0.0,
            }];
            let mut run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(face.clone())),
                fontEmSize: self.em_size_dip,
                glyphCount: 1,
                glyphIndices: glyphs.as_ptr(),
                glyphAdvances: advances.as_ptr(),
                glyphOffsets: offsets.as_ptr(),
                isSideways: BOOL::default(),
                bidiLevel: 0,
            };
            let analysis = self.factory.CreateGlyphRunAnalysis(
                &run,
                1.0,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                0.0,
                0.0,
            );
            drop(ManuallyDrop::take(&mut run.fontFace));
            let analysis = match analysis {
                Ok(a) => a,
                Err(_) => return blank_glyph(),
            };
            let bounds = match analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) {
                Ok(b) => b,
                Err(_) => return blank_glyph(),
            };
            let (w, h) = (
                (bounds.right - bounds.left).max(0),
                (bounds.bottom - bounds.top).max(0),
            );
            if w == 0 || h == 0 {
                return blank_glyph();
            }
            if !Self::raster_dimensions_ok(w as u32, h as u32) {
                return self.replacement();
            }
            let raw_len = (w * h) as usize * 3;
            self.raster_raw.clear();
            self.raster_raw.resize(raw_len, 0);
            if analysis
                .CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut self.raster_raw)
                .is_err()
            {
                return blank_glyph();
            }
            grayscale_coverage_into(&self.raster_raw, &mut self.raster_cov);
            let rect =
                self.atlas
                    .borrow_mut()
                    .insert_coverage(w as u32, h as u32, &self.raster_cov);
            GlyphInfo {
                uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
                size_px: [w as f32, h as f32],
                offset_px: [bounds.left as f32, self.metrics.ascent + bounds.top as f32],
                color: false,
            }
        }
    }

    /// COLR 彩色字形(M2b/T3):Factory4::TranslateColorGlyphRun 拿层
    /// 枚举器(每层自带 glyphRun 子集 + runColor——调色板已被上游解析),
    /// 逐层以灰度同款 analysis 光栅出 coverage mask,再 over 合成进
    /// union 画布(非预乘存储,shader 侧 fg 白直通原色)。
    /// 非彩色字形:TranslateColorGlyphRun 报错 → None → 回灰度。
    fn rasterize_color(&mut self, face: &IDWriteFontFace, glyph: u16) -> Option<GlyphInfo> {
        let factory4 = self.factory4.as_ref()?;
        let glyphs = [glyph];
        let advances = [self.em_size_dip];
        let offsets = [DWRITE_GLYPH_OFFSET {
            advanceOffset: 0.0,
            ascenderOffset: 0.0,
        }];
        let mut run = DWRITE_GLYPH_RUN {
            fontFace: ManuallyDrop::new(Some(face.clone())),
            fontEmSize: self.em_size_dip,
            glyphCount: 1,
            glyphIndices: glyphs.as_ptr(),
            glyphAdvances: advances.as_ptr(),
            glyphOffsets: offsets.as_ptr(),
            isSideways: BOOL::default(),
            bidiLevel: 0,
        };
        let enumerator = unsafe {
            factory4.TranslateColorGlyphRun(
                Vector2 { X: 0.0, Y: 0.0 },
                &run,
                None,
                DWRITE_GLYPH_IMAGE_FORMATS(DWRITE_GLYPH_IMAGE_FORMATS_COLR.0),
                DWRITE_MEASURING_MODE_NATURAL,
                None,
                0,
            )
        };
        drop(unsafe { ManuallyDrop::take(&mut run.fontFace) });
        let enumerator = enumerator.ok()?;

        // 逐层:coverage mask + 层色(层指针只在 MoveNext 前有效,即取即拷)
        let mut layers: Vec<(windows::Win32::Foundation::RECT, Vec<u8>, [f32; 4])> = Vec::new();
        loop {
            let more = unsafe { enumerator.MoveNext().ok()? };
            if !more.as_bool() {
                break;
            }
            let run1_ptr = unsafe { enumerator.GetCurrentRun().ok()? };
            // DWRITE_GLYPH_RUN 非 Copy(ManuallyDrop 字段):按引用借,不移出;
            // runColor 是 4×f32 的 Copy 结构
            let color = unsafe { (*run1_ptr).Base.runColor };
            // SAFETY: 层 run 的指针参数在此块内有效(枚举器缓冲未动)
            let analysis = unsafe {
                self.factory.CreateGlyphRunAnalysis(
                    &(*run1_ptr).Base.glyphRun,
                    1.0,
                    None,
                    DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                    DWRITE_MEASURING_MODE_NATURAL,
                    0.0,
                    0.0,
                )
            }
            .ok()?;
            let bounds = unsafe {
                analysis
                    .GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1)
                    .ok()?
            };
            let (bw, bh) = (
                (bounds.right - bounds.left).max(0),
                (bounds.bottom - bounds.top).max(0),
            );
            if bw == 0 || bh == 0 {
                continue; // 空层跳过
            }
            let retained_coverage: usize = layers
                .iter()
                .map(|(_, coverage, _)| coverage.capacity())
                .sum();
            if retained_coverage.saturating_add((bw as usize).saturating_mul(bh as usize))
                > 512 * 512
                || layers.len() >= 64
                || !Self::raster_dimensions_ok(bw as u32, bh as u32)
            {
                return Some(self.replacement());
            }
            let mut raw = vec![0u8; (bw * bh) as usize * 3];
            unsafe {
                analysis
                    .CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut raw)
                    .ok()?
            };
            let coverage = grayscale_coverage(&raw);
            layers.push((bounds, coverage, [color.r, color.g, color.b, color.a]));
        }
        if layers.is_empty() {
            return None;
        }

        // union 画布
        let mut u = layers[0].0;
        for (b, _, _) in &layers[1..] {
            u.left = u.left.min(b.left);
            u.top = u.top.min(b.top);
            u.right = u.right.max(b.right);
            u.bottom = u.bottom.max(b.bottom);
        }
        let (uw, uh) = ((u.right - u.left).max(1), (u.bottom - u.top).max(1));
        if !Self::raster_dimensions_ok(uw as u32, uh as u32) {
            return Some(self.replacement());
        }
        let mut canvas = vec![0f32; (uw * uh) as usize * 4]; // 预乘 RGBA f32 合成,落盘前去预乘
        for (b, coverage, rgba) in layers {
            let color = rgba.map(|c| c.clamp(0.0, 1.0));
            for y in 0..(b.bottom - b.top).max(0) {
                for x in 0..(b.right - b.left).max(0) {
                    let cov = coverage[(y * (b.right - b.left) + x) as usize] as f32 / 255.0;
                    if cov <= 0.0 {
                        continue;
                    }
                    let sa = color[3] * cov; // 层有效 alpha
                    let cx = (b.left - u.left + x) as usize;
                    let cy = (b.top - u.top + y) as usize;
                    let i = (cy * uw as usize + cx) * 4;
                    let da = canvas[i + 3];
                    canvas[i] = color[0] * sa + canvas[i] * (1.0 - sa);
                    canvas[i + 1] = color[1] * sa + canvas[i + 1] * (1.0 - sa);
                    canvas[i + 2] = color[2] * sa + canvas[i + 2] * (1.0 - sa);
                    canvas[i + 3] = sa + da * (1.0 - sa);
                }
            }
        }
        let mut pixels = vec![0u8; canvas.len()];
        let (packed, _) = pixels.as_chunks_mut::<4>();
        let (floats, _) = canvas.as_chunks::<4>();
        for (dst, src) in packed.iter_mut().zip(floats.iter()) {
            let a = src[3].clamp(0.0, 1.0);
            if a > 0.0 {
                // 着色器按 straight-alpha 做 mix(bg, rgb * fg, a),需从预乘还原
                dst[0] = ((src[0] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                dst[1] = ((src[1] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                dst[2] = ((src[2] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                dst[3] = (a * 255.0).round() as u8;
            }
        }
        let bmp = GlyphBitmap {
            width: uw as u32,
            height: uh as u32,
            pixels,
            format: GlyphFormat::ColorRgba,
        };
        let rect = self.atlas.borrow_mut().insert(&bmp);
        Some(GlyphInfo {
            uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            size_px: [uw as f32, uh as f32],
            offset_px: [u.left as f32, self.metrics.ascent + u.top as f32],
            color: true,
        })
    }

    /// 整段 shaping 内部实现:
    /// - `None` = shaping 未执行或失败(sprite / `!ligatures` / 超长 / COM 失败)
    /// - `Some(None)` = shaping 成功且无连字合并(零 `Vec<ClusterLayout>` 分配)
    /// - `Some(Some(layouts))` = 存在真实连字 cluster
    fn shape_run_cached(
        &mut self,
        chars: &[char],
        style: GlyphStyle,
    ) -> Option<Option<Vec<ClusterLayout>>> {
        self.sync_generation();
        if !self.ligatures || chars.len() < 2 || chars.len() > 4096 {
            return None;
        }
        // 精灵覆盖的字符不得进 shaping:整形直出字体字形,绕过精灵的
        // 格子精确几何(Claude logo 的连续块字符段曾整段被吃,渲染成
        // 空白/未对齐块;逐字路由让精灵与字体字形按字符混排)
        if chars.iter().any(|&c| crate::font::sprite::covers(c as u32)) {
            return None;
        }
        let bucket = usize::from(style_bits(style));
        if let Some(hit) = self.run_caches[bucket].get_borrowed(chars) {
            return Some(hit.clone());
        }
        let analyzer = self.text_analyzer.as_ref()?.clone();
        // 段首字符选面(与 route 同语义:样式面缺字形回退 plain)
        let face = {
            let family = self.family_for(*chars.first()?)?;
            match (style.bold, style.italic) {
                (true, true) => family.bold_italic_face.clone(),
                (true, false) => family.bold_face.clone(),
                (false, true) => family.italic_face.clone(),
                (false, false) => family.plain_face.clone(),
            }
        };
        let shaped = shape_run_into(
            &analyzer,
            &face,
            self.em_size_dip,
            chars,
            &mut self.shape_scratch,
        );
        let has_merged = match shaped {
            ShapeOutcome::Failed => return None,
            ShapeOutcome::NoLigature => false,
            ShapeOutcome::Merged => true,
        };
        if !has_merged {
            let key: std::sync::Arc<[char]> = std::sync::Arc::from(chars);
            let bytes = key.len() * std::mem::size_of::<char>() + 64;
            self.run_caches[bucket].insert(key, None, bytes);
            return Some(None);
        }

        // cluster 遍历:cluster_map 的值跳变处 = 新 cluster;cluster 的
        // u16 起止换回 char 位数(chars 的 utf16 前缀长对照)
        self.shape_scratch.u16_bounds.clear();
        self.shape_scratch.u16_bounds.reserve(chars.len() + 1);
        self.shape_scratch.u16_bounds.push(0usize);
        for &c in chars {
            let last = *self.shape_scratch.u16_bounds.last().unwrap();
            self.shape_scratch.u16_bounds.push(last + c.len_utf16());
        }
        let total_u16 = *self.shape_scratch.u16_bounds.last().unwrap();
        self.shape_scratch.char_at.clear();
        self.shape_scratch.char_at.resize(total_u16 + 1, 0);
        for (ci, &b) in self.shape_scratch.u16_bounds.iter().enumerate() {
            self.shape_scratch.char_at[b] = ci;
        }

        let mut layouts: Vec<ClusterLayout> = Vec::with_capacity(chars.len());
        let mut any_ligature = false;
        let mut u = 0usize; // 当前 u16 位
        let text_len = self.shape_scratch.cluster_map.len();
        while u < text_len {
            let start_glyph = self.shape_scratch.cluster_map[u] as usize;
            // cluster 吞到 map 值跳变处(或结尾)
            let mut v = u;
            while v < text_len && self.shape_scratch.cluster_map[v] as usize == start_glyph {
                v += 1;
            }
            // cluster 的 glyph 集:map 值 == start_glyph 的区间对应的 glyph
            // 起始位是 start_glyph,终止位 = 下一 cluster 的起始 map 值
            let next_glyph = if v < text_len {
                self.shape_scratch.cluster_map[v] as usize
            } else {
                self.shape_scratch.glyph_indices.len()
            };
            let cluster_chars =
                self.shape_scratch.char_at[v].saturating_sub(self.shape_scratch.char_at[u]);
            if cluster_chars == 0 {
                return None;
            }
            if v - u >= 2 && cluster_chars >= 2 && next_glyph > start_glyph {
                // 连字 cluster(多字符并成 ≥1 glyph):光栅化合成字形,
                // 宽 = 该 cluster 所有 glyph advance 之和
                let advance: f32 = self.shape_scratch.advances[start_glyph..next_glyph]
                    .iter()
                    .sum();
                let glyph_id = self.shape_scratch.glyph_indices[start_glyph];
                let info = self.rasterize_ligature(&face, glyph_id, advance);
                layouts.push(ClusterLayout {
                    len: cluster_chars,
                    glyph: Some(info),
                });
                any_ligature = true;
            } else {
                // 常规:逐字符 cluster(BMP 一 u16 一 char)
                for _ in 0..cluster_chars {
                    layouts.push(ClusterLayout {
                        len: 1,
                        glyph: None,
                    });
                }
            }
            u = v;
        }
        let key: std::sync::Arc<[char]> = std::sync::Arc::from(chars);
        if !any_ligature {
            let bytes = key.len() * std::mem::size_of::<char>() + 64;
            self.run_caches[bucket].insert(key, None, bytes);
            return Some(None);
        }
        let bytes = key.len() * std::mem::size_of::<char>()
            + layouts.capacity() * std::mem::size_of::<ClusterLayout>()
            + 512;
        self.run_caches[bucket].insert(key, Some(layouts.clone()), bytes);
        Some(Some(layouts))
    }
}

impl GlyphRouter for DwriteRouter {
    fn ui_advance(&mut self, ch: char) -> Option<f32> {
        if ch.is_ascii() {
            let v = self.ascii_advance[ch as usize];
            if !v.is_nan() {
                return Some(v);
            }
        }
        if let Some(advance) = self.advance_cache.get(&ch).copied() {
            if ch.is_ascii() {
                self.ascii_advance[ch as usize] = advance;
            }
            return Some(advance);
        }
        let family = self.family_for(ch)?;
        let glyph = glyph_index_for(&family.plain_face, ch).ok()?;
        if glyph == 0 {
            return None;
        }
        let mut glyph_metrics = DWRITE_GLYPH_METRICS::default();
        // SAFETY: face/glyph are resolved together and outputs live for the call.
        unsafe {
            family
                .plain_face
                .GetDesignGlyphMetrics(&glyph, 1, &mut glyph_metrics, false)
                .ok()?;
        }
        let advance = glyph_metrics.advanceWidth as f32 * self.em_size_dip
            / f32::from(family.design_units_per_em);
        self.advance_cache.insert(ch, advance, 64);
        if ch.is_ascii() {
            self.ascii_advance[ch as usize] = advance;
        }
        Some(advance)
    }

    fn has_ligatures(&self) -> bool {
        self.ligatures
    }

    /// 整段 shaping(连字,D16):保留完整契约(无连字也返回逐字 cluster 表)。
    fn route_run(&mut self, chars: &[char], style: GlyphStyle) -> Option<Vec<ClusterLayout>> {
        match self.shape_run_cached(chars, style)? {
            Some(layouts) => Some(layouts),
            None => Some(vec![
                ClusterLayout {
                    len: 1,
                    glyph: None
                };
                chars.len()
            ]),
        }
    }

    /// 渲染热路径入口:无连字时返回 None(零 Vec 分配/零克隆),直接走线性逐字路由。
    fn route_run_ligatures(
        &mut self,
        chars: &[char],
        style: GlyphStyle,
    ) -> Option<Vec<ClusterLayout>> {
        self.shape_run_cached(chars, style).flatten()
    }

    fn route(&mut self, ch: char, style: GlyphStyle) -> GlyphInfo {
        self.sync_generation();
        let bits = style_bits(style);
        if ch.is_ascii()
            && let Some(g) = self.ascii_cache[usize::from(bits)][ch as usize]
        {
            return g;
        }
        let key = (ch, bits);
        if let Some(g) = self.cache.get(&key) {
            let info = *g;
            if ch.is_ascii() {
                self.ascii_cache[usize::from(bits)][ch as usize] = Some(info);
            }
            return info;
        }
        // sprite face(2026-10-07):制表符/方块/几何/盲文/Powerline 程序化
        // 绘制——精确几何天然无缝,优先于字体(字体墨迹与格子差几像素,
        // 曾致 TUI 边框"一块一块")。不在精灵范围 → 字体路径
        if crate::font::sprite::covers(ch as u32)
            && !Self::raster_dimensions_ok(
                self.metrics.cell_width.ceil() as u32,
                self.metrics.line_height.ceil() as u32,
            )
        {
            return self.replacement();
        }
        if let Some((pw, ph, cov)) =
            crate::font::sprite::draw(ch as u32, self.metrics.cell_width, self.metrics.line_height)
        {
            let rect = self.atlas.borrow_mut().insert_coverage(pw, ph, &cov);
            let info = GlyphInfo {
                uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
                size_px: [self.metrics.cell_width, self.metrics.line_height],
                offset_px: [0.0, 0.0],
                color: false,
            };
            // 契约(GlyphRouter 文档):同 必须命中缓存同值——不入缓
            // 会每帧重画重插,图集无限膨胀+重排,revision 逐帧变把未脏行
            // 的缓存 UV 全部作废(乱码)乃至纹理爆掉(黑屏/崩)。
            // 2026-10-07 sprite 首版漏了这条,真机十分钟翻车
            self.cache.insert(key, info, 512);
            if ch.is_ascii() {
                self.ascii_cache[usize::from(bits)][ch as usize] = Some(info);
            }
            return info;
        }
        let mut info = self.rasterize(ch, style).unwrap_or_else(blank_glyph);
        // 制表符/方块元素对齐格子(2026-10-07):字体自带的 ┌(8×14)对
        // 9.6×21.12 的格竖向差 7px——拐角接不上竖线、UI 呈"一块一块拼"
        // (用户实测 Claude Code)。终端标准技巧:把这两区字形强拉对齐
        // 格子——横线宽=格宽、竖线高=格高、拐角/T/十字满格、半块按
        // 码位定义吸附半格。WT/kitty 同款。
        // 超宽 PUA 图标收缩(2026-10-07):Nerd 图标(F408 等)的字体墨宽
        // 是格宽近两倍(其 advance 本为 2 格),而上游码宽表判 PUA 单宽
        // ——不缩会溢出到邻格被后画字形切碎(用户所见"方格子")。等比
        // 缩进单格、水平居中。E0B0-E0D4(Powerline 三角/圆帽)除外:
        // 其墨迹跨格是刻意的桥接设计,缩了反而断缝。
        // (正解=宽度表按路由字体 advance 判,留 1.1)
        let cw = self.metrics.cell_width;
        let is_bridge = matches!(ch, '\u{E0B0}'..='\u{E0D4}');
        if !is_bridge && ('\u{E000}'..='\u{F8FF}').contains(&ch) && info.size_px[0] > cw * 1.3 {
            let scale = cw / info.size_px[0];
            let new_h = info.size_px[1] * scale;
            info.offset_px[0] += (info.size_px[0] - cw) / 2.0;
            info.offset_px[1] += (info.size_px[1] - new_h) / 2.0;
            info.size_px = [cw, new_h];
        }
        self.cache.insert(key, info, 512);
        if ch.is_ascii() {
            self.ascii_cache[usize::from(bits)][ch as usize] = Some(info);
        }
        info
    }
}

/// 启动连字探测:任一序列 shaping 后存在合并 cluster ⇒ 字体支持连字。
fn probe_ligatures(
    analyzer: &IDWriteTextAnalyzer,
    face: &IDWriteFontFace,
    em: f32,
    scratch: &mut ShapeScratch,
) -> bool {
    for seq in ["=>", ">=", "!=", "->", "=="] {
        let chars: Vec<char> = seq.chars().collect();
        if matches!(
            shape_run_into(analyzer, face, em, &chars, scratch),
            ShapeOutcome::Merged
        ) && scratch.glyph_indices.len() < chars.len()
        {
            return true;
        }
    }
    false
}

enum ShapeOutcome {
    Failed,
    NoLigature,
    Merged,
}

/// shaping 核心(复用 `ShapeScratch`,无连字合并时跳过 `GetGlyphPlacements`)。
/// script analysis 用零值(拉丁近似):等宽编程连字全是 ASCII,探针通过即视为可用。
fn shape_run_into(
    analyzer: &IDWriteTextAnalyzer,
    face: &IDWriteFontFace,
    em: f32,
    chars: &[char],
    scratch: &mut ShapeScratch,
) -> ShapeOutcome {
    unsafe {
        scratch.text.clear();
        scratch.text.reserve(chars.len());
        for &c in chars {
            let mut buf = [0u16; 2];
            scratch.text.extend_from_slice(c.encode_utf16(&mut buf));
        }
        let text_len = scratch.text.len();
        let script = DWRITE_SCRIPT_ANALYSIS {
            script: 0,
            shapes: DWRITE_SCRIPT_SHAPES(0),
        };
        scratch.cluster_map.clear();
        scratch.cluster_map.resize(text_len, 0);
        scratch.text_props.clear();
        scratch
            .text_props
            .resize(text_len, DWRITE_SHAPING_TEXT_PROPERTIES::default());
        scratch.glyph_indices.clear();
        scratch.glyph_indices.resize(text_len, 0);
        scratch.glyph_props.clear();
        scratch
            .glyph_props
            .resize(text_len, DWRITE_SHAPING_GLYPH_PROPERTIES::default());
        let mut actual: u32 = 0;
        // 显式开 liga+calt:编程连字(=> 等)是上下文替换,DWrite 的
        // 默认特性集不启用它——这是探测成败的关键参数
        let mut features = [
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES,
                parameter: 1,
            },
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES,
                parameter: 1,
            },
        ];
        let typo = [DWRITE_TYPOGRAPHIC_FEATURES {
            features: features.as_mut_ptr(),
            featureCount: features.len() as u32,
        }];
        let range_lens = [text_len as u32];
        let typo_ptr: *const DWRITE_TYPOGRAPHIC_FEATURES = &typo[0];
        if analyzer
            .GetGlyphs(
                windows::core::PCWSTR(scratch.text.as_ptr()),
                text_len as u32,
                face,
                false,
                false,
                &script,
                None,
                None,
                Some(&typo_ptr),
                Some(range_lens.as_ptr()),
                1,
                text_len as u32,
                scratch.cluster_map.as_mut_ptr(),
                scratch.text_props.as_mut_ptr(),
                scratch.glyph_indices.as_mut_ptr(),
                scratch.glyph_props.as_mut_ptr(),
                &mut actual,
            )
            .is_err()
        {
            return ShapeOutcome::Failed;
        }
        scratch.glyph_indices.truncate(actual as usize);
        // 没有任何相邻 u16 共享同一 cluster_map 值 ⇒ 绝无连字合并,跳过 GetGlyphPlacements
        let has_merged = scratch.cluster_map.windows(2).any(|w| w[0] == w[1]);
        if !has_merged {
            return ShapeOutcome::NoLigature;
        }
        scratch.advances.clear();
        scratch.advances.resize(actual as usize, 0.0);
        scratch.offsets.clear();
        scratch
            .offsets
            .resize(actual as usize, DWRITE_GLYPH_OFFSET::default());
        if analyzer
            .GetGlyphPlacements(
                windows::core::PCWSTR(scratch.text.as_ptr()),
                scratch.cluster_map.as_ptr(),
                scratch.text_props.as_mut_ptr(),
                text_len as u32,
                scratch.glyph_indices.as_ptr(),
                scratch.glyph_props.as_ptr(),
                actual,
                face,
                em,
                false,
                false,
                &script,
                None,
                Some(&typo_ptr),
                Some(range_lens.as_ptr()),
                1,
                scratch.advances.as_mut_ptr(),
                scratch.offsets.as_mut_ptr(),
            )
            .is_err()
        {
            return ShapeOutcome::Failed;
        }
        ShapeOutcome::Merged
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_modifier_icons_have_visible_glyphs() {
        let mut router =
            DwriteRouter::new_ui(9.5, &["Segoe UI", "Segoe UI Symbol"], 400, None).unwrap();
        for ch in ['⌃', '⇧', '⎇', '⊞'] {
            let glyph = router.route(ch, GlyphStyle::PLAIN);
            assert!(
                glyph.size_px[0] > 0.0 && glyph.size_px[1] > 0.0,
                "missing keyboard icon {ch}"
            );
        }
    }

    #[test]
    fn ui_semibold_selects_real_font_face_without_bolding_terminal_font() {
        let normal = super::DwriteRouter::new(11.0, &["Segoe UI"]).unwrap();
        let ui = super::DwriteRouter::new_ui(11.0, &["Segoe UI"], 600, None).unwrap();
        // SAFETY: resolved DirectWrite font objects are valid COM references.
        unsafe {
            assert_eq!(
                normal.families[0].plain.GetWeight(),
                super::DWRITE_FONT_WEIGHT_NORMAL
            );
            assert_eq!(ui.families[0].plain.GetWeight().0, 600);
        }
    }
    #[test]
    fn ui_font_uses_natural_advances_without_changing_terminal_cell_metrics() {
        let mut router = super::DwriteRouter::new(9.5, &["Segoe UI"]).unwrap();
        let cell = router.metrics().cell_width;
        let wide = super::GlyphRouter::ui_advance(&mut router, 'W').unwrap();
        let narrow = super::GlyphRouter::ui_advance(&mut router, 'i').unwrap();
        let space = super::GlyphRouter::ui_advance(&mut router, ' ').unwrap();
        assert!(wide > narrow * 1.5 && space > 0.0);
        assert_eq!(
            super::GlyphRouter::ui_advance(&mut router, 'i'),
            Some(narrow)
        );
        assert_eq!(router.metrics().cell_width, cell);
        assert_eq!(router.advance_cache.len(), 3);
    }
    #[test]
    fn unique_long_runs_obey_byte_budget_and_oversized_input_falls_back_to_characters() {
        let mut r = super::DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.ligatures = true;
        for n in 0..64 {
            let text: Vec<char> = format!("{:>3000} value_{n}", "a").chars().collect();
            assert!(
                super::GlyphRouter::route_run(&mut r, &text, super::GlyphStyle::PLAIN).is_some()
            );
        }
        assert!(
            r.run_cache_len() < 64,
            "byte budget must evict below the entry ceiling"
        );
        let retained = r.run_cache_len();
        assert!(
            super::GlyphRouter::route_run(&mut r, &vec!['a'; 4097], super::GlyphStyle::PLAIN)
                .is_none()
        );
        assert_eq!(r.run_cache_len(), retained);
        assert!(super::GlyphRouter::route(&mut r, 'a', super::GlyphStyle::PLAIN).size_px[0] > 0.0);
    }

    #[test]
    fn shared_grid_strip_generation_clears_character_and_shaping_caches() {
        let budget = super::super::atlas::ByteBudget::new(512 * 512 * 4);
        let atlas = std::rc::Rc::new(std::cell::RefCell::new(
            super::GlyphAtlas::with_budget(512, 512, 512 * 512 * 4, budget).unwrap(),
        ));
        let mut grid =
            super::DwriteRouter::new_with_atlas(12.0, &["Consolas"], atlas.clone()).unwrap();
        let mut strip =
            super::DwriteRouter::new_with_atlas(9.5, &["Consolas"], atlas.clone()).unwrap();
        grid.ligatures = true;
        super::GlyphRouter::route(&mut grid, 'A', super::GlyphStyle::PLAIN);
        super::GlyphRouter::route(&mut strip, 'B', super::GlyphStyle::PLAIN);
        super::GlyphRouter::route_run(&mut grid, &['a', 'b'], super::GlyphStyle::PLAIN);
        assert!(grid.run_cache_len() > 0);
        let identity = atlas.borrow().identity();
        atlas
            .borrow_mut()
            .insert(&super::GlyphBitmap::from_coverage(
                500,
                500,
                vec![255; 500 * 500],
            ));
        atlas
            .borrow_mut()
            .insert(&super::GlyphBitmap::from_coverage(
                500,
                500,
                vec![255; 500 * 500],
            ));
        assert!(grid.prepare_frame(10, 8192));
        assert_eq!(grid.cache.len(), 0);
        assert_eq!(grid.run_cache_len(), 0);
        super::GlyphRouter::route(&mut strip, 'C', super::GlyphStyle::PLAIN);
        assert_eq!(
            strip.cache.len(),
            1,
            "sibling router lazily discards its old generation"
        );
        assert_eq!(atlas.borrow().identity(), identity);
        assert_eq!(atlas.borrow().version(), 1);
        let fresh_dpi = super::DwriteRouter::new(18.0, &["Consolas"]).unwrap();
        assert_ne!(
            fresh_dpi.atlas().identity(),
            identity,
            "DPI rebuild cannot collide at equal revision"
        );
        assert_eq!(fresh_dpi.atlas().revision(), 0);
    }

    #[test]
    fn shaping_unique_lines_have_bounded_cache() {
        let mut r = super::DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.ligatures = true; // exercise cache even when installed font probe is negative
        for n in 0..2048 {
            let text: Vec<char> = format!("unique_{n:08} => value").chars().collect();
            assert!(
                super::GlyphRouter::route_run(&mut r, &text, super::GlyphStyle::PLAIN).is_some()
            );
        }
        assert!(
            r.run_cache_len() <= 1024,
            "unique full-text keys must be evicted"
        );
    }

    #[test]
    #[ignore = "local reproducible resource probe"]
    fn resource_baseline_probe() {
        let start = std::time::Instant::now();
        let mut routers = Vec::new();
        for pane in 0..40 {
            let mut r =
                super::DwriteRouter::new(12.0, &["Consolas", "Microsoft YaHei", "Segoe UI Emoji"])
                    .unwrap();
            for code in 0x4e00..0x4e00 + 2000 {
                let _ = super::GlyphRouter::route(
                    &mut r,
                    char::from_u32(code).unwrap(),
                    super::GlyphStyle::PLAIN,
                );
            }
            if pane == 0 {
                eprintln!(
                    "baseline pane: {} atlas bytes, {} character cache entries, shaping enabled={}",
                    r.atlas().texture().len(),
                    r.cache.len(),
                    r.ligatures
                );
            }
            routers.push(r);
        }
        eprintln!(
            "baseline 40 panes / 2000 CJK: {} atlas bytes, elapsed {:?}",
            routers
                .iter()
                .map(|r| r.atlas().texture().len())
                .sum::<usize>(),
            start.elapsed()
        );
    }

    use super::*;
    /// sprite 契约锁(2026-10-07 翻车复盘):同 字形路由必须缓存命中
    /// ——重复 route 的 revision 不得再变(否则图集逐帧膨胀+重排,未脏行
    /// 缓存 UV 全作废 = 部分乱码乃至黑屏崩)
    #[test]
    fn sprite_routes_are_cached() {
        let mut r = DwriteRouter::new(12.0, &["JetBrains Mono", "Cascadia Mono"]).unwrap();
        let rev1 = r.atlas_revision();
        let a = r.route('\u{2500}', crate::font::GlyphStyle::PLAIN);
        let rev2 = r.atlas_revision();
        let b = r.route('\u{2500}', crate::font::GlyphStyle::PLAIN);
        let rev3 = r.atlas_revision();
        assert_eq!(a, b, "同字符两次路由同值");
        assert!(rev2 > rev1, "首次路由应插图集");
        assert_eq!(rev2, rev3, "重复路由必须命中缓存,不得再插图集");
    }

    /// 真机回归锁:光栅化链必须产出有墨字形。曾经 ALIASED_1x1 纹理配
    /// NATURAL_SYMMETRIC 模式 bounds 恒空,每字符都落空白兜底——
    /// 背景照画、全屏无墨,症状是"黑屏"(T7 冒烟发现的)。
    #[test]
    fn rasterize_yields_inked_glyphs() {
        let mut r = DwriteRouter::new(12.0, crate::font::DEFAULT_FAMILIES).expect("router");
        for ch in ['A', 'a', '0', '中'] {
            let g = r.route(ch, GlyphStyle::PLAIN);
            assert!(
                g.size_px[0] > 0.0 && g.size_px[1] > 0.0,
                "{ch:?} 字形尺寸为零(blank 兜底泄漏)"
            );
            assert!(
                g.uv[2] > 0.0 && g.uv[3] > 0.0,
                "{ch:?} uv 尺寸为零(blank 兜底泄漏)"
            );
        }
        let atlas = r.atlas();
        let ink = atlas.texture().iter().filter(|&&p| p > 0).count();
        assert!(ink > 0, "图集无墨:路由未产出任何位图");
    }

    /// bold 面回归锁:bold 样式必须路由到与 plain 不同的字形位图。
    /// (T7 冒烟发现 bold 不变粗时先跑此测试分诊:红了说明 GetFirstMatchingFont
    /// 对 BOLD weight 回落到了 regular 面——家族缺 bold 变体;绿了说明
    /// 终端侧链路完好,问题在输入侧没发出 SGR 1。)
    #[test]
    fn bold_face_gives_distinct_glyph() {
        let mut r = DwriteRouter::new(12.0, crate::font::DEFAULT_FAMILIES).expect("router");
        let plain = r.route('B', GlyphStyle::PLAIN);
        let bold = r.route(
            'B',
            GlyphStyle {
                bold: true,
                italic: false,
            },
        );
        assert!(
            plain.uv != bold.uv || plain.size_px != bold.size_px,
            "bold 与 plain 字形位图相同:.bold 面未生效(GetFirstMatchingFont 回落?)"
        );
    }

    /// T7:bold+italic 三态互异——(true,_) 吞 italic 的回归锁。
    /// 注意主链 Cascadia Mono 无斜体轴?有( italic 由系统合成或家族自带),
    /// 断言按位图差异;Cascadia 系四态位图实际互异。
    #[test]
    fn bold_italic_face_distinct_from_single_styles() {
        let mut r = DwriteRouter::new(12.0, crate::font::DEFAULT_FAMILIES).expect("router");
        let bi = r.route(
            'B',
            GlyphStyle {
                bold: true,
                italic: true,
            },
        );
        let bold = r.route(
            'B',
            GlyphStyle {
                bold: true,
                italic: false,
            },
        );
        let italic = r.route(
            'B',
            GlyphStyle {
                bold: false,
                italic: true,
            },
        );
        let differs = |a: crate::font::router::GlyphInfo, b: crate::font::router::GlyphInfo| {
            a.uv != b.uv || a.size_px != b.size_px
        };
        assert!(
            differs(bi, bold),
            "bold_italic 与 bold 位图相同:专面未生效(加载或级联失效)"
        );
        assert!(
            differs(bi, italic),
            "bold_italic 与 italic 位图相同:粗体维度丢失"
        );
    }

    /// 字形几何落在格内:offset + 尺寸以格左上为参照,不越出格子行高。
    #[test]
    fn glyph_geometry_stays_within_line() {
        let mut r = DwriteRouter::new(12.0, crate::font::DEFAULT_FAMILIES).expect("router");
        let m = r.metrics();
        for ch in ['A', 'g', '中'] {
            let g = r.route(ch, GlyphStyle::PLAIN);
            let top = g.offset_px[1];
            let bottom = top + g.size_px[1];
            assert!(
                top >= 0.0 && bottom <= m.line_height + 1.0,
                "{ch:?} 纵向越界: top={top} bottom={bottom} line={}",
                m.line_height
            );
        }
    }
}
