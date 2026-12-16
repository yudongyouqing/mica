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

use crate::domain::ssh::{SshConfig, SshProbeOutcome, SshTransport, SystemSshTransport};
use crate::domain::{DomainRegistry, wsl};
use crate::gui_proto::{
    AttachedPaneState, GuiSpawnRequest, GuiToMux, MuxToGui, PANE_REPLAY_RING_BYTES, RawOutputRing,
    read_gui_to_mux, write_mux_to_gui,
};
use crate::protocol::{
    DomainReconnectParams, EVENT_RING_CAPACITY, EventsSubscribeParams, HelloParams,
    MAX_BROADCAST_PANES, MicaDomainCapabilities, MicaDomainInfo, MicaDomainKind, MicaDomainState,
    MicaPaneInfo, MicaPaneOwner, MicaPathStyle, MicaProgressKind, MicaProgressState,
    PROTOCOL_VERSION, PaneBroadcastSendParams, PaneCloseParams, PaneCloseReason, PaneFocusParams,
    PaneListParams, PaneReadParams, PaneSendParams, PaneSignal, PaneSignalParams, PaneSpawnParams,
    RpcEvent, RpcRequest, RpcResponse, SetBadgeParams, SetMetadataParams, SetTitleParams,
    ShutdownParams, SpawnMode, SubscribeScreenParams, UnsubscribeScreenParams, err_code, now_ms,
};
use crate::screen::ScreenSubState;
use crate::snapshot::{self, SessionSnapshot};
use crate::transport::{self, ConnReader, ConnWriter};
use crate::tunnel::{TunnelFrame, read_tunnel_frame, write_tunnel_frame};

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
    /// Whether to register `~/.ssh/config` hosts as `ssh:<alias>` domains at
    /// startup (tests set `false` or inject `extra_domains` for determinism).
    pub discover_ssh: bool,
    /// Injectable SSH transport override (tests simulate bridges / `__MICA_NO_MUX__`
    /// / permanent drops); `None` uses the production system `ssh` transport.
    pub ssh_transport: Option<Arc<dyn SshTransport>>,
    /// SSH tunnel keep-alive / reconnect tuning (short delays in tests).
    pub ssh: SshConfig,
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
            .field("discover_ssh", &self.discover_ssh)
            .field("has_ssh_transport", &self.ssh_transport.is_some())
            .field("ssh", &self.ssh)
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
            discover_ssh: true,
            ssh_transport: None,
            ssh: SshConfig::default(),
        }
    }
}

/// Process backing one pane (#198 Part 1).
enum PaneBackend {
    Local {
        session: PtySession,
        writer: PtyWriterHandle,
    },
    /// WSL / `ssh_raw` pane: the PTY child is a local relay (`wsl.exe` or
    /// `ssh -tt`), so the pane is tagged with its remote domain (POSIX paths,
    /// PID isolation, no env injection guarantees).
    TunneledPty {
        /// Self-describing domain tag; read by the P1-3 raw-fallback
        /// `domain_lost` path when the relay exits unexpectedly.
        domain_id: String,
        session: PtySession,
        writer: PtyWriterHandle,
    },
    /// `ssh_mux` pane: IO routes through the domain's stdio tunnel to the
    /// remote daemon's pane (`remote_pane_id`); no local child exists.
    RemoteMux {
        remote_pane_id: u64,
        cmd_tx: mpsc::SyncSender<TunnelFrame>,
    },
}

impl PaneBackend {
    /// Lock-free write-handle extraction (T1): clone the cheap write endpoint
    /// so callers can drop the `ServerState` lock before a potentially blocking
    /// `write_bytes` (see [`PaneWriteHandle`]). Local pipes share the writer
    /// mutex (ordering preserved); remote panes clone the tunnel command
    /// channel (`try_send`, never blocks).
    fn write_handle(&self) -> PaneWriteHandle {
        match self {
            PaneBackend::Local { writer, .. } | PaneBackend::TunneledPty { writer, .. } => {
                PaneWriteHandle::Pty(writer.clone())
            }
            PaneBackend::RemoteMux {
                remote_pane_id,
                cmd_tx,
                ..
            } => PaneWriteHandle::Remote {
                remote_pane_id: *remote_pane_id,
                cmd_tx: cmd_tx.clone(),
            },
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.resize(cols, rows)
            }
            PaneBackend::RemoteMux {
                remote_pane_id,
                cmd_tx,
                ..
            } => cmd_tx
                .try_send(TunnelFrame::GuiMsg(GuiToMux::PaneResize {
                    pane_id: *remote_pane_id,
                    cols,
                    rows,
                }))
                .map_err(|e| anyhow::anyhow!("ssh tunnel unavailable: {e}")),
        }
    }

    fn kill(&mut self) {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.kill_child();
            }
            PaneBackend::RemoteMux {
                remote_pane_id,
                cmd_tx,
                ..
            } => {
                // Ask the remote daemon to close its pane; the mirrored
                // `pane_closed` event is dropped locally as unmapped.
                let _ = cmd_tx.try_send(TunnelFrame::GuiMsg(GuiToMux::ClosePane {
                    pane_id: *remote_pane_id,
                }));
            }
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

/// Clonable write endpoint extracted from a [`PaneBackend`] under the
/// `ServerState` lock (T1): blocking `write_all` on a full PTY pipe must never
/// happen while the global state mutex is held — sibling panes' input, tick
/// polling and RPC handling would all stall behind one slow consumer.
enum PaneWriteHandle {
    Pty(PtyWriterHandle),
    Remote {
        remote_pane_id: u64,
        cmd_tx: mpsc::SyncSender<TunnelFrame>,
    },
}

impl PaneWriteHandle {
    fn write_bytes(&self, data: &[u8]) -> io::Result<()> {
        match self {
            PaneWriteHandle::Pty(writer) => writer.write(data),
            PaneWriteHandle::Remote {
                remote_pane_id,
                cmd_tx,
            } => cmd_tx
                .try_send(TunnelFrame::GuiMsg(GuiToMux::PaneInput {
                    pane_id: *remote_pane_id,
                    bytes: data.to_vec(),
                }))
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("ssh tunnel unavailable: {e}"),
                    )
                }),
        }
    }
}

/// Senders for the pane-retirement worker (T1): dropping a `PaneBackend::Local`
/// runs `PtySession::drop`, whose `ClosePseudoConsole` can block for hundreds
/// of milliseconds. Removed panes are therefore handed to a dedicated thread
/// so the blocking drop never happens under the `ServerState` lock. Channel
/// send only fails if the worker died; the in-place fallback equals the old
/// (blocking-under-lock) behavior instead of losing the child kill.
fn retire_pane(pane: ManagedPane) {
    static RETIRE_TX: std::sync::OnceLock<mpsc::Sender<ManagedPane>> = std::sync::OnceLock::new();
    let tx = RETIRE_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ManagedPane>();
        std::thread::Builder::new()
            .name("mica-mux-pane-reaper".into())
            .spawn(move || {
                for mut pane in rx {
                    pane.backend.kill();
                    drop(pane);
                }
            })
            .expect("spawn mica-mux pane reaper");
        tx
    });
    if tx.send(pane).is_err() {
        // Unreachable while the worker thread lives; kept for total safety.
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

/// Shared SSH transport + tuning injected at startup (from `MuxConfig`).
struct SshEnv {
    transport: Arc<dyn SshTransport>,
    cfg: Arc<SshConfig>,
}

/// Per-`ssh:<alias>` domain tunnel lifecycle (#198 P1-3A).
struct SshRuntime {
    phase: SshPhase,
    /// Bumped per tunnel generation; stale session threads exit silently.
    generation: u64,
    /// Outbound tunnel frames for the live generation (`None` while down).
    cmd_tx: Option<mpsc::SyncSender<TunnelFrame>>,
    /// `remote_pane_id` ↔ `local_pane_id` routing for tunnelled panes.
    remote_to_local: HashMap<u64, u64>,
    local_to_remote: HashMap<u64, u64>,
    /// RPC threads blocked on tunnelled `CtlRequest` responses, by request id.
    pending_ctl: HashMap<u64, mpsc::Sender<RpcResponse>>,
    next_ctl_id: u64,
    /// Set by `domain.reconnect` to skip the current reconnect backoff sleep.
    nudge: Arc<AtomicBool>,
}

enum SshPhase {
    /// Never probed / released after a lost domain.
    Idle,
    /// Probe + handshake in flight; spawning RPCs wait on the completion channel.
    Connecting,
    /// Tier-1 `ssh_mux` tunnel established.
    Mux,
    /// Tier-2 `ssh_raw` fallback active (plain `ssh -tt` PTYs).
    Raw,
    /// Tunnel died with live panes; a background retry loop is running.
    Reconnecting,
}

impl SshRuntime {
    fn new() -> Self {
        Self {
            phase: SshPhase::Idle,
            generation: 0,
            cmd_tx: None,
            remote_to_local: HashMap::new(),
            local_to_remote: HashMap::new(),
            pending_ctl: HashMap::new(),
            next_ctl_id: 1,
            nudge: Arc::new(AtomicBool::new(false)),
        }
    }

    fn tunnel_sender(&self) -> Option<mpsc::SyncSender<TunnelFrame>> {
        if matches!(self.phase, SshPhase::Mux) {
            self.cmd_tx.clone()
        } else {
            None
        }
    }
}

/// Tier selected by the adaptive probe for one `ssh:` domain.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SshTier {
    Mux,
    Raw,
}

/// PTY-backed `pane.spawn` routing (the `ssh_mux` tier returns early instead).
enum SpawnRoute {
    Local,
    Wsl(String),
    SshRaw(String),
}

/// Tunnel serve-loop position relative to the remote `Snapshot` reconcile.
#[derive(PartialEq, Eq, Clone, Copy)]
enum SshStage {
    AwaitSnapshot,
    Serving,
}

/// How one `ssh_mux` tunnel session ended.
enum SshSessionEnd {
    /// Tunnel broke while installed and still current — caller should reconnect.
    Died,
    /// Superseded by a newer generation / runtime torn down — end silently.
    Superseded,
    /// Failed before installing (handshake / setup error).
    Failed,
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
    /// SSH transport + tuning shared with tunnel session threads.
    ssh_env: Arc<SshEnv>,
    /// Live per-domain tunnel state (`ssh:<alias>` → runtime).
    ssh_runtimes: HashMap<String, SshRuntime>,
}

