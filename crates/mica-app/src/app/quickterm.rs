//! Quick Terminal(M3b,spec §6):全局热键呼出的顶部下拉终端。
//!
//! 独立窗口类(无标题栏、不占任务栏)、独立单 pane 状态(自己的
//! Surface/session/router/行缓存),**共享进程级 GPU TLS**(Renderer
//! 按窗口各有 bind group?不——wgpu Surface 是窗口级,QT 自建 surface,
//! Renderer 也各一份:GPU TLS 只借 GpuContext/adapter;为最简起见 QT
//! 自持 Renderer)。失焦自动收起;WM_HOTKEY 切换。

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use mica_core::{
    config::settings::Settings,
    layout::Rect,
    surface::{Damage, ScreenSize, Surface},
};
use mica_render::font::dwrite::DwriteRouter;
use mica_render::frame::{build_rows, repack_into};
use mica_render::pipeline::{Renderer, SharedGpu};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowRect, IDC_ARROW, IsWindowVisible, LoadCursorW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SW_HIDE, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_HOTKEY,
    WM_KEYDOWN, WM_PAINT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_POPUP,
};
use windows::core::{HSTRING, w};

use crate::app::Terminal;
use crate::app::window;

/// QT 独立状态(单 pane)。
struct QtState {
    terminal: Terminal,
    wake_hwnd: crate::app::SharedHwnd,
    _shared_gpu: Arc<SharedGpu>,
    gpu_epoch: u64,
    renderer: Renderer,
    wgpu_surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    /// 输入辅助:QT 窗口自己的代理对暂存(与主窗共用 TLS 会串号,故本地)
    pending_surrogate: u32,
    /// 帧实例缓冲(P2-1):qt_draw 帧间复用,清内容保容量
    frame_scratch: Vec<mica_render::frame::CellInstance>,
}

thread_local! {
    static QT: RefCell<Option<QtState>> = const { RefCell::new(None) };
    /// QT 的 hwnd(主线程持;热键处理用)
    static QT_HWND: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// QT 合帧定时器(id 8)已武装(与主窗 DRAW_ARMED 同语义:只武装
    /// 一次,续批不顺延)
    static QT_DRAW_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// QT owns its frame clock: activity in the main window must not postpone it.
    static QT_LAST_FRAME: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
    /// B1(2026-12):本线程是否为 QT 专属 UI 线程——仅它可在 WM_DESTROY
    /// PostQuitMessage 结束自己的消息循环(窗口线程持 QT 时代的禁令解除)
    static OWNS_QT_LOOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// L13 残余(审计 8.6):上次已上报给 daemon 的焦点 pane
    /// (u64::MAX = 未上报/已复位;pane id 自 1 递增,永不与之相撞)。
    /// 语义同 tabs.rs 的 FOCUS_REPORTED_PANE,但活在 QT 线程自己的 TLS
    /// 上——QT 有独立线程与状态(不走主窗 TABS),与主窗哨兵互不可见。
    static QT_FOCUS_REPORTED_PANE: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// B1:QT 专属线程只起一次(进程级 guard;句柄留待最终退出 join)。
static QT_THREAD_GUARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static QT_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);
/// B1:配置热重载跨线程投递槽——窗口线程把 Settings 塞入并投
/// WM_APP_QT_CONFIG,QT 线程在自己的 TLS 上应用(不与他窗线程串号)。
static QT_CONFIG_SLOT: std::sync::Mutex<Vec<Settings>> = std::sync::Mutex::new(Vec::new());
/// QT 消息域内的配置同步消息(WM_APP 空闲段;仅投给 QT 窗口)
const WM_APP_QT_CONFIG: u32 = 0x8000 + 3;

/// 创建 Quick Terminal(主窗 run() 尾调用;失败仅记日志——QT 是增强件)。
/// 返回热键 id(0 = 未注册)。
pub unsafe fn init(hwnd_main: HWND) -> Result<(), ()> {
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(qt_wndproc),
        hInstance: windows::Win32::Foundation::HINSTANCE(
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .expect("GetModuleHandleW")
                .0,
        ),
        hCursor: LoadCursorW(None, IDC_ARROW).expect("cursor"),
        lpszClassName: w!("mica_quickterm_class"),
        ..Default::default()
    };
    // 重复注册(热重载期)不致命
    let _ = RegisterClassExW(&wc);

    // 尺寸:当前显示器宽 100% × 配置高百分比,贴显示器顶边
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = MonitorFromWindow(hwnd_main, MONITOR_DEFAULTTONEAREST);
    let _ = GetMonitorInfoW(mon, &mut mi);
    let w_px = mi.rcMonitor.right - mi.rcMonitor.left;
    let h_px = (mi.rcMonitor.bottom - mi.rcMonitor.top)
        * i32::from(crate::app::quick_terminal_height())
        / 100;

    let hwnd: HSTRING = "mica_quickterm_class".into();
    let hwnd_qt = CreateWindowExW(
        WINDOW_EX_STYLE::default(), // POPUP 已不占任务栏;TOOLWINDOW 再防 Alt+Tab
        &hwnd,
        w!("Mica Quick Terminal"),
        WS_POPUP, // 初始隐藏,热键时显示
        mi.rcMonitor.left,
        mi.rcMonitor.top,
        w_px,
        h_px,
        None,
        None,
        None,
        None,
    )
    .expect("CreateWindowExW (quick terminal)");
    struct InitHwndGuard(Option<HWND>);
    impl Drop for InitHwndGuard {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                QT_HWND.with(|c| c.set(0));
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(h);
                }
            }
        }
    }
    let mut hwnd_guard = InitHwndGuard(Some(hwnd_qt));
    // 圆角(Win11 DWM,与主窗同款;下拉面板圆角是 Ghostty QT 观感)
    {
        let corner: i32 = windows::Win32::Graphics::Dwm::DWMWCP_ROUND.0;
        // SAFETY: 属性设置,失败静默(老系统无此属性)
        unsafe {
            let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd_qt,
                windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const i32 as *const std::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
    QT_HWND.with(|c| c.set(hwnd_qt.0 as usize));

    // 热键:Win+`(可配;失败记日志,QT 仍可用 IPC 激活留 M3c)
    // id=1 与主窗不冲突(RegisterHotKey 按线程+id 域)

    // QT 终端状态:复用 TAB_SEED/CURRENT_PALETTE 建字体与 pty
    let (families, size_pt) = crate::app::tab_seed();
    let Ok(router) = appearance_router(hwnd_qt, &families, size_pt) else {
        eprintln!("quickterm: 字体链失败,QT 禁用");
        return Err(());
    };
    let metrics = router.metrics();
    let palette = crate::app::current_palette();
    super::window::apply_theme_chrome(hwnd_qt, &palette);

    // 共享进程级 wgpu::Instance / Device / RenderPipeline 与 GPU 图集池(#187),
    // QuickTerminal 仅创建自己的 swapchain Surface + Renderer。
    let super::WindowGpu {
        shared: shared_gpu,
        epoch: gpu_epoch,
        mut renderer,
        wgpu_surface,
        config,
    } = super::render::init_window_gpu_with_size(hwnd_qt, w_px as u32, h_px as u32)
        .inspect_err(|e| eprintln!("quickterm: GPU 初始化失败 {e:?},QT 禁用"))
        .map_err(|_| ())?;
    renderer.set_clear_color(&palette);

    let area = Rect::new(0.0, 0.0, w_px as f32, h_px as f32);
    let (cols, rows) = super::grid_size(area, &metrics);
    // T5:QT 与普通标签同用配置的 scrollback-limit。
    let mut term = Surface::new_with_scrollback(
        ScreenSize::new(cols as usize, rows as usize),
        super::SCROLLBACK_LIMIT.with(std::cell::Cell::get),
    );
    term.set_cell_metrics(
        metrics.cell_width.round() as u16,
        metrics.line_height.round() as u16,
    );
    term.set_palette(&palette);
    // New quick terminals follow the same configured command as normal tabs.
    let shell_command = crate::app::launch_command(None);
    if !crate::app::lifecycle::spawn_capacity_ok() {
        // 故障态门:拒绝新会话(有界泄漏);QT 是增强件,禁用即可
        eprintln!("quickterm: 会话回收通道故障态,QT 本轮禁用");
        return Err(());
    }
    let session_permit = crate::app::lifecycle::acquire_session().ok_or_else(|| {
        eprintln!("quickterm: 并发会话已达上限,QT 本轮禁用");
    })?;
    let probe = crate::app::orphan::before_spawn();
    let pane_id = super::window_ipc::next_pane_id();
    let mut command = mica_core::pty::command_from_str(&shell_command);
    command.env("MICA_PANE_ID", pane_id.to_string());
    let initial_cwd = super::effective_initial_cwd(None, command.get_env("USERPROFILE"));
    if let Some(dir) = &initial_cwd {
        command.cwd(dir);
    }
    let (session, reader) = mica_core::pty::PtySession::spawn(command, cols, rows)
        .inspect_err(|e| eprintln!("quickterm: pty 失败 {e:?},QT 禁用"))
        .map_err(|_| ())?;
    if let Some(pid) = session.child_pid() {
        // 入注册表(T02,同主窗;T2:快照差分/落盘在 orphan-worker)。
        crate::app::orphan::track_session_since_async(probe, pid);
    }
    // T08:QT 输出积压/写队列(WPARAM 0xFF00 寻址 QT 窗口)
    let wake_hwnd = Arc::new(Mutex::new(Some(hwnd_qt.0 as isize)));
    let pty_buf = crate::app::pty_bridge::PtyBacklog::new(
        0xFF00,
        crate::app::pty_bridge::PANE_BUDGET_BYTES,
        Arc::new(crate::app::pty_bridge::WindowWake {
            slot: Arc::clone(&wake_hwnd),
            msg: WM_APP,
        }),
    );
    let writeq = crate::app::pty_bridge::WriteQueue::new();
    let writer = session.writer_handle(); // 锁分离(复核 3):只持写端
    {
        let wq = Arc::clone(&writeq);
        std::thread::Builder::new()
            .name("qt-pty-writer".into())
            .spawn(move || {
                crate::app::pty_bridge::writer_loop(
                    wq,
                    Arc::new(crate::app::pty_bridge::SessionSink(writer)),
                );
            })
            .expect("spawn qt writer");
    }
    term.set_clipboard_provider(Arc::new(|| {
        crate::app::clipboard::get_text().unwrap_or_default()
    }));

    let terminal = Terminal {
        term,
        pane_id,
        mux_backed: false,
        domain_id: "local".to_string(),
        domain_kind: mica_mux::protocol::MicaDomainKind::Local,
        initial_cwd: initial_cwd.clone(),
        extra_env: Default::default(),
        badge: None,
        mux_progress: None,
        observed_cwd: initial_cwd,
        observed_prompt: (mica_core::ipc::PromptState::Unknown, None),
        observed_title: shell_command.clone(),
        output_pending: false,
        session,
        session_permit: Some(session_permit),
        pty_buf: Arc::clone(&pty_buf),
        writeq: Arc::clone(&writeq),
        input_stage: crate::app::pty_bridge::InputStage::new(),
        session_gen: 0,
        router,
        metrics,
        palette,
        cols,
        rows,
        row_insts: Vec::new(),
        force_full: true,
        blink_dirty: false,
        content_gen: 0,
        shell: shell_command,
        exited: None,
        strip_router: None,
        last_atlas_ver: 0,
    };
    QT.with(|q| {
        *q.borrow_mut() = Some(QtState {
            terminal,
            wake_hwnd,
            _shared_gpu: shared_gpu,
            gpu_epoch,
            renderer,
            wgpu_surface,
            config,
            pending_surrogate: 0,
            frame_scratch: Vec::new(),
        })
    });

    // 转发线程(与主窗同款;WPARAM 用 QT 专属 id 0xFF00——不与 pane id 冲突)
    crate::app::spawn_qt_forwarder(reader, pty_buf, 0xFF00, 0);
    // #37:会话退出轮询(1s;命中即停表)——QT 无 strip,主窗的
    // poll_exits 轮不到它
    let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd_qt), 6, 1000, None);
    apply_hotkey(crate::app::quick_terminal_key().as_deref());
    super::window_ipc::register(hwnd_qt);
    super::window_ipc::set_owner(pane_id, hwnd_qt);
    super::window_ipc::mark_ready(hwnd_qt);
    // Publish only after the owner mailbox exists; list may run concurrently.
    GLOBAL_QT_HWND.store(hwnd_qt.0 as isize, std::sync::atomic::Ordering::Release);
    QT.with(|q| {
        if let Some(st) = q.borrow().as_ref() {
            super::events::publish(super::events::WatchEvent::PaneCreated {
                window_id: hwnd_qt.0 as u64,
                tab_index: 0,
                pane_id,
                pid: st.terminal.session.child_pid(),
                cwd: st.terminal.initial_cwd.clone(),
            });
        }
    });
    hwnd_guard.0 = None; // 初始化已全部成功,交由 QT 生命周期持有
    Ok(())
}

