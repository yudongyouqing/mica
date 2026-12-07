//! Cross-platform `mica-mux` v2 control-plane server (#194 / #209).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use mica_core::ipc::{BadgeState, PaneBadge, PromptState, READ_TEXT_MAX_BYTES};
use mica_core::pty::{PtySession, PtyWriterHandle, default_shell_command};
use mica_core::surface::{ScreenSize, Surface};
use portable_pty::CommandBuilder;

use crate::protocol::{
    EVENT_RING_CAPACITY, EventsSubscribeParams, HelloParams, MicaDomainInfo, MicaDomainKind,
    MicaDomainState, MicaPaneInfo, MicaPaneOwner, MicaPathStyle, MicaProgressState,
    PROTOCOL_VERSION, PaneCloseParams, PaneCloseReason, PaneFocusParams, PaneListParams,
    PaneReadParams, PaneSendParams, PaneSignal, PaneSignalParams, PaneSpawnParams, RpcEvent,
    RpcRequest, RpcResponse, SetBadgeParams, SetMetadataParams, SetTitleParams,
    SubscribeScreenParams, UnsubscribeScreenParams, err_code, now_ms,
};
use crate::screen::ScreenSubState;
use crate::transport::{self, ConnReader, ConnWriter};

/// Outbound queue capacity per connected client.
const CLIENT_TX_CAP: usize = 512;

/// Server startup configuration.
#[derive(Debug, Clone)]
pub struct MuxConfig {
    pub endpoint: String,
    /// Graceful auto-exit duration once live panes drop to zero (default: 30s).
    pub idle_grace: Duration,
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            endpoint: crate::endpoint::ctl_endpoint(),
            idle_grace: Duration::from_secs(30),
        }
    }
}

struct ManagedPane {
    id: u64,
    domain_id: String,
    domain_kind: MicaDomainKind,
    domain_state: MicaDomainState,
    path_style: MicaPathStyle,
    gui_attached: bool,
    window_id: Option<u64>,
    tab_index: Option<usize>,
    workspace_group: Option<String>,
    owner: MicaPaneOwner,
    metadata: BTreeMap<String, String>,
    pid: Option<u32>,
    cwd: Option<String>,
    host_mapped_cwd: Option<String>,
    title: String,
    custom_title: Option<String>,
    prompt_state: PromptState,
    last_exit_code: Option<i32>,
    exited: Option<u32>,
    badge: Option<PaneBadge>,
    progress: Option<MicaProgressState>,
    surface: Surface,
    screen_rev: u64,
    session: PtySession,
    writer: PtyWriterHandle,
}

impl ManagedPane {
    fn info(&self) -> MicaPaneInfo {
        MicaPaneInfo {
            pane_id: self.id,
            domain_id: self.domain_id.clone(),
            domain_kind: self.domain_kind,
            domain_state: self.domain_state,
            path_style: self.path_style,
            gui_attached: self.gui_attached,
            window_id: self.window_id,
            tab_index: self.tab_index,
            workspace_group: self.workspace_group.clone(),
            owner: self.owner,
            metadata: self.metadata.clone(),
            pid: self.pid,
            foreground_process: None,
            cwd: self.cwd.clone(),
            host_mapped_cwd: self.host_mapped_cwd.clone(),
            title: self
                .custom_title
                .clone()
                .unwrap_or_else(|| self.title.clone()),
            is_active: false,
            is_focused: false,
            is_quick_terminal: false,
            prompt_state: self.prompt_state,
            last_exit_code: self.last_exit_code,
            badge: self.badge.clone(),
            progress: self.progress,
        }
    }
}

struct ClientState {
    tx: mpsc::SyncSender<String>,
    hello_done: bool,
    suppress_native_toast: bool,
    subscribed_events: HashSet<String>,
    screen_subs: HashMap<u64, ScreenSubState>,
}

