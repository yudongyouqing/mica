//! Tab and split-pane lifecycle, PTY render forwarder, grid/DPI resizing,
//! IME composition positioning, and tab switching/closing.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;

/// Mirror portable-pty's Windows default: explicit directory, child USERPROFILE,
/// then the process directory. Capture it once for both spawn and metadata.
pub(super) fn effective_initial_cwd(
    cwd: Option<&str>,
    home: Option<&std::ffi::OsStr>,
) -> Option<String> {
    cwd.map(std::path::Path::new)
        .filter(|p| p.is_dir())
        .or_else(|| home.map(std::path::Path::new).filter(|p| p.is_dir()))
        .map(std::path::absolute)
        .unwrap_or_else(std::env::current_dir)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// 字号随 DPI:DWrite 光栅按 96dpi 像素出图,pt×scale 才与屏幕物理一致。
/// reload_dpi 一直这么乘,其余建 router 站点曾全漏(单 150% 屏无
/// WM_DPICHANGED,字体永远 ×1.0)——2026-10-06 统一单源
pub(crate) fn scaled_pt(base_pt: f32) -> f32 {
    (base_pt * DPI_SCALE.with(std::cell::Cell::get)).clamp(6.0, 72.0)
}

/// All layout, input hit testing and grid sizing share the configured padding.
pub(super) fn terminal_area(width: f32, height: f32, strip: f32) -> mica_core::layout::Rect {
    let scale = DPI_SCALE.with(std::cell::Cell::get);
    let (x, y) = CONTENT_PADDING.with(|p| *p.borrow());
    let (x, y) = (x * scale, y * scale);
    mica_core::layout::Rect::new(
        x,
        strip + y,
        (width - 2.0 * x).max(1.0),
        (height - strip - 2.0 * y).max(1.0),
    )
}

pub(super) fn grid_size(area: mica_core::layout::Rect, metrics: &FontMetrics) -> (u16, u16) {
    (
        ((area.w / metrics.cell_width).max(1.0)) as u16,
        ((area.h / metrics.line_height).max(1.0)) as u16,
    )
}

pub(super) fn resize_terminal(terminal: &mut Terminal, area: mica_core::layout::Rect) -> bool {
    let (cols, rows) = grid_size(area, &terminal.metrics);
    // F11-02:mux pane 与 daemon 同界钳制后再落本地网格,消除超宽屏/小字号
    // 下 app 548 列 vs daemon 500 列的永久失配(本地修回在此完成,
    // `mux_bridge::resize_pane` 只负责发送、不触碰 TABS)。
    let (cols, rows) = if terminal.mux_backed {
        mica_mux::gui_proto::clamp_grid(cols, rows)
    } else {
        (cols, rows)
    };
    if (cols, rows) == (terminal.cols, terminal.rows) {
        return false;
    }
    terminal.cols = cols;
    terminal.rows = rows;
    terminal
        .term
        .resize(ScreenSize::new(cols as usize, rows as usize));
    terminal.term.set_cell_metrics(
        terminal.metrics.cell_width.round() as u16,
        terminal.metrics.line_height.round() as u16,
    );
    if terminal.mux_backed {
        mux_bridge::resize_pane(terminal.pane_id, cols, rows);
    } else {
        let _ = terminal.session.resize(cols, rows);
    }
    terminal.force_full = true;
    terminal.content_gen = terminal.content_gen.wrapping_add(1);
    true
}

/// Height of the slim multi-pane header strip (#195 trimmed / #210).
/// Strictly hidden (`0.0`) for single-pane tabs and zoomed panes.
pub(super) fn pane_header_height(pane_count: usize, zoomed: bool) -> f32 {
    if pane_count > 1 && !zoomed {
        (22.0 * DPI_SCALE.with(std::cell::Cell::get))
            .round()
            .max(18.0)
    } else {
        0.0
    }
}

/// Inset a split pane's terminal content rect below its 22px header strip when active.
pub(super) fn pane_content_rect(
    raw: mica_core::layout::Rect,
    header_h: f32,
) -> mica_core::layout::Rect {
    if header_h <= 0.0 || raw.h <= header_h + 1.0 {
        raw
    } else {
        mica_core::layout::Rect::new(raw.x, raw.y + header_h, raw.w, (raw.h - header_h).max(1.0))
    }
}

/// Resize every tab using its own layout, including inactive split panes.
pub(super) fn resize_all_grids(width: f32, height: f32) -> bool {
    let area = terminal_area(width, height, strip_h());
    TABS.with(|tabs| {
        let mut changed = false;
        for tab in tabs.borrow_mut().iter_mut() {
            let header_h = pane_header_height(tab.panes.len(), tab.layout.is_zoomed());
            let rects = tab.layout.effective_rects(area);
            for pane in &mut tab.panes {
                if let Some((_, rect)) = rects.iter().find(|(id, _)| *id == pane.id) {
                    changed |=
                        resize_terminal(&mut pane.terminal, pane_content_rect(*rect, header_h));
                }
            }
        }
        changed
    })
}

/// pty → 渲染转发线程(T7,app 所有;pty.rs 零 GUI 纪律:core 不碰 win32)。
/// 泊在 `PtyReader::recv_event` 上独占消费 reader 通道(单消费者,顺序天然
/// 保序):数据到达先落共享缓冲,再向窗口 Post WM_APP_RENDER。
pub(super) fn spawn_render_forwarder(
    reader: PtyReader,
    backlog: Arc<PtyBacklog>,
    _pane_id: u64,
    epoch: u64,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("pty-forwarder".into())
        .spawn(move || {
            // 阻塞等下一块 PTY 输出,空闲标签零 200ms 空轮询;通道断开或换代立即退场
            while let Some(chunk) = reader.recv_block() {
                if backlog.push(epoch, &chunk).is_err() {
                    return; // 关闭或换代:本线程退场
                }
            }
        })
        .expect("spawn pty forwarder")
}

/// 轮询各 pane 子进程退出(M5b/T3):首次探得退出记 code。返回是否有新
/// 退出(调用方触发重绘)。EOF 后读线程自然静默,1s 轮询补上"退出"事实。
pub(super) fn poll_exits() -> bool {
    let mut changed = false;
    TABS.with(|tabs| {
        for tab in tabs.borrow_mut().iter_mut() {
            for pane in tab.panes.iter_mut() {
                let t = &mut pane.terminal;
                if t.exited.is_none()
                    && let Ok(Some(st)) = t.session.try_wait()
                {
                    t.exited = Some(st.exit_code());
                    events::publish(events::WatchEvent::PaneExited {
                        pane_id: pane.id,
                        exit_code: st.exit_code(),
                    });
                    changed = true;
                }
            }
        }
    });
    changed
}

/// 重开活跃 pane(M5b/T3):同 shell 新 pty,复用 pane 槽/id/图集/网格;
/// surface 换新(旧画面属旧会话,重开即干净起步),退出态清零。
/// 会话族(permit/写队列/回收)全走 `lifecycle::restart_session_fields`
/// 共享流——失败 pane 留 Stopped 态可重试,渲染侧接线只属本窗。
pub(super) fn restart_active_pane() -> bool {
    let Some((cols, rows)) = TABS.with(|tabs| {
        tabs.borrow_mut()
            .get_mut(ACTIVE.get())
            .and_then(|tab| tab.active_pane())
            .map(|t| (t.cols, t.rows))
    }) else {
        return false;
    };
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        let Some(pid) = tab.active_pane_id() else {
            return;
        };
        let Some(pane) = tab.pane_by_id(pid) else {
            return;
        };
        let t = &mut pane.terminal;
        let restarted = lifecycle::restart_session_fields_with_options(
            &mut t.session,
            &mut t.session_permit,
            &mut t.writeq,
            &mut t.input_stage,
            &t.pty_buf,
            &t.shell,
            t.pane_id,
            t.initial_cwd.as_deref(),
            &t.extra_env,
            cols,
            rows,
            &mut t.exited,
        );
        let Ok((reader, new_gen)) = restarted else {
            eprintln!("[restart] {:?}", restarted.err().unwrap());
            return;
        };
        let mut term = Surface::new_with_scrollback(
            ScreenSize::new(cols as usize, rows as usize),
            SCROLLBACK_LIMIT.with(std::cell::Cell::get),
        );
        term.set_cell_metrics(
            t.metrics.cell_width.round() as u16,
            t.metrics.line_height.round() as u16,
        );
        term.set_palette(&t.palette);
        term.set_clipboard_provider(Arc::new(|| clipboard::get_text().unwrap_or_default()));
        t.term = term;
        t.row_insts.clear();
        t.force_full = true;
        t.session_gen = new_gen;
        let pty_buf = Arc::clone(&t.pty_buf);
        if let Some(slot) = SHARED_HWND.with(|s| s.borrow().clone()) {
            let _ = &slot;
            spawn_render_forwarder(reader, pty_buf, pid, new_gen);
        }
    });
    true
}