/// B1:QT 专属线程的 TLS 播种——`init` 读的每一项(TAB_SEED/
/// SESSION_COMMAND/SCROLLBACK_LIMIT/QUICK_* /CURRENT_PALETTE/KEY_REMAP)。
fn seed_qt_thread_tls(settings: &Settings) {
    super::TAB_SEED
        .with(|s| *s.borrow_mut() = (settings.font_families.clone(), settings.font_size_pt));
    super::SESSION_COMMAND.with(|s| *s.borrow_mut() = settings.command.clone());
    super::SCROLLBACK_LIMIT.with(|l| l.set(settings.scrollback_limit));
    super::QUICK_TERMINAL_HEIGHT.with(|h| h.set(settings.quick_terminal_height));
    super::QUICK_TERMINAL_KEY.with(|k| *k.borrow_mut() = settings.quick_terminal_key.clone());
    super::CURRENT_PALETTE.with(|p| *p.borrow_mut() = settings.palette);
    super::KEY_REMAP.with(|k| *k.borrow_mut() = settings.key_remap.clone());
}

/// B1:QT 专属 UI 线程主体:播种 TLS → init(建窗/热键/会话)→ 自有
/// 消息循环直到 WM_QUIT(仅 `shutdown_dedicated` 投 WM_CLOSE 触发)。
fn qt_thread_body(settings: Settings, anchor_raw: usize) {
    OWNS_QT_LOOP.with(|o| o.set(true));
    seed_qt_thread_tls(&settings);
    // SAFETY: 本线程拥有即将创建的 QT 窗口;anchor 仅用于显示器查询
    // (tests 传 null → 默认显示器)
    let created = unsafe { init(HWND(anchor_raw as *mut std::ffi::c_void)) }.is_ok();
    if !created {
        return;
    }
    let mut msg = MSG::default();
    // 结构性防护:QT 线程泵同样武装弹窗延迟队列(与主窗 message_loop 同款,
    // warn_box 在分派间隙弹出,任何借用之外)。
    window::arm_dialog_pump();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == -1 {
            eprintln!("[qt] GetMessageW failed,QT 线程消息循环退出");
            break;
        }
        if ret.0 == 0 {
            break; // WM_QUIT:WM_DESTROY(专属线程)投出
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        window::pump_deferred_dialogs();
    }
    window::disarm_dialog_pump_and_drain();
}

/// B1:把 Quick Terminal 挪到专属 `mica-quickterm` UI 线程(每进程一次)。
/// 主窗关闭不再杀 QT 会话/失联热键——QT 活到最后一窗关闭;窗口线程的
/// forget_state() 因 TLS 为空自然 no-op。失败仅记日志(QT 是增强件)。
pub(super) fn spawn_dedicated(anchor: HWND) {
    if QT_THREAD_GUARD.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let anchor_raw = anchor.0 as usize;
    let spawned = std::thread::Builder::new()
        .name("mica-quickterm".into())
        .spawn(move || {
            qt_thread_body(super::load_settings(), anchor_raw);
        });
    match spawned {
        Ok(handle) => {
            *QT_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }
        Err(e) => {
            eprintln!("quickterm: 无法启动专属线程({e}),QT 本轮禁用");
            QT_THREAD_GUARD.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

/// B1:最终进程退出(WINDOW_COUNT 归零后)——投 WM_CLOSE 让 QT 线程走
/// WM_DESTROY(注销热键 + forget_state 回收会话/子进程),再 join 收尾。
pub fn shutdown_dedicated() {
    if let Some(hwnd) = global_hwnd() {
        // SAFETY: 请求 QT 线程关闭自己拥有的窗口
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    if let Some(handle) = QT_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = handle.join();
    }
    QT_THREAD_GUARD.store(false, std::sync::atomic::Ordering::Release);
}

/// B1:配置热重载同步到 QT。QT 的 TLS 在专属线程上——同线程直接应用
/// (回归测试路径),跨线程经 WM_APP_QT_CONFIG 投递由 QT 线程应用。
pub fn sync_settings(settings: &Settings) {
    let Some(hwnd) = global_hwnd() else {
        return;
    };
    // SAFETY: 只读窗口线程归属查询
    let qt_thread =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, None) };
    let current = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    if qt_thread == current {
        apply_local_settings(settings);
        return;
    }
    QT_CONFIG_SLOT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(settings.clone());
    // SAFETY: 投递到 QT 自有窗口
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_QT_CONFIG, WPARAM(0), LPARAM(0));
    }
}

/// 本线程已持有 QT 时直接应用(热键 + 外观重载)。
fn apply_local_settings(settings: &Settings) {
    unsafe { apply_hotkey(settings.quick_terminal_key.as_deref()) };
    reload_appearance(settings);
}

/// 重开 QT 会话(#37):同 shell 新 pty + 干净 Surface(复用 pane 槽),
/// 挂新转发线程 + 重启退出轮询。会话族(permit/写队列/回收)全走
/// `lifecycle::restart_session_fields` 共享流——失败留 Stopped 态可重试
unsafe fn qt_respawn(t: &mut crate::app::Terminal, hwnd: HWND) {
    let (cols, rows) = (t.cols, t.rows);
    // **r5-2 统一重启序**(同主窗):kill → Stopped 化 → 回收旧 PTY →
    // 放旧 permit → 取新 permit → spawn。修前 QT 反序(先 acquire 后
    // drop):峰值多占一槽,且 spawn 失败时新 permit 泄漏
    let restarted = crate::app::lifecycle::restart_session_fields_with_options(
        &mut t.session,
        &mut t.session_permit,
        &mut t.writeq,
        &mut t.input_stage,
        &t.pty_buf,
        &t.shell,
        t.pane_id,
        t.initial_cwd.as_deref(),
        &t.extra_env,
        cols,
        rows,
        &mut t.exited,
    );
    match restarted {
        Ok((reader, new_gen)) => {
            let mut term = Surface::new_with_scrollback(
                ScreenSize::new(cols as usize, rows as usize),
                super::SCROLLBACK_LIMIT.with(std::cell::Cell::get),
            );
            term.set_cell_metrics(
                t.metrics.cell_width.round() as u16,
                t.metrics.line_height.round() as u16,
            );
            term.set_palette(&t.palette);
            term.set_clipboard_provider(Arc::new(|| {
                crate::app::clipboard::get_text().unwrap_or_default()
            }));
            t.term = term;
            t.row_insts.clear();
            t.force_full = true;
            t.session_gen = new_gen;
            crate::app::spawn_qt_forwarder(reader, Arc::clone(&t.pty_buf), 0xFF00, new_gen);
            let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 6, 1000, None);
        }
        Err(e) => eprintln!("[qt] {e}——本轮不重开"),
    }
}

/// 退出序取走 QT 状态(T03 收窄绕行面):终端态走 close_terminal 统一
/// 回收(杀子/标 Closing/交 reaper);**只 forget renderer/wgpu_surface
/// (GPU 对象)**——坏驱动栈上 wgpu teardown 陷内核(1.0.2 实证),这是
/// 与主窗同款的最后绕行。
pub fn forget_state() {
    QT_DRAW_PENDING.with(|p| p.set(false));
    QT_LAST_FRAME.with(|f| f.set(None));
    reset_focus_report();
    if let Some(st) = QT.with(|q| q.borrow_mut().take()) {
        // Secondary window threads also run this cleanup, but do not own QT.
        // Only the thread holding its state can remove the global route.
        if let Some(raw) = *st.wake_hwnd.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = GLOBAL_QT_HWND.compare_exchange(
                raw,
                0,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            );
            super::window_ipc::unregister(HWND(raw as _));
        }
        let QtState {
            terminal,
            wake_hwnd,
            _shared_gpu,
            gpu_epoch: _,
            renderer,
            wgpu_surface,
            config,
            pending_surrogate: _,
            frame_scratch: _,
        } = st;
        *wake_hwnd.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let mut renderer = renderer;
        renderer.release_atlas_resources();
        std::mem::forget(renderer);
        std::mem::forget(wgpu_surface);
        std::mem::forget(config);
        crate::app::lifecycle::close_terminal(terminal);
    }
}