struct EventLog {
    next_seq: u64,
    ring: VecDeque<RpcEvent>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self {
            next_seq: 1,
            ring: VecDeque::with_capacity(EVENT_RING_CAPACITY),
        }
    }
}

impl EventLog {
    fn current_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn record(&mut self, event: &str, data: serde_json::Value) -> RpcEvent {
        let ev = RpcEvent {
            event: event.to_string(),
            seq: self.alloc_seq(),
            ts: now_ms(),
            data,
        };
        if self.ring.len() == EVENT_RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back(ev.clone());
        ev
    }

    /// Replay events strictly after `after_seq`, or `Err(current_seq)` if `after_seq`
    /// fell off the ring buffer or exceeds `current_seq` (`resync_required`).
    fn replay_after(&self, after_seq: u64) -> Result<Vec<RpcEvent>, u64> {
        let cur = self.current_seq();
        if after_seq == cur {
            return Ok(Vec::new());
        }
        if after_seq > cur {
            return Err(cur);
        }
        let Some(oldest) = self.ring.front() else {
            return Err(cur);
        };
        // `after_seq` is valid iff the immediate next event (`after_seq + 1`) is still in ring.
        if after_seq + 1 < oldest.seq {
            return Err(cur);
        }
        Ok(self
            .ring
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect())
    }
}

struct ServerState {
    panes: BTreeMap<u64, ManagedPane>,
    clients: HashMap<u64, ClientState>,
    events: EventLog,
    shutting_down: bool,
    had_any_pane: bool,
    zero_since: Option<Instant>,
}

impl ServerState {
    fn new() -> Self {
        Self {
            panes: BTreeMap::new(),
            clients: HashMap::new(),
            events: EventLog::default(),
            shutting_down: false,
            had_any_pane: false,
            zero_since: None,
        }
    }

    fn emit(&mut self, event: &str, data: serde_json::Value) {
        let ev = self.events.record(event, data);
        let Ok(line) = serde_json::to_string(&ev) else {
            return;
        };
        for client in self.clients.values() {
            if client.subscribed_events.contains("*") || client.subscribed_events.contains(event) {
                let _ = client.tx.try_send(line.clone());
            }
        }
    }

    fn suppress_native_toast_active(&self) -> bool {
        self.clients.values().any(|c| {
            c.hello_done
                && c.suppress_native_toast
                && (c.subscribed_events.contains("*")
                    || c.subscribed_events.contains("osc_notification"))
        })
    }

    fn update_idle_tracker(&mut self) {
        if self.panes.is_empty() {
            if self.had_any_pane && self.zero_since.is_none() {
                self.zero_since = Some(Instant::now());
            }
        } else {
            self.had_any_pane = true;
            self.zero_since = None;
        }
    }
}

