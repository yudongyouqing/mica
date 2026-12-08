//! Cross-platform `mica-mux` v2 control-plane server (#194 / #209).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use mica_core::ipc::{BadgeState, PaneBadge, PromptState, READ_TEXT_MAX_BYTES};
use mica_core::protocol::sidecar::{OscProgress, OscProgressKind};
use mica_core::pty::{PtySession, PtyWriterHandle, command_from_str, default_shell_command};
use mica_core::surface::{ScreenSize, Surface};
use portable_pty::CommandBuilder;

use crate::domain::{DomainRegistry, wsl};
use crate::gui_proto::{
    AttachedPaneState, GuiSpawnRequest, GuiToMux, MuxToGui, PANE_REPLAY_RING_BYTES, RawOutputRing,
    read_gui_to_mux, write_mux_to_gui,
};
use crate::protocol::{
    DomainReconnectParams, EVENT_RING_CAPACITY, EventsSubscribeParams, HelloParams, MicaDomainInfo,
    MicaDomainKind, MicaDomainState, MicaPaneInfo, MicaPaneOwner, MicaPathStyle, MicaProgressKind,
    MicaProgressState, PROTOCOL_VERSION, PaneCloseParams, PaneCloseReason, PaneFocusParams,
    PaneListParams, PaneReadParams, PaneSendParams, PaneSignal, PaneSignalParams, PaneSpawnParams,
    RpcEvent, RpcRequest, RpcResponse, SetBadgeParams, SetMetadataParams, SetTitleParams,
    ShutdownParams, SpawnMode, SubscribeScreenParams, UnsubscribeScreenParams, err_code, now_ms,
};
use crate::screen::ScreenSubState;
use crate::snapshot::{self, SessionSnapshot};
use crate::transport::{self, ConnReader, ConnWriter};

/// Outbound queue capacity per connected control-plane client.
const CLIENT_TX_CAP: usize = 512;

/// Outbound queue capacity per connected binary GUI client.
const GUI_TX_CAP: usize = 1024;

/// Callback invoked when `pane.focus(pane_id, attach_gui=true)` needs to launch a GUI window.
pub type GuiLauncher = Arc<dyn Fn(Option<u64>, &str) -> io::Result<()> + Send + Sync>;

/// Default Windows GUI launcher: spawns `mica.exe --attach-mux <pane_id>` inheriting
/// `MICA_MUX_SOCKET` so `pane.focus(attach_gui=true)` revives a detached/headless pane.
pub fn default_gui_launcher() -> GuiLauncher {
    Arc::new(|pane_id, ctl_endpoint| {
        #[cfg(windows)]
        {
            use std::process::{Command, Stdio};
            let exe = std::env::current_exe()?;
            let mica_exe = if exe
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("mica"))
            {
                exe
            } else {
                exe.with_file_name("mica.exe")
            };
            let mut cmd = Command::new(mica_exe);
            cmd.arg("--attach-mux");
            if let Some(pid) = pane_id {
                cmd.arg(pid.to_string());
            }
            cmd.env("MICA_MUX_SOCKET", ctl_endpoint)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (pane_id, ctl_endpoint);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "GUI launch is only supported on Windows desktop hosts",
            ))
        }
    })
}

/// Server startup configuration.
#[derive(Clone)]
pub struct MuxConfig {
    pub endpoint: String,
    /// Optional explicit binary GUI channel endpoint (defaults to `endpoint::gui_endpoint_for(&endpoint)`).
    pub gui_endpoint: Option<String>,
    /// Optional explicit layout snapshot path (defaults to `snapshot::default_snapshot_path()`).
    pub snapshot_path: Option<PathBuf>,
    /// Optional callback invoked by `pane.focus(attach_gui=true)` when no GUI client is attached.
    pub gui_launcher: Option<GuiLauncher>,
    /// Graceful auto-exit duration once live panes drop to zero (default: 30s).
    pub idle_grace: Duration,
    /// Extra domains registered verbatim (e.g. synthetic `wsl:` entries in tests).
    pub extra_domains: Vec<MicaDomainInfo>,
    /// Whether to discover real WSL distros at startup (Windows only; tests
    /// set `false` or inject `extra_domains` for determinism).
    pub discover_wsl: bool,
}

impl std::fmt::Debug for MuxConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuxConfig")
            .field("endpoint", &self.endpoint)
            .field("gui_endpoint", &self.gui_endpoint)
            .field("snapshot_path", &self.snapshot_path)
            .field("has_gui_launcher", &self.gui_launcher.is_some())
            .field("idle_grace", &self.idle_grace)
            .field("extra_domains", &self.extra_domains)
            .field("discover_wsl", &self.discover_wsl)
            .finish()
    }
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            endpoint: crate::endpoint::ctl_endpoint(),
            gui_endpoint: None,
            snapshot_path: None,
            gui_launcher: None,
            idle_grace: Duration::from_secs(30),
            extra_domains: Vec::new(),
            discover_wsl: true,
        }
    }
}

/// Process backing one pane (#198 Part 1).
enum PaneBackend {
    Local {
        session: PtySession,
        writer: PtyWriterHandle,
    },
    /// WSL pane: the PTY child is a local `wsl.exe` relay, so the pane is
    /// tagged with its Linux domain (env injection, POSIX paths, PID isolation).
    TunneledPty {
        /// Self-describing domain tag; read by the P1-3 tunnel reconnect path
        /// once backends can outlive their `ManagedPane`.
        #[allow(dead_code)]
        domain_id: String,
        session: PtySession,
        writer: PtyWriterHandle,
    },
    /// Remote `mica-mux` tunnel pane (SSH); wired in Slice P1-3.
    #[allow(dead_code)]
    RemoteMux {
        domain_id: String,
        remote_pane_id: u64,
    },
}

