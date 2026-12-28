//! 三层合成(spec §5):内置默认 < 主题片段 < 用户 config。
//!
//! 错误哲学与解析器一致:收集而非中断,任何 parse/value 错误都让
//! `resolve` 返回 Err——调用方保旧配置继续跑,不让一行坏配置炸掉终端。

use alacritty_terminal::vte::ansi::Rgb;

use crate::config::palette::{Palette, parse_hex};
use crate::config::parse::{self, ParseError};
use crate::config::theme;
use crate::keymap::{self, KeyRemap, Keymap};
use crate::update::{UpdateChannel, UpdatePolicy};

pub use crate::config::defaults::{DEFAULT_FAMILIES, DEFAULT_FONT_SIZE_PT};

/// Top strip / tab bar chrome surface style (pure `wgpu`, exact geometry preserved).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChromeStyle {
    /// Crisp flat baseline (production default).
    #[default]
    Flat,
    /// Subtle recessed rail + 1px specular top highlight + soft bottom edge.
    Tactile,
    /// Soft dual-direction light/dark neumorphic extrusion on rail, active pill, and `+`.
    Neumorph,
}

/// Native OS window backdrop material (Windows 11 DWM `DWMWA_SYSTEMBACKDROP_TYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowBackdrop {
    /// Solid opaque surface (production default).
    #[default]
    None,
    /// Windows 11 Mica wallpaper-tinted backdrop (`DWMSBT_MAINWINDOW`).
    Mica,
    /// Windows 11 translucent frosted Acrylic backdrop (`DWMSBT_TRANSIENTWINDOW`).
    Acrylic,
}

/// 标签栏(双行条)外观全量可配(2026-10-12)。默认值 = 源码对标定档
/// 的观感;颜色键写 `auto`(或不写)= 从调色板推导。
/// 键集:`strip-font-family`(空=跟终端链)、`strip-font-size`、
/// `strip-title-height`、`strip-tab-height`、`strip-tab-min-width`、
/// `strip-tab-corner-radius`、`strip-wide-tabs`(Ghostty `gtk-wide-tabs`
/// 同义)、`strip-hide-single-tab`、`strip-bar-color`/`-active-tab-color`/
/// `-text-color`/`-dim-color`(auto|#rrggbb)、`strip-bar-wash`/
/// `-unfocused`(0..1,auto 条底的加深比例)、
/// `strip-animation-duration`/`-focus`(ms,0=关)。
#[derive(Debug, Clone, PartialEq)]
pub struct StripCfg {
    pub chrome_style: ChromeStyle,
    pub font_weight: u16,
    pub title_highlight: bool,
    pub title_highlight_color: Option<Rgb>,
    pub title_highlight_opacity: f32,
    pub title_highlight_radius: f32,
    pub font_family: Option<String>,
    pub font_size_pt: f32,
    pub title_h: f32,
    pub title_maximized_extra_h: f32,
    pub folder_icon_x: f32,
    pub title_left: f32,
    pub tab_h: f32,
    pub rail_top: f32,
    pub rail_vertical_trim: f32,
    pub pill_inset: f32,
    pub tabs_left: f32,
    pub tab_gap: f32,
    pub tab_pad: f32,
    pub tab_min_w: f32,
    pub tab_corner_r: f32,
    pub plus_w: f32,
    pub plus_btn_size: f32,
    pub plus_btn_r: f32,
    pub plus_icon_size: f32,
    pub shortcut_font_scale: f32,
    pub caption_width_ratio: f32,
    pub caption_icon_padding: f32,
    pub tab_close_width_ratio: f32,
    pub tab_close_icon_padding: f32,
    pub wide_tabs: bool,
    pub hide_single: bool,
    pub bar: Option<Rgb>,
    pub bar_wash: f32,
    pub bar_wash_unfocused: f32,
    pub active_tab_mix: f32,
    pub rail_mix: f32,
    pub hover_tab_mix: f32,
    pub tab_border_mix: f32,
    pub shortcut_hint_mix: f32,
    pub button_hover_mix: f32,
    pub active_tab: Option<Rgb>,
    pub text: Option<Rgb>,
    pub dim: Option<Rgb>,
    pub anim_ms: f32,
    /// `strip-animation-duration` 是否被显式写过:未显式配置
    /// `strip-new-tab-animation-duration` 时回退覆盖新增入场时长。
    pub anim_explicit: bool,
    pub new_tab_anim_ms: f32,
    pub new_tab_anim_explicit: bool,
    pub focus_ms: f32,
}

impl Default for StripCfg {
    fn default() -> Self {
        Settings::default().strip
    }
}

/// 合成产物:app 据此建 DwriteRouter 与 Palette,渲染与应答同源。
/// #80 右键行为
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseRightClick {
    None,
    Paste,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// 默认终端启动命令(Ghostty `command`):None 使用平台默认;
    /// 显式 profile 优先。仅影响之后新建的终端,不重启已有会话。
    pub command: Option<String>,
    /// Initial grid size in cells, used when creating a window.
    pub window_width: u16,
    pub window_height: u16,
    /// Exact initial outer window dimensions in physical pixels, overriding cells.
    pub window_size_pixels: Option<(u16, u16)>,
    /// Symmetric content padding in logical pixels (scaled with DPI).
    pub window_padding_x: f32,
    pub window_padding_y: f32,
    pub unfocused_split_opacity: f32,
    /// Quick Terminal height as a percentage of monitor height (creation only).
    pub quick_terminal_height: u8,
    /// 回退链按序;重复 `font-family` 追加(D9 链语义)
    pub font_families: Vec<String>,
    pub font_size_pt: f32,
    pub palette: Palette,
    pub theme_name: Option<String>,
    /// 键位表(D15):默认 WT 兼容,`keybind` 键覆盖。
    pub keymap: Keymap,
    /// #79 修饰键重映射(`key-remap = ctrl=super`,可多条):encode 前
    /// 转换发给 pty 的修饰;keymap 动作判定不受影响。apply 是 swap 运算,
    /// 同一源位只允许声明一条:重复/对偶声明互相抵消,同源异目标构成
    /// 循环——均报值错误,不再静默失效
    pub key_remap: Vec<KeyRemap>,
    /// 光标闪烁(D20):默认不闪,`cursor-blink = true` 开 500ms 定时器。
    pub cursor_blink: bool,
    /// Quick Terminal 全局热键(M3b,默认 Win+`;禁用写 `none`)。
    pub quick_terminal_key: Option<String>,
    /// 打字藏鼠标(Ghostty mouse-hide-while-typing,默认 true)。
    pub mouse_hide_while_typing: bool,
    /// #90 最小对比度(0..1,默认 0 不启用):fg/bg 相对亮度对比低于
    /// 阈值时提亮/加深前景至达标(Ghostty 同名语义)
    pub minimum_contrast: f32,
    /// #89 启动窗口位置 "x,y"(客户区像素,屏幕坐标系);None = 光标屏
    /// 锚定(默认)。负坐标合法(副屏在左侧)
    pub window_position: Option<(i32, i32)>,
    /// #77 背景图绝对路径(None = 无图;受 background-opacity 的图向
    /// 部分影响,首版 cover 平铺)
    pub background_image: Option<String>,
    /// #78 窗口透明度(0.05..=1.0,默认 1.0 不透明):整窗 LWA_ALPHA;
    /// toggle_background_opacity 在 1.0 与此值间切换
    pub background_opacity: f32,
    /// 原生 Win11 DWM 窗口材质(`none` / `mica` / `acrylic`,默认 `none`)
    pub window_backdrop: WindowBackdrop,
    /// 右键行为(#80):`none`(默认,无操作)/ `paste`(粘贴剪贴板,
    /// 有选区先复制再粘贴——Linux 传统 + WT 可选,迁移用户肌肉记忆)
    pub mouse_right_click: MouseRightClick,
    /// 选中即复制(Ghostty `copy-on-select`,默认 true):松开鼠标选区
    /// 即入剪贴板;false = 只在显式 Ctrl+C/Ctrl+Insert 时复制(用户
    /// 实报剪贴板历史出现双份:选区自动复制 + Ctrl+C 各写一条)
    pub copy_on_select: bool,
    /// 锁定标题(Ghostty `title` 同义):设定时窗口/标签标题恒为此值,
    /// 程序发的 OSC 0/2 标题被忽略;空串 = 解除锁定回落 shell 标题。
    /// 想视觉隐藏标题写单空格(Ghostty 文档同法)。
    pub title: Option<String>,
    /// 回滚历史行数上限(`scrollback-limit`,0..=1_000_000;0 = 关回滚)。
    /// 内存上界 ≈ 行数 × 列数 × 单元格字节数,10 万行 @120 列 ≈ 120 MiB。
    pub scrollback_limit: usize,
    /// 更新检查策略(`check-updates`,默认 `notify`):有新 GitHub release
    /// 时标题栏显示胶囊;`off` 完全禁用(隐私红线:只读 HTTPS GET)。
    pub check_updates: UpdatePolicy,
    /// 更新检查通道(`update-channel`,默认 `stable`;`prerelease` 追
    /// 预发布 release)。
    pub update_channel: UpdateChannel,
    /// 标签栏外观(2026-10-12 全量可配)
    pub strip: StripCfg,
}