/// Handle to a running `MuxServer` (allows programmatic embedding & clean shutdown in tests).
pub struct RunningServer {
    endpoint: String,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ServerState>>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
    ticker_thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn suppress_native_toast_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suppress_native_toast_active()
    }

    /// Gracefully shut down the server, signaling all panes and broadcasting `server_shutdown`.
    pub fn shutdown(&mut self) {
        shutdown_all_panes(&self.state, &self.stop);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.ticker_thread.take() {
            let _ = t.join();
        }
    }

    /// Block until the server stops (e.g., via `server.shutdown` or 30s zero-pane auto-exit).
    pub fn wait(mut self) {
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.ticker_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Start `mica-mux` control-plane listener and background maintenance loop.
pub fn start(config: MuxConfig) -> io::Result<RunningServer> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut listener = transport::bind(&config.endpoint, Arc::clone(&stop))?;
    let state = Arc::new(Mutex::new(ServerState::new()));
    let next_pane_id = Arc::new(AtomicU64::new(1));
    let next_client_id = Arc::new(AtomicU64::new(1));

    let accept_state = Arc::clone(&state);
    let accept_stop = Arc::clone(&stop);
    let accept_pane_ids = Arc::clone(&next_pane_id);
    let accept_client_ids = Arc::clone(&next_client_id);
    let accept_thread = std::thread::Builder::new()
        .name("mica-mux-accept".into())
        .spawn(move || {
            while !accept_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok(Some((reader, writer))) => {
                        let cid = accept_client_ids.fetch_add(1, Ordering::Relaxed);
                        spawn_client_session(
                            cid,
                            reader,
                            writer,
                            Arc::clone(&accept_state),
                            Arc::clone(&accept_stop),
                            Arc::clone(&accept_pane_ids),
                        );
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if !accept_stop.load(Ordering::Acquire) {
                            eprintln!("[mica-mux] accept error: {e}");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
        })
        .expect("spawn mica-mux accept thread");

    let tick_state = Arc::clone(&state);
    let tick_stop = Arc::clone(&stop);
    let idle_grace = config.idle_grace;
    let ticker_thread = std::thread::Builder::new()
        .name("mica-mux-ticker".into())
        .spawn(move || {
            while !tick_stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(50));
                tick_once(&tick_state, &tick_stop, idle_grace);
            }
        })
        .expect("spawn mica-mux ticker thread");

    Ok(RunningServer {
        endpoint: config.endpoint,
        stop,
        state,
        accept_thread: Some(accept_thread),
        ticker_thread: Some(ticker_thread),
    })
}

fn tick_once(state: &Arc<Mutex<ServerState>>, stop: &Arc<AtomicBool>, idle_grace: Duration) {
    let now = Instant::now();
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());

    // 1) Poll child exits.
    let mut exited_events = Vec::new();
    for pane in guard.panes.values_mut() {
        if pane.exited.is_none()
            && let Ok(Some(st)) = pane.session.try_wait()
        {
            let code = st.exit_code();
            pane.exited = Some(code);
            pane.last_exit_code = Some(code as i32);
            exited_events.push((pane.id, code));
        }
    }
    for (pane_id, exit_code) in exited_events {
        guard.emit(
            "pane_exited",
            serde_json::json!({ "pane_id": pane_id, "exit_code": exit_code }),
        );
    }

    // 2) Flush due `pane.subscribe_screen` frames (strictly per-subscriber throttle & rev change).
    let client_ids: Vec<u64> = guard.clients.keys().copied().collect();
    for cid in client_ids {
        let due_panes: Vec<u64> = {
            let Some(client) = guard.clients.get(&cid) else {
                continue;
            };
            client
                .screen_subs
                .iter()
                .filter_map(|(&pid, sub)| {
                    let pane = guard.panes.get(&pid)?;
                    sub.is_due(pane.screen_rev, now).then_some(pid)
                })
                .collect()
        };
        for pid in due_panes {
            let seq = guard.events.alloc_seq();
            let frame_line = {
                // Split borrow: inspect pane via raw lookup first, then update sub.
                let Some(pane_rev) = guard.panes.get(&pid).map(|p| p.screen_rev) else {
                    continue;
                };
                // Clone sub state transiently so we don't hold overlapping &mut borrows into guard.
                let mut sub = match guard
                    .clients
                    .get(&cid)
                    .and_then(|c| c.screen_subs.get(&pid))
                    .cloned()
                {
                    Some(s) => s,
                    None => continue,
                };
                let frame = match guard.panes.get(&pid) {
                    Some(pane) => sub.build_frame(&pane.surface, seq, pane_rev, now),
                    None => continue,
                };
                if let Some(client) = guard.clients.get_mut(&cid) {
                    client.screen_subs.insert(pid, sub);
                }
                let ev = RpcEvent {
                    event: "screen_frame".into(),
                    seq,
                    ts: now_ms(),
                    data: serde_json::to_value(frame).unwrap_or_default(),
                };
                serde_json::to_string(&ev).ok()
            };
            if let Some(line) = frame_line
                && let Some(client) = guard.clients.get(&cid)
            {
                let _ = client.tx.try_send(line);
            }
        }
    }

    // 3) Check 30s zero-pane graceful auto-exit.
    guard.update_idle_tracker();
    if let Some(since) = guard.zero_since
        && now.saturating_duration_since(since) >= idle_grace
    {
        guard.shutting_down = true;
        stop.store(true, Ordering::Release);
    }
}

