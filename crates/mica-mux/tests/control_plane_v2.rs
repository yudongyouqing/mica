//! Cross-platform integration tests for `mica-mux` v2 control plane (#194 / #209).
//!
//! Runs identically on Windows (Named Pipe with Private User DACL) and POSIX (0700/0600 UDS).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mica_mux::client::MuxClient;
use mica_mux::protocol::{
    MicaDomainCapabilities, MicaDomainInfo, MicaDomainKind, MicaDomainState, MicaPaneInfo,
    MicaPaneOwner, MicaPathStyle, MicaScreenFrame, PROTOCOL_VERSION, ScreenFrameMode, err_code,
};
use mica_mux::server::{self, MuxConfig};
use serde_json::json;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_endpoint(tag: &str) -> String {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\mica-mux-test-{tag}-{pid}-{n}")
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::temp_dir().join(format!("mica-mux-test-{pid}-{n}"));
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{tag}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

fn echo_pane_id_argv() -> Vec<&'static str> {
    #[cfg(windows)]
    {
        vec!["cmd.exe", "/C", "echo MICA_ENV_ID=%MICA_PANE_ID%"]
    }
    #[cfg(not(windows))]
    {
        vec![
            "/bin/sh",
            "-c",
            "printf 'MICA_ENV_ID=%s\\n' \"$MICA_PANE_ID\"",
        ]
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

/// Synthetic `wsl:Ubuntu-24.04` domain descriptor (deterministic on every OS —
/// no real WSL involved; capabilities mirror a distro without a remote mux).
fn synthetic_wsl_domain(state: MicaDomainState) -> MicaDomainInfo {
    MicaDomainInfo {
        domain_id: "wsl:Ubuntu-24.04".into(),
        kind: MicaDomainKind::Wsl,
        state,
        os: "linux".into(),
        path_style: MicaPathStyle::Posix,
        hostname: Some("Ubuntu-24.04".into()),
        rtt_ms: Some(0),
        capabilities: MicaDomainCapabilities {
            env_injection: true,
            lossless_reconnect: false,
            kitty_graphics: true,
            process_inspect: false,
        },
    }
}

/// `domain.list` / `hello.domains` surface injected domains, and
/// `domain.reconnect` flips state + emits `domain_state_changed` (#198 Part 1).
#[test]
fn domain_list_hello_and_reconnect_emit_domain_state_changed() {
    let ep = unique_endpoint("domain");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        extra_domains: vec![synthetic_wsl_domain(MicaDomainState::Disconnected)],
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    let hello = client.hello("conflux", false).expect("hello");
    assert!(hello.ok);

    // hello.domains carries local + the injected wsl domain.
    let domains: Vec<MicaDomainInfo> =
        serde_json::from_value(hello.result.expect("hello result")["domains"].clone())
            .expect("domains vec");
    assert_eq!(domains.len(), 2);
    assert_eq!(domains[0].domain_id, "local");
    assert_eq!(domains[1].domain_id, "wsl:Ubuntu-24.04");
    assert_eq!(domains[1].kind, MicaDomainKind::Wsl);
    assert_eq!(domains[1].state, MicaDomainState::Disconnected);
    assert_eq!(domains[1].path_style, MicaPathStyle::Posix);
    assert_eq!(domains[1].os, "linux");

    // domain.list mirrors the same registry.
    let listed: Vec<MicaDomainInfo> = serde_json::from_value(
        client
            .call("domain.list", json!({}), Duration::from_secs(3))
            .expect("domain.list")
            .result
            .unwrap(),
    )
    .expect("domains vec");
    assert_eq!(
        listed
            .iter()
            .map(|d| d.domain_id.clone())
            .collect::<Vec<_>>(),
        vec!["local".to_string(), "wsl:Ubuntu-24.04".to_string()]
    );

    // Unknown domain_id -> bad_target.
    let unknown = client
        .call(
            "domain.reconnect",
            json!({ "domain_id": "wsl:does-not-exist" }),
            Duration::from_secs(3),
        )
        .expect("reconnect unknown");
    assert!(!unknown.ok);
    assert_eq!(
        unknown.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::BAD_TARGET)
    );

    // pane.spawn into an unregistered wsl domain -> domain_unsupported.
    let unsupported = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "domain_id": "wsl:not-registered" }),
            Duration::from_secs(3),
        )
        .expect("spawn unknown domain");
    assert!(!unsupported.ok);
    assert_eq!(
        unsupported.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::DOMAIN_UNSUPPORTED)
    );

    // Subscribe, then reconnect: event must carry state + affected pane ids.
    let sub = client
        .call(
            "events.subscribe",
            json!({ "events": ["domain_state_changed"] }),
            Duration::from_secs(3),
        )
        .expect("subscribe");
    assert!(sub.ok);

    let reconnected: MicaDomainInfo = serde_json::from_value(
        client
            .call(
                "domain.reconnect",
                json!({ "domain_id": "wsl:Ubuntu-24.04" }),
                Duration::from_secs(3),
            )
            .expect("reconnect")
            .result
            .unwrap(),
    )
    .expect("domain info");
    assert_eq!(reconnected.domain_id, "wsl:Ubuntu-24.04");
    assert_eq!(reconnected.state, MicaDomainState::Connected);

    let ev = client
        .recv_event(Duration::from_secs(2))
        .expect("recv event")
        .expect("expected domain_state_changed");
    assert_eq!(ev.event, "domain_state_changed");
    assert_eq!(ev.data["domain_id"], json!("wsl:Ubuntu-24.04"));
    assert_eq!(ev.data["state"], json!("connected"));
    assert_eq!(ev.data["affected_pane_ids"], json!([]));

    // local reconnect is an idempotent no-op returning the local descriptor.
    let local: MicaDomainInfo = serde_json::from_value(
        client
            .call(
                "domain.reconnect",
                json!({ "domain_id": "local" }),
                Duration::from_secs(3),
            )
            .expect("reconnect local")
            .result
            .unwrap(),
    )
    .expect("local domain info");
    assert_eq!(local.domain_id, "local");
    assert_eq!(local.kind, MicaDomainKind::Local);

    srv.shutdown();
}