/// DPI 变更(M5b/T4):更新缩放系数,全部 pane 按新有效字号重建
/// router/度量/网格(热重载同机制);配置 pt 不动(可逆)。
pub(super) unsafe fn reload_dpi(hwnd: HWND, dpi: u32) {
    let scale = dpi as f32 / 96.0;
    if (DPI_SCALE.with(std::cell::Cell::get) - scale).abs() < f32::EPSILON {
        return;
    }
    DPI_SCALE.with(|d| d.set(scale));
    let (families, base_pt) = TAB_SEED.with(|s| s.borrow().clone());
    let families: Vec<&str> = if families.is_empty() {
        DEFAULT_FAMILIES.to_vec()
    } else {
        families.iter().map(String::as_str).collect()
    };
    let size_pt = scaled_pt(base_pt);
    let pane_count: usize = TABS.with(|tabs| tabs.borrow().iter().map(|tab| tab.panes.len()).sum());
    let mut routers = Vec::with_capacity(pane_count.max(1));
    for _ in 0..pane_count.max(1) {
        let Ok(router) = DwriteRouter::new(size_pt, &families) else {
            eprintln!("[dpi] 字体链重建失败,保持旧缩放观感");
            return;
        };
        routers.push(router);
    }
    let metrics = routers[0].metrics();
    let mut routers = routers.into_iter();
    let mut rect = RECT::default();
    GetClientRect(hwnd, &mut rect).expect("GetClientRect");
    eprintln!("[dpi] {dpi} (x{scale:.2}) → pt {base_pt}→{size_pt}");
    TABS.with(|tabs| {
        for tab in tabs.borrow_mut().iter_mut() {
            for pane in tab.panes.iter_mut() {
                let t = &mut pane.terminal;
                if let Some(router) = routers.next() {
                    t.router = router;
                }
                t.strip_router = None;
                t.metrics = metrics;
                t.term.set_cell_metrics(
                    metrics.cell_width.round() as u16,
                    metrics.line_height.round() as u16,
                );
                t.force_full = true;
            }
        }
    });
    resize_all_grids(rect.right.max(1) as f32, rect.bottom.max(1) as f32);
}

/// IME 组合窗/候选窗定位(M5b/T5):跟随焦点 pane 的终端光标格。
/// 坐标链:pane 原点 + 光标格(客户区)→ ClientToScreen → ImmSet*。
pub(super) fn position_ime(hwnd: HWND) {
    let Some((cx, cy)) = TABS.with(|tabs| {
        let guard = tabs.borrow();
        let tab = guard.get(ACTIVE.get())?;
        let pid = tab.active_pane_id()?;
        let t = tab.active_pane_ref()?;
        let rect = active_pane_rects()
            .into_iter()
            .find(|(id, _)| *id == pid)
            .map(|(_, r)| r)?;
        let grid = t.term.grid();
        let col = grid.cursor.point.column.0 as f32;
        let line = grid.cursor.point.line.0.max(0) as f32;
        Some((
            rect.x + (col + 0.5) * t.metrics.cell_width,
            rect.y + (line + 1.0) * t.metrics.line_height, // 候选框排在光标行下缘
        ))
    }) else {
        return;
    };
    // SAFETY: 坐标换算与 IMM 上下文,输出/句柄本侧承接
    unsafe {
        let mut pt = windows::Win32::Foundation::POINT {
            x: cx as i32,
            y: cy as i32,
        };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
        let himc = windows::Win32::UI::Input::Ime::ImmGetContext(hwnd);
        if himc.is_invalid() {
            return;
        }
        let comp = windows::Win32::UI::Input::Ime::COMPOSITIONFORM {
            dwStyle: windows::Win32::UI::Input::Ime::CFS_POINT,
            ptCurrentPos: pt,
            rcArea: RECT::default(),
        };
        let _ = windows::Win32::UI::Input::Ime::ImmSetCompositionWindow(himc, &comp);
        let cand = windows::Win32::UI::Input::Ime::CANDIDATEFORM {
            dwIndex: 0,
            dwStyle: windows::Win32::UI::Input::Ime::CFS_EXCLUDE,
            ptCurrentPos: pt,
            rcArea: RECT {
                left: pt.x,
                top: pt.y,
                right: pt.x,
                bottom: pt.y,
            },
        };
        let _ = windows::Win32::UI::Input::Ime::ImmSetCandidateWindow(himc, &cand);
        let _ = windows::Win32::UI::Input::Ime::ImmReleaseContext(hwnd, himc);
    }
}

/// 活跃标签的 pane 原始矩形表(含 22px 多 pane 顶条区域,用于点击顶条切换焦点)。
pub(super) fn active_pane_raw_rects() -> Vec<(u64, mica_core::layout::Rect)> {
    let (aw, ah) = GPU
        .with(|g| {
            g.borrow()
                .as_ref()
                .map(|gpu| (gpu.config.width as f32, gpu.config.height as f32))
        })
        .unwrap_or((1.0, 1.0));
    let area = terminal_area(aw, ah, strip_h());
    TABS.with(|tabs| {
        tabs.borrow()
            .get(ACTIVE.get())
            .map(|tab| tab.layout.effective_rects(area))
            .unwrap_or_default()
    })
}

