//! Internal binary framing protocol for the `mica-app` <-> `mica-mux` GUI channel (#194).
//!
//! Wire format: `[u8 tag][u32 le payload_len][payload bytes]`.
//! High-frequency PTY output (`PaneOutput`) and keyboard input (`PaneInput`) use compact
//! raw binary payloads (`[u64 le pane_id][raw bytes]`) with zero JSON/UTF-8 overhead;
//! lifecycle & metadata frames carry structured JSON payloads inside the same binary envelope.

use std::collections::VecDeque;
use std::io::{self, Read, Write};

use mica_core::ipc::{PaneBadge, SplitDirection};
use serde::{Deserialize, Serialize};

use crate::protocol::{MicaPaneInfo, MicaPaneOwner, MicaProgressState};
use crate::snapshot::SessionSnapshot;

/// Maximum binary GUI frame payload (16 MiB).
pub const MAX_GUI_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum raw PTY byte replay history retained per pane for instant GUI re-attach (512 KiB).
pub const PANE_REPLAY_RING_BYTES: usize = 512 * 1024;

/// GUI channel protocol version marker (F11-01). v2 adopts the seq-bearing
/// output/replay frame tags (`TAG_M2G_OUTPUT_SEQ` / `TAG_M2G_REPLAY_SEQ`):
/// server.rs stamps a per-pane monotone `seq` on every `PaneOutput` /
/// `PaneReplay` and the app detects gaps (dropped frames) to trigger its
/// `TransferPane`-to-self resync.
///
/// Capability handshake (8.6 residual #1, removes the release-lockstep
/// constraint): every `GuiToMux::Hello` carries `proto`, the maximum channel
/// version the client speaks. New clients (in-repo app) send
/// `GUI_CHANNEL_VERSION`; older binaries omit the field and decode as
/// `proto = 0` (`serde(default)`). The daemon records the negotiated value
/// per connection (`GuiClientState::proto`) and speaks the
/// `min(proto, GUI_CHANNEL_VERSION)` dialect: clients below v2 get
/// output/replay frames rewritten to `seq = 0`, which `write_mux_to_gui`
/// encodes on the legacy plain tags an old reader can decode. The daemon
/// keeps stamping and maintaining the per-pane counters either way — only
/// the wire encoding differs. Compatibility rules (both directions):
/// - new daemon → old app: old hellos negotiate the legacy dialect, so
///   every frame rides a tag the old `read_mux_to_gui` understands. A new
///   daemon is therefore fully attachable by an old released binary — no
///   lockstep required (mixed v1/v2 clients on one daemon each get their
///   own dialect).
/// - old daemon → new app: legacy plain tags decode with `seq = 0`, and the
///   app-side gap detector treats `seq == 0` as "no sequence information"
///   (never triggers gap detection).
pub const GUI_CHANNEL_VERSION: u32 = 2;

/// Whether a client that negotiated `proto` understands the v2 seq-bearing
/// output/replay tags. `Hello.proto` is a *maximum*-version declaration, so
/// any `proto >= GUI_CHANNEL_VERSION` client must tolerate the v2 dialect;
/// `0` (field absent — pre-handshake binaries) and any lower value get the
/// legacy plain tags. See [`GUI_CHANNEL_VERSION`].
pub fn proto_supports_seq(proto: u32) -> bool {
    proto >= GUI_CHANNEL_VERSION
}

/// Rewrite an outbound frame for a client that did NOT negotiate the v2 seq
/// channel ([`proto_supports_seq`] == false): output/replay frames are
/// re-stamped with `seq = 0`, which is exactly the "no sequence information"
/// encoding on the legacy plain tags. Non-output frames pass through
/// unchanged. The daemon-side per-pane counters keep advancing regardless —
/// this only changes what goes on the wire, never the bookkeeping.
pub fn strip_seq_for_legacy_client(msg: &MuxToGui) -> MuxToGui {
    match msg {
        MuxToGui::PaneOutput { pane_id, bytes, .. } => MuxToGui::PaneOutput {
            pane_id: *pane_id,
            seq: 0,
            bytes: bytes.clone(),
        },
        MuxToGui::PaneReplay { pane_id, bytes, .. } => MuxToGui::PaneReplay {
            pane_id: *pane_id,
            seq: 0,
            bytes: bytes.clone(),
        },
        other => other.clone(),
    }
}

/// Daemon-side grid clamp lower bound for cols (F11-02). server.rs clamps
/// every `PaneResize` / `SpawnPane` to `10..=GRID_COLS_MAX`; the app must
/// pre-clamp with [`clamp_grid`] so its local Surface stays in lockstep —
/// otherwise an unclamped app grid (ultra-wide / tiny font) diverges from
/// the daemon-authoritative grid forever (never converges on re-hydrate).
pub const GRID_COLS_MIN: u16 = 10;
/// Daemon-side grid clamp upper bound for cols (F11-02). See [`GRID_COLS_MIN`].
pub const GRID_COLS_MAX: u16 = 500;
/// Daemon-side grid clamp lower bound for rows (F11-02). See [`GRID_COLS_MIN`].
pub const GRID_ROWS_MIN: u16 = 4;
/// Daemon-side grid clamp upper bound for rows (F11-02). See [`GRID_COLS_MIN`].
pub const GRID_ROWS_MAX: u16 = 200;

/// Clamp a `(cols, rows)` grid to the daemon-side limits (F11-02).
pub fn clamp_grid(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(GRID_COLS_MIN, GRID_COLS_MAX),
        rows.clamp(GRID_ROWS_MIN, GRID_ROWS_MAX),
    )
}

/// Bounded FIFO byte ring retaining recent raw PTY output for lossless visual re-attach.
#[derive(Debug, Clone)]
pub struct RawOutputRing {
    buf: VecDeque<u8>,
    cap: usize,
}