impl Default for Settings {
    fn default() -> Self {
        static RESOLVED: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
        RESOLVED
            .get_or_init(|| resolve("").expect("valid built-in configuration"))
            .clone()
    }
}

// Neutral construction state, not a second table of product defaults. Every
// user-facing value is populated from the default configuration before use.
fn default_state() -> &'static (Settings, [bool; 4]) {
    static DEFAULTS: std::sync::OnceLock<(Settings, [bool; 4])> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let mut settings = Settings {
            command: None,
            font_families: Vec::new(),
            font_size_pt: 0.0,
            palette: Palette::DEFAULT,
            theme_name: None,
            keymap: Keymap::default(),
            key_remap: Vec::new(),
            cursor_blink: false,
            quick_terminal_key: None,
            quick_terminal_height: 0,
            window_width: 0,
            window_height: 0,
            window_size_pixels: None,
            window_padding_x: 0.0,
            window_padding_y: 0.0,
            unfocused_split_opacity: 0.0,
            mouse_hide_while_typing: false,
            minimum_contrast: 0.0,
            window_position: None,
            background_image: None,
            background_opacity: 0.0,
            window_backdrop: WindowBackdrop::None,
            mouse_right_click: MouseRightClick::None,
            copy_on_select: false,
            title: None,
            scrollback_limit: 0,
            check_updates: UpdatePolicy::Notify,
            update_channel: UpdateChannel::Stable,
            strip: StripCfg {
                chrome_style: ChromeStyle::Flat,
                font_weight: 0,
                title_highlight: false,
                title_highlight_color: None,
                title_highlight_opacity: 0.0,
                title_highlight_radius: 0.0,
                font_family: None,
                font_size_pt: 0.0,
                title_h: 0.0,
                title_maximized_extra_h: 0.0,
                folder_icon_x: 0.0,
                title_left: 0.0,
                tab_h: 0.0,
                rail_top: 0.0,
                rail_vertical_trim: 0.0,
                pill_inset: 0.0,
                tabs_left: 0.0,
                tab_gap: 0.0,
                tab_pad: 0.0,
                tab_min_w: 0.0,
                tab_corner_r: 0.0,
                plus_w: 0.0,
                plus_btn_size: 0.0,
                plus_btn_r: 0.0,
                plus_icon_size: 0.0,
                shortcut_font_scale: 0.0,
                caption_width_ratio: 0.0,
                caption_icon_padding: 0.0,
                tab_close_width_ratio: 0.0,
                tab_close_icon_padding: 0.0,
                wide_tabs: false,
                hide_single: false,
                bar: None,
                bar_wash: 0.0,
                bar_wash_unfocused: 0.0,
                active_tab_mix: 0.0,
                rail_mix: 0.0,
                hover_tab_mix: 0.0,
                tab_border_mix: 0.0,
                shortcut_hint_mix: 0.0,
                button_hover_mix: 0.0,
                active_tab: None,
                text: None,
                dim: None,
                anim_ms: 0.0,
                anim_explicit: false,
                new_tab_anim_ms: 0.0,
                new_tab_anim_explicit: false,
                focus_ms: 0.0,
            },
        };
        let (pairs, parse) = parse::parse(crate::config::defaults::SOURCE);
        let mut errors = ConfigError {
            parse,
            values: Vec::new(),
        };
        let mut explicit = [false; 4];
        apply_pairs(&mut settings, pairs, &mut errors, &mut explicit);
        assert!(errors.is_empty(), "invalid built-in defaults: {errors:?}");
        // 新增入场的 200ms 默认只被用户显式配置的动画时长覆盖。
        settings.strip.anim_explicit = false;
        settings.strip.new_tab_anim_explicit = false;
        finish_palette(&mut settings, &explicit);
        (settings, explicit)
    })
}

/// resolve 的全部失败:解析行错误 + 值语义错误(坏 hex/字号/主题名)。
/// 一起返回,一次保存看到全部问题。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigError {
    pub parse: Vec<ParseError>,
    pub values: Vec<String>,
}

impl ConfigError {
    pub fn is_empty(&self) -> bool {
        self.parse.is_empty() && self.values.is_empty()
    }
}

/// 合成用户 config(可空串 = 全默认)。任何错误 → Err(调用方保旧)。
pub fn resolve(user_source: &str) -> Result<Settings, ConfigError> {
    resolve_for_theme_mode(user_source, || true)
}

/// The UI shell supplies its system appearance. CLI and other core-only
/// callers use the dark entry via `resolve`. Query the system only for a pair.
pub fn resolve_for_theme_mode(
    user_source: &str,
    prefer_dark: impl FnOnce() -> bool,
) -> Result<Settings, ConfigError> {
    let user_source = user_source.strip_prefix('\u{feff}').unwrap_or(user_source);
    let mut err = ConfigError::default();
    let (user_pairs, parse_errors) = parse::parse(user_source);
    err.parse = parse_errors;

    let mut settings = default_state().0.clone();
    // 选区/光标是否被任何层显式设置(theme 或用户);[0]=selection-fg
    // [1]=selection-bg [2]=cursor-color [3]=cursor-text
    let mut explicit = default_state().1;

    // theme 片段在用户片段之前应用:用户键可以覆盖主题同名键
    let theme_name = user_pairs
        .iter()
        .rev()
        .find(|(k, _)| k == "theme")
        .map(|(_, v)| (!v.is_empty()).then(|| v.clone()))
        .unwrap_or_else(|| settings.theme_name.clone());
    let mut selected_theme = None;
    if let Some(name) = theme_name {
        match select_theme(&name, prefer_dark) {
            Ok((name, other)) => {
                selected_theme = Some(name.to_owned());
                if let Some(other) = other
                    && let Err(reason) = theme::find_theme(other)
                {
                    err.values.push(reason);
                }
            }
            Err(reason) => err.values.push(reason),
        }
    }
    if let Some(name) = &selected_theme {
        match theme::find_theme(name) {
            Ok(source) => {
                let (pairs, theme_errors) = parse::parse(&source);
                err.parse.extend(theme_errors);
                apply_pairs(&mut settings, pairs, &mut err, &mut explicit);
            }
            Err(reason) => err.values.push(reason),
        }
    }
    apply_pairs(&mut settings, user_pairs, &mut err, &mut explicit);
    settings.theme_name = selected_theme;

    finish_palette(&mut settings, &explicit);

    if err.is_empty() {
        Ok(settings)
    } else {
        Err(err)
    }
}