/// 活跃标签的 pane 内容矩形表(鼠标路由与 draw_frame 同源几何,多 pane 时自动扣掉 22px 顶条)。
pub(super) fn active_pane_rects() -> Vec<(u64, mica_core::layout::Rect)> {
    let (aw, ah) = GPU
        .with(|g| {
            g.borrow()
                .as_ref()
                .map(|gpu| (gpu.config.width as f32, gpu.config.height as f32))
        })
        .unwrap_or((1.0, 1.0));
    let area = terminal_area(aw, ah, strip_h());
    TABS.with(|tabs| {
        tabs.borrow()
            .get(ACTIVE.get())
            .map(|tab| {
                let header_h = pane_header_height(tab.panes.len(), tab.layout.is_zoomed());
                tab.layout
                    .effective_rects(area)
                    .into_iter()
                    .map(|(id, r)| (id, pane_content_rect(r, header_h)))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// 命中活跃标签的分屏分割线热区(Zoom 状态无分割线)。
pub(super) fn active_divider_hit(px: i32, py: i32) -> Option<mica_core::layout::DividerHit> {
    let (aw, ah) = GPU
        .with(|g| {
            g.borrow()
                .as_ref()
                .map(|gpu| (gpu.config.width as f32, gpu.config.height as f32))
        })
        .unwrap_or((1.0, 1.0));
    let area = terminal_area(aw, ah, strip_h());
    let hit_thickness = (8.0 * DPI_SCALE.with(std::cell::Cell::get))
        .round()
        .max(6.0);
    let (x, y) = (px as f32, py as f32);
    TABS.with(|tabs| {
        let guard = tabs.borrow();
        let tab = guard.get(ACTIVE.get())?;
        tab.layout
            .effective_dividers_with_paths(area, hit_thickness)
            .into_iter()
            .find(|d| {
                x >= d.hit_rect.x
                    && x < d.hit_rect.x + d.hit_rect.w
                    && y >= d.hit_rect.y
                    && y < d.hit_rect.y + d.hit_rect.h
            })
    })
}

/// 仅重算活跃标签内各可见 pane 的网格与 PTY 尺寸(Zoom 切换 / 分割线拖拽松手用)。
pub(super) fn resize_active_tab_grids() -> bool {
    let (aw, ah) = GPU
        .with(|g| {
            g.borrow()
                .as_ref()
                .map(|gpu| (gpu.config.width as f32, gpu.config.height as f32))
        })
        .unwrap_or((1.0, 1.0));
    let area = terminal_area(aw, ah, strip_h());
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        let header_h = pane_header_height(tab.panes.len(), tab.layout.is_zoomed());
        let rects = tab.layout.effective_rects(area);
        let mut changed = false;
        for pane in &mut tab.panes {
            if let Some((_, rect)) = rects.iter().find(|(id, _)| *id == pane.id) {
                changed |= resize_terminal(&mut pane.terminal, pane_content_rect(*rect, header_h));
            }
            pane.terminal.force_full = true;
        }
        changed
    })
}

/// #190 切换当前焦点 pane 的 Zoom 最大化/还原状态。
pub(super) fn toggle_pane_zoom() -> bool {
    let changed = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        let Some(pid) = tab.active_pane_id() else {
            return false;
        };
        tab.layout.toggle_zoom(pid)
    });
    if changed {
        resize_active_tab_grids();
        draw_frame();
    }
    changed
}

/// #191 按方向调整当前焦点 pane 所在分屏边界。
pub(super) fn resize_active_pane(dir: mica_core::layout::ResizeDir, delta: f32) -> bool {
    let changed = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        let Some(pid) = tab.active_pane_id() else {
            return false;
        };
        tab.layout.resize_in_dir(pid, dir, delta)
    });
    if changed {
        resize_active_tab_grids();
        draw_frame();
    }
    changed
}

/// #191 一键均分当前标签全部分屏比例。
pub(super) fn equalize_active_splits() -> bool {
    let changed = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        tab.layout.equalize()
    });
    if changed {
        resize_active_tab_grids();
        draw_frame();
    }
    changed
}

/// #191 将当前焦点 pane 与先序下一个 pane 互换布局位置(保留活 PTY 与 pane_id)。
pub(super) fn swap_active_pane_next() -> bool {
    let changed = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        let Some(pid) = tab.active_pane_id() else {
            return false;
        };
        let Some(next) = tab.layout.next_pane(pid) else {
            return false;
        };
        tab.layout.swap_panes(pid, next)
    });
    if changed {
        resize_active_tab_grids();
        draw_frame();
    }
    changed
}

/// #191 将当前焦点 pane 拆出为紧邻的独立新标签(零 PTY 重建,pane_id 保持不变)。
pub(super) fn break_active_pane_to_tab() -> Option<(u64, usize)> {
    let broken = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let active_idx = ACTIVE.get();
        let tab = guard.get_mut(active_idx)?;
        if tab.panes.len() <= 1 {
            return None;
        }
        let pid = tab.active_pane_id()?;
        if !tab.layout.remove(pid) {
            return None;
        }
        let pos = tab.panes.iter().position(|p| p.id == pid)?;
        let mut pane = tab.panes.remove(pos);
        tab.focused = tab.focused.min(tab.panes.len().saturating_sub(1));
        tab.prune_broadcast_after_close();
        for p in tab.panes.iter_mut() {
            p.terminal.force_full = true;
        }
        pane.terminal.force_full = true;
        let title = pretty_title(&pane.terminal.observed_title);
        let new_tab = TabState {
            title: if title.is_empty() {
                "Mica".into()
            } else {
                title
            },
            color: None,
            dirty: true,
            layout: mica_core::layout::TabLayout::leaf(pane.id),
            panes: vec![pane],
            focused: 0,
            broadcast: mica_core::broadcast::BroadcastState::default(),
        };
        let new_idx = active_idx + 1;
        guard.insert(new_idx, new_tab);
        TAB_COUNT.with(|c| c.set(guard.len()));
        Some((pid, new_idx))
    })?;
    switch_tab(broken.1);
    resize_active_tab_grids();
    draw_frame();
    Some(broken)
}

// ── L13(F5-11):GUI 显式焦点上报 ─────────────────────────────────────
// daemon 把 `GuiToMux::ClearAttention` 当唯一真实焦点信号(F5-11:
// set_focused_pane + 非 sticky badge 清理),但 GUI 侧
// window_ipc::clear_attention 只在"聚焦 pane 带非 sticky attention
// badge"时才转发(badge 条件门)——大多数聚焦事件到不了 daemon,
// `PaneInfo.is_focused/is_active` 长期停在陈旧 pane 上。本节在 pane/
// 标签焦点转移点上对 mux_backed 活跃 pane **无条件**补发焦点信号,
// 与 badge 状态解耦。去抖:记住上次已上报的 pane,同一 pane 连续聚焦
// 不重发;焦点离开 mux pane(本地 pty/无标签)即复位哨兵,回切同 pane
// 时重报(中间 daemon 的焦点指针可能已被改写)。
// 已接线(tabs.rs 焦点转移点):switch_tab / focus_neighbor /
// jump_next_attention / close_pane_action / close_tab / install_tab /
// split_pane_install(input.rs 的转移全部委托上述函数,无需改动)。
// app.rs 的鼠标点击聚焦与 WM_ACTIVATE 窗口聚焦、window_ipc.rs 的 badge
// 条件门属其他代理禁区文件,本轮未接线——这些路径仍走原 badge 门,
// 接入时直接调用 [`report_active_pane_focus`] 即可。
thread_local! {
    /// 上次已上报给 daemon 的焦点 pane(u64::MAX = 未上报/已复位;
    /// pane id 自 1 递增,永不与之相撞)。
    static FOCUS_REPORTED_PANE: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// 去抖判定(纯函数,单测锚):Some(pane_id) = 本轮应对该 pane 上报。
fn focus_report_pending(last_reported: u64, active_mux_pane: Option<u64>) -> Option<u64> {
    match active_mux_pane {
        Some(id) if id != last_reported => Some(id),
        _ => None,
    }
}

/// 把当前活跃 mux pane 的焦点上报给 daemon(无条件,与 badge 状态解耦,
/// 见上方 L13 说明)。控制通道饱和/断开时本帧按 mux_bridge::send_ctrl
/// 既有语义丢弃并计数(最终一致),不在此重试——下一次焦点转移会再走
/// 本函数。
pub(super) fn report_active_pane_focus() {
    let active_mux_pane = TABS.with(|tabs| {
        tabs.borrow()
            .get(ACTIVE.get())
            .and_then(|tab| tab.active_pane_ref())
            .filter(|t| t.mux_backed)
            .map(|t| t.pane_id)
    });
    let pending =
        FOCUS_REPORTED_PANE.with(|last| focus_report_pending(last.get(), active_mux_pane));
    match pending {
        Some(pane_id) => {
            FOCUS_REPORTED_PANE.with(|last| last.set(pane_id));
            mux_bridge::clear_attention(pane_id);
        }
        // 焦点离开 mux pane(本地 pty/无标签):复位哨兵,回切同 pane 重报
        None if active_mux_pane.is_none() => {
            FOCUS_REPORTED_PANE.with(|last| last.set(u64::MAX));
        }
        None => {}
    }
}

/// 焦点 pane 在布局树里的最近邻(方向几何:候选中心与当前中心的方向向量
/// 点积最大且分量同向)——Alt+方向跳焦点(spec §6)。
pub(super) fn focus_neighbor(dir: Key) {
    let sh = strip_h();
    let mut unzoomed = false;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        let Some(cur_id) = tab.active_pane_id() else {
            return;
        };
        if tab.layout.unzoom() {
            unzoomed = true;
        }
        let (aw, ah) = GPU
            .with(|g| {
                g.borrow()
                    .as_ref()
                    .map(|gpu| (gpu.config.width as f32, gpu.config.height as f32))
            })
            .unwrap_or((1.0, 1.0));
        let area = terminal_area(aw, ah, sh);
        let rects = tab.layout.effective_rects(area);
        let Some((_, cur)) = rects.iter().find(|(id, _)| *id == cur_id) else {
            return;
        };
        let cur_c = (cur.x + cur.w / 2.0, cur.y + cur.h / 2.0);
        let (dx, dy) = match dir {
            Key::Left => (-1.0, 0.0),
            Key::Right => (1.0, 0.0),
            Key::Up => (0.0, -1.0),
            Key::Down => (0.0, 1.0),
            _ => return,
        };
        let mut best: Option<(f32, usize)> = None;
        for (i, (id, r)) in rects.iter().enumerate() {
            if *id == cur_id {
                continue;
            }
            let c = (r.x + r.w / 2.0, r.y + r.h / 2.0);
            let (vx, vy) = (c.0 - cur_c.0, c.1 - cur_c.1);
            if dx * vx + dy * vy <= 0.0 {
                continue;
            }
            let dist_sq = vx * vx + vy * vy;
            if best.is_none_or(|(b, _)| dist_sq < b) {
                best = Some((dist_sq, i));
            }
        }
        if let Some((_, i)) = best
            && let Some(pane_pos) = tab.panes.iter().position(|p| p.id == rects[i].0)
        {
            tab.focused = pane_pos;
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
        }
    });
    if unzoomed {
        resize_active_tab_grids();
    }
    window_ipc::clear_active_attention();
    report_active_pane_focus();
    draw_frame();
}

