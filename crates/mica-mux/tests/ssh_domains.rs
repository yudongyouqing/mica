//! Cross-platform integration tests for SSH dual-tier domains (#198 P1-3A):
//! `ssh_mux` stdio tunnels with lossless reconnect, the `ssh_raw` zero-install
//! fallback with honest capabilities, and `domain_lost` lifecycle.
//!
//! No real SSH server is needed: an injectable `SshTransport` spawns a real
//! `mica-mux proxy --stdio` bridge (via `CARGO_BIN_EXE_mica-mux`) to a real
//! in-process "remote" daemon, or simulates `__MICA_NO_MUX__` / dead networks.

use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mica_core::ipc::BadgeState;
use mica_mux::client::MuxClient;
use mica_mux::domain::ssh::{SshConfig, SshProbeOutcome, SshTransport};
use mica_mux::protocol::{
    MicaDomainCapabilities, MicaDomainInfo, MicaDomainKind, MicaDomainState, MicaPaneInfo,
    MicaPaneOwner, MicaPathStyle, err_code,
};
use mica_mux::server::{self, MuxConfig};
use portable_pty::CommandBuilder;
use serde_json::json;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_endpoint(tag: &str) -> String {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\mica-mux-ssh-test-{tag}-{pid}-{n}")
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::temp_dir().join(format!("mica-mux-ssh-test-{pid}-{n}"));
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{tag}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

fn interactive_shell_argv() -> Vec<&'static str> {
    #[cfg(windows)]
    {
        vec!["cmd.exe", "/Q"]
    }
    #[cfg(not(windows))]
    {
        vec!["/bin/sh"]
    }
}

/// Command that prints `$MICA_PANE_ID` inside the (interactive) remote shell.
fn echo_pane_id_command() -> String {
    #[cfg(windows)]
    {
        r"echo MICA_ENV_ID=%MICA_PANE_ID%".to_string() + "\r"
    }
    #[cfg(not(windows))]
    {
        r#"printf 'MICA_ENV_ID=%s\n' "$MICA_PANE_ID""#.to_string() + "\r"
    }
}

fn echo_marker_command(marker: &str) -> String {
    #[cfg(windows)]
    {
        format!("echo {marker}\r")
    }
    #[cfg(not(windows))]
    {
        format!("printf '{marker}\\n'\r")
    }
}

/// Pre-probe baseline descriptor, mirroring `~/.ssh/config` discovery output.
fn ssh_domain_stub(alias: &str) -> MicaDomainInfo {
    MicaDomainInfo {
        domain_id: format!("ssh:{alias}"),
        kind: MicaDomainKind::SshRaw,
        state: MicaDomainState::Disconnected,
        os: "linux".into(),
        path_style: MicaPathStyle::Posix,
        hostname: Some(alias.to_string()),
        rtt_ms: None,
        capabilities: MicaDomainCapabilities {
            env_injection: false,
            lossless_reconnect: false,
            kitty_graphics: false,
            process_inspect: false,
        },
    }
}

/// Test SSH transport: bridges through a real `mica-mux proxy --stdio` child,
/// answers `__MICA_NO_MUX__`, or fails outright once `fail_after` is reached.
struct FakeTransport {
    ctl_endpoint: String,
    no_mux_hostname: String,
    no_mux: bool,
    /// Probe calls at/after this ordinal fail (simulated permanent drop).
    fail_after: usize,
    calls: AtomicUsize,
    bridge: Mutex<Option<Child>>,
}

impl FakeTransport {
    fn kill_bridge(&self) {
        if let Some(mut child) = self.bridge.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl SshTransport for FakeTransport {
    fn probe_connect(&self, _alias: &str) -> io::Result<SshProbeOutcome> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n >= self.fail_after {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "simulated permanent network drop",
            ));
        }
        if self.no_mux {
            return Ok(SshProbeOutcome::NoMux {
                hostname: self.no_mux_hostname.clone(),
            });
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_mica-mux"))
            .args(["proxy", "--stdio", "--socket", &self.ctl_endpoint])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let reader = child.stdout.take().expect("bridge stdout");
        let writer = child.stdin.take().expect("bridge stdin");
        *self.bridge.lock().unwrap() = Some(child);
        Ok(SshProbeOutcome::Mux {
            reader: Box::new(reader),
            writer: Box::new(writer),
        })
    }