/// `cwd_changed` carries the full §5 payload: `path_style` plus
/// `host_mapped_cwd` (null on local panes, `\\wsl.localhost\...` on WSL panes).
#[test]
fn cwd_changed_event_includes_path_style_and_host_mapped_cwd() {
    let ep = unique_endpoint("cwd-ev");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);
    assert!(
        client
            .call(
                "events.subscribe",
                json!({ "events": ["cwd_changed"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    let spawned = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": interactive_shell_argv() }),
            Duration::from_secs(5),
        )
        .expect("spawn shell");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // Make the shell broadcast OSC 7 with a POSIX path (exercises the P1-2A
    // leading-slash fix end to end: cwd must be "/home/alice/proj").
    let osc7_command: String = {
        #[cfg(windows)]
        {
            // The pane runs cmd.exe; hop through powershell to emit raw ESC/BEL bytes.
            r#"powershell -NoProfile -Command "[Console]::Write([string][char]27 + ']7;file://myhost/home/alice/proj' + [string][char]7)""#
                .to_string()
        }
        #[cfg(not(windows))]
        {
            r#"printf '\033]7;file://myhost/home/alice/proj\007'"#.to_string()
        }
    };
    let send = client
        .call(
            "pane.send",
            json!({
                "pane_id": pane.pane_id,
                "text": format!("{osc7_command}\r"),
                "literal": true
            }),
            Duration::from_secs(3),
        )
        .expect("pane.send");
    assert!(send.ok);

    let expected_style = if cfg!(windows) {
        json!("windows")
    } else {
        json!("posix")
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_payload = false;
    while Instant::now() < deadline && !saw_payload {
        if let Some(ev) = client.recv_event(Duration::from_millis(250)).expect("recv") {
            assert_eq!(ev.event, "cwd_changed");
            if ev.data["cwd"] == json!("/home/alice/proj") {
                assert_eq!(ev.data["pane_id"], json!(pane.pane_id));
                assert_eq!(ev.data["path_style"], expected_style);
                // Local pane: no host mapping, but the key must be present.
                assert!(ev.data.get("host_mapped_cwd").is_some());
                assert_eq!(ev.data["host_mapped_cwd"], serde_json::Value::Null);
                saw_payload = true;
            }
        }
    }
    assert!(
        saw_payload,
        "expected cwd_changed with cwd=/home/alice/proj, path_style, host_mapped_cwd"
    );

    // WSL mapping helper feeds the non-null half of the contract on every OS.
    assert_eq!(
        mica_mux::domain::wsl::wsl_posix_to_host_mapped_cwd("Ubuntu-24.04", "/home/alice/repo"),
        Some(r"\\wsl.localhost\Ubuntu-24.04\home\alice\repo".to_string())
    );

    let _ = client.call(
        "pane.close",
        json!({ "pane_id": pane.pane_id }),
        Duration::from_secs(3),
    );
    srv.shutdown();
}

#[test]
fn hello_negotiation_and_suppress_native_toast_lifecycle() {
    let ep = unique_endpoint("hello");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut c1 = MuxClient::connect(&ep).expect("connect c1");

    // Version mismatch must fail cleanly with protocol_mismatch.
    let bad = c1
        .call(
            "hello",
            json!({
                "protocol_version": 1,
                "client_name": "legacy",
                "client_version": "0.1.0",
            }),
            Duration::from_secs(3),
        )
        .expect("call bad hello");
    assert!(!bad.ok);
    assert_eq!(
        bad.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::PROTOCOL_MISMATCH)
    );

    // Valid v2 hello with suppress_native_toast = true.
    let ok = c1.hello("conflux", true).expect("call v2 hello");
    assert!(ok.ok, "v2 hello failed: {:?}", ok.error);
    let result = ok.result.expect("hello result");
    assert_eq!(result["protocol_version"], json!(PROTOCOL_VERSION));
    assert!(!srv.suppress_native_toast_active());

    // Toast suppression activates only once the client subscribes to `osc_notification`.
    let sub = c1
        .call(
            "events.subscribe",
            json!({ "events": ["osc_notification"] }),
            Duration::from_secs(3),
        )
        .expect("subscribe osc_notification");
    assert!(sub.ok);
    assert!(srv.suppress_native_toast_active());

    // Dropping the client must automatically restore native toast delivery.
    drop(c1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while srv.suppress_native_toast_active() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !srv.suppress_native_toast_active(),
        "suppress_native_toast must reset after client disconnects"
    );

    srv.shutdown();
}

#[test]
fn headless_spawn_injects_non_overridable_mica_pane_id_and_supports_metadata_crud() {
    let ep = unique_endpoint("spawn");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);

    // Overriding MICA_PANE_ID via env must be rejected.
    let rejected = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "argv": echo_pane_id_argv(),
                "env": { "MICA_PANE_ID": "999" },
            }),
            Duration::from_secs(5),
        )
        .expect("spawn with override");
    assert!(!rejected.ok);
    assert_eq!(
        rejected.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::INVALID_PARAMS)
    );

    // Valid headless spawn with owner=conflux and custom metadata.
    let spawned = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "argv": echo_pane_id_argv(),
                "owner": "conflux",
                "metadata": {
                    "conflux.thread_id": "thread-42",
                    "conflux.agent_role": "coder"
                }
            }),
            Duration::from_secs(5),
        )
        .expect("spawn headless pane");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let info: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");
    assert!(info.pane_id >= 1);
    assert_eq!(info.domain_id, "local");
    assert_eq!(info.domain_kind, MicaDomainKind::Local);
    assert!(!info.gui_attached);
    assert_eq!(info.owner, MicaPaneOwner::Conflux);
    assert_eq!(
        info.metadata.get("conflux.thread_id").map(String::as_str),
        Some("thread-42")
    );

    // Verify child actually saw injected MICA_PANE_ID=<pane_id>.
    let expected = format!("MICA_ENV_ID={}", info.pane_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_env = false;
    while Instant::now() < deadline {
        let read = client
            .call(
                "pane.read",
                json!({ "pane_id": info.pane_id, "lines": 40, "scrollback": true }),
                Duration::from_secs(3),
            )
            .expect("pane.read");
        if read.ok
            && let Some(text) = read.result.as_ref().and_then(|v| v["text"].as_str())
            && text.contains(&expected)
        {
            saw_env = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_env, "expected child output to contain `{expected}`");

    // pane.focus(attach_gui=true) returns gui_not_attached in Slice 2A (before PR 2B GUI channel).
    let focus_attach = client
        .call(
            "pane.focus",
            json!({ "pane_id": info.pane_id, "attach_gui": true }),
            Duration::from_secs(3),
        )
        .expect("pane.focus attach");
    assert!(!focus_attach.ok);
    assert_eq!(
        focus_attach.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::GUI_NOT_ATTACHED)
    );

    // pane.set_metadata: add new key + remove existing key via null.
    let meta = client
        .call(
            "pane.set_metadata",
            json!({
                "pane_id": info.pane_id,
                "patch": {
                    "conflux.stage": "testing",
                    "conflux.agent_role": null
                }
            }),
            Duration::from_secs(3),
        )
        .expect("set_metadata");
    assert!(meta.ok);

    let set_title = client
        .call(
            "pane.set_title",
            json!({ "pane_id": info.pane_id, "set": "Conflux Worker" }),
            Duration::from_secs(3),
        )
        .expect("set_title");
    assert!(set_title.ok, "set_title failed: {:?}", set_title.error);

    let set_badge = client
        .call(
            "pane.set_badge",
            json!({
                "pane_id": info.pane_id,
                "state": "attention",
                "text": "Need approval",
                "sticky": true
            }),
            Duration::from_secs(3),
        )
        .expect("set_badge");
    assert!(set_badge.ok);

    // pane.list reflects all updates.
    let listed = client
        .call(
            "pane.list",
            json!({ "owner": "conflux" }),
            Duration::from_secs(3),
        )
        .expect("pane.list");
    assert!(listed.ok);
    let panes: Vec<MicaPaneInfo> =
        serde_json::from_value(listed.result.unwrap()).expect("panes vec");
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].title, "Conflux Worker");
    assert_eq!(
        panes[0].metadata.get("conflux.stage").map(String::as_str),
        Some("testing")
    );
    assert!(!panes[0].metadata.contains_key("conflux.agent_role"));
    assert_eq!(
        panes[0].badge.as_ref().and_then(|b| b.text.as_deref()),
        Some("Need approval")
    );

    // domain.list includes local domain.
    let domains_resp = client
        .call("domain.list", json!({}), Duration::from_secs(3))
        .expect("domain.list");
    assert!(domains_resp.ok);
    let domains: Vec<MicaDomainInfo> =
        serde_json::from_value(domains_resp.result.unwrap()).expect("domains vec");
    assert_eq!(domains.len(), 1);
    assert_eq!(domains[0].domain_id, "local");

    srv.shutdown();
}

