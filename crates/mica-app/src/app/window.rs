//! Window creation, geometry/placement, DWM chrome, opacity, startup bootstrap,
//! deferred initialization, and the Win32 message loop.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::sync::mpsc;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

// WM_NCCALCSIZE uses the full window at normal size. Account for our
// own strip exactly once; round up so a fractional cell never loses a column.
pub(super) fn initial_window_rect(settings: &Settings, metrics: &FontMetrics) -> RECT {
    if let Some((width, height)) = settings.window_size_pixels {
        return RECT {
            right: i32::from(width),
            bottom: i32::from(height),
            ..Default::default()
        };
    }
    let strip = mica_render::frame::StripMetrics::from_scale_cfg(
        DPI_SCALE.with(std::cell::Cell::get),
        &settings.strip,
    );
    let strip_h = if strip.hide_single {
        strip.title_h
    } else {
        strip.h
    };
    let scale = DPI_SCALE.with(std::cell::Cell::get);
    RECT {
        right: (f32::from(settings.window_width) * metrics.cell_width
            + 2.0 * settings.window_padding_x * scale)
            .ceil() as i32,
        bottom: (f32::from(settings.window_height) * metrics.line_height
            + 2.0 * settings.window_padding_y * scale)
            .ceil() as i32
            + strip_h.ceil() as i32,
        ..Default::default()
    }
}

/// 纯尺寸规则:请求外框约束到**已成功读取的正尺寸工作区**。
/// monitor 查询失败不进这里(fit 前值已由调用方保证为正),
/// 也不表达位置——位置约束见 [`constrained_window_placement`]。
pub(super) fn fit_outer_size(request: (i32, i32), work: (i32, i32)) -> (i32, i32) {
    (request.0.min(work.0).max(1), request.1.min(work.1).max(1))
}

/// Monitor work area in physical pixels for the PMv2 window thread.
fn monitor_work_area(monitor: HMONITOR) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
            return None;
        }
        let w = mi.rcWork;
        (w.right > w.left && w.bottom > w.top).then_some((w.left, w.top, w.right, w.bottom))
    }
}

pub(super) fn maximized_client_rect(proposed: RECT) -> RECT {
    let monitor = unsafe { MonitorFromRect(&proposed, MONITOR_DEFAULTTONEAREST) };
    let Some((left, top, right, bottom)) = monitor_work_area(monitor) else {
        return proposed;
    };
    let client = RECT {
        left: proposed.left.max(left),
        top: proposed.top.max(top),
        right: proposed.right.min(right),
        bottom: proposed.bottom.min(bottom),
    };
    if client.right > client.left && client.bottom > client.top {
        client
    } else {
        proposed
    }
}

/// 落位约束:初始外框请求按所在显示器工作区收敛,`initial_window_rect`
/// 仍只表达配置(不碰 Settings/用户文件)。
/// - 尺寸:自己按工作区裁,而不是交给 OS 默认 max track——小屏 runner
///   上后者把 2032×1041 压成屏幕+边距(1044×788 实证),行为不可述;
/// - 位置:自动落位(光标屏 +60 偏移)在缩窗后可能越出工作区,起点一并
///   收回;显式 window-position 信任用户坐标(多屏自由摆,负坐标合法)。
///
/// monitor 查询失败:eprintln 诊断并保留请求(尺寸不缩、位置取当前
/// 矩形),既有 OS 兜底仍在——失败不是 1×1 窗口。
pub(super) fn constrained_window_placement(hwnd: HWND, request: RECT, auto_position: bool) -> RECT {
    // SAFETY: 只读几何查询;SetWindowPos 由调用方执行
    unsafe {
        let mut current = RECT::default();
        if GetWindowRect(hwnd, &mut current).is_err() {
            eprintln!(
                "[window] GetWindowRect 失败,保留请求外框 {}x{}(原点 0,0)",
                request.right - request.left,
                request.bottom - request.top
            );
            return request;
        }
        let mut placed = RECT {
            left: current.left,
            top: current.top,
            right: current.left + request.right - request.left,
            bottom: current.top + request.bottom - request.top,
        };
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let Some((wl, wt, wr, wb)) = monitor_work_area(monitor) else {
            eprintln!(
                "[window] 工作区查询失败,保留请求外框 {}x{}(OS max track 兜底)",
                placed.right - placed.left,
                placed.bottom - placed.top
            );
            return placed;
        };
        let (w, h) = fit_outer_size(
            (placed.right - placed.left, placed.bottom - placed.top),
            (wr - wl, wb - wt),
        );
        placed.right = placed.left + w;
        placed.bottom = placed.top + h;
        if auto_position {
            // 缩窗后起点收回工作区:上压右/下边界,下托左/上边界
            placed.left = placed.left.min(wr - w).max(wl);
            placed.top = placed.top.min(wb - h).max(wt);
            placed.right = placed.left + w;
            placed.bottom = placed.top + h;
        }
        placed
    }
}

/// resize 拖拽边宽(逻辑 6px 随 DPI)
pub(super) fn resize_border() -> i32 {
    (6.0 * DPI_SCALE.with(std::cell::Cell::get)) as i32
}

/// 光标所在显示器工作区(物理像素);None = 查询失败。
fn cursor_workarea() -> Option<RECT> {
    // SAFETY: 只读查询
    unsafe {
        let mut pt = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt).ok()?;
        let mon = windows::Win32::Graphics::Gdi::MonitorFromPoint(
            pt,
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
        );
        let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
            cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
            ..Default::default()
        };
        if !windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        Some(mi.rcWork)
    }
}

/// 光标所在显示器工作区的左上偏移(#41 落位锚):混合 DPI 多屏下
/// CW_USEDEFAULT 可能落在边界另一侧,大窗口 majority 跨屏被系统重派
/// → WM_DPICHANGED 按建议矩形缩水;锚定光标屏创建则全程同屏。
/// 失败(极小概率 API 挂)回落 CW_USEDEFAULT 语义(返回原值)
fn cursor_workarea_origin() -> (i32, i32) {
    cursor_workarea().map_or((CW_USEDEFAULT, CW_USEDEFAULT), |w| {
        (w.left + 60, w.top + 60)
    })
}

/// 副窗级联序号(B2):每个新副窗 +1,进程级单调。
static CASCADE_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// B2 级联落位(纯函数):第 n 个副窗相对锚点 +28n/+28n,越出工作区
/// (锚点外留 60px 边裕)后取模回卷——不再每窗完全同位堆叠。
pub(super) fn cascade_position(anchor: (i32, i32), work: RECT, index: usize) -> (i32, i32) {
    let usable_w = i64::from(work.right - work.left - 60).max(1);
    let usable_h = i64::from(work.bottom - work.top - 60).max(1);
    let step = 28 * index as i64;
    (
        anchor.0 + (step % usable_w) as i32,
        anchor.1 + (step % usable_h) as i32,
    )
}

/// 副窗落位:光标屏工作区锚点 + 级联偏移(每窗 +28px 回卷)。
fn secondary_cascade_origin() -> (i32, i32) {
    match cursor_workarea() {
        Some(work) => {
            let index = CASCADE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            cascade_position((work.left + 60, work.top + 60), work, index)
        }
        None => (CW_USEDEFAULT, CW_USEDEFAULT),
    }
}

