//! Cross-platform `mica-mux` v2 control-plane server (#194 / #209).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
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
    AttachedPaneState, GUI_CHANNEL_VERSION, GuiSpawnRequest, GuiToMux, MuxToGui,
    PANE_REPLAY_RING_BYTES, RawOutputRing, proto_supports_seq, read_gui_to_mux,
    strip_seq_for_legacy_client, write_mux_to_gui,
};
use crate::protocol::{
    DomainReconnectParams, EVENT_RING_CAPACITY, EventsSubscribeParams, HelloParams,
    MAX_BROADCAST_PANES, MicaDomainCapabilities, MicaDomainInfo, MicaDomainKind, MicaDomainState,
    MicaPaneInfo, MicaPaneOwner, MicaPathStyle, MicaProgressKind, MicaProgressState,
    MicaScreenFrame, PROTOCOL_VERSION, PaneBroadcastSendParams, PaneCloseParams, PaneCloseReason,
    PaneFocusParams, PaneListParams, PaneReadParams, PaneSendParams, PaneSignal, PaneSignalParams,
    PaneSpawnParams, RpcEvent, RpcRequest, RpcResponse, SetBadgeParams, SetMetadataParams,
    SetTitleParams, ShutdownParams, SpawnMode, SubscribeScreenParams, UnsubscribeScreenParams,
    err_code, now_ms,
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
    /// F5-01: how long an exited pane may linger unclaimed before the GC
    /// removes it from the map and frees its Surface / replay ring / PTY
    /// handle (default 30s). Panes still owned by a connected GUI window are
    /// left for the GUI to close explicitly.
    pub exited_pane_gc: Duration,
    /// F5-06/L4: enforce the session-token handshake (a `hello` without the
    /// daemon's token is rejected, and non-hello RPCs from unauthorized
    /// clients are refused). Default = lenient framework: a supplied but
    /// wrong token is always rejected, a missing token still accepted.
    /// Enforcement is opt-in: `MICA_MUX_AUTH=enforced` in the daemon's
    /// environment (see [`crate::auth::auth_enforced_from_env`]) or an
    /// explicit `true` here. Existing token-less clients keep working under
    /// the default.
    pub auth_enforced: bool,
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
            .field("exited_pane_gc", &self.exited_pane_gc)
            .field("auth_enforced", &self.auth_enforced)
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
            exited_pane_gc: Duration::from_secs(30),
            // L4: the shipped daemon binary builds its config from
            // `MuxConfig::default()` — this is the production switch for
            // `MICA_MUX_AUTH=enforced` (default stays lenient).
            auth_enforced: crate::auth::auth_enforced_from_env(),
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

    /// L6/F5-13: host-side child PID for the orphan registry. Tunneled PTY
    /// panes (WSL / `ssh_raw`) run a **host-side relay** (`wsl.exe` /
    /// `ssh -tt`) that would survive a daemon crash — it belongs in the
    /// registry exactly like a local shell. Unlike [`PaneBackend::child_pid`]
    /// (pane-info exposure, where WSL panes must not leak a host PID), this
    /// is crash-cleanup bookkeeping only and never reaches `MicaPaneInfo`.
    /// `RemoteMux` panes have no local child at all.
    fn orphan_child_pid(&self) -> Option<u32> {
        match self {
            PaneBackend::Local { session, .. } | PaneBackend::TunneledPty { session, .. } => {
                session.child_pid()
            }
            PaneBackend::RemoteMux { .. } => None,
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
                    // F5-13/L6: the orphan registration outlives the pane — drop
                    // the record once the child was killed so a clean pane
                    // lifecycle never leaves registry entries behind. Uses the
                    // registry identity (`orphan_child_pid`, includes WSL/ssh
                    // relays), not the info-exposure `child_pid`.
                    if let Some(child_pid) = pane.backend.orphan_child_pid() {
                        crate::orphan::remove_child(child_pid);
                    }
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
    /// F5-01: when the exit was observed; drives the delayed dead-pane GC.
    exited_at: Option<Instant>,
    /// F5-11: last pane the user focused in a GUI window (the daemon learns
    /// focus from `GuiToMux::ClearAttention`, which GUI sends on focus).
    is_focused: bool,
    badge: Option<PaneBadge>,
    progress: Option<MicaProgressState>,
    surface: Surface,
    cols: u16,
    rows: u16,
    replay: RawOutputRing,
    screen_rev: u64,
    /// F11-01: per-pane monotone sequence stamp for `PaneOutput` /
    /// `PaneReplay` frames (bumped on every emission). The app detects a
    /// skipped value as a dropped frame (daemon-side queue overflow) and
    /// triggers its ring-replay resync.
    out_seq: u64,
    backend: PaneBackend,
}

/// L5/F11-01: GUI-channel drop accounting. Every `try_send` failure into a
/// GUI client's outbound queue is counted; pane-scoped *output stream* drops
/// additionally record the pane as desynced (the app cannot have those bytes
/// until the next attach / transfer ring-replay covers them — the app's own
/// seq-gap detection triggers that replay). Bookkeeping only: never blocks,
/// the lock is touched on the rare failure path.
#[derive(Default)]
struct GuiDropStats {
    dropped: u64,
    desynced: BTreeSet<u64>,
}

impl GuiDropStats {
    fn note_drop(&mut self, pane: Option<u64>) {
        self.dropped += 1;
        if self.dropped == 1 || self.dropped.is_multiple_of(4096) {
            eprintln!(
                "[mica-mux] gui channel saturated: {} outbound frame(s) dropped so far (pane-scoped drops are desynced until the next ring replay)",
                self.dropped
            );
        }
        if let Some(pane_id) = pane {
            self.desynced.insert(pane_id);
        }
    }

    fn note_replayed(&mut self, pane_id: u64) {
        self.desynced.remove(&pane_id);
    }
}

/// Which pane a GUI-channel frame belongs to (`None` = global / lifecycle).
fn gui_msg_pane_of(msg: &MuxToGui) -> Option<u64> {
    match msg {
        MuxToGui::PaneOutput { pane_id, .. }
        | MuxToGui::PaneReplay { pane_id, .. }
        | MuxToGui::PaneExited { pane_id, .. }
        | MuxToGui::PaneClosed { pane_id, .. }
        | MuxToGui::PaneMetaUpdated { pane_id, .. }
        | MuxToGui::FocusPane { pane_id } => Some(*pane_id),
        MuxToGui::Snapshot { .. }
        | MuxToGui::PaneCreated { .. }
        | MuxToGui::SpawnError { .. }
        | MuxToGui::ServerShutdown => None,
    }
}

/// True for frames whose loss leaves a visible hole in a pane's byte stream
/// (the app's seq-gap detector can resync exactly these).
fn gui_msg_is_output_stream(msg: &MuxToGui) -> bool {
    matches!(
        msg,
        MuxToGui::PaneOutput { .. } | MuxToGui::PaneReplay { .. }
    )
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
            // F5-11: no process-enumeration source exists inside mica-mux
            // (no Toolhelp feature); the GUI tracks its own foreground child.
            // Populating this needs a GUI-side report → F11 coordination.
            foreground_process: None,
            cwd: self.cwd.clone(),
            host_mapped_cwd: self.host_mapped_cwd.clone(),
            title: self
                .custom_title
                .clone()
                .unwrap_or_else(|| self.title.clone()),
            // F5-11: real focus signal (GuiToMux::ClearAttention arrives when
            // the user focuses a pane in the GUI); the focused pane is also
            // reported as the active one. No GUI focus source yet → false.
            is_active: self.is_focused,
            is_focused: self.is_focused,
            // F5-11: no quick-terminal provenance reaches the daemon today
            // (GUI-side field, F11 coordination); stays honestly `false`.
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
    /// F5-06: hello presented the daemon's session token (or none was needed).
    authorized: bool,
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
    /// 8.6 residual #1: seq-capability handshake negotiated by this
    /// connection's `Hello.proto`. `>= GUI_CHANNEL_VERSION` clients receive
    /// the v2 seq tags; older binaries (`0`) get every output/replay frame
    /// rewritten to the legacy plain tags (`strip_seq_for_legacy_client`)
    /// while the daemon-side per-pane counters keep advancing unchanged.
    proto: u32,
    tx: mpsc::SyncSender<MuxToGui>,
}

/// 8.6 residual #1: encode `msg` in the dialect `proto` negotiated.
/// Seq-capable clients get the frame verbatim; legacy clients get the
/// seq-stripped view (legacy wire tags). All seq-bearing sends funnel
/// through this: [`ServerState::gui_send`] and the hello attach-replay
/// injection.
fn frame_for_client_proto(msg: &MuxToGui, proto: u32) -> MuxToGui {
    if proto_supports_seq(proto) {
        msg.clone()
    } else {
        strip_seq_for_legacy_client(msg)
    }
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
    /// F5-03: server-side window-id allocator for arbitrating client-declared
    /// GUI window ids (per-process counters collide across GUI processes).
    next_window_id: u64,
    /// F5-11: pane the user last focused in a GUI window (`ClearAttention`).
    focused_pane: Option<u64>,
    /// F5-06: session token clients must present (None = framework inert).
    auth_token: Option<String>,
    /// F5-06: reject tokenless hellos + unauthorized RPCs when `true`.
    auth_enforced: bool,
    /// SSH transport + tuning shared with tunnel session threads.
    ssh_env: Arc<SshEnv>,
    /// Live per-domain tunnel state (`ssh:<alias>` → runtime).
    ssh_runtimes: HashMap<String, SshRuntime>,
    /// L5/F11-01: outbound GUI-channel drop accounting (interior mutability
    /// so `&self` routers can record failures).
    gui_drops: Mutex<GuiDropStats>,
}

/// Window ids at/after this base belong to synthetic SSH-tunnel windows
/// (`0x5353_4857_0000_0000 + generation`, never a real GUI window).
const SYNTHETIC_GUI_WINDOW_BASE: u64 = 0x5353_4857_0000_0000;

impl ServerState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctl_endpoint: String,
        snapshot_path: PathBuf,
        gui_launcher: Option<GuiLauncher>,
        domains: DomainRegistry,
        ssh_env: Arc<SshEnv>,
        auth_token: Option<String>,
        auth_enforced: bool,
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
            next_window_id: 1,
            focused_pane: None,
            auth_token,
            auth_enforced,
            ssh_env,
            ssh_runtimes: HashMap::new(),
            gui_drops: Mutex::new(GuiDropStats::default()),
        }
    }

    fn ssh_runtime_mut(&mut self, domain_id: &str) -> &mut SshRuntime {
        self.ssh_runtimes
            .entry(domain_id.to_string())
            .or_insert_with(SshRuntime::new)
    }

    /// L5: queue one frame to one GUI client, accounting drops. `try_send`
    /// never blocks, so this is safe under the state lock; a failed pane
    /// output stream marks the pane desynced (the app's seq-gap detection
    /// will request the ring-replay resync).
    fn gui_send(&self, gui: &GuiClientState, msg: &MuxToGui) -> bool {
        // 8.6 residual #1: encode in the client's negotiated dialect —
        // seq-capable clients get the stamped frame, legacy clients the
        // seq-stripped view (the pane counters are unaffected).
        let frame = frame_for_client_proto(msg, gui.proto);
        if gui.tx.try_send(frame).is_ok() {
            if gui_msg_is_output_stream(msg)
                && let MuxToGui::PaneReplay { pane_id, .. } = msg
            {
                // A delivered replay is the resync itself: clear the mark.
                self.note_pane_replayed(*pane_id);
            }
            return true;
        }
        let pane = gui_msg_pane_of(msg).filter(|_| gui_msg_is_output_stream(msg));
        self.note_gui_output_drop(pane);
        false
    }

    fn note_gui_output_drop(&self, pane: Option<u64>) {
        let mut stats = self.gui_drops.lock().unwrap_or_else(|e| e.into_inner());
        stats.note_drop(pane);
    }

    fn note_pane_replayed(&self, pane_id: u64) {
        let mut stats = self.gui_drops.lock().unwrap_or_else(|e| e.into_inner());
        stats.note_replayed(pane_id);
    }

    fn broadcast_gui(&self, msg: MuxToGui) {
        for gui in self.gui_clients.values() {
            self.gui_send(gui, &msg);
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
            self.gui_send(gui, &msg);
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
                // F5-10(a): a `create_window=true` attach (claim=false) must
                // not take over unowned panes — it used to via the
                // `window_count <= 1` arm, then received an *empty* Snapshot,
                // leaving the claimed panes routed to a window that would
                // never display them.
                if claim {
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

    /// F5-03: arbitrate a client-declared GUI window id. The request is
    /// honored when free; collisions (two GUI processes count from 1 each),
    /// `0`, and the synthetic SSH window range get a server-allocated unique
    /// id — the actual id is reported to the client via `Snapshot.window_id`
    /// (client-side adoption tracked with the GUI workstream).
    fn allocate_gui_window_id(&mut self, requested: u64) -> u64 {
        let in_use = |wid: u64, this: &Self| this.gui_clients.values().any(|g| g.window_id == wid);
        if requested != 0 && requested < SYNTHETIC_GUI_WINDOW_BASE && !in_use(requested, self) {
            // Keep the allocator ahead of legitimately requested small ids.
            self.next_window_id = self.next_window_id.max(requested + 1);
            return requested;
        }
        let mut cand = self.next_window_id.clamp(1, SYNTHETIC_GUI_WINDOW_BASE - 1);
        while in_use(cand, self) {
            cand = (cand + 1).clamp(1, SYNTHETIC_GUI_WINDOW_BASE - 1);
        }
        self.next_window_id = cand.saturating_add(1);
        cand
    }

    /// F5-11: record the pane the user focused (single keyboard → the latest
    /// focused pane wins) and clear the flag on every other pane.
    fn set_focused_pane(&mut self, pane_id: u64) {
        self.focused_pane = Some(pane_id);
        for pane in self.panes.values_mut() {
            pane.is_focused = pane.id == pane_id;
        }
    }

    /// F5-11: drop a stale focus pointer when the focused pane is removed.
    fn clear_focus_if_pane(&mut self, pane_id: u64) {
        if self.focused_pane == Some(pane_id) {
            self.focused_pane = None;
            for pane in self.panes.values_mut() {
                pane.is_focused = false;
            }
        }
    }

    /// F5-06: token contract for a hello (shared by ctl + GUI channels).
    /// `None` server token → framework inert. A supplied-but-wrong token is
    /// always rejected; a missing token only in the default lenient mode.
    fn gui_hello_authorized(&self, token: Option<&str>) -> bool {
        match (&self.auth_token, token) {
            (None, _) => true,
            (Some(_), None) => !self.auth_enforced,
            (Some(expected), Some(provided)) => crate::auth::token_matches(expected, provided),
        }
    }

    /// Live (not yet exited) pane count — dead panes must not keep the daemon
    /// alive (F5-01 zero-pane auto-exit semantics).
    fn live_pane_count(&self) -> usize {
        self.panes.values().filter(|p| p.exited.is_none()).count()
    }

    fn update_idle_tracker(&mut self) {
        // F5-01: only live panes count. Exited panes used to keep the map
        // non-empty forever, so the 30s zero-pane graceful auto-exit could
        // never fire after shells exited on their own.
        if self.live_pane_count() == 0 {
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
    // F5-13: sweep PTY children orphaned by a previous daemon instance before
    // accepting work (identity-verified kills only; records of live owners —
    // including a concurrently running mica app — are never touched).
    crate::orphan::sweep_dead_owners();
    let stop = Arc::new(AtomicBool::new(false));
    let gui_ep = config
        .gui_endpoint
        .unwrap_or_else(|| crate::endpoint::gui_endpoint_for(&config.endpoint));
    let snapshot_path = config
        .snapshot_path
        .unwrap_or_else(snapshot::default_snapshot_path);
    // F5-06/L4: the token is generated + persisted **after** both listeners
    // are bound. Writing it before `bind` let a second daemon whose `bind`
    // failed (one already running) silently overwrite the running daemon's
    // token file — enforced-mode clients would then read the wrong token and
    // be rejected until restart. Bind failure aborts before any token write,
    // so the file always belongs to the daemon that actually owns the
    // endpoint. Residual window: a client connecting in the microseconds
    // between `bind` and the token write reads the previous session's stale
    // token and is rejected once (wrong-supplied-token always rejects);
    // retrying attach recovers.
    let mut listener = transport::bind(&config.endpoint, Arc::clone(&stop))?;
    let mut gui_listener = transport::bind(&gui_ep, Arc::clone(&stop))?;
    let auth_token = crate::auth::write_session_token(&config.endpoint).ok();
    // 8.6 residual #2: clients key their token lookup on the endpoint they
    // actually connect to, and the GUI endpoint is a different string than
    // the control endpoint — mirror the same token under the GUI endpoint's
    // file so `GuiClient::connect` finds it (until now GUI hellos silently
    // attached no token, which only worked because the lenient default
    // accepts tokenless hellos; enforced mode would reject every GUI client
    // forever). Failure is fatal in enforced mode, a warning otherwise
    // (lenient token-less hellos keep working).
    if let Some(tok) = &auth_token
        && crate::auth::persist_session_token(&gui_ep, tok).is_err()
    {
        if config.auth_enforced {
            return Err(std::io::Error::other(
                "auth enforced but the GUI-channel session token could not be persisted",
            ));
        }
        eprintln!(
            "[mica-mux] GUI-channel session token could not be persisted; GUI hellos run tokenless"
        );
    }
    if auth_token.is_none() {
        // L4 自审 P3 收口:enforced 模式下 token 持久化失败必须 fail-closed
        // ——静默降级为无鉴权(fail-open)与 enforced 语义矛盾。
        if crate::auth::auth_enforced_from_env() {
            return Err(std::io::Error::other(
                "MICA_MUX_AUTH=enforced but the session token could not be persisted",
            ));
        }
        eprintln!("[mica-mux] session token could not be persisted; running without token auth");
    }
    // L7/F6-03: WSL discovery + per-distro remote-mux probing runs on a
    // background thread and registers results as they land. It used to run
    // here, before the accept threads — a cold start could block the whole
    // daemon for ~6s (2 × `wsl.exe` timeout), blowing the GUI attach's 3s
    // Snapshot budget. SSH-host discovery stays synchronous: it is pure
    // config-file parsing with no subprocess.
    let mut domains = DomainRegistry::new_with_options(false, config.discover_ssh);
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
        auth_token,
        config.auth_enforced,
    )));
    let next_pane_id = Arc::new(AtomicU64::new(1));
    let next_client_id = Arc::new(AtomicU64::new(1));
    let next_gui_id = Arc::new(AtomicU64::new(1));

    // L7/F6-03: accept threads are already runnable — WSL domains appear in
    // `domain.list` once the background discovery lands (pane spawns naming a
    // not-yet-registered `wsl:` domain fail with `domain_unsupported` until
    // then; `domain.reconnect` also re-probes on demand).
    if config.discover_wsl {
        spawn_wsl_discovery(
            Arc::clone(&state),
            Arc::clone(&stop),
            wsl::discover_wsl_distros_probed,
        );
    }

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
    let exited_pane_gc = config.exited_pane_gc;
    let ticker_thread = std::thread::Builder::new()
        .name("mica-mux-ticker".into())
        .spawn(move || {
            while !tick_stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(50));
                tick_once(&tick_state, &tick_stop, idle_grace, exited_pane_gc);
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

/// L7/F6-03: run WSL distro discovery + remote-mux probes on a background
/// thread and register the results into the live registry as they land.
/// `discover` is injectable so tests never invoke the real `wsl.exe`.
fn spawn_wsl_discovery(
    state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    discover: impl FnOnce() -> Vec<(String, bool)> + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("mica-mux-wsl-discover".into())
        .spawn(move || {
            // Bounded: one `wsl -l -q` + one parallel probe round (≤2×3s).
            let found = discover();
            if stop.load(Ordering::Acquire) {
                return;
            }
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            register_discovered_wsl_domains(&mut guard, found);
        });
}

/// Register freshly discovered `wsl:<distro>` domains and announce each one,
/// mirroring the per-domain event shape of `domain.reconnect`.
fn register_discovered_wsl_domains(guard: &mut ServerState, found: Vec<(String, bool)>) {
    for (distro, has_remote_mux) in found {
        let info = crate::domain::wsl_distro_domain_info(&distro, has_remote_mux);
        if guard.domains.get(&info.domain_id).is_some() {
            continue;
        }
        guard.domains.register(info.clone());
        guard.emit(
            "domain_state_changed",
            serde_json::json!({
                "domain_id": info.domain_id,
                "state": "connected",
                "affected_pane_ids": [],
            }),
        );
    }
}

fn tick_once(
    state: &Arc<Mutex<ServerState>>,
    stop: &Arc<AtomicBool>,
    idle_grace: Duration,
    exited_pane_gc: Duration,
) {
    let now = Instant::now();
    // Sections 1–3 each take the `ServerState` lock in their own scope — the
    // serialization/delivery gaps between them (F5-08) must NOT overlap with
    // a still-held outer guard (std Mutex is not reentrant).
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());

    // 1) Poll child exits.
    let mut exited_events = Vec::new();
    for pane in guard.panes.values_mut() {
        if pane.exited.is_none()
            && let Ok(Some(st)) = pane.backend.try_wait()
        {
            let code = st.exit_code();
            pane.exited = Some(code);
            pane.exited_at = Some(now);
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

    // 1c) F5-01: delayed dead-pane GC. A pane whose shell exited used to stay
    // in the map forever (Surface + 512 KiB replay ring + PTY handle), which
    // also blocked the zero-pane auto-exit forever. Panes past the grace
    // period with **no live GUI owner** are removed (`pane_closed(
    // process_exit)`); GUI-owned ones stay until the GUI closes them.
    let gc_ids: Vec<u64> = guard
        .panes
        .iter()
        .filter(|(_, p)| {
            let Some(exited_at) = p.exited_at else {
                return false;
            };
            if now.saturating_duration_since(exited_at) < exited_pane_gc {
                return false;
            }
            !p.window_id
                .is_some_and(|wid| guard.gui_clients.values().any(|g| g.window_id == wid))
        })
        .map(|(&id, _)| id)
        .collect();
    for pid in gc_ids {
        remove_pane_and_emit_closed(&mut guard, pid, PaneCloseReason::ProcessExit);
    }
    // Release before section 2 re-locks (std Mutex is not reentrant).
    drop(guard);

    // 2) Flush due `pane.subscribe_screen` frames (strictly per-subscriber
    // throttle & rev change). F5-08: the lock is only held to build the frame
    // (one `dump_text`); the 128 KiB JSON serialization + delivery happen
    // outside it so busy panes no longer serialize every RPC behind a screen
    // frame's serialization.
    let frames: Vec<(u64, u64, MicaScreenFrame)> = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut frames = Vec::new();
        let client_ids: Vec<u64> = guard.clients.keys().copied().collect();
        for cid in client_ids {
            let Some(client) = guard.clients.get(&cid) else {
                continue;
            };
            let due_panes: Vec<u64> = client
                .screen_subs
                .iter()
                .filter_map(|(&pid, sub)| {
                    let pane = guard.panes.get(&pid)?;
                    sub.is_due(pane.screen_rev, now).then_some(pid)
                })
                .collect();
            for pid in due_panes {
                let seq = guard.events.alloc_seq();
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
                frames.push((cid, seq, frame));
            }
        }
        frames
    };
    // Lock-free: single serialization pass (no intermediate `to_value` clone
    // of the whole frame text) + enqueue.
    let encoded: Vec<(u64, String)> = frames
        .into_iter()
        .filter_map(|(cid, seq, frame)| {
            serde_json::to_string(&ScreenFrameEventWire {
                event: "screen_frame",
                seq,
                ts: now_ms(),
                data: &frame,
            })
            .ok()
            .map(|line| (cid, line))
        })
        .collect();
    if !encoded.is_empty() {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        for (cid, line) in encoded {
            if let Some(client) = guard.clients.get(&cid) {
                let _ = client.tx.try_send(line);
            }
        }
    }

    // 3) Check 30s zero-pane graceful auto-exit.
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    guard.update_idle_tracker();
    if let Some(since) = guard.zero_since
        && now.saturating_duration_since(since) >= idle_grace
    {
        guard.shutting_down = true;
        stop.store(true, Ordering::Release);
    }
}

/// F5-08: wire shape for screen frames — the frame's ≤128 KiB text is
/// serialized by reference in one pass (byte-identical to the previous
/// `RpcEvent { data: to_value(frame) }` encoding) instead of being cloned
/// into a `serde_json::Value` under the global lock first.
#[derive(serde::Serialize)]
struct ScreenFrameEventWire<'a> {
    event: &'static str,
    seq: u64,
    ts: u64,
    data: &'a MicaScreenFrame,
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

/// Per-GUI-session queue depth for pane input (F5-09): a full PTY pipe must
/// cost at most this much buffered input — never the window's control channel.
const GUI_INPUT_QUEUE_CAP: usize = 128;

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

    // F5-09: dedicated pane-input writer thread. The GUI reader thread only
    // enqueues; the potentially blocking `write_bytes` (a pane whose child
    // stopped consuming stdin, big pastes) happens here, so ClosePane /
    // Detach / SpawnPane on the same window keep working while a pipe is full.
    let (input_tx, input_rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(GUI_INPUT_QUEUE_CAP);
    let input_state = Arc::clone(&state);
    let _input_thread = std::thread::Builder::new()
        .name(format!("mica-mux-gui-i-{gui_id}"))
        .spawn(move || {
            while let Ok((pane_id, bytes)) = input_rx.recv() {
                let writer = {
                    let guard = input_state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.panes.get(&pane_id).map(|p| p.backend.write_handle())
                };
                if let Some(writer) = writer {
                    let _ = writer.write_bytes(&bytes);
                }
            }
        });

    let _reader_thread = std::thread::Builder::new()
        .name(format!("mica-mux-gui-r-{gui_id}"))
        .spawn(move || {
            let mut br = BufReader::new(reader);
            let mut registered = false;
            let mut hello_window: Option<u64> = None;
            while let Ok(Some(msg)) = read_gui_to_mux(&mut br) {
                // F5-02: once shutdown begins, the GUI channel performs no
                // further state mutations (SpawnPane/SaveLayout/Close…).
                // `PaneInput` is exempt: the pane table is already empty by
                // then so the write path no-ops, and it is by far the hottest
                // frame — not worth a global lock per keystroke.
                if !matches!(msg, GuiToMux::PaneInput { .. })
                    && state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shutting_down
                {
                    break;
                }
                match msg {
                    GuiToMux::Hello {
                        window_id,
                        focus_pane_id,
                        create_window,
                        token,
                        proto,
                    } => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        // F5-06: session-token check (framework + lenient
                        // default; a supplied-but-wrong token always rejects).
                        // 8.6 residual #2: this is a bare disconnect by
                        // design (no error frame exists on this channel) —
                        // clients treat "closed right after hello, no frame"
                        // as a retryable stale-token signal (one re-read +
                        // re-hello covers the bind→token-write microsecond
                        // window).
                        if !guard.gui_hello_authorized(token.as_deref()) {
                            eprintln!(
                                "[mica-mux] gui hello rejected: missing/invalid session token"
                            );
                            drop(guard);
                            break;
                        }
                        // F5-03: never trust the client-declared window id —
                        // collisions (two GUI processes each counting from 1)
                        // get a server-allocated unique id, reported back via
                        // `Snapshot.window_id`.
                        let assigned = guard.allocate_gui_window_id(window_id);
                        guard.gui_clients.insert(
                            gui_id,
                            GuiClientState {
                                window_id: assigned,
                                proto,
                                tx: tx.clone(),
                            },
                        );
                        registered = true;
                        hello_window = Some(assigned);
                        // create_window=false (legacy / first attach): unowned
                        // panes follow this window. create_window=true keeps
                        // sibling windows' panes untouched (F5-10: without
                        // claiming them even as the first window).
                        guard.emit_gui_attach_changed(Some((assigned, !create_window)), None);

                        let mut pending_save: Option<(SessionSnapshot, PathBuf)> = None;
                        let snapshot_msg;
                        let replays;
                        if create_window {
                            // Phase C dedicated window slot: fresh empty snapshot,
                            // no pane duplication and no layout replay.
                            snapshot_msg = MuxToGui::Snapshot {
                                window_id: assigned,
                                panes: Vec::new(),
                                layout: None,
                                focus_pane_id: None,
                            };
                            replays = Vec::new();
                        } else {
                            // Filter to unowned panes or panes already owned by this window_id
                            // so a second attach-all client never hydrates a sibling window's panes.
                            let live_tuples: Vec<(u64, String, Option<String>)> = guard
                                .panes
                                .values()
                                .filter(|p| {
                                    p.window_id.is_none() || p.window_id == Some(assigned)
                                })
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
                            // F5-12: the reconcile prunes dead windows/tabs —
                            // write the pruned snapshot back so the persisted
                            // file stops growing monotonically. Same lock
                            // discipline as SaveLayout: merge under the lock,
                            // flush to disk after releasing it.
                            if let Some(recon) = &reconciled_layout
                                && guard.layout_snapshot.as_ref() != Some(recon)
                            {
                                pending_save = Some((recon.clone(), guard.snapshot_path.clone()));
                                guard.layout_snapshot = Some(recon.clone());
                            }
                            let panes: Vec<AttachedPaneState> = guard
                                .panes
                                .values()
                                .filter(|p| {
                                    p.window_id.is_none() || p.window_id == Some(assigned)
                                })
                                .map(ManagedPane::attached_state)
                                .collect();
                            replays = guard
                                .panes
                                .values_mut()
                                .filter(|p| {
                                    p.window_id.is_none() || p.window_id == Some(assigned)
                                })
                                // F11-01/L5: attach replays are resync
                                // boundaries — stamp each with a fresh
                                // per-pane seq (above every prior output) so
                                // the app's gap detector re-anchors here.
                                .map(|p| {
                                    p.out_seq = p.out_seq.wrapping_add(1);
                                    (p.id, p.out_seq, p.replay.snapshot())
                                })
                                .filter(|(_, _, b)| !b.is_empty())
                                .collect();
                            snapshot_msg = MuxToGui::Snapshot {
                                window_id: assigned,
                                panes,
                                layout: reconciled_layout,
                                focus_pane_id,
                            };
                        }
                        drop(guard);
                        if let Some((snap, path)) = pending_save {
                            let _ = snapshot::save_atomic(&path, &snap);
                        }
                        // L5: `try_send` never blocks, so these are safe after
                        // the lock was released; failures are accounted (a
                        // dropped attach replay leaves that pane unhydrated on
                        // the fresh window — the next attach covers it).
                        let mut dropped_replays: Vec<u64> = Vec::new();
                        let snapshot_ok = tx.try_send(snapshot_msg).is_ok();
                        for (pane_id, seq, bytes) in replays {
                            // 8.6 residual #1: the attach replay rides the
                            // hello's negotiated dialect (legacy clients get
                            // the seq-stripped view; the freshly stamped
                            // counter value is unaffected).
                            let frame = frame_for_client_proto(
                                &MuxToGui::PaneReplay { pane_id, seq, bytes },
                                proto,
                            );
                            if tx.try_send(frame).is_err() {
                                dropped_replays.push(pane_id);
                            }
                        }
                        if !snapshot_ok || !dropped_replays.is_empty() {
                            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            if !snapshot_ok {
                                guard.note_gui_output_drop(None);
                            }
                            for pane_id in dropped_replays {
                                guard.note_gui_output_drop(Some(pane_id));
                            }
                        }
                    }
                    GuiToMux::PaneInput { pane_id, bytes } => {
                        // F5-09: enqueue-only (never blocks); a full queue
                        // drops the input with the same never-block semantics
                        // as remote `ssh_mux` pane input, instead of freezing
                        // this window's whole control channel behind a full
                        // PTY pipe.
                        let _ = input_tx.try_send((pane_id, bytes));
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
                        // F5-10(b): spawns before Hello used to land on the
                        // fake `window_id = 0` and stay pinned there forever
                        // (no cleanup ever ran for the unregistered client).
                        // Reject them instead; real clients Hello first.
                        match hello_window {
                            Some(owner_window) => {
                                handle_gui_spawn(req, &state, &next_pane_id, &tx, owner_window)
                            }
                            None => {
                                let _ = tx.try_send(MuxToGui::SpawnError {
                                    request_id: req.request_id,
                                    message: "SpawnPane requires GuiToMux::Hello first".into(),
                                });
                            }
                        }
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
                                guard.clear_focus_if_pane(pane_id);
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
                        // F5-11/L8 semantic contract: `ClearAttention` is the
                        // daemon's **authoritative focus signal + badge
                        // cleanup**. The GUI must send it *unconditionally on
                        // every focus change* (not only when the newly focused
                        // pane carries an attention badge) so
                        // `MicaPaneInfo.is_focused` / `is_active` stay
                        // accurate; the daemon additionally clears a non-sticky
                        // attention badge on the focused pane below. Gate on a
                        // badge and most focus events never reach the daemon,
                        // leaving the focus pointer stale (F5-11 audit gap).
                        guard.set_focused_pane(pane_id);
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
                                // F11-01/L5: transfer replays are the app's
                                // resync boundary — stamp a fresh seq (above
                                // every prior output) so the destination
                                // window's gap detector re-anchors here.
                                pane.out_seq = pane.out_seq.wrapping_add(1);
                                let seq = pane.out_seq;
                                let snap = pane.replay.snapshot();
                                (!snap.is_empty()).then_some((seq, snap))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some((seq, bytes)) = replay_bytes {
                            // Re-sync the moved pane on the destination window so any bytes
                            // emitted mid-transfer never split an escape sequence.
                            guard.route_gui_msg(
                                Some(target_window_id),
                                MuxToGui::PaneReplay {
                                    pane_id,
                                    seq,
                                    bytes,
                                },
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
                    // F5-11: decay a stale focus pointer once its pane no
                    // longer belongs to any connected window.
                    if let Some(focused) = guard.focused_pane
                        && guard
                            .panes
                            .get(&focused)
                            .is_none_or(|p| p.window_id.is_none())
                    {
                        guard.focused_pane = None;
                        for pane in guard.panes.values_mut() {
                            pane.is_focused = false;
                        }
                    }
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
    // F5-03 自审返工:落盘前 re-key 到服务端仲裁 id——window_id 被重映射
    // (冲突/0/合成段)时,客户端上报的条目仍用旧 id,按旧 id upsert 会
    // 令两个被重映射的进程在持久层互相覆盖。SaveLayout 只携带本窗条目,
    // 单条目统一改写为权威 id;多条目(未来形态)保持原样不动。
    let mut incoming = incoming;
    if incoming.windows.len() == 1 {
        incoming.windows[0].window_id = sender;
    }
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
    // 自审预存在项收口:WSL 面板不暴露宿主 wsl.exe relay PID——与
    // handle_pane_spawn 的约定一致(修前直接 child_pid 把 relay 宿主
    // PID 当会话 PID 报给 GUI)。
    let pid = match &route {
        GuiRoute::Wsl(_) => None,
        _ => session.child_pid(),
    };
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
    // L6/F5-13: registry identity includes the host-side relay (`wsl.exe`) of
    // tunneled panes — a daemon crash must not orphan it either.
    let orphan_child = backend.orphan_child_pid();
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
        exited_at: None,
        is_focused: false,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        out_seq: 0,
        backend,
    };
    let info = pane.info();
    let attached = pane.attached_state();

    let inserted = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        // F5-02: shutdown can complete (Phase 3 clears the pane table +
        // `gui_clients`) while this spawn is between PTY creation and
        // insertion — the read thread's gate only saw the pre-shutdown state.
        // Re-check at insertion time and retire the pane on the spot so it
        // can never become an orphaned PTY child nobody will ever reap.
        if guard.shutting_down {
            retire_pane(pane);
            false
        } else {
            guard.panes.insert(pane_id, pane);
            guard.update_idle_tracker();
            guard.emit("pane_created", serde_json::json!({ "pane": info }));
            true
        }
    };
    if inserted {
        // L6/F5-13: register the PTY child (or WSL/ssh relay) with the orphan
        // registry on this thread — file + cross-process-mutex IO must run
        // **outside** the global lock (F5-08 direction).
        if let Some(child_pid) = orphan_child {
            crate::orphan::track_child(child_pid);
        }
        let _ = reply_tx.try_send(MuxToGui::PaneCreated {
            request_id: Some(req.request_id),
            pane: Box::new(attached),
            split_from: req.split_from,
            direction: req.direction,
        });
        spawn_pty_reader_thread(pane_id, reader, Arc::clone(state));
    } else {
        let _ = reply_tx.try_send(MuxToGui::SpawnError {
            request_id: req.request_id,
            message: "mica-mux is shutting down; pane spawn refused".into(),
        });
    }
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
                authorized: false,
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

    // F5-06: in enforced auth mode, only `hello` is reachable before a
    // token-authorized handshake. The default lenient mode never blocks.
    if req.method != "hello" {
        let unauthorized = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.auth_enforced && guard.clients.get(&client_id).is_none_or(|c| !c.authorized)
        };
        if unauthorized {
            return RpcResponse::err(
                req.id,
                err_code::UNAUTHORIZED,
                "session token missing or invalid; hello first",
            );
        }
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
    let (current_seq, domains, token_ok) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        // F5-06: session-token handshake. A wrong supplied token is always
        // rejected; a missing token only in the default lenient mode.
        let token_ok = guard.gui_hello_authorized(params.token.as_deref());
        if token_ok && let Some(c) = guard.clients.get_mut(&client_id) {
            c.hello_done = true;
            c.authorized = true;
            c.suppress_native_toast = params.suppress_native_toast;
        }
        (guard.events.current_seq(), guard.domains.list(), token_ok)
    };
    if !token_ok {
        eprintln!("[mica-mux] ctl hello rejected: missing/invalid session token");
        return RpcResponse::err(
            req.id,
            err_code::UNAUTHORIZED,
            "session token missing or invalid",
        );
    }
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
/// answer `domain_disconnected` when unreachable. `wsl:<distro>` domains
/// (L7/F6-03) re-run the remote-mux probe and re-register the descriptor from
/// its honest result instead of only flipping the state flag.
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
    if let Some(distro) = DomainRegistry::wsl_distro_of(&params.domain_id) {
        let distro = distro.to_string();
        return match reconnect_wsl_domain(
            state,
            &params.domain_id,
            &distro,
            wsl::probe_wsl_remote_mux,
        ) {
            Ok(info) => RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default()),
            Err((code, msg)) => RpcResponse::err(req.id, code, msg),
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

/// L7/F6-03: WSL `domain.reconnect` re-runs the remote-mux probe and
/// re-registers the domain descriptor from the honest result. The startup
/// probe could previously be killed by its timeout (`lossless_reconnect`
/// permanently downgraded) or the whole `wsl -l -q` discovery could be lost —
/// only a daemon restart healed either. The probe (bounded `wsl.exe`
/// subprocess) runs **outside** the state lock; `probe` is injectable so
/// tests never launch a real `wsl.exe`.
fn reconnect_wsl_domain(
    state: &Arc<Mutex<ServerState>>,
    domain_id: &str,
    distro: &str,
    probe: impl Fn(&str) -> bool,
) -> Result<MicaDomainInfo, (&'static str, String)> {
    {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.domains.get(domain_id).is_none() {
            return Err((
                err_code::BAD_TARGET,
                format!("unknown domain `{domain_id}`"),
            ));
        }
    }
    let has_remote_mux = probe(distro);
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    // The reconnect request raced a registry change; re-validate.
    if guard.domains.get(domain_id).is_none() {
        return Err((
            err_code::BAD_TARGET,
            format!("unknown domain `{domain_id}`"),
        ));
    }
    let info = crate::domain::wsl_distro_domain_info(distro, has_remote_mux);
    guard.domains.register(info.clone());
    let affected_pane_ids: Vec<u64> = guard
        .panes
        .iter()
        .filter(|(_, p)| p.domain_id == domain_id)
        .map(|(&id, _)| id)
        .collect();
    for pane in guard.panes.values_mut() {
        if pane.domain_id == domain_id {
            pane.domain_state = MicaDomainState::Connected;
        }
    }
    guard.emit(
        "domain_state_changed",
        serde_json::json!({
            "domain_id": domain_id,
            "state": "connected",
            "affected_pane_ids": affected_pane_ids,
        }),
    );
    Ok(info)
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
        exited_at: None,
        is_focused: false,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        out_seq: 0,
        backend,
    };

    let (info, orphan_child) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        insert_pane_and_announce(
            &mut guard,
            pane,
            params.mode,
            params.split_from,
            params.direction,
        )
    };
    // F5-02: insertion can refuse after a concurrent shutdown cleared the
    // table — the pane was retired on the spot, so no reader thread either.
    let Some(info) = info else {
        return RpcResponse::err(
            req.id,
            err_code::SPAWN_FAILED,
            "mica-mux is shutting down; pane spawn refused",
        );
    };
    // L6/F5-13: registry write on the RPC thread, outside the global lock.
    if let Some(child_pid) = orphan_child {
        crate::orphan::track_child(child_pid);
    }

    spawn_pty_reader_thread(pane_id, reader, Arc::clone(state));

    RpcResponse::ok(req.id, serde_json::to_value(info).unwrap_or_default())
}

/// Insert a fully built pane, emit `pane_created`, and attach the GUI when the
/// spawn mode asks for it (shared by local / WSL / ssh_raw / ssh_mux spawns).
/// Returns `(None, _)` (and retires the pane) when the server began shutting
/// down between the spawn's request gate and this insertion (F5-02 TOCTOU) —
/// the pane must never land in an already-cleared map as an unkillable orphan.
/// The second element is the orphan-registry child identity (L6/F5-13): the
/// caller must run `orphan::track_child` for it **after releasing the state
/// lock** — the registry write does file + cross-process-mutex IO and must
/// never run under the global lock.
fn insert_pane_and_announce(
    guard: &mut ServerState,
    mut pane: ManagedPane,
    mode: SpawnMode,
    split_from: Option<u64>,
    direction: Option<mica_core::ipc::SplitDirection>,
) -> (Option<MicaPaneInfo>, Option<u32>) {
    // F5-13/L6: local + relay children are registered with the orphan
    // registry so a daemon crash can never silently orphan them (registry
    // write happens at the call site, outside the lock).
    let orphan_child = pane.backend.orphan_child_pid();
    if guard.shutting_down {
        retire_pane(pane);
        return (None, None);
    }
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
    (Some(info), orphan_child)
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
    // F5-04: `read_tunnel_frame` is `read_exact` based and used to run inline
    // on this thread, so the deadline was only checked *after* a read returned
    // — a remote that had accepted the tunnel but went silent wedged the
    // connect thread forever in `Connecting` with no recovery path. The read
    // side now lives on a dedicated thread feeding a channel; this thread
    // waits with `recv_timeout`, so the handshake deadline is enforced even
    // when the peer never answers. On timeout `fail` → `abort_ssh_session`
    // returns the domain to `Idle` (reconnectable); the helper thread stays
    // blocked on the transport until the dropped writer closes it.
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
    let (frame_tx, frame_rx) = mpsc::channel::<io::Result<TunnelFrame>>();
    let mut br = BufReader::new(reader);
    std::thread::Builder::new()
        .name(format!("mica-ssh-hs-{alias}"))
        .spawn(move || {
            loop {
                match read_tunnel_frame(&mut br) {
                    Ok(frame) => {
                        if frame_tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = frame_tx.send(Err(e));
                        break;
                    }
                }
            }
        })
        .expect("spawn ssh tunnel reader thread");
    let mut peer: Option<(Option<String>, String)> = None;
    let mut rtt_ms: Option<u64> = None;
    let handshake_deadline = Instant::now() + Duration::from_millis(cfg.connect_timeout_ms);
    loop {
        let remaining = handshake_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return fail("ssh tunnel handshake timed out".into());
        }
        match frame_rx.recv_timeout(remaining) {
            Ok(Ok(TunnelFrame::Hello { hostname, os, .. })) => peer = Some((hostname, os)),
            Ok(Ok(TunnelFrame::Pong { ts_ms })) if ts_ms == ping_ts => {
                rtt_ms = Some(now_ms().saturating_sub(ts_ms));
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return fail(format!("ssh tunnel handshake failed: {e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return fail("ssh tunnel handshake timed out".into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return fail("ssh tunnel handshake reader exited".into());
            }
        }
        if peer.is_some() && rtt_ms.is_some() {
            break;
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
            // The remote daemon's session token lives on the remote host and
            // is not known locally; tunnel registrations rely on the remote
            // side's lenient default (cross-host auth is future work).
            token: None,
            // 8.6 residual #1: this connection is daemon-to-daemon — the
            // local tunnel reader decodes both the v2 seq tags and the legacy
            // plain tags (and re-stamps seqs with its own per-pane counters
            // before any local GUI client sees the bytes), so declare the
            // v2-capable dialect. Older remote daemons ignore the unknown
            // field and answer on the legacy tags, which decodes the same.
            proto: GUI_CHANNEL_VERSION,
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
    // (frames still arrive from the F5-04 reader thread's channel; a read
    // error or a vanished reader both mean the tunnel died)
    let mut end = SshSessionEnd::Superseded;
    loop {
        let frame = match frame_rx.recv() {
            Ok(Ok(f)) => f,
            Ok(Err(_)) | Err(_) => {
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
    guard.clear_focus_if_pane(pane_id);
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
        TunnelFrame::GuiMsg(_) => {}
        // F5-11: inbound control-plane requests used to be dropped silently,
        // leaving the peer's `recv_timeout` to burn its entire budget with no
        // local trace. Log it and answer with a fast-failing error frame
        // (this daemon does not service inbound ctl requests — bidirectional
        // dispatch needs peer authentication and is out of scope here).
        TunnelFrame::CtlRequest(req) => {
            eprintln!(
                "[mica-mux] inbound CtlRequest id={} method=`{}` from `{domain_id}`: not serviced",
                req.id, req.method
            );
            let _ = cmd_tx.try_send(TunnelFrame::CtlResponse(RpcResponse::err(
                req.id,
                err_code::NOT_IMPLEMENTED,
                "inbound control-plane requests are not serviced by this daemon",
            )));
        }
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
            pane.exited_at = Some(Instant::now());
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
            seq: _,
            bytes,
        } => {
            if let Some(lid) = mapped_local(guard, rid) {
                // Clean-slate replay: reset the Surface so the fresh VT stream
                // cannot double-echo pre-drop state. Mapped panes are always
                // `RemoteMux` (tunnel `try_send`), so reply writes cannot block
                // even though the guard is held here. The remote frame's seq
                // is ignored — the local mirror stamps its own counter when
                // `feed_pane_output_chunk` re-emits to local GUI clients.
                if let Some((writer, replies)) = feed_pane_output_chunk(guard, lid, &bytes, true) {
                    for reply in replies {
                        let _ = writer.write_bytes(reply.as_bytes());
                    }
                }
            }
        }
        MuxToGui::PaneOutput {
            pane_id: rid,
            seq: _,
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
                        pane.exited_at = Some(Instant::now());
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
        exited_at: None,
        is_focused: false,
        badge: None,
        progress: None,
        surface: Surface::new(ScreenSize::new(cols as usize, rows as usize)),
        cols,
        rows,
        replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
        screen_rev: 1,
        out_seq: 0,
        backend: PaneBackend::RemoteMux {
            remote_pane_id,
            cmd_tx: cmd_tx.clone(),
        },
    };
    let (info, orphan_child) = {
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
    // F5-02: refused on shutdown — the local mirror was retired (its backend
    // asked the remote daemon to close the remote pane as well).
    let Some(info) = info else {
        return RpcResponse::err(
            req_id,
            err_code::SPAWN_FAILED,
            "mica-mux is shutting down; remote pane spawn refused",
        );
    };
    // L6/F5-13: `RemoteMux` mirrors have no local child (`orphan_child` is
    // always `None` here); the call is kept for symmetry with the other
    // insertion sites. Registry write stays outside the global lock.
    if let Some(child_pid) = orphan_child {
        crate::orphan::track_child(child_pid);
    }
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
    // F11-01/L5: stamp this chunk with the pane's next monotone sequence
    // value (replay chunks share the counter; replays are resync boundaries
    // on the app side, so a fresh value keeps the stream strictly monotone).
    pane.out_seq = pane.out_seq.wrapping_add(1);
    let out_seq = pane.out_seq;

    if !guard.gui_clients.is_empty() {
        if replay {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneReplay {
                    pane_id,
                    seq: out_seq,
                    bytes: chunk.to_vec(),
                },
            );
        } else {
            guard.route_gui_msg(
                pane_window,
                MuxToGui::PaneOutput {
                    pane_id,
                    seq: out_seq,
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
            guard.clear_focus_if_pane(params.pane_id);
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
/// F10-01 残余(自审移交):mux 侧 send-text 的 bracketed-paste 包裹点
/// 消毒,规则与 `mica-app/src/app/clipboard.rs::sanitize_paste_payload`
/// 同源——载荷内嵌 `ESC[201~` 会提前终结粘贴保护,其后字节作为正常
/// 键盘输入注入 PTY 执行。字节级实现:剔除 ASCII C0(保留 `\t`/`\n`/
/// `\r` 语义空白)与 DEL;≥0x80 一律保留(UTF-8 continuation 不可破坏)。
fn sanitize_bracketed_payload(payload: &[u8]) -> Vec<u8> {
    payload
        .iter()
        .copied()
        .filter(|&b| matches!(b, b'\t' | b'\n' | b'\r') || !(b.is_ascii_control() || b == 0x7f))
        .collect()
}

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
        let safe = sanitize_bracketed_payload(&payload);
        [b"\x1b[200~".as_slice(), &safe, b"\x1b[201~"].concat()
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
    // F5-08: only the `dump_text` runs under the lock; the (≤128 KiB) JSON
    // response construction happens after it is released.
    let snap = {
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
        pane.surface
            .dump_text(max_lines, params.scrollback, max_bytes)
    };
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
    let (frame, first_frame_line) = {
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
        // F5-08: serialize outside the lock — the frame is moved out first.
        let line = serde_json::to_string(&ScreenFrameEventWire {
            event: "screen_frame",
            seq,
            ts: now_ms(),
            data: &frame,
        })
        .ok();
        (frame, line)
    };
    if let Some(line) = first_frame_line {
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

/// F5-07: deliver the replay honestly — `replayed` counts only events that
/// actually entered the client's queue, drops are counted in `dropped` so the
/// client knows its `after_seq` cursor must be resynced. `try_send` failures
/// used to be silently swallowed while still counting as delivered, which let
/// the client's seq cursor skip lost events permanently.
fn replay_events_to_client(
    client_tx: &mpsc::SyncSender<String>,
    filter: &HashSet<String>,
    events: &[RpcEvent],
) -> (usize, usize) {
    let mut replayed = 0usize;
    let mut dropped = 0usize;
    for ev in events {
        if !filter.contains("*") && !filter.contains(&ev.event) {
            continue;
        }
        let Ok(line) = serde_json::to_string(ev) else {
            dropped += 1;
            continue;
        };
        if client_tx.try_send(line).is_ok() {
            replayed += 1;
        } else {
            dropped += 1;
        }
    }
    (replayed, dropped)
}

/// F5-07: bounded-wait delivery for the `resync_required` frame. A plain
/// `try_send` could drop exactly the frame the client is waiting for; a plain
/// blocking `send` could hang the RPC thread forever when the client's writer
/// already died. Retrying within a hard budget gives the queue time to drain
/// without ever wedging the request thread.
fn send_line_bounded(
    client_tx: &mpsc::SyncSender<String>,
    line: String,
    tries: u32,
    delay: Duration,
) -> bool {
    for _ in 0..tries {
        if client_tx.try_send(line.clone()).is_ok() {
            return true;
        }
        std::thread::sleep(delay);
    }
    client_tx.try_send(line).is_ok()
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
    let mut dropped = 0usize;
    let mut resync_sent = false;
    if let Some(after) = params.after_seq {
        match guard.events.replay_after(after) {
            Ok(events) => {
                // Release the state lock before queueing: the queue may be
                // full and the bounded wait below must never hold the
                // global lock.
                drop(guard);
                let (r, d) = replay_events_to_client(client_tx, &filter, &events);
                replayed = r;
                dropped = d;
            }
            Err(cur) => {
                let resync = RpcEvent {
                    event: "resync_required".into(),
                    seq: cur,
                    ts: now_ms(),
                    data: serde_json::json!({ "current_seq": cur }),
                };
                // Report `resync_required` honestly: only when the frame
                // actually reached the client's queue.
                if let Ok(line) = serde_json::to_string(&resync) {
                    drop(guard);
                    resync_sent = send_line_bounded(client_tx, line, 25, Duration::from_millis(10));
                }
            }
        }
    }
    RpcResponse::ok(
        req.id,
        serde_json::json!({
            "current_seq": current_seq,
            "replayed": replayed,
            "dropped": dropped,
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
            None,
            false,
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
            exited_at: None,
            is_focused: false,
            badge: None,
            progress: None,
            surface: Surface::new(ScreenSize::new(40, 10)),
            cols: 40,
            rows: 10,
            replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
            screen_rev: 1,
            out_seq: 0,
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

    // ---- F11-01/L5:输出 seq 盖章 + GUI 通道丢弃记账 ----

    /// 每帧输出(含重放)携带 per-pane 严格递增 seq;重放帧以 PaneReplay
    /// 变体送达且 seq 延续同一计数器(app 侧缺口检测的锚点契约)。
    #[test]
    fn pane_output_frames_carry_monotone_seq_and_replays_continue_it() {
        let state = bare_state();
        let (pane_id, _writer) = spawn_local_test_pane(&state);
        let (tx, rx) = mpsc::sync_channel::<MuxToGui>(64);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.gui_clients.insert(
                1,
                GuiClientState {
                    window_id: 5,
                    proto: GUI_CHANNEL_VERSION,
                    tx,
                },
            );
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"one", false);
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"two", false);
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"three", true);
        }
        let mut stamped: Vec<(bool, u64)> = Vec::new();
        for _ in 0..3 {
            match rx
                .recv_timeout(Duration::from_secs(2))
                .expect("routed frame")
            {
                MuxToGui::PaneOutput { seq, .. } => stamped.push((false, seq)),
                MuxToGui::PaneReplay { seq, .. } => stamped.push((true, seq)),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert_eq!(
            stamped,
            vec![(false, 1), (false, 2), (true, 3)],
            "seq 必须 per-pane 严格递增且重放延续同一计数器"
        );
    }

    /// GUI 出站队列满 → try_send 丢弃必须记账并标记 pane desynced;
    /// 随后一次成功送达的重放(replay)清除该标记(下次 attach/transfer
    /// 重放覆盖语义)。
    #[test]
    fn gui_channel_overflow_marks_pane_desynced_and_replay_clears_it() {
        let state = bare_state();
        let (pane_id, _writer) = spawn_local_test_pane(&state);
        // rendezvous 通道(容量 0)且无等待接收方 → try_send 必败。
        let (tx, _rx) = mpsc::sync_channel::<MuxToGui>(0);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.gui_clients.insert(
                1,
                GuiClientState {
                    window_id: 5,
                    proto: GUI_CHANNEL_VERSION,
                    tx,
                },
            );
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"dropped", false);
            let stats = guard.gui_drops.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(stats.dropped, 1, "丢弃必须计数");
            assert!(
                stats.desynced.contains(&pane_id),
                "输出丢弃必须标记 pane desynced"
            );
        }
        // 换上有空间的通道,成功重放清除标记。
        let (tx2, rx2) = mpsc::sync_channel::<MuxToGui>(64);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.gui_clients.get_mut(&1).unwrap().tx = tx2;
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"replayed", true);
        }
        let frame = rx2
            .recv_timeout(Duration::from_secs(2))
            .expect("replay frame");
        assert!(matches!(frame, MuxToGui::PaneReplay { seq: 2, .. }));
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let stats = guard.gui_drops.lock().unwrap_or_else(|e| e.into_inner());
        assert!(stats.desynced.is_empty(), "送达的重放清除 desynced 标记");
    }

    // ---- 8.6 残余 #1:seq 能力握手(消除 daemon/app 发布 lockstep 约束) ----

    /// 同一 daemon 混连 v2(新 app)与 legacy(旧发布二进制)客户端各得
    /// 其所:v2 客户端收到真实递增 seq(v2 wire tag),legacy 客户端同两帧
    /// 全部 seq=0(编到 legacy plain tag——旧 reader 对 v2 保留 tag 是
    /// hard break),而 daemon 侧 per-pane 计数器不受 legacy 视图影响:
    /// 只改 wire 编码,不改记账。wire tag 形状由 gui_proto 的
    /// `seq_frames_for_legacy_clients_stay_on_legacy_tags` 锁定。
    #[test]
    fn seq_capability_handshake_serves_v2_and_legacy_clients_from_one_counter() {
        let state = bare_state();
        let (pane_id, _writer) = spawn_local_test_pane(&state);
        let (tx_v2, rx_v2) = mpsc::sync_channel::<MuxToGui>(64);
        let (tx_old, rx_old) = mpsc::sync_channel::<MuxToGui>(64);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.gui_clients.insert(
                1,
                GuiClientState {
                    window_id: 5,
                    proto: GUI_CHANNEL_VERSION,
                    tx: tx_v2,
                },
            );
            guard.gui_clients.insert(
                2,
                GuiClientState {
                    window_id: 6,
                    proto: 0,
                    tx: tx_old,
                },
            );
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"one", false);
            let _ = feed_pane_output_chunk(&mut guard, pane_id, b"two", true);
        }
        // v2 客户端:真实计数。
        assert!(matches!(
            rx_v2
                .recv_timeout(Duration::from_secs(2))
                .expect("v2 output frame"),
            MuxToGui::PaneOutput { seq: 1, .. }
        ));
        assert!(matches!(
            rx_v2
                .recv_timeout(Duration::from_secs(2))
                .expect("v2 replay frame"),
            MuxToGui::PaneReplay { seq: 2, .. }
        ));
        // legacy 客户端:同两帧归零。
        assert!(matches!(
            rx_old
                .recv_timeout(Duration::from_secs(2))
                .expect("legacy output frame"),
            MuxToGui::PaneOutput { seq: 0, .. }
        ));
        assert!(matches!(
            rx_old
                .recv_timeout(Duration::from_secs(2))
                .expect("legacy replay frame"),
            MuxToGui::PaneReplay { seq: 0, .. }
        ));
        // 计数器仍维护(legacy 视图不吃计数)。
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(guard.panes.get(&pane_id).unwrap().out_seq, 2);
    }

    /// hello 附带重放注入同样按协商方言编码:`frame_for_client_proto` 对
    /// legacy proto 归零、对 v2 proto 原样(attach 重放走这条独立于
    /// `gui_send` 的直接投递路径)。
    #[test]
    fn attach_replay_injection_encodes_in_negotiated_dialect() {
        let stamped = MuxToGui::PaneReplay {
            pane_id: 7,
            seq: 41,
            bytes: b"ring".to_vec(),
        };
        let legacy = frame_for_client_proto(&stamped, 0);
        assert!(
            matches!(&legacy, MuxToGui::PaneReplay { seq: 0, bytes, .. } if bytes == b"ring"),
            "legacy hello 的 attach 重放必须归零"
        );
        let v2 = frame_for_client_proto(&stamped, GUI_CHANNEL_VERSION);
        assert!(matches!(&v2, MuxToGui::PaneReplay { seq: 41, .. }));
    }

    // ---- L6/F5-13:孤儿注册身份覆盖隧道中继 ----

    /// `orphan_child_pid`(注册身份)覆盖 TunneledPty 的宿主侧中继
    /// (`wsl.exe`/`ssh -tt`),而 `child_pid`(pane info 暴露面)对 WSL
    /// pane 保持 None(PID 命名空间隔离);`RemoteMux` 无本地子进程。
    #[test]
    fn orphan_registry_identity_covers_tunneled_relays() {
        let (s1, _r1) =
            PtySession::spawn(default_shell_command(), 40, 10).expect("spawn local pty");
        let (s2, _r2) =
            PtySession::spawn(default_shell_command(), 40, 10).expect("spawn relay pty");
        let local_pid = s1.child_pid();
        let relay_pid = s2.child_pid();
        let local = PaneBackend::Local {
            writer: s1.writer_handle(),
            session: s1,
        };
        let tunneled = PaneBackend::TunneledPty {
            domain_id: "wsl:probe-test".into(),
            writer: s2.writer_handle(),
            session: s2,
        };
        let (cmd_tx, _rx) = mpsc::sync_channel::<TunnelFrame>(1);
        let remote = PaneBackend::RemoteMux {
            remote_pane_id: 1,
            cmd_tx,
        };
        assert_eq!(local.orphan_child_pid(), local_pid);
        assert_eq!(
            tunneled.orphan_child_pid(),
            relay_pid,
            "WSL/ssh 中继是宿主侧子进程,必须入注册表"
        );
        assert!(
            tunneled.child_pid().is_none(),
            "pane info 暴露面保持 PID 隔离"
        );
        assert!(remote.orphan_child_pid().is_none());
    }

    // ---- L7/F6-03:WSL 发现后台化 + reconnect 重探测 ----

    /// 后台发现的结果落注册表(域可 `pane.spawn`/`domain.list` 察觉)。
    #[test]
    fn wsl_discovery_registers_domains_from_background_results() {
        let state = bare_state();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_wsl_discovery(Arc::clone(&state), Arc::clone(&stop), || {
            vec![("fake-distro".into(), true)]
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let found = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .domains
                    .get("wsl:fake-distro")
                    .map(|d| (d.state, d.capabilities.lossless_reconnect))
            };
            if found == Some((MicaDomainState::Connected, true)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background discovery result never landed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `domain.reconnect` 对 WSL 域重跑 probe 并如实重建描述符(probe=true
    /// 升级 lossless_reconnect,false 降级);未注册域 → bad_target(先于
    /// 任何 wsl.exe 调用)。
    #[test]
    fn wsl_domain_reconnect_reruns_probe_and_updates_capabilities() {
        let state = bare_state();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .domains
                .register(crate::domain::wsl_distro_domain_info("probe-me", false));
        }
        let info = reconnect_wsl_domain(&state, "wsl:probe-me", "probe-me", |_| true)
            .expect("reconnect ok");
        assert!(info.capabilities.lossless_reconnect);
        assert!(info.capabilities.process_inspect);
        {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                guard
                    .domains
                    .get("wsl:probe-me")
                    .is_some_and(|d| d.capabilities.lossless_reconnect),
                "registry updated from probe result"
            );
        }
        let info2 = reconnect_wsl_domain(&state, "wsl:probe-me", "probe-me", |_| false)
            .expect("reconnect ok 2");
        assert!(!info2.capabilities.lossless_reconnect, "probe=false 降级");
        let err = reconnect_wsl_domain(&state, "wsl:absent", "absent", |_| true)
            .expect_err("unregistered domain must fail");
        assert_eq!(err.0, err_code::BAD_TARGET);
    }

    // ---- L4/F5-06:enforced 门禁对非 hello RPC 拒绝 ----

    /// `auth_enforced=true` 时,未授权客户端的非 hello RPC 一律拒
    /// (`unauthorized`);默认宽松(框架 inert)不拦。
    #[test]
    fn enforced_auth_refuses_non_hello_rpcs_from_unauthorized_clients() {
        let state = bare_state();
        let (tx, _rx) = mpsc::sync_channel::<String>(8);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.auth_enforced = true;
            guard.clients.insert(
                9,
                ClientState {
                    tx: tx.clone(),
                    hello_done: false,
                    authorized: false,
                    suppress_native_toast: false,
                    subscribed_events: HashSet::new(),
                    screen_subs: HashMap::new(),
                },
            );
        }
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicU64::new(1));
        let req = RpcRequest {
            id: 1,
            method: "pane.list".into(),
            params: serde_json::json!({}),
        };
        let resp = handle_request(9, req, &state, &stop, &next, &tx);
        assert!(!resp.ok, "enforced 模式未授权非 hello RPC 必拒");
        assert_eq!(
            resp.error.as_ref().map(|e| e.code.as_str()),
            Some(err_code::UNAUTHORIZED)
        );
        // 宽松默认:同一客户端放行。
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.auth_enforced = false;
        }
        let req2 = RpcRequest {
            id: 2,
            method: "pane.list".into(),
            params: serde_json::json!({}),
        };
        let resp2 = handle_request(9, req2, &state, &stop, &next, &tx);
        assert!(resp2.ok, "lenient 默认放行(兼容既有客户端)");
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

    /// R11 自审补测:SaveLayout 单条目落盘前 re-key 到服务端仲裁 id——
    /// 客户端自报旧 id(999)的条目必须归并到 sender(501)名下,持久层
    /// 不再按旧 id 建条目(两个被重映射进程互相覆盖的根因)。
    #[test]
    fn merge_rekeys_single_window_entry_to_server_assigned_id() {
        let incoming = SessionSnapshot {
            version: snapshot::SNAPSHOT_VERSION,
            saved_at_ms: 1,
            active_tab: 0,
            tabs: Vec::new(),
            windows: vec![snapshot::WindowSnapshot {
                window_id: 999,
                active_tab: 0,
                tabs: vec![snapshot::TabSnapshot {
                    title: "remapped".into(),
                    color: None,
                    active_pane_id: 1,
                    layout: mica_core::layout::TabLayout::leaf(1),
                    panes: vec![],
                }],
            }],
        };
        let merged = merge_window_snapshot(None, Some(501), incoming);
        assert_eq!(merged.windows.len(), 1);
        assert_eq!(merged.windows[0].window_id, 501);
        assert_eq!(merged.windows[0].tabs[0].title, "remapped");
        assert!(
            !merged.windows.iter().any(|w| w.window_id == 999),
            "客户端自报旧 id 不得在持久层建条目"
        );
    }

    /// R8 自审补测:mux 侧 bracketed-paste 包裹点消毒的字节级契约——
    /// 剔除 ESC/C0/DEL、保留 \t\n\r 与 ≥0x80(UTF-8 continuation 不可破坏)。
    #[test]
    fn sanitize_bracketed_payload_strips_esc_keeps_utf8_and_semantic_ws() {
        let payload = b"ok\ttext\nkeep\r\x1b[201~evil\x7f\xc3\xa9\xe4\xb8\xad".to_vec();
        let safe = sanitize_bracketed_payload(&payload);
        assert_eq!(
            safe,
            b"ok\ttext\nkeep\r[201~evil\xc3\xa9\xe4\xb8\xad".to_vec(),
            "ESC/DEL 剔除、语义空白保留、UTF-8 多字节原样"
        );
        // 注入链根因封死:消毒后载荷不再含 ESC,无法提前终结 200~ 包裹。
        assert!(!safe.contains(&0x1b));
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

    // ------------------------------------------------------------------
    // F5 (audit 2026-12) regression tests
    // ------------------------------------------------------------------

    /// F5-02:插入落表前复查 shutting_down——并发关停(Phase 3 已清场)后
    /// 到达的 pane 被当场退休并返回 None,绝不落入已清空的 map 成为孤儿
    /// PTY 子进程。
    #[test]
    fn insert_pane_refused_and_retired_after_shutdown_begins() {
        let state = bare_state();
        let (session, _reader) =
            PtySession::spawn(default_shell_command(), 40, 10).expect("spawn test pty");
        let writer = session.writer_handle();
        let pane = ManagedPane {
            id: 9,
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
            title: "t".into(),
            custom_title: None,
            prompt_state: PromptState::Unknown,
            last_exit_code: None,
            exited: None,
            exited_at: None,
            is_focused: false,
            badge: None,
            progress: None,
            surface: Surface::new(ScreenSize::new(40, 10)),
            cols: 40,
            rows: 10,
            replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
            screen_rev: 1,
            out_seq: 0,
            backend: PaneBackend::Local { writer, session },
        };
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutting_down = true;
            let (info, orphan_child) =
                insert_pane_and_announce(&mut guard, pane, SpawnMode::Headless, None, None);
            assert!(info.is_none(), "insert must refuse once shutting down");
            assert!(orphan_child.is_none(), "refused pane yields no registry id");
            assert!(
                guard.panes.is_empty(),
                "refused pane must never land in the (cleared) map"
            );
        }
        // Give the reaper thread a moment; the refused pane's child is killed.
        std::thread::sleep(Duration::from_millis(150));
    }

    /// F5-02:GUI 通道在关停开始后拒绝 SpawnPane——回 SpawnError 且不落表
    /// (此前该路径完全没有 shutting_down 门禁,是确定性的孤儿路径)。
    #[test]
    fn gui_spawn_replies_error_after_shutdown_begins() {
        let state = bare_state();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutting_down = true;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel::<MuxToGui>(8);
        handle_gui_spawn(
            GuiSpawnRequest {
                request_id: 77,
                cwd: None,
                command: None,
                argv: None,
                env: Default::default(),
                cols: 80,
                rows: 24,
                domain_id: None,
                owner: MicaPaneOwner::User,
                split_from: None,
                direction: None,
            },
            &state,
            &Arc::new(AtomicU64::new(1)),
            &reply_tx,
            5,
        );
        match reply_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("spawn reply")
        {
            MuxToGui::SpawnError {
                request_id,
                message,
            } => {
                assert_eq!(request_id, 77);
                assert!(message.contains("shutting down"), "{message}");
            }
            other => panic!("expected SpawnError, got {other:?}"),
        }
        assert!(
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .panes
                .is_empty(),
            "no pane may be inserted during shutdown"
        );
    }

    /// F5-03:服务端仲裁 window_id——空闲 id 照用;冲突(两个 GUI 进程各
    /// 自从 1 起数)、0、合成 SSH 窗口段都被重映射为服务端唯一 id。
    #[test]
    fn gui_window_ids_are_arbitrated_server_side() {
        let state = bare_state();
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, _rx) = mpsc::sync_channel::<MuxToGui>(4);
        guard.gui_clients.insert(
            1,
            GuiClientState {
                window_id: 1,
                proto: GUI_CHANNEL_VERSION,
                tx: tx.clone(),
            },
        );
        // Free id passes through untouched.
        assert_eq!(guard.allocate_gui_window_id(42), 42);
        // Collision with the connected window 1 → remapped.
        let second = guard.allocate_gui_window_id(1);
        assert_ne!(second, 1, "conflicting id must be remapped");
        assert_ne!(second, 0);
        // Zero is never accepted as an id.
        let zero = guard.allocate_gui_window_id(0);
        assert_ne!(zero, 0);
        // The synthetic SSH window range is never handed to a real GUI.
        let synthetic = guard.allocate_gui_window_id(SYNTHETIC_GUI_WINDOW_BASE + 7);
        assert!(synthetic < SYNTHETIC_GUI_WINDOW_BASE);
        // All allocator outputs are distinct from every connected window.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..8 {
            let id = guard.allocate_gui_window_id(1);
            assert!(seen.insert(id), "allocator must not repeat ids: {id}");
        }
    }

    /// F5-10(a):`create_window=true`(claim=false)的首窗不再借
    /// `window_count <= 1` 抢占无主 pane——否则它收到的空快照会让被抢占
    /// 的 pane 对其永久隐形。
    #[test]
    fn create_window_first_attach_does_not_claim_unowned_panes() {
        let state = bare_state();
        let _ = spawn_local_test_pane(&state);
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            // First (and only) window attaches with create_window=true.
            guard.gui_clients.insert(
                1,
                GuiClientState {
                    window_id: 100,
                    proto: GUI_CHANNEL_VERSION,
                    tx: {
                        let (tx, _rx) = mpsc::sync_channel::<MuxToGui>(4);
                        tx
                    },
                },
            );
            guard.emit_gui_attach_changed(Some((100, false)), None);
            assert!(
                guard.panes.values().all(|p| p.window_id.is_none()),
                "create_window=true must not claim unowned panes"
            );
            // Claiming attach still claims (unchanged semantics).
            guard.gui_clients.insert(
                2,
                GuiClientState {
                    window_id: 200,
                    proto: GUI_CHANNEL_VERSION,
                    tx: {
                        let (tx, _rx) = mpsc::sync_channel::<MuxToGui>(4);
                        tx
                    },
                },
            );
            guard.emit_gui_attach_changed(Some((200, true)), None);
            assert!(
                guard.panes.values().all(|p| p.window_id == Some(200)),
                "attach-all window claims unowned panes"
            );
        }
    }

    /// F5-07:回放投递如实计数——只有真正入队的事件计 `replayed`,满队
    /// 即计 `dropped`(此前 try_send 失败仍 `replayed += 1` 虚报)。
    #[test]
    fn event_replay_counts_only_actually_queued_events() {
        let (tx, rx) = mpsc::sync_channel::<String>(2);
        let events: Vec<RpcEvent> = (1..=5)
            .map(|i| RpcEvent {
                event: "pane_created".into(),
                seq: i,
                ts: 0,
                data: serde_json::json!({ "pane_id": i }),
            })
            .collect();
        let filter: HashSet<String> = HashSet::from(["*".to_string()]);
        let (replayed, dropped) = replay_events_to_client(&tx, &filter, &events);
        assert_eq!(replayed, 2, "queue cap = 2");
        assert_eq!(dropped, 3);
        // Filter is honored alongside the honest counting.
        let (r2, d2) = {
            // Drain the queue first so the counting below starts from an
            // empty queue (still capped at 2).
            while rx.recv_timeout(Duration::from_millis(50)).is_ok() {}
            let narrow: HashSet<String> = HashSet::from(["pane_created".to_string()]);
            let other: Vec<RpcEvent> = vec![RpcEvent {
                event: "badge_changed".into(),
                seq: 9,
                ts: 0,
                data: serde_json::json!({}),
            }];
            let (a, b) = replay_events_to_client(&tx, &narrow, &other);
            assert_eq!(
                (a, b),
                (0, 0),
                "non-matching events are neither replayed nor dropped"
            );
            replay_events_to_client(&tx, &narrow, &events)
        };
        assert_eq!((r2, d2), (2, 3), "queue cap is 2: same honest split");
    }

    /// F5-08:屏帧事件零拷贝序列化形状与旧 `RpcEvent` 编码逐字节等价。
    #[test]
    fn screen_frame_wire_shape_matches_rpc_event_encoding() {
        let frame = MicaScreenFrame {
            pane_id: 3,
            seq: 11,
            screen_rev: 4,
            mode: crate::protocol::ScreenFrameMode::Append,
            cols: 80,
            rows: 24,
            cursor: crate::protocol::ScreenCursor {
                row: 1,
                col: 2,
                visible: true,
            },
            text: "hello\nworld\n".into(),
            total_lines: 30,
            truncated: false,
        };
        let legacy = RpcEvent {
            event: "screen_frame".into(),
            seq: 11,
            ts: 1234,
            data: serde_json::to_value(&frame).unwrap(),
        };
        let compact = serde_json::to_string(&ScreenFrameEventWire {
            event: "screen_frame",
            seq: 11,
            ts: 1234,
            data: &frame,
        })
        .unwrap();
        // Byte-level layouts differ only in JSON object key order (the old
        // `to_value` path round-tripped through a sorted BTreeMap) — the
        // decoded value must be identical for every consumer.
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&compact).unwrap(),
            serde_json::to_value(&legacy).unwrap(),
            "compact encoding must be semantically identical to the RpcEvent shape"
        );
    }

    /// F5-11:入站 `CtlRequest` 不再被静默丢弃——回 `CtlResponse`
    /// not_implemented 错误帧,让对端的 `recv_timeout` 立即失败。
    #[test]
    fn inbound_ctl_request_answers_not_implemented() {
        let state = bare_state();
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<TunnelFrame>(8);
        let mut stage = SshStage::Serving;
        let pong = AtomicU64::new(0);
        handle_ssh_tunnel_frame(
            &mut guard,
            "ssh:gpu-01",
            &cmd_tx,
            &pong,
            &mut stage,
            TunnelFrame::CtlRequest(RpcRequest {
                id: 55,
                method: "pane.list".into(),
                params: serde_json::json!({}),
            }),
        );
        drop(guard);
        match cmd_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ctl response")
        {
            TunnelFrame::CtlResponse(resp) => {
                assert_eq!(resp.id, 55);
                assert!(!resp.ok);
                assert_eq!(
                    resp.error.as_ref().map(|e| e.code.as_str()),
                    Some(err_code::NOT_IMPLEMENTED)
                );
            }
            other => panic!("expected CtlResponse, got {other:?}"),
        }
    }

    /// F5-11:`is_focused`/`is_active` 来自 GUI 焦点信号(ClearAttention),
    /// 非恒 false;聚焦被清除(pane 关闭)后回落 false。
    #[test]
    fn pane_info_reflects_focus_state() {
        let state = bare_state();
        let (pane_id, _writer) = spawn_local_test_pane(&state);
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.set_focused_pane(pane_id);
        let info = guard.panes.get(&pane_id).expect("pane").info();
        assert!(info.is_focused, "focused pane reports is_focused=true");
        assert!(info.is_active, "focused pane reports is_active=true");
        // Another pane becomes focused → the first one flips back to false.
        let (session, _r) = PtySession::spawn(default_shell_command(), 40, 10).expect("spawn");
        let other = ManagedPane {
            id: 2,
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
            title: "t".into(),
            custom_title: None,
            prompt_state: PromptState::Unknown,
            last_exit_code: None,
            exited: None,
            exited_at: None,
            is_focused: false,
            badge: None,
            progress: None,
            surface: Surface::new(ScreenSize::new(40, 10)),
            cols: 40,
            rows: 10,
            replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES),
            screen_rev: 1,
            out_seq: 0,
            backend: PaneBackend::Local {
                writer: session.writer_handle(),
                session,
            },
        };
        guard.panes.insert(2, other);
        guard.set_focused_pane(2);
        assert!(!guard.panes[&pane_id].info().is_focused);
        assert!(guard.panes[&2].info().is_focused);
        guard.clear_focus_if_pane(2);
        assert!(!guard.panes[&2].info().is_focused);
    }

    /// F5-06:token 校验框架(宽松默认)——server 有 token 时,带错 token
    /// 的 hello 一律拒绝;缺 token 在宽松模式放行、强制模式拒绝;正确 token
    /// 放行。无 token 配置时框架不生效。
    #[test]
    fn hello_token_framework_lenient_default_and_enforced() {
        // No token configured → framework inert.
        let state = bare_state();
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(guard.gui_hello_authorized(None));
        assert!(guard.gui_hello_authorized(Some("whatever")));
        drop(guard);

        // Token configured, lenient default.
        let state = bare_state();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.auth_token = Some("secret".into());
            guard.auth_enforced = false;
        }
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(guard.gui_hello_authorized(None), "lenient: no token ok");
        assert!(!guard.gui_hello_authorized(Some("wrong")));
        assert!(guard.gui_hello_authorized(Some("secret")));
        drop(guard);

        // Enforced mode rejects tokenless handshakes too.
        let state = bare_state();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.auth_token = Some("secret".into());
            guard.auth_enforced = true;
        }
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!guard.gui_hello_authorized(None));
        assert!(!guard.gui_hello_authorized(Some("wrong")));
        assert!(guard.gui_hello_authorized(Some("secret")));
    }
}