/// 跨标签轮跳到下一个处于 `BadgeState::Attention` 的 pane (`Ctrl+Shift+U`, #195/#210)。
pub(super) fn jump_next_attention() -> bool {
    let target: Option<(usize, usize)> = TABS.with(|tabs| {
        let guard = tabs.borrow();
        let mut flat: Vec<(usize, usize, bool)> = Vec::new();
        let cur_tab = ACTIVE.get();
        let mut cur_pos = None;
        for (ti, tab) in guard.iter().enumerate() {
            for (pi, pane) in tab.panes.iter().enumerate() {
                if ti == cur_tab && pi == tab.focused {
                    cur_pos = Some(flat.len());
                }
                let is_attn = pane
                    .terminal
                    .badge
                    .as_ref()
                    .is_some_and(|b| b.state == mica_core::ipc::BadgeState::Attention);
                flat.push((ti, pi, is_attn));
            }
        }
        if flat.is_empty() {
            return None;
        }
        let start = cur_pos.map_or(0, |p| (p + 1) % flat.len());
        for offset in 0..flat.len() {
            let (ti, pi, is_attn) = flat[(start + offset) % flat.len()];
            if is_attn {
                return Some((ti, pi));
            }
        }
        None
    });
    let Some((tab_idx, pane_pos)) = target else {
        return false;
    };
    if tab_idx != ACTIVE.get() {
        switch_tab(tab_idx);
    }
    TABS.with(|tabs| {
        if let Some(tab) = tabs.borrow_mut().get_mut(tab_idx)
            && pane_pos < tab.panes.len()
        {
            tab.focused = pane_pos;
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
        }
    });
    window_ipc::clear_active_attention();
    report_active_pane_focus();
    draw_frame();
    true
}

/// 开关当前标签多窗格同步广播输入(`Ctrl+Alt+B`, #193)。
pub(super) fn toggle_broadcast_input() {
    let changed = TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return false;
        };
        tab.broadcast.toggle();
        for p in tab.panes.iter_mut() {
            p.terminal.force_full = true;
        }
        true
    });
    if changed {
        draw_frame();
    }
}

/// 关闭焦点 pane:树塌缩 + pty Drop;最后一个 pane = 关标签。
pub(super) fn close_pane_action() {
    let mut close_tab_idx: Option<usize> = None;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        let Some(pid) = tab.active_pane_id() else {
            return;
        };
        if tab.panes.len() == 1 {
            close_tab_idx = Some(ACTIVE.get()); // 末 pane = 关标签
            return;
        }
        let removed = tab.layout.remove(pid);
        if !removed {
            return;
        }
        if let Some(pos) = tab.panes.iter().position(|p| p.id == pid) {
            let removed = tab.panes.remove(pos);
            GPU.with(|g| {
                if let Some(gpu) = g.borrow_mut().as_mut() {
                    gpu.renderer.release_pane_images(removed.id);
                }
            });
            lifecycle::close_terminal(removed.terminal);
        }
        tab.focused = tab.focused.min(tab.panes.len() - 1);
        tab.prune_broadcast_after_close();
        for p in tab.panes.iter_mut() {
            p.terminal.force_full = true;
        }
    });
    if let Some(idx) = close_tab_idx {
        close_tab(idx);
    } else {
        window_ipc::clear_active_attention();
        report_active_pane_focus();
        draw_frame();
    }
}

/// 活跃标签分屏:布局 split + 新 pane(独立 pty/forwarder,WPARAM=pane id)。
/// F10-02:create 失败的错误经 [`split_pane_install`] 返回值带出 TABS 写
/// 借用域,`warn_box`(模态 MessageBoxW)只在借用释放后弹——borrow_mut
/// 存活期间弹模态框,模态循环会派发本线程全部消息(WM_APP_RENDER/
/// WM_TIMER 3 退出轮询等,后者无条件武装)→ `RefCell` 双借 panic →
/// 穿过 wndproc `extern "system"` 边界即 abort,全部标签随进程丢失。
/// 与 start_tab_with_shell 的段外写法(input.rs:1087-1093 同款)对齐。
pub(super) unsafe fn split_pane(hwnd: HWND, dir: mica_core::layout::SplitDir) {
    let spawn_err = split_pane_install(hwnd, dir, |hwnd| create_pane(*hwnd, &launch_command(None)));
    if let Some(e) = spawn_err {
        warn_box(&e);
    }
}

/// 分屏装配内核(可测):TABS 写借用域内只装配 pane,`spawn` 失败的
/// 错误字符串经返回值带出(None = 无活跃标签/成功),**借用域内零弹窗**。
/// `spawn` 闭包注入使回归测试无需真 ConPTY。返回 Some(e) 时布局未动、
/// 无半装 pane(与 split_pane_with_options 的失败语义一致)。
unsafe fn split_pane_install(
    hwnd: HWND,
    dir: mica_core::layout::SplitDir,
    spawn: impl FnOnce(&HWND) -> Result<(PaneState, Option<PtyReader>), String>,
) -> Option<String> {
    let slot = SHARED_HWND.with(|s| s.borrow().clone())?;
    let mut spawn_err: Option<String> = None;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        let Some(tab) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        let Some(target) = tab.active_pane_id() else {
            return;
        };
        let (pane, reader) = match spawn(&hwnd) {
            Ok(pair) => pair,
            Err(e) => {
                // F10-02:只记录,借用域外统一弹窗
                spawn_err = Some(e);
                return;
            }
        };
        let pane_id = pane.id;
        let pty_buf = Arc::clone(&pane.terminal.pty_buf);
        let fwd_epoch = pane.terminal.session_gen;
        tab.layout.split(target, dir, pane_id);
        window_ipc::pane_created(hwnd, ACTIVE.get(), &pane);
        tab.panes.push(pane);
        tab.focused = tab.panes.len() - 1; // 新 pane 焦点(WT 语义)
        for p in tab.panes.iter_mut() {
            p.terminal.force_full = true;
        }
        let _ = &slot;
        if let Some(reader) = reader {
            spawn_render_forwarder(reader, pty_buf, pane_id, fwd_epoch);
        }
    });
    // L13:分屏即聚焦新 pane(WT 语义);spawn 失败/无活跃标签时活跃
    // pane 未变,由去抖兜底为 no-op
    report_active_pane_focus();
    spawn_err
}