/// #78 整窗透明(WS_EX_LAYERED + LWA_ALPHA):true = 透明档(DIM),
/// false = 不透明(摘 LAYERED,回到普通合成)。渲染管线零改动——
/// DWM 在合成层打折;文字同步半透明是 v1 接受的差异(per-pixel
/// composition swapchain 留后续增强)
pub(super) fn apply_window_alpha(hwnd: HWND, translucent: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongPtrW,
        WS_EX_LAYERED,
    };
    WINDOW_TRANSLUCENT.with(|t| t.set(translucent));
    // SAFETY: 样式位与分层属性读写;失败静默(老系统降级不透明)
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as usize;
        if translucent {
            let alpha = WINDOW_ALPHA_DIM.with(std::cell::Cell::get);
            if style & WS_EX_LAYERED.0 as usize == 0 {
                let _ = SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    (style | WS_EX_LAYERED.0 as usize) as isize,
                );
            }
            let _ = SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                alpha,
                LWA_ALPHA,
            );
        } else if style & WS_EX_LAYERED.0 as usize != 0 {
            // 摘位前先恢复全不透明,避免窗口僵在半透明
            let _ = SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            );
            let _ = SetWindowLongPtrW(
                hwnd,
                GWL_EXSTYLE,
                (style & !(WS_EX_LAYERED.0 as usize)) as isize,
            );
        }
    }
}

/// 将当前配置的背景图与混合强度同步到指定 GPU 渲染器(启动/副窗/设备重建共用)。
pub(super) fn sync_background_image(renderer: &mut Renderer) {
    let path = BG_IMG_PATH.with(|b| b.borrow().clone());
    let alpha = BG_IMG_ALPHA.with(std::cell::Cell::get);
    if let Err(e) = renderer.set_background_image(path.as_deref().map(std::path::Path::new), alpha)
    {
        eprintln!("[bg] {e}");
    }
}

/// 将 Settings 播种到当前窗口线程的所有 TLS 槽(主窗/副窗共享单源)。
/// 返回是否以半透明态启动(`background-opacity != 1.0`)。
fn seed_window_settings(settings: &Settings) -> bool {
    KEYMAP.with(|k| *k.borrow_mut() = settings.keymap.clone());
    TITLE_LOCK.with(|t| *t.borrow_mut() = settings.title.clone());
    MOUSE_HIDE_ON_TYPE.with(|m| m.set(settings.mouse_hide_while_typing));
    COPY_ON_SELECT.with(|c| c.set(settings.copy_on_select));
    RIGHT_CLICK_PASTE.with(|r| r.set(settings.mouse_right_click == MouseRightClick::Paste));
    KEY_REMAP.with(|k| *k.borrow_mut() = settings.key_remap.clone());
    let dim = if (settings.background_opacity - 1.0).abs() < f32::EPSILON {
        217 // 未配置:0.85 默认档
    } else {
        (settings.background_opacity.clamp(0.05, 1.0) * 255.0) as u8
    };
    let bg_alpha = if (settings.background_opacity - 1.0).abs() < f32::EPSILON {
        0.9
    } else {
        settings.background_opacity
    };
    BG_IMG_PATH.with(|b| *b.borrow_mut() = settings.background_image.clone());
    BG_IMG_ALPHA.with(|a| a.set(bg_alpha));
    WINDOW_ALPHA_DIM.with(|a| a.set(dim));
    WINDOW_BACKDROP.with(|b| b.set(settings.window_backdrop));
    WINDOW_BG_OPACITY.with(|o| o.set(settings.background_opacity));
    let start_translucent = settings.window_backdrop
        == mica_core::config::settings::WindowBackdrop::None
        && (settings.background_opacity - 1.0).abs() >= f32::EPSILON;
    WINDOW_TRANSLUCENT.with(|t| t.set(start_translucent));
    // 光标闪烁(D20):默认不闪;cursor-blink = true 时窗口创建后开定时器
    CURSOR_BLINK.with(|b| b.set(settings.cursor_blink));
    TAB_SEED.with(|s| *s.borrow_mut() = (settings.font_families.clone(), settings.font_size_pt));
    SCROLLBACK_LIMIT.with(|l| l.set(settings.scrollback_limit));
    SESSION_COMMAND.with(|s| *s.borrow_mut() = settings.command.clone());
    CONTENT_PADDING
        .with(|p| *p.borrow_mut() = (settings.window_padding_x, settings.window_padding_y));
    UNFOCUSED_SPLIT_OPACITY.with(|opacity| opacity.set(settings.unfocused_split_opacity));
    QUICK_TERMINAL_HEIGHT.with(|h| h.set(settings.quick_terminal_height));
    QUICK_TERMINAL_KEY.with(|k| *k.borrow_mut() = settings.quick_terminal_key.clone());
    STRIP_CFG.with(|c| *c.borrow_mut() = settings.strip.clone());
    CURRENT_PALETTE.with(|p| *p.borrow_mut() = settings.palette);
    super::update::seed_from_settings(settings);
    start_translucent
}

/// Compute per-pixel background alpha for native Win11 DWM backdrop modes.
/// Keeps text and cursor at alpha 1.0 while frosting background surfaces.
pub(super) fn effective_backdrop_alpha(
    backdrop: mica_core::config::settings::WindowBackdrop,
    background_opacity: f32,
) -> f32 {
    use mica_core::config::settings::WindowBackdrop;
    let is_default_opacity = (background_opacity - 1.0).abs() < f32::EPSILON;
    match backdrop {
        WindowBackdrop::None => 1.0,
        WindowBackdrop::Mica => {
            if is_default_opacity {
                0.80
            } else {
                background_opacity.clamp(0.45, 0.96)
            }
        }
        WindowBackdrop::Acrylic => {
            if is_default_opacity {
                0.68
            } else {
                background_opacity.clamp(0.35, 0.94)
            }
        }
    }
}

/// Apply native Windows 11 DWM backdrop material (`none` / `mica` / `acrylic`)
/// and synchronize the `wgpu` swapchain alpha mode + per-pixel surface alpha.
/// Gracefully falls back to opaque on older Windows builds or adapters without
/// `CompositeAlphaMode::PreMultiplied`.
pub(super) fn apply_window_backdrop(
    hwnd: HWND,
    backdrop: mica_core::config::settings::WindowBackdrop,
    background_opacity: f32,
) {
    use mica_core::config::settings::WindowBackdrop;
    use windows::Win32::Graphics::Dwm::{
        DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DwmExtendFrameIntoClientArea,
    };
    use windows::Win32::UI::Controls::MARGINS;

    WINDOW_BACKDROP.with(|b| b.set(backdrop));
    WINDOW_BG_OPACITY.with(|o| o.set(background_opacity));

    let enable = backdrop != WindowBackdrop::None;
    if enable {
        // Native DWM handles frosted translucency per-pixel; remove legacy whole-window
        // LWA_ALPHA so terminal text and cursor stay 100% sharp and opaque.
        apply_window_alpha(hwnd, false);
    }

    let margin = if enable { -1 } else { 0 };
    let margins = MARGINS {
        cxLeftWidth: margin,
        cxRightWidth: margin,
        cyTopHeight: margin,
        cyBottomHeight: margin,
    };
    let sb_type: i32 = match backdrop {
        WindowBackdrop::None => DWMSBT_NONE.0,
        WindowBackdrop::Mica => DWMSBT_MAINWINDOW.0,
        WindowBackdrop::Acrylic => DWMSBT_TRANSIENTWINDOW.0,
    };
    // SAFETY: Standard DWM window frame extension & Win11 system backdrop attribute;
    // returns an error HRESULT on unsupported OS builds which is safely ignored.
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            std::ptr::from_ref(&sb_type).cast(),
            std::mem::size_of_val(&sb_type) as u32,
        );
    }

    let desired_alpha = effective_backdrop_alpha(backdrop, background_opacity);
    GPU.with(|g| {
        if let Some(gpu) = g.borrow_mut().as_mut() {
            let caps = gpu
                .wgpu_surface
                .get_capabilities(&gpu.shared.context().adapter);
            let can_premul = enable
                && caps
                    .alpha_modes
                    .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
            let target_mode = if can_premul {
                wgpu::CompositeAlphaMode::PreMultiplied
            } else if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
                wgpu::CompositeAlphaMode::Opaque
            } else {
                gpu.config.alpha_mode
            };
            if gpu.config.alpha_mode != target_mode {
                gpu.config.alpha_mode = target_mode;
                gpu.shared.configure_surface(&gpu.wgpu_surface, &gpu.config);
            }
            gpu.renderer
                .set_surface_alpha(if can_premul { desired_alpha } else { 1.0 });
        }
    });
}