/// 武装 QT 续灌定时器(id 7,30ms;清欠自动撤销)。
fn arm_qt_flush_timer() {
    let raw = QT_HWND.with(|c| c.get());
    if raw == 0 {
        return;
    }
    // SAFETY: 本线程拥有的 QT 窗口
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
            Some(windows::Win32::Foundation::HWND(
                raw as *mut std::ffi::c_void,
            )),
            7,
            30,
            None,
        );
    }
}

fn accept_qt_input(
    t: &mut crate::app::Terminal,
    payload: &[u8],
) -> crate::app::pty_bridge::InputFlow {
    let flow = crate::app::pty_bridge::stage_into(&mut t.input_stage, &t.writeq, payload);
    if matches!(flow, crate::app::pty_bridge::InputFlow::Debt(_)) {
        arm_qt_flush_timer();
    }
    flow
}

/// QT 输入的 IPC 生产入口(send-text `--qt`):bracketed paste 包装 +
/// **非阻塞接收**(stage_into,零等待)+ 武装 QT 自己的续灌定时器
/// (id 7)——所属输入目标 → 所属续灌调度(不借主窗 stage_input,那会
/// 武装主窗 id 8,而 flush_all_panes 只遍历 TABS,QT 欠账无人推进)。
/// 按键与应答回写走 `accept_qt_input`(手持引用):WM_APP/WM_CHAR 处
/// 理中已持 QT.borrow_mut(),这里再进全局面即双重借用 panic(2026-11-10
/// 修复,回归见本模块 tests)。
#[cfg(test)]
pub fn accept_qt(bytes: &[u8]) -> crate::app::pty_bridge::InputFlow {
    QT.with(|q| {
        let mut guard = q.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return crate::app::pty_bridge::InputFlow::RejectedClosed;
        };
        let t = &mut st.terminal;
        let payload = if t.term.bracketed_paste_active() {
            let mut w = b"\x1b[200~".to_vec();
            w.extend_from_slice(bytes);
            w.extend_from_slice(b"\x1b[201~");
            w
        } else {
            bytes.to_vec()
        };
        let flow = crate::app::pty_bridge::stage_into(&mut t.input_stage, &t.writeq, &payload);
        if matches!(flow, crate::app::pty_bridge::InputFlow::Debt(_)) {
            arm_qt_flush_timer();
        }
        flow
    })
}

/// QT 续灌心搏(WM_TIMER id 7):冲欠账;清空即撤定时器(空闲零开销)。
unsafe fn qt_flush_tick(hwnd: HWND) {
    flush_input();
    if !has_input_debt() {
        windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 7).ok();
    }
}

/// QT 欠账续灌(被 QT 自己的 wndproc 心搏调用)。
pub fn flush_input() {
    QT.with(|q| {
        if let Some(st) = q.borrow_mut().as_mut()
            && !st.terminal.input_stage.is_empty()
        {
            st.terminal.input_stage.flush_into(&st.terminal.writeq);
        }
    });
}

/// QT 是否有输入欠账(定时器保活判定)。
pub fn has_input_debt() -> bool {
    QT.with(|q| {
        q.borrow()
            .as_ref()
            .is_some_and(|st| !st.terminal.input_stage.is_empty())
    })
}

/// 测试面:QT 输出积压的注入把手。ConPTY 会剥离查询序列,端到端喂
/// 不进来;注入点在转发线程下游(backlog.push 之后),自 WM_APP 消费
/// 起仍是全真生产路径。
#[cfg(test)]
pub(crate) fn backlog_for_test() -> Option<Arc<crate::app::pty_bridge::PtyBacklog>> {
    QT.with(|q| {
        q.borrow()
            .as_ref()
            .map(|st| Arc::clone(&st.terminal.pty_buf))
    })
}

// ── L13 残余(审计 8.6):QT 侧 IPC/呼出焦点上报 ─────────────────────
// daemon 把 `GuiToMux::ClearAttention` 当唯一真实焦点信号(F5-11:单焦点
// 槽 set_focused_pane + 非 sticky attention badge 清理,驱动
// MicaPaneInfo.is_focused/is_active)。主窗/副窗由 tabs.rs 的
// `report_active_pane_focus` 在标签焦点转移点上报;QT 不走主窗 TABS,
// 故在本线程 TLS(QT_FOCUS_REPORTED_PANE)单独去抖,接线点:
// - `show()`(热键 toggle / IPC focus 呼出);
// - `apply_ipc` 触达 pane 的 op(send-text / read-text / set-badge);
// - WM_ACTIVATE 激活分支(Alt+Tab 切入可见 QT,与主窗 app.rs 的
//   WM_ACTIVATE 接线同语义)。
// 隐藏/失焦**不显式取消上报**:daemon 单焦点槽,QT 隐藏后主窗聚焦时主窗
// 自会重报覆盖;QT 侧只在隐藏/销毁时复位哨兵,保证下次呼出/触达必重报
// (隐藏期间 daemon 的焦点指针可能已被改写,回切重报才正确)。
// 如实申报:QT pane 目前恒为本地 PTY(`mux_backed: false`,见 init,无
// mux 附着路径),上报判定被 mux_backed 门禁为 no-op——本节是为 QT 未来
// mux 化预留的权威接线,并非现存行为缺陷。且 QT 专属线程未 bootstrap
// mux 客户端(MUX_CTRL_TX 仅窗口线程持有),mux_backed 真打开时还需先
// 给 QT 线程接控制通道;届时 send_ctrl 的饱和/断开丢弃计数会如实暴露。
/// 去抖判定(纯函数,单测锚;与 tabs.rs 的 focus_report_pending 同语义):
/// Some(pane_id) = 本轮应对该 pane 上报。
fn focus_report_pending(last_reported: u64, active_mux_pane: Option<u64>) -> Option<u64> {
    match active_mux_pane {
        Some(id) if id != last_reported => Some(id),
        _ => None,
    }
}

/// 焦点上报核心(发送可注入,单测锚):去抖判定 + 哨兵推进,返回新哨兵
/// 值。`send` 注入后整段判定无需真实 Terminal/窗口即可锁定。
fn report_pane_focus_with_send(
    last_reported: u64,
    active_mux_pane: Option<u64>,
    mut send: impl FnMut(u64),
) -> u64 {
    match focus_report_pending(last_reported, active_mux_pane) {
        Some(pane_id) => {
            send(pane_id);
            pane_id
        }
        // 非 mux pane(本地 pty):复位哨兵,回切同 pane 时重报——中间
        // daemon 的焦点指针可能已被改写,重报才正确
        None if active_mux_pane.is_none() => u64::MAX,
        None => last_reported,
    }
}

/// 把 QT pane 的焦点上报给 daemon(show / apply_ipc / WM_ACTIVATE 激活
/// 共用)。调用点多持 `QT.borrow_mut()`:本函数只碰自己的哨兵 TLS 与
/// mux_bridge 的控制通道 TLS,不再进 QT 的 RefCell 状态,无重入双借
/// 风险(同 tabs.rs:发送无条件、与 badge 状态解耦;badge 的本地清理仍
/// 由既有 `window_ipc::clear_attention` 路径负责,两者互补)。
fn report_pane_focus(t: &Terminal) {
    let active_mux_pane = t.mux_backed.then_some(t.pane_id);
    QT_FOCUS_REPORTED_PANE.with(|last| {
        let next = report_pane_focus_with_send(last.get(), active_mux_pane, |pane_id| {
            super::mux_bridge::clear_attention(pane_id);
        });
        last.set(next);
    });
}

/// 焦点离开 QT(隐藏/状态销毁)即复位哨兵:下次呼出/触达必重报。
/// daemon 侧无需 QT 显式"取消上报"(单焦点槽,后续聚焦方自会覆盖)。
fn reset_focus_report() {
    QT_FOCUS_REPORTED_PANE.with(|last| last.set(u64::MAX));
}

pub unsafe fn toggle() {
    let raw = QT_HWND.with(|c| c.get());
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    if IsWindowVisible(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_HIDE);
        reset_focus_report();
    } else {
        show();
    }
}

/// F12-06:QT 下拉矩形应落在哪个显示器——焦点窗口优先(热键呼出时焦点
/// 即用户当前工作区),无焦点(或焦点就是 QT 自己)退光标位置,再退
/// MONITOR_DEFAULTTONEAREST 兜底。`init` 只固化过一次位置,主窗跨显示
/// 器移动/关闭后,不重算会让 QT 永远落在旧屏幕顶。
///
/// 返回 `(x, y, w, h)`(显示器全宽 × 配置高度百分比,贴顶)。
unsafe fn focused_monitor_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let focus = GetForegroundWindow();
    let mon = if !focus.0.is_null() && focus.0 != hwnd.0 {
        MonitorFromWindow(focus, MONITOR_DEFAULTTONEAREST)
    } else {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
    };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(mon, &mut mi).as_bool() {
        return None;
    }
    let w = mi.rcMonitor.right - mi.rcMonitor.left;
    let h = (mi.rcMonitor.bottom - mi.rcMonitor.top)
        * i32::from(crate::app::quick_terminal_height())
        / 100;
    Some((mi.rcMonitor.left, mi.rcMonitor.top, w, h))
}

/// F12-06:显示器几何变化时的表面/网格重算(对齐 qt_draw 的 device-lost
/// 重建分支与 reload_appearance 的 resize 分支;跨分辨率显示器才触发)。
unsafe fn retarget_qt_surface(st: &mut QtState, hwnd: HWND, w: i32, h: i32) {
    // SAFETY: 调用点持有 QT 状态(QT 专属 UI 线程);hwnd 即 QT 窗口
    if let Ok(gpu) =
        unsafe { super::render::init_window_gpu_with_size(hwnd, w.max(1) as u32, h.max(1) as u32) }
    {
        st._shared_gpu = gpu.shared;
        st.gpu_epoch = gpu.epoch;
        st.renderer = gpu.renderer;
        st.renderer.set_clear_color(&st.terminal.palette);
        st.wgpu_surface = gpu.wgpu_surface;
        st.config = gpu.config;
    }
    let area = Rect::new(0.0, 0.0, w.max(1) as f32, h.max(1) as f32);
    super::resize_terminal(&mut st.terminal, area);
    st.terminal.force_full = true;
}