fn select_theme(
    value: &str,
    prefer_dark: impl FnOnce() -> bool,
) -> Result<(&str, Option<&str>), String> {
    if !(value.starts_with("dark:") || value.starts_with("light:")) {
        return Ok((value, None));
    }
    let mut dark = None;
    let mut light = None;
    let invalid = || "theme must specify one dark:NAME and one light:NAME".to_owned();
    for part in value.split(',') {
        let (mode, name) = part.trim().split_once(':').ok_or_else(invalid)?;
        let name = name.trim();
        let slot = match mode {
            "dark" => &mut dark,
            "light" => &mut light,
            _ => return Err(invalid()),
        };
        if name.is_empty() || slot.is_some() {
            return Err(invalid());
        }
        *slot = Some(name);
    }
    match (dark, light) {
        (Some(dark), Some(light)) => {
            let (selected, other) = if prefer_dark() {
                (dark, light)
            } else {
                (light, dark)
            };
            Ok((selected, Some(other)))
        }
        _ => Err(invalid()),
    }
}

fn finish_palette(settings: &mut Settings, explicit: &[bool; 4]) {
    // Ghostty 缺省语义(上游 renderer/generic.zig 实证):selection/cursor
    // 未显式配置时**动态互换/跟前景**——选区底 = 前景、选区字 = 背景、
    // 光标 = 前景。不是常量:用户只改 foreground 时选区光标随之走
    if !explicit[0] {
        settings.palette.selection_fg = settings.palette.bg;
    }
    if !explicit[1] {
        settings.palette.selection_bg = settings.palette.fg;
    }
    if !explicit[2] {
        settings.palette.cursor = settings.palette.fg;
    }
    if !explicit[3] {
        settings.palette.cursor_text = settings.palette.bg;
    }
    // #90 minimum-contrast 是渲染参数非调色板项:合成尾写入
    settings.palette.minimum_contrast = settings.minimum_contrast;
}

