//! Grid -> render instances. Pure CPU; the GPU pass (Task 6) just draws them.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::grid::Grid;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::cell::Flags;

use alacritty_terminal::vte::ansi::Rgb;

use mica_core::config::palette::Palette;
use mica_core::config::settings::{ChromeStyle, StripCfg};
use mica_core::ipc::BadgeState;
use mica_core::protocol::sidecar::{OscProgress, OscProgressKind};
use mica_core::surface::{CursorShape, Damage, Surface};

use crate::color::{mix, relative_luminance, resolve, rgb3};
use crate::font::GlyphStyle;
use crate::font::metrics::FontMetrics;
use crate::font::router::{GlyphInfo, GlyphRouter};

/// Visible glyph/style working set, evaluated only under resource pressure.
/// Scrollback outside the viewport cannot force resource-recovery rebuilds.
pub fn resource_fingerprint(surface: &Surface, shared_ui: &impl std::hash::Hash) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let grid = surface.grid();
    grid.columns().hash(&mut hash);
    grid.screen_lines().hash(&mut hash);
    for row in 0..grid.screen_lines() {
        let line = Line(row as i32 - surface.display_offset() as i32);
        for col in 0..grid.columns() {
            let cell = &grid[line][Column(col)];
            cell.c.hash(&mut hash);
            (cell.flags & (Flags::BOLD | Flags::ITALIC | Flags::WIDE_CHAR))
                .bits()
                .hash(&mut hash);
        }
    }
    shared_ui.hash(&mut hash);
    hash.finish()
}

/// 32-byte compact drawable quad (`pos: f32x2`, `size: f32x2`, `uv: u32x2`, `color: u32x2`).
/// - For glyphs (`uv_size != 0`): `uv_origin`/`uv_size` pack 1/4-texel Q14.2 coordinates (`u, v, uw, uvh`).
/// - For rounded solids (`uv_size == 0` & `INST_FLAG_ROUNDED`): `uv_origin` packs 1/16-px Q12.4 `(r_top, r_bot)`.
/// - `fg` packs `[fg_r, fg_g, fg_b, flags]`, `bg` packs `[bg_r, bg_g, bg_b, 0]`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CellInstance {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub uv_origin: u32,
    pub uv_size: u32,
    pub fg: u32,
    pub bg: u32,
}

pub const INST_FLAG_BG_IMAGE: u8 = 1 << 0;
pub const INST_FLAG_COLOR_GLYPH: u8 = 1 << 1;
pub const INST_FLAG_ROUNDED: u8 = 1 << 2;
pub const INST_FLAG_HARD_ROUNDED: u8 = 1 << 3;
/// Background/glyph participates in native DWM per-pixel backdrop translucency.
pub const INST_FLAG_BACKDROP: u8 = 1 << 5;

#[inline]
const fn with_backdrop(mut inst: CellInstance) -> CellInstance {
    inst.fg |= (INST_FLAG_BACKDROP as u32) << 24;
    inst
}

impl CellInstance {
    #[inline]
    pub const fn pack_rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16) | ((a as u32) << 24)
    }

    #[inline]
    pub const fn pack_rgb(rgb: [u8; 3]) -> u32 {
        Self::pack_rgba(rgb[0], rgb[1], rgb[2], 0)
    }

    #[inline]
    pub const fn pack_rgb_flags(rgb: [u8; 3], flags: u8) -> u32 {
        Self::pack_rgba(rgb[0], rgb[1], rgb[2], flags)
    }

    #[inline]
    pub fn pack_uv(a: f32, b: f32) -> u32 {
        let lo = (a * 4.0).round().clamp(0.0, 65535.0) as u16;
        let hi = (b * 4.0).round().clamp(0.0, 65535.0) as u16;
        u32::from(lo) | (u32::from(hi) << 16)
    }

    #[inline]
    pub fn pack_radii(r_top: f32, r_bot: f32) -> u32 {
        let lo = (r_top * 16.0).round().clamp(0.0, 65535.0) as u16;
        let hi = (r_bot * 16.0).round().clamp(0.0, 65535.0) as u16;
        u32::from(lo) | (u32::from(hi) << 16)
    }

    #[inline]
    pub const fn solid(x: f32, y: f32, w: f32, h: f32, fg: u32, bg: u32) -> Self {
        Self {
            pos: [x, y],
            size: [w, h],
            uv_origin: 0,
            uv_size: 0,
            fg,
            bg,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn glyph(
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        uv: [f32; 4],
        fg: u32,
        bg: u32,
        color: bool,
    ) -> Self {
        let fg = if color {
            Self::pack_rgba(255, 255, 255, INST_FLAG_COLOR_GLYPH)
        } else {
            fg & 0x00FF_FFFF
        };
        Self {
            pos: [x, y],
            size: [w, h],
            uv_origin: Self::pack_uv(uv[0], uv[1]),
            uv_size: Self::pack_uv(uv[2], uv[3]),
            fg,
            bg: bg & 0x00FF_FFFF,
        }
    }

    #[inline]
    pub const fn is_glyph(&self) -> bool {
        self.uv_size != 0
    }

    #[inline]
    pub const fn flags(&self) -> u8 {
        (self.fg >> 24) as u8
    }

    #[inline]
    pub const fn is_rounded(&self) -> bool {
        (self.flags() & INST_FLAG_ROUNDED) != 0
    }

    #[inline]
    pub const fn fg_rgb(&self) -> [u8; 3] {
        [self.fg as u8, (self.fg >> 8) as u8, (self.fg >> 16) as u8]
    }

    #[inline]
    pub const fn bg_rgb(&self) -> [u8; 3] {
        [self.bg as u8, (self.bg >> 8) as u8, (self.bg >> 16) as u8]
    }

    #[inline]
    pub fn uv_x(&self) -> f32 {
        f32::from(self.uv_origin as u16) * 0.25
    }

    #[inline]
    pub fn uv_w(&self) -> f32 {
        f32::from(self.uv_size as u16) * 0.25
    }

    #[inline]
    pub fn uv_h(&self) -> f32 {
        f32::from((self.uv_size >> 16) as u16) * 0.25
    }

    #[inline]
    pub fn radius_top(&self) -> f32 {
        if self.is_rounded() {
            f32::from(self.uv_origin as u16) * 0.0625
        } else {
            0.0
        }
    }

    #[inline]
    pub fn radius_bot(&self) -> f32 {
        if self.is_rounded() {
            f32::from((self.uv_origin >> 16) as u16) * 0.0625
        } else {
            0.0
        }
    }

    /// Clip horizontally to `[min_x, max_x]`, updating glyph UV proportionally.
    #[inline]
    pub fn clip_x(&mut self, min_x: f32, max_x: f32) {
        let x = self.pos[0];
        let width = self.size[0];
        let left = x.max(min_x);
        let end = (x + width).min(max_x);
        if end <= left || width <= 0.0 {
            self.size = [0.0, 0.0];
            self.uv_size = 0;
            return;
        }
        if self.is_glyph() {
            let u0 = self.uv_x();
            let v0 = f32::from((self.uv_origin >> 16) as u16) * 0.25;
            let uw = self.uv_w();
            let vh = self.uv_h();
            let new_u0 = u0 + (left - x) / width * uw;
            let new_uw = (end - left) / width * uw;
            self.uv_origin = Self::pack_uv(new_u0, v0);
            self.uv_size = Self::pack_uv(new_uw, vh);
        }
        self.pos[0] = left;
        self.size[0] = end - left;
    }

    /// Clip bottom edge to `max_y`, updating glyph UV height proportionally.
    #[inline]
    pub fn clip_y_max(&mut self, max_y: f32) {
        let y = self.pos[1];
        let h = self.size[1];
        if y >= max_y || h <= 0.0 {
            self.size = [0.0, 0.0];
            self.uv_size = 0;
            return;
        }
        let end = (y + h).min(max_y);
        if end < y + h {
            if self.is_glyph() {
                let uw = self.uv_w();
                let vh = self.uv_h();
                self.uv_size = Self::pack_uv(uw, (end - y) / h * vh);
            }
            self.size[1] = end - y;
        }
    }
}

/// Preserve original colors and native blending for a colored atlas entry.
#[inline]
pub const fn glyph_tint(fg: u32, colored: bool) -> u32 {
    if colored {
        CellInstance::pack_rgba(255, 255, 255, INST_FLAG_COLOR_GLYPH)
    } else {
        fg & 0x00FF_FFFF
    }
}

/// #90 最小对比度强制:对比低于 min 时把 fg 推向白或黑(朝更远的极端
/// 逐通道夹逼,24 步收敛;纯函数可 TDD)
pub fn enforce_contrast(fg: [u8; 3], bg: [u8; 3], min: f32) -> [u8; 3] {
    if min <= 0.0 {
        return fg;
    }
    // min 是 0..1 归一化(Ghostty 同义);WCAG 对比域 1..21 → 映射后比
    let target = min * 21.0;
    let lb = relative_luminance(bg);
    let lf = relative_luminance(fg);
    let cur = (lf.max(lb) + 0.05) / (lf.min(lb) + 0.05);
    if cur >= target {
        return fg;
    }
    let dark_bg = lb < 0.5;
    let mut out = fg;
    for _ in 0..24 {
        let l = relative_luminance(out);
        let ratio = (l.max(lb) + 0.05) / (l.min(lb) + 0.05);
        if ratio >= target {
            break;
        }
        for ch in out.iter_mut() {
            *ch = if dark_bg {
                ch.saturating_add(11)
            } else {
                ch.saturating_sub(11)
            };
        }
    }
    out
}

/// `[u8; 3]` 终端色 → 紧凑打包 RGBA8 `u32` (flags = 0)。
#[inline]
const fn to_color(rgb: [u8; 3]) -> u32 {
    CellInstance::pack_rgb(rgb)
}

/// 圆角 blank quad(2026-10 UI 对标):blend:None 下没有 alpha 混合,圆角
/// 抗锯齿的唯一途径是 per-fragment 把**已知底衬色**与面色按 SDF 覆盖率
/// premix(见 cells.wgsl 的 rounded_coverage)。
fn rounded(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    face: [u8; 3],
    under: [u8; 3],
    radii: (f32, f32), // (上, 下)
) -> CellInstance {
    CellInstance {
        pos: [x, y],
        size: [w, h],
        uv_origin: CellInstance::pack_radii(radii.0, radii.1),
        uv_size: 0,
        fg: CellInstance::pack_rgb_flags(under, INST_FLAG_ROUNDED),
        bg: CellInstance::pack_rgb(face),
    }
}

/// Snapshot the visible screen into draw instances. Two-instance, two-pass
/// contract: pass 1 emits a full-cell background quad (`blank`, ink_mask 0)
/// for EVERY cell, row-major; pass 2 then emits the glyph quad for every
/// non-blank cell (blank cells — space / `WIDE_CHAR_SPACER` — emit nothing
/// in pass 2). Both segments share the single instance buffer and instanced
/// draw. The shader has no blending (last-write-wins), so the interleaved
/// per-cell order would let the NEXT cell's bg quad erase a wide glyph's
/// right half — and any earlier glyph's bleed (italic overhang, descenders).
/// Emitting all bgs before all glyphs makes "every glyph above every bg"
/// true globally, not just within a cell. Glyph quads redundantly paint
/// their own bg over the bbox (harmless overdraw). M0 redraws everything.
///
/// 语义:第一段每格发整格背景 quad(行优先);第二段按格序对非空白格经
/// router 出字形(空格与 `WIDE_CHAR_SPACER` 不发),绘制位置 = 格左上 +
/// `offset_px`、尺寸 = `size_px`(宽字形天然 2 格宽,宽度来自 WIDE_CHAR
/// 格语义而非 `char_width`);INVERSE 与光标各交换一次 fg/bg——先反色后
/// 光标,双交换抵消,光标在反色选区上仍可辨(已裁定顺序)。
pub fn build_instances(
    surface: &Surface,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    selection: Option<&SelectionRange>,
    display_offset: usize,
    cursor: Option<CursorShape>,
) -> Vec<CellInstance> {
    let mut rows = Vec::with_capacity(surface.grid().screen_lines());
    build_rows(
        surface,
        router,
        metrics,
        palette,
        selection,
        display_offset,
        cursor,
        &Damage::Full,
        &mut rows,
    );
    repack(&rows)
}

/// 缩放后的 strip 运行时几何(单源:渲染与 hit-test 都从这里取)。
/// scale = 窗口 DPI/96(M5b 的 DPI_SCALE);cfg = 用户配置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StripMetrics {
    pub title_highlight: bool,
    pub title_highlight_color: Option<[u8; 3]>,
    pub title_highlight_opacity: f32,
    pub title_highlight_radius: f32,
    /// 条总高(两行;客户区顶部,终端区下移此值)
    pub h: f32,
    /// 第一行高:窗口标题 + caption 三键
    pub title_h: f32,
    /// 最大化时标题行额外增高
    pub title_maximized_extra_h: f32,
    pub folder_icon_x: f32,
    pub title_left: f32,
    /// 第二行高:标签 + 右端 "+"
    pub tab_h: f32,
    pub rail_top: f32,
    pub rail_vertical_trim: f32,
    pub pill_inset: f32,
    pub tabs_left: f32,
    /// DPI 缩放系数(96dpi 逻辑 px → 物理 px;曾以 h/STRIP_H_BASE 反推,
    /// 双行后不再成立,显式持有)
    pub k: f32,
    pub plus_w: f32,
    pub plus_btn_size: f32,
    pub plus_btn_r: f32,
    pub plus_icon_size: f32,
    pub tab_min_w: f32,
    pub tab_gap: f32,
    pub tab_pad: f32,
    pub tab_close_w: f32,
    pub tab_close_icon_padding: f32,
    pub caption_icon_padding: f32,
    /// caption 单键宽(— □ ×)
    pub caption_w: f32,
    /// 标签块上圆角半径(下缘直角:活跃块与终端区无缝相接)
    pub tab_top_r: f32,
    /// 溢出滚动箭头钮宽(左右各一,#39)
    pub arrow_w: f32,
    /// tooltip 圆角半径
    pub chip_r: f32,
    /// exit 状态点直径
    pub dot_d: f32,
    /// 标签占满第二行(宽标签);false = 恒 min_w(窄标签)
    pub wide: bool,
    /// 单标签隐藏第二行(false = 恒显)
    pub hide_single: bool,
    /// 条底色覆盖(None = auto:bg 提亮 wash)
    pub bar_c: Option<[u8; 3]>,
    /// auto 条底的提亮比例(聚焦/失焦两档,聚焦位)
    pub bar_wash: f32,
    pub bar_wash_unfocused: f32,
    pub active_tab_mix: f32,
    pub rail_mix: f32,
    pub hover_tab_mix: f32,
    pub tab_border_mix: f32,
    pub shortcut_hint_mix: f32,
    pub button_hover_mix: f32,
    /// 活跃标签面色覆盖(None = auto:聚焦 = bg 原样)
    pub active_c: Option<[u8; 3]>,
    /// 主文字色覆盖(None = auto:调色板 fg)
    pub text_c: Option<[u8; 3]>,
    /// 次级墨色覆盖(None = auto:mix(白,条底,0.35))
    pub dim_c: Option<[u8; 3]>,
    /// 顶栏与标签栏表面风格(pure wgpu,保持几何形状不变)
    pub chrome_style: ChromeStyle,
}

impl StripMetrics {
    /// 配置 + DPI 合成(app 层唯一入口)
    pub fn from_scale_cfg(scale: f32, cfg: &StripCfg) -> Self {
        let s = scale.max(1.0);
        let c = |v: Option<Rgb>| v.map(|r| [r.r, r.g, r.b]);
        Self {
            title_highlight: cfg.title_highlight,
            title_highlight_color: c(cfg.title_highlight_color),
            title_highlight_opacity: cfg.title_highlight_opacity,
            title_highlight_radius: cfg.title_highlight_radius * s,
            title_h: cfg.title_h * s,
            title_maximized_extra_h: cfg.title_maximized_extra_h * s,
            folder_icon_x: cfg.folder_icon_x * s,
            title_left: cfg.title_left * s,
            tab_h: cfg.tab_h * s,
            rail_top: cfg.rail_top * s,
            rail_vertical_trim: cfg.rail_vertical_trim * s,
            pill_inset: cfg.pill_inset * s,
            tabs_left: cfg.tabs_left * s,
            h: (cfg.title_h + cfg.tab_h) * s,
            k: s,
            tab_min_w: cfg.tab_min_w * s,
            tab_gap: cfg.tab_gap * s,
            tab_pad: cfg.tab_pad * s,
            tab_close_w: ((cfg.tab_h - 10.0) * s).max(1.0) * cfg.tab_close_width_ratio,
            tab_close_icon_padding: cfg.tab_close_icon_padding,
            caption_icon_padding: cfg.caption_icon_padding,
            plus_w: cfg.plus_w * s,
            plus_btn_size: cfg.plus_btn_size * s,
            plus_btn_r: cfg.plus_btn_r * s,
            plus_icon_size: cfg.plus_icon_size * s,
            caption_w: cfg.title_h * s * cfg.caption_width_ratio,
            tab_top_r: cfg.tab_corner_r * s,
            arrow_w: 24.0 * s,
            chip_r: 6.0 * s,
            dot_d: 7.0 * s,
            wide: cfg.wide_tabs,
            hide_single: cfg.hide_single,
            bar_c: c(cfg.bar),
            bar_wash: cfg.bar_wash,
            bar_wash_unfocused: cfg.bar_wash_unfocused,
            active_tab_mix: cfg.active_tab_mix,
            rail_mix: cfg.rail_mix,
            hover_tab_mix: cfg.hover_tab_mix,
            tab_border_mix: cfg.tab_border_mix,
            shortcut_hint_mix: cfg.shortcut_hint_mix,
            button_hover_mix: cfg.button_hover_mix,
            active_c: c(cfg.active_tab),
            text_c: c(cfg.text),
            dim_c: c(cfg.dim),
            chrome_style: cfg.chrome_style,
        }
    }
    /// 默认配置(测试/旧路径)
    pub fn from_scale(scale: f32) -> Self {
        Self::from_scale_cfg(scale, &StripCfg::default())
    }
}

impl Default for StripMetrics {
    fn default() -> Self {
        Self::from_scale(1.0)
    }
}

/// D37 exit 状态点形态:绿(0)/红(非 0)/灰(D 参数不可解析)。
/// 色取调色板语义槽(green=2 / red=1 / bright black=8),主题同源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitDot {
    Green,
    Red,
    Gray,
}

/// 第二行标签区起点(条左内边距)
pub fn tabs_x0(sm: &StripMetrics) -> f32 {
    sm.tabs_left
}

/// 第二行右端 "+" 按钮左缘(total_w = 条全宽/客户区宽)
pub fn plus_x(total_w: f32, sm: &StripMetrics) -> f32 {
    total_w - sm.plus_w - 6.0 * sm.k
}

/// 标签可视右缘("+" 左邻呼吸缝;放不下的标签由溢出滚动接管)
pub fn tabs_right(total_w: f32, sm: &StripMetrics) -> f32 {
    plus_x(total_w, sm) - 2.0 * sm.k
}

/// Update pill(Phase A)每字符固定步进(逻辑 px,k=1):渲染与
/// hit-test 共用此单源——字形真实宽度可能随字体变化,但胶囊框恒定,
/// `WM_NCHITTEST`/点击命中与绘制几何永不漂移。
pub const UPDATE_PILL_CHAR_W: f32 = 7.5;
/// Update pill 左右内边距(逻辑 px)。
pub const UPDATE_PILL_PAD_X: f32 = 8.0;
/// Update pill 高度(dp)。
pub const UPDATE_PILL_H: f32 = 18.0;
/// Update pill 标签字符上限(版本串防御截断;合法 semver 远短于此)。
pub const UPDATE_PILL_MAX_CHARS: usize = 32;

/// Update pill 标签文案:`↑ v1.6.0`(箭头 + 单个 v 前缀,重复 v 折叠)。
/// 字符数按 [`UPDATE_PILL_MAX_CHARS`] 防御截断(按字符,不切多字节)。
pub fn update_pill_label(version: &str) -> String {
    let version = version
        .trim()
        .strip_prefix(['v', 'V'])
        .unwrap_or(version.trim());
    let mut label = format!("\u{2191} v{version}");
    if label.chars().count() > UPDATE_PILL_MAX_CHARS {
        label = label.chars().take(UPDATE_PILL_MAX_CHARS).collect();
    }
    label
}

/// 纯几何:第一行更新胶囊的客户区矩形,`None` = 无更新/放不下。
/// `win_w` = 客户区物理宽;胶囊紧贴 caption 三键左侧(胶囊链最右位)。
/// app 层 `WM_NCHITTEST`/点击命中取此单源,不重复布局数学。
pub fn update_pill_rect(
    win_w: f32,
    sm: &StripMetrics,
    extras: &StripExtras,
) -> Option<(f32, f32, f32, f32)> {
    let version = extras.update_version.as_deref().filter(|v| !v.is_empty())?;
    let caption_x = win_w - 3.0 * sm.caption_w;
    update_pill_rect_at(caption_x - 8.0 * sm.k, sm, version)
}

/// 渲染与 [`update_pill_rect`] 共用的核心:`right` = 胶囊链起点
/// (caption 左邻呼吸缝后)。放不下(标题区保底)时 `None`,与其它
/// 第一行胶囊同款守卫。
fn update_pill_rect_at(
    right: f32,
    sm: &StripMetrics,
    version: &str,
) -> Option<(f32, f32, f32, f32)> {
    let label = update_pill_label(version);
    let chars = label.chars().count().min(UPDATE_PILL_MAX_CHARS) as f32;
    let w = 2.0 * UPDATE_PILL_PAD_X * sm.k + chars * UPDATE_PILL_CHAR_W * sm.k;
    let h = (UPDATE_PILL_H * sm.k).min((sm.title_h - 8.0 * sm.k).max(12.0 * sm.k));
    let x = right - w;
    if x < sm.title_left + 24.0 * sm.k {
        return None;
    }
    Some((x, (sm.title_h - h) * 0.5, w, h))
}

/// 标签宽(均分填充):标签占满第二行可用宽(用户 2026-10-12 裁定
/// "占满没事";Ghostty `gtk-wide-tabs` 默认 true 同义);可用域 =
/// tabs_x0 到 tabs_right(右端 "+" 左缘)。放不下(min_w × n > 可用域)
/// 则固定 min_w 由溢出滚动兜底。等宽单值,渲染与 hit-test 同源。
pub fn equal_tab_w(n: usize, avail_w: f32, sm: &StripMetrics) -> f32 {
    if n == 0 {
        return sm.tab_min_w;
    }
    let gaps = sm.tab_gap * n as f32;
    let body = (tabs_right(avail_w, sm) - tabs_x0(sm) - gaps).max(0.0);
    (body / n as f32).max(sm.tab_min_w)
}

/// 当前标签宽策略(2026-10-12 全量可配):wide = 均分占满,窄标签 =
/// 恒 min_w——渲染与 hit-test 都取此单源
pub fn tab_w_now(n: usize, avail_w: f32, sm: &StripMetrics) -> f32 {
    if sm.wide {
        equal_tab_w(n, avail_w, sm)
    } else {
        sm.tab_min_w
    }
}

/// CSS `ease`(= cubic-bezier(0.25, 0.1, 0.25, 1))的纵向进度:给定
/// 时间分数 t,二分解出横坐标参数 u(x(u)=t,24 次收敛到 2^-24)再取
/// y(u)。曲线取自 libadwaita 新页入场的 ADW_EASE 路径(仅参考数值)。
pub fn ease_css(t: f32) -> f32 {
    const X1: f32 = 0.25;
    const Y1: f32 = 0.1;
    const X2: f32 = 0.25;
    const Y2: f32 = 1.0;
    let bezier = |a: f32, b: f32, u: f32| {
        3.0 * (1.0 - u) * (1.0 - u) * u * a + 3.0 * (1.0 - u) * u * u * b + u * u * u
    };
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if bezier(X1, X2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bezier(Y1, Y2, (lo + hi) * 0.5)
}

/// Widths of the entering and existing tabs, followed by the entering tab's gap.
/// Growing the gap with the width preserves the previous layout at progress zero.
pub fn anim_tab_geometry(
    n: usize,
    avail_w: f32,
    sm: &StripMetrics,
    entering: usize,
    p: f32,
) -> (f32, f32, f32) {
    let final_w = tab_w_now(n, avail_w, sm);
    let prev_w = tab_w_now(n.saturating_sub(1), avail_w, sm);
    let p = p.clamp(0.0, 1.0);
    if entering >= n {
        return (final_w, final_w, sm.tab_gap);
    }
    (final_w * p, prev_w + (final_w - prev_w) * p, sm.tab_gap * p)
}

/// Widths of the collapsing closed-tab gap and remaining tabs, followed by the
/// collapsing gap's spacing. `n` is the post-close tab count; at `p = 0` this
/// matches the pre-close `(n + 1)` layout, and at `p = 1` it lands on `n`.
pub fn close_tab_geometry(n: usize, avail_w: f32, sm: &StripMetrics, p: f32) -> (f32, f32, f32) {
    let final_w = tab_w_now(n, avail_w, sm);
    let prev_w = tab_w_now(n.saturating_add(1), avail_w, sm);
    let p = p.clamp(0.0, 1.0);
    let rem = 1.0 - p;
    (
        prev_w * rem,
        prev_w + (final_w - prev_w) * p,
        sm.tab_gap * rem,
    )
}

/// Scroll steps use tab_min_w pixels in every width policy. Half a physical
/// pixel absorbs the round-off from equal-width division before ceil().
pub fn tab_scroll_max(n: usize, avail_w: f32, sm: &StripMetrics) -> i32 {
    if n == 0 || !avail_w.is_finite() || avail_w <= 0.0 {
        return 0;
    }
    let need = tabs_x0(sm) + n as f32 * (tab_w_now(n, avail_w, sm) + sm.tab_gap) - sm.tab_gap;
    let overflow = need - tabs_right(avail_w, sm);
    if overflow <= 0.5 {
        0
    } else {
        (overflow / sm.tab_min_w).ceil() as i32
    }
}

/// Keep the active tab visible using the same pixel displacement as drawing.
pub fn tab_follow_scroll(
    n: usize,
    active: usize,
    current: i32,
    avail_w: f32,
    sm: &StripMetrics,
) -> i32 {
    let max = tab_scroll_max(n, avail_w, sm);
    let current = current.clamp(0, max);
    if max == 0 {
        return 0;
    }
    let w = tab_w_now(n, avail_w, sm);
    let left = tabs_x0(sm) + active.min(n - 1) as f32 * (w + sm.tab_gap);
    let shift = current as f32 * sm.tab_min_w;
    let next = if left - shift < tabs_x0(sm) {
        ((left - tabs_x0(sm)) / sm.tab_min_w).floor() as i32
    } else if left + w - shift > tabs_right(avail_w, sm) {
        ((left + w - tabs_right(avail_w, sm)) / sm.tab_min_w).ceil() as i32
    } else {
        current
    };
    next.clamp(0, max)
}

/// strip 布局参数(T8 溢出滚动):tab_scroll = 向左滚过的标签数。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StripLayout {
    pub tab_scroll: i32,
}

