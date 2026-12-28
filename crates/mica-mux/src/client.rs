//! Lightweight synchronous JSON-RPC / NDJSON client for `mica-mux` v2 control plane.
//!
//! Spawns one background reader thread per connection so request/response RPCs and
//! asynchronous server events (`events.subscribe`, `screen_frame`) never deadlock
//! and support deterministic timeouts on both Windows Named Pipes and POSIX UDS.

use std::collections::VecDeque;
use std::io::{self, BufReader};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::protocol::{HelloParams, PROTOCOL_VERSION, RpcEvent, RpcRequest, RpcResponse, err_code};
use crate::transport::{self, ConnWriter};

/// Backoff before the single stale-token hello retry (8.6 residual #2):
/// a daemon that just bound its endpoints may still be inside the
/// bind→token-write microsecond window, so the first read of the token file
/// can return the previous session's stale token. One backoff + re-read
/// covers it; anything else is a real rejection and surfaces to the caller.
const HELLO_TOKEN_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// Whether `resp` is the daemon's identifiable "session token missing or
/// invalid" rejection — the F5-06 `unauthorized` error code. The ctl
/// channel (unlike the binary GUI channel, which just disconnects) answers
/// the hello instead of closing, so the retryable signal is exact.
pub(crate) fn is_token_rejection(resp: &RpcResponse) -> bool {
    !resp.ok
        && resp
            .error
            .as_ref()
            .is_some_and(|e| e.code == err_code::UNAUTHORIZED)
}

#[derive(Debug)]
enum WireFrame {
    Response(RpcResponse),
    Event(RpcEvent),
    Closed,
}

pub struct MuxClient {
    writer: ConnWriter,
    rx: mpsc::Receiver<WireFrame>,
    pending_events: VecDeque<RpcEvent>,
    next_id: u64,
    /// F5-06: endpoint the client connected to, used to look up the daemon's
    /// session token file for the `hello` handshake.
    endpoint: String,
}

impl Drop for MuxClient {
    fn drop(&mut self) {
        transport::shutdown_writer(&self.writer);
    }
}