impl RawOutputRing {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            cap: cap.max(1024),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.cap {
            self.buf.clear();
            let tail = &bytes[bytes.len() - self.cap..];
            self.buf.extend(tail);
            return;
        }
        let overflow = (self.buf.len() + bytes.len()).saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(bytes);
    }

    pub fn snapshot(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

/// Initial state of one live pane delivered to an attaching GUI client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachedPaneState {
    pub info: MicaPaneInfo,
    pub cols: u16,
    pub rows: u16,
    /// Raw VT output replay bytes (base64-free via byte array or separate binary frames;
    /// sent via dedicated `MuxToGui::PaneReplay` binary frame right after `GuiSnapshot`!).
    #[serde(default)]
    pub exited: Option<u32>,
}

/// Request sent by GUI to spawn a new mux-owned pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuiSpawnRequest {
    pub request_id: u64,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    /// Target domain (T6): `None` / empty = `local`; `wsl:<distro>` spawns a
    /// tunneled WSL pane. Wire-compatible — older clients simply omit it.
    #[serde(default)]
    pub domain_id: Option<String>,
    #[serde(default)]
    pub owner: MicaPaneOwner,
    #[serde(default)]
    pub split_from: Option<u64>,
    #[serde(default)]
    pub direction: Option<SplitDirection>,
}

/// Messages sent from `mica-app` (GUI client) -> `mica-mux` (daemon).
#[derive(Debug, Clone)]
pub enum GuiToMux {
    /// Initial handshake registering a GUI window on the binary channel.
    /// `create_window = true` (Phase C) requests a dedicated fresh window slot:
    /// the server sends an empty Snapshot (no pane duplication) instead of
    /// attaching every existing pane. `false` preserves the legacy attach-all
    /// behavior for single-window / first attach.
    /// `token` (F5-06) authenticates against the daemon's session token;
    /// `None` is accepted while the daemon runs in the lenient default mode.
    /// `proto` (8.6 residual #1) is the seq-capability handshake: the
    /// maximum GUI channel version the client speaks. New clients send
    /// [`GUI_CHANNEL_VERSION`]; older binaries omit the field and decode as
    /// `0`, which keeps them on the legacy output/replay tags (the daemon
    /// maintains its per-pane counters either way — only the wire encoding
    /// differs). This is what removes the daemon/app release-lockstep
    /// constraint: an old released binary can attach a new daemon.
    Hello {
        window_id: u64,
        focus_pane_id: Option<u64>,
        create_window: bool,
        #[allow(dead_code)]
        token: Option<String>,
        proto: u32,
    },
    /// High-frequency keyboard/paste bytes to write directly to a pane's PTY.
    PaneInput { pane_id: u64, bytes: Vec<u8> },
    /// Commit a new grid size (cols × rows) to a pane's PTY + Surface.
    PaneResize { pane_id: u64, cols: u16, rows: u16 },
    /// Spawn a new mux-owned pane (new tab / split from GUI).
    SpawnPane(GuiSpawnRequest),
    /// Explicitly kill a pane (user clicked tab/split `×`).
    ClosePane { pane_id: u64 },
    /// Persist latest tab/split/zoom layout snapshot.
    SaveLayout(SessionSnapshot),
    /// Graceful window `×` Detach: NEVER kills panes, emits `gui_attach_changed`.
    Detach { window_id: u64 },
    /// Clear attention badge when user focuses a pane in GUI.
    ///
    /// L8 semantic contract: this is also the daemon's **only real focus
    /// signal** — it drives `MicaPaneInfo.is_focused` / `is_active` (F5-11).
    /// Send it *unconditionally on every focus change* (pane → pane, in and
    /// out of the window); do not gate it on the pane carrying an attention
    /// badge, or most focus events never reach the daemon and the daemon-side
    /// focus pointer goes stale. The daemon treats the frame as
    /// "focus + non-sticky badge cleanup".
    ClearAttention { pane_id: u64 },
    /// Move a mux pane's ownership to another GUI window (Phase C tab tear-off /
    /// transfer): the daemon re-points `pane.window_id` so subsequent output,
    /// resize, close and layout save route to the new owner.
    TransferPane { pane_id: u64, target_window_id: u64 },
}

/// Messages sent from `mica-mux` (daemon) -> `mica-app` (GUI client).
#[derive(Debug, Clone)]
pub enum MuxToGui {
    /// Initial full snapshot of all live panes + persisted layout on attach.
    Snapshot {
        window_id: u64,
        panes: Vec<AttachedPaneState>,
        layout: Option<SessionSnapshot>,
        focus_pane_id: Option<u64>,
    },
    /// Raw VT byte replay for one pane immediately after `Snapshot` (or after
    /// a transfer / resync request). `seq` (F11-01) is the pane's monotone
    /// output sequence stamp; `0` = legacy frame without sequence info.
    /// Replays are resync boundaries: the app resets its per-pane expectation
    /// to `seq + 1` instead of gap-detecting against the previous value.
    PaneReplay {
        pane_id: u64,
        seq: u64,
        bytes: Vec<u8>,
    },
    /// High-frequency live raw PTY output chunk for one pane. `seq` (F11-01)
    /// is per-pane monotone; a jump against the app's expectation means the
    /// daemon dropped frames (its outbound queue overflowed) and the pane is
    /// desynced. `0` = legacy frame without sequence info (never detected).
    PaneOutput {
        pane_id: u64,
        seq: u64,
        bytes: Vec<u8>,
    },
    /// Response to `GuiToMux::SpawnPane` (or pane created via control plane with GUI mode).
    PaneCreated {
        request_id: Option<u64>,
        pane: Box<AttachedPaneState>,
        split_from: Option<u64>,
        direction: Option<SplitDirection>,
    },
    /// Spawn failed response for a GUI spawn request.
    SpawnError { request_id: u64, message: String },
    /// Pane child process exited (still visible until user closes or restarts).
    PaneExited { pane_id: u64, exit_code: u32 },
    /// Pane closed (via control plane `pane.close` or another GUI window).
    PaneClosed { pane_id: u64, reason: String },
    /// Metadata update (`pane.set_title` / `pane.set_badge` / OSC 9;4 progress changes).
    PaneMetaUpdated {
        pane_id: u64,
        title: String,
        badge: Option<PaneBadge>,
        /// OSC 9;4 progress snapshot (#199); `None` until the pane first reports one.
        progress: Option<MicaProgressState>,
    },
    /// Control-plane `pane.focus(pane_id, attach_gui=true)` directive to focus/restore window.
    FocusPane { pane_id: u64 },
    /// Daemon shutting down gracefully.
    ServerShutdown,
}