fn shutdown_all_panes(state: &Arc<Mutex<ServerState>>, stop: &Arc<AtomicBool>) {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.shutting_down && stop.load(Ordering::Acquire) {
        return;
    }
    guard.shutting_down = true;
    // Send graceful SIGINT (\x03) to all running panes first.
    for pane in guard.panes.values() {
        let _ = pane.writer.write(b"\x03");
    }
    let pane_ids: Vec<u64> = guard.panes.keys().copied().collect();
    for pid in pane_ids {
        if let Some(mut pane) = guard.panes.remove(&pid) {
            pane.session.kill_child();
            guard.emit(
                "pane_closed",
                serde_json::json!({
                    "pane_id": pid,
                    "reason": PaneCloseReason::ServerShutdown,
                }),
            );
        }
    }
    stop.store(true, Ordering::Release);
}

fn spawn_client_session(
    client_id: u64,
    reader: ConnReader,
    mut writer: ConnWriter,
    state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    next_pane_id: Arc<AtomicU64>,
) {
    let (tx, rx) = mpsc::sync_channel::<String>(CLIENT_TX_CAP);
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.clients.insert(
            client_id,
            ClientState {
                tx: tx.clone(),
                hello_done: false,
                suppress_native_toast: false,
                subscribed_events: HashSet::new(),
                screen_subs: HashMap::new(),
            },
        );
    }

    // Dedicated writer thread for full-duplex async push + responses.
    let _writer_thread = std::thread::Builder::new()
        .name(format!("mica-mux-w-{client_id}"))
        .spawn(move || {
            while let Ok(line) = rx.recv() {
                if transport::write_ndjson_line(&mut writer, &line).is_err() {
                    break;
                }
            }
            transport::shutdown_writer(&writer);
        });

    let _reader_thread = std::thread::Builder::new()
        .name(format!("mica-mux-r-{client_id}"))
        .spawn(move || {
            let mut br = BufReader::new(reader);
            while let Ok(Some(line)) = transport::read_ndjson_line(&mut br) {
                if line.trim().is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<RpcRequest>(&line) {
                    Ok(req) => handle_request(client_id, req, &state, &stop, &next_pane_id, &tx),
                    Err(e) => RpcResponse::err(
                        0,
                        err_code::INVALID_PARAMS,
                        format!("invalid JSON request: {e}"),
                    ),
                };
                if let Ok(encoded) = serde_json::to_string(&resp)
                    && tx.send(encoded).is_err()
                {
                    break;
                }
            }
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.clients.remove(&client_id);
        });
}