#[test]
fn subscribe_screen_streams_initial_full_and_throttled_live_frames() {
    let ep = unique_endpoint("screen");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux-preview", false).expect("hello").ok);

    let spawned = client
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "argv": interactive_shell_argv(),
                "owner": "conflux"
            }),
            Duration::from_secs(5),
        )
        .expect("spawn shell");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // Subscribe to plain-text screen stream with 100ms throttle.
    let sub = client
        .call(
            "pane.subscribe_screen",
            json!({
                "pane_id": pane.pane_id,
                "max_lines": 50,
                "throttle_ms": 100,
                "mode": "full"
            }),
            Duration::from_secs(3),
        )
        .expect("subscribe_screen");
    assert!(sub.ok, "subscribe_screen failed: {:?}", sub.error);

    // Immediate first frame must be mode=full.
    let first_ev = client
        .recv_event(Duration::from_secs(2))
        .expect("recv first frame")
        .expect("expected immediate screen_frame");
    assert_eq!(first_ev.event, "screen_frame");
    let first_frame: MicaScreenFrame =
        serde_json::from_value(first_ev.data).expect("parse MicaScreenFrame");
    assert_eq!(first_frame.pane_id, pane.pane_id);
    assert_eq!(first_frame.mode, ScreenFrameMode::Full);

    // Send a command to the shell and wait for a throttled live update carrying the marker.
    let send = client
        .call(
            "pane.send",
            json!({
                "pane_id": pane.pane_id,
                "text": "echo STREAM_LIVE_OK_9001\r",
                "literal": true
            }),
            Duration::from_secs(3),
        )
        .expect("pane.send");
    assert!(send.ok);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_marker = false;
    while Instant::now() < deadline {
        if let Some(ev) = client.recv_event(Duration::from_millis(250)).expect("recv")
            && ev.event == "screen_frame"
            && let Ok(frame) = serde_json::from_value::<MicaScreenFrame>(ev.data)
            && frame.text.contains("STREAM_LIVE_OK_9001")
        {
            assert!(frame.screen_rev > first_frame.screen_rev);
            assert!(
                !frame.text.contains('\x1b'),
                "screen_frame must be plain text stripped of ANSI escapes"
            );
            saw_marker = true;
            break;
        }
    }
    assert!(
        saw_marker,
        "did not receive screen_frame with live shell output"
    );

    // Unsubscribe and send SIGINT + close cleanly.
    let unsub = client
        .call(
            "pane.unsubscribe_screen",
            json!({ "pane_id": pane.pane_id }),
            Duration::from_secs(3),
        )
        .expect("unsubscribe_screen");
    assert!(unsub.ok);

    let sig = client
        .call(
            "pane.signal",
            json!({ "pane_id": pane.pane_id, "signal": "SIGINT" }),
            Duration::from_secs(3),
        )
        .expect("pane.signal");
    assert!(sig.ok);

    let close = client
        .call(
            "pane.close",
            json!({ "pane_id": pane.pane_id }),
            Duration::from_secs(3),
        )
        .expect("pane.close");
    assert!(close.ok);

    srv.shutdown();
}

