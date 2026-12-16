//! Mode 2 binary GUI channel bridge between `mica-app` and `mica-mux` (#194 / #209).
//!
//! When a window attaches to `mica-mux`:
//! - Every pane is backed by a `mica-mux` PTY (`Terminal.mux_backed = true`).
//! - Keyboard/paste input flows through `WriteQueue -> MuxByteSink -> GuiToMux::PaneInput`.
//! - Live PTY bytes flow through `MuxToGui::PaneOutput -> WM_APP_MUX -> Surface::feed`.
//! - Window `×` calls [`detach`]: persists `SessionSnapshot`, sends `GuiToMux::Detach`,
//!   and NEVER kills any pane or emits `pane_closed`.
//! - Tab/Split `×` calls [`close_pane`]: sends `GuiToMux::ClosePane` (true kill).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mica_core::ipc::SplitDirection;
use mica_core::layout::{SplitDir, TabLayout};
use mica_core::protocol::sidecar::{OscProgress, OscProgressKind};
use mica_core::pty::PtySession;
use mica_core::surface::{ScreenSize, Surface};
use mica_mux::gui_client::{GuiClient, GuiSender};
use mica_mux::gui_proto::{AttachedPaneState, GuiSpawnRequest, GuiToMux, MuxToGui};
use mica_mux::protocol::{MicaPaneOwner, MicaProgressKind, MicaProgressState};
use mica_mux::snapshot::{
    PaneSnapshot, SNAPSHOT_VERSION, SessionSnapshot, TabSnapshot, WindowSnapshot,
};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, IsIconic, PostMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_CLOSE,
};

use super::*;

static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1);

/// C3:进程级附着目标——主窗 attach-all 一次,每个新副窗 NewWindow 一次;
/// 各窗口线程 bootstrap 时弹出。队列而非单槽:并发开窗不互踩,副窗不再
/// 静默回落本地 ConPTY。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MuxAttachTarget {
    /// 主窗/重附着:水合全部存活 pane + 布局快照(legacy attach-all)。
    AttachAll { focus_pane_id: Option<u64> },
    /// 新副窗:`create_window = true` 专属空窗口槽,自起 mux pane。
    NewWindow,
}

static MUX_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PENDING_ATTACH: std::sync::LazyLock<Mutex<VecDeque<MuxAttachTarget>>> =
    std::sync::LazyLock::new(|| Mutex::new(VecDeque::new()));

/// 进入 mux 模式(`--attach-mux` / mux attach / pane.focus 启动):本进程
/// 此后新开的窗口都附着到 mica-mux;主窗请求一次 attach-all。
pub(super) fn enable_mux_mode(focus_pane_id: Option<u64>) {
    MUX_MODE.store(true, Ordering::Release);
    PENDING_ATTACH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(MuxAttachTarget::AttachAll { focus_pane_id });
}

pub(super) fn mux_mode_enabled() -> bool {
    MUX_MODE.load(Ordering::Acquire)
}

/// 新副窗请求专属窗口槽(spawn_window / spawn_controlled_window)。
pub(super) fn queue_window_attach() {
    PENDING_ATTACH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(MuxAttachTarget::NewWindow);
}

/// bootstrap_window 取走本窗的附着请求(先到先得;非 mux 进程恒 None)。
pub(super) fn take_window_attach() -> Option<MuxAttachTarget> {
    if !mux_mode_enabled() {
        return None;
    }
    PENDING_ATTACH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop_front()
}

thread_local! {
    static MUX_CLIENT: RefCell<Option<Rc<GuiClient>>> = const { RefCell::new(None) };
    static MUX_PENDING: RefCell<VecDeque<MuxToGui>> = const { RefCell::new(VecDeque::new()) };
    static MUX_NEXT_REQ_ID: Cell<u64> = const { Cell::new(1) };
}

struct MuxByteSink {
    pane_id: u64,
    sender: GuiSender,
}

