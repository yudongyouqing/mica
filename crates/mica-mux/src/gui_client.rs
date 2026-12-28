//! Client handle for the internal binary `mica-app` <-> `mica-mux` GUI channel (#194).
//!
//! Spawns a dedicated background reader thread so high-frequency `PaneOutput` binary frames
//! flow into an mpsc channel (and optionally trigger a wake callback, e.g. `PostMessageW`)
//! while keyboard/resize/detach frames can be written concurrently without blocking.
//!
//! 8.6 residual #1: the connect handshake declares `proto = GUI_CHANNEL_VERSION`
//! (the seq-capability field) so a new daemon serves this client the v2
//! seq-bearing output/replay tags; pre-2 binaries that omit the field keep
//! the daemon on the legacy tags — no release lockstep required.
//!
//! 8.6 residual #2: the daemon has no error frame on this channel, so a
//! token-rejected hello is just an immediate disconnect. The bind→token-write
//! microsecond window of a freshly starting daemon produces exactly that
//! shape (the client read the previous session's stale token). `connect`
//! therefore treats "closed right after hello, before any frame" as a
//! retryable signal and retries once after a short backoff with a freshly
//! read token; any other failure surfaces immediately.

use std::io::{self, BufReader};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::gui_proto::{
    GUI_CHANNEL_VERSION, GuiToMux, MuxToGui, read_mux_to_gui, write_gui_to_mux,
};
use crate::transport::{self, ConnWriter};

/// Backoff before the single stale-token retry (8.6 residual #2). Long
/// enough for a starting daemon to finish its bind→token-write sequence,
/// short enough to stay invisible on the attach path.
const HELLO_REJECT_BACKOFF: Duration = Duration::from_millis(50);

/// How long the connect-time liveness probe waits for the first frame before
/// concluding the daemon accepted the hello. A rejecting daemon closes the
/// connection within microseconds, and a compliant daemon answers with the
/// Snapshot immediately, so the common path exits on the first frame — the
/// grace only bounds the wait on a pathologically slow daemon (then connect
/// proceeds optimistically, exactly like the pre-probe behavior).
const HELLO_LIVENESS_GRACE: Duration = Duration::from_millis(150);

/// Poll interval of the connect-time liveness probe.
const HELLO_PROBE_POLL: Duration = Duration::from_millis(2);

#[derive(Clone)]
pub struct GuiSender {
    writer: Arc<Mutex<ConnWriter>>,
}

impl GuiSender {
    pub fn send(&self, msg: &GuiToMux) -> io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_gui_to_mux(&mut *guard, msg)
    }
}

pub struct GuiClient {
    writer: Arc<Mutex<ConnWriter>>,
    rx: mpsc::Receiver<MuxToGui>,
    window_id: u64,
    /// Frame consumed by the connect-time liveness probe (usually the
    /// Snapshot). Re-delivered by [`Self::try_recv`] / [`Self::recv_timeout`]
    /// so the probe never swallows a frame from the caller.
    pending: Mutex<Option<MuxToGui>>,
}

impl Drop for GuiClient {
    fn drop(&mut self) {
        if let Ok(guard) = self.writer.lock() {
            transport::shutdown_writer(&guard);
        }
    }
}

/// Why a connect attempt failed. [`ConnectFail::Retryable`] marks the
/// "hello accepted by the transport, connection then closed before any
/// frame" shape — the only observable signature of a token rejection on
/// this channel, and therefore the only failure the one-shot retry covers.
enum ConnectFail {
    Io(io::Error),
    Retryable(String),
}

impl GuiClient {
    /// Connect to `gui_endpoint`, send `GuiToMux::Hello`, and start receiving `MuxToGui` frames.
    /// Optional `on_frame_wake` is called whenever a frame arrives (e.g., to post `WM_APP_MUX`
    /// to a Win32 HWND without introducing any Win32 dependency into `mica-mux`).
    /// `create_window = true` (Phase C) requests a dedicated fresh window slot on
    /// the daemon instead of attaching every existing pane.
    /// F5-06: the daemon's session token is attached automatically when its
    /// token file is present (lenient daemons accept tokenless hellos too).
    /// 8.6 residual #2: a token rejection is a bare disconnect, so an
    /// immediate post-hello close is retried once with a freshly read token
    /// before failing.
    pub fn connect(
        gui_endpoint: &str,
        window_id: u64,
        focus_pane_id: Option<u64>,
        create_window: bool,
        on_frame_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        Self::connect_with_overrides(
            gui_endpoint,
            window_id,
            focus_pane_id,
            create_window,
            on_frame_wake,
            GUI_CHANNEL_VERSION,
            move || crate::auth::read_session_token(gui_endpoint),
        )
    }