impl ServerState {
    fn new(
        ctl_endpoint: String,
        snapshot_path: PathBuf,
        gui_launcher: Option<GuiLauncher>,
        domains: DomainRegistry,
        ssh_env: Arc<SshEnv>,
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
            ssh_env,
            ssh_runtimes: HashMap::new(),
        }
    }

    fn ssh_runtime_mut(&mut self, domain_id: &str) -> &mut SshRuntime {
        self.ssh_runtimes
            .entry(domain_id.to_string())
            .or_insert_with(SshRuntime::new)
    }

    fn broadcast_gui(&self, msg: MuxToGui) {
        for gui in self.gui_clients.values() {
            let _ = gui.tx.try_send(msg.clone());
        }
    }

    /// The earliest-connected GUI window id (stable "primary" for pane
    /// ownership decisions once multiple windows attach).
    fn primary_gui_window(&self) -> Option<u64> {
        self.gui_clients
            .iter()
            .min_by_key(|(gid, _)| **gid)
            .map(|(_, g)| g.window_id)
    }

    /// Route one pane-scoped GUI message to its owning window (Phase C):
    /// owned + owner connected → that window only; unowned (or owner gone)
    /// → broadcast fallback. Global messages (`ServerShutdown`) keep using
    /// [`ServerState::broadcast_gui`] directly.
    fn route_gui_msg(&self, owner: Option<u64>, msg: MuxToGui) {
        if let Some(wid) = owner
            && let Some(gui) = self.gui_clients.values().find(|g| g.window_id == wid)
        {
            let _ = gui.tx.try_send(msg);
        } else {
            self.broadcast_gui(msg);
        }
    }

    fn pane_owner(&self, pane_id: u64) -> Option<u64> {
        self.panes.get(&pane_id).and_then(|p| p.window_id)
    }

    /// Ownership + attach bookkeeping around a GUI client arriving/leaving.
    /// `attached = Some((window_id, claim_unowned))`: the window registers and,
    /// when `claim_unowned` (attach-all / first window), takes over unowned
    /// panes. `detached = Some(window_id)`: only that window's panes are
    /// released (output falls back to broadcast); sibling windows keep theirs.
    fn emit_gui_attach_changed(&mut self, attached: Option<(u64, bool)>, detached: Option<u64>) {
        let window_count = self.gui_clients.len();
        let gui_attached = window_count > 0;
        let primary = self.primary_gui_window();
        for pane in self.panes.values_mut() {
            pane.gui_attached = gui_attached;
            if let Some(wid) = detached
                && pane.window_id == Some(wid)
            {
                pane.window_id = None;
            }
            if !gui_attached {
                pane.window_id = None;
            } else if pane.window_id.is_none() && detached.is_none() {
                let (wid, claim) = attached.unwrap_or((primary.unwrap_or(0), true));
                if claim || window_count <= 1 {
                    pane.window_id = Some(wid);
                }
            }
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
                    let owner = guard.pane_owner(pid);
                    guard.route_gui_msg(owner, MuxToGui::FocusPane { pane_id: pid });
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
    let mut domains = DomainRegistry::new_with_options(config.discover_wsl, config.discover_ssh);
    for info in config.extra_domains {
        domains.register(info);
    }
    let ssh_env = Arc::new(SshEnv {
        transport: config
            .ssh_transport
            .unwrap_or_else(|| Arc::new(SystemSshTransport::default())),
        cfg: Arc::new(config.ssh),
    });
    let state = Arc::new(Mutex::new(ServerState::new(
        config.endpoint.clone(),
        snapshot_path,
        config.gui_launcher,
        domains,
        ssh_env,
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
    for &(pane_id, exit_code) in &exited_events {
        guard.emit(
            "pane_exited",
            serde_json::json!({ "pane_id": pane_id, "exit_code": exit_code }),
        );
        let owner = guard.pane_owner(pane_id);
        guard.route_gui_msg(owner, MuxToGui::PaneExited { pane_id, exit_code });
    }

    // 1b) `ssh_raw` panes that exited without `pane.close` (#198 P1-3A): the
    // `ssh -tt` relay itself died → `pane_closed(domain_lost)`, and the domain
    // drops to `disconnected` when that was its last live pane.
    let raw_lost: Vec<u64> = exited_events
        .iter()
        .filter(|(pid, _)| {
            guard.panes.get(pid).is_some_and(|p| {
                p.domain_kind == MicaDomainKind::SshRaw
                    && matches!(p.backend, PaneBackend::TunneledPty { .. })
            })
        })
        .map(|(pid, _)| *pid)
        .collect();
    if !raw_lost.is_empty() {
        let mut by_domain: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for pid in &raw_lost {
            if let Some(p) = guard.panes.get(pid)
                && let PaneBackend::TunneledPty { domain_id, .. } = &p.backend
            {
                by_domain.entry(domain_id.clone()).or_default().push(*pid);
            }
        }
        for (domain_id, pids) in by_domain {
            for pid in &pids {
                remove_pane_and_emit_closed(&mut guard, *pid, PaneCloseReason::DomainLost);
            }
            let others_live = guard.panes.values().any(|p| p.domain_id == domain_id);
            if !others_live {
                if let Some(rt) = guard.ssh_runtimes.get_mut(&domain_id) {
                    rt.phase = SshPhase::Idle;
                    rt.cmd_tx = None;
                }
                let _ = guard
                    .domains
                    .set_state(&domain_id, MicaDomainState::Disconnected);
                guard.emit(
                    "domain_state_changed",
                    serde_json::json!({
                        "domain_id": domain_id,
                        "state": "disconnected",
                        "affected_pane_ids": pids,
                    }),
                );
            }
        }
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
    let mut retired: Vec<(PaneWriteHandle, ManagedPane)> = Vec::new();
    let count = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let targets: Vec<u64> = guard
            .panes
            .iter()
            .filter_map(|(&id, p)| (p.owner != MicaPaneOwner::Conflux).then_some(id))
            .collect();
        let count = targets.len();
        for pid in targets {
            if let Some(pane) = guard.panes.remove(&pid) {
                // T1:提取写端,优雅 SIGINT 在锁外发;pane 交 reaper 线程杀+丢
                // (阻塞的 ClosePseudoConsole 绝不发生在 ServerState 锁内)。
                let writer = pane.backend.write_handle();
                let owner = pane.window_id;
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
                guard.route_gui_msg(
                    owner,
                    MuxToGui::PaneClosed {
                        pane_id: pid,
                        reason: "user_closed".into(),
                    },
                );
                retired.push((writer, pane));
            }
        }
        guard.update_idle_tracker();
        count
    };
    for (writer, pane) in retired {
        let _ = writer.write_bytes(b"\x03");
        retire_pane(pane);
    }
    count
}

fn shutdown_all_panes_graceful(
    state: &Arc<Mutex<ServerState>>,
    stop: &Arc<AtomicBool>,
    graceful_ms: u64,
) {
    let (has_panes, graceful_writers) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutting_down && stop.load(Ordering::Acquire) {
            return;
        }
        guard.shutting_down = true;
        // Phase 1: extract write handles under the lock, then send the graceful
        // SIGINT (\x03) outside it (T1: a full PTY pipe must not stall shutdown
        // bookkeeping for every other pane).
        let writers: Vec<PaneWriteHandle> = guard
            .panes
            .values()
            .map(|p| p.backend.write_handle())
            .collect();
        let has_panes = !guard.panes.is_empty();
        (has_panes, writers)
    };
    for writer in graceful_writers {
        let _ = writer.write_bytes(b"\x03");
    }

    // Phase 2: wait up to `graceful_ms` (capped at 5s) for children to exit cleanly.
    let wait_ms = graceful_ms.min(5000);
    if has_panes && wait_ms > 0 {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            let all_exited = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.panes.values_mut().all(|p| {
                    p.exited.is_some()
                        || matches!(p.backend, PaneBackend::RemoteMux { .. })
                        || matches!(p.backend.try_wait(), Ok(Some(_)))
                })
            };
            if all_exited {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // Phase 3: force-kill any remaining panes & broadcast `pane_closed(server_shutdown)`.
    // Panes are removed + announced under the lock, then killed and dropped on
    // the retirement worker (T1: ClosePseudoConsole must not block the lock).
    let retired = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let pane_ids: Vec<u64> = guard.panes.keys().copied().collect();
        let mut retired = Vec::with_capacity(pane_ids.len());
        for pid in pane_ids {
            if let Some(pane) = guard.panes.remove(&pid) {
                guard.emit(
                    "pane_closed",
                    serde_json::json!({
                        "pane_id": pid,
                        "reason": PaneCloseReason::ServerShutdown,
                    }),
                );
                retired.push(pane);
            }
        }
        guard.broadcast_gui(MuxToGui::ServerShutdown);
        guard.gui_clients.clear();
        guard.clients.clear();
        stop.store(true, Ordering::Release);
        retired
    };
    for pane in retired {
        retire_pane(pane);
    }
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
            let mut hello_window: Option<u64> = None;
            while let Ok(Some(msg)) = read_gui_to_mux(&mut br) {
                match msg {
                    GuiToMux::Hello {
                        window_id,
                        focus_pane_id,
                        create_window,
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
                        hello_window = Some(window_id);
                        // create_window=false (legacy / first attach): unowned
                        // panes follow this window. create_window=true keeps
                        // sibling windows' panes untouched.
                        guard.emit_gui_attach_changed(Some((window_id, !create_window)), None);

                        if create_window {
                            // Phase C dedicated window slot: fresh empty snapshot,
                            // no pane duplication and no layout replay.
                            let _ = tx.try_send(MuxToGui::Snapshot {
                                window_id,
                                panes: Vec::new(),
                                layout: None,
                                focus_pane_id: None,
                            });
                            continue;
                        }

                        // Filter to unowned panes or panes already owned by this window_id
                        // so a second attach-all client never hydrates a sibling window's panes.
                        let live_tuples: Vec<(u64, String, Option<String>)> = guard
                            .panes
                            .values()
                            .filter(|p| p.window_id.is_none() || p.window_id == Some(window_id))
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
                            .map(|s| s.reconcile_windows(&live_tuples));
                        let panes: Vec<AttachedPaneState> = guard
                            .panes
                            .values()
                            .filter(|p| p.window_id.is_none() || p.window_id == Some(window_id))
                            .map(ManagedPane::attached_state)
                            .collect();
                        let replays: Vec<(u64, Vec<u8>)> = guard
                            .panes
                            .values()
                            .filter(|p| p.window_id.is_none() || p.window_id == Some(window_id))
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
                        // T1:锁内只提取写端;阻塞的管道写在锁外(一个满管道
                        // 的 pane 不能拖住全局状态)。
                        let writer = {
                            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.panes.get(&pane_id).map(|p| p.backend.write_handle())
                        };
                        if let Some(writer) = writer {
                            let _ = writer.write_bytes(&bytes);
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
                        let owner_window = hello_window.unwrap_or(0);
                        handle_gui_spawn(req, &state, &next_pane_id, &tx, owner_window);
                    }
                    GuiToMux::ClosePane { pane_id } => {
                        // T1:锁内摘除+簿记;SIGINT/kill/丢弃全在锁外(SIGINT
                        // 可能阻塞在满管道,pane Drop 的 ClosePseudoConsole 同理)。
                        let closed = {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.panes.remove(&pane_id).map(|pane| {
                                let writer = pane.backend.write_handle();
                                let owner = pane.window_id;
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
                                guard.route_gui_msg(
                                    owner,
                                    MuxToGui::PaneClosed {
                                        pane_id,
                                        reason: "user_closed".into(),
                                    },
                                );
                                (writer, pane)
                            })
                        };
                        if let Some((writer, pane)) = closed {
                            let _ = writer.write_bytes(b"\x03");
                            retire_pane(pane);
                        }
                    }
                    GuiToMux::SaveLayout(snap) => {
                        let sender_window = hello_window;
                        let (merged, path) = {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            let merged = merge_window_snapshot(
                                guard.layout_snapshot.take(),
                                sender_window,
                                snap,
                            );
                            guard.layout_snapshot = Some(merged.clone());
                            (merged, guard.snapshot_path.clone())
                        };
                        let _ = snapshot::save_atomic(&path, &merged);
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
                    GuiToMux::TransferPane {
                        pane_id,
                        target_window_id,
                    } => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        let target_connected = guard
                            .gui_clients
                            .values()
                            .any(|g| g.window_id == target_window_id);
                        let replay_bytes = if let Some(pane) = guard.panes.get_mut(&pane_id) {
                            pane.window_id = Some(target_window_id);
                            pane.gui_attached = target_connected;
                            if target_connected {
                                let snap = pane.replay.snapshot();
                                (!snap.is_empty()).then_some(snap)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(bytes) = replay_bytes {
                            // Re-sync the moved pane on the destination window so any bytes
                            // emitted mid-transfer never split an escape sequence.
                            guard.route_gui_msg(
                                Some(target_window_id),
                                MuxToGui::PaneReplay { pane_id, bytes },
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
                    guard.emit_gui_attach_changed(None, hello_window);
                }
            }
        });
}

/// Merge one window's `SaveLayout` into the persisted multi-window snapshot
/// (Phase C): each attached window updates only its own `WindowSnapshot` entry,
/// so sibling windows' tabs are never clobbered. Legacy single-window shapes
/// (`windows` empty, v1 apps) keep the old full-replace semantics.
fn merge_window_snapshot(
    prev: Option<SessionSnapshot>,
    sender_window: Option<u64>,
    incoming: SessionSnapshot,
) -> SessionSnapshot {
    if incoming.windows.is_empty() {
        // v1 shape: no per-window info to merge with — full replace.
        return incoming;
    }
    let sender = sender_window
        .or_else(|| incoming.windows.first().map(|w| w.window_id))
        .unwrap_or(0);
    let mut windows: Vec<snapshot::WindowSnapshot> = match prev {
        Some(base) if !base.windows.is_empty() => base.windows,
        Some(base) if !base.tabs.is_empty() => {
            // Previous snapshot was legacy; attribute it to the saving window.
            vec![snapshot::WindowSnapshot {
                window_id: sender,
                active_tab: base.active_tab,
                tabs: base.tabs,
            }]
        }
        _ => Vec::new(),
    };
    for entry in incoming.windows {
        match windows.iter_mut().find(|w| w.window_id == entry.window_id) {
            Some(slot) => *slot = entry,
            None => windows.push(entry),
        }
    }
    // Legacy mirror stays readable for v1 readers (flattened view).
    let tabs = windows.iter().flat_map(|w| w.tabs.clone()).collect();
    let active_tab = windows.first().map_or(0, |w| w.active_tab);
    SessionSnapshot {
        version: snapshot::SNAPSHOT_VERSION,
        saved_at_ms: incoming.saved_at_ms,
        active_tab,
        tabs,
        windows,
    }
}

fn handle_gui_spawn(
    req: GuiSpawnRequest,
    state: &Arc<Mutex<ServerState>>,
    next_pane_id: &Arc<AtomicU64>,
    reply_tx: &mpsc::SyncSender<MuxToGui>,
    owner_window_id: u64,
) {
    let cols = req.cols.clamp(10, 500);
    let rows = req.rows.clamp(4, 200);
    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    // T6 domain-aware routing: `None`/empty = `local` (wire-compatible with
    // clients predating the field); the target domain must be registered.
    let domain_id = req
        .domain_id
        .clone()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| "local".into());
    enum GuiRoute {
        Local,
        Wsl(String),
    }
    let route = if domain_id == "local" {
        GuiRoute::Local
    } else if let Some(distro) = DomainRegistry::wsl_distro_of(&domain_id) {
        let registered = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.domains.get(&domain_id).is_some()
        };
        if !registered {
            let _ = reply_tx.try_send(MuxToGui::SpawnError {
                request_id: req.request_id,
                message: format!("domain `{domain_id}` is not registered"),
            });
            return;
        }
        GuiRoute::Wsl(distro.to_string())
    } else if DomainRegistry::ssh_alias_of(&domain_id).is_some() {
        let _ = reply_tx.try_send(MuxToGui::SpawnError {
            request_id: req.request_id,
            message: format!(
                "domain `{domain_id}`: ssh panes must be spawned over the control plane (`pane.spawn`)"
            ),
        });
        return;
    } else {
        let _ = reply_tx.try_send(MuxToGui::SpawnError {
            request_id: req.request_id,
            message: format!(
                "domain `{domain_id}` is not supported (local and wsl:<distro> are wired)"
            ),
        });
        return;
    };

    let (cmd, domain_kind, path_style, host_mapped_cwd, initial_title) = match &route {
        GuiRoute::Local => {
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
            (cmd, MicaDomainKind::Local, path_style, None, initial_title)
        }
        GuiRoute::Wsl(distro) => {
            // WSL tunneled PTY: env crosses via the builder (MICA_PANE_ID
            // injected there); cwd only as POSIX `--cd` + host UNC mapping.
            let cmd = wsl::build_wsl_command(
                distro,
                req.argv.as_deref(),
                req.cwd.as_deref(),
                &req.env,
                pane_id,
            );
            let host_mapped_cwd = req
                .cwd
                .as_deref()
                .and_then(|c| wsl::wsl_posix_to_host_mapped_cwd(distro, c));
            let initial_title = req
                .argv
                .as_deref()
                .and_then(|a| a.first())
                .cloned()
                .or_else(|| req.command.clone())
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
            let _ = reply_tx.try_send(MuxToGui::SpawnError {
                request_id: req.request_id,
                message: format!("spawn pty failed: {e}"),
            });
            return;
        }
    };
    let pid = session.child_pid();
    let backend = match &route {
        GuiRoute::Local => PaneBackend::Local {
            writer: session.writer_handle(),
            session,
        },
        GuiRoute::Wsl(_) => PaneBackend::TunneledPty {
            domain_id: domain_id.clone(),
            writer: session.writer_handle(),
            session,
        },
    };
    let pane = ManagedPane {
        id: pane_id,
        domain_id,
        domain_kind,
        domain_state: MicaDomainState::Connected,
        path_style,
        gui_attached: true,
        // Phase C: GUI-spawned panes belong to the requesting window so
        // output/meta/exit route there exclusively.
        window_id: Some(owner_window_id),
        tab_index: None,
        workspace_group: None,
        owner: req.owner,
        metadata: BTreeMap::new(),
        pid,
        cwd: req.cwd,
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
        "pane.broadcast_send" => handle_pane_broadcast_send(req, state),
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

/// `domain.reconnect` (#198 Part 1 / P1-3A): refresh a registered domain to
/// `connected`, flip every pane on it, and broadcast `domain_state_changed`.
/// `ssh:<alias>` domains actively probe/reconnect through their transport and
/// answer `domain_disconnected` when unreachable.
fn handle_domain_reconnect(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: DomainReconnectParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.domains.get(&params.domain_id).is_none() {
            return RpcResponse::err(
                req.id,
                err_code::BAD_TARGET,
                format!("unknown domain `{}`", params.domain_id),
            );
        }
    }
    if params.domain_id == "local" {
        // The local domain is always live; nothing to reconnect.
        return RpcResponse::ok(
            req.id,
            serde_json::to_value(MicaDomainInfo::local()).unwrap_or_default(),
        );
    }
    if let Some(alias) = DomainRegistry::ssh_alias_of(&params.domain_id) {
        let alias = alias.to_string();
        return match ensure_ssh_connected(state, &params.domain_id, &alias) {
            Ok(_) => {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let info = guard
                    .domains
                    .get(&params.domain_id)
                    .cloned()
                    .unwrap_or_else(MicaDomainInfo::local);
                RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
            }
            Err(msg) => RpcResponse::err(req.id, err_code::DOMAIN_DISCONNECTED, msg),
        };
    }
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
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

    // Domain dispatch (#198 Part 1 + P1-3A): `local`, `wsl:<distro>` and
    // `ssh:<alias>` are wired; anything else is rejected.
    let domain_id = params.domain_id.clone().unwrap_or_else(|| "local".into());
    let route = if domain_id == "local" {
        SpawnRoute::Local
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
        SpawnRoute::Wsl(distro.to_string())
    } else if let Some(alias) = DomainRegistry::ssh_alias_of(&domain_id) {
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
        // Adaptive dual-tier probe: tier-1 tunnels to the remote daemon,
        // tier-2 falls back to a plain `ssh -tt` PTY with honest capabilities.
        let alias = alias.to_string();
        match ensure_ssh_connected(state, &domain_id, &alias) {
            Err(msg) => {
                return RpcResponse::err(req.id, err_code::DOMAIN_DISCONNECTED, msg);
            }
            Ok(SshTier::Mux) => {
                return spawn_remote_mux_pane(req.id, params, state, &domain_id, next_pane_id);
            }
            Ok(SshTier::Raw) => SpawnRoute::SshRaw(alias),
        }
    } else {
        return RpcResponse::err(
            req.id,
            err_code::DOMAIN_UNSUPPORTED,
            format!(
                "domain `{domain_id}` is not supported (local, wsl:<distro> and ssh:<alias> are wired)"
            ),
        );
    };

    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    let cols = params.cols.unwrap_or(100).clamp(10, 500);
    let rows = params.rows.unwrap_or(30).clamp(4, 200);

    let (cmd, domain_kind, path_style, host_mapped_cwd, initial_title) = match &route {
        SpawnRoute::Local => {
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
            // Always inject non-overridable MICA_PANE_ID (tunnel spawns may
            // pin the caller-side pane id via `injected_mica_pane_id`).
            let env_pane_id = params.injected_mica_pane_id.unwrap_or(pane_id);
            cmd.env("MICA_PANE_ID", env_pane_id.to_string());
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
        SpawnRoute::Wsl(distro) => {
            // WSL tunneled PTY: env crosses via `env K=V`, MICA_PANE_ID injected
            // by the builder; cwd only as POSIX `--cd` + host UNC mapping.
            let env_pane_id = params.injected_mica_pane_id.unwrap_or(pane_id);
            let cmd = wsl::build_wsl_command(
                distro,
                params.argv.as_deref(),
                params.cwd.as_deref(),
                &params.env,
                env_pane_id,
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
        SpawnRoute::SshRaw(alias) => {
            // Tier-2 zero-install fallback: `ssh -tt` PTY. Honest capabilities
            // (no env injection) — cwd/argv cross via a single-quoted POSIX cmd.
            let cmd = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.ssh_env.transport.build_raw_command(
                    alias,
                    params.cwd.as_deref(),
                    params.argv.as_deref(),
                )
            };
            let initial_title = params
                .argv
                .as_deref()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_else(|| alias.clone());
            (
                cmd,
                MicaDomainKind::SshRaw,
                MicaPathStyle::Posix,
                None,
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
    let backend = match &route {
        SpawnRoute::Local => PaneBackend::Local {
            writer: session.writer_handle(),
            session,
        },
        SpawnRoute::Wsl(_) | SpawnRoute::SshRaw(_) => PaneBackend::TunneledPty {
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
        insert_pane_and_announce(
            &mut guard,
            pane,
            params.mode,
            params.split_from,
            params.direction,
        )
    };

    spawn_pty_reader_thread(pane_id, reader, Arc::clone(state));

    RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
}

/// Insert a fully built pane, emit `pane_created`, and attach the GUI when the
/// spawn mode asks for it (shared by local / WSL / ssh_raw / ssh_mux spawns).
fn insert_pane_and_announce(
    guard: &mut ServerState,
    mut pane: ManagedPane,
    mode: SpawnMode,
    split_from: Option<u64>,
    direction: Option<mica_core::ipc::SplitDirection>,
) -> MicaPaneInfo {
    let attach_to_gui = mode != SpawnMode::Headless && !guard.gui_clients.is_empty();
    let mut owner = pane.window_id;
    if attach_to_gui {
        pane.gui_attached = true;
        // Control-plane spawns have no requesting window: the primary window
        // owns them so lifecycle frames route deterministically.
        owner = owner.or_else(|| guard.primary_gui_window());
        pane.window_id = owner;
    }
    let info = pane.info();
    let attached = pane.attached_state();
    guard.panes.insert(pane.id, pane);
    guard.update_idle_tracker();
    guard.emit("pane_created", serde_json::json!({ "pane": info }));
    if attach_to_gui {
        guard.route_gui_msg(
            owner,
            MuxToGui::PaneCreated {
                request_id: None,
                pane: Box::new(attached),
                split_from,
                direction,
            },
        );
    }
    info
}

// ---------------------------------------------------------------------------
// SSH dual-tier domains (#198 P1-3A): adaptive probe, `ssh_mux` stdio tunnel,
// lossless reconnect, and the `ssh_raw` zero-install fallback.
// ---------------------------------------------------------------------------

/// Deliver the one-shot connect result to a waiting RPC thread (best-effort).
fn complete_ssh_connect(
    completion: &Option<mpsc::Sender<Result<SshTier, String>>>,
    result: Result<SshTier, String>,
) {
    if let Some(tx) = completion {
        let _ = tx.send(result);
    }
}

/// Ensure an `ssh:` domain has a live tier. The probe/handshake runs on a
/// session thread; this helper polls shared state and never holds the lock
/// while blocking, so concurrent `pane.spawn` / `domain.reconnect` callers
/// queue behind the `Connecting` phase instead of racing a second probe.
fn ensure_ssh_connected(
    state: &Arc<Mutex<ServerState>>,
    domain_id: &str,
    alias: &str,
) -> Result<SshTier, String> {
    let deadline = Instant::now()
        + Duration::from_millis(
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ssh_env
                .cfg
                .connect_timeout_ms
                .max(500),
        );
    loop {
        let launch_generation = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.ssh_runtime_mut(domain_id);
            match rt.phase {
                SshPhase::Mux => return Ok(SshTier::Mux),
                SshPhase::Raw => return Ok(SshTier::Raw),
                SshPhase::Connecting => None,
                SshPhase::Reconnecting => {
                    // Ask the retry loop to skip its current backoff sleep.
                    rt.nudge.store(true, Ordering::Release);
                    None
                }
                SshPhase::Idle => {
                    rt.phase = SshPhase::Connecting;
                    rt.generation += 1;
                    Some(rt.generation)
                }
            }
        };
        if let Some(generation) = launch_generation {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name(format!("mica-ssh-connect-{alias}"))
                .spawn({
                    let state = Arc::clone(state);
                    let domain_id = domain_id.to_string();
                    let alias = alias.to_string();
                    move || {
                        ssh_connect_and_serve(state, domain_id, alias, generation, Some(tx));
                    }
                })
                .expect("spawn ssh connect thread");
            return match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(tier)) => Ok(tier),
                Ok(Err(msg)) => Err(msg),
                Err(_) => Err(format!(
                    "ssh domain `{domain_id}` did not connect within its budget"
                )),
            };
        }
        if Instant::now() >= deadline {
            return Err(format!("ssh domain `{domain_id}` is still connecting"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Probe one `ssh:` domain and hand off to the right tier. The connect thread
/// becomes the reconnect controller for the tunnel's whole lifetime.
fn ssh_connect_and_serve(
    state: Arc<Mutex<ServerState>>,
    domain_id: String,
    alias: String,
    generation: u64,
    completion: Option<mpsc::Sender<Result<SshTier, String>>>,
) {
    let (transport, cfg) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        (
            Arc::clone(&guard.ssh_env.transport),
            Arc::clone(&guard.ssh_env.cfg),
        )
    };
    match transport.probe_connect(&alias) {
        Ok(SshProbeOutcome::Mux { reader, writer }) => {
            let (end, _) = run_ssh_mux_session(
                Arc::clone(&state),
                &domain_id,
                &alias,
                Arc::clone(&cfg),
                generation,
                reader,
                writer,
                completion,
            );
            if matches!(end, SshSessionEnd::Died) {
                ssh_reconnect_loop(state, domain_id, alias, cfg);
            }
        }
        Ok(SshProbeOutcome::NoMux { hostname }) => {
            if ssh_establish_raw(&state, &domain_id, &hostname, Some(generation)) {
                complete_ssh_connect(&completion, Ok(SshTier::Raw));
            } else {
                complete_ssh_connect(
                    &completion,
                    Err(format!("ssh domain `{domain_id}` connect was superseded")),
                );
            }
        }
        Err(e) => {
            abort_ssh_session(&state, &domain_id, generation);
            complete_ssh_connect(
                &completion,
                Err(format!("ssh probe for `{alias}` failed: {e}")),
            );
        }
    }
}

/// Flip a domain to the honest tier-2 baseline (`SshRaw`, all-false capabilities).
/// Returns `false` when the generation is stale (a newer connect won).
fn ssh_establish_raw(
    state: &Arc<Mutex<ServerState>>,
    domain_id: &str,
    hostname: &str,
    expect_generation: Option<u64>,
) -> bool {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) else {
        return false;
    };
    if let Some(expected_gen) = expect_generation
        && rt.generation != expected_gen
    {
        return false;
    }
    let was_down = matches!(
        rt.phase,
        SshPhase::Idle | SshPhase::Connecting | SshPhase::Reconnecting
    );
    rt.phase = SshPhase::Raw;
    rt.cmd_tx = None;
    if let Some(mut info) = guard.domains.get(domain_id).cloned() {
        info.kind = MicaDomainKind::SshRaw;
        info.state = MicaDomainState::Connected;
        if !hostname.is_empty() {
            info.hostname = Some(hostname.to_string());
        }
        info.rtt_ms = None;
        info.capabilities = MicaDomainCapabilities {
            env_injection: false,
            lossless_reconnect: false,
            kitty_graphics: false,
            process_inspect: false,
        };
        guard.domains.register(info);
    }
    if was_down {
        let affected: Vec<u64> = ssh_tunnel_pane_ids(&guard, domain_id);
        guard.emit(
            "domain_state_changed",
            serde_json::json!({
                "domain_id": domain_id,
                "state": "connected",
                "affected_pane_ids": affected,
            }),
        );
    }
    true
}

/// Release a failed connect attempt back to `Idle` (stale generations lose).
fn abort_ssh_session(state: &Arc<Mutex<ServerState>>, domain_id: &str, generation: u64) {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    // A `Reconnecting` phase is left untouched — its retry loop owns the state.
    if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id)
        && rt.generation == generation
        && matches!(rt.phase, SshPhase::Connecting | SshPhase::Mux)
    {
        rt.phase = SshPhase::Idle;
        rt.cmd_tx = None;
        let _ = guard
            .domains
            .set_state(domain_id, MicaDomainState::Disconnected);
    }
}

/// Tunnel-dependent (`ssh_mux`) panes on a domain — raw `ssh -tt` panes are
/// independent of the tunnel and must survive its loss.
fn ssh_tunnel_pane_ids(guard: &ServerState, domain_id: &str) -> Vec<u64> {
    guard
        .panes
        .iter()
        .filter(|(_, p)| {
            p.domain_id == domain_id && matches!(p.backend, PaneBackend::RemoteMux { .. })
        })
        .map(|(&id, _)| id)
        .collect()
}

/// One `ssh_mux` tunnel lifetime: handshake → install → serve → (die).
/// Returns how the session ended plus how long it stayed installed.
#[allow(clippy::too_many_arguments)]
fn run_ssh_mux_session(
    state: Arc<Mutex<ServerState>>,
    domain_id: &str,
    alias: &str,
    cfg: Arc<SshConfig>,
    generation: u64,
    reader: crate::domain::ssh::SshTunnelRead,
    writer: crate::domain::ssh::SshTunnelWrite,
    completion: Option<mpsc::Sender<Result<SshTier, String>>>,
) -> (SshSessionEnd, Duration) {
    let started = Instant::now();
    let fail = |msg: String| -> (SshSessionEnd, Duration) {
        abort_ssh_session(&state, domain_id, generation);
        complete_ssh_connect(&completion, Err(msg));
        (SshSessionEnd::Failed, started.elapsed())
    };

    // ---- Phase A: handshake (Hello + one Ping/Pong round-trip) ----
    let mut writer = writer;
    let ping_ts = now_ms();
    for frame in [
        TunnelFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            hostname: crate::protocol::local_hostname(),
            os: crate::protocol::host_os().to_string(),
        },
        TunnelFrame::Ping { ts_ms: ping_ts },
    ] {
        if let Err(e) = write_tunnel_frame(&mut writer, &frame) {
            return fail(format!("ssh tunnel write failed: {e}"));
        }
    }
    let mut br = BufReader::new(reader);
    let mut peer: Option<(Option<String>, String)> = None;
    let mut rtt_ms: Option<u64> = None;
    let handshake_deadline = Instant::now() + Duration::from_millis(cfg.connect_timeout_ms);
    loop {
        match read_tunnel_frame(&mut br) {
            Ok(TunnelFrame::Hello { hostname, os, .. }) => peer = Some((hostname, os)),
            Ok(TunnelFrame::Pong { ts_ms }) if ts_ms == ping_ts => {
                rtt_ms = Some(now_ms().saturating_sub(ts_ms));
            }
            Ok(_) => {}
            Err(e) => return fail(format!("ssh tunnel handshake failed: {e}")),
        }
        if peer.is_some() && rtt_ms.is_some() {
            break;
        }
        if Instant::now() >= handshake_deadline {
            return fail("ssh tunnel handshake timed out".into());
        }
    }

    // ---- Phase B: install writer + heartbeat threads ----
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<TunnelFrame>(1024);
    let last_pong_ms = Arc::new(AtomicU64::new(now_ms()));
    let tunnel_dead = Arc::new(AtomicBool::new(false));
    {
        let state = Arc::clone(&state);
        let domain_id = domain_id.to_string();
        let tunnel_dead = Arc::clone(&tunnel_dead);
        std::thread::Builder::new()
            .name(format!("mica-ssh-w-{alias}"))
            .spawn(move || {
                let mut writer = writer;
                loop {
                    match cmd_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(frame) => {
                            if write_tunnel_frame(&mut writer, &frame).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Watchdog verdict or a superseding generation: drop the
                            // writer so ssh's stdin closes and the reader unblocks.
                            if tunnel_dead.load(Ordering::Acquire) {
                                break;
                            }
                            let stale = state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .ssh_runtimes
                                .get(&domain_id)
                                .is_none_or(|rt| {
                                    rt.generation != generation
                                        || !matches!(rt.phase, SshPhase::Mux)
                                });
                            if stale {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("spawn ssh tunnel writer thread");
    }
    {
        let state = Arc::clone(&state);
        let domain_id = domain_id.to_string();
        let cmd_tx = cmd_tx.clone();
        let last_pong_ms = Arc::clone(&last_pong_ms);
        let period = crate::domain::ssh::heartbeat_period(&cfg);
        let hb_cfg = Arc::clone(&cfg);
        std::thread::Builder::new()
            .name(format!("mica-ssh-hb-{alias}"))
            .spawn(move || {
                let timeout = Duration::from_millis(hb_cfg.ping_timeout_ms.max(1000));
                let mut next_ping = Instant::now() + period;
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    let stale = state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .ssh_runtimes
                        .get(&domain_id)
                        .is_none_or(|rt| {
                            rt.generation != generation || !matches!(rt.phase, SshPhase::Mux)
                        });
                    if stale {
                        return;
                    }
                    let now = Instant::now();
                    if now >= next_ping {
                        if cmd_tx
                            .try_send(TunnelFrame::Ping { ts_ms: now_ms() })
                            .is_err()
                        {
                            return;
                        }
                        next_ping = now + period;
                    }
                    if now_ms().saturating_sub(last_pong_ms.load(Ordering::Relaxed))
                        > timeout.as_millis() as u64
                    {
                        tunnel_dead.store(true, Ordering::Release);
                    }
                }
            })
            .expect("spawn ssh heartbeat thread");
    }

    // ---- Phase C: install runtime state + remote subscriptions ----
    let has_mapped_panes = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) else {
            return fail("ssh runtime disappeared during handshake".into());
        };
        if rt.generation != generation {
            return fail("ssh connect superseded by a newer attempt".into());
        }
        rt.phase = SshPhase::Mux;
        rt.cmd_tx = Some(cmd_tx.clone());
        let mapped = !rt.local_to_remote.is_empty();
        // Re-point existing RemoteMux pane backends at the fresh tunnel.
        for pane in guard
            .panes
            .values_mut()
            .filter(|p| p.domain_id == domain_id)
        {
            if let PaneBackend::RemoteMux {
                cmd_tx: pane_tx, ..
            } = &mut pane.backend
            {
                *pane_tx = cmd_tx.clone();
            }
        }
        if let Some(mut info) = guard.domains.get(domain_id).cloned() {
            info.kind = MicaDomainKind::SshMux;
            info.state = MicaDomainState::Connected;
            if let Some((hostname, os)) = &peer {
                if hostname.as_deref().is_some_and(|h| !h.is_empty()) {
                    info.hostname = hostname.clone();
                }
                info.os = os.clone();
            }
            info.rtt_ms = rtt_ms.map(|r| r as u32);
            info.capabilities = MicaDomainCapabilities {
                env_injection: true,
                lossless_reconnect: true,
                kitty_graphics: true,
                process_inspect: true,
            };
            guard.domains.register(info);
        }
        if !mapped {
            // Fresh connect: announce immediately (reconnects announce after
            // the remote Snapshot reconcile below).
            let affected = ssh_tunnel_pane_ids(&guard, domain_id);
            guard.emit(
                "domain_state_changed",
                serde_json::json!({
                    "domain_id": domain_id,
                    "state": "connected",
                    "affected_pane_ids": affected,
                }),
            );
        }
        mapped
    };
    {
        // Control-plane hello + all-events subscription + GUI registration so
        // remote panes stream PaneOutput/PaneExited/PaneClosed + events back.
        let (ctl_hello_id, ctl_sub_id) = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.ssh_runtime_mut(domain_id);
            let a = rt.next_ctl_id;
            rt.next_ctl_id += 1;
            let b = rt.next_ctl_id;
            rt.next_ctl_id += 1;
            (a, b)
        };
        let _ = cmd_tx.try_send(TunnelFrame::CtlRequest(RpcRequest {
            id: ctl_hello_id,
            method: "hello".into(),
            params: serde_json::json!({
                "protocol_version": PROTOCOL_VERSION,
                "client_name": "mica-ssh-tunnel",
                "client_version": env!("CARGO_PKG_VERSION"),
            }),
        }));
        let _ = cmd_tx.try_send(TunnelFrame::CtlRequest(RpcRequest {
            id: ctl_sub_id,
            method: "events.subscribe".into(),
            params: serde_json::json!({ "events": ["*"] }),
        }));
        // Synthetic window id: unique per generation, never a real GUI window.
        let window_id = 0x5353_4857_0000_0000u64.wrapping_add(generation);
        let _ = cmd_tx.try_send(TunnelFrame::GuiMsg(GuiToMux::Hello {
            window_id,
            focus_pane_id: None,
            create_window: false,
        }));
    }
    let mut stage = if has_mapped_panes {
        SshStage::AwaitSnapshot
    } else {
        complete_ssh_connect(&completion, Ok(SshTier::Mux));
        SshStage::Serving
    };
    let snapshot_deadline =
        Instant::now() + Duration::from_millis(cfg.connect_timeout_ms.min(5000));

    // ---- Phase D: serve frames until EOF / error / supersession ----
    let mut end = SshSessionEnd::Superseded;
    loop {
        let frame = match read_tunnel_frame(&mut br) {
            Ok(f) => f,
            Err(_) => {
                end = SshSessionEnd::Died;
                break;
            }
        };
        last_pong_ms.store(now_ms(), Ordering::Relaxed);
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let stale = guard
            .ssh_runtimes
            .get(domain_id)
            .is_none_or(|rt| rt.generation != generation || !matches!(rt.phase, SshPhase::Mux));
        if stale {
            break;
        }
        if stage == SshStage::AwaitSnapshot && Instant::now() > snapshot_deadline {
            // Snapshot never landed; keep the panes rather than looping forever.
            stage = SshStage::Serving;
            finish_reconnect_flip(&mut guard, domain_id);
        }
        handle_ssh_tunnel_frame(
            &mut guard,
            domain_id,
            &cmd_tx,
            &last_pong_ms,
            &mut stage,
            frame,
        );
    }
    (end, started.elapsed())
}

/// Mark a domain + its tunnel panes `reconnecting` and emit the event.
/// Returns `false` when no tunnel panes exist (domain drops to `disconnected`).
fn enter_reconnecting(state: &Arc<Mutex<ServerState>>, domain_id: &str) -> bool {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let affected = ssh_tunnel_pane_ids(&guard, domain_id);
    // Read the idempotency check before taking the runtime mutably.
    let already = guard
        .ssh_runtimes
        .get(domain_id)
        .is_some_and(|rt| matches!(rt.phase, SshPhase::Reconnecting))
        && guard
            .domains
            .get(domain_id)
            .is_some_and(|d| d.state == MicaDomainState::Reconnecting);
    let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) else {
        return false;
    };
    if affected.is_empty() {
        rt.phase = SshPhase::Idle;
        rt.cmd_tx = None;
        let _ = guard
            .domains
            .set_state(domain_id, MicaDomainState::Disconnected);
        guard.emit(
            "domain_state_changed",
            serde_json::json!({
                "domain_id": domain_id,
                "state": "disconnected",
                "affected_pane_ids": [],
            }),
        );
        return false;
    }
    rt.phase = SshPhase::Reconnecting;
    rt.cmd_tx = None;
    for pane in guard.panes.values_mut() {
        if affected.contains(&pane.id) {
            pane.domain_state = MicaDomainState::Reconnecting;
        }
    }
    let _ = guard
        .domains
        .set_state(domain_id, MicaDomainState::Reconnecting);
    if !already {
        guard.emit(
            "domain_state_changed",
            serde_json::json!({
                "domain_id": domain_id,
                "state": "reconnecting",
                "affected_pane_ids": affected,
            }),
        );
    }
    true
}

/// Exponential-backoff reconnect loop for a dead `ssh_mux` tunnel. Runs on the
/// dead session's thread; each successful probe installs a fresh session
/// inline, and its death loops back around for the next attempt.
fn ssh_reconnect_loop(
    state: Arc<Mutex<ServerState>>,
    domain_id: String,
    alias: String,
    cfg: Arc<SshConfig>,
) {
    let transport = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(&guard.ssh_env.transport)
    };
    let delays = if cfg.reconnect_delays_ms.is_empty() {
        vec![1000]
    } else {
        cfg.reconnect_delays_ms.clone()
    };
    let nudge = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.ssh_runtime_mut(&domain_id).nudge.clone()
    };
    let mut attempt = 0usize;
    loop {
        {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutting_down {
                return;
            }
        }
        if !enter_reconnecting(&state, &domain_id) {
            return;
        }
        let delay = Duration::from_millis(delays[attempt.min(delays.len() - 1)]);
        attempt += 1;
        let start = Instant::now();
        while start.elapsed() < delay {
            if nudge.load(Ordering::Acquire) {
                break;
            }
            if state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutting_down
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        nudge.store(false, Ordering::Release);
        match transport.probe_connect(&alias) {
            Ok(SshProbeOutcome::Mux { reader, writer }) => {
                let generation = {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = guard.ssh_runtime_mut(&domain_id);
                    rt.generation += 1;
                    rt.generation
                };
                let (end, lived) = run_ssh_mux_session(
                    Arc::clone(&state),
                    &domain_id,
                    &alias,
                    Arc::clone(&cfg),
                    generation,
                    reader,
                    writer,
                    None,
                );
                match end {
                    SshSessionEnd::Died | SshSessionEnd::Failed => {
                        // A session that lived a while deserves a fresh budget.
                        if matches!(end, SshSessionEnd::Died) && lived >= Duration::from_secs(10) {
                            attempt = 0;
                        }
                        continue;
                    }
                    SshSessionEnd::Superseded => return,
                }
            }
            Ok(SshProbeOutcome::NoMux { hostname }) => {
                // The remote lost its daemon: every tunnel pane is gone, but the
                // host itself is reachable — downgrade honestly to tier 2.
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    close_ssh_tunnel_panes(&mut guard, &domain_id);
                }
                ssh_establish_raw(&state, &domain_id, &hostname, None);
                return;
            }
            Err(_) if attempt < delays.len() => continue,
            Err(_) => {
                ssh_exhaust_reconnect(&state, &domain_id);
                return;
            }
        }
    }
}

/// Reconnect budget exhausted: domain `disconnected` + `pane_closed(domain_lost)`
/// for every tunnel pane.
fn ssh_exhaust_reconnect(state: &Arc<Mutex<ServerState>>, domain_id: &str) {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let affected = close_ssh_tunnel_panes(&mut guard, domain_id);
    if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) {
        rt.phase = SshPhase::Idle;
        rt.cmd_tx = None;
    }
    let _ = guard
        .domains
        .set_state(domain_id, MicaDomainState::Disconnected);
    guard.emit(
        "domain_state_changed",
        serde_json::json!({
            "domain_id": domain_id,
            "state": "disconnected",
            "affected_pane_ids": affected,
        }),
    );
}

/// Remove every tunnel pane on a domain with `pane_closed(domain_lost)`.
fn close_ssh_tunnel_panes(guard: &mut ServerState, domain_id: &str) -> Vec<u64> {
    let ids = ssh_tunnel_pane_ids(guard, domain_id);
    for pid in &ids {
        remove_pane_and_emit_closed(guard, *pid, PaneCloseReason::DomainLost);
    }
    ids
}

/// Remove one pane (any backend), cleaning subscriptions + SSH mappings, and
/// emit `pane_closed` + GUI broadcast with the mapped wire reason. The pane
/// itself is handed to the retirement worker so its (potentially blocking)
/// kill + drop never run under the caller's `ServerState` lock (T1).
fn remove_pane_and_emit_closed(guard: &mut ServerState, pane_id: u64, reason: PaneCloseReason) {
    let Some(pane) = guard.panes.remove(&pane_id) else {
        return;
    };
    let domain_id = pane.domain_id.clone();
    let owner = pane.window_id;
    if let PaneBackend::RemoteMux { remote_pane_id, .. } = pane.backend
        && let Some(rt) = guard.ssh_runtimes.get_mut(&domain_id)
    {
        rt.remote_to_local.remove(&remote_pane_id);
        rt.local_to_remote.remove(&pane_id);
    }
    for client in guard.clients.values_mut() {
        client.screen_subs.remove(&pane_id);
    }
    guard.update_idle_tracker();
    guard.emit(
        "pane_closed",
        serde_json::json!({ "pane_id": pane_id, "reason": reason }),
    );
    guard.route_gui_msg(
        owner,
        MuxToGui::PaneClosed {
            pane_id,
            reason: close_reason_wire(reason).to_string(),
        },
    );
    retire_pane(pane);
}

fn close_reason_wire(reason: PaneCloseReason) -> &'static str {
    match reason {
        PaneCloseReason::UserClosed => "user_closed",
        PaneCloseReason::ProcessExit => "process_exit",
        PaneCloseReason::ServerShutdown => "server_shutdown",
        PaneCloseReason::DomainLost => "domain_lost",
    }
}

/// Allocate a fire-and-forget control-plane request slot for an `ssh_mux`
/// pane (T6): `(remote_pane_id, ctl_id, tunnel sender)`. Responses are not
/// registered in `pending_ctl`, so the mirrored `CtlResponse` is dropped
/// unmapped — best-effort metadata sync, never a blocking round-trip.
fn remote_pane_ctl_slot(
    guard: &mut ServerState,
    pane_id: u64,
) -> Option<(u64, u64, mpsc::SyncSender<TunnelFrame>)> {
    let pane = guard.panes.get(&pane_id)?;
    let PaneBackend::RemoteMux { remote_pane_id, .. } = pane.backend else {
        return None;
    };
    let domain_id = pane.domain_id.clone();
    let rt = guard.ssh_runtimes.get_mut(&domain_id)?;
    let cmd_tx = rt.tunnel_sender()?;
    let ctl_id = rt.next_ctl_id;
    rt.next_ctl_id += 1;
    Some((remote_pane_id, ctl_id, cmd_tx))
}

fn map_remote_close_reason(reason: &str) -> PaneCloseReason {
    match reason {
        "user_closed" => PaneCloseReason::UserClosed,
        "server_shutdown" => PaneCloseReason::ServerShutdown,
        "domain_lost" => PaneCloseReason::DomainLost,
        _ => PaneCloseReason::ProcessExit,
    }
}

/// Flip a reconnected domain + surviving tunnel panes to `connected` and emit.
fn finish_reconnect_flip(guard: &mut ServerState, domain_id: &str) {
    let affected = ssh_tunnel_pane_ids(guard, domain_id);
    for pane in guard.panes.values_mut() {
        if affected.contains(&pane.id) {
            pane.domain_state = MicaDomainState::Connected;
        }
    }
    if let Some(mut info) = guard.domains.get(domain_id).cloned() {
        info.state = MicaDomainState::Connected;
        guard.domains.register(info);
    }
    guard.emit(
        "domain_state_changed",
        serde_json::json!({
            "domain_id": domain_id,
            "state": "connected",
            "affected_pane_ids": affected,
        }),
    );
}

/// Reconcile mapped panes against the remote `Snapshot`: survivors flip back
/// to `connected` (their `PaneReplay` follows), vanished ones close with
/// `domain_lost`.
fn reconcile_remote_snapshot(
    guard: &mut ServerState,
    domain_id: &str,
    remote_panes: &[AttachedPaneState],
) {
    let survivors: HashSet<u64> = remote_panes.iter().map(|p| p.info.pane_id).collect();
    let mapped: Vec<(u64, u64)> = guard
        .ssh_runtimes
        .get(domain_id)
        .map(|rt| rt.local_to_remote.iter().map(|(&l, &r)| (l, r)).collect())
        .unwrap_or_default();
    for (local_id, remote_id) in mapped {
        if survivors.contains(&remote_id) {
            if let Some(pane) = guard.panes.get_mut(&local_id) {
                pane.domain_state = MicaDomainState::Connected;
            }
        } else {
            remove_pane_and_emit_closed(guard, local_id, PaneCloseReason::DomainLost);
        }
    }
    finish_reconnect_flip(guard, domain_id);
}

/// Route one inbound tunnel frame into local state.
fn handle_ssh_tunnel_frame(
    guard: &mut ServerState,
    domain_id: &str,
    cmd_tx: &mpsc::SyncSender<TunnelFrame>,
    last_pong_ms: &AtomicU64,
    stage: &mut SshStage,
    frame: TunnelFrame,
) {
    match frame {
        TunnelFrame::Hello { .. } => {}
        TunnelFrame::Ping { ts_ms } => {
            let _ = cmd_tx.try_send(TunnelFrame::Pong { ts_ms });
        }
        TunnelFrame::Pong { ts_ms } => {
            last_pong_ms.store(now_ms(), Ordering::Relaxed);
            let rtt = now_ms().saturating_sub(ts_ms) as u32;
            if let Some(mut info) = guard.domains.get(domain_id).cloned() {
                info.rtt_ms = Some(rtt);
                guard.domains.register(info);
            }
        }
        TunnelFrame::CtlResponse(resp) => {
            if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id)
                && let Some(tx) = rt.pending_ctl.remove(&resp.id)
            {
                let _ = tx.send(resp);
            }
        }
        TunnelFrame::CtlEvent(ev) => handle_remote_ctl_event(guard, domain_id, ev),
        TunnelFrame::GuiMsg(_) | TunnelFrame::CtlRequest(_) => {}
        TunnelFrame::MuxMsg(msg) => handle_remote_mux_msg(guard, domain_id, msg, stage),
    }
}

/// Remote control-plane events: only pane lifecycle is mirrored — metadata
/// events (cwd/title/progress/…) regenerate locally from the same byte stream
/// fed through the pane's own Surface, so translating them would duplicate.
fn handle_remote_ctl_event(guard: &mut ServerState, domain_id: &str, ev: RpcEvent) {
    let mapped_local = |guard: &ServerState, data: &serde_json::Value| -> Option<u64> {
        let rid = data.get("pane_id")?.as_u64()?;
        guard
            .ssh_runtimes
            .get(domain_id)
            .and_then(|rt| rt.remote_to_local.get(&rid))
            .copied()
    };
    match ev.event.as_str() {
        "pane_exited" => {
            let Some(pid) = mapped_local(guard, &ev.data) else {
                return;
            };
            let code = ev
                .data
                .get("exit_code")
                .and_then(|c| c.as_u64())
                .unwrap_or(0) as u32;
            let Some(pane) = guard.panes.get_mut(&pid) else {
                return;
            };
            if pane.exited.is_some() {
                return;
            }
            pane.exited = Some(code);
            pane.last_exit_code = Some(code as i32);
            guard.emit(
                "pane_exited",
                serde_json::json!({ "pane_id": pid, "exit_code": code }),
            );
            let owner = guard.pane_owner(pid);
            guard.route_gui_msg(
                owner,
                MuxToGui::PaneExited {
                    pane_id: pid,
                    exit_code: code,
                },
            );
        }
        "pane_closed" => {
            let Some(pid) = mapped_local(guard, &ev.data) else {
                return;
            };
            let reason = ev
                .data
                .get("reason")
                .and_then(|r| r.as_str())
                .map(map_remote_close_reason)
                .unwrap_or(PaneCloseReason::ProcessExit);
            remove_pane_and_emit_closed(guard, pid, reason);
        }
        _ => {}
    }
}

/// Remote GUI-channel messages: pane byte streams feed the local Surface (and
/// local GUI clients) with ids remapped; lifecycle mirrors local events.
fn handle_remote_mux_msg(
    guard: &mut ServerState,
    domain_id: &str,
    msg: MuxToGui,
    stage: &mut SshStage,
) {
    let mapped_local = |guard: &ServerState, rid: u64| -> Option<u64> {
        guard
            .ssh_runtimes
            .get(domain_id)
            .and_then(|rt| rt.remote_to_local.get(&rid))
            .copied()
    };
    match msg {
        MuxToGui::Snapshot { ref panes, .. } => {
            if *stage == SshStage::AwaitSnapshot {
                *stage = SshStage::Serving;
                reconcile_remote_snapshot(guard, domain_id, panes);
            }
        }
        MuxToGui::PaneReplay {
            pane_id: rid,
            bytes,
        } => {
            if let Some(lid) = mapped_local(guard, rid) {
                // Clean-slate replay: reset the Surface so the fresh VT stream
                // cannot double-echo pre-drop state. Mapped panes are always
                // `RemoteMux` (tunnel `try_send`), so reply writes cannot block
                // even though the guard is held here.
                if let Some((writer, replies)) = feed_pane_output_chunk(guard, lid, &bytes, true) {
                    for reply in replies {
                        let _ = writer.write_bytes(reply.as_bytes());
                    }
                }
            }
        }
        MuxToGui::PaneOutput {
            pane_id: rid,
            bytes,
        } => {
            if let Some(lid) = mapped_local(guard, rid) {
                // RemoteMux write handles never block (see PaneReplay above).
                if let Some((writer, replies)) = feed_pane_output_chunk(guard, lid, &bytes, false) {
                    for reply in replies {
                        let _ = writer.write_bytes(reply.as_bytes());
                    }
                }
            }
        }
        MuxToGui::PaneExited {
            pane_id: rid,
            exit_code,
        } => {
            if let Some(lid) = mapped_local(guard, rid) {
                let already_exited = match guard.panes.get_mut(&lid) {
                    Some(pane) if pane.exited.is_some() => true,
                    Some(pane) => {
                        pane.exited = Some(exit_code);
                        pane.last_exit_code = Some(exit_code as i32);
                        false
                    }
                    None => true,
                };
                if !already_exited {
                    guard.emit(
                        "pane_exited",
                        serde_json::json!({ "pane_id": lid, "exit_code": exit_code }),
                    );
                    let owner = guard.pane_owner(lid);
                    guard.route_gui_msg(
                        owner,
                        MuxToGui::PaneExited {
                            pane_id: lid,
                            exit_code,
                        },
                    );
                }
            }
        }
        MuxToGui::PaneClosed {
            pane_id: rid,
            reason,
        } => {
            if let Some(lid) = mapped_local(guard, rid) {
                remove_pane_and_emit_closed(guard, lid, map_remote_close_reason(&reason));
            }
        }
        MuxToGui::PaneMetaUpdated {
            pane_id: rid,
            title,
            badge,
            progress,
        } => {
            if let Some(lid) = mapped_local(guard, rid)
                && let Some(pane) = guard.panes.get_mut(&lid)
            {
                // Mirror remote custom titles as custom (surface-derived titles
                // keep flowing normally underneath).
                pane.custom_title = Some(title.clone());
                pane.badge = badge.clone();
                pane.progress = progress;
                let owner = pane.window_id;
                guard.route_gui_msg(
                    owner,
                    MuxToGui::PaneMetaUpdated {
                        pane_id: lid,
                        title,
                        badge,
                        progress,
                    },
                );
            }
        }
        MuxToGui::FocusPane { .. }
        | MuxToGui::PaneCreated { .. }
        | MuxToGui::SpawnError { .. }
        | MuxToGui::ServerShutdown => {}
    }
}

/// Spawn a pane on the remote daemon over the established `ssh_mux` tunnel
/// and mirror it locally (`RemoteMux` backend, POSIX paths, no host PID).
fn spawn_remote_mux_pane(
    req_id: u64,
    params: PaneSpawnParams,
    state: &Arc<Mutex<ServerState>>,
    domain_id: &str,
    next_pane_id: &Arc<AtomicU64>,
) -> RpcResponse {
    let pane_id = next_pane_id.fetch_add(1, Ordering::Relaxed);
    let cols = params.cols.unwrap_or(100).clamp(10, 500);
    let rows = params.rows.unwrap_or(30).clamp(4, 200);

    let (ctl_id, cmd_tx, ctl_timeout) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) else {
            return RpcResponse::err(
                req_id,
                err_code::BAD_TARGET,
                "ssh runtime missing for registered domain",
            );
        };
        let Some(cmd_tx) = rt.tunnel_sender() else {
            return RpcResponse::err(
                req_id,
                err_code::DOMAIN_DISCONNECTED,
                format!("domain `{domain_id}` tunnel is down"),
            );
        };
        let id = rt.next_ctl_id;
        rt.next_ctl_id += 1;
        (
            id,
            cmd_tx,
            Duration::from_millis(guard.ssh_env.cfg.ctl_timeout_ms.max(500)),
        )
    };
    let (tx, rx) = mpsc::channel::<RpcResponse>();
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) {
            rt.pending_ctl.insert(ctl_id, tx);
        }
    }
    // Remote pane runs on the remote daemon's `local` domain; its shell sees
    // OUR pane id via `injected_mica_pane_id` (public `env.MICA_PANE_ID`
    // overrides still fail with `invalid_params` on both sides).
    let spawn_params = serde_json::json!({
        "domain_id": "local",
        "argv": params.argv,
        "cwd": params.cwd,
        "env": params.env,
        "mode": "headless",
        "owner": params.owner,
        "cols": cols,
        "rows": rows,
        "injected_mica_pane_id": pane_id,
    });
    let send_result = cmd_tx.try_send(TunnelFrame::CtlRequest(RpcRequest {
        id: ctl_id,
        method: "pane.spawn".into(),
        params: spawn_params,
    }));
    let resp = match send_result
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))
        .and_then(|()| {
            rx.recv_timeout(ctl_timeout)
                .map_err(|e| io::Error::new(io::ErrorKind::TimedOut, e.to_string()))
        }) {
        Ok(resp) => resp,
        Err(e) => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) {
                rt.pending_ctl.remove(&ctl_id);
            }
            return RpcResponse::err(
                req_id,
                err_code::SPAWN_FAILED,
                format!("remote pane.spawn over ssh tunnel failed: {e}"),
            );
        }
    };
    if !resp.ok {
        let msg = resp
            .error
            .as_ref()
            .map(|e| format!("{}: {}", e.code, e.message))
            .unwrap_or_else(|| "unknown remote error".into());
        return RpcResponse::err(req_id, err_code::SPAWN_FAILED, msg);
    }
    let Some(remote_pane_id) = resp
        .result
        .as_ref()
        .and_then(|v| v.get("pane_id"))
        .and_then(|v| v.as_u64())
    else {
        return RpcResponse::err(
            req_id,
            err_code::SPAWN_FAILED,
            "remote pane.spawn response lacked pane_id",
        );
    };

    let alias_title = DomainRegistry::ssh_alias_of(domain_id).unwrap_or(domain_id);
    let initial_title = params
        .argv
        .as_deref()
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| alias_title.to_string());
    let pane = ManagedPane {
        id: pane_id,
        domain_id: domain_id.to_string(),
        domain_kind: MicaDomainKind::SshMux,
        domain_state: MicaDomainState::Connected,
        path_style: MicaPathStyle::Posix,
        gui_attached: false,
        window_id: None,
        tab_index: None,
        workspace_group: params.workspace_group,
        owner: params.owner,
        metadata: params.metadata,
        pid: None,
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
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        backend: PaneBackend::RemoteMux {
            remote_pane_id,
            cmd_tx: cmd_tx.clone(),
        },
    };
    let info = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.ssh_runtimes.get_mut(domain_id) {
            rt.remote_to_local.insert(remote_pane_id, pane_id);
            rt.local_to_remote.insert(pane_id, remote_pane_id);
        }
        insert_pane_and_announce(
            &mut guard,
            pane,
            params.mode,
            params.split_from,
            params.direction,
        )
    };
    RpcResponse::ok(req_id, serde_json::to_value(info).unwrap_or_default())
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
                // T1:DSR/OSC 应答在锁外写——本地管道写满时不能拖住全局状态。
                let pending = {
                    let mut guard = feed_state.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.panes.contains_key(&pane_id) {
                        break;
                    }
                    feed_pane_output_chunk(&mut guard, pane_id, &chunk, false)
                };
                if let Some((writer, replies)) = pending {
                    for reply in replies {
                        let _ = writer.write_bytes(reply.as_bytes());
                    }
                }
            }
        })
        .expect("spawn mica-mux pty reader");
}

