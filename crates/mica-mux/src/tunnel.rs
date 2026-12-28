//! `mica-mux proxy --stdio` tunnel framing (#198 Part 1).
//!
//! A proxy bridges a byte-stream transport (SSH pipe / `wsl.exe` stdio /
//! any process spawn) to a local daemon's control & GUI endpoints. Frames
//! are length-prefixed binary: `[u8 tag][u32 le len][JSON payload]`, capped
//! at [`MAX_TUNNEL_FRAME_BYTES`]. All diagnostics go to stderr — stdout is
//! protocol data.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::gui_proto::{GuiToMux, MuxToGui, read_gui_to_mux, write_gui_to_mux};
use crate::protocol::{
    PROTOCOL_VERSION, RpcEvent, RpcRequest, RpcResponse, host_os, local_hostname,
};
use crate::transport::{self, ConnReader, ConnWriter};

/// Maximum single tunnel frame payload (16 MiB, matching the GUI channel cap).
pub const MAX_TUNNEL_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// How long the proxy waits for a daemon endpoint to become connectable.
const ENDPOINT_READY_TIMEOUT: Duration = Duration::from_secs(3);

const TAG_HELLO: u8 = 0x01;
const TAG_PING: u8 = 0x02;
const TAG_PONG: u8 = 0x03;
const TAG_CTL_REQUEST: u8 = 0x04;
const TAG_CTL_RESPONSE: u8 = 0x05;
const TAG_CTL_EVENT: u8 = 0x06;
const TAG_GUI_MSG: u8 = 0x07;
const TAG_MUX_MSG: u8 = 0x08;

/// One framed message on the stdio tunnel.
#[derive(Debug, Clone)]
pub enum TunnelFrame {
    /// Tunnel handshake: peer's protocol version + identity.
    Hello {
        protocol_version: u32,
        hostname: Option<String>,
        os: String,
    },
    /// Liveness probe (echoed back as `Pong` with the same `ts_ms`).
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
    /// JSON-RPC request flowing client → daemon control plane.
    CtlRequest(RpcRequest),
    /// JSON-RPC response flowing daemon → client.
    CtlResponse(RpcResponse),
    /// Async control-plane event (`events.subscribe` / `screen_frame`) daemon → client.
    CtlEvent(RpcEvent),
    /// Binary GUI channel message client → daemon.
    GuiMsg(GuiToMux),
    /// Binary GUI channel message daemon → client.
    MuxMsg(MuxToGui),
}

#[derive(Serialize, Deserialize)]
struct HelloWire {
    protocol_version: u32,
    hostname: Option<String>,
    os: String,
}

#[derive(Serialize, Deserialize)]
struct TsWire {
    ts_ms: u64,
}

fn to_json_bytes<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

fn from_json_bytes<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// `GuiToMux` / `MuxToGui` ride the same binary wire codec as the daemon's
/// GUI channel (raw-bytes pane frames stay raw through the tunnel).
fn gui_msg_to_bytes(msg: &GuiToMux) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    write_gui_to_mux(&mut buf, msg)?;
    Ok(buf)
}

fn mux_msg_to_bytes(msg: &MuxToGui) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    crate::gui_proto::write_mux_to_gui(&mut buf, msg)?;
    Ok(buf)
}

fn gui_msg_from_bytes(bytes: &[u8]) -> io::Result<GuiToMux> {
    let mut cur = std::io::Cursor::new(bytes);
    read_gui_to_mux(&mut cur)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty GuiMsg tunnel payload"))
}

fn mux_msg_from_bytes(bytes: &[u8]) -> io::Result<MuxToGui> {
    let mut cur = std::io::Cursor::new(bytes);
    crate::gui_proto::read_mux_to_gui(&mut cur)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty MuxMsg tunnel payload"))
}