impl PaneBackend {
    fn write_bytes(&self, data: &[u8]) -> io::Result<()> {
        match self {
            PaneBackend::Local { writer, .. } | PaneBackend::TunneledPty { writer, .. } => {
                writer.write(data)
            }
            PaneBackend::RemoteMux { .. } => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "remote-mux pane IO lands in Slice P1-3",
            )),
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.resize(cols, rows)
            }
            PaneBackend::RemoteMux { .. } => {
                anyhow::bail!("remote-mux pane resize lands in Slice P1-3")
            }
        }
    }

    fn kill(&mut self) {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.kill_child();
            }
            PaneBackend::RemoteMux { .. } => {}
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<portable_pty::ExitStatus>> {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.try_wait()
            }
            // No local child exists; exit tracking is the remote daemon's job.
            PaneBackend::RemoteMux { .. } => Ok(None),
        }
    }

    /// Local child PID only — WSL/remote panes live in a different PID
    /// namespace and must never leak a host PID.
    fn child_pid(&self) -> Option<u32> {
        match self {
            PaneBackend::Local { session, .. } => session.child_pid(),
            PaneBackend::TunneledPty { .. } | PaneBackend::RemoteMux { .. } => None,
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
    cols: u16,
    rows: u16,
    replay: RawOutputRing,
    screen_rev: u64,
    backend: PaneBackend,
}

impl ManagedPane {
    fn attached_state(&self) -> AttachedPaneState {
        AttachedPaneState {
            info: self.info(),
            cols: self.cols,
            rows: self.rows,
            exited: self.exited,
        }
    }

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

struct GuiClientState {
    window_id: u64,
    tx: mpsc::SyncSender<MuxToGui>,
}

struct ServerState {
    ctl_endpoint: String,
    panes: BTreeMap<u64, ManagedPane>,
    domains: DomainRegistry,
    clients: HashMap<u64, ClientState>,
    gui_clients: HashMap<u64, GuiClientState>,
    layout_snapshot: Option<SessionSnapshot>,
    snapshot_path: PathBuf,
    gui_launcher: Option<GuiLauncher>,
    events: EventLog,
    shutting_down: bool,
    had_any_pane: bool,
    zero_since: Option<Instant>,
}

impl ServerState {
    fn new(
        ctl_endpoint: String,
        snapshot_path: PathBuf,
        gui_launcher: Option<GuiLauncher>,
        domains: DomainRegistry,
    ) -> Self {
        let layout_snapshot = snapshot::load(&snapshot_path).ok().flatten();
        Self {
            ctl_endpoint,
            panes: BTreeMap::new(),
            domains,
            clients: HashMap::new(),
            gui_clients: HashMap::new(),
            layout_snapshot,
            snapshot_path,
            gui_launcher,
            events: EventLog::default(),
            shutting_down: false,
            had_any_pane: false,
            zero_since: None,
        }
    }

    fn broadcast_gui(&self, msg: MuxToGui) {
        for gui in self.gui_clients.values() {
            let _ = gui.tx.try_send(msg.clone());
        }
    }

    fn emit_gui_attach_changed(&mut self) {
        let window_count = self.gui_clients.len();
        let gui_attached = window_count > 0;
        let first_window = self.gui_clients.values().next().map(|g| g.window_id);
        for pane in self.panes.values_mut() {
            pane.gui_attached = gui_attached;
            pane.window_id = if gui_attached { first_window } else { None };
        }
        self.emit(
            "gui_attach_changed",
            serde_json::json!({
                "gui_attached": gui_attached,
                "window_count": window_count,
            }),
        );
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
    gui_endpoint: String,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ServerState>>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
    gui_accept_thread: Option<std::thread::JoinHandle<()>>,
    ticker_thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn gui_endpoint(&self) -> &str {
        &self.gui_endpoint
    }

    pub fn gui_client_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gui_clients
            .len()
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

    /// Read-only snapshot of all currently live panes (used by native tray hosts).
    pub fn list_panes(&self) -> Vec<MicaPaneInfo> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .panes
            .values()
            .map(ManagedPane::info)
            .collect()
    }

    /// Close all non-Conflux panes while preserving every `owner == Conflux` session.
    pub fn close_non_conflux_panes(&self) -> usize {
        close_non_conflux_inner(&self.state)
    }

    /// Focus an attached GUI window (optionally targeting `pane_id`), or invoke the configured
    /// GUI launcher when no GUI client is currently attached.
    pub fn focus_or_launch_gui(&self, pane_id: Option<u64>) -> io::Result<()> {
        let launcher_info = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.gui_clients.is_empty() {
                if let Some(pid) = pane_id.or_else(|| guard.panes.keys().next().copied()) {
                    guard.broadcast_gui(MuxToGui::FocusPane { pane_id: pid });
                }
                return Ok(());
            }
            guard
                .gui_launcher
                .clone()
                .map(|l| (l, guard.ctl_endpoint.clone()))
        };
        if let Some((launcher, ctl_ep)) = launcher_info {
            launcher(pane_id, &ctl_ep)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no GUI launcher configured",
            ))
        }
    }

    /// Gracefully shut down the server with an optional `SIGINT` grace period (ms),
    /// then force-kill remaining children and broadcast `pane_closed(reason="server_shutdown")`.
    pub fn shutdown_graceful(&mut self, graceful_ms: u64) {
        shutdown_all_panes_graceful(&self.state, &self.stop, graceful_ms);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.gui_accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.ticker_thread.take() {
            let _ = t.join();
        }
    }

    /// Gracefully shut down the server immediately, signaling all panes and broadcasting `server_shutdown`.
    pub fn shutdown(&mut self) {
        self.shutdown_graceful(0);
    }

    /// Block until the server stops (e.g., via `server.shutdown` or 30s zero-pane auto-exit).
    pub fn wait(mut self) {
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.gui_accept_thread.take() {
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

/// Start `mica-mux` control-plane listener, binary GUI listener, and maintenance loop.
pub fn start(config: MuxConfig) -> io::Result<RunningServer> {
    let stop = Arc::new(AtomicBool::new(false));
    let gui_ep = config
        .gui_endpoint
        .unwrap_or_else(|| crate::endpoint::gui_endpoint_for(&config.endpoint));
    let snapshot_path = config
        .snapshot_path
        .unwrap_or_else(snapshot::default_snapshot_path);
    let mut listener = transport::bind(&config.endpoint, Arc::clone(&stop))?;
    let mut gui_listener = transport::bind(&gui_ep, Arc::clone(&stop))?;
    let mut domains = DomainRegistry::new_with_discovery(config.discover_wsl);
    for info in config.extra_domains {
        domains.register(info);
    }
    let state = Arc::new(Mutex::new(ServerState::new(
        config.endpoint.clone(),
        snapshot_path,
        config.gui_launcher,
        domains,
    )));
    let next_pane_id = Arc::new(AtomicU64::new(1));
    let next_client_id = Arc::new(AtomicU64::new(1));
    let next_gui_id = Arc::new(AtomicU64::new(1));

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

    let gui_state = Arc::clone(&state);
    let gui_stop = Arc::clone(&stop);
    let gui_pane_ids = Arc::clone(&next_pane_id);
    let gui_accept_thread = std::thread::Builder::new()
        .name("mica-mux-gui-accept".into())
        .spawn(move || {
            while !gui_stop.load(Ordering::Acquire) {
                match gui_listener.accept() {
                    Ok(Some((reader, writer))) => {
                        let gid = next_gui_id.fetch_add(1, Ordering::Relaxed);
                        spawn_gui_session(
                            gid,
                            reader,
                            writer,
                            Arc::clone(&gui_state),
                            Arc::clone(&gui_pane_ids),
                        );
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if !gui_stop.load(Ordering::Acquire) {
                            eprintln!("[mica-mux] gui accept error: {e}");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
        })
        .expect("spawn mica-mux gui accept thread");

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
        gui_endpoint: gui_ep,
        stop,
        state,
        accept_thread: Some(accept_thread),
        gui_accept_thread: Some(gui_accept_thread),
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
            && let Ok(Some(st)) = pane.backend.try_wait()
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
        guard.broadcast_gui(MuxToGui::PaneExited { pane_id, exit_code });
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

fn close_non_conflux_inner(state: &Arc<Mutex<ServerState>>) -> usize {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let targets: Vec<u64> = guard
        .panes
        .iter()
        .filter_map(|(&id, p)| (p.owner != MicaPaneOwner::Conflux).then_some(id))
        .collect();
    let count = targets.len();
    for pid in targets {
        if let Some(mut pane) = guard.panes.remove(&pid) {
            let _ = pane.backend.write_bytes(b"\x03");
            pane.backend.kill();
            for client in guard.clients.values_mut() {
                client.screen_subs.remove(&pid);
            }
            guard.emit(
                "pane_closed",
                serde_json::json!({
                    "pane_id": pid,
                    "reason": PaneCloseReason::UserClosed,
                }),
            );
            guard.broadcast_gui(MuxToGui::PaneClosed {
                pane_id: pid,
                reason: "user_closed".into(),
            });
        }
    }
    guard.update_idle_tracker();
    count
}

fn shutdown_all_panes_graceful(
    state: &Arc<Mutex<ServerState>>,
    stop: &Arc<AtomicBool>,
    graceful_ms: u64,
) {
    let has_panes = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutting_down && stop.load(Ordering::Acquire) {
            return;
        }
        guard.shutting_down = true;
        // Phase 1: send graceful SIGINT (\x03) to every live pane.
        for pane in guard.panes.values() {
            let _ = pane.backend.write_bytes(b"\x03");
        }
        !guard.panes.is_empty()
    };

    // Phase 2: wait up to `graceful_ms` (capped at 5s) for children to exit cleanly.
    let wait_ms = graceful_ms.min(5000);
    if has_panes && wait_ms > 0 {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            let all_exited = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .panes
                    .values_mut()
                    .all(|p| p.exited.is_some() || matches!(p.backend.try_wait(), Ok(Some(_))))
            };
            if all_exited {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // Phase 3: force-kill any remaining panes & broadcast `pane_closed(server_shutdown)`.
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let pane_ids: Vec<u64> = guard.panes.keys().copied().collect();
    for pid in pane_ids {
        if let Some(mut pane) = guard.panes.remove(&pid) {
            pane.backend.kill();
            guard.emit(
                "pane_closed",
                serde_json::json!({
                    "pane_id": pid,
                    "reason": PaneCloseReason::ServerShutdown,
                }),
            );
        }
    }
    guard.broadcast_gui(MuxToGui::ServerShutdown);
    guard.gui_clients.clear();
    guard.clients.clear();
    stop.store(true, Ordering::Release);
}

fn spawn_gui_session(
    gui_id: u64,
    reader: ConnReader,
    mut writer: ConnWriter,
    state: Arc<Mutex<ServerState>>,
    next_pane_id: Arc<AtomicU64>,
) {
    let (tx, rx) = mpsc::sync_channel::<MuxToGui>(GUI_TX_CAP);

    let _writer_thread = std::thread::Builder::new()
        .name(format!("mica-mux-gui-w-{gui_id}"))
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                if write_mux_to_gui(&mut writer, &msg).is_err() {
                    break;
                }
            }
            transport::shutdown_writer(&writer);
        });

    let _reader_thread = std::thread::Builder::new()
        .name(format!("mica-mux-gui-r-{gui_id}"))
        .spawn(move || {
            let mut br = BufReader::new(reader);
            let mut registered = false;
            while let Ok(Some(msg)) = read_gui_to_mux(&mut br) {
                match msg {
                    GuiToMux::Hello {
                        window_id,
                        focus_pane_id,
                    } => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.gui_clients.insert(
                            gui_id,
                            GuiClientState {
                                window_id,
                                tx: tx.clone(),
                            },
                        );
                        registered = true;
                        guard.emit_gui_attach_changed();

                        let live_tuples: Vec<(u64, String, Option<String>)> = guard
                            .panes
                            .values()
                            .map(|p| {
                                (
                                    p.id,
                                    p.custom_title.clone().unwrap_or_else(|| p.title.clone()),
                                    p.cwd.clone(),
                                )
                            })
                            .collect();
                        let reconciled_layout = guard
                            .layout_snapshot
                            .as_ref()
                            .map(|s| s.reconcile_live_panes(&live_tuples));
                        let panes: Vec<AttachedPaneState> =
                            guard.panes.values().map(ManagedPane::attached_state).collect();
                        let replays: Vec<(u64, Vec<u8>)> = guard
                            .panes
                            .values()
                            .map(|p| (p.id, p.replay.snapshot()))
                            .filter(|(_, b)| !b.is_empty())
                            .collect();

                        let _ = tx.try_send(MuxToGui::Snapshot {
                            window_id,
                            panes,
                            layout: reconciled_layout,
                            focus_pane_id,
                        });
                        for (pane_id, bytes) in replays {
                            let _ = tx.try_send(MuxToGui::PaneReplay { pane_id, bytes });
                        }
                    }
                    GuiToMux::PaneInput { pane_id, bytes } => {
                        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(pane) = guard.panes.get(&pane_id) {
                            let _ = pane.backend.write_bytes(&bytes);
                        }
                    }
                    GuiToMux::PaneResize {
                        pane_id,
                        cols,
                        rows,
                    } => {
                        let cols = cols.clamp(10, 500);
                        let rows = rows.clamp(4, 200);
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(pane) = guard.panes.get_mut(&pane_id) {
                            pane.cols = cols;
                            pane.rows = rows;
                            pane.surface
                                .resize(ScreenSize::new(cols as usize, rows as usize));
                            let _ = pane.backend.resize(cols, rows);
                        }
                    }
                    GuiToMux::SpawnPane(req) => {
                        handle_gui_spawn(req, &state, &next_pane_id, &tx);
                    }
                    GuiToMux::ClosePane { pane_id } => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(mut pane) = guard.panes.remove(&pane_id) {
                            let _ = pane.backend.write_bytes(b"\x03");
                            pane.backend.kill();
                            for client in guard.clients.values_mut() {
                                client.screen_subs.remove(&pane_id);
                            }
                            guard.update_idle_tracker();
                            guard.emit(
                                "pane_closed",
                                serde_json::json!({
                                    "pane_id": pane_id,
                                    "reason": PaneCloseReason::UserClosed,
                                }),
                            );
                            guard.broadcast_gui(MuxToGui::PaneClosed {
                                pane_id,
                                reason: "user_closed".into(),
                            });
                        }
                    }
                    GuiToMux::SaveLayout(snap) => {
                        let path = {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.layout_snapshot = Some(snap.clone());
                            guard.snapshot_path.clone()
                        };
                        let _ = snapshot::save_atomic(&path, &snap);
                    }
                    GuiToMux::ClearAttention { pane_id } => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(pane) = guard.panes.get_mut(&pane_id)
                            && pane
                                .badge
                                .as_ref()
                                .is_some_and(|b| b.state == BadgeState::Attention && !b.sticky)
                        {
                            pane.badge = None;
                            guard.emit(
                                "badge_changed",
                                serde_json::json!({ "pane_id": pane_id, "badge": Option::<PaneBadge>::None }),
                            );
                        }
                    }
                    GuiToMux::Detach { .. } => {
                        // Explicit window × Detach: break reader loop -> clean detach (NEVER kills panes).
                        break;
                    }
                }
            }
            if registered {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.gui_clients.remove(&gui_id).is_some() {
                    guard.emit_gui_attach_changed();
                }
            }
        });
}

fn handle_gui_spawn(
    req: GuiSpawnRequest,
    state: &Arc<Mutex<ServerState>>,
    next_pane_id: &Arc<AtomicU64>,
    reply_tx: &mpsc::SyncSender<MuxToGui>,
) {
    let cols = req.cols.clamp(10, 500);
    let rows = req.rows.clamp(4, 200);
    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    let mut cmd = match req.argv.as_deref() {
        Some([prog, rest @ ..]) if !prog.is_empty() => {
            let mut c = CommandBuilder::new(prog);
            c.args(rest);
            c
        }
        _ => match req.command.as_deref() {
            Some(s) if !s.trim().is_empty() => command_from_str(s),
            _ => default_shell_command(),
        },
    };
    if let Some(ref cwd) = req.cwd {
        cmd.cwd(cwd);
    }
    for (k, v) in &req.env {
        if !k.eq_ignore_ascii_case("MICA_PANE_ID") {
            cmd.env(k, v);
        }
    }
    cmd.env("MICA_PANE_ID", pane_id.to_string());

    let (session, reader) = match PtySession::spawn(cmd, cols, rows) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = reply_tx.try_send(MuxToGui::SpawnError {
                request_id: req.request_id,
                message: format!("spawn pty failed: {e}"),
            });
            return;
        }
    };
    let pid = session.child_pid();
    let backend = PaneBackend::Local {
        writer: session.writer_handle(),
        session,
    };
    let path_style = if cfg!(windows) {
        MicaPathStyle::Windows
    } else {
        MicaPathStyle::Posix
    };
    let initial_title = req
        .argv
        .as_deref()
        .and_then(|a| a.first())
        .cloned()
        .or_else(|| req.command.clone())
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
        gui_attached: true,
        window_id: None,
        tab_index: None,
        workspace_group: None,
        owner: req.owner,
        metadata: BTreeMap::new(),
        pid,
        cwd: req.cwd,
        host_mapped_cwd: None,
        title: initial_title,
        custom_title: None,
        prompt_state: PromptState::Unknown,
        last_exit_code: None,
        exited: None,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        backend,
    };
    let info = pane.info();
    let attached = pane.attached_state();

    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.panes.insert(pane_id, pane);
        guard.update_idle_tracker();
        guard.emit("pane_created", serde_json::json!({ "pane": info }));
        let _ = reply_tx.try_send(MuxToGui::PaneCreated {
            request_id: Some(req.request_id),
            pane: Box::new(attached),
            split_from: req.split_from,
            direction: req.direction,
        });
    }
    spawn_pty_reader_thread(pane_id, reader, Arc::clone(state));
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
        "domain.list" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            RpcResponse::ok(
                req.id,
                serde_json::to_value(guard.domains.list()).unwrap_or_default(),
            )
        }
        "domain.reconnect" => handle_domain_reconnect(req, state),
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
        "server.close_non_conflux" => {
            let closed = close_non_conflux_inner(state);
            RpcResponse::ok(req.id, serde_json::json!({ "closed": closed }))
        }
        "server.shutdown" => {
            let params: ShutdownParams = serde_json::from_value(req.params).unwrap_or_default();
            shutdown_all_panes_graceful(state, stop, params.graceful_ms.unwrap_or(0));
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
    let (current_seq, domains) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = guard.clients.get_mut(&client_id) {
            c.hello_done = true;
            c.suppress_native_toast = params.suppress_native_toast;
        }
        (guard.events.current_seq(), guard.domains.list())
    };
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_version": env!("CARGO_PKG_VERSION"),
            "current_seq": current_seq,
            "domains": domains,
        }),
    )
}