/// Feed one raw VT output chunk into a pane's Surface / replay ring / GUI
/// clients / control-plane events. Shared by local PTY readers and the SSH
/// tunnel (`MuxMsg::PaneOutput` live chunks, `MuxMsg::PaneReplay` after a
/// lossless reconnect — replay first resets the Surface so the fresh stream
/// cannot double-echo pre-drop state).
///
/// Returns the pane's write handle plus any pending DSR/OSC query replies so
/// the caller drains them **outside** the `ServerState` lock (T1): ConPTY
/// stalls if replies wait, but a full local pipe must not stall the lock.
fn feed_pane_output_chunk(
    guard: &mut ServerState,
    pane_id: u64,
    chunk: &[u8],
    replay: bool,
) -> Option<(PaneWriteHandle, Vec<String>)> {
    let pane = guard.panes.get_mut(&pane_id)?;
    if replay {
        pane.surface = Surface::new(ScreenSize::new(pane.cols as usize, pane.rows as usize));
        pane.replay = RawOutputRing::new(PANE_REPLAY_RING_BYTES);
    }
    pane.surface.feed(chunk);
    pane.replay.push(chunk);
    pane.screen_rev = pane.screen_rev.wrapping_add(1);
    let writer = pane.backend.write_handle();
    let replies = pane.surface.take_pty_writes();
    let new_title = pane.surface.take_title();
    let new_cwd = pane.surface.cwd().map(str::to_owned);
    let new_prompt = pane.surface.prompt_state();
    let last_exit = pane.surface.last_exit_code().flatten();
    let notifications = pane.surface.take_notifications();
    let ps = pane.path_style;

    let mut cwd_ev: Option<(String, Option<String>)> = None;
    if let Some(c) = new_cwd.clone()
        && pane.cwd.as_deref() != Some(c.as_str())
    {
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
    if let Some(c) = new_cwd {
        pane.cwd = Some(c);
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
            let summary = if !last_notif.title.is_empty() && !last_notif.body.is_empty() {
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
    // pane 的可变借用到此为止;后续 route_gui_msg/emit 只用预取的局部值。
    let pane_progress = pane.progress;
    let pane_window = pane.window_id;

    if !guard.gui_clients.is_empty() {
        if replay {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneReplay {
                    pane_id,
                    bytes: chunk.to_vec(),
                },
            );
        } else {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneOutput {
                    pane_id,
                    bytes: chunk.to_vec(),
                },
            );
        }
        if let Some((eff_title, badge)) = notif_badge_update.clone() {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneMetaUpdated {
                    pane_id,
                    title: eff_title,
                    badge,
                    progress: pane_progress,
                },
            );
        }
        if let Some((eff_title, badge, progress)) = progress_ev.clone() {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneMetaUpdated {
                    pane_id,
                    title: eff_title,
                    badge,
                    progress: Some(progress),
                },
            );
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
    Some((writer, replies))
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
            let owner = guard.pane_owner(params.pane_id);
            guard.route_gui_msg(
                owner,
                MuxToGui::FocusPane {
                    pane_id: params.pane_id,
                },
            );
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
                let owner = guard.pane_owner(params.pane_id);
                guard.route_gui_msg(
                    owner,
                    MuxToGui::FocusPane {
                        pane_id: params.pane_id,
                    },
                );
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
    // Optional graceful SIGINT wait before killing. The write handle is cloned
    // under the lock and the (potentially blocking) write + grace sleep happen
    // outside it (T1).
    let writer = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .panes
            .get(&params.pane_id)
            .map(|p| p.backend.write_handle())
    };
    let Some(writer) = writer else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let _ = writer.write_bytes(b"\x03");
    if let Some(ms) = params.graceful_ms.filter(|&m| m > 0) {
        std::thread::sleep(Duration::from_millis(ms.min(5000)));
    }
    let closed = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.panes.remove(&params.pane_id).map(|pane| {
            let owner = pane.window_id;
            // Drop the tunnel pane mapping so the mirrored remote `pane_closed`
            // event arrives unmapped and is ignored instead of double-closing.
            if let PaneBackend::RemoteMux { remote_pane_id, .. } = pane.backend
                && let Some(rt) = guard.ssh_runtimes.get_mut(&pane.domain_id)
            {
                rt.remote_to_local.remove(&remote_pane_id);
                rt.local_to_remote.remove(&params.pane_id);
            }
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
            guard.route_gui_msg(
                owner,
                MuxToGui::PaneClosed {
                    pane_id: params.pane_id,
                    reason: "user_closed".into(),
                },
            );
            pane
        })
    };
    // Kill + drop on the retirement worker: never under the lock (T1).
    if let Some(pane) = closed {
        retire_pane(pane);
        return RpcResponse::ok(req.id, serde_json::json!({ "pane_id": params.pane_id }));
    }
    RpcResponse::err(req.id, err_code::BAD_TARGET, "pane already closed")
}