/// 键集分派:font-family 追加、font-size 限幅、色键(含 selection-*)走
/// Palette;未知键静默跳过
/// ——Ghostty 同款容忍。explicit 记录选区/光标是否显式设置(缺省派生用)。
fn apply_pairs(
    settings: &mut Settings,
    pairs: Vec<(String, String)>,
    err: &mut ConfigError,
    explicit: &mut [bool; 4],
) {
    // 首个显式 font-family 重置默认链(Ghostty 配置语义:显式键覆盖默认值),
    // 之后的声明追加
    let mut family_declared = false;
    for (key, value) in pairs {
        match key.as_str() {
            "strip-font-weight" => match value.parse::<u16>() {
                Ok(weight) if (100..=900).contains(&weight) => settings.strip.font_weight = weight,
                _ => err.values.push(
                    "strip-font-weight must be 100..900 (400 regular, 600 semibold, 700 bold)"
                        .into(),
                ),
            },
            "window-size-pixels" => {
                settings.window_size_pixels = None;
                if !value.is_empty() {
                    match value.split_once(',').and_then(|(w,h)| Some((w.trim().parse::<u16>().ok()?, h.trim().parse::<u16>().ok()?))) {
                        Some((w,h)) if (320..=16384).contains(&w) && (200..=16384).contains(&h) => settings.window_size_pixels = Some((w,h)),
                        _ => err.values.push("window-size-pixels must be width,height in 320..16384 by 200..16384, or empty".into()),
                    }
                }
            }
            "strip-title-align" => match value.as_str() {
                // Accept legacy configurations. The title always aligns left.
                "center" | "left" => {}
                _ => err
                    .values
                    .push("strip-title-align must be center or left".into()),
            },
            "strip-title-highlight" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => settings.strip.title_highlight = true,
                "false" | "0" | "no" => settings.strip.title_highlight = false,
                _ => err
                    .values
                    .push("strip-title-highlight must be true or false".into()),
            },
            "strip-title-highlight-color" => {
                if value.is_empty() || value.eq_ignore_ascii_case("auto") {
                    settings.strip.title_highlight_color = None;
                } else {
                    match parse_hex(&value) {
                        Ok(color) => settings.strip.title_highlight_color = Some(color),
                        Err(reason) => err.values.push(format!("{key}: {reason}")),
                    }
                }
            }
            "strip-title-highlight-opacity" | "strip-title-highlight-radius" => {
                let upper = if key == "strip-title-highlight-opacity" {
                    1.0
                } else {
                    32.0
                };
                match value.parse::<f32>() {
                    Ok(n) if n.is_finite() && (0.0..=upper).contains(&n) => {
                        if key == "strip-title-highlight-opacity" {
                            settings.strip.title_highlight_opacity = n;
                        } else {
                            settings.strip.title_highlight_radius = n;
                        }
                    }
                    _ => err
                        .values
                        .push(format!("{key} must be a finite number in 0..{upper}")),
                }
            }
            "window-padding-x" | "window-padding-y" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (0.0..=400.0).contains(&n) => {
                    if key == "window-padding-x" {
                        settings.window_padding_x = n;
                    } else {
                        settings.window_padding_y = n;
                    }
                }
                _ => err
                    .values
                    .push(format!("{key} must be a finite number in 0..400")),
            },
            "window-width" | "window-height" => match value.parse::<u16>() {
                Ok(n) if (1..=1000).contains(&n) => {
                    if key == "window-width" {
                        settings.window_width = n;
                    } else {
                        settings.window_height = n;
                    }
                }
                _ => err
                    .values
                    .push(format!("{key} must be an integer in 1..1000")),
            },
            "quick-terminal-height" => match value.parse::<u8>() {
                Ok(n) if (1..=100).contains(&n) => settings.quick_terminal_height = n,
                _ => err
                    .values
                    .push("quick-terminal-height must be a percentage in 1..100".into()),
            },
            "window-position" => {
                settings.window_position = None;
                if !value.is_empty() {
                    match value
                        .split_once(',')
                        .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                    {
                        Some(position) => settings.window_position = Some(position),
                        None => err.values.push(
                            "window-position must be x,y integer coordinates or empty".into(),
                        ),
                    }
                }
            }
            "background-image" => settings.background_image = (!value.is_empty()).then_some(value),
            "window-backdrop" => match value.trim().to_ascii_lowercase().as_str() {
                "" | "none" => settings.window_backdrop = WindowBackdrop::None,
                "mica" => settings.window_backdrop = WindowBackdrop::Mica,
                "acrylic" => settings.window_backdrop = WindowBackdrop::Acrylic,
                _ => err.values.push(format!(
                    "window-backdrop must be none, mica, or acrylic, got `{value}`"
                )),
            },
            "chrome-style" => match value.trim().to_ascii_lowercase().as_str() {
                "" | "flat" => settings.strip.chrome_style = ChromeStyle::Flat,
                "tactile" => settings.strip.chrome_style = ChromeStyle::Tactile,
                "neumorph" => settings.strip.chrome_style = ChromeStyle::Neumorph,
                _ => err.values.push(format!(
                    "chrome-style must be flat, tactile, or neumorph, got `{value}`"
                )),
            },
            "background-opacity"
            | "minimum-contrast"
            | "faint-opacity"
            | "unfocused-split-opacity" => {
                let lower = if key == "background-opacity" {
                    0.05
                } else {
                    0.0
                };
                match value.parse::<f32>() {
                    Ok(n) if n.is_finite() && (lower..=1.0).contains(&n) => match key.as_str() {
                        "background-opacity" => settings.background_opacity = n,
                        "faint-opacity" => settings.palette.faint_opacity = n,
                        "unfocused-split-opacity" => settings.unfocused_split_opacity = n,
                        _ => settings.minimum_contrast = n,
                    },
                    _ => err
                        .values
                        .push(format!("{key} must be a finite number in {lower}..1")),
                }
            }
            "mouse-right-click" => match value.to_ascii_lowercase().as_str() {
                "none" => settings.mouse_right_click = MouseRightClick::None,
                "paste" => settings.mouse_right_click = MouseRightClick::Paste,
                _ => err
                    .values
                    .push("mouse-right-click must be none or paste".into()),
            },
            "scrollback-limit" => match value.parse::<u64>() {
                Ok(n) if (0..=1_000_000).contains(&n) => settings.scrollback_limit = n as usize,
                _ => err
                    .values
                    .push("scrollback-limit must be an integer in 0..1000000".into()),
            },
            "check-updates" => match UpdatePolicy::parse(&value) {
                Some(policy) => settings.check_updates = policy,
                None => err
                    .values
                    .push("check-updates must be notify or off".into()),
            },
            "update-channel" => match UpdateChannel::parse(&value) {
                Some(channel) => settings.update_channel = channel,
                None => err
                    .values
                    .push("update-channel must be stable or prerelease".into()),
            },
            "copy-on-select" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => settings.copy_on_select = true,
                "false" | "0" | "no" => settings.copy_on_select = false,
                _ => err
                    .values
                    .push("copy-on-select must be true or false".into()),
            },
            "command" => settings.command = (!value.is_empty()).then_some(value),
            "font-family" => {
                if !value.is_empty() {
                    if !family_declared {
                        settings.font_families.clear();
                        family_declared = true;
                    }
                    settings.font_families.push(value);
                }
            }
            "font-size" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (4.0..=72.0).contains(&n) => settings.font_size_pt = n,
                _ => err
                    .values
                    .push(format!("font-size 应为 4-72 的数字,得 `{value}`")),
            },
            "theme" => settings.theme_name = (!value.is_empty()).then_some(value),
            // 空值 = 解除锁定(Ghostty:置空回落默认/shell 标题)
            "title" => settings.title = Some(value).filter(|v| !v.is_empty()),
            "quick-terminal-key" => {
                if value.eq_ignore_ascii_case("none") {
                    settings.quick_terminal_key = None;
                } else if crate::keymap::parse_trigger(value.trim()).is_some() {
                    settings.quick_terminal_key = Some(value.to_lowercase());
                } else {
                    err.values.push(format!(
                        "quick-terminal-key 应为 <触发器>(如 win+oem_3)或 none,得 `{value}`"
                    ));
                }
            }
            "mouse-hide-while-typing" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => settings.mouse_hide_while_typing = true,
                "false" | "0" | "no" => settings.mouse_hide_while_typing = false,
                _ => err.values.push(format!(
                    "mouse-hide-while-typing 应为 true/false,得 `{value}`"
                )),
            },
            "cursor-blink" => match value.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => settings.cursor_blink = true,
                "false" | "0" | "no" => settings.cursor_blink = false,
                _ => err
                    .values
                    .push(format!("cursor-blink 应为 true/false,得 `{value}`")),
            },
            "key-remap" if value.is_empty() => settings.key_remap.clear(),
            "key-remap" => match KeyRemap::parse_pair(&value) {
                Some(r) => {
                    // F3-01:apply 是 swap(对合)运算,同一源位的多条声明均
                    // 病态且此前零提示——精确重复/对偶镜像(`ctrl=super` +
                    // `super=ctrl`)复合为恒等互相抵消,同源异目标(`ctrl=
                    // super` + `ctrl=alt`)复合成 3-循环并不抵消,均报值
                    // 错误,不再静默失效;别名(control/super/cmd…)归一化
                    // 后同样参与判定
                    let duplicated = settings
                        .key_remap
                        .iter()
                        .any(|old| old.from == r.from || (old.from == r.to && old.to == r.from));
                    if duplicated {
                        err.values.push(format!(
                            "key-remap 同一源位只能声明一条映射(重复/对偶会互相抵消,同源异目标构成循环),得 `{value}`"
                        ));
                    } else {
                        settings.key_remap.push(r);
                    }
                }
                None => err.values.push(format!(
                    "key-remap 应为 <修饰>=<修饰>(如 ctrl=super),得 `{value}`"
                )),
            },
            "keybind" => {
                // 值形如 `ctrl+shift+t = new_tab`;`clear` 清默认表
                let value = value.trim();
                if value.eq_ignore_ascii_case("clear") {
                    settings.keymap.clear();
                } else if let Some((trigger, action)) = value.split_once('=') {
                    match (keymap::parse_trigger(trigger), keymap::parse_action(action)) {
                        (Some(t), Some(a)) => settings.keymap.bind(t, a),
                        _ => err
                            .values
                            .push(format!("keybind 无法解析触发器或动作名: `{value}`")),
                    }
                } else {
                    err.values.push(format!(
                        "keybind 值应为 `<触发器> = <动作>` 或 clear,得 `{value}`"
                    ));
                }
            }
            "cursor-color" | "cursor-text" | "selection-foreground" | "selection-background" => {
                let slot = match key.as_str() {
                    "selection-foreground" => 0,
                    "selection-background" => 1,
                    "cursor-color" => 2,
                    _ => 3,
                };
                if value.is_empty() || value.eq_ignore_ascii_case("auto") {
                    explicit[slot] = false;
                } else if let Err(reason) = settings.palette.apply_pair(&key, &value) {
                    err.values.push(format!("{key}: {reason}"));
                } else {
                    explicit[slot] = true;
                }
            }
            "palette" | "foreground" | "background" => {
                if let Err(reason) = settings.palette.apply_pair(&key, &value) {
                    err.values.push(format!("{key}: {reason}"));
                }
            }
            // strip 外观(2026-10-12 全量可配);gtk-wide-tabs 是 Ghostty
            // 同义键,两键同槽
            "gtk-wide-tabs" | "strip-wide-tabs" | "strip-hide-single-tab" => {
                let v = match value.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => true,
                    "false" | "0" | "no" => false,
                    _ => {
                        err.values
                            .push(format!("{key} 应为 true/false,得 `{value}`"));
                        continue;
                    }
                };
                if key == "strip-hide-single-tab" {
                    settings.strip.hide_single = v;
                } else {
                    settings.strip.wide_tabs = v;
                }
            }
            "strip-font-family" | "window-title-font-family" => {
                settings.strip.font_family =
                    (!value.trim().is_empty()).then(|| value.trim().to_string());
            }
            "strip-font-size" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (4.0..=24.0).contains(&n) => {
                    settings.strip.font_size_pt = n
                }
                _ => err
                    .values
                    .push(format!("strip-font-size 应为 4-24 的数字,得 `{value}`")),
            },
            "strip-caption-width-ratio"
            | "strip-caption-icon-padding"
            | "strip-tab-close-width-ratio"
            | "strip-tab-close-icon-padding" => {
                let padding = key.ends_with("-padding");
                let range = if padding { 0.0..=0.49 } else { 0.1..=4.0 };
                match value.parse::<f32>() {
                    Ok(n) if n.is_finite() && range.contains(&n) => match key.as_str() {
                        "strip-caption-width-ratio" => settings.strip.caption_width_ratio = n,
                        "strip-caption-icon-padding" => settings.strip.caption_icon_padding = n,
                        "strip-tab-close-width-ratio" => settings.strip.tab_close_width_ratio = n,
                        _ => settings.strip.tab_close_icon_padding = n,
                    },
                    _ => err
                        .values
                        .push(format!("{key} must be a finite number in {range:?}")),
                }
            }
            "strip-title-height"
            | "strip-title-maximized-extra-height"
            | "strip-folder-icon-x"
            | "strip-title-left"
            | "strip-tab-height"
            | "strip-rail-top"
            | "strip-rail-vertical-trim"
            | "strip-pill-inset"
            | "strip-tabs-left"
            | "strip-tab-gap"
            | "strip-tab-padding"
            | "strip-tab-min-width"
            | "strip-tab-corner-radius"
            | "strip-plus-width"
            | "strip-plus-button-size"
            | "strip-plus-button-radius"
            | "strip-plus-icon-size" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (0.0..=400.0).contains(&n) => match key.as_str() {
                    "strip-title-height" => settings.strip.title_h = n,
                    "strip-title-maximized-extra-height" => {
                        settings.strip.title_maximized_extra_h = n
                    }
                    "strip-folder-icon-x" => settings.strip.folder_icon_x = n,
                    "strip-title-left" => settings.strip.title_left = n,
                    "strip-tab-height" => settings.strip.tab_h = n,
                    "strip-rail-top" => settings.strip.rail_top = n,
                    "strip-rail-vertical-trim" => settings.strip.rail_vertical_trim = n,
                    "strip-pill-inset" => settings.strip.pill_inset = n,
                    "strip-tabs-left" => settings.strip.tabs_left = n,
                    "strip-tab-gap" => settings.strip.tab_gap = n,
                    "strip-tab-padding" => settings.strip.tab_pad = n,
                    "strip-tab-min-width" => settings.strip.tab_min_w = n,
                    "strip-tab-corner-radius" => settings.strip.tab_corner_r = n,
                    "strip-plus-width" => settings.strip.plus_w = n,
                    "strip-plus-button-size" => settings.strip.plus_btn_size = n,
                    "strip-plus-button-radius" => settings.strip.plus_btn_r = n,
                    _ => settings.strip.plus_icon_size = n,
                },
                _ => err
                    .values
                    .push(format!("{key} 应为 0-400 的数字,得 `{value}`")),
            },
            "strip-shortcut-font-scale" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (0.5..=1.2).contains(&n) => {
                    settings.strip.shortcut_font_scale = n
                }
                _ => err.values.push(format!(
                    "strip-shortcut-font-scale 应为 0.5-1.2,得 `{value}`"
                )),
            },
            "strip-bar-color"
            | "strip-active-tab-color"
            | "strip-text-color"
            | "strip-dim-color" => {
                if value.eq_ignore_ascii_case("auto") || value.trim().is_empty() {
                    let slot = match key.as_str() {
                        "strip-bar-color" => &mut settings.strip.bar,
                        "strip-active-tab-color" => &mut settings.strip.active_tab,
                        "strip-text-color" => &mut settings.strip.text,
                        _ => &mut settings.strip.dim,
                    };
                    *slot = None;
                } else {
                    match parse_hex(&value) {
                        Ok(c) => {
                            let slot = match key.as_str() {
                                "strip-bar-color" => &mut settings.strip.bar,
                                "strip-active-tab-color" => &mut settings.strip.active_tab,
                                "strip-text-color" => &mut settings.strip.text,
                                _ => &mut settings.strip.dim,
                            };
                            *slot = Some(c);
                        }
                        Err(reason) => err.values.push(format!("{key}: {reason}")),
                    }
                }
            }
            "strip-bar-wash"
            | "strip-bar-wash-unfocused"
            | "strip-active-tab-mix"
            | "strip-rail-mix"
            | "strip-hover-tab-mix"
            | "strip-tab-border-mix"
            | "strip-shortcut-hint-mix"
            | "strip-button-hover-mix" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (0.0..=1.0).contains(&n) => match key.as_str() {
                    "strip-bar-wash" => settings.strip.bar_wash = n,
                    "strip-bar-wash-unfocused" => settings.strip.bar_wash_unfocused = n,
                    "strip-active-tab-mix" => settings.strip.active_tab_mix = n,
                    "strip-rail-mix" => settings.strip.rail_mix = n,
                    "strip-hover-tab-mix" => settings.strip.hover_tab_mix = n,
                    "strip-tab-border-mix" => settings.strip.tab_border_mix = n,
                    "strip-shortcut-hint-mix" => settings.strip.shortcut_hint_mix = n,
                    _ => settings.strip.button_hover_mix = n,
                },
                _ => err
                    .values
                    .push(format!("{key} 应为 0-1 的比例,得 `{value}`")),
            },
            "strip-animation-duration"
            | "strip-new-tab-animation-duration"
            | "strip-focus-animation-duration" => match value.parse::<f32>() {
                Ok(n) if n.is_finite() && (0.0..=2000.0).contains(&n) => match key.as_str() {
                    "strip-animation-duration" => {
                        settings.strip.anim_ms = n;
                        settings.strip.anim_explicit = true;
                    }
                    "strip-new-tab-animation-duration" => {
                        settings.strip.new_tab_anim_ms = n;
                        settings.strip.new_tab_anim_explicit = true;
                    }
                    _ => settings.strip.focus_ms = n,
                },
                _ => err
                    .values
                    .push(format!("{key} 应为 0-2000 的毫秒数,得 `{value}`")),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titlebar_and_exact_pixel_size_are_real_config_overrides() {
        let source = "window-size-pixels = 2032,1041\nwindow-title-font-family = Segoe UI\nstrip-title-align = left\nstrip-title-highlight = false\nstrip-title-highlight-color = #123456\nstrip-title-highlight-opacity = 0.2\nstrip-title-highlight-radius = 6\n";
        let settings = resolve(source).unwrap();
        assert_eq!(settings.window_size_pixels, Some((2032, 1041)));
        assert_eq!(settings.strip.font_family.as_deref(), Some("Segoe UI"));
        assert!(!settings.strip.title_highlight);
        assert_eq!(
            settings.strip.title_highlight_color,
            Some(Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            })
        );
        assert_eq!(settings.strip.title_highlight_opacity, 0.2);
        assert_eq!(settings.strip.title_highlight_radius, 6.0);
        assert_eq!(
            resolve(&format!("{source}window-size-pixels =\n"))
                .unwrap()
                .window_size_pixels,
            None
        );
        for bad in [
            "window-size-pixels = 0,0",
            "window-size-pixels = 2032",
            "strip-title-align = middle",
            "strip-title-highlight-opacity = NaN",
            "strip-title-highlight-opacity = 2",
            "strip-title-highlight-radius = -1",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn strip_font_weight_is_validated_and_kept_separate_from_terminal_font() {
        let settings = resolve("strip-font-weight = 600\nstrip-font-size = 11").unwrap();
        assert_eq!(settings.strip.font_weight, 600);
        assert_eq!(settings.strip.font_size_pt, 11.0);
        assert_eq!(settings.font_size_pt, 12.0);
        for value in ["0", "99", "901", "bold", "-1"] {
            assert!(resolve(&format!("strip-font-weight = {value}")).is_err());
        }
    }

    #[test]
    fn declared_user_options_are_not_silently_ignored() {
        let s = resolve("background-image = C:\\wallpapers\\image.png\nbackground-opacity = 0.65\nwindow-backdrop = acrylic\nchrome-style = neumorph\nminimum-contrast = 0.3\nwindow-position = -120,45\nmouse-right-click = paste\ncopy-on-select = false\n").unwrap();
        assert_eq!(
            s.background_image.as_deref(),
            Some(r"C:\wallpapers\image.png")
        );
        assert_eq!(s.background_opacity, 0.65);
        assert_eq!(s.window_backdrop, WindowBackdrop::Acrylic);
        assert_eq!(s.strip.chrome_style, ChromeStyle::Neumorph);
        assert_eq!(s.minimum_contrast, 0.3);
        assert_eq!(s.palette.minimum_contrast, 0.3);
        assert_eq!(s.window_position, Some((-120, 45)));
        assert_eq!(s.mouse_right_click, MouseRightClick::Paste);
        assert!(!s.copy_on_select);
    }

    #[test]
    fn external_defaults_preserve_existing_behavior() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/defaults");
        assert!(
            path.is_file(),
            "all product defaults must have an external source"
        );
        let source = std::fs::read_to_string(path).unwrap();
        let mut as_user = resolve(&source).unwrap();
        as_user.strip.anim_explicit = false;
        as_user.strip.new_tab_anim_explicit = false;
        assert_eq!(as_user, Settings::default());
        assert_eq!(Settings::default().font_size_pt, 12.0);
        assert_eq!(Settings::default().palette, Palette::DEFAULT);
        assert_eq!(Settings::default().strip.font_size_pt, 9.5);
        assert_eq!(Settings::default().keymap, Keymap::wt_default());
        assert_eq!(Settings::default().window_width, 100);
        assert_eq!(Settings::default().window_height, 30);
        assert_eq!(Settings::default().window_padding_x, 8.0);
        assert_eq!(Settings::default().window_padding_y, 6.0);
        assert_eq!(Settings::default().quick_terminal_height, 40);
        // The old Rust table contained later duplicate arrow bindings. Lookup
        // used the first occurrence, so migration must preserve prompt jumps.
        let trigger = crate::keymap::parse_trigger("ctrl+shift+up").unwrap();
        assert_eq!(
            Settings::default().keymap.lookup(trigger.mods, trigger.key),
            Some(crate::keymap::Action::JumpPrevPrompt)
        );
        let trigger = crate::keymap::parse_trigger("ctrl+shift+down").unwrap();
        assert_eq!(
            Settings::default().keymap.lookup(trigger.mods, trigger.key),
            Some(crate::keymap::Action::JumpNextPrompt)
        );
        assert_eq!(
            Settings::default().strip,
            StripCfg {
                chrome_style: ChromeStyle::Flat,
                font_weight: 400,
                title_highlight: false,
                title_highlight_color: None,
                title_highlight_opacity: 0.06,
                title_highlight_radius: 4.0,
                font_family: Some("Segoe UI".into()),
                font_size_pt: 9.5,
                title_h: 32.0,
                title_maximized_extra_h: 6.0,
                folder_icon_x: 13.0,
                title_left: 37.0,
                tab_h: 34.0,
                rail_top: 3.0,
                rail_vertical_trim: 6.0,
                pill_inset: 2.0,
                tabs_left: 6.0,
                tab_gap: 2.0,
                tab_pad: 10.0,
                tab_min_w: 128.0,
                tab_corner_r: 12.0,
                plus_w: 36.0,
                plus_btn_size: 28.0,
                plus_btn_r: 5.0,
                plus_icon_size: 12.0,
                shortcut_font_scale: 0.875,
                caption_width_ratio: 1.125,
                caption_icon_padding: 0.34,
                tab_close_width_ratio: 0.75,
                tab_close_icon_padding: 0.33,
                wide_tabs: true,
                hide_single: true,
                bar: None,
                bar_wash: 0.15,
                bar_wash_unfocused: 0.0,
                active_tab_mix: 0.22,
                rail_mix: 0.07,
                hover_tab_mix: 0.05,
                tab_border_mix: 0.21,
                shortcut_hint_mix: 0.33,
                button_hover_mix: 0.08,
                active_tab: None,
                text: None,
                dim: None,
                anim_ms: 120.0,
                anim_explicit: false,
                new_tab_anim_ms: 200.0,
                new_tab_anim_explicit: false,
                focus_ms: 150.0,
            }
        );
    }

    #[test]
    fn invalid_user_options_are_reported_and_optional_values_reset() {
        for line in [
            "window-width = 0",
            "window-height = 1001",
            "window-width = -1",
            "quick-terminal-height = 101",
            "quick-terminal-height = 0",
            "background-opacity = 0",
            "background-opacity = NaN",
            "minimum-contrast = inf",
            "minimum-contrast = -1",
            "minimum-contrast = 2",
            "faint-opacity = -0.1",
            "faint-opacity = 1.1",
            "faint-opacity = NaN",
            "strip-caption-icon-padding = 0.5",
            "strip-tab-close-icon-padding = -0.01",
            "strip-caption-width-ratio = NaN",
            "strip-tab-close-width-ratio = 0",
            "unfocused-split-opacity = 1.5",
            "cursor-text = invalid",
            "window-position = one,2",
            "mouse-right-click = bad",
            "copy-on-select = bad",
            "window-backdrop = glass",
            "chrome-style = glossy",
        ] {
            let error = resolve(line).expect_err(line);
            assert_eq!(error.values.len(), 1, "{line}: {error:?}");
        }
        let source = "\u{feff}theme = Dracula\ncommand = pwsh.exe\nwindow-position = -5,8\nbackground-image = C:\\image.png\nkey-remap = ctrl=super\ncursor-color = #123456\nselection-foreground = #123456\nselection-background = #123456\n\
            theme =\ncommand =\nwindow-position =\nbackground-image =\nkey-remap =\ncursor-color = auto\nselection-foreground = auto\nselection-background = auto\n";
        let s = resolve(source).unwrap();
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn command_setting_selects_a_shell_and_empty_value_resets_it() {
        let source = r#"command = "C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#;
        let configured = resolve(source).unwrap();
        assert_ne!(
            configured,
            Settings::default(),
            "command must not be ignored"
        );
        assert_eq!(
            configured.command.as_deref(),
            source.strip_prefix("command = ")
        );
        assert_eq!(
            crate::pty::command_from_str(configured.command.as_deref().unwrap()).get_argv(),
            &[r"C:\Program Files\PowerShell\7\pwsh.exe", "-NoLogo"].map(std::ffi::OsString::from),
        );
        assert_eq!(
            resolve(&format!("{source}\ncommand =")).unwrap(),
            Settings::default()
        );
    }

    /// strip-* 全量可配(2026-10-12):键解析/范围/auto 语义/gtk-wide-tabs 同义
    #[test]
    fn strip_keys_parse_and_apply() {
        let s = resolve(
            "strip-font-family = Sarasa Mono SC\n\
             strip-font-size = 10\n\
             strip-title-height = 36\n\
             strip-tab-height = 40\n\
             strip-tab-min-width = 120\n\
             strip-tab-corner-radius = 12\n\
             gtk-wide-tabs = false\n\
             strip-hide-single-tab = false\n\
             strip-bar-color = #123456\n\
             strip-active-tab-color = auto\n\
             strip-text-color = #ffffff\n\
             strip-bar-wash = 0.25\n\
             strip-animation-duration = 0\n\
             strip-focus-animation-duration = 300\n",
        )
        .unwrap();
        let c = &s.strip;
        assert_eq!(c.font_family.as_deref(), Some("Sarasa Mono SC"));
        assert_eq!(c.font_size_pt, 10.0);
        assert_eq!(c.title_h, 36.0);
        assert_eq!(c.tab_h, 40.0);
        assert_eq!(c.tab_min_w, 120.0);
        assert_eq!(c.tab_corner_r, 12.0);
        assert!(!c.wide_tabs, "gtk-wide-tabs 同义");
        assert!(!c.hide_single);
        assert_eq!(c.bar.map(|r| r.r), Some(0x12));
        assert_eq!(c.active_tab, None, "auto = 推导");
        assert_eq!(c.text.map(|r| r.b), Some(0xff));
        assert_eq!(c.bar_wash, 0.25);
        assert_eq!(c.anim_ms, 0.0, "动画关");
        assert_eq!(c.focus_ms, 300.0);
        let d = resolve("").unwrap();
        assert!(d.strip.hide_single, "默认隐藏单标签第二行");
        for alignment in ["left", "center"] {
            let s = resolve(&format!("strip-title-align = {alignment}")).unwrap();
            assert_eq!(s.strip, d.strip);
        }

        // 坏值收集不中断
        let e = resolve("strip-font-size = 99\nstrip-bar-wash = 7\n").unwrap_err();
        assert!(e.values.len() >= 2, "范围外值都报错");
    }

    #[test]
    fn empty_source_is_all_defaults() {
        assert_eq!(resolve("").unwrap(), Settings::default());
        // JetBrains Mono 打头后链长 5(2026-10 UI 对标)
        assert_eq!(Settings::default().font_families.len(), 8);
    }

    #[test]
    fn theme_layers_under_user_overrides() {
        // Dracula 底色 #282a36;用户 background 覆盖它,palette 仍来自主题
        let s = resolve("theme = Dracula\nbackground = #000000\n").unwrap();
        assert_eq!(s.theme_name.as_deref(), Some("Dracula"));
        assert_eq!(s.palette.bg.r, 0x00, "用户 background 覆盖主题");
        assert_eq!(s.palette.colors[1].r, 0xff, "palette 槽来自主题(#ff5555)");
    }

    #[test]
    fn paired_theme_defaults_to_dark_without_a_system_preference() {
        let source = "theme = light:Kanagawa Lotus, dark:Kanagawa Wave";
        let settings = resolve(source).unwrap();
        assert_eq!(settings.theme_name.as_deref(), Some("Kanagawa Wave"));
        assert_eq!(settings.palette.bg, parse_hex("#1f1f28").unwrap());
        let settings = resolve_for_theme_mode(source, || false).unwrap();
        assert_eq!(settings.theme_name.as_deref(), Some("Kanagawa Lotus"));
        assert_eq!(settings.palette.bg, parse_hex("#f2ecbc").unwrap());
        assert!(
            resolve_for_theme_mode("theme = Kanagawa Wave", || {
                panic!("single themes should not query system appearance")
            })
            .is_ok()
        );
        for invalid in [
            "theme = dark:Kanagawa Wave",
            "theme = dark:Kanagawa Wave,dark:Kanagawa Lotus",
            "theme = dark:Kanagawa Wave,light:",
            "theme = dark:Kanagawa Wave,light:MissingTheme",
            "theme = dark:Kanagawa Wave,light:Kanagawa Lotus,unknown:Foo",
        ] {
            assert!(resolve(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn cursor_text_preserves_theme_value_until_overridden_or_reset() {
        let source = "theme = Kanagawa Wave\nbackground = #123456\nfaint-opacity = 0.25\n";
        let p = resolve(source).unwrap().palette;
        assert_eq!(p.cursor, parse_hex("#dcd7ba").unwrap());
        assert_eq!(p.cursor_text, parse_hex("#1f1f28").unwrap());
        assert_eq!(p.faint_opacity, 0.25);
        let p = resolve(&format!("{source}cursor-text = #abcdef"))
            .unwrap()
            .palette;
        assert_eq!(p.cursor_text, parse_hex("#abcdef").unwrap());
        for reset in ["", "auto"] {
            let p = resolve(&format!("{source}cursor-text = {reset}"))
                .unwrap()
                .palette;
            assert_eq!(p.cursor_text, p.bg);
        }
    }

    /// Ghostty 缺省选区/光标语义(上游 generic.zig):未显式配置时
    /// 选区 = 前景/背景互换、光标 = 前景——动态跟随,非常量
    #[test]
    fn selection_and_cursor_follow_fg_bg_when_unset() {
        use alacritty_terminal::vte::ansi::Rgb;
        let s = resolve("").unwrap();
        assert_eq!(s.palette.selection_bg, s.palette.fg, "选区底 = 前景");
        assert_eq!(s.palette.selection_fg, s.palette.bg, "选区字 = 背景");
        assert_eq!(s.palette.cursor, s.palette.fg, "光标 = 前景");

        // 只改前景/背景:选区与光标跟着走(不是 DEFAULT 常量)
        let s = resolve("foreground = #123456\nbackground = #abcdef\n").unwrap();
        assert_eq!(
            s.palette.selection_bg,
            Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            }
        );
        assert_eq!(
            s.palette.selection_fg,
            Rgb {
                r: 0xab,
                g: 0xcd,
                b: 0xef
            }
        );
        assert_eq!(
            s.palette.cursor,
            Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            }
        );

        // 显式 selection-*/cursor-color:不被派生覆盖
        let s = resolve(
            "foreground = #123456\nbackground = #abcdef\nselection-background = #111111\ncursor-color = #222222\n",
        )
        .unwrap();
        assert_eq!(
            s.palette.selection_bg,
            Rgb {
                r: 0x11,
                g: 0x11,
                b: 0x11
            }
        );
        assert_eq!(
            s.palette.selection_fg,
            Rgb {
                r: 0xab,
                g: 0xcd,
                b: 0xef
            },
            "未显式的半边仍派生"
        );
        assert_eq!(
            s.palette.cursor,
            Rgb {
                r: 0x22,
                g: 0x22,
                b: 0x22
            }
        );
    }

    #[test]
    fn title_locks_and_empty_unlocks() {
        // Ghostty `title` 同义:设值锁定,置空解除
        let s = resolve("title = 我的终端").unwrap();
        assert_eq!(s.title.as_deref(), Some("我的终端"));
        let s = resolve("title = ").unwrap();
        assert_eq!(s.title, None, "空值=解除锁定");
    }

    /// `scrollback-limit`(T5):默认 10,000;显式覆盖;0..=1_000_000 外报值错误。
    #[test]
    fn scrollback_limit_has_default_range_and_override() {
        assert_eq!(Settings::default().scrollback_limit, 10_000);
        let s = resolve("scrollback-limit = 250000").unwrap();
        assert_eq!(s.scrollback_limit, 250_000);
        let s = resolve("scrollback-limit = 0").unwrap();
        assert_eq!(s.scrollback_limit, 0, "0 = 关回滚,合法");
        for bad in [
            "scrollback-limit = -1",
            "scrollback-limit = 1000001",
            "scrollback-limit = abc",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    /// 更新检查配置(Phase A):默认 notify/stable;两键各自解析与报错。
    #[test]
    fn update_check_policy_and_channel_parse_and_default() {
        assert_eq!(
            Settings::default().check_updates,
            crate::update::UpdatePolicy::Notify
        );
        assert_eq!(
            Settings::default().update_channel,
            crate::update::UpdateChannel::Stable
        );
        let s = resolve("check-updates = off\nupdate-channel = prerelease\n").unwrap();
        assert_eq!(s.check_updates, crate::update::UpdatePolicy::Off);
        assert_eq!(s.update_channel, crate::update::UpdateChannel::Prerelease);
        for bad in ["check-updates = maybe", "update-channel = nightly"] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_theme_is_value_error_not_ok() {
        let err = resolve("theme = nope\n").unwrap_err();
        assert!(err.values.iter().any(|v| v.contains("nope")));
        // 但 Settings 本身合成正常——Err 的存在让调用方保旧,语义够用
    }

    #[test]
    fn font_family_appends_and_size_bounds() {
        let s = resolve("font-family = JetBrains Mono\nfont-size = 16\n").unwrap();
        assert_eq!(
            s.font_families,
            vec!["JetBrains Mono"],
            "首个显式声明替换默认链"
        );

        assert_eq!(s.font_size_pt, 16.0);

        for bad in ["0", "144", "abc", "-3"] {
            let err = resolve(&format!("font-size = {bad}\n")).unwrap_err();
            assert!(!err.values.is_empty(), "font-size = {bad} 应报值错误");
        }
    }

    #[test]
    fn user_pairs_apply_in_order_last_wins() {
        let s = resolve("background = #111111\nbackground = #222222\n").unwrap();
        assert_eq!(
            (s.palette.bg.r, s.palette.bg.g, s.palette.bg.b),
            (0x22, 0x22, 0x22)
        );
    }

    #[test]
    fn parse_errors_are_reported_with_values() {
        let err = resolve("broken line\nfont-size = abc\n").unwrap_err();
        assert_eq!(err.parse.len(), 1, "行错误带行号");
        assert_eq!(err.values.len(), 1, "值错误同报");
    }

    #[test]
    fn last_theme_wins_for_repeated_key() {
        let s = resolve("theme = Dracula\ntheme = 3024 Day\n").unwrap();
        // 3024 Day 的 palette 0 = #090300 ≠ Dracula #21222c
        assert_eq!(s.palette.colors[0].b, 0x00, "后出现的 theme 生效");
    }

    #[test]
    fn extended_strip_visual_keys_parse_and_validate() {
        let src = "\
strip-title-maximized-extra-height = 8
strip-folder-icon-x = 14
strip-title-left = 40
strip-rail-top = 4
strip-rail-vertical-trim = 8
strip-pill-inset = 3
strip-tabs-left = 8
strip-tab-gap = 4
strip-tab-padding = 12
strip-plus-width = 40
strip-plus-button-size = 30
strip-plus-button-radius = 6
strip-plus-icon-size = 14
strip-shortcut-font-scale = 0.8
strip-active-tab-mix = 0.25
strip-rail-mix = 0.1
strip-hover-tab-mix = 0.08
strip-tab-border-mix = 0.3
strip-shortcut-hint-mix = 0.5
strip-button-hover-mix = 0.12
strip-new-tab-animation-duration = 250
";
        let s = resolve(src).unwrap();
        assert_eq!(s.strip.title_maximized_extra_h, 8.0);
        assert_eq!(s.strip.folder_icon_x, 14.0);
        assert_eq!(s.strip.title_left, 40.0);
        assert_eq!(s.strip.rail_top, 4.0);
        assert_eq!(s.strip.rail_vertical_trim, 8.0);
        assert_eq!(s.strip.pill_inset, 3.0);
        assert_eq!(s.strip.tabs_left, 8.0);
        assert_eq!(s.strip.tab_gap, 4.0);
        assert_eq!(s.strip.tab_pad, 12.0);
        assert_eq!(s.strip.plus_w, 40.0);
        assert_eq!(s.strip.plus_btn_size, 30.0);
        assert_eq!(s.strip.plus_btn_r, 6.0);
        assert_eq!(s.strip.plus_icon_size, 14.0);
        assert_eq!(s.strip.shortcut_font_scale, 0.8);
        assert_eq!(s.strip.active_tab_mix, 0.25);
        assert_eq!(s.strip.rail_mix, 0.1);
        assert_eq!(s.strip.hover_tab_mix, 0.08);
        assert_eq!(s.strip.tab_border_mix, 0.3);
        assert_eq!(s.strip.shortcut_hint_mix, 0.5);
        assert_eq!(s.strip.button_hover_mix, 0.12);
        assert_eq!(s.strip.new_tab_anim_ms, 250.0);
        assert!(s.strip.new_tab_anim_explicit);
        for bad in [
            "strip-active-tab-mix = 1.5",
            "strip-shortcut-font-scale = 2.0",
            "strip-title-left = -1",
            "strip-new-tab-animation-duration = 5000",
        ] {
            assert!(resolve(bad).is_err(), "{bad} should fail validation");
        }
    }

    /// F3-01:key-remap 的 apply 是 swap(对合)运算,同一源修饰位两条
    /// 声明均病态——精确重复/对偶声明复合为恒等互相抵消;同源异目标
    /// (ctrl=super + ctrl=alt)复合成 3-循环并不抵消。两类均报值错误,
    /// 不再静默失效;错误消息覆盖两种形态(抵消/循环)。别名
    /// (control/super/cmd…)归一化后同源位同样拒绝
    #[test]
    fn key_remap_duplicate_source_mod_is_value_error() {
        // 单条、不同源位组合照常生效(3-循环组合,非病态)
        let s = resolve("key-remap = ctrl=super\nkey-remap = alt=ctrl\n").unwrap();
        assert_eq!(s.key_remap.len(), 2);
        // 精确重复
        let err = resolve("key-remap = ctrl=super\nkey-remap = ctrl=super\n").unwrap_err();
        assert!(
            err.values
                .iter()
                .any(|v| v.contains("key-remap") && v.contains("重复")),
            "重复条目应报冲突,得 {err:?}"
        );
        // 对偶声明(ctrl=super + super=ctrl)swap 对两位置对称,同样抵消
        assert!(resolve("key-remap = ctrl=super\nkey-remap = super=ctrl\n").is_err());
        // 同源异目标(ctrl=super + ctrl=alt):3-循环不抵消,仍拒绝且
        // 错误消息按"构成循环"归因(而非"同一条 swap 抵消")
        let err = resolve("key-remap = ctrl=super\nkey-remap = ctrl=alt\n").unwrap_err();
        assert!(
            err.values
                .iter()
                .any(|v| v.contains("key-remap") && v.contains("循环")),
            "同源异目标应按循环归因,得 {err:?}"
        );
        // 别名同源(control → Ctrl)同样命中同源判定
        assert!(resolve("key-remap = ctrl=super\nkey-remap = control=alt\n").is_err());
        // 空值 clear 清表后重新声明不算重复
        assert!(resolve("key-remap = ctrl=super\nkey-remap =\nkey-remap = ctrl=super\n").is_ok());
    }

    /// F3-02:palette 值内空格(`palette = 0 = #…`)不再判值错误——
    /// 单键空格风格问题不得放大为整份用户配置启动时回退出厂默认
    #[test]
    fn palette_spaced_pair_is_not_a_value_error() {
        let s = resolve("palette = 0 = #ff5555\n").unwrap();
        assert_eq!(
            (
                s.palette.colors[0].r,
                s.palette.colors[0].g,
                s.palette.colors[0].b
            ),
            (0xff, 0x55, 0x55)
        );
        // 真非法值仍报错:索引越界、色值内部空格、非十六进制位
        assert!(resolve("palette = 16 = #ff5555\n").is_err());
        assert!(resolve("palette = 0 = #ff 5555\n").is_err());
        assert!(resolve("palette = 0 = #ff55zz\n").is_err());
    }
}