/// `pane.broadcast_send` (#193): rejects empty `pane_ids` with `invalid_params`,
/// fans input out to every live target in one request (deduplicated, order kept),
/// and reports per-pane `sent` / `failed` results instead of failing the batch.
#[test]
fn pane_broadcast_send_fans_out_and_reports_partial_failure() {
    let ep = unique_endpoint("bcast");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);

    // Empty pane_ids is invalid_params — never a silent no-op.
    let empty = client
        .call(
            "pane.broadcast_send",
            json!({ "pane_ids": [], "text": "x\r", "literal": true }),
            Duration::from_secs(3),
        )
        .expect("broadcast empty");
    assert!(!empty.ok);
    assert_eq!(
        empty.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::INVALID_PARAMS)
    );

    // Two live interactive shells, each with a screen subscription.
    let mut panes = Vec::new();
    for _ in 0..2 {
        let spawned = client
            .call(
                "pane.spawn",
                json!({ "mode": "headless", "argv": interactive_shell_argv() }),
                Duration::from_secs(5),
            )
            .expect("spawn shell");
        assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
        let pane: MicaPaneInfo =
            serde_json::from_value(spawned.result.unwrap()).expect("pane info");
        let sub = client
            .call(
                "pane.subscribe_screen",
                json!({ "pane_id": pane.pane_id, "throttle_ms": 100 }),
                Duration::from_secs(3),
            )
            .expect("subscribe_screen");
        assert!(sub.ok, "subscribe_screen failed: {:?}", sub.error);
        panes.push(pane);
    }
    let ghost_id = 4_242_424u64;

    // pane 0 listed twice: `sent` must carry it exactly once (dedup, order kept).
    let bcast = client
        .call(
            "pane.broadcast_send",
            json!({
                "pane_ids": [panes[0].pane_id, ghost_id, panes[1].pane_id, panes[0].pane_id],
                "text": "echo BROADCAST_FANOUT_OK_9002\r",
                "literal": true
            }),
            Duration::from_secs(3),
        )
        .expect("pane.broadcast_send");
    assert!(
        bcast.ok,
        "partial failure must still return ok: {:?}",
        bcast.error
    );
    let result = bcast.result.expect("broadcast result");
    assert_eq!(result["sent"], json!([panes[0].pane_id, panes[1].pane_id]));
    let failed = result["failed"].as_array().expect("failed array");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["pane_id"], json!(ghost_id));
    assert_eq!(failed[0]["code"], json!(err_code::BAD_TARGET));

    // Both live panes actually received the transmitted text (frames may arrive
    // in either order across the two concurrent shells, so track both in one loop).
    let expected: std::collections::HashSet<u64> = panes.iter().map(|p| p.pane_id).collect();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && seen.len() < expected.len() {
        if let Some(ev) = client.recv_event(Duration::from_millis(250)).expect("recv")
            && ev.event == "screen_frame"
            && let Ok(frame) = serde_json::from_value::<MicaScreenFrame>(ev.data)
            && expected.contains(&frame.pane_id)
            && frame.text.contains("BROADCAST_FANOUT_OK_9002")
        {
            seen.insert(frame.pane_id);
        }
    }
    assert_eq!(
        seen, expected,
        "every broadcast target pane must receive the broadcast text"
    );

    for pane in &panes {
        let _ = client.call(
            "pane.close",
            json!({ "pane_id": pane.pane_id }),
            Duration::from_secs(3),
        );
    }
    srv.shutdown();
}