    fn build_raw_command(
        &self,
        _alias: &str,
        _cwd: Option<&str>,
        _argv: Option<&[String]>,
    ) -> CommandBuilder {
        // Short-lived local stand-in for `ssh -tt`: lives ~1s, then exits so
        // the domain_lost path observes an unexpected raw relay exit.
        #[cfg(windows)]
        {
            let mut c = CommandBuilder::new("cmd.exe");
            c.args(["/C", "ping -n 2 127.0.0.1 > nul"]);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = CommandBuilder::new("/bin/sh");
            c.args(["-c", "sleep 1"]);
            c
        }
    }
}

fn test_ssh_config() -> SshConfig {
    SshConfig {
        reconnect_delays_ms: vec![50, 100, 150],
        ping_interval_ms: 60_000,
        ping_timeout_ms: 60_000,
        connect_timeout_ms: 10_000,
        ctl_timeout_ms: 10_000,
    }
}

/// Wait for the next `domain_state_changed` carrying `state`, failing fast if
/// a `pane_closed` for `pane_id` sneaks in while one was not expected.
fn expect_domain_state(
    client: &mut MuxClient,
    state: &str,
    forbid_pane_closed: Option<u64>,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let Some(ev) = client
            .recv_event(Duration::from_millis(250))
            .expect("recv_event")
        else {
            continue;
        };
        match ev.event.as_str() {
            "domain_state_changed" => {
                assert_eq!(
                    ev.data["state"],
                    json!(state),
                    "unexpected domain state transition: {:?}",
                    ev.data
                );
                return ev.data;
            }
            "pane_closed" if forbid_pane_closed.is_some() => {
                panic!(
                    "pane_closed arrived while expecting domain_state_changed({state}): {:?}",
                    ev.data
                );
            }
            _ => {}
        }
    }
    panic!("timed out waiting for domain_state_changed({state})");
}

fn read_until_marker(client: &mut MuxClient, pane_id: u64, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let read = client
            .call(
                "pane.read",
                json!({ "pane_id": pane_id, "lines": 60, "scrollback": true }),
                Duration::from_secs(3),
            )
            .expect("pane.read");
        if read.ok
            && let Some(text) = read.result.as_ref().and_then(|v| v["text"].as_str())
            && text.contains(marker)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("pane {pane_id} never showed `{marker}`");
}