/// strip 杂项参数打包(M5b/T3 起参数超限):状态点/pane 退出态/caption 区。
/// tab_dx 非 Copy(Vec)——拖拽挤压的邻位滑移量按原始下标对位。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StripExtras {
    /// Insertion index indicated while a tab from another window is over the strip.
    pub drop_slot: Option<usize>,
    pub window_title: Option<String>,
    /// Optional accents indexed like the tab titles.
    pub tab_colors: Vec<Option<[u8; 3]>>,
    pub tab_shortcuts: Vec<Option<String>>,
    /// Highest-priority pane badge for each tab.
    pub tab_badges: Vec<BadgeState>,
    /// Highest-priority OSC 9;4 progress state for each tab (#199).
    pub tab_progress: Vec<Option<OscProgress>>,
    /// D37 OSC 133 exit 状态点
    pub exit_dot: Option<ExitDot>,
    /// T8 系统按钮区起点(客户区坐标)
    pub caption_x: Option<f32>,
    /// T8 溢出滚动布局
    pub layout: StripLayout,
    /// M5b/T3 pane 退出码(活跃 pane 已退出时显示 [exit N])
    pub pane_exit: Option<u32>,
    /// 悬停态(2026-10 UI 对标):标签/加号/caption 按钮的可视反馈
    pub hover: StripHover,
    /// 最大化态(2026-10-07):true 时最大化钮显还原图标(E923)
    pub zoomed: bool,
    /// 分屏临时最大化态(#190):true 时第一行右侧显示紧凑 `ZOOMED` 胶囊徽章
    pub pane_zoomed: bool,
    /// 当前标签同步广播输入目标窗格数(#193):>0 时第一行右侧显示亮琥珀 `BROADCAST · N PANES` 强警示胶囊
    pub broadcast_panes: usize,
    /// 当前附着 mux 域标识(#210):非空时第一行左侧显示紧凑 Domain 胶囊(如 `local · mux`)
    pub domain_label: Option<String>,
    /// 可用更新版本(Phase A,如 `1.6.0`):非空时第一行右端 caption 左侧
    /// 显示 `↑ v1.6.0` 胶囊(owned 与 `window_title` 同型——StripCache 以
    /// `PartialEq` 整体比对,版本变化自然失效缓存)。
    pub update_version: Option<String>,
    /// 跨标签需要关注的 pane 计数(#195/#210):>0 时第一行右侧显示 `Attention: N ⌃⇧U` 胶囊
    pub attention_count: usize,
    /// 窗口聚焦相位(2026-10-12):1.0 = 聚焦,0.0 = 失焦(颜色由配置合成)——**连续值**,app 侧动画驱动(WM_TIMER 渐进),
    /// 切换不跳变(上游 becomeMain/resignMain 语义的动画化)
    pub focus: f32,
    /// 活跃标签胶囊横移量(动画中):非零时活跃标签 x0 偏移此值,衰减到
    /// 0 即完成——切换/新建/关闭时 app 侧置初值,标签切换的滑动即此
    pub capsule_dx: f32,
    /// 拖拽换序(挤压式):(被拖下标, 目标槽位, 被拖标签左缘 px[标签空间,
    /// 含滚动 shift])。拖住的手粘光标,其余标签按槽位实时让位,松手由
    /// app 侧提交顺序(Chrome/Adw 语义,2026-10-12 二版)
    pub drag: Option<(usize, usize, f32)>,
    /// 邻位滑移量(按原始下标):槽位变化时 app 侧记跳变差并指数衰减到
    /// 0——挤压是**滑**过去不是瞬移(2026-10-12 三版,用户裁定)
    pub tab_dx: Vec<f32>,
    /// 新增标签入场:(进入中标签下标, 缓动进度 0..1)。进入标签宽 =
    /// 进度×终宽,既有标签宽在旧/新均分宽间 lerp;命中与绘制同几何。
    pub new_tab: Option<(usize, f32)>,
    /// 关闭标签收起:(被关标签原槽位 0..=n, 缓动进度 0..1)。被关槽位
    /// 从旧宽平滑缩到 0,剩余标签平滑撑宽;2→1 时同步收起第二行。
    pub close_tab: Option<(usize, f32)>,
}

/// strip 悬停命中(与 app 层 hit-test 同几何单源;命中区互斥)。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StripHover {
    /// 悬停的非激活标签(激活标签无反馈必要)
    pub tab: Option<usize>,
    pub plus: bool,
    /// 溢出滚动箭头(#39;仅溢出时有效)
    pub arrow_l: bool,
    pub arrow_r: bool,
    /// caption 三键(— □ ×)
    pub caption: Option<CaptionBtn>,
}

/// 第二行命中(与渲染几何同源):标签 / "+" / 溢出箭头(#39)
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StripTabHit {
    Tab(usize),
    Plus,
    ArrowLeft,
    ArrowRight,
}

/// caption 按钮序(与 NCHITTEST 的从左到右一致)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionBtn {
    Min,
    Max,
    Close,
}

/// 整行文本提取(#58 可点击路径 / 未来搜索共用):字符拼串 + 字符→格
/// 边界映射(每字符起始列,末项为行尾列)。续格不产字符,组合符共用列。
/// line 为 buffer 行(i32,负 = 历史)。
pub fn row_string(grid: &Grid<Cell>, line: i32) -> (String, Vec<usize>) {
    let cols = grid.columns();
    let mut text = String::with_capacity(cols);
    let mut cell_of = Vec::with_capacity(cols + 1);
    for c in 0..cols {
        let cell = &grid[Line(line)][Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        text.push(cell.c);
        cell_of.push(c);
        if let Some(extra) = cell.zerowidth() {
            for ch in extra {
                text.push(*ch);
                cell_of.push(c);
            }
        }
    }
    // Character boundaries, including the end of the row. The next boundary
    // gives the full terminal width of a wide character, including its spacer.
    cell_of.push(cols);
    (text, cell_of)
}

/// #57 搜索的行索引:逐字符小写化,每字符携带 (起始列, 占列数) span。
/// 取代旧"整串 to_lowercase + 字节偏移":整串折叠会变长变位(İ→i̇
/// 两字符),之后字节偏移既对不上原行也不等于列号;宽字符占 2 列而
/// UTF-8 是 3/4 字节——"字节偏移当列、字符数当宽"在 CJK/emoji 上
/// 双双错位。WIDE_CHAR_SPACER 续格不产出字符(字符属首格,续格只是
/// 占位)。折叠展开的多字符共享源格 span,列号永不失真。
pub fn row_fold(grid: &Grid<Cell>, line: i32) -> (Vec<char>, Vec<(usize, usize)>) {
    let cols = grid.columns();
    let mut hay = Vec::with_capacity(cols);
    let mut spans = Vec::with_capacity(cols);
    row_fold_into(grid, line, &mut hay, &mut spans);
    (hay, spans)
}

/// 复用调用方 `hay`/`spans` 缓冲的行级搜索折叠(10k 行全量扫描零逐行堆分配,
/// ASCII 走直接 `to_ascii_lowercase` 快路径)。
pub fn row_fold_into(
    grid: &Grid<Cell>,
    line: i32,
    hay: &mut Vec<char>,
    spans: &mut Vec<(usize, usize)>,
) {
    hay.clear();
    spans.clear();
    let cols = grid.columns();
    let row = &grid[Line(line)];
    for c in 0..cols {
        let cell = &row[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let w = if cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        };
        // DCH/ICH can leave an orphan spacer. Derive positions from the grid,
        // rather than assuming every skipped spacer has a preceding wide cell.
        if cell.c.is_ascii() {
            hay.push(cell.c.to_ascii_lowercase());
            spans.push((c, w));
        } else {
            for lc in fold_search_char(cell.c) {
                hay.push(lc);
                spans.push((c, w));
            }
        }
    }
}

/// Shared case-insensitive search folding for grid characters and queries.
/// Normalize final sigma as well, so Σ/σ/ς match independently of word position.
/// Unlike str::to_lowercase, this does not apply a different contextual mapping
/// to a multi-character query than to characters extracted from terminal cells.
pub fn fold_search(text: &str) -> Vec<char> {
    text.chars().flat_map(fold_search_char).collect()
}

fn fold_search_char(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|lc| if lc == 'ς' { 'σ' } else { lc })
}

/// 在 row_fold 产物上找全部命中(非重叠推进):返回 (起始列, 占列宽)。
/// needle 需调用方先经 fold_search。宽度按列计:命中跨宽字符时含其双列
/// (高亮矩形直接乘 cell_width,见 app 侧消费)。
pub fn find_row_matches(
    hay: &[char],
    spans: &[(usize, usize)],
    needle: &[char],
) -> Vec<(usize, usize)> {
    let mut hits = Vec::new();
    find_row_matches_into(hay, spans, needle, &mut hits);
    hits
}

/// 复用调用方 `hits` 缓冲的非重叠行内匹配,首字符快速扫描跳过绝大多数不匹配列。
pub fn find_row_matches_into(
    hay: &[char],
    spans: &[(usize, usize)],
    needle: &[char],
    hits: &mut Vec<(usize, usize)>,
) {
    hits.clear();
    let nlen = needle.len();
    if nlen == 0 || hay.len() < nlen || spans.len() != hay.len() {
        return;
    }
    let first = needle[0];
    let limit = hay.len() - nlen + 1;
    let mut i = 0;
    while i < limit {
        let Some(rel) = hay[i..limit].iter().position(|&c| c == first) else {
            break;
        };
        i += rel;
        if hay[i + 1..i + nlen] == needle[1..] {
            let (c0, _) = spans[i];
            let (cl, wl) = spans[i + nlen - 1];
            hits.push((c0, cl + wl - c0));
            i += nlen;
        } else {
            i += 1;
        }
    }
}

/// tab strip 的 UI 实例(T7,spec §3 同管线),**双行形制**(2026-10-12
/// 用户裁定):第一行 = 窗口标题 + 右端 caption 三键
/// (— □ ×);第二行 = 均分标签占满 + 右端 "+" 开新标签;再下才是终端
/// 主体。单标签时第二行整行隐藏(上游 hasTabBar 同款)。
/// 条底采用配置中的聚焦/失焦加深比例(上游 becomeMain/
/// resignMain 同款),活跃标签块 = 终端底色原样、上圆下方与内容区无缝
/// 相接。strip 文字走**小号等宽路由**(9.5pt 共享图集,app 侧注入;
/// 字号 12pt 的终端路由出的大字形会挤出 × 关闭区,用户实报)。
/// exit_dot(D37):活跃标签命令状态点,"+" 左邻固定锚。
/// pane_exit(M5b/T3):[exit N] 文本,状态点左侧。
/// layout(T8):溢出滚动——越界标签不发射,滚轮驱动,箭头命中区暂缓。
pub fn strip_quads(
    titles: &[(&str, bool)],
    router: &mut dyn GlyphRouter,
    // 角标小字路由(≈0.875× UI 字号,共享图集):小字号栅格化 + 同字号
    // advance 测宽,不缩放已有位图(2026-12-02 定稿提案 B)
    hint: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    sm: &StripMetrics,
    extras: StripExtras,
) -> Vec<CellInstance> {
    let mut out = Vec::new();
    strip_quads_into(
        titles, router, hint, metrics, palette, sm, &extras, &mut out,
    );
    out
}

