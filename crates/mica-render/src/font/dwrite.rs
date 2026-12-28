//! DirectWrite 光栅化路由。仅 Windows(开发期以交叉 clippy 验证,真机冒烟在 T7);
//! API 形态对照 windows 0.62.2 生成绑定逐一核实(2026-09-22)。
//!
//! 家族链语义:按序找第一个含该字符的家族;缺家族整条跳过,全缺则 new 报错。
//! F8-01:配置链全 miss 后走系统字体集合回退(逐家族 HasCharacter 探测,
//! 结果按码位缓存,负结果同样缓存);系统集合也无才落可见 "?"(tofu),
//! 链外文字(阿拉伯/希伯来/泰/谚文)不再渲染为不可见空白。
//! F8-05:光栅化瞬时 COM 失败与"确定无字"拆分——失败不入缓存、下次查询
//! 重试(自愈窗口),并以 5s 节流日志告警一次。
//! L9:HasCharacter 层(家族能力查询)COM 失败也归"未知"——不落任何负
//! 缓存,仅"配置链 + 系统集合全序零失败确认无字"才落 Missing→"?" 永久
//! 缓存;深层光栅 Failed 重试加 500ms 短 TTL 负缓存,系统性 DWrite 故障
//! 期不再每帧重做整链 COM 探测(F8-05 审计点名的未闭合层)。
//! F8-06:配置链存在缺失家族时,受控刷新系统字体集合(checkForUpdates=true)
//! 后重试——运行期新装字体不再对热重载不可见;全命中路径零额外开销。
//! L10 正解(leftover_render.md L10 迁移前提解除):配置链 miss 后首选
//! DirectWrite 官方回退链 `IDWriteFontFallback::MapCharacters`(DWrite 内部
//! 按脚本的回退优先表,非"名字排序")——本 crate 以 `windows::core::implement`
//! 提供 `IDWriteTextAnalysisSource` 最小 COM 实现(单码位 UTF-16 文本 +
//! 用户默认 locale + 无数字替换);工厂层回退对象取 `IDWriteFactory2::
//! GetSystemFontFallback`(任务原记 Factory2::GetFontFallback 属
//! IDWriteTextFormat1、Factory3::CreateFontFallback 属 FontFallbackBuilder,
//! 工厂层系统回退唯一入口即此 API)。
//! 映射命中家族按显示名去重挂既有回退池、按码位入 fallback_map 缓存;
//! 映射未命中(无字体/无字形,系统回退对未分配码位常回默认字体)或回退
//! 对象缺失时退回既有"系统集合逐家族扫描"兜底,行为不回归。L9 三态与
//! TTL 纪律保持:COM 失败 = Unknown,不落任何负缓存。
//! 空白字符路由到空白 GlyphInfo,不占图集。
//! 光栅化约定:NATURAL_SYMMETRIC + CLEARTYPE_3x1 纹理(每像素 3 字节),
//! 取 R 通道作 8 位灰度 coverage(合 R8 图集);基线原点取 (0,0),
//! 字形 bounds 按基线相对解读,offset_px = ascent + bounds.top。
//! 注意纹理类型必须匹配渲染模式——ALIASED_1x1 在 NATURAL 系下 bounds 恒空。

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Globalization::GetUserDefaultLocaleName;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES,
    DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES, DWRITE_FONT_METRICS, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_GLYPH_IMAGE_FORMATS,
    DWRITE_GLYPH_IMAGE_FORMATS_COLR, DWRITE_GLYPH_METRICS, DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_READING_DIRECTION,
    DWRITE_READING_DIRECTION_LEFT_TO_RIGHT, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
    DWRITE_SCRIPT_ANALYSIS, DWRITE_SCRIPT_SHAPES, DWRITE_SHAPING_GLYPH_PROPERTIES,
    DWRITE_SHAPING_TEXT_PROPERTIES, DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TYPOGRAPHIC_FEATURES,
    DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteFactory4, IDWriteFont,
    IDWriteFontCollection, IDWriteFontFace, IDWriteFontFallback, IDWriteFontFamily,
    IDWriteNumberSubstitution, IDWriteTextAnalysisSource, IDWriteTextAnalysisSource_Impl,
    IDWriteTextAnalyzer,
};
use windows::core::{BOOL, HSTRING, Interface, PCWSTR};
use windows_numerics::Vector2;

use super::GlyphStyle;
use super::atlas::GlyphAtlas;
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
    /// F8-01 系统级字形回退:构造期集合(可能已经 F8-06 受控刷新)+ 已解析
    /// 回退家族池(Arc:池增长不移移地址)+ 码位映射(负结果同样缓存)。
    fallback_collection: IDWriteFontCollection,
    fallback_pool: Vec<std::sync::Arc<FamilyFaces>>,
    fallback_map: BoundedCache<char, Option<u16>>,
    /// L10 正解:DirectWrite 官方回退链对象(`IDWriteFactory2::
    /// GetSystemFontFallback` 取的系统回退配置,即 DWrite 内置按脚本回退
    /// 优先表)。None(接口缺失/创建失败,如 Win8.1 前)时整体退回既有
    /// 集合扫描路径。
    font_fallback: Option<IDWriteFontFallback>,
    /// F8-05:光栅化瞬时失败日志节流标记(5s 窗口)。
    last_raster_failure_log: Option<std::time::Instant>,
    /// L9:深层光栅 Failed 的短 TTL 负缓存(键 = (char, style_bits),值 =
    /// 上次失败时刻)。系统性 DWrite 故障期,失败字符至多每 TTL 重做一次
    /// 整链 COM 探测;过期恢复重试自愈,再失败则刷新时刻。不持图集数据,
    /// 换代无需清空。
    failed_retry: BoundedCache<(char, u8), std::time::Instant>,
    /// L9:失败重试 TTL 时长(测试可注入 0 = 恢复"下次查询即重试"语义)。
    raster_retry_ttl: std::time::Duration,
    /// L9 行为锁注入点(仅测试构建):HasCharacter 层剩余注入"未知"次数。
    /// F8-05 的 `test_fail_next_rasterize` 在深层光栅顶部,盖不住能力查询层。
    #[cfg(test)]
    test_fail_has_character: std::cell::Cell<u32>,
    /// F8-05 行为锁注入点(仅测试构建):置 true 时下一次 rasterize 返回 Failed。
    #[cfg(test)]
    test_fail_next_rasterize: bool,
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

/// `rasterize` 的三态结果(F8-01/F8-05 语义拆分;此前全部失败汇入同一
/// `None` → blank 且恒缓存,瞬时 COM 故障即永久不可见):
/// - `Glyph`:成功(含空白字符/空墨字形 → blank,均语义正确,可缓存)
/// - `Missing`:配置链 + 系统集合均无此字(确定事实)→ route 以可见
///   "?"(replacement)缓存兜底,不再静默空白
/// - `Failed`:COM 瞬时失败 → route 不缓存、短 TTL 内 "?" 兜底(L9),
///   过期重试自愈
enum RasterOutcome {
    Glyph(GlyphInfo),
    Missing,
    Failed,
}