/// IPC `split`(L2 控制面):在 `--target` pane(缺省 = 目标窗口活跃
/// 标签的焦点 pane)旁分出新 pane。严格复用 pane 创建管线——pane_id
/// 预分配、`MICA_PANE_ID` 注入、`--env`/`--cwd`/`--command`、
/// `pane_created` 事件、新 pane 聚焦(WT 语义);显式 `--cwd` 无效直接
/// `bad_target`(与 new-tab 同语义,不静默回退)。解析锚 pane 与装 pane
/// 同持一把 TABS 写借用(apply 在 UI 线程消息处理内,无重入;与键盘
/// split_pane 同构),spawn 失败不触碰布局,无半装 pane。
pub(super) unsafe fn split_pane_with_options(
    hwnd: HWND,
    req: &IpcRequest,
) -> Result<mica_core::ipc::PaneInfo, IpcError> {
    use mica_core::ipc::SplitDirection;
    if let Some(cwd) = &req.cwd
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(IpcError::BadTarget);
    }
    let dir = match req.direction.unwrap_or(SplitDirection::Right) {
        SplitDirection::Right => mica_core::layout::SplitDir::Horizontal,
        SplitDirection::Down => mica_core::layout::SplitDir::Vertical,
    };
    let mut outcome: Result<(), IpcError> = Ok(());
    let mut built: Option<(usize, u64)> = None;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        // 解析锚 pane(与 target_position 同规则:pane_id 优先,缺省目标
        // 标签的焦点 pane)
        let anchor = if let Some(id) = req.pane_id {
            guard.iter().enumerate().find_map(|(i, tab)| {
                tab.panes
                    .iter()
                    .position(|p| p.id == id)
                    .map(|pos| (i, pos, id))
            })
        } else {
            let index = match req.tab {
                Some(n) if n >= 0 => n as usize,
                _ => ACTIVE.get(),
            };
            guard.get(index).and_then(|tab| {
                tab.panes
                    .get(tab.focused)
                    .map(|p| (index, tab.focused, p.id))
            })
        };
        let Some((tab_index, pane_pos, anchor_id)) = anchor else {
            outcome = Err(IpcError::BadTarget);
            return;
        };
        let Some(tab) = guard.get_mut(tab_index) else {
            outcome = Err(IpcError::BadTarget);
            return;
        };
        let shell = req.command.clone().unwrap_or_else(|| launch_command(None));
        // cwd:显式优先,否则继承锚 pane 当前目录(OSC 7 语义同 new-tab)
        let cwd = req.cwd.clone().or_else(|| {
            tab.panes.get(pane_pos).and_then(|p| {
                p.terminal
                    .term
                    .cwd()
                    .map(str::to_owned)
                    .or_else(|| p.terminal.initial_cwd.clone())
            })
        });
        if !lifecycle::spawn_capacity_ok() {
            outcome = Err(IpcError::Degraded);
            return;
        }
        let (pane, reader) =
            match create_pane_with_options(hwnd, &shell, None, cwd.as_deref(), req.env.as_ref()) {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("ipc spawn: {e}");
                    outcome = Err(IpcError::SpawnFailed);
                    return;
                }
            };
        let pane_id = pane.id;
        let pty_buf = Arc::clone(&pane.terminal.pty_buf);
        let fwd_epoch = pane.terminal.session_gen;
        tab.layout.split(anchor_id, dir, pane_id);
        window_ipc::pane_created(hwnd, tab_index, &pane);
        tab.panes.push(pane);
        tab.focused = tab.panes.len() - 1; // 新 pane 焦点(WT 语义)
        for p in tab.panes.iter_mut() {
            p.terminal.force_full = true;
        }
        if let Some(reader) = reader {
            spawn_render_forwarder(reader, pty_buf, pane_id, fwd_epoch);
        }
        built = Some((tab_index, pane_id));
    });
    outcome?;
    let (tab_index, pane_id) = built.expect("outcome Ok 时新 pane 必已装上");
    // 目标在非活跃标签:切过去让新 pane 可见(与 focus 的聚焦语义对齐)
    if tab_index != ACTIVE.get() {
        switch_tab(tab_index);
    }
    TABS.with(|tabs| {
        let tabs = tabs.borrow();
        let tab = &tabs[tab_index];
        let pos = tab
            .panes
            .iter()
            .rposition(|p| p.id == pane_id)
            .expect("刚装的 pane 在位");
        Ok(window_ipc::pane_info(
            hwnd,
            tab_index,
            tab,
            &tab.panes[pos],
            false,
        ))
    })
}

pub(super) unsafe fn create_pane(
    hwnd: HWND,
    shell_command: &str,
) -> Result<(PaneState, Option<PtyReader>), String> {
    create_pane_with_size(hwnd, shell_command, None, None)
}

/// T9:font_size 覆盖 seed 字号(Some 时),其余同 [`create_pane`]。
/// cwd(OSC 7 继承,2026-10-07):Some = 新 pane 在此目录起 shell
pub(super) unsafe fn create_pane_with_size(
    hwnd: HWND,
    shell_command: &str,
    font_size: Option<f32>,
    cwd: Option<&str>,
) -> Result<(PaneState, Option<PtyReader>), String> {
    create_pane_with_options(hwnd, shell_command, font_size, cwd, None)
}