/// 复用调用方 `out` 缓冲构建顶栏/标签栏实例(避免动画与缓存重建逐帧分配 `Vec`)。
#[allow(clippy::too_many_arguments)]
pub fn strip_quads_into(
    titles: &[(&str, bool)],
    router: &mut dyn GlyphRouter,
    hint: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    sm: &StripMetrics,
    extras: &StripExtras,
    out: &mut Vec<CellInstance>,
) {
    let &StripExtras {
        drop_slot,
        ref window_title,
        ref tab_colors,
        ref tab_shortcuts,
        ref tab_badges,
        ref tab_progress,
        exit_dot,
        caption_x,
        layout,
        pane_exit,
        hover,
        zoomed,
        pane_zoomed,
        broadcast_panes,
        ref domain_label,
        ref update_version,
        attention_count,
        focus,
        capsule_dx,
        drag,
        ref tab_dx,
        new_tab,
        close_tab,
    } = extras;
    out.clear();
    let total_w = titles.len() as f32 * sm.tab_min_w + sm.plus_w;
    let bg_of = |rgb: [u8; 3]| to_color(rgb);
    let bg3 = rgb3(palette.bg);
    // Auto chrome tracks the terminal background, with a slight darkening
    // as focus fades. Explicit strip colors stay fixed.
    let focus = focus.clamp(0.0, 1.0);
    let wash = sm.bar_wash + (sm.bar_wash_unfocused - sm.bar_wash) * (1.0 - focus);
    let bar = sm.bar_c.unwrap_or_else(|| mix(bg3, [0; 3], wash));
    let active_face = sm
        .active_c
        .unwrap_or_else(|| mix(bar, rgb3(palette.fg), sm.active_tab_mix));
    let white = sm
        .text_c
        .unwrap_or([palette.fg.r, palette.fg.g, palette.fg.b]);
    let dim_mix = if relative_luminance(bg3) > 0.5 {
        0.10
    } else {
        0.35
    };
    let ink2 = sm.dim_c.unwrap_or_else(|| mix(white, bar, dim_mix));
    let k = sm.k;
    let badge_d = (6.0 * k).round();
    let badge_gap = (6.0 * k).round();
    let badge_color = |state: BadgeState, backdrop: [u8; 3]| {
        let index = match state {
            BadgeState::None => return None,
            BadgeState::Idle => 2,
            BadgeState::Running => 4,
            BadgeState::Attention => 3,
        };
        Some(enforce_contrast(
            rgb3(palette.colors[index]),
            backdrop,
            palette.minimum_contrast,
        ))
    };
    let cw = metrics.cell_width;
    // 等宽格步进的字符步长:宽字形(CJK)按墨宽推进,窄字符不小于格宽
    let adv = |g: &crate::font::router::GlyphInfo| g.size_px[0].max(cw);
    // 单标签 = 无第二行(上游 hasTabBar 同款;strip-hide-single-tab = false
    // 可恒显):条高只余标题行;2→1 关闭收起期间临时保留第二行以平滑收拢。
    let close_anim =
        close_tab.filter(|(slot, _)| *slot <= titles.len() && drag.is_none() && new_tab.is_none());
    let closing_single = sm.hide_single && titles.len() == 1 && close_anim.is_some();
    let single = sm.hide_single && titles.len() <= 1 && drop_slot.is_none() && !closing_single;
    let eff_h = if single {
        sm.title_h
    } else if closing_single {
        let p = close_anim.unwrap().1.clamp(0.0, 1.0);
        sm.title_h + (sm.h - sm.title_h) * (1.0 - p)
    } else if sm.hide_single
        && titles.len() == 2
        && let Some((_, p)) = new_tab.filter(|(i, _)| *i < titles.len() && drag.is_none())
    {
        sm.title_h + (sm.h - sm.title_h) * p.clamp(0.0, 1.0)
    } else {
        sm.h
    };
    // 全条底(两行同色;发丝线退役——活跃块要与内容区无缝相接)
    let strip_w = caption_x
        .map(|cx| (cx + 3.0 * sm.caption_w).max(0.0))
        .unwrap_or(total_w);
    out.push(with_backdrop(CellInstance::solid(
        0.0,
        0.0,
        strip_w,
        eff_h,
        bg_of(bar),
        bg_of(bar),
    )));

    // ---- 第一行:窗口标题(caption 左界内,超宽省略号)
    let mut title_y = (sm.title_h - metrics.line_height).max(0.0) / 2.0;
    let mut left = sm.title_left;
    let folder = rgb3(palette.colors[4]);
    out.push(with_backdrop(rounded(
        sm.folder_icon_x,
        (sm.title_h - 11.0 * k) * 0.5 + 2.0 * k,
        12.0 * k,
        9.0 * k,
        folder,
        bar,
        (1.5 * k, 1.5 * k),
    )));
    out.push(with_backdrop(rounded(
        sm.folder_icon_x,
        (sm.title_h - 11.0 * k) * 0.5,
        5.0 * k,
        3.0 * k,
        folder,
        bar,
        (1.0 * k, 0.0),
    )));
    let mut right = (caption_x.unwrap_or(strip_w) - 8.0 * k).max(left);
    // ---- 第一行右端更新胶囊(Phase A):有新 release 时 `↑ v1.6.0` 紧贴
    // caption 左侧(胶囊链最右位,后续 BROADCAST/ZOOMED/Attention 依次
    // 让位),标题省略号绝不与之重叠;几何与 `update_pill_rect` 单源,
    // NCHITTEST/点击命中共用。
    if let Some(version) = update_version.as_deref().filter(|v| !v.is_empty())
        && let Some((u_x, u_y, u_w, u_h)) = update_pill_rect_at(right, sm, version)
    {
        let label = update_pill_label(version);
        let u_adv = UPDATE_PILL_CHAR_W * k;
        let mut u_glyphs = Vec::with_capacity(label.len());
        for ch in label.chars().take(UPDATE_PILL_MAX_CHARS) {
            u_glyphs.push((hint.route(ch, GlyphStyle::PLAIN), u_adv));
        }
        // 低饱和强调:调色板 4 号槽(blue)向条底轻混,墨色过对比度校正
        let accent = rgb3(palette.colors[4]);
        let pill_bg = mix(bar, accent, 0.22 * (0.55 + 0.45 * focus));
        let pill_ink =
            enforce_contrast(mix(accent, white, 0.45), pill_bg, palette.minimum_contrast);
        let r = u_h * 0.5;
        out.push(rounded(u_x, u_y, u_w, u_h, pill_bg, bar, (r, r)));
        let (u_top, u_bot) = u_glyphs
            .iter()
            .map(|(g, _)| *g)
            .filter(|g| g.size_px[1] > 0.0)
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), g| {
                (t.min(g.offset_px[1]), b.max(g.offset_px[1] + g.size_px[1]))
            });
        let u_ty = if u_top.is_finite() && u_bot.is_finite() {
            u_y + (u_h - (u_bot - u_top)) * 0.5 - u_top
        } else {
            u_y + (u_h - metrics.line_height).max(0.0) * 0.5
        };
        let mut ux = u_x + UPDATE_PILL_PAD_X * k;
        for (g, a) in &u_glyphs {
            if g.size_px[0] > 0.0 {
                out.push(CellInstance::glyph(
                    ux + g.offset_px[0],
                    u_ty + g.offset_px[1],
                    g.size_px[0],
                    g.size_px[1],
                    g.uv,
                    bg_of(pill_ink),
                    bg_of(pill_bg),
                    g.color,
                ));
            }
            ux += *a;
        }
        right = (u_x - 8.0 * k).max(left);
    }
    // ---- 第一行左侧 Domain 胶囊(#210):附着 mica-mux 时展示紧凑域徽章并右移标题起点
    if let Some(dom) = domain_label.as_deref().filter(|s| !s.is_empty()) {
        let mut d_glyphs = Vec::with_capacity(dom.len());
        let mut d_text_w = 0.0f32;
        for ch in dom.chars().take(32) {
            let g = hint.route(ch, GlyphStyle::PLAIN);
            let a = hint
                .ui_advance(ch)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| adv(&g));
            d_text_w += a;
            d_glyphs.push((g, a));
        }
        let d_pad_x = 7.0 * k;
        let d_dot = (5.0 * k).round().max(4.0);
        let d_gap = 5.0 * k;
        let d_pill_w = d_pad_x + d_dot + d_gap + d_text_w + d_pad_x;
        let d_pill_h = (18.0 * k).min((sm.title_h - 8.0 * k).max(12.0 * k));
        if left + d_pill_w + 24.0 * k <= right {
            let d_y = (sm.title_h - d_pill_h) * 0.5;
            let pill_bg = mix(bar, white, 0.08 * (0.55 + 0.45 * focus));
            let pill_ink = mix(ink2, white, 0.45 * focus);
            let dot_col =
                enforce_contrast(rgb3(palette.colors[2]), pill_bg, palette.minimum_contrast);
            let r = d_pill_h * 0.5;
            out.push(rounded(left, d_y, d_pill_w, d_pill_h, pill_bg, bar, (r, r)));
            out.push(rounded(
                left + d_pad_x,
                d_y + (d_pill_h - d_dot) * 0.5,
                d_dot,
                d_dot,
                dot_col,
                pill_bg,
                (d_dot * 0.5, d_dot * 0.5),
            ));
            let (d_top, d_bot) = d_glyphs
                .iter()
                .map(|(g, _)| g)
                .filter(|g| g.size_px[1] > 0.0)
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), g| {
                    (t.min(g.offset_px[1]), b.max(g.offset_px[1] + g.size_px[1]))
                });
            let d_ty = if d_top.is_finite() && d_bot.is_finite() {
                d_y + (d_pill_h - (d_bot - d_top)) * 0.5 - d_top
            } else {
                d_y + (d_pill_h - metrics.line_height).max(0.0) * 0.5
            };
            let mut dx = left + d_pad_x + d_dot + d_gap;
            for (g, a) in &d_glyphs {
                if g.size_px[0] > 0.0 {
                    out.push(CellInstance::glyph(
                        dx + g.offset_px[0],
                        d_ty + g.offset_px[1],
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(pill_ink),
                        bg_of(pill_bg),
                        g.color,
                    ));
                }
                dx += *a;
            }
            left += d_pill_w + 8.0 * k;
        }
    }
    // ---- 第一行右端状态胶囊(#193/#190/#195/#210):`BROADCAST · N PANES`、`ZOOMED` 与 `Attention: N ⌃⇧U`
    // 紧贴 caption 左侧,先算胶囊宽并收缩 `right`,确保窗口标题超宽省略号绝不与胶囊重叠。
    if broadcast_panes > 0 {
        let label = if broadcast_panes == 1 {
            "BROADCAST · 1 PANE".to_string()
        } else {
            format!("BROADCAST · {broadcast_panes} PANES")
        };
        let mut b_glyphs = Vec::with_capacity(label.len());
        let mut b_text_w = 0.0f32;
        for ch in label.chars() {
            let g = hint.route(ch, GlyphStyle::PLAIN);
            let a = hint
                .ui_advance(ch)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| adv(&g));
            b_text_w += a;
            b_glyphs.push((g, a));
        }
        let b_pad_x = 8.0 * k;
        let b_dot = (6.0 * k).round().max(4.0);
        let b_gap = 5.0 * k;
        let b_pill_w = b_pad_x + b_dot + b_gap + b_text_w + b_pad_x;
        let b_pill_h = (18.0 * k).min((sm.title_h - 8.0 * k).max(12.0 * k));
        let b_x = right - b_pill_w;
        if b_x >= left + 24.0 * k {
            let b_y = (sm.title_h - b_pill_h) * 0.5;
            // High-visibility amber fill + crisp dark ink so accidental broadcast onto SSH hosts is impossible to miss.
            let pill_bg: [u8; 3] = [245, 158, 11];
            let pill_ink: [u8; 3] = [18, 18, 18];
            let dot_col: [u8; 3] = [18, 18, 18];
            let r = b_pill_h * 0.5;
            out.push(rounded(b_x, b_y, b_pill_w, b_pill_h, pill_bg, bar, (r, r)));
            out.push(rounded(
                b_x + b_pad_x,
                b_y + (b_pill_h - b_dot) * 0.5,
                b_dot,
                b_dot,
                dot_col,
                pill_bg,
                (b_dot * 0.5, b_dot * 0.5),
            ));
            let (b_top, b_bot) = b_glyphs
                .iter()
                .map(|(g, _)| g)
                .filter(|g| g.size_px[1] > 0.0)
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), g| {
                    (t.min(g.offset_px[1]), b.max(g.offset_px[1] + g.size_px[1]))
                });
            let b_ty = if b_top.is_finite() && b_bot.is_finite() {
                b_y + (b_pill_h - (b_bot - b_top)) * 0.5 - b_top
            } else {
                b_y + (b_pill_h - metrics.line_height).max(0.0) * 0.5
            };
            let mut bx = b_x + b_pad_x + b_dot + b_gap;
            for (g, a) in &b_glyphs {
                if g.size_px[0] > 0.0 {
                    out.push(CellInstance::glyph(
                        bx + g.offset_px[0],
                        b_ty + g.offset_px[1],
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(pill_ink),
                        bg_of(pill_bg),
                        g.color,
                    ));
                }
                bx += *a;
            }
            right = (b_x - 8.0 * k).max(left);
        }
    }
    if pane_zoomed {
        let label = "ZOOMED";
        let mut z_glyphs = Vec::with_capacity(label.len());
        let mut z_text_w = 0.0f32;
        for ch in label.chars() {
            let g = hint.route(ch, GlyphStyle::PLAIN);
            let a = hint
                .ui_advance(ch)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| adv(&g));
            z_text_w += a;
            z_glyphs.push((g, a));
        }
        let z_pad_x = 7.0 * k;
        let z_pill_w = z_text_w + 2.0 * z_pad_x;
        let z_pill_h = (18.0 * k).min((sm.title_h - 8.0 * k).max(12.0 * k));
        let z_x = right - z_pill_w;
        if z_x >= left + 24.0 * k {
            let z_y = (sm.title_h - z_pill_h) * 0.5;
            let accent = rgb3(palette.colors[5]);
            let pill_bg = mix(bar, accent, 0.24 * (0.55 + 0.45 * focus));
            let pill_ink = mix(accent, white, 0.55);
            let r = z_pill_h * 0.5;
            out.push(rounded(z_x, z_y, z_pill_w, z_pill_h, pill_bg, bar, (r, r)));
            let (z_top, z_bot) = z_glyphs
                .iter()
                .map(|(g, _)| g)
                .filter(|g| g.size_px[1] > 0.0)
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), g| {
                    (t.min(g.offset_px[1]), b.max(g.offset_px[1] + g.size_px[1]))
                });
            let z_ty = if z_top.is_finite() && z_bot.is_finite() {
                z_y + (z_pill_h - (z_bot - z_top)) * 0.5 - z_top
            } else {
                z_y + (z_pill_h - metrics.line_height).max(0.0) * 0.5
            };
            let mut zx = z_x + z_pad_x;
            for (g, a) in &z_glyphs {
                if g.size_px[0] > 0.0 {
                    out.push(CellInstance::glyph(
                        zx + g.offset_px[0],
                        z_ty + g.offset_px[1],
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(pill_ink),
                        bg_of(pill_bg),
                        g.color,
                    ));
                }
                zx += *a;
            }
            right = (z_x - 8.0 * k).max(left);
        }
    }
    if attention_count > 0 {
        let label = format!("Attention: {attention_count} \u{2303}\u{21E7}U");
        let mut a_glyphs = Vec::with_capacity(label.len());
        let mut a_text_w = 0.0f32;
        for ch in label.chars() {
            let g = hint.route(ch, GlyphStyle::PLAIN);
            let a = hint
                .ui_advance(ch)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| adv(&g));
            a_text_w += a;
            a_glyphs.push((g, a));
        }
        let a_pad_x = 8.0 * k;
        let a_dot = (5.0 * k).round().max(4.0);
        let a_gap = 5.0 * k;
        let a_pill_w = a_pad_x + a_dot + a_gap + a_text_w + a_pad_x;
        let a_pill_h = (18.0 * k).min((sm.title_h - 8.0 * k).max(12.0 * k));
        let a_x = right - a_pill_w;
        if a_x >= left + 24.0 * k {
            let a_y = (sm.title_h - a_pill_h) * 0.5;
            let amber = rgb3(palette.colors[3]);
            let pill_bg = mix(bar, amber, 0.22 * (0.55 + 0.45 * focus));
            let pill_ink =
                enforce_contrast(mix(amber, white, 0.45), pill_bg, palette.minimum_contrast);
            let dot_col = enforce_contrast(amber, pill_bg, palette.minimum_contrast);
            let r = a_pill_h * 0.5;
            out.push(rounded(a_x, a_y, a_pill_w, a_pill_h, pill_bg, bar, (r, r)));
            out.push(rounded(
                a_x + a_pad_x,
                a_y + (a_pill_h - a_dot) * 0.5,
                a_dot,
                a_dot,
                dot_col,
                pill_bg,
                (a_dot * 0.5, a_dot * 0.5),
            ));
            let (a_top, a_bot) = a_glyphs
                .iter()
                .map(|(g, _)| g)
                .filter(|g| g.size_px[1] > 0.0)
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(t, b), g| {
                    (t.min(g.offset_px[1]), b.max(g.offset_px[1] + g.size_px[1]))
                });
            let a_ty = if a_top.is_finite() && a_bot.is_finite() {
                a_y + (a_pill_h - (a_bot - a_top)) * 0.5 - a_top
            } else {
                a_y + (a_pill_h - metrics.line_height).max(0.0) * 0.5
            };
            let mut ax = a_x + a_pad_x + a_dot + a_gap;
            for (g, a) in &a_glyphs {
                if g.size_px[0] > 0.0 {
                    out.push(CellInstance::glyph(
                        ax + g.offset_px[0],
                        a_ty + g.offset_px[1],
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(pill_ink),
                        bg_of(pill_bg),
                        g.color,
                    ));
                }
                ax += *a;
            }
            right = (a_x - 8.0 * k).max(left);
        }
    }
    let pad_x = if sm.title_highlight { 8.0 * k } else { 0.0 };
    // 单行(单会话)不再画标签状态点:第二行的一切标识随行退场,第一行
    // 只剩窗口标题(定稿 2026-12-02)。
    let title_avail = (right - left - 2.0 * pad_x).max(0.0);
    let title = window_title.as_deref().unwrap_or_else(|| {
        titles
            .iter()
            .find(|(_, active)| *active)
            .map_or("", |(t, _)| *t)
    });
    let ell = router.route('\u{2026}', GlyphStyle::PLAIN);
    let ell_advance = router.ui_advance('\u{2026}').unwrap_or_else(|| adv(&ell));
    let mut routed = Vec::with_capacity(title.len().min(128));
    let mut total_width = 0.0;
    // Stop querying invisible suffix glyphs once title overflow is established.
    for ch in title.chars().take(4096) {
        let glyph = router.route(ch, GlyphStyle::PLAIN);
        let advance = router
            .ui_advance(ch)
            .filter(|a| a.is_finite() && *a >= 0.0)
            .unwrap_or_else(|| adv(&glyph));
        total_width += advance;
        routed.push((glyph, advance));
        if total_width > title_avail {
            break;
        }
    }
    let mut text_w = 0.0;
    let mut n_take = 0;
    let with_ell = total_width > title_avail && ell_advance <= title_avail;
    for (_, advance) in &routed {
        if text_w + advance + if with_ell { ell_advance } else { 0.0 } > title_avail {
            break;
        }
        text_w += advance;
        n_take += 1;
    }
    if with_ell {
        text_w += ell_advance;
    }
    let (ink_top, ink_bottom) = routed
        .iter()
        .take(n_take)
        .map(|(g, _)| g)
        .chain(with_ell.then_some(&ell))
        .filter(|g| g.size_px[1] > 0.0)
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(top, bottom), g| {
            (
                top.min(g.offset_px[1]),
                bottom.max(g.offset_px[1] + g.size_px[1]),
            )
        });
    if ink_top.is_finite() && ink_bottom.is_finite() {
        title_y = (sm.title_h - (ink_bottom - ink_top)) * 0.5 - ink_top;
    }
    let text_x = left + pad_x;
    let title_face = if sm.title_highlight && text_w > 0.0 {
        let accent = sm.title_highlight_color.unwrap_or(white);
        mix(
            bar,
            accent,
            sm.title_highlight_opacity * (0.4 + 0.6 * focus),
        )
    } else {
        bar
    };
    if sm.title_highlight && text_w > 0.0 {
        let h = (metrics.line_height + 6.0 * k).min((sm.title_h - 6.0 * k).max(0.0));
        let r = sm.title_highlight_radius.min(h * 0.5);
        out.push(rounded(
            text_x - pad_x,
            (sm.title_h - h) * 0.5,
            text_w + 2.0 * pad_x,
            h,
            title_face,
            bar,
            (r, r),
        ));
    }
    let mut tx = text_x;
    let title_ink = mix(ink2, white, 0.3 * focus);
    let title_on_bar = !(sm.title_highlight && text_w > 0.0);
    for (g, advance) in routed.iter().take(n_take) {
        if g.size_px[0] > 0.0 {
            let inst = CellInstance::glyph(
                tx + g.offset_px[0],
                title_y + g.offset_px[1],
                g.size_px[0],
                g.size_px[1],
                g.uv,
                bg_of(title_ink),
                bg_of(title_face),
                g.color,
            );
            out.push(if title_on_bar {
                with_backdrop(inst)
            } else {
                inst
            });
        }
        tx += advance;
    }
    if with_ell && ell.size_px[0] > 0.0 {
        let inst = CellInstance::glyph(
            tx + ell.offset_px[0],
            title_y + ell.offset_px[1],
            ell.size_px[0],
            ell.size_px[1],
            ell.uv,
            bg_of(title_ink),
            bg_of(title_face),
            ell.color,
        );
        out.push(if title_on_bar {
            with_backdrop(inst)
        } else {
            inst
        });
    }

    // ---- caption 三键(第一行右端;hit-test 同几何在 NCHITTEST):
    // 裸字形减淡,hover:min/max 轻亮块、close 红底白字(Windows 惯例)
    if let Some(cx) = caption_x {
        let glyphs = [
            '\u{E921}',
            if zoomed { '\u{E923}' } else { '\u{E922}' },
            '\u{E8BB}',
        ];
        for (i, glyph) in glyphs.iter().enumerate() {
            let bx = cx + i as f32 * sm.caption_w;
            let hovered = hover.caption
                == Some(match i {
                    0 => CaptionBtn::Min,
                    1 => CaptionBtn::Max,
                    _ => CaptionBtn::Close,
                });
            let lighten = mix(bar, white, sm.button_hover_mix);
            let red = [
                palette.colors[1].r,
                palette.colors[1].g,
                palette.colors[1].b,
            ];
            let (face, ink) = match (hovered, i) {
                (true, 2) => (red, white),     // close hover:红底白字
                (true, _) => (lighten, white), // min/max hover:轻亮块
                (false, _) => (bar, ink2),
            };
            if hovered {
                out.push(CellInstance::solid(
                    bx,
                    0.0,
                    sm.caption_w,
                    sm.title_h,
                    bg_of(face),
                    bg_of(face),
                ));
            }
            let g = router.route(*glyph, GlyphStyle::PLAIN);
            if g.size_px[0] > 0.0 {
                let icon = centered_icon(
                    &g,
                    [bx, 0.0, sm.caption_w, sm.title_h],
                    sm.caption_icon_padding,
                    ink,
                    face,
                );
                out.push(if hovered { icon } else { with_backdrop(icon) });
            }
        }
    }

    // ---- 第二行:均分标签占满 + 右端 "+"(单标签时整行隐藏,不发射)
    if !single {
        let row2_start = out.len();
        let tab_y = sm.title_h;
        let tab_d = sm.h - sm.title_h;
        let rail_y = tab_y + sm.rail_top;
        let rail_h = (tab_d - sm.rail_vertical_trim).max(1.0);
        let pill_y = rail_y + sm.pill_inset;
        let pill_h = (rail_h - 2.0 * sm.pill_inset).max(1.0);
        let text_y = pill_y + (pill_h - metrics.line_height) * 0.5;
        let dark_bar = relative_luminance(bar) < 0.5;
        let shadow_col = if dark_bar {
            mix(bar, [0, 0, 0], 0.45)
        } else {
            mix(bar, [0, 0, 0], 0.16)
        };
        let highlight_col = if dark_bar {
            mix(bar, [255, 255, 255], 0.14)
        } else {
            mix(bar, [255, 255, 255], 0.65)
        };
        let inactive_face = match sm.chrome_style {
            ChromeStyle::Flat => mix(bar, white, sm.rail_mix),
            ChromeStyle::Tactile => {
                if dark_bar {
                    mix(bar, [0, 0, 0], 0.18)
                } else {
                    mix(bar, [0, 0, 0], 0.07)
                }
            }
            ChromeStyle::Neumorph => {
                if dark_bar {
                    mix(bar, [0, 0, 0], 0.22)
                } else {
                    mix(bar, [0, 0, 0], 0.08)
                }
            }
        };
        let n = titles.len();
        let w = tab_w_now(n, strip_w, sm);
        let shift =
            layout.tab_scroll.clamp(0, tab_scroll_max(n, strip_w, sm)) as f32 * sm.tab_min_w;
        let right = tabs_right(strip_w, sm);
        let rail_x = tabs_x0(sm) - 2.0 * k;
        let rail_w = (right - tabs_x0(sm) + 4.0 * k).max(0.0);
        let rail_r = rail_h * 0.5;
        match sm.chrome_style {
            ChromeStyle::Flat => {
                out.push(with_backdrop(rounded(
                    rail_x,
                    rail_y,
                    rail_w,
                    rail_h,
                    inactive_face,
                    bar,
                    (rail_r, rail_r),
                )));
            }
            ChromeStyle::Tactile => {
                // Recessed rail: subtle bottom catch-light + top inner shadow + recessed body
                out.push(with_backdrop(rounded(
                    rail_x,
                    rail_y + k,
                    rail_w,
                    rail_h,
                    highlight_col,
                    bar,
                    (rail_r, rail_r),
                )));
                out.push(with_backdrop(rounded(
                    rail_x,
                    rail_y,
                    rail_w,
                    rail_h,
                    shadow_col,
                    bar,
                    (rail_r, rail_r),
                )));
                let inset = k.min(rail_h * 0.2);
                out.push(rounded_hard(
                    rail_x + inset,
                    rail_y + inset,
                    (rail_w - 2.0 * inset).max(0.0),
                    (rail_h - inset).max(0.0),
                    inactive_face,
                    (rail_r - inset).max(0.0),
                ));
            }
            ChromeStyle::Neumorph => {
                // Soft inset dual-rim track (top-left shadow, bottom-right soft light)
                out.push(with_backdrop(rounded(
                    rail_x + k,
                    rail_y + k,
                    rail_w,
                    rail_h,
                    highlight_col,
                    bar,
                    (rail_r, rail_r),
                )));
                out.push(with_backdrop(rounded(
                    rail_x - k,
                    rail_y - k,
                    rail_w,
                    rail_h,
                    shadow_col,
                    bar,
                    (rail_r, rail_r),
                )));
                out.push(rounded_hard(
                    rail_x,
                    rail_y,
                    rail_w,
                    rail_h,
                    inactive_face,
                    rail_r,
                ));
            }
        }
        // 拖拽槽位序(挤压式):被拖标签占目标槽,其余按原序填空——拖住的
        // 手粘光标(左缘 = drag_x),邻位实时让位;松手 app 侧提交顺序
        // 入场/关闭动画几何(与 strip.rs 命中同源):拖拽期间取消动画,两不相扰
        let anim = new_tab.filter(|(i, _)| *i < n && drag.is_none());
        let (w_enter, w_rest, enter_gap, close_gap_span) = match (anim, close_anim) {
            (Some((entering, p)), _) => {
                let (we, wr, eg) = anim_tab_geometry(n, strip_w, sm, entering, p);
                (we, wr, eg, None)
            }
            (None, Some((closed_slot, p))) => {
                let (wc, wr, cg) = close_tab_geometry(n, strip_w, sm, p);
                (wr, wr, sm.tab_gap, Some((closed_slot, wc + cg)))
            }
            (None, None) => (w, w, sm.tab_gap, None),
        };
        let (drag_idx, drag_slot, drag_x) = match drag {
            Some((i, s, x)) if i < n => (i, s.min(n - 1), x),
            _ => (usize::MAX, 0, 0.0),
        };
        let tab_at_slot = |slot: usize| -> usize {
            if drag_idx >= n {
                return slot;
            }
            if slot == drag_slot {
                drag_idx
            } else {
                let rank = if slot < drag_slot { slot } else { slot - 1 };
                if rank < drag_idx { rank } else { rank + 1 }
            }
        };
        let mut cursor = tabs_x0(sm) - shift;
        for slot in 0..n {
            let i = tab_at_slot(slot);
            if let Some((closed_slot, gap_span)) = close_gap_span
                && i == closed_slot
            {
                cursor += gap_span;
            }
            let &(title, active) = &titles[i];
            let slot_x = cursor;
            // 入场中的标签从零宽展开;其余标签用过渡宽(循环体内 w 被
            // 遮蔽为该槽实际宽,胶囊/标签/裁切几何自动一致)
            let (w, gap) = if anim.is_some_and(|(entering, _)| i == entering) {
                (w_enter, enter_gap)
            } else {
                (w_rest, sm.tab_gap)
            };
            cursor += w + gap;
            if w <= 0.0 {
                continue;
            }
            let squeeze = tab_dx.get(i).copied().unwrap_or(0.0);
            let x0 = if i == drag_idx {
                drag_x - shift
            } else if active {
                slot_x + capsule_dx + squeeze
            } else {
                slot_x + squeeze
            };
            if x0 + w <= 0.0 || (i != drag_idx && x0 >= right) {
                continue; // 滚出可视区的标签不发射(被拖标签恒画)
            }
            let tab_start = out.len();
            let hovered = hover.tab == Some(i) && i != drag_idx;
            let hover_face = mix(inactive_face, white, sm.hover_tab_mix);
            let (backdrop, ink) = if active {
                (active_face, white)
            } else if hovered {
                (hover_face, white)
            } else {
                (inactive_face, ink2)
            };
            if active || hovered {
                let radius = sm.tab_top_r.min(pill_h * 0.5);
                let border = mix(backdrop, white, sm.tab_border_mix);
                match sm.chrome_style {
                    ChromeStyle::Flat => {
                        out.push(rounded(
                            x0,
                            pill_y,
                            w,
                            pill_h,
                            border,
                            inactive_face,
                            (radius, radius),
                        ));
                        let inset = k.min(pill_h * 0.25);
                        let r = (radius - inset).max(0.0);
                        out.push(rounded_hard(
                            x0 + inset,
                            pill_y + inset,
                            (w - 2.0 * inset).max(0.0),
                            (pill_h - 2.0 * inset).max(0.0),
                            backdrop,
                            r,
                        ));
                    }
                    ChromeStyle::Tactile => {
                        let drop_s = if dark_bar {
                            mix(inactive_face, [0, 0, 0], 0.55)
                        } else {
                            mix(inactive_face, [0, 0, 0], 0.22)
                        };
                        let spec_top = mix(
                            backdrop,
                            [255, 255, 255],
                            if dark_bar { 0.26 } else { 0.72 },
                        );
                        // Subtle bottom contact shadow + crisp 1px top specular rim
                        out.push(rounded(
                            x0,
                            pill_y + k,
                            w,
                            pill_h,
                            drop_s,
                            inactive_face,
                            (radius, radius),
                        ));
                        out.push(rounded(
                            x0,
                            pill_y,
                            w,
                            pill_h,
                            spec_top,
                            inactive_face,
                            (radius, radius),
                        ));
                        let inset = k.min(pill_h * 0.25);
                        let r = (radius - inset).max(0.0);
                        out.push(rounded_hard(
                            x0 + inset * 0.5,
                            pill_y + inset,
                            (w - inset).max(0.0),
                            (pill_h - inset).max(0.0),
                            backdrop,
                            r,
                        ));
                    }
                    ChromeStyle::Neumorph => {
                        let neu_light = if dark_bar {
                            mix(backdrop, [255, 255, 255], 0.18)
                        } else {
                            mix(backdrop, [255, 255, 255], 0.85)
                        };
                        let neu_dark = if dark_bar {
                            mix(inactive_face, [0, 0, 0], 0.62)
                        } else {
                            mix(inactive_face, [0, 0, 0], 0.24)
                        };
                        let d = (1.5 * k).min(pill_h * 0.15);
                        // Soft extruded dual-direction shadow + smooth pill face
                        out.push(rounded(
                            x0 + d,
                            pill_y + d,
                            w,
                            pill_h,
                            neu_dark,
                            inactive_face,
                            (radius, radius),
                        ));
                        out.push(rounded(
                            x0 - d * 0.75,
                            pill_y - d * 0.75,
                            w,
                            pill_h,
                            neu_light,
                            inactive_face,
                            (radius, radius),
                        ));
                        out.push(rounded_hard(x0, pill_y, w, pill_h, backdrop, radius));
                    }
                }
            }
            if let Some(color) = tab_colors.get(i).copied().flatten() {
                let left = x0.max(0.0);
                let width = (x0 + w).min(right) - left;
                if width > 0.0 {
                    let color = bg_of(color);
                    out.push(CellInstance::solid(
                        left,
                        tab_y + 2.0 * k,
                        width,
                        2.0,
                        color,
                        color,
                    ));
                }
            }
            let close_x = x0;
            let label_left = x0 + sm.tab_close_w;
            let label_right = (x0 + w).min(right) - sm.tab_pad;
            let shortcut = tab_shortcuts
                .get(i)
                .and_then(|s| s.as_deref())
                .unwrap_or("");
            let shortcut_ink_width = shortcut
                .chars()
                .map(|ch| hint.ui_advance(ch).unwrap_or(cw * 0.875))
                .sum::<f32>();
            let shortcut_width = shortcut_ink_width + 8.0 * k;
            let show_shortcut =
                shortcut_ink_width > 0.0 && label_right - label_left > shortcut_width + 50.0 * k;
            let text_right = label_right
                - if show_shortcut {
                    shortcut_width + 10.0 * k
                } else {
                    0.0
                };
            let badge = tab_badges
                .get(i)
                .copied()
                .and_then(|state| badge_color(state, backdrop));
            let badge = badge.filter(|_| text_right - label_left >= badge_d);
            let badge_reserve = if badge.is_some() {
                badge_d + badge_gap
            } else {
                0.0
            };
            // 居中锚恒为完整标签文字区:提示药丸的出现/消失(按下标签时
            // 暂时隐藏、窄标签触宽度门控)不得挪动文字,否则每次点击
            // 标签标题都会左右跳。药丸可见时只把放不下的部分向左让位。
            let full_avail = (label_right - label_left - badge_reserve).max(0.0);
            let available = (text_right - label_left - badge_reserve).max(0.0);
            let style = GlyphStyle {
                bold: active,
                italic: false,
            };
            let mut label = Vec::new();
            let mut label_width = 0.0;
            let mut truncated = false;
            for ch in title.chars().take(4096) {
                let g = router.route(ch, style);
                let advance = router.ui_advance(ch).unwrap_or_else(|| adv(&g));
                if label_width + advance > available {
                    truncated = true;
                    break;
                }
                label_width += advance;
                label.push((g, advance));
            }
            if truncated {
                while label_width + ell_advance > available {
                    let Some((_, advance)) = label.pop() else {
                        break;
                    };
                    label_width -= advance;
                }
                if ell_advance <= available {
                    label.push((ell, ell_advance));
                    label_width += ell_advance;
                }
            }
            let content_x = (label_left + (full_avail - label_width).max(0.0) * 0.5)
                .min((text_right - badge_reserve - label_width).max(label_left));
            if let Some(color) = badge {
                out.push(rounded(
                    content_x,
                    pill_y + (pill_h - badge_d) * 0.5,
                    badge_d,
                    badge_d,
                    color,
                    backdrop,
                    (badge_d * 0.5, badge_d * 0.5),
                ));
            }
            let mut tx = content_x + badge_reserve;
            for (g, advance) in label {
                out.push(glyph_instance_rgba(
                    tx,
                    text_y,
                    &g,
                    bg_of(ink),
                    bg_of(backdrop),
                ));
                tx += advance;
            }
            if show_shortcut {
                // 提案 B(定稿):无底无框,与标签同底色,只留淡色小字
                // 右锚——提示是辅助信息而不是控件。墨色按当前标签底色
                // 与标题墨推导(浅/深主题自适应),不引入新配置键。
                let hint_ink = mix(backdrop, ink, sm.shortcut_hint_mix);
                let mut x = label_right - shortcut_ink_width;
                for ch in shortcut.chars() {
                    let g = hint.route(ch, GlyphStyle::PLAIN);
                    let advance = hint
                        .ui_advance(ch)
                        .unwrap_or_else(|| g.size_px[0].max(cw * 0.875));
                    if g.size_px[0] > 0.0 {
                        out.push(glyph_instance_rgba(
                            x,
                            pill_y + (pill_h - g.size_px[1]) * 0.5,
                            &g,
                            bg_of(hint_ink),
                            bg_of(backdrop),
                        ));
                    }
                    x += advance;
                }
            }
            if hovered {
                let g = router.route('\u{E8BB}', GlyphStyle::PLAIN);
                if g.size_px[0] > 0.0 {
                    out.push(centered_icon(
                        &g,
                        [close_x, pill_y, sm.tab_close_w, pill_h],
                        sm.tab_close_icon_padding,
                        ink,
                        backdrop,
                    ));
                }
            }
            // #199 OSC 9;4: 2px progress micro-bar along the bottom edge of the tab capsule.
            if let Some(prog) = tab_progress
                .get(i)
                .copied()
                .flatten()
                .filter(|p| p.state != OscProgressKind::None)
            {
                let bar_h = (2.0 * k).round().max(2.0);
                let pad = (sm.tab_top_r * 0.55).min(w * 0.25);
                let track_w = (w - 2.0 * pad).max(0.0);
                if track_w >= 4.0 * k {
                    let bar_y = pill_y + pill_h - bar_h - k;
                    let col_idx = match prog.state {
                        OscProgressKind::Error => 1,
                        OscProgressKind::Paused => 3,
                        _ => 4,
                    };
                    let col = enforce_contrast(
                        rgb3(palette.colors[col_idx]),
                        backdrop,
                        palette.minimum_contrast,
                    );
                    let (seg_x, seg_w) = match prog.state {
                        OscProgressKind::Indeterminate => {
                            let sw = (track_w * 0.35).max(8.0 * k).min(track_w);
                            (x0 + pad + (track_w - sw) * 0.5, sw)
                        }
                        _ => {
                            let pct = f32::from(prog.value.unwrap_or(100).min(100)) / 100.0;
                            let sw = (track_w * pct).max(4.0 * k).min(track_w);
                            (x0 + pad, sw)
                        }
                    };
                    out.push(rounded(
                        seg_x,
                        bar_y,
                        seg_w,
                        bar_h,
                        col,
                        backdrop,
                        (bar_h * 0.5, bar_h * 0.5),
                    ));
                }
            }
            // Clip every tab to the same visible domain used by hit testing.
            // Texture coordinates track geometry clipping so glyphs stay sharp.
            for quad in &mut out[tab_start..] {
                quad.clip_x(tabs_x0(sm), right);
            }
        }
        // New-tab icon and hover face are independent of the full-width hit target.
        {
            let x = plus_x(strip_w, sm);
            let button_size = sm.plus_btn_size.min(sm.plus_w).min(tab_d);
            let bx = x + (sm.plus_w - button_size) * 0.5;
            let by = tab_y + (tab_d - button_size) * 0.5;
            let br = sm.plus_btn_r;
            let (face, on_bar) = match sm.chrome_style {
                ChromeStyle::Flat => {
                    if hover.plus {
                        let face = mix(bar, white, sm.button_hover_mix);
                        out.push(with_backdrop(rounded(
                            bx,
                            by,
                            button_size,
                            button_size,
                            face,
                            bar,
                            (br, br),
                        )));
                        (face, false)
                    } else {
                        (bar, true)
                    }
                }
                ChromeStyle::Tactile => {
                    let face = if hover.plus {
                        mix(bar, white, sm.button_hover_mix + 0.08)
                    } else {
                        mix(bar, white, 0.06)
                    };
                    let top_rim = mix(face, [255, 255, 255], if dark_bar { 0.22 } else { 0.65 });
                    out.push(with_backdrop(rounded(
                        bx,
                        by + k,
                        button_size,
                        button_size,
                        shadow_col,
                        bar,
                        (br, br),
                    )));
                    out.push(with_backdrop(rounded(
                        bx,
                        by,
                        button_size,
                        button_size,
                        top_rim,
                        bar,
                        (br, br),
                    )));
                    let inset = k.min(button_size * 0.2);
                    out.push(rounded_hard(
                        bx + inset * 0.5,
                        by + inset,
                        (button_size - inset).max(0.0),
                        (button_size - inset).max(0.0),
                        face,
                        (br - inset).max(0.0),
                    ));
                    (face, false)
                }
                ChromeStyle::Neumorph => {
                    let face = if hover.plus {
                        mix(bar, white, sm.button_hover_mix + 0.08)
                    } else {
                        mix(bar, white, 0.05)
                    };
                    let d = (1.5 * k).min(button_size * 0.15);
                    out.push(with_backdrop(rounded(
                        bx + d,
                        by + d,
                        button_size,
                        button_size,
                        shadow_col,
                        bar,
                        (br, br),
                    )));
                    out.push(with_backdrop(rounded(
                        bx - d * 0.75,
                        by - d * 0.75,
                        button_size,
                        button_size,
                        highlight_col,
                        bar,
                        (br, br),
                    )));
                    out.push(rounded_hard(bx, by, button_size, button_size, face, br));
                    (face, false)
                }
            };
            let g = router.route('\u{E710}', GlyphStyle::PLAIN);
            if g.size_px[0] > 0.0 {
                let icon_size = sm.plus_icon_size.min(button_size);
                let icon = centered_icon(
                    &g,
                    [x, tab_y + (tab_d - icon_size) * 0.5, sm.plus_w, icon_size],
                    0.0,
                    white,
                    face,
                );
                out.push(if on_bar { with_backdrop(icon) } else { icon });
            }
        }
        // 溢出滚动箭头(#39):总占宽超右缘即显(左右缘各一,条底垫背
        // 遮住下层标签);点击步进 = tab_scroll_adjust(±1),hover 提亮
        let span = w + sm.tab_gap;
        if tab_scroll_max(n, strip_w, sm) > 0 {
            for (glyph, ax, hov) in [
                ('\u{E76B}', 2.0 * k, hover.arrow_l),
                ('\u{E76C}', right - sm.arrow_w, hover.arrow_r),
            ] {
                out.push(CellInstance::solid(
                    ax,
                    tab_y,
                    sm.arrow_w,
                    tab_d,
                    bg_of(bar),
                    bg_of(bar),
                ));
                let g = router.route(glyph, GlyphStyle::PLAIN);
                if g.size_px[0] > 0.0 {
                    let ink = if hov { white } else { ink2 };
                    out.push(CellInstance::glyph(
                        ax + (sm.arrow_w - g.size_px[0]) / 2.0,
                        tab_y + (tab_d - g.size_px[1]) / 2.0,
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(ink),
                        bg_of(bar),
                        g.color,
                    ));
                }
            }
        }
        if let Some(slot) = drop_slot {
            let width = (3.0 * k).min(right.max(0.0));
            let x = (tabs_x0(sm) + slot.min(n) as f32 * span - shift)
                .clamp(0.0, (right - width).max(0.0));
            let ink = bg_of(white);
            out.push(CellInstance::solid(x, tab_y, width, tab_d, ink, ink));
        }
        // pane 退出态(M5b/T3):第二行右端、"+" 左邻(标签标题截断吃不到);
        // 0 绿/非 0 红,文本止于状态点左
        if let Some(code) = pane_exit {
            let label = format!("[exit {code}]");
            let slot = if code == 0 {
                palette.colors[2]
            } else {
                palette.colors[1]
            };
            let end_x = plus_x(strip_w, sm) - 12.0 * k - sm.dot_d - 8.0 * k;
            let start = end_x - label.chars().count() as f32 * cw;
            for (ci, ch) in label.chars().enumerate() {
                let g = router.route(ch, GlyphStyle::PLAIN);
                if g.size_px[0] <= 0.0 {
                    continue;
                }
                out.push(CellInstance::glyph(
                    start + ci as f32 * cw + g.offset_px[0],
                    text_y + g.offset_px[1],
                    g.size_px[0],
                    g.size_px[1],
                    g.uv,
                    bg_of([slot.r, slot.g, slot.b]),
                    bg_of(bar),
                    g.color,
                ));
            }
        }
        // D37 exit 状态点:第二行右端、"+" 左邻(固定锚),真圆(半径 = 半宽)
        if let Some(dot) = exit_dot {
            let slot = match dot {
                ExitDot::Green => palette.colors[2],
                ExitDot::Red => palette.colors[1],
                ExitDot::Gray => palette.colors[8],
            };
            let dx = plus_x(strip_w, sm) - 12.0 * k - sm.dot_d;
            let cy = sm.title_h + sm.tab_h / 2.0;
            let d = sm.dot_d;
            out.push(rounded(
                dx,
                cy - d / 2.0,
                d,
                d,
                [slot.r, slot.g, slot.b],
                bar,
                (d / 2.0, d / 2.0),
            ));
        }
        // 1→2 展开或 2→1 收起期间垂直裁切第二行图元至 eff_h,避免覆盖下方滑动中的终端。
        if eff_h < sm.h {
            for quad in &mut out[row2_start..] {
                quad.clip_y_max(eff_h);
            }
        }
    }
    // Glyph images were rasterized at an integer baseline. Snap UI bitmap
    // placement in physical pixels without rounding the proportional pen.
    for quad in out.iter_mut() {
        if quad.is_glyph() {
            quad.pos[0] = quad.pos[0].round();
            quad.pos[1] = quad.pos[1].round();
        }
    }
}