impl pty_bridge::BytesSink for MuxByteSink {
    fn write_all(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.sender.send(&GuiToMux::PaneInput {
            pane_id: self.pane_id,
            bytes: bytes.to_vec(),
        })
    }
}

/// True when this window thread is attached to `mica-mux` in Mode 2.
pub(super) fn is_attached() -> bool {
    MUX_CLIENT.with(|c| c.borrow().is_some())
}

/// Connect this window to `mica-mux`'s binary GUI channel, hydrate any surviving panes
/// and persisted `SessionSnapshot`, and return `Ok(true)` if at least one tab was hydrated.
/// `create_window = true` (C3) requests a dedicated fresh window slot: the daemon
/// answers an empty Snapshot (no pane duplication) and this window spawns its own
/// mux-backed panes instead of falling back to a local ConPTY.
pub(super) unsafe fn attach(
    hwnd: HWND,
    hwnd_slot: SharedHwnd,
    focus_pane_id: Option<u64>,
    create_window: bool,
) -> Result<bool, String> {
    let gui_ep = mica_mux::endpoint::gui_endpoint();
    let window_id = NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed);
    let wake_slot = Arc::clone(&hwnd_slot);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(raw) = *wake_slot.lock().unwrap_or_else(|e| e.into_inner()) {
            let h = HWND(raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(h), WM_APP_MUX, WPARAM(0), LPARAM(0));
            }
        }
    });

    let client =
        GuiClient::connect(&gui_ep, window_id, focus_pane_id, create_window, Some(wake))
            .map_err(|e| format!("failed to connect to mica-mux GUI channel ({gui_ep}): {e}"))?;
    let client = Rc::new(client);

    // Wait for initial Snapshot frame (buffer any unexpected frames just in case).
    let deadline = Instant::now() + Duration::from_secs(3);
    let (panes, layout, target_focus) = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for mica-mux initial Snapshot".into());
        }
        match client.recv_timeout(rem) {
            Ok(MuxToGui::Snapshot {
                panes,
                layout,
                focus_pane_id,
                ..
            }) => break (panes, layout, focus_pane_id),
            Ok(other) => MUX_PENDING.with(|q| q.borrow_mut().push_back(other)),
            Err(_) => return Err("mica-mux GUI channel closed before Snapshot".into()),
        }
    };

    MUX_CLIENT.with(|c| *c.borrow_mut() = Some(Rc::clone(&client)));

    if panes.is_empty() {
        return Ok(false);
    }

    hydrate_snapshot(hwnd, &client, panes, layout, target_focus)?;
    // Apply any PaneReplay frames that already arrived alongside Snapshot.
    drain(hwnd);
    Ok(true)
}

fn from_mux_progress(p: Option<MicaProgressState>) -> Option<OscProgress> {
    let p = p?;
    let state = match p.state {
        MicaProgressKind::None => return None,
        MicaProgressKind::Normal => OscProgressKind::Normal,
        MicaProgressKind::Error => OscProgressKind::Error,
        MicaProgressKind::Indeterminate => OscProgressKind::Indeterminate,
        MicaProgressKind::Paused => OscProgressKind::Paused,
    };
    Some(OscProgress {
        state,
        value: p.value,
    })
}