fn handle_request(
    client_id: u64,
    req: RpcRequest,
    state: &Arc<Mutex<ServerState>>,
    stop: &Arc<AtomicBool>,
    next_pane_id: &Arc<AtomicU64>,
    client_tx: &mpsc::SyncSender<String>,
) -> RpcResponse {
    if state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shutting_down
    {
        return RpcResponse::err(
            req.id,
            err_code::SHUTDOWN_IN_PROGRESS,
            "mica-mux is shutting down",
        );
    }

    match req.method.as_str() {
        "hello" => handle_hello(client_id, req, state),
        "domain.list" => RpcResponse::ok(
            req.id,
            serde_json::to_value(vec![MicaDomainInfo::local()]).unwrap_or_default(),
        ),
        "domain.reconnect" => RpcResponse::err(
            req.id,
            err_code::DOMAIN_UNSUPPORTED,
            "remote SSH/WSL domains land in P1 (#198)",
        ),
        "pane.list" => handle_pane_list(req, state),
        "pane.spawn" => handle_pane_spawn(req, state, next_pane_id),
        "pane.focus" => handle_pane_focus(req, state),
        "pane.close" => handle_pane_close(req, state),
        "pane.send" => handle_pane_send(req, state),
        "pane.signal" => handle_pane_signal(req, state),
        "pane.read" => handle_pane_read(req, state),
        "pane.subscribe_screen" => handle_subscribe_screen(client_id, req, state, client_tx),
        "pane.unsubscribe_screen" => handle_unsubscribe_screen(client_id, req, state),
        "pane.set_badge" => handle_set_badge(req, state),
        "pane.set_title" => handle_set_title(req, state),
        "pane.set_metadata" => handle_set_metadata(req, state),
        "events.subscribe" => handle_events_subscribe(client_id, req, state, client_tx),
        "server.shutdown" => {
            shutdown_all_panes(state, stop);
            RpcResponse::ok(req.id, serde_json::json!({ "shutting_down": true }))
        }
        other => RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            format!("unknown method: {other}"),
        ),
    }
}

fn handle_hello(client_id: u64, req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: HelloParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    if params.protocol_version != PROTOCOL_VERSION {
        return RpcResponse::err(
            req.id,
            err_code::PROTOCOL_MISMATCH,
            format!(
                "unsupported protocol_version {}; expected {}",
                params.protocol_version, PROTOCOL_VERSION
            ),
        );
    }
    let current_seq = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = guard.clients.get_mut(&client_id) {
            c.hello_done = true;
            c.suppress_native_toast = params.suppress_native_toast;
        }
        guard.events.current_seq()
    };
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_version": env!("CARGO_PKG_VERSION"),
            "current_seq": current_seq,
            "domains": [MicaDomainInfo::local()],
        }),
    )
}

fn handle_pane_list(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneListParams = serde_json::from_value(req.params).unwrap_or_default();
    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let list: Vec<MicaPaneInfo> = guard
        .panes
        .values()
        .filter(|p| {
            params.domain_id.as_deref().is_none_or(|d| p.domain_id == d)
                && params.owner.is_none_or(|o| p.owner == o)
        })
        .map(ManagedPane::info)
        .collect();
    RpcResponse::ok(req.id, serde_json::to_value(list).unwrap_or_default())
}

