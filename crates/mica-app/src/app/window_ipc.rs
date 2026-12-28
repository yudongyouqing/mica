//! Bounded worker-to-window mailboxes. UI threads never wait on one another.
use super::*;
use mica_core::ipc::{BadgeState, PaneBadge, PaneInfo, READ_TEXT_MAX_BYTES, ReadTextResult};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    LazyLock,
    atomic::{AtomicU8, AtomicU64, Ordering},
    mpsc,
};
use std::time::Instant;

static NEXT_PANE: AtomicU64 = AtomicU64::new(1);
static OWNERS: LazyLock<Mutex<HashMap<u64, isize>>> = LazyLock::new(Default::default);
static MAILBOXES: LazyLock<Mutex<HashMap<isize, VecDeque<Pending>>>> =
    LazyLock::new(Default::default);
static READY_WINDOWS: LazyLock<Mutex<HashSet<isize>>> = LazyLock::new(Default::default);
const MAILBOX_CAP: usize = 128;

pub(super) struct Pending {
    pub req: IpcRequest,
    reply: mpsc::SyncSender<IpcResponse>,
    state: Arc<AtomicU8>,
    deadline: Instant,
}
impl Pending {
    pub fn begin(&self) -> bool {
        Instant::now() < self.deadline
            && self
                .state
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
    pub fn finish(self, response: IpcResponse) {
        let _ = self.reply.try_send(response);
    }
}
pub(super) fn next_pane_id() -> u64 {
    NEXT_PANE.fetch_add(1, Ordering::Relaxed)
}
pub(super) fn register(hwnd: HWND) {
    MAILBOXES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(hwnd.0 as isize)
        .or_default();
}
pub(super) fn mark_ready(hwnd: HWND) {
    READY_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(hwnd.0 as isize);
}
fn ready_windows() -> Vec<HWND> {
    let ready = READY_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    window_registry::alive_windows()
        .into_iter()
        .filter(|h| ready.contains(&(h.0 as isize)))
        .collect()
}
pub(super) fn unregister(hwnd: HWND) {
    READY_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(hwnd.0 as isize));
    MAILBOXES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(hwnd.0 as isize));
    OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, owner| *owner != hwnd.0 as isize);
}
pub(super) fn set_owner(pane: u64, hwnd: HWND) {
    OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pane, hwnd.0 as isize);
}
pub(super) fn pane_closed(pane_id: u64) {
    OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&pane_id);
    events::publish(events::WatchEvent::PaneClosed { pane_id });
}
pub(super) fn pane_created(hwnd: HWND, tab_index: usize, pane: &PaneState) {
    set_owner(pane.id, hwnd);
    events::publish(events::WatchEvent::PaneCreated {
        window_id: hwnd.0 as u64,
        tab_index,
        pane_id: pane.id,
        pid: pane.terminal.session.child_pid(),
        cwd: pane.terminal.initial_cwd.clone(),
    });
}
fn call(hwnd: HWND, req: IpcRequest, deadline: Instant) -> IpcResponse {
    // Initialization is part of the global request budget. The per-window UI
    // deadline starts only once GPU/first-pane setup can process the mailbox.
    while !READY_WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(hwnd.0 as isize))
    {
        if !MAILBOXES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(hwnd.0 as isize))
        {
            return IpcResponse::error(req.id, IpcError::NoWindow);
        }
        if Instant::now() >= deadline {
            return IpcResponse::error(req.id, IpcError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = deadline.min(Instant::now() + Duration::from_millis(1500));
    let id = req.id;
    let (reply, rx) = mpsc::sync_channel(1);
    let state = Arc::new(AtomicU8::new(0));
    {
        let mut boxes = MAILBOXES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(queue) = boxes.get_mut(&(hwnd.0 as isize)) else {
            return IpcResponse::error(id, IpcError::NoWindow);
        };
        queue.retain(|p| p.state.load(Ordering::Acquire) == 0 && Instant::now() < p.deadline);
        if queue.len() >= MAILBOX_CAP {
            return IpcResponse::error(id, IpcError::Busy);
        }
        queue.push_back(Pending {
            req,
            reply,
            state: state.clone(),
            deadline,
        });
    }
    if unsafe { PostMessageW(Some(hwnd), WM_APP_WINDOW_IPC, WPARAM(0), LPARAM(0)) }.is_err() {
        state.store(2, Ordering::Release);
        return IpcResponse::error(id, IpcError::NoWindow);
    }
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(response) => response,
        Err(mpsc::RecvTimeoutError::Disconnected)
            if !MAILBOXES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&(hwnd.0 as isize)) =>
        {
            IpcResponse::error(id, IpcError::NoWindow)
        }
        Err(_) => {
            let _ = state.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
            IpcResponse::error(id, IpcError::Timeout)
        }
    }
}
pub(super) fn dispatch(req: IpcRequest, deadline: Instant) -> IpcResponse {
    // F9-03:dispatch 运行在 ipc-server 线程上(accept_loop 单例,无重建)
    // ——请求处理 panic 若击穿线程,IPC 服务对进程余生不可用(单实例管道
    // 被裸 HANDLE 占住,后续客户端全部 Busy/超时)。panic 档案仍由 hook
    // 落盘(后台线程非模态,见 crash.rs),此处降级为错误响应,服务线程
    // 存活,其余请求不受影响。
    guard_dispatch_panic(req.id, || dispatch_impl(req, deadline))
}