unsafe fn build_mux_pane_state(
    hwnd: HWND,
    client: &Rc<GuiClient>,
    attached: &AttachedPaneState,
    font_size_override: Option<f32>,
) -> Result<PaneState, String> {
    let (families, base_pt) = TAB_SEED.with(|s| s.borrow().clone());
    let size_pt = scaled_pt(
        font_size_override
            .filter(|s| (6.0..=72.0).contains(s))
            .unwrap_or(base_pt),
    );
    let families: Vec<&str> = if families.is_empty() {
        DEFAULT_FAMILIES.to_vec()
    } else {
        families.iter().map(String::as_str).collect()
    };
    let router = DwriteRouter::new(size_pt, &families)
        .map_err(|e| format!("Font/atlas resource unavailable: {e}"))?;
    let metrics = router.metrics();
    let palette = CURRENT_PALETTE.with(|p| *p.borrow());

    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let area = terminal_area(
        rect.right.max(1) as f32,
        rect.bottom.max(1) as f32,
        strip_h(),
    );
    let (cols, rows) = grid_size(area, &metrics);

    // T5:attach 到 mux 的 pane 重建同样跟随配置的 scrollback-limit
    // (Surface 只承载本地渲染视图;scrollback 存量在 daemon 侧)。
    let mut term = Surface::new_with_scrollback(
        ScreenSize::new(cols as usize, rows as usize),
        super::SCROLLBACK_LIMIT.with(std::cell::Cell::get),
    );
    term.set_cell_metrics(
        metrics.cell_width.round() as u16,
        metrics.line_height.round() as u16,
    );
    term.set_palette(&palette);
    term.set_clipboard_provider(Arc::new(|| clipboard::get_text().unwrap_or_default()));

    let pane_id = attached.info.pane_id;
    let slot = SHARED_HWND.with(|s| s.borrow().clone());
    let pty_buf = PtyBacklog::new(
        pane_id,
        pty_bridge::PANE_BUDGET_BYTES,
        Arc::new(pty_bridge::WindowWake {
            slot: slot.unwrap_or_else(|| Arc::new(Mutex::new(None))),
            msg: WM_APP_RENDER,
        }),
    );
    let writeq = WriteQueue::new();
    {
        let wq = Arc::clone(&writeq);
        let sink = Arc::new(MuxByteSink {
            pane_id,
            sender: client.sender(),
        });
        std::thread::Builder::new()
            .name(format!("mux-writer-{pane_id}"))
            .spawn(move || pty_bridge::writer_loop(wq, sink))
            .expect("spawn mux writer");
    }

    if (cols, rows) != (attached.cols, attached.rows) {
        let _ = client.send(&GuiToMux::PaneResize {
            pane_id,
            cols,
            rows,
        });
    }

    let title = if attached.info.title.is_empty() {
        format!("pane-{pane_id}")
    } else {
        attached.info.title.clone()
    };

    let terminal = Terminal {
        term,
        pane_id,
        mux_backed: true,
        domain_id: attached.info.domain_id.clone(),
        domain_kind: attached.info.domain_kind,
        initial_cwd: attached.info.cwd.clone(),
        extra_env: BTreeMap::new(),
        badge: attached.info.badge.clone(),
        mux_progress: from_mux_progress(attached.info.progress),
        observed_cwd: attached.info.cwd.clone(),
        observed_prompt: (attached.info.prompt_state, attached.info.last_exit_code),
        observed_title: title.clone(),
        output_pending: false,
        session: PtySession::detached(),
        session_permit: None,
        pty_buf,
        writeq,
        input_stage: pty_bridge::InputStage::new(),
        session_gen: 0,
        router,
        metrics,
        palette,
        cols,
        rows,
        row_insts: Vec::new(),
        force_full: true,
        blink_dirty: false,
        content_gen: 0,
        shell: title,
        exited: attached.exited,
        strip_router: None,
        last_atlas_ver: 0,
    };

    Ok(PaneState {
        id: pane_id,
        terminal,
    })
}

