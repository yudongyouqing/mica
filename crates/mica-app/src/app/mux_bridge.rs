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
use std::sync::mpsc::{SyncSender, TryRecvError, sync_channel};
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
    /// F11-07:控制面后台写通道(UI 只 try_send,socket 写在 mux-ctrl 线程)。
    static MUX_CTRL_TX: RefCell<Option<SyncSender<GuiToMux>>> = const { RefCell::new(None) };
    /// F11-01/F11-09:积压丢弃波及的 pane,待 drain 末尾统一请求 ring 重放重同步。
    static MUX_DESYNC_PANES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    /// F11-01/L5:每个 pane 的下一期望输出 seq(daemon 侧逐帧盖章;值 = 上一
    /// 帧的 seq + 1)。缺口 = daemon 侧出队丢弃,触发既有 ring 重放重同步。
    static MUX_PANE_SEQ: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
}

/// F11-09:MUX_PENDING 帧数上限(UI 阻塞窗口期的积压不再无界;
/// 4096 × 8KB 帧worst case ≈ 32MiB 有界)。
const MUX_PENDING_CAP: usize = 4096;
/// F11-09:UI 泵单次最多消化的帧数——WM_APP_MUX 一次取这么多,余量留给
/// 下一泵(帧间让出消息循环),消灭"一次性 drain 全量 feed"的二次长卡。
const MUX_PUMP_FRAMES: usize = 1024;
/// F11-07:控制面通道上限(超限丢弃 + 计数,绝不阻塞 UI)。
const MUX_CTRL_CHANNEL_CAP: usize = 64;

/// F11-09:积压丢弃累计(诊断面,不静默)。
static PENDING_DROPPED: AtomicU64 = AtomicU64::new(0);
/// F11-07:控制帧丢弃累计(通道饱和/断连)。
static CTRL_SEND_DROPPED: AtomicU64 = AtomicU64::new(0);
/// F11-01/L5:daemon 侧 seq 缺口累计(输出流被 daemon 丢帧的证据面)。
static SEQ_GAPS: AtomicU64 = AtomicU64::new(0);

/// F11-01/L5:seq 缺口检测状态机。daemon 从此逐帧盖章 per-pane 单调 seq;
/// 本函数对照每 pane 的期望值(`MUX_PANE_SEQ`)判缺口,返回 true = 检出缺口。
/// 规则:
/// - `seq == 0` = legacy daemon 帧(无 seq),永不判缺口(协议前向兼容);
/// - 该 pane 首帧(attach 重放或首个输出)只建立期望;
/// - 重放帧是重同步边界:无条件重锚到 `seq + 1`(重放重建 Surface,旧期望
///   不再有意义);
/// - 期望匹配 → 前进;不匹配 → 判缺口,并按本帧重新锚定(已到的字节照喂,
///   缺口段由末尾的 ring 重放覆盖)。
fn note_pane_seq(pane_id: u64, seq: u64, is_replay: bool) -> bool {
    if seq == 0 {
        return false;
    }
    MUX_PANE_SEQ.with(|m| {
        let mut m = m.borrow_mut();
        let expected = m.get_mut(&pane_id);
        match expected {
            None => {
                m.insert(pane_id, seq.wrapping_add(1));
                false
            }
            Some(exp) if is_replay => {
                *exp = seq.wrapping_add(1);
                false
            }
            Some(exp) if seq == *exp => {
                *exp = seq.wrapping_add(1);
                false
            }
            Some(_) => {
                m.insert(pane_id, seq.wrapping_add(1));
                true
            }
        }
    })
}