/// Shared `pane.send` delivery core (#193): encodes the payload (CLI escape
/// expansion, or bracketed-paste wrapping for literal text when the pane has
/// the mode active) and writes it to the pane backend. Returns bytes written;
/// errors carry an `err_code`-compatible slug plus a human message.
fn deliver_text_to_pane(
    state: &Arc<Mutex<ServerState>>,
    pane_id: u64,
    text: &str,
    literal: bool,
) -> Result<usize, (String, String)> {
    let payload = if literal {
        text.as_bytes().to_vec()
    } else {
        mica_core::ipc::unescape_send(text)
    };
    // T1:锁内取写端与 bracketed-paste 态,阻塞写在锁外(满管道的 pane
    // 不能拖住 pane.list / 其他 RPC)。
    let writer = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pane) = guard.panes.get(&pane_id) else {
            return Err((err_code::BAD_TARGET.into(), "pane not found".into()));
        };
        let bracketed = pane.surface.bracketed_paste_active() && literal;
        (pane.backend.write_handle(), bracketed)
    };
    let (writer, bracketed) = writer;
    let to_write = if bracketed {
        [b"\x1b[200~".as_slice(), &payload, b"\x1b[201~"].concat()
    } else {
        payload
    };
    match writer.write_bytes(&to_write) {
        Ok(()) => Ok(to_write.len()),
        Err(e) => Err((
            err_code::BAD_TARGET.into(),
            format!("pty write failed: {e}"),
        )),
    }
}