fn handle_pane_spawn(
    req: RpcRequest,
    state: &Arc<Mutex<ServerState>>,
    next_pane_id: &Arc<AtomicU64>,
) -> RpcResponse {
    let params: PaneSpawnParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    if let Some(ref dom) = params.domain_id
        && dom != "local"
    {
        return RpcResponse::err(
            req.id,
            err_code::DOMAIN_UNSUPPORTED,
            format!("domain `{dom}` is not registered (only `local` is available in P0)"),
        );
    }
    // Enforce non-overridable MICA_PANE_ID contract.
    if params
        .env
        .keys()
        .any(|k| k.eq_ignore_ascii_case("MICA_PANE_ID"))
    {
        return RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            "MICA_PANE_ID is assigned by mica-mux and cannot be overridden",
        );
    }

    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    let cols = params.cols.unwrap_or(100).clamp(10, 500);
    let rows = params.rows.unwrap_or(30).clamp(4, 200);

    let mut cmd = match params.argv.as_deref() {
        Some([prog, rest @ ..]) if !prog.is_empty() => {
            let mut c = CommandBuilder::new(prog);
            c.args(rest);
            c
        }
        Some(_) => {
            return RpcResponse::err(
                req.id,
                err_code::INVALID_PARAMS,
                "argv must be non-empty when provided",
            );
        }
        None => default_shell_command(),
    };
    if let Some(ref cwd) = params.cwd {
        cmd.cwd(cwd);
    }
    for (k, v) in &params.env {
        cmd.env(k, v);
    }
    // Always inject non-overridable MICA_PANE_ID.
    cmd.env("MICA_PANE_ID", pane_id.to_string());

    let (session, reader) = match PtySession::spawn(cmd, cols, rows) {
        Ok(pair) => pair,
        Err(e) => {
            return RpcResponse::err(
                req.id,
                err_code::SPAWN_FAILED,
                format!("spawn pty failed: {e}"),
            );
        }
    };
    let pid = session.child_pid();
    let writer = session.writer_handle();
    let path_style = if cfg!(windows) {
        MicaPathStyle::Windows
    } else {
        MicaPathStyle::Posix
    };
    let initial_title = params
        .argv
        .as_deref()
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "PowerShell".into()
            } else {
                "sh".into()
            }
        });
    let pane = ManagedPane {
        id: pane_id,
        domain_id: "local".into(),
        domain_kind: MicaDomainKind::Local,
        domain_state: MicaDomainState::Connected,
        path_style,
        gui_attached: false,
        window_id: None,
        tab_index: None,
        workspace_group: params.workspace_group,
        owner: params.owner,
        metadata: params.metadata,
        pid,
        cwd: params.cwd,
        host_mapped_cwd: None,
        title: initial_title,
        custom_title: None,
        prompt_state: PromptState::Unknown,
        last_exit_code: None,
        exited: None,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        screen_rev: 1,
        session,
        writer,
    };
    let info = pane.info();

    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.panes.insert(pane_id, pane);
        guard.update_idle_tracker();
        guard.emit("pane_created", serde_json::json!({ "pane": info }));
    }

    // Background PTY reader feeding mica-core Surface & emitting state-change events.
    let feed_state = Arc::clone(state);
    std::thread::Builder::new()
        .name(format!("mica-mux-pty-{pane_id}"))
        .spawn(move || {
            while let Some(chunk) = reader.recv_block() {
                let mut guard = feed_state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    break;
                };
                pane.surface.feed(&chunk);
                pane.screen_rev = pane.screen_rev.wrapping_add(1);
                // Always drain DSR/OSC query replies back to PTY immediately so ConPTY never stalls.
                for reply in pane.surface.take_pty_writes() {
                    let _ = pane.writer.write(reply.as_bytes());
                }
                let new_title = pane.surface.take_title();
                let new_cwd = pane.surface.cwd().map(str::to_owned);
                let new_prompt = pane.surface.prompt_state();
                let last_exit = pane.surface.last_exit_code().flatten();
                let ps = pane.path_style;

                let mut cwd_ev = None;
                if let Some(c) = new_cwd
                    && pane.cwd.as_deref() != Some(c.as_str())
                {
                    pane.cwd = Some(c.clone());
                    cwd_ev = Some(c);
                }
                let mut title_ev = None;
                if let Some(t) = new_title
                    && pane.title != t
                {
                    pane.title = t.clone();
                    if pane.custom_title.is_none() {
                        title_ev = Some(t);
                    }
                }
                let mut prompt_ev = None;
                if pane.prompt_state != new_prompt || pane.last_exit_code != last_exit {
                    pane.prompt_state = new_prompt;
                    pane.last_exit_code = last_exit;
                    prompt_ev = Some((new_prompt, last_exit));
                }

                if let Some(cwd) = cwd_ev {
                    guard.emit(
                        "cwd_changed",
                        serde_json::json!({
                            "pane_id": pane_id,
                            "cwd": cwd,
                            "path_style": ps,
                        }),
                    );
                }
                if let Some(title) = title_ev {
                    guard.emit(
                        "title_changed",
                        serde_json::json!({ "pane_id": pane_id, "title": title }),
                    );
                }
                if let Some((prompt_state, last_exit_code)) = prompt_ev {
                    guard.emit(
                        "prompt_state_changed",
                        serde_json::json!({
                            "pane_id": pane_id,
                            "prompt_state": prompt_state,
                            "last_exit_code": last_exit_code,
                        }),
                    );
                }
            }
        })
        .expect("spawn mica-mux pty reader");

    RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
}