/// 圆角硬边 quad(悬浮层用):底衬是任意终端内容、不可预知,premix AA
/// 无从谈起——blend:None 下正解是圆角外硬 discard(HARD_ROUNDED 标志位)。
fn rounded_hard(x: f32, y: f32, w: f32, h: f32, face: [u8; 3], r: f32) -> CellInstance {
    CellInstance {
        pos: [x, y],
        size: [w, h],
        uv_origin: CellInstance::pack_radii(r, r),
        uv_size: 0,
        fg: CellInstance::pack_rgb_flags(face, INST_FLAG_ROUNDED | INST_FLAG_HARD_ROUNDED),
        bg: CellInstance::pack_rgb(face),
    }
}

/// 一行的两段实例:bg 整格段(行内每格一实例)+ 字形段(仅非空白格)。
/// 行主序持有;**全局**两遍发射契约(全部 bg 先于全部字形)由 [`repack`]
/// 平铺时恢复——行内只保序,平铺才定序。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RowInst {
    pub bg: Vec<CellInstance>,
    pub glyphs: Vec<CellInstance>,
}

/// D28 hover URI 气泡(2026-12 起标签悬停 tooltip 复用):主窗 overlay
/// (spec 的 WS_POPUP 简化——零新窗口零新管线,同功能;越窗裁剪 v1 接受)。
/// 圆角悬浮片 + 逐字路由文字(宽字形按实际位宽推进,CJK 标题/徽标备注
/// 不叠字),超出像素预算以省略号收尾,锚点为鼠标位 + 偏移(app 侧传入)。
pub fn tooltip_quads(
    url: &str,
    x: f32,
    y: f32,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
) -> Vec<CellInstance> {
    // tooltip 像素预算(格数 × 格宽,随字号/DPI 缩放):取代旧版 40 字符
    // 硬截断——长标题不再吞掉徽标备注,超宽以 "…" 收尾(app 侧组装
    // 文案时已优先保全备注,这里是渲染层兜底)
    const TOOLTIP_BUDGET_CELLS: f32 = 80.0;
    let bg_of = |rgb: [u8; 3]| to_color(rgb);
    let budget = metrics.cell_width * TOOLTIP_BUDGET_CELLS;
    // 先路由后排版:宽字形(CJK/emoji——标签标题与徽标备注的常态)按
    // 实际位宽推进,窄字回退格宽;旧版一律按等宽格步进,中文会叠字
    let mut kept: Vec<(GlyphInfo, f32)> = Vec::new();
    let mut text_w = 0.0;
    let mut truncated = false;
    for ch in url.chars() {
        let g = router.route(ch, GlyphStyle::PLAIN);
        let adv = g.size_px[0].max(metrics.cell_width);
        if !kept.is_empty() && text_w + adv > budget {
            truncated = true;
            break;
        }
        kept.push((g, adv));
        text_w += adv;
    }
    if truncated {
        // 省略号也要挤进预算:从尾部回退到放得下为止(至少留一枚正字)
        let ellipsis = router.route('…', GlyphStyle::PLAIN);
        let ellipsis_adv = ellipsis.size_px[0].max(metrics.cell_width);
        while text_w + ellipsis_adv > budget && kept.len() > 1 {
            let (_, adv) = kept.pop().expect("len > 1 已验");
            text_w -= adv;
        }
        kept.push((ellipsis, ellipsis_adv));
        text_w += ellipsis_adv;
    }
    let pad = 6.0;
    let w = text_w + pad * 2.0;
    let h = metrics.line_height + pad;
    let mut out = Vec::with_capacity(1 + kept.len());
    // 圆角悬浮片(2026-10):面色 = 背景向前景 18% 提亮(纯背景色会隐身),
    // 硬边圆角(discard 模式,rounded_hard)——悬浮层下是任意终端内容,
    // 底衬不可预知;旧 1px 边框随圆角化退役
    let face = crate::color::mix(
        [palette.bg.r, palette.bg.g, palette.bg.b],
        [palette.fg.r, palette.fg.g, palette.fg.b],
        0.18,
    );
    out.push(rounded_hard(x, y, w, h, face, 6.0));
    let text_y = (h - metrics.line_height) / 2.0;
    let mut pen = x + pad;
    for (g, adv) in &kept {
        if g.size_px[0] > 0.0 {
            out.push(CellInstance::glyph(
                pen + g.offset_px[0],
                y + text_y + g.offset_px[1],
                g.size_px[0],
                g.size_px[1],
                g.uv,
                bg_of(rgb3(palette.fg)),
                bg_of(face),
                g.color,
            ));
        }
        pen += *adv;
    }
    out
}

/// One visible item row inside the pure `wgpu` Command Palette overlay (#192).
pub struct PaletteRowView<'a> {
    pub category: &'a str,
    pub title: &'a str,
    pub shortcut: Option<&'a str>,
    pub selected: bool,
}

/// Snapshot fed into [`build_command_palette`] each frame while the palette is open.
pub struct PaletteOverlayView<'a> {
    pub query: &'a str,
    pub total_matches: usize,
    pub rows: &'a [PaletteRowView<'a>],
}

/// Render a centered, pure-`wgpu` Command Palette overlay (`Ctrl+Shift+P`, #192)
/// reusing `CellInstance` rounded cards and the window's active `GlyphRouter`.
#[allow(clippy::too_many_arguments)]
pub fn build_command_palette(
    viewport_w: f32,
    viewport_h: f32,
    strip_h: f32,
    dpi_scale: f32,
    palette: &Palette,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    view: &PaletteOverlayView<'_>,
) -> Vec<CellInstance> {
    let k = dpi_scale.max(1.0);
    let bg_of = |rgb: [u8; 3]| to_color(rgb);
    let bg = rgb3(palette.bg);
    let fg = rgb3(palette.fg);
    let accent = rgb3(palette.colors[4]);
    let card_bg = mix(bg, fg, 0.08);
    let border = mix(bg, fg, 0.24);
    let divider = mix(bg, fg, 0.16);
    let sel_bg = mix(card_bg, accent, 0.28);
    let muted = mix(card_bg, fg, 0.56);
    let tag_bg = mix(card_bg, fg, 0.10);

    let pad_x = 14.0 * k;
    let pad_y = 8.0 * k;
    let input_h = (metrics.line_height + 14.0 * k).round();
    let row_h = (metrics.line_height + 10.0 * k).round();
    let max_card_w = (540.0 * k).min((viewport_w - 32.0 * k).max(200.0));
    let card_w = max_card_w.round();
    let row_count = view.rows.len().max(1);
    let list_h = row_count as f32 * row_h + pad_y;
    let card_h =
        (input_h + 1.0 + list_h).min((viewport_h - strip_h - 32.0 * k).max(input_h + row_h));
    let card_x = ((viewport_w - card_w) * 0.5).max(8.0 * k).round();
    let card_y = (strip_h + 22.0 * k).round();
    let radius = 10.0 * k;

    let mut out = Vec::with_capacity(64 + view.rows.len() * 32);

    out.push(rounded_hard(
        card_x - 1.0,
        card_y - 1.0,
        card_w + 2.0,
        card_h + 2.0,
        border,
        radius + 1.0,
    ));
    out.push(rounded_hard(
        card_x, card_y, card_w, card_h, card_bg, radius,
    ));

    let draw_text = |out: &mut Vec<CellInstance>,
                     router: &mut dyn GlyphRouter,
                     text: &str,
                     start_x: f32,
                     top_y: f32,
                     max_w: f32,
                     ink: [u8; 3],
                     face: [u8; 3]|
     -> f32 {
        let mut pen = start_x;
        let end_x = start_x + max_w;
        for ch in text.chars() {
            let g = router.route(ch, GlyphStyle::PLAIN);
            let adv = g.size_px[0].max(metrics.cell_width);
            if pen + adv > end_x {
                let ell = router.route('…', GlyphStyle::PLAIN);
                if ell.size_px[0] > 0.0 && pen + ell.size_px[0] <= end_x + metrics.cell_width {
                    out.push(CellInstance::glyph(
                        pen + ell.offset_px[0],
                        top_y + ell.offset_px[1],
                        ell.size_px[0],
                        ell.size_px[1],
                        ell.uv,
                        bg_of(ink),
                        bg_of(face),
                        ell.color,
                    ));
                }
                break;
            }
            if g.size_px[0] > 0.0 {
                out.push(CellInstance::glyph(
                    pen + g.offset_px[0],
                    top_y + g.offset_px[1],
                    g.size_px[0],
                    g.size_px[1],
                    g.uv,
                    bg_of(ink),
                    bg_of(face),
                    g.color,
                ));
            }
            pen += adv;
        }
        pen - start_x
    };

    let input_text_y = card_y + (input_h - metrics.line_height) * 0.5;
    let prompt_w = draw_text(
        &mut out,
        router,
        "> ",
        card_x + pad_x,
        input_text_y,
        metrics.cell_width * 3.0,
        accent,
        card_bg,
    );
    let count_str = format!("{}", view.total_matches);
    let count_w = count_str.chars().count() as f32 * metrics.cell_width;
    let query_x = card_x + pad_x + prompt_w;
    let query_max_w =
        (card_w - pad_x * 2.0 - prompt_w - count_w - 16.0 * k).max(metrics.cell_width * 4.0);
    if view.query.is_empty() {
        draw_text(
            &mut out,
            router,
            "Type a command, session, profile, or theme...",
            query_x,
            input_text_y,
            query_max_w,
            muted,
            card_bg,
        );
    } else {
        let q_w = draw_text(
            &mut out,
            router,
            view.query,
            query_x,
            input_text_y,
            query_max_w,
            fg,
            card_bg,
        );
        out.push(CellInstance::solid(
            (query_x + q_w + 1.0).min(query_x + query_max_w),
            input_text_y + 1.0,
            (2.0 * k).round().max(1.0),
            (metrics.line_height - 2.0).max(4.0),
            bg_of(accent),
            bg_of(accent),
        ));
    }
    draw_text(
        &mut out,
        router,
        &count_str,
        card_x + card_w - pad_x - count_w,
        input_text_y,
        count_w + metrics.cell_width,
        muted,
        card_bg,
    );

    let div_y = card_y + input_h;
    out.push(CellInstance::solid(
        card_x,
        div_y,
        card_w,
        1.0,
        bg_of(divider),
        bg_of(divider),
    ));

    let list_top = div_y + 1.0 + pad_y * 0.5;
    if view.rows.is_empty() {
        draw_text(
            &mut out,
            router,
            "No matching commands",
            card_x + pad_x,
            list_top + (row_h - metrics.line_height) * 0.5,
            card_w - pad_x * 2.0,
            muted,
            card_bg,
        );
        return out;
    }

    let tag_slot_w = (metrics.cell_width * 8.5).round();
    for (idx, row) in view.rows.iter().enumerate() {
        let ry = list_top + idx as f32 * row_h;
        if ry + row_h > card_y + card_h {
            break;
        }
        let face = if row.selected { sel_bg } else { card_bg };
        if row.selected {
            let inset_x = 6.0 * k;
            out.push(rounded(
                card_x + inset_x,
                ry + 1.0,
                (card_w - inset_x * 2.0).max(1.0),
                (row_h - 2.0).max(1.0),
                sel_bg,
                card_bg,
                (6.0 * k, 6.0 * k),
            ));
        }

        let text_y = ry + (row_h - metrics.line_height) * 0.5;
        let tag_x = card_x + pad_x;
        let tag_pill_bg = if row.selected {
            mix(sel_bg, fg, 0.12)
        } else {
            tag_bg
        };
        let tag_w = (row.category.chars().count() as f32 * metrics.cell_width + 8.0 * k)
            .min(tag_slot_w - 4.0 * k);
        out.push(rounded(
            tag_x,
            ry + 3.0 * k,
            tag_w,
            (row_h - 6.0 * k).max(1.0),
            tag_pill_bg,
            face,
            (4.0 * k, 4.0 * k),
        ));
        draw_text(
            &mut out,
            router,
            row.category,
            tag_x + 4.0 * k,
            text_y,
            (tag_w - 6.0 * k).max(metrics.cell_width),
            if row.selected { fg } else { muted },
            tag_pill_bg,
        );

        let shortcut_w = row
            .shortcut
            .map(|s| s.chars().count() as f32 * metrics.cell_width + 10.0 * k)
            .unwrap_or(0.0);
        let title_x = tag_x + tag_slot_w;
        let title_max_w =
            (card_x + card_w - pad_x - shortcut_w - title_x).max(metrics.cell_width * 4.0);
        draw_text(
            &mut out,
            router,
            row.title,
            title_x,
            text_y,
            title_max_w,
            fg,
            face,
        );

        if let Some(sc) = row.shortcut {
            let sc_x = card_x + card_w - pad_x - (sc.chars().count() as f32 * metrics.cell_width);
            draw_text(
                &mut out,
                router,
                sc,
                sc_x,
                text_y,
                shortcut_w,
                if row.selected { fg } else { muted },
                face,
            );
        }
    }

    out
}

/// View model for the slim 22px multi-pane header bar (#195 trimmed / #210).
/// Shown ONLY when a tab has > 1 visible split pane; intentionally omits PID
/// and OSC 133 telemetry noise.
#[derive(Debug, Clone, Copy)]
pub struct PaneHeaderView<'a> {
    pub title: &'a str,
    pub badge: BadgeState,
    pub badge_text: Option<&'a str>,
    pub progress: Option<OscProgress>,
    pub focused: bool,
}

/// Build `CellInstance` quads for a slim multi-pane header strip (`h ≈ 22 * dpi_scale`).
/// Displays: status dot + title + optional single right-side badge text.
#[allow(clippy::too_many_arguments)]
pub fn build_pane_header(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    dpi_scale: f32,
    palette: &Palette,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    view: &PaneHeaderView<'_>,
) -> Vec<CellInstance> {
    if w < 12.0 || h < 8.0 {
        return Vec::new();
    }
    let k = dpi_scale.max(1.0);
    let bg_of = |rgb: [u8; 3]| to_color(rgb);
    let bg = rgb3(palette.bg);
    let fg = rgb3(palette.fg);
    let bar_bg = if view.focused {
        mix(bg, fg, 0.08)
    } else {
        mix(bg, fg, 0.04)
    };
    let border = mix(bg, fg, 0.14);
    let title_ink = if view.focused {
        fg
    } else {
        mix(bar_bg, fg, 0.62)
    };

    let mut out = Vec::with_capacity(32);
    out.push(CellInstance::solid(
        x,
        y,
        w,
        h,
        bg_of(bar_bg),
        bg_of(bar_bg),
    ));
    out.push(CellInstance::solid(
        x,
        (y + h - 1.0).max(y),
        w,
        1.0,
        bg_of(border),
        bg_of(border),
    ));
    // #199 OSC 9;4: slim 2px progress bar on the bottom edge of multi-pane headers.
    let active_prog = view.progress.filter(|p| p.state != OscProgressKind::None);
    if let Some(prog) = active_prog {
        let bar_h = (2.0 * k).round().max(2.0).min(h);
        let col_idx = match prog.state {
            OscProgressKind::Error => 1,
            OscProgressKind::Paused => 3,
            _ => 4,
        };
        let col = enforce_contrast(
            rgb3(palette.colors[col_idx]),
            bar_bg,
            palette.minimum_contrast,
        );
        let (seg_x, seg_w) = match prog.state {
            OscProgressKind::Indeterminate => {
                let sw = (w * 0.35).max(8.0 * k).min(w);
                (x + (w - sw) * 0.5, sw)
            }
            _ => {
                let pct = f32::from(prog.value.unwrap_or(100).min(100)) / 100.0;
                let sw = (w * pct).max(4.0 * k).min(w);
                (x, sw)
            }
        };
        out.push(CellInstance::solid(
            seg_x,
            (y + h - bar_h).max(y),
            seg_w,
            bar_h,
            bg_of(col),
            bg_of(col),
        ));
    }
    if view.focused {
        let accent = rgb3(palette.colors[4]);
        out.push(CellInstance::solid(
            x,
            y,
            (2.0 * k).round().max(2.0).min(w),
            h,
            bg_of(accent),
            bg_of(accent),
        ));
    }

    let pad_x = 8.0 * k;
    let dot_d = (6.0 * k).round().max(4.0);
    let dot_col = match view.badge {
        BadgeState::Attention => rgb3(palette.colors[3]),
        BadgeState::Running => rgb3(palette.colors[4]),
        BadgeState::Idle => rgb3(palette.colors[2]),
        BadgeState::None => {
            if view.focused {
                rgb3(palette.colors[4])
            } else {
                mix(bar_bg, fg, 0.35)
            }
        }
    };
    let dot_col = enforce_contrast(dot_col, bar_bg, palette.minimum_contrast);
    let dot_x = x + pad_x;
    out.push(rounded(
        dot_x,
        y + (h - dot_d) * 0.5,
        dot_d,
        dot_d,
        dot_col,
        bar_bg,
        (dot_d * 0.5, dot_d * 0.5),
    ));

    let cw = metrics.cell_width.max(4.0);
    let adv_of = |g: &GlyphInfo, r: &mut dyn GlyphRouter, ch: char| -> f32 {
        r.ui_advance(ch)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or_else(|| g.size_px[0].max(cw))
    };

    let mut right_limit = x + w - pad_x;
    let prog_label = active_prog.map(|p| match (p.state, p.value) {
        (OscProgressKind::Indeterminate, _) => "...".to_string(),
        (OscProgressKind::Error, Some(v)) => format!("Err {v}%"),
        (OscProgressKind::Error, None) => "Err".to_string(),
        (OscProgressKind::Paused, Some(v)) => format!("{v}%"),
        (OscProgressKind::Paused, None) => "Paused".to_string(),
        (_, Some(v)) => format!("{v}%"),
        (_, None) => String::new(),
    });
    let right_note = view
        .badge_text
        .filter(|s| !s.is_empty())
        .or_else(|| prog_label.as_deref().filter(|s| !s.is_empty()));
    if let Some(note) = right_note {
        let mut b_glyphs = Vec::with_capacity(note.len().min(32));
        let mut b_w = 0.0f32;
        let max_badge_w = (w * 0.42).max(0.0);
        for ch in note.chars().take(32) {
            let g = router.route(ch, GlyphStyle::PLAIN);
            let a = adv_of(&g, router, ch);
            if b_w + a > max_badge_w {
                break;
            }
            b_w += a;
            b_glyphs.push((g, a));
        }
        if !b_glyphs.is_empty() && right_limit - b_w > dot_x + dot_d + 24.0 * k {
            let bx_start = right_limit - b_w;
            let b_ty = y + (h - metrics.line_height) * 0.5;
            let badge_ink = if view.badge_text.is_some_and(|s| !s.is_empty()) {
                match view.badge {
                    BadgeState::Attention => {
                        enforce_contrast(rgb3(palette.colors[3]), bar_bg, palette.minimum_contrast)
                    }
                    BadgeState::Running => {
                        enforce_contrast(rgb3(palette.colors[4]), bar_bg, palette.minimum_contrast)
                    }
                    _ => mix(bar_bg, fg, 0.58),
                }
            } else {
                match active_prog.map(|p| p.state) {
                    Some(OscProgressKind::Error) => {
                        enforce_contrast(rgb3(palette.colors[1]), bar_bg, palette.minimum_contrast)
                    }
                    Some(OscProgressKind::Paused) => {
                        enforce_contrast(rgb3(palette.colors[3]), bar_bg, palette.minimum_contrast)
                    }
                    _ => {
                        enforce_contrast(rgb3(palette.colors[4]), bar_bg, palette.minimum_contrast)
                    }
                }
            };
            let mut bx = bx_start;
            for (g, a) in &b_glyphs {
                if g.size_px[0] > 0.0 {
                    out.push(CellInstance::glyph(
                        (bx + g.offset_px[0]).round(),
                        (b_ty + g.offset_px[1]).round(),
                        g.size_px[0],
                        g.size_px[1],
                        g.uv,
                        bg_of(badge_ink),
                        bg_of(bar_bg),
                        g.color,
                    ));
                }
                bx += *a;
            }
            right_limit = bx_start - 8.0 * k;
        }
    }

    let title_x = dot_x + dot_d + 6.0 * k;
    let title_avail = (right_limit - title_x).max(0.0);
    if title_avail > cw {
        let ell = router.route('\u{2026}', GlyphStyle::PLAIN);
        let ell_w = adv_of(&ell, router, '\u{2026}');
        let mut glyphs = Vec::with_capacity(view.title.len().min(64));
        let mut used = 0.0f32;
        let mut truncated = false;
        for ch in view.title.chars().take(128) {
            let g = router.route(ch, GlyphStyle::PLAIN);
            let a = adv_of(&g, router, ch);
            if used + a > title_avail {
                truncated = true;
                break;
            }
            used += a;
            glyphs.push((g, a));
        }
        if truncated {
            while used + ell_w > title_avail {
                let Some((_, a)) = glyphs.pop() else { break };
                used -= a;
            }
            if ell_w <= title_avail {
                glyphs.push((ell, ell_w));
            }
        }
        let ty = y + (h - metrics.line_height) * 0.5;
        let mut tx = title_x;
        for (g, a) in &glyphs {
            if g.size_px[0] > 0.0 {
                out.push(CellInstance::glyph(
                    (tx + g.offset_px[0]).round(),
                    (ty + g.offset_px[1]).round(),
                    g.size_px[0],
                    g.size_px[1],
                    g.uv,
                    bg_of(title_ink),
                    bg_of(bar_bg),
                    g.color,
                ));
            }
            tx += *a;
        }
    }

    out
}

/// Build the high-visibility amber perimeter warning frame + per-pane top accent bars
/// when Broadcast Input (#193) is armed on the active tab.
///
/// Drawn un-scissored over the terminal area (`0..viewport_w`, `strip_h..viewport_h`)
/// so accidental destructive commands across multi-host SSH splits are visually unmistakable.
pub fn build_broadcast_frame(
    viewport_w: f32,
    viewport_h: f32,
    strip_h: f32,
    dpi_scale: f32,
    target_rects: &[mica_core::layout::Rect],
) -> Vec<CellInstance> {
    let body_h = (viewport_h - strip_h).max(0.0);
    if viewport_w <= 0.0 || body_h <= 0.0 {
        return Vec::new();
    }
    let k = dpi_scale.max(0.5);
    let border = (3.0 * k).round().max(2.0);
    let accent_h = (2.0 * k).round().max(2.0);
    // Vivid amber (#F59E0B) perimeter border; slightly warmer tint (#FBBF24) for per-pane accent.
    let amber = CellInstance::pack_rgb([245, 158, 11]);
    let pane_amber = CellInstance::pack_rgb([251, 191, 36]);
    let mut out = Vec::with_capacity(4 + target_rects.len());

    // 4-edge perimeter border enclosing the full terminal region below the tab strip.
    out.push(CellInstance::solid(
        0.0, strip_h, viewport_w, border, amber, amber,
    ));
    out.push(CellInstance::solid(
        0.0,
        (viewport_h - border).max(strip_h),
        viewport_w,
        border,
        amber,
        amber,
    ));
    out.push(CellInstance::solid(
        0.0, strip_h, border, body_h, amber, amber,
    ));
    out.push(CellInstance::solid(
        (viewport_w - border).max(0.0),
        strip_h,
        border,
        body_h,
        amber,
        amber,
    ));

    // When multiple split panes are targeted, stamp a crisp amber top bar on each targeted pane.
    if target_rects.len() > 1 {
        for r in target_rects {
            if r.w > 0.0 && r.h > 0.0 {
                out.push(CellInstance::solid(
                    r.x, r.y, r.w, accent_h, pane_amber, pane_amber,
                ));
            }
        }
    }

    out
}
///
/// - `Full`:全部行重建(与 [`build_instances`] 全量黄金源逐字节等价,
///   黄金对拍测试锁定);
/// - `Lines(rows)`:只重建列出的行——受伤行取**当前** grid 状态,与上次
///   全量的先后无关;未伤行原样保留,路由缓存兜住重复字形的光栅化成本;
/// - `Lines(空)`:纯 no-op(零路由调用,行缓存原样)。上游 `Term::damage()`
///   恒伤光标行,空集一般只出现在手动构造/兜底路径,分支仍须正确。
///
/// 结构守恒:`rows.len()` 必须等于视口行数;不符(resize 后、首建、调用方
/// 维护失误)一律退化为全量重建——行数错位是结构性失配,增量修不回来。
#[allow(clippy::too_many_arguments)] // 渲染热路径的参数组:打包 struct 反增噪音
pub fn build_rows(
    surface: &Surface,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    selection: Option<&SelectionRange>,
    display_offset: usize,
    cursor: Option<CursorShape>,
    damage: &Damage,
    rows: &mut Vec<RowInst>,
) {
    let cursor = cursor.filter(|_| surface.cursor_visible());
    let grid = surface.grid();
    let screen_lines = grid.screen_lines();
    if rows.len() != screen_lines {
        rebuild_all(
            grid,
            router,
            metrics,
            palette,
            selection,
            display_offset,
            cursor,
            rows,
        );
        return;
    }
    match damage {
        Damage::Full => rebuild_all(
            grid,
            router,
            metrics,
            palette,
            selection,
            display_offset,
            cursor,
            rows,
        ),
        Damage::Lines(lines) => {
            if !lines.is_empty() {
                let mut scratch = RowScratch::default();
                for &line in lines {
                    if line < screen_lines {
                        build_row_into(
                            grid,
                            line,
                            router,
                            metrics,
                            palette,
                            selection,
                            display_offset,
                            cursor,
                            &mut rows[line],
                            &mut scratch,
                        );
                    }
                }
            }
        }
    }
}