pub(super) unsafe fn create_pane_with_options(
    hwnd: HWND,
    shell_command: &str,
    font_size: Option<f32>,
    cwd: Option<&str>,
    extra_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<(PaneState, Option<PtyReader>), String> {
    if mux_bridge::is_attached() {
        let pane = mux_bridge::create_mux_pane(hwnd, shell_command, font_size, cwd, extra_env)?;
        return Ok((pane, None));
    }
    let (families, size_pt) = TAB_SEED.with(|s| s.borrow().clone());
    let size_pt = font_size
        .filter(|s| (6.0..=72.0).contains(s))
        .unwrap_or(size_pt);
    let size_pt = scaled_pt(size_pt);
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
    GetClientRect(hwnd, &mut rect).expect("GetClientRect");
    let area = terminal_area(
        rect.right.max(1) as f32,
        rect.bottom.max(1) as f32,
        strip_h(),
    );
    let (cols, rows) = grid_size(area, &metrics);
    // T5:新 pane 用配置的 scrollback-limit(热重载后跟随当前值)。
    let mut term = Surface::new_with_scrollback(
        ScreenSize::new(cols as usize, rows as usize),
        SCROLLBACK_LIMIT.with(std::cell::Cell::get),
    );
    term.set_cell_metrics(
        metrics.cell_width.round() as u16,
        metrics.line_height.round() as u16,
    );
    term.set_palette(&palette);
    term.set_clipboard_provider(std::sync::Arc::new(|| {
        clipboard::get_text().unwrap_or_default()
    }));
    let pane_id = window_ipc::next_pane_id();
    let extra_env = extra_env.cloned().unwrap_or_default();
    let mut cmd = mica_core::pty::command_from_str(shell_command);
    for (key, value) in &extra_env {
        if !key.eq_ignore_ascii_case("MICA_PANE_ID") {
            cmd.env(key, value);
        }
    }
    cmd.env("MICA_PANE_ID", pane_id.to_string());
    let initial_cwd = effective_initial_cwd(cwd, cmd.get_env("USERPROFILE"));
    if let Some(dir) = &initial_cwd {
        cmd.cwd(std::path::PathBuf::from(dir));
    }
    if !lifecycle::spawn_capacity_ok() {
        return Err("会话回收通道故障(通道满/断),暂不能开新标签——关闭部分标签后自动恢复".into());
    }
    let session_permit =
        lifecycle::acquire_session().ok_or("并发会话已达上限(16)——关闭部分标签/窗口后重试")?;
    let probe = orphan::before_spawn();
    let (session, reader) = PtySession::spawn(cmd, cols, rows)
        .map_err(|e| format!("无法启动 shell({shell_command}):{e}"))?;
    if let Some(pid) = session.child_pid() {
        // T2:after 快照差分 + 注册表落盘在 orphan-worker,UI 线程只入队。
        orphan::track_session_since_async(probe, pid);
    }
    let slot = SHARED_HWND.with(|s| s.borrow().clone());
    let pty_buf = PtyBacklog::new(
        pane_id,
        pty_bridge::PANE_BUDGET_BYTES,
        Arc::new(pty_bridge::WindowWake {
            slot: slot.clone().unwrap_or_else(|| Arc::new(Mutex::new(None))),
            msg: WM_APP_RENDER,
        }),
    );
    let writeq = WriteQueue::new();
    let writer = session.writer_handle();
    {
        let wq = Arc::clone(&writeq);
        std::thread::Builder::new()
            .name("pty-writer".into())
            .spawn(move || pty_bridge::writer_loop(wq, Arc::new(pty_bridge::SessionSink(writer))))
            .expect("spawn pty writer");
    }

    let terminal = Terminal {
        term,
        pane_id,
        mux_backed: false,
        domain_id: "local".to_string(),
        domain_kind: mica_mux::protocol::MicaDomainKind::Local,
        initial_cwd: initial_cwd.clone(),
        extra_env,
        badge: None,
        mux_progress: None,
        observed_cwd: initial_cwd,
        observed_prompt: (mica_core::ipc::PromptState::Unknown, None),
        observed_title: shell_command.to_string(),
        output_pending: false,
        session,
        session_permit: Some(session_permit),
        pty_buf: Arc::clone(&pty_buf),
        writeq: Arc::clone(&writeq),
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
        shell: shell_command.to_string(),
        exited: None,
        strip_router: None,
        last_atlas_ver: 0,
    };
    Ok((
        PaneState {
            id: pane_id,
            terminal,
        },
        Some(reader),
    ))
}

/// 建标签并接入渲染链(T7):create_pane 包成 Tab → 入池 → forwarder → 置为活跃。
pub(super) unsafe fn start_tab(hwnd: HWND) {
    let cwd = active_reported_cwd();
    start_tab_with_profile(hwnd, None, cwd.as_deref());
}

pub(super) fn active_reported_cwd() -> Option<String> {
    TABS.with(|tabs| {
        tabs.borrow()
            .get(ACTIVE.get())
            .and_then(|tab| tab.active_pane_ref())
            .and_then(|t| t.term.cwd().map(str::to_owned))
    })
}

/// Build a GUI tab with the default shell or a startup profile.
pub(super) unsafe fn start_tab_with_profile(
    hwnd: HWND,
    profile: Option<&str>,
    cwd: Option<&str>,
) -> bool {
    let profiles = mica_core::profile::cached_profiles();
    let picked = profile.and_then(|name| {
        let p = profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .cloned();
        if p.is_none() {
            eprintln!("ipc/CLI: 未知 profile `{name}`,回落 PowerShell");
        }
        p
    });
    let shell = launch_command(picked.as_ref());
    let title = picked
        .as_ref()
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "PowerShell".to_string());
    start_tab_with_shell(hwnd, &shell, None, cwd, title)
}

/// 带 shell/cwd/标题的建标签(#35 tear-off 与 profile 路径的公共底):
pub(super) unsafe fn start_tab_with_shell(
    hwnd: HWND,
    shell: &str,
    font_size: Option<f32>,
    cwd: Option<&str>,
    title: String,
) -> bool {
    let pair = match create_pane_with_size(hwnd, shell, font_size, cwd) {
        Ok(pair) => pair,
        Err(e) => {
            warn_box(&e);
            return false;
        }
    };
    install_tab(hwnd, pair, title);
    true
}

pub(super) unsafe fn start_tab_with_options(
    hwnd: HWND,
    req: &IpcRequest,
) -> Result<mica_core::ipc::PaneInfo, IpcError> {
    if let Some(size) = req.font_size
        && (!size.is_finite() || !(6.0..=72.0).contains(&size))
    {
        return Err(IpcError::BadFontSize);
    }
    if let Some(cwd) = &req.cwd
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(IpcError::BadTarget);
    }
    let profiles = mica_core::profile::cached_profiles();
    let profile = if req.command.is_none() {
        match &req.profile {
            Some(name) => Some(
                profiles
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(name))
                    .ok_or(IpcError::BadProfile)?,
            ),
            None => None,
        }
    } else {
        None
    };
    let shell = req
        .command
        .clone()
        .unwrap_or_else(|| launch_command(profile));
    let cwd = req.cwd.clone().or_else(|| {
        TABS.with(|tabs| {
            tabs.borrow()
                .get(ACTIVE.get())
                .and_then(|tab| tab.active_pane_ref())
                .and_then(|t| {
                    t.term
                        .cwd()
                        .map(str::to_owned)
                        .or_else(|| t.initial_cwd.clone())
                })
        })
    });
    if !lifecycle::spawn_capacity_ok() {
        return Err(IpcError::Degraded);
    }
    let pair = create_pane_with_options(
        hwnd,
        &shell,
        req.font_size,
        cwd.as_deref(),
        req.env.as_ref(),
    )
    .map_err(|e| {
        eprintln!("ipc spawn: {e}");
        IpcError::SpawnFailed
    })?;
    let title = profile
        .map(|p| p.name.clone())
        .unwrap_or_else(|| shell.clone());
    let pane_id = pair.0.id;
    let index = install_tab(hwnd, pair, title);
    TABS.with(|tabs| {
        let tabs = tabs.borrow();
        Ok(window_ipc::pane_info(
            hwnd,
            index,
            &tabs[index],
            &tabs[index].panes[0],
            false,
        ))
    })
    .inspect(|info| debug_assert_eq!(info.pane_id, pane_id))
}

unsafe fn install_tab(
    hwnd: HWND,
    (pane, reader): (PaneState, Option<PtyReader>),
    title: String,
) -> usize {
    let old_active = ACTIVE.get();
    let index = TABS.with(|tabs| old_active.saturating_add(1).min(tabs.borrow().len()));
    let pane_id = pane.id;
    window_ipc::pane_created(hwnd, index, &pane);
    let tab = TabState {
        title,
        color: None,
        dirty: false,
        panes: vec![pane],
        layout: mica_core::layout::TabLayout::leaf(pane_id),
        focused: 0,
        broadcast: mica_core::broadcast::BroadcastState::default(),
    };
    let id = tab.panes[0].id;
    let pty_buf = Arc::clone(&tab.panes[0].terminal.pty_buf);
    let fwd_epoch = tab.panes[0].terminal.session_gen;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        guard.insert(index, tab);
        TAB_COUNT.with(|c| c.set(guard.len()));
    });
    ACTIVE.set(index);
    cancel_close_tab();
    // L13:新标签即聚焦(WT 语义),向 daemon 上报新活跃 pane 焦点
    report_active_pane_focus();
    // 新增标签入场(2026-12-02):从零宽展开 + 邻位让位,不叠加胶囊
    // 滑动;时长 0(显式关)回落旧节奏
    if new_tab_anim_ms() > 0.0 {
        arm_new_tab(index);
    } else {
        prime_capsule_slide(old_active, index);
    }
    ensure_anim_timer();
    tab_follow_active();
    if let Some(slot) = SHARED_HWND.with(|s| s.borrow().clone()) {
        let _ = &slot;
        if let Some(reader) = reader {
            spawn_render_forwarder(reader, pty_buf, id, fwd_epoch);
        }
    }
    index
}