fn handle_pane_focus(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneFocusParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    if !pane.gui_attached {
        if params.attach_gui {
            return RpcResponse::err(
                req.id,
                err_code::GUI_NOT_ATTACHED,
                "no GUI client attached yet (GUI attach channel lands in PR 2B)",
            );
        }
        return RpcResponse::ok(
            req.id,
            serde_json::json!({ "pane_id": params.pane_id, "gui_attached": false }),
        );
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "gui_attached": true }),
    )
}

fn handle_pane_close(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneCloseParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    // Optional graceful SIGINT wait before killing.
    let writer = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .panes
            .get(&params.pane_id)
            .map(|p| p.writer.write(b"\x03"))
    };
    if writer.is_none() {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    }
    if let Some(ms) = params.graceful_ms.filter(|&m| m > 0) {
        std::thread::sleep(Duration::from_millis(ms.min(5000)));
    }
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut pane) = guard.panes.remove(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane already closed");
    };
    pane.session.kill_child();
    // Clean any screen subscriptions targeting this closed pane.
    for client in guard.clients.values_mut() {
        client.screen_subs.remove(&params.pane_id);
    }
    guard.update_idle_tracker();
    guard.emit(
        "pane_closed",
        serde_json::json!({
            "pane_id": params.pane_id,
            "reason": PaneCloseReason::UserClosed,
        }),
    );
    RpcResponse::ok(req.id, serde_json::json!({ "pane_id": params.pane_id }))
}

fn handle_pane_send(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneSendParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let payload = if params.literal {
        params.text.into_bytes()
    } else {
        mica_core::ipc::unescape_send(&params.text)
    };
    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let to_write = if pane.surface.bracketed_paste_active() && params.literal {
        [b"\x1b[200~".as_slice(), &payload, b"\x1b[201~"].concat()
    } else {
        payload
    };
    if let Err(e) = pane.writer.write(&to_write) {
        return RpcResponse::err(
            req.id,
            err_code::BAD_TARGET,
            format!("pty write failed: {e}"),
        );
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "bytes": to_write.len() }),
    )
}

fn handle_pane_signal(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneSignalParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get_mut(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let res = match params.signal {
        PaneSignal::Sigint => pane.writer.write(b"\x03"),
        PaneSignal::Eof => pane.writer.write(b"\x04"),
        PaneSignal::Sigterm => {
            let _ = pane.writer.write(b"\x03");
            pane.session.kill_child();
            Ok(())
        }
    };
    if let Err(e) = res {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, format!("signal failed: {e}"));
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "signal": params.signal }),
    )
}

fn handle_pane_read(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneReadParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let max_bytes = params
        .max_bytes
        .unwrap_or(READ_TEXT_MAX_BYTES)
        .clamp(1024, READ_TEXT_MAX_BYTES);
    let max_lines = params
        .lines
        .unwrap_or(if params.scrollback { 50 } else { 200 });
    let snap = pane
        .surface
        .dump_text(max_lines, params.scrollback, max_bytes);
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "pane_id": params.pane_id,
            "cols": snap.cols,
            "rows": snap.rows,
            "text": snap.text,
            "truncated": snap.truncated,
        }),
    )
}

fn handle_subscribe_screen(
    client_id: u64,
    req: RpcRequest,
    state: &Arc<Mutex<ServerState>>,
    client_tx: &mpsc::SyncSender<String>,
) -> RpcResponse {
    let params: SubscribeScreenParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane_rev) = guard.panes.get(&params.pane_id).map(|p| p.screen_rev) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let mut sub = ScreenSubState::new(
        params.pane_id,
        params.throttle_ms,
        params.scrollback_lines,
        params.max_bytes,
    );
    let seq = guard.events.alloc_seq();
    let frame = {
        let pane = guard.panes.get(&params.pane_id).expect("checked above");
        sub.build_frame(&pane.surface, seq, pane_rev, Instant::now())
    };
    if let Some(client) = guard.clients.get_mut(&client_id) {
        client.screen_subs.insert(params.pane_id, sub);
    }
    let ev = RpcEvent {
        event: "screen_frame".into(),
        seq,
        ts: now_ms(),
        data: serde_json::to_value(&frame).unwrap_or_default(),
    };
    if let Ok(line) = serde_json::to_string(&ev) {
        let _ = client_tx.try_send(line);
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "pane_id": params.pane_id,
            "screen_rev": frame.screen_rev,
        }),
    )
}