/// Showing via IPC has the same session/frame semantics as the hotkey, while
/// repeated focus calls keep the terminal visible.
pub(super) unsafe fn show() -> bool {
    let raw = QT_HWND.with(std::cell::Cell::get);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    let exists = QT.with(|q| {
        let mut guard = q.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return false;
        };
        if st.terminal.exited.is_some() {
            qt_respawn(&mut st.terminal, hwnd);
        }
        super::window_ipc::clear_attention(&mut st.terminal);
        report_pane_focus(&st.terminal);
        true
    });
    if !exists {
        return false;
    }
    // F12-06:呼出即按焦点/光标所在显示器重算下拉矩形;几何与当前一致时
    // 等价于旧 NOMOVE|NOSIZE 路径(同屏重呼零开销)。查询失败保守退回
    // 原地显示,绝不因重算失手把 QT 弄丢。
    let mut retarget: Option<(i32, i32, i32, i32)> = None;
    if let Some((x, y, w, h)) = focused_monitor_rect(hwnd) {
        let mut cur = RECT::default();
        let moved = GetWindowRect(hwnd, &mut cur)
            .map(|_| {
                cur.left != x
                    || cur.top != y
                    || cur.right - cur.left != w
                    || cur.bottom - cur.top != h
            })
            .unwrap_or(true);
        if moved {
            retarget = Some((x, y, w, h));
        }
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            x,
            y,
            w,
            h,
            windows::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW,
        );
    } else {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            0,
            0,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                | windows::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW,
        );
    }
    let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
    if let Some((_, _, w, h)) = retarget {
        QT.with(|q| {
            if let Some(st) = q.borrow_mut().as_mut() {
                // SAFETY: QT 状态在本线程;表面/网格按新显示器几何重算
                unsafe { retarget_qt_surface(st, hwnd, w, h) };
            }
        });
    }
    QT.with(|q| {
        if let Some(st) = q.borrow_mut().as_mut() {
            st.terminal.force_full = true;
            qt_draw(st);
        }
    });
    true
}

