//! Cross-platform integration tests for `mica-mux` binary GUI channel, Mode 2 Detach/Attach,
//! `pane.focus(attach_gui=true)` GUI launch, and layout snapshot persistence (#194 / #209).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mica_core::layout::TabLayout;
use mica_mux::client::MuxClient;
use mica_mux::gui_client::GuiClient;
use mica_mux::gui_proto::{GuiSpawnRequest, GuiToMux, MuxToGui};
use mica_mux::protocol::{MicaPaneInfo, MicaPaneOwner, MicaScreenFrame};
use mica_mux::server::{self, MuxConfig};
use mica_mux::snapshot::{PaneSnapshot, SNAPSHOT_VERSION, SessionSnapshot, TabSnapshot};
use serde_json::json;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_paths(tag: &str) -> (String, PathBuf) {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("mica-mux-gui-{tag}-{pid}-{n}"));
    let _ = std::fs::create_dir_all(&dir);
    let snap = dir.join("default.json");
    #[cfg(windows)]
    let ep = format!(r"\\.\pipe\mica-mux-gui-test-{tag}-{pid}-{n}");
    #[cfg(not(windows))]
    let ep = dir.join("ctl.sock").to_string_lossy().into_owned();
    (ep, snap)
}

fn interactive_shell_argv() -> Vec<String> {
    #[cfg(windows)]
    {
        vec!["cmd.exe".into(), "/Q".into()]
    }
    #[cfg(not(windows))]
    {
        vec!["/bin/sh".into()]
    }
}

