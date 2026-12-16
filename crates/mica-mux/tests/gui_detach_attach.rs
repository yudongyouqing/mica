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
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(MuxToGui::PaneReplay {
            pane_id: pid,
            bytes,
        }) = gui2.recv_timeout(Duration::from_millis(200))
            && pid == pane_id
        {
            replayed.extend_from_slice(&bytes);
            break;
        }
    }
    let replay_str = String::from_utf8_lossy(&replayed);
    assert!(
        replay_str.contains("SURVIVES_DETACH_77") && replay_str.contains("WHILE_DETACHED_88"),
        "expected PaneReplay to restore pre-detach and post-detach output, got: {replay_str}"
    );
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
        if let Ok(MuxToGui::PaneOutput { pane_id, bytes }) =
            gui.recv_timeout(Duration::from_millis(100))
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
        if let Ok(MuxToGui::PaneOutput { pane_id, bytes }) =
            gui1.recv_timeout(Duration::from_millis(100))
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