/// OSC 9;4 emitted by a child process surfaces as `progress_changed` events with the
/// #199 payload schema, and the final clear resets `pane.list` progress to null.
#[test]
fn osc94_progress_surfaces_as_progress_changed_events() {
    let ep = unique_endpoint("progress");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("conflux", false).expect("hello").ok);

    let sub = client
        .call(
            "events.subscribe",
            json!({ "events": ["progress_changed"] }),
            Duration::from_secs(3),
        )
        .expect("subscribe progress_changed");
    assert!(sub.ok);

    // Child emits set(normal, 65), waits (separate PTY read chunks so each change
    // is observed), then clears. One chunk holding both would collapse to the
    // final state — progress is a state snapshot, not an event queue.
    let progress_argv: Vec<&str> = {
        #[cfg(windows)]
        {
            vec![
                "powershell.exe",
                "-NoProfile",
                "-Command",
                "[Console]::Write(([char]27) + ']9;4;1;65' + ([char]7)); \
                 Start-Sleep -Milliseconds 400; \
                 [Console]::Write(([char]27) + ']9;4;0' + ([char]7))",
            ]
        }
        #[cfg(not(windows))]
        {
            vec![
                "/bin/sh",
                "-c",
                "printf '\\033]9;4;1;65\\007'; sleep 0.4; printf '\\033]9;4;0\\007'",
            ]
        }
    };

    let spawned = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": progress_argv }),
            Duration::from_secs(10),
        )
        .expect("spawn progress emitter");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // Expect the two transitions in order: normal(65) then none(null).
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen: Vec<serde_json::Value> = Vec::new();
    while seen.len() < 2 && Instant::now() < deadline {
        if let Some(ev) = client.recv_event(Duration::from_millis(250)).expect("recv") {
            assert_eq!(ev.event, "progress_changed");
            assert_eq!(ev.data["pane_id"], json!(pane.pane_id));
            seen.push(ev.data["progress"].clone());
        }
    }
    assert_eq!(
        seen.first(),
        Some(&json!({ "state": "normal", "value": 65 })),
        "first transition must be normal(65)"
    );
    assert_eq!(
        seen.get(1),
        Some(&json!({ "state": "none", "value": null })),
        "clear must arrive as explicit none(null)"
    );

    // Final state is also visible through pane.list (MicaPaneInfo.progress).
    let list: Vec<MicaPaneInfo> = serde_json::from_value(
        client
            .call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list")
            .result
            .unwrap(),
    )
    .expect("parse pane list");
    assert_eq!(
        list.iter()
            .find(|p| p.pane_id == pane.pane_id)
            .map(|p| p.progress),
        Some(None),
        "cleared progress must report null in pane.list"
    );

    srv.shutdown();
}