#[test]
fn gui_detach_preserves_panes_and_conflux_stream_then_reattach_replays_vt_and_layout() {
    let (ep, snap_path) = unique_paths("detach");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    // Conflux control-plane client subscribes to attach & lifecycle events.
    let mut conflux = MuxClient::connect(&ep).expect("connect conflux");
    assert!(conflux.hello("conflux", false).expect("hello").ok);
    assert!(
        conflux
            .call(
                "events.subscribe",
                json!({ "events": ["gui_attach_changed", "pane_closed", "pane_created"] }),
                Duration::from_secs(3),
            )
            .expect("subscribe")
            .ok
    );

    // 1. GUI client #1 attaches on binary channel.
    let gui1 = GuiClient::connect(&gui_ep, 101, None, false, None).expect("gui1 connect");
    let snap1 = gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("initial snapshot");
    assert!(
        matches!(snap1, MuxToGui::Snapshot { window_id: 101, ref panes, .. } if panes.is_empty())
    );

    // Spawn a shell pane from GUI.
    gui1.send(&GuiToMux::SpawnPane(GuiSpawnRequest {
        request_id: 1,
        cwd: None,
        command: None,
        argv: Some(interactive_shell_argv()),
        env: Default::default(),
        cols: 100,
        rows: 30,
        domain_id: None,
        owner: MicaPaneOwner::User,
        split_from: None,
        direction: None,
    }))
    .expect("send SpawnPane");

    let pane_id = loop {
        match gui1
            .recv_timeout(Duration::from_secs(3))
            .expect("spawn reply")
        {
            MuxToGui::PaneCreated {
                request_id: Some(1),
                pane,
                ..
            } => break pane.info.pane_id,
            _ => continue,
        }
    };

    // Send keyboard input over binary channel and verify binary PaneOutput carries marker.
    gui1.send(&GuiToMux::PaneInput {
        pane_id,
        bytes: b"echo SURVIVES_DETACH_77\r".to_vec(),
    })
    .expect("send PaneInput");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output_buf = Vec::new();
    while Instant::now() < deadline {
        if let Ok(MuxToGui::PaneOutput {
            pane_id: pid,
            seq: _,
            bytes,
        }) = gui1.recv_timeout(Duration::from_millis(200))
            && pid == pane_id
        {
            output_buf.extend_from_slice(&bytes);
            if String::from_utf8_lossy(&output_buf).contains("SURVIVES_DETACH_77") {
                break;
            }
        }
    }
    assert!(
        String::from_utf8_lossy(&output_buf).contains("SURVIVES_DETACH_77"),
        "expected binary PaneOutput to include marker"
    );

    // Save layout snapshot before Window × Detach.
    let saved_layout = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        saved_at_ms: 1,
        active_tab: 0,
        tabs: vec![TabSnapshot {
            title: "Dev Shell".into(),
            color: Some([44, 120, 255]),
            active_pane_id: pane_id,
            layout: TabLayout::leaf(pane_id),
            panes: vec![PaneSnapshot {
                pane_id,
                cwd: None,
                title: "Dev Shell".into(),
                shell: None,
            }],
        }],
        windows: Vec::new(),
    };
    gui1.send(&GuiToMux::SaveLayout(saved_layout))
        .expect("SaveLayout");
    // Window × Detach: NEVER kills panes!
    gui1.detach();
    drop(gui1);

    // Verify Conflux saw `gui_attach_changed(gui_attached=false)` and ZERO `pane_closed`.
    let mut saw_detached = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(ev) = conflux
            .recv_event(Duration::from_millis(150))
            .expect("recv conflux event")
        {
            assert_ne!(
                ev.event, "pane_closed",
                "window detach MUST NEVER emit pane_closed"
            );
            if ev.event == "gui_attach_changed"
                && ev.data["gui_attached"] == json!(false)
                && ev.data["window_count"] == json!(0)
            {
                saw_detached = true;
                break;
            }
        }
    }
    assert!(saw_detached, "expected gui_attach_changed(false)");

    // Pane is STILL alive & Conflux screen streaming continues seamlessly while detached!
    let list_resp = conflux
        .call("pane.list", json!({}), Duration::from_secs(3))
        .expect("pane.list");
    let panes: Vec<MicaPaneInfo> =
        serde_json::from_value(list_resp.result.unwrap()).expect("parse panes");
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].pane_id, pane_id);
    assert!(!panes[0].gui_attached);

    assert!(
        conflux
            .call(
                "pane.subscribe_screen",
                json!({ "pane_id": pane_id, "throttle_ms": 100 }),
                Duration::from_secs(3),
            )
            .expect("subscribe_screen")
            .ok
    );
    assert!(
        conflux
            .call(
                "pane.send",
                json!({ "pane_id": pane_id, "text": "echo WHILE_DETACHED_88\r", "literal": true }),
                Duration::from_secs(3),
            )
            .expect("pane.send")
            .ok
    );
    let mut saw_detached_stream = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ev) = conflux
            .recv_event(Duration::from_millis(200))
            .expect("recv stream")
            && ev.event == "screen_frame"
            && let Ok(frame) = serde_json::from_value::<MicaScreenFrame>(ev.data)
            && frame.text.contains("WHILE_DETACHED_88")
        {
            saw_detached_stream = true;
            break;
        }
    }
    assert!(
        saw_detached_stream,
        "Conflux screen_frame stream must stay alive while GUI is detached"
    );

    // 2. GUI client #2 re-attaches -> receives persisted layout + VT replay of BOTH markers!
    let gui2 = GuiClient::connect(&gui_ep, 202, None, false, None).expect("gui2 connect");
    let snap2 = gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot");
    match snap2 {
        MuxToGui::Snapshot {
            panes,
            layout: Some(layout),
            ..
        } => {
            assert_eq!(panes.len(), 1);
            assert_eq!(panes[0].info.pane_id, pane_id);
            assert_eq!(layout.tabs.len(), 1);
            assert_eq!(layout.tabs[0].title, "Dev Shell");
            assert_eq!(layout.tabs[0].color, Some([44, 120, 255]));
        }
        other => panic!("unexpected snapshot on re-attach: {other:?}"),
    }

    let mut replayed = Vec::new();
    let mut replay_seq = 0u64;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(MuxToGui::PaneReplay {
            pane_id: pid,
            seq,
            bytes,
        }) = gui2.recv_timeout(Duration::from_millis(200))
            && pid == pane_id
        {
            replayed.extend_from_slice(&bytes);
            replay_seq = seq;
            break;
        }
    }
    let replay_str = String::from_utf8_lossy(&replayed);
    assert!(
        replay_str.contains("SURVIVES_DETACH_77") && replay_str.contains("WHILE_DETACHED_88"),
        "expected PaneReplay to restore pre-detach and post-detach output, got: {replay_str}"
    );
    // F11-01/L5: attach replays carry a fresh per-pane seq stamp (> 0) so the
    // app's gap detector re-anchors on the resync boundary.
    assert!(replay_seq > 0, "attach replay must carry a seq stamp");
    assert!(
        snap_path.is_file(),
        "layout snapshot must be persisted to disk"
    );

    // 3. Tab/Split × (`ClosePane`) truly kills the pane and emits `pane_closed(user_closed)`.
    gui2.send(&GuiToMux::ClosePane { pane_id })
        .expect("ClosePane");
    let mut saw_closed = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(ev) = conflux
            .recv_event(Duration::from_millis(150))
            .expect("recv closed")
            && ev.event == "pane_closed"
            && ev.data["pane_id"] == json!(pane_id)
            && ev.data["reason"] == json!("user_closed")
        {
            saw_closed = true;
            break;
        }
    }
    assert!(saw_closed, "tab close must emit pane_closed(user_closed)");

    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn pane_focus_attach_gui_invokes_launcher_and_focuses_headless_pane() {
    let (ep, snap_path) = unique_paths("focus-launch");
    let gui_ep = mica_mux::endpoint::gui_endpoint_for(&ep);
    let launched_focus: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let launched_focus_cb = Arc::clone(&launched_focus);
    let gui_ep_cb = gui_ep.clone();
    let held_gui: Arc<Mutex<Option<GuiClient>>> = Arc::new(Mutex::new(None));
    let held_gui_cb = Arc::clone(&held_gui);

    let launcher = Arc::new(move |target_pane: Option<u64>, _ctl: &str| {
        let gui_ep_inner = gui_ep_cb.clone();
        let focus_slot = Arc::clone(&launched_focus_cb);
        let holder = Arc::clone(&held_gui_cb);
        std::thread::spawn(move || {
            let client = GuiClient::connect(&gui_ep_inner, 303, target_pane, false, None)
                .expect("launched GUI connects");
            // Drain until FocusPane arrives.
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok(MuxToGui::FocusPane { pane_id }) =
                    client.recv_timeout(Duration::from_millis(100))
                {
                    *focus_slot.lock().unwrap() = Some(pane_id);
                    break;
                }
            }
            *holder.lock().unwrap() = Some(client);
        });
        Ok(())
    });

    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        gui_launcher: Some(launcher),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");

    let mut conflux = MuxClient::connect(&ep).expect("connect conflux");
    assert!(conflux.hello("conflux", false).expect("hello").ok);

    // Spawn headless Conflux pane (0 GUI windows attached).
    let spawned = conflux
        .call(
            "pane.spawn",
            json!({
                "mode": "headless",
                "argv": interactive_shell_argv(),
                "owner": "conflux"
            }),
            Duration::from_secs(5),
        )
        .expect("spawn headless");
    assert!(spawned.ok);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");
    assert!(!pane.gui_attached);

    // Conflux clicks "Focus native Mica" -> pane.focus(pane_id, attach_gui=true).
    let focused = conflux
        .call(
            "pane.focus",
            json!({ "pane_id": pane.pane_id, "attach_gui": true }),
            Duration::from_secs(5),
        )
        .expect("pane.focus");
    assert!(focused.ok, "pane.focus failed: {:?}", focused.error);
    let res = focused.result.unwrap();
    assert_eq!(res["pane_id"], json!(pane.pane_id));
    assert_eq!(res["gui_attached"], json!(true));

    // Launched GUI received FocusPane(pane_id)!
    let deadline = Instant::now() + Duration::from_secs(3);
    while launched_focus.lock().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*launched_focus.lock().unwrap(), Some(pane.pane_id));
    assert_eq!(srv.gui_client_count(), 1);

    held_gui.lock().unwrap().take();
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