/// 跨行复用的临时缓冲,避免 build_row_into 每行重复堆分配。
#[derive(Default)]
struct RowScratch {
    run_chars: Vec<char>,
    decorations: Vec<CellInstance>,
    col_fg: Vec<u32>,
    col_bg: Vec<u32>,
}

/// 编程连字常见符号集合:仅当连续段内存在相邻符号、`0x`/`2x`、`www` 或非 CJK
/// 非 ASCII 字符时才走 DirectWrite shaping;普通日志/词组/数字零 shaping 开销。
#[inline]
fn is_ligature_symbol(c: char) -> bool {
    matches!(
        c,
        '!' | '#'
            | '$'
            | '%'
            | '&'
            | '*'
            | '+'
            | '-'
            | '.'
            | '/'
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '\\'
            | '^'
            | '_'
            | '|'
            | '~'
            | '['
            | ']'
            | '('
            | ')'
            | '{'
            | '}'
    )
}

#[inline]
fn is_complex_non_ascii(c: char) -> bool {
    !c.is_ascii()
        && !matches!(
            c,
            '\u{4E00}'..='\u{9FFF}' | '\u{3000}'..='\u{30FF}' | '\u{FF00}'..='\u{FFEF}'
        )
}

#[inline]
fn pair_may_ligate(prev: char, cur: char) -> bool {
    (is_ligature_symbol(prev) && is_ligature_symbol(cur))
        || (prev.is_ascii_digit() && matches!(cur, 'x' | 'X'))
        || (prev == 'w' && cur == 'w')
        || is_complex_non_ascii(cur)
}

/// 装饰属性位掩码:绝大多数纯文本格直接跳过装饰分支。
const DECORATION_FLAGS: Flags = Flags::STRIKEOUT
    .union(Flags::UNDERLINE)
    .union(Flags::DOUBLE_UNDERLINE)
    .union(Flags::UNDERCURL)
    .union(Flags::DOTTED_UNDERLINE)
    .union(Flags::DASHED_UNDERLINE);

/// 全量重建 `rows` 为恰好视口行数(复用已有 RowInst 容量,适配 resize 缩行)。
#[allow(clippy::too_many_arguments)] // 同 build_rows:渲染参数组
fn rebuild_all(
    grid: &Grid<Cell>,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    selection: Option<&SelectionRange>,
    display_offset: usize,
    cursor: Option<CursorShape>,
    rows: &mut Vec<RowInst>,
) {
    let screen_lines = grid.screen_lines();
    rows.resize_with(screen_lines, RowInst::default);
    let mut scratch = RowScratch::default();
    for (line, row) in rows.iter_mut().enumerate() {
        build_row_into(
            grid,
            line,
            router,
            metrics,
            palette,
            selection,
            display_offset,
            cursor,
            row,
            &mut scratch,
        );
    }
}

/// 行内格子的前景/背景对(选中 > 反色,光标由调用处按形状另行处理);
/// 传入行内相邻颜色缓存,在开启 `minimum-contrast` 时消除逐格重复对比度迭代。
fn cell_colors_cached(
    cell: &Cell,
    selected: bool,
    palette: &Palette,
    contrast_cache: &mut Option<([u8; 3], [u8; 3], [u8; 3])>,
) -> ([u8; 3], [u8; 3]) {
    let (mut fg, mut bg) = if selected {
        (rgb3(palette.selection_fg), rgb3(palette.selection_bg))
    } else {
        (resolve(cell.fg, palette), resolve(cell.bg, palette))
    };
    if cell.flags.contains(Flags::DIM) {
        fg = mix(bg, fg, palette.faint_opacity);
    }
    if !selected && cell.flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    // An explicit SGR 2 takes precedence over the minimum contrast floor.
    if palette.minimum_contrast > 0.0 && !cell.flags.contains(Flags::DIM) {
        if let Some((last_fg, last_bg, adjusted)) = *contrast_cache
            && last_fg == fg
            && last_bg == bg
        {
            fg = adjusted;
        } else {
            let adjusted = enforce_contrast(fg, bg, palette.minimum_contrast);
            *contrast_cache = Some((fg, bg, adjusted));
            fg = adjusted;
        }
    }
    (fg, bg)
}

#[cfg(test)]
fn cell_colors(cell: &Cell, selected: bool, palette: &Palette) -> ([u8; 3], [u8; 3]) {
    let mut cache = None;
    cell_colors_cached(cell, selected, palette, &mut cache)
}

/// OSC 8 链接下划线(D28):底部 1px,色 = fg(fg 即 cell fg,随选区反色自然反)
fn link_underline(x: f32, y: f32, metrics: &FontMetrics, fg: [u8; 3]) -> CellInstance {
    let c = to_color(fg);
    CellInstance::solid(
        x,
        y + metrics.line_height - 1.0,
        metrics.cell_width,
        1.0,
        c,
        c,
    )
}

/// SGR 删除线与下划线族:UNDERLINE 直线、DOUBLE 双线、UNDERCURL 波浪、
/// DOTTED/DASHED 点/虚线(近似形态)。1px 高,底部对齐;波浪 = 2px 段在
/// bottom-1/bottom-3 交替。直接写入调用方复用缓冲,避免每格构造 Vec。
fn push_decoration_quads(
    flags: Flags,
    x: f32,
    y: f32,
    metrics: &FontMetrics,
    fg: [u8; 3],
    out: &mut Vec<CellInstance>,
) {
    let w = metrics.cell_width;
    let bottom = y + metrics.line_height;
    let color = to_color(fg);
    let q = |qx: f32, qy: f32, qw: f32| CellInstance::solid(qx, qy, qw, 1.0, color, color);
    if flags.contains(Flags::STRIKEOUT) && !flags.contains(Flags::WIDE_CHAR_SPACER) {
        let width = if flags.contains(Flags::WIDE_CHAR) {
            2.0 * w
        } else {
            w
        };
        out.push(q(x, (y + metrics.line_height * 0.5).floor(), width));
    }
    if flags.contains(Flags::UNDERCURL) {
        let mut sx = x;
        let mut hi = false;
        while sx < x + w - 0.5 {
            let seg = 2.0f32.min(x + w - sx);
            out.push(q(sx, if hi { bottom - 3.0 } else { bottom - 1.0 }, seg));
            hi = !hi;
            sx += seg;
        }
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        out.push(q(x, bottom - 1.0, w));
        out.push(q(x, bottom - 3.0, w));
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        let mut sx = x;
        while sx < x + w - 0.5 {
            out.push(q(sx, bottom - 1.0, 1.0));
            sx += 2.0;
        }
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        out.push(q(x, bottom - 1.0, w.min(4.0)));
        if w > 6.0 {
            out.push(q(x + 6.0, bottom - 1.0, (w - 6.0).min(2.0)));
        }
    } else if flags.contains(Flags::UNDERLINE) {
        out.push(q(x, bottom - 1.0, w));
    }
}

/// Place a font icon by its ink bounds, with padding proportional to its containing row height.
/// Its hit rectangle remains shared with the app's pointer routing.
fn centered_icon(
    g: &crate::font::router::GlyphInfo,
    rect: [f32; 4],
    vertical_padding: f32,
    ink: [u8; 3],
    backdrop: [u8; 3],
) -> CellInstance {
    let edge = g.size_px[0].max(g.size_px[1]).max(1.0);
    let visual_edge = rect[3] * (1.0 - 2.0 * vertical_padding);
    let scale = visual_edge.min(rect[2]).max(0.0) / edge;
    let (w, h) = (g.size_px[0] * scale, g.size_px[1] * scale);
    CellInstance::glyph(
        rect[0] + (rect[2] - w) * 0.5,
        rect[1] + (rect[3] - h) * 0.5,
        w,
        h,
        g.uv,
        to_color(ink),
        to_color(backdrop),
        g.color,
    )
}

/// 光标条实例(D20):Underline=底部 2px、Beam=左侧 1.2px;色 = palette.cursor。
/// 放字形段头部(bg 之上、字之下;细条与字重叠小,不必顶层)。
fn cursor_bar(
    shape: CursorShape,
    x: f32,
    y: f32,
    metrics: &FontMetrics,
    palette: &Palette,
) -> CellInstance {
    let (w, h) = match shape {
        CursorShape::Underline => (metrics.cell_width, 2.0),
        _ => (1.2, metrics.line_height), // Beam(归一后仅三值)
    };
    let cy = match shape {
        CursorShape::Underline => y + metrics.line_height - 2.0,
        _ => y,
    };
    let ink = to_color([palette.cursor.r, palette.cursor.g, palette.cursor.b]);
    CellInstance::solid(x, cy, w, h, ink, ink)
}

/// Colored atlas entries use white tint and INST_FLAG_COLOR_GLYPH to sample color_glyphs.
#[inline]
fn glyph_instance_rgba(
    x: f32,
    y: f32,
    g: &crate::font::router::GlyphInfo,
    fg: u32,
    bg: u32,
) -> CellInstance {
    CellInstance::glyph(
        x + g.offset_px[0],
        y + g.offset_px[1],
        g.size_px[0],
        g.size_px[1],
        g.uv,
        fg,
        bg,
        g.color,
    )
}

/// 格是否在选区内(buffer 坐标)。宽字符前瞻一格:选到宽字尾部时
/// 首格(字形承载格)也要高亮,否则半个字形高亮半个白。
fn cell_selected(
    selection: Option<&SelectionRange>,
    cell: &Cell,
    buffer_line: i32,
    col: usize,
) -> bool {
    let Some(range) = selection else {
        return false;
    };
    let point = Point::new(Line(buffer_line), Column(col));
    range.contains(point)
        || (cell.flags.contains(Flags::WIDE_CHAR)
            && range.contains(Point::new(Line(buffer_line), Column(col + 1))))
}

/// 单行两段发射:bg 段(每格一整格 quad)先行,字形段随后。
/// 复用传入的 `row` 与 `scratch` 容量避免逐帧堆分配;第二遍直接复用第一遍解析好的
/// `row.bg[col]` 颜色(包含选区/反色/块光标交换与对比度校正)。
#[allow(clippy::too_many_arguments)] // 同 build_rows:渲染参数组
fn build_row_into(
    grid: &Grid<Cell>,
    line: usize,
    router: &mut dyn GlyphRouter,
    metrics: &FontMetrics,
    palette: &Palette,
    selection: Option<&SelectionRange>,
    display_offset: usize,
    cursor: Option<CursorShape>,
    row: &mut RowInst,
    scratch: &mut RowScratch,
) {
    let cols = grid.columns();
    let cursor_pos = grid.cursor.point;
    let cursor_line = usize::try_from(cursor_pos.line.0).unwrap_or(usize::MAX);
    let cursor_col = cursor_pos.column.0;
    let buffer_line = line as i32 - display_offset as i32;
    let grid_row = &grid[Line(buffer_line)];
    let cursor_on_row = display_offset == 0 && line == cursor_line;
    let has_ligatures = router.has_ligatures();
    row.bg.clear();
    row.glyphs.clear();
    row.bg.reserve(4);
    row.glyphs.reserve(cols);
    if has_ligatures {
        scratch.col_fg.clear();
        scratch.col_bg.clear();
        scratch.col_fg.reserve(cols);
        scratch.col_bg.reserve(cols);
    }
    let y = line as f32 * metrics.line_height;
    let cw = metrics.cell_width;
    let terminal_bg = rgb3(palette.bg);
    let mut bar = None;
    let mut contrast_cache = None;
    let color_flags_mask = Flags::DIM | Flags::INVERSE;
    #[derive(Clone, Copy)]
    struct RowColorCache {
        fg_key: alacritty_terminal::vte::ansi::Color,
        bg_key: alacritty_terminal::vte::ansi::Color,
        flags: Flags,
        selected: bool,
        fg_rgb: [u8; 3],
        bg_rgb: [u8; 3],
        fg_u32: u32,
        bg_u32: u32,
    }
    let mut color_cache: Option<RowColorCache> = None;
    scratch.decorations.clear();
    for col in 0..cols {
        let cell = &grid_row[Column(col)];
        let flags = cell.flags;
        let cursor_here = cursor_on_row && col == cursor_col;
        let selected = selection.is_some() && cell_selected(selection, cell, buffer_line, col);
        let cflags = flags & color_flags_mask;
        let (mut fg, mut bg, mut fg_u32, mut bg_u32) = if let Some(c) = color_cache
            && c.fg_key == cell.fg
            && c.bg_key == cell.bg
            && c.flags == cflags
            && c.selected == selected
        {
            (c.fg_rgb, c.bg_rgb, c.fg_u32, c.bg_u32)
        } else {
            let (rfg, rbg) = cell_colors_cached(cell, selected, palette, &mut contrast_cache);
            let ffg = to_color(rfg);
            let fbg = to_color(rbg);
            color_cache = Some(RowColorCache {
                fg_key: cell.fg,
                bg_key: cell.bg,
                flags: cflags,
                selected,
                fg_rgb: rfg,
                bg_rgb: rbg,
                fg_u32: ffg,
                bg_u32: fbg,
            });
            (rfg, rbg, ffg, fbg)
        };
        let block_cursor = cursor_here && cursor == Some(CursorShape::Block);
        let x = col as f32 * cw;
        if cursor_here {
            match cursor {
                Some(CursorShape::Block) => {
                    let cursor_bg = rgb3(palette.cursor);
                    if bg == cursor_bg && (flags.contains(Flags::INVERSE) || selected) {
                        std::mem::swap(&mut fg, &mut bg);
                        std::mem::swap(&mut fg_u32, &mut bg_u32);
                    } else {
                        fg = rgb3(palette.cursor_text);
                        bg = cursor_bg;
                        fg_u32 = to_color(fg);
                        bg_u32 = to_color(bg);
                    }
                }
                Some(shape) => {
                    bar = Some((shape, x, y));
                }
                None => {}
            }
        }
        let hidden = flags.contains(Flags::HIDDEN);
        if !hidden {
            if cell.hyperlink().is_some() {
                scratch.decorations.push(link_underline(x, y, metrics, fg));
            }
            if flags.intersects(DECORATION_FLAGS) {
                push_decoration_quads(flags, x, y, metrics, fg, &mut scratch.decorations);
            }
        } else {
            fg_u32 = bg_u32;
        }
        let bg_flags =
            if bg == terminal_bg && !selected && !block_cursor && !flags.contains(Flags::INVERSE) {
                INST_FLAG_BG_IMAGE
            } else {
                0
            };
        if has_ligatures {
            scratch.col_fg.push(fg_u32);
            scratch.col_bg.push(bg_u32 | (u32::from(bg_flags) << 24));
        }
        // 同色相邻背景水平 RLE 合并:纯背景 quad 在 cells.wgsl 中仅读取 bg 与 BG_IMAGE 标志,
        // 合并后右缘直接按 `(col + 1) * cw - x0` 计算,无浮点累加误差且整行背景压成 1~4 个实例。
        if let Some(prev) = row.bg.last_mut()
            && prev.bg == bg_u32
            && prev.flags() == bg_flags
        {
            prev.size[0] = (col + 1) as f32 * cw - prev.pos[0];
        } else {
            row.bg.push(CellInstance::solid(
                x,
                y,
                cw,
                metrics.line_height,
                fg_u32 | (u32::from(bg_flags) << 24),
                bg_u32,
            ));
        }
        if !has_ligatures && !hidden && cell.c != ' ' && !flags.contains(Flags::WIDE_CHAR_SPACER) {
            let style = GlyphStyle::from_flags(flags);
            let g = router.route(cell.c, style);
            let inst = glyph_instance_rgba(x, y, &g, fg_u32, bg_u32);
            row.glyphs.push(if bg_flags != 0 {
                with_backdrop(inst)
            } else {
                inst
            });
        }
    }
    if let Some((shape, x, y)) = bar {
        if has_ligatures {
            row.glyphs.push(cursor_bar(shape, x, y, metrics, palette));
        } else {
            row.glyphs
                .insert(0, cursor_bar(shape, x, y, metrics, palette));
        }
    }
    if has_ligatures {
        // 字形段:同 style 连续段先试整段 shaping(连字),不成则线性回退整段逐字(O(L))
        let mut col = 0usize;
        while col < cols {
            let cell = &grid_row[Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::HIDDEN)
                || cell.c == ' '
            {
                col += 1;
                continue;
            }
            let style = GlyphStyle::from_flags(cell.flags);
            let run_fg = scratch.col_fg[col];
            let run_bg = scratch.col_bg[col];
            let mut maybe_ligature = is_complex_non_ascii(cell.c);
            let mut prev_c = cell.c;
            let mut end = col + 1;
            while end < cols {
                let next = &grid_row[Column(end)];
                if next
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::HIDDEN)
                    || next.c == ' '
                    || GlyphStyle::from_flags(next.flags) != style
                    || scratch.col_fg[end] != run_fg
                    || scratch.col_bg[end] != run_bg
                {
                    break;
                }
                if !maybe_ligature && pair_may_ligate(prev_c, next.c) {
                    maybe_ligature = true;
                }
                prev_c = next.c;
                end += 1;
            }
            // 连字触发门控:仅当段内含相邻符号/0x/www/复杂脚本时才送 DirectWrite shaping,
            // 否则直接走 O(1) ASCII/字形缓存逐字发射(跳过 scratch 拷贝与 COM 调用)。
            let mut shaped = None;
            if maybe_ligature && end - col >= 2 {
                scratch.run_chars.clear();
                scratch
                    .run_chars
                    .extend((col..end).map(|c| grid_row[Column(c)].c));
                shaped = router.route_run_ligatures(&scratch.run_chars, style);
            }
            let run_bg_rgb = run_bg & 0x00FF_FFFF;
            let run_on_backdrop = (run_bg >> 24) != 0;
            let Some(clusters) = shaped else {
                for pos in col..end {
                    let c = grid_row[Column(pos)].c;
                    let x = pos as f32 * cw;
                    let g = router.route(c, style);
                    let inst = glyph_instance_rgba(x, y, &g, run_fg, run_bg_rgb);
                    row.glyphs.push(if run_on_backdrop {
                        with_backdrop(inst)
                    } else {
                        inst
                    });
                }
                col = end;
                continue;
            };
            let mut pos = col;
            for cluster in clusters {
                if pos >= end {
                    break;
                }
                let cell_c = &grid_row[Column(pos)];
                let x = pos as f32 * cw;
                let inst = match cluster.glyph {
                    Some(g) => glyph_instance_rgba(x, y, &g, run_fg, run_bg_rgb),
                    None => {
                        let g = router.route(cell_c.c, style);
                        glyph_instance_rgba(x, y, &g, run_fg, run_bg_rgb)
                    }
                };
                row.glyphs.push(if run_on_backdrop {
                    with_backdrop(inst)
                } else {
                    inst
                });
                pos += cluster.len.max(1);
            }
            col = pos;
        }
    }
    if !scratch.decorations.is_empty() {
        row.glyphs.extend_from_slice(&scratch.decorations);
    }
}

/// 平铺行结构为单实例缓冲,恢复全局两遍发射序:先所有行的 bg 段(行主序
/// 连续),后所有行的字形段——与 [`build_instances`]/管线契约逐位一致
/// (黄金对拍锁定)。`repack_into` 复用调用方缓冲(帧间容量保持,
/// 2026-12 审计 P2-1:逐帧整份分配是渲染路径最大的分配churn来源);
/// [`repack`] 为一次性路径的便捷形式。
pub fn repack_into(rows: &[RowInst], out: &mut Vec<CellInstance>) {
    let bg_total: usize = rows.iter().map(|r| r.bg.len()).sum();
    let glyph_total: usize = rows.iter().map(|r| r.glyphs.len()).sum();
    out.clear();
    out.reserve(bg_total + glyph_total);
    for row in rows {
        out.extend_from_slice(&row.bg);
    }
    for row in rows {
        out.extend_from_slice(&row.glyphs);
    }
}

pub fn repack(rows: &[RowInst]) -> Vec<CellInstance> {
    let mut out = Vec::new();
    repack_into(rows, &mut out);
    out
}

#[cfg(test)]
mod tests {
    /// P2-1:`repack_into` 与 `repack` 产物逐位一致;复用缓冲在同规模
    /// 输入下不再增长(容量保持 = 帧间零分配)。
    #[test]
    fn repack_into_matches_repack_and_reuses_capacity() {
        let zero = || CellInstance {
            pos: [0.0; 2],
            size: [0.0; 2],
            uv_origin: 0,
            uv_size: 0,
            fg: 0,
            bg: 0,
        };
        let rows = vec![
            RowInst {
                bg: vec![zero(); 3],
                glyphs: vec![zero(); 2],
            },
            RowInst {
                bg: vec![zero(); 1],
                glyphs: Vec::new(),
            },
            RowInst::default(),
        ];
        assert_eq!(repack(&rows).len(), 6, "3+2+1 个实例");
        let mut buf = Vec::new();
        repack_into(&rows, &mut buf);
        assert_eq!(buf, repack(&rows));
        let cap = buf.capacity();
        repack_into(&rows, &mut buf);
        assert_eq!(buf.capacity(), cap, "复用缓冲同规模输入不应再增长");
    }

    #[test]
    fn changed_shared_ui_recovers_a_full_atlas_with_unchanged_grid() {
        use crate::font::atlas::{ByteBudget, GlyphAtlas, GlyphBitmap};
        use mica_core::surface::{ScreenSize, Surface};
        let surface = Surface::new(ScreenSize::new(2, 2));
        let mut atlas = GlyphAtlas::with_budget(64, 64, 64 * 64, ByteBudget::new(64 * 64)).unwrap();
        let large = GlyphBitmap::from_coverage(40, 40, vec![255; 40 * 40]);
        let other = GlyphBitmap::from_coverage(40, 40, vec![200; 40 * 40]);
        let key = |hover: &str, rename: &str, exited: Option<u32>| {
            super::resource_fingerprint(&surface, &(hover, rename, exited))
        };
        atlas.insert(&large);
        atlas.insert(&other);
        assert!(atlas.prepare_frame(key("old tooltip", "old rename", None), 8192));
        atlas.insert(&large);
        atlas.insert(&other);
        assert!(!atlas.prepare_frame(key("old tooltip", "old rename", None), 8192));
        assert!(atlas.prepare_frame(key("new tooltip", "old rename", None), 8192));
        atlas.insert(&large);
        atlas.insert(&other);
        assert!(atlas.prepare_frame(key("new tooltip", "new rename", None), 8192));
        assert_ne!(
            key("", "", None),
            key("", "", Some(0)),
            "QT successful exit adds banner glyphs"
        );
        assert_ne!(
            atlas.insert(&GlyphBitmap::from_coverage(10, 10, vec![255; 100])),
            atlas.fallback_rect()
        );
    }

    use super::*;

    /// 可编程假路由:每字符回固定字形,便于断言几何。
    struct FakeRouter {
        atlas_w: f32,
        atlas_h: f32,
        glyph_w: f32,
        glyph_h: f32,
        wide: fn(char) -> bool,
    }
    impl crate::font::router::GlyphRouter for FakeRouter {
        fn route(
            &mut self,
            ch: char,
            _style: crate::font::GlyphStyle,
        ) -> crate::font::router::GlyphInfo {
            // 宽字形 = 双倍位宽(CJK 在等宽栅格里的常规占位)
            let (w, h) = if (self.wide)(ch) {
                (self.glyph_w * 2.0, self.glyph_h)
            } else {
                (self.glyph_w, self.glyph_h)
            };
            crate::font::router::GlyphInfo {
                uv: [1.0, 1.0, w, h],
                size_px: [w, h],
                offset_px: [1.0, 2.0],
                color: false,
            }
        }
    }

    /// 测试助手:单路由调用点自动获得 0.875× 的角标小字路由。
    fn strip_quads_with_hint(
        titles: &[(&str, bool)],
        router: &mut FakeRouter,
        metrics: &FontMetrics,
        palette: &Palette,
        sm: &StripMetrics,
        extras: StripExtras,
    ) -> Vec<CellInstance> {
        let (aw, ah, gw, gh, wide) = (
            router.atlas_w,
            router.atlas_h,
            router.glyph_w,
            router.glyph_h,
            router.wide,
        );
        let mut hint = FakeRouter {
            atlas_w: aw,
            atlas_h: ah,
            glyph_w: (gw * 0.875).max(1.0),
            glyph_h: (gh * 0.875).max(1.0),
            wide,
        };
        strip_quads(titles, router, &mut hint, metrics, palette, sm, extras)
    }