#[test]
fn events_subscribe_replays_after_seq_and_emits_resync_required_on_gap() {
    let ep = unique_endpoint("events");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut producer = MuxClient::connect(&ep).expect("connect producer");
    assert!(producer.hello("producer", false).expect("hello").ok);

    let spawned = producer
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": interactive_shell_argv() }),
            Duration::from_secs(5),
        )
        .expect("spawn");
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // Generate deterministic events (title + badge + metadata).
    assert!(
        producer
            .call(
                "pane.set_title",
                json!({ "pane_id": pane.pane_id, "set": "Title-A" }),
                Duration::from_secs(3),
            )
            .expect("title")
            .ok
    );
    assert!(
        producer
            .call(
                "pane.set_badge",
                json!({ "pane_id": pane.pane_id, "state": "running", "text": "Busy" }),
                Duration::from_secs(3),
            )
            .expect("badge")
            .ok
    );

    // Consumer 1 replays from after_seq = 0 (gets pane_created + title_changed + badge_changed).
    let mut c1 = MuxClient::connect(&ep).expect("connect c1");
    assert!(c1.hello("c1", false).expect("hello").ok);
    let sub1 = c1
        .call(
            "events.subscribe",
            json!({
                "after_seq": 0,
                "events": ["pane_created", "title_changed", "badge_changed"]
            }),
            Duration::from_secs(3),
        )
        .expect("subscribe c1");
    assert!(sub1.ok);

    let mut seen = Vec::new();
    let mut last_seq = 0u64;
    while let Some(ev) = c1.recv_event(Duration::from_millis(300)).expect("recv") {
        assert!(ev.seq > last_seq, "event seq must be strictly monotonic");
        last_seq = ev.seq;
        seen.push(ev.event);
        if seen.len() >= 3 {
            break;
        }
    }
    assert!(seen.contains(&"pane_created".to_owned()));
    assert!(seen.contains(&"title_changed".to_owned()));
    assert!(seen.contains(&"badge_changed".to_owned()));

    // Consumer 2 passes an out-of-range after_seq -> server must emit `resync_required`.
    let mut c2 = MuxClient::connect(&ep).expect("connect c2");
    assert!(c2.hello("c2", false).expect("hello").ok);
    let sub2 = c2
        .call(
            "events.subscribe",
            json!({ "after_seq": 999_999 }),
            Duration::from_secs(3),
        )
        .expect("subscribe c2");
    assert!(sub2.ok);
    let resync = c2
        .recv_event(Duration::from_secs(2))
        .expect("recv resync")
        .expect("expected resync_required");
    assert_eq!(resync.event, "resync_required");

    srv.shutdown();
}

#[test]
fn zero_pane_idle_grace_auto_exits_daemon() {
    let ep = unique_endpoint("idle");
    let srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_millis(180),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("idle-test", false).expect("hello").ok);

    let spawned = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": interactive_shell_argv() }),
            Duration::from_secs(5),
        )
        .expect("spawn");
    assert!(spawned.ok);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // While a pane is alive, server must NOT auto-exit.
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !srv.is_stopped(),
        "server must stay alive while pane exists"
    );

    // Close the last pane -> server must auto-exit after idle_grace (~180ms).
    let closed = client
        .call(
            "pane.close",
            json!({ "pane_id": pane.pane_id }),
            Duration::from_secs(3),
        )
        .expect("close pane");
    assert!(closed.ok);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !srv.is_stopped() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        srv.is_stopped(),
        "server did not auto-exit after 0-pane grace period"
    );
}