// ---------------------------------------------------------------------------
// Phase C: true multi-window (per-window routing / TransferPane / SaveLayout)
// ---------------------------------------------------------------------------

use mica_mux::snapshot::WindowSnapshot;

fn spawn_shell_pane(gui: &GuiClient, request_id: u64) -> u64 {
    gui.send(&GuiToMux::SpawnPane(GuiSpawnRequest {
        request_id,
        cwd: None,
        command: None,
        argv: Some(interactive_shell_argv()),
        env: Default::default(),
        cols: 100,
        rows: 30,
        domain_id: None,
        owner: MicaPaneOwner::User,
        split_from: None,
        direction: None,
    }))
    .expect("send SpawnPane");
    loop {
        match gui
            .recv_timeout(Duration::from_secs(3))
            .expect("spawn reply")
        {
            MuxToGui::PaneCreated {
                request_id: Some(id),
                pane,
                ..
            } if id == request_id => return pane.info.pane_id,
            _ => continue,
        }
    }
}

/// Echo `marker` on `pane` and wait until `gui` receives it in `PaneOutput`.
fn wait_output_marker(gui: &GuiClient, pane: u64, marker: &str) {
    gui.send(&GuiToMux::PaneInput {
        pane_id: pane,
        bytes: format!("echo {marker}\r").into_bytes(),
    })
    .expect("send PaneInput");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::new();
    while Instant::now() < deadline {
        if let Ok(MuxToGui::PaneOutput {
            pane_id,
            seq: _,
            bytes,
        }) = gui.recv_timeout(Duration::from_millis(100))
            && pane_id == pane
        {
            buf.extend_from_slice(&bytes);
            if String::from_utf8_lossy(&buf).contains(marker) {
                return;
            }
        }
    }
    panic!(
        "marker {marker} not observed on pane {pane}: {}",
        String::from_utf8_lossy(&buf)
    );
}