// Wire tags: 0x01..=0x0F GuiToMux; 0x10..=0x1F MuxToGui.
const TAG_G2M_HELLO: u8 = 0x01;
const TAG_G2M_INPUT: u8 = 0x02;
const TAG_G2M_RESIZE: u8 = 0x03;
const TAG_G2M_SPAWN: u8 = 0x04;
const TAG_G2M_CLOSE_PANE: u8 = 0x05;
const TAG_G2M_SAVE_LAYOUT: u8 = 0x06;
const TAG_G2M_DETACH: u8 = 0x07;
const TAG_G2M_CLEAR_ATTENTION: u8 = 0x08;
const TAG_G2M_TRANSFER_PANE: u8 = 0x09;

const TAG_M2G_SNAPSHOT: u8 = 0x10;
const TAG_M2G_REPLAY: u8 = 0x11;
const TAG_M2G_OUTPUT: u8 = 0x12;
const TAG_M2G_PANE_CREATED: u8 = 0x13;
const TAG_M2G_SPAWN_ERROR: u8 = 0x14;
const TAG_M2G_PANE_EXITED: u8 = 0x15;
const TAG_M2G_PANE_CLOSED: u8 = 0x16;
const TAG_M2G_PANE_META: u8 = 0x17;
const TAG_M2G_FOCUS_PANE: u8 = 0x18;
const TAG_M2G_SHUTDOWN: u8 = 0x19;
/// F11-01 seq-bearing output frame (v2): payload `[u64 pane_id][u64 seq][bytes]`.
/// Reserved for a daemon that stamps per-pane output sequence numbers so the
/// app can detect dropped frames (`try_send` overflow) and request resync.
const TAG_M2G_OUTPUT_SEQ: u8 = 0x1A;
/// F11-01 seq-bearing replay frame (v2): same payload layout as `TAG_M2G_OUTPUT_SEQ`.
const TAG_M2G_REPLAY_SEQ: u8 = 0x1B;

fn write_raw_frame<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_GUI_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "GUI binary frame exceeds MAX_GUI_FRAME_BYTES",
        ));
    }
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

fn write_pane_bytes_frame<W: Write>(
    w: &mut W,
    tag: u8,
    pane_id: u64,
    bytes: &[u8],
) -> io::Result<()> {
    let total = 8usize.saturating_add(bytes.len());
    if total > MAX_GUI_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "GUI binary frame exceeds MAX_GUI_FRAME_BYTES",
        ));
    }
    let mut hdr = [0u8; 13];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(total as u32).to_le_bytes());
    hdr[5..13].copy_from_slice(&pane_id.to_le_bytes());
    w.write_all(&hdr)?;
    if !bytes.is_empty() {
        w.write_all(bytes)?;
    }
    w.flush()
}

/// F11-01 seq-frame codec: `[u64 pane_id][u64 seq][raw bytes]`.
fn write_pane_seq_frame<W: Write>(
    w: &mut W,
    tag: u8,
    pane_id: u64,
    seq: u64,
    bytes: &[u8],
) -> io::Result<()> {
    let total = 16usize.saturating_add(bytes.len());
    if total > MAX_GUI_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "GUI binary frame exceeds MAX_GUI_FRAME_BYTES",
        ));
    }
    let mut hdr = [0u8; 21];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(total as u32).to_le_bytes());
    hdr[5..13].copy_from_slice(&pane_id.to_le_bytes());
    hdr[13..21].copy_from_slice(&seq.to_le_bytes());
    w.write_all(&hdr)?;
    if !bytes.is_empty() {
        w.write_all(bytes)?;
    }
    w.flush()
}

/// Write a seq-bearing `PaneOutput` frame (F11-01). Daemon-side adoption
/// point: server.rs's output router calls this instead of the plain
/// `MuxToGui::PaneOutput` encode once it stamps per-pane sequence numbers.
pub fn write_pane_output_seq<W: Write>(
    w: &mut W,
    pane_id: u64,
    seq: u64,
    bytes: &[u8],
) -> io::Result<()> {
    write_pane_seq_frame(w, TAG_M2G_OUTPUT_SEQ, pane_id, seq, bytes)
}

/// Write a seq-bearing `PaneReplay` frame (F11-01). See [`write_pane_output_seq`].
pub fn write_pane_replay_seq<W: Write>(
    w: &mut W,
    pane_id: u64,
    seq: u64,
    bytes: &[u8],
) -> io::Result<()> {
    write_pane_seq_frame(w, TAG_M2G_REPLAY_SEQ, pane_id, seq, bytes)
}