unsafe fn hydrate_snapshot(
    hwnd: HWND,
    client: &Rc<GuiClient>,
    panes: Vec<AttachedPaneState>,
    layout: Option<SessionSnapshot>,
    focus_pane_id: Option<u64>,
) -> Result<(), String> {
    let mut pane_map: HashMap<u64, AttachedPaneState> =
        panes.into_iter().map(|p| (p.info.pane_id, p)).collect();

    let mut new_tabs: Vec<TabState> = Vec::new();
    let mut initial_active_tab = 0usize;

    if let Some(snap) = layout {
        // C3 v2:多窗快照在 attach-all 窗口侧扁平化——全部窗口的标签依序
        // 水合;v1(空 windows)直接读顶层 tabs。
        let active = snap.active_tab;
        let tabs: Vec<TabSnapshot> = if snap.windows.is_empty() {
            snap.tabs
        } else {
            snap.windows.into_iter().flat_map(|w| w.tabs).collect()
        };
        initial_active_tab = active;
        for tab_snap in tabs {
            let mut tab_panes = Vec::new();
            for pid in tab_snap.layout.panes() {
                if let Some(attached) = pane_map.remove(&pid) {
                    tab_panes.push(build_mux_pane_state(hwnd, client, &attached, None)?);
                }
            }
            if tab_panes.is_empty() {
                continue;
            }
            let focused = tab_panes
                .iter()
                .position(|p| p.id == tab_snap.active_pane_id)
                .unwrap_or(0);
            new_tabs.push(TabState {
                title: tab_snap.title,
                color: tab_snap.color,
                dirty: false,
                panes: tab_panes,
                layout: tab_snap.layout,
                focused,
                broadcast: mica_core::broadcast::BroadcastState::default(),
            });
        }
    }

    // Any remaining live panes not in snapshot become individual tabs (sorted by pane_id).
    let mut leftovers: Vec<AttachedPaneState> = pane_map.into_values().collect();
    leftovers.sort_by_key(|p| p.info.pane_id);
    for attached in leftovers {
        let pane_id = attached.info.pane_id;
        let title = if attached.info.title.is_empty() {
            format!("pane-{pane_id}")
        } else {
            attached.info.title.clone()
        };
        let pane = build_mux_pane_state(hwnd, client, &attached, None)?;
        new_tabs.push(TabState {
            title,
            color: None,
            dirty: false,
            panes: vec![pane],
            layout: TabLayout::leaf(pane_id),
            focused: 0,
            broadcast: mica_core::broadcast::BroadcastState::default(),
        });
    }

    if new_tabs.is_empty() {
        return Ok(());
    }

    // Resolve active tab & focused pane from focus_pane_id if specified.
    if let Some(target_pid) = focus_pane_id {
        for (ti, tab) in new_tabs.iter_mut().enumerate() {
            if let Some(pi) = tab.panes.iter().position(|p| p.id == target_pid) {
                initial_active_tab = ti;
                tab.focused = pi;
                break;
            }
        }
    }
    let active_idx = initial_active_tab.min(new_tabs.len() - 1);

    for (ti, tab) in new_tabs.iter().enumerate() {
        for pane in &tab.panes {
            window_ipc::pane_created(hwnd, ti, pane);
        }
    }

    let len = new_tabs.len();
    TABS.with(|t| *t.borrow_mut() = new_tabs);
    TAB_COUNT.with(|c| c.set(len));
    ACTIVE.with(|a| a.set(active_idx));

    // Resize hydrated split panes to match current client area.
    let mut rect = RECT::default();
    if GetClientRect(hwnd, &mut rect).is_ok() {
        resize_all_grids(rect.right.max(1) as f32, rect.bottom.max(1) as f32);
    }
    Ok(())
}