/// Write one framed tunnel message and flush.
pub fn write_tunnel_frame<W: Write>(w: &mut W, frame: &TunnelFrame) -> io::Result<()> {
    let (tag, payload): (u8, Vec<u8>) = match frame {
        TunnelFrame::Hello {
            protocol_version,
            hostname,
            os,
        } => (
            TAG_HELLO,
            to_json_bytes(&HelloWire {
                protocol_version: *protocol_version,
                hostname: hostname.clone(),
                os: os.clone(),
            })?,
        ),
        TunnelFrame::Ping { ts_ms } => (TAG_PING, to_json_bytes(&TsWire { ts_ms: *ts_ms })?),
        TunnelFrame::Pong { ts_ms } => (TAG_PONG, to_json_bytes(&TsWire { ts_ms: *ts_ms })?),
        TunnelFrame::CtlRequest(req) => (TAG_CTL_REQUEST, to_json_bytes(req)?),
        TunnelFrame::CtlResponse(resp) => (TAG_CTL_RESPONSE, to_json_bytes(resp)?),
        TunnelFrame::CtlEvent(ev) => (TAG_CTL_EVENT, to_json_bytes(ev)?),
        TunnelFrame::GuiMsg(msg) => (TAG_GUI_MSG, gui_msg_to_bytes(msg)?),
        TunnelFrame::MuxMsg(msg) => (TAG_MUX_MSG, mux_msg_to_bytes(msg)?),
    };
    if payload.len() > MAX_TUNNEL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tunnel frame exceeds MAX_TUNNEL_FRAME_BYTES",
        ));
    }
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

/// Read one framed tunnel message. `UnexpectedEof` on a clean stream close.
pub fn read_tunnel_frame<R: Read>(r: &mut R) -> io::Result<TunnelFrame> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr)?;
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_TUNNEL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tunnel frame exceeds MAX_TUNNEL_FRAME_BYTES",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    let frame = match tag {
        TAG_HELLO => {
            let w: HelloWire = from_json_bytes(&payload)?;
            TunnelFrame::Hello {
                protocol_version: w.protocol_version,
                hostname: w.hostname,
                os: w.os,
            }
        }
        TAG_PING => {
            let w: TsWire = from_json_bytes(&payload)?;
            TunnelFrame::Ping { ts_ms: w.ts_ms }
        }
        TAG_PONG => {
            let w: TsWire = from_json_bytes(&payload)?;
            TunnelFrame::Pong { ts_ms: w.ts_ms }
        }
        TAG_CTL_REQUEST => TunnelFrame::CtlRequest(from_json_bytes(&payload)?),
        TAG_CTL_RESPONSE => TunnelFrame::CtlResponse(from_json_bytes(&payload)?),
        TAG_CTL_EVENT => TunnelFrame::CtlEvent(from_json_bytes(&payload)?),
        TAG_GUI_MSG => TunnelFrame::GuiMsg(gui_msg_from_bytes(&payload)?),
        TAG_MUX_MSG => TunnelFrame::MuxMsg(mux_msg_from_bytes(&payload)?),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown TunnelFrame tag 0x{other:02x}"),
            ));
        }
    };
    Ok(frame)
}

/// Shared stdout sink so ctl/gui reader threads never interleave mid-frame.
type SharedStdout = Arc<Mutex<io::Stdout>>;

fn write_stdout_frame(stdout: &SharedStdout, frame: &TunnelFrame) -> io::Result<()> {
    write_tunnel_frame(
        &mut *stdout.lock().unwrap_or_else(|e| e.into_inner()),
        frame,
    )
}