/// F11-01/L5:seq 缺口记账——计数 + 打入重同步待办(drain 末尾既有
/// `flush_desync_requests` 统一发 TransferPane-to-self 请求 daemon ring 重放)。
fn note_seq_gap(pane_id: u64) {
    let n = SEQ_GAPS.fetch_add(1, Ordering::Relaxed);
    if n == 0 || n.is_multiple_of(64) {
        eprintln!(
            "[mux] pane {pane_id} 输出流 seq 缺口(daemon 侧丢帧,累计 {} 次),请求 ring 重放重同步",
            n + 1
        );
    }
    MUX_DESYNC_PANES.with(|v| {
        let mut v = v.borrow_mut();
        if !v.contains(&pane_id) {
            v.push(pane_id);
        }
    });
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

/// F11-07:启动本窗口的控制面写线程。控制帧(resize/close/clear/
/// layout/detach/spawn/resync)统一经此线程写 socket——UI 线程只做
/// `try_send`(有界 [`MUX_CTRL_CHANNEL_CAP`]),daemon 卡顿、大粘贴
/// 占住 `ConnWriter` 写锁或 socket 拥塞时不再冻结 UI(修前 `GuiSender::send`
/// 无写超时,UI 线程同步写最长卡到 daemon 恢复)。
fn spawn_ctrl_thread(client: &Rc<GuiClient>) {
    let (tx, rx) = sync_channel::<GuiToMux>(MUX_CTRL_CHANNEL_CAP);
    let sender = client.sender();
    let window_id = client.window_id();
    let ok = std::thread::Builder::new()
        .name(format!("mux-ctrl-{window_id}"))
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                if let Err(e) = sender.send(&msg) {
                    eprintln!("[mux-ctrl-{window_id}] 控制帧写出失败,控制线程退场:{e}");
                    break;
                }
            }
        })
        .is_ok();
    if ok {
        MUX_CTRL_TX.with(|slot| *slot.borrow_mut() = Some(tx));
    } else {
        eprintln!("[mux] mux-ctrl 线程启动失败,控制帧将走丢弃计数路径");
    }
}

/// F11-07:非阻塞投递控制帧。返回 false = 通道饱和/断开(帧被丢并计数
/// ——控制帧幂等性:resize/close 丢帧由下一次同类调用或重同步兜底)。
fn send_ctrl(msg: GuiToMux) -> bool {
    let ok = MUX_CTRL_TX.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|tx| tx.try_send(msg).is_ok())
    });
    if !ok {
        let n = CTRL_SEND_DROPPED.fetch_add(1, Ordering::Relaxed);
        if n == 0 || n.is_multiple_of(256) {
            eprintln!(
                "[mux] 控制通道饱和或已断开,累计丢弃控制帧 {}(含本次)",
                n + 1
            );
        }
    }
    ok
}

/// F11-09:有界入队。超限策略:输出/重放帧直接丢新(记账 + 标记该 pane
/// 待重同步);生命周期/元数据帧靠逐出最老一帧输出腾位(元数据保真)。
fn enqueue_pending(msg: MuxToGui) {
    fn pane_of(m: &MuxToGui) -> Option<u64> {
        match m {
            MuxToGui::PaneOutput { pane_id, .. }
            | MuxToGui::PaneReplay { pane_id, .. }
            | MuxToGui::PaneExited { pane_id, .. }
            | MuxToGui::PaneClosed { pane_id, .. }
            | MuxToGui::PaneMetaUpdated { pane_id, .. }
            | MuxToGui::FocusPane { pane_id } => Some(*pane_id),
            MuxToGui::Snapshot { .. }
            | MuxToGui::PaneCreated { .. }
            | MuxToGui::SpawnError { .. }
            | MuxToGui::ServerShutdown => None,
        }
    }

    fn is_output(m: &MuxToGui) -> bool {
        matches!(m, MuxToGui::PaneOutput { .. } | MuxToGui::PaneReplay { .. })
    }

    MUX_PENDING.with(|q| {
        let mut q = q.borrow_mut();
        if q.len() < MUX_PENDING_CAP {
            q.push_back(msg);
            return;
        }
        if is_output(&msg) {
            note_pending_drop(pane_of(&msg));
            return;
        }
        match q.iter().position(is_output) {
            Some(pos) => {
                let evicted = q.remove(pos).expect("position 来自 iter,必命中");
                note_pending_drop(pane_of(&evicted));
                q.push_back(msg);
            }
            None => note_pending_drop(pane_of(&msg)),
        }
    });
}

fn note_pending_drop(pane_id: Option<u64>) {
    let n = PENDING_DROPPED.fetch_add(1, Ordering::Relaxed);
    if n == 0 || n.is_multiple_of(4096) {
        eprintln!(
            "[mux] MUX_PENDING 已满({MUX_PENDING_CAP}),累计丢弃 {} 帧输出(将触发 ring 重放重同步)",
            n + 1
        );
    }
    if let Some(pane_id) = pane_id {
        MUX_DESYNC_PANES.with(|v| {
            let mut v = v.borrow_mut();
            if !v.contains(&pane_id) {
                v.push(pane_id);
            }
        });
    }
}