/// F5-01: shell 自己退出的 headless pane 会被延迟 GC——先 `pane_exited`,
/// 宽限后 `pane_closed(process_exit)` 并从 `pane.list` 消失;死 pane 不再
/// 永久滞留 map 阻断零 pane 自动退出(此前 daemon 会带着尸体 pane 永久
/// 常驻)。
#[test]
fn exited_headless_pane_is_garbage_collected_and_zero_pane_idle_exits() {
    let ep = unique_endpoint("dead-gc");
    let srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        // idle_grace must exceed the GC grace: the auto-exit arms only after
        // the GC removed the corpse and the live-pane count hit zero.
        idle_grace: Duration::from_millis(400),
        exited_pane_gc: Duration::from_millis(250),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut client = MuxClient::connect(&ep).expect("connect");
    assert!(client.hello("gc-test", false).expect("hello").ok);
    assert!(
        client
            .call(
                "events.subscribe",
                json!({ "events": ["pane_closed", "pane_exited"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    // A headless shell that exits all by itself (the everyday path that used
    // to leave an unreapable corpse in the pane map).
    let spawned = client
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": echo_pane_id_argv() }),
            Duration::from_secs(5),
        )
        .expect("spawn exiting shell");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // pane_exited arrives right away…
    let mut saw_exited = false;
    let mut saw_gc_closed = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !(saw_exited && saw_gc_closed) {
        if let Some(ev) = client.recv_event(Duration::from_millis(150)).expect("recv") {
            if ev.event == "pane_exited" && ev.data["pane_id"] == json!(pane.pane_id) {
                saw_exited = true;
            }
            if ev.event == "pane_closed"
                && ev.data["pane_id"] == json!(pane.pane_id)
                && ev.data["reason"] == json!("process_exit")
            {
                saw_gc_closed = true;
            }
        }
    }
    assert!(saw_exited, "expected pane_exited for the exiting shell");
    assert!(
        saw_gc_closed,
        "expected delayed GC to emit pane_closed(process_exit)"
    );

    // …and the dead pane disappears from pane.list.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut gone = false;
    while Instant::now() < deadline {
        let list = client
            .call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list");
        let panes: Vec<MicaPaneInfo> =
            serde_json::from_value(list.result.unwrap()).expect("panes vec");
        if panes.is_empty() {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone, "GC must remove the exited pane from the map");

    // Zero-pane auto-exit fires now that the corpse no longer blocks it.
    let deadline = Instant::now() + Duration::from_secs(4);
    while !srv.is_stopped() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        srv.is_stopped(),
        "zero-pane auto-exit must fire after dead panes are collected"
    );
}

/// L4/F5-06: token 文件在 **bind 成功后** 写入——同端点二次启动(bind
/// 失败)绝不能覆盖运行中 daemon 的 token。修前 write_session_token 先于
/// bind,抢绑失败进程会用新 token 覆盖运行中 daemon 的 token 文件,
/// enforced 模式下合法客户端将读到错 token 被拒直到 daemon 重启。
#[test]
fn failed_start_does_not_clobber_running_daemon_session_token() {
    let ep = unique_endpoint("token-clobber");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start first daemon");
    let before = mica_mux::auth::read_session_token(&ep).expect("token persisted after bind");
    assert!(!before.is_empty());

    // Same endpoint, second daemon: bind fails, token file untouched.
    let second = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    });
    assert!(second.is_err(), "second bind on a live endpoint must fail");
    let after = mica_mux::auth::read_session_token(&ep).expect("token still present");
    assert_eq!(
        after, before,
        "a failed start must not overwrite the running daemon's session token"
    );
    srv.shutdown();
}

/// F5-06: 会话令牌鉴权框架。强制模式:无/错 token 的 hello 拒绝
/// (`unauthorized`),未授权客户端的非 hello RPC 也被拒,自动携带 token 的
/// `MuxClient::hello` 照常工作。宽松默认(默认值):缺 token 放行(不破坏
/// 现有客户端),但 supplied-but-wrong 仍拒绝;非 hello 方法保持开放。
#[test]
fn session_token_auth_framework_enforced_and_lenient_default() {
    // --- enforced mode ---
    let ep = unique_endpoint("auth-enforced");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        auth_enforced: true,
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let token_path = mica_mux::auth::token_path_for(&ep);
    assert!(
        token_path.is_file(),
        "daemon must persist its session token ({})",
        token_path.display()
    );

    // MuxClient attaches the token transparently → hello succeeds.
    let mut good = MuxClient::connect(&ep).expect("connect good");
    assert!(good.hello("conflux", false).expect("hello").ok);

    // Wrong token → unauthorized.
    let mut bad = MuxClient::connect(&ep).expect("connect bad");
    let resp = bad
        .call(
            "hello",
            json!({ "protocol_version": PROTOCOL_VERSION, "token": "bogus" }),
            Duration::from_secs(3),
        )
        .expect("hello wrong token");
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::UNAUTHORIZED)
    );

    // Missing token → unauthorized in enforced mode.
    let mut tokenless = MuxClient::connect(&ep).expect("connect tokenless");
    let resp = tokenless
        .call(
            "hello",
            json!({ "protocol_version": PROTOCOL_VERSION }),
            Duration::from_secs(3),
        )
        .expect("hello without token");
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::UNAUTHORIZED)
    );

    // Non-hello RPC from a client that never authorized is refused too…
    let mut stranger = MuxClient::connect(&ep).expect("connect stranger");
    let resp = stranger
        .call("pane.list", json!({}), Duration::from_secs(3))
        .expect("pane.list before hello");
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::UNAUTHORIZED)
    );

    // …while the authorized client proceeds normally.
    assert!(
        good.call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list after hello")
            .ok
    );

    srv.shutdown();
    let _ = std::fs::remove_file(&token_path);

    // --- lenient default (production default; existing clients keep working) ---
    let ep = unique_endpoint("auth-lenient");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let mut client = MuxClient::connect(&ep).expect("connect");
    let resp = client
        .call(
            "hello",
            json!({ "protocol_version": PROTOCOL_VERSION }),
            Duration::from_secs(3),
        )
        .expect("tokenless hello in lenient mode");
    assert!(resp.ok, "lenient mode must accept tokenless hellos");

    // A supplied-but-wrong token is rejected in every mode.
    let resp = client
        .call(
            "hello",
            json!({ "protocol_version": PROTOCOL_VERSION, "token": "bogus" }),
            Duration::from_secs(3),
        )
        .expect("hello wrong token lenient");
    assert_eq!(
        resp.error.as_ref().map(|e| e.code.as_str()),
        Some(err_code::UNAUTHORIZED)
    );

    // Non-hello methods stay reachable without auth (no breaking change).
    let mut stranger = MuxClient::connect(&ep).expect("connect stranger");
    assert!(
        stranger
            .call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list without hello")
            .ok
    );

    srv.shutdown();
    let _ = std::fs::remove_file(mica_mux::auth::token_path_for(&ep));
}