/// 切到指定下标的标签:置活跃 + force_full(strip 也要换高亮)+ 重绘。
pub(super) fn switch_tab(idx: usize) {
    let old = ACTIVE.get();
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        if idx >= guard.len() {
            return;
        }
        ACTIVE.with(|a| a.set(idx));
        if let Some(tab) = guard.get_mut(idx) {
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
        }
    });
    window_ipc::clear_active_attention();
    report_active_pane_focus();
    prime_capsule_slide(old, idx);
    ensure_anim_timer();
    tab_follow_active();
    draw_frame();
}

// ── F10-07:手动重命名标题锁定(#87 闭环)─────────────────────────
// 用户经 rename 条确认的标题必须存活到"再次改名或标签关闭",不被下一次
// OSC 0/2 标题事件覆盖(ConPTY/PSReadLine 每个提示符/前台程序切换都会
// 发标题,旧实现改名存活 ≈ 一次回车)。TabState 结构体在 app.rs(本块
// 禁改文件),故最小状态位落在 tabs.rs 的 pane id → 标题映射:pane id
// 跨切换/重排稳定,标签下标会随关闭漂移。
//
// 复用点(覆写点归其他代理,接线即一行守卫):
// - app.rs:1922 `guard[tab_idx].title = shown` →
//   `if !tabs::is_tab_title_pinned(tab_idx) { … }`
// - mux_bridge.rs:686 `tab.title = pretty_title(&title)` → 同上(先取 tab_index)
// - window_ipc.rs:786 read-text 标题覆写 → 同上
// - render.rs:297/304 titles 快照 → `tabs::pinned_title_of_tab(tab)` 优先展示
thread_local! {
    static TITLE_PINS: std::cell::RefCell<std::collections::HashMap<u64, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// 重命名确认时锁定(overlay.rs rename_char Enter 调用)。锁到标签的
/// **全部** pane id 上:多 pane 标签按任一 pane 即命中,单 pane 关闭后
/// 余下 pane 仍持锁。
pub(super) fn pin_tab_title(pane_ids: &[u64], title: &str) {
    TITLE_PINS.with(|pins| {
        let mut pins = pins.borrow_mut();
        for &id in pane_ids {
            pins.insert(id, title.to_string());
        }
    });
}

/// 这组 pane 所属标签当前锁定的标题(任一 pane 命中即视为同标签)。
pub(super) fn pinned_title_for_panes(pane_ids: &[u64]) -> Option<String> {
    TITLE_PINS.with(|pins| {
        let pins = pins.borrow();
        pane_ids.iter().find_map(|id| pins.get(id).cloned())
    })
}

/// [`TabState`] 视角的锁定标题(strip/palette/导出展示用):None = 未锁定。
pub(super) fn pinned_title_of_tab(tab: &TabState) -> Option<String> {
    let ids: Vec<u64> = tab.panes.iter().map(|p| p.id).collect();
    pinned_title_for_panes(&ids)
}

/// 标签级锁定查询(供 OSC 0/2 覆写点守卫,见上方复用点注释):
/// true = 该标签的用户命名仍锁定,标题事件应跳过覆写。
/// 覆写点归其他代理(app.rs/mux_bridge.rs/window_ipc.rs),接线前生产
/// 路径暂无调用点(测试覆盖语义),临时允许 dead_code。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn is_tab_title_pinned(tab_index: usize) -> bool {
    TABS.with(|tabs| {
        tabs.borrow()
            .get(tab_index)
            .and_then(pinned_title_of_tab)
            .is_some()
    })
}

/// 存活 pane 集合外的 pin 条目回收(关闭标签即解锁;孤儿条目不泄漏)。
pub(super) fn gc_title_pins(alive: &[u64]) {
    TITLE_PINS.with(|pins| {
        pins.borrow_mut().retain(|id, _| alive.contains(id));
    });
}

