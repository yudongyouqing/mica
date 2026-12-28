//! The M1 shell: one window, one terminal, ConPTY + PowerShell,
//! DirectWrite-rasterized glyphs (DwriteRouter owns metrics and the atlas).
//!
//! Event-driven (T7): the main thread parks in `GetMessageW` — zero polling.
//! A pty forwarder thread (app-owned) moves output into a shared buffer and
//! posts `WM_APP_RENDER`; the handler drains the buffer, feeds the terminal,
//! writes query replies back to the pty and redraws. Input paths only write
//! to the pty; echo comes back through the same render wake-up.

// 本模块整体是 Win32 FFI 区,再套细粒度 unsafe 块只是噪音(edition 2024 默认告警)
#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::RefCell;
use std::num::NonZeroIsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mica_core::config::palette::Palette;
use mica_core::config::settings::{DEFAULT_FAMILIES, MouseRightClick, Settings};
use mica_core::input::{Key, Mods};
use mica_core::ipc::{IpcError, IpcRequest, IpcResponse};
use mica_core::keymap::{Action, Keymap, TriggerKey};
use mica_core::pty::{PtyReader, PtySession};
use mica_core::surface::{
    Column, Damage, Line, Point, ScreenSize, ScrollCommand, SelectionType, Side, Surface,
};
use mica_render::font::dwrite::DwriteRouter;
use mica_render::font::metrics::FontMetrics;
use mica_render::frame::{RowInst, build_rows, repack_into};
use mica_render::pipeline::{Renderer, SharedGpu, create_context};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_HOVER, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    TrackMouseEvent, VIRTUAL_KEY, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_INSERT,
    VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::HICON;
/// ShellExecuteW show cmd(打开链接用)
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DispatchMessageW, GetClientRect, GetMessageW, LoadCursorW, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SendMessageW, SetWindowTextW, TranslateMessage,
    WINDOW_EX_STYLE, WM_ACTIVATE, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND,
    WM_GETOBJECT, WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCMOUSEMOVE, WM_PAINT,
    WM_RBUTTONDOWN, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN,
    WM_THEMECHANGED, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON,
    HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, MB_ICONWARNING, MB_OK, SC_MAXIMIZE,
    SC_MINIMIZE, SC_RESTORE,
};
use windows::core::{HSTRING, PCWSTR, w};

/// WM_APP 用户消息区(0x8000 起):
/// +1 = WM_APP_RENDER(T7,pty 转发线程唤醒渲染);+2 = WM_APP_CONFIG(T5,热重载)
const WM_APP_RENDER: u32 = 0x8000 + 1;
const WM_APP_CONFIG: u32 = 0x8000 + 2;
const WM_APP_TRANSFER: u32 = 0x8004;
const WM_APP_CLOSE_EMPTY: u32 = 0x8005;
const WM_APP_DETACH_READY: u32 = 0x8006;
const WM_APP_WINDOW_IPC: u32 = 0x8007;
const WM_APP_MUX: u32 = 0x8008;
/// B2 MergeAllWindows:接收窗把全部标签经 transfer 送给 lparam 指定的目标窗
const WM_APP_MERGE_WINDOWS: u32 = 0x800A;
/// watch/转发线程共持的窗口句柄哨兵,唯一语义是"窗口是否存活":退出序第一
/// 步统一落 None,两个后台线程自此不再向窗口投递消息;Post 到死句柄本就无害,
/// 纪律照守。存裸 isize 而非 HWND——windows-rs 的句柄包着 *mut c_void,不是
/// Send,投递侧再包回 HWND。
type SharedHwnd = Arc<Mutex<Option<isize>>>;

mod config;
use config::{ReloadHandle, load_settings, reload_config, spawn_config_watcher};

mod clipboard;
pub(crate) mod crash;
pub(crate) mod events;
mod input;
pub(crate) mod ipc;
mod jumplist;
#[cfg(test)]
mod keyboard_tests;
pub(crate) mod lifecycle;
mod mux_bridge;
pub mod orphan; // pub:tests 直入(真进程集成回归,T02)
mod overlay;
mod palette;
pub(crate) mod pty_bridge;
pub(crate) mod quickterm;
mod render;
mod strip;
mod tab_drag;
mod tabs;
mod taskbar;
mod transfer;
pub mod uia;
pub(crate) mod update;
mod window;
mod window_ipc;
pub mod window_registry; // pub:tests 直入(真窗口生命周期回归,T04)

use input::*;
use overlay::*;
use render::*;
use strip::*;
pub(crate) use tabs::scaled_pt;
use tabs::*;
use window::*;
pub use window::{run, run_attach_mux};