/// Wait until BOTH the `disconnected` domain transition and the matching
/// `pane_closed(domain_lost)` arrived (either order is legal).
fn expect_disconnect_and_domain_lost(client: &mut MuxClient, domain_id: &str, pane_id: u64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_disconnected = false;
    let mut saw_closed = false;
    while Instant::now() < deadline && !(saw_disconnected && saw_closed) {
        let Some(ev) = client
            .recv_event(Duration::from_millis(250))
            .expect("recv_event")
        else {
            continue;
        };
        match ev.event.as_str() {
            "domain_state_changed" if ev.data["state"] == json!("disconnected") => {
                assert_eq!(ev.data["domain_id"], json!(domain_id));
                assert_eq!(ev.data["affected_pane_ids"], json!([pane_id]));
                saw_disconnected = true;
            }
            "pane_closed" => {
                assert_eq!(ev.data["pane_id"], json!(pane_id));
                assert_eq!(ev.data["reason"], json!("domain_lost"));
                saw_closed = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_disconnected,
        "missing domain_state_changed(disconnected) for {domain_id}"
    );
    assert!(
        saw_closed,
        "missing pane_closed(domain_lost) for pane {pane_id}"
    );
}

/// Tier-1 end to end: spawn over a real stdio tunnel, live I/O, network drop →
/// `reconnecting` (NO `pane_closed`), automatic re-bridge → `connected`, and
/// continued I/O on the exact same local `pane_id`.
#[test]
fn ssh_mux_spawn_io_and_lossless_reconnect_over_stdio_tunnel() {
    let remote_ep = unique_endpoint("mux-remote");
    let mut remote = server::start(MuxConfig {
        endpoint: remote_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        ..MuxConfig::default()
    })
    .expect("start remote mux server");

    let transport = Arc::new(FakeTransport {
        ctl_endpoint: remote_ep.clone(),
        no_mux_hostname: String::new(),
        no_mux: false,
        fail_after: usize::MAX,
        calls: AtomicUsize::new(0),
        bridge: Mutex::new(None),
    });

    let local_ep = unique_endpoint("mux-local");
    let mut local = server::start(MuxConfig {
        endpoint: local_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        extra_domains: vec![ssh_domain_stub("gpu-01")],
        ssh_transport: Some(transport.clone() as Arc<dyn SshTransport>),
        ssh: test_ssh_config(),
        ..MuxConfig::default()
    })
    .expect("start local mux server");

    let mut client = MuxClient::connect(&local_ep).expect("connect local");
    assert!(client.hello("conflux", false).expect("hello").ok);
    assert!(
        client
            .call(
                "events.subscribe",
                json!({ "events": ["domain_state_changed", "pane_closed", "pane_exited"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    // Occupy local pane id 1 so the tunnel pane's local id (2) provably differs
    // from the remote-side id (1): the env crossing must be the injected LOCAL id.
    let warmup = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": interactive_shell_argv() }),
            Duration::from_secs(10),
        )
        .expect("spawn warmup pane");
    assert!(warmup.ok, "warmup spawn failed: {:?}", warmup.error);

    let spawned = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "domain_id": "ssh:gpu-01",
                "argv": interactive_shell_argv(),
                "owner": "conflux",
            }),
            Duration::from_secs(20),
        )
        .expect("spawn remote pane");
    assert!(spawned.ok, "remote spawn failed: {:?}", spawned.error);
    let info: MicaPaneInfo =
        serde_json::from_value(spawned.result.expect("spawn result")).expect("pane info");
    assert_eq!(info.domain_id, "ssh:gpu-01");
    assert_eq!(info.domain_kind, MicaDomainKind::SshMux);
    assert_eq!(info.domain_state, MicaDomainState::Connected);
    assert_eq!(info.path_style, MicaPathStyle::Posix);
    assert_eq!(info.pid, None);
    assert_eq!(info.owner, MicaPaneOwner::Conflux);

    // The registry shows the upgraded dual-tier descriptor with a real RTT.
    let domains: Vec<MicaDomainInfo> = serde_json::from_value(
        client
            .call("domain.list", json!({}), Duration::from_secs(3))
            .expect("domain.list")
            .result
            .unwrap(),
    )
    .expect("domains");
    let d = domains
        .iter()
        .find(|d| d.domain_id == "ssh:gpu-01")
        .expect("ssh domain listed");
    assert_eq!(d.kind, MicaDomainKind::SshMux);
    assert_eq!(d.state, MicaDomainState::Connected);
    assert_eq!(d.path_style, MicaPathStyle::Posix);
    assert!(d.rtt_ms.is_some(), "handshake Ping/Pong must record rtt_ms");
    assert!(d.capabilities.env_injection);
    assert!(d.capabilities.lossless_reconnect);
    assert!(d.capabilities.kitty_graphics);
    assert!(d.capabilities.process_inspect);

    // Initial tier-1 connect announces `connected` once.
    let initial = expect_domain_state(&mut client, "connected", Some(info.pane_id));
    assert_eq!(initial["domain_id"], json!("ssh:gpu-01"));

    // `$MICA_PANE_ID` inside the remote shell equals the LOCAL pane id.
    let send = client
        .call(
            "pane.send",
            json!({ "pane_id": info.pane_id, "text": echo_pane_id_command(), "literal": true }),
            Duration::from_secs(3),
        )
        .expect("pane.send");
    assert!(send.ok, "pane.send failed: {:?}", send.error);
    read_until_marker(
        &mut client,
        info.pane_id,
        &format!("MICA_ENV_ID={}", info.pane_id),
    );

    // --- Simulate the network drop: kill the active tunnel bridge. ---
    transport.kill_bridge();

    let reconnecting = expect_domain_state(&mut client, "reconnecting", Some(info.pane_id));
    assert_eq!(reconnecting["domain_id"], json!("ssh:gpu-01"));
    assert_eq!(reconnecting["affected_pane_ids"], json!([info.pane_id]));

    // Automatic reconnect re-bridges to the still-running remote daemon; the
    // same local pane id survives with continued live I/O.
    let connected = expect_domain_state(&mut client, "connected", Some(info.pane_id));
    assert_eq!(connected["domain_id"], json!("ssh:gpu-01"));
    assert_eq!(connected["affected_pane_ids"], json!([info.pane_id]));

    let marker = "RECONNECTED_LIVE_IO_9001";
    let send2 = client
        .call(
            "pane.send",
            json!({ "pane_id": info.pane_id, "text": echo_marker_command(marker), "literal": true }),
            Duration::from_secs(3),
        )
        .expect("pane.send after reconnect");
    assert!(
        send2.ok,
        "pane.send after reconnect failed: {:?}",
        send2.error
    );
    read_until_marker(&mut client, info.pane_id, marker);

    // The pane still lists with the same id / connected domain.
    let panes: Vec<MicaPaneInfo> = serde_json::from_value(
        client
            .call(
                "pane.list",
                json!({ "domain_id": "ssh:gpu-01" }),
                Duration::from_secs(3),
            )
            .expect("pane.list")
            .result
            .unwrap(),
    )
    .expect("panes");
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].pane_id, info.pane_id);
    assert_eq!(panes[0].domain_state, MicaDomainState::Connected);

    local.shutdown();
    remote.shutdown();
}

/// Tier-2 zero-install fallback: `__MICA_NO_MUX__` → honest `SshRaw`
/// capabilities, and an unexpectedly exiting raw relay emits
/// `domain_state_changed(disconnected)` + `pane_closed(domain_lost)`.
#[test]
fn ssh_raw_zero_install_fallback_reports_honest_capabilities_and_domain_lost() {
    let transport = Arc::new(FakeTransport {
        ctl_endpoint: unique_endpoint("raw-unused"),
        no_mux_hostname: "bastion.prod.internal".into(),
        no_mux: true,
        fail_after: usize::MAX,
        calls: AtomicUsize::new(0),
        bridge: Mutex::new(None),
    });
    let ep = unique_endpoint("raw-local");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        extra_domains: vec![ssh_domain_stub("bastion")],
        ssh_transport: Some(transport.clone() as Arc<dyn SshTransport>),
        ssh: test_ssh_config(),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);
    assert!(
        client
            .call(
                "events.subscribe",
                json!({ "events": ["domain_state_changed", "pane_closed", "pane_exited"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    // `domain.reconnect` actively probes: tier-2 answers honestly.
    let reconnected: MicaDomainInfo = serde_json::from_value(
        client
            .call(
                "domain.reconnect",
                json!({ "domain_id": "ssh:bastion" }),
                Duration::from_secs(10),
            )
            .expect("domain.reconnect")
            .result
            .unwrap(),
    )
    .expect("domain info");
    assert_eq!(reconnected.domain_id, "ssh:bastion");
    assert_eq!(reconnected.kind, MicaDomainKind::SshRaw);
    assert_eq!(reconnected.state, MicaDomainState::Connected);
    assert_eq!(
        reconnected.hostname.as_deref(),
        Some("bastion.prod.internal")
    );
    assert_eq!(reconnected.path_style, MicaPathStyle::Posix);
    assert_eq!(reconnected.rtt_ms, None);
    assert!(!reconnected.capabilities.env_injection);
    assert!(!reconnected.capabilities.lossless_reconnect);
    assert!(!reconnected.capabilities.kitty_graphics);
    assert!(!reconnected.capabilities.process_inspect);
    let connected_ev = expect_domain_state(&mut client, "connected", None);
    assert_eq!(connected_ev["domain_id"], json!("ssh:bastion"));

    // Raw spawn lands in a local `ssh -tt` PTY (here: the short-lived fake).
    let spawned = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "domain_id": "ssh:bastion" }),
            Duration::from_secs(10),
        )
        .expect("spawn raw pane");
    assert!(spawned.ok, "raw spawn failed: {:?}", spawned.error);
    let info: MicaPaneInfo =
        serde_json::from_value(spawned.result.expect("spawn result")).expect("pane info");
    assert_eq!(info.domain_kind, MicaDomainKind::SshRaw);
    assert_eq!(info.domain_state, MicaDomainState::Connected);
    assert_eq!(info.path_style, MicaPathStyle::Posix);
    assert_eq!(info.pid, None);

    // The fake relay exits on its own → disconnected + domain_lost.
    expect_disconnect_and_domain_lost(&mut client, "ssh:bastion", info.pane_id);

    // Domain flipped back to disconnected in the registry.
    let domains: Vec<MicaDomainInfo> = serde_json::from_value(
        client
            .call("domain.list", json!({}), Duration::from_secs(3))
            .expect("domain.list")
            .result
            .unwrap(),
    )
    .expect("domains");
    assert_eq!(
        domains
            .iter()
            .find(|d| d.domain_id == "ssh:bastion")
            .map(|d| d.state),
        Some(MicaDomainState::Disconnected)
    );

    srv.shutdown();
}

/// Reconnect budget exhausted: `reconnecting` → `disconnected` plus
/// `pane_closed(reason = "domain_lost")` for every tunnel pane.
#[test]
fn ssh_mux_exhausted_reconnect_emits_disconnected_and_domain_lost() {
    let remote_ep = unique_endpoint("exh-remote");
    let mut remote = server::start(MuxConfig {
        endpoint: remote_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        ..MuxConfig::default()
    })
    .expect("start remote mux server");

    // First probe bridges fine; every reconnect attempt fails permanently.
    let transport = Arc::new(FakeTransport {
        ctl_endpoint: remote_ep.clone(),
        no_mux_hostname: String::new(),
        no_mux: false,
        fail_after: 1,
        calls: AtomicUsize::new(0),
        bridge: Mutex::new(None),
    });

    let local_ep = unique_endpoint("exh-local");
    let mut local = server::start(MuxConfig {
        endpoint: local_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        extra_domains: vec![ssh_domain_stub("gpu-02")],
        ssh_transport: Some(transport.clone() as Arc<dyn SshTransport>),
        ssh: test_ssh_config(),
        ..MuxConfig::default()
    })
    .expect("start local mux server");

    let mut client = MuxClient::connect(&local_ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);
    assert!(
        client
            .call(
                "events.subscribe",
                json!({ "events": ["domain_state_changed", "pane_closed", "pane_exited"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    let spawned = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "domain_id": "ssh:gpu-02",
                "argv": interactive_shell_argv(),
            }),
            Duration::from_secs(20),
        )
        .expect("spawn remote pane");
    assert!(spawned.ok, "remote spawn failed: {:?}", spawned.error);
    let info: MicaPaneInfo =
        serde_json::from_value(spawned.result.expect("spawn result")).expect("pane info");
    assert_eq!(info.domain_kind, MicaDomainKind::SshMux);

    // Drain the initial connected announcement.
    let initial = expect_domain_state(&mut client, "connected", Some(info.pane_id));
    assert_eq!(initial["domain_id"], json!("ssh:gpu-02"));

    // Kill the bridge; all three (fast) retry attempts fail.
    transport.kill_bridge();

    let reconnecting = expect_domain_state(&mut client, "reconnecting", Some(info.pane_id));
    assert_eq!(reconnecting["affected_pane_ids"], json!([info.pane_id]));

    expect_disconnect_and_domain_lost(&mut client, "ssh:gpu-02", info.pane_id);

    // The pane is gone and the domain is `disconnected`; a fresh spawn now
    // fails fast with `domain_disconnected` instead of hanging.
    let panes: Vec<MicaPaneInfo> = serde_json::from_value(
        client
            .call(
                "pane.list",
                json!({ "domain_id": "ssh:gpu-02" }),
                Duration::from_secs(3),
            )
            .expect("pane.list")
            .result
            .unwrap(),
    )
    .expect("panes");
    assert!(panes.is_empty());

    let respawn = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "domain_id": "ssh:gpu-02",
                "argv": interactive_shell_argv(),
            }),
            Duration::from_secs(15),
        )
        .expect("respawn attempt");
    assert!(!respawn.ok);
    assert_eq!(
        respawn.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::DOMAIN_DISCONNECTED)
    );

    local.shutdown();
    remote.shutdown();
}