    /// [`Self::connect`] with the handshake `proto` and the token source
    /// injectable (tests). `proto` is the seq-capability declaration; the
    /// token source runs once per attempt so the one-shot retry always
    /// re-reads from scratch (a starting daemon may have written its token
    /// between the two attempts).
    pub(crate) fn connect_with_overrides(
        gui_endpoint: &str,
        window_id: u64,
        focus_pane_id: Option<u64>,
        create_window: bool,
        on_frame_wake: Option<Arc<dyn Fn() + Send + Sync>>,
        proto: u32,
        read_token: impl Fn() -> Option<String>,
    ) -> io::Result<Self> {
        match Self::connect_attempt(
            gui_endpoint,
            window_id,
            focus_pane_id,
            create_window,
            on_frame_wake.clone(),
            proto,
            &read_token,
        ) {
            Ok(client) => Ok(client),
            Err(ConnectFail::Io(e)) => Err(e),
            Err(ConnectFail::Retryable(why)) => {
                eprintln!(
                    "[mica-mux] gui hello to {gui_endpoint} closed before any frame ({why}); \
                     retrying once with a freshly read session token"
                );
                std::thread::sleep(HELLO_REJECT_BACKOFF);
                match Self::connect_attempt(
                    gui_endpoint,
                    window_id,
                    focus_pane_id,
                    create_window,
                    on_frame_wake,
                    proto,
                    &read_token,
                ) {
                    Ok(client) => {
                        eprintln!(
                            "[mica-mux] gui hello retry with fresh token succeeded (stale-token window self-healed)"
                        );
                        Ok(client)
                    }
                    Err(ConnectFail::Io(e)) => Err(e),
                    Err(ConnectFail::Retryable(why)) => Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "mica-mux gui hello rejected after fresh-token retry: {why} \
                             (stale session token or daemon shutting down)"
                        ),
                    )),
                }
            }
        }
    }

    /// One connect attempt: transport connect, hello write, reader thread,
    /// and the bounded liveness probe that classifies "rejected" vs "alive".
    fn connect_attempt(
        gui_endpoint: &str,
        window_id: u64,
        focus_pane_id: Option<u64>,
        create_window: bool,
        on_frame_wake: Option<Arc<dyn Fn() + Send + Sync>>,
        proto: u32,
        read_token: &impl Fn() -> Option<String>,
    ) -> Result<Self, ConnectFail> {
        let (reader, mut writer) = transport::connect(gui_endpoint).map_err(ConnectFail::Io)?;
        write_gui_to_mux(
            &mut writer,
            &GuiToMux::Hello {
                window_id,
                focus_pane_id,
                create_window,
                token: read_token(),
                proto,
            },
        )
        .map_err(ConnectFail::Io)?;
        let writer = Arc::new(Mutex::new(writer));
        let (tx, rx) = mpsc::channel::<MuxToGui>();

        std::thread::Builder::new()
            .name(format!("mica-mux-gui-r-{window_id}"))
            .spawn(move || {
                let mut br = BufReader::new(reader);
                // F11-03 自审移交:EOF/读错误时也要 wake——空闲期 daemon
                // 死亡没有帧到达,若只在有帧时 wake,app 侧 drain 永不
                // 运行,断连静默冻结。退出前补一次 wake 让 drain 走到
                // `TryRecvError::Disconnected` 分支触发 mark_mux_disconnected。
                loop {
                    match read_mux_to_gui(&mut br) {
                        Ok(Some(msg)) => {
                            if tx.send(msg).is_err() {
                                break;
                            }
                            if let Some(ref wake) = on_frame_wake {
                                wake();
                            }
                        }
                        Ok(None) => break, // EOF:daemon 关闭或连接断开
                        Err(_) => break,   // 传输错误:同样视作断连
                    }
                }
                drop(tx);
                if let Some(ref wake) = on_frame_wake {
                    wake();
                }
            })
            .map_err(ConnectFail::Io)?;

        // 8.6 residual #2: classify the hello outcome. A compliant daemon
        // answers with the Snapshot (or any frame) almost immediately; a
        // token-rejecting daemon closes the connection without sending
        // anything. Any frame proves acceptance; a disconnect before one is
        // the retryable stale-token signature. The grace timeout proceeds
        // optimistically (the daemon is alive, just slow).
        let deadline = Instant::now() + HELLO_LIVENESS_GRACE;
        let mut pending: Option<MuxToGui> = None;
        loop {
            match rx.try_recv() {
                Ok(frame) => {
                    pending = Some(frame);
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // The daemon already closed its side (that is the
                    // rejection); shut the local half down too so the
                    // abandoned attempt never lingers behind the retry.
                    if let Ok(guard) = writer.lock() {
                        transport::shutdown_writer(&guard);
                    }
                    return Err(ConnectFail::Retryable(
                        "connection closed right after hello (token rejection signature)"
                            .to_owned(),
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(HELLO_PROBE_POLL);
                }
            }
        }

        Ok(Self {
            writer,
            rx,
            window_id,
            pending: Mutex::new(pending),
        })
    }

    /// The window id this client registered with (`GuiToMux::Hello`).
    pub fn window_id(&self) -> u64 {
        self.window_id
    }

    /// Return a `Clone + Send + Sync` handle for sending frames from worker threads.
    pub fn sender(&self) -> GuiSender {
        GuiSender {
            writer: Arc::clone(&self.writer),
        }
    }

    pub fn send(&self, msg: &GuiToMux) -> io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_gui_to_mux(&mut *guard, msg)
    }

    /// Graceful Mode 2 detach (window `×`): notifies daemon and shuts down socket cleanly.
    pub fn detach(&self) {
        let _ = self.send(&GuiToMux::Detach {
            window_id: self.window_id,
        });
        if let Ok(guard) = self.writer.lock() {
            transport::shutdown_writer(&guard);
        }
    }

    /// Non-blocking receive of the next incoming `MuxToGui` frame.
    pub fn try_recv(&self) -> Result<MuxToGui, mpsc::TryRecvError> {
        // Deliver the connect-time probe's frame first so the probe never
        // swallows the Snapshot from the caller.
        if let Some(frame) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Ok(frame);
        }
        self.rx.try_recv()
    }

    /// Blocking receive with timeout (useful during initial snapshot handshake & tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<MuxToGui, mpsc::RecvTimeoutError> {
        match self.try_recv() {
            Ok(frame) => return Ok(frame),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        self.rx.recv_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::err_code;
    use crate::server::{self, MuxConfig};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_paths(tag: &str) -> (String, PathBuf) {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("mica-mux-gui-client-{tag}-{pid}-{n}"));
        let _ = std::fs::create_dir_all(&dir);
        let snap = dir.join("default.json");
        #[cfg(windows)]
        let ep = format!(r"\\.\pipe\mica-mux-gui-client-test-{tag}-{pid}-{n}");
        #[cfg(not(windows))]
        let ep = dir.join("ctl.sock").to_string_lossy().into_owned();
        (ep, snap)
    }

    fn test_daemon(
        tag: &str,
        auth_enforced: bool,
    ) -> (crate::server::RunningServer, String, String) {
        let (ep, snap) = unique_paths(tag);
        let srv = server::start(MuxConfig {
            endpoint: ep.clone(),
            snapshot_path: Some(snap),
            discover_wsl: false,
            discover_ssh: false,
            auth_enforced,
            ..MuxConfig::default()
        })
        .expect("start test daemon");
        let gui_ep = srv.gui_endpoint().to_owned();
        (srv, ep, gui_ep)
    }

    fn drain_output(gui: &GuiClient, marker: &str) -> Vec<u64> {
        // Collect every PaneOutput seq for this client until the marker shows
        // up (or the budget expires); returns the observed seqs in order.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = Vec::<u8>::new();
        let mut seqs = Vec::new();
        while Instant::now() < deadline {
            match gui.recv_timeout(Duration::from_millis(250)) {
                Ok(MuxToGui::PaneOutput { seq, bytes, .. }) => {
                    seqs.push(seq);
                    buf.extend_from_slice(&bytes);
                    if String::from_utf8_lossy(&buf).contains(marker) {
                        return seqs;
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("gui channel closed"),
            }
        }
        panic!("marker {marker:?} never arrived; seqs seen: {seqs:?}");
    }

    /// 8.6 残余 #1(端到端):同一 daemon 混连旧发布二进制(proto=0)与
    /// 新 app(proto=GUI_CHANNEL_VERSION)各得其所——v2 客户端的输出帧带
    /// 真实递增 seq(v2 tag),legacy 客户端的同批输出帧 seq 全为 0
    /// (legacy plain tag,旧 reader 才能解码)。
    #[test]
    fn mixed_proto_clients_get_v2_and_legacy_output_frames_from_one_daemon() {
        let (_srv, ep, gui_ep) = test_daemon("mixed", false);
        let mut ctl = crate::client::MuxClient::connect(&ep).expect("ctl connect");
        assert!(ctl.hello("conflux", false).expect("hello").ok);

        // Legacy released binary: hello with proto = 0.
        let legacy = GuiClient::connect_with_overrides(&gui_ep, 4001, None, false, None, 0, || {
            crate::auth::read_session_token(&gui_ep)
        })
        .expect("legacy client connect");
        assert!(matches!(
            legacy
                .recv_timeout(Duration::from_secs(2))
                .expect("legacy snapshot"),
            MuxToGui::Snapshot { .. }
        ));

        // New app: the public constructor declares proto = GUI_CHANNEL_VERSION.
        let v2 = GuiClient::connect(&gui_ep, 4002, None, false, None).expect("v2 client connect");
        assert!(matches!(
            v2.recv_timeout(Duration::from_secs(2))
                .expect("v2 snapshot"),
            MuxToGui::Snapshot { .. }
        ));

        // Headless ctl spawn: pane stays unowned, so its output broadcast to
        // every attached GUI client — exactly the mixed-dialect scenario.
        let argv: Vec<String> = if cfg!(windows) {
            vec![
                "cmd.exe".into(),
                "/C".into(),
                "echo MIXED_DIALECT_42".into(),
            ]
        } else {
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo MIXED_DIALECT_42".into(),
            ]
        };
        let resp = ctl
            .call(
                "pane.spawn",
                serde_json::json!({ "argv": argv, "cols": 80, "rows": 24 }),
                Duration::from_secs(5),
            )
            .expect("pane.spawn");
        assert!(resp.ok, "headless spawn failed: {resp:?}");

        // v2 dialect: real, non-zero seq stamps (gap detection anchors).
        let v2_seqs = drain_output(&v2, "MIXED_DIALECT_42");
        assert!(
            v2_seqs.iter().all(|s| *s > 0) && v2_seqs.windows(2).all(|w| w[1] > w[0]),
            "v2 client seqs must be positive and strictly increasing: {v2_seqs:?}"
        );
        // legacy dialect: same broadcast, every frame seq-stripped to 0
        // (daemon-side counters are untouched — see the server unit test).
        let legacy_seqs = drain_output(&legacy, "MIXED_DIALECT_42");
        assert!(
            legacy_seqs.iter().all(|s| *s == 0),
            "legacy client seqs must all be 0: {legacy_seqs:?}"
        );
    }

    /// 8.6 残余 #2(端到端):enforced daemon + 首次读到陈旧 token →
    /// hello 被拒(裸断连)→ 退避后重读 token 重试一次 → 成功拿到
    /// Snapshot(探测帧经 pending 回放,不吞帧)。
    #[test]
    fn gui_connect_retries_once_with_fresh_token_after_rejection() {
        let (_srv, _ep, gui_ep) = test_daemon("retry", true);
        let first = AtomicBool::new(true);
        let token_ep = gui_ep.clone();
        let client = GuiClient::connect_with_overrides(
            &gui_ep,
            5001,
            None,
            false,
            None,
            GUI_CHANNEL_VERSION,
            move || {
                // First attempt: the stale token the bind→token-write window
                // produces. Later attempts: the daemon's real token.
                if first.swap(false, Ordering::SeqCst) {
                    Some("stale0000deadbeef0000feedface0000".into())
                } else {
                    crate::auth::read_session_token(&token_ep)
                }
            },
        )
        .expect("retry must recover from the stale-token rejection");
        // The probe's frame (the Snapshot) is re-delivered, not swallowed.
        assert!(matches!(
            client
                .recv_timeout(Duration::from_secs(2))
                .expect("snapshot"),
            MuxToGui::Snapshot { .. }
        ));
    }

    /// 8.6 残余 #2(负例):持续错 token 的客户端在恰好一次重试后如实报错,
    /// 不无限循环;错误可辨(PermissionDenied)。
    #[test]
    fn gui_connect_permanent_token_rejection_reports_error_after_single_retry() {
        let (_srv, _ep, gui_ep) = test_daemon("reject", true);
        let err = match GuiClient::connect_with_overrides(
            &gui_ep,
            5002,
            None,
            false,
            None,
            GUI_CHANNEL_VERSION,
            || Some("wrong0000deadbeef0000feedface0000".into()),
        ) {
            Ok(_) => panic!("permanent token rejection must not connect"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    }

    /// ctl 通道的 token 拒绝是可识别的 `unauthorized` 错误码(与 GUI 通道
    /// 的裸断连相对)——`MuxClient::hello` 的重试谓词锚定这个码,其他错误
    /// (协议不匹配等)不触发重试。
    #[test]
    fn ctl_token_rejection_is_identifiable_by_error_code() {
        let resp = crate::protocol::RpcResponse::err(
            1,
            err_code::UNAUTHORIZED,
            "session token missing or invalid",
        );
        assert!(crate::client::is_token_rejection(&resp));
        let other = crate::protocol::RpcResponse::err(2, err_code::PROTOCOL_MISMATCH, "no");
        assert!(!crate::client::is_token_rejection(&other));
        assert!(!crate::client::is_token_rejection(
            &crate::protocol::RpcResponse::ok(3, serde_json::json!({}))
        ));
    }
}