/// Decode a seq-frame payload into `(pane_id, seq, bytes)`.
fn decode_pane_seq_payload(payload: &[u8]) -> io::Result<(u64, u64, &[u8])> {
    if payload.len() < 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "seq pane byte frame shorter than 16 bytes",
        ));
    }
    let pane_id = u64::from_le_bytes(payload[..8].try_into().unwrap());
    let seq = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    Ok((pane_id, seq, &payload[16..]))
}

fn read_raw_frame<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    let mut filled = 0;
    while filled < hdr.len() {
        match r.read(&mut hdr[filled..])? {
            0 => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated GUI binary frame header",
                ));
            }
            n => filled += n,
        }
    }
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_GUI_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GUI binary frame exceeds MAX_GUI_FRAME_BYTES",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Some((tag, payload)))
}

fn decode_pane_bytes(payload: Vec<u8>) -> io::Result<(u64, Vec<u8>)> {
    if payload.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pane byte frame shorter than 8 bytes",
        ));
    }
    let pane_id = u64::from_le_bytes(payload[..8].try_into().unwrap());
    let bytes = payload[8..].to_vec();
    Ok((pane_id, bytes))
}

fn to_json_bytes<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

fn from_json_bytes<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[derive(Serialize, Deserialize)]
struct HelloWire {
    window_id: u64,
    focus_pane_id: Option<u64>,
    /// Phase C dedicated-window attach; older clients omit it (`false`).
    #[serde(default)]
    create_window: bool,
    /// F5-06 session token; older clients omit it (`None` = lenient default).
    #[serde(default)]
    token: Option<String>,
    /// 8.6 residual #1 seq-capability handshake; older clients omit it
    /// (`0` = legacy output/replay tags). See [`GUI_CHANNEL_VERSION`].
    #[serde(default)]
    proto: u32,
}

#[derive(Serialize, Deserialize)]
struct SnapshotWire {
    window_id: u64,
    panes: Vec<AttachedPaneState>,
    layout: Option<SessionSnapshot>,
    focus_pane_id: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct PaneCreatedWire {
    request_id: Option<u64>,
    pane: AttachedPaneState,
    split_from: Option<u64>,
    direction: Option<SplitDirection>,
}

#[derive(Serialize, Deserialize)]
struct SpawnErrorWire {
    request_id: u64,
    message: String,
}

#[derive(Serialize, Deserialize)]
struct PaneClosedWire {
    pane_id: u64,
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct PaneMetaWire {
    pane_id: u64,
    title: String,
    badge: Option<PaneBadge>,
    /// Older daemons omit this field; `serde(default)` keeps decoding backwards-compatible.
    #[serde(default)]
    progress: Option<MicaProgressState>,
}

pub fn write_gui_to_mux<W: Write>(w: &mut W, msg: &GuiToMux) -> io::Result<()> {
    match msg {
        GuiToMux::Hello {
            window_id,
            focus_pane_id,
            create_window,
            token,
            proto,
        } => {
            let p = to_json_bytes(&HelloWire {
                window_id: *window_id,
                focus_pane_id: *focus_pane_id,
                create_window: *create_window,
                token: token.clone(),
                proto: *proto,
            })?;
            write_raw_frame(w, TAG_G2M_HELLO, &p)
        }
        GuiToMux::PaneInput { pane_id, bytes } => {
            write_pane_bytes_frame(w, TAG_G2M_INPUT, *pane_id, bytes)
        }
        GuiToMux::PaneResize {
            pane_id,
            cols,
            rows,
        } => {
            let mut p = [0u8; 12];
            p[..8].copy_from_slice(&pane_id.to_le_bytes());
            p[8..10].copy_from_slice(&cols.to_le_bytes());
            p[10..12].copy_from_slice(&rows.to_le_bytes());
            write_raw_frame(w, TAG_G2M_RESIZE, &p)
        }
        GuiToMux::SpawnPane(req) => write_raw_frame(w, TAG_G2M_SPAWN, &to_json_bytes(req)?),
        GuiToMux::ClosePane { pane_id } => {
            write_raw_frame(w, TAG_G2M_CLOSE_PANE, &pane_id.to_le_bytes())
        }
        GuiToMux::SaveLayout(snap) => {
            write_raw_frame(w, TAG_G2M_SAVE_LAYOUT, &to_json_bytes(snap)?)
        }
        GuiToMux::Detach { window_id } => {
            write_raw_frame(w, TAG_G2M_DETACH, &window_id.to_le_bytes())
        }
        GuiToMux::ClearAttention { pane_id } => {
            write_raw_frame(w, TAG_G2M_CLEAR_ATTENTION, &pane_id.to_le_bytes())
        }
        GuiToMux::TransferPane {
            pane_id,
            target_window_id,
        } => {
            let mut p = [0u8; 16];
            p[..8].copy_from_slice(&pane_id.to_le_bytes());
            p[8..].copy_from_slice(&target_window_id.to_le_bytes());
            write_raw_frame(w, TAG_G2M_TRANSFER_PANE, &p)
        }
    }
}

pub fn read_gui_to_mux<R: Read>(r: &mut R) -> io::Result<Option<GuiToMux>> {
    let Some((tag, payload)) = read_raw_frame(r)? else {
        return Ok(None);
    };
    let msg = match tag {
        TAG_G2M_HELLO => {
            let w: HelloWire = from_json_bytes(&payload)?;
            GuiToMux::Hello {
                window_id: w.window_id,
                focus_pane_id: w.focus_pane_id,
                create_window: w.create_window,
                token: w.token,
                proto: w.proto,
            }
        }
        TAG_G2M_INPUT => {
            let (pane_id, bytes) = decode_pane_bytes(payload)?;
            GuiToMux::PaneInput { pane_id, bytes }
        }
        TAG_G2M_RESIZE => {
            if payload.len() != 12 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid resize payload",
                ));
            }
            GuiToMux::PaneResize {
                pane_id: u64::from_le_bytes(payload[..8].try_into().unwrap()),
                cols: u16::from_le_bytes(payload[8..10].try_into().unwrap()),
                rows: u16::from_le_bytes(payload[10..12].try_into().unwrap()),
            }
        }
        TAG_G2M_SPAWN => GuiToMux::SpawnPane(from_json_bytes(&payload)?),
        TAG_G2M_CLOSE_PANE => {
            if payload.len() != 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid close_pane payload",
                ));
            }
            GuiToMux::ClosePane {
                pane_id: u64::from_le_bytes(payload.try_into().unwrap()),
            }
        }
        TAG_G2M_SAVE_LAYOUT => GuiToMux::SaveLayout(from_json_bytes(&payload)?),
        TAG_G2M_DETACH => {
            if payload.len() != 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid detach payload",
                ));
            }
            GuiToMux::Detach {
                window_id: u64::from_le_bytes(payload.try_into().unwrap()),
            }
        }
        TAG_G2M_CLEAR_ATTENTION => {
            if payload.len() != 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid clear_attention payload",
                ));
            }
            GuiToMux::ClearAttention {
                pane_id: u64::from_le_bytes(payload.try_into().unwrap()),
            }
        }
        TAG_G2M_TRANSFER_PANE => {
            if payload.len() != 16 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid transfer_pane payload",
                ));
            }
            GuiToMux::TransferPane {
                pane_id: u64::from_le_bytes(payload[..8].try_into().unwrap()),
                target_window_id: u64::from_le_bytes(payload[8..].try_into().unwrap()),
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown GuiToMux tag 0x{other:02x}"),
            ));
        }
    };
    Ok(Some(msg))
}