pub(super) fn apply_theme_chrome(hwnd: HWND, palette: &Palette) {
    let bg = palette.bg;
    let dark = i32::from(mica_render::color::relative_luminance([bg.r, bg.g, bg.b]) < 0.5);
    // SAFETY: DWM copies this window attribute value during the call.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&dark).cast(),
            std::mem::size_of_val(&dark) as u32,
        );
    }
}

/// Fold the non-client area and apply the DWM border and corner preferences.
unsafe fn configure_window_chrome(hwnd: HWND, palette: &Palette) {
    // 创建即折叠原生边框(Win11 实测):创建路径里 NCCALCSIZE 先按默认
    // 计算落框,折叠(返回 0)仅在 FRAMECHANGED 强制重算时应用——不补
    // 这一发,窗口顶着原生标题栏+边框运行,与 strip 自绘的 caption
    // 形成双 chrome(用户实测 offset X=8/Y=30,2026-10-06 UI 对标首日)
    let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
        hwnd,
        None,
        0,
        0,
        0,
        0,
        windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
    );

    apply_theme_chrome(hwnd, palette);
    // 外框描边移除(2026-10-07 用户裁定:不要任何描边)——Win11 默认
    // 给窗口一圈 1px 边线,DWMWA_COLOR_NONE 关掉
    let no_border: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
    let _ = DwmSetWindowAttribute(
        hwnd,
        windows::Win32::Graphics::Dwm::DWMWA_BORDER_COLOR,
        &no_border as *const u32 as *const std::ffi::c_void,
        std::mem::size_of::<u32>() as u32,
    );
    // 圆角(Win11 DWM):NCCALCSIZE 自绘帧下默认策略不保证圆角,显式
    // 声明 ROUND(最大化时 DWM 自动去圆,无需处理)
    let corner: i32 = windows::Win32::Graphics::Dwm::DWMWCP_ROUND.0;
    let _ = DwmSetWindowAttribute(
        hwnd,
        windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE,
        &corner as *const i32 as *const std::ffi::c_void,
        std::mem::size_of::<i32>() as u32,
    );
}

/// 创建窗口、折叠边框/DWM 视觉、播种首屏 DPI 并按工作区约束落位。
/// 字体度量初始化失败时弹窗并销毁窗口,返回 None。
unsafe fn create_and_place_window(
    hinstance: HINSTANCE,
    settings: &Settings,
    is_primary: bool,
    drop_at: Option<POINT>,
) -> Option<HWND> {
    // 窗口先建(哑尺寸):DPI 播种需要 hwnd,而字体 router 的 pt 又要
    // 乘 DPI_SCALE;精确网格尺寸在播种后 SetWindowPos 定。
    // 落位优先级(#89):主窗 window-position 配置 > 光标屏锚定(#41);
    // 副窗 = 光标屏锚点 + 级联偏移(B2,每窗 +28px 回卷)
    let (wx, wy) = if let Some(pt) = drop_at {
        (pt.x - 40, pt.y - 16)
    } else if is_primary {
        settings
            .window_position
            .unwrap_or_else(cursor_workarea_origin)
    } else {
        secondary_cascade_origin()
    };
    let title = HSTRING::from("Mica");
    // B2:副窗创建失败优雅降级(记日志返回 None),不再 expect 崩进程
    let hwnd = match CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("mica_app_class"),
        &title,
        WS_OVERLAPPEDWINDOW,
        wx,
        wy,
        900,
        560,
        None,
        None,
        Some(hinstance),
        None,
    ) {
        Ok(hwnd) => hwnd,
        Err(error) => {
            eprintln!(
                "[window] CreateWindowExW 失败({error})——{}窗口放弃创建",
                if is_primary { "主" } else { "副" }
            );
            return None;
        }
    };

    configure_window_chrome(hwnd, &settings.palette);

    // 首屏 DPI 播种(M5b/T4):窗口落在高 DPI 屏时,首建即正确字号
    {
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        if dpi != 96 {
            if is_primary {
                eprintln!(
                    "[dpi] 启动于 {dpi} DPI 屏(初始即按 x{:.2} 缩放)",
                    dpi as f32 / 96.0
                );
            }
            DPI_SCALE.with(|d| d.set(dpi as f32 / 96.0));
        }
    }

    // 精确网格尺寸(此刻 DPI 已播、字体可按屏缩放):COLS×ROWS 反推
    // 外框并落位。度量 router 用后即弃——首标签在 start_tab_with_profile
    // 里按 TAB_SEED/scaled_pt 另建,度量同源一致
    {
        let families: Vec<&str> = if settings.font_families.is_empty() {
            DEFAULT_FAMILIES.to_vec()
        } else {
            settings.font_families.iter().map(String::as_str).collect()
        };
        let (metrics, families_in_use) =
            match DwriteRouter::measure_metrics(scaled_pt(settings.font_size_pt), &families) {
                Ok(pair) => pair,
                Err(error) => {
                    warn_box(&format!("Font/atlas resource unavailable: {error}"));
                    // WM_DESTROY decrements the count, even before registration.
                    super::window_created();
                    let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                    return None;
                }
            };
        if is_primary {
            eprintln!("font families in use: {families_in_use:?}");
            eprintln!(
                "[dpi] 初始网格 cw={} lh={}(pt={} ×{})",
                metrics.cell_width,
                metrics.line_height,
                settings.font_size_pt,
                DPI_SCALE.with(std::cell::Cell::get)
            );
        }
        let rect = initial_window_rect(settings, &metrics);
        // 请求外框按所在屏工作区收敛;主窗显式 window-position 信任用户坐标,
        // 自动落位与副窗在缩窗后收回工作区内
        let auto_position = !is_primary || settings.window_position.is_none();
        let rect = constrained_window_placement(hwnd, rect, auto_position);
        let mut swp_flags = windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER;
        if is_primary {
            swp_flags |= windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE;
        }
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            swp_flags,
        );
        if is_primary {
            eprintln!(
                "[dpi] 落位窗口 {}x{}",
                rect.right - rect.left,
                rect.bottom - rect.top
            );
        }
    }

    Some(hwnd)
}