    fn fake8x12() -> FakeRouter {
        FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        }
    }

    fn metrics_8x16() -> FontMetrics {
        FontMetrics {
            cell_width: 8.0,
            line_height: 16.0,
            ascent: 13.0,
            descent: 3.0,
        }
    }

    #[test]
    fn window_title_starts_at_left_and_header_fits_with_overflow_tabs() {
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let metrics = StripMetrics::default();
        let width = 600.0;
        let caption = width - 3.0 * metrics.caption_w;
        let quads = strip_quads_with_hint(
            &[("Mica", true)],
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &metrics,
            StripExtras {
                caption_x: Some(caption),
                focus: 1.0,
                ..Default::default()
            },
        );
        let title: Vec<_> = quads
            .iter()
            .filter(|q| q.is_glyph() && q.pos[1] < metrics.title_h && q.pos[0] < caption)
            .collect();
        assert_eq!(title.len(), 4);
        let left = title.iter().map(|q| q.pos[0]).fold(f32::INFINITY, f32::min);
        assert_eq!(left, 38.0);
        let many: Vec<_> = (0..20).map(|i| ("Mica", i == 0)).collect();
        let quads = strip_quads_with_hint(
            &many,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &metrics,
            StripExtras {
                caption_x: Some(caption),
                focus: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(
            quads[0].size[0], width,
            "overflow tabs must not expand the header"
        );
    }

    #[test]
    fn tab_label_centering_is_stable_across_shortcut_pill_visibility() {
        // 提示药丸(⌃⇧N)出现/消失时,标签文字的居中锚不得移动:锚恒为
        // 完整标签文字区,药丸只在会碰撞时把放不下的文字向左让位。
        // 回归来源:按下标签时提示暂时隐藏,旧实现以"扣除药丸后的区域"
        // 居中,文字每次点击都左右跳。
        let sm = StripMetrics::default();
        let width = 600.0;
        let caption = width - 3.0 * sm.caption_w;
        let label_glyph_x = |shortcuts: Vec<Option<String>>| -> Vec<f32> {
            let mut router = FakeRouter {
                atlas_w: 256.0,
                atlas_h: 256.0,
                glyph_w: 8.0,
                glyph_h: 12.0,
                wide: |_| false,
            };
            let quads = strip_quads_with_hint(
                &[("ab", true), ("cd", false)],
                &mut router,
                &metrics_8x16(),
                &Palette::DEFAULT,
                &sm,
                StripExtras {
                    caption_x: Some(caption),
                    focus: 1.0,
                    tab_shortcuts: shortcuts,
                    ..Default::default()
                },
            );
            // 标签行(title_h 以下)的字形按 x 排序,取最左两个 = 首标签
            // "ab" 的两个字形(次标签居中在更右侧)
            let mut xs: Vec<f32> = quads
                .iter()
                .filter(|q| q.is_glyph() && q.pos[1] >= sm.title_h)
                .map(|q| q.pos[0])
                .collect();
            xs.sort_by(f32::total_cmp);
            xs
        };
        let without = label_glyph_x(vec![]);
        let with = label_glyph_x(vec![Some("⌃⇧1".into()), Some("⌃⇧2".into())]);
        // 无药丸:两标签 4 个文字字形 + 右端 "+" 1 个;有药丸再加 2×3
        assert_eq!(without.len(), 5, "无提示时 = 标签文字 + 加号字形");
        assert_eq!(with.len(), 11, "提示药丸每枚 3 个字形");
        assert_eq!(
            without[..2],
            with[..2],
            "首标签文字位置不得因药丸显隐而移动"
        );
        // 提示字形必须钉在标签右端(让位语义):远大于文字区中心
        assert!(with[9] > with[1], "提示药丸右锚,不与文字混排");
    }

    #[test]
    fn new_tab_button_centers_a_small_icon_and_only_fills_on_hover() {
        for scale in [1.0, 1.5, 2.0] {
            let sm = StripMetrics::from_scale(scale);
            let width = 640.0 * scale;
            let x = plus_x(width, &sm);
            let render = |plus| {
                strip_quads_with_hint(
                    &[("one", false), ("two", true)],
                    &mut fake8x12(),
                    &metrics_8x16(),
                    &Palette::DEFAULT,
                    &sm,
                    StripExtras {
                        caption_x: Some(width - 3.0 * sm.caption_w),
                        hover: StripHover {
                            plus,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .into_iter()
                .filter(|q| q.pos[0] >= x && q.pos[1] >= sm.title_h)
                .collect::<Vec<_>>()
            };
            let idle = render(false);
            assert_eq!(idle.len(), 1);
            let icon = &idle[0];
            assert_eq!(icon.size[1], 12.0 * scale);
            assert!((icon.pos[0] + icon.size[0] * 0.5 - (x + sm.plus_w * 0.5)).abs() <= 0.5);
            assert!(
                (icon.pos[1] + icon.size[1] * 0.5 - (sm.title_h + sm.tab_h * 0.5)).abs() <= 0.5
            );
            let hovered = render(true);
            assert_eq!(hovered.len(), 2);
            assert_eq!(hovered[0].size, [28.0 * scale, 28.0 * scale]);
            assert_eq!(hovered[1].pos, icon.pos);
            assert_eq!(hovered[1].uv_origin, icon.uv_origin);
        }
    }

    #[test]
    fn shortcut_hint_has_no_backdrop_pill_and_gates_on_width() {
        // 提案 B(2026-12-02 定稿):角标只剩右锚淡色小字——不再有任何
        // 专属底面/描边 quad(旧近似框退役);窄标签触宽度门控整组隐藏;
        // 长标题在角标占位后照常截断出字形。
        let sm = StripMetrics::default();
        let caption = 600.0 - 3.0 * sm.caption_w;
        let render = |router: &mut FakeRouter, shortcuts: Vec<Option<String>>, min_w: f32| {
            strip_quads_with_hint(
                &[("ab", true), ("cd", false)],
                router,
                &metrics_8x16(),
                &Palette::DEFAULT,
                &StripMetrics {
                    tab_min_w: min_w,
                    wide: false,
                    ..sm
                },
                StripExtras {
                    caption_x: Some(caption),
                    focus: 1.0,
                    tab_shortcuts: shortcuts,
                    ..Default::default()
                },
            )
        };
        let row_glyphs = |q: &CellInstance| q.is_glyph() && q.pos[1] >= sm.title_h;
        let row_solids =
            |q: &CellInstance| !q.is_glyph() && q.pos[1] >= sm.title_h && q.radius_top() > 0.0;
        let mut r_a = fake8x12();
        let without = render(&mut r_a, vec![None, None], sm.tab_min_w);
        let mut r_b = fake8x12();
        let with = render(
            &mut r_b,
            vec![Some("⌃⇧1".into()), Some("⌃⇧2".into())],
            sm.tab_min_w,
        );
        // 无角标底 quad:实心圆角面(rail/胶囊双层/加号双层)数量在角标
        // 显隐间必须完全一致——多一枚即旧近似框回潮
        assert_eq!(
            with.iter().filter(|q| row_solids(q)).count(),
            without.iter().filter(|q| row_solids(q)).count(),
            "角标不得引入专属底面"
        );
        // 角标 = 每标签 3 枚小字形;标签文字位置不因角标挪动
        assert_eq!(
            with.iter().filter(|q| row_glyphs(q)).count(),
            without.iter().filter(|q| row_glyphs(q)).count() + 6
        );
        // 窄标签门控:放不下提示时整组隐藏(回到无角标的字形数)
        let mut r_c = fake8x12();
        let narrow = render(
            &mut r_c,
            vec![Some("⌃⇧1".into()), Some("⌃⇧2".into())],
            100.0,
        );
        assert_eq!(
            narrow.iter().filter(|q| row_glyphs(q)).count(),
            without.iter().filter(|q| row_glyphs(q)).count(),
            "窄标签:角标整组隐藏"
        );
        // 长标题 + 角标:占位后照常截断,行内仍有文字与角标字形
        let mut r_d = fake8x12();
        let long: String = "title".repeat(40);
        let out = strip_quads_with_hint(
            &[(long.as_str(), true), ("cd", false)],
            &mut r_d,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &StripMetrics { wide: false, ..sm },
            StripExtras {
                caption_x: Some(caption),
                focus: 1.0,
                tab_shortcuts: vec![Some("⌃⇧1".into()), None],
                ..Default::default()
            },
        );
        let glyphs = out.iter().filter(|q| row_glyphs(q)).count();
        assert!(
            glyphs > 6 && glyphs < long.chars().count(),
            "长标题截断 + 角标共存,得 {glyphs} 枚字形"
        );
        assert_eq!(
            out.iter().filter(|q| row_solids(q)).count(),
            without.iter().filter(|q| row_solids(q)).count(),
            "长标题下角标同样无底面"
        );
    }
    #[test]
    fn css_ease_progress_ends_and_midpoint_match_reference() {
        // CSS ease = cubic-bezier(0.25,0.1,0.25,1):首尾精确 0/1,单调,
        // t=0.5 处 ≈0.802(libadwaita ADW_EASE 路径的参考值)
        assert_eq!(ease_css(0.0), 0.0);
        assert_eq!(ease_css(1.0), 1.0);
        assert!(
            (ease_css(0.5) - 0.802).abs() < 0.002,
            "得 {}",
            ease_css(0.5)
        );
        let mut prev = 0.0f32;
        for i in 1..=50 {
            let t = i as f32 / 50.0;
            let p = ease_css(t);
            assert!(p >= prev - 1e-6, "t={t} 进度回退:{p} < {prev}");
            assert!((0.0..=1.0).contains(&p));
            prev = p;
        }
        assert_eq!(ease_css(-0.5), 0.0, "越界钳到 [0,1]");
        assert_eq!(ease_css(1.5), 1.0);
    }

    #[test]
    fn anim_tab_geometry_grows_entering_and_lerps_neighbors() {
        let sm = StripMetrics::default();
        let area = 900.0;
        let n = 3;
        let final_w = tab_w_now(n, area, &sm);
        let prev_w = tab_w_now(n - 1, area, &sm);
        let (e0, r0, gap0) = anim_tab_geometry(n, area, &sm, 2, 0.0);
        assert_eq!(e0, 0.0, "入场从零宽开始");
        assert_eq!(gap0, 0.0);
        assert_eq!(r0, prev_w, "邻位起始 = 旧均分宽");
        let (e1, r1, gap1) = anim_tab_geometry(n, area, &sm, 2, 1.0);
        assert_eq!(
            (e1, r1, gap1),
            (final_w, final_w, sm.tab_gap),
            "p=1 严格等于终态"
        );
        let (eh, rh, gap_half) = anim_tab_geometry(n, area, &sm, 2, 0.5);
        assert!(eh > 0.0 && eh < final_w);
        assert!(rh > final_w && rh < prev_w, "邻位在旧/新宽之间过渡");
        assert_eq!(gap_half, sm.tab_gap * 0.5);
        // 越界进入下标:退化为终态几何(防御)
        assert_eq!(
            anim_tab_geometry(n, area, &sm, 9, 0.5),
            (final_w, final_w, sm.tab_gap)
        );
    }

    #[test]
    fn new_tab_animation_renders_growth_and_lands_on_final_layout() {
        // 入场中的标签宽度随进度增长;p=1 时与无动画渲染逐字节一致
        // (动画只是插值,终态不得漂移)
        let sm = StripMetrics {
            wide: false,
            ..StripMetrics::default()
        };
        let caption = 700.0 - 3.0 * sm.caption_w;
        let titles = [("one", false), ("two", true)];
        let base = |extras_new: Option<(usize, f32)>| {
            let mut router = fake8x12();
            strip_quads_with_hint(
                &titles,
                &mut router,
                &metrics_8x16(),
                &Palette::DEFAULT,
                &sm,
                StripExtras {
                    caption_x: Some(caption),
                    focus: 1.0,
                    new_tab: extras_new,
                    ..Default::default()
                },
            )
        };
        let final_quads = base(None);
        let landed = base(Some((1, 1.0)));
        assert_eq!(landed, final_quads, "p=1 与无动画渲染完全一致");
        // 半程:进入标签的胶囊面宽度 < 终宽(横向展开中)
        let mid = base(Some((1, 0.5)));
        let w_final = tab_w_now(2, 700.0, &sm);
        let entering_x = tabs_x0(&sm) + tab_w_now(1, 700.0, &sm) + sm.tab_gap;
        let widest_mid = mid
            .iter()
            .filter(|q| {
                !q.is_glyph()
                    && q.pos[0] == entering_x
                    && q.pos[1] > sm.title_h
                    && q.radius_top() >= 5.0
            })
            .map(|q| q.size[0])
            .fold(0.0f32, f32::max);
        assert!(
            widest_mid > 0.0 && widest_mid < w_final,
            "进入标签宽度 {widest_mid} 应在 (0, {w_final}) 内"
        );
    }

    #[test]
    fn middle_tab_entrance_starts_at_the_previous_layout() {
        let sm = StripMetrics::default();
        let width = 1000.0;
        let render = |titles: &[(&str, bool)], new_tab| {
            strip_quads_with_hint(
                titles,
                &mut fake8x12(),
                &metrics_8x16(),
                &Palette::DEFAULT,
                &sm,
                StripExtras {
                    caption_x: Some(width - 3.0 * sm.caption_w),
                    focus: 1.0,
                    new_tab,
                    ..Default::default()
                },
            )
        };
        let before = [("A", false), ("B", true), ("C", false)];
        let after = [("A", false), ("B", false), ("new", true), ("C", false)];
        let last_title_x = |quads: Vec<CellInstance>| {
            quads
                .iter()
                .filter(|q| {
                    q.is_glyph() && q.pos[1] >= sm.title_h && q.pos[0] < tabs_right(width, &sm)
                })
                .map(|q| q.pos[0])
                .max_by(f32::total_cmp)
                .unwrap()
        };
        let old_x = last_title_x(render(&before, None));
        let start_x = last_title_x(render(&after, Some((2, 0.0))));
        assert_eq!(start_x, old_x);
        let mid_x = last_title_x(render(&after, Some((2, 0.5))));
        let final_x = last_title_x(render(&after, None));
        assert!(old_x < mid_x && mid_x < final_x);
        assert_eq!(last_title_x(render(&after, Some((2, 1.0)))), final_x);
    }

    #[test]
    fn window_title_keeps_its_alignment_and_glyphs_during_tab_open() {
        let sm = StripMetrics::default();
        let title = "Mica project window title ".repeat(6);
        let window_width = 640.0;
        let caption = window_width - 3.0 * sm.caption_w;
        let render_title = |sm: &StripMetrics, titles: &[(&str, bool)], new_tab| {
            let quads = strip_quads_with_hint(
                titles,
                &mut fake8x12(),
                &metrics_8x16(),
                &Palette::DEFAULT,
                sm,
                StripExtras {
                    caption_x: Some(caption),
                    focus: 1.0,
                    window_title: Some(title.clone()),
                    new_tab,
                    ..Default::default()
                },
            );
            quads
                .into_iter()
                .filter(|q| q.is_glyph() && q.pos[1] < sm.title_h && q.pos[0] < caption)
                .collect::<Vec<_>>()
        };
        let single = [("one", true)];
        let multi = [("one", false), ("two", true)];
        let left = render_title(&sm, &single, None);
        assert_eq!(left[0].pos[0], 38.0);
        let last = left.last().unwrap();
        let clearance = caption - (last.pos[0] + last.size[0]);
        assert!(
            (0.0..16.0).contains(&clearance),
            "left title uses the full width"
        );
        for progress in [None, Some((1, 0.0)), Some((1, 0.5)), Some((1, 1.0))] {
            assert_eq!(render_title(&sm, &multi, progress), left);
        }
    }

    #[test]
    fn tooltip_advances_wide_glyphs_by_their_own_width() {
        // 宽字形(CJK/emoji)按实际位宽推进:旧版一律按格宽步进,中文
        // 叠字。标签悬停 tooltip 的标题/徽标备注以中文为主,此处锁排版。
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |ch| ch >= '\u{2e80}', // CJK 部首起算宽字形
        };
        let quads = tooltip_quads(
            "构建",
            10.0,
            20.0,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
        );
        // 首四边形 = 圆角底片,其后每字形一枚
        assert_eq!(quads.len(), 3, "底片 + 两个字形");
        assert!((quads[0].size[0] - (2.0 * 16.0 + 12.0)).abs() < 1e-3);
        let dx = quads[2].pos[0] - quads[1].pos[0];
        assert!((dx - 16.0).abs() < 1e-3, "宽字形按 16px 步进,得 {dx}");
        // 窄字形回退格宽(8px):ASCII 混排时长度的组成不变
        let mut narrow = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |ch| ch >= '\u{2e80}',
        };
        let quads = tooltip_quads(
            "ab",
            10.0,
            20.0,
            &mut narrow,
            &metrics_8x16(),
            &Palette::DEFAULT,
        );
        let dx = quads[2].pos[0] - quads[1].pos[0];
        assert!((dx - 8.0).abs() < 1e-3, "窄字形按格宽步进,得 {dx}");
    }

    #[test]
    fn tooltip_truncates_to_pixel_budget_with_ellipsis() {
        // 像素预算(80 格 × 8px = 640px)取代旧版 40 字符硬截断:超宽
        // 文本以 "…" 收尾、底片宽度恰好封顶在预算内;短文本原样全渲染。
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let quads = tooltip_quads(
            &"a".repeat(100),
            10.0,
            20.0,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
        );
        // 640px 预算:79 个 a(632px)+ 省略号(8px)= 640 → 80 枚字形
        assert_eq!(quads.len(), 81, "底片 + 79 字 + 省略号");
        assert!((quads[0].size[0] - (640.0 + 12.0)).abs() < 1e-3);
        let last_dx = quads[80].pos[0] - quads[79].pos[0];
        assert!((last_dx - 8.0).abs() < 1e-3, "省略号照常步进");
        // 短文本:不截断、无省略号
        let mut fresh = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let quads = tooltip_quads(
            "short",
            10.0,
            20.0,
            &mut fresh,
            &metrics_8x16(),
            &Palette::DEFAULT,
        );
        assert_eq!(quads.len(), 6, "底片 + 5 字,无省略号");
        assert!((quads[0].size[0] - (5.0 * 8.0 + 12.0)).abs() < 1e-3);
    }

    #[test]
    fn ui_glyph_bitmaps_are_positioned_on_physical_pixel_boundaries() {
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let sm = StripMetrics::default();
        let quads = strip_quads_with_hint(
            &[("Mica", true)],
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(601.0 - 3.0 * sm.caption_w),
                focus: 1.0,
                ..Default::default()
            },
        );
        for glyph in quads.iter().filter(|q| q.is_glyph()) {
            assert_eq!(
                glyph.pos[0].fract(),
                0.0,
                "fractional bitmap x blurs the rasterized glyph"
            );
            assert_eq!(glyph.pos[1].fract(), 0.0);
        }
    }

    #[test]
    fn title_layout_handles_long_cjk_empty_narrow_and_scaled_windows() {
        for scale in [1.0, 1.5, 2.0] {
            let sm = StripMetrics::from_scale(scale);
            let font = FontMetrics {
                cell_width: 8.0 * scale,
                line_height: 16.0 * scale,
                ascent: 13.0 * scale,
                descent: 3.0 * scale,
            };
            for logical_width in [160.0, 240.0, 600.0] {
                let width = logical_width * scale;
                let caption = width - 3.0 * sm.caption_w;
                for title in [
                    String::new(),
                    "Mica".into(),
                    "项目目录/很长的窗口标题".repeat(40),
                ] {
                    let mut router = FakeRouter {
                        atlas_w: 256.0,
                        atlas_h: 256.0,
                        glyph_w: 8.0 * scale,
                        glyph_h: 12.0 * scale,
                        wide: |_| false,
                    };
                    let quads = strip_quads_with_hint(
                        &[(title.as_str(), true)],
                        &mut router,
                        &font,
                        &Palette::DEFAULT,
                        &sm,
                        StripExtras {
                            caption_x: Some(caption),
                            focus: 1.0,
                            ..Default::default()
                        },
                    );
                    assert_eq!(quads[0].size[0], width);
                    let glyphs: Vec<_> = quads
                        .iter()
                        .filter(|q| q.is_glyph() && q.pos[1] < sm.title_h)
                        .collect();
                    assert!(glyphs.len() >= 3);
                    for glyph in &glyphs[..glyphs.len() - 3] {
                        assert!(
                            glyph.pos[0] >= 0.0 && glyph.pos[0] + glyph.size[0] < caption,
                            "title must not cover caption buttons"
                        );
                    }
                    if title.is_empty() {
                        assert_eq!(glyphs.len(), 3);
                    }
                    let mut no_highlight = sm;
                    no_highlight.title_highlight = false;
                    let plain = strip_quads_with_hint(
                        &[(title.as_str(), true)],
                        &mut router,
                        &font,
                        &Palette::DEFAULT,
                        &no_highlight,
                        StripExtras {
                            caption_x: Some(caption),
                            focus: 1.0,
                            ..Default::default()
                        },
                    );
                    assert!(!plain.iter().any(|q| !q.is_glyph()
                        && q.radius_top() > 0.0
                        && q.pos[0] >= 37.0 * sm.k
                        && q.pos[1] < sm.title_h));
                }
            }
        }
    }

    /// #90 对比度强制:低对比被推达标、已达标直通、0 关闭、方向正确
    #[test]
    fn contrast_enforcement() {
        // 深底深字(黑底 #111):推白
        let dark_fg = enforce_contrast([17, 17, 17], [10, 10, 10], 0.6);
        let lum = relative_luminance(dark_fg);
        let ratio = (lum.max(relative_luminance([10, 10, 10])) + 0.05)
            / (lum.min(relative_luminance([10, 10, 10])) + 0.05);
        assert!(ratio >= 12.0, "深底深字推白后 ratio={ratio}");
        // 白底白字(245 vs 250 真低对比):推黑
        let light_fg = enforce_contrast([245, 245, 245], [250, 250, 250], 0.6);
        assert!(relative_luminance(light_fg) < 0.5, "白底白字推黑");
        // 已达标:直通
        assert_eq!(
            enforce_contrast([255, 255, 255], [0, 0, 0], 0.6),
            [255, 255, 255]
        );
        // 0 关闭
        assert_eq!(
            enforce_contrast([17, 17, 17], [10, 10, 10], 0.0),
            [17, 17, 17]
        );
    }

    #[test]
    fn instance_layout_is_pod_32() {
        assert_eq!(std::mem::size_of::<CellInstance>(), 32);
        assert_eq!(std::mem::offset_of!(CellInstance, pos), 0);
        assert_eq!(std::mem::offset_of!(CellInstance, size), 8);
        assert_eq!(std::mem::offset_of!(CellInstance, uv_origin), 16);
        assert_eq!(std::mem::offset_of!(CellInstance, uv_size), 20);
        assert_eq!(std::mem::offset_of!(CellInstance, fg), 24);
        assert_eq!(std::mem::offset_of!(CellInstance, bg), 28);
    }

    #[test]
    fn row_string_maps_unicode_characters_once_and_keeps_end_boundary() {
        let mut surface =
            mica_core::surface::Surface::new(mica_core::surface::ScreenSize::new(28, 2));
        surface.feed("你😀 C:/src/文件.rs".as_bytes());
        let (text, columns) = row_string(surface.grid(), 0);
        assert!(text.starts_with("你😀 C:/src/文件.rs"), "{text:?}");
        assert_eq!(columns.len(), text.chars().count() + 1);
        assert_eq!(&columns[..5], &[0, 2, 4, 5, 6]);
        assert_eq!(columns.last(), Some(&28));
    }

    #[test]
    fn row_fold_uses_real_columns_after_deleting_half_a_wide_cell() {
        use mica_core::surface::{ScreenSize, Surface};
        let mut s = Surface::new(ScreenSize::new(10, 2));
        // DCH operates on cells and can leave a spacer without its wide lead.
        s.feed("你a\r\x1b[P".as_bytes());
        let (_, _, grid) = s.grid_dims();
        assert!(
            grid[Line(0)][Column(0)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );
        assert_eq!(grid[Line(0)][Column(1)].c, 'a');
        let (hay, spans) = row_fold(grid, 0);
        assert_eq!(find_row_matches(&hay, &spans, &['a']), vec![(1, 1)]);
    }

    #[test]
    fn row_fold_matches_all_greek_sigma_forms() {
        use mica_core::surface::{ScreenSize, Surface};
        for text in ["ΟΣ", "οσ", "ος"] {
            let mut s = Surface::new(ScreenSize::new(10, 2));
            s.feed(text.as_bytes());
            let (_, _, grid) = s.grid_dims();
            let (hay, spans) = row_fold(grid, 0);
            for query in ["ΟΣ", "οσ", "ος"] {
                let needle = fold_search(query);
                assert_eq!(
                    find_row_matches(&hay, &spans, &needle),
                    vec![(0, 2)],
                    "text={text:?}, query={query:?}"
                );
            }
        }
    }

    /// #57 搜索列映射:真 parser 喂出的 WIDE_CHAR/SPACER 标志下,
    /// 命中的列号/列宽必须按屏幕列计(旧实现字节偏移当列、字符数当宽,
    /// CJK/emoji 双错位)。喂真实 VT 序列,不手搓 cell。
    #[test]
    fn row_fold_columns_cjk_emoji_ascii() {
        use mica_core::surface::{ScreenSize, Surface};
        let mut s = Surface::new(ScreenSize::new(20, 2));
        s.feed("AB你c🙂\r\n".as_bytes());
        let (_, _, grid) = s.grid_dims();
        let (hay, spans) = row_fold(grid, 0);
        // 续格不产出字符:AB你c🙂 = 5 字符,你/🙂 各占 2 列;行尾空白格
        // 照常入列(与旧 row_string 一致——查询含空格也应命中)
        assert_eq!(&hay[..5], &['a', 'b', '你', 'c', '🙂']);
        assert_eq!(hay.len(), 18, "5 字符占 7 列 + 13 空白列 = 18 字符");
        assert_eq!(&spans[..5], &[(0, 1), (1, 1), (2, 2), (4, 1), (5, 2)]);
        assert_eq!(
            &spans[5..],
            &(7..20).map(|c| (c, 1)).collect::<Vec<_>>()[..],
            "🙂 后空白格逐列 7..20"
        );
        let n = fold_search;
        // ASCII:与旧实现的字节偏移语义一致(回归保护)
        assert_eq!(find_row_matches(&hay, &spans, &n("ab")), vec![(0, 2)]);
        // 宽字符命中:你 = 2 列
        assert_eq!(find_row_matches(&hay, &spans, &n("你")), vec![(2, 2)]);
        // 跨宽字符:你c = 3 列(旧实现报列 6/宽 2)
        assert_eq!(find_row_matches(&hay, &spans, &n("你c")), vec![(2, 3)]);
        // emoji 后继字符:列 4(旧实现字节偏移把 c 推到 3 之后)
        assert_eq!(find_row_matches(&hay, &spans, &n("c")), vec![(4, 1)]);
        assert_eq!(find_row_matches(&hay, &spans, &n("🙂")), vec![(5, 2)]);
        // 大小写不敏感
        assert_eq!(find_row_matches(&hay, &spans, &n("AB")), vec![(0, 2)]);
        // 无命中
        assert!(find_row_matches(&hay, &spans, &n("z")).is_empty());
    }

    /// #57 变长折叠:İ(U+0130)逐字小写化出 2 字符且共享源格 span——
    /// 其后 ASCII 的列号不受影响(旧整串 to_lowercase 后字节偏移全错)。
    #[test]
    fn row_fold_expanding_case_keeps_columns() {
        use mica_core::surface::{ScreenSize, Surface};
        let mut s = Surface::new(ScreenSize::new(10, 2));
        s.feed("İAB\r\n".as_bytes());
        let (_, _, grid) = s.grid_dims();
        let (hay, spans) = row_fold(grid, 0);
        assert_eq!(&hay[..4], &['i', '\u{307}', 'a', 'b'], "İ 折叠成 i+U+0307");
        assert_eq!(hay.len(), 11, "折叠 4 字符占 3 列 + 7 空白列");
        assert_eq!(&spans[..4], &[(0, 1), (0, 1), (1, 1), (2, 1)]);
        let n = fold_search;
        // 旧实现:hay="i̇AB"(a 在字节 3)→ 报列 3;正解列 1
        assert_eq!(find_row_matches(&hay, &spans, &n("ab")), vec![(1, 2)]);
    }

    #[test]
    fn strip_exit_dot_octagon_and_colors() {
        let mut r = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        // 双标签:状态点属第二行,单标签整行隐藏
        let titles = vec![("a", true), ("b", false)];
        let palette = Palette::DEFAULT;
        let none_len = strip_quads_with_hint(
            &titles,
            &mut r,
            &metrics_8x16(),
            &palette,
            &StripMetrics::default(),
            Default::default(),
        )
        .len();
        let dot = strip_quads_with_hint(
            &titles,
            &mut r,
            &metrics_8x16(),
            &palette,
            &StripMetrics::default(),
            StripExtras {
                exit_dot: Some(ExitDot::Green),
                ..Default::default()
            },
        );
        assert_eq!(dot.len() - none_len, 1, "真圆 = 1 圆角 quad;None 不画");
        let q = &dot[none_len];
        assert_eq!(q.size, [7.0, 7.0]);
        assert!(!q.is_glyph());
        assert_eq!(q.radius_top(), 3.5, "上圆角半径打包在 uv_origin 低 16 位");
        assert_eq!(q.radius_bot(), 3.5, "下圆角半径打包在 uv_origin 高 16 位");
        assert_eq!(
            q.bg_rgb(),
            [
                palette.colors[2].r,
                palette.colors[2].g,
                palette.colors[2].b
            ],
            "绿点取调色板 slot 2(经 bg.rgb 渲染)"
        );
    }

    #[test]
    fn strip_pane_zoomed_pill_renders_before_caption() {
        let mut r = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 6.0,
            glyph_h: 10.0,
            wide: |_| false,
        };
        let sm = StripMetrics::default();
        let m = metrics_8x16();
        let caption_x = 640.0;
        let titles = [("mica", true), ("build", false)];
        let plain = strip_quads_with_hint(
            &titles,
            &mut r,
            &m,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                ..Default::default()
            },
        );
        let zoomed = strip_quads_with_hint(
            &titles,
            &mut r,
            &m,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                pane_zoomed: true,
                ..Default::default()
            },
        );
        assert!(
            zoomed.len() > plain.len(),
            "pane_zoomed=true must emit ZOOMED pill + glyphs"
        );
        let pill = zoomed
            .iter()
            .find(|i| {
                i.is_rounded()
                    && i.pos[1] < sm.title_h
                    && i.pos[0] > sm.title_left + 100.0
                    && i.pos[0] + i.size[0] <= caption_x
            })
            .expect("ZOOMED rounded pill should sit in Row 1 left of caption");
        assert!(pill.size[0] > 20.0 && pill.size[1] > 10.0);
    }

    /// 均分填充契约:等宽、随可用宽放大、min 兜底;可用域到 "+" 左缘
    #[test]
    fn equal_tab_w_fills_and_clamps() {
        let sm = StripMetrics::default();
        assert_eq!(equal_tab_w(0, 400.0, &sm), sm.tab_min_w, "无标签 = min");
        assert_eq!(
            equal_tab_w(3, 40.0, &sm),
            sm.tab_min_w,
            "极窄可用 = min 兜底(溢出滚动接管)"
        );
        let body = 900.0 - sm.plus_w - 14.0 * sm.k - sm.tab_gap * 2.0;
        assert_eq!(equal_tab_w(2, 900.0, &sm), body / 2.0, "两标签均分");
    }

    #[test]
    fn close_icons_follow_row_padding_ratios() {
        for scale in [1.0, 1.5, 2.0] {
            for title_height in [24.0, 32.0, 64.0, 128.0] {
                let mut router = FakeRouter {
                    atlas_w: 128.0,
                    atlas_h: 128.0,
                    glyph_w: 32.0 * scale,
                    glyph_h: 32.0 * scale,
                    wide: |_| false,
                };
                let cfg = StripCfg {
                    title_h: title_height,
                    tab_h: title_height + 2.0,
                    hide_single: false,
                    ..Default::default()
                };
                let sm = StripMetrics::from_scale_cfg(scale, &cfg);
                let caption = 900.0 * scale;
                let out = strip_quads_with_hint(
                    &[("terminal", true)],
                    &mut router,
                    &metrics_8x16(),
                    &Palette::DEFAULT,
                    &sm,
                    StripExtras {
                        caption_x: Some(caption),
                        focus: 1.0,
                        hover: StripHover {
                            tab: Some(0),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                );
                assert!((sm.caption_w / sm.title_h - 1.125).abs() < 0.001);
                let controls = out
                    .iter()
                    .filter(|q| {
                        q.is_glyph()
                            && q.pos[0] >= caption
                            && q.pos[1] >= 0.0
                            && q.pos[1] + q.size[1] <= sm.title_h
                    })
                    .collect::<Vec<_>>();
                assert_eq!(controls.len(), 3);
                for q in controls {
                    let icon = q.size[0].max(q.size[1]);
                    assert!((icon / sm.title_h - 0.32).abs() < 0.001);
                    assert!((q.pos[1] - (sm.title_h - q.size[1]) * 0.5).abs() <= 0.5);
                }
                let x = tabs_x0(&sm);
                let pill_height = (sm.tab_h - 10.0 * scale).max(1.0);
                let close = out
                    .iter()
                    .find(|q| {
                        q.is_glyph() && q.pos[1] >= sm.title_h && q.pos[0] < x + sm.tab_close_w
                    })
                    .expect("hover close icon");
                assert!((close.size[0].max(close.size[1]) / pill_height - 0.34).abs() < 0.001);
            }
        }
    }

    #[test]
    fn badges_reserve_title_space_at_both_dpis_and_hover_states() {
        for scale in [1.0, 1.5] {
            for count in [1, 2, 6] {
                for hovered in [false, true] {
                    // 单行模式不再画标签徽标,徽标占位语义只在双行标签里
                    let mut sm = StripMetrics::from_scale(scale);
                    sm.hide_single = false;
                    let d = (6.0 * scale).round();
                    let gap = (6.0 * scale).round();
                    let mut router = FakeRouter {
                        atlas_w: 128.0,
                        atlas_h: 128.0,
                        glyph_w: 4.0 * scale,
                        glyph_h: 8.0 * scale,
                        wide: |_| false,
                    };
                    let titles_owned: Vec<String> =
                        (0..count).map(|_| "long title ".repeat(30)).collect();
                    let titles: Vec<(&str, bool)> = titles_owned
                        .iter()
                        .enumerate()
                        .map(|(i, t)| (t.as_str(), i == 0))
                        .collect();
                    let output = strip_quads_with_hint(
                        &titles,
                        &mut router,
                        &metrics_8x16(),
                        &Palette::DEFAULT,
                        &sm,
                        StripExtras {
                            tab_badges: vec![BadgeState::Attention],
                            tab_shortcuts: vec![Some("⌃⇧1".into()); count],
                            hover: StripHover {
                                tab: hovered.then_some(0),
                                ..Default::default()
                            },
                            caption_x: Some(900.0 * scale),
                            focus: 1.0,
                            ..Default::default()
                        },
                    );
                    let dots = output
                        .iter()
                        .filter(|q| {
                            !q.is_glyph()
                                && q.size == [d, d]
                                && q.radius_top() == d * 0.5
                                && q.radius_bot() == d * 0.5
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(dots.len(), 1, "scale={scale} tabs={count} hover={hovered}");
                    let dot = dots[0];
                    let left = dot.pos[0];
                    let end = left + d;
                    assert!(left >= tabs_x0(&sm) + sm.tab_close_w);
                    let glyphs = output
                        .iter()
                        .filter(|q| {
                            q.is_glyph()
                                && q.pos[1] < dot.pos[1] + d
                                && q.pos[1] + q.size[1] > dot.pos[1]
                        })
                        .collect::<Vec<_>>();
                    for glyph in &glyphs {
                        assert!(
                            glyph.pos[0] + glyph.size[0] <= left || glyph.pos[0] >= end,
                            "dot overlaps title/close/shortcut"
                        );
                    }
                    let next = glyphs
                        .iter()
                        .filter(|q| q.pos[0] >= end)
                        .map(|q| q.pos[0])
                        .min_by(f32::total_cmp)
                        .expect("title after badge");
                    assert!(next >= end + gap - 0.01);
                }
            }
        }
    }

    #[test]
    fn single_row_hides_tab_badge_aligns_title_left_and_keeps_multi_tab_badges() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for width in [180.0, 300.0, 620.0] {
                let mut sm = StripMetrics::from_scale(scale);
                sm.title_highlight = true;
                let d = (6.0 * scale).round();
                let h = (metrics_8x16().line_height + 6.0 * scale)
                    .min((sm.title_h - 6.0 * scale).max(0.0));
                let mut router = FakeRouter {
                    atlas_w: 128.0,
                    atlas_h: 128.0,
                    glyph_w: 4.0 * scale,
                    glyph_h: 8.0 * scale,
                    wide: |_| false,
                };
                let total_w = width * scale;
                let caption = total_w - 3.0 * sm.caption_w;
                let title = "a long terminal title ".repeat(5);
                let render = |router: &mut FakeRouter, sm: &StripMetrics| {
                    strip_quads_with_hint(
                        &[(&title, true)],
                        router,
                        &metrics_8x16(),
                        &Palette::DEFAULT,
                        sm,
                        StripExtras {
                            tab_badges: vec![BadgeState::Attention],
                            caption_x: Some(caption),
                            focus: 1.0,
                            ..Default::default()
                        },
                    )
                };
                let out = render(&mut router, &sm);
                // 1) 单行:没有任何徽标圆点(旧 single_badge 行为退役)
                assert!(
                    !out.iter()
                        .any(|q| !q.is_glyph() && q.size == [d, d] && q.radius_top() == d * 0.5),
                    "scale={scale} width={width}: single row must hide the tab badge"
                );
                let left = 37.0 * scale;
                let right = caption - 8.0 * scale;
                let has_room = right - left > 2.0 * 8.0 * scale + 40.0 * scale;
                // 2) 显式标题高亮胶囊保留
                if has_room {
                    assert!(
                        out.iter().any(|q| !q.is_glyph()
                            && (q.size[1] - h).abs() < 0.01
                            && (q.pos[1] - (sm.title_h - h) * 0.5).abs() < 0.01),
                        "scale={scale} width={width}: highlight capsule stays"
                    );
                }
                let xs: Vec<f32> = out
                    .iter()
                    .filter(|q| q.is_glyph() && q.pos[1] < sm.title_h && q.pos[0] < caption)
                    .map(|q| q.pos[0])
                    .collect();
                if has_room {
                    let first_x = xs.into_iter().fold(f32::INFINITY, f32::min);
                    assert!(
                        (first_x - (left + 8.0 * scale + 1.0)).abs() < 1.0,
                        "scale={scale} width={width}: single title starts on the left at {first_x}"
                    );
                }
                // 5) 多标签(双行)徽标不受单行默认影响
                let mut sm2 = StripMetrics::from_scale(scale);
                sm2.hide_single = false;
                let out = strip_quads_with_hint(
                    &[("one", true), ("two", false)],
                    &mut router,
                    &metrics_8x16(),
                    &Palette::DEFAULT,
                    &sm2,
                    StripExtras {
                        tab_badges: vec![BadgeState::Attention, BadgeState::Idle],
                        caption_x: Some(caption),
                        focus: 1.0,
                        ..Default::default()
                    },
                );
                assert!(
                    out.iter()
                        .any(|q| !q.is_glyph() && q.size == [d, d] && q.radius_top() == d * 0.5),
                    "scale={scale}: multi-tab badge dots survive"
                );
            }
        }
    }

    #[test]
    fn badge_color_uses_theme_semantics_and_minimum_contrast() {
        let mut palette = Palette::DEFAULT;
        palette.minimum_contrast = 0.6;
        for (state, index) in [
            (BadgeState::Idle, 2),
            (BadgeState::Running, 4),
            (BadgeState::Attention, 3),
        ] {
            let mut router = FakeRouter {
                atlas_w: 128.0,
                atlas_h: 128.0,
                glyph_w: 4.0,
                glyph_h: 8.0,
                wide: |_| false,
            };
            let output = strip_quads_with_hint(
                &[("title", true)],
                &mut router,
                &metrics_8x16(),
                &palette,
                &StripMetrics {
                    hide_single: false,
                    ..StripMetrics::default()
                },
                StripExtras {
                    tab_badges: vec![state],
                    caption_x: Some(900.0),
                    ..Default::default()
                },
            );
            let dot = output
                .iter()
                .find(|q| !q.is_glyph() && q.size == [6.0, 6.0] && q.radius_top() == 3.0)
                .expect("badge dot");
            let background = dot.fg_rgb();
            let expected = enforce_contrast(rgb3(palette.colors[index]), background, 0.6);
            let actual = dot.bg_rgb();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn equal_tabs_never_scroll_for_rounding_noise_and_reclamp_after_resize() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let sm = StripMetrics::from_scale(scale);
            for n in 1..=16 {
                for width in (300..3000).step_by(7).map(|v| v as f32) {
                    let minimum = tabs_x0(&sm) + n as f32 * (sm.tab_min_w + sm.tab_gap);
                    if minimum <= tabs_right(width, &sm) {
                        assert_eq!(
                            tab_scroll_max(n, width, &sm),
                            0,
                            "n={n} width={width} scale={scale}"
                        );
                        assert_eq!(tab_follow_scroll(n, n - 1, 8, width, &sm), 0);
                    }
                }
            }
            let end = tabs_x0(&sm) + 5.0 * sm.tab_min_w + 4.0 * sm.tab_gap;
            let just_fits = end + sm.plus_w + 8.0 * sm.k;
            assert_eq!(tab_scroll_max(5, just_fits, &sm), 0);
            assert_eq!(tab_scroll_max(5, just_fits - 0.4, &sm), 0);
            let width = 600.0 * scale;
            let max = tab_scroll_max(20, width, &sm);
            assert!(max > 0);
            let last = tab_follow_scroll(20, 19, 0, width, &sm);
            assert!(last > 0 && last <= max);
            assert_eq!(tab_follow_scroll(20, 0, last, width, &sm), 0);
            assert_eq!(tab_follow_scroll(20, 19, last, 4000.0 * scale, &sm), 0);
        }
    }

    #[test]
    fn fitting_tabs_discard_a_stale_scroll_offset() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics::default();
        let titles_owned: Vec<String> = (0..5).map(|i| format!("tab-{i}")).collect();
        let titles: Vec<(&str, bool)> = titles_owned
            .iter()
            .enumerate()
            .map(|(i, t)| (t.as_str(), i == 3))
            .collect();
        let mut extras = StripExtras {
            caption_x: Some(1400.0),
            focus: 1.0,
            ..Default::default()
        };
        let normal = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            extras.clone(),
        );
        extras.layout.tab_scroll = 1;
        let shifted = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            extras,
        );
        assert!(
            normal == shifted,
            "fitting tabs must fill the same rail even after scrolling a narrower window"
        );
    }

    #[test]
    fn folder_and_visible_title_share_an_optical_center() {
        for scale in [1.0, 1.5, 2.0] {
            let mut router = FakeRouter {
                atlas_w: 64.0,
                atlas_h: 64.0,
                glyph_w: 4.0 * scale,
                glyph_h: 8.0 * scale,
                wide: |_| false,
            };
            let sm = StripMetrics::from_scale(scale);
            let p = Palette::DEFAULT;
            let out = strip_quads_with_hint(
                &[("Folder", true)],
                &mut router,
                &metrics_8x16(),
                &p,
                &sm,
                StripExtras {
                    caption_x: Some(600.0),
                    focus: 1.0,
                    ..Default::default()
                },
            );
            let ink = out
                .iter()
                .filter(|q| q.is_glyph() && q.pos[0] < 400.0 && q.pos[1] < sm.title_h)
                .collect::<Vec<_>>();
            let top = ink.iter().map(|q| q.pos[1]).fold(f32::INFINITY, f32::min);
            let bottom = ink
                .iter()
                .map(|q| q.pos[1] + q.size[1])
                .fold(f32::NEG_INFINITY, f32::max);
            let blue = rgb3(p.colors[4]);
            let icon = out
                .iter()
                .filter(|q| !q.is_glyph() && q.bg_rgb() == blue)
                .collect::<Vec<_>>();
            let icon_top = icon.iter().map(|q| q.pos[1]).fold(f32::INFINITY, f32::min);
            let icon_bottom = icon
                .iter()
                .map(|q| q.pos[1] + q.size[1])
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(
                ((top + bottom) - (icon_top + icon_bottom)).abs() <= 1.0,
                "scale={scale} title={top}..{bottom} icon={icon_top}..{icon_bottom}"
            );
        }
    }

    #[test]
    fn compact_tabs_clip_at_the_visible_rail_edge() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics::default();
        let width = 240.0;
        let titles_owned: Vec<String> = (0..5).map(|_| "很长的窗口标题".repeat(6)).collect();
        let out = strip_quads_with_hint(
            &titles_owned
                .iter()
                .enumerate()
                .map(|(i, t)| (t.as_str(), i == 0))
                .collect::<Vec<_>>(),
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(width - 3.0 * sm.caption_w),
                focus: 1.0,
                ..Default::default()
            },
        );
        let right = tabs_right(width, &sm);
        for q in out
            .iter()
            .filter(|q| q.is_glyph() && q.pos[1] >= sm.title_h && q.pos[0] < right - sm.arrow_w)
        {
            assert!(q.pos[0] >= tabs_x0(&sm));
            assert!(q.pos[0] + q.size[0] <= right + 1.0);
        }
    }

    #[test]
    fn compact_chrome_has_shared_rail_and_inset_capsule() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics::default();
        let out = strip_quads_with_hint(
            &[("one", true), ("two", false)],
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(400.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        assert!(
            out.iter().any(|q| q.size[0] > 300.0
                && q.radius_top() > 0.0
                && q.radius_bot() == q.radius_top()),
            "all tabs share a rounded rail"
        );
        let w = tab_w_now(2, 400.0 + 3.0 * sm.caption_w, &sm);
        assert!(
            out.iter().any(|q| q.size[0] == w
                && q.size[1] < sm.tab_h
                && q.radius_top() > 0.0
                && q.radius_bot() == q.radius_top()),
            "active capsule is inset with four rounded corners"
        );
    }

    #[test]
    fn strip_two_tabs_active_block_and_close() {
        let mut r = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let titles = vec![("a", false), ("b", true)];
        let out = strip_quads_with_hint(
            &titles,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &StripMetrics::default(),
            StripExtras {
                caption_x: Some(400.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        let sm = StripMetrics::default();
        let want_w = equal_tab_w(2, 400.0 + 3.0 * sm.caption_w, &sm);
        assert!(
            out.iter().any(|q| q.size[0] == want_w
                && q.pos[1] > sm.title_h
                && q.size[1] < sm.tab_h
                && q.radius_top() > 0.0
                && q.radius_bot() == q.radius_top()),
            "inset active capsule"
        );
        let want_bar = to_color(mix(rgb3(Palette::DEFAULT.bg), [0; 3], sm.bar_wash));
        assert!(
            out.iter().any(|q| !q.is_glyph()
                && q.size == [400.0 + 3.0 * sm.caption_w, sm.h]
                && q.bg == want_bar),
            "聚焦条底 = 终端背景按 bar_wash 加深"
        );
        // 关闭钮字形(E8BB)在:active 恒显(第二行)
        assert!(
            out.iter().any(|q| q.is_glyph() && q.pos[1] >= sm.title_h),
            "× 字形存在(第二行)"
        );
    }

    /// 单标签 = 第二行整行隐藏(上游 hasTabBar 同款):无标签块、无 "+",
    /// 条高只余标题行
    #[test]
    fn strip_single_tab_hides_tab_row() {
        let mut r = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let one = vec![("solo", true)];
        let out = strip_quads_with_hint(
            &one,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &StripMetrics {
                hide_single: true,
                ..StripMetrics::default()
            },
            StripExtras {
                caption_x: Some(400.0),
                focus: 1.0,
                tab_colors: vec![Some([1, 2, 3])],
                ..Default::default()
            },
        );
        let sm = StripMetrics {
            hide_single: true,
            ..StripMetrics::default()
        };
        // 条底只到标题行底
        assert!(
            out.iter()
                .any(|q| !q.is_glyph() && q.size == [400.0 + 3.0 * sm.caption_w, sm.title_h]),
            "单标签:条高 = 标题行"
        );
        assert!(
            !out.iter()
                .any(|q| q.radius_top() > 0.0 && q.size[1] > 1.0 && q.pos[1] >= sm.title_h),
            "隐藏的第二行没有标签块；第一行允许标题高亮"
        );
        assert!(
            out.iter().any(|q| q.is_glyph() && q.pos[1] < sm.title_h),
            "标题字形在第一行"
        );
        assert!(
            !out.iter().any(|q| q.is_glyph() && q.pos[1] >= sm.title_h),
            "第二行无任何字形(隐藏)"
        );
        assert!(!out.iter().any(|q| q.bg == to_color([1, 2, 3])));
        let preview = strip_quads_with_hint(
            &one,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(400.0),
                drop_slot: Some(1),
                focus: 1.0,
                ..Default::default()
            },
        );
        assert!(
            preview.iter().any(|q| !q.is_glyph()
                && q.pos[1] == sm.title_h
                && q.size == [3.0 * sm.k, sm.h - sm.title_h]),
            "external drag exposes the insertion marker even for a single tab"
        );
        // 显式双行(strip-hide-single-tab = false):单标签也画第二行
        let sm_dual = StripMetrics {
            hide_single: false,
            ..StripMetrics::default()
        };
        let out = strip_quads_with_hint(
            &one,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm_dual,
            StripExtras {
                caption_x: Some(400.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        assert!(
            out.iter().any(|q| q.is_glyph() && q.pos[1] >= sm.title_h),
            "显式双行:单标签第二行照常"
        );
        // 配置默认经 from_scale_cfg 流入:单标签即单行
        assert!(StripMetrics::from_scale(1.0).hide_single);
    }

    #[test]
    fn tab_accent_uses_narrow_tab_geometry_and_drag_position() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics {
            wide: false,
            ..StripMetrics::default()
        };
        let accent = [0x12, 0x34, 0x56];
        let quads = strip_quads_with_hint(
            &[("one", true), ("two", false)],
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(400.0),
                focus: 1.0,
                tab_colors: vec![Some(accent), None],
                drag: Some((0, 1, 150.0)),
                ..Default::default()
            },
        );
        let rule = quads.iter().find(|q| q.bg == to_color(accent)).unwrap();
        assert_eq!(rule.pos, [150.0, sm.title_h + 2.0]);
        assert_eq!(rule.size, [sm.tab_min_w, 2.0]);
        assert!(!rule.is_glyph());
    }

    #[test]
    fn block_cursor_uses_configured_colors_for_background_and_glyph() {
        let mut s = Surface::new(mica_core::surface::ScreenSize::new(4, 1));
        s.feed(b"AB\x1b[1;1H");
        let mut r = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let palette =
            mica_core::config::settings::resolve("cursor-color = #aabbcc\ncursor-text = #123456")
                .unwrap()
                .palette;
        let insts = build_instances(
            &s,
            &mut r,
            &metrics_8x16(),
            &palette,
            None,
            0,
            Some(CursorShape::Block),
        );
        // RLE: 2 bg quads (col 0 block cursor + cols 1..4 default bg) + 2 glyph quads ('A', 'B')
        assert_eq!(insts.len(), 4);
        let bg_a = insts[0];
        let glyph_a = insts[2];
        assert_eq!(glyph_a.fg, bg_a.fg, "块光标下字形前景色必须与背景段一致");
        assert_eq!(glyph_a.bg, bg_a.bg, "块光标下字形背景色必须与背景段一致");
        assert_eq!(glyph_a.fg, to_color([0x12, 0x34, 0x56]));
        assert_eq!(glyph_a.bg, to_color([0xaa, 0xbb, 0xcc]));
    }

    #[test]
    fn sgr_faint_conceal_and_strikeout_reach_the_frame() {
        let mut surface = Surface::new(mica_core::surface::ScreenSize::new(5, 1));
        surface.feed(b"\x1b[38;2;200;140;80;48;2;40;20;10;2mA\x1b[7mB\x1b[0;8;4;9mC\x1b[0;9mD");
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let insts = build_instances(
            &surface,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            None,
            0,
            None,
        );
        let faint = to_color([120, 80, 45]);
        let bg = to_color([40, 20, 10]);
        assert_eq!((insts[0].fg, insts[0].bg), (faint, bg));
        assert_eq!((insts[1].fg, insts[1].bg), (bg, faint));
        assert_eq!(insts[2].fg_rgb(), insts[2].bg_rgb());
        // cols 2..5 share default terminal bg and RLE-merge into insts[2]
        assert!(!insts[3..].iter().any(|q| q.pos[0] == 16.0));
        let strike = insts.last().unwrap();
        assert_eq!(strike.pos, [24.0, 8.0]);
        assert_eq!(strike.size, [8.0, 1.0]);
        assert!(!strike.is_glyph());
        let p = Palette {
            faint_opacity: 0.0,
            minimum_contrast: 1.0,
            ..Palette::DEFAULT
        };
        let cell = &surface.grid()[Line(0)][Column(1)];
        let (fg, bg) = cell_colors(cell, false, &p);
        assert_eq!(fg, bg, "minimum contrast must preserve fully faint text");
    }

    #[test]
    fn block_cursor_remains_visible_on_inverted_cell_with_matching_background() {
        let mut surface = Surface::new(mica_core::surface::ScreenSize::new(2, 1));
        surface.feed(b"\x1b[7mA\r");
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let palette = Palette::DEFAULT;
        let insts = build_instances(
            &surface,
            &mut router,
            &metrics_8x16(),
            &palette,
            None,
            0,
            Some(CursorShape::Block),
        );
        assert_eq!(insts[0].bg, to_color(rgb3(palette.bg)));
        assert_eq!(insts[2].fg, to_color(rgb3(palette.fg)));
    }

    #[test]
    fn close_tab_geometry_interpolates_from_pre_close_to_final() {
        let sm = StripMetrics::from_scale(1.0);
        let area_w = 1000.0;
        let n = 2;
        let prev_w = tab_w_now(n + 1, area_w, &sm);
        let final_w = tab_w_now(n, area_w, &sm);
        assert!(final_w > prev_w);

        let (wc0, wr0, g0) = close_tab_geometry(n, area_w, &sm, 0.0);
        assert!((wc0 - prev_w).abs() < 1e-3);
        assert!((wr0 - prev_w).abs() < 1e-3);
        assert!((g0 - sm.tab_gap).abs() < 1e-3);

        let (wc_mid, wr_mid, g_mid) = close_tab_geometry(n, area_w, &sm, 0.5);
        assert!((wc_mid - prev_w * 0.5).abs() < 1e-3);
        assert!((wr_mid - (prev_w + final_w) * 0.5).abs() < 1e-3);
        assert!((g_mid - sm.tab_gap * 0.5).abs() < 1e-3);

        let (wc1, wr1, g1) = close_tab_geometry(n, area_w, &sm, 1.0);
        assert!(wc1.abs() < 1e-3);
        assert!((wr1 - final_w).abs() < 1e-3);
        assert!(g1.abs() < 1e-3);
    }

    #[test]
    fn close_tab_quads_collapse_slot_and_converge_to_static() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics::from_scale(1.0);
        let caption_x = 800.0;
        let strip_w = caption_x + 3.0 * sm.caption_w;
        let titles = [("alpha", false), ("beta", true)];
        let prev_w = tab_w_now(3, strip_w, &sm);
        let final_w = tab_w_now(2, strip_w, &sm);

        let at_start = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                close_tab: Some((1, 0.0)),
                ..Default::default()
            },
        );
        let want_x0 = tabs_x0(&sm) + 2.0 * (prev_w + sm.tab_gap);
        assert!(
            at_start.iter().any(|q| (q.pos[0] - want_x0).abs() < 0.01
                && (q.size[0] - prev_w).abs() < 0.01
                && q.pos[1] >= sm.title_h),
            "p=0 时右侧残留标签停在关闭前槽位 ({want_x0}, w={prev_w})"
        );

        let at_mid = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                close_tab: Some((1, 0.5)),
                ..Default::default()
            },
        );
        let (wc, wr, cg) = close_tab_geometry(2, strip_w, &sm, 0.5);
        let mid_x0 = tabs_x0(&sm) + (wr + sm.tab_gap) + (wc + cg);
        assert!(
            at_mid.iter().any(|q| (q.pos[0] - mid_x0).abs() < 0.01
                && (q.size[0] - wr).abs() < 0.01
                && q.pos[1] >= sm.title_h),
            "p=0.5 时右侧残留标签平滑向终态收缩"
        );
        assert!(wr > prev_w && wr < final_w);

        let at_end = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                close_tab: Some((1, 1.0)),
                ..Default::default()
            },
        );
        let static_end = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                close_tab: None,
                ..Default::default()
            },
        );
        assert_eq!(at_end, static_end, "p=1.0 必须与静态终态完全一致");
    }

    #[test]
    fn close_tab_two_to_one_collapses_second_row_height_and_clips_quads() {
        let mut router = FakeRouter {
            atlas_w: 64.0,
            atlas_h: 64.0,
            glyph_w: 4.0,
            glyph_h: 8.0,
            wide: |_| false,
        };
        let sm = StripMetrics {
            hide_single: true,
            ..StripMetrics::from_scale(1.0)
        };
        let titles = [("solo", true)];
        let mid = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(600.0),
                focus: 1.0,
                close_tab: Some((1, 0.5)),
                ..Default::default()
            },
        );
        let expected_h = sm.title_h + (sm.h - sm.title_h) * 0.5;
        assert!((mid[0].size[1] - expected_h).abs() < 0.01);
        for q in &mid {
            if q.size[1] > 0.0 {
                assert!(
                    q.pos[1] + q.size[1] <= expected_h + 0.01,
                    "2→1 收起期间图元不得越过 eff_h={expected_h}, 得 y={} h={}",
                    q.pos[1],
                    q.size[1]
                );
            }
        }
        assert!(
            mid.iter()
                .any(|q| q.size[1] > 0.0 && q.pos[1] >= sm.title_h),
            "2→1 中途第二行仍保留被裁切后的可见内容"
        );

        let end = strip_quads_with_hint(
            &titles,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(600.0),
                focus: 1.0,
                close_tab: Some((1, 1.0)),
                ..Default::default()
            },
        );
        assert!((end[0].size[1] - sm.title_h).abs() < 0.01);
        assert!(
            !end.iter()
                .any(|q| q.size[1] > 0.0 && q.pos[1] >= sm.title_h),
            "p=1.0 时第二行完全收起"
        );
    }

    #[test]
    fn non_ligature_run_calls_route_run_once_instead_of_quadratically() {
        struct CountingRouter {
            run_calls: usize,
            char_calls: usize,
        }
        impl GlyphRouter for CountingRouter {
            fn route_run(
                &mut self,
                _chars: &[char],
                _style: GlyphStyle,
            ) -> Option<Vec<crate::font::router::ClusterLayout>> {
                self.run_calls += 1;
                None
            }
            fn route(&mut self, _ch: char, _style: GlyphStyle) -> GlyphInfo {
                self.char_calls += 1;
                GlyphInfo {
                    uv: [1.0, 1.0, 8.0, 12.0],
                    size_px: [8.0, 12.0],
                    offset_px: [0.0, 0.0],
                    color: false,
                }
            }
        }
        let mut s = Surface::new(mica_core::surface::ScreenSize::new(120, 1));
        // 100 chars with ligature trigger pairs so the shaping path is invoked
        s.feed(&b"->".repeat(50));
        let mut r = CountingRouter {
            run_calls: 0,
            char_calls: 0,
        };
        let insts = build_instances(
            &s,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            None,
            0,
            None,
        );
        assert_eq!(
            r.run_calls, 1,
            "100-char run returning None must call route_run once, not 99 times"
        );
        assert_eq!(r.char_calls, 100);
        // RLE collapses all 120 uniform background cells into 1 quad
        assert_eq!(insts.len(), 1 + 100);
    }

    #[test]
    fn plain_alphanumeric_runs_skip_ligature_shaping() {
        struct CountingRouter {
            run_calls: usize,
            char_calls: usize,
        }
        impl GlyphRouter for CountingRouter {
            fn route_run(
                &mut self,
                _chars: &[char],
                _style: GlyphStyle,
            ) -> Option<Vec<crate::font::router::ClusterLayout>> {
                self.run_calls += 1;
                None
            }
            fn route(&mut self, _ch: char, _style: GlyphStyle) -> GlyphInfo {
                self.char_calls += 1;
                GlyphInfo {
                    uv: [1.0, 1.0, 8.0, 12.0],
                    size_px: [8.0, 12.0],
                    offset_px: [0.0, 0.0],
                    color: false,
                }
            }
        }
        let mut s = Surface::new(mica_core::surface::ScreenSize::new(120, 1));
        s.feed(b"2026-12-06T01:23:45Z INFO request id=0042 latency=120us status=ok");
        let mut r = CountingRouter {
            run_calls: 0,
            char_calls: 0,
        };
        let _ = build_instances(
            &s,
            &mut r,
            &metrics_8x16(),
            &Palette::DEFAULT,
            None,
            0,
            None,
        );
        assert_eq!(
            r.run_calls, 0,
            "plain log text with single isolated symbols must skip shaping completely"
        );
        assert!(r.char_calls > 50);
    }

    #[test]
    fn rle_merges_uniform_background_and_splits_at_color_boundaries() {
        let mut s = Surface::new(mica_core::surface::ScreenSize::new(20, 2));
        s.feed(b"plain uniform line\r\n");
        s.feed(b"AAA\x1b[41mBBBB\x1b[49mCCC");
        let mut router = FakeRouter {
            atlas_w: 256.0,
            atlas_h: 256.0,
            glyph_w: 8.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let mut rows = Vec::new();
        build_rows(
            &s,
            &mut router,
            &metrics_8x16(),
            &Palette::DEFAULT,
            None,
            0,
            None,
            &Damage::Full,
            &mut rows,
        );
        assert_eq!(rows[0].bg.len(), 1, "uniform row collapses to 1 bg quad");
        assert_eq!(rows[0].bg[0].pos[0], 0.0);
        assert_eq!(rows[0].bg[0].size[0], 20.0 * 8.0);
        assert_eq!(rows[1].bg.len(), 3, "default + red + default = 3 bg runs");
        assert_eq!((rows[1].bg[0].pos[0], rows[1].bg[0].size[0]), (0.0, 24.0));
        assert_eq!((rows[1].bg[1].pos[0], rows[1].bg[1].size[0]), (24.0, 32.0));
        assert_eq!((rows[1].bg[2].pos[0], rows[1].bg[2].size[0]), (56.0, 104.0));
    }

    #[test]
    fn command_palette_renders_centered_card_and_selected_row() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 16.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let rows = [
            PaletteRowView {
                category: "Action",
                title: "Toggle Pane Zoom",
                shortcut: Some("Ctrl+Shift+Enter"),
                selected: true,
            },
            PaletteRowView {
                category: "Session",
                title: "pwsh",
                shortcut: None,
                selected: false,
            },
        ];
        let view = PaletteOverlayView {
            query: "zoom",
            total_matches: 2,
            rows: &rows,
        };
        let quads = build_command_palette(
            1200.0,
            800.0,
            66.0,
            1.0,
            &Palette::DEFAULT,
            &mut router,
            &metrics,
            &view,
        );
        assert!(quads.len() > 20, "expected card, highlight, and glyphs");
        assert!(
            quads
                .iter()
                .any(|q| !q.is_glyph() && q.is_rounded() && q.size[0] >= 500.0),
            "expected centered rounded palette card"
        );
        for q in &quads {
            assert!(
                q.pos[0] >= 0.0 && q.pos[0] + q.size[0] <= 1200.0,
                "palette quad out of viewport x bounds: {q:?}"
            );
        }
    }

    #[test]
    fn strip_renders_domain_and_attention_pills_without_overlapping_title() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 16.0,
            wide: |_| false,
        };
        let mut hint = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 7.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let sm = StripMetrics::from_scale(1.0);
        let base = strip_quads(
            &[("pwsh", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        let with_pills = strip_quads(
            &[("pwsh", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                domain_label: Some("local · mux".into()),
                attention_count: 2,
                ..Default::default()
            },
        );
        assert!(
            with_pills.len() > base.len() + 10,
            "expected domain + attention pills and glyphs to be emitted"
        );
        let rounded_pills: Vec<_> = with_pills
            .iter()
            .filter(|q| {
                !q.is_glyph() && q.is_rounded() && q.pos[1] < sm.title_h && q.size[0] > 40.0
            })
            .collect();
        assert!(
            rounded_pills.len() >= 2,
            "expected both domain pill (left) and attention pill (right), got {rounded_pills:?}"
        );
    }

    /// Phase A 更新胶囊:紧贴 caption 左侧渲染,窗口标题省略号绝不重叠;
    /// `update_pill_rect` 与绘制几何单源(命中测试不漂移)。
    #[test]
    fn update_pill_renders_left_of_caption_without_overlapping_title() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 16.0,
            wide: |_| false,
        };
        let mut hint = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 7.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let sm = StripMetrics::from_scale(1.0);
        let caption_x = 860.0;
        let long_title = "Very Long Window Title That Would Normally Reach The Caption Buttons";
        let base = strip_quads(
            &[("pwsh", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                window_title: Some(long_title.into()),
                ..Default::default()
            },
        );
        let with_pill = strip_quads(
            &[("pwsh", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(caption_x),
                focus: 1.0,
                window_title: Some(long_title.into()),
                update_version: Some("1.6.0".into()),
                ..Default::default()
            },
        );
        assert!(
            with_pill.len() > base.len() + 8,
            "expected pill capsule + arrow/version glyphs"
        );
        // 定位胶囊框:第一行、rounded、非字形,且右缘 = caption_x - 8k
        let pill = with_pill
            .iter()
            .find(|q| {
                !q.is_glyph()
                    && q.is_rounded()
                    && q.pos[1] < sm.title_h
                    && (q.pos[0] + q.size[0] - (caption_x - 8.0)).abs() < 0.01
            })
            .expect("update pill quad hugging the caption edge");
        let (pill_x, pill_w) = (pill.pos[0], pill.size[0]);
        // 胶囊左邻 8k 呼吸缝内没有任何第一行字形;标题字形(含省略号)
        // 全部止于胶囊左缘——省略号截断以收缩后的 right 为界。
        for q in &with_pill {
            if !q.is_glyph() || q.pos[1] >= sm.title_h {
                continue;
            }
            if q.pos[0] < pill_x {
                // 标题字形(含省略号):止于胶囊左缘——截断以收缩后的 right 为界
                assert!(
                    q.pos[0] + q.size[0] <= pill_x + 0.01,
                    "title glyph at {} must not overlap pill at {pill_x}",
                    q.pos[0]
                );
            } else if q.pos[0] < caption_x {
                // 胶囊自身字形(caption 图标在 caption_x 之外,不在此列):
                // 完整落在胶囊框内
                assert!(
                    q.pos[0] + q.size[0] <= pill_x + pill_w + 0.01,
                    "pill glyph at {} escapes pill bounds [{pill_x}, {}]",
                    q.pos[0],
                    pill_x + pill_w
                );
            }
        }
        // 命中矩形与绘制几何一致:update_pill_rect 与实际胶囊框逐点相同
        let extras = StripExtras {
            caption_x: Some(caption_x),
            focus: 1.0,
            update_version: Some("1.6.0".into()),
            ..Default::default()
        };
        let rect = update_pill_rect(caption_x + 3.0 * sm.caption_w, &sm, &extras)
            .expect("rect present when update_version set");
        assert_eq!(
            (rect.0, rect.1, rect.2, rect.3),
            (pill_x, pill.pos[1], pill_w, pill.size[1])
        );
    }

    #[test]
    fn update_pill_rect_is_some_iff_version_present_and_fits() {
        let sm = StripMetrics::from_scale(1.0);
        let win_w = 968.0;
        let empty = StripExtras::default();
        assert_eq!(update_pill_rect(win_w, &sm, &empty), None);
        assert_eq!(
            update_pill_rect(
                win_w,
                &sm,
                &StripExtras {
                    update_version: Some(String::new()),
                    ..Default::default()
                }
            ),
            None,
            "empty version string renders nothing"
        );
        let extras = StripExtras {
            update_version: Some("v1.6.0".into()),
            ..Default::default()
        };
        let (x, y, w, h) = update_pill_rect(win_w, &sm, &extras).expect("rect for live version");
        // 界内 + 第一行内 + 紧贴 caption 链起点
        assert!(x >= 0.0 && x + w <= win_w);
        assert!(y >= 0.0 && y + h <= sm.title_h);
        let right = win_w - 3.0 * sm.caption_w - 8.0 * sm.k;
        assert!((x + w - right).abs() < 0.01);
        // 标签 = "↑ v1.6.0" 8 字符 × 7.5 + 2×8 padding = 76 逻辑 px
        assert_eq!(update_pill_label("1.6.0"), "\u{2191} v1.6.0");
        assert_eq!(
            update_pill_label("v2.0.0"),
            "\u{2191} v2.0.0",
            "重复 v 折叠"
        );
        assert_eq!(
            update_pill_label("V3.1.4-rc.2"),
            "\u{2191} v3.1.4-rc.2",
            "大写 V 折叠"
        );
        assert!((w - 76.0).abs() < 0.01);
        // 窄窗放不下:返回 None(标题区保底,同其它第一行胶囊守卫)
        let narrow = StripExtras {
            update_version: Some("1.6.0".into()),
            ..Default::default()
        };
        assert_eq!(
            update_pill_rect(3.0 * sm.caption_w + 90.0, &sm, &narrow),
            None
        );
    }

    #[test]
    fn slim_pane_header_emits_dot_title_and_optional_badge() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let quads = build_pane_header(
            10.0,
            66.0,
            400.0,
            22.0,
            1.0,
            &Palette::DEFAULT,
            &mut router,
            &metrics,
            &PaneHeaderView {
                title: "claude-code",
                badge: BadgeState::Attention,
                badge_text: Some("Waiting"),
                progress: Some(OscProgress {
                    state: OscProgressKind::Normal,
                    value: Some(68),
                }),
                focused: true,
            },
        );
        assert!(
            quads.len() > 10,
            "expected bar, dot, title, and badge glyphs"
        );
        assert!(
            quads
                .iter()
                .any(|q| !q.is_glyph() && q.is_rounded() && q.size[0] <= 8.0),
            "expected status dot"
        );
        for q in &quads {
            assert!(
                q.pos[0] >= 10.0 && q.pos[0] + q.size[0] <= 412.0,
                "pane header quad out of horizontal bounds: {q:?}"
            );
        }
    }

    #[test]
    fn strip_chrome_styles_preserve_geometry_and_tag_backdrop_bar() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 16.0,
            wide: |_| false,
        };
        let mut hint = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 7.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let mut make = |style: ChromeStyle| {
            let cfg = StripCfg {
                chrome_style: style,
                ..Default::default()
            };
            let sm = StripMetrics::from_scale_cfg(1.0, &cfg);
            strip_quads(
                &[("Tab A", true), ("Tab B", false)],
                &mut router,
                &mut hint,
                &metrics,
                &Palette::DEFAULT,
                &sm,
                StripExtras {
                    caption_x: Some(860.0),
                    focus: 1.0,
                    ..Default::default()
                },
            )
        };
        let flat = make(ChromeStyle::Flat);
        let tactile = make(ChromeStyle::Tactile);
        let neumorph = make(ChromeStyle::Neumorph);
        assert_ne!(
            flat[0].flags() & INST_FLAG_BACKDROP,
            0,
            "strip background bar must carry INST_FLAG_BACKDROP"
        );
        assert!(
            tactile.len() > flat.len(),
            "tactile style must emit additional recessed rail and specular edge quads"
        );
        assert!(
            neumorph.len() > flat.len(),
            "neumorph style must emit additional dual-shadow quads"
        );
    }

    #[test]
    fn tab_strip_emits_2px_osc94_progress_micro_bar() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 16.0,
            wide: |_| false,
        };
        let mut hint = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 7.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let sm = StripMetrics::from_scale(1.0);
        let base = strip_quads(
            &[("build", true), ("shell", false)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        let with_prog = strip_quads(
            &[("build", true), ("shell", false)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                tab_progress: vec![
                    Some(OscProgress {
                        state: OscProgressKind::Normal,
                        value: Some(60),
                    }),
                    None,
                ],
                ..Default::default()
            },
        );
        assert_eq!(
            with_prog.len(),
            base.len() + 1,
            "expected exactly one 2px rounded progress bar quad"
        );
        assert!(
            with_prog
                .iter()
                .any(|q| !q.is_glyph() && q.is_rounded() && (q.size[1] - 2.0).abs() < 0.01),
            "expected 2px height progress bar in Row 2 tab capsule"
        );
    }

    #[test]
    fn broadcast_pill_and_amber_warning_frame_render_cleanly() {
        let mut router = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 8.0,
            glyph_h: 14.0,
            wide: |_| false,
        };
        let mut hint = FakeRouter {
            atlas_w: 512.0,
            atlas_h: 512.0,
            glyph_w: 7.0,
            glyph_h: 12.0,
            wide: |_| false,
        };
        let metrics = metrics_8x16();
        let sm = StripMetrics::default();
        let base = strip_quads(
            &[("ssh-prod", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                ..Default::default()
            },
        );
        let with_broadcast = strip_quads(
            &[("ssh-prod", true)],
            &mut router,
            &mut hint,
            &metrics,
            &Palette::DEFAULT,
            &sm,
            StripExtras {
                caption_x: Some(860.0),
                focus: 1.0,
                broadcast_panes: 3,
                ..Default::default()
            },
        );
        assert!(
            with_broadcast.len() > base.len() + 10,
            "expected BROADCAST · 3 PANES capsule + dot + glyphs"
        );
        let amber_packed = CellInstance::pack_rgb([245, 158, 11]);
        assert!(
            with_broadcast
                .iter()
                .any(|q| !q.is_glyph() && q.is_rounded() && q.bg == amber_packed),
            "expected bright amber rounded warning capsule in Row 1"
        );

        let rects = [
            mica_core::layout::Rect::new(8.0, 40.0, 390.0, 500.0),
            mica_core::layout::Rect::new(402.0, 40.0, 390.0, 500.0),
        ];
        let frame = build_broadcast_frame(800.0, 600.0, 32.0, 1.0, &rects);
        assert_eq!(
            frame.len(),
            6,
            "4 perimeter edges + 2 per-pane accent bars expected"
        );
        assert!(
            frame.iter().take(4).all(|q| q.fg == amber_packed),
            "perimeter edges must use vivid amber"
        );
    }
}