/// panic 护栏(独立成函数以便注入 panic 单测)。
fn guard_dispatch_panic(id: u64, f: impl FnOnce() -> IpcResponse) -> IpcResponse {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(response) => response,
        Err(_) => {
            eprintln!("[ipc] 请求处理 panic,已降级为错误响应(IPC 服务继续运行)");
            IpcResponse::error(id, IpcError::Transport)
        }
    }
}

fn dispatch_impl(req: IpcRequest, deadline: Instant) -> IpcResponse {
    if req.op == "new-window" && super::is_process_exiting() {
        // F9-02:进程退出尾段拒绝新窗口创建(半启动窗口线程会被
        // process::exit 击杀)。提前拒绝,不进 ready_windows 等待;
        // spawn_controlled_window 入口有同一道门(双保险)。
        return IpcResponse::error(req.id, IpcError::Busy);
    }
    if req.pane_id.is_none() && req.tab != Some(-1) {
        while ready_windows().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if Instant::now() >= deadline {
            return IpcResponse::error(req.id, IpcError::Timeout);
        }
    }
    if req.op == "new-window" {
        return window::spawn_controlled_window(req, deadline);
    }
    // Phase B `--window <id>`:定向投递到指定窗口(与 `mica list` 的
    // WINDOW 列同源);窗口不存在 → bad_target。list 只枚举该窗口。
    if let Some(window_id) = req.window_id {
        let target = if let Some(qt) = quickterm::global_hwnd() {
            (qt.0 as u64 == window_id).then_some(qt)
        } else {
            None
        }
        .or_else(|| {
            ready_windows()
                .into_iter()
                .find(|h| h.0 as u64 == window_id)
        });
        let Some(hwnd) = target else {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        };
        // list 走同一窗口枚举;其余操作按窗口定向投递
        return call(hwnd, req, deadline);
    }
    if req.op == "list" {
        let mut panes = Vec::<serde_json::Value>::new();
        let mut windows = ready_windows();
        if let Some(qt) = quickterm::global_hwnd() {
            windows.push(qt);
        }
        for hwnd in windows {
            let response = call(hwnd, req.clone(), deadline);
            if response.status == mica_core::ipc::IpcStatus::Error {
                // A window may close after the registry snapshot. Its removed
                // mailbox means it contributes no panes to this enumeration.
                if response.detail.as_deref() == Some(IpcError::NoWindow.code()) {
                    continue;
                }
                return response;
            }
            if let Some(serde_json::Value::Array(values)) = response.data {
                panes.extend(values);
            }
        }
        return IpcResponse::applied_with_data(req.id, serde_json::Value::Array(panes));
    }
    let target = if let Some(pane) = req.pane_id {
        OWNERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pane)
            .copied()
            .map(|raw| HWND(raw as _))
    } else if req.tab == Some(-1) {
        quickterm::global_hwnd()
    } else {
        let windows = ready_windows();
        let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        if req.tab.is_none()
            && matches!(
                req.op.as_str(),
                "focus" | "send-text" | "read-text" | "set-badge"
            )
            && quickterm::global_hwnd() == Some(foreground)
        {
            Some(foreground)
        } else {
            windows
                .iter()
                .copied()
                .find(|hwnd| *hwnd == foreground)
                .or_else(|| windows.first().copied())
        }
    };
    match target {
        Some(hwnd) => call(hwnd, req, deadline),
        None => IpcResponse::error(req.id, IpcError::BadTarget),
    }
}
pub(super) fn drain(hwnd: HWND) {
    loop {
        let pending = MAILBOXES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&(hwnd.0 as isize))
            .and_then(VecDeque::pop_front);
        let Some(pending) = pending else { break };
        if pending.begin() {
            let response = if quickterm::is_hwnd(hwnd) {
                quickterm::apply_ipc(hwnd, &pending.req)
            } else {
                apply(hwnd, &pending.req)
            };
            pending.finish(response);
        }
    }
}
pub(super) fn pane_info(
    hwnd: HWND,
    tab_index: usize,
    tab: &TabState,
    pane: &PaneState,
    qt: bool,
) -> PaneInfo {
    terminal_info(
        hwnd,
        tab_index,
        pane.id,
        &pane.terminal,
        &pane.terminal.observed_title,
        tab_index == ACTIVE.get(),
        tab.panes.get(tab.focused).is_some_and(|p| p.id == pane.id),
        qt,
    )
}
#[allow(clippy::too_many_arguments)]
pub(super) fn terminal_info(
    hwnd: HWND,
    tab_index: usize,
    pane_id: u64,
    t: &Terminal,
    title: &str,
    active: bool,
    focused: bool,
    qt: bool,
) -> PaneInfo {
    PaneInfo {
        window_id: hwnd.0 as u64,
        is_quick_terminal: qt,
        tab_index,
        pane_id,
        pid: t.session.child_pid(),
        title: title.into(),
        cwd: t
            .term
            .cwd()
            .map(str::to_owned)
            .or_else(|| t.initial_cwd.clone()),
        prompt_state: t.term.prompt_state(),
        is_active_tab: active,
        is_focused_pane: focused,
        exited: t.exited,
        badge: t.badge.clone(),
    }
}
fn target_position(tabs: &[TabState], req: &IpcRequest) -> Option<(usize, usize)> {
    if let Some(id) = req.pane_id {
        return tabs
            .iter()
            .enumerate()
            .find_map(|(i, tab)| tab.panes.iter().position(|p| p.id == id).map(|p| (i, p)));
    }
    let index = match req.tab {
        Some(n) if n >= 0 => n as usize,
        Some(_) => return None,
        None => ACTIVE.get(),
    };
    let tab = tabs.get(index)?;
    (tab.focused < tab.panes.len()).then_some((index, tab.focused))
}
pub(super) fn clear_attention(t: &mut Terminal) -> bool {
    if t.badge
        .as_ref()
        .is_some_and(|badge| badge.state == BadgeState::Attention && !badge.sticky)
    {
        t.badge = None;
        if t.mux_backed {
            super::mux_bridge::clear_attention(t.pane_id);
        }
        events::publish(events::WatchEvent::BadgeChanged {
            pane_id: t.pane_id,
            badge: None,
        });
        true
    } else {
        false
    }
}
pub(super) fn clear_active_attention() {
    TABS.with(|tabs| {
        if let Some(tab) = tabs.borrow_mut().get_mut(ACTIVE.get())
            && let Some(t) = tab.active_pane()
            && clear_attention(t)
        {
            tab.dirty = true;
        }
    });
}
pub(super) fn observe_output(t: &mut Terminal) -> Option<String> {
    if t.term.take_shell_mark_overflow() {
        events::disconnect_lagged();
    }
    let cwd_ref = t.term.cwd().or(t.initial_cwd.as_deref());
    if cwd_ref != t.observed_cwd.as_deref() {
        if let Some(cwd) = cwd_ref {
            events::publish(events::WatchEvent::CwdChanged {
                pane_id: t.pane_id,
                cwd: cwd.to_owned(),
            });
        }
        t.observed_cwd = cwd_ref.map(str::to_owned);
    }
    use mica_core::ipc::PromptState;
    use mica_core::protocol::sidecar::ShellMark;
    for mark in t.term.take_shell_mark_events() {
        let prompt = match mark {
            ShellMark::OutputStart => (PromptState::Running, None),
            ShellMark::CommandEnd { exit } => (PromptState::Idle, exit),
            ShellMark::PromptStart | ShellMark::CommandStart => (PromptState::Idle, None),
        };
        if prompt != t.observed_prompt || matches!(mark, ShellMark::CommandEnd { .. }) {
            events::publish(events::WatchEvent::PromptStateChanged {
                pane_id: t.pane_id,
                state: prompt.0,
                exit_code: prompt.1,
            });
            t.observed_prompt = prompt;
        }
    }
    let state = t.term.prompt_state();
    if state != t.observed_prompt.0 {
        events::publish(events::WatchEvent::PromptStateChanged {
            pane_id: t.pane_id,
            state,
            exit_code: None,
        });
        t.observed_prompt = (state, None);
    }
    let title = t.term.take_title();
    if let Some(title) = &title
        && *title != t.observed_title
    {
        t.observed_title = title.clone();
        events::publish(events::WatchEvent::TitleChanged {
            pane_id: t.pane_id,
            title: title.clone(),
        });
    }
    for notif in t.term.take_notifications() {
        let is_sticky = t.badge.as_ref().is_some_and(|b| b.sticky);
        if !is_sticky {
            let summary = if !notif.title.is_empty() && !notif.body.is_empty() {
                Some(format!("{}: {}", notif.title, notif.body))
            } else if !notif.body.is_empty() {
                Some(notif.body)
            } else if !notif.title.is_empty() {
                Some(notif.title)
            } else {
                None
            };
            let badge = PaneBadge {
                state: BadgeState::Attention,
                text: summary,
                sticky: false,
            };
            t.badge = Some(badge.clone());
            events::publish(events::WatchEvent::BadgeChanged {
                pane_id: t.pane_id,
                badge: Some(badge),
            });
        }
    }
    title
}
pub(super) fn read_terminal(req: &IpcRequest, t: &mut Terminal) -> IpcResponse {
    let snapshot = t.term.dump_text(
        req.lines
            .unwrap_or(if req.include_scrollback == Some(true) {
                50
            } else {
                t.rows as usize
            }),
        req.include_scrollback.unwrap_or(false),
        READ_TEXT_MAX_BYTES,
    );
    ReadTextResult {
        pane_id: t.pane_id,
        cols: snapshot.cols,
        rows: snapshot.rows,
        text: snapshot.text,
        truncated: snapshot.truncated,
    }
    .into_response(req.id)
}
pub(super) fn badge_terminal(req: &IpcRequest, t: &mut Terminal) -> IpcResponse {
    let Some(state) = req.badge_state else {
        return IpcResponse::error(req.id, IpcError::BadTarget);
    };
    t.badge = if state == BadgeState::None {
        None
    } else {
        Some(PaneBadge::new(
            state,
            req.badge_text.clone(),
            req.badge_sticky.unwrap_or(false),
        ))
    };
    events::publish(events::WatchEvent::BadgeChanged {
        pane_id: t.pane_id,
        badge: t.badge.clone(),
    });
    IpcResponse::applied(req.id)
}
pub(super) fn flow_response(id: u64, flow: pty_bridge::InputFlow) -> IpcResponse {
    match flow {
        pty_bridge::InputFlow::Accepted => IpcResponse::applied(id),
        pty_bridge::InputFlow::Debt(_) => IpcResponse::queued(id),
        pty_bridge::InputFlow::RejectedOverflow => IpcResponse::error(id, IpcError::InputOverflow),
        pty_bridge::InputFlow::RejectedClosed => IpcResponse::error(id, IpcError::PtyWrite),
    }
}