/// Drain every currently queued frame on `gui` (until its channel is empty).
fn drain_gui(gui: &GuiClient) -> Vec<MuxToGui> {
    let mut frames = Vec::new();
    while let Ok(frame) = gui.try_recv() {
        frames.push(frame);
    }
    frames
}

/// Phase C 场景 1:第二个窗口以 `create_window: true` 附着拿到空 Snapshot
/// (不复制 pane);两窗各自 spawn 的 pane 输出只路由到所属窗口。
#[test]
fn create_window_secondary_gets_empty_snapshot_and_output_routes_only_to_owner() {
    let (ep, snap_path) = unique_paths("multiwindow-route");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    let gui1 = GuiClient::connect(&gui_ep, 601, None, false, None).expect("gui1 connect");
    let snap1 = gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("gui1 snapshot");
    assert!(
        matches!(snap1, MuxToGui::Snapshot { window_id: 601, ref panes, .. } if panes.is_empty())
    );

    // Secondary window: dedicated slot — empty snapshot, no layout replay.
    let gui2 = GuiClient::connect(&gui_ep, 602, None, true, None).expect("gui2 connect");
    match gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot")
    {
        MuxToGui::Snapshot {
            window_id: 602,
            panes,
            layout,
            ..
        } => {
            assert!(panes.is_empty(), "create_window must not duplicate panes");
            assert!(layout.is_none(), "create_window gets no layout replay");
        }
        other => panic!("unexpected snapshot: {other:?}"),
    }

    let pane_a = spawn_shell_pane(&gui1, 1);
    let pane_b = spawn_shell_pane(&gui2, 2);

    // pane_a output → ONLY window 601.
    let mut leaked = Vec::new();
    gui1.send(&GuiToMux::PaneInput {
        pane_id: pane_a,
        bytes: b"echo ROUTE_OWNER_ONE_A\r".to_vec(),
    })
    .expect("send pane_a input");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::new();
    while Instant::now() < deadline {
        if let Ok(MuxToGui::PaneOutput {
            pane_id,
            seq: _,
            bytes,
        }) = gui1.recv_timeout(Duration::from_millis(100))
            && pane_id == pane_a
        {
            buf.extend_from_slice(&bytes);
            if String::from_utf8_lossy(&buf).contains("ROUTE_OWNER_ONE_A") {
                break;
            }
        }
        for frame in drain_gui(&gui2) {
            if let MuxToGui::PaneOutput { pane_id, .. } = frame {
                leaked.push(pane_id);
            }
        }
    }
    assert!(
        String::from_utf8_lossy(&buf).contains("ROUTE_OWNER_ONE_A"),
        "owner window must receive its pane output"
    );
    assert!(
        !leaked.contains(&pane_a),
        "pane_a output leaked to window 602"
    );

    // pane_b output → ONLY window 602 (symmetric).
    let mut leaked = Vec::new();
    wait_output_marker(&gui2, pane_b, "ROUTE_OWNER_TWO_B");
    for frame in drain_gui(&gui1) {
        if let MuxToGui::PaneOutput { pane_id, .. } = frame {
            leaked.push(pane_id);
        }
    }
    assert!(
        !leaked.contains(&pane_b),
        "pane_b output leaked to window 601"
    );

    drop(gui1);
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// Phase C 场景 2:`TransferPane` 把 pane 所有权从窗口 1 移到窗口 2,后续
/// 输出改路由到窗口 2(窗口 1 不再收到该 pane 的输出)。
#[test]
fn transfer_pane_moves_ownership_and_reroutes_subsequent_output() {
    let (ep, snap_path) = unique_paths("multiwindow-transfer");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    let gui1 = GuiClient::connect(&gui_ep, 901, None, false, None).expect("gui1 connect");
    let _ = gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("gui1 snapshot");
    let gui2 = GuiClient::connect(&gui_ep, 902, None, true, None).expect("gui2 connect");
    let _ = gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot");

    let pane = spawn_shell_pane(&gui1, 1);
    // Baseline: window 1 receives the pane's echo.
    wait_output_marker(&gui1, pane, "PRE_TRANSFER");
    // Quiet window 1's channel so later frames prove the routing flip.
    std::thread::sleep(Duration::from_millis(300));
    drain_gui(&gui1);

    // Frames on one connection are processed in order: TransferPane strictly
    // precedes any later PaneInput echo on gui1's socket.
    gui1.send(&GuiToMux::TransferPane {
        pane_id: pane,
        target_window_id: 902,
    })
    .expect("send TransferPane");
    wait_output_marker(&gui2, pane, "AFTER_TRANSFER");
    std::thread::sleep(Duration::from_millis(200));

    let stray = drain_gui(&gui1)
        .into_iter()
        .filter(|f| matches!(f, MuxToGui::PaneOutput { pane_id, .. } if *pane_id == pane))
        .count();
    assert_eq!(
        stray, 0,
        "window 1 must not receive output after the transfer"
    );

    drop(gui1);
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// Phase C 场景 3:两窗各自 `SaveLayout`,持久化快照保留两个窗口的
/// `WindowSnapshot` 条目(后存者不清掉先存者)。
#[test]
fn multiwindow_save_layout_preserves_both_windows_without_clobbering() {
    let (ep, snap_path) = unique_paths("multiwindow-save");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    let gui1 = GuiClient::connect(&gui_ep, 801, None, false, None).expect("gui1 connect");
    let _ = gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("gui1 snapshot");
    let gui2 = GuiClient::connect(&gui_ep, 802, None, true, None).expect("gui2 connect");
    let _ = gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot");

    let pane_a = spawn_shell_pane(&gui1, 1);
    let pane_b = spawn_shell_pane(&gui2, 2);

    let layout_for = |window_id: u64, pane: u64, title: &str| {
        let tab = TabSnapshot {
            title: title.into(),
            color: None,
            active_pane_id: pane,
            layout: TabLayout::leaf(pane),
            panes: vec![PaneSnapshot {
                pane_id: pane,
                cwd: None,
                title: title.into(),
                shell: None,
            }],
        };
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            saved_at_ms: 1,
            active_tab: 0,
            tabs: vec![tab.clone()],
            windows: vec![WindowSnapshot {
                window_id,
                active_tab: 0,
                tabs: vec![tab],
            }],
        }
    };
    gui1.send(&GuiToMux::SaveLayout(layout_for(801, pane_a, "W1 Shell")))
        .expect("gui1 SaveLayout");
    // Give the daemon a moment to persist before the second save lands.
    std::thread::sleep(Duration::from_millis(150));
    gui2.send(&GuiToMux::SaveLayout(layout_for(802, pane_b, "W2 Shell")))
        .expect("gui2 SaveLayout");

    // Poll until BOTH window entries have landed (the two saves are async).
    let mut persisted = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(snap)) = mica_mux::snapshot::load(&snap_path) {
            let has = |wid: u64, title: &str| {
                snap.windows
                    .iter()
                    .any(|w| w.window_id == wid && w.tabs.first().is_some_and(|t| t.title == title))
            };
            if has(801, "W1 Shell") && has(802, "W2 Shell") {
                persisted = Some(snap);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let snap = persisted.expect("both window entries persisted");
    let w1 = snap
        .windows
        .iter()
        .find(|w| w.window_id == 801)
        .expect("window 801 entry survives");
    assert_eq!(w1.tabs[0].title, "W1 Shell");
    let w2 = snap
        .windows
        .iter()
        .find(|w| w.window_id == 802)
        .expect("window 802 entry present");
    assert_eq!(w2.tabs[0].title, "W2 Shell");

    drop(gui1);
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

// ---------------------------------------------------------------------------
// F5 (audit 2026-12): GUI 归属状态机 / window_id 仲裁 / 快照回写
// ---------------------------------------------------------------------------

/// F5-03:两个 GUI "进程"各自从 1 起数 window_id(真实场景:两个 mica.exe
/// 都注册 window_id=1)。服务端仲裁第二个冲突 id,快照携带服务端分配的
/// 实际 id;两窗各自 spawn 的 pane 输出仍只路由给自己的窗口。
#[test]
fn duplicate_window_ids_are_arbitrated_by_the_server() {
    let (ep, snap_path) = unique_paths("wid-arbitrate");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    let gui1 = GuiClient::connect(&gui_ep, 7, None, false, None).expect("gui1 connect");
    assert!(
        matches!(
            gui1.recv_timeout(Duration::from_secs(2))
                .expect("gui1 snapshot"),
            MuxToGui::Snapshot { window_id: 7, .. }
        ),
        "a free window id is honored verbatim"
    );

    // Second "process" declares the SAME id → server remaps it.
    let gui2 = GuiClient::connect(&gui_ep, 7, None, true, None).expect("gui2 connect");
    let assigned = match gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot")
    {
        MuxToGui::Snapshot {
            window_id: assigned,
            panes,
            layout,
            ..
        } => {
            assert!(panes.is_empty());
            assert!(layout.is_none());
            assigned
        }
        other => panic!("unexpected snapshot: {other:?}"),
    };
    assert_ne!(assigned, 7, "conflicting window id must be remapped");
    assert_ne!(assigned, 0);

    // Both windows own their own panes; output routes exclusively.
    let pane_a = spawn_shell_pane(&gui1, 1);
    let pane_b = spawn_shell_pane(&gui2, 2);
    wait_output_marker(&gui1, pane_a, "WID_ARB_A");
    wait_output_marker(&gui2, pane_b, "WID_ARB_B");

    let stray_to_1 = drain_gui(&gui1)
        .into_iter()
        .filter(|f| matches!(f, MuxToGui::PaneOutput { pane_id, .. } if *pane_id == pane_b))
        .count();
    let stray_to_2 = drain_gui(&gui2)
        .into_iter()
        .filter(|f| matches!(f, MuxToGui::PaneOutput { pane_id, .. } if *pane_id == pane_a))
        .count();
    assert_eq!(stray_to_1, 0, "gui2's pane output must not leak to gui1");
    assert_eq!(stray_to_2, 0, "gui1's pane output must not leak to gui2");

    gui2.send(&GuiToMux::ClosePane { pane_id: pane_b })
        .expect("close pane_b");
    gui1.send(&GuiToMux::ClosePane { pane_id: pane_a })
        .expect("close pane_a");
    drop(gui1);
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// F5-10(a):首窗以 `create_window=true` 附着(如主窗 attach 失败后的补挂
/// 路径)不再抢占无主 pane——被抢占却收到空快照会让 pane 永久隐形。pane
/// 保持无主(输出广播回退),后续 attach-all 窗口正常认领。
#[test]
fn first_window_with_create_window_true_never_claims_unowned_panes() {
    let (ep, snap_path) = unique_paths("cw-first");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    // Control plane spawns a headless pane BEFORE any GUI attaches.
    let mut ctl = MuxClient::connect(&ep).expect("connect ctl");
    assert!(ctl.hello("conflux", false).expect("hello").ok);
    let spawned = ctl
        .call(
            "pane.spawn",
            json!({ "mode": "headless", "argv": interactive_shell_argv() }),
            Duration::from_secs(5),
        )
        .expect("spawn headless pane");
    assert!(spawned.ok, "spawn failed: {:?}", spawned.error);
    let pane: MicaPaneInfo = serde_json::from_value(spawned.result.unwrap()).expect("pane info");

    // First GUI window asks for a dedicated empty window slot.
    let gui1 = GuiClient::connect(&gui_ep, 301, None, true, None).expect("gui1 connect");
    match gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("gui1 snapshot")
    {
        MuxToGui::Snapshot { panes, layout, .. } => {
            assert!(panes.is_empty(), "create_window gets an empty snapshot");
            assert!(layout.is_none());
        }
        other => panic!("unexpected snapshot: {other:?}"),
    }

    // The pane must stay unowned — not silently claimed by a window that
    // will never display it.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut still_unowned = false;
    while Instant::now() < deadline {
        let list = ctl
            .call("pane.list", json!({}), Duration::from_secs(3))
            .expect("pane.list");
        let panes: Vec<MicaPaneInfo> =
            serde_json::from_value(list.result.unwrap()).expect("panes vec");
        if let Some(p) = panes.iter().find(|p| p.pane_id == pane.pane_id)
            && p.window_id.is_none()
        {
            still_unowned = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        still_unowned,
        "create_window=true first window must not claim the unowned pane"
    );

    // Output still reaches the attached window via the broadcast fallback.
    wait_output_marker(&gui1, pane.pane_id, "CW_NO_CLAIM");

    // A later attach-all window claims the pane properly.
    let gui2 = GuiClient::connect(&gui_ep, 302, None, false, None).expect("gui2 connect");
    match gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot")
    {
        MuxToGui::Snapshot { panes, .. } => {
            assert_eq!(panes.len(), 1, "attach-all hydrates the unowned pane");
            assert_eq!(panes[0].info.pane_id, pane.pane_id);
        }
        other => panic!("unexpected snapshot: {other:?}"),
    }

    gui2.send(&GuiToMux::ClosePane {
        pane_id: pane.pane_id,
    })
    .expect("close pane");
    drop(gui1);
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// F5-10(b):Hello 之前到达的 `SpawnPane` 被拒绝并回 `SpawnError`,不再
/// 落到虚假 `window_id = 0` 且在该连接断开时永不清算。
#[test]
fn spawn_pane_before_hello_is_rejected() {
    use std::io::BufReader;

    let (ep, snap_path) = unique_paths("prehello-spawn");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    // Raw GUI-channel connection that sends SpawnPane WITHOUT Hello first.
    let (reader, mut writer) = mica_mux::transport::connect(&gui_ep).expect("raw gui connect");
    mica_mux::gui_proto::write_gui_to_mux(
        &mut writer,
        &GuiToMux::SpawnPane(GuiSpawnRequest {
            request_id: 5,
            cwd: None,
            command: None,
            argv: Some(interactive_shell_argv()),
            env: Default::default(),
            cols: 80,
            rows: 24,
            domain_id: None,
            owner: MicaPaneOwner::User,
            split_from: None,
            direction: None,
        }),
    )
    .expect("send pre-hello SpawnPane");

    let mut br = BufReader::new(reader);
    // Read on a helper thread: `read_mux_to_gui` blocks on the pipe, and a
    // missing reply must fail the test on a deadline instead of hanging it.
    let frames = std::thread::spawn(move || {
        let mut frames = Vec::new();
        while let Ok(Some(frame)) = mica_mux::gui_proto::read_mux_to_gui(&mut br) {
            let is_spawn_error = matches!(frame, MuxToGui::SpawnError { .. });
            frames.push(frame);
            if is_spawn_error {
                break;
            }
        }
        frames
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rejected = false;
    while Instant::now() < deadline {
        if frames.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !frames.is_finished() {
        panic!("daemon never replied to the pre-Hello SpawnPane within 5s");
    }
    for frame in frames.join().expect("reader thread") {
        if let MuxToGui::SpawnError {
            request_id,
            message,
        } = frame
        {
            assert_eq!(request_id, 5);
            assert!(
                message.contains("Hello"),
                "error should name Hello: {message}"
            );
            rejected = true;
        }
    }
    assert!(
        rejected,
        "pre-Hello SpawnPane must be rejected with SpawnError"
    );

    // And no pane landed in the server (window_id=0 zombies are gone).
    let mut ctl = MuxClient::connect(&ep).expect("connect ctl");
    assert!(ctl.hello("conflux", false).expect("hello").ok);
    let list = ctl
        .call("pane.list", json!({}), Duration::from_secs(3))
        .expect("pane.list");
    let panes: Vec<MicaPaneInfo> = serde_json::from_value(list.result.unwrap()).expect("panes");
    assert!(panes.is_empty(), "no pane may exist without a Hello owner");

    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// F5-12:attach reconcile 的剪枝回写持久化快照——已消失窗口(无活 pane
/// 的 WindowSnapshot 条目)从 default.json 中移除,快照不再只增不减。
#[test]
fn attach_reconcile_prunes_dead_window_entries_from_persisted_snapshot() {
    let (ep, snap_path) = unique_paths("reconcile-writeback");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        snapshot_path: Some(snap_path.clone()),
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();

    let gui1 = GuiClient::connect(&gui_ep, 801, None, false, None).expect("gui1 connect");
    let _ = gui1
        .recv_timeout(Duration::from_secs(2))
        .expect("gui1 snapshot");
    let pane = spawn_shell_pane(&gui1, 1);

    let tab_for = |title: &str, pid: u64| TabSnapshot {
        title: title.into(),
        color: None,
        active_pane_id: pid,
        layout: TabLayout::leaf(pid),
        panes: vec![PaneSnapshot {
            pane_id: pid,
            cwd: None,
            title: title.into(),
            shell: None,
        }],
    };
    // One save carrying BOTH the live window's entry and a dead window's
    // entry (as left behind by windows that closed without saving since —
    // merge_window_snapshot upserts without ever removing).
    gui1.send(&GuiToMux::SaveLayout(SessionSnapshot {
        version: SNAPSHOT_VERSION,
        saved_at_ms: 1,
        active_tab: 0,
        tabs: Vec::new(),
        windows: vec![
            WindowSnapshot {
                window_id: 801,
                active_tab: 0,
                tabs: vec![tab_for("Live Shell", pane)],
            },
            WindowSnapshot {
                window_id: 999,
                active_tab: 0,
                tabs: vec![tab_for("Ghost", 4242)],
            },
        ],
    }))
    .expect("SaveLayout");

    // Both entries persisted at save time.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saved_both = false;
    while Instant::now() < deadline {
        if let Ok(Some(snap)) = mica_mux::snapshot::load(&snap_path) {
            let has = |wid: u64| snap.windows.iter().any(|w| w.window_id == wid);
            if has(801) && has(999) {
                saved_both = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saved_both,
        "both window entries should persist after SaveLayout"
    );

    // Detach, then a fresh attach-all window reconciles → the prune (dead
    // window 999 entry gone) must be written back to disk.
    gui1.detach();
    drop(gui1);
    let gui2 = GuiClient::connect(&gui_ep, 802, None, false, None).expect("gui2 connect");
    let _ = gui2
        .recv_timeout(Duration::from_secs(2))
        .expect("gui2 snapshot");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut pruned = false;
    while Instant::now() < deadline {
        if let Ok(Some(snap)) = mica_mux::snapshot::load(&snap_path) {
            let has = |wid: u64| snap.windows.iter().any(|w| w.window_id == wid);
            if !has(999) && has(801) {
                pruned = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        pruned,
        "attach reconcile must prune the dead window entry from the persisted snapshot"
    );

    gui2.send(&GuiToMux::ClosePane { pane_id: pane })
        .expect("close pane");
    drop(gui2);
    srv.shutdown();
    if let Some(parent) = snap_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// F11-01/L5: live `PaneOutput` frames carry strictly monotone per-pane seq
/// stamps (daemons bump the counter on every emission), and `seq == 0` never
/// appears on a live output frame — the app's gap detector keys off exactly
/// this contract to trigger its ring-replay resync.
#[test]
fn pane_output_frames_carry_monotone_per_pane_seq() {
    let (ep, _snap) = unique_paths("seq");
    let mut srv = server::start(MuxConfig {
        endpoint: ep.clone(),
        discover_wsl: false,
        discover_ssh: false,
        idle_grace: Duration::from_secs(30),
        ..MuxConfig::default()
    })
    .expect("start mux server");
    let gui_ep = srv.gui_endpoint().to_owned();
    let gui = GuiClient::connect(&gui_ep, 701, None, false, None).expect("gui connect");
    // Consume the initial Snapshot so the loop below sees pure output frames.
    let _ = gui.recv_timeout(Duration::from_secs(2)).expect("snapshot");

    let pane = spawn_shell_pane(&gui, 1);
    gui.send(&GuiToMux::PaneInput {
        pane_id: pane,
        bytes: b"echo SEQ_A; echo SEQ_B; echo SEQ_C\r".to_vec(),
    })
    .expect("send input");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seqs: Vec<u64> = Vec::new();
    let mut buf = Vec::new();
    while Instant::now() < deadline {
        match gui.recv_timeout(Duration::from_millis(200)) {
            Ok(MuxToGui::PaneOutput {
                pane_id: pid,
                seq,
                ref bytes,
            }) if pid == pane => {
                seqs.push(seq);
                buf.extend_from_slice(bytes);
                if String::from_utf8_lossy(&buf).contains("SEQ_C") {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        String::from_utf8_lossy(&buf).contains("SEQ_C"),
        "expected output to arrive"
    );
    assert!(!seqs.is_empty(), "expected at least one stamped frame");
    for s in &seqs {
        assert!(*s > 0, "live output frames are always stamped, got {s}");
    }
    for w in seqs.windows(2) {
        assert!(
            w[1] > w[0],
            "per-pane seq must be strictly monotone, got {w:?}"
        );
    }

    gui.send(&GuiToMux::ClosePane { pane_id: pane })
        .expect("close");
    drop(gui);
    srv.shutdown();
}