/// M5c/T3(D34):渲染吞吐基准——build_rows 全管线路径(feed→damage→
/// 重建),无 GPU 依赖,CI 可跑。80×24×500 行回放,cells/s。
/// `#ignored` + `--release`:`cargo test -p mica-render bench -- --ignored --nocapture`。
/// 输出可被 CI 的 perf job 抓取:`BENCH cells_per_sec=<f64> frame_us=<f64>`。
/// 2026-10-12 重建:bbb71d2 标签栏重写误删本模块,perf job 抓零红(实证)。
#[cfg(test)]
mod bench {
    use super::*;
    use crate::font::router::{GlyphInfo, GlyphRouter};
    use mica_core::config::palette::Palette;
    use mica_core::surface::{Damage, ScreenSize, Surface};

    struct BenchRouter;
    impl GlyphRouter for BenchRouter {
        fn has_ligatures(&self) -> bool {
            false
        }
        fn route(&mut self, ch: char, _style: crate::font::GlyphStyle) -> GlyphInfo {
            GlyphInfo {
                // 4×8 定形:uv/尺寸稳定,图集无关(不测上传,测 CPU 组装)
                uv: [1.0, 1.0, 4.0, 8.0],
                size_px: [4.0, 8.0],
                offset_px: [1.0, 2.0],
                color: ch as u32 & 0xff == 1, // 极少彩色
            }
        }
    }