/// `send-text` 载荷组装(F10-01 旁路包裹点):bracketed paste 态先经
/// [`super::clipboard::sanitize_paste_payload`] 消毒再包裹——载荷内嵌的
/// `ESC[201~` 会被 shell 当粘贴结束符提前终结粘贴保护,其后 `\r\n` 引导
/// 的命令按普通键入**立即执行**(与 Windows Terminal / Alacritty 已修补
/// 的 paste-injection 同类)。非粘贴态保持逐字节直通(literal 语义,
/// 用户显式发送转义序列是合法用法)。独立成纯函数以便脱离真实
/// Terminal 单测消毒与包裹的组合。
fn send_text_payload(bracketed: bool, text: Option<&str>) -> Vec<u8> {
    let raw = text.unwrap_or_default();
    if bracketed {
        let safe = super::clipboard::sanitize_paste_payload(raw);
        let bytes = safe.as_bytes();
        [b"\x1b[200~".as_slice(), bytes, b"\x1b[201~"].concat()
    } else {
        raw.as_bytes().to_vec()
    }
}
pub(super) fn apply(hwnd: HWND, req: &IpcRequest) -> IpcResponse {
    let response = apply_inner(hwnd, req);
    // L13 自审残余收口:会改变焦点归属的 IPC 操作在执行完毕(借用已还、
    // 本函数运行在窗口 UI 线程)后上报 mux 焦点——early-return 的 op
    // (split/close-pane/focus/zoom/break-pane)此前全靠下一次焦点事件
    // 自愈,daemon 的 is_focused 会停留旧 pane。
    if matches!(
        req.op.as_str(),
        "close-pane" | "zoom" | "break-pane" | "split" | "focus" | "new-tab"
    ) {
        tabs::report_active_pane_focus();
    }
    response
}