/// Bridge stdin/stdout [`TunnelFrame`]s to a local daemon's ctl & GUI endpoints.
///
/// Prefers an already-running daemon; when nothing is listening, starts an
/// in-process server (kept alive for the tunnel's lifetime) and waits up to
/// 3s for both endpoints. `Ping` is answered with `Pong` locally and `Hello`
/// with this host's identity; everything else is routed to the daemon.
pub fn run_stdio_proxy(ctl_endpoint: &str, gui_endpoint: &str) -> anyhow::Result<()> {
    let mut in_process_server = None;
    let (ctl_reader, mut ctl_writer) =
        connect_or_start(ctl_endpoint, gui_endpoint, &mut in_process_server)?;
    let (gui_reader, mut gui_writer) = connect_with_retry(gui_endpoint)
        .map_err(|e| anyhow::anyhow!("gui endpoint {gui_endpoint} not reachable: {e}"))?;

    let stdout: SharedStdout = Arc::new(Mutex::new(io::stdout()));
    let stop = Arc::new(AtomicBool::new(false));

    // Daemon → tunnel: NDJSON control lines and binary GUI frames become frames.
    let ctl_thread = spawn_ctl_forward_thread(ctl_reader, Arc::clone(&stdout), &stop);
    let gui_thread = spawn_gui_forward_thread(gui_reader, Arc::clone(&stdout), &stop);

    // Tunnel → daemon: route requests, answer Ping/Hello locally.
    let mut stdin = io::stdin();
    let main_result: anyhow::Result<()> = loop {
        let frame = match read_tunnel_frame(&mut stdin) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(e) => break Err(e.into()),
        };
        let routed: anyhow::Result<()> = match frame {
            TunnelFrame::Hello { .. } => write_stdout_frame(
                &stdout,
                &TunnelFrame::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    hostname: local_hostname(),
                    os: host_os().to_string(),
                },
            )
            .map_err(Into::into),
            TunnelFrame::Ping { ts_ms } => {
                write_stdout_frame(&stdout, &TunnelFrame::Pong { ts_ms }).map_err(Into::into)
            }
            TunnelFrame::CtlRequest(req) => {
                let line = serde_json::to_string(&req)?;
                transport::write_ndjson_line(&mut ctl_writer, &line).map_err(Into::into)
            }
            TunnelFrame::GuiMsg(msg) => write_gui_to_mux(&mut gui_writer, &msg).map_err(Into::into),
            // Responses/events only flow daemon → client; ignore stray echoes.
            TunnelFrame::Pong { .. }
            | TunnelFrame::CtlResponse(_)
            | TunnelFrame::CtlEvent(_)
            | TunnelFrame::MuxMsg(_) => Ok(()),
        };
        if let Err(e) = routed {
            break Err(e);
        }
    };

    // Tear down: cancel pending reads so both forward threads exit, then join.
    stop.store(true, Ordering::Release);
    transport::shutdown_writer(&ctl_writer);
    transport::shutdown_writer(&gui_writer);
    let _ = ctl_thread.join();
    let _ = gui_thread.join();
    drop(in_process_server);
    main_result
}

/// Connect to a daemon; when nothing is listening, start one in-process.
fn connect_or_start(
    ctl_endpoint: &str,
    gui_endpoint: &str,
    in_process_server: &mut Option<crate::server::RunningServer>,
) -> anyhow::Result<(ConnReader, ConnWriter)> {
    // Fast path: probe (non-invasive, ~10ms) so an absent daemon doesn't pay
    // the full connect-retry deadline before the in-process fallback starts.
    if transport::probe_running(ctl_endpoint)
        && let Ok(pair) = connect_with_retry(ctl_endpoint)
    {
        return Ok(pair);
    }
    eprintln!("[mica-mux-proxy] no daemon at {ctl_endpoint}; starting in-process fallback");
    let config = crate::server::MuxConfig {
        endpoint: ctl_endpoint.to_string(),
        gui_endpoint: Some(gui_endpoint.to_string()),
        ..crate::server::MuxConfig::default()
    };
    match crate::server::start(config) {
        Ok(srv) => {
            *in_process_server = Some(srv);
            connect_with_retry(ctl_endpoint)
        }
        Err(_) => {
            // Lost a startup race with another daemon: one more connect attempt.
            connect_with_retry(ctl_endpoint)
        }
    }
    .map_err(|e| anyhow::anyhow!("ctl endpoint {ctl_endpoint} not reachable: {e}"))
}