/// `domain.reconnect` (#198 Part 1): refresh a registered domain to `connected`,
/// flip every pane on it, and broadcast `domain_state_changed`.
fn handle_domain_reconnect(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: DomainReconnectParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.domains.get(&params.domain_id).is_none() {
        return RpcResponse::err(
            req.id,
            err_code::BAD_TARGET,
            format!("unknown domain `{}`", params.domain_id),
        );
    }
    if params.domain_id == "local" {
        // The local domain is always live; nothing to reconnect.
        return RpcResponse::ok(
            req.id,
            serde_json::to_value(MicaDomainInfo::local()).unwrap_or_default(),
        );
    }
    let Some(info) = guard
        .domains
        .set_state(&params.domain_id, MicaDomainState::Connected)
    else {
        return RpcResponse::err(
            req.id,
            err_code::BAD_TARGET,
            format!("unknown domain `{}`", params.domain_id),
        );
    };
    let affected_pane_ids: Vec<u64> = guard
        .panes
        .iter()
        .filter(|(_, p)| p.domain_id == params.domain_id)
        .map(|(&id, _)| id)
        .collect();
    for pane in guard.panes.values_mut() {
        if pane.domain_id == params.domain_id {
            pane.domain_state = MicaDomainState::Connected;
        }
    }
    guard.emit(
        "domain_state_changed",
        serde_json::json!({
            "domain_id": params.domain_id,
            "state": "connected",
            "affected_pane_ids": affected_pane_ids,
        }),
    );
    RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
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
    // argv, when provided, must name a program (shared by every domain).
    if let Some(argv) = params.argv.as_ref()
        && argv.first().is_none_or(|p| p.is_empty())
    {
        return RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            "argv must be non-empty when provided",
        );
    }

    // Domain dispatch (#198 Part 1): `local` and `wsl:<distro>` are wired;
    // anything else is rejected until its slice lands.
    let domain_id = params.domain_id.clone().unwrap_or_else(|| "local".into());
    let wsl_distro: Option<String> = if domain_id == "local" {
        None
    } else if let Some(distro) = DomainRegistry::wsl_distro_of(&domain_id) {
        {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.domains.get(&domain_id).is_none() {
                return RpcResponse::err(
                    req.id,
                    err_code::DOMAIN_UNSUPPORTED,
                    format!("domain `{domain_id}` is not registered"),
                );
            }
        }
        Some(distro.to_string())
    } else {
        return RpcResponse::err(
            req.id,
            err_code::DOMAIN_UNSUPPORTED,
            format!(
                "domain `{domain_id}` is not supported (local and wsl:<distro> are wired; remote SSH lands in P1-3)"
            ),
        );
    };

    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    let cols = params.cols.unwrap_or(100).clamp(10, 500);
    let rows = params.rows.unwrap_or(30).clamp(4, 200);

    let (cmd, domain_kind, path_style, host_mapped_cwd, initial_title) = match &wsl_distro {
        None => {
            let mut cmd = match params.argv.as_deref() {
                Some([prog, rest @ ..]) => {
                    let mut c = CommandBuilder::new(prog);
                    c.args(rest);
                    c
                }
                // `Some(&[])` and a leading empty program were rejected above.
                _ => default_shell_command(),
            };
            if let Some(ref cwd) = params.cwd {
                cmd.cwd(cwd);
            }
            for (k, v) in &params.env {
                cmd.env(k, v);
            }
            // Always inject non-overridable MICA_PANE_ID.
            cmd.env("MICA_PANE_ID", pane_id.to_string());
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
            (cmd, MicaDomainKind::Local, path_style, None, initial_title)
        }
        Some(distro) => {
            // WSL tunneled PTY: env crosses via `env K=V`, MICA_PANE_ID injected
            // by the builder; cwd only as POSIX `--cd` + host UNC mapping.
            let cmd = wsl::build_wsl_command(
                distro,
                params.argv.as_deref(),
                params.cwd.as_deref(),
                &params.env,
                pane_id,
            );
            let host_mapped_cwd = params
                .cwd
                .as_deref()
                .and_then(|c| wsl::wsl_posix_to_host_mapped_cwd(distro, c));
            let initial_title = params
                .argv
                .as_deref()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_else(|| distro.clone());
            (
                cmd,
                MicaDomainKind::Wsl,
                MicaPathStyle::Posix,
                host_mapped_cwd,
                initial_title,
            )
        }
    };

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
    let backend = match &wsl_distro {
        None => PaneBackend::Local {
            writer: session.writer_handle(),
            session,
        },
        Some(_) => PaneBackend::TunneledPty {
            domain_id: domain_id.clone(),
            writer: session.writer_handle(),
            session,
        },
    };
    // WSL panes deliberately expose no host PID (strict PID-namespace isolation).
    let pid = backend.child_pid();
    let pane = ManagedPane {
        id: pane_id,
        domain_id,
        domain_kind,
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
        host_mapped_cwd,
        title: initial_title,
        custom_title: None,
        prompt_state: PromptState::Unknown,
        last_exit_code: None,
        exited: None,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        backend,
    };

    let info = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let attach_to_gui = params.mode != SpawnMode::Headless && !guard.gui_clients.is_empty();
        let mut pane = pane;
        if attach_to_gui {
            pane.gui_attached = true;
            pane.window_id = guard.gui_clients.values().next().map(|g| g.window_id);
        }
        let info = pane.info();
        let attached = pane.attached_state();
        guard.panes.insert(pane_id, pane);
        guard.update_idle_tracker();
        guard.emit("pane_created", serde_json::json!({ "pane": info }));
        if attach_to_gui {
            guard.broadcast_gui(MuxToGui::PaneCreated {
                request_id: None,
                pane: Box::new(attached),
                split_from: params.split_from,
                direction: params.direction,
            });
        }
        info
    };

    spawn_pty_reader_thread(pane_id, reader, Arc::clone(state));

    RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
}