#[test]
fn close_non_conflux_preserves_conflux_and_graceful_shutdown_broadcasts_server_shutdown() {
    let ep = unique_endpoint("tray-safety");
    let srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut conflux = MuxClient::connect(&ep).expect("connect conflux");
    assert!(conflux.hello("conflux", false).expect("hello").ok);
    assert!(
        conflux
            .call(
                "events.subscribe",
                json!({ "events": ["pane_closed"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    // Spawn 1 Conflux-owned pane and 1 User-owned pane.
    let cf_pane: MicaPaneInfo = serde_json::from_value(
        conflux
            .call(
                "pane.spawn",
                json!({
                    "mode": "headless",
                    "argv": interactive_shell_argv(),
                    "owner": "conflux",
                }),
                Duration::from_secs(5),
            )
            .expect("spawn conflux")
            .result
            .unwrap(),
    )
    .expect("parse cf pane");
    let user_pane: MicaPaneInfo = serde_json::from_value(
        conflux
            .call(
                "pane.spawn",
                json!({
                    "mode": "headless",
                    "argv": interactive_shell_argv(),
                    "owner": "user",
                }),
                Duration::from_secs(5),
            )
            .expect("spawn user")
            .result
            .unwrap(),
    )
    .expect("parse user pane");

    // 1) "Close non-Conflux only" closes ONLY user_pane and keeps cf_pane alive.
    let close_non_cf = conflux
        .call(
            "server.close_non_conflux",
            json!({}),
            Duration::from_secs(3),
        )
        .expect("close_non_conflux");
    assert!(close_non_cf.ok);
    assert_eq!(close_non_cf.result.unwrap()["closed"], json!(1));

    let remaining: Vec<MicaPaneInfo> = serde_json::from_value(
        conflux
            .call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list")
            .result
            .unwrap(),
    )
    .expect("parse remaining");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].pane_id, cf_pane.pane_id);

    // Verify user_pane emitted pane_closed(user_closed).
    let mut saw_user_closed = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(ev) = conflux.recv_event(Duration::from_millis(150)).expect("ev")
            && ev.event == "pane_closed"
            && ev.data["pane_id"] == json!(user_pane.pane_id)
            && ev.data["reason"] == json!("user_closed")
        {
            saw_user_closed = true;
            break;
        }
    }
    assert!(
        saw_user_closed,
        "expected pane_closed(user_closed) for user pane"
    );

    // 2) Graceful shutdown sends SIGINT, kills remaining cf_pane, and broadcasts server_shutdown.
    let mut ctl2 = MuxClient::connect(&ep).expect("connect ctl2");
    assert!(ctl2.hello("tray", false).expect("hello").ok);
    let _ = ctl2.call(
        "server.shutdown",
        json!({ "graceful_ms": 150 }),
        Duration::from_secs(5),
    );

    let mut saw_server_shutdown = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(ev) = conflux.recv_event(Duration::from_millis(200)).expect("ev")
            && ev.event == "pane_closed"
            && ev.data["pane_id"] == json!(cf_pane.pane_id)
            && ev.data["reason"] == json!("server_shutdown")
        {
            saw_server_shutdown = true;
            break;
        }
    }
    assert!(
        saw_server_shutdown,
        "graceful server shutdown must broadcast pane_closed(server_shutdown) before EOF"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    while !srv.is_stopped() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(srv.is_stopped());
}