/// F11-01:请求 daemon 对 pane 做一次 ring 重放重同步。协议没有专用
/// `RequestReplay` 变体,借用 `TransferPane`-to-self:daemon 收到后把
/// pane 所有权重指回本窗并路由一次 `PaneReplay`(ring 尾流,带**新鲜
/// seq**——F11-01/L5 daemon 侧已落地逐帧盖章),app 侧重放分支重建
/// Surface,即"清屏重拉快照"的轻量等价。触发源有三:
/// 1. 本地 MUX_PENDING 溢出丢帧(F11-09);
/// 2. daemon 侧输出 seq 缺口(L5 新增:`note_pane_seq` 判定 daemon 出队
///    丢弃);
/// 3. (未来)任何其它检出失配的路径。
fn flush_desync_requests() {
    let panes = MUX_DESYNC_PANES.with(|v| std::mem::take(&mut *v.borrow_mut()));
    if panes.is_empty() {
        return;
    }
    let Some(client) = MUX_CLIENT.with(|c| c.borrow().clone()) else {
        return;
    };
    let window_id = client.window_id();
    for pane_id in panes {
        eprintln!("[mux] pane {pane_id} 输出流出现丢弃,请求 daemon ring 重放重同步");
        send_ctrl(GuiToMux::TransferPane {
            pane_id,
            target_window_id: window_id,
        });
    }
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
            Ok(other) => enqueue_pending(other),
            Err(_) => return Err("mica-mux GUI channel closed before Snapshot".into()),
        }
    };

    MUX_CLIENT.with(|c| *c.borrow_mut() = Some(Rc::clone(&client)));
    // F11-07:控制面写线程(此后本窗所有控制帧非阻塞投递)。
    spawn_ctrl_thread(&client);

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
    // F11-02:与 daemon(server.rs `clamp(10,500)` / `clamp(4,200)`)同界
    // 钳制——超宽屏/小字号的未钳制网格会让 app Surface 与 daemon/PTY
    // 永久失配,且水合判定 `(cols,rows) != attached` 恒真、永不收敛。
    let (cols, rows) = mica_mux::gui_proto::clamp_grid(cols, rows);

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
        // F11-07:控制面帧走后台 mux-ctrl 线程(UI 不碰 socket 写)。
        send_ctrl(GuiToMux::PaneResize {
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
    // F11-05:mux pane 的真实 pid 在 daemon 手里(本地会话 detached,
    // child_pid() 恒 None)——建 pane 时记录,发布 PaneCreated 时携带。
    let mut pid_by_pane: HashMap<u64, Option<u32>> = HashMap::new();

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
                    let pane = build_mux_pane_state(hwnd, client, &attached, None)?;
                    pid_by_pane.insert(pane.id, attached.info.pid);
                    tab_panes.push(pane);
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
        pid_by_pane.insert(pane.id, attached.info.pid);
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
            // F11-05:PaneCreated 携带 daemon 侧真实 pid(不走
            // window_ipc::pane_created——其 pid 来自 detached 会话,恒 None)。
            mux_pane_created(
                hwnd,
                ti,
                pane.id,
                pid_by_pane.get(&pane.id).copied().flatten(),
                pane.terminal.initial_cwd.clone(),
            );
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

/// F11-05:mux pane 的 lifecycle 注册 + PaneCreated 事件——pid 直接取
/// daemon 侧 `MicaPaneInfo.pid`;owner 登记沿用 `window_ipc::set_owner`
/// (与 `window_ipc::pane_created` 的其余语义一致)。
/// 注:`create_mux_pane` 路径的发布点在 tabs.rs(归他方代理),该路径
/// 的 PaneCreated 仍为 pid=None——协同点记录于 audit_reports/f11_fix.md。
fn mux_pane_created(
    hwnd: HWND,
    tab_index: usize,
    pane_id: u64,
    pid: Option<u32>,
    cwd: Option<String>,
) {
    window_ipc::set_owner(pane_id, hwnd);
    events::publish(events::WatchEvent::PaneCreated {
        window_id: hwnd.0 as u64,
        tab_index,
        pane_id,
        pid,
        cwd,
    });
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
    // F11-02:与 daemon 同界钳制(同 build_mux_pane_state)。
    let (cols, rows) = mica_mux::gui_proto::clamp_grid(cols, rows);

    let req_id = MUX_NEXT_REQ_ID.with(|c| {
        let v = c.get();
        c.set(v.wrapping_add(1));
        v
    });
    let env = extra_env.cloned().unwrap_or_default();
    // F11-07:SpawnPane 帧经后台 mux-ctrl 线程写出(UI 不阻塞在
    // ConnWriter 写锁/同步 socket 写上)。
    if !send_ctrl(GuiToMux::SpawnPane(GuiSpawnRequest {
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
    })) {
        return Err("mux 控制通道不可用,SpawnPane 未投递".into());
    }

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
            Ok(other) => enqueue_pending(other),
            Err(_) => return Err("mica-mux disconnected during SpawnPane".into()),
        }
    };

    build_mux_pane_state(hwnd, &client, &attached, font_size)
}