/// Spawn a new mux-owned pane over the binary GUI channel (used by `tabs::create_pane_with_options`
/// when Mode 2 is active).
pub(super) unsafe fn create_mux_pane(
    hwnd: HWND,
    shell_command: &str,
    font_size: Option<f32>,
    cwd: Option<&str>,
    extra_env: Option<&BTreeMap<String, String>>,
) -> Result<PaneState, String> {
    let client = MUX_CLIENT
        .with(|c| c.borrow().clone())
        .ok_or_else(|| "not attached to mica-mux".to_owned())?;

    let (families, base_pt) = TAB_SEED.with(|s| s.borrow().clone());
    let size_pt = scaled_pt(
        font_size
            .filter(|s| (6.0..=72.0).contains(s))
            .unwrap_or(base_pt),
    );
    let families: Vec<&str> = if families.is_empty() {
        DEFAULT_FAMILIES.to_vec()
    } else {
        families.iter().map(String::as_str).collect()
    };
    let (metrics, _) = DwriteRouter::measure_metrics(size_pt, &families)
        .map_err(|e| format!("Font/atlas resource unavailable: {e}"))?;
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let area = terminal_area(
        rect.right.max(1) as f32,
        rect.bottom.max(1) as f32,
        strip_h(),
    );
    let (cols, rows) = grid_size(area, &metrics);

    let req_id = MUX_NEXT_REQ_ID.with(|c| {
        let v = c.get();
        c.set(v.wrapping_add(1));
        v
    });
    let env = extra_env.cloned().unwrap_or_default();
    client
        .send(&GuiToMux::SpawnPane(GuiSpawnRequest {
            request_id: req_id,
            cwd: cwd.map(str::to_owned),
            command: Some(shell_command.to_owned()),
            argv: None,
            env,
            cols,
            rows,
            // T6: app-side GUI spawns stay on the local domain (the daemon
            // routes wsl:/ssh: panes itself when a domain is ever chosen here).
            domain_id: None,
            owner: MicaPaneOwner::User,
            split_from: None,
            direction: None,
        }))
        .map_err(|e| format!("send SpawnPane to mica-mux failed: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let attached = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("mica-mux SpawnPane timed out".into());
        }
        match client.recv_timeout(rem) {
            Ok(MuxToGui::PaneCreated {
                request_id: Some(id),
                pane,
                ..
            }) if id == req_id => break *pane,
            Ok(MuxToGui::SpawnError {
                request_id: id,
                message,
            }) if id == req_id => return Err(message),
            Ok(other) => MUX_PENDING.with(|q| q.borrow_mut().push_back(other)),
            Err(_) => return Err("mica-mux disconnected during SpawnPane".into()),
        }
    };

    build_mux_pane_state(hwnd, &client, &attached, font_size)
}

pub(super) fn resize_pane(pane_id: u64, cols: u16, rows: u16) {
    MUX_CLIENT.with(|c| {
        if let Some(client) = c.borrow().as_ref() {
            let _ = client.send(&GuiToMux::PaneResize {
                pane_id,
                cols,
                rows,
            });
        }
    });
}

/// Tab/Split `×` true kill: sends `GuiToMux::ClosePane` to terminate the PTY in `mica-mux`.
pub(super) fn close_pane(pane_id: u64) {
    MUX_CLIENT.with(|c| {
        if let Some(client) = c.borrow().as_ref() {
            let _ = client.send(&GuiToMux::ClosePane { pane_id });
        }
    });
}

pub(super) fn clear_attention(pane_id: u64) {
    MUX_CLIENT.with(|c| {
        if let Some(client) = c.borrow().as_ref() {
            let _ = client.send(&GuiToMux::ClearAttention { pane_id });
        }
    });
}