/// F8-01 系统回退解析三态(L9 拆分"确定无字"与"探测失败"):
/// - `Found(idx)`:池/系统集合命中(池下标)
/// - `Absent`:全序扫描零 COM 失败确认无字——确定事实,可落负缓存
/// - `Unknown`:探测途中遇 COM 瞬时失败——未知,不落任何缓存(下次重试)
enum FallbackOutcome {
    Found(u16),
    Absent,
    Unknown,
}

/// L9:深层光栅失败的重试节流窗。系统性 DWrite 故障(服务重启/内存压力)
/// 期间,整屏失败字符若每帧重做"链扫描(≤8 次 HasCharacter COM)+
/// glyph index + 一次失败 COM 调用",即每帧数百次 COM 往返;TTL 窗内直接
/// 以可见 "?" 兜底,过期后恢复重试自愈窗口。
const RASTER_RETRY_TTL: std::time::Duration = std::time::Duration::from_millis(500);

/// 码点 → glyph index(0 = .notdef)。原始指针形签名(0.62 无 GetGlyphIndicesW)。
fn glyph_index_for(face: &IDWriteFontFace, ch: char) -> anyhow::Result<u16> {
    let code = [ch as u32];
    let mut idx = [0u16];
    // SAFETY: 一进一出,指针与计数严格对应
    unsafe { face.GetGlyphIndices(code.as_ptr(), 1, idx.as_mut_ptr())? };
    Ok(idx[0])
}

/// 家族解析结果:(命中的 (name, index) 列表, 缺失名列表)。
type FamilyResolution = (Vec<(String, u32)>, Vec<String>);

/// 按名解析集合中的家族下标:命中的 (name, index) 与缺失名分开返回。
fn resolve_family_indexes(
    collection: &IDWriteFontCollection,
    families: &[&str],
) -> anyhow::Result<FamilyResolution> {
    let mut hits = Vec::new();
    let mut misses = Vec::new();
    for name in families {
        let wide: HSTRING = (*name).into();
        let mut index = 0u32;
        let mut exists = BOOL::default();
        // SAFETY: index/exists 出参由本侧持有
        unsafe { collection.FindFamilyName(&wide, &mut index, &mut exists)? };
        if exists.as_bool() {
            hits.push(((*name).to_string(), index));
        } else {
            misses.push((*name).to_string());
        }
    }
    Ok((hits, misses))
}

/// F8-06 节流:进程级"上次系统集合刷新"时刻(unix 毫秒)。
fn collection_refresh_marker() -> &'static AtomicU64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    &LAST
}
/// 刷新最小间隔:装字体→改配置的用户操作间隔远大于此,而热重载可能
/// 连续触发——刷新是增量检查但仍有注册表 IO,必须节流防风暴。
const COLLECTION_REFRESH_MIN_INTERVAL_MS: u64 = 3000;

/// F8-06:系统字体集合是进程级快照(SHARED factory + checkForUpdates=false),
/// 运行期新装的字体对热重载不可见,直到进程重启。家族链存在缺失名时
/// (最高频场景即"装完字体立刻启用"),用 checkForUpdates=true 做一次
/// 受控增量刷新;进程级节流,启动全命中路径零额外开销。
/// 返回 Some = 调用方应按新集合**全量重解析**(刷新后家族索引可能位移)。
fn refresh_collection_if_missed(
    factory: &IDWriteFactory,
    misses: &[String],
) -> Option<IDWriteFontCollection> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = collection_refresh_marker().load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < COLLECTION_REFRESH_MIN_INTERVAL_MS {
        return None;
    }
    collection_refresh_marker().store(now.max(1), Ordering::Relaxed);
    let mut collection: Option<IDWriteFontCollection> = None;
    // SAFETY: 出参由本侧 Option 承接;checkForUpdates=true 增量检查运行期新装字体
    if unsafe { factory.GetSystemFontCollection(&mut collection, true) }.is_err() {
        return None;
    }
    let refreshed = collection?;
    eprintln!("Mica: system font collection refreshed (missed families: {misses:?})");
    Some(refreshed)
}

/// 用户默认 locale(null 终止 UTF-16,含终止符);取不到退 "en-US"。
/// 进程级 OnceLock:kernel32 调用一次,MapCharacters 冷路径不再重复系统调用。
fn user_locale_utf16() -> Vec<u16> {
    static LOCALE: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
    LOCALE
        .get_or_init(|| {
            let mut buf = [0u16; 128]; // LOCALE_NAME_MAX_LENGTH = 85,留余量
            // SAFETY: 缓冲按容量传入;返回值 = 含 null 终止符的拷贝长度,0 = 失败
            let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
            if len > 0 && (len as usize) <= buf.len() {
                buf[..len as usize].to_vec()
            } else {
                "en-US\0".encode_utf16().collect()
            }
        })
        .clone()
}

/// L10 正解:`IDWriteTextAnalysisSource` 最小 COM 实现(`windows::core::
/// implement` 生成 vtable),只服务 `MapCharacters` 的单码位查询——
/// 文本即该码位的 UTF-16 编码,locale 取用户默认区域(退 en-US),
/// 数字替换恒无(码位回退不涉数字整形)。文本方法全按 MSDN 语义:
/// 越界位置返回 NULL/0,越界前位置同;reading direction 恒 LTR(终端)。
#[windows::core::implement(IDWriteTextAnalysisSource)]
struct FallbackTextSource {
    text: Vec<u16>,
    /// null 终止的 UTF-16 locale(textLength 出参按不含终止符计)
    locale: Vec<u16>,
}

impl FallbackTextSource {
    /// 构造查询单个码位的 COM 分析源(接口句柄)。
    fn for_char(ch: char) -> IDWriteTextAnalysisSource {
        let mut buf = [0u16; 2];
        Self {
            text: ch.encode_utf16(&mut buf).to_vec(),
            locale: user_locale_utf16(),
        }
        .into()
    }
}

impl IDWriteTextAnalysisSource_Impl for FallbackTextSource_Impl {
    fn GetTextAtPosition(
        &self,
        textposition: u32,
        textstring: *mut *mut u16,
        textlength: *mut u32,
    ) -> windows::core::Result<()> {
        let start = textposition as usize;
        let (ptr, len) = if start < self.text.len() {
            let slice = &self.text[start..];
            (slice.as_ptr(), slice.len())
        } else {
            (std::ptr::null(), 0)
        };
        // SAFETY: 两个出参由调用方(DWrite)持有;ptr 指向存活缓冲
        unsafe {
            *textstring = ptr.cast_mut();
            *textlength = len as u32;
        }
        Ok(())
    }

    fn GetTextBeforePosition(
        &self,
        textposition: u32,
        textstring: *mut *mut u16,
        textlength: *mut u32,
    ) -> windows::core::Result<()> {
        let end = (textposition as usize).min(self.text.len());
        let (ptr, len) = if end == 0 {
            (std::ptr::null(), 0)
        } else {
            let slice = &self.text[..end];
            (slice.as_ptr(), slice.len())
        };
        // SAFETY: 两个出参由调用方(DWrite)持有;ptr 指向存活缓冲
        unsafe {
            *textstring = ptr.cast_mut();
            *textlength = len as u32;
        }
        Ok(())
    }

    fn GetParagraphReadingDirection(&self) -> DWRITE_READING_DIRECTION {
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }

    fn GetLocaleName(
        &self,
        _textposition: u32,
        textlength: *mut u32,
        localename: *mut *mut u16,
    ) -> windows::core::Result<()> {
        // SAFETY: 出参由 DWrite 持有;locale 为 null 终止存活缓冲,
        // textLength 不含终止符(MSDN 语义)
        unsafe {
            *localename = self.locale.as_ptr().cast_mut();
            *textlength = self.locale.len().saturating_sub(1) as u32;
        }
        Ok(())
    }

    fn GetNumberSubstitution(
        &self,
        _textposition: u32,
        _textlength: *mut u32,
        numbersubstitution: windows::core::OutRef<IDWriteNumberSubstitution>,
    ) -> windows::core::Result<()> {
        numbersubstitution.write(None)
    }
}

/// 从映射家族取显示名(en-US 优先,无则首个本地化名)——回退池去重键。
/// COM 失败/空列表返回 None(调用方按 Unknown 处理,不落任何缓存)。
fn fallback_family_name(family: &IDWriteFontFamily) -> Option<String> {
    // SAFETY: 常规 COM 查询
    let names = unsafe { family.GetFamilyNames() }.ok()?;
    let count = unsafe { names.GetCount() };
    if count == 0 {
        return None;
    }
    let mut index = 0u32;
    let mut exists = BOOL::default();
    // SAFETY: 出参本侧持有;失败即用 index 0
    let _ = unsafe { names.FindLocaleName(&HSTRING::from("en-US"), &mut index, &mut exists) };
    let index = if exists.as_bool() && index < count {
        index
    } else {
        0
    };
    // SAFETY: index < count 已保证
    let len = unsafe { names.GetStringLength(index) }.ok()? as usize;
    let mut buf = vec![0u16; len + 1]; // MSDN:缓冲须含终止符空间
    // SAFETY: 缓冲恰好 len+1
    unsafe { names.GetString(index, &mut buf) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// 从集合中的家族解析四态面(plain/bold/italic/bold_italic)与家族度量。
/// `new_internal` 与 F8-01 系统回退池共用;返回 (faces, 家族度量)。
fn family_faces_from(
    family: &IDWriteFontFamily,
    name: String,
    normal_weight: DWRITE_FONT_WEIGHT,
    is_ui: bool,
) -> anyhow::Result<(FamilyFaces, DWRITE_FONT_METRICS)> {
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
    let faces = FamilyFaces {
        name,
        plain,
        plain_face,
        bold_face,
        italic_face,
        bold_italic_face,
        design_units_per_em: dm.designUnitsPerEm.max(1),
        max_advance_du: gm[0].advanceWidth,
    };
    Ok((faces, dm))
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
        let mut collection =
            collection.ok_or_else(|| anyhow::anyhow!("no system font collection"))?;

        let em_size_dip = font_size_pt * 96.0 / 72.0;
        // F8-06:快照集合首遍解析(全命中零额外开销);有缺失家族才受控
        // 刷新重试——运行期新装字体不再因集合快照陈旧而静默丢链。
        let (mut hits, misses) = resolve_family_indexes(&collection, families)?;
        if !misses.is_empty()
            && let Some(refreshed) = refresh_collection_if_missed(&factory, &misses)
        {
            // 刷新后家族索引可能整体位移:全部名字按新集合重解析
            collection = refreshed;
            let (rehits, _) = resolve_family_indexes(&collection, families)?;
            hits = rehits;
        }
        let mut names = Vec::new();
        let mut metrics = None;
        for (name, index) in hits {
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
            names.push(name);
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
        // L10 正解:工厂级系统回退链(IDWriteFactory2::GetSystemFontFallback——
        // 即 DWrite 内置的按脚本回退优先表;任务原记 "Factory2::GetFontFallback/
        // Factory3::CreateFontFallback" 两名均不见于 windows 0.62 绑定与真实
        // COM 表:前者属 IDWriteTextFormat1,后者属 IDWriteFontFallbackBuilder
        // (自建空映射链),工厂层系统回退唯一入口即 GetSystemFontFallback)。
        // 拿不到(接口缺失/COM 失败)置 None,MapCharacters 首选失效时
        // 整体退回既有集合扫描兜底。
        let font_fallback = factory
            .cast::<IDWriteFactory2>()
            .ok()
            .and_then(|f2| unsafe { f2.GetSystemFontFallback().ok() });
        let text_analyzer = unsafe { factory.CreateTextAnalyzer().ok() };
        let mut collection: Option<IDWriteFontCollection> = None;
        // SAFETY: 出参由本侧 Option 承接;checkForUpdates=false 免每次新建标签/分屏重扫系统字体注册表
        unsafe { factory.GetSystemFontCollection(&mut collection, false)? };
        let mut collection =
            collection.ok_or_else(|| anyhow::anyhow!("no system font collection"))?;

        let em_size_dip = font_size_pt * 96.0 / 72.0;
        // F8-06:快照集合首遍解析(全命中零额外开销,新建标签/分屏不重扫);
        // 有缺失家族才受控刷新重试——热重载"装完字体立刻启用"不再失效。
        let (mut hits, misses) = resolve_family_indexes(&collection, families)?;
        if !misses.is_empty()
            && let Some(refreshed) = refresh_collection_if_missed(&factory, &misses)
        {
            // 刷新后家族索引可能整体位移:全部名字按新集合重解析
            collection = refreshed;
            let (rehits, _) = resolve_family_indexes(&collection, families)?;
            hits = rehits;
        }
        let mut resolved = Vec::new();
        let mut head_dm = None;
        for (name, index) in hits {
            // SAFETY: index 来自 FindFamilyName 的成功探测
            let family = unsafe { collection.GetFontFamily(index)? };
            let (faces, dm) = family_faces_from(&family, name, normal_weight, is_ui)?;
            head_dm.get_or_insert(dm); // 首个家族的度量是格子尺寸的来源
            resolved.push(faces);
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
            fallback_collection: collection,
            fallback_pool: Vec::new(),
            fallback_map: BoundedCache::new(64 * 1024, 2048, super::atlas::character_budget()),
            font_fallback,
            last_raster_failure_log: None,
            failed_retry: BoundedCache::new(16 * 1024, 512, super::atlas::character_budget()),
            raster_retry_ttl: RASTER_RETRY_TTL,
            #[cfg(test)]
            test_fail_has_character: std::cell::Cell::new(0),
            #[cfg(test)]
            test_fail_next_rasterize: false,
        })
    }

    /// 可见 "?" 兜底字形(F8-03 重构):引用构造期钉死在图集 (0,0) 的
    /// 3×5 replacement(见 `GlyphAtlas::seed_fallback`),**不再向图集插
    /// "不可能位图"**——旧实现(u32::MAX 位图必然 insert 失败)每次调用
    /// 都把整图集置 exhausted,内容一变的帧 fingerprint 变化 → version+1
    /// 全代重置(字符/连字缓存全清 + GPU 整面重上传)= 重建风暴。单字形
    /// 超限只是局部失败;rect UV 代内稳定,可安全缓存。
    fn replacement(&self) -> GlyphInfo {
        let rect = self.atlas.borrow().fallback_rect();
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
    /// L9 测试注入:覆盖失败重试 TTL(0 = 恢复"失败后下次查询即重试"
    /// 的 F8-05 语义,便于自愈断言不必等待真实 500ms 窗口)。
    #[cfg(test)]
    fn set_raster_retry_ttl_for_test(&mut self, ttl: std::time::Duration) {
        self.raster_retry_ttl = ttl;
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
        self.families
            .iter()
            .find(|f| self.has_character(&f.plain, ch) == Some(true))
    }

    /// L9:家族能力查询三态——`Some(true/false)` = 确定含/不含,`None` =
    /// COM 瞬时失败("未知")。此前失败按 false(不含)处理:链探测 +
    /// 系统扫描双双瞬时失败会把"未知"永久缓存成 Missing→"?"(F8-05
    /// 审计点名的未闭合层);现在未知向上传播,route 不落任何缓存。
    fn has_character(&self, font: &IDWriteFont, ch: char) -> Option<bool> {
        #[cfg(test)]
        if self.injected_has_character_failure() {
            return None;
        }
        // SAFETY: 常规 COM 调用,无指针出参
        unsafe { font.HasCharacter(ch as u32) }
            .ok()
            .map(|b| b.as_bool())
    }

    /// L9 测试注入消费:返回 true 表示本次 HasCharacter 探测注入 COM 失败。
    #[cfg(test)]
    fn injected_has_character_failure(&self) -> bool {
        let left = self.test_fail_has_character.get();
        if left == 0 {
            return false;
        }
        self.test_fail_has_character.set(left - 1);
        true
    }

    /// F8-01 系统级字形回退解析:配置链全 miss 的码位,先查码位映射缓存,
    /// 未命中首选 L10 正解 `MapCharacters`(DWrite 按脚本回退优先表),
    /// 映射未命中或回退链对象缺失才落回"池探 + 系统集合全序扫描"兜底。
    /// L9 纪律保持:负结果仅在全序零 COM 失败(`Absent`)时落缓存;探测
    /// 途中任何"未知"不落缓存(route 不缓存、TTL 过期后重试),此前
    /// "未知"会被永久缓存成 Missing。
    fn resolve_system_fallback(&mut self, ch: char) -> FallbackOutcome {
        if let Some(hit) = self.fallback_map.get(&ch) {
            return match *hit {
                Some(idx) => FallbackOutcome::Found(idx),
                None => FallbackOutcome::Absent,
            };
        }
        // L10 正解首选:官方回退链按脚本优先序映射。命中(字形已验证非
        // .notdef)按码位缓存;COM 失败 = Unknown 不落任何缓存;映射未命中
        // (无映射字体/映射字体无此字形)或对象缺失落回扫描定夺。
        match self.map_characters_fallback(ch) {
            None => {} // 回退链对象缺失:走既有扫描
            Some(FallbackOutcome::Unknown) => return FallbackOutcome::Unknown,
            Some(FallbackOutcome::Found(idx)) => {
                self.fallback_map.insert(ch, Some(idx), 8);
                return FallbackOutcome::Found(idx);
            }
            Some(FallbackOutcome::Absent) => {} // 映射未命中:扫描定夺
        }
        // 池内已有含此字的家族(同脚本连发)直接复用,免整表重扫;池探失败
        // 记为"未知"(池家族也来自系统集合,失败即不能断定无字)
        let mut pooled_unknown = false;
        let pooled =
            self.fallback_pool
                .iter()
                .position(|f| match self.has_character(&f.plain, ch) {
                    Some(has) => has,
                    None => {
                        pooled_unknown = true;
                        false
                    }
                });
        if let Some(i) = pooled {
            self.fallback_map.insert(ch, Some(i as u16), 8);
            return FallbackOutcome::Found(i as u16);
        }
        match self.scan_system_collection(ch) {
            FallbackOutcome::Found(idx) => {
                self.fallback_map.insert(ch, Some(idx), 8);
                FallbackOutcome::Found(idx)
            }
            // L9:扫描遇 COM 失败 = 未知;池探失败 + 扫描无字 = 同样未知
            // (池家族的 HasCharacter 尚未确认)——两者都不落负缓存
            FallbackOutcome::Unknown => FallbackOutcome::Unknown,
            FallbackOutcome::Absent if pooled_unknown => FallbackOutcome::Unknown,
            FallbackOutcome::Absent => {
                self.fallback_map.insert(ch, None, 8);
                FallbackOutcome::Absent
            }
        }
    }

    /// L10 正解首选:DirectWrite 官方回退链 `IDWriteFontFallback::
    /// MapCharacters` 查单码位——DWrite 内部按脚本的回退优先表(阿拉伯文
    /// 优选 Segoe UI/Tahoma/Arial、各区 CJK 默认面等),非"名字排序"。
    /// 返回:
    /// - `None` = 回退链对象缺失(`font_fallback` 为 None,Win8.1 前接口
    ///   缺失/创建失败):调用方走既有池探/集合扫描路径;
    /// - `Found` = 映射字体所属家族已按显示名去重挂池,且其 plain 面经
    ///   glyph index 验证真的有此字形(非 .notdef);
    /// - `Absent` = 映射未命中(mappedLength=0/无映射字体/映射字体缺此
    ///   字形):系统回退对未分配码位常返回默认字体,**必须字形验证才算
    ///   真命中**,miss 交回调用方走扫描定夺;
    /// - `Unknown` = 途中任何 COM 瞬时失败:不落任何缓存(下次重试)。
    fn map_characters_fallback(&mut self, ch: char) -> Option<FallbackOutcome> {
        let fallback = self.font_fallback.as_ref()?;
        let source = FallbackTextSource::for_char(ch);
        let mut mapped_length = 0u32;
        let mut mapped_font: Option<IDWriteFont> = None;
        let mut scale = 1.0f32;
        // SAFETY: 分析源为本 crate 的 COM 实现,存活至调用返回;出参均本侧
        // 承接;基座家族名传 null = 无基座家族,由系统回退链独立定字体
        let result = unsafe {
            fallback.MapCharacters(
                &source,
                0,
                ch.len_utf16() as u32,
                &self.fallback_collection,
                PCWSTR::null(),
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                &mut mapped_length,
                &mut mapped_font,
                &mut scale,
            )
        };
        if result.is_err() {
            return Some(FallbackOutcome::Unknown);
        }
        let Some(font) = mapped_font else {
            return Some(FallbackOutcome::Absent);
        };
        if mapped_length == 0 {
            return Some(FallbackOutcome::Absent);
        }
        // SAFETY: 常规 COM 查询,映射字体必有所属家族
        let Ok(family) = (unsafe { font.GetFontFamily() }) else {
            return Some(FallbackOutcome::Unknown);
        };
        let Some(name) = fallback_family_name(&family) else {
            return Some(FallbackOutcome::Unknown);
        };
        // 家族按显示名去重挂池(同家族连发/多脚本混排不重复建四态面)
        let idx = match self.fallback_pool.iter().position(|f| f.name == name) {
            Some(i) => i as u16,
            None => {
                let Ok((faces, _)) =
                    family_faces_from(&family, name, DWRITE_FONT_WEIGHT_NORMAL, false)
                else {
                    // 四态面解析 COM 失败:未知,不落缓存(L9 纪律)
                    return Some(FallbackOutcome::Unknown);
                };
                let idx = self.fallback_pool.len() as u16;
                self.fallback_pool.push(std::sync::Arc::new(faces));
                idx
            }
        };
        // 字形验证:映射家族的 plain 面必须真有此字形(.notdef=0 视为未命中)
        match glyph_index_for(&self.fallback_pool[idx as usize].plain_face, ch) {
            Ok(0) => Some(FallbackOutcome::Absent),
            Ok(_) => Some(FallbackOutcome::Found(idx)),
            Err(_) => Some(FallbackOutcome::Unknown),
        }
    }

    /// 系统集合全序扫描(F8-01 兜底,保留):回退链对象缺失或 MapCharacters
    /// 未命中时的既有路径——第一个含字家族解析四态面挂池。冷路径每码位只
    /// 整扫一次;`Absent` 仅在全序零 COM 失败时给出(L9),否则 `Unknown`。
    ///
    /// L10 已迁移(原观感级限制解除):首选路径是 [`Self::map_characters_
    /// fallback`] 的官方回退链,本扫描只在"回退链对象缺失/映射未命中"的
    /// 降级场景生效;该场景下仍取**集合枚举序**(字体缓存按家族名的排序)
    /// 首个含字家族——非 DWrite 优先表,字形正确但样式观感可能非 WT 同款,
    /// 作为兜底的已知限制如实保留。
    fn scan_system_collection(&mut self, ch: char) -> FallbackOutcome {
        // SAFETY: 常规集合枚举,count 为当前集合家族数
        let count = unsafe { self.fallback_collection.GetFontFamilyCount() };
        let mut had_failure = false;
        for i in 0..count {
            // SAFETY: 常规集合枚举;i < count
            let family = match unsafe { self.fallback_collection.GetFontFamily(i) } {
                Ok(family) => family,
                Err(_) => {
                    had_failure = true; // 枚举失败:该家族未知,不能断定无字
                    continue;
                }
            };
            // SAFETY: 常规字体选择探测
            let font = match unsafe {
                family.GetFirstMatchingFont(
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                )
            } {
                Ok(font) => font,
                Err(_) => {
                    had_failure = true;
                    continue;
                }
            };
            // L9:HasCharacter COM 失败 = 未知,不再按"不含"跳过
            let Some(has) = self.has_character(&font, ch) else {
                had_failure = true;
                continue;
            };
            if !has {
                continue;
            }
            let idx = self.fallback_pool.len() as u16;
            let Ok((faces, _)) = family_faces_from(
                &family,
                format!("system#{i}"),
                DWRITE_FONT_WEIGHT_NORMAL,
                false,
            ) else {
                had_failure = true; // 四态面解析失败:同样不能断定其余家族无字
                continue;
            };
            self.fallback_pool.push(std::sync::Arc::new(faces));
            return FallbackOutcome::Found(idx);
        }
        if had_failure {
            FallbackOutcome::Unknown
        } else {
            FallbackOutcome::Absent
        }
    }

    /// F8-05:瞬时 COM 失败节流日志(与图集限额日志同款 5s 窗口)。
    fn log_raster_failure(&mut self, ch: char) {
        if self
            .last_raster_failure_log
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(5))
        {
            self.last_raster_failure_log = Some(std::time::Instant::now());
            eprintln!(
                "Mica: glyph rasterization failed for {ch:?} (transient COM error); not cached, will retry on next query"
            );
        }
    }

    /// 真光栅化。三态见 [`RasterOutcome`]——"全链+系统无字"(Missing)、
    /// "COM 瞬时失败"(Failed)与"成功(含合法空白)"拆开,route 分别走
    /// 可见 "?" 缓存 / 不缓存重试。
    fn rasterize(&mut self, ch: char, style: GlyphStyle) -> RasterOutcome {
        if matches!(ch, ' ' | '\u{0}') {
            return RasterOutcome::Glyph(blank_glyph());
        }
        #[cfg(test)]
        if std::mem::take(&mut self.test_fail_next_rasterize) {
            return RasterOutcome::Failed;
        }
        // 配置链(F8-01)→ 系统集合回退:链外文字(阿拉伯/希伯来/泰/谚文)
        // 不再不可见。系统集合也无非空字形才是 Missing。L9:链探测的
        // HasCharacter COM 失败记为"未知"——若最终结论是"无字",存在未知
        // 层即升级 Failed(不落缓存),不断定 Missing 永久吞字。
        let mut chain_unknown = false;
        let chain = self
            .families
            .iter()
            .position(|f| match self.has_character(&f.plain, ch) {
                Some(has) => has,
                None => {
                    chain_unknown = true;
                    false
                }
            });
        let family: &FamilyFaces = match chain {
            Some(i) => &self.families[i],
            None => match self.resolve_system_fallback(ch) {
                FallbackOutcome::Found(idx) => &self.fallback_pool[idx as usize],
                // L9:链探测或系统扫描遇 COM 失败 = 未知 → Failed(route
                // 短 TTL 内 "?" 兜底、过期重试),不落任何负缓存
                FallbackOutcome::Unknown => return RasterOutcome::Failed,
                FallbackOutcome::Absent if chain_unknown => return RasterOutcome::Failed,
                FallbackOutcome::Absent => return RasterOutcome::Missing,
            },
        };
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
        let mut com_failed = false;
        for f in candidates {
            match glyph_index_for(f, ch) {
                Ok(0) => {} // .notdef:该样式面缺此字,试下一候选
                Ok(glyph) => {
                    hit = Some(((*f).clone(), glyph));
                    break;
                }
                Err(_) => com_failed = true, // 瞬时失败:记住,继续试其余候选
            }
        }
        // 全部样式面 miss(如斜体面缺 CJK)→ 回退家族 plain 面;plain 也无
        // 非零字形时:有过 COM 失败按 Failed(下次重试,不永久吞字),
        // 否则是确定的无字事实(Missing → route 可见 "?" 兜底)
        let (face, glyph) = match hit {
            Some(pair) => pair,
            None => match glyph_index_for(&family.plain_face, ch) {
                Ok(g @ 1..) => (family.plain_face.clone(), g),
                _ if com_failed => return RasterOutcome::Failed,
                Ok(_) => return RasterOutcome::Missing,
                Err(_) => return RasterOutcome::Failed,
            },
        };

        // 彩色路径(M2b/T3):ASCII 字形不含 COLR 彩色图层,直接跳过免 COM 失败往返;
        // 非 ASCII 走 COLR 探测(TranslateColorGlyphRun 报错 = 非彩色字形的正常
        // 信号,回灰度;枚举/光栅中途的 COM 错误才算瞬时失败 → Failed)。
        if !ch.is_ascii() {
            match self.rasterize_color(&face, glyph) {
                Ok(Some(info)) => return RasterOutcome::Glyph(info),
                Err(()) => return RasterOutcome::Failed,
                Ok(None) => {}
            }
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
        let Ok(analysis) = analysis else {
            return RasterOutcome::Failed;
        };

        // SAFETY: 常规查询。纹理类型必须匹配渲染模式:NATURAL_SYMMETRIC 下
        // ALIASED_1x1 的 bounds 恒空(每字符都落空白兜底 → 全屏无墨,黑屏);
        // CLEARTYPE_3x1 每像素 3 字节,取 R 通道即 8 位灰度 coverage
        let bounds = unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) };
        let Ok(bounds) = bounds else {
            return RasterOutcome::Failed;
        };
        let (w, h) = (
            (bounds.right - bounds.left).max(0),
            (bounds.bottom - bounds.top).max(0),
        );
        if w == 0 || h == 0 {
            return RasterOutcome::Glyph(blank_glyph()); // 空字形(如组合符单发)不占图集
        }
        let (w, h) = (w as u32, h as u32);
        if !Self::raster_dimensions_ok(w, h) {
            // F8-03:单字形超限 = 局部事实,replacement 不触碰图集,可安全缓存
            return RasterOutcome::Glyph(self.replacement());
        }
        let raw_len = w as usize * h as usize * 3; // 3x1:RGB 亚像素
        self.raster_raw.clear();
        self.raster_raw.resize(raw_len, 0);
        // SAFETY: 缓冲恰好 bounds 大小 × 3 字节/像素
        if unsafe {
            analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut self.raster_raw)
        }
        .is_err()
        {
            return RasterOutcome::Failed;
        }
        grayscale_coverage_into(&self.raster_raw, &mut self.raster_cov);
        let rect = self
            .atlas
            .borrow_mut()
            .insert_coverage(w, h, &self.raster_cov);
        // 字形相对格左上:水平 = bounds.left;垂直 = ascent + bounds.top(top 为负 = 基线上方)
        // UV = 纹素坐标(2026-10-08 页追加式):shader 用 globals.atlas_size
        // 归一——高度追加不再改变既有条目的采样位置
        RasterOutcome::Glyph(GlyphInfo {
            uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            size_px: [w as f32, h as f32],
            offset_px: [bounds.left as f32, self.metrics.ascent + bounds.top as f32],
            color: false,
        })
    }

    /// 连字合成字形光栅化:单 glyph run(advance=总宽),灰度同款路径。
    /// 失败兜底(F8-05):COM 瞬时错误 → 可见 "?"(replacement),不再
    /// 静默空白;空墨字形(w==0/h==0)仍 blank,语义正确不占图集。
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
                Err(_) => return self.replacement(),
            };
            let bounds = match analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) {
                Ok(b) => b,
                Err(_) => return self.replacement(),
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
                return self.replacement();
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
    /// 返回值(F8-05 拆分):`Ok(None)` = 非彩色字形(TranslateColorGlyphRun
    /// 报错是正常信号,回灰度);`Err(())` = COM 瞬时失败(不入缓存,重试);
    /// `Ok(Some)` = 彩色字形成功(含超限降级为可见 "?" 的兜底)。
    fn rasterize_color(
        &mut self,
        face: &IDWriteFontFace,
        glyph: u16,
    ) -> Result<Option<GlyphInfo>, ()> {
        let Some(factory4) = self.factory4.as_ref() else {
            return Ok(None);
        };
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
        let Ok(enumerator) = enumerator else {
            return Ok(None); // 非彩色字形:正常控制流
        };

        // 逐层:coverage mask + 层色(层指针只在 MoveNext 前有效,即取即拷)
        let mut layers: Vec<(windows::Win32::Foundation::RECT, Vec<u8>, [f32; 4])> = Vec::new();
        loop {
            let more = unsafe { enumerator.MoveNext() }.map_err(|_| ())?;
            if !more.as_bool() {
                break;
            }
            let run1_ptr = unsafe { enumerator.GetCurrentRun() }.map_err(|_| ())?;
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
            .map_err(|_| ())?;
            let bounds = unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) }
                .map_err(|_| ())?;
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
                // F8-03:单字形超限 = 局部事实,replacement 不触碰图集
                return Ok(Some(self.replacement()));
            }
            let mut raw = vec![0u8; (bw * bh) as usize * 3];
            unsafe { analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut raw) }
                .map_err(|_| ())?;
            let coverage = grayscale_coverage(&raw);
            layers.push((bounds, coverage, [color.r, color.g, color.b, color.a]));
        }
        if layers.is_empty() {
            return Ok(None);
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
            return Ok(Some(self.replacement()));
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
        let Some(rect) = self
            .atlas
            .borrow_mut()
            .insert_color(uw as u32, uh as u32, &pixels)
        else {
            // insert_color 的配额失败已在图集侧置 exhausted(真实资源耗尽);
            // 几何超限不置 exhausted。此处只管局部兜底为可见 "?"。
            return Ok(Some(self.replacement()));
        };
        Ok(Some(GlyphInfo {
            uv: [rect.u as f32, rect.v as f32, rect.w as f32, rect.h as f32],
            size_px: [uw as f32, uh as f32],
            offset_px: [u.left as f32, self.metrics.ascent + u.top as f32],
            color: true,
        }))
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
        // L9:深层光栅失败的短 TTL 负缓存——TTL 内同键直接以可见 "?" 兜底,
        // 不再重做整链 COM 探测(系统性 DWrite 故障期每帧数百次 COM 往返
        // 的风暴阀);过期恢复重试自愈窗口。
        if let Some(failed_at) = self.failed_retry.get(&key)
            && failed_at.elapsed() < self.raster_retry_ttl
        {
            return self.replacement();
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
        let mut info = match self.rasterize(ch, style) {
            RasterOutcome::Glyph(info) => info,
            // F8-01:全链 + 系统集合均无此字(确定事实)→ 可见 "?" 兜底并
            // 缓存,不再静默空白;replacement 不触碰图集(F8-03),缓存安全。
            RasterOutcome::Missing => self.replacement(),
            // F8-05:瞬时 COM 失败不入字符缓存;L9:记入短 TTL 负缓存——
            // TTL 内同键直接 "?" 兜底(过期重试再失败则刷新时刻;成功后该
            // 条目不再被查,自然失效),并打节流日志告警一次。
            RasterOutcome::Failed => {
                self.failed_retry.insert(key, std::time::Instant::now(), 16);
                self.log_raster_failure(ch);
                return self.replacement();
            }
        };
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
        let budget = super::super::atlas::ByteBudget::new(512 * 512);
        let atlas = std::rc::Rc::new(std::cell::RefCell::new(
            super::GlyphAtlas::with_budget(512, 512, 512 * 512, budget).unwrap(),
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
            .insert(&crate::font::atlas::GlyphBitmap::from_coverage(
                500,
                500,
                vec![255; 500 * 500],
            ));
        atlas
            .borrow_mut()
            .insert(&crate::font::atlas::GlyphBitmap::from_coverage(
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

    /// F8-01:配置链外文字走系统字体集合回退,不再渲染为不可见空白。
    /// Consolas 不含阿拉伯文/泰文/天城文/谚文;系统集合必有覆盖字体
    /// (Arial/Leelawadee UI/Nirmala UI/Malgun Gothic 均为 Windows 标配)。
    #[test]
    fn out_of_chain_scripts_fall_back_to_system_fonts() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        for ch in ['ا', 'ก', 'क', '한'] {
            let g = r.route(ch, GlyphStyle::PLAIN);
            assert!(
                g.size_px[0] > 0.0 && g.size_px[1] > 0.0,
                "{ch:?} 链外文字路由到零尺寸(空白兜底泄漏,F8-01 回归)"
            );
            assert!(
                g.uv != [0.0, 0.0, 3.0, 5.0],
                "{ch:?} 命中 replacement '?':系统回退未生效"
            );
            // 契约:同 (char, style) 重复路由必须命中缓存同值
            let g2 = r.route(ch, GlyphStyle::PLAIN);
            assert_eq!(g, g2, "{ch:?} 重复路由必须同值");
        }
    }

    /// F8-01 负路径:系统集合也无的码位(未分配区)→ 可见 "?" 兜底且
    /// 缓存,不再静默空白;replacement 不触碰图集(exhausted/revision/version
    /// 全不动,F8-03)。
    #[test]
    fn unassigned_codepoint_routes_to_visible_cached_replacement() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        let (rev0, ver0) = (r.atlas_revision(), r.atlas_version());
        let g = r.route('\u{0378}', GlyphStyle::PLAIN); // Unicode 未分配码位
        assert_eq!(g.uv, [0.0, 0.0, 3.0, 5.0], "未分配码位应可见 '?' 兜底");
        assert!(g.size_px[0] > 0.0 && g.size_px[1] > 0.0);
        let g2 = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g, g2, "replacement 必须缓存同值");
        assert_eq!(r.atlas_revision(), rev0, "replacement 不得递增 revision");
        assert_eq!(r.atlas_version(), ver0);
        assert!(!r.atlas().exhausted());
    }

    /// F8-03:replacement 引用钉死的 3×5 可见 "?",不向图集插"不可能位图"
    /// ——旧实现(u32::MAX 位图 insert 必败 → mark_exhausted)每次调用把
    /// 整图集置 exhausted,内容一变的帧 fingerprint 变化即触发 version+1
    /// 全代重置重建风暴(缓存全清 + GPU 整面重上传)。
    #[test]
    fn replacement_is_stable_and_never_poisons_the_atlas() {
        let r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        let (rev0, ver0) = (r.atlas_revision(), r.atlas_version());
        let g1 = r.replacement();
        let g2 = r.replacement();
        assert_eq!(g1, g2, "replacement UV 必须代内稳定(可安全缓存)");
        assert_eq!(g1.uv, [0.0, 0.0, 3.0, 5.0]);
        assert_eq!(g1.size_px[0], r.metrics().cell_width);
        assert_eq!(r.atlas_revision(), rev0, "replacement 不得递增 revision");
        assert_eq!(r.atlas_version(), ver0, "replacement 不得递增 version");
        assert!(!r.atlas().exhausted(), "replacement 不得置 exhausted");
        assert!(
            r.atlas().texture().iter().any(|&v| v != 0),
            "钉死的 fallback '?' 必须有墨"
        );
    }

    /// F8-05:光栅化瞬时 COM 失败不得永久缓存为空白——失败帧以可见 "?"
    /// 兜底但不入缓存(含 ascii 直映快表),下次查询重试(自愈窗口)。
    /// L9:重试节流 TTL 注入 0,保持本测试"下次查询即重试"的断言形态。
    #[test]
    fn transient_raster_failure_is_not_cached() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.set_raster_retry_ttl_for_test(std::time::Duration::ZERO);
        r.test_fail_next_rasterize = true;
        let g1 = r.route('X', GlyphStyle::PLAIN);
        assert_eq!(g1.uv, [0.0, 0.0, 3.0, 5.0], "失败帧必须可见兜底");
        assert_eq!(r.cache.len(), 0, "失败结果不得入字符缓存");
        assert_eq!(
            r.ascii_cache[0]['X' as usize], None,
            "失败结果不得入 ascii 直映快表"
        );
        // 重试成功后正常缓存,后续命中同值
        let g2 = r.route('X', GlyphStyle::PLAIN);
        assert!(g2.size_px[0] > 0.0 && g2.size_px[1] > 0.0, "重试必须自愈");
        assert_eq!(r.cache.len(), 1);
        let g3 = r.route('X', GlyphStyle::PLAIN);
        assert_eq!(g2, g3);
    }

    /// L9:深层光栅 Failed 的短 TTL 负缓存——TTL 内重复路由不再重做深层
    /// 光栅(注入点证明未触达 rasterize),TTL 过期恢复重试(自愈窗口)。
    #[test]
    fn failed_raster_retry_is_throttled_by_short_ttl() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.test_fail_next_rasterize = true;
        let g1 = r.route('X', GlyphStyle::PLAIN);
        assert_eq!(g1.uv, [0.0, 0.0, 3.0, 5.0], "失败帧必须可见兜底");
        // TTL 内:直接 "?" 兜底,不触达 rasterize(注入保持未消费)
        r.test_fail_next_rasterize = true;
        let g2 = r.route('X', GlyphStyle::PLAIN);
        assert_eq!(g2.uv, [0.0, 0.0, 3.0, 5.0], "TTL 内仍须可见 '?' 兜底");
        assert!(
            r.test_fail_next_rasterize,
            "TTL 内不得重做深层光栅(节流阀未生效)"
        );
        assert_eq!(r.cache.len(), 0, "TTL 负缓存不是字符缓存");
        assert_eq!(
            r.ascii_cache[0]['X' as usize], None,
            "TTL 负缓存不得入 ascii 直映快表"
        );
        // TTL 归零(=过期):恢复重试,注入被消费,仍以 "?" 兜底
        r.set_raster_retry_ttl_for_test(std::time::Duration::ZERO);
        let g3 = r.route('X', GlyphStyle::PLAIN);
        assert!(
            !r.test_fail_next_rasterize,
            "TTL 过期后必须恢复重试(注入被消费)"
        );
        assert_eq!(g3.uv, [0.0, 0.0, 3.0, 5.0]);
        assert_eq!(r.cache.len(), 0, "再次失败仍不得入字符缓存");
    }

    /// L9(F8-05 审计点名层):HasCharacter 层 COM 失败 = "未知",不再按
    /// "不含"处理。注入两次(链探测消费第 1 次、扫描首个家族消费第 2 次)
    /// → 系统扫描结论 = Unknown → 整体 Failed,**任何一层都不落缓存**;
    /// 注入耗尽后重试,全序零 COM 失败才落负缓存。
    #[test]
    fn has_character_com_failure_is_unknown_not_missing() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.set_raster_retry_ttl_for_test(std::time::Duration::ZERO);
        // '\u{0378}' 未分配码位:链与系统集合确定无字——注入期间结论必须
        // 是 Failed(未知)而非 Missing。
        r.test_fail_has_character.set(2);
        let g = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g.uv, [0.0, 0.0, 3.0, 5.0], "未知帧必须可见 '?' 兜底");
        assert_eq!(r.cache.len(), 0, "未知不得入字符缓存");
        assert_eq!(
            r.fallback_map.len(),
            0,
            "扫描未知不得落系统回退负缓存(下次查询必须重试)"
        );
        // 注入耗尽后重试:全序零 COM 失败 → 确定 Missing → 才落负缓存
        let g2 = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g.uv, g2.uv, "确定无字后同为可见 '?' 兜底");
        assert_eq!(r.fallback_map.len(), 1, "仅确定无字才落负缓存");
        assert_eq!(
            r.fallback_map.get(&'\u{0378}'),
            Some(&None),
            "负缓存值为 None(确定无字)"
        );
        assert_eq!(r.cache.len(), 1, "可见 '?' 缓存照常");
    }

    /// L9 补充:链探测未知 + 系统扫描确定无字——系统层的确定结论(零失败
    /// 扫描)可以落负缓存(fallback_map 只代表系统集合事实),但整体结论仍
    /// 须 Failed(链层未知,不能断定 Missing 永久吞字);下次查询重试链层。
    #[test]
    fn chain_probe_failure_keeps_retry_window_even_when_scan_is_definitive() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.set_raster_retry_ttl_for_test(std::time::Duration::ZERO);
        r.test_fail_has_character.set(1); // 只注入链探测
        let g = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g.uv, [0.0, 0.0, 3.0, 5.0], "未知帧可见 '?' 兜底");
        assert_eq!(r.cache.len(), 0, "链层未知不得入字符缓存");
        assert_eq!(
            r.fallback_map.len(),
            1,
            "系统集合的确定结论可以落负缓存(与链层未知无关)"
        );
        // 重试:链探测确定无字 + 系统层负缓存命中 → 全部层确定 → Missing
        let g2 = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g.uv, g2.uv);
        assert_eq!(r.cache.len(), 1, "全部层确定后照常缓存可见 '?'");
    }

    /// F8-06:配置链含未安装家族时,受控刷新系统集合后重试——已装家族
    /// 照常解析、未装家族跳过,不因快照集合陈旧而静默丢链或整体保旧。
    #[test]
    fn missing_family_triggers_collection_refresh_and_partial_resolution() {
        let r = DwriteRouter::new(
            12.0,
            &[
                "Consolas",
                "Mica Audit Nonexistent Family",
                "Microsoft YaHei",
            ],
        )
        .expect("router must build with one missing family");
        assert_eq!(
            r.families_in_use(),
            vec!["Consolas".to_string(), "Microsoft YaHei".to_string()],
            "缺失家族跳过,已装家族全解析"
        );
    }

    /// L10 正解回归锁:配置链 miss 的 CJK 码位走 DirectWrite 官方回退链
    /// (MapCharacters),命中家族为真实回退面(非扫描兜底的 "system#i"
    /// 占位名),字形非可见 "?" 且按码位缓存,重复路由同值(缓存契约)。
    #[test]
    fn cjk_fallback_maps_via_directwrite_font_fallback() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        assert!(
            r.font_fallback.is_some(),
            "Win8.1+ 必能取到系统回退链对象(工厂级 GetSystemFontFallback)"
        );
        let g = r.route('中', GlyphStyle::PLAIN);
        assert!(
            g.size_px[0] > 0.0 && g.size_px[1] > 0.0,
            "CJK 字形必须有尺寸(blank 兜底泄漏)"
        );
        assert!(
            g.uv != [0.0, 0.0, 3.0, 5.0],
            "CJK 不得落可见 '?' 兜底(回退链未生效)"
        );
        assert_eq!(r.fallback_pool.len(), 1, "映射家族恰一个");
        assert!(
            !r.fallback_pool[0].name.starts_with("system#"),
            "MapCharacters 命中的家族应为真实显示名,得到 {:?}",
            r.fallback_pool[0].name
        );
        assert_eq!(
            r.fallback_map.get(&'中'),
            Some(&Some(0)),
            "映射命中必须按码位入缓存(池下标)"
        );
        assert_eq!(r.route('中', GlyphStyle::PLAIN), g, "重复路由必须同值");
    }

    /// L10 兜底回归锁:回退链对象缺失(font_fallback = None)时整体退回
    /// 既有集合扫描——链外文字照常有字形(带 "system#" 占位名)、未分配
    /// 码位照常"可见 ? + 确定性负缓存",扫描兜底不回归。
    #[test]
    fn scan_path_still_serves_when_font_fallback_object_is_absent() {
        let mut r = DwriteRouter::new(12.0, &["Consolas"]).unwrap();
        r.font_fallback = None;
        let g = r.route('ا', GlyphStyle::PLAIN);
        assert!(
            g.size_px[0] > 0.0 && g.size_px[1] > 0.0,
            "扫描兜底须仍有字形(F8-01 回归)"
        );
        assert!(g.uv != [0.0, 0.0, 3.0, 5.0], "扫描兜底不得落可见 '?'");
        assert!(
            r.fallback_pool
                .iter()
                .any(|f| f.name.starts_with("system#")),
            "扫描路径命中家族带 system# 占位名"
        );
        // 未分配码位:回退链缺失 + 扫描全序零失败 → 确定 Absent → 负缓存
        let g2 = r.route('\u{0378}', GlyphStyle::PLAIN);
        assert_eq!(g2.uv, [0.0, 0.0, 3.0, 5.0], "未分配码位仍可见 '?' 兜底");
        assert_eq!(
            r.fallback_map.get(&'\u{0378}'),
            Some(&None),
            "扫描定夺的确定无字仍落负缓存"
        );
    }

    /// L10 分析源行为级测试(经生成的 COM 接口调用):单码位 UTF-16 文本
    /// 的位置语义(At/Before、BMP 单元与代理对双元)、越界 NULL/0、locale
    /// null 终止、数字替换恒无。
    #[test]
    fn fallback_text_source_reports_char_utf16_and_locale() {
        let source = FallbackTextSource::for_char('中'); // U+4E2D:单 u16
        // SAFETY: COM 对象由接口句柄持有存活,缓冲指针在调用后立读
        unsafe {
            let mut ptr: *mut u16 = std::ptr::null_mut();
            let mut len = 0u32;
            source.GetTextAtPosition(0, &mut ptr, &mut len).unwrap();
            assert_eq!(len, 1);
            assert_eq!(*ptr, 0x4E2D);
            source.GetTextAtPosition(1, &mut ptr, &mut len).unwrap();
            assert!(ptr.is_null() && len == 0, "At 越界必须 NULL/0");
            source.GetTextBeforePosition(0, &mut ptr, &mut len).unwrap();
            assert!(ptr.is_null() && len == 0, "Before 0 必须NULL/0");
            source.GetTextBeforePosition(1, &mut ptr, &mut len).unwrap();
            assert_eq!(len, 1);
            assert_eq!(*ptr, 0x4E2D);
            let mut loc: *mut u16 = std::ptr::null_mut();
            let mut loclen = 0u32;
            source.GetLocaleName(0, &mut loclen, &mut loc).unwrap();
            assert!(loclen > 0 && !loc.is_null(), "locale 必须非空");
            assert_eq!(*loc.add(loclen as usize), 0, "locale 必须 null 终止");
        }
        // SAFETY: 常规接口方法,对象由句柄持有存活
        assert_eq!(
            unsafe { source.GetParagraphReadingDirection() },
            DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
        );
        let mut sub: Option<IDWriteNumberSubstitution> = None;
        let mut sublen = 0u32;
        // SAFETY: 出参本侧承接(接口级签名取裸指针)
        unsafe {
            source
                .GetNumberSubstitution(0, &mut sublen, &mut sub)
                .unwrap()
        };
        assert!(sub.is_none(), "数字替换必须为 None");

        // 代理对(增补区码位):UTF-16 双元如实上报
        let source = FallbackTextSource::for_char('𝕏'); // U+1D54F
        // SAFETY: 同上,接口句柄持有存活
        unsafe {
            let mut ptr: *mut u16 = std::ptr::null_mut();
            let mut len = 0u32;
            source.GetTextAtPosition(0, &mut ptr, &mut len).unwrap();
            assert_eq!(len, 2, "增补区码位必须报双 u16");
            assert_eq!(*ptr, 0xD835);
            assert_eq!(*ptr.add(1), 0xDD4F);
        }
    }
}