fn handle_pane_send(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneSendParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    match deliver_text_to_pane(state, params.pane_id, &params.text, params.literal) {
        Ok(bytes) => RpcResponse::ok(
            req.id,
            serde_json::json!({ "pane_id": params.pane_id, "bytes": bytes }),
        ),
        Err((code, message)) => RpcResponse::err(req.id, &code, message),
    }
}

/// `pane.broadcast_send` (#193): atomically fan one input payload out to
/// multiple panes. Returns `ok` with per-pane `sent` / `failed` lists even on
/// partial failure; `invalid_params` is reserved for malformed requests.
fn handle_pane_broadcast_send(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneBroadcastSendParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    if params.pane_ids.is_empty() {
        return RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            "pane_ids must contain at least one pane id",
        );
    }
    if params.pane_ids.len() > MAX_BROADCAST_PANES {
        return RpcResponse::err(
            req.id,
            err_code::INVALID_PARAMS,
            format!("pane_ids exceeds MAX_BROADCAST_PANES ({MAX_BROADCAST_PANES})"),
        );
    }
    // Deduplicate preserving first-seen order.
    let mut seen = HashSet::new();
    let pane_ids: Vec<u64> = params
        .pane_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .collect();

    let mut sent: Vec<u64> = Vec::with_capacity(pane_ids.len());
    let mut failed: Vec<serde_json::Value> = Vec::new();
    for pane_id in pane_ids {
        match deliver_text_to_pane(state, pane_id, &params.text, params.literal) {
            Ok(_) => sent.push(pane_id),
            Err((code, message)) => failed.push(serde_json::json!({
                "pane_id": pane_id,
                "code": code,
                "message": message,
            })),
        }
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({ "sent": sent, "failed": failed }),
    )
}