impl MuxClient {
    /// Connect to the given `mica-mux` control-plane endpoint.
    pub fn connect(endpoint: &str) -> io::Result<Self> {
        let (reader, writer) = transport::connect(endpoint)?;
        let (tx, rx) = mpsc::channel::<WireFrame>();
        std::thread::Builder::new()
            .name("mica-mux-cli-r".into())
            .spawn(move || {
                let mut br = BufReader::new(reader);
                loop {
                    match transport::read_ndjson_line(&mut br) {
                        Ok(Some(line)) => {
                            if line.trim().is_empty() {
                                continue;
                            }
                            // Distinguish response (`"id"` present) vs server event (`"event"` present).
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                                if val.get("event").is_some()
                                    && let Ok(ev) = serde_json::from_value::<RpcEvent>(val.clone())
                                {
                                    if tx.send(WireFrame::Event(ev)).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                if let Ok(resp) = serde_json::from_value::<RpcResponse>(val)
                                    && tx.send(WireFrame::Response(resp)).is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Ok(None) | Err(_) => {
                            let _ = tx.send(WireFrame::Closed);
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            writer,
            rx,
            pending_events: VecDeque::new(),
            next_id: 1,
            endpoint: endpoint.to_owned(),
        })
    }

    /// Perform the v2 `hello` handshake.
    ///
    /// F5-06: the daemon's session token (from its user-private token file) is
    /// attached automatically when present, so existing callers gain auth
    /// without any signature change.
    /// 8.6 residual #2: a `unauthorized` rejection is retried once after a
    /// short backoff with a freshly read token — this self-heals the
    /// bind→token-write microsecond window of a daemon that just started
    /// (the first read returned the previous session's stale token). Any
    /// other error response (e.g. protocol mismatch) or transport failure
    /// is surfaced as-is; the second rejection is returned unchanged so the
    /// caller sees the honest `ok = false`.
    pub fn hello(
        &mut self,
        client_name: &str,
        suppress_native_toast: bool,
    ) -> io::Result<RpcResponse> {
        let endpoint = self.endpoint.clone();
        self.hello_with_token_source(client_name, suppress_native_toast, move || {
            crate::auth::read_session_token(&endpoint)
        })
    }

    /// [`Self::hello`] with the token source injectable (tests). The source
    /// runs once per attempt, so the single retry always re-reads from
    /// scratch rather than reusing the first attempt's (possibly stale)
    /// token.
    pub(crate) fn hello_with_token_source(
        &mut self,
        client_name: &str,
        suppress_native_toast: bool,
        read_token: impl Fn() -> Option<String>,
    ) -> io::Result<RpcResponse> {
        let mut resp = self.hello_once(client_name, suppress_native_toast, &read_token)?;
        if is_token_rejection(&resp) {
            eprintln!(
                "[mica-mux] ctl hello rejected ({}/{}); retrying once with a freshly read session token",
                resp.error.as_ref().map(|e| e.code.as_str()).unwrap_or("?"),
                err_code::UNAUTHORIZED
            );
            std::thread::sleep(HELLO_TOKEN_RETRY_BACKOFF);
            resp = self.hello_once(client_name, suppress_native_toast, &read_token)?;
        }
        Ok(resp)
    }

    fn hello_once(
        &mut self,
        client_name: &str,
        suppress_native_toast: bool,
        read_token: &impl Fn() -> Option<String>,
    ) -> io::Result<RpcResponse> {
        let params = HelloParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: Some(client_name.to_owned()),
            client_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            suppress_native_toast,
            token: read_token(),
        };
        self.call(
            "hello",
            serde_json::to_value(params).unwrap_or_default(),
            Duration::from_secs(5),
        )
    }

    /// Send one JSON-RPC request and wait up to `timeout` for its matching response.
    /// Any asynchronous events received while waiting are buffered for [`Self::recv_event`].
    pub fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> io::Result<RpcResponse> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let req = RpcRequest {
            id,
            method: method.to_owned(),
            params,
        };
        let encoded = serde_json::to_string(&req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        transport::write_ndjson_line(&mut self.writer, &encoded)?;

        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("mica-mux RPC `{method}` timed out"),
                ));
            }
            match self.rx.recv_timeout(rem) {
                Ok(WireFrame::Response(resp)) if resp.id == id => return Ok(resp),
                Ok(WireFrame::Response(_)) => {}
                Ok(WireFrame::Event(ev)) => self.pending_events.push_back(ev),
                Ok(WireFrame::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("mica-mux connection closed during `{method}`"),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("mica-mux RPC `{method}` timed out"),
                    ));
                }
            }
        }
    }

    /// Receive the next server event (draining buffered events first), waiting up to `timeout`.
    pub fn recv_event(&mut self, timeout: Duration) -> io::Result<Option<RpcEvent>> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Ok(None);
            }
            match self.rx.recv_timeout(rem) {
                Ok(WireFrame::Event(ev)) => return Ok(Some(ev)),
                Ok(WireFrame::Response(_)) => {}
                Ok(WireFrame::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(None);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{self, MuxConfig};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_paths(tag: &str) -> (String, PathBuf) {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("mica-mux-client-{tag}-{pid}-{n}"));
        let _ = std::fs::create_dir_all(&dir);
        let snap = dir.join("default.json");
        #[cfg(windows)]
        let ep = format!(r"\\.\pipe\mica-mux-client-test-{tag}-{pid}-{n}");
        #[cfg(not(windows))]
        let ep = dir.join("ctl.sock").to_string_lossy().into_owned();
        (ep, snap)
    }

    fn enforced_daemon(tag: &str) -> (crate::server::RunningServer, String) {
        let (ep, snap) = unique_paths(tag);
        let srv = server::start(MuxConfig {
            endpoint: ep.clone(),
            snapshot_path: Some(snap),
            discover_wsl: false,
            discover_ssh: false,
            auth_enforced: true,
            ..MuxConfig::default()
        })
        .expect("start enforced test daemon");
        (srv, ep)
    }

    /// 8.6 残余 #2(端到端):enforced daemon,首次读到陈旧 token →
    /// `unauthorized` 应答 → 退避后重读 token 重试一次 → hello 成功。
    #[test]
    fn ctl_hello_retries_once_with_fresh_token_after_rejection() {
        let (_srv, ep) = enforced_daemon("retry");
        let mut client = MuxClient::connect(&ep).expect("connect");
        let first = AtomicBool::new(true);
        let resp = client
            .hello_with_token_source("conflux", false, move || {
                if first.swap(false, Ordering::SeqCst) {
                    // The stale token the bind→token-write window produces.
                    Some("stale0000deadbeef0000feedface0000".into())
                } else {
                    crate::auth::read_session_token(&ep)
                }
            })
            .expect("retry must recover from the stale-token rejection");
        assert!(resp.ok, "fresh-token hello must succeed: {resp:?}");
    }

    /// 8.6 残余 #2(负例):持续错 token 恰好重试一次后如实返回第二个
    /// `unauthorized` 应答(ok=false),不吞错误也不无限循环。
    #[test]
    fn ctl_hello_permanent_rejection_returns_second_unauthorized_response() {
        let (_srv, ep) = enforced_daemon("reject");
        let mut client = MuxClient::connect(&ep).expect("connect");
        let resp = client
            .hello_with_token_source("conflux", false, || {
                Some("wrong0000deadbeef0000feedface0000".into())
            })
            .expect("the response itself is transport-clean");
        assert!(!resp.ok);
        assert!(
            is_token_rejection(&resp),
            "second rejection must surface as unauthorized: {resp:?}"
        );
    }
}