/// T6 metadata forwarding: `pane.set_title` / `pane.set_badge` on an `ssh_mux`
/// pane are also applied on the remote daemon (visible via a direct
/// control-plane connection to the remote server), so custom metadata is
/// consistent across daemons and survives a local-daemon restart.
#[test]
fn ssh_mux_set_title_and_badge_forward_to_remote_daemon() {
    let remote_ep = unique_endpoint("meta-remote");
    let mut remote = server::start(MuxConfig {
        endpoint: remote_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        ..MuxConfig::default()
    })
    .expect("start remote mux server");

    let transport = Arc::new(FakeTransport {
        ctl_endpoint: remote_ep.clone(),
        no_mux_hostname: String::new(),
        no_mux: false,
        fail_after: usize::MAX,
        calls: AtomicUsize::new(0),
        bridge: Mutex::new(None),
    });

    let local_ep = unique_endpoint("meta-local");
    let mut local = server::start(MuxConfig {
        endpoint: local_ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        extra_domains: vec![ssh_domain_stub("meta-01")],
        ssh_transport: Some(transport.clone() as Arc<dyn SshTransport>),
        ssh: test_ssh_config(),
        ..MuxConfig::default()
    })
    .expect("start local mux server");

    let mut client = MuxClient::connect(&local_ep).expect("connect local");
    assert!(client.hello("conflux", false).expect("hello").ok);

    let spawned = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "domain_id": "ssh:meta-01",
                "argv": interactive_shell_argv(),
                "owner": "conflux",
            }),
            Duration::from_secs(20),
        )
        .expect("spawn remote pane");
    assert!(spawned.ok, "remote spawn failed: {:?}", spawned.error);
    let info: MicaPaneInfo =
        serde_json::from_value(spawned.result.expect("spawn result")).expect("pane info");

    // Custom title + attention badge set locally...
    let titled = client
        .call(
            "pane.set_title",
            json!({ "pane_id": info.pane_id, "set": "deploy pipeline" }),
            Duration::from_secs(3),
        )
        .expect("set_title");
    assert!(titled.ok, "set_title failed: {:?}", titled.error);
    let badged = client
        .call(
            "pane.set_badge",
            json!({
                "pane_id": info.pane_id,
                "state": "attention",
                "text": "awaiting approval",
                "sticky": true,
            }),
            Duration::from_secs(3),
        )
        .expect("set_badge");
    assert!(badged.ok, "set_badge failed: {:?}", badged.error);

    // ...must reach the remote daemon (fire-and-forget over the tunnel: poll
    // the remote control plane until the mirrored pane carries them).
    let mut remote_client = MuxClient::connect(&remote_ep).expect("connect remote");
    assert!(
        remote_client
            .hello("meta-verifier", false)
            .expect("hello")
            .ok
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let panes: Vec<MicaPaneInfo> = serde_json::from_value(
            remote_client
                .call("pane.list", json!({}), Duration::from_secs(3))
                .expect("remote pane.list")
                .result
                .unwrap(),
        )
        .expect("remote panes");
        let Some(mirrored) = panes.first() else {
            panic!("remote pane never appeared");
        };
        let badge_ok = mirrored
            .badge
            .as_ref()
            .is_some_and(|b| b.state == BadgeState::Attention && b.sticky);
        if mirrored.title == "deploy pipeline" && badge_ok {
            assert_eq!(
                mirrored.badge.as_ref().and_then(|b| b.text.clone()),
                Some("awaiting approval".to_string())
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "remote daemon never mirrored the forwarded metadata: {mirrored:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    local.shutdown();
    remote.shutdown();
}

/// F5-04: ssh_mux 握手阻塞读有强制 deadline——远端 accept 后吞声(传输层
/// 健康、进程不发 Hello 也不关流)时,握手超时把域拨回 Idle,后续 spawn
/// 会发起新的探测。此前 connect 线程在 `read_exact` 里永久阻塞,域永远卡
/// 死在 `Connecting`,后续 spawn 全部得到 "is still connecting"。
#[test]
fn wedged_remote_handshake_times_out_and_domain_recovers_to_idle() {
    /// Test transport whose "tunnel" is a child that accepts (its stdout is
    /// the stream) but never writes a byte and never closes it: exactly the
    /// wedged-remote-process scenario the Phase-D watchdog exists for.
    struct WedgedTransport {
        calls: AtomicUsize,
        children: Mutex<Vec<Child>>,
    }

    impl WedgedTransport {
        fn kill_all(&self) {
            for mut child in self.children.lock().unwrap().drain(..) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for WedgedTransport {
        fn drop(&mut self) {
            self.kill_all();
        }
    }

    impl SshTransport for WedgedTransport {
        fn probe_connect(&self, _alias: &str) -> io::Result<SshProbeOutcome> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            #[cfg(windows)]
            let mut child = Command::new("cmd.exe")
                .args(["/C", "ping -n 120 127.0.0.1 > nul"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            #[cfg(not(windows))]
            let mut child = Command::new("/bin/sh")
                .args(["-c", "sleep 120"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let reader = child.stdout.take().expect("wedged stdout");
            let writer = child.stdin.take().expect("wedged stdin");
            self.children.lock().unwrap().push(child);
            Ok(SshProbeOutcome::Mux {
                reader: Box::new(reader),
                writer: Box::new(writer),
            })
        }

        fn build_raw_command(
            &self,
            _alias: &str,
            _cwd: Option<&str>,
            _argv: Option<&[String]>,
        ) -> CommandBuilder {
            let mut c = CommandBuilder::new(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" });
            if cfg!(windows) {
                c.args(["/C", "ping -n 2 127.0.0.1 > nul"]);
            } else {
                c.args(["-c", "sleep 1"]);
            }
            c
        }
    }

    let transport = Arc::new(WedgedTransport {
        calls: AtomicUsize::new(0),
        children: Mutex::new(Vec::new()),
    });
    let ep = unique_endpoint("wedged-local");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(300),
        extra_domains: vec![ssh_domain_stub("wedged")],
        ssh_transport: Some(transport.clone() as Arc<dyn SshTransport>),
        ssh: SshConfig {
            reconnect_delays_ms: vec![50],
            ping_interval_ms: 60_000,
            ping_timeout_ms: 60_000,
            // Short handshake budget: the test must fail fast, not hang.
            connect_timeout_ms: 700,
            ctl_timeout_ms: 10_000,
        },
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);

    // First spawn against the wedged remote: bounded failure.
    let spawn_params = json!({
        "mode": "headless",
        "domain_id": "ssh:wedged",
        "argv": interactive_shell_argv(),
    });
    let started = Instant::now();
    let first = client
        .call("pane.spawn", spawn_params.clone(), Duration::from_secs(15))
        .expect("first spawn attempt");
    assert!(!first.ok, "wedged handshake must fail: {:?}", first.result);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "handshake failure must arrive within the connect budget, took {:?}",
        started.elapsed()
    );

    // Give the connect thread time to observe the timeout and abort the
    // session back to `Idle`.
    std::thread::sleep(Duration::from_millis(700));

    // Second attempt must launch a FRESH probe (calls == 2) — proof the
    // domain left the wedged `Connecting` state. Before the fix the connect
    // thread stayed blocked forever and every later spawn got
    // "is still connecting" without any new probe.
    let second = client
        .call("pane.spawn", spawn_params, Duration::from_secs(15))
        .expect("second spawn attempt");
    assert!(!second.ok);
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        2,
        "a new probe must be launched — the domain must not stay stuck Connecting"
    );

    srv.shutdown();
    transport.kill_all();
}
