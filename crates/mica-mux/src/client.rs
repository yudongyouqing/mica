//! Lightweight synchronous JSON-RPC / NDJSON client for `mica-mux` v2 control plane.
//!
//! Spawns one background reader thread per connection so request/response RPCs and
//! asynchronous server events (`events.subscribe`, `screen_frame`) never deadlock
//! and support deterministic timeouts on both Windows Named Pipes and POSIX UDS.

use std::collections::VecDeque;
use std::io::{self, BufReader};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::protocol::{HelloParams, PROTOCOL_VERSION, RpcEvent, RpcRequest, RpcResponse};
use crate::transport::{self, ConnWriter};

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
    pub fn hello(
        &mut self,
        client_name: &str,
        suppress_native_toast: bool,
    ) -> io::Result<RpcResponse> {
        let params = HelloParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: Some(client_name.to_owned()),
            client_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            suppress_native_toast,
            token: crate::auth::read_session_token(&self.endpoint),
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