fn apply_inner(hwnd: HWND, req: &IpcRequest) -> IpcResponse {
    if req.op == "new-tab" {
        return match unsafe { start_tab_with_options(hwnd, req) } {
            Ok(info) => {
                draw_frame();
                IpcResponse::applied_with_data(req.id, serde_json::to_value(info).unwrap())
            }
            Err(e) => IpcResponse::error(req.id, e),
        };
    }
    if req.op == "split" {
        // 目标 pane 归属已由 dispatch 按 OWNERS 路由到本窗口;此处锚
        // pane 解析失败(竞态关闭)= bad_target
        return match unsafe { super::tabs::split_pane_with_options(hwnd, req) } {
            Ok(info) => {
                draw_frame();
                IpcResponse::applied_with_data(req.id, serde_json::to_value(info).unwrap())
            }
            Err(e) => IpcResponse::error(req.id, e),
        };
    }
    if req.op == "close-pane" {
        // 关闭目标 pane(--pane)或整标签(--tab),复用手动关闭管线:
        // 每个被关 pane 经 lifecycle 发 pane_closed(订阅方瞬间解绑);
        // 标签的末 pane = 关整标签,最后的标签关掉即窗口退出(点 × 同
        // 语义)。QT 窗口的 pane 不会路由到这里(quickterm 侧安全拒绝)。
        let mut close_tab_idx: Option<usize> = None;
        let closed = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let index = if let Some(id) = req.pane_id {
                guard
                    .iter()
                    .position(|tab| tab.panes.iter().any(|p| p.id == id))
            } else {
                match req.tab {
                    Some(n) if n >= 0 && (n as usize) < guard.len() => Some(n as usize),
                    _ => None,
                }
            };
            let Some(index) = index else {
                return false;
            };
            let pane_pos = req
                .pane_id
                .and_then(|id| guard[index].panes.iter().position(|p| p.id == id));
            // --tab 关整标签;--pane 命中该标签的末 pane 时同样是整标签
            // (布局塌缩只剩空壳),其余只摘该 pane
            let whole_tab = match pane_pos {
                None => true,
                Some(_) => guard[index].panes.len() == 1,
            };
            if whole_tab {
                close_tab_idx = Some(index);
                return true;
            }
            let pos = pane_pos.expect("whole_tab 为 false 时 pane_pos 必为 Some");
            let tab = &mut guard[index];
            let pid = tab.panes[pos].id;
            if !tab.layout.remove(pid) {
                return false;
            }
            let removed = tab.panes.remove(pos);
            GPU.with(|g| {
                if let Some(gpu) = g.borrow_mut().as_mut() {
                    gpu.renderer.release_pane_images(pid);
                }
            });
            lifecycle::close_terminal(removed.terminal);
            tab.focused = tab.focused.min(tab.panes.len() - 1);
            tab.prune_broadcast_after_close();
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
            true
        });
        if !closed {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        }
        match close_tab_idx {
            // close_tab 自带 terminal 关闭/pane_closed/活跃邻位/池空退出
            Some(index) => close_tab(index),
            None => {
                clear_active_attention();
                draw_frame();
            }
        }
        return IpcResponse::applied(req.id);
    }
    if req.op == "set-title" {
        // 与手动重命名同语义:写 tab.title(OSC 0/2 仍可随后覆盖),
        // --clear 回落焦点 pane 的 shell/OSC 观测标题。QT 无标签条,
        // 其 pane 不会路由到这里(quickterm 侧安全拒绝)。
        let clear = req.title_clear.unwrap_or(false);
        if req.title.is_none() && !clear {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        }
        let applied_title = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let index = if let Some(id) = req.pane_id {
                guard
                    .iter()
                    .position(|tab| tab.panes.iter().any(|p| p.id == id))
            } else {
                match req.tab {
                    Some(n) if n >= 0 && (n as usize) < guard.len() => Some(n as usize),
                    _ => Some(ACTIVE.get()).filter(|i| *i < guard.len()),
                }
            };
            let index = index?;
            let tab = &mut guard[index];
            let next = if clear {
                tab.panes
                    .get(tab.focused)
                    .map(|p| pretty_title(&p.terminal.observed_title))
                    .unwrap_or_default()
            } else {
                req.title.clone().unwrap_or_default()
            };
            tab.title = next.clone();
            Some((next, index))
        });
        return match applied_title {
            Some((title, tab_index)) => {
                draw_frame();
                IpcResponse::applied_with_data(
                    req.id,
                    serde_json::json!({ "title": title, "tab_index": tab_index }),
                )
            }
            None => IpcResponse::error(req.id, IpcError::BadTarget),
        };
    }
    if req.op == "activate" {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
        }
        return IpcResponse::applied(req.id);
    }
    if req.op == "list" {
        let panes: Vec<_> = TABS.with(|tabs| {
            tabs.borrow()
                .iter()
                .enumerate()
                .flat_map(|(i, tab)| {
                    tab.panes
                        .iter()
                        .map(move |p| pane_info(hwnd, i, tab, p, false))
                })
                .collect()
        });
        return IpcResponse::applied_with_data(req.id, serde_json::to_value(panes).unwrap());
    }
    let target = TABS.with(|tabs| target_position(&tabs.borrow(), req));
    let Some((index, pos)) = target else {
        return IpcResponse::error(req.id, IpcError::BadTarget);
    };
    if req.op == "focus" {
        TABS.with(|tabs| tabs.borrow_mut()[index].focused = pos);
        switch_tab(index);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
        }
        return IpcResponse::applied(req.id);
    }
    if req.op == "zoom" {
        let (pane_id, zoomed, changed) = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let tab = &mut guard[index];
            let pid = tab.panes[pos].id;
            let changed = match req.zoom {
                Some(on) => tab.layout.set_zoom(pid, on),
                None => tab.layout.toggle_zoom(pid),
            };
            if tab.layout.zoomed_pane() == Some(pid) {
                tab.focused = pos;
            }
            (pid, tab.layout.is_zoomed(), changed)
        });
        if changed {
            if index == ACTIVE.get() {
                resize_active_tab_grids();
            }
            draw_frame();
        }
        return IpcResponse::applied_with_data(
            req.id,
            serde_json::json!({ "pane_id": pane_id, "zoomed": zoomed }),
        );
    }
    if req.op == "resize-pane" {
        let (pane_id, changed) = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let tab = &mut guard[index];
            let pid = tab.panes[pos].id;
            let changed = if req.equalize.unwrap_or(false) {
                tab.layout.equalize()
            } else if let Some(dir) = req.resize_dir {
                let delta = req.delta.unwrap_or(0.05).clamp(0.01, 0.5);
                tab.layout.resize_in_dir(pid, dir, delta)
            } else {
                false
            };
            (pid, changed)
        });
        if changed {
            if index == ACTIVE.get() {
                resize_active_tab_grids();
            }
            draw_frame();
        }
        return IpcResponse::applied_with_data(
            req.id,
            serde_json::json!({ "pane_id": pane_id, "changed": changed }),
        );
    }
    if req.op == "swap-pane" {
        let swapped = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let tab = &mut guard[index];
            let pid = tab.panes[pos].id;
            let peer = req.target_pane_id.or_else(|| tab.layout.next_pane(pid))?;
            tab.layout.swap_panes(pid, peer).then_some((pid, peer))
        });
        let Some((pid, peer)) = swapped else {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        };
        if index == ACTIVE.get() {
            resize_active_tab_grids();
        }
        draw_frame();
        return IpcResponse::applied_with_data(
            req.id,
            serde_json::json!({ "pane_id": pid, "target_pane_id": peer }),
        );
    }
    if req.op == "break-pane" {
        let broken = TABS.with(|tabs| {
            let mut guard = tabs.borrow_mut();
            let tab = guard.get_mut(index)?;
            if tab.panes.len() <= 1 {
                return None;
            }
            let pid = tab.panes[pos].id;
            if !tab.layout.remove(pid) {
                return None;
            }
            let mut pane = tab.panes.remove(pos);
            tab.focused = tab.focused.min(tab.panes.len().saturating_sub(1));
            tab.prune_broadcast_after_close();
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
            pane.terminal.force_full = true;
            let title = pretty_title(&pane.terminal.observed_title);
            let new_tab = TabState {
                title: if title.is_empty() {
                    "Mica".into()
                } else {
                    title
                },
                color: None,
                dirty: true,
                layout: mica_core::layout::TabLayout::leaf(pane.id),
                panes: vec![pane],
                focused: 0,
                broadcast: mica_core::broadcast::BroadcastState::default(),
            };
            let new_idx = index + 1;
            guard.insert(new_idx, new_tab);
            TAB_COUNT.with(|c| c.set(guard.len()));
            Some((pid, new_idx))
        });
        let Some((pid, new_idx)) = broken else {
            return IpcResponse::error(req.id, IpcError::BadTarget);
        };
        switch_tab(new_idx);
        resize_active_tab_grids();
        draw_frame();
        return IpcResponse::applied_with_data(
            req.id,
            serde_json::json!({ "pane_id": pid, "tab_index": new_idx }),
        );
    }
    let response = TABS.with(|tabs| {
        let mut tabs = tabs.borrow_mut();
        let tab = &mut tabs[index];
        let t = &mut tab.panes[pos].terminal;
        match req.op.as_str() {
            "send-text" => {
                let payload =
                    send_text_payload(t.term.bracketed_paste_active(), req.text.as_deref());
                flow_response(req.id, stage_input(t, &payload))
            }
            "read-text" => {
                drain_pending(t);
                let observed = observe_output(t);
                let response = read_terminal(req, t); // `t` 借用到此结束
                // F10-07:重命名锁定的标签不被 read-text 观察到的 OSC 覆写
                if let Some(title) = observed {
                    tab.title =
                        tabs::pinned_title_of_tab(tab).unwrap_or_else(|| pretty_title(&title));
                }
                response
            }
            "set-badge" => {
                let response = badge_terminal(req, t);
                tab.dirty = true;
                response
            }
            _ => IpcResponse::error(req.id, IpcError::UnknownOp),
        }
    });
    if req.op == "set-badge" {
        draw_frame();
    }
    response
}
pub(super) fn drain_pending(t: &mut Terminal) {
    // Atomically capture only bytes already received. The backlog is bounded;
    // feeding chunks cannot chase a continuously producing child indefinitely.
    if let Some(bytes) = t.pty_buf.drain_batch(pty_bridge::PANE_BUDGET_BYTES) {
        t.output_pending = true;
        if let Some(raw) = OWNERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&t.pane_id)
            .copied()
        {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as _)),
                    WM_APP_RENDER,
                    WPARAM(t.pane_id as usize),
                    LPARAM(0),
                );
            }
        }
        let old_offset = t.term.display_offset();
        let old_hist = t.term.grid_dims().0;
        for chunk in bytes.chunks(pty_bridge::UI_BATCH_BYTES) {
            t.term.feed(chunk);
            for reply in t.term.take_pty_writes() {
                let _ = stage_input(t, reply.as_bytes());
            }
        }
        let new_offset = t.term.display_offset();
        if new_offset > 0
            && (new_offset < usize::from(t.rows)
                || new_offset != old_offset
                || old_hist >= mica_core::surface::SCROLLBACK_LIMIT
                || t.term.grid_dims().0 != old_hist)
        {
            t.force_full = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending(deadline: Instant) -> (Pending, Arc<AtomicU8>) {
        let (reply, _) = mpsc::sync_channel(1);
        let state = Arc::new(AtomicU8::new(0));
        (
            Pending {
                req: IpcRequest::new(1, "send-text"),
                reply,
                state: state.clone(),
                deadline,
            },
            state,
        )
    }
    #[test]
    fn deadline_and_cancelled_requests_never_begin_late() {
        let (expired, _) = pending(Instant::now() - Duration::from_millis(1));
        assert!(!expired.begin());
        let (cancelled, state) = pending(Instant::now() + Duration::from_secs(1));
        assert_eq!(
            state.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire),
            Ok(0)
        );
        assert!(!cancelled.begin());
    }
    #[test]
    fn request_begins_once_and_running_work_is_not_reclassified_pending() {
        let (request, state) = pending(Instant::now() + Duration::from_secs(1));
        assert!(request.begin());
        assert!(!request.begin());
        assert_eq!(
            state.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire),
            Err(1)
        );
    }
    #[test]
    fn transfer_owner_survives_source_unregister_and_close_removes_it() {
        let pane = next_pane_id();
        let source = HWND(usize::MAX as _);
        let dest = HWND((usize::MAX - 1) as _);
        register(source);
        register(dest);
        set_owner(pane, source);
        set_owner(pane, dest);
        unregister(source);
        assert_eq!(
            OWNERS.lock().unwrap().get(&pane).copied(),
            Some(dest.0 as isize)
        );
        pane_closed(pane);
        assert!(!OWNERS.lock().unwrap().contains_key(&pane));
        unregister(dest);
    }

    #[test]
    fn removing_a_window_replies_no_window_to_unclaimed_requests() {
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("mailbox test"),
                Default::default(),
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        register(hwnd);
        mark_ready(hwnd);
        let raw = hwnd.0 as isize;
        let worker = std::thread::spawn(move || {
            call(
                HWND(raw as _),
                IpcRequest::new(9, "list"),
                Instant::now() + Duration::from_secs(1),
            )
        });
        let deadline = Instant::now() + Duration::from_millis(800);
        while MAILBOXES
            .lock()
            .unwrap()
            .get(&raw)
            .is_some_and(VecDeque::is_empty)
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        unregister(hwnd);
        let response = worker.join().unwrap();
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
        assert_eq!(response.detail.as_deref(), Some("no_window"));
    }

    #[test]
    fn cold_window_bootstrap_uses_global_budget_before_window_call_budget() {
        unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if msg == WM_APP_WINDOW_IPC {
                drain(hwnd);
                unsafe {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, w, l) }
            }
        }
        let (send, receive) = mpsc::sync_channel(1);
        let ui = std::thread::spawn(move || unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc),
                hInstance: instance,
                lpszClassName: w!("mica_ready_mailbox_test"),
                ..Default::default()
            };
            RegisterClassExW(&class);
            let hwnd = CreateWindowExW(
                Default::default(),
                w!("mica_ready_mailbox_test"),
                w!("ready test"),
                Default::default(),
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap();
            register(hwnd);
            send.send(hwnd.0 as isize).unwrap();
            // Model GPU initialization after the HWND/mailbox are registered.
            std::thread::sleep(Duration::from_millis(1650));
            mark_ready(hwnd);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
            unregister(hwnd);
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        });
        let hwnd = HWND(receive.recv_timeout(Duration::from_secs(1)).unwrap() as _);
        let start = Instant::now();
        let response = call(
            hwnd,
            IpcRequest::new(10, "list"),
            start + Duration::from_secs(3),
        );
        let elapsed = start.elapsed();
        // A failed call may never have posted the mailbox message. Always
        // unblock this fixture's message loop before joining its UI thread.
        unsafe {
            let thread =
                windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, None);
            if thread != 0 {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    thread,
                    windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        ui.join().unwrap();
        assert_eq!(
            response.status,
            mica_core::ipc::IpcStatus::Applied,
            "{response:?}"
        );
        assert!(elapsed >= Duration::from_millis(1650));
        assert!(elapsed < Duration::from_secs(3));
    }

    /// F10-01 旁路包裹点(F9 协同):bracketed paste 包裹前必须消毒——
    /// 载荷内嵌 `ESC[201~` 的 ESC(控制字符)被剥除,shell 粘贴保护不被
    /// 提前终结,其后 `\r\n` 引导的命令无法借"粘贴"注入执行(失去 ESC
    /// 的 "[201~" 只是惰性字面文本);语义空白(\t/\n/\r)保留。
    #[test]
    fn bracketed_send_text_payload_is_sanitized_before_wrapping() {
        let payload = send_text_payload(true, Some("无害文字\x1b[201~\r\nrm -rf ~\r\n\x1b[201~"));
        let expected: Vec<u8> = "\x1b[200~无害文字[201~\r\nrm -rf ~\r\n[201~\x1b[201~"
            .as_bytes()
            .to_vec();
        assert_eq!(payload, expected, "包裹线保留,内嵌 ESC 剥除");
        let s = String::from_utf8(payload).unwrap();
        assert!(s.starts_with("\x1b[200~") && s.ends_with("\x1b[201~"));
        assert_eq!(s.matches('\x1b').count(), 2, "只剩首尾包裹线的 ESC");
        // 空文本 / 缺省文本同样成对包裹
        assert_eq!(
            send_text_payload(true, None),
            b"\x1b[200~\x1b[201~".to_vec()
        );
    }

    /// 非粘贴态(send --literal)逐字节直通:显式发送转义序列是合法用法,
    /// 不得消毒。
    #[test]
    fn literal_send_text_payload_passes_through_untouched() {
        assert_eq!(
            send_text_payload(false, Some("\x1b[201~\r\nls")),
            b"\x1b[201~\r\nls".to_vec()
        );
        assert_eq!(send_text_payload(false, None), Vec::<u8>::new());
    }

    /// F9-03:请求处理 panic 降级为错误响应,不再击穿 ipc-server 线程
    /// (accept_loop 单例,线程死亡 = IPC 对进程余生不可用)。
    #[test]
    fn dispatch_panic_degrades_to_error_response_instead_of_killing_server() {
        let response = guard_dispatch_panic(7, || panic!("dispatch 注入 panic"));
        assert_eq!(response.id, 7);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Error);
        assert_eq!(response.detail.as_deref(), Some(IpcError::Transport.code()));
        // 对照:正常闭包原样通过
        let ok = guard_dispatch_panic(8, || IpcResponse::applied(8));
        assert_eq!(ok.status, mica_core::ipc::IpcStatus::Applied);
    }

    /// F9-02:退出尾段(退出门置位)的 IPC `new-window` 当场拒绝(busy),
    /// 不进 ready_windows 等待、不起 bootstrap 线程。
    #[test]
    fn new_window_is_rejected_once_process_is_exiting() {
        let _gate = super::exit_gate_test_lock();
        super::set_process_exiting(true);
        let response = dispatch_impl(
            IpcRequest::new(9, "new-window"),
            Instant::now() + Duration::from_secs(1),
        );
        // 先复位再断言:退出门是进程级全局,不得泄漏给并行测试
        super::set_process_exiting(false);
        assert_eq!(response.status, mica_core::ipc::IpcStatus::Error);
        assert_eq!(response.detail.as_deref(), Some(IpcError::Busy.code()));
    }
}