pub fn write_mux_to_gui<W: Write>(w: &mut W, msg: &MuxToGui) -> io::Result<()> {
    match msg {
        MuxToGui::Snapshot {
            window_id,
            panes,
            layout,
            focus_pane_id,
        } => {
            let p = to_json_bytes(&SnapshotWire {
                window_id: *window_id,
                panes: panes.clone(),
                layout: layout.clone(),
                focus_pane_id: *focus_pane_id,
            })?;
            write_raw_frame(w, TAG_M2G_SNAPSHOT, &p)
        }
        MuxToGui::PaneReplay {
            pane_id,
            seq,
            bytes,
        } => {
            // F11-01: seq-bearing frames ride the reserved v2 tags; a frame
            // without a seq (`0`) stays on the legacy tags so old readers
            // keep decoding it unchanged.
            if *seq == 0 {
                write_pane_bytes_frame(w, TAG_M2G_REPLAY, *pane_id, bytes)
            } else {
                write_pane_replay_seq(w, *pane_id, *seq, bytes)
            }
        }
        MuxToGui::PaneOutput {
            pane_id,
            seq,
            bytes,
        } => {
            if *seq == 0 {
                write_pane_bytes_frame(w, TAG_M2G_OUTPUT, *pane_id, bytes)
            } else {
                write_pane_output_seq(w, *pane_id, *seq, bytes)
            }
        }
        MuxToGui::PaneCreated {
            request_id,
            pane,
            split_from,
            direction,
        } => {
            let p = to_json_bytes(&PaneCreatedWire {
                request_id: *request_id,
                pane: (**pane).clone(),
                split_from: *split_from,
                direction: *direction,
            })?;
            write_raw_frame(w, TAG_M2G_PANE_CREATED, &p)
        }
        MuxToGui::SpawnError {
            request_id,
            message,
        } => {
            let p = to_json_bytes(&SpawnErrorWire {
                request_id: *request_id,
                message: message.clone(),
            })?;
            write_raw_frame(w, TAG_M2G_SPAWN_ERROR, &p)
        }
        MuxToGui::PaneExited { pane_id, exit_code } => {
            let mut p = [0u8; 12];
            p[..8].copy_from_slice(&pane_id.to_le_bytes());
            p[8..12].copy_from_slice(&exit_code.to_le_bytes());
            write_raw_frame(w, TAG_M2G_PANE_EXITED, &p)
        }
        MuxToGui::PaneClosed { pane_id, reason } => {
            let p = to_json_bytes(&PaneClosedWire {
                pane_id: *pane_id,
                reason: reason.clone(),
            })?;
            write_raw_frame(w, TAG_M2G_PANE_CLOSED, &p)
        }
        MuxToGui::PaneMetaUpdated {
            pane_id,
            title,
            badge,
            progress,
        } => {
            let p = to_json_bytes(&PaneMetaWire {
                pane_id: *pane_id,
                title: title.clone(),
                badge: badge.clone(),
                progress: *progress,
            })?;
            write_raw_frame(w, TAG_M2G_PANE_META, &p)
        }
        MuxToGui::FocusPane { pane_id } => {
            write_raw_frame(w, TAG_M2G_FOCUS_PANE, &pane_id.to_le_bytes())
        }
        MuxToGui::ServerShutdown => write_raw_frame(w, TAG_M2G_SHUTDOWN, &[]),
    }
}