unsafe extern "system" fn qt_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        super::WM_APP_WINDOW_IPC => {
            super::window_ipc::drain(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY => {
            unsafe { toggle() };
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // WA_INACTIVE(0)=失焦 → 收起(spec §6);哨兵复位,下次呼出重报
            if wparam.0 & 0xffff == 0 {
                let _ = ShowWindow(hwnd, SW_HIDE);
                reset_focus_report();
            } else {
                QT.with(|q| {
                    if let Some(st) = q.borrow_mut().as_mut() {
                        super::window_ipc::clear_attention(&mut st.terminal);
                        // 激活即用户焦点切入(Alt+Tab 到可见 QT),同主窗
                        // WM_ACTIVATE 接线语义;与 show() 双报到同 pane 被
                        // 去抖吸收
                        report_pane_focus(&st.terminal);
                    }
                });
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            // id 8:合帧到期(id 6 注释见下;隐藏竞态下只撤武装不绘)
            if wparam.0 == 8 {
                windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 8).ok();
                QT_DRAW_PENDING.with(|p| p.set(false));
                if IsWindowVisible(hwnd).as_bool() {
                    QT.with(|q| {
                        if let Some(st) = q.borrow_mut().as_mut() {
                            qt_draw(st);
                        }
                    });
                }
                return LRESULT(0);
            }
            // id 6(#37):会话退出轮询——主窗 poll_exits 轮 TABS,QT 在此
            // 自轮;命中记码 + 横幅重绘 + 停表(重开时 toggle 再起)
            if wparam.0 == 7 {
                // T08 三次返工:QT 输入欠账续灌(真实接线;主窗 id 8
                // 同语义,覆盖后台标签——QT 是独立 wndproc 独立定时器)
                qt_flush_tick(hwnd);
                return LRESULT(0);
            }
            if wparam.0 == 6 {
                let mut hit = false;
                QT.with(|q| {
                    let mut guard = q.borrow_mut();
                    let Some(st) = guard.as_mut() else { return };
                    let exited_now = {
                        let t = &mut st.terminal;
                        if t.exited.is_none()
                            && let Ok(Some(s)) = t.session.try_wait()
                        {
                            t.exited = Some(s.exit_code());
                            super::events::publish(super::events::WatchEvent::PaneExited {
                                pane_id: t.pane_id,
                                exit_code: s.exit_code(),
                            });
                            true
                        } else {
                            false
                        }
                    };
                    if exited_now {
                        hit = true;
                        if IsWindowVisible(hwnd).as_bool() {
                            qt_draw(st);
                        }
                    }
                });
                if hit {
                    windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 6).ok();
                }
            }
            LRESULT(0)
        }
        WM_APP => {
            // QT 数据到达(id 0xFF00):drain → feed → 应答 → draw
            QT.with(|q| {
                let mut guard = q.borrow_mut();
                let Some(st) = guard.as_mut() else { return };
                // T08 批预算(同主窗):drain_batch 内含补通知(含续批)
                let pending = std::mem::take(&mut st.terminal.output_pending);
                let bytes = st
                    .terminal
                    .pty_buf
                    .drain_batch(crate::app::pty_bridge::UI_BATCH_BYTES);
                if bytes.is_none() && !pending {
                    return;
                }
                if let Some(bytes) = bytes {
                    st.terminal.term.feed(&bytes);
                }
                // 应答必须写回 pty(否则 shell 卡在等应答)。走手持引用的
                // 内入口而非 accept_qt 全局面:WM_APP 此处已持 QT 的
                // borrow_mut,全局面再借即 panic(生产路径条件性崩溃,
                // 回归见本模块 tests);且应答是协议字节,不得包
                // bracketed paste——与主窗 stage_input 同语义
                for reply in st.terminal.term.take_pty_writes() {
                    let _ = accept_qt_input(&mut st.terminal, reply.as_bytes());
                }
                if let Some(t) = super::window_ipc::observe_output(&mut st.terminal)
                    .or_else(|| pending.then(|| st.terminal.observed_title.clone()))
                {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                        hwnd,
                        &HSTRING::from(format!("QT: {t}")),
                    );
                }
                // 隐藏不绘(数据/应答照常——shell 不等画面;damage 留存,
                // 显示时 force_full 兜底):旧版隐藏期照绘,失焦收起后
                // 后台 shell 的输出仍持续上屏。复用主窗调度契约:
                // 固定首次截止时间,WM_TIMER 被连续 WM_APP 饿死时距
                // QT 上帧 >=16ms 直接绘制,不依赖主窗的节拍时钟。
                if IsWindowVisible(hwnd).as_bool() {
                    let since = QT_LAST_FRAME.with(|f| f.get().map(|t| t.elapsed()));
                    match super::frame_sched(QT_DRAW_PENDING.with(std::cell::Cell::get), since) {
                        super::FrameSched::DrawNow => {
                            QT_DRAW_PENDING.with(|p| p.set(false));
                            windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 8).ok();
                            qt_draw(st);
                        }
                        super::FrameSched::Arm => {
                            QT_DRAW_PENDING.with(|p| p.set(true));
                            let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                                Some(hwnd),
                                8,
                                super::COALESCE_FRAME_MS,
                                None,
                            );
                        }
                        super::FrameSched::Pending => {}
                    }
                }
            });
            LRESULT(0)
        }
        WM_CHAR => {
            // 主窗同款代理对重组,但暂存于 QT 状态本地
            let code = wparam.0 as u32;
            QT.with(|q| {
                let mut guard = q.borrow_mut();
                let Some(st) = guard.as_mut() else { return };
                let ch = match code {
                    0xD800..=0xDBFF => {
                        st.pending_surrogate = code;
                        return;
                    }
                    0xDC00..=0xDFFF => {
                        let hi = std::mem::take(&mut st.pending_surrogate);
                        if hi == 0 {
                            return;
                        }
                        char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (code - 0xDC00))
                            .expect("surrogate pair")
                    }
                    _ => char::from_u32(code).unwrap_or('\u{FFFD}'),
                };
                // Tab is always encoded on keydown; the character event has
                // no Shift state and would append a second plain Tab.
                if ch == '\t' {
                    return;
                }
                // kitty disambiguate 模式下仅 Enter/Backspace/Tab/Esc 由 WM_KEYDOWN
                // 编码成 CSI-u;其余 C0(Ctrl+C/Ctrl+D 等)必须放行给 PTY
                if st.terminal.term.kitty_flags().disambiguate()
                    && matches!(ch, '\r' | '\u{8}' | '\t' | '\x1b')
                {
                    return;
                }
                // Windows 把退格发成 0x08,终端世界统一 DEL(0x7f)
                let bytes: Vec<u8> = if ch == '\u{8}' {
                    vec![0x7f]
                } else {
                    ch.to_string().into_bytes()
                };
                let _ = accept_qt_input(&mut st.terminal, &bytes);
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            // M5a/T8(M3b 打磨票清账):对齐主窗输入契约——Enter/Esc/
            // Backspace/可打印走 WM_CHAR(修双发:旧代码两臂都写);kitty 时
            // 功能键 CSI-u;legacy 时方向/编辑键经 vkey_bytes(补修饰键,
            // 修 Ctrl+方向跳词/Shift+翻页等)。QT 无 keymap 拦截(单 pane)
            let vk = wparam.0 as u32;
            let mods = super::current_mods();
            QT.with(|q| {
                let mut guard = q.borrow_mut();
                let Some(st) = guard.as_mut() else {
                    return;
                };
                let flags = st.terminal.term.kitty_flags();
                let kind = if lparam.0 & (1 << 30) != 0 {
                    mica_core::protocol::kitty::EventKind::Repeat
                } else {
                    mica_core::protocol::kitty::EventKind::Press
                };
                if flags.any()
                    && let Some(key) = super::vk_to_key(vk)
                    && let Some(bytes) = mica_core::protocol::kitty::kitty_encode(
                        key,
                        super::remap_mods(mods),
                        kind,
                        flags,
                    )
                {
                    let _ = accept_qt_input(&mut st.terminal, &bytes);
                    return;
                }
                if let Some(bytes) = super::vkey_bytes(vk, mods, st.terminal.term.app_cursor_mode())
                {
                    let _ = accept_qt_input(&mut st.terminal, &bytes);
                }
            });
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(hwnd), None);
            LRESULT(0)
        }
        WM_SIZE => {
            // 高度变化重算网格(M3b:初始即定尺寸,此分支留 resize 期)
            LRESULT(0)
        }
        WM_APP_QT_CONFIG => {
            // B1:窗口线程转来的配置热重载——在 QT 自己的 TLS 上应用
            let pending: Vec<Settings> = QT_CONFIG_SLOT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain(..)
                .collect();
            for settings in pending {
                apply_local_settings(&settings);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // T04:窗口线程持 QT 的时代 QT 销毁绝不能 PostQuitMessage(会掐死
            // 主窗消息循环)。B1 起 QT 活在专属线程——仅属主线程用它结束
            // 自己的循环;测试线程直接 init 的 QT 保持旧语义(不投 WM_QUIT)
            let _ = unregister_hotkey();
            forget_state();
            if OWNS_QT_LOOP.with(std::cell::Cell::get) {
                unsafe { PostQuitMessage(0) };
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn hotkey_binding(value: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    use mica_core::{input::Key, keymap::TriggerKey};
    let trigger = mica_core::keymap::parse_trigger(value)?;
    let vk = match trigger.key {
        TriggerKey::Letter(c) => c as u32,
        TriggerKey::Digit(d) => u32::from(b'0' + d),
        TriggerKey::Insert => 0x2d,
        TriggerKey::Key(key) => match key {
            Key::Enter => 0x0d,
            Key::Backspace => 0x08,
            Key::Tab => 0x09,
            Key::Escape => 0x1b,
            Key::Up => 0x26,
            Key::Down => 0x28,
            Key::Left => 0x25,
            Key::Right => 0x27,
            Key::Home => 0x24,
            Key::End => 0x23,
            Key::Delete => 0x2e,
            Key::PageUp => 0x21,
            Key::PageDown => 0x22,
            Key::Grave => 0xc0,
            // F1-03 新功能键(mica-core Key 扩容)对应的 Win32 VK:
            // QT 热键同样可绑 Insert / F1-F12
            Key::Insert => 0x2d,
            Key::F1 => 0x70,
            Key::F2 => 0x71,
            Key::F3 => 0x72,
            Key::F4 => 0x73,
            Key::F5 => 0x74,
            Key::F6 => 0x75,
            Key::F7 => 0x76,
            Key::F8 => 0x77,
            Key::F9 => 0x78,
            Key::F10 => 0x79,
            Key::F11 => 0x7a,
            Key::F12 => 0x7b,
        },
    };
    let mut mods = MOD_NOREPEAT;
    if trigger.mods.ctrl {
        mods |= MOD_CONTROL;
    }
    if trigger.mods.shift {
        mods |= MOD_SHIFT;
    }
    if trigger.mods.alt {
        mods |= MOD_ALT;
    }
    if trigger.mods.win {
        mods |= MOD_WIN;
    }
    Some((mods, vk))
}

/// The owning UI thread may rebind or disable the hotkey without restarting QT.
pub(super) unsafe fn apply_hotkey(value: Option<&str>) {
    let raw = QT_HWND.with(std::cell::Cell::get);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    let _ = UnregisterHotKey(Some(hwnd), 1);
    if let Some(value) = value
        && let Some((mods, vk)) = hotkey_binding(value)
        && let Err(error) = RegisterHotKey(Some(hwnd), 1, mods, vk)
    {
        eprintln!("quickterm: 无法注册 quick-terminal-key `{value}`: {error}");
    }
}

unsafe fn unregister_hotkey() -> windows::core::Result<()> {
    let raw = QT_HWND.with(|c| c.take());
    if raw == 0 {
        return Ok(());
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    unsafe { UnregisterHotKey(Some(hwnd), 1) }
}

fn appearance_router(
    hwnd: HWND,
    families: &[String],
    size_pt: f32,
) -> anyhow::Result<DwriteRouter> {
    // SAFETY: this is the UI thread's Quick Terminal window.
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    let families: Vec<&str> = families.iter().map(String::as_str).collect();
    DwriteRouter::new((size_pt * scale).clamp(6.0, 72.0), &families)
}

pub(super) fn reload_appearance(settings: &Settings) {
    QT.with(|q| {
        let mut guard = q.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        let hwnd = HWND(QT_HWND.with(std::cell::Cell::get) as _);
        let router = match appearance_router(hwnd, &settings.font_families, settings.font_size_pt) {
            Ok(router) => router,
            Err(error) => {
                eprintln!("quickterm: cannot reload font settings: {error}");
                return;
            }
        };
        let t = &mut st.terminal;
        t.metrics = router.metrics();
        t.router = router;
        t.palette = settings.palette;
        t.term.set_palette(&settings.palette);
        t.term.set_cell_metrics(
            t.metrics.cell_width.round() as u16,
            t.metrics.line_height.round() as u16,
        );
        let area = Rect::new(0.0, 0.0, st.config.width as f32, st.config.height as f32);
        super::resize_terminal(t, area);
        t.force_full = true;
        st.renderer.set_clear_color(&settings.palette);
        super::window::apply_theme_chrome(hwnd, &settings.palette);
        // SAFETY: this is the Quick Terminal HWND on its owning thread.
        if unsafe { IsWindowVisible(hwnd).as_bool() } {
            qt_draw(st);
        }
    });
}

fn qt_draw(st: &mut QtState) {
    QT_LAST_FRAME.with(|f| f.set(Some(std::time::Instant::now())));
    // #187 device-lost 跨窗同步:共享 Device 丢失后 QT 独立重建 Surface + Renderer
    let cur_epoch = super::GPU_LOST_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    if st.gpu_epoch != cur_epoch {
        let raw = QT_HWND.with(|c| c.get());
        if raw != 0 {
            let hwnd = HWND(raw as _);
            // SAFETY: hwnd 为当前线程拥有的存活 QT 窗口
            if let Ok(gpu) = unsafe {
                super::render::init_window_gpu_with_size(hwnd, st.config.width, st.config.height)
            } {
                st._shared_gpu = gpu.shared;
                st.gpu_epoch = gpu.epoch;
                st.renderer = gpu.renderer;
                st.renderer.set_clear_color(&st.terminal.palette);
                st.wgpu_surface = gpu.wgpu_surface;
                st.config = gpu.config;
                st.terminal.force_full = true;
            }
        }
    }
    #[cfg(test)]
    tests::DRAW_COUNT.with(|n| n.set(n.get() + 1));
    let t = &mut st.terminal;
    let fingerprint = if t.router.needs_resource_recovery() {
        mica_render::frame::resource_fingerprint(&t.term, &t.exited)
    } else {
        0
    };
    t.router
        .prepare_frame(fingerprint, st.renderer.max_atlas_dimension());
    let version = t.router.atlas_version();
    if version != t.last_atlas_ver {
        t.last_atlas_ver = version;
        t.force_full = true;
    }
    let damage = if std::mem::take(&mut t.force_full) {
        let _ = t.term.take_damage();
        Damage::Full
    } else {
        t.term.take_damage()
    };
    let display_offset = t.term.display_offset();
    let selection = t.term.selection_range();
    let cursor = t.term.cursor_shape();
    build_rows(
        &t.term,
        &mut t.router,
        &t.metrics,
        &t.palette,
        selection.as_ref(),
        display_offset,
        Some(cursor),
        &damage,
        &mut t.row_insts,
    );
    // P2-1:实例缓冲帧间复用(take 出来避开对 st 的重复可变借用)
    let mut instances = std::mem::take(&mut st.frame_scratch);
    repack_into(&t.row_insts, &mut instances);
    // #37:退出横幅(顶行,后发先至盖在内容上):色板红/绿槽 + 白字,
    // 提示收起后重开。先于图集装载段(路由要可变借 router)
    if let Some(code) = t.exited {
        let slot = if code == 0 {
            t.palette.colors[2]
        } else {
            t.palette.colors[1]
        };
        let label = format!("[exit {code}] 会话已结束——按热键收起,再按即重开");
        let w = st.config.width as f32;
        let h = t.metrics.line_height;
        let bg = mica_render::frame::CellInstance::pack_rgb([slot.r, slot.g, slot.b]);
        let fg = mica_render::frame::CellInstance::pack_rgb([255, 255, 255]);
        instances.push(mica_render::frame::CellInstance::solid(
            0.0, 0.0, w, h, bg, bg,
        ));
        let mut x = 4.0;
        for ch in label.chars() {
            let g = <DwriteRouter as mica_render::font::router::GlyphRouter>::route(
                &mut t.router,
                ch,
                mica_render::font::GlyphStyle::PLAIN,
            );
            if g.size_px[0] > 0.0 {
                instances.push(mica_render::frame::CellInstance::glyph(
                    x + g.offset_px[0],
                    g.offset_px[1],
                    g.size_px[0],
                    g.size_px[1],
                    g.uv,
                    fg,
                    bg,
                    g.color,
                ));
            }
            x += t.metrics.cell_width;
        }
    }
    // Always bind by true atlas identity; also retries GPU quota recovery when
    // the CPU revision has not changed. Renderer handles no-upload cache hits.
    st.renderer.set_atlas(&t.router.atlas());
    st.renderer.draw(&st.wgpu_surface, &st.config, &instances);
    st.frame_scratch = instances;
}

static GLOBAL_QT_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
pub(super) fn global_hwnd() -> Option<HWND> {
    let raw = GLOBAL_QT_HWND.load(std::sync::atomic::Ordering::Acquire);
    (raw != 0).then_some(HWND(raw as _))
}
pub(super) fn is_hwnd(hwnd: HWND) -> bool {
    QT_HWND.with(|c| c.get()) == hwnd.0 as usize
}
pub(super) fn apply_ipc(
    hwnd: HWND,
    req: &mica_core::ipc::IpcRequest,
) -> mica_core::ipc::IpcResponse {
    use mica_core::ipc::{IpcError, IpcResponse};
    if req.op == "focus" {
        let valid = QT.with(|q| {
            q.borrow()
                .as_ref()
                .is_some_and(|st| req.pane_id.is_none_or(|id| id == st.terminal.pane_id))
        });
        return if valid && unsafe { show() } {
            IpcResponse::applied(req.id)
        } else {
            IpcResponse::error(req.id, IpcError::BadTarget)
        };
    }
    QT.with(|q| {
        let mut q = q.borrow_mut();
        let Some(st) = q.as_mut() else {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        };
        let t = &mut st.terminal;
        if req.pane_id.is_some_and(|id| id != t.pane_id) {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        }
        match req.op.as_str() {
            "list" => {
                let info = super::window_ipc::terminal_info(
                    hwnd,
                    0,
                    t.pane_id,
                    t,
                    &t.observed_title,
                    true,
                    true,
                    true,
                );
                IpcResponse::applied_with_data(req.id, serde_json::json!([info]))
            }
            "read-text" => {
                if let Some(bytes) = t.pty_buf.drain_batch(super::pty_bridge::PANE_BUDGET_BYTES) {
                    t.output_pending = true;
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            Some(hwnd),
                            WM_APP,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    for chunk in bytes.chunks(super::pty_bridge::UI_BATCH_BYTES) {
                        t.term.feed(chunk);
                        for reply in t.term.take_pty_writes() {
                            let _ = accept_qt_input(t, reply.as_bytes());
                        }
                    }
                    if t.term.display_offset() > 0 {
                        t.force_full = true;
                    }
                }
                super::window_ipc::observe_output(t);
                let response = super::window_ipc::read_terminal(req, t);
                // 触达 pane 的 IPC = QT 是当前关注目标,上报焦点(去抖见
                // 上方 L13 残余说明;read-text 轮询器同 pane 只首报一帧)
                report_pane_focus(t);
                response
            }
            "set-badge" => {
                let response = super::window_ipc::badge_terminal(req, t);
                // 语义取舍(如实记录):set-badge 是"授予关注"而非"夺焦",
                // 上报携带的 ClearAttention 会顺带清 daemon 侧非 sticky
                // attention——本路径当前被 mux_backed 门禁为 no-op,QT 真正
                // mux 化时若 badge 语义冲突,可改为只上报 set_focused_pane
                report_pane_focus(t);
                response
            }
            // Quick Terminal 是覆盖层不是普通标签:控制面关闭一律安全
            // 拒绝(隐藏走系统快捷键/失焦),绝不误杀主窗
            "close-pane" => {
                eprintln!("ipc: close-pane 指向 Quick Terminal,已拒绝");
                IpcResponse::error(req.id, IpcError::BadTarget)
            }
            // Quick Terminal 没有标签条,自定义标签标题无落点
            "set-title" => IpcResponse::error(req.id, IpcError::BadTarget),
            "send-text" => {
                // F10 协同:bracketed paste 包裹点路由到统一的粘贴消毒函数
                // (clipboard::normalize_paste,孤立 \n → \r\n 的 ConPTY 语义)
                // ——与主窗粘贴路径同一条消毒管线,QT 不再各走各的。
                let text = req.text.as_deref().unwrap_or_default();
                let payload = if t.term.bracketed_paste_active() {
                    let sanitized = crate::app::clipboard::normalize_paste(text);
                    [b"\x1b[200~".as_slice(), sanitized.as_bytes(), b"\x1b[201~"].concat()
                } else {
                    text.as_bytes().to_vec()
                };
                let response =
                    super::window_ipc::flow_response(req.id, accept_qt_input(t, &payload));
                // 触达 pane 的 IPC(send-text `--qt`)= QT 是当前关注目标,
                // 上报焦点(去抖同上)
                report_pane_focus(t);
                response
            }
            _ => IpcResponse::error(req.id, IpcError::UnknownOp),
        }
    })
}

#[cfg(test)]
mod tests {
    //! WM_APP 应答回写回归(2026-11-10 审计 P1):应答写回曾走 accept_qt
    //! 全局面,而 WM_APP 已持 QT.borrow_mut()——双重借用 panic 于 wndproc,
    //! 进程 abort(生产路径条件性崩溃:shell 发查询 → 终端应答 → 炸)。
    //! 真 init(真窗口/真 GPU/真会话)后向 backlog 注入 DSR 查询、
    //! SendMessage 同步分发 WM_APP:修复前本测试以进程 abort 告红,存活
    //! 到断言即绿。注入理由:ConPTY 剥离查询序列,端到端喂不进来;注入
    //! 点在转发线程下游,自 WM_APP 消费起仍是全真生产路径。

    use super::*;

    #[test]
    fn configured_hotkey_maps_modifiers_and_key_to_win32() {
        assert_eq!(
            super::hotkey_binding("win+oem_3"),
            Some((super::MOD_WIN | super::MOD_NOREPEAT, 0xc0))
        );
        assert_eq!(
            super::hotkey_binding("ctrl+alt+shift+9"),
            Some((
                super::MOD_CONTROL | super::MOD_ALT | super::MOD_SHIFT | super::MOD_NOREPEAT,
                u32::from(b'9')
            ))
        );
        assert_eq!(
            super::hotkey_binding("ctrl+insert"),
            Some((super::MOD_CONTROL | super::MOD_NOREPEAT, 0x2d))
        );
        assert_eq!(super::hotkey_binding("none"), None);
    }

    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_CLOSE};

    // Visible test-owned QTs otherwise steal focus from each other, causing
    // production WM_ACTIVATE to hide a window while its test is feeding it.
    static QT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 测试面:与生产 spawn_dedicated 同构,但 TLS 用给定 Settings 播种
    /// (隔离本机用户配置),anchor 取 null(默认显示器)。
    fn spawn_dedicated_for_test(settings: Settings) {
        if QT_THREAD_GUARD.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("mica-quickterm-test".into())
            .spawn(move || qt_thread_body(settings, 0));
        match spawned {
            Ok(handle) => {
                *QT_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            }
            Err(_) => {
                QT_THREAD_GUARD.store(false, std::sync::atomic::Ordering::Release);
            }
        }
    }

    /// B1:QT 专属线程持有窗口与本线程 TLS;进程级只起一次;最终
    /// shutdown 投 WM_CLOSE → 热键注销 + 会话回收 + 线程 join 收尾。
    #[test]
    fn dedicated_qt_thread_owns_window_and_shuts_down_cleanly() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = Settings {
            quick_terminal_key: None,
            ..Default::default()
        };
        spawn_dedicated_for_test(settings.clone());
        // 进程级 guard:第二次调用不再起新线程(仍能落地第一个)
        spawn_dedicated_for_test(settings);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while GLOBAL_QT_HWND.load(std::sync::atomic::Ordering::Acquire) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "QT 专属线程未在期限内创建窗口"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // QT 状态在专属线程的 TLS 上;发起线程不持有
        assert!(QT.with(|q| q.borrow().is_none()));
        shutdown_dedicated();
        assert_eq!(
            GLOBAL_QT_HWND.load(std::sync::atomic::Ordering::Acquire),
            0,
            "shutdown 后全局路由必须清零"
        );
    }

    #[test]
    fn qt_tab_messages_reach_real_pty_once_with_backtab_modifiers() {
        use crate::app::keyboard_tests::{KeyboardState, isolated, probe_command, send_tab};
        if isolated(
            "app::quickterm::tests::qt_tab_messages_reach_real_pty_once_with_backtab_modifiers",
        ) {
            return;
        }
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::Settings {
            command: Some(probe_command()),
            quick_terminal_key: None,
            ..Default::default()
        };
        crate::app::seed_tls_for_tests(&settings);
        unsafe { init(HWND(std::ptr::null_mut())) }.unwrap();
        let hwnd = HWND(QT_HWND.with(std::cell::Cell::get) as *mut std::ffi::c_void);
        struct Cleanup(HWND);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    SendMessageW(self.0, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
                }
                forget_state();
            }
        }
        let _cleanup = Cleanup(hwnd);
        let keyboard = KeyboardState::new();
        let text = || {
            QT.with(|state| {
                let state = state.borrow();
                let terminal = &state.as_ref().unwrap().terminal;
                (0..terminal.rows)
                    .map(|row| {
                        mica_render::frame::row_string(terminal.term.grid(), i32::from(row)).0
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        };
        let until = |needle: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !text().contains(needle) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "QT input probe timeout: {}",
                    text()
                );
                let mut message = windows::Win32::UI::WindowsAndMessaging::MSG::default();
                unsafe {
                    while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
                        &mut message,
                        None,
                        0,
                        0,
                        windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                    )
                    .as_bool()
                    {
                        let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&message);
                        windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        until("MICA_KEY_READY");
        unsafe {
            send_tab(hwnd, &keyboard, false, false);
            send_tab(hwnd, &keyboard, true, false);
            send_tab(hwnd, &keyboard, true, true);
        }
        let _ = accept_qt(b"\x04");
        until("MICA_KEY_DONE");
        assert!(
            text().contains("MICA_KEY_BYTES=091B5B5A1B5B5A"),
            "wrong QT native Tab stream: {}",
            text()
        );
        QT.with(|state| {
            let mut state = state.borrow_mut();
            let terminal = &mut state.as_mut().unwrap().terminal;
            let previous = std::mem::replace(&mut terminal.writeq, crate::app::WriteQueue::new());
            previous.close();
            terminal.term.feed(b"\x1b[>1u");
            assert!(
                terminal
                    .term
                    .kitty_flags()
                    .contains(mica_core::protocol::kitty::KittyFlags::DISAMBIGUATE)
            );
        });
        unsafe {
            send_tab(hwnd, &keyboard, true, false);
        }
        let pending = QT.with(|state| {
            state
                .borrow()
                .as_ref()
                .unwrap()
                .terminal
                .writeq
                .pending_for_test()
        });
        assert_eq!(pending, b"\x1b[9;2u");
        crate::app::KEY_REMAP.with(|remap| {
            *remap.borrow_mut() =
                vec![mica_core::keymap::KeyRemap::parse_pair("shift=ctrl").unwrap()]
        });
        unsafe {
            send_tab(hwnd, &keyboard, true, false);
        }
        let pending = QT.with(|state| {
            state
                .borrow()
                .as_ref()
                .unwrap()
                .terminal
                .writeq
                .pending_for_test()
        });
        assert_eq!(
            pending, b"\x1b[9;2u\x1b[9;5u",
            "QT kitty encoding must apply the configured modifier remap"
        );
    }

    #[test]
    fn configured_height_and_hotkey_rebinding_reach_native_window() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::Settings {
            quick_terminal_height: 23,
            quick_terminal_key: None,
            ..Default::default()
        };
        crate::app::seed_tls_for_tests(&settings);
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let hwnd = HWND(QT_HWND.with(std::cell::Cell::get) as *mut std::ffi::c_void);
        let mut rect = windows::Win32::Foundation::RECT::default();
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the HWND belongs to this thread's isolated test QT.
        let (height_ok, unbound, bound, rebound_old, rebound_new, disabled) = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect).unwrap();
            let _ = GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            );
            let height_ok = rect.bottom - rect.top
                == (monitor.rcMonitor.bottom - monitor.rcMonitor.top) * 23 / 100;
            let (mods, key) = hotkey_binding("ctrl+alt+shift+9").unwrap();
            let (_, next) = hotkey_binding("ctrl+alt+shift+8").unwrap();
            let probe = |vk| {
                let acquired = RegisterHotKey(None, 9876, mods, vk).is_ok();
                if acquired {
                    let _ = UnregisterHotKey(None, 9876);
                }
                acquired
            };
            let unbound = probe(key);
            apply_hotkey(Some("ctrl+alt+shift+9"));
            let bound = !probe(key);
            apply_hotkey(Some("ctrl+alt+shift+8"));
            let rebound_old = probe(key);
            let rebound_new = !probe(next);
            apply_hotkey(None);
            let disabled = probe(next);
            (
                height_ok,
                unbound,
                bound,
                rebound_old,
                rebound_new,
                disabled,
            )
        };
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert!(
            height_ok,
            "configured QT height must reach native window geometry"
        );
        assert!(unbound, "test hotkey must initially be available");
        assert!(
            bound && rebound_old && rebound_new && disabled,
            "hotkey apply/rebind/disable must affect native registration"
        );
    }

    thread_local! {
        pub(super) static DRAW_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn reload_appearance_resizes_live_session_and_redraws_only_when_visible() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::resolve("quick-terminal-key = none").unwrap();
        crate::app::seed_tls_for_tests(&settings);
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let hwnd = HWND(QT_HWND.with(std::cell::Cell::get) as _);
        let original_cols = QT.with(|q| q.borrow().as_ref().unwrap().terminal.cols);
        let before = DRAW_COUNT.with(std::cell::Cell::get);
        let wave =
            mica_core::config::settings::resolve("theme = Kanagawa Wave\nfont-size = 20").unwrap();
        reload_appearance(&wave);
        assert_eq!(DRAW_COUNT.with(std::cell::Cell::get), before);
        QT.with(|q| {
            let mut guard = q.borrow_mut();
            let terminal = &mut guard.as_mut().unwrap().terminal;
            assert!(terminal.cols < original_cols);
            assert_eq!(terminal.palette, wave.palette);
            assert!(terminal.force_full);
            terminal.term.feed(b"\x1b]11;?\x07");
            assert_eq!(
                terminal.term.take_pty_writes(),
                vec!["\x1b]11;rgb:1f1f/1f1f/2828\x07".to_string()]
            );
        });
        unsafe { toggle() };
        let shown = DRAW_COUNT.with(std::cell::Cell::get);
        reload_appearance(&settings);
        assert_eq!(DRAW_COUNT.with(std::cell::Cell::get), shown + 1);
        assert_eq!(
            QT.with(|q| q.borrow().as_ref().unwrap().terminal.cols),
            original_cols
        );
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
    }

    #[test]
    fn hidden_session_exit_does_not_draw() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::app::seed_tls_for_tests(&mica_core::config::settings::Settings::default());
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as *mut std::ffi::c_void);
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
        let initial_draws = DRAW_COUNT.with(std::cell::Cell::get);
        QT.with(|q| {
            q.borrow_mut()
                .as_mut()
                .unwrap()
                .terminal
                .session
                .kill_child()
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let exited = loop {
            let exited = QT.with(|q| {
                q.borrow_mut()
                    .as_mut()
                    .unwrap()
                    .terminal
                    .session
                    .try_wait()
                    .unwrap()
                    .is_some()
            });
            if exited || std::time::Instant::now() >= deadline {
                break exited;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        unsafe { SendMessageW(hwnd, WM_TIMER, Some(WPARAM(6)), Some(LPARAM(0))) };
        let state_exited = QT.with(|q| q.borrow().as_ref().unwrap().terminal.exited.is_some());
        let draws = DRAW_COUNT.with(std::cell::Cell::get);
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert!(
            exited,
            "test child must exit before polling its real timer path"
        );
        assert!(state_exited, "hidden session exit must still be recorded");
        assert_eq!(draws, initial_draws, "hidden exit polling must not render");
    }

    #[test]
    fn ipc_focus_shows_latest_hidden_output_and_never_toggles_it_off() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::resolve(
            "command = cmd.exe /D /Q /K\nquick-terminal-key = none\n",
        )
        .unwrap();
        crate::app::seed_tls_for_tests(&settings);
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("QT init");
        let hwnd = HWND(QT_HWND.with(std::cell::Cell::get) as _);
        let before = DRAW_COUNT.with(std::cell::Cell::get);
        backlog_for_test()
            .unwrap()
            .push(0, b"HIDDEN_FOCUS_FRAME")
            .unwrap();
        unsafe {
            SendMessageW(hwnd, WM_APP, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert_eq!(DRAW_COUNT.with(std::cell::Cell::get), before);
        let mut invalid = mica_core::ipc::IpcRequest::new(54, "focus");
        invalid.pane_id = Some(u64::MAX);
        let invalid_response = apply_ipc(hwnd, &invalid);
        let invalid_stayed_hidden = unsafe { !IsWindowVisible(hwnd).as_bool() };
        let response = apply_ipc(hwnd, &mica_core::ipc::IpcRequest::new(55, "focus"));
        let drawn = DRAW_COUNT.with(std::cell::Cell::get);
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        apply_ipc(hwnd, &mica_core::ipc::IpcRequest::new(56, "focus"));
        let still_visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        unsafe {
            SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        forget_state();
        assert_eq!(invalid_response.detail.as_deref(), Some("bad_target"));
        assert!(invalid_stayed_hidden);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert!(visible && still_visible);
        assert!(
            drawn > before,
            "showing a hidden terminal must submit its latest frame"
        );
    }

    #[test]
    fn hidden_output_preserves_damage_and_show_draws_latest_grid() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::app::seed_tls_for_tests(&mica_core::config::settings::Settings::default());
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as *mut std::ffi::c_void);
        unsafe { toggle() };
        let before = QT.with(|q| q.borrow().as_ref().unwrap().terminal.row_insts[1].clone());
        let initial_draws = DRAW_COUNT.with(std::cell::Cell::get);
        // Exercise the production focus-loss hide path.
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
        let backlog = backlog_for_test().expect("QT state");
        backlog
            .push(0, b"\x1b[2;1HX\x1b[1;1H")
            .expect("hidden output");
        unsafe { SendMessageW(hwnd, WM_APP, Some(WPARAM(0xFF00)), Some(LPARAM(0))) };
        // An already-queued timer may still arrive after hiding.
        unsafe { SendMessageW(hwnd, WM_TIMER, Some(WPARAM(8)), Some(LPARAM(0))) };
        let hidden_draws = DRAW_COUNT.with(std::cell::Cell::get);
        let damage = QT.with(|q| q.borrow_mut().as_mut().unwrap().terminal.term.take_damage());
        let hidden_cache = QT.with(|q| q.borrow().as_ref().unwrap().terminal.row_insts[1].clone());
        unsafe { toggle() };
        let shown_draws = DRAW_COUNT.with(std::cell::Cell::get);
        let shown_cache = QT.with(|q| q.borrow().as_ref().unwrap().terminal.row_insts[1].clone());
        // Verify visible WM_TIMER id 8 is connected to the real renderer too.
        unsafe { SendMessageW(hwnd, WM_TIMER, Some(WPARAM(8)), Some(LPARAM(0))) };
        let timer_draws = DRAW_COUNT.with(std::cell::Cell::get);
        let timer_pending = QT_DRAW_PENDING.with(std::cell::Cell::get);
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert_eq!(
            hidden_draws, initial_draws,
            "hidden output/timer must not draw"
        );
        assert_eq!(
            hidden_cache, before,
            "hidden output must not rebuild GPU instances"
        );
        assert!(
            matches!(damage, Damage::Full)
                || matches!(damage, Damage::Lines(ref rows) if rows.contains(&1)),
            "hidden row damage must survive until showing"
        );
        assert_eq!(
            shown_draws,
            initial_draws + 1,
            "show must draw without new output"
        );
        assert_ne!(
            shown_cache, before,
            "show must include hidden-period output"
        );
        assert_eq!(timer_draws, shown_draws + 1);
        assert!(!timer_pending, "WM_TIMER must clear the frame arm state");
    }

    #[test]
    fn continuous_output_draws_without_dispatching_wm_timer() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::app::seed_tls_for_tests(&mica_core::config::settings::Settings::default());
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as *mut std::ffi::c_void);
        // This is the test-owned window; no main app or shared IPC instance.
        unsafe { toggle() };
        let initial_draws = DRAW_COUNT.with(std::cell::Cell::get);
        let backlog = backlog_for_test().expect("QT state");
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(35) {
            backlog.push(0, b"x").expect("inject output");
            // Deliberately never pump queued WM_TIMER messages. This models
            // a backlog self-wake chain that keeps posted WM_APP work ready.
            unsafe { SendMessageW(hwnd, WM_APP, Some(WPARAM(0xFF00)), Some(LPARAM(0))) };
        }
        let draws = DRAW_COUNT.with(std::cell::Cell::get);
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert!(
            draws > initial_draws,
            "continuous output must bypass a starved timer"
        );
    }

    #[test]
    fn reply_writeback_survives_held_qt_borrow() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::app::seed_tls_for_tests(&mica_core::config::settings::Settings::default());
        // SAFETY: 本线程创建并拥有 QT 窗口;hwnd_main 仅用于显示器查询
        // (null → 默认显示器)。测试尾走 WM_CLOSE → DestroyWindow 收尾
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("quickterm init");
        let raw = QT_HWND.with(|c| c.get());
        assert_ne!(raw, 0, "init 应登记 QT hwnd");
        let hwnd = HWND(raw as *mut std::ffi::c_void);
        let backlog = backlog_for_test().expect("QT 状态已装载");

        // 两条 DSR 查询一批到达:feed 产生两条应答,覆盖应答 for 循环
        backlog.push(0, b"\x1b[6n\x1b[6n").expect("注入查询");
        // SAFETY: 同线程同步分发;修复前 panic 于此后 abort,到不了断言
        unsafe { SendMessageW(hwnd, WM_APP, Some(WPARAM(0xFF00)), Some(LPARAM(0))) };
        assert!(backlog_for_test().is_some(), "应答循环后 QT 状态仍可借用");

        // 第二轮:路径可重复进入(连续查询场景)
        backlog.push(0, b"\x1b[6n").expect("再注入");
        unsafe { SendMessageW(hwnd, WM_APP, Some(WPARAM(0xFF00)), Some(LPARAM(0))) };

        // SAFETY: 创建线程同步关窗(WM_DESTROY 注销热键),forget_state
        // 杀子回收会话(真 powershell 子进程不留孤儿)
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
    }

    /// F12-06:呼出必须落到"焦点/光标所在显示器"的顶边下拉矩形(init 只
    /// 固化过一次)。期望值用与生产同一把尺(`focused_monitor_rect`)计算,
    /// 多显示器环境下断言的是"show 落地了重算结果",而非具体哪块屏。
    #[test]
    fn show_repositions_to_focused_monitor_geometry() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::resolve(
            "quick-terminal-key = none\nquick-terminal-height = 40",
        )
        .unwrap();
        crate::app::seed_tls_for_tests(&settings);
        // SAFETY: 本线程创建并拥有测试 QT(anchor null → 默认显示器)
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("QT init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as _);
        unsafe { toggle() };
        let expected = unsafe { focused_monitor_rect(hwnd) }.expect("monitor info");
        let mut rect = RECT::default();
        // SAFETY: 本线程自有 QT 窗口的只读几何查询
        unsafe { GetWindowRect(hwnd, &mut rect) }.expect("GetWindowRect");
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        let (x, y, w, h) = expected;
        assert_eq!(
            (
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top
            ),
            (x, y, w, h),
            "show 必须把 QT 钉在当前显示器的顶边下拉矩形(全宽 × 40%)"
        );
    }

    /// F10 协同:send-text 的 bracketed paste 包裹点必须经过统一粘贴消毒
    /// (normalize_paste:孤立 \n → \r\n,ConPTY 语义),与主窗粘贴同管线。
    #[test]
    fn qt_send_text_bracketed_paste_routes_through_paste_sanitizer() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::app::seed_tls_for_tests(&mica_core::config::settings::Settings::default());
        // SAFETY: 本线程创建并拥有测试 QT
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("QT init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as _);
        QT.with(|q| {
            q.borrow_mut()
                .as_mut()
                .unwrap()
                .terminal
                .term
                .feed(b"\x1b[?2004h");
        });
        assert!(
            QT.with(|q| q
                .borrow()
                .as_ref()
                .unwrap()
                .terminal
                .term
                .bracketed_paste_active()),
            "前置:bracketed paste 模式已开启"
        );
        let mut req = mica_core::ipc::IpcRequest::new(77, "send-text");
        req.text = Some("a\nb".to_string());
        let response = apply_ipc(hwnd, &req);
        let pending = QT.with(|q| {
            q.borrow()
                .as_ref()
                .unwrap()
                .terminal
                .writeq
                .pending_for_test()
        });
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(
            pending, b"\x1b[200~a\r\nb\x1b[201~",
            "孤立 \n 必须先消毒成 \r\n 再包 bracketed paste(旧行为原样直发 \n)"
        );
    }

    /// L13 残余(审计 8.6):QT 侧焦点上报去抖判定——纯函数五分支锚
    /// (与 tabs.rs 的 focus_report_debounce_only_skips_consecutive_duplicates
    /// 同矩阵),外加发送可注入的整段判定(首报/同 pane 去抖/换 pane 重报/
    /// 离开复位/回切重报),无需真实 Terminal/窗口/会话即可锁定发送次数。
    #[test]
    fn qt_focus_report_debounce_matrix_and_injectable_send() {
        assert_eq!(focus_report_pending(u64::MAX, Some(7)), Some(7));
        assert_eq!(focus_report_pending(7, Some(7)), None);
        assert_eq!(focus_report_pending(7, Some(9)), Some(9));
        assert_eq!(focus_report_pending(9, None), None);
        assert_eq!(focus_report_pending(u64::MAX, Some(9)), Some(9));
        let mut sent = Vec::new();
        let mut send = |pane_id: u64| sent.push(pane_id);
        assert_eq!(
            report_pane_focus_with_send(u64::MAX, Some(7), &mut send),
            7,
            "首报"
        );
        assert_eq!(
            report_pane_focus_with_send(7, Some(7), &mut send),
            7,
            "同 pane 连续触达去抖"
        );
        assert_eq!(
            report_pane_focus_with_send(7, Some(9), &mut send),
            9,
            "换 pane 重报"
        );
        assert_eq!(
            report_pane_focus_with_send(9, None, &mut send),
            u64::MAX,
            "离开 mux pane 复位哨兵且不发送"
        );
        assert_eq!(
            report_pane_focus_with_send(u64::MAX, Some(9), &mut send),
            9,
            "复位后回切同 pane 必须重报"
        );
        assert_eq!(
            sent,
            vec![7, 9, 9],
            "仅首报/换 pane/回切各发一帧,去抖与复位段零发送"
        );
    }

    /// L13 残余(审计 8.6):QT 侧焦点上报的真实接线——show(热键/IPC
    /// focus)、apply_ipc 触达 pane 的 op(send-text/read-text/set-badge)、
    /// WM_ACTIVATE 激活上报与失焦隐藏复位回切重报。生产 QT pane 恒为本地
    /// PTY(非 mux),测试中瞬时翻转 mux_backed 仅为让哨兵状态可观测
    /// (收尾复原,不影响 close_terminal 的本地回收);发送走无 mux 客户端
    /// 线程的 send_ctrl 丢弃路径,不产生真实控制帧(发送次数语义由上面的
    /// 注入测试锁定)。
    #[test]
    fn qt_focus_report_wiring_covers_show_ipc_and_hide() {
        let _lock = QT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let settings = mica_core::config::settings::resolve(
            "command = cmd.exe /D /Q /K\nquick-terminal-key = none\n",
        )
        .unwrap();
        crate::app::seed_tls_for_tests(&settings);
        // SAFETY: 本线程创建并拥有测试 QT(anchor null → 默认显示器)
        unsafe { init(HWND(std::ptr::null_mut())) }.expect("QT init");
        let hwnd = HWND(QT_HWND.with(|c| c.get()) as _);
        let pane_id = QT.with(|q| q.borrow().as_ref().unwrap().terminal.pane_id);
        assert!(
            !QT.with(|q| q.borrow().as_ref().unwrap().terminal.mux_backed),
            "前置:生产 QT pane 恒为本地 PTY,上报判定被 mux_backed 门禁"
        );
        // 呼出(非 mux):上报判定复位哨兵,保持 u64::MAX
        unsafe { toggle() };
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            u64::MAX,
            "非 mux pane 呼出不得上报"
        );
        // 瞬时翻转 mux_backed(测试观测哨兵;收尾复原)
        QT.with(|q| q.borrow_mut().as_mut().unwrap().terminal.mux_backed = true);
        // IPC focus → show():首报
        let response = apply_ipc(hwnd, &mica_core::ipc::IpcRequest::new(60, "focus"));
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            pane_id,
            "呼出首报"
        );
        // 触达 pane 的 IPC op:同 pane 去抖(哨兵不变)
        let mut send_text = mica_core::ipc::IpcRequest::new(61, "send-text");
        send_text.text = Some("x".to_string());
        let response = apply_ipc(hwnd, &send_text);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            pane_id,
            "同 pane IPC 触达不重报"
        );
        // 失焦隐藏:哨兵复位(daemon 单焦点槽,主窗聚焦自会覆盖——QT 不显式取消)
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
        assert_eq!(QT_FOCUS_REPORTED_PANE.with(|l| l.get()), u64::MAX);
        // 隐藏期间后台触达(自动化/badge):重报成立
        let response = apply_ipc(hwnd, &send_text);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(QT_FOCUS_REPORTED_PANE.with(|l| l.get()), pane_id);
        // 激活分支(Alt+Tab 切入可见 QT 的同款消息):失焦复位 → 激活即上报
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(QT_FOCUS_REPORTED_PANE.with(|l| l.get()), u64::MAX);
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(1)), Some(LPARAM(0))) };
        assert_eq!(QT_FOCUS_REPORTED_PANE.with(|l| l.get()), pane_id);
        // set-badge / read-text 接线:每次先失焦复位,再验证触达即上报
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        let mut badge = mica_core::ipc::IpcRequest::new(62, "set-badge");
        badge.badge_state = Some(mica_core::ipc::BadgeState::None);
        let response = apply_ipc(hwnd, &badge);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            pane_id,
            "set-badge 触达上报"
        );
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        let response = apply_ipc(hwnd, &mica_core::ipc::IpcRequest::new(63, "read-text"));
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Applied);
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            pane_id,
            "read-text 触达上报"
        );
        // 隐藏态下热键再呼出:回切同 pane 必重报(daemon 焦点指针在隐藏期
        // 可能已被改写——本测试路径的回归锚)
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(QT_FOCUS_REPORTED_PANE.with(|l| l.get()), u64::MAX);
        unsafe { toggle() };
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            pane_id,
            "复位后呼出回切同 pane 必须重报"
        );
        // 复原 mux_backed,收尾(同既有测试:WM_CLOSE → forget_state)
        QT.with(|q| q.borrow_mut().as_mut().unwrap().terminal.mux_backed = false);
        unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        forget_state();
        assert_eq!(
            QT_FOCUS_REPORTED_PANE.with(|l| l.get()),
            u64::MAX,
            "状态销毁复位哨兵,线程复用从零开始"
        );
    }
}