/// Snapshot current window tabs + `TabLayout` trees and persist via `mica-mux`.
/// C3 v2:本窗以自己的 `WindowSnapshot` 条目上报——daemon 按 window_id
/// 合并,不再清掉兄弟窗口的标签;顶层 legacy 镜像保持 v1 可读。
pub(super) fn save_current_layout() {
    let client = MUX_CLIENT.with(|c| c.borrow().clone());
    let Some(client) = client else {
        return;
    };
    let window_id = client.window_id();
    let snap = TABS.with(|tabs| {
        let tabs = tabs.borrow();
        let tab_snaps: Vec<TabSnapshot> = tabs
            .iter()
            .map(|tab| {
                let active_pane_id = tab
                    .active_pane_id()
                    .or_else(|| tab.panes.first().map(|p| p.id))
                    .unwrap_or(0);
                let panes = tab
                    .panes
                    .iter()
                    .map(|p| PaneSnapshot {
                        pane_id: p.id,
                        cwd: p
                            .terminal
                            .term
                            .cwd()
                            .map(str::to_owned)
                            .or_else(|| p.terminal.observed_cwd.clone()),
                        title: p.terminal.observed_title.clone(),
                        shell: Some(p.terminal.shell.clone()),
                    })
                    .collect();
                TabSnapshot {
                    title: tab.title.clone(),
                    color: tab.color,
                    active_pane_id,
                    layout: tab.layout.clone(),
                    panes,
                }
            })
            .collect();
        let active_tab = ACTIVE.get();
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            saved_at_ms: mica_mux::protocol::now_ms(),
            active_tab,
            tabs: tab_snaps.clone(),
            windows: vec![WindowSnapshot {
                window_id,
                active_tab,
                tabs: tab_snaps,
            }],
        }
    });
    let _ = client.send(&GuiToMux::SaveLayout(snap));
}

/// C3:接收跨窗迁入的 mux pane——输入管道换绑到本窗的 GUI 连接(先建新
/// 再关旧,零输入空窗;源窗此后 detach 不再影响本 pane 的输入),并通
/// 知 daemon 把所有权改到本窗(输出/resize/close/布局保存路由新属主)。
pub(super) fn adopt_mux_pane(t: &mut Terminal) {
    if !t.mux_backed {
        return;
    }
    let Some(client) = MUX_CLIENT.with(|c| c.borrow().clone()) else {
        eprintln!(
            "[mux] pane {} 迁入但本窗未附着 mica-mux——输入仍走源窗连接",
            t.pane_id
        );
        return;
    };
    let writeq = WriteQueue::new();
    {
        let wq = Arc::clone(&writeq);
        let sink = Arc::new(MuxByteSink {
            pane_id: t.pane_id,
            sender: client.sender(),
        });
        let _ = std::thread::Builder::new()
            .name(format!("mux-writer-{}", t.pane_id))
            .spawn(move || pty_bridge::writer_loop(wq, sink));
    }
    let old = std::mem::replace(&mut t.writeq, writeq);
    old.close();
    t.input_stage.clear();
    let _ = client.send(&GuiToMux::TransferPane {
        pane_id: t.pane_id,
        target_window_id: client.window_id(),
    });
}

/// Window `×` Detach: saves layout snapshot, sends `GuiToMux::Detach`, and clears TLS client.
/// NEVER kills any pane and NEVER emits `pane_closed`.
pub(super) fn detach() {
    save_current_layout();
    if let Some(client) = MUX_CLIENT.with(|c| c.borrow_mut().take()) {
        client.detach();
    }
    MUX_PENDING.with(|q| q.borrow_mut().clear());
}

