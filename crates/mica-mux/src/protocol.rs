//! Mica × Conflux v2 JSON-RPC / NDJSON control plane schema (#209).
//!
//! Wire format: UTF-8 single-line JSON terminated by `\n` (NDJSON).
//! Requests carry `id`, responses echo `id`, and asynchronous server pushes carry `event` + `seq`.

use std::collections::BTreeMap;

use mica_core::ipc::{BadgeState, PaneBadge, PromptState, SplitDirection};
use serde::{Deserialize, Serialize};

/// Current control-plane protocol version negotiated via `hello`.
pub const PROTOCOL_VERSION: u32 = 2;

/// Default and minimum throttle intervals (ms) for `pane.subscribe_screen`.
pub const DEFAULT_SCREEN_THROTTLE_MS: u64 = 250;
pub const MIN_SCREEN_THROTTLE_MS: u64 = 100;
pub const DEFAULT_SCREEN_SCROLLBACK_LINES: usize = 200;
pub const DEFAULT_SCREEN_MAX_BYTES: usize = 128 * 1024;
pub const EVENT_RING_CAPACITY: usize = 1000;

/// Maximum single NDJSON frame size on the control plane (1 MiB).
pub const MAX_CTL_LINE_BYTES: usize = 1024 * 1024;

/// Maximum number of panes addressable by one `pane.broadcast_send` fan-out (#193).
pub const MAX_BROADCAST_PANES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicaDomainKind {
    Local,
    Wsl,
    SshMux,
    SshRaw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicaDomainState {
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicaPathStyle {
    Windows,
    Posix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicaPaneOwner {
    #[default]
    User,
    Conflux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicaDomainCapabilities {
    pub env_injection: bool,
    pub lossless_reconnect: bool,
    pub kitty_graphics: bool,
    pub process_inspect: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicaDomainInfo {
    pub domain_id: String,
    pub kind: MicaDomainKind,
    pub state: MicaDomainState,
    pub os: String,
    pub path_style: MicaPathStyle,
    pub hostname: Option<String>,
    pub rtt_ms: Option<u32>,
    pub capabilities: MicaDomainCapabilities,
}

impl MicaDomainInfo {
    pub fn local() -> Self {
        let path_style = if cfg!(windows) {
            MicaPathStyle::Windows
        } else {
            MicaPathStyle::Posix
        };
        Self {
            domain_id: "local".into(),
            kind: MicaDomainKind::Local,
            state: MicaDomainState::Connected,
            os: host_os().into(),
            path_style,
            hostname: local_hostname(),
            rtt_ms: Some(0),
            capabilities: MicaDomainCapabilities {
                env_injection: true,
                lossless_reconnect: true,
                kitty_graphics: !cfg!(windows),
                process_inspect: true,
            },
        }
    }
}

/// Host OS wire name (`windows` / `macos` / `linux` / `unknown`).
pub(crate) fn host_os() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// Best-effort local machine name for `hello` / domain descriptors.
pub(crate) fn local_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicaProgressKind {
    None,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicaProgressState {
    pub state: MicaProgressKind,
    pub value: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundProcess {
    pub pid: Option<u32>,
    pub name: Option<String>,
}

/// Full v2 Pane metadata matching `mica-conflux-v2-spec.md` §3.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicaPaneInfo {
    pub pane_id: u64,
    pub domain_id: String,
    pub domain_kind: MicaDomainKind,
    pub domain_state: MicaDomainState,
    pub path_style: MicaPathStyle,

    pub gui_attached: bool,
    pub window_id: Option<u64>,
    pub tab_index: Option<usize>,
    pub workspace_group: Option<String>,

    pub owner: MicaPaneOwner,
    pub metadata: BTreeMap<String, String>,

    pub pid: Option<u32>,
    pub foreground_process: Option<ForegroundProcess>,
    pub cwd: Option<String>,
    pub host_mapped_cwd: Option<String>,

    pub title: String,
    pub is_active: bool,
    pub is_focused: bool,
    pub is_quick_terminal: bool,
    pub prompt_state: PromptState,
    pub last_exit_code: Option<i32>,
    pub badge: Option<PaneBadge>,
    pub progress: Option<MicaProgressState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenFrameMode {
    Full,
    Append,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCursor {
    pub row: usize,
    pub col: usize,
    pub visible: bool,
}

/// ANSI-stripped pure-text screen stream payload matching `mica-conflux-v2-spec.md` §3.3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicaScreenFrame {
    pub pane_id: u64,
    pub seq: u64,
    pub screen_rev: u64,
    pub mode: ScreenFrameMode,
    pub cols: usize,
    pub rows: usize,
    pub cursor: ScreenCursor,
    pub text: String,
    pub total_lines: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnMode {
    Tab,
    Window,
    Split,
    #[default]
    Headless,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum PaneSignal {
    #[serde(alias = "sigint")]
    Sigint,
    #[serde(alias = "sigterm")]
    Sigterm,
    #[serde(alias = "eof")]
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneCloseReason {
    UserClosed,
    ProcessExit,
    ServerShutdown,
    DomainLost,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: &str, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(RpcError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcEvent {
    pub event: String,
    pub seq: u64,
    pub ts: u64,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol_version: u32,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub suppress_native_toast: bool,
    /// F5-06: per-daemon session token (written by the daemon to a
    /// user-private file; `MuxClient` attaches it automatically). `None` is
    /// accepted while the server runs in the default lenient mode.
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PaneListParams {
    #[serde(default)]
    pub domain_id: Option<String>,
    #[serde(default)]
    pub owner: Option<MicaPaneOwner>,
}

/// `domain.reconnect` parameters (#198 Part 1).
#[derive(Debug, Clone, Deserialize)]
pub struct DomainReconnectParams {
    pub domain_id: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PaneSpawnParams {
    #[serde(default)]
    pub domain_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mode: SpawnMode,
    #[serde(default)]
    pub split_from: Option<u64>,
    #[serde(default)]
    pub direction: Option<SplitDirection>,
    #[serde(default)]
    pub owner: MicaPaneOwner,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub workspace_group: Option<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
    /// Internal (#198 P1-3A): tunnel-spawned remote panes inject the *local*
    /// pane id so `$MICA_PANE_ID` inside the remote shell matches the pane the
    /// user addressed — while caller-supplied `env.MICA_PANE_ID` still fails
    /// with `invalid_params` (the public non-overridable contract holds).
    #[serde(default)]
    pub injected_mica_pane_id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaneFocusParams {
    pub pane_id: u64,
    #[serde(default = "default_true")]
    pub attach_gui: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaneCloseParams {
    pub pane_id: u64,
    #[serde(default)]
    pub graceful_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaneSendParams {
    pub pane_id: u64,
    pub text: String,
    #[serde(default)]
    pub literal: bool,
}

/// `pane.broadcast_send` parameters (#193): fan one input payload out to
/// multiple panes in a single request (ids deduplicated server-side, order kept).
#[derive(Debug, Clone, Deserialize)]
pub struct PaneBroadcastSendParams {
    pub pane_ids: Vec<u64>,
    pub text: String,
    #[serde(default)]
    pub literal: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaneSignalParams {
    pub pane_id: u64,
    pub signal: PaneSignal,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaneReadParams {
    pub pane_id: u64,
    #[serde(default)]
    pub scrollback: bool,
    #[serde(default)]
    pub lines: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubscribeScreenParams {
    pub pane_id: u64,
    #[serde(default)]
    pub throttle_ms: Option<u64>,
    #[serde(default)]
    pub scrollback_lines: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UnsubscribeScreenParams {
    pub pane_id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetBadgeParams {
    pub pane_id: u64,
    pub state: BadgeState,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub sticky: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetTitleParams {
    pub pane_id: u64,
    #[serde(default)]
    pub set: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetMetadataParams {
    pub pane_id: u64,
    pub patch: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct EventsSubscribeParams {
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub after_seq: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ShutdownParams {
    #[serde(default)]
    pub graceful_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointInfo {
    pub ctl_endpoint: String,
    pub running: bool,
    pub protocol_version: u32,
}

/// Standard error codes defined in `mica-conflux-v2-spec.md` §4.
pub mod err_code {
    pub const BAD_TARGET: &str = "bad_target";
    pub const DOMAIN_DISCONNECTED: &str = "domain_disconnected";
    pub const DOMAIN_UNSUPPORTED: &str = "domain_unsupported";
    pub const SPAWN_FAILED: &str = "spawn_failed";
    pub const PROTOCOL_MISMATCH: &str = "protocol_mismatch";
    pub const INVALID_PARAMS: &str = "invalid_params";
    pub const SHUTDOWN_IN_PROGRESS: &str = "shutdown_in_progress";
    pub const GUI_NOT_ATTACHED: &str = "gui_not_attached";
    /// F5-06: session token missing/invalid (enforced auth mode, or a
    /// supplied-but-wrong token in any mode).
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// F5-11: inbound tunnel `CtlRequest`s are logged and answered with this
    /// code instead of being dropped silently (the peer's `recv_timeout`
    /// fails fast instead of burning its full budget).
    pub const NOT_IMPLEMENTED: &str = "not_implemented";
}

/// Unix epoch milliseconds helper for event timestamps.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