/// `mica-core` OSC 9;4 progress → control-plane / GUI-channel progress state (#199).
/// Five states map 1:1; the cleared state is carried explicitly as `MicaProgressKind::None`.
fn to_progress_state(p: OscProgress) -> MicaProgressState {
    let state = match p.state {
        OscProgressKind::None => MicaProgressKind::None,
        OscProgressKind::Normal => MicaProgressKind::Normal,
        OscProgressKind::Error => MicaProgressKind::Error,
        OscProgressKind::Indeterminate => MicaProgressKind::Indeterminate,
        OscProgressKind::Paused => MicaProgressKind::Paused,
    };
    MicaProgressState {
        state,
        value: p.value,
    }
}

fn spawn_pty_reader_thread(
    pane_id: u64,
    reader: mica_core::pty::PtyReader,
    feed_state: Arc<Mutex<ServerState>>,
) {
    // Background PTY reader feeding mica-core Surface, raw GUI replay ring, & live GUI output.
    std::thread::Builder::new()
        .name(format!("mica-mux-pty-{pane_id}"))
        .spawn(move || {
            while let Some(chunk) = reader.recv_block() {
                let mut guard = feed_state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pane) = guard.panes.get_mut(&pane_id) else {
                    break;
                };
                pane.surface.feed(&chunk);
                pane.replay.push(&chunk);
                pane.screen_rev = pane.screen_rev.wrapping_add(1);
                // Always drain DSR/OSC query replies back to PTY immediately so ConPTY never stalls.
                for reply in pane.surface.take_pty_writes() {
                    let _ = pane.backend.write_bytes(reply.as_bytes());
                }
                let new_title = pane.surface.take_title();
                let new_cwd = pane.surface.cwd().map(str::to_owned);
                let new_prompt = pane.surface.prompt_state();
                let last_exit = pane.surface.last_exit_code().flatten();
                let notifications = pane.surface.take_notifications();
                let ps = pane.path_style;

                let mut cwd_ev: Option<(String, Option<String>)> = None;
                if let Some(c) = new_cwd
                    && pane.cwd.as_deref() != Some(c.as_str())
                {
                    pane.cwd = Some(c.clone());
                    // WSL panes keep the host UNC mapping in lockstep with the
                    // distro-side cwd (`mica-conflux-v2-spec.md` §5).
                    pane.host_mapped_cwd = if pane.domain_kind == MicaDomainKind::Wsl
                        && let Some(distro) = DomainRegistry::wsl_distro_of(&pane.domain_id)
                    {
                        wsl::wsl_posix_to_host_mapped_cwd(distro, &c)
                    } else {
                        None
                    };
                    cwd_ev = Some((c, pane.host_mapped_cwd.clone()));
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

                // Update pane attention badge from OSC 9/777 unless a sticky badge is pinned.
                let mut notif_badge_update: Option<(String, Option<PaneBadge>)> = None;
                if let Some(last_notif) = notifications.last() {
                    let sticky = pane.badge.as_ref().is_some_and(|b| b.sticky);
                    if !sticky {
                        let summary = if !last_notif.title.is_empty() && !last_notif.body.is_empty()
                        {
                            format!("{}: {}", last_notif.title, last_notif.body)
                        } else if !last_notif.body.is_empty() {
                            last_notif.body.clone()
                        } else {
                            last_notif.title.clone()
                        };
                        let badge = PaneBadge::new(
                            BadgeState::Attention,
                            Some(summary.chars().take(64).collect()),
                            false,
                        );
                        pane.badge = Some(badge.clone());
                        let eff_title = pane
                            .custom_title
                            .clone()
                            .unwrap_or_else(|| pane.title.clone());
                        notif_badge_update = Some((eff_title, Some(badge)));
                    }
                }

                // OSC 9;4 progress (#199 P1-1A): drain the change once. A clear arrives as an
                // explicit `state=none` wire value so downstream consumers drop their progress UI.
                let mut progress_ev = None;
                if let Some(changed) = pane.surface.take_progress_change() {
                    let wire = match changed {
                        Some(p) => {
                            let w = to_progress_state(p);
                            pane.progress = Some(w);
                            w
                        }
                        None => {
                            pane.progress = None;
                            MicaProgressState {
                                state: MicaProgressKind::None,
                                value: None,
                            }
                        }
                    };
                    progress_ev = Some((
                        pane.custom_title
                            .clone()
                            .unwrap_or_else(|| pane.title.clone()),
                        pane.badge.clone(),
                        wire,
                    ));
                }
                // pane 的可变借用到此为止;后续 broadcast_gui/emit 只用预取的局部值。
                let pane_progress = pane.progress;

                if !guard.gui_clients.is_empty() {
                    guard.broadcast_gui(MuxToGui::PaneOutput {
                        pane_id,
                        bytes: chunk,
                    });
                    if let Some((eff_title, badge)) = notif_badge_update.clone() {
                        guard.broadcast_gui(MuxToGui::PaneMetaUpdated {
                            pane_id,
                            title: eff_title,
                            badge,
                            progress: pane_progress,
                        });
                    }
                    if let Some((eff_title, badge, progress)) = progress_ev.clone() {
                        guard.broadcast_gui(MuxToGui::PaneMetaUpdated {
                            pane_id,
                            title: eff_title,
                            badge,
                            progress: Some(progress),
                        });
                    }
                }

                if let Some((cwd, host_mapped_cwd)) = cwd_ev {
                    guard.emit(
                        "cwd_changed",
                        serde_json::json!({
                            "pane_id": pane_id,
                            "cwd": cwd,
                            "path_style": ps,
                            "host_mapped_cwd": host_mapped_cwd,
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
                if let Some((_, badge)) = notif_badge_update {
                    guard.emit(
                        "badge_changed",
                        serde_json::json!({ "pane_id": pane_id, "badge": badge }),
                    );
                }
                if let Some((_, _, progress)) = progress_ev {
                    guard.emit(
                        "progress_changed",
                        serde_json::json!({ "pane_id": pane_id, "progress": progress }),
                    );
                }
                if !notifications.is_empty() {
                    let suppressed = guard.suppress_native_toast_active();
                    for n in notifications {
                        guard.emit(
                            "osc_notification",
                            serde_json::json!({
                                "pane_id": pane_id,
                                "title": n.title,
                                "body": n.body,
                                "source": n.source.wire_str(),
                                "native_toast_suppressed": suppressed,
                            }),
                        );
                    }
                }
            }
        })
        .expect("spawn mica-mux pty reader");
}

fn handle_pane_focus(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneFocusParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };

    let (has_gui, launcher_info) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.panes.contains_key(&params.pane_id) {
            return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
        }
        if !guard.gui_clients.is_empty() {
            if let Some(pane) = guard.panes.get_mut(&params.pane_id) {
                pane.gui_attached = true;
            }
            guard.broadcast_gui(MuxToGui::FocusPane {
                pane_id: params.pane_id,
            });
            (true, None)
        } else {
            (
                false,
                guard
                    .gui_launcher
                    .clone()
                    .map(|l| (l, guard.ctl_endpoint.clone())),
            )
        }
    };

    if has_gui {
        return RpcResponse::ok(
            req.id,
            serde_json::json!({ "pane_id": params.pane_id, "gui_attached": true }),
        );
    }

    if !params.attach_gui {
        return RpcResponse::ok(
            req.id,
            serde_json::json!({ "pane_id": params.pane_id, "gui_attached": false }),
        );
    }

    // No GUI currently attached and `attach_gui == true`: launch GUI and wait for attach.
    let Some((launcher, ctl_ep)) = launcher_info else {
        return RpcResponse::err(
            req.id,
            err_code::GUI_NOT_ATTACHED,
            "no GUI client attached and no GUI launcher configured",
        );
    };
    if let Err(e) = launcher(Some(params.pane_id), &ctl_ep) {
        return RpcResponse::err(
            req.id,
            err_code::GUI_NOT_ATTACHED,
            format!("failed to launch GUI client: {e}"),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.gui_clients.is_empty() {
                if let Some(pane) = guard.panes.get_mut(&params.pane_id) {
                    pane.gui_attached = true;
                }
                guard.broadcast_gui(MuxToGui::FocusPane {
                    pane_id: params.pane_id,
                });
                return RpcResponse::ok(
                    req.id,
                    serde_json::json!({ "pane_id": params.pane_id, "gui_attached": true }),
                );
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    RpcResponse::err(
        req.id,
        err_code::GUI_NOT_ATTACHED,
        "launched GUI did not attach to mica-mux within timeout",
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
            .map(|p| p.backend.write_bytes(b"\x03"))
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
    pane.backend.kill();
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
    guard.broadcast_gui(MuxToGui::PaneClosed {
        pane_id: params.pane_id,
        reason: "user_closed".into(),
    });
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
    if let Err(e) = pane.backend.write_bytes(&to_write) {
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
        PaneSignal::Sigint => pane.backend.write_bytes(b"\x03"),
        PaneSignal::Eof => pane.backend.write_bytes(b"\x04"),
        PaneSignal::Sigterm => {
            let _ = pane.backend.write_bytes(b"\x03");
            pane.backend.kill();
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
    let effective_title = pane
        .custom_title
        .clone()
        .unwrap_or_else(|| pane.title.clone());
    let progress = pane.progress;
    guard.emit(
        "badge_changed",
        serde_json::json!({ "pane_id": params.pane_id, "badge": badge }),
    );
    guard.broadcast_gui(MuxToGui::PaneMetaUpdated {
        pane_id: params.pane_id,
        title: effective_title,
        badge: badge.clone(),
        progress,
    });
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
    let badge_clone = pane.badge.clone();
    let progress = pane.progress;
    guard.emit(
        "title_changed",
        serde_json::json!({ "pane_id": params.pane_id, "title": effective }),
    );
    guard.broadcast_gui(MuxToGui::PaneMetaUpdated {
        pane_id: params.pane_id,
        title: effective.clone(),
        badge: badge_clone,
        progress,
    });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_progress_conversion_maps_all_states_and_passes_value() {
        let conv = |state: OscProgressKind, value: Option<u8>| {
            to_progress_state(OscProgress { state, value })
        };
        assert_eq!(
            conv(OscProgressKind::None, None),
            MicaProgressState {
                state: MicaProgressKind::None,
                value: None,
            }
        );
        assert_eq!(
            conv(OscProgressKind::Normal, Some(42)),
            MicaProgressState {
                state: MicaProgressKind::Normal,
                value: Some(42),
            }
        );
        assert_eq!(
            conv(OscProgressKind::Error, Some(85)),
            MicaProgressState {
                state: MicaProgressKind::Error,
                value: Some(85),
            }
        );
        assert_eq!(
            conv(OscProgressKind::Indeterminate, None),
            MicaProgressState {
                state: MicaProgressKind::Indeterminate,
                value: None,
            }
        );
        assert_eq!(
            conv(OscProgressKind::Paused, Some(7)),
            MicaProgressState {
                state: MicaProgressKind::Paused,
                value: Some(7),
            }
        );
    }

    /// `progress_changed` payload contract (#199): the `progress` object serializes as
    /// `{ "state": <snake_case>, "value": null|0..100 }` so Conflux can consume it directly.
    #[test]
    fn progress_changed_payload_schema() {
        let wire = |state, value| serde_json::to_value(MicaProgressState { state, value }).unwrap();
        assert_eq!(
            wire(MicaProgressKind::Normal, Some(65)),
            serde_json::json!({ "state": "normal", "value": 65 })
        );
        assert_eq!(
            wire(MicaProgressKind::Error, Some(100)),
            serde_json::json!({ "state": "error", "value": 100 })
        );
        assert_eq!(
            wire(MicaProgressKind::Indeterminate, None),
            serde_json::json!({ "state": "indeterminate", "value": null })
        );
        assert_eq!(
            wire(MicaProgressKind::Paused, Some(0)),
            serde_json::json!({ "state": "paused", "value": 0 })
        );
        // Clear frame: explicit none state + null value.
        assert_eq!(
            wire(MicaProgressKind::None, None),
            serde_json::json!({ "state": "none", "value": null })
        );
        // Full event payload shape as emitted by spawn_pty_reader_thread.
        let payload = serde_json::json!({
            "pane_id": 7u64,
            "progress": MicaProgressState {
                state: MicaProgressKind::Normal,
                value: Some(65),
            },
        });
        assert_eq!(payload["pane_id"], serde_json::json!(7));
        assert_eq!(payload["progress"]["state"], serde_json::json!("normal"));
        assert_eq!(payload["progress"]["value"], serde_json::json!(65));
    }
}