/// Retry-connect until the deadline (single try when the endpoint answers fast).
fn connect_with_retry(endpoint: &str) -> io::Result<(ConnReader, ConnWriter)> {
    let deadline = Instant::now() + ENDPOINT_READY_TIMEOUT;
    loop {
        match transport::connect(endpoint) {
            Ok(pair) => return Ok(pair),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

fn spawn_ctl_forward_thread(
    reader: ConnReader,
    stdout: SharedStdout,
    stop: &Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let stop = Arc::clone(stop);
    std::thread::Builder::new()
        .name("mica-mux-proxy-ctl".into())
        .spawn(move || {
            let mut br = io::BufReader::new(reader);
            while !stop.load(Ordering::Acquire) {
                let line = match transport::read_ndjson_line(&mut br) {
                    Ok(Some(l)) => l,
                    Ok(None) | Err(_) => break,
                };
                if line.trim().is_empty() {
                    continue;
                }
                // Responses carry `id`; async pushes carry `event`.
                let frame = match serde_json::from_str::<serde_json::Value>(&line) {
                    Ok(v) if v.get("event").is_some() => serde_json::from_value::<RpcEvent>(v)
                        .ok()
                        .map(TunnelFrame::CtlEvent),
                    Ok(v) => serde_json::from_value::<RpcResponse>(v)
                        .ok()
                        .map(TunnelFrame::CtlResponse),
                    Err(_) => None,
                };
                let Some(frame) = frame else { continue };
                if write_stdout_frame(&stdout, &frame).is_err() {
                    break;
                }
            }
        })
        .expect("spawn mica-mux-proxy ctl forward thread")
}

fn spawn_gui_forward_thread(
    reader: ConnReader,
    stdout: SharedStdout,
    stop: &Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let stop = Arc::clone(stop);
    std::thread::Builder::new()
        .name("mica-mux-proxy-gui".into())
        .spawn(move || {
            let mut br = io::BufReader::new(reader);
            while !stop.load(Ordering::Acquire) {
                match crate::gui_proto::read_mux_to_gui(&mut br) {
                    Ok(Some(msg)) => {
                        if write_stdout_frame(&stdout, &TunnelFrame::MuxMsg(msg)).is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        })
        .expect("spawn mica-mux-proxy gui forward thread")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui_proto::GuiSpawnRequest;
    use crate::protocol::RpcError;
    use std::io::Cursor;

    fn roundtrip(frame: TunnelFrame) -> TunnelFrame {
        let mut wire = Vec::new();
        write_tunnel_frame(&mut wire, &frame).expect("write frame");
        let mut cur = Cursor::new(wire);
        read_tunnel_frame(&mut cur).expect("read frame")
    }

    #[test]
    fn hello_ping_pong_roundtrip() {
        let hello = roundtrip(TunnelFrame::Hello {
            protocol_version: 2,
            hostname: Some("myhost".into()),
            os: "linux".into(),
        });
        assert!(matches!(
            &hello,
            TunnelFrame::Hello { protocol_version: 2, hostname, os }
                if hostname.as_deref() == Some("myhost") && os == "linux"
        ));

        let ping = roundtrip(TunnelFrame::Ping {
            ts_ms: 1_735_000_000_123,
        });
        assert!(matches!(
            ping,
            TunnelFrame::Ping {
                ts_ms: 1_735_000_000_123
            }
        ));

        let pong = roundtrip(TunnelFrame::Pong { ts_ms: 42 });
        assert!(matches!(pong, TunnelFrame::Pong { ts_ms: 42 }));

        // None-hostname hello survives the trip too.
        assert!(matches!(
            roundtrip(TunnelFrame::Hello {
                protocol_version: 2,
                hostname: None,
                os: "windows".into()
            }),
            TunnelFrame::Hello { hostname: None, .. }
        ));
    }

    #[test]
    fn ctl_frames_roundtrip() {
        let req = roundtrip(TunnelFrame::CtlRequest(RpcRequest {
            id: 7,
            method: "pane.spawn".into(),
            params: serde_json::json!({ "mode": "headless" }),
        }));
        assert!(matches!(
            &req,
            TunnelFrame::CtlRequest(r)
                if r.id == 7 && r.method == "pane.spawn" && r.params["mode"] == "headless"
        ));

        let resp = roundtrip(TunnelFrame::CtlResponse(RpcResponse::ok(
            7,
            serde_json::json!({ "answer": true }),
        )));
        assert!(matches!(
            &resp,
            TunnelFrame::CtlResponse(r) if r.id == 7 && r.ok && r.result.as_ref().unwrap()["answer"] == true
        ));

        let err = roundtrip(TunnelFrame::CtlResponse(RpcResponse::err(
            9,
            "bad_target",
            "pane not found",
        )));
        assert!(matches!(
            &err,
            TunnelFrame::CtlResponse(r)
                if !r.ok && r.error.as_ref().unwrap().code == "bad_target"
        ));

        let ev = roundtrip(TunnelFrame::CtlEvent(RpcEvent {
            event: "pane_exited".into(),
            seq: 12,
            ts: 99,
            data: serde_json::json!({ "pane_id": 3u64, "exit_code": 0u32 }),
        }));
        assert!(matches!(
            &ev,
            TunnelFrame::CtlEvent(e)
                if e.event == "pane_exited" && e.seq == 12 && e.data["pane_id"] == 3u64
        ));
    }

    #[test]
    fn gui_and_mux_frames_roundtrip() {
        let gui = roundtrip(TunnelFrame::GuiMsg(GuiToMux::PaneInput {
            pane_id: 5,
            bytes: b"\x1b[A".to_vec(),
        }));
        assert!(matches!(
            gui,
            TunnelFrame::GuiMsg(GuiToMux::PaneInput { pane_id: 5, ref bytes })
                if bytes == b"\x1b[A"
        ));

        let gui_spawn = roundtrip(TunnelFrame::GuiMsg(GuiToMux::SpawnPane(GuiSpawnRequest {
            request_id: 11,
            cwd: Some("/tmp".into()),
            command: None,
            argv: Some(vec!["sh".into()]),
            env: Default::default(),
            cols: 80,
            rows: 24,
            domain_id: Some("wsl:Ubuntu".into()),
            owner: Default::default(),
            split_from: None,
            direction: None,
        })));
        assert!(matches!(
            gui_spawn,
            TunnelFrame::GuiMsg(GuiToMux::SpawnPane(ref r)) if r.request_id == 11 && r.cols == 80
        ));

        let mux = roundtrip(TunnelFrame::MuxMsg(MuxToGui::PaneOutput {
            pane_id: 5,
            seq: 7,
            bytes: b"hello".to_vec(),
        }));
        assert!(matches!(
            mux,
            TunnelFrame::MuxMsg(MuxToGui::PaneOutput { pane_id: 5, seq: 7, ref bytes })
                if bytes == b"hello"
        ));
    }

    #[test]
    fn rpc_error_standalone_shape_roundtrips() {
        // RpcResponse::err carries RpcError; pin its wire shape separately.
        let e = RpcError {
            code: "domain_unsupported".into(),
            message: "nope".into(),
        };
        let wire = serde_json::to_value(&e).unwrap();
        assert_eq!(wire["code"], "domain_unsupported");
        assert_eq!(wire["message"], "nope");
    }

    #[test]
    fn oversize_and_unknown_tag_frames_are_rejected() {
        // Declared length beyond the cap must fail before any allocation/read.
        let mut wire = Vec::new();
        wire.push(TAG_PING);
        wire.extend_from_slice(&((MAX_TUNNEL_FRAME_BYTES as u32) + 1).to_le_bytes());
        let mut cur = Cursor::new(wire);
        let err = read_tunnel_frame(&mut cur).expect_err("oversize must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Unknown tag with a valid length fails at decode.
        let mut wire = Vec::new();
        wire.push(0x7F);
        wire.extend_from_slice(&2u32.to_le_bytes());
        wire.extend_from_slice(b"{}");
        let mut cur = Cursor::new(wire);
        let err = read_tunnel_frame(&mut cur).expect_err("unknown tag must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Truncated header is a clean UnexpectedEof.
        let mut cur = Cursor::new(vec![TAG_PING, 0x00]);
        let err = read_tunnel_frame(&mut cur).expect_err("truncated header must fail");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn frames_decode_strictly_in_sequence() {
        // Multiple frames written back-to-back decode without leftover bytes.
        let mut wire = Vec::new();
        write_tunnel_frame(&mut wire, &TunnelFrame::Ping { ts_ms: 1 }).unwrap();
        write_tunnel_frame(&mut wire, &TunnelFrame::Pong { ts_ms: 2 }).unwrap();
        write_tunnel_frame(
            &mut wire,
            &TunnelFrame::CtlRequest(RpcRequest {
                id: 1,
                method: "domain.list".into(),
                params: serde_json::json!({}),
            }),
        )
        .unwrap();
        let mut cur = Cursor::new(wire);
        assert!(matches!(
            read_tunnel_frame(&mut cur).unwrap(),
            TunnelFrame::Ping { ts_ms: 1 }
        ));
        assert!(matches!(
            read_tunnel_frame(&mut cur).unwrap(),
            TunnelFrame::Pong { ts_ms: 2 }
        ));
        assert!(matches!(
            read_tunnel_frame(&mut cur).unwrap(),
            TunnelFrame::CtlRequest(r) if r.method == "domain.list"
        ));
        assert_eq!(cur.position(), cur.get_ref().len() as u64);
    }
}