fn handle_unsubscribe_screen(
    client_id: u64,
    req: RpcRequest,
    state: &Arc<Mutex<ServerState>>,
) -> RpcResponse {
    let params: UnsubscribeScreenParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let removed = guard
        .clients
        .get_mut(&client_id)
        .is_some_and(|c| c.screen_subs.remove(&params.pane_id).is_some());
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "unsubscribed": removed }),
    )
}

fn handle_set_badge(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: SetBadgeParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get_mut(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let badge = if params.state == BadgeState::None {
        None
    } else {
        Some(PaneBadge::new(params.state, params.text, params.sticky))
    };
    pane.badge = badge.clone();
    guard.emit(
        "badge_changed",
        serde_json::json!({ "pane_id": params.pane_id, "badge": badge }),
    );
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "badge": badge }),
    )
}

fn handle_set_title(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: SetTitleParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    if params.set.is_none() && !params.clear {
        return RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            "set or clear must be provided",
        );
    }
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get_mut(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let effective = if params.clear {
        pane.custom_title = None;
        pane.title.clone()
    } else {
        let t: String = params
            .set
            .unwrap_or_default()
            .trim()
            .chars()
            .take(64)
            .collect();
        pane.custom_title = Some(t.clone());
        t
    };
    guard.emit(
        "title_changed",
        serde_json::json!({ "pane_id": params.pane_id, "title": effective }),
    );
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "title": effective }),
    )
}

fn handle_set_metadata(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: SetMetadataParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pane) = guard.panes.get_mut(&params.pane_id) else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    for (k, v) in params.patch {
        match v {
            Some(val) => {
                pane.metadata.insert(k, val);
            }
            None => {
                pane.metadata.remove(&k);
            }
        }
    }
    let meta = pane.metadata.clone();
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "pane_id": params.pane_id, "metadata": meta }),
    )
}

fn handle_events_subscribe(
    client_id: u64,
    req: RpcRequest,
    state: &Arc<Mutex<ServerState>>,
    client_tx: &mpsc::SyncSender<String>,
) -> RpcResponse {
    let params: EventsSubscribeParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let filter: HashSet<String> = if params.events.is_empty() {
        HashSet::from(["*".to_string()])
    } else {
        params.events.into_iter().collect()
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(client) = guard.clients.get_mut(&client_id) {
        client.subscribed_events = filter.clone();
    }
    let current_seq = guard.events.current_seq();
    let mut replayed = 0usize;
    let mut resync_sent = false;
    if let Some(after) = params.after_seq {
        match guard.events.replay_after(after) {
            Ok(events) => {
                for ev in events {
                    if (filter.contains("*") || filter.contains(&ev.event))
                        && let Ok(line) = serde_json::to_string(&ev)
                    {
                        let _ = client_tx.try_send(line);
                        replayed += 1;
                    }
                }
            }
            Err(cur) => {
                let resync = RpcEvent {
                    event: "resync_required".into(),
                    seq: cur,
                    ts: now_ms(),
                    data: serde_json::json!({ "current_seq": cur }),
                };
                if let Ok(line) = serde_json::to_string(&resync) {
                    let _ = client_tx.try_send(line);
                    resync_sent = true;
                }
            }
        }
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "current_seq": current_seq,
            "replayed": replayed,
            "resync_required": resync_sent,
        }),
    )
}