thread_local! {
    static GPU: RefCell<Option<WindowGpu>> = const { RefCell::new(None) };
    static TABS: RefCell<Vec<TabState>> = const { RefCell::new(Vec::new()) };
    static ACTIVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// SharedHwnd 的全局副本:NewTab 动作要起新 forwarder,而 hwnd 哨兵
    /// 只在 run() 手里有——建池时存一份进 TLS(与窗口同生命周期)
    static SHARED_HWND: RefCell<Option<SharedHwnd>> = const { RefCell::new(None) };
    /// 新建标签所需的字体/度量种子(load_settings 快照):热重载后建的
    /// 标签跟随当前设置,而不是启动时的
    static TAB_SEED: RefCell<(Vec<String>, f32)> = const { RefCell::new((Vec::new(), 12.0)) };
    /// 回滚历史上限种子(T5 `scrollback-limit`):只影响之后新建的 pane
    /// (既有会话的 scrollback 不动,同 Ghostty 语义)。
    static SCROLLBACK_LIMIT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(mica_core::surface::SCROLLBACK_LIMIT) };
    /// Default launch command for future terminals; existing sessions keep theirs.
    static QUICK_TERMINAL_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
    static QUICK_TERMINAL_HEIGHT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    static CONTENT_PADDING: RefCell<(f32, f32)> = const { RefCell::new((0.0, 0.0)) };
    static SESSION_COMMAND: RefCell<Option<String>> = const { RefCell::new(None) };
    /// 当前生效调色板(建新标签用;热重载时更新)
    static CURRENT_PALETTE: RefCell<Palette> = const { RefCell::new(Palette::DEFAULT) };
    /// 锁定标题(Ghostty `title` 同义,2026-10-07):Some = 窗口/标签恒显
    /// 此值,OSC 0/2 忽略;None = 跟随 shell 标题(exe 路径智能缩短)
    static TITLE_LOCK: RefCell<Option<String>> = const { RefCell::new(None) };
    /// 打字藏鼠标(Ghostty mouse-hide-while-typing 默认 true):键入隐藏
    /// 指针、移动恢复;ShowCursor 计数严格配对(藏一次显一次)
    static MOUSE_HIDE_ON_TYPE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// 选中即复制(#58 同批:copy-on-select 配置键,false 时松开鼠标
    /// 不写剪贴板——修剪贴板历史双份)
    static COPY_ON_SELECT: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// #80 右键行为(配置驱动;Paste = 粘贴剪贴板)
    static RIGHT_CLICK_PASTE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// #79 修饰键重映射表(encode 前应用;动作判定不受影响)
    static KEY_REMAP: RefCell<Vec<mica_core::keymap::KeyRemap>> =
        const { RefCell::new(Vec::new()) };
    /// #78 透明度档位:true = 透明档(background_opacity),false = 不透明
    static WINDOW_TRANSLUCENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// #77 背景图路径(启动/热重载/设备重建同步;Some(path))
    static BG_IMG_PATH: RefCell<Option<String>> = const { RefCell::new(None) };
    /// #77 背景图混合强度(1.0 未配置时默认 0.9)
    static BG_IMG_ALPHA: std::cell::Cell<f32> = const { std::cell::Cell::new(0.9) };
    /// #88 关闭标签历史(LIFO,容量 8):重开恢复 shell/cwd/标题
    static CLOSED_TABS: RefCell<Vec<ClosedTab>> = const { RefCell::new(Vec::new()) };
    /// #87 重命名模式(键入进查询替换标签标题,Enter 确认/Esc 取消)
    static RENAME_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RENAME_QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static RENAME_IDX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// #78 配置的透明档 alpha(255.0*background_opacity;1.0 = 未配置→0.85 默认)
    static WINDOW_ALPHA_DIM: std::cell::Cell<u8> = const { std::cell::Cell::new(217) };
    /// 原生 Win11 DWM 材质模式(`none | mica | acrylic`)与当前背景配置透明度
    static WINDOW_BACKDROP: std::cell::Cell<mica_core::config::settings::WindowBackdrop> =
        const { std::cell::Cell::new(mica_core::config::settings::WindowBackdrop::None) };
    static WINDOW_BG_OPACITY: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// 鼠标捕获进行中(应用启用 DECSET 1000 族,按下到抬起间全部上报)
    static MOUSE_CAPTURED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// keymap 消费了字母/数字键(ctrl+shift+t 等):TranslateMessage 生成
    /// 的对应 WM_CHAR(0x00-0x1F 控制字节)与 wndproc 返回值无关、照投
    /// 不误——曾致 Ctrl+Shift+T 开新标签的同时给 shell 送去 ^T
    static KEYMAP_ATE_CHAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CURSOR_HIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// strip 动画相位(2026-10-12"丝滑"工程):focus 0..1 连续(1=聚焦,
    /// 条色/标题墨随相位混合,WM_ACTIVATE 设目标 timer 5 渐近 150ms);
    /// CAPS_* 是活跃标签胶囊横移(切/建/关标签时置初值,120ms ease-out
    /// 衰减到 0——Tahoe NSTabBar 切换滑动的移植;上游源码实证:Ghostty
    /// 自身零动画代码,丝滑全靠系统组件,Mica 用 timer 重画逼近)
    static FOCUS_PHASE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    static FOCUS_TARGET: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    static CAPS_START: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    /// 动画起点(Instant 秒);负值 = 无动画
    static CAPS_T0: std::cell::Cell<f64> = const { std::cell::Cell::new(-1.0) };
    /// 标签数缓存(strip_h 用):TABS 是 RefCell,持 borrow_mut 的路径
    /// (拖选坐标换算/分屏建 pane)再借 TABS 会双借 panic——wndproc 内
    /// panic = 进程崩(2026-10-12 闪退实证)。标签数只在建/关标签时变,
    /// 建/关两处同步维护此 Cell
    static TAB_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// #59 启动计时锚(主线程;timer 7 补做非关键初始化时输出分段)
    static START_T0: std::cell::Cell<Option<std::time::Instant>> = const {
        std::cell::Cell::new(None)
    };
    /// #59 延迟初始化只做一次(副窗线程不触发:timer 只挂在主窗 hwnd)
    static DEFER_DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// strip 外观配置快照(load_settings;热重载时整表替换)——几何/
    /// 颜色/字体/动画全从这里走(2026-10-12 全量可配)
    static STRIP_CFG: RefCell<mica_core::config::settings::StripCfg> =
        RefCell::new(mica_core::config::settings::StripCfg::default());
    /// 标签拖拽换序(2026-10-12 挤压式二版):按下置 Some(idx)+捕获,
    /// 手粘光标(DRAG_X),邻位按目标槽实时让位,松手一次性提交顺序
    static DRAG_TAB: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static DRAG_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 被拖标签左缘(px,标签空间含滚动 shift)/ 按下时光标在标签内的偏移
    static DRAG_X: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    static DRAG_GRAB: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    /// 邻位滑移量(按原始标签下标;槽位变化时记跳变差,timer 5 指数
    /// 衰减到 0)——挤压是滑过去不是瞬移(2026-10-12 三版)
    static TAB_DX: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
    /// #57 回看搜索:开态 + 查询串 + 命中表(行 buffer 坐标/列/宽)+ 游标。
    /// 窗口级状态,重绘与 WM_CHAR/WM_KEYDOWN 路由共享
    static SEARCH_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SEARCH_QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static SEARCH_MATCHES: RefCell<Vec<(i32, usize, usize)>> =
        const { RefCell::new(Vec::new()) };
    static SEARCH_IDX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 非 BMP 字符(emoji、扩展区汉字)以 UTF-16 代理对各发一次 WM_CHAR,
    /// 高代理暂存于此,低代理到达时重组成码点
    static PENDING_SURROGATE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// PTY 批量取数复用缓冲(WM_APP_RENDER):免去每批至多 256 KiB 堆分配。
    static PTY_DRAIN_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// 窗口级键位表(Settings 合成;热重载时整表替换)
    static KEYMAP: RefCell<Keymap> = RefCell::new(Keymap::wt_default());
    /// IPC 服务端消息队列(主线程 WM_APP_IPC 时 try_recv)

    /// 2026 同步持帧(D29):h 起置 true,l 或 150ms 超时放帧。
    /// 持帧只跳 draw(数据照 drain+feed,不丢)
    static SYNC_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 合帧定时器(id 4)已武装:续批不再顺延(见 frame_sched)
    static DRAW_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 上次绘帧时刻:持续输出下距上帧超 16ms 即直绘兜底(WM_TIMER 低
    /// 优先级,渲染消息自唤醒链灌满队列时可能永远排不上)
    static LAST_FRAME: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
    /// 光标闪烁相位(true = 亮);开关由配置驱动(settings.cursor_blink)
    static BLINK_PHASE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static CURSOR_BLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 拖选中(WM_LBUTTONDOWN 起、WM_LBUTTONUP 止)
    static MOUSE_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 分屏分割线鼠标拖拽态(#191):拖动期间仅更新视觉比例,松手再 commit ConPTY resize
    static DRAG_DIVIDER: RefCell<Option<mica_core::layout::DividerHit>> =
        const { RefCell::new(None) };
    /// 拖选中光标的客户区坐标(WM_MOUSEMOVE 每次刷新;边缘自动滚动
    /// 定时器(id 9)按它与焦点 pane 边缘的溢出量决定滚动方向与速度)
    static DRAG_SEL_POS: std::cell::Cell<(i32, i32)> =
        const { std::cell::Cell::new((0, 0)) };
    /// 双击命中完整路径/URL 选区时的像素锚点:防止松手前 1~4px 微抖把
    /// 整段路径选区缩回点击处半截;真正拖离 >4px 即解除并允许继续扩选。
    static DBLCLK_SPAN_POS: std::cell::Cell<Option<(i32, i32)>> =
        const { std::cell::Cell::new(None) };
    /// 拖选去重缓存:仅当 `(pane_id, point, side)` 真正变化时才标脏并重绘,
    /// 避免 500-1000Hz 高回报率鼠标在同格内微移引发同步全屏重绘风暴。
    static LAST_DRAG_SEL_PT: std::cell::Cell<Option<(u64, Point, Side)>> =
        const { std::cell::Cell::new(None) };
    /// 边缘滚动定时器(id 9)武装标记:Win32 对同 ID 重复 SetTimer 会把
    /// 倒计时清零重置——拖选中鼠标在窗外微动(高回报率鼠标 1-8ms/帧)
    /// 会持续重置 40ms 节拍导致定时器饥饿("动着不滚,手停才滚"),
    /// 必须像输入续灌定时器一样按武装态去重
    static EDGE_SCROLL_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// hover 追踪已武装(TrackMouseEvent 每 hover 会话只需请求一次)
    static HOVER_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 标签溢出滚动(T8):向左滚过的标签数
    static TAB_SCROLL: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// per-monitor DPI 缩放(M5b/T4):当前窗口 DPI/96;字号在建 router 时
    /// 乘它(度量数学层零改动),配置里的 pt 值不受污染(换屏可逆)
    static DPI_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    static WINDOW_MAXIMIZED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// D28 hover 气泡:URL + 绘制锚(客户区坐标)。None = 不画
    static HOVER_URL: RefCell<Option<(String, f32, f32)>> =
        const { RefCell::new(None) };
    /// #58 悬停路径 span(buffer 行,列,格宽):即时下划线的数据源;
    /// None = 光标不在路径上(WM_MOUSEMOVE 每次刷新,替代 300ms 气泡)
    static HOVER_PATH: RefCell<Option<PathHover>> =
        const { RefCell::new(None) };
    static UNFOCUSED_SPLIT_OPACITY: std::cell::Cell<f32> =
        std::cell::Cell::new(Settings::default().unfocused_split_opacity);
    /// strip 悬停态(2026-10 UI 对标):标签/加号/caption 按钮的反馈
    /// (const 初始化用字面量——Default::default 不是 const fn)
    static HOVER_STRIP: std::cell::Cell<mica_render::frame::StripHover> = const {
        std::cell::Cell::new(mica_render::frame::StripHover {
            tab: None,
            plus: false,
            arrow_l: false,
            arrow_r: false,
            caption: None,
        })
    };
    /// 标签悬停 tooltip(WM_MOUSEHOVER 停留命中标签时记录):(标签下标,
    /// 记录时的标签总数, 绘制锚)。文案渲染每帧现算——pane 徽标备注
    /// 即时反映,清空即回纯标题;总数变了(建/关标签挪动下标)即失效
    static HOVER_TAB_TIP: RefCell<Option<(usize, usize, f32, f32)>> =
        const { RefCell::new(None) };
    /// 上次双击的 (时刻, x, y):三击 = 同位置 450ms 内的第二次双击
    static LAST_DBLCLK: std::cell::RefCell<Option<(std::time::Instant, i32, i32)>> =
        const { std::cell::RefCell::new(None) };
    /// Win32 原生模态拖拽缩放门控(WM_ENTERSIZEMOVE ~ WM_EXITSIZEMOVE):
    /// 拖拽边框期间暂缓 Term::resize + ConPTY ResizePseudoConsole,避免向
    /// agy cli / Ink 等主屏 TUI 连发几十次 resize 风暴引发框线错位与乱排;
    /// 松手(WM_EXITSIZEMOVE)一次性提交最终尺寸。
    static SIZE_MOVE_GATE: std::cell::RefCell<SizeMoveResizeGate> =
        const { std::cell::RefCell::new(SizeMoveResizeGate::new()) };
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct SizeMoveResizeGate {
    in_sizemove: bool,
    pending_size: Option<(f32, f32)>,
}

impl SizeMoveResizeGate {
    const fn new() -> Self {
        Self {
            in_sizemove: false,
            pending_size: None,
        }
    }

    fn enter(&mut self) {
        self.in_sizemove = true;
        self.pending_size = None;
    }

    /// 拖拽边框期间仅记录最新客户区尺寸并返回 `None`(暂缓终端/ConPTY resize);
    /// 非拖拽缩放(最大化/还原/快捷键贴边/启动等)返回 `Some((w, h))` 立即生效。
    fn on_size(&mut self, width: f32, height: f32) -> Option<(f32, f32)> {
        if self.in_sizemove {
            self.pending_size = Some((width, height));
            None
        } else {
            Some((width, height))
        }
    }

    fn is_deferred(&self) -> bool {
        self.in_sizemove
    }

    /// 退出模态拖拽并返回最终待提交尺寸(纯移动无尺寸变化时返回 `None`)。
    fn exit(&mut self) -> Option<(f32, f32)> {
        self.in_sizemove = false;
        self.pending_size.take()
    }
}

/// device lost 纪元号(M5b/T2 + #187):静态而非 TLS——wgpu 的 lost callback 可能
/// 从内部线程触发,且多窗口共享单 Device,递增纪元号让每个存活窗口都能独立检测到
/// 设备丢失并重建各自的 Surface + Renderer(避免单 AtomicBool::swap 只唤醒第一个窗口)。
static GPU_LOST_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 进程级共享 GPU 后端(#187):多窗口与 QuickTerminal 共享单一 `wgpu::Instance` /
/// `Adapter` / `Device` / `Queue` / `RenderPipeline` 与 `SharedAtlasPool`。
static SHARED_GPU: Mutex<Option<(u64, Arc<SharedGpu>)>> = Mutex::new(None);

/// 配置 watcher 的进程级持有:在首帧之后、主窗进入消息循环前建立,
/// **不随主窗销毁**——主窗先关、副窗仍在时热重载必须继续工作。
/// 进程退出时随进程回收(watcher Drop 停后端,线程随进程结束)。
static CONFIG_WATCHER: Mutex<Option<ReloadHandle>> = Mutex::new(None);

/// 存活窗口计数(2026-10-12 多窗口;B2 2026-12 换 Mutex+Condvar):创建
/// +1 / WM_DESTROY -1 且归零 notify_all——run() 尾部条件等待取代 120ms
/// 轮询 park,最终退出即时唤醒
static WINDOW_LIFECYCLE: (Mutex<usize>, std::sync::Condvar) =
    (Mutex::new(0), std::sync::Condvar::new());

/// 窗口创建成功后递增存活计数(CreateWindowExW 成功之后才调用)。
pub(crate) fn window_created() {
    *WINDOW_LIFECYCLE.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
}

/// WM_DESTROY 递减;返回剩余窗口数,归零时唤醒 run() 的等待者。
pub(crate) fn window_destroyed() -> usize {
    let mut count = WINDOW_LIFECYCLE.0.lock().unwrap_or_else(|e| e.into_inner());
    *count = count.saturating_sub(1);
    let remaining = *count;
    if remaining == 0 {
        WINDOW_LIFECYCLE.1.notify_all();
    }
    remaining
}

/// 当前存活窗口数(诊断/退出序判定)。
pub(crate) fn window_count() -> usize {
    *WINDOW_LIFECYCLE.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// 主线程 park:等待最后一窗关闭(条件变量,零轮询)。
pub(crate) fn wait_all_windows_closed() {
    let mut count = WINDOW_LIFECYCLE.0.lock().unwrap_or_else(|e| e.into_inner());
    while *count > 0 {
        count = WINDOW_LIFECYCLE
            .1
            .wait(count)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// F9-02:带预算的版本。返回 true = 计数已归零;false = 超时仍有窗口
/// (退出序据此"确认放弃"——进程反正即将退出,不能无限等)。
pub(crate) fn wait_all_windows_closed_timeout(timeout: Duration) -> bool {
    let mut count = WINDOW_LIFECYCLE.0.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + timeout;
    while *count > 0 {
        let Some(remain) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        let (count_next, _) = WINDOW_LIFECYCLE
            .1
            .wait_timeout(count, remain)
            .unwrap_or_else(|e| e.into_inner());
        count = count_next;
    }
    true
}

/// 进程退出门(F9-02):`run()` 尾部计数归零(进程确定退出)即置位——
/// 此后 window::spawn_controlled_window / window::spawn_window_impl /
/// IPC `new-window` 一律拒绝新窗口创建。半启动窗口线程会被
/// `process::exit` 击杀:PTY 已 spawn 的,shell+conhost 成双孤儿且注册表
/// 已被退出序清掉(不可清理形态);置位后新请求当场拒绝,不再产生
/// 被击杀面。
static PROCESS_EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 退出序置位(run() 尾部,计数归零后);测试可用 false 复位。
pub(crate) fn set_process_exiting(exiting: bool) {
    PROCESS_EXITING.store(exiting, std::sync::atomic::Ordering::Release);
}

/// 新窗口创建入口必须检查:置位 = 进程退出中,拒绝创建。
pub(crate) fn is_process_exiting() -> bool {
    PROCESS_EXITING.load(std::sync::atomic::Ordering::Acquire)
}

/// 测试串行闸:退出门是进程级全局,置位/复位的用例并行会互踩
/// (一方复位后另一方的被测入口放行,断言翻红)。
#[cfg(test)]
pub(crate) fn exit_gate_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 窗口级 GPU 资源(T7 + #187):`shared` 为进程级共享 Device/Pipeline/图集池;
/// 每窗仅持有轻量级 `wgpu_surface` + `config` + `renderer`(独立 globals/instance 缓冲)。
struct WindowGpu {
    shared: Arc<SharedGpu>,
    epoch: u64,
    renderer: Renderer,
    wgpu_surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
}

pub(crate) use pty_bridge::{PtyBacklog, WriteQueue};

/// 单个标签的终端态:GPU 以外的一切(M1 时代的 Terminal 字段原样)。
impl<R> Terminal<R> {
    pub(super) fn effective_progress(&self) -> Option<mica_core::protocol::sidecar::OscProgress> {
        if self.mux_backed {
            self.mux_progress.or_else(|| self.term.progress())
        } else {
            self.term.progress()
        }
    }
}

pub(crate) struct Terminal<R = DwriteRouter> {
    term: Surface,
    pane_id: u64,
    mux_backed: bool,
    domain_id: String,
    domain_kind: mica_mux::protocol::MicaDomainKind,
    initial_cwd: Option<String>,
    extra_env: std::collections::BTreeMap<String, String>,
    badge: Option<mica_core::ipc::PaneBadge>,
    /// Latest OSC 9;4 progress pushed from `mica-mux` (used when `mux_backed = true`).
    mux_progress: Option<mica_core::protocol::sidecar::OscProgress>,
    observed_cwd: Option<String>,
    observed_prompt: (mica_core::ipc::PromptState, Option<i32>),
    observed_title: String,
    output_pending: bool,
    /// 会话(控制面:kill/resize/轮询,全在 UI 线程;写端经
    /// writer_handle 分发给 writer 线程——锁分离,复核 3)
    session: PtySession,
    /// 会话槽位(T08 复核 5:严格 ≤MAX_SESSIONS 的 RAII 占用;
    /// None = pane 无活会话(重启槽位被抢的失败态,可重试)。
    /// 字段顺序保证 permit 在 session 之后 drop。
    session_permit: Option<lifecycle::SessionPermit>,
    /// 有界输出积压(T08:零丢弃背压 + 唤醒合并)
    pty_buf: Arc<pty_bridge::PtyBacklog>,
    /// 单 writer 保序写队列(T08:输入/粘贴/注入/协议回复)
    writeq: Arc<pty_bridge::WriteQueue>,
    /// 输入暂存(T08:统一 FIFO——按键/DSR/IPC/粘贴同序;有界;
    /// 写队列满时的 UI 侧欠账,消息循环分批续灌)
    input_stage: pty_bridge::InputStage,
    /// 当前会话代(与 pty_buf 同源;重启递增,转发线程/写队列据此弃旧)
    session_gen: u64,
    router: R,
    metrics: FontMetrics,
    /// 配置合成出的调色板:渲染实例着色与 OSC 4/10/11/12 应答同源(T2 Settings)
    palette: Palette,
    cols: u16,
    rows: u16,
    /// 行级实例缓存(Task 8):draw_frame 按 damage 增量重建,容量恒等于
    /// 视口行数(结构守恒在 frame::build_rows 内兜底)
    row_insts: Vec<RowInst>,
    /// 重开用(M5b/T3):pane 的 shell 命令串(profile 出处不存,重启等价)
    shell: String,
    /// Titlebar text and shortcut hints share this pane's terminal atlas.
    strip_router: Option<(R, R)>,
    /// 上次消费的图集布局版本(grow 重排即变)——变了必须 force_full
    /// 重建行实例,否则旧 UV 指向重排后的错误条目(一块一块根因)
    last_atlas_ver: u64,
    /// 子进程退出码(M5b/T3):Some = 已退出,冻结尾帧 + strip 提示 + 重开
    exited: Option<u32>,
    /// 结构性失配(resize、热重载换字体/主题)置位:下一帧无视 term 脏区
    /// 强制全量重建。Term::resize 自身会标 full,但那属于上游实现细节,
    /// 几何失配必须显式钉死在本层
    force_full: bool,
    /// 光标闪烁单行标脏:500ms 闪烁仅重建光标所在行,免整屏重建
    blink_dirty: bool,
    /// 内容代号(每次 feed/resize 递增):供 WM_MOUSEMOVE 悬停路径同格缓存判鲜
    content_gen: u64,
}

/// #88 关闭标签的恢复元数据(首个 pane;多 pane 标签重开为单 pane——
/// 布局树不保真,浏览器同款取舍)
struct ClosedTab {
    shell: String,
    cwd: Option<String>,
    extra_env: std::collections::BTreeMap<String, String>,
    title: String,
    color: Option<[u8; 3]>,
}

/// 标签池条目:pane 池 + 布局树 + 池簿记(T7 分屏)。
struct TabState<R = DwriteRouter> {
    /// OSC 0 标题(strip 显示;shell 未设时用占位)
    title: String,
    /// #87 自定义色(标签顶部 2px 色条;None = 无)
    color: Option<[u8; 3]>,
    /// 后台标签有未渲染数据(D18:feed 照跑,渲染跳过)
    dirty: bool,
    panes: Vec<PaneState<R>>,
    layout: mica_core::layout::TabLayout,
    /// focused pane 在 panes 里的下标
    focused: usize,
    /// #193 当前标签广播输入状态(默认关闭)
    broadcast: mica_core::broadcast::BroadcastState,
}

/// 单个 pane:Terminal + 全局 pane id(转发线程 WPARAM 用)。
struct PaneState<R = DwriteRouter> {
    id: u64,
    terminal: Terminal<R>,
}

impl TabState {
    /// 活跃 pane 的 Terminal(全部输入/渲染路径经此)。
    fn active_pane(&mut self) -> Option<&mut Terminal> {
        self.panes.get_mut(self.focused).map(|p| &mut p.terminal)
    }
    /// 同 [`Self::active_pane`] 的共享版(查询类路径:链接查找等)。
    fn active_pane_ref(&self) -> Option<&Terminal> {
        self.panes.get(self.focused).map(|p| &p.terminal)
    }
    fn active_pane_id(&self) -> Option<u64> {
        self.panes.get(self.focused).map(|p| p.id)
    }
    fn pane_by_id(&mut self, id: u64) -> Option<&mut PaneState> {
        self.panes.iter_mut().find(|p| p.id == id)
    }
    fn live_pane_ids(&self) -> Vec<u64> {
        self.panes.iter().map(|p| p.id).collect()
    }
    fn broadcast_target_ids(&self) -> Vec<u64> {
        let live = self.live_pane_ids();
        self.broadcast.target_panes(&live, self.active_pane_id())
    }
    fn broadcast_active_count(&self) -> usize {
        let live = self.live_pane_ids();
        self.broadcast.active_count(&live)
    }
    fn prune_broadcast_after_close(&mut self) {
        let live = self.live_pane_ids();
        self.broadcast.prune_after_close(&live);
    }
    /// Fan input out to every targeted pane (active pane only when broadcast is off,
    /// or all broadcast targets in tab order when broadcast is enabled).
    fn for_each_input_target(&mut self, mut f: impl FnMut(&mut Terminal)) {
        if !self.broadcast.is_enabled() {
            if let Some(t) = self.active_pane() {
                f(t);
            }
            return;
        }
        let targets = self.broadcast_target_ids();
        for id in targets {
            if let Some(pane) = self.pane_by_id(id) {
                f(&mut pane.terminal);
            }
        }
    }
}

/// Quick Terminal 接线辅助(pub(crate) 供 quickterm 模块)
pub(crate) fn quick_terminal_key() -> Option<String> {
    QUICK_TERMINAL_KEY.with(|k| k.borrow().clone())
}

pub(crate) fn quick_terminal_height() -> u8 {
    QUICK_TERMINAL_HEIGHT.with(std::cell::Cell::get)
}

pub(crate) fn tab_seed() -> (Vec<String>, f32) {
    TAB_SEED.with(|s| s.borrow().clone())
}

/// Explicit profiles override the configured default; never rewrite a saved
/// terminal command when restarting or tearing off an existing session.
pub(crate) fn launch_command(profile: Option<&mica_core::profile::Profile>) -> String {
    profile.map(|p| p.command.clone()).unwrap_or_else(|| {
        SESSION_COMMAND
            .with(|s| s.borrow().clone())
            .unwrap_or_else(|| "powershell.exe -NoLogo".into())
    })
}

/// 测试面:无窗口路径种字体/调色板 TLS——quickterm 回归测试直接调
/// quickterm::init,其读 TAB_SEED/CURRENT_PALETTE,而 TLS 默认是空
/// families(会让 DwriteRouter 失败 → init Err)。
#[cfg(test)]
pub(crate) fn seed_tls_for_tests(settings: &mica_core::config::settings::Settings) {
    TAB_SEED.with(|s| *s.borrow_mut() = (settings.font_families.clone(), settings.font_size_pt));
    SESSION_COMMAND.with(|s| *s.borrow_mut() = settings.command.clone());
    CONTENT_PADDING
        .with(|p| *p.borrow_mut() = (settings.window_padding_x, settings.window_padding_y));
    QUICK_TERMINAL_HEIGHT.with(|h| h.set(settings.quick_terminal_height));
    QUICK_TERMINAL_KEY.with(|k| *k.borrow_mut() = settings.quick_terminal_key.clone());
    CURRENT_PALETTE.with(|p| *p.borrow_mut() = settings.palette);
}
pub(crate) fn current_palette() -> Palette {
    CURRENT_PALETTE.with(|p| *p.borrow())
}
/// QT 转发线程:与主 forwarder 同款,但 WM_APP(非 WM_APP_RENDER)投给
/// QT 窗口(独立消息域;WPARAM=0xFF00 哨兵)。
pub(crate) fn spawn_qt_forwarder(
    reader: mica_core::pty::PtyReader,
    backlog: Arc<PtyBacklog>,
    _pane_id: u64,
    epoch: u64,
) {
    std::thread::Builder::new()
        .name("qt-forwarder".into())
        .spawn(move || {
            while let Some(chunk) = reader.recv_block() {
                if backlog.push(epoch, &chunk).is_err() {
                    return;
                }
            }
        })
        .expect("spawn qt forwarder");
}

/// 武装拖选边缘自动滚动(id 9,40ms 一拍)。幂等:已武装时不重设
/// 节拍——重复 SetTimer 会清零倒计时,见 EDGE_SCROLL_ARMED 注释。
fn arm_edge_scroll(hwnd: HWND) {
    if EDGE_SCROLL_ARMED.with(|a| a.replace(true)) {
        return;
    }
    // SAFETY: 目标是本线程窗口
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 9, 40, None);
    }
}

/// 解除边缘自动滚动(幂等)。回到 pane 内/松手/失捕获/每拍条件失效
/// 四处统一走这里,保证任何路径都不留失控定时器。
fn disarm_edge_scroll(hwnd: HWND) {
    if !EDGE_SCROLL_ARMED.with(|a| a.replace(false)) {
        return;
    }
    // SAFETY: 目标是本线程窗口
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 9).ok();
    }
}

/// 输入约定(见 mica_core::input 文档):Enter/Tab/Esc/Backspace/普通字符走
/// WM_CHAR;方向/编辑键没有字符事件,走 WM_KEYDOWN 的 VK 映射。
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        tab_drag::PREVIEW => tab_drag::preview(hwnd, wparam.0 != 0, lparam),
        windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE => {
            SIZE_MOVE_GATE.with(|g| g.borrow_mut().enter());
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_MOVING => {
            set_window_dragging(true);
            tab_drag::native_move(hwnd, false);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE => {
            tab_drag::native_move(hwnd, true);
            set_window_dragging(false);
            let pending = SIZE_MOVE_GATE.with(|g| g.borrow_mut().exit());
            if let Some((w, h)) = pending
                && !TABS.with(|t| t.borrow().is_empty())
                && resize_all_grids(w, h)
            {
                draw_frame();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_CAPTURECHANGED if DRAG_TAB.get().is_some() => {
            tab_drag::cancel();
            draw_frame();
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_CAPTURECHANGED => {
            // 拖选途中丢捕获(Alt+Tab/失焦):按下语义随捕获一起终止,
            // 边缘滚动定时器必须立即解除,否则切窗后仍持续滚动
            if DRAG_DIVIDER.with(|d| d.borrow_mut().take().is_some()) {
                let _ = SIZE_MOVE_GATE.with(|g| g.borrow_mut().exit());
                resize_active_tab_grids();
                draw_frame();
            }
            MOUSE_DOWN.with(|m| m.set(false));
            disarm_edge_scroll(hwnd);
            cancel_search_press();
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_SETCURSOR => {
            let hit = (lparam.0 & 0xffff) as u16 as u32;
            if hit == HTCLIENT {
                let drag_dir = DRAG_DIVIDER.with(|d| d.borrow().as_ref().map(|h| h.dir));
                let dir = drag_dir.or_else(|| {
                    let mut pt = windows::Win32::Foundation::POINT::default();
                    let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                    active_divider_hit(pt.x, pt.y).map(|h| h.dir)
                });
                if let Some(split_dir) = dir {
                    let cursor_id = match split_dir {
                        mica_core::layout::SplitDir::Horizontal => {
                            windows::Win32::UI::WindowsAndMessaging::IDC_SIZEWE
                        }
                        mica_core::layout::SplitDir::Vertical => {
                            windows::Win32::UI::WindowsAndMessaging::IDC_SIZENS
                        }
                    };
                    if let Ok(cur) = LoadCursorW(None, cursor_id) {
                        windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(cur));
                        return LRESULT(1);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN if wparam.0 == 0x1b && DRAG_TAB.get().is_some() => {
            tab_drag::cancel();
            KEYMAP_ATE_CHAR.set(true);
            let _ = ReleaseCapture();
            draw_frame();
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU => {
            let (x, y) = mouse_xy(lparam);
            let mut pt = windows::Win32::Foundation::POINT { x, y };
            if x == -1 && y == -1 {
                let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
            }
            let mut local = pt;
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut local);
            let tab = match strip_hit(local.x, local.y) {
                Some(mica_render::frame::StripTabHit::Tab(i)) => Some(i),
                _ if TAB_COUNT.get() == 1
                    && local.y >= 0
                    && (local.y as f32) < strip_metrics().title_h =>
                {
                    Some(0)
                }
                _ => None,
            };
            if let Some(i) = tab {
                tab_drag::menu(hwnd, i, pt);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_GETOBJECT => {
            if let Some(r) = uia::handle_getobject(hwnd, wparam, lparam) {
                return r;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_IME_SETCONTEXT | WM_IME_STARTCOMPOSITION => {
            // IME 跟随(M5b/T5):激活/开始组合前把组合窗与候选窗定到终端
            // 光标格下缘;默认链(DefWindowProc)负责上下文与结果字符——
            // 提交文本经 WM_IME_CHAR→WM_CHAR 到达,既有 WM_CHAR 路径接管
            position_ime(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE => {
            // 聚焦相位(2026-10-12):失焦洗白不再跳变——设目标后由
            // timer 5 以 150ms 渐近(wparam 低 16 位 0 = WA_INACTIVE)
            let active = (wparam.0 & 0xffff) != 0;
            if active {
                window_ipc::clear_active_attention();
                // L13:窗口重新聚焦上报 mux pane 焦点(daemon 侧
                // is_focused/is_active 依赖该信号)
                tabs::report_active_pane_focus();
            }
            FOCUS_TARGET.with(|t| t.set(if active { 1.0 } else { 0.0 }));
            let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 5, 15, None);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CHAR => {
            hide_cursor_if_typing();
            if palette::handle_char((wparam.0 as u32).try_into().unwrap_or('\0')) {
                return LRESULT(0);
            }
            // #57 搜索态字符全吞(查询/跳转/关闭),不进 pty
            if search_char((wparam.0 as u32).try_into().unwrap_or('\0')) {
                return LRESULT(0);
            }
            // #87 重命名态字符全吞(查询进新名,不进 pty)
            if rename_char((wparam.0 as u32).try_into().unwrap_or('\0')) {
                return LRESULT(0);
            }
            // keymap 已消费该键(如 Ctrl+Shift+T):TranslateMessage 的控制
            // 字节伴生投递吞掉;任何 WM_CHAR 到来都清位(正常打字即复位)
            if KEYMAP_ATE_CHAR.with(std::cell::Cell::take) && (wparam.0 as u32) < 0x20 {
                return LRESULT(0);
            }
            // 代理对重组:Rust 的 char 不含代理码位,不重组的话 emoji
            // 两个 WM_CHAR 都在 from_u32 处变 None 被丢弃,永远发不出去
            let code = wparam.0 as u32;
            let ch = match code {
                0xD800..=0xDBFF => {
                    PENDING_SURROGATE.with(|s| s.set(code));
                    return LRESULT(0); // 等低代理
                }
                0xDC00..=0xDFFF => {
                    let hi = PENDING_SURROGATE.with(|s| s.replace(0));
                    if hi == 0 {
                        return LRESULT(0); // 裸低代理:无效序列丢弃
                    }
                    // 合并码点域恒为 0x10000..=0x10FFFF,标量值必合法
                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (code - 0xDC00))
                        .expect("surrogate pair maps to valid scalar")
                }
                _ => {
                    PENDING_SURROGATE.with(|s| s.set(0)); // 防异常序列残留污染下一对
                    match char::from_u32(code) {
                        Some(c) => c,
                        None => return LRESULT(0),
                    }
                }
            };
            // Tab (plain or modified) is handled on WM_KEYDOWN. Its companion
            // WM_CHAR contains only U+0009 and loses modifier information.
            if ch == '\t' {
                return LRESULT(0);
            }
            // kitty disambiguate 模式下仅 Enter/Backspace/Tab/Esc 已在 WM_KEYDOWN 侧
            // 编码成 CSI-u,其余 C0(如 Ctrl+C=0x03、Ctrl+D=0x04)未被 WM_KEYDOWN 消费,
            // 必须放行给 PTY 否则中断与控制快捷键失效;广播态按每个目标 pane 自身模式独立判定。
            let is_kitty_disambig_char = matches!(ch, '\r' | '\u{8}' | '\t' | '\x1b');
            // Windows 把退格发成 0x08,终端世界统一 DEL(0x7f)
            static DEBUG_KEYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *DEBUG_KEYS.get_or_init(|| std::env::var_os("MICA_DEBUG_KEYS").is_some()) {
                let kitty = TABS.with(|tabs| {
                    tabs.borrow_mut()
                        .get_mut(ACTIVE.get())
                        .and_then(|tab| tab.active_pane())
                        .is_some_and(|t| t.term.kitty_flags().any())
                });
                eprintln!("[key] WM_CHAR ch={ch:?} code={code:#x} kitty={kitty}");
            }
            let mut utf8 = [0u8; 4];
            let bytes: &[u8] = if ch == '\u{8}' {
                &[0x7f]
            } else {
                ch.encode_utf8(&mut utf8).as_bytes() // UTF-8 栈编码,中文/emoji 原样零分配
            };
            TABS.with(|tabs| {
                if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                    tab.for_each_input_target(|t| {
                        if is_kitty_disambig_char && t.term.kitty_flags().disambiguate() {
                            return;
                        }
                        let _ = stage_input(t, bytes);
                    });
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            hide_cursor_if_typing();
            if palette::handle_key(wparam.0 as u32, hwnd) || palette::is_open() {
                return LRESULT(0);
            }
            // #57 搜索态 Up/Down 步进命中,其余键放行(keymap 不会命中,
            // ctrl+shift+f 的 toggle 仍可关——search_char 不碰它)
            if search_key(wparam.0 as u32) {
                return LRESULT(0);
            }
            // 剪贴板组合(T5;T6 Keymap 落地后迁入 Action 表):
            // Ctrl+C 有选区 → 复制并清选区,无选区 → 放行给 WM_CHAR 的
            // 0x03(ETX 中断,WT 同款语义);Ctrl+V / Shift+Insert → 粘贴
            let vk = wparam.0 as u32;
            let mods = current_mods();
            // Keymap 终端外语义优先(D15):命中即消费,不再走 pty 编码。
            // 字母/数字键(VK 0x30..=0x5A)会被 TranslateMessage 生成对应
            // WM_CHAR 控制字节(独立投递,拦不住)——置位让 WM_CHAR 吞
            if let Some(trigger_key) = vk_to_trigger(vk)
                && let Some(action) = KEYMAP.with(|k| k.borrow().lookup(mods, trigger_key))
                && execute_action(action, hwnd)
            {
                if (0x30..=0x5A).contains(&vk) {
                    KEYMAP_ATE_CHAR.set(true);
                }
                return LRESULT(0);
            }
            // The search/rename editor owned Tab's character event before the
            // keydown routing fix; keep it from reaching the terminal beneath.
            if vk == VK_TAB.0 as u32 && (SEARCH_OPEN.get() || RENAME_OPEN.get()) {
                return LRESULT(0);
            }
            if mods.ctrl && !mods.alt && !mods.shift && vk == 'C' as u32 {
                let mut copied = false;
                TABS.with(|tabs| {
                    if let Some(t) = tabs
                        .borrow_mut()
                        .get_mut(ACTIVE.get())
                        .and_then(|tab| tab.active_pane())
                        && let Some(text) = t.term.selection_text()
                    {
                        clipboard::set_text(&text);
                        t.term.selection_clear();
                        t.force_full = true;
                        copied = true;
                    }
                });
                if copied {
                    // 复制即消费:吞伴生 WM_CHAR(0x03 ETX)——否则复制完
                    // 还给 shell 送中断(WT 语义:选中 Ctrl+C 只复制)
                    KEYMAP_ATE_CHAR.with(|c| c.set(true));
                    draw_frame();
                    return LRESULT(0);
                }
            }
            if contextual_paste(mods, vk) {
                // 吞伴生 WM_CHAR(0x16):不置位则 SYN 泄给 pty,PSReadLine
                // 把它当第二次 Ctrl+V 粘贴 → 文本双份(用户实报;与当年
                // Ctrl+Shift+T 送 ^T 同类,keymap 分支修过硬编码漏了)
                KEYMAP_ATE_CHAR.with(|c| c.set(true));
                if let Some(text) = clipboard::get_text() {
                    let mut outcome = PasteOutcome::Accepted;
                    TABS.with(|tabs| {
                        if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                            outcome = paste_text_to_tab(tab, &text);
                        }
                    });
                    // F10-03 接线:借用已还,超容量拒绝段外提示
                    warn_if_paste_rejected(outcome);
                }
                return LRESULT(0);
            }
            // kitty 分流(M4a/D27):flags 非零时功能键走 CSI-u 编码,
            // None(全关/可打印键)回 legacy;repeat = lparam bit30。
            // 广播态按每个目标 pane 自身 kitty_flags / app_cursor_mode 独立编码。
            TABS.with(|tabs| {
                if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                    let kind = if lparam.0 & (1 << 30) != 0 {
                        mica_core::protocol::kitty::EventKind::Repeat
                    } else {
                        mica_core::protocol::kitty::EventKind::Press
                    };
                    let remapped = remap_mods(mods);
                    tab.for_each_input_target(|t| {
                        let flags = t.term.kitty_flags();
                        if flags.any()
                            && let Some(key) = vk_to_key(vk)
                            && let Some(bytes) =
                                mica_core::protocol::kitty::kitty_encode(key, remapped, kind, flags)
                        {
                            let _ = stage_input(t, &bytes);
                            return;
                        }
                        if let Some(bytes) = vkey_bytes(vk, mods, t.term.app_cursor_mode()) {
                            let _ = stage_input(t, &bytes);
                        }
                    });
                }
            });
            LRESULT(0)
        }
        WM_KEYUP => {
            // kitty release 事件(M4a):仅 REPORT_EVENT_TYPES 开启时上报,
            // 其余静默(legacy 无 release 语义)
            let mods = current_mods();
            let vk = wparam.0 as u32;
            TABS.with(|tabs| {
                if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                    tab.for_each_input_target(|t| {
                        let flags = t.term.kitty_flags();
                        if flags
                            .contains(mica_core::protocol::kitty::KittyFlags::REPORT_EVENT_TYPES)
                            && let Some(key) = vk_to_key(vk)
                            && let Some(bytes) = mica_core::protocol::kitty::kitty_encode(
                                key,
                                mods,
                                mica_core::protocol::kitty::EventKind::Release,
                                flags,
                            )
                        {
                            let _ = stage_input(t, &bytes);
                        }
                    });
                }
            });
            LRESULT(0)
        }
        WM_SYSKEYDOWN => {
            // Alt 组合的窗口层路由(M1 已知缺口清账):Alt+方向/编辑键走与
            // WM_KEYDOWN 同一条 encode 路径(alt 位已在 Mods 里,encode 加 ESC
            // 前缀)。我们不认识的系统键(Alt+F4、Alt+Space)必须落回
            // DefWindowProc,吞掉 return 0 会废掉系统行为
            let mods = current_mods();
            let vk = wparam.0 as u32;
            match vkey_bytes(vk, mods, false) {
                Some(_) => {
                    TABS.with(|tabs| {
                        if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                            tab.for_each_input_target(|t| {
                                if let Some(bytes) = vkey_bytes(vk, mods, t.term.app_cursor_mode())
                                {
                                    let _ = stage_input(t, &bytes);
                                }
                            });
                        }
                    });
                    LRESULT(0)
                }
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_SYSCHAR => {
            // Alt+可打印字符 = xterm meta 编码(ESC + 字符)。Alt+Space 等
            // 系统助记符落回 DefWindowProc(菜单激活)
            let code = wparam.0 as u32;
            if code == 0x20 || (code < 0x20 && code != 0x0d && code != 0x08) {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else if let Some(c) = char::from_u32(code) {
                // 退格 0x08 同 WM_CHAR 语义归一为 DEL
                let mut prefixed = vec![0x1b];
                if c == '\u{8}' {
                    prefixed.push(0x7f);
                } else {
                    let mut utf8 = [0u8; 4];
                    prefixed.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
                }
                TABS.with(|tabs| {
                    if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                        tab.for_each_input_target(|t| {
                            let _ = stage_input(t, &prefixed);
                        });
                    }
                });
                LRESULT(0)
            } else {
                LRESULT(0)
            }
        }
        WM_LBUTTONDOWN => {
            let (px, py) = mouse_xy(lparam);
            if search_press(hwnd, px, py) {
                return LRESULT(0);
            }
            // strip 区(T7):命中标签则切换、+ 新建、箭头步进滚动(#39)
            let anim_snap = strip_anim_snapshot();
            match strip_hit_with_anim(px, py, anim_snap) {
                Some(mica_render::frame::StripTabHit::Tab(idx)) => {
                    // 悬停态即刻同步到按下位(点击后旧高亮不再闪别的标签);
                    // 按下即消费悬停语义——标签 tooltip 不残留旧锚点
                    HOVER_STRIP.with(|s| s.set(strip_hover_at(px, py)));
                    clear_tab_tooltip();
                    // × 关闭区(与渲染/strip_hit 同源动画几何):命中标签真实左缘才关
                    let sm = strip_metrics();
                    let n = TABS.with(|t| t.borrow().len());
                    let area_w = GPU
                        .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
                        .unwrap_or(0.0);
                    let scroll = TAB_SCROLL.with(std::cell::Cell::get);
                    if hit_tab_close(px, idx, n, area_w, &sm, scroll, anim_snap) {
                        close_tab(idx);
                        return LRESULT(0);
                    }
                    switch_tab(idx);
                    // 按下即捕获,挤压式拖拽换序(× 区不进);手粘光标
                    {
                        tab_drag::begin(idx);
                        DRAG_SLOT.with(|s| s.set(idx));
                        let w = mica_render::frame::tab_w_now(n, area_w, &sm);
                        let shift = scroll as f32 * sm.tab_min_w;
                        let span = w + sm.tab_gap;
                        let local = px.max(0) as f32 + shift;
                        DRAG_GRAB.with(|g| g.set((local - idx as f32 * span).clamp(0.0, w)));
                        DRAG_X.with(|x| x.set(idx as f32 * span));
                        CAPS_T0.with(|t| t.set(-1.0)); // 切换滑移让位给手粘光标
                        let _ = SetCapture(hwnd);
                        draw_frame();
                    }
                    return LRESULT(0);
                }
                Some(mica_render::frame::StripTabHit::Plus) => {
                    unsafe { start_tab(hwnd) };
                    draw_frame();
                    return LRESULT(0);
                }
                Some(hit @ mica_render::frame::StripTabHit::ArrowLeft)
                | Some(hit @ mica_render::frame::StripTabHit::ArrowRight) => {
                    // TAB_SCROLL 增 = 标签左移看右侧;左箭头减(看左侧)、右箭头增(看右侧)
                    let dir = if matches!(hit, mica_render::frame::StripTabHit::ArrowLeft) {
                        -1
                    } else {
                        1
                    };
                    if tab_scroll_adjust(dir) {
                        draw_frame();
                    }
                    return LRESULT(0);
                }
                None => {}
            }
            // Ctrl+Click 打开链接/路径(D28/#58):命中 OSC 8、纯文本 URL 或路径时
            // 优先于 TUI 鼠标捕获(开启 mouse tracking 的 CLI/TUI 不吞链接点击)。
            if current_mods().ctrl
                && let Some(uri) = link_at(px, py)
            {
                let target = resolve_shell_open_target(&uri);
                let uri = windows::core::HSTRING::from(target);
                // SAFETY: OS open;失败静默(scheme 异常不弹窗)
                unsafe {
                    ShellExecuteW(
                        None,
                        windows::core::w!("open"),
                        windows::core::PCWSTR(uri.as_ptr()),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    );
                }
                return LRESULT(0);
            }
            // 应用捕获鼠标(yazi/TUI 族,DECSET 1000 族):上报优先于
            // 本地选择;捕获按下置位,UP/MOVE 走上报分支
            if forward_mouse(px, py, 0, true, false) {
                MOUSE_DOWN.with(|m| m.set(true));
                MOUSE_CAPTURED.with(|c| c.set(true));
                return LRESULT(0);
            }
            if current_mods().ctrl {
                return LRESULT(0);
            }
            // #191 鼠标拖拽分屏分割线:命中分割线热区时捕获鼠标并在拖动期间
            // 暂缓 ConPTY/Term resize(松手一次性提交,避免 TUI 重排乱位)
            if let Some(hit) = active_divider_hit(px, py) {
                DRAG_DIVIDER.with(|d| *d.borrow_mut() = Some(hit));
                SIZE_MOVE_GATE.with(|g| g.borrow_mut().enter());
                let _ = SetCapture(hwnd);
                return LRESULT(0);
            }
            let mods = current_mods();
            // pane 命中(T7):点中的 pane 聚焦,坐标换算到该 pane 原点;若点在 22px 多 pane 顶条上则仅聚焦不启选区
            let rects = active_pane_rects();
            let hit = rects.iter().find(|(_, r)| {
                (px as f32) >= r.x
                    && (px as f32) < r.x + r.w
                    && (py as f32) >= r.y
                    && (py as f32) < r.y + r.h
            });
            if hit.is_none() {
                let raw_rects = active_pane_raw_rects();
                if let Some((pid, _)) = raw_rects.iter().find(|(_, r)| {
                    (px as f32) >= r.x
                        && (px as f32) < r.x + r.w
                        && (py as f32) >= r.y
                        && (py as f32) < r.y + r.h
                }) {
                    TABS.with(|tabs| {
                        let mut guard = tabs.borrow_mut();
                        if let Some(tab) = guard.get_mut(ACTIVE.get())
                            && let Some(pos) = tab.panes.iter().position(|p| p.id == *pid)
                            && pos != tab.focused
                        {
                            tab.focused = pos;
                            if let Some(t) = tab.active_pane() {
                                window_ipc::clear_attention(t);
                            }
                            for p in tab.panes.iter_mut() {
                                p.terminal.force_full = true;
                            }
                        }
                    });
                    // L13:点击聚焦 mux pane 无条件上报焦点(去抖在内,
                    // 借用已还为前提——report 内部要再借 TABS)
                    tabs::report_active_pane_focus();
                    draw_frame();
                    return LRESULT(0);
                }
            }
            if let Some((pid, r)) = hit {
                TABS.with(|tabs| {
                    let mut guard = tabs.borrow_mut();
                    let Some(tab) = guard.get_mut(ACTIVE.get()) else {
                        return;
                    };
                    if let Some(pos) = tab.panes.iter().position(|p| p.id == *pid)
                        && pos != tab.focused
                    {
                        tab.focused = pos;
                        if let Some(t) = tab.active_pane() {
                            window_ipc::clear_attention(t);
                        }
                        for p in tab.panes.iter_mut() {
                            p.terminal.force_full = true;
                        }
                    }
                    if let Some(t) = tab.pane_by_id(*pid).map(|p| &mut p.terminal) {
                        let offset = t.term.display_offset();
                        let (point, side) = px_to_buffer_point(
                            px as f32 - r.x,
                            py as f32 - r.y,
                            &t.metrics,
                            offset,
                            t.rows as usize,
                        );
                        // Shift+Click 扩选依据"锚点存在"而非"已形成非空
                        // 范围":单击落下的零宽锚点 to_range 为 None,若以
                        // range 判定,滚屏后的 Shift+Click 会重开新选区而
                        // 不是从锚点扩选
                        if mods.shift && t.term.has_selection() {
                            t.term.selection_update(point, side);
                        } else {
                            // Windows 三击序:DOWN → UP → DBLCLK → UP → DOWN(第 3 下在此)
                            let triple = LAST_DBLCLK.with_borrow_mut(|l| {
                                let hit = l.as_ref().is_some_and(|(t, lx, ly)| {
                                    t.elapsed().as_millis() < 450
                                        && (px - *lx).abs() <= 4
                                        && (py - *ly).abs() <= 4
                                });
                                if hit {
                                    *l = None;
                                }
                                hit
                            });
                            let ty = if triple {
                                SelectionType::Lines
                            } else {
                                SelectionType::Simple
                            };
                            t.term.selection_begin(ty, point, side);
                        }
                        t.force_full = true;
                    }
                });
            }
            MOUSE_DOWN.with(|m| m.set(true));
            DBLCLK_SPAN_POS.with(|p| p.set(None));
            LAST_DRAG_SEL_PT.with(|p| p.set(None));
            let _ = SetCapture(hwnd);
            // L13:单击 pane 聚焦上报 mux 焦点(去抖在内,借用已还)
            tabs::report_active_pane_focus();
            draw_frame();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            // 打字藏鼠标的恢复(Ghostty mouse-hide-while-typing):一动即显
            if CURSOR_HIDDEN.take() {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowCursor(true);
                }
            }
            // #191 分割线拖拽中:实时更新布局比例重绘视觉分割线,ConPTY resize 留到松手提交
            if let Some(hit) = DRAG_DIVIDER.with(|d| d.borrow().clone()) {
                let (px, py) = mouse_xy(lparam);
                let ratio = match hit.dir {
                    mica_core::layout::SplitDir::Horizontal => {
                        (px as f32 - hit.area.x) / hit.area.w.max(1.0)
                    }
                    mica_core::layout::SplitDir::Vertical => {
                        (py as f32 - hit.area.y) / hit.area.h.max(1.0)
                    }
                };
                let changed = TABS.with(|tabs| {
                    tabs.borrow_mut()
                        .get_mut(ACTIVE.get())
                        .is_some_and(|tab| tab.layout.set_ratio_at_path(&hit.path, ratio))
                });
                if changed {
                    draw_frame();
                }
                return LRESULT(0);
            }
            // 标签拖拽(挤压式):手粘光标,目标槽随中心跨位变化,邻位
            // 让位由渲染层按槽位序实时完成;顺序只在松手时提交
            if let Some(di) = DRAG_TAB.with(std::cell::Cell::get) {
                let px = (lparam.0 & 0xffff) as u16 as i16 as i32;
                let py = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
                if !tab_drag::owns(di) {
                    tab_drag::cancel();
                    let _ = ReleaseCapture();
                    draw_frame();
                    return LRESULT(0);
                }
                if tab_drag::track(hwnd, px, py) {
                    return LRESULT(0);
                }
                let sm = strip_metrics();
                let area_w = GPU
                    .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
                    .unwrap_or(0.0);
                let n = TAB_COUNT.with(std::cell::Cell::get);
                if n < 2 {
                    return LRESULT(0);
                }
                let w = mica_render::frame::tab_w_now(n, area_w, &sm);
                let shift = TAB_SCROLL.with(std::cell::Cell::get) as f32 * sm.tab_min_w;
                let local = px.max(0) as f32 + shift;
                let x0 = mica_render::frame::tabs_x0(&sm);
                let right = mica_render::frame::tabs_right(area_w, &sm);
                let span = w + sm.tab_gap;
                let grab = DRAG_GRAB.with(std::cell::Cell::get);
                let left = (local - grab).clamp(x0, (right - w).max(x0));
                // 目标槽 = 被拖标签**中心**所在槽(跨过邻位半程即让位)
                let slot =
                    (((left - x0 + w / 2.0) / span).floor() as i64).clamp(0, n as i64 - 1) as usize;
                let old_slot = DRAG_SLOT.with(std::cell::Cell::get);
                if slot != old_slot {
                    // 邻位滑移:从各自当前渲染位滑向新槽位(记跳变差,
                    // timer 5 衰减到 0)——滑过去,不瞬移
                    let order_old = tab_order(n, di, old_slot);
                    let order_new = tab_order(n, di, slot);
                    TAB_DX.with(|d| {
                        let mut d = d.borrow_mut();
                        d.resize(n, 0.0);
                        for i in 0..n {
                            if i == di {
                                continue;
                            }
                            let oo = order_old.iter().position(|&j| j == i).unwrap_or(i);
                            let on = order_new.iter().position(|&j| j == i).unwrap_or(i);
                            let cur = x0 + oo as f32 * span + d.get(i).copied().unwrap_or(0.0);
                            let tgt = x0 + on as f32 * span;
                            d[i] = cur - tgt;
                        }
                    });
                    ensure_anim_timer();
                }
                let moved = left != DRAG_X.with(std::cell::Cell::get) || slot != old_slot;
                DRAG_X.with(|d| d.set(left));
                DRAG_SLOT.with(|s| s.set(slot));
                if moved {
                    draw_frame();
                }
                let _ = di;
                return LRESULT(0);
            }
            if !MOUSE_DOWN.with(std::cell::Cell::get) {
                // D28 hover:非拖选时武装悬停追踪(每会话一次,HOVER/LEAVE 都会重置)
                if !HOVER_ARMED.with(|a| a.replace(true)) {
                    arm_hover(hwnd);
                }
                // strip 悬停实时跟随(2026-10-12):悬停高亮曾只在 300ms
                // 停留事件里更新——扫过别的标签后旧高亮挂着,点标签时
                // 那个无关标签"亮一下"再灭(用户实测)。每 MOVE 刷新即除
                let (hx, hy) = mouse_xy(lparam);
                let hover = strip_hover_at(hx, hy);
                let strip_changed = HOVER_STRIP.with(|s| {
                    let old = s.get();
                    if old != hover {
                        s.set(hover);
                        true
                    } else {
                        false
                    }
                });
                // 悬停目标变了(离开标签/换标签):旧 tooltip 即刻失效,
                // 新标签重等停留(WM_MOUSEHOVER)
                let tip_cleared =
                    strip_changed && HOVER_TAB_TIP.with(|h| h.borrow_mut().take().is_some());
                // #58 路径悬停 span 实时算(单行扫描,轻):即时下划线;
                // 路径上抑制气泡(旧 300ms 气泡循环 = 用户实报鼠标区闪烁)
                let path_changed = update_hover_path(hx, hy);
                if strip_changed || path_changed || tip_cleared {
                    draw_frame();
                }
                return LRESULT(0);
            }
            let (px, py) = mouse_xy(lparam);
            // 应用捕获:拖动全程上报(32+0 = 左键 motion)
            if MOUSE_CAPTURED.with(std::cell::Cell::get) {
                let _ = forward_mouse(px, py, 32, true, true);
                return LRESULT(0);
            }
            // 双击刚选中完整路径/URL 后忽略 ≤4px 的手部微抖,避免把整段选区缩回半截
            if let Some((dx, dy)) = DBLCLK_SPAN_POS.with(std::cell::Cell::get) {
                if (px - dx).abs() <= 4 && (py - dy).abs() <= 4 {
                    return LRESULT(0);
                }
                DBLCLK_SPAN_POS.with(|p| p.set(None));
            }
            // 拖选在焦点 pane 内(坐标相对 pane 原点):仅当目标格或侧边真正变化时
            // 才触发 selection_update + 重绘,消除高回报率鼠标的冗余同步全屏重绘
            let rects = active_pane_rects();
            let mut sel_changed = false;
            TABS.with(|tabs| {
                let mut guard = tabs.borrow_mut();
                let Some(tab) = guard.get_mut(ACTIVE.get()) else {
                    return;
                };
                let Some(pid) = tab.active_pane_id() else {
                    return;
                };
                if let Some((_, r)) = rects.iter().find(|(id, _)| *id == pid)
                    && let Some(t) = tab.pane_by_id(pid).map(|p| &mut p.terminal)
                {
                    let offset = t.term.display_offset();
                    let (point, side) = px_to_buffer_point(
                        px as f32 - r.x,
                        py as f32 - r.y,
                        &t.metrics,
                        offset,
                        t.rows as usize,
                    );
                    let next = Some((pid, point, side));
                    if LAST_DRAG_SEL_PT.with(|p| p.replace(next)) != next {
                        t.term.selection_update(point, side);
                        t.force_full = true;
                        sel_changed = true;
                    }
                }
            });
            // 拖选边缘自动滚动:光标悬到焦点 pane 上/下边缘外才武装
            // 定时器(约 40ms 一拍);回到 pane 内即刻解除,空闲零开销。
            // 走到这里的都是本地拖选——捕获上报与标签拖拽已提前返回。
            DRAG_SEL_POS.with(|p| p.set((px, py)));
            let focused = TABS.with(|tabs| {
                tabs.borrow()
                    .get(ACTIVE.get())
                    .and_then(|tab| tab.active_pane_id())
                    .and_then(|pid| rects.iter().find(|(id, _)| *id == pid).map(|(_, r)| *r))
            });
            if let Some(r) = focused {
                if edge_scroll_lines(py as f32, r.y, r.h) != 0 {
                    arm_edge_scroll(hwnd);
                } else {
                    disarm_edge_scroll(hwnd);
                }
            }
            if sel_changed {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_MOUSEHOVER => {
            // D28:持续 hover 事件流(重武装);悬停格带链接则显气泡
            HOVER_ARMED.with(|a| a.set(false));
            arm_hover(hwnd);
            let (px, py) = mouse_xy(lparam);
            let path_changed = update_hover_path(px, py);
            // #58:路径上用即时下划线(WM_MOUSEMOVE 算的 HOVER_PATH),
            // 气泡退役——300ms 循环 + 锚点跟随是鼠标区闪烁的来源
            let url = if HOVER_PATH.with(|h| h.borrow().is_some()) {
                None
            } else {
                link_at(px, py)
            };
            let changed = HOVER_URL.with(|h| {
                let mut h = h.borrow_mut();
                let same = match (&*h, &url) {
                    (Some((u, _, _)), Some(v)) => u == v,
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    *h = url.map(|u| (u, px as f32 + 14.0, py as f32 + 22.0));
                }
                !same
            });
            // strip 悬停(2026-10):标签/加号/标题区命中变化 → 反馈重绘
            let hover = strip_hover_at(px, py);
            let hover_changed = HOVER_STRIP.with(|s| {
                let old = s.get();
                if old != hover {
                    s.set(hover);
                    true
                } else {
                    false
                }
            });
            // 标签悬停 tooltip:停留命中标签 → 记录锚点(标签总数一并
            // 存,建/关标签后下标漂移即整体失效);文案渲染时现算
            let tip_changed = HOVER_TAB_TIP.with(|h| {
                let mut h = h.borrow_mut();
                let tabs = TAB_COUNT.with(std::cell::Cell::get);
                let want = hover
                    .tab
                    .filter(|&i| i < tabs)
                    .map(|i| (i, tabs, px as f32 + 14.0, py as f32 + 22.0));
                if *h != want {
                    *h = want;
                    true
                } else {
                    false
                }
            });
            if changed || hover_changed || path_changed || tip_changed {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            // TrackMouseEvent TME_LEAVE 投递(675,本地声明——windows-rs 未收录)
            HOVER_ARMED.with(|a| a.set(false));
            clear_hover_path_cache();
            let had = HOVER_URL.with(|h| h.borrow_mut().take().is_some());
            let path_had = HOVER_PATH.with(|h| h.borrow_mut().take().is_some());
            let tip_had = HOVER_TAB_TIP.with(|h| h.borrow_mut().take().is_some());
            let strip_had = HOVER_STRIP.with(|s| {
                let had = s.get() != mica_render::frame::StripHover::default();
                s.set(mica_render::frame::StripHover::default());
                had
            });
            if had || path_had || tip_had || strip_had {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_NCMOUSEMOVE => {
            // caption 按钮区(NCHITTEST 判非客户区)的悬停流:lparam 屏幕
            // 坐标 → 客户系后同源命中;变化即重绘并武装 NC leave
            let mut pt = windows::Win32::Foundation::POINT { x: 0, y: 0 };
            // SAFETY: 坐标换算,输出写回本侧 POINT
            unsafe {
                pt.x = (lparam.0 & 0xffff) as u16 as i16 as i32;
                pt.y = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            }
            let hover = strip_hover_at(pt.x, pt.y);
            let changed = HOVER_STRIP.with(|s| {
                let old = s.get();
                if old != hover {
                    s.set(hover);
                    true
                } else {
                    false
                }
            });
            if changed {
                arm_nc_leave(hwnd);
                draw_frame();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCMOUSELEAVE => {
            // TME_NONCLIENT 投递(674 = 0x02A2,本地声明——windows-rs 未收录)
            let tip_had = HOVER_TAB_TIP.with(|h| h.borrow_mut().take().is_some());
            let had = HOVER_STRIP.with(|s| {
                let had = s.get() != mica_render::frame::StripHover::default();
                s.set(mica_render::frame::StripHover::default());
                had
            });
            if had || tip_had {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            // #80 mouse-right-click = paste:右键粘贴(选区存在先复制);
            // 应用捕获鼠标时上报优先(无论 RIGHT_CLICK_PASTE 开关);strip 区不劫持
            let (px, py) = mouse_xy(lparam);
            if strip_hit(px, py).is_some()
                || forward_mouse(px, py, 2, true, false)
                || !RIGHT_CLICK_PASTE.with(std::cell::Cell::get)
            {
                return LRESULT(0);
            }
            let mut paste_outcome = PasteOutcome::Accepted;
            TABS.with(|tabs| {
                if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get()) {
                    // 选区存在:先复制再读剪贴板,保证粘入的正是刚选中的文本
                    if let Some(sel) = tab.active_pane_ref().and_then(|t| t.term.selection_text())
                        && !sel.is_empty()
                    {
                        clipboard::set_text(&sel);
                    }
                    if let Some(text) = clipboard::get_text() {
                        paste_outcome = paste_text_to_tab(tab, &text);
                    }
                }
            });
            // F10-03 接线:TABS 借用已还,超容量拒绝段外提示
            warn_if_paste_rejected(paste_outcome);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            // WT 语义:中键点标签关闭。strip 外:应用捕获则上报中键
            let (px, py) = mouse_xy(lparam);
            match strip_hit(px, py) {
                Some(mica_render::frame::StripTabHit::Tab(idx)) => close_tab(idx),
                Some(_) => {}
                None => {
                    let _ = forward_mouse(px, py, 1, true, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (px, py) = mouse_xy(lparam);
            // Phase A 更新胶囊点击(NCHITTEST 判 HTCLIENT 才会到这):非
            // 拖选/拖标签的干净点击 → 后台安装流(消息框确认,不阻塞 UI)
            if !MOUSE_DOWN.with(std::cell::Cell::get)
                && DRAG_TAB.with(std::cell::Cell::get).is_none()
                && update::pill_hit(px, py)
            {
                update::begin_install_flow();
                return LRESULT(0);
            }
            if search_release(px, py) {
                return LRESULT(0);
            }
            if DRAG_DIVIDER.with(|d| d.borrow_mut().take().is_some()) {
                let _ = SIZE_MOVE_GATE.with(|g| g.borrow_mut().exit());
                let _ = ReleaseCapture();
                resize_active_tab_grids();
                draw_frame();
                return LRESULT(0);
            }
            MOUSE_DOWN.with(|m| m.set(false));
            DBLCLK_SPAN_POS.with(|p| p.set(None));
            LAST_DRAG_SEL_PT.with(|p| p.set(None));
            // 松手必停:边缘自动滚动定时器立刻解除,不留惯性
            disarm_edge_scroll(hwnd);
            // 拖拽换序提交:被拖标签从原位拔出插入目标槽,活跃跟过去
            if let Some(di) = DRAG_TAB.with(std::cell::Cell::take) {
                let (x, y) = mouse_xy(lparam);
                let external = !tab_drag::owns(di) || tab_drag::drop_external(hwnd, di, x, y);
                if external {
                    tab_drag::cancel();
                    let _ = ReleaseCapture();
                    draw_frame();
                    return LRESULT(0);
                }
                let slot = DRAG_SLOT.with(std::cell::Cell::get);
                if slot != di {
                    TABS.with(|tabs| {
                        let mut guard = tabs.borrow_mut();
                        if di < guard.len() {
                            let t = guard.remove(di);
                            let at = slot.min(guard.len());
                            guard.insert(at, t);
                            ACTIVE.with(|a| a.set(at));
                        }
                    });
                }
                TAB_DX.with(|d| d.borrow_mut().clear()); // 各标签已在视觉终位
                draw_frame();
            }
            let _ = ReleaseCapture();
            if MOUSE_CAPTURED.with(std::cell::Cell::take) {
                let (px, py) = mouse_xy(lparam);
                let _ = forward_mouse(px, py, 0, false, false);
                return LRESULT(0);
            }
            // copy-on-select(copy-on-select 配置键,默认 true):选区完成
            // 即入剪贴板;空选区(单击清除)不覆盖;false 时只走显式 Ctrl+C
            TABS.with(|tabs| {
                let mut guard = tabs.borrow_mut();
                if let Some(t) = guard
                    .get_mut(ACTIVE.get())
                    .and_then(|tab| tab.active_pane())
                    && let Some(text) = t.term.selection_text()
                    && !text.is_empty()
                    && COPY_ON_SELECT.with(std::cell::Cell::get)
                {
                    clipboard::set_text(&text);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (px, py) = mouse_xy(lparam);
            if search_press(hwnd, px, py) {
                return LRESULT(0);
            }
            // 双击记位(供随后 450ms 内第三下 WM_LBUTTONDOWN 升格行选择);
            // 连续第二次双击也兼容升格行选择
            let ty = LAST_DBLCLK.with_borrow_mut(|l| {
                let triple = l.as_ref().is_some_and(|(t, lx, ly)| {
                    t.elapsed().as_millis() < 450 && (px - *lx).abs() <= 4 && (py - *ly).abs() <= 4
                });
                if triple {
                    *l = None;
                    SelectionType::Lines
                } else {
                    *l = Some((std::time::Instant::now(), px, py));
                    SelectionType::Semantic
                }
            });
            let rects = active_pane_rects();
            if let Some((pane_id, rect)) = rects.into_iter().find(|(_, r)| {
                px as f32 >= r.x
                    && (px as f32) < r.x + r.w
                    && py as f32 >= r.y
                    && (py as f32) < r.y + r.h
            }) {
                TABS.with(|tabs| {
                    let mut tabs = tabs.borrow_mut();
                    if let Some(tab) = tabs.get_mut(ACTIVE.get())
                        && let Some(index) = tab.panes.iter().position(|p| p.id == pane_id)
                    {
                        tab.focused = index;
                        if let Some(t) = tab.active_pane() {
                            window_ipc::clear_attention(t);
                        }
                        let t = &mut tab.panes[index].terminal;
                        let (point, side) = px_to_buffer_point(
                            px as f32 - rect.x,
                            py as f32 - rect.y,
                            &t.metrics,
                            t.term.display_offset(),
                            t.rows as usize,
                        );
                        if ty == SelectionType::Semantic
                            && let Some((start_col, cells)) =
                                semantic_click_span(&t.term, point.line.0, point.column.0)
                            && cells > 0
                        {
                            let start = Point::new(point.line, Column(start_col));
                            let end = Point::new(point.line, Column(start_col + cells - 1));
                            t.term
                                .selection_begin(SelectionType::Simple, start, Side::Left);
                            t.term.selection_update(end, Side::Right);
                            DBLCLK_SPAN_POS.with(|p| p.set(Some((px, py))));
                        } else {
                            DBLCLK_SPAN_POS.with(|p| p.set(None));
                            t.term.selection_begin(ty, point, side);
                        }
                        t.force_full = true;
                    }
                });
            }
            MOUSE_DOWN.with(|m| m.set(true));
            LAST_DRAG_SEL_PT.with(|p| p.set(None));
            let _ = SetCapture(hwnd);
            // L13:三击/语义选择的 pane 聚焦同样上报 mux 焦点(去抖在内)
            tabs::report_active_pane_focus();
            draw_frame();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            clear_hover_path_cache();
            HOVER_PATH.with(|h| h.borrow_mut().take());
            HOVER_URL.with(|h| h.borrow_mut().take());
            // 高位有符号 delta,120/格;WT 惯例 3 行/格(=delta/40)。
            // delta 正 = 滚轮向上 = 看历史(上游 Scroll::Delta 正值增 offset)
            let delta = ((wparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
            // strip 上的滚轮 = 标签列表滚动(T8 溢出);lparam 是屏幕坐标
            let mut pt = windows::Win32::Foundation::POINT {
                x: (lparam.0 & 0xffff) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
            };
            // SAFETY: 坐标换算,输出写回本侧 POINT;失败仅停留在屏幕系
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            }
            if pt.y >= 0 && (pt.y as f32) < strip_h() {
                // 滚轮向上 = 看左侧标签(减小 TAB_SCROLL),向下 = 看右侧标签(增大)
                if tab_scroll_adjust(if delta > 0 { -1 } else { 1 }) {
                    draw_frame();
                }
                return LRESULT(0);
            }
            // 应用捕获鼠标:滚轮上报(64=上/65=下,每 120 一事件)优先
            // 于滚回——yazi/TUI 用它滚列表
            {
                let notches = (delta.abs() / 120).max(1);
                let btn = if delta > 0 { 64 } else { 65 };
                let mut sent = false;
                for _ in 0..notches {
                    if forward_mouse(pt.x, pt.y, btn, true, false) {
                        sent = true;
                    }
                }
                if sent {
                    return LRESULT(0);
                }
            }
            let mut scrolled = false;
            TABS.with(|tabs| {
                if let Some(t) = tabs
                    .borrow_mut()
                    .get_mut(ACTIVE.get())
                    .and_then(|tab| tab.active_pane())
                {
                    t.term.scroll_display(ScrollCommand::Delta(delta / 40));
                    // 拖选接续滚轮(T6):按住拖选中滚轮,选区端点跟视口边缘走
                    if MOUSE_DOWN.with(std::cell::Cell::get) {
                        t.term.selection_extend_edge(delta > 0);
                    }
                    // 视口几何变了(视口行 → buffer 行的映射整体位移):
                    // 行缓存的"行 i"语义失效,显式全量(与 resize 同性质)
                    t.force_full = true;
                    scrolled = true;
                }
            });
            if scrolled {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            // 客户区全由 wgpu 清屏:阻止系统擦背景——resize 时旧内容闪白
            // 的来源就是这擦除(D3D 未准备好前的一帧系统底色)
            LRESULT(1)
        }
        WM_DPICHANGED => {
            // 跨屏拖动/系统缩放变更(M5b/T4):wparam 高 16 位 = 新 DPI;
            // lparam = 建议矩形指针(按新 DPI 的同逻辑尺寸,系统惯例采纳)
            let dpi = ((wparam.0 >> 16) & 0xffff) as u32;
            // SAFETY: lparam 指向系统栈上的 RECT,本消息期间有效
            let suggested: &RECT = unsafe { &*(lparam.0 as *const RECT) };
            eprintln!(
                "[dpi] CHANGED →{dpi} suggested {}x{} @{},{}",
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                suggested.left,
                suggested.top
            );
            // SAFETY: 按建议矩形重定尺寸(无激活无置顶)
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                );
            }
            reload_dpi(hwnd, dpi);
            draw_frame();
            LRESULT(0)
        }
        WM_SIZE => {
            // lparam 低位 = 客户区宽,高位 = 客户区高(像素)
            let width = (lparam.0 & 0xffff) as u32;
            let height = ((lparam.0 >> 16) & 0xffff) as u32;
            if std::env::var_os("MICA_DEBUG_DPI").is_some() {
                eprintln!("[dpi] WM_SIZE {width}x{height} wparam={}", wparam.0);
            }
            if wparam.0 == windows::Win32::UI::WindowsAndMessaging::SIZE_MINIMIZED as usize
                || width == 0
                || height == 0
            {
                return LRESULT(0); // 最小化
            }
            let maximized =
                wparam.0 == windows::Win32::UI::WindowsAndMessaging::SIZE_MAXIMIZED as usize;
            let mut resized = WINDOW_MAXIMIZED.replace(maximized) != maximized;
            if let Some((w, h)) =
                SIZE_MOVE_GATE.with(|g| g.borrow_mut().on_size(width as f32, height as f32))
            {
                resized |= resize_all_grids(w, h);
            }
            GPU.with(|g| {
                if let Some(gpu) = g.borrow_mut().as_mut()
                    && (gpu.config.width != width || gpu.config.height != height)
                {
                    gpu.config.width = width;
                    gpu.config.height = height;
                    gpu.shared.configure_surface(&gpu.wgpu_surface, &gpu.config);
                    resized = true;
                }
            });
            // draw_frame 自己也要借 TABS/GPU,必须在 with 之外调用
            if resized {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_APP_RENDER => {
            // pty 数据到了(转发线程 Post,WPARAM = tab id):取空共享缓冲 →
            // 喂终端 → 查询应答写回(否则 shell 会卡在等应答)→ 标题 → 重绘。
            // 后台标签(D18)只置脏不画;输入回显经 pty 回来走同一唤醒
            let pane_id = wparam.0 as u64;
            let mut drew = false;
            TABS.with(|tabs| {
                let mut guard = tabs.borrow_mut();
                // pane 全局寻址(T7):pane id 跨标签唯一
                let Some(tab_idx) = guard
                    .iter()
                    .position(|tab| tab.panes.iter().any(|p| p.id == pane_id))
                else {
                    return; // pane 已关,残余投递丢弃
                };
                let is_active = tab_idx == ACTIVE.get();
                let Some(t) = guard
                    .get_mut(tab_idx)
                    .and_then(|tab| tab.pane_by_id(pane_id))
                    .map(|p| &mut p.terminal)
                else {
                    return;
                };
                // T08 批预算:单批 ≤256 KiB,余量补投自唤醒续批(让出
                // 消息循环,DSR 应答/输入不被长批饿死)
                // T08 批预算:单批 ≤256 KiB;drain_batch 内部完成
                // "清标记→复查→补通知"的防丢唤醒契约(含续批自唤醒)
                let pending = std::mem::take(&mut t.output_pending);
                let old_offset = t.term.display_offset();
                let old_hist = t.term.grid_dims().0;
                let had_bytes = PTY_DRAIN_BUF.with(|buf| {
                    let mut bytes = buf.borrow_mut();
                    let ok = t
                        .pty_buf
                        .drain_batch_into(pty_bridge::UI_BATCH_BYTES, &mut bytes);
                    if ok {
                        t.term.feed(&bytes);
                        t.content_gen = t.content_gen.wrapping_add(1);
                        bytes.clear();
                    }
                    ok
                });
                if !had_bytes && !pending {
                    return;
                }
                flush_input(t);

                // 钉在历史区时:仅在部分重叠视口、滚动偏移变化或历史已触顶/增长时全量重绘,
                // 避免滚回超过一页阅读日志时后台进度条/光标原地刷新触发整屏重绘。
                let new_offset = t.term.display_offset();
                if new_offset > 0
                    && (new_offset < usize::from(t.rows)
                        || new_offset != old_offset
                        || old_hist >= mica_core::surface::SCROLLBACK_LIMIT
                        || t.term.grid_dims().0 != old_hist)
                {
                    t.force_full = true;
                }
                // 终端对查询的应答(DSR/OSC)必须写回 pty,否则 shell 会卡在等待
                for reply in t.term.take_pty_writes() {
                    let _ = stage_input(t, reply.as_bytes());
                }
                // OSC 52 写向(tmux 复制到本机):转交系统剪贴板
                // (多条取最后一条——同一轮多次 set 是覆盖语义)
                if let Some(text) = t.term.take_clipboard_out().pop() {
                    clipboard::set_text(&text);
                }
                // 2026 同步输出(D29):持帧只跳 draw,数据已照 feed,不丢。
                // 先取状态到局部再写 guard,避开 t(&mut 借用)与 guard 交叉
                // 全部 t 状态先取局部(t 是 guard 的 &mut,不再交叉借用 guard
                let title_opt: Option<String> = window_ipc::observe_output(t)
                    .or_else(|| pending.then(|| t.observed_title.clone()));
                // OSC 133 行属性表(D37):core 持久累积(上限内),app 不再
                // 排空;jump(T2)与 exit 状态点(T3)经 shell_marks() 消费
                let sync_open = t.term.sync_output_active();
                let was_held = SYNC_HELD.replace(false);
                if sync_open {
                    t.force_full = true;
                }
                if let Some(title) = title_opt {
                    // 锁定标题(Ghostty `title`):OSC 0/2 忽略;窗口标题
                    // 保持锁定值(draw_frame titles 已同源,无需另写)。
                    // F10-07:重命名锁定的标签(pinned)同样不被 OSC 0/2 覆写。
                    let shown = pinned_title_of_tab(&guard[tab_idx])
                        .unwrap_or_else(|| pretty_title(&title));
                    guard[tab_idx].title = shown.clone();
                    if is_active {
                        let win_title = TITLE_LOCK.with(|t| t.borrow().clone()).unwrap_or(shown);
                        let _ = SetWindowTextW(hwnd, &HSTRING::from(win_title));
                    }
                }
                if is_active {
                    if sync_open {
                        // 起安全阀(D29):150ms 内 2026-l 不来即强制放帧
                        SYNC_HELD.with(|f| f.set(true));
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                            Some(hwnd),
                            2,
                            150,
                            None,
                        );
                    } else if was_held {
                        // 窗口刚关(2026-l 到达):放一帧全量
                        windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 2).ok();
                        drew = true; // l 即刻放帧
                    } else {
                        drew = true;
                    }
                } else {
                    guard[tab_idx].dirty = true;
                }
            });
            // 合帧去抖(2026-10-07):应用重绘是几十次独立小写入,逐块
            // 立绘 = 肉眼可见的"一块一块长出来"(用户实测 Claude Code)。
            // 数据到 → 5ms 定时器,窗口期内的新块同帧合并——5ms 对打字
            // 回显无感,对突发重绘是整数量级的合并。2026 的持帧路径
            // ConPTY 场景不可达(边界清单),这是其通用替代。
            // 2026-11-10:改"只武装一次"——旧版每批重置定时器,持续输出
            // 快于 5ms/批时绘制被无限顺延;距上帧超 16ms 直绘兜底
            // (WM_TIMER 低优先级,自唤醒链灌满队列时排不上)
            if drew {
                let since = LAST_FRAME.with(|f| f.get().map(|t| t.elapsed()));
                match frame_sched(DRAW_ARMED.with(std::cell::Cell::get), since) {
                    FrameSched::DrawNow => {
                        DRAW_ARMED.with(|a| a.set(false));
                        windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 4).ok();
                        draw_frame();
                    }
                    FrameSched::Arm => {
                        DRAW_ARMED.with(|a| a.set(true));
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                            Some(hwnd),
                            4,
                            COALESCE_FRAME_MS,
                            None,
                        );
                    }
                    FrameSched::Pending => {}
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            // id 分流:2 = 2026 同步安全阀(D29);1 = 光标闪烁(D20);
            // 3 = 子进程退出轮询(M5b/T3);4 = 合帧去抖到期(WM_APP_RENDER);
            // 5 = strip 动画步进(focus 相位/胶囊滑移,2026-10-12);
            // 9 = 拖选边缘自动滚动(光标悬在 pane 边缘外期间按拍推进)
            match wparam.0 {
                9 => {
                    // 每拍复查前置条件:本地拖选中(非捕获上报、非标签
                    // 拖拽)且光标确实在边缘外;任一不满足即自解除武装。
                    // 滚到历史顶/底后 offset 不再变化——不更新选区也不
                    // 重绘(选区列向变化由 WM_MOUSEMOVE 实时推进),
                    // 避免 25fps 空转全量重绘;此时同样解除武装,待下一
                    // 次 MOUSEMOVE 再按需重武装
                    let (sx, sy) = DRAG_SEL_POS.with(std::cell::Cell::get);
                    let mut scrolled = false;
                    if MOUSE_DOWN.with(std::cell::Cell::get)
                        && !MOUSE_CAPTURED.with(std::cell::Cell::get)
                        && DRAG_TAB.with(std::cell::Cell::get).is_none()
                    {
                        let rects = active_pane_rects();
                        TABS.with(|tabs| {
                            let mut guard = tabs.borrow_mut();
                            let Some(tab) = guard.get_mut(ACTIVE.get()) else {
                                return;
                            };
                            let Some(pid) = tab.active_pane_id() else {
                                return;
                            };
                            let Some((_, r)) = rects.iter().find(|(id, _)| *id == pid) else {
                                return;
                            };
                            let lines = edge_scroll_lines(sy as f32, r.y, r.h);
                            if lines == 0 {
                                return;
                            }
                            if let Some(t) = tab.pane_by_id(pid).map(|p| &mut p.terminal) {
                                let prev_offset = t.term.display_offset();
                                t.term.scroll_display(ScrollCommand::Delta(lines));
                                if t.term.display_offset() == prev_offset {
                                    return;
                                }
                                scrolled = true;
                                let offset = t.term.display_offset();
                                let (point, side) = px_to_buffer_point(
                                    sx as f32 - r.x,
                                    sy as f32 - r.y,
                                    &t.metrics,
                                    offset,
                                    t.rows as usize,
                                );
                                t.term.selection_update(point, side);
                                t.force_full = true;
                            }
                        });
                    }
                    if scrolled {
                        draw_frame();
                    } else {
                        disarm_edge_scroll(hwnd);
                    }
                }
                8 => {
                    // T08 三次返工:输入续灌心跳(真实接线——shell 静默时
                    // WM_APP_RENDER 不来,这是欠账唯一推进者;覆盖全部 pane)
                    flush_all_panes();
                }
                3 => {
                    // 子进程退出轮询(M5b/T3):无论是否有新退出均直接收尾,不得落入闪烁分支
                    if poll_exits() {
                        draw_frame();
                    }
                }
                7 => {
                    // #59 非关键初始化补做(一拍定时器;主线程 = TLS 安全)
                    windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 7).ok();
                    unsafe { deferred_init(hwnd) };
                }
                5 => {
                    if strip_anim_step() {
                        ensure_anim_timer();
                    } else {
                        windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 5).ok();
                    }
                    draw_frame();
                }
                4 => {
                    DRAW_ARMED.with(|a| a.set(false));
                    windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 4).ok();
                    draw_frame();
                }
                2 => {
                    windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 2).ok();
                    if SYNC_HELD.with(std::cell::Cell::take) {
                        TABS.with(|tabs| {
                            if let Some(t) = tabs.borrow_mut().get_mut(ACTIVE.get())
                                && let Some(p) = t.active_pane()
                            {
                                p.term.mark_sync_flushed();
                                p.force_full = true;
                            }
                        });
                        draw_frame();
                    }
                }
                1 => {
                    // 光标闪烁(D20):翻相位,仅标脏光标所在行(免整屏 rebuild)
                    BLINK_PHASE.with(|p| p.set(!p.get()));
                    TABS.with(|tabs| {
                        if let Some(t) = tabs.borrow_mut().get_mut(ACTIVE.get())
                            && let Some(p) = t.active_pane()
                        {
                            p.blink_dirty = true;
                        }
                    });
                    draw_frame();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_NCCALCSIZE => {
            // Maximized outer bounds include an invisible resize frame that
            // extends beyond the work area. Keep the custom chrome inside it.
            if wparam.0 == 1 {
                if windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool() {
                    use windows::Win32::UI::WindowsAndMessaging::NCCALCSIZE_PARAMS;
                    let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                    params.rgrc[0] = maximized_client_rect(params.rgrc[0]);
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCHITTEST => {
            let (x, y) = mouse_xy(lparam);
            let mut point = windows::Win32::Foundation::POINT { x, y };
            let mut client = RECT::default();
            if !windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point).as_bool()
                || GetClientRect(hwnd, &mut client).is_err()
            {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let (cx, cy) = (point.x, point.y);
            let (w, h) = (client.right, client.bottom);
            let sm = strip_metrics();
            let sh = strip_h() as i32; // 动态:单标签 = 仅标题行高
            // 边缘 8 向 resize(优先于一切)
            let rb = resize_border();
            let (near_l, near_r) = (cx < rb, cx >= w - rb);
            let (near_t, near_b) = (cy < rb, cy >= h - rb);
            if !WINDOW_MAXIMIZED.get() {
                if near_t && near_l {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if near_t && near_r {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if near_b && near_l {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if near_b && near_r {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if near_l {
                    return LRESULT(HTLEFT as isize);
                }
                if near_r {
                    return LRESULT(HTRIGHT as isize);
                }
                if near_t {
                    return LRESULT(HTTOP as isize);
                }
                if near_b {
                    return LRESULT(HTBOTTOM as isize);
                }
            }
            // 双行条(2026-10-12):第一行 = 标题 + caption 三键(右端;
            // 其余 = 拖拽);第二行 = 标签与右端 "+"(HTCLIENT,点击走
            // WM_LBUTTONDOWN 的切换/新建/× 分支),空档 = 拖拽区——
            // T8 教训:整条判 HTCAPTION 会把标签点击变成拖窗
            if cy < sh {
                if cy < sm.title_h as i32 {
                    let btn_left = w - (sm.caption_w * 3.0) as i32;
                    if cx >= btn_left {
                        if ((cx - btn_left) as f32) < sm.caption_w {
                            return LRESULT(HTMINBUTTON as isize);
                        }
                        if ((cx - btn_left) as f32) < sm.caption_w * 2.0 {
                            return LRESULT(HTMAXBUTTON as isize);
                        }
                        return LRESULT(HTCLOSE as isize);
                    }
                    // Phase A 更新胶囊:命中判 HTCLIENT(点击走 WM_LBUTTONUP
                    // 的安装流);矩形 = 最近一帧 update_pill_rect 的几何
                    if update::pill_hit(cx, cy) {
                        return LRESULT(HTCLIENT as isize);
                    }
                    return LRESULT(HTCAPTION as isize);
                }
                if strip_hit(cx, cy).is_some() {
                    return LRESULT(HTCLIENT as isize);
                }
                return LRESULT(HTCAPTION as isize);
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_NCLBUTTONDOWN => {
            // 最大化态拖 caption = 还原并继续拖(#34):无边框窗 DefWindowProc
            // 不自动还原,手动 SC_RESTORE 后进入移动循环(SC_MOVE|HTCAPTION,
            // Chrome 同款手法)。还原位置暂取旧矩形(光标跟随重定位留打磨)
            if wparam.0 as u32 == HTCAPTION {
                set_window_dragging(true);
                let result = if windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool() {
                    let _ = SendMessageW(
                        hwnd,
                        WM_SYSCOMMAND,
                        Some(WPARAM(SC_RESTORE as usize)),
                        Some(LPARAM(0)),
                    );
                    SendMessageW(hwnd, WM_SYSCOMMAND, Some(WPARAM(0xF012)), Some(lparam))
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                };
                // Also restore after a simple press or Esc-cancelled move.
                set_window_dragging(false);
                return result;
            }
            // 系统按钮(T8):SC 命令驱动最小化/最大化;关闭走销毁路径
            match wparam.0 as u32 {
                HTMINBUTTON => {
                    let _ = SendMessageW(
                        hwnd,
                        WM_SYSCOMMAND,
                        Some(WPARAM(SC_MINIMIZE as usize)),
                        Some(LPARAM(0)),
                    );
                }
                HTMAXBUTTON => {
                    let cmd = if windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool() {
                        SC_RESTORE
                    } else {
                        SC_MAXIMIZE
                    };
                    let _ = SendMessageW(
                        hwnd,
                        WM_SYSCOMMAND,
                        Some(WPARAM(cmd as usize)),
                        Some(LPARAM(0)),
                    );
                }
                HTCLOSE => {
                    // T04:统一关闭入口——投 WM_CLOSE(wndproc 里走真
                    // DestroyWindow)。旧实现投伪 WM_DESTROY:计数与退出
                    // 序照跑但 HWND 不销毁,副窗场景留僵尸窗口
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        WM_NCLBUTTONDBLCLK => {
            // 双击顶栏 = 最大化/还原(WT 同款)
            if wparam.0 as u32 == HTCAPTION {
                let cmd = if windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool() {
                    SC_RESTORE
                } else {
                    SC_MAXIMIZE
                };
                let _ = SendMessageW(
                    hwnd,
                    WM_SYSCOMMAND,
                    Some(WPARAM(cmd as usize)),
                    Some(LPARAM(0)),
                );
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_WINDOW_IPC => {
            window_ipc::drain(hwnd);
            LRESULT(0)
        }
        WM_APP_MUX => {
            mux_bridge::drain(hwnd);
            LRESULT(0)
        }
        WM_APP_MERGE_WINDOWS => {
            // B2 MergeAllWindows:本窗是源,把全部标签迁往目标窗后自空退出
            window::merge_into_target(HWND(lparam.0 as *mut std::ffi::c_void));
            LRESULT(0)
        }
        WM_PAINT => {
            // 先清无效区防重入循环;窗口已就绪且非最小化时补绘一帧,
            // 防止最小化还原 / 锁屏唤醒 / DWM 重绘或 swapchain 过期后残留黑屏。
            let _ = ValidateRect(Some(hwnd), None);
            if !windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool()
                && GPU.with(|g| g.borrow().is_some())
                && !TABS.with(|t| t.borrow().is_empty())
            {
                draw_frame();
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED => {
            if config::system_theme_changed() {
                let _ = PostMessageW(Some(hwnd), WM_APP_CONFIG, WPARAM(0), LPARAM(0));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_TRANSFER => {
            transfer::receive(hwnd, wparam.0, lparam.0 as usize);
            LRESULT(0)
        }
        WM_APP_CLOSE_EMPTY => {
            if TABS.with(|t| t.borrow().is_empty()) {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_DETACH_READY => {
            window::finish_detach();
            LRESULT(0)
        }
        WM_APP_CONFIG => {
            // 配置热重载(watch 线程去抖后投递);主线程执行,失败保旧
            reload_config(hwnd);
            LRESULT(0)
        }
        update::WM_APP_UPDATE => {
            // Phase A:后台更新检查发现新版本——胶囊由渲染帧从进程级
            // AVAILABLE_UPDATE 取版本串,这里只需重绘一帧让它出现
            draw_frame();
            LRESULT(0)
        }
        WM_CLOSE => {
            // T04 统一关闭入口:一切关闭(Alt+F4 走 DefWindowProc 同途、
            // caption ×、最后标签)都到达这里,真实销毁 HWND;WM_DESTROY
            // 才减计数/发退出——禁止再伪造 WM_DESTROY
            // SAFETY: 本线程拥有该窗口,销毁合法
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            // 真实销毁(WM_CLOSE → DestroyWindow)必经;注销窗口表在
            // 计数递减前,此后 IPC/配置通知不再寻址本窗
            let slot = SHARED_HWND
                .with(|s| s.borrow().clone())
                .unwrap_or_else(|| Arc::new(Mutex::new(Some(hwnd.0 as isize))));
            window_ipc::unregister(hwnd);
            window_registry::unregister(&slot);
            // T4:清掉本窗口的 UIA Name 条目(多窗口开合不再累积)。
            uia::clear_window_name(hwnd);
            window_destroyed();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 粘贴入口(复核 3/4):**与提交同一个事务组件**——`stage_into`
/// 自身就是整体接受/整体拒绝(预判与提交同源,FIFO 与容量规则内在),
#[cfg(test)]
mod tests {
    use super::{
        FrameSched, detect_path_token, fit_outer_size, frame_sched, normalize_path_token,
        pretty_title,
    };

    #[test]
    fn fit_outer_size_constrains_only_what_exceeds_work_area() {
        // 大屏:请求原样通过(本机 2032×1041 精确回归的纯函数面)
        assert_eq!(fit_outer_size((2032, 1041), (2560, 1440)), (2032, 1041));
        // 小屏(1024×768 runner 实测 work):整体收到工作区
        assert_eq!(fit_outer_size((2032, 1041), (1024, 728)), (1024, 728));
        // 工作区内请求不受影响
        assert_eq!(fit_outer_size((640, 480), (1024, 728)), (640, 480));
    }

    #[test]
    fn exact_pixel_window_size_overrides_cell_dimensions() {
        let settings = mica_core::config::settings::resolve(
            "window-size-pixels = 2032,1041\nwindow-width = 10\nwindow-height = 4",
        )
        .unwrap();
        let metrics = mica_render::font::metrics::FontMetrics {
            cell_width: 10.0,
            line_height: 20.0,
            ascent: 15.0,
            descent: 5.0,
        };
        let rect = super::initial_window_rect(&settings, &metrics);
        assert_eq!((rect.right, rect.bottom), (2032, 1041));
    }

    #[test]
    fn footer_scissor_includes_last_terminal_row_below_header() {
        let rect = mica_core::layout::Rect::new(3.0, 51.0, 794.0, 746.0);
        let (x, y, w, h) = super::pane_scissor(rect, (800.0, 752.0), 48.0);
        assert_eq!((x, y, w, h), (3, 51, 794, 746));
        assert_eq!(
            y + h,
            797,
            "last row must not be clipped by a second header subtraction"
        );
    }

    #[test]
    fn hovered_path_span_keeps_nonzero_start_column() {
        let text = "open C:/src/main.rs:12 now";
        let columns: Vec<usize> = (0..text.chars().count()).collect();
        let (start, cells) = super::span_of_token(text, &columns, 10).unwrap();
        assert_eq!((start, cells), (5, 17));
    }

    #[test]
    fn pane_local_pointer_does_not_subtract_header_and_history_is_negative() {
        let metrics = mica_render::font::metrics::FontMetrics {
            cell_width: 10.0,
            line_height: 20.0,
            ascent: 15.0,
            descent: 5.0,
        };
        let (point, _) = super::px_to_buffer_point(25.0, 25.0, &metrics, 5, 3);
        assert_eq!(point.column.0, 2);
        assert_eq!(point.line.0, -4);
    }

    #[test]
    fn pointer_below_pane_clamps_to_last_visible_row() {
        // 拖出 pane 底缘(捕获期间坐标可越界):行号必须钳在末行,
        // 否则选区端点被送到不存在的 buffer 行
        let metrics = mica_render::font::metrics::FontMetrics {
            cell_width: 10.0,
            line_height: 20.0,
            ascent: 15.0,
            descent: 5.0,
        };
        let (point, _) = super::px_to_buffer_point(25.0, 999.0, &metrics, 0, 3);
        assert_eq!(point.line.0, 2, "钳到末行(视口 3 行)");
        let (point, _) = super::px_to_buffer_point(25.0, -40.0, &metrics, 0, 3);
        assert_eq!(point.line.0, 0, "上缘夹 0 保持原语义");
        // rows 下限防御:0 行视口也不 panic
        let (point, _) = super::px_to_buffer_point(25.0, 999.0, &metrics, 0, 0);
        assert_eq!(point.line.0, 0);
    }

    #[test]
    fn edge_scroll_lines_tiers_by_overshoot_and_direction() {
        let (y, h) = (100.0, 300.0);
        // 退化矩形(高度非正)一律不滚
        assert_eq!(super::edge_scroll_lines(50.0, y, 0.0), 0);
        assert_eq!(super::edge_scroll_lines(50.0, y, -10.0), 0);
        // pane 内:不滚
        assert_eq!(super::edge_scroll_lines(100.0, y, h), 0);
        assert_eq!(super::edge_scroll_lines(399.9, y, h), 0);
        // 上边缘外:正值(向历史),分级 1/3/6
        assert_eq!(super::edge_scroll_lines(80.0, y, h), 1, "浅溢出 1 行/拍");
        assert_eq!(super::edge_scroll_lines(10.0, y, h), 3, "中溢出 3 行/拍");
        assert_eq!(super::edge_scroll_lines(-50.0, y, h), 6, "深溢出 6 行/拍");
        // 下边缘外:负值(向底部),同分级
        assert_eq!(super::edge_scroll_lines(410.0, y, h), -1);
        assert_eq!(super::edge_scroll_lines(480.0, y, h), -3);
        assert_eq!(super::edge_scroll_lines(600.0, y, h), -6);
    }

    #[test]
    fn path_span_and_hit_testing_follow_wide_cells_and_scrolled_pane() {
        let mut surface =
            mica_core::surface::Surface::new(mica_core::surface::ScreenSize::new(32, 3));
        surface.feed("你好 C:/文件/main.rs".as_bytes());
        let (text, columns) = mica_render::frame::row_string(surface.grid(), 0);
        let (start, cells) = super::span_of_token(&text, &columns, 9).unwrap();
        assert_eq!(start, 5);
        assert_eq!(cells, 15);
        // Both columns of the final wide filename character are part of the path.
        assert_eq!(
            super::detect_path_token(&text, &columns, 11).as_deref(),
            Some("C:\\文件\\main.rs")
        );
        let metrics = mica_render::font::metrics::FontMetrics {
            cell_width: 10.0,
            line_height: 20.0,
            ascent: 15.0,
            descent: 5.0,
        };
        let pane = mica_core::layout::Rect::new(200.5, 90.5, 320.0, 60.0);
        let hover = super::PathHover {
            pane_id: 42,
            line: -2,
            column: start,
            cells,
        };
        let rect = super::path_hover_rect(hover, 42, pane, &metrics, 3, 3).unwrap();
        assert_eq!(
            (rect.x, rect.y, rect.w, rect.h),
            (250.5, 110.5, 150.0, 20.0)
        );
        assert!(super::path_hover_rect(hover, 99, pane, &metrics, 3, 3).is_none());
        let (point, _) =
            super::px_to_buffer_point(rect.x - pane.x + 1.0, rect.y - pane.y + 1.0, &metrics, 3, 3);
        assert_eq!((point.line.0, point.column.0), (-2, start));
        assert_eq!(
            super::normalize_path_token("https://example.test/a.rs"),
            None
        );
    }

    #[test]
    fn path_spans_do_not_include_wrap_placeholder_and_keep_combining_marks() {
        let mut surface =
            mica_core::surface::Surface::new(mica_core::surface::ScreenSize::new(10, 2));
        surface.feed("C:/foobar中".as_bytes());
        let (text, columns) = mica_render::frame::row_string(surface.grid(), 0);
        assert_eq!(super::all_path_spans(&text, &columns), vec![(0, 9)]);
        assert!(super::detect_path_token(&text, &columns, 9).is_none());
        let mut surface =
            mica_core::surface::Surface::new(mica_core::surface::ScreenSize::new(24, 2));
        surface.feed("C:/cafe\u{0301}.rs".as_bytes());
        let (text, columns) = mica_render::frame::row_string(surface.grid(), 0);
        assert_eq!(
            super::detect_path_token(&text, &columns, 6).as_deref(),
            Some("C:\\cafe\u{0301}.rs")
        );
        assert_eq!(super::span_of_token(&text, &columns, 6), Some((0, 10)));
    }

    #[test]
    fn clearing_keymap_does_not_leave_a_shift_insert_paste_fallback() {
        let mods = mica_core::input::Mods {
            shift: true,
            ..Default::default()
        };
        let settings = mica_core::config::settings::resolve("keybind = clear").unwrap();
        assert_eq!(
            settings
                .keymap
                .lookup(mods, mica_core::keymap::TriggerKey::Insert),
            None
        );
        assert!(!super::contextual_paste(mods, 0x2d));
        let ctrl = mica_core::input::Mods {
            ctrl: true,
            ..Default::default()
        };
        assert!(super::contextual_paste(ctrl, 'V' as u32));
    }

    #[test]
    fn explicit_profile_overrides_configured_command_and_reset_restores_default() {
        let previous = super::SESSION_COMMAND.with(|s| s.replace(Some("pwsh.exe -NoLogo".into())));
        assert_eq!(super::launch_command(None), "pwsh.exe -NoLogo");
        let profile = mica_core::profile::Profile {
            name: "Command Prompt".into(),
            command: "cmd.exe".into(),
        };
        assert_eq!(super::launch_command(Some(&profile)), "cmd.exe");
        super::SESSION_COMMAND.with(|s| s.replace(None));
        assert_eq!(super::launch_command(None), "powershell.exe -NoLogo");
        super::SESSION_COMMAND.with(|s| s.replace(previous));
    }

    /// 标题呈现:exe 路径 basename 去扩展(Ghostty direct-command argv[0]
    /// 的 Windows 适配);普通 OSC 标题原样(nvim / user@host:cwd)
    #[test]
    fn pretty_title_basenames_exe_paths_only() {
        assert_eq!(
            pretty_title(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            "powershell"
        );
        assert_eq!(pretty_title(r"C:\Windows\system32\cmd.exe"), "cmd");
        assert_eq!(pretty_title("nvim"), "nvim");
        assert_eq!(pretty_title("user@host: ~/mica"), "user@host: ~/mica");
        // bundled ConPTY 的 conhost 会把 title 设为完整命令行
        // (2026-12-28 实测):首 token 可执行形态 → basename 去扩展。
        assert_eq!(pretty_title("cmd.exe /Q /K"), "cmd");
        assert_eq!(
            pretty_title(r"C:\Program Files\PowerShell\7\pwsh.exe -NoLogo"),
            "pwsh"
        );
    }

    /// #58 端到端检测回归网(2026-10-22 用户实报不能跳转,检测层定责)
    #[test]
    fn detect_path_token_e2e() {
        let text = r"PS C:\x> echo C:\proj\src\main.rs:3:10";
        let cell_of: Vec<usize> = (0..text.chars().count()).collect();
        assert_eq!(
            detect_path_token(text, cell_of.as_slice(), 20).as_deref(),
            Some(r"C:\proj\src\main.rs")
        );
        assert_eq!(
            detect_path_token(text, cell_of.as_slice(), 0),
            None,
            "提示符区无路径"
        );
        let text2 = "error: found at src/lib.rs:42:7 here";
        let cell_of2: Vec<usize> = (0..text2.chars().count()).collect();
        assert!(
            detect_path_token(text2, cell_of2.as_slice(), 20).is_some(),
            "rustc 风格"
        );
    }

    /// #58 路径 token 判定:吃真路径、不吃纯词/时间戳/URL 前缀
    #[test]
    fn path_token_detection() {
        // 真路径(绝对/相对/rustc 风格带行列)
        assert_eq!(
            normalize_path_token(r"C:\proj\src\main.rs:3:10"),
            Some(r"C:\proj\src\main.rs".into())
        );
        assert_eq!(
            normalize_path_token("src/main.rs:42"),
            Some(r"src\main.rs".into())
        );
        assert_eq!(
            normalize_path_token("./relative/file.txt"),
            Some(r".\relative\file.txt".into())
        );
        assert_eq!(normalize_path_token("../up/dir"), Some(r"..\up\dir".into()));
        assert_eq!(
            normalize_path_token("/unix/abs/path"),
            Some(r"\unix\abs\path".into())
        );
        // 误报防线:纯词 / 版本号 / 时间戳 / 单段文件名
        assert_eq!(normalize_path_token("hello"), None);
        assert_eq!(normalize_path_token("v1.2.3"), None);
        assert_eq!(normalize_path_token("12:34:56"), None);
        assert_eq!(
            normalize_path_token("main.rs"),
            None,
            "无目录的单文件名不吃(太宽)"
        );
        assert_eq!(normalize_path_token("a/b"), None, "单斜杠无扩展名不吃");
        assert_eq!(normalize_path_token("::"), None);
    }

    #[test]
    fn plain_http_url_detection_trims_punctuation_and_respects_parens() {
        let text = "打开 (https://example.com/docs_(v2)?a=1), 或 http://127.0.0.1:18765/ui.html。";
        let mut cell_of = Vec::new();
        let mut col = 0;
        for ch in text.chars() {
            cell_of.push(col);
            col += if ch.is_ascii() { 1 } else { 2 };
        }
        cell_of.push(col);
        assert_eq!(
            super::detect_url_token(text, &cell_of, 10).as_deref(),
            Some("https://example.com/docs_(v2)?a=1")
        );
        assert_eq!(
            super::detect_url_span(text, &cell_of, 10),
            Some((6, "https://example.com/docs_(v2)?a=1".len()))
        );
        // 紧邻中文句号不吞入 URL
        let second_start = col - 2 - "http://127.0.0.1:18765/ui.html".len();
        assert_eq!(
            super::detect_url_token(text, &cell_of, second_start + 5).as_deref(),
            Some("http://127.0.0.1:18765/ui.html")
        );
        assert_eq!(super::detect_url_token(text, &cell_of, 0), None);
    }

    #[test]
    fn file_uri_detection_and_shell_target_normalization() {
        let text = "预览 (file:///C:/Users/demo/preview_(1).html), 见 file:///C:/Project%20folder/%E9%A1%B9%E7%9B%AE/a.md#L10。";
        let mut cell_of = Vec::new();
        let mut col = 0;
        for ch in text.chars() {
            cell_of.push(col);
            col += if ch.is_ascii() { 1 } else { 2 };
        }
        cell_of.push(col);

        assert_eq!(
            super::detect_url_token(text, &cell_of, 10).as_deref(),
            Some("file:///C:/Users/demo/preview_(1).html")
        );
        let second_start =
            col - 2 - "file:///C:/Project%20folder/%E9%A1%B9%E7%9B%AE/a.md#L10".len();
        assert_eq!(
            super::detect_url_token(text, &cell_of, second_start + 8).as_deref(),
            Some("file:///C:/Project%20folder/%E9%A1%B9%E7%9B%AE/a.md#L10")
        );

        assert_eq!(
            super::resolve_shell_open_target("file:///C:/Users/demo/mica-mux-preview.html"),
            r"C:\Users\demo\mica-mux-preview.html"
        );
        assert_eq!(
            super::resolve_shell_open_target(
                "file:///C:/Project%20folder/%E9%A1%B9%E7%9B%AE/mica/CLAUDE.md#L10-L20"
            ),
            r"C:\Project folder\项目\mica\CLAUDE.md"
        );
        assert_eq!(
            super::resolve_shell_open_target("file://localhost/D:/a%20b/index.html?x=1"),
            r"D:\a b\index.html"
        );
        assert_eq!(
            super::resolve_shell_open_target("file://server/share/my%20doc.html"),
            r"\\server\share\my doc.html"
        );
        assert_eq!(
            super::resolve_shell_open_target("https://github.com/yudongyouqing/mica"),
            "https://github.com/yudongyouqing/mica"
        );
    }

    #[test]
    fn spaced_paths_quoted_and_unquoted_select_completely_without_swallowing_prose() {
        use mica_core::surface::{Column, Line, Point, SelectionType, Side};
        let mut surface =
            mica_core::surface::Surface::new(mica_core::surface::ScreenSize::new(120, 4));
        let path = r"C:\Project folder\项目\mica\docs\previews";
        surface.feed(format!("open \"{path}\" now\r\n").as_bytes());
        surface.feed(format!("{path} is ready\r\n").as_bytes());
        surface.feed(b"C:\\a\\b C:\\c\\d  \"hello world\"\r\n");
        surface.feed(b"see C:\\Project folder\\my report.md:12:4 ok");

        // 行 0: 引号包裹含空格与中文的路径 — 点在空格前、空格上、空格后均命中整段路径
        let (t0, c0) = mica_render::frame::row_string(surface.grid(), 0);
        for probe in [8usize, 16, 20, 35] {
            assert_eq!(
                super::detect_path_token(&t0, &c0, probe).as_deref(),
                Some(path),
                "quoted probe col={probe}"
            );
            let (start, width) = super::semantic_click_span(&surface, 0, probe).unwrap();
            let start_pt = Point::new(Line(0), Column(start));
            let end_pt = Point::new(Line(0), Column(start + width - 1));
            surface.selection_begin(SelectionType::Simple, start_pt, Side::Left);
            surface.selection_update(end_pt, Side::Right);
            assert_eq!(surface.selection_text().as_deref(), Some(path));
        }

        // 行 1: 裸含空格路径后接普通英文 — 完整选中路径且不吞入 " is ready"
        let (t1, c1) = mica_render::frame::row_string(surface.grid(), 1);
        for probe in [0usize, 10, 15, 30] {
            assert_eq!(
                super::detect_path_token(&t1, &c1, probe).as_deref(),
                Some(path),
                "unquoted probe col={probe}"
            );
        }
        let (start, width) = super::semantic_click_span(&surface, 1, 10).unwrap();
        surface.selection_begin(
            SelectionType::Simple,
            Point::new(Line(1), Column(start)),
            Side::Left,
        );
        surface.selection_update(Point::new(Line(1), Column(start + width - 1)), Side::Right);
        assert_eq!(surface.selection_text().as_deref(), Some(path));
        // 后续 "is ready" 不被当成路径
        assert_eq!(
            super::semantic_click_span(&surface, 1, start + width + 2),
            None
        );

        // 行 2: 两个相邻盘符路径互不合并;普通带空格引号串不误判为路径
        let (t2, c2) = mica_render::frame::row_string(surface.grid(), 2);
        assert_eq!(
            super::detect_path_token(&t2, &c2, 1).as_deref(),
            Some(r"C:\a\b")
        );
        assert_eq!(
            super::detect_path_token(&t2, &c2, 8).as_deref(),
            Some(r"C:\c\d")
        );
        assert_eq!(super::semantic_click_span(&surface, 2, 18), None);

        // 行 3: 末段文件名带空格与扩展名 + :line:col
        let (t3, c3) = mica_render::frame::row_string(surface.grid(), 3);
        assert_eq!(
            super::detect_path_token(&t3, &c3, 10).as_deref(),
            Some(r"C:\Project folder\my report.md")
        );
        assert_eq!(
            super::detect_path_token(&t3, &c3, 28).as_deref(),
            Some(r"C:\Project folder\my report.md")
        );
    }

    /// 合帧决策表:只武装一次(续批不顺延,旧版每批重置可无限推迟
    /// 绘制)+ 距上帧超 16ms 直绘兜底(WM_TIMER 低优先级饥饿)
    #[test]
    fn frame_sched_arm_once_and_deadline() {
        use std::time::Duration;
        // 首批:武装 5ms 合帧窗(从未绘帧亦武装)
        assert_eq!(frame_sched(false, None), FrameSched::Arm);
        assert_eq!(
            frame_sched(false, Some(Duration::from_millis(1))),
            FrameSched::Arm
        );
        // 已武装 + 新批:并帧,不顺延截止时间
        assert_eq!(
            frame_sched(true, Some(Duration::from_millis(1))),
            FrameSched::Pending
        );
        assert_eq!(frame_sched(true, None), FrameSched::Pending);
        // 距上帧 ≥16ms:绕过定时器直绘(武装与否)
        assert_eq!(
            frame_sched(true, Some(Duration::from_millis(16))),
            FrameSched::DrawNow
        );
        assert_eq!(
            frame_sched(false, Some(Duration::from_millis(50))),
            FrameSched::DrawNow
        );
    }

    #[test]
    fn sizemove_gate_defers_live_drag_and_commits_final_size_once() {
        let mut gate = super::SizeMoveResizeGate::new();
        // 非拖拽态(最大化/还原/快捷键贴边):立即下发
        assert!(!gate.is_deferred());
        assert_eq!(gate.on_size(1200.0, 800.0), Some((1200.0, 800.0)));

        // 进入拖拽态:中间几十次 WM_SIZE 全部合并暂缓,仅保留最后一次尺寸
        gate.enter();
        assert!(gate.is_deferred());
        for step in 1..=30 {
            let w = 1200.0 - step as f32 * 10.0;
            assert_eq!(gate.on_size(w, 800.0), None);
        }
        // 松手退出:仅吐出最终尺寸一次,且恢复非拖拽态
        assert_eq!(gate.exit(), Some((900.0, 800.0)));
        assert!(!gate.is_deferred());
        assert_eq!(gate.exit(), None);

        // 纯拖拽移动窗口(无 WM_SIZE):松手不触发多余 resize
        gate.enter();
        assert_eq!(gate.exit(), None);

        // 退出后常规缩放恢复 0ms 立即生效
        assert_eq!(gate.on_size(1440.0, 900.0), Some((1440.0, 900.0)));
    }
}