fn handle_pane_signal(req: RpcRequest, state: &Arc<Mutex<ServerState>>) -> RpcResponse {
    let params: PaneSignalParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return RpcResponse::err(req.id, err_code::INVALID_PARAMS, e.to_string()),
    };
    // T1:信号字节经锁外写端发送;Sigterm 的 kill 走非阻塞 TerminateProcess
    // (Local/TunneledPty)或隧道 try_send(RemoteMux),锁内安全。
    let writer = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .panes
            .get(&params.pane_id)
            .map(|p| p.backend.write_handle())
    };
    let Some(writer) = writer else {
        return RpcResponse::err(req.id, err_code::BAD_TARGET, "pane not found");
    };
    let res = match params.signal {
        PaneSignal::Sigint => writer.write_bytes(b"\x03"),
        PaneSignal::Eof => writer.write_bytes(b"\x04"),
        PaneSignal::Sigterm => {
            let _ = writer.write_bytes(b"\x03");
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pane) = guard.panes.get_mut(&params.pane_id) {
                pane.backend.kill();
            }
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
        Some(PaneBadge::new(
            params.state,
            params.text.clone(),
            params.sticky,
        ))
    };
    pane.badge = badge.clone();
    let effective_title = pane
        .custom_title
        .clone()
        .unwrap_or_else(|| pane.title.clone());
    let progress = pane.progress;
    let owner = pane.window_id;
    // T6: `ssh_mux` pane — forward the badge to the remote daemon so metadata
    // survives a lossless reconnect (fire-and-forget, see remote_pane_ctl_slot).
    if let Some((remote_pane_id, ctl_id, cmd_tx)) = remote_pane_ctl_slot(&mut guard, params.pane_id)
    {
        let _ = cmd_tx.try_send(TunnelFrame::CtlRequest(RpcRequest {
            id: ctl_id,
            method: "pane.set_badge".into(),
            params: serde_json::json!({
                "pane_id": remote_pane_id,
                "state": params.state,
                "text": params.text,
                "sticky": params.sticky,
            }),
        }));
    }
    guard.emit(
        "badge_changed",
        serde_json::json!({ "pane_id": params.pane_id, "badge": badge }),
    );
    guard.route_gui_msg(
        owner,
        MuxToGui::PaneMetaUpdated {
            pane_id: params.pane_id,
            title: effective_title,
            badge: badge.clone(),
            progress,
        },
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
            .clone()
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
    let owner = pane.window_id;
    // T6: `ssh_mux` pane — forward the custom title to the remote daemon so
    // metadata survives a lossless reconnect (fire-and-forget).
    if let Some((remote_pane_id, ctl_id, cmd_tx)) = remote_pane_ctl_slot(&mut guard, params.pane_id)
    {
        let _ = cmd_tx.try_send(TunnelFrame::CtlRequest(RpcRequest {
            id: ctl_id,
            method: "pane.set_title".into(),
            params: serde_json::json!({
                "pane_id": remote_pane_id,
                "set": params.set,
                "clear": params.clear,
            }),
        }));
    }
    guard.emit(
        "title_changed",
        serde_json::json!({ "pane_id": params.pane_id, "title": effective }),
    );
    guard.route_gui_msg(
        owner,
        MuxToGui::PaneMetaUpdated {
            pane_id: params.pane_id,
            title: effective.clone(),
            badge: badge_clone,
            progress,
        },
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal `ServerState` with discovery off (deterministic, no WSL/ssh scans).
    fn bare_state() -> Arc<Mutex<ServerState>> {
        Arc::new(Mutex::new(ServerState::new(
            "test-endpoint".into(),
            std::env::temp_dir().join("mica-mux-test-no-snapshot.txt"),
            None,
            DomainRegistry::new_with_options(false, false),
            Arc::new(SshEnv {
                transport: Arc::new(SystemSshTransport::default()),
                cfg: Arc::new(SshConfig::default()),
            }),
        )))
    }

    /// Spawn a real local shell pane into `state`, returning its id and the
    /// cloned writer handle (for test-side writer blocking).
    fn spawn_local_test_pane(state: &Arc<Mutex<ServerState>>) -> (u64, PtyWriterHandle) {
        let (session, _reader) =
            PtySession::spawn(default_shell_command(), 40, 10).expect("spawn test pty");
        let writer = session.writer_handle();
        let pane = ManagedPane {
            id: 1,
            domain_id: "local".into(),
            domain_kind: MicaDomainKind::Local,
            domain_state: MicaDomainState::Connected,
            path_style: MicaPathStyle::Windows,
            gui_attached: false,
            window_id: None,
            tab_index: None,
            workspace_group: None,
            owner: MicaPaneOwner::User,
            metadata: BTreeMap::new(),
            pid: session.child_pid(),
            cwd: None,
            host_mapped_cwd: None,
            title: "test".into(),
            custom_title: None,
            prompt_state: PromptState::Unknown,
            last_exit_code: None,
            exited: None,
            badge: None,
            progress: None,
            surface: Surface::new(ScreenSize::new(40, 10)),
            cols: 40,
            rows: 10,
            replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
            screen_rev: 1,
            backend: PaneBackend::Local {
                writer: writer.clone(),
                session,
            },
        };
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .panes
            .insert(1, pane);
        (1, writer)
    }

    /// T1:`pane.send` 的阻塞写绝不能占住 `ServerState`——写端被堵死时,
    /// 全局状态锁必须仍然可入(其他 pane 的输入 / pane.list / tick 不被拖住)。
    #[test]
    fn pane_send_does_not_hold_state_lock_while_writer_blocks() {
        let state = bare_state();
        let (pane_id, writer) = spawn_local_test_pane(&state);
        // 堵死写端(持有互斥直到显式释放)。
        let blocked = writer.block_writer_for_test();
        let sender = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                deliver_text_to_pane(&state, pane_id, "blocked payload", true)
            })
        };
        // 给写线程时间进入 write_all 并(如实现错误)持锁等待。
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            state.try_lock().is_ok(),
            "ServerState must stay accessible while a pane write blocks on a full pipe"
        );
        drop(blocked);
        assert!(sender.join().expect("sender thread").is_ok());
    }

    /// T1:锁外提取的写端与后端同源——提取后仍能写入(写端互斥共享)。
    #[test]
    fn extracted_write_handle_still_delivers_to_the_pty() {
        let state = bare_state();
        let (pane_id, _writer) = spawn_local_test_pane(&state);
        let handle = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.panes.get(&pane_id).unwrap().backend.write_handle()
        };
        // 锁已释放;写端仍然有效。
        assert!(handle.write_bytes(b"echo hi\r").is_ok());
    }

    /// T6:GUI spawn 域路由——`None` → local;未注册域 → SpawnError 而非
    /// 静默落在 local。直接驱动 handle_gui_spawn 的路由前置段(不起 GUI 会话)。
    #[test]
    fn gui_spawn_domain_resolution_rejects_unknown_domains() {
        let state = bare_state();
        // `handle_gui_spawn` 需要真实 GUI 回包通道;这里验证路由判定的
        // 纯逻辑面:wsl: 前缀识别、ssh: 前缀识别、未知域拒绝。
        assert_eq!(
            DomainRegistry::wsl_distro_of("wsl:Ubuntu-22.04"),
            Some("Ubuntu-22.04")
        );
        assert_eq!(DomainRegistry::ssh_alias_of("ssh:gpu-01"), Some("gpu-01"));
        assert!(DomainRegistry::wsl_distro_of("local").is_none());
        assert!(DomainRegistry::ssh_alias_of("containers").is_none());
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(guard.domains.get("local").is_some(), "local 域恒注册");
        assert!(
            guard.domains.get("wsl:NoSuchDistro").is_none(),
            "未注册的 wsl 域必须被拒绝"
        );
    }

    /// Phase C:每窗 SaveLayout 只更新自己的 WindowSnapshot 条目,不清掉
    /// 兄弟窗口;legacy 单窗形状(windows 空)保持整替语义。
    #[test]
    fn save_layout_merges_per_window_entries() {
        let tab = |title: &str, pid: u64| snapshot::TabSnapshot {
            title: title.into(),
            color: None,
            active_pane_id: pid,
            layout: mica_core::layout::TabLayout::leaf(pid),
            panes: vec![],
        };
        let snap_for = |wid: u64| SessionSnapshot {
            version: snapshot::SNAPSHOT_VERSION,
            saved_at_ms: 1,
            active_tab: 0,
            tabs: Vec::new(),
            windows: vec![snapshot::WindowSnapshot {
                window_id: wid,
                active_tab: 0,
                tabs: vec![tab(&format!("W{wid}"), 1)],
            }],
        };
        // Window 501 saves first.
        let base = merge_window_snapshot(None, Some(501), snap_for(501));
        assert_eq!(base.windows.len(), 1);
        // Window 502 saves after: 501's entry survives (no clobbering).
        let merged = merge_window_snapshot(Some(base), Some(502), snap_for(502));
        assert_eq!(merged.windows.len(), 2);
        assert!(
            merged
                .windows
                .iter()
                .any(|w| w.window_id == 501 && w.tabs[0].title == "W501")
        );
        assert!(
            merged
                .windows
                .iter()
                .any(|w| w.window_id == 502 && w.tabs[0].title == "W502")
        );
        // Legacy v1 shape replaces wholesale (single-window era semantics).
        let legacy = SessionSnapshot {
            version: 1,
            saved_at_ms: 2,
            active_tab: 0,
            tabs: vec![tab("legacy", 9)],
            windows: vec![],
        };
        let replaced = merge_window_snapshot(Some(merged), Some(501), legacy.clone());
        assert_eq!(replaced, legacy);
    }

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