    #[test]
    #[ignore]
    fn bench_build_rows_throughput() {
        let mut s = Surface::new(ScreenSize::new(80, 24));
        // 混合负载:SGR/文本/CJK 交替,代表真实色彩输出
        let line = b"\x1b[32mhello world 0123456789 \x1b[m plain text here\r\n";
        let mut router = BenchRouter;
        let metrics = crate::font::metrics::FontMetrics {
            cell_width: 9.0,
            line_height: 19.0,
            ascent: 15.0,
            descent: 4.0,
        };
        let palette = Palette::DEFAULT;
        // 预喂 500 行(全量 damage 状态)
        for _ in 0..500 {
            s.feed(line);
        }
        let mut rows = Vec::new();
        let t0 = std::time::Instant::now();
        let mut total_cells = 0usize;
        let cols = s.grid().columns();
        for round in 0..3 {
            let damage = if round == 0 {
                Damage::Full
            } else {
                Damage::Lines(vec![round % 24])
            };
            build_rows(
                &s,
                &mut router,
                &metrics,
                &palette,
                None,
                0,
                None,
                &damage,
                &mut rows,
            );
            total_cells += rows.iter().map(|r| cols + r.glyphs.len()).sum::<usize>();
        }
        let elapsed = t0.elapsed();
        // 单帧(全量)基准
        let t1 = std::time::Instant::now();
        rows.clear();
        build_rows(
            &s,
            &mut router,
            &metrics,
            &palette,
            None,
            0,
            None,
            &Damage::Full,
            &mut rows,
        );
        let frame_us = t1.elapsed().as_secs_f64() * 1e6;
        let cells_per_sec = total_cells as f64 / elapsed.as_secs_f64();
        println!("BENCH cells_per_sec={cells_per_sec:.0} frame_us={frame_us:.0}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Round 2 ligature-enabled log screen benchmark"]
    fn bench_ligature_log_screen() {
        let mut s = Surface::new(ScreenSize::new(120, 40));
        for i in 0..40 {
            let line = if i % 8 == 0 {
                format!(
                    "\x1b[36mfn handle_{i:02}(x: usize) -> Result<bool> {{ x != 0 && x >= 10 => Ok(true) }}\x1b[0m\r\n"
                )
            } else {
                format!(
                    "\x1b[32m2026-12-06T01:23:{i:02}Z INFO mica_core::surface processed batch {i:04} bytes 4096 latency 120us status ok\x1b[0m\r\n"
                )
            };
            s.feed(line.as_bytes());
        }
        let mut router = crate::font::dwrite::DwriteRouter::new(
            12.0,
            &["JetBrains Mono", "Cascadia Code", "Consolas"],
        )
        .expect("dwrite router");
        router.enable_ligatures_for_test();
        let metrics = router.metrics();
        let palette = Palette::DEFAULT;
        let mut rows = Vec::new();
        let mut packed = Vec::new();
        // Warmup glyph cache
        for _ in 0..5 {
            build_rows(
                &s,
                &mut router,
                &metrics,
                &palette,
                None,
                0,
                None,
                &Damage::Full,
                &mut rows,
            );
            repack_into(&rows, &mut packed);
        }
        // Simulate scrolling live logs (4 new unique lines per frame + full redraw)
        let iters = 100usize;
        let t0 = std::time::Instant::now();
        for iter in 0..iters {
            let line = format!(
                "\x1b[32mINFO request id={iter:05} worker=04 latency=120us status=ok payload=4096\x1b[0m\r\n"
            );
            s.feed(line.as_bytes());
            build_rows(
                &s,
                &mut router,
                &metrics,
                &palette,
                None,
                0,
                None,
                &Damage::Full,
                &mut rows,
            );
            repack_into(&rows, &mut packed);
            std::hint::black_box(&packed);
        }
        let us_per_frame = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
        eprintln!(
            "BENCH_LIGATURE_LOG frame_us={us_per_frame:.1} insts={} ligatures={}",
            packed.len(),
            router.has_ligatures()
        );
    }

    #[test]
    #[ignore = "Round 2 10k-row scrollback search benchmark"]
    fn bench_search_10k_rows() {
        let mut s = Surface::new(ScreenSize::new(120, 40));
        for i in 0..10_000 {
            let line = if i % 500 == 0 {
                format!("2026-12-06 ERROR failed to connect upstream shard={i:05} retry=3\r\n")
            } else {
                format!("2026-12-06 INFO  request ok path=/api/v1/items/{i:05} ms=12\r\n")
            };
            s.feed(line.as_bytes());
        }
        let needle = fold_search("error");
        let (hist, rows, grid) = s.grid_dims();
        let iters = 20usize;
        let t0 = std::time::Instant::now();
        let mut hits = 0usize;
        let mut hay = Vec::with_capacity(grid.columns());
        let mut spans = Vec::with_capacity(grid.columns());
        let mut row_hits = Vec::new();
        for _ in 0..iters {
            hits = 0;
            for l in -(hist as i32)..rows as i32 {
                row_fold_into(grid, l, &mut hay, &mut spans);
                find_row_matches_into(&hay, &spans, &needle, &mut row_hits);
                hits += row_hits.len();
            }
            std::hint::black_box(hits);
        }
        let ms_per_scan = t0.elapsed().as_secs_f64() * 1e3 / iters as f64;
        eprintln!(
            "BENCH_SEARCH_10K scan_ms={ms_per_scan:.2} rows={} hits={hits}",
            hist + rows
        );
    }
}