/// Drain all queued & incoming `MuxToGui` frames on `WM_APP_MUX` (UI thread).
pub(super) unsafe fn drain(hwnd: HWND) {
    let client = MUX_CLIENT.with(|c| c.borrow().clone());
    let mut frames = Vec::new();
    MUX_PENDING.with(|q| {
        frames.extend(q.borrow_mut().drain(..));
    });
    if let Some(ref c) = client {
        while let Ok(msg) = c.try_recv() {
            frames.push(msg);
        }
    }
    if frames.is_empty() {
        return;
    }

    let mut dirty = false;
    let mut should_close_window = false;

    for msg in frames {
        match msg {
            MuxToGui::PaneReplay { pane_id, ref bytes }
            | MuxToGui::PaneOutput { pane_id, ref bytes } => {
                let is_replay = matches!(msg, MuxToGui::PaneReplay { .. });
                if bytes.is_empty() {
                    continue;
                }
                TABS.with(|tabs| {
                    let mut guard = tabs.borrow_mut();
                    for (ti, tab) in guard.iter_mut().enumerate() {
                        let is_active_pane = tab.active_pane_id() == Some(pane_id);
                        if let Some(p) = tab.panes.iter_mut().find(|p| p.id == pane_id) {
                            let t = &mut p.terminal;
                            if is_replay {
                                // Full replay (initial attach or post-transfer resync): reset
                                // Surface cleanly so mid-transfer lost bytes cannot corrupt VT state.
                                let mut fresh = Surface::new_with_scrollback(
                                    ScreenSize::new(t.cols as usize, t.rows as usize),
                                    SCROLLBACK_LIMIT.with(std::cell::Cell::get),
                                );
                                fresh.set_cell_metrics(
                                    t.metrics.cell_width.round() as u16,
                                    t.metrics.line_height.round() as u16,
                                );
                                fresh.set_palette(&t.palette);
                                fresh.set_clipboard_provider(Arc::new(|| {
                                    clipboard::get_text().unwrap_or_default()
                                }));
                                t.term = fresh;
                                t.row_insts.clear();
                                t.force_full = true;
                            }
                            t.term.feed(bytes);
                            t.content_gen = t.content_gen.wrapping_add(1);
                            // mica-mux already answers DSR/OSC queries on its authoritative Surface.
                            let _ = t.term.take_pty_writes();
                            if let Some(title) = t.term.take_title() {
                                t.observed_title = title.clone();
                                if is_active_pane {
                                    tab.title = pretty_title(&title);
                                }
                            }
                            if let Some(cwd) = t.term.cwd() {
                                t.observed_cwd = Some(cwd.to_owned());
                            }
                            if ti != ACTIVE.get() {
                                tab.dirty = true;
                            }
                            dirty = true;
                            break;
                        }
                    }
                });
            }
            MuxToGui::PaneCreated {
                request_id: None,
                pane,
                split_from,
                direction,
            } => {
                if let Some(ref c) = client
                    && let Ok(pane_state) = build_mux_pane_state(hwnd, c, &pane, None)
                {
                    let new_id = pane_state.id;
                    let title = pane_state.terminal.observed_title.clone();
                    let mut pending_pane = Some(pane_state);
                    if let Some(anchor_id) = split_from {
                        let dir = match direction.unwrap_or(SplitDirection::Right) {
                            SplitDirection::Right => SplitDir::Horizontal,
                            SplitDirection::Down => SplitDir::Vertical,
                        };
                        TABS.with(|tabs| {
                            let mut guard = tabs.borrow_mut();
                            for (ti, tab) in guard.iter_mut().enumerate() {
                                if tab.panes.iter().any(|p| p.id == anchor_id) {
                                    let ps = pending_pane.take().expect("pane available");
                                    tab.layout.split(anchor_id, dir, new_id);
                                    window_ipc::pane_created(hwnd, ti, &ps);
                                    tab.panes.push(ps);
                                    tab.focused = tab.panes.len() - 1;
                                    for p in tab.panes.iter_mut() {
                                        p.terminal.force_full = true;
                                    }
                                    dirty = true;
                                    break;
                                }
                            }
                        });
                    }
                    if let Some(ps) = pending_pane {
                        let idx = TABS.with(|tabs| {
                            let mut guard = tabs.borrow_mut();
                            let idx = guard.len();
                            window_ipc::pane_created(hwnd, idx, &ps);
                            guard.push(TabState {
                                title,
                                color: None,
                                dirty: false,
                                panes: vec![ps],
                                layout: TabLayout::leaf(new_id),
                                focused: 0,
                                broadcast: mica_core::broadcast::BroadcastState::default(),
                            });
                            TAB_COUNT.with(|cnt| cnt.set(guard.len()));
                            idx
                        });
                        ACTIVE.with(|a| a.set(idx));
                        dirty = true;
                    }
                    let mut rect = RECT::default();
                    if GetClientRect(hwnd, &mut rect).is_ok() {
                        resize_all_grids(rect.right.max(1) as f32, rect.bottom.max(1) as f32);
                    }
                }
            }
            MuxToGui::PaneExited { pane_id, exit_code } => {
                TABS.with(|tabs| {
                    for tab in tabs.borrow_mut().iter_mut() {
                        if let Some(p) = tab.panes.iter_mut().find(|p| p.id == pane_id) {
                            p.terminal.exited = Some(exit_code);
                            dirty = true;
                            break;
                        }
                    }
                });
            }
            MuxToGui::PaneClosed { pane_id, .. } => {
                TABS.with(|tabs| {
                    let mut guard = tabs.borrow_mut();
                    let mut empty_tab_idx = None;
                    for (ti, tab) in guard.iter_mut().enumerate() {
                        if let Some(pos) = tab.panes.iter().position(|p| p.id == pane_id) {
                            let removed = tab.panes.remove(pos);
                            GPU.with(|g| {
                                if let Some(gpu) = g.borrow_mut().as_mut() {
                                    gpu.renderer.release_pane_images(pane_id);
                                }
                            });
                            window_ipc::pane_closed(pane_id);
                            lifecycle::detach_terminal(removed.terminal);
                            if tab.panes.is_empty() {
                                empty_tab_idx = Some(ti);
                            } else {
                                tab.layout.remove(pane_id);
                                tab.focused = tab.focused.min(tab.panes.len() - 1);
                                tab.prune_broadcast_after_close();
                                for p in tab.panes.iter_mut() {
                                    p.terminal.force_full = true;
                                }
                            }
                            dirty = true;
                            break;
                        }
                    }
                    if let Some(ti) = empty_tab_idx {
                        guard.remove(ti);
                        TAB_COUNT.with(|c| c.set(guard.len()));
                        if guard.is_empty() {
                            should_close_window = true;
                        } else {
                            ACTIVE.with(|a| a.set(a.get().min(guard.len() - 1)));
                        }
                    }
                });
            }
            MuxToGui::PaneMetaUpdated {
                pane_id,
                title,
                badge,
                progress,
            } => {
                TABS.with(|tabs| {
                    for tab in tabs.borrow_mut().iter_mut() {
                        let is_active_pane = tab.active_pane_id() == Some(pane_id);
                        if let Some(p) = tab.panes.iter_mut().find(|p| p.id == pane_id) {
                            p.terminal.badge = badge;
                            p.terminal.mux_progress = from_mux_progress(progress);
                            if !title.is_empty() {
                                p.terminal.observed_title = title.clone();
                                if is_active_pane {
                                    tab.title = pretty_title(&title);
                                }
                            }
                            dirty = true;
                            break;
                        }
                    }
                });
            }
            MuxToGui::FocusPane { pane_id } => {
                let mut found = false;
                TABS.with(|tabs| {
                    let mut guard = tabs.borrow_mut();
                    for (ti, tab) in guard.iter_mut().enumerate() {
                        if let Some(pi) = tab.panes.iter().position(|p| p.id == pane_id) {
                            tab.focused = pi;
                            tab.dirty = false;
                            for p in tab.panes.iter_mut() {
                                p.terminal.force_full = true;
                            }
                            ACTIVE.with(|a| a.set(ti));
                            found = true;
                            break;
                        }
                    }
                });
                if found {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(hwnd);
                    dirty = true;
                }
            }
            MuxToGui::ServerShutdown => {
                if let Some(c) = MUX_CLIENT.with(|slot| slot.borrow_mut().take()) {
                    drop(c);
                }
                should_close_window = true;
            }
            MuxToGui::Snapshot { .. }
            | MuxToGui::PaneCreated {
                request_id: Some(_),
                ..
            }
            | MuxToGui::SpawnError { .. } => {}
        }
    }

    if should_close_window {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        return;
    }
    if dirty {
        draw_frame();
    }
}