pub fn read_mux_to_gui<R: Read>(r: &mut R) -> io::Result<Option<MuxToGui>> {
    let Some((tag, payload)) = read_raw_frame(r)? else {
        return Ok(None);
    };
    let msg = match tag {
        TAG_M2G_SNAPSHOT => {
            let w: SnapshotWire = from_json_bytes(&payload)?;
            MuxToGui::Snapshot {
                window_id: w.window_id,
                panes: w.panes,
                layout: w.layout,
                focus_pane_id: w.focus_pane_id,
            }
        }
        TAG_M2G_REPLAY => {
            let (pane_id, bytes) = decode_pane_bytes(payload)?;
            // Legacy daemon frame (no seq): decode with `seq = 0` so the app's
            // gap detector treats it as "no sequence information".
            MuxToGui::PaneReplay {
                pane_id,
                seq: 0,
                bytes,
            }
        }
        TAG_M2G_OUTPUT => {
            let (pane_id, bytes) = decode_pane_bytes(payload)?;
            MuxToGui::PaneOutput {
                pane_id,
                seq: 0,
                bytes,
            }
        }
        TAG_M2G_OUTPUT_SEQ | TAG_M2G_REPLAY_SEQ => {
            // F11-01: the seq survives the decode layer (kept in the enum
            // variants) so the app can do per-pane gap detection over the
            // daemon's monotone output stamps.
            let (pane_id, seq, bytes) = decode_pane_seq_payload(&payload)?;
            if tag == TAG_M2G_OUTPUT_SEQ {
                MuxToGui::PaneOutput {
                    pane_id,
                    seq,
                    bytes: bytes.to_vec(),
                }
            } else {
                MuxToGui::PaneReplay {
                    pane_id,
                    seq,
                    bytes: bytes.to_vec(),
                }
            }
        }
        TAG_M2G_PANE_CREATED => {
            let w: PaneCreatedWire = from_json_bytes(&payload)?;
            MuxToGui::PaneCreated {
                request_id: w.request_id,
                pane: Box::new(w.pane),
                split_from: w.split_from,
                direction: w.direction,
            }
        }
        TAG_M2G_SPAWN_ERROR => {
            let w: SpawnErrorWire = from_json_bytes(&payload)?;
            MuxToGui::SpawnError {
                request_id: w.request_id,
                message: w.message,
            }
        }
        TAG_M2G_PANE_EXITED => {
            if payload.len() != 12 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid pane_exited payload",
                ));
            }
            MuxToGui::PaneExited {
                pane_id: u64::from_le_bytes(payload[..8].try_into().unwrap()),
                exit_code: u32::from_le_bytes(payload[8..12].try_into().unwrap()),
            }
        }
        TAG_M2G_PANE_CLOSED => {
            let w: PaneClosedWire = from_json_bytes(&payload)?;
            MuxToGui::PaneClosed {
                pane_id: w.pane_id,
                reason: w.reason,
            }
        }
        TAG_M2G_PANE_META => {
            let w: PaneMetaWire = from_json_bytes(&payload)?;
            MuxToGui::PaneMetaUpdated {
                pane_id: w.pane_id,
                title: w.title,
                badge: w.badge,
                progress: w.progress,
            }
        }
        TAG_M2G_FOCUS_PANE => {
            if payload.len() != 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid focus_pane payload",
                ));
            }
            MuxToGui::FocusPane {
                pane_id: u64::from_le_bytes(payload.try_into().unwrap()),
            }
        }
        TAG_M2G_SHUTDOWN => MuxToGui::ServerShutdown,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown MuxToGui tag 0x{other:02x}"),
            ));
        }
    };
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn binary_gui_frames_roundtrip_input_output_resize_and_detach() {
        let mut wire = Vec::new();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::Hello {
                window_id: 7,
                focus_pane_id: Some(42),
                create_window: false,
                token: None,
                proto: GUI_CHANNEL_VERSION,
            },
        )
        .unwrap();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::PaneInput {
                pane_id: 42,
                bytes: b"\x1b[Ahello".to_vec(),
            },
        )
        .unwrap();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::PaneResize {
                pane_id: 42,
                cols: 120,
                rows: 36,
            },
        )
        .unwrap();
        write_gui_to_mux(&mut wire, &GuiToMux::Detach { window_id: 7 }).unwrap();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::TransferPane {
                pane_id: 42,
                target_window_id: 9,
            },
        )
        .unwrap();

        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::Hello {
                window_id: 7,
                focus_pane_id: Some(42),
                create_window: false,
                token: None,
                proto: GUI_CHANNEL_VERSION,
            })
        ));
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::PaneInput { pane_id: 42, bytes }) if bytes == b"\x1b[Ahello"
        ));
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::PaneResize {
                pane_id: 42,
                cols: 120,
                rows: 36
            })
        ));
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::Detach { window_id: 7 })
        ));
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::TransferPane {
                pane_id: 42,
                target_window_id: 9
            })
        ));
        assert!(read_gui_to_mux(&mut cur).unwrap().is_none());
    }

    /// Phase C:Hello 携带 create_window 往返;老客户端 Hello(无该字段)
    /// 解码兜 false —— 保留 attach-all 语义。F5-06:token 字段往返,老帧
    /// 解码兜 None。8.6 残余 #1:proto 字段往返,老帧解码兜 0。
    #[test]
    fn hello_create_window_roundtrips_and_legacy_decodes_false() {
        let mut wire = Vec::new();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::Hello {
                window_id: 12,
                focus_pane_id: None,
                create_window: true,
                token: Some("feedface".into()),
                proto: GUI_CHANNEL_VERSION,
            },
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::Hello {
                window_id: 12,
                focus_pane_id: None,
                create_window: true,
                token: Some(t),
                proto: GUI_CHANNEL_VERSION,
            }) if t == "feedface"
        ));

        let legacy = br#"{"window_id":12,"focus_pane_id":null}"#;
        let w: HelloWire = serde_json::from_slice(legacy).expect("legacy HelloWire");
        assert!(!w.create_window);
        assert_eq!(w.token, None, "legacy frames carry no token");
        assert_eq!(w.proto, 0, "legacy frames carry no proto (legacy dialect)");
    }

    /// 8.6 残余 #1:seq 能力握手。proto=2 的 hello 往返保留;无 proto 的
    /// 旧发布二进制 hello 解码为 proto=0 且 `proto_supports_seq` 判 false;
    /// 未来客户端声明更高版本仍视为 v2 兼容(max-version 语义)。
    #[test]
    fn hello_proto_handshake_negotiates_and_legacy_decodes_zero() {
        // New client: explicit proto roundtrips.
        let mut wire = Vec::new();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::Hello {
                window_id: 1,
                focus_pane_id: None,
                create_window: false,
                token: None,
                proto: 2,
            },
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_gui_to_mux(&mut cur).unwrap(),
            Some(GuiToMux::Hello { proto: 2, .. })
        ));

        // Old released binary: hello JSON without `proto` decodes as 0.
        let legacy = br#"{"window_id":9,"focus_pane_id":null,"create_window":false,"token":null}"#;
        let w: HelloWire = serde_json::from_slice(legacy).expect("legacy HelloWire");
        assert_eq!(w.proto, 0);
        assert!(
            !proto_supports_seq(w.proto),
            "legacy hello gets the legacy dialect"
        );
        assert!(proto_supports_seq(2));
        assert!(
            proto_supports_seq(3),
            "proto is a max-version declaration: higher is still v2-capable"
        );
    }

    /// 8.6 残余 #1:同一 daemon 混连新旧客户端各得其所——legacy 视图的
    /// 输出/重放帧(seq 归零)编到 legacy tag(v2 保留 tag 对旧 reader 是
    /// hard break),proto>=2 客户端的帧编到 v2 seq tag;计数器不受影响
    /// (归零只改 wire 编码,不改 daemon 记账)。
    #[test]
    fn seq_frames_for_legacy_clients_stay_on_legacy_tags() {
        let out = MuxToGui::PaneOutput {
            pane_id: 9,
            seq: 3,
            bytes: b"live".to_vec(),
        };
        let replay = MuxToGui::PaneReplay {
            pane_id: 9,
            seq: 4,
            bytes: b"hist".to_vec(),
        };

        // Legacy dialect: seq rewritten to 0 → encode picks the plain tags.
        let mut wire = Vec::new();
        write_mux_to_gui(&mut wire, &strip_seq_for_legacy_client(&out)).unwrap();
        write_mux_to_gui(&mut wire, &strip_seq_for_legacy_client(&replay)).unwrap();
        let mut cur = Cursor::new(wire);
        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_OUTPUT, "legacy client output must ride 0x12");
        let (pane_id, bytes) = decode_pane_bytes(payload).unwrap();
        assert_eq!((pane_id, bytes), (9, b"live".to_vec()));
        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_REPLAY, "legacy client replay must ride 0x11");
        let (pane_id, bytes) = decode_pane_bytes(payload).unwrap();
        assert_eq!((pane_id, bytes), (9, b"hist".to_vec()));

        // v2 dialect: untouched frames keep riding the seq tags.
        let mut wire = Vec::new();
        write_mux_to_gui(&mut wire, &out).unwrap();
        write_mux_to_gui(&mut wire, &replay).unwrap();
        let mut cur = Cursor::new(wire);
        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_OUTPUT_SEQ);
        assert_eq!(decode_pane_seq_payload(&payload).unwrap().1, 3);
        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_REPLAY_SEQ);
        assert_eq!(decode_pane_seq_payload(&payload).unwrap().1, 4);

        // Non-output frames pass through the legacy rewrite unchanged.
        let shutdown = strip_seq_for_legacy_client(&MuxToGui::ServerShutdown);
        assert!(matches!(shutdown, MuxToGui::ServerShutdown));
    }

    #[test]
    fn pane_meta_updated_roundtrips_progress_and_decodes_legacy_frames() {
        use crate::protocol::MicaProgressKind;

        // Roundtrip with a progress payload (#199).
        let mut wire = Vec::new();
        write_mux_to_gui(
            &mut wire,
            &MuxToGui::PaneMetaUpdated {
                pane_id: 42,
                title: "deploy".into(),
                badge: None,
                progress: Some(MicaProgressState {
                    state: MicaProgressKind::Normal,
                    value: Some(65),
                }),
            },
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_mux_to_gui(&mut cur).unwrap(),
            Some(MuxToGui::PaneMetaUpdated {
                pane_id: 42,
                title,
                badge: None,
                progress: Some(MicaProgressState {
                    state: MicaProgressKind::Normal,
                    value: Some(65),
                }),
            }) if title == "deploy"
        ));
        assert!(read_mux_to_gui(&mut cur).unwrap().is_none());

        // Cleared-progress frame still roundtrips (explicit none-state).
        let mut wire = Vec::new();
        write_mux_to_gui(
            &mut wire,
            &MuxToGui::PaneMetaUpdated {
                pane_id: 42,
                title: "deploy".into(),
                badge: None,
                progress: Some(MicaProgressState {
                    state: MicaProgressKind::None,
                    value: None,
                }),
            },
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_mux_to_gui(&mut cur).unwrap(),
            Some(MuxToGui::PaneMetaUpdated {
                progress: Some(MicaProgressState {
                    state: MicaProgressKind::None,
                    value: None,
                }),
                ..
            })
        ));

        // Legacy daemon frames without `progress` decode to None (serde default).
        let legacy = br#"{"pane_id":42,"title":"old","badge":null}"#;
        let w: PaneMetaWire = serde_json::from_slice(legacy).expect("legacy PaneMetaWire");
        assert_eq!(w.progress, None);
    }

    #[test]
    fn spawn_request_roundtrips_domain_and_decodes_legacy_frames() {
        // T6: domain-aware spawn roundtrips.
        let mut wire = Vec::new();
        write_gui_to_mux(
            &mut wire,
            &GuiToMux::SpawnPane(GuiSpawnRequest {
                request_id: 9,
                cwd: Some("/home/dev".into()),
                command: None,
                argv: Some(vec!["bash".into()]),
                env: Default::default(),
                cols: 120,
                rows: 36,
                domain_id: Some("wsl:Ubuntu".into()),
                owner: Default::default(),
                split_from: None,
                direction: None,
            }),
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        match read_gui_to_mux(&mut cur).unwrap() {
            Some(GuiToMux::SpawnPane(req)) => {
                assert_eq!(req.domain_id.as_deref(), Some("wsl:Ubuntu"));
                assert_eq!(req.cwd.as_deref(), Some("/home/dev"));
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(read_gui_to_mux(&mut cur).unwrap().is_none());

        // Legacy daemon-era frames without `domain_id` decode to None (serde default).
        let legacy = br#"{"request_id":1,"cwd":null,"command":null,"argv":null,"env":{},"cols":80,"rows":24,"owner":"user","split_from":null,"direction":null}"#;
        let req: GuiSpawnRequest = serde_json::from_slice(legacy).expect("legacy GuiSpawnRequest");
        assert_eq!(req.domain_id, None);
    }

    #[test]
    fn raw_output_ring_keeps_latest_bytes_within_capacity() {
        let mut ring = RawOutputRing::new(1024);
        ring.push(&vec![b'a'; 700]);
        ring.push(&vec![b'b'; 600]);
        let snap = ring.snapshot();
        assert_eq!(snap.len(), 1024);
        assert!(snap.ends_with(&vec![b'b'; 600]));
        assert!(snap.starts_with(&vec![b'a'; 424]));
    }

    /// F11-01:seq 帧编解码往返;seq 在解码层**保留**(枚举携带 seq 字段,
    /// app 侧据此做缺口检测),legacy 无 seq 帧解码为 seq=0。
    #[test]
    fn seq_frames_roundtrip_and_decode_into_plain_variants() {
        let mut wire = Vec::new();
        write_pane_output_seq(&mut wire, 42, 7, b"\x1b[31mout").unwrap();
        write_pane_replay_seq(&mut wire, 43, 8, b"replay-bytes").unwrap();
        // Legacy daemon frames (no seq) must still decode.
        write_mux_to_gui(
            &mut wire,
            &MuxToGui::PaneOutput {
                pane_id: 44,
                seq: 0,
                bytes: b"legacy".to_vec(),
            },
        )
        .unwrap();

        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_mux_to_gui(&mut cur).unwrap(),
            Some(MuxToGui::PaneOutput { pane_id: 42, seq: 7, bytes }) if bytes == b"\x1b[31mout"
        ));
        assert!(matches!(
            read_mux_to_gui(&mut cur).unwrap(),
            Some(MuxToGui::PaneReplay { pane_id: 43, seq: 8, bytes }) if bytes == b"replay-bytes"
        ));
        assert!(matches!(
            read_mux_to_gui(&mut cur).unwrap(),
            Some(MuxToGui::PaneOutput { pane_id: 44, seq: 0, bytes }) if bytes == b"legacy"
        ));
        assert!(read_mux_to_gui(&mut cur).unwrap().is_none());

        // Truncated seq payload must be a clean decode error, not a misparse.
        let mut wire = Vec::new();
        write_pane_seq_frame(&mut wire, TAG_M2G_OUTPUT_SEQ, 1, 1, b"xy").unwrap();
        let mut cur = Cursor::new(wire);
        let (_, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert!(decode_pane_seq_payload(&payload[..4]).is_err());
        assert!(decode_pane_seq_payload(&payload).is_ok());
    }

    /// F11-01 daemon 侧落地:enum 编码按 seq 选择 tag——seq>0 走 v2 seq tag
    /// (wire 形状锁定),seq==0 走 legacy tag(旧 reader 可解码);两方向
    /// 前向兼容都锚定。
    #[test]
    fn pane_output_encode_picks_seq_or_legacy_tag_by_seq() {
        let mut wire = Vec::new();
        write_mux_to_gui(
            &mut wire,
            &MuxToGui::PaneOutput {
                pane_id: 9,
                seq: 3,
                bytes: b"with-seq".to_vec(),
            },
        )
        .unwrap();
        write_mux_to_gui(
            &mut wire,
            &MuxToGui::PaneReplay {
                pane_id: 9,
                seq: 0,
                bytes: b"no-seq".to_vec(),
            },
        )
        .unwrap();

        let mut cur = Cursor::new(wire);
        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_OUTPUT_SEQ, "seq>0 must ride the v2 tag");
        let (pane_id, seq, bytes) = decode_pane_seq_payload(&payload).unwrap();
        assert_eq!((pane_id, seq), (9, 3));
        assert_eq!(bytes, b"with-seq");

        let (tag, payload) = read_raw_frame(&mut cur).unwrap().unwrap();
        assert_eq!(tag, TAG_M2G_REPLAY, "seq==0 must ride the legacy tag");
        let (pane_id, bytes) = decode_pane_bytes(payload).unwrap();
        assert_eq!(pane_id, 9);
        assert_eq!(bytes, b"no-seq");
    }

    /// F11-02:网格钳制与 daemon 侧 server.rs 的 10..500 / 4..200 同界。
    #[test]
    fn clamp_grid_matches_daemon_limits() {
        assert_eq!(clamp_grid(0, 0), (GRID_COLS_MIN, GRID_ROWS_MIN));
        assert_eq!(clamp_grid(548, 300), (GRID_COLS_MAX, GRID_ROWS_MAX));
        assert_eq!(clamp_grid(120, 36), (120, 36));
    }
}