/// 主窗/副窗共用的完整窗口初始化链:TLS 播种 → 创窗落位 → 定时器 →
/// 进程级注册 → GPU → (主窗 IPC) → 首标签 → 背景/透明度 → 首帧显窗。
unsafe fn bootstrap_window(
    hinstance: HINSTANCE,
    settings: &Settings,
    is_primary: bool,
    drop_at: Option<POINT>,
    t0: Option<std::time::Instant>,
    cwd: Option<&str>,
) -> Option<(HWND, SharedHwnd)> {
    let start_translucent = seed_window_settings(settings);
    let hwnd = create_and_place_window(hinstance, settings, is_primary, drop_at)?;

    if CURSOR_BLINK.with(std::cell::Cell::get) {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 1, 500, None);
    }
    // 子进程退出轮询(M5b/T3):1s 粒度,独立于光标闪烁(默认不闪也要探退出)
    let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 3, 1000, None);

    // T5/T7:后台线程共用的窗口哨兵,窗口创建后建立(两个线程都要投递)
    let hwnd_slot: SharedHwnd = Arc::new(Mutex::new(Some(hwnd.0 as isize)));
    SHARED_HWND.with(|s| *s.borrow_mut() = Some(Arc::clone(&hwnd_slot)));
    window_ipc::register(hwnd);
    window_registry::register(&hwnd_slot); // T04:进程级窗口表
    super::window_created();

    let gpu = match init_window_gpu(hwnd) {
        Ok(gpu) => gpu,
        Err(error) => {
            warn_box(&format!("GPU atlas resource unavailable: {error}"));
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            return None;
        }
    };
    GPU.with(|g| *g.borrow_mut() = Some(gpu));

    if drop_at.is_none() {
        let mut hydrated_from_mux = false;
        // C3:进程级附着队列——主窗 attach-all / mux 模式下的新副窗专属槽
        if let Some(target) = mux_bridge::take_window_attach() {
            let (focus_target, create_window) = match target {
                mux_bridge::MuxAttachTarget::AttachAll { focus_pane_id } => (focus_pane_id, false),
                mux_bridge::MuxAttachTarget::NewWindow => (None, true),
            };
            match mux_bridge::attach(hwnd, Arc::clone(&hwnd_slot), focus_target, create_window) {
                Ok(hydrated) => hydrated_from_mux = hydrated,
                Err(e) => {
                    eprintln!("[mux] attach failed, falling back to local tab: {e}");
                }
            }
        }
        if hydrated_from_mux {
            // Tabs & splits already hydrated from mica-mux; skip blank default tab.
        } else if let Some(req) = INITIAL_REQUEST.with(|r| r.borrow_mut().take()) {
            let allowed = INITIAL_DEADLINE.with(|d| {
                d.get()
                    .is_none_or(|deadline| std::time::Instant::now() < deadline)
            });
            let response = if !allowed {
                IpcResponse::error(req.id, IpcError::Timeout)
            } else {
                match start_tab_with_options(hwnd, &req) {
                    Ok(info) => {
                        IpcResponse::applied_with_data(req.id, serde_json::to_value(info).unwrap())
                    }
                    Err(error) => IpcResponse::error(req.id, error),
                }
            };
            let failed = response.status == mica_core::ipc::IpcStatus::Error;
            INITIAL_RESPONSE.with(|r| *r.borrow_mut() = Some(response));
            if failed {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                return None;
            }
        } else {
            let profile = std::env::var("MICA_START_PROFILE").ok();
            if profile.is_some() {
                std::env::remove_var("MICA_START_PROFILE");
            }
            let _ = start_tab_with_profile(hwnd, profile.as_deref(), cwd);
        }
    }
    // GPU 建后补一次 clear_color 与背景图(create_tab 不碰窗口资源)
    GPU.with(|g| {
        if let Some(gpu) = g.borrow_mut().as_mut() {
            gpu.renderer.set_clear_color(&settings.palette);
            if settings.background_image.is_some() {
                sync_background_image(&mut gpu.renderer);
            }
        }
    });
    apply_window_backdrop(hwnd, settings.window_backdrop, settings.background_opacity);
    if start_translucent {
        apply_window_alpha(hwnd, true);
    }

    // 首帧显式化 + 显窗后置(避免未初始化 swapchain 白底闪屏)
    draw_frame();
    if let Some(t0) = t0
        && std::env::var_os("MICA_DEBUG_TIMING").is_some()
    {
        eprintln!(
            "[timing] run→首帧 {}ms(含窗口/GPU/首标签)",
            t0.elapsed().as_millis()
        );
    }
    if drop_at.is_none() {
        let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
    window_ipc::mark_ready(hwnd);
    Some((hwnd, hwnd_slot))
}

/// Mode 2 GUI entry point: attaches this window to `mica-mux`'s binary GUI channel,
/// hydrates any live panes & persisted layout snapshot, and optionally focuses `focus_pane_id`.
/// C3:附着目标存进程级(副窗创建跨线程可取),不再走主线程 TLS。
pub fn run_attach_mux(focus_pane_id: Option<u64>) {
    mux_bridge::enable_mux_mode(focus_pane_id);
    run();
}