/// F11-02 + F11-07:mux pane 的 resize 发送路径——与 daemon 同界钳制后经
/// 后台 mux-ctrl 线程非阻塞发送。**不得触碰 TABS**:`tabs.rs::
/// resize_terminal` 的全部热路径调用方(draw_frame/resize_all_grids)已持
/// `borrow_mut`,此处再借即双借 panic → 进程 abort;本地网格修回钳制值
/// 由 `resize_terminal` 在调用前完成(那里持有 `&mut Terminal`)。
pub(super) fn resize_pane(pane_id: u64, cols: u16, rows: u16) {
    let (cols, rows) = mica_mux::gui_proto::clamp_grid(cols, rows);
    send_ctrl(GuiToMux::PaneResize {
        pane_id,
        cols,
        rows,
    });
}

/// Tab/Split `×` true kill: sends `GuiToMux::ClosePane` to terminate the PTY in `mica-mux`.
pub(super) fn close_pane(pane_id: u64) {
    send_ctrl(GuiToMux::ClosePane { pane_id });
}

pub(super) fn clear_attention(pane_id: u64) {
    send_ctrl(GuiToMux::ClearAttention { pane_id });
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
    // F11-07:布局快照帧走后台 mux-ctrl 线程(daemon 持锁落盘期间 UI 不冻结)。
    send_ctrl(GuiToMux::SaveLayout(snap));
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
    // F11-07:所有权迁移帧同样走后台 mux-ctrl 线程。
    send_ctrl(GuiToMux::TransferPane {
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
    // F11-07/F11-03:控制写线程随 detach 退场(丢弃 Sender → recv 出错退出);
    // 积压与重同步待办一并清空。
    MUX_CTRL_TX.with(|slot| *slot.borrow_mut() = None);
    MUX_PENDING.with(|q| q.borrow_mut().clear());
    MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
    MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
}

/// Drain queued & incoming `MuxToGui` frames on `WM_APP_MUX` (UI thread).
///
/// F11-09:每泵最多消化 [`MUX_PUMP_FRAMES`] 帧,余量留给下一次
/// WM_APP_MUX(泵间让出消息循环),不再"一次性 drain 全量 feed"。
/// F11-03:`try_recv` 的 `Disconnected` 分支触发断连收尾(修前与
/// Empty 同路退出,daemon 崩溃后画面冻结、输入无声丢弃、零提示)。
pub(super) unsafe fn drain(hwnd: HWND) {
    let client = MUX_CLIENT.with(|c| c.borrow().clone());
    let mut frames = Vec::new();
    MUX_PENDING.with(|q| {
        let mut q = q.borrow_mut();
        let take = q.len().min(MUX_PUMP_FRAMES);
        frames.extend(q.drain(..take));
    });
    let mut disconnected = false;
    if let Some(ref c) = client {
        loop {
            match c.try_recv() {
                Ok(msg) => {
                    if frames.len() < MUX_PUMP_FRAMES {
                        frames.push(msg);
                    } else {
                        enqueue_pending(msg);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
    }
    if frames.is_empty() && !disconnected {
        return;
    }

    let mut dirty = false;
    let mut should_close_window = false;

    for msg in frames {
        match msg {
            MuxToGui::PaneReplay {
                pane_id,
                seq,
                ref bytes,
            }
            | MuxToGui::PaneOutput {
                pane_id,
                seq,
                ref bytes,
            } => {
                let is_replay = matches!(msg, MuxToGui::PaneReplay { .. });
                // F11-01/L5:daemon 逐帧盖章的单调 seq 缺口 = daemon 侧丢帧
                // (其出队队列溢出)。字节照喂(部分数据好过没有),pane 打入
                // 待办,drain 末尾统一请求 ring 重放覆盖缺口段。seq=0(旧
                // daemon)跳过检测。
                if note_pane_seq(pane_id, seq, is_replay) {
                    note_seq_gap(pane_id);
                }
                if bytes.is_empty() {
                    continue;
                }
                // F11-08:ring 快照是字节级截断尾流(修前假定从头喂即可,
                // 只防了双喂、防不住起点落在转义序列/UTF-8 中段)。重放帧
                // 先做保守前缀修复;输出帧按流序原样喂。
                let safe: &[u8] = if is_replay {
                    let start = safe_replay_start(bytes);
                    if start > 0 {
                        eprintln!(
                            "[mux] pane {pane_id} replay 前缀疑似截断序列/残字符,跳过 {start} 字节"
                        );
                    }
                    &bytes[start..]
                } else {
                    bytes
                };
                if safe.is_empty() {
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
                            t.term.feed(safe);
                            t.content_gen = t.content_gen.wrapping_add(1);
                            // mica-mux already answers DSR/OSC queries on its authoritative Surface.
                            let _ = t.term.take_pty_writes();
                            // F11-06 + 自审返工:OSC 52 写向(tmux 复制/nvim
                            // "+y)在 mux 模式同样转交系统剪贴板——但**重放帧
                            // 不得消费**:ring 尾流里的历史 OSC 52 会用陈旧
                            // 内容覆盖用户剪贴板(attach/transfer/resync 场景),
                            // 历史 OSC 9 通知同理不得重放点亮 badge。
                            if !is_replay {
                                if let Some(text) = t.term.take_clipboard_out().pop() {
                                    clipboard::set_text(&text);
                                }
                                // F11-05:复用本地路径的 observe_output 语义——
                                // 发布 CwdChanged/PromptStateChanged/TitleChanged/
                                // BadgeChanged(含 shell-mark 溢出的
                                // disconnect_lagged 一致性保障)。重放帧跳过:
                                // 标题/元数据由 Snapshot 与 PaneMetaUpdated 提供。
                                if let Some(title) = window_ipc::observe_output(t)
                                    && is_active_pane
                                {
                                    // F10-07:重命名锁定的标签不被 OSC 0/2 覆写
                                    tab.title = pinned_title_of_tab(tab)
                                        .unwrap_or_else(|| pretty_title(&title));
                                }
                            } else {
                                // 自审 P3 残余收口:重放喂入的历史 OSC 52/9 会
                                // 落进新 Surface 的待消费队列,若不排空会被下一
                                // 个正常输出帧延迟消费(陈旧剪贴板覆盖/stale
                                // badge 推迟一帧而非消除)——就地排空丢弃。
                                let _ = t.term.take_clipboard_out();
                                let _ = t.term.take_notifications();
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
                                    // F11-05:PaneCreated 带 daemon pid。
                                    mux_pane_created(
                                        hwnd,
                                        ti,
                                        ps.id,
                                        pane.info.pid,
                                        pane.info.cwd.clone(),
                                    );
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
                            mux_pane_created(
                                hwnd,
                                idx,
                                ps.id,
                                pane.info.pid,
                                pane.info.cwd.clone(),
                            );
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
                            // F11-05:exit 类目事件补齐(修前 mux pane 的
                            // 退出从不进 watch 流;与本地 poll_exits 同语义)。
                            events::publish(events::WatchEvent::PaneExited { pane_id, exit_code });
                            dirty = true;
                            break;
                        }
                    }
                });
            }
            MuxToGui::PaneClosed { pane_id, .. } => {
                // F11-01/L5:pane 消亡,清其 seq 期望(防历史值污染重挂场景)。
                MUX_PANE_SEQ.with(|m| {
                    m.borrow_mut().remove(&pane_id);
                });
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
                            // F11-05:badge/title 变更发布(对照 observe_output
                            // 语义:仅在真变化时发,避免 watch 流噪声)。
                            if p.terminal.badge != badge {
                                events::publish(events::WatchEvent::BadgeChanged {
                                    pane_id,
                                    badge: badge.clone(),
                                });
                            }
                            p.terminal.badge = badge;
                            p.terminal.mux_progress = from_mux_progress(progress);
                            if !title.is_empty() && title != p.terminal.observed_title {
                                p.terminal.observed_title = title.clone();
                                events::publish(events::WatchEvent::TitleChanged {
                                    pane_id,
                                    title: title.clone(),
                                });
                                if is_active_pane {
                                    // F10-07:重命名锁定的标签不被 mux 元数据覆写
                                    tab.title = pinned_title_of_tab(tab)
                                        .unwrap_or_else(|| pretty_title(&title));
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
                MUX_CTRL_TX.with(|slot| *slot.borrow_mut() = None);
                MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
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

    // F11-01:本轮有积压丢弃的 pane 统一请求 ring 重放重同步。
    if !disconnected {
        flush_desync_requests();
    }
    if disconnected {
        mark_mux_disconnected();
        return;
    }
    if should_close_window {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        return;
    }
    if dirty {
        draw_frame();
    }
    // F11-09:仍有积压 → 再投一泵,UI 在泵间保持消息循环响应。
    if MUX_PENDING.with(|q| !q.borrow().is_empty()) {
        let _ = PostMessageW(Some(hwnd), WM_APP_MUX, WPARAM(0), LPARAM(0));
    }
}

/// F11-03:mux daemon 异常断连(daemon 崩溃/被杀,非优雅 ServerShutdown)
/// 的可见收尾。修前 `drain` 对 `Disconnected` 无分支——画面冻结、输入经
/// `RejectedClosed` 无声丢弃、无提示、`is_attached()` 恒真。现行为:
/// 清 MUX_CLIENT/控制通道(与 ServerShutdown 路径同款,但**不关窗**,
/// 后续新标签按 tabs.rs 的未附着分支回落本地 ConPTY)、关闭各 mux pane
/// 写队列(F11-10 保证欠账随即作废)、向每个 mux pane 画面注入断连提示。
/// 不置 `exited`:pane 是否真死只有 daemon 知道,伪装退出码会误导
/// restart/exit 展示——以画面提示为准。
fn mark_mux_disconnected() {
    eprintln!(
        "[mux] GUI 通道异常断连(daemon 崩溃/被杀):清理附着态,mux pane 画面冻结并注入提示,输入停用"
    );
    if let Some(c) = MUX_CLIENT.with(|slot| slot.borrow_mut().take()) {
        drop(c);
    }
    MUX_CTRL_TX.with(|slot| *slot.borrow_mut() = None);
    MUX_PENDING.with(|q| q.borrow_mut().clear());
    MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
    MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
    let notice = "\r\n\u{1b}[31m[mica] 与 mica-mux 守护进程的连接已断开,此窗格画面冻结、输入停用;请关闭标签或重启应用。\u{1b}[0m\r\n";
    TABS.with(|tabs| {
        let mut dirty = false;
        for tab in tabs.borrow_mut().iter_mut() {
            for p in tab.panes.iter_mut() {
                let t = &mut p.terminal;
                if !t.mux_backed {
                    continue;
                }
                // 输入侧:关队列(后续 stage_input 走 RejectedClosed,
                // F11-10 保证遗留欠账随首拍 flush 作废,不再无声滞留)。
                t.writeq.close();
                t.input_stage.clear();
                // UI 提示:直接注入 pane 画面(红色一行)。
                t.term.feed(notice.as_bytes());
                t.force_full = true;
                t.content_gen = t.content_gen.wrapping_add(1);
                dirty = true;
            }
        }
        if dirty {
            draw_frame();
        }
    });
}

/// F11-08:`PaneReplay` 载荷是 `RawOutputRing` 的**字节级截断尾流**
/// (`push` 溢出时从任意字节偏移丢头),起点可能落在转义序列中段
/// (如 `\e[38;5;` 的 `38;5;`)或 UTF-8 多字节字符中段。本函数做保守
/// 前缀修复,返回可安全起喂的偏移:
/// 1. 首字节是 CSI 参数字节(0x30..=0x3F)、参数段含 `;`、且终止符限定
///    为 `'m'`(SGR final,截断尾流的绝对主形态)/ BEL(纯数字 OSC 尾)/
///    ESC(干净序列起点)→ 判定截断残段,整段跳过。不认任意 final
///    byte:正文 `"0;title"`(数字;字母)与残段 `"0;t"` 在字节层不可
///    区分,`'m'`/BEL 限定把误伤面压到"正文以 数字;…m 开头"的极小集合,
///    换取解析器把残段当文本/误判 SGR 的持久状态污染;
/// 2. 落点若在 UTF-8 continuation byte 上,推进到下一字符起点(确定性)。
fn safe_replay_start(bytes: &[u8]) -> usize {
    let mut i = 0usize;
    if let Some(&b0) = bytes.first()
        && (0x30..=0x3F).contains(&b0)
    {
        let window_end = bytes.len().min(32);
        let mut j = 0usize;
        let mut saw_sep = false;
        let mut terminate = None;
        while j < window_end {
            let b = bytes[j];
            match b {
                b';' => saw_sep = true,
                // 仅 SGR final('m')/BEL/ESC 可终止残段;其余"final 形态"
                // 字节更可能是正文(见 doc),按正文放行。
                b'm' | 0x07 | 0x1B => {
                    terminate = Some(j);
                    break;
                }
                b if (0x30..=0x3F).contains(&b) => {}
                _ => break,
            }
            j += 1;
        }
        if saw_sep && let Some(end) = terminate {
            i = if bytes[end] == 0x1B { end } else { end + 1 };
        }
    }
    // UTF-8 边界对齐:continuation byte(10xxxxxx)不能作字符起点。
    while i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- F11-02 返工回归锁:resize_pane 不得触碰 TABS ----

    /// 上游热路径(`draw_frame`/`resize_all_grids`)持 TABS `borrow_mut`
    /// 调用 `resize_terminal` → `resize_pane`;该函数若再借 TABS 即双借
    /// panic(无 catch_unwind → 进程 abort)。持借用直接调用以锁定结构。
    #[test]
    fn resize_pane_does_not_reenter_tabs_borrow() {
        TABS.with(|tabs| {
            let guard = tabs.borrow_mut(); // 模拟上游热路径已持借用
            super::resize_pane(0, 600, 300); // 超界值同时走钳制分支
            drop(guard);
        });
    }

    // ---- F11-08:重放前缀安全对齐 ----

    #[test]
    fn safe_replay_start_skips_truncated_csi_tail() {
        // ring 丢头后从 `\e[38;5;196m` 中段开始:参数残段 + final byte。
        let bytes = b"38;5;196m rest";
        let start = safe_replay_start(bytes);
        assert_eq!(&bytes[start..], b" rest", "残段必须整段跳过");
        // 纯数字参数的 OSC 尾部残段(BEL 终止)同理跳过。
        let bytes = b"2;1\x07plain";
        let start = safe_replay_start(bytes);
        assert_eq!(&bytes[start..], b"plain");
        // 含正文字母的 OSC 载荷尾(title):字母打断参数段 → 保守放行
        // (按正文喂,不误跳——启发式的已知盲区,危害仅为残余文本)。
        assert_eq!(safe_replay_start(b"0;title\x07plain"), 0);
    }

    #[test]
    fn safe_replay_start_keeps_plain_text_and_esc_heads() {
        // 正文以数字+分号开头(含空格打断参数段):按正文放行,不误跳。
        assert_eq!(safe_replay_start(b"38;5 is fine"), 0);
        assert_eq!(safe_replay_start(b"200 OK"), 0);
        assert_eq!(safe_replay_start(b"192.168.0.1 hit"), 0);
        // ESC 开头 = 干净的序列起点。
        assert_eq!(safe_replay_start(b"\x1b[38;5;196m ok"), 0);
        assert_eq!(safe_replay_start(b"plain text"), 0);
        assert_eq!(safe_replay_start(b""), 0);
        // 超窗(>32 字节无终止):保守放行。
        let long_run = vec![b'1'; 40];
        assert_eq!(safe_replay_start(&long_run), 0);
    }

    #[test]
    fn safe_replay_start_aligns_utf8_boundary() {
        // 头部截掉多字节字符的前缀字节:跳过 continuation byte(10xxxxxx)。
        let bytes = b"\xa5\xa5\xe4\xb8\xadok";
        let start = safe_replay_start(bytes);
        assert_eq!(&bytes[start..], b"\xe4\xb8\xadok");
        // 截断序列残段 + 残字符双重场景。
        let bytes = b"7;1m\xa5ok";
        let start = safe_replay_start(bytes);
        assert_eq!(&bytes[start..], b"ok");
    }

    // ---- F11-09:积压有界 + 丢弃记账 + 元数据帧保真 ----

    #[test]
    fn pending_queue_is_bounded_and_drops_are_accounted() {
        // TLS 面测试(cargo test 并行线程各自 TLS,互不污染)。
        MUX_PENDING.with(|q| q.borrow_mut().clear());
        MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
        let before = PENDING_DROPPED.load(Ordering::Relaxed);

        let output = || MuxToGui::PaneOutput {
            pane_id: 1,
            seq: 1,
            bytes: vec![b'x'; 8],
        };
        for _ in 0..MUX_PENDING_CAP {
            enqueue_pending(output());
        }
        assert_eq!(MUX_PENDING.with(|q| q.borrow().len()), MUX_PENDING_CAP);

        // 超限输出帧:丢新 + 计数 + 标记重同步。
        enqueue_pending(output());
        assert_eq!(
            MUX_PENDING.with(|q| q.borrow().len()),
            MUX_PENDING_CAP,
            "超限输出帧不入队"
        );
        assert!(
            PENDING_DROPPED.load(Ordering::Relaxed) > before,
            "丢弃必须记账"
        );
        assert!(
            MUX_DESYNC_PANES.with(|v| v.borrow().contains(&1)),
            "被丢 pane 必须标记待重同步"
        );

        // 生命周期帧:逐出最老一帧输出腾位,自身保真入队。
        enqueue_pending(MuxToGui::ServerShutdown);
        assert_eq!(MUX_PENDING.with(|q| q.borrow().len()), MUX_PENDING_CAP);
        assert!(
            MUX_PENDING.with(|q| q
                .borrow()
                .back()
                .is_some_and(|m| matches!(m, MuxToGui::ServerShutdown))),
            "元数据帧必须保真入队"
        );

        MUX_PENDING.with(|q| q.borrow_mut().clear());
        MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
    }

    // ---- F11-01/L5:daemon 侧 seq 缺口检测 ----

    /// 状态机:首帧建期望、连续前进、跳跃判缺口、重放帧无条件重锚、
    /// `seq == 0`(legacy daemon)永不判缺口、各 pane 独立。
    #[test]
    fn pane_seq_gap_detector_flags_jumps_and_reanchors_on_replay() {
        MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
        // legacy 帧(seq=0):无 seq 信息,永不判缺口、不建期望。
        assert!(!note_pane_seq(1, 0, false));
        // 首帧只建立期望。
        assert!(!note_pane_seq(1, 4, false));
        // 期望命中 → 前进。
        assert!(!note_pane_seq(1, 5, false));
        // 跳跃 → 缺口(并按 8 重新锚定)。
        assert!(note_pane_seq(1, 8, false), "seq 跳跃必须判缺口");
        assert!(!note_pane_seq(1, 9, false), "缺口后按新帧重锚");
        // 重放帧是重同步边界:任意 seq 都无条件重锚(旧期望不再有意义)。
        assert!(!note_pane_seq(1, 2, true));
        assert!(!note_pane_seq(1, 3, false));
        assert!(note_pane_seq(1, 9, false), "重锚后旧 seq 视为缺口");
        // 重放帧同样不产生缺口判定本身。
        assert!(!note_pane_seq(2, 100, true), "重放帧永不判缺口");
        // 各 pane 独立计数。
        assert!(!note_pane_seq(2, 101, false));
        assert!(note_pane_seq(2, 200, false));
        MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
    }

    /// 缺口必须记账(SEQ_GAPS)并打入 MUX_DESYNC_PANES 待办,由 drain 末尾
    /// 的既有 flush_desync_requests 走 TransferPane-to-self 重放覆盖。
    #[test]
    fn seq_gap_marks_pane_for_desync_resync() {
        MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
        MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
        let before = SEQ_GAPS.load(Ordering::Relaxed);

        assert!(!note_pane_seq(7, 1, false));
        assert!(note_pane_seq(7, 4, false), "1→4 缺口");
        note_seq_gap(7);

        assert!(SEQ_GAPS.load(Ordering::Relaxed) > before, "缺口必须记账");
        assert!(
            MUX_DESYNC_PANES.with(|v| v.borrow().contains(&7)),
            "缺 pane 必须进重同步待办"
        );

        MUX_DESYNC_PANES.with(|v| v.borrow_mut().clear());
        MUX_PANE_SEQ.with(|m| m.borrow_mut().clear());
    }
}