/// 关闭指定标签:Drop 杀 pty(既有契约)→ 读线程 EOF → forwarder 自然退。
/// 关的是活跃标签则邻位顶上;池空 → 退出应用。
pub(super) fn close_tab(idx: usize) {
    cancel_new_tab();
    let mut quit = false;
    let old_active = ACTIVE.get();
    let mut new_active: Option<usize> = None;
    let mut removed_pane_ids: Vec<u64> = Vec::new(); // F10-07:关闭即解锁
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        if idx >= guard.len() {
            return;
        }
        let removed = guard.remove(idx);
        removed_pane_ids.extend(removed.panes.iter().map(|p| p.id));
        {
            let first = removed.panes.first().map(|p| {
                (
                    p.terminal.shell.clone(),
                    p.terminal
                        .term
                        .cwd()
                        .map(str::to_string)
                        .or_else(|| p.terminal.initial_cwd.clone()),
                    p.terminal.extra_env.clone(),
                )
            });
            if let Some((shell, cwd, extra_env)) = first {
                CLOSED_TABS.with(|h| {
                    let mut hist = h.borrow_mut();
                    if hist.len() >= 8 {
                        hist.remove(0);
                    }
                    hist.push(ClosedTab {
                        shell,
                        cwd,
                        extra_env,
                        title: removed.title.clone(),
                        color: removed.color,
                    });
                });
            }
        }
        for pane in removed.panes {
            GPU.with(|g| {
                if let Some(gpu) = g.borrow_mut().as_mut() {
                    gpu.renderer.release_pane_images(pane.id);
                }
            });
            lifecycle::close_terminal(pane.terminal);
        }
        let len = guard.len();
        TAB_COUNT.with(|c| c.set(len));
        if len == 0 {
            quit = true;
            return;
        }
        let active = ACTIVE.get().min(len - 1);
        ACTIVE.with(|a| a.set(active));
        new_active = Some(active);
        if let Some(tab) = guard.get_mut(active) {
            for p in tab.panes.iter_mut() {
                p.terminal.force_full = true;
            }
        }
    });
    if quit {
        // F10-07:全标签已清空(存活集为空),重命名 pin 一并回收
        gc_title_pins(&[]);
        let hwnd = SHARED_HWND
            .with(|s| s.borrow().clone())
            .and_then(|slot| *slot.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(raw) = hwnd {
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(raw as *mut std::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        } else {
            unsafe { PostQuitMessage(0) };
        }
        return;
    }
    // F10-07:关闭标签即解锁——以"存活 pane 集合"回收 pin(含刚移除的
    // 标签与其余孤儿条目,不泄漏)
    let alive: Vec<u64> = TABS.with(|tabs| {
        tabs.borrow()
            .iter()
            .flat_map(|tab| tab.panes.iter().map(|p| p.id))
            .collect()
    });
    debug_assert!(alive.iter().all(|id| !removed_pane_ids.contains(id)));
    gc_title_pins(&alive);
    window_ipc::clear_active_attention();
    report_active_pane_focus();
    if let Some(na) = new_active {
        if new_tab_anim_ms() > 0.0 {
            arm_close_tab(idx);
        } else {
            prime_capsule_slide(old_active, na);
        }
        ensure_anim_timer();
        tab_follow_active();
    }
    draw_frame();
}

#[cfg(test)]
mod cwd_tests {
    use super::*;

    #[test]
    fn initial_cwd_matches_cmd_when_home_differs_from_process_directory() {
        let home = std::env::temp_dir().join(format!("mica-cwd-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = mica_core::pty::command_from_str(
            "cmd.exe /D /Q /C echo MICA_ACTUAL_CWD=%CD%=MICA_CWD_END",
        );
        // Only this child receives the override; no process environment mutation.
        cmd.env("uSeRpRoFiLe", &home);
        let recorded = effective_initial_cwd(None, cmd.get_env("USERPROFILE")).unwrap();
        let (session, reader) = PtySession::spawn(cmd, 160, 24).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut output = String::new();
        let mut answered = 0;
        while std::time::Instant::now() < deadline {
            if let Some(bytes) = reader.recv_timeout(Duration::from_millis(50)) {
                output.push_str(&String::from_utf8_lossy(&bytes));
                let pending = output.matches("\x1b[6n").count();
                for _ in answered..pending {
                    session.write(b"\x1b[1;1R").unwrap();
                }
                answered = pending;
                if output.contains("=MICA_CWD_END") {
                    break;
                }
            }
        }
        drop(session);
        let _ = std::fs::remove_dir(&home);
        let expected = format!("MICA_ACTUAL_CWD={recorded}=MICA_CWD_END");
        assert!(
            output.contains(&expected),
            "recorded cwd {recorded:?}, CMD output {output:?}"
        );
    }

    #[test]
    fn explicit_cwd_wins_and_missing_home_uses_process_directory() {
        let process = std::env::current_dir().unwrap();
        let missing = process.join("mica-missing-home-cwd-regression");
        assert!(!missing.exists());
        let process = process.to_string_lossy().into_owned();
        assert_eq!(
            effective_initial_cwd(Some(&process), Some(missing.as_os_str())),
            Some(process.clone())
        );
        assert_eq!(
            effective_initial_cwd(None, Some(missing.as_os_str())),
            Some(process)
        );
    }
}

#[cfg(test)]
mod split_modal_tests {
    use super::*;

    /// F10-02 回归(结构性):分屏 create 失败的错误必须经
    /// [`split_pane_install`] 返回值带出 TABS 写借用域,模态 `warn_box`
    /// 只允许在借用释放后执行。旧实现把 warn_box 放在 `borrow_mut()`
    /// 存活期内,模态循环派发 WM_APP_RENDER / WM_TIMER 3(退出轮询,
    /// 无条件武装)→ `RefCell` 双借 panic → 穿过 wndproc `extern
    /// "system"` 边界即 abort,全部标签随进程丢失。
    /// 本测试锁住装配内核契约:无活跃标签短路返回 None、不触达 pane
    /// 创建、TABS 不被改写;spawn 闭包注入,回归无需真 ConPTY。
    #[test]
    fn split_install_defers_error_out_of_tabs_borrow() {
        SHARED_HWND.with(|s| *s.borrow_mut() = Some(Arc::new(std::sync::Mutex::new(Some(0)))));
        TABS.with(|tabs| *tabs.borrow_mut() = Vec::new());
        ACTIVE.with(|a| a.set(0));
        let err = unsafe {
            split_pane_install(
                HWND(std::ptr::null_mut()),
                mica_core::layout::SplitDir::Horizontal,
                |_| panic!("无活跃标签时不得触达 pane 创建"),
            )
        };
        assert_eq!(err, None);
        assert!(TABS.with(|tabs| tabs.borrow().is_empty()));
        SHARED_HWND.with(|s| *s.borrow_mut() = None);
    }
}

#[cfg(test)]
mod title_pin_tests {
    use super::*;

    const A: u64 = 0xE110_0001;
    const B: u64 = 0xE110_0002;
    const C: u64 = 0xE110_0003;

    /// F10-07 回归:重命名确认即锁定(OSC 0/2 不再覆盖由覆写点守卫
    /// `is_tab_title_pinned` 承接);锁挂标签全部 pane id(任一命中即
    /// 同标签),再次改名 = 重锁,关闭 = 按存活集回收、孤儿不泄漏。
    #[test]
    fn rename_pin_lives_until_close_or_rename() {
        gc_title_pins(&[]); // 隔离起点(测试线程独立 TLS,恒空)
        pin_tab_title(&[A, B], "手动命名");
        assert_eq!(pinned_title_for_panes(&[A]), Some("手动命名".into()));
        assert_eq!(pinned_title_for_panes(&[B, C]), Some("手动命名".into()));
        assert_eq!(pinned_title_for_panes(&[C]), None);

        // 再次改名 = 以新标题重锁
        pin_tab_title(&[A, B], "改名2");
        assert_eq!(pinned_title_for_panes(&[B]), Some("改名2".into()));

        // 关闭持有部分 pane 的标签:存活集外条目回收(A 消失,B 仍锁)
        gc_title_pins(&[B, C]);
        assert_eq!(pinned_title_for_panes(&[A]), None);
        assert_eq!(pinned_title_for_panes(&[B]), Some("改名2".into()));

        // 标签彻底关闭:全部解锁
        gc_title_pins(&[C]);
        assert_eq!(pinned_title_for_panes(&[B]), None);
    }

    /// F10-07:标签级查询与 pane id 键解耦——按 tab 下标查询必须经
    /// TABS 解析(下标随关闭漂移,pane id 才是稳定身份)。空池恒 false。
    #[test]
    fn tab_level_pin_query_is_index_backed_and_empty_pool_safe() {
        TABS.with(|tabs| *tabs.borrow_mut() = Vec::new());
        assert!(!is_tab_title_pinned(0));
        assert!(!is_tab_title_pinned(usize::MAX));
    }
}

#[cfg(test)]
mod focus_report_tests {
    use super::*;

    /// L13(F5-11)去抖锚:同一 mux pane 连续聚焦不重发;切到别的 pane
    /// 重发;经本地 pane/无标签隔开后回切同 pane 也重发(daemon 的焦点
    /// 指针可能已被中间路径改写)。u64::MAX 哨兵与真实 pane id
    /// (NEXT_PANE 自 1 起递增)永不相撞。
    #[test]
    fn focus_report_debounce_only_skips_consecutive_duplicates() {
        // 首次聚焦 mux pane → 上报
        assert_eq!(focus_report_pending(u64::MAX, Some(7)), Some(7));
        // 同一 pane 重复聚焦(重复 WM_ACTIVATE / 重复点击)→ 去抖
        assert_eq!(focus_report_pending(7, Some(7)), None);
        // 切到另一 mux pane → 重报
        assert_eq!(focus_report_pending(7, Some(9)), Some(9));
        // 焦点离开 mux pane(本地 pty/无标签)→ 不报(调用方复位哨兵)
        assert_eq!(focus_report_pending(9, None), None);
        // 回到原 pane(哨兵已复位)→ 重报
        assert_eq!(focus_report_pending(u64::MAX, Some(9)), Some(9));
    }

    /// 空标签池/无 mux 活跃 pane 时真函数安全 no-op,并把哨兵复位
    /// (不触达 mux_bridge 发送路径;测试线程 TLS 独立,无跨测试污染)。
    #[test]
    fn focus_report_resets_sentinel_without_active_mux_pane() {
        TABS.with(|tabs| *tabs.borrow_mut() = Vec::new());
        ACTIVE.with(|a| a.set(0));
        FOCUS_REPORTED_PANE.with(|last| last.set(42));
        report_active_pane_focus();
        assert_eq!(FOCUS_REPORTED_PANE.with(|last| last.get()), u64::MAX);
    }
}