pub fn run() {
    // F9-03:主线程登记为 UI 线程——panic hook 据此区分致命(UI:模态 +
    // minidump)与后台子组件故障(非模态,进程继续运行)
    crash::register_ui_thread();
    // #59 启动计时锚(exec 起点近似;MICA_DEBUG_TIMING 门控输出分段)
    let t0 = std::time::Instant::now();
    // Take process startup metadata before any PTY can inherit private response paths.
    let start_request = std::env::var("MICA_START_REQUEST").ok();
    let start_response = std::env::var_os("MICA_START_RESPONSE");
    unsafe {
        std::env::remove_var("MICA_START_REQUEST");
        std::env::remove_var("MICA_START_RESPONSE");
    }
    if let Some(raw) = start_request {
        match serde_json::from_str::<IpcRequest>(&raw) {
            Ok(req) => INITIAL_REQUEST.with(|r| *r.borrow_mut() = Some(req)),
            Err(_) => {
                if let Some(path) = start_response {
                    let _ = std::fs::write(
                        path,
                        serde_json::to_vec(&IpcResponse::error(0, IpcError::BadJson)).unwrap(),
                    );
                }
                return;
            }
        }
    }

    // ConPTY 宿主消毒(1.0.6 + #189):剔除第三方 OpenConsole 目录,保留随包集成的
    // conpty.dll + OpenConsole.exe 目录——必须在一切 spawn 之前执行。
    match mica_core::pty::sanitize_conpty_host_path() {
        mica_core::pty::ConptyHostMode::Bundled { dir } => {
            eprintln!("[pty] ConPTY host: bundled ({})", dir.display());
        }
        mica_core::pty::ConptyHostMode::System => {
            eprintln!("[pty] ConPTY host: system (kernel32.dll)");
            // 一次性提示(首个窗口出现后经弹窗延迟队列弹出,不阻塞启动;
            // 删除配置目录下 conpty-system-notice-shown 可重新触发)。
            if mica_core::pty::conpty_system_notice_pending() {
                mica_core::pty::mark_conpty_system_notice_shown();
                SYSTEM_CONPTY_NOTICE_DUE.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }
    // A fresh child has its own profile cache. Resolve explicit WSL profiles
    // before creating a UI thread; cache-only lookup would race its discovery.
    let profile_error = INITIAL_REQUEST.with(|request| {
        let request = request.borrow();
        let req = request.as_ref()?;
        if req.command.is_some() {
            return None;
        }
        let name = req.profile.as_deref()?;
        match mica_core::profile::find_profile(name, Duration::from_millis(750)) {
            Ok(Some(_)) => None,
            Ok(None) => Some(IpcResponse::error(req.id, IpcError::BadProfile)),
            Err(_) => Some(IpcResponse::error(req.id, IpcError::Timeout)),
        }
    });
    if let Some(response) = profile_error {
        if let Some(path) = start_response {
            let _ = std::fs::write(path, serde_json::to_vec(&response).unwrap());
        }
        return;
    }

    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW").0);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            // CS_DBLCLKS:双击翻译成 WM_LBUTTONDBLCLK(选择词/行语义的地基)
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON::default(),
            hCursor: LoadCursorW(None, windows::Win32::UI::WindowsAndMessaging::IDC_ARROW)
                .expect("no arrow cursor"),
            hbrBackground: HBRUSH::default(), // 客户区由 wgpu 每帧清屏
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("mica_app_class"),
            hIconSm: HICON::default(),
        };
        assert_ne!(RegisterClassExW(&wc), 0, "RegisterClassExW failed");
        // Reserve the process-wide pipe before the expensive GPU bootstrap.
        // Simultaneous first launches may race this reservation; the loser
        // forwards exactly its original request and returns its real response.
        match ipc::serve() {
            Ok(()) => {
                events::serve();
            }
            Err(true) => {
                let req = INITIAL_REQUEST
                    .with(|r| r.borrow_mut().take())
                    .unwrap_or_else(|| IpcRequest::new(0, "activate"));
                let response = ipc::send_request(&req, 10_000)
                    .unwrap_or_else(|e| IpcResponse::error(req.id, e));
                if let Some(path) = start_response {
                    let _ = std::fs::write(path, serde_json::to_vec(&response).unwrap());
                }
                return;
            }
            Err(false) => {}
        }

        // T4:字号与字体链来自配置(%APPDATA%\mica\config;缺失 = 全默认)
        let settings = load_settings();
        let window = bootstrap_window(hinstance, &settings, true, None, Some(t0), None);
        if let Some(path) = start_response {
            let response = INITIAL_RESPONSE
                .with(|r| r.borrow_mut().take())
                .unwrap_or_else(|| IpcResponse::error(0, IpcError::SpawnFailed));
            let _ = std::fs::write(path, serde_json::to_vec(&response).unwrap());
        }
        let Some((hwnd, hwnd_slot)) = window else {
            return;
        };

        // #109:watcher 是进程级服务,必须在消息循环能够关闭主窗前建立。
        // 保留首帧优先,但不能留给随主窗 timer 7 一起消失的延迟初始化。
        if let Some(reload) = spawn_config_watcher() {
            *CONFIG_WATCHER.lock().unwrap_or_else(|e| e.into_inner()) = Some(reload);
        }

        // #59 非关键初始化推迟:首帧已上屏,余下(COM/进程枚举/wsl.exe/
        // 第二个 GPU surface)经一拍定时器在主线程补做——
        // TLS 安全(全主线程),用户感知 = 首帧即此前的全部等待
        // Debug-only controlled startup timing for the early-main-close regression.
        // Release builds always retain the normal 100ms deferred initialization.
        let deferred_ms = if cfg!(debug_assertions) {
            std::env::var("MICA_TEST_DEFER_INIT_MS")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|ms| (100..=60_000).contains(ms))
                .unwrap_or(100)
        } else {
            100
        };
        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 7, deferred_ms, None);
        START_T0.with(|c| c.set(Some(t0)));
        if take_system_conpty_notice() {
            queue_system_conpty_notice();
        }
        message_loop(hwnd_slot);
    }

    // 多窗口寿命(2026-10-12;B2 2026-12):主窗退出序已毕(其标签已拆、
    // watcher 已停),副窗各在各线程;计数归零(条件变量,零轮询)才让
    // main 返回(进程退出)。期间主线程纯 park,不再拥有任何窗口资源
    wait_all_windows_closed();
    // F9-02:进程确定退出(计数归零)——先关门(此后一切新窗口创建请求
    // 当场拒绝),再做收尾
    set_process_exiting(true);
    // F9-01/F9-02 确权:主线程在计数归零(WM_DESTROY)即被唤醒,此刻
    // 在途窗口线程的 bootstrap(含 PTY spawn 与注册表登记)尚未完成。
    // 限时等待其收尾;超时 = bootstrap 卡死(GPU 初始化等),确认放弃
    // (进程即将退出,不能无限等;放弃窗口的会话记录按"未确认"保留,
    // 见 orphan::clear_sessions_for_exit)
    wait_bootstrap_done(Duration::from_secs(2));
    // F9-02:复查 window_count——在途 bootstrap 完成会带来"幽灵 +1"
    // (无人等待也无人消费);短暂等待其自然销毁,仍存活则确认放弃
    if window_count() > 0 {
        wait_all_windows_closed_timeout(Duration::from_secs(1));
        let remaining = window_count();
        if remaining > 0 {
            eprintln!(
                "[exit] 放弃 {remaining} 个退出尾段的在途窗口(进程即将退出,其会话记录留给下次启动 sweep)"
            );
        }
    }
    // B1:最后一窗已关——收尾 QT 专属线程(投 WM_CLOSE → 注销热键 +
    // 回收会话,join 等它退出),再清孤儿注册表
    quickterm::shutdown_dedicated();
    // F9-01:清孤儿注册表前限时等待 pty-reaper 排空(见该函数)——
    // 排空失败时保留未确认记录,不再无差别清账
    orphan::clear_sessions_for_exit();
    // #124 诊断:主线程离开 park 即将 process::exit——此后仍不退出 =
    // CRT/DLL 卸载(loader lock)卡死,不是窗口逻辑
    eprintln!("[exit] 主线程离开 park,run() 返回,即将 process::exit");
}

/// 在途窗口 bootstrap 计数(F9-02):窗口线程启动 +1,`bootstrap_window`
/// 返回(成功或失败)-1。run() 尾部限时等待归零 = 无窗口线程仍处半启动
/// 态;此后 window_count 的变化只可能是已完成 bootstrap 的"幽灵窗"。
static BOOTSTRAPS_IN_FLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 限时等待在途窗口 bootstrap 收尾。返回 false = 超时(仍有半启动线程)。
fn wait_bootstrap_done(budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    while BOOTSTRAPS_IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) > 0 {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// 窗口线程 bootstrap 阶段的 RAII 计数守卫(panic 安全:unwind 也归还)。
struct BootstrapGuard;
impl BootstrapGuard {
    fn enter() -> Self {
        BOOTSTRAPS_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}
impl Drop for BootstrapGuard {
    fn drop(&mut self) {
        BOOTSTRAPS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// 起新窗口(2026-10-12 多窗口):新线程跑与主窗同构的窗口创建序——
/// 窗口级状态(GPU/TABS/strip TLS)全线程本地,天然隔离;类已注册、
/// IPC 服务/配置 watcher/孤儿清理/Quick Terminal 留在主窗(副窗不重复起)。
/// 主窗退出序后 park 等计数归零(见 run() 尾),副窗随最后一窗关闭退出。
pub(super) fn spawn_window() {
    spawn_window_impl(None, active_reported_cwd());
}

// A hidden destination owns no PTY until the source accepts its offer.
struct EmptyWindow(SharedHwnd);

impl Drop for EmptyWindow {
    fn drop(&mut self) {
        if let Some(raw) = *self.0.lock().unwrap() {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as _)),
                    WM_APP_CLOSE_EMPTY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

thread_local! {
    static DETACHING: RefCell<Vec<(u64, mpsc::Receiver<EmptyWindow>)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn detach_live_tab(id: u64, pos: POINT) {
    let Some(source) = SHARED_HWND.with(|s| s.borrow().clone()) else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    if DETACHING.with(|d| {
        let mut pending = d.borrow_mut();
        if pending.iter().any(|(tab, _)| *tab == id) {
            return false;
        }
        pending.push((id, rx));
        true
    }) {
        spawn_window_impl(Some((pos, source, tx)), None);
    }
}

pub(super) fn finish_detach() {
    let mut ready = Vec::new();
    DETACHING.with(|pending| {
        pending.borrow_mut().retain(|(id, rx)| match rx.try_recv() {
            Ok(window) => {
                ready.push((*id, window));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => false,
        })
    });
    for (id, window) in ready {
        let raw = *window.0.lock().unwrap();
        if let Some(raw) = raw {
            let hwnd = HWND(raw as _);
            if transfer::send(id, hwnd, 0) {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindowAsync(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
                    );
                }
            }
        }
    }
}

fn spawn_window_impl(
    detach: Option<(POINT, SharedHwnd, mpsc::Sender<EmptyWindow>)>,
    cwd: Option<String>,
) {
    // F9-02:退出门已置位(计数已归零,进程收尾中)——拒绝新窗口创建。
    // 早退时 detach 的 tx 随参数释放,源的 DETACHING 挂起项自然收到
    // Disconnected 并被 finish_detach 清理,不会悬留。
    if super::is_process_exiting() {
        eprintln!("[window] 进程退出中,拒绝创建新窗口(detach/new-window 请求被丢弃)");
        return;
    }
    // C3:mux 模式下每个新副窗都向 daemon 申请专属窗口槽(create_window)
    if detach.is_none() && mux_bridge::mux_mode_enabled() {
        mux_bridge::queue_window_attach();
    }
    if let Err(err) = std::thread::Builder::new()
        .name("mica-window".into())
        .spawn(move || unsafe {
            // F9-03:窗口线程有自己的 wndproc 消息循环,登记为 UI 线程
            crash::register_ui_thread();
            // F9-02:bootstrap 阶段计数(run() 尾部限时等待其归零)
            let _bootstrap = BootstrapGuard::enter();
            let settings = load_settings();
            let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW").0);
            let window = bootstrap_window(
                hinstance,
                &settings,
                false,
                detach.as_ref().map(|d| d.0),
                None,
                cwd.as_deref(),
            );
            drop(_bootstrap);
            if let Some((_, source, tx)) = detach {
                if let Some((_, slot)) = &window {
                    let _ = tx.send(EmptyWindow(slot.clone()));
                }
                drop(tx);
                if let Some(raw) = *source.lock().unwrap() {
                    let _ = PostMessageW(
                        Some(HWND(raw as _)),
                        WM_APP_DETACH_READY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some((_, slot)) = window {
                if take_system_conpty_notice() {
                    queue_system_conpty_notice();
                }
                message_loop(slot);
            }
        })
    {
        eprintln!("could not start window thread: {err}");
        finish_detach();
    }
}

/// B2 NextWindow/PrevWindow:跨存活窗口循环聚焦(SetForegroundWindow,
/// 最小化则先还原)。注册表顺序稳定(登记序);不足两窗为 no-op。
pub(super) fn cycle_window(current: HWND, forward: bool) {
    let windows = window_registry::alive_windows();
    if windows.len() < 2 {
        return;
    }
    let pos = windows.iter().position(|h| *h == current);
    let next = match pos {
        Some(p) => {
            let delta = if forward { 1i64 } else { -1i64 };
            ((p as i64 + delta).rem_euclid(windows.len() as i64)) as usize
        }
        None => 0,
    };
    let target = windows[next];
    // SAFETY: 焦点切换到登记窗口(句柄来自存活注册表)
    unsafe {
        if windows::Win32::UI::WindowsAndMessaging::IsIconic(target).as_bool() {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                target,
                windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
            );
        }
        let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(target);
    }
}

/// 进程级单次合窗仲裁:防止两扇窗口同时触发 MergeAllWindows 时互发
/// SendMessageTimeoutW(SMTO_BLOCK, 5s) 导致双窗同时卡顿 5s。
static MERGE_IN_FLIGHT: std::sync::LazyLock<Mutex<Option<(isize, std::time::Instant)>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// B2 MergeAllWindows(发起窗):请求其余存活窗口把全部标签迁来——经
/// WM_APP_MERGE_WINDOWS 在各源窗自己的线程执行 transfer(TAB TLS 属主)。
pub(super) fn merge_all_windows(target: HWND) {
    let target_raw = target.0 as isize;
    let now = std::time::Instant::now();
    {
        let mut active = MERGE_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((owner, started)) = *active
            && owner != target_raw
            && now.saturating_duration_since(started) < std::time::Duration::from_secs(6)
        {
            return;
        }
        *active = Some((target_raw, now));
    }
    for source in window_registry::alive_windows() {
        if source != target {
            // SAFETY: 投递到登记窗口;lparam 携带目标窗句柄
            unsafe {
                let _ = PostMessageW(
                    Some(source),
                    WM_APP_MERGE_WINDOWS,
                    WPARAM(0),
                    LPARAM(target_raw),
                );
            }
        }
    }
}

/// B2 MergeAllWindows(接收窗,WM_APP_MERGE_WINDOWS 处理器):逐标签经
/// transfer 送往目标窗;全部迁出后 transfer 自身的空窗退出路径收尾。
pub(super) fn merge_into_target(dest: HWND) {
    if dest.0.is_null() || !window_registry::alive_windows().contains(&dest) {
        return;
    }
    let dest_raw = dest.0 as isize;
    {
        let active = MERGE_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((owner, started)) = *active
            && owner != dest_raw
            && started.elapsed() < std::time::Duration::from_secs(6)
        {
            return;
        }
    }
    let tab_ids: Vec<u64> = TABS.with(|tabs| {
        tabs.borrow()
            .iter()
            .filter_map(|t| t.panes.first().map(|p| p.id))
            .collect()
    });
    for id in tab_ids {
        // usize::MAX 在接收侧钳到末尾(追加)
        transfer::send(id, dest, usize::MAX);
    }
}

/// #59 非关键初始化(首帧后一拍,主线程):孤儿清理 / jumplist COM /
/// profile 扫描 / Quick Terminal。全在主线程执行——
/// 这些件吃 TLS(GPU/SHARED_HWND),后台线程会撞双实例 TLS。
/// DEFER_DONE 只在主窗线程置位(timer 挂主窗 hwnd),副窗天然不进
pub(super) unsafe fn deferred_init(hwnd: HWND) {
    if DEFER_DONE.with(|c| c.replace(true)) {
        return;
    }
    let t = std::time::Instant::now();
    // 孤儿会话清理(T02,2026-11-01 重造):只清注册表里能证明归属本项目
    // 旧实例的会话(child 活着 + 创建时间一致 + owner 已死),不再按全机
    // 进程名+父 PID 泛杀。首标签 pty 属存活的本进程,天然跳过。
    // T2:进程快照/跨进程锁/磁盘全在 orphan-worker,主线程只入队。
    orphan::sweep_owned_async(
        orphan::Registry::new(orphan::Registry::default_path()),
        true,
    );
    // M3a:AUMID + jump list(profile 任务直达;COM 实例化是慢路径)
    jumplist::set_appuser_model_id();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    jumplist::install_cached_profiles(&exe);
    // M3b/B1:Quick Terminal 挪到专属 UI 线程(每进程一次)——主窗关闭
    // 不再杀 QT 会话/失联热键,QT 活到最后一窗关闭(shutdown_dedicated)
    quickterm::spawn_dedicated(hwnd);
    // Phase A:后台更新检查(check-updates != off 且未设 MICA_NO_UPDATE_CHECK;
    // 网络全在后台线程,发现新版本广播 WM_APP_UPDATE 出胶囊)
    super::update::spawn_startup_check();
    if std::env::var_os("MICA_DEBUG_TIMING").is_some() {
        let total = START_T0
            .with(std::cell::Cell::get)
            .map(|t0| t0.elapsed().as_millis())
            .unwrap_or_default();
        eprintln!(
            "[timing] 延迟段 {}ms(孤儿/COM/profile/QT),累计 {}ms",
            t.elapsed().as_millis(),
            total
        );
    }
}

// 结构性防护(终审第三批):警告弹窗延迟队列。窗口消息循环存活期间,
// `warn_box` 一律入队,由消息泵在 `DispatchMessageW` 返回后统一弹出——
// 该时刻必然处于任何 TABS/RefCell 借用之外(wndproc 已返回),模态内部
// 的消息泵再派发 WM_TIMER/WM_APP_RENDER 也只是全新借用。根除
// "borrow_mut 存活期内弹模态 → 泵重入 → 双借 panic → 进程 abort"
// 崩溃族(修前靠逐点人工把弹窗挪出借用域,F10-02/03/F11-02 三例教训)。
thread_local! {
    static DIALOG_QUEUE: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// 本线程消息泵已武装(窗口线程在泵入口置位、出口复位;后台/CLI
    /// 线程恒 false → 走直接弹窗的旧路径)。
    static DIALOG_PUMP_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 警告框:窗口线程在泵存活期入队延后;其余(启动期 hwnd 尚未创建、
/// CLI、后台线程)保持直接弹窗,自带消息泵,OK 后继续。
pub(super) fn warn_box(text: &str) {
    if DIALOG_PUMP_ARMED.with(std::cell::Cell::get) {
        DIALOG_QUEUE.with(|q| q.borrow_mut().push(text.to_string()));
        return;
    }
    unsafe { show_modal_dialog(text) };
}

unsafe fn show_modal_dialog(text: &str) {
    let _ = MessageBoxW(
        None,
        &HSTRING::from(text),
        w!("Mica"),
        MB_OK | MB_ICONWARNING,
    );
}

/// 泵武装(窗口线程泵入口调用)。
pub(super) fn arm_dialog_pump() {
    DIALOG_PUMP_ARMED.with(|f| f.set(true));
}

/// 泵解除武装并弹尽队列残留(泵出口调用——退出序前不丢用户警告)。
pub(super) fn disarm_dialog_pump_and_drain() {
    DIALOG_PUMP_ARMED.with(|f| f.set(false));
    pump_deferred_dialogs();
}

/// System ConPTY 一次性提示交接:主线程 `run()` 检测置位,首个窗口线程
/// bootstrap 取走并入队自己的弹窗队列(报告第 10 节:System conhost
/// 吞 OSC 颜色查询 → Claude Code 等 TUI 黑屏;一次性引导 bundled)。
static SYSTEM_CONPTY_NOTICE_DUE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 首个窗口线程取走待发的 System ConPTY 提示(true=本线程应入队)。
pub(super) fn take_system_conpty_notice() -> bool {
    SYSTEM_CONPTY_NOTICE_DUE.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// 把 System ConPTY 一次性提示入队到**本线程**弹窗队列,由本线程的
/// message_loop 在首个分派间隙(任何借用之外)弹出——窗口出现即见,
/// 不阻塞启动。`run()` 与 `spawn_window_impl` 两处经 take 恰一次触发。
fn queue_system_conpty_notice() {
    DIALOG_QUEUE.with(|q| {
        q.borrow_mut().push(
            "当前使用系统自带 ConPTY(mica.exe 旁未检测到 conpty.dll)。\n\n\
             系统版本会拦截颜色查询(OSC 10/11/12),Claude Code 等现代 TUI \
             可能因此黑屏/空白。\n\n\
             解决:将 conpty.dll 与 OpenConsole.exe 放到 mica.exe 同目录\
             (scripts/fetch-conpty.ps1 可下载,MSI 安装版已内置)。"
                .to_string(),
        )
    });
}

/// 消息泵每轮分派后调用:此刻无任何借用存活。
pub(super) fn pump_deferred_dialogs() {
    loop {
        let next = DIALOG_QUEUE.with(|q| q.borrow_mut().pop());
        match next {
            Some(text) => unsafe { show_modal_dialog(&text) },
            None => break,
        }
    }
}

unsafe fn message_loop(hwnd_slot: SharedHwnd) {
    let mut msg = MSG::default();
    arm_dialog_pump();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret.0 == -1 {
            // MSDN 明言别拿返回值当 bool:-1 是错误,消息内容未定义,只记录
            eprintln!("GetMessageW failed, GetLastError={}", GetLastError().0);
            break;
        }
        if ret.0 == 0 {
            break; // WM_QUIT:走退出序
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
        // 分派间隙:wndproc 已返回,任何 TABS 借用都已释放——延后的
        // 警告弹窗在此安全弹出。
        pump_deferred_dialogs();
    }
    disarm_dialog_pump_and_drain();

    // 退出序 = T5 序的推广(哨兵 → 断源 → join):
    // #124 诊断:退出序分相计时(单调毫秒,自 WM_QUIT 起)。close_terminal
    // 内部还有 per-pane 细分,由 EXIT_TRACING 门控(正常运行不刷屏)。
    // B2(2026-12):只在**最终**进程关闭时开——副窗关闭而其余窗口仍活
    // 时不再永久污染剩余存活窗口的 close_terminal 噪声
    let exit_t0 = std::time::Instant::now();
    let phase = |name: &str| {
        eprintln!("[exit] {name} (+{}ms)", exit_t0.elapsed().as_millis());
    };
    if super::window_count() == 0 {
        lifecycle::EXIT_TRACING.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    phase("step1: sentinel None");
    *hwnd_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    phase("step2: watcher 留存(进程级,副窗仍在时热重载继续)");
    phase("step5: reclaim terminals, leak only GPU");
    let attached_mux = mux_bridge::is_attached();
    if attached_mux {
        // Mode 2 Window × Detach: save layout snapshot & disconnect GUI channel.
        // NEVER kills panes and NEVER emits `pane_closed`.
        mux_bridge::detach();
    }
    let tabs = TABS.with(|tabs| std::mem::take(&mut *tabs.borrow_mut()));
    for tab in tabs {
        for pane in tab.panes {
            if attached_mux && pane.terminal.mux_backed {
                lifecycle::detach_terminal(pane.terminal);
            } else {
                lifecycle::close_terminal(pane.terminal);
            }
        }
    }
    phase("step5a: terminals reclaimed");
    let mut gpu = GPU.with(|g| g.borrow_mut().take());
    if let Some(gpu) = gpu.as_mut() {
        gpu.renderer.release_atlas_resources();
    }
    // Deliberately leak the wgpu driver shell instead of dropping it
    // (014e9ca, bad-driver-stack workaround): destroying the D3D12 device /
    // swapchain at window close can hang on affected driver stacks, so the
    // exit path forgets the handle on purpose. `release_atlas_resources`
    // above already freed every heavy per-window GPU resource (atlas +
    // inline-image textures, background image, bind-group caches, byte
    // leases); what remains forgotten is the minimal shell (device/queue
    // clones, shared-pipeline Arcs, small uniform buffers, surface handle)
    // and its retirement slot is recycled by the shared retirement pump, so
    // repeated secondary-window open/close cycles stay bounded.
    std::mem::forget(gpu);
    phase("step5b: atlas released");
    // B1:QT 状态在专属线程——窗口线程 TLS 为空,这里是防御性 no-op
    // (QT 真正的回收走 shutdown_dedicated → QT 线程自己的 WM_DESTROY)
    crate::app::quickterm::forget_state();
    phase("step5c: qt state check");
    DETACHING.with(|pending| pending.borrow_mut().clear());
    phase("step5d: registry cleared");
    let (ok, fallback, inflight, degraded) = lifecycle::reaper_stats();
    eprintln!(
        "[exit] step6: done (reaper 已回收 {ok}/降级 forget {fallback}/在途 {inflight}/故障态 {degraded};pty 预留 {}B) (+{}ms)",
        pty_bridge::reserved_bytes(),
        exit_t0.elapsed().as_millis()
    );
}

thread_local! {
    static INITIAL_REQUEST: RefCell<Option<IpcRequest>> = const {RefCell::new(None)};
    static INITIAL_RESPONSE: RefCell<Option<IpcResponse>> = const {RefCell::new(None)};
    static INITIAL_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const {std::cell::Cell::new(None)};
}
pub(super) fn spawn_controlled_window(
    req: IpcRequest,
    deadline: std::time::Instant,
) -> IpcResponse {
    let id = req.id;
    // F9-02:进程退出门——置位后拒绝新窗口创建(busy:实例活着但在收尾,
    // 客户端勿盲目重试)。检查先于 mux 槽申请与线程 spawn。
    if super::is_process_exiting() {
        eprintln!("[window] 进程退出中,拒绝 IPC new-window(id={id})");
        return IpcResponse::error(id, IpcError::Busy);
    }
    // C3:mux 模式下 IPC `new-window` 同样附着专属窗口槽
    if mux_bridge::mux_mode_enabled() {
        mux_bridge::queue_window_attach();
    }
    let (tx, rx) = mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("mica-window".into())
        .spawn(move || unsafe {
            if std::time::Instant::now() >= deadline {
                return;
            }
            // F9-03:窗口线程有自己的 wndproc 消息循环,登记为 UI 线程
            crash::register_ui_thread();
            // F9-02:bootstrap 阶段计数(run() 尾部限时等待其归零)
            let _bootstrap = BootstrapGuard::enter();
            INITIAL_REQUEST.with(|r| *r.borrow_mut() = Some(req));
            INITIAL_DEADLINE.set(Some(deadline));
            let settings = load_settings();
            let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW").0);
            let window = bootstrap_window(hinstance, &settings, false, None, None, None);
            drop(_bootstrap);
            let response = INITIAL_RESPONSE
                .with(|r| r.borrow_mut().take())
                .unwrap_or_else(|| IpcResponse::error(id, IpcError::SpawnFailed));
            let _ = tx.try_send(response);
            if let Some((_, slot)) = window {
                message_loop(slot);
            }
        })
        .is_err()
    {
        return IpcResponse::error(id, IpcError::SpawnFailed);
    }
    rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .unwrap_or_else(|_| IpcResponse::error(id, IpcError::Timeout))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 弹窗延迟队列(结构性防护):泵武装期 warn_box 只入队不弹模态——
    /// 测试线程清空队列后再解除武装,避免 drain 弹出真实对话框。
    /// 未武装路径(直接弹窗)依赖 Win32 模态,不在单测覆盖内。
    #[test]
    fn warn_box_defers_to_queue_while_pump_is_armed() {
        arm_dialog_pump();
        warn_box("结构防护测试:不应弹出");
        let queued = DIALOG_QUEUE.with(|q| q.borrow().len());
        assert_eq!(queued, 1, "武装期 warn_box 必须入队而非直接弹模态");
        DIALOG_QUEUE.with(|q| q.borrow_mut().clear());
        disarm_dialog_pump_and_drain(); // 队列已清,drain 无模态
        assert!(
            !DIALOG_PUMP_ARMED.with(std::cell::Cell::get),
            "解除武装后回到直接弹窗路径"
        );
    }

    /// B2 级联落位:每窗 +28px;越界取模回卷,坐标始终留在工作区内
    /// (锚点起、右侧/下侧留 60px 边裕)。
    #[test]
    fn cascade_position_steps_by_28_and_wraps_within_workarea() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(cascade_position((60, 60), work, 0), (60, 60));
        assert_eq!(cascade_position((60, 60), work, 1), (88, 88));
        assert_eq!(cascade_position((60, 60), work, 5), (200, 200));
        // 大序号回卷后仍在合法区间内
        let (x, y) = cascade_position((60, 60), work, 1000);
        assert!((60..1920 - 60).contains(&x), "x={x}");
        assert!((60..1040 - 60).contains(&y), "y={y}");
        // 非零原点显示器同样成立
        let work2 = RECT {
            left: -1920,
            top: 300,
            right: 0,
            bottom: 1380,
        };
        let anchor = (-1920 + 60, 300 + 60);
        assert_eq!(
            cascade_position(anchor, work2, 2),
            (anchor.0 + 56, anchor.1 + 56)
        );
        let (x, y) = cascade_position(anchor, work2, 500);
        assert!((-1920 + 60..0 - 60).contains(&x), "x={x}");
        assert!((300 + 60..1380 - 60).contains(&y), "y={y}");
    }

    /// B2 窗口寿命:计数在归零时经条件变量唤醒等待者(取代 120ms 轮询)。
    /// 进程级全局——并发窗口测试在跑时跳过唤醒断言(只验证增减语义)。
    #[test]
    fn window_lifecycle_condvar_waits_for_zero() {
        if super::super::window_count() != 0 {
            return;
        }
        super::super::window_created();
        let waiter = std::thread::spawn(super::super::wait_all_windows_closed);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(!waiter.is_finished(), "尚有一窗存活时等待者必须 park");
        assert_eq!(super::super::window_destroyed(), 0);
        waiter.join().expect("归零后等待者被唤醒并返回");
        assert_eq!(super::super::window_count(), 0);
    }

    /// F9-02:进程退出门置位后,spawn_controlled_window 当场拒绝
    /// (busy)——不起 bootstrap 线程,半启动窗口不再有被 process::exit
    /// 击杀的面。门是进程级全局:先复位再断言,不得泄漏给并行测试。
    #[test]
    fn controlled_window_spawn_is_rejected_once_process_is_exiting() {
        let _gate = super::exit_gate_test_lock();
        super::set_process_exiting(true);
        let response = super::spawn_controlled_window(
            IpcRequest::new(77, "new-window"),
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        super::set_process_exiting(false);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Error);
        assert_eq!(
            response.detail.as_deref(),
            Some(IpcError::Busy.code()),
            "退出门必须拒绝并回 busy"
        );
    }

    /// F9-01/F9-02 确权等待:bootstrap 计数为零时立刻返回 true(退出序
    /// 不空等);守卫 RAII 保证 unwind 也归还计数。
    #[test]
    fn bootstrap_done_wait_returns_immediately_when_nothing_in_flight() {
        let start = std::time::Instant::now();
        assert!(super::wait_bootstrap_done(std::time::Duration::from_secs(
            1
        )));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "零在途时不得空等,耗时 {:?}",
            start.elapsed()
        );
        // RAII 守卫:进入 +1,drop 归零(此后等待再次立即可证)
        let guard = super::BootstrapGuard::enter();
        assert_eq!(
            super::BOOTSTRAPS_IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        drop(guard);
        assert!(super::wait_bootstrap_done(
            std::time::Duration::from_millis(300)
        ));
    }
}
