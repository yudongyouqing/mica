//! GPU surface/device initialization, device-lost recovery, frame coalescing
//! scheduling, and batched pane/strip/overlay frame rendering.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
thread_local! {
    static STRIP_CACHE: RefCell<mica_render::strip_cache::StripCache> = RefCell::new(Default::default());
    /// 帧实例缓冲池(2026-12 审计 P2-1):draw_frame 的 pane/strip 批缓冲
    /// 帧间复用——每帧整份重分配是渲染路径最大的分配churn(120×40 视口
    /// ≈ 450KiB/帧)。池上限 16 条,容量随网格峰值保留(RSS 上界有界)。
    static INST_POOL: RefCell<Vec<Vec<mica_render::frame::CellInstance>>> =
        const { RefCell::new(Vec::new()) };
    /// UIA Name 快照:仅标签数或活跃标题变化才重写(免每帧 format)
    static UIA_SNAP: RefCell<(usize, String)> = const { RefCell::new((0, String::new())) };
    /// 标签标题快照(P2-1):owned 副本仅在长度/标题/活跃位变化时重写
    /// (OSC 标题变更稀少,帧间零 String 克隆)。引用不能跨下方 TABS 的
    /// get_mut 存活,故快照放独立 TLS,消费方在各 with 闭包内取用。
    static TITLE_SNAP: RefCell<Vec<(String, bool)>> = const { RefCell::new(Vec::new()) };
    /// 顶栏 StripExtras 复用槽:帧间原地更新各 Vec/String 容量,命中 StripCache 时零堆分配。
    static STRIP_EXTRAS_BUF: RefCell<mica_render::frame::StripExtras> =
        RefCell::new(mica_render::frame::StripExtras::default());
}

fn take_inst_buf() -> Vec<mica_render::frame::CellInstance> {
    INST_POOL.with(|p| p.borrow_mut().pop().unwrap_or_default())
}

/// 归还缓冲:清内容保容量;池满即弃(交还分配器)
fn return_inst_buf(mut buf: Vec<mica_render::frame::CellInstance>) {
    buf.clear();
    INST_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < 16 {
            pool.push(buf);
        }
    });
}

unsafe fn create_surface_for_hwnd(
    instance: &wgpu::Instance,
    hwnd: HWND,
) -> anyhow::Result<wgpu::Surface<'static>> {
    // SAFETY: hwnd 活到窗口退出序,长于 wgpu_surface
    instance
        .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(raw_window_handle::RawDisplayHandle::Windows(
                raw_window_handle::WindowsDisplayHandle::new(),
            )),
            raw_window_handle: raw_window_handle::RawWindowHandle::Win32(
                raw_window_handle::Win32WindowHandle::new(
                    NonZeroIsize::new(hwnd.0 as isize)
                        .ok_or_else(|| anyhow::anyhow!("hwnd is null"))?,
                ),
            ),
        })
        .map_err(|e| anyhow::anyhow!("create wgpu surface from HWND: {e}"))
}

/// 获取或懒初始化进程级共享 `SharedGpu`(#187),并为指定 `hwnd` 创建独立 `Surface`。
/// 首个窗口创建唯一 `Instance` / `Adapter` / `Device` / `Queue` 并挂载 device-lost 回调;
/// 后续窗口与 QuickTerminal 直接复用该 `SharedGpu`,仅创建各自 swapchain Surface。
pub(super) unsafe fn init_window_gpu(hwnd: HWND) -> anyhow::Result<WindowGpu> {
    let mut rect = RECT::default();
    GetClientRect(hwnd, &mut rect).map_err(|e| anyhow::anyhow!("GetClientRect failed: {e}"))?;
    let width = rect.right.max(1) as u32;
    let height = rect.bottom.max(1) as u32;
    init_window_gpu_with_size(hwnd, width, height)
}

pub(super) unsafe fn init_window_gpu_with_size(
    hwnd: HWND,
    width: u32,
    height: u32,
) -> anyhow::Result<WindowGpu> {
    let mut shared_guard = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let cur_epoch = GPU_LOST_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let (shared, wgpu_surface) = if let Some((epoch, existing)) = shared_guard.as_ref()
        && *epoch == cur_epoch
    {
        let shared = Arc::clone(existing);
        drop(shared_guard);
        let surface = create_surface_for_hwnd(shared.instance(), hwnd)?;
        (shared, surface)
    } else {
        // 首次启动或 device-lost 后由首个到达窗口重建进程级 SharedGpu。
        // DX12 默认尝试 DirectComposition visual swapchain(DxgiFromVisual),
        // 使同一窗口可随时在 Opaque 与 PreMultiplied(原生 Win11 Mica/Acrylic)间零重启切换;
        // 若系统不支持 dcomp.dll 则静默回退传统 HWND swapchain。
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backend_options.dx12.presentation_system =
            wgpu::Dx12SwapchainKind::DxgiFromVisual.with_env();
        let (instance, surface) = {
            let visual_inst = wgpu::Instance::new(desc);
            match create_surface_for_hwnd(&visual_inst, hwnd) {
                Ok(surf) => (visual_inst, surf),
                Err(_) => {
                    let fallback =
                        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
                    let surf = create_surface_for_hwnd(&fallback, hwnd)?;
                    (fallback, surf)
                }
            }
        };
        let ctx = pollster::block_on(create_context(&instance, Some(&surface)))?;
        // device lost 回调(M5b/T2 + #187):无锁递增纪元号,不碰互斥量,避免回调线程死锁;
        // 每个存活窗口在下次 draw_frame 时对比 epoch 独立重建各自 Surface + Renderer。
        ctx.device.set_device_lost_callback(|reason, msg| {
            GPU_LOST_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            eprintln!("[gpu] device lost: {reason:?} {msg}");
        });
        let err_handler: std::sync::Arc<dyn wgpu::UncapturedErrorHandler> =
            std::sync::Arc::new(|e: wgpu::Error| eprintln!("[wgpu] uncaptured error: {e}"));
        ctx.device.on_uncaptured_error(err_handler);
        let shared = Arc::new(SharedGpu::new(instance, ctx));
        *shared_guard = Some((cur_epoch, Arc::clone(&shared)));
        drop(shared_guard);
        (shared, surface)
    };

    let ctx = shared.context().clone();
    let mut config = wgpu_surface
        .get_default_config(&ctx.adapter, width.max(1), height.max(1))
        .ok_or_else(|| anyhow::anyhow!("surface unsupported by adapter"))?;
    let caps = wgpu_surface.get_capabilities(&ctx.adapter);
    if config.format.is_srgb() {
        config.format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .ok_or_else(|| anyhow::anyhow!("no non-srgb surface format"))?;
    }
    let backdrop = WINDOW_BACKDROP.with(std::cell::Cell::get);
    let want_premul = backdrop != mica_core::config::settings::WindowBackdrop::None
        && caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
    config.alpha_mode = if want_premul {
        wgpu::CompositeAlphaMode::PreMultiplied
    } else if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
        wgpu::CompositeAlphaMode::Opaque
    } else {
        config.alpha_mode
    };
    shared.configure_surface(&wgpu_surface, &config);
    let mut renderer = Renderer::new_shared(&shared, config.format)?;
    if want_premul {
        let opacity = WINDOW_BG_OPACITY.with(std::cell::Cell::get);
        renderer.set_surface_alpha(effective_backdrop_alpha(backdrop, opacity));
    }
    Ok(WindowGpu {
        shared,
        epoch: cur_epoch,
        renderer,
        wgpu_surface,
        config,
    })
}

/// device lost 后重建当前窗口的 GPU 渲染链(M5b/T2 + #187)。
/// 首个检测到 epoch 变化的窗口重建共享 Device,其余窗口自动复用新共享 Device。
fn rebuild_gpu_after_loss() {
    eprintln!("[gpu] device lost —— 重建渲染链");
    let Some(hwnd_raw) = SHARED_HWND.with(|s| s.borrow().clone()) else {
        return;
    };
    let Some(raw) = hwnd_raw.lock().ok().and_then(|g| *g) else {
        return;
    };
    // SAFETY: 哨兵非空即窗口存活(run() 退出序先置 None)
    unsafe {
        let mut gpu = match init_window_gpu(HWND(raw as _)) {
            Ok(gpu) => gpu,
            Err(error) => {
                eprintln!("GPU atlas rebuild deferred: {error}");
                return;
            }
        };
        let palette = CURRENT_PALETTE.with(|p| *p.borrow());
        gpu.renderer.set_clear_color(&palette);
        if BG_IMG_PATH.with(|b| b.borrow().is_some()) {
            sync_background_image(&mut gpu.renderer);
        }
        GPU.with(|g| *g.borrow_mut() = Some(gpu));
        apply_window_backdrop(
            HWND(raw as _),
            WINDOW_BACKDROP.with(std::cell::Cell::get),
            WINDOW_BG_OPACITY.with(std::cell::Cell::get),
        );
    }
    TABS.with(|tabs| {
        for tab in tabs.borrow_mut().iter_mut() {
            for pane in tab.panes.iter_mut() {
                pane.terminal.force_full = true;
            }
        }
    });
}

// Scissors use attachment coordinates. Restore the fixed header offset when
// converting content height to the full client viewport extent.
pub(super) fn pane_scissor(
    rect: mica_core::layout::Rect,
    content_size: (f32, f32),
    content_top: f32,
) -> (u32, u32, u32, u32) {
    let sx = rect.x.max(0.0).round() as u32;
    let sy = rect.y.max(0.0).round() as u32;
    let sw = ((rect.x + rect.w).round() as u32)
        .min(content_size.0 as u32)
        .saturating_sub(sx);
    let sh_r = ((rect.y + rect.h).round() as u32)
        .min((content_size.1 + content_top) as u32)
        .saturating_sub(sy);
    (sx, sy, sw, sh_r)
}

/// T05 一次绘制批:pane id + scissor 矩形(px)+ 批原点偏移 + 实例(该 pane 的图集批)
struct PaneBatch {
    pane_id: u64,
    scissor: (u32, u32, u32, u32),
    offset: [f32; 2],
    glyph_start: usize,
    insts: Vec<mica_render::frame::CellInstance>,
    opacity: f32,
}

/// 合帧窗:数据到 → 5ms 内的同批输出并成一帧(打字回显无感,突发
/// 重绘整数量级合并;2026-10-07 定档)
pub(super) const COALESCE_FRAME_MS: u32 = 5;
/// 最大绘帧间隔:距上帧超此值即直绘,不让合帧窗在持续输出下变成
/// 无限推迟(WM_TIMER 低优先级,消息队列不空不投递)
pub(super) const MAX_FRAME_WAIT: std::time::Duration = std::time::Duration::from_millis(16);

/// 合帧调度决策(纯函数,表测见 sched_tests):输出到达时三选一。
/// 旧版每批 KillTimer+SetTimer **重置**计时——持续输出快于 5ms/批
/// 时绘制被无限顺延;改为"只武装一次",截止时间 = 首批到达 + 5ms,
/// 延迟有界;距上帧超 MAX_FRAME_WAIT 则绕过定时器直绘(饥饿兜底)。
#[derive(PartialEq, Eq, Debug)]
pub(super) enum FrameSched {
    /// 立即绘制(调用方撤定时器 + 清武装位)
    DrawNow,
    /// 武装 5ms 合帧定时器(仅未武装时)
    Arm,
    /// 已武装,本批并入待绘帧
    Pending,
}

pub(super) fn frame_sched(
    armed: bool,
    since_last_frame: Option<std::time::Duration>,
) -> FrameSched {
    match since_last_frame {
        Some(d) if d >= MAX_FRAME_WAIT => FrameSched::DrawNow,
        _ if armed => FrameSched::Pending,
        _ => FrameSched::Arm,
    }
}

pub(super) fn draw_frame() {
    // 帧节拍锚点:合帧兜底与 PerfDebug 都以"上次绘帧"为基准
    LAST_FRAME.with(|f| f.set(Some(std::time::Instant::now())));
    // device lost 重建(M5b/T2 + #187):对比共享纪元号,每个存活窗口独立发现并重建。
    let cur_epoch = GPU_LOST_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let needs_rebuild = GPU.with(|g| {
        g.borrow()
            .as_ref()
            .is_some_and(|gpu| gpu.epoch != cur_epoch)
    });
    if needs_rebuild {
        rebuild_gpu_after_loss();
    }
    // 条高先取(动态:单标签隐藏第二行;取值含 TABS 借用,须在 guard 外)
    let _ = tab_scroll_adjust(0);
    let sm = strip_metrics();
    let sh = super::strip::strip_h_for(&sm);
    // 终态条高:入场动画只做视觉位移,网格/PTY resize 以此为准
    let sh_final = super::strip::strip_h_final_for(&sm);
    // T05 批次容器:TABS 闭包填充,GPU 阶段消费(闭包早退 = 空批,
    // GPU 阶段退化为纯清屏帧)。实例缓冲取自池,帧尾归还(P2-1)
    let mut pane_batches: Vec<PaneBatch> = Vec::new();
    let mut strip_buf = take_inst_buf();
    let mut strip_pane = 0u64;
    TABS.with(|tabs| {
        let mut guard = tabs.borrow_mut();
        // titles 快照:仅当长度/标题(含锁定值)/活跃位变化时重写(见
        // TITLE_SNAP 注释);比较零分配
        let lock = TITLE_LOCK.with(|t| t.borrow().clone());
        {
            let active = ACTIVE.get();
            TITLE_SNAP.with(|snap| {
                let mut s = snap.borrow_mut();
                // F10-07:窗口标题快照优先显示重命名锁定值(pinned),
                // 其次全局 title 锁,最后标签自身标题——与 strip 的
                // tab_title_safe 次序一致(自审 P3:修前 lock 优先导致
                // 双锁并存时 strip 与窗口标题显示不一致)。
                let display = |tab: &crate::app::TabState| -> String {
                    pinned_title_of_tab(tab)
                        .or_else(|| lock.clone())
                        .unwrap_or_else(|| tab.title.clone())
                };
                let changed = s.len() != guard.len()
                    || s.iter()
                        .zip(guard.iter().enumerate())
                        .any(|((a, was_active), (i, tab))| {
                            *a != display(tab) || *was_active != (i == active)
                        });
                if changed {
                    s.clear();
                    s.extend(
                        guard
                            .iter()
                            .enumerate()
                            .map(|(i, tab)| (display(tab), i == active)),
                    );
                }
            });
        }
        let attention_count: usize = guard
            .iter()
            .flat_map(|tab| tab.panes.iter())
            .filter(|pane| {
                pane.terminal
                    .badge
                    .as_ref()
                    .is_some_and(|b| b.state == mica_core::ipc::BadgeState::Attention)
            })
            .count();
        let active_progress = guard
            .get(ACTIVE.get())
            .and_then(|tab| tab.active_pane_ref())
            .and_then(|t| t.effective_progress());
        let window_progress = taskbar::aggregate_window_progress(
            active_progress,
            guard
                .iter()
                .flat_map(|tab| tab.panes.iter())
                .map(|p| p.terminal.effective_progress()),
        );
        if let Some(raw) = SHARED_HWND
            .with(|s| s.borrow().clone())
            .and_then(|slot| slot.lock().ok().and_then(|g| *g))
        {
            taskbar::sync_taskbar_progress(HWND(raw as _), window_progress);
        }
        let active_domain = guard
            .get(ACTIVE.get())
            .and_then(|tab| tab.active_pane_ref())
            .map(|t| (t.domain_id.as_str(), t.domain_kind));
        let want_domain = if mux_bridge::is_attached() {
            active_domain.map(|(id, kind)| match kind {
                mica_mux::protocol::MicaDomainKind::Local => "local · mux".to_string(),
                mica_mux::protocol::MicaDomainKind::Wsl
                | mica_mux::protocol::MicaDomainKind::SshMux => format!("⚡ {id} · mux"),
                mica_mux::protocol::MicaDomainKind::SshRaw => {
                    let alias = id.strip_prefix("ssh:").unwrap_or(id);
                    format!("○ ssh://{alias} · raw ssh")
                }
            })
        } else {
            None
        };
        STRIP_EXTRAS_BUF.with(|buf| {
            let mut ex = buf.borrow_mut();
            ex.tab_colors.clear();
            ex.tab_colors.extend(guard.iter().map(|tab| tab.color));
            super::strip::fill_tab_badges(&guard, &mut ex.tab_badges);
            ex.tab_progress.clear();
            ex.tab_progress.extend(guard.iter().map(|tab| {
                taskbar::highest_progress(tab.panes.iter().map(|p| p.terminal.effective_progress()))
            }));
            ex.attention_count = attention_count;
            match (&mut ex.domain_label, want_domain.as_deref()) {
                (Some(dst), Some(src)) => {
                    if dst.as_str() != src {
                        dst.clear();
                        dst.push_str(src);
                    }
                }
                (slot, Some(src)) => *slot = Some(src.to_owned()),
                (slot, None) => *slot = None,
            }
        });
        // 标签悬停 tooltip 文案:每帧现算(pane 徽标备注即时反映,清空
        // 即回纯标题);记录时的标签总数不符(建/关标签挪动下标)即不画
        let tab_tip = HOVER_TAB_TIP
            .with(|h| *h.borrow())
            .and_then(|(i, n, hx, hy)| {
                if n != guard.len() {
                    return None;
                }
                let title = TITLE_SNAP.with(|s| s.borrow().get(i).map(|(t, _)| t.clone()))?;
                let badges: Vec<_> = guard[i]
                    .panes
                    .iter()
                    .filter_map(|pane| pane.terminal.badge.clone())
                    .collect();
                Some((super::strip::tab_tooltip_text(&title, &badges), hx, hy))
            });
        // pane 退出态(M5b/T3):strip 右侧标签(标题后缀会被长标题截断吃掉)
        let pane_exit = guard
            .get(ACTIVE.get())
            .and_then(|tab| tab.active_pane_ref())
            .and_then(|t| t.exited);
        let Some(active) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        active.dirty = false;
        // UIA Name 快照(M5c/T2 + T4 per-HWND):Narrator 随时可读;仅标签数
        // 或活跃标题变化才锁互斥量并重写(零每帧 String 克隆/format)。
        // 每窗口写自己的条目——多窗口互不覆盖。
        let uia_hwnd = SHARED_HWND
            .with(|s| s.borrow().clone())
            .and_then(|slot| slot.lock().ok().and_then(|g| *g));
        TITLE_SNAP.with(|s| {
            let snap = s.borrow();
            let count = snap.len();
            let summary = snap
                .get(ACTIVE.get())
                .map(|(t, _)| t.as_str())
                .unwrap_or("");
            UIA_SNAP.with(|u| {
                let mut prev = u.borrow_mut();
                if prev.0 != count || prev.1 != summary {
                    if let Some(raw) = uia_hwnd {
                        uia::set_window_name(
                            HWND(raw as _),
                            format!("Mica,{count} 个标签,{summary}"),
                        );
                    }
                    prev.0 = count;
                    prev.1.clear();
                    prev.1.push_str(summary);
                }
            });
        });

        // ---- T7 分屏渲染:客户区(减 strip)按布局树切给各 pane,逐 pane
        // build(各自己的 damage/router/光标)+ 实例偏移 pane 矩形;strip 文字走焦点 pane 的图集。
        let area_w = GPU
            .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
            .unwrap_or(0.0);
        let area_h = GPU
            .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.height as f32))
            .unwrap_or(0.0)
            - sh;
        use mica_core::layout::Rect;
        let area = terminal_area(area_w, area_h + sh, sh);
        let divider_width = DPI_SCALE.with(std::cell::Cell::get).round().max(1.0);
        let pane_zoomed = active.layout.is_zoomed();
        let broadcast_panes = active.broadcast_active_count();
        let header_h = pane_header_height(active.panes.len(), pane_zoomed);
        let (raw_rects, dividers) = active
            .layout
            .effective_rects_and_dividers(area, divider_width);
        let broadcast_target_rects: Vec<Rect> = if broadcast_panes > 0 {
            let ids = active.broadcast_target_ids();
            raw_rects
                .iter()
                .filter(|(id, _)| ids.contains(id))
                .map(|(_, r)| *r)
                .collect()
        } else {
            Vec::new()
        };
        let rects: Vec<(u64, Rect)> = raw_rects
            .iter()
            .map(|(id, r)| (*id, pane_content_rect(*r, header_h)))
            .collect();
        let focused_pane_id = active.active_pane_id().unwrap_or(0);
        let unfocused_opacity = UNFOCUSED_SPLIT_OPACITY.with(std::cell::Cell::get);
        struct PaneHeaderItem {
            rect: Rect,
            title: String,
            badge: mica_core::ipc::BadgeState,
            badge_text: Option<String>,
            progress: Option<mica_core::protocol::sidecar::OscProgress>,
            focused: bool,
        }
        let pane_headers: Vec<PaneHeaderItem> = if header_h > 0.0 {
            active
                .panes
                .iter()
                .filter_map(|pane| {
                    let (_, raw) = raw_rects.iter().find(|(id, _)| *id == pane.id)?;
                    let title = pane
                        .terminal
                        .observed_title
                        .trim()
                        .chars()
                        .next()
                        .map(|_| pane.terminal.observed_title.clone())
                        .or_else(|| {
                            pane.terminal
                                .term
                                .cwd()
                                .and_then(|c| c.rsplit(['\\', '/']).find(|s| !s.is_empty()))
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| pane.terminal.shell.clone());
                    let (badge, badge_text) = pane
                        .terminal
                        .badge
                        .as_ref()
                        .map(|b| (b.state, b.text.clone()))
                        .unwrap_or((mica_core::ipc::BadgeState::None, None));
                    Some(PaneHeaderItem {
                        rect: Rect::new(raw.x, raw.y, raw.w, header_h.min(raw.h)),
                        title,
                        badge,
                        badge_text,
                        progress: pane.terminal.effective_progress(),
                        focused: pane.id == focused_pane_id,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        // T05 分批绘制:每 pane 一批(自己的图集 + scissor 到 pane 矩形),
        // strip/搜索 overlay 是焦点图集的独立批(pane 区外,无 scissor)。
        for pane in active.panes.iter_mut() {
            let t = &mut pane.terminal;
            let rect = rects
                .iter()
                .find(|(id, _)| *id == pane.id)
                .map(|(_, r)| *r)
                .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
            if rect.w < 1.0 || rect.h < 1.0 {
                continue;
            }
            // 布局变了 → 网格按 pane 矩形重算(只在几何不匹配时)。
            // 1→2 入场期间 rect 是动画视觉位置:网格/PTY 按**终态**条高
            // 一次切换(不逐 15ms tick resize),绘制继续用视觉 rect——
            // 终态 = 视觉位置 + 条高差(行展开量)。
            // Win32 模态拖拽边框期间(WM_ENTERSIZEMOVE ~ WM_EXITSIZEMOVE)同样
            // 暂缓网格/PTY resize,避免 ConPTY 与 TUI 在拖动中途连续重排乱位。
            if !SIZE_MOVE_GATE.with(|g| g.borrow().is_deferred()) {
                let delta = sh_final - sh;
                if delta != 0.0 {
                    resize_terminal(
                        t,
                        Rect::new(rect.x, rect.y + delta, rect.w, (rect.h - delta).max(1.0)),
                    );
                } else {
                    resize_terminal(t, rect);
                }
            }
            // Reclaim only before building any grid/strip/overlay instances.
            let max_dimension = GPU.with(|g| {
                g.borrow()
                    .as_ref()
                    .map_or(8192, |gpu| gpu.renderer.max_atlas_dimension())
            });
            let fingerprint = if t.router.needs_resource_recovery() {
                TITLE_SNAP.with(|snap| {
                    let titles = snap.borrow();
                    let shared_ui = (pane.id == focused_pane_id).then(|| {
                        (
                            &*titles,
                            shortcuts_hidden(),
                            SEARCH_OPEN.with(std::cell::Cell::get),
                            SEARCH_QUERY.with(|q| q.borrow().clone()),
                            HOVER_URL.with(|h| h.borrow().as_ref().map(|(url, _, _)| url.clone())),
                            RENAME_OPEN.with(std::cell::Cell::get),
                            RENAME_QUERY.with(|q| q.borrow().clone()),
                            t.exited,
                        )
                    });
                    mica_render::frame::resource_fingerprint(&t.term, &shared_ui)
                })
            } else {
                0
            };
            t.router.prepare_frame(fingerprint, max_dimension);
            let ver = t.router.atlas_version();
            if ver != t.last_atlas_ver {
                t.last_atlas_ver = ver;
                t.force_full = true;
            }
            let blink_dirty = std::mem::take(&mut t.blink_dirty);
            let damage = if std::mem::take(&mut t.force_full) {
                let _ = t.term.take_damage(); // last_cursor 旋转契约
                Damage::Full
            } else {
                match t.term.take_damage() {
                    Damage::Full => Damage::Full,
                    Damage::Lines(mut lines) => {
                        if blink_dirty
                            && t.term.display_offset() == 0
                            && let Ok(cursor_line) =
                                usize::try_from(t.term.grid().cursor.point.line.0)
                            && !lines.contains(&cursor_line)
                        {
                            lines.push(cursor_line);
                        }
                        Damage::Lines(lines)
                    }
                }
            };
            let display_offset = t.term.display_offset();
            let selection = t.term.selection_range();
            let cursor = t.term.cursor_shape();
            let cursor = if !CURSOR_BLINK.with(std::cell::Cell::get) {
                Some(cursor)
            } else {
                BLINK_PHASE.with(std::cell::Cell::get).then_some(cursor)
            };
            build_rows(
                &t.term,
                &mut t.router,
                &t.metrics,
                &t.palette,
                selection.as_ref(),
                display_offset,
                cursor,
                &damage,
                &mut t.row_insts,
            );
            let mut insts = take_inst_buf();
            repack_into(&t.row_insts, &mut insts);
            let glyph_start: usize = t.row_insts.iter().map(|r| r.bg.len()).sum();
            if let Some(hover) = HOVER_PATH.with(|h| *h.borrow())
                && let Some(hl) = path_hover_rect(
                    hover,
                    pane.id,
                    rect,
                    &t.metrics,
                    t.term.display_offset(),
                    t.rows,
                )
            {
                let c = t.palette.colors[12];
                let color = mica_render::frame::CellInstance::pack_rgb([c.r, c.g, c.b]);
                let h = hl.h.min(2.0);
                insts.push(mica_render::frame::CellInstance::solid(
                    hl.x - rect.x,
                    hl.y - rect.y + hl.h - h,
                    hl.w,
                    h,
                    color,
                    color,
                ));
            }
            let (sx, sy, sw, sh_r) = pane_scissor(rect, (area_w, area_h), sh);
            pane_batches.push(PaneBatch {
                pane_id: pane.id,
                scissor: (sx, sy, sw, sh_r),
                offset: [rect.x, rect.y],
                glyph_start,
                insts,
                opacity: if pane.id == focused_pane_id {
                    1.0
                } else {
                    unfocused_opacity
                },
            });
        }

        // strip:焦点 pane 的 router 路由标题(活跃 tab 列表)
        let Some(active) = guard.get_mut(ACTIVE.get()) else {
            return;
        };
        let Some(t) = active.active_pane() else {
            return;
        };
        // D37 状态点:活跃标签最近命令的 exit(B 清除/D 无参灰)
        let exit_dot = t.term.last_exit_code().map(|code| match code {
            Some(0) => mica_render::frame::ExitDot::Green,
            Some(_) => mica_render::frame::ExitDot::Red,
            None => mica_render::frame::ExitDot::Gray,
        });
        if t.strip_router.is_none() {
            STRIP_CACHE.with(|c| c.borrow_mut().clear());
            let cfg = STRIP_CFG.with(|c| c.borrow().clone());
            let mut fams: Vec<String> = match &cfg.font_family {
                Some(f) => vec![f.clone()],
                None => TAB_SEED.with(|s| s.borrow().clone()).0,
            };
            for fb in [
                "Segoe UI",
                "Microsoft YaHei UI",
                "Segoe UI Symbol",
                "Segoe UI Emoji",
                "Segoe Fluent Icons",
            ] {
                if !fams.iter().any(|f| f.eq_ignore_ascii_case(fb)) {
                    fams.push(fb.to_string());
                }
            }
            let fams: Vec<&str> = fams.iter().map(String::as_str).collect();
            let Ok(strip) = DwriteRouter::new_ui(
                scaled_pt(cfg.font_size_pt),
                &fams,
                cfg.font_weight,
                Some(t.router.shared_atlas()),
            ) else {
                return;
            };
            let Ok(hint) = DwriteRouter::new_ui(
                scaled_pt(cfg.font_size_pt) * cfg.shortcut_font_scale,
                &fams,
                cfg.font_weight,
                Some(t.router.shared_atlas()),
            ) else {
                return;
            };
            t.strip_router = Some((strip, hint));
        }
        let Some((strip_r, hint_r)) = t.strip_router.as_mut() else {
            return; // 惰性建失败:本帧放弃,下帧重试
        };
        let ui_m = strip_r.metrics();
        let channel = |bg: u8, fg: u8| ((u16::from(bg) * 86 + u16::from(fg) * 14 + 50) / 100) as u8;
        let (bg, fg) = (t.palette.bg, t.palette.fg);
        let line = mica_render::frame::CellInstance::pack_rgb([
            channel(bg.r, fg.r),
            channel(bg.g, fg.g),
            channel(bg.b, fg.b),
        ]);
        strip_buf.clear();
        strip_buf.extend(
            dividers
                .into_iter()
                .map(|r| mica_render::frame::CellInstance::solid(r.x, r.y, r.w, r.h, line, line)),
        );
        for item in &pane_headers {
            strip_buf.extend(mica_render::frame::build_pane_header(
                item.rect.x,
                item.rect.y,
                item.rect.w,
                item.rect.h,
                sm.k,
                &t.palette,
                strip_r,
                &ui_m,
                &mica_render::frame::PaneHeaderView {
                    title: item.title.as_str(),
                    badge: item.badge,
                    badge_text: item.badge_text.as_deref(),
                    progress: item.progress,
                    focused: item.focused,
                },
            ));
        }
        let atlas_key = {
            let a = strip_r.atlas();
            (a.identity(), a.version())
        };
        debug_assert_eq!(
            atlas_key.0,
            hint_r.atlas().identity(),
            "shortcut hints must use the focused pane's glyph atlas"
        );
        TITLE_SNAP.with(|snap| {
            let owned = snap.borrow();
            let titles: Vec<(&str, bool)> = owned
                .iter()
                .map(|(t, active)| (t.as_str(), *active))
                .collect();
            STRIP_EXTRAS_BUF.with(|buf| {
                let mut ex = buf.borrow_mut();
                ex.drop_slot = tab_drag::drop_slot();
                let want_title = lock.as_deref().or_else(|| t.term.cwd());
                match (&mut ex.window_title, want_title) {
                    (Some(dst), Some(src)) => {
                        if dst.as_str() != src {
                            dst.clear();
                            dst.push_str(src);
                        }
                    }
                    (slot, Some(src)) => *slot = Some(src.to_owned()),
                    (slot, None) => *slot = None,
                }
                super::strip::fill_tab_shortcuts(titles.len(), &mut ex.tab_shortcuts);
                ex.exit_dot = exit_dot;
                ex.caption_x = Some(area_w - 3.0 * sm.caption_w);
                ex.layout = mica_render::frame::StripLayout {
                    tab_scroll: TAB_SCROLL.with(std::cell::Cell::get),
                };
                ex.pane_exit = pane_exit;
                ex.hover = HOVER_STRIP.with(std::cell::Cell::get);
                ex.zoomed = WINDOW_MAXIMIZED.get();
                ex.pane_zoomed = pane_zoomed;
                ex.broadcast_panes = broadcast_panes;
                ex.focus = FOCUS_PHASE.with(std::cell::Cell::get);
                ex.capsule_dx = capsule_dx_now();
                ex.drag = DRAG_TAB.with(std::cell::Cell::get).map(|i| {
                    (
                        i,
                        DRAG_SLOT.with(std::cell::Cell::get),
                        DRAG_X.with(std::cell::Cell::get),
                    )
                });
                TAB_DX.with(|d| {
                    let src = d.borrow();
                    ex.tab_dx.clear();
                    ex.tab_dx.extend_from_slice(&src);
                });
                ex.new_tab = super::strip::new_tab_progress();
                ex.close_tab = super::strip::close_tab_progress();
                // Phase A 更新胶囊:进程级 AVAILABLE_UPDATE → 本帧版本串
                // (原地复用容量);命中矩形同步进 TLS(NCHITTEST/点击共用)
                match (&mut ex.update_version, update::pill_version()) {
                    (Some(dst), Some(src)) => {
                        if dst.as_str() != src {
                            dst.clear();
                            dst.push_str(&src);
                        }
                    }
                    (slot, Some(src)) => *slot = Some(src),
                    (slot, None) => *slot = None,
                }
                update::set_pill_rect(mica_render::frame::update_pill_rect(area_w, &sm, &ex));
                STRIP_CACHE.with(|cache| {
                    strip_buf.extend_from_slice(cache.borrow_mut().get_borrowed(
                        &titles, strip_r, hint_r, &ui_m, &t.palette, &sm, &ex, atlas_key,
                    ))
                });
            });
        });
        // D28 hover 气泡:悬停链接的 URI overlay(锚点在 WM_MOUSEHOVER 记录)
        if let Some((url, hx, hy)) = HOVER_URL.with(|h| h.borrow().clone()) {
            strip_buf.extend(mica_render::frame::tooltip_quads(
                &url,
                hx,
                hy,
                &mut t.router,
                &t.metrics,
                &t.palette,
            ));
        }
        // 标签悬停 tooltip:完整标题(溢出截断的长标题在此可见)+
        // 徽标备注,复用 D28 气泡管线(锚点在 WM_MOUSEHOVER 记录)
        if let Some((text, hx, hy)) = &tab_tip {
            strip_buf.extend(mica_render::frame::tooltip_quads(
                text,
                *hx,
                *hy,
                &mut t.router,
                &t.metrics,
                &t.palette,
            ));
        }
        // #57 搜索:命中高亮 + 底部搜索条,收集进独立 overlay
        let mut search_overlay: Vec<mica_render::frame::CellInstance> = Vec::new();
        if SEARCH_PANE.get() != Some(focused_pane_id) {
            SEARCH_OPEN.set(false);
        }
        let search_open = SEARCH_OPEN.with(std::cell::Cell::get);
        let rename_open = RENAME_OPEN.with(std::cell::Cell::get);
        if search_open || rename_open {
            let offset = t.term.display_offset() as i32;
            let rows = t.rows as i32;
            let cur = SEARCH_IDX.with(std::cell::Cell::get);
            // P2-1:借用代替整表克隆。Ref 不能逃出 with 闭包,命中框在
            // 闭包内构建;标签文案只需 len/empty 两个标量,提前取出。
            let (m_len, m_empty) = if search_open {
                SEARCH_MATCHES.with(|m| {
                    let matches = m.borrow();
                    (matches.len(), matches.is_empty())
                })
            } else {
                (0, true)
            };
            let yellow = [
                t.palette.colors[3].r,
                t.palette.colors[3].g,
                t.palette.colors[3].b,
            ];
            let mk_quad = |x: f32, y: f32, w: f32, h: f32, c: [u8; 3]| {
                let p = mica_render::frame::CellInstance::pack_rgb(c);
                mica_render::frame::CellInstance::solid(x, y, w, h, p, p)
            };
            let pane_rect = rects
                .iter()
                .find(|(id, _)| *id == focused_pane_id)
                .map(|(_, r)| *r);
            if let Some(pr) = pane_rect {
                if search_open {
                    let mut cur_rect: Option<(f32, f32, f32, f32)> = None;
                    let min_line = -offset;
                    let max_line = rows - offset;
                    SEARCH_MATCHES.with(|m| {
                        let matches = m.borrow();
                        let start = matches.partition_point(|(line, _, _)| *line < min_line);
                        for (rel, (line, col, len)) in matches[start..].iter().enumerate() {
                            if *line >= max_line {
                                break;
                            }
                            let mi = start + rel;
                            let view = line + offset;
                            let (x, y, w) = (
                                pr.x + *col as f32 * t.metrics.cell_width,
                                pr.y + view as f32 * t.metrics.line_height,
                                *len as f32 * t.metrics.cell_width,
                            );
                            if mi == cur {
                                cur_rect = Some((x, y, w, t.metrics.line_height));
                            } else {
                                let lh = t.metrics.line_height;
                                let b = 2.0;
                                search_overlay.push(mk_quad(x, y, w, b, yellow));
                                search_overlay.push(mk_quad(x, y + lh - b, w, b, yellow));
                                search_overlay.push(mk_quad(x, y, b, lh, yellow));
                                search_overlay.push(mk_quad(x + w - b, y, b, lh, yellow));
                            }
                        }
                    });
                    if let Some((hx, hy, hw, hh)) = cur_rect {
                        let hl_cur = mica_render::frame::CellInstance::pack_rgb(yellow);
                        let ink_dark = mica_render::frame::CellInstance::pack_rgb([13, 13, 13]);
                        // RLE 背景兼容:不原地改写合并后的 row.bg,在 overlay 层画精准黄色底块
                        // 并重绘命中区间内的字形(黑墨黄底),仅扫描焦点 pane 的字形段。
                        search_overlay.push(mk_quad(hx, hy, hw, hh, yellow));
                        if let Some(batch) =
                            pane_batches.iter().find(|b| b.pane_id == focused_pane_id)
                        {
                            let [ox, oy] = batch.offset;
                            for inst in &batch.insts[batch.glyph_start..] {
                                let (ix, iy, iw, ih) = (
                                    inst.pos[0] + ox,
                                    inst.pos[1] + oy,
                                    inst.size[0],
                                    inst.size[1],
                                );
                                if ix < hx + hw && ix + iw > hx && iy < hy + hh && iy + ih > hy {
                                    let mut copy = *inst;
                                    copy.pos[0] = ix;
                                    copy.pos[1] = iy;
                                    if copy.is_glyph() {
                                        copy.fg = mica_render::frame::glyph_tint(
                                            ink_dark,
                                            (copy.flags()
                                                & mica_render::frame::INST_FLAG_COLOR_GLYPH)
                                                != 0,
                                        );
                                        copy.bg = hl_cur;
                                        search_overlay.push(copy);
                                    } else if ih <= 3.0 {
                                        copy.fg = ink_dark;
                                        copy.bg = ink_dark;
                                        search_overlay.push(copy);
                                    }
                                }
                            }
                        }
                    }
                }
                let (bar, button) = search_bar_geometry(pr, &t.metrics);
                let blend = |bg: u8, fg: u8| ((u16::from(bg) * 7 + u16::from(fg)) / 8) as u8;
                let (bg, fg) = (t.palette.bg, t.palette.fg);
                let bar_bg = [blend(bg.r, fg.r), blend(bg.g, fg.g), blend(bg.b, fg.b)];
                search_overlay.push(mk_quad(bar.x, bar.y, bar.w, bar.h, bar_bg));
                let q = if rename_open {
                    RENAME_QUERY.with(|q| q.borrow().clone())
                } else {
                    SEARCH_QUERY.with(|q| q.borrow().clone())
                };
                let label = if rename_open {
                    if q.is_empty() {
                        "rename: (输入新标题)".into()
                    } else {
                        format!("rename: {q}")
                    }
                } else if q.is_empty() {
                    "搜索当前分屏".into()
                } else if m_empty {
                    format!("本分屏 · 无结果 · {q}")
                } else {
                    format!("本分屏 · {}/{} · {q}", cur + 1, m_len)
                };
                let end = bar.x + bar.w;
                let labels = if rename_open {
                    vec![(label.as_str(), bar.x, end)]
                } else {
                    vec![
                        (label.as_str(), bar.x, end - 3.0 * button),
                        ("↑", end - 3.0 * button, end - 2.0 * button),
                        ("↓", end - 2.0 * button, end - button),
                        ("×", end - button, end),
                    ]
                };
                let ty = bar.y + 2.0;
                for (label, left, right) in labels {
                    let mut tx = left + 2.0;
                    for ch in label.chars() {
                        let g = <DwriteRouter as mica_render::font::router::GlyphRouter>::route(
                            &mut t.router,
                            ch,
                            mica_render::font::GlyphStyle::PLAIN,
                        );
                        if tx + g.offset_px[0] + g.size_px[0] > right
                            || ty + g.offset_px[1] + g.size_px[1] > bar.y + bar.h
                        {
                            break;
                        }
                        if g.size_px[0] > 0.0 {
                            search_overlay.push(mica_render::frame::CellInstance::glyph(
                                tx + g.offset_px[0],
                                ty + g.offset_px[1],
                                g.size_px[0],
                                g.size_px[1],
                                g.uv,
                                mica_render::frame::CellInstance::pack_rgb([
                                    t.palette.fg.r,
                                    t.palette.fg.g,
                                    t.palette.fg.b,
                                ]),
                                mica_render::frame::CellInstance::pack_rgb(bar_bg),
                                g.color,
                            ));
                        }
                        tx += g.size_px[0].max(t.metrics.cell_width);
                    }
                }
            }
        }
        strip_buf.extend(search_overlay);
        if broadcast_panes > 0 {
            strip_buf.extend(mica_render::frame::build_broadcast_frame(
                area_w,
                area_h + sh,
                sh,
                DPI_SCALE.get(),
                &broadcast_target_rects,
            ));
        }
        if palette::is_open()
            && let Some(t) = active.active_pane()
        {
            let pal_quads = palette::build_overlay(
                area_w,
                area_h + sh,
                sh,
                DPI_SCALE.get(),
                &t.palette,
                &mut t.router,
                &t.metrics,
            );
            strip_buf.extend(pal_quads);
        }
        strip_pane = focused_pane_id;
    });
    // ---- T05 分批绘制:一次取帧、一次 clear、每批各绑各的图集、一次 present。
    GPU.with(|g| {
        let mut gpu_guard = g.borrow_mut();
        let Some(gpu) = gpu_guard.as_mut() else {
            return;
        };
        if !gpu.renderer.begin_frame(&gpu.wgpu_surface, &gpu.config) {
            return;
        }
        for batch in &pane_batches {
            let (pane_id, scissor, insts) = (&batch.pane_id, &batch.scissor, &batch.insts);
            if insts.is_empty() || scissor.2 == 0 || scissor.3 == 0 {
                continue;
            }
            TABS.with(|tabs| {
                let guard = tabs.borrow();
                let Some(p) = guard
                    .iter()
                    .find(|tab| tab.panes.iter().any(|p| p.id == *pane_id))
                    .and_then(|tab| tab.panes.iter().find(|p| p.id == *pane_id))
                else {
                    return; // 批构建后 pane 已关:整批丢弃
                };
                gpu.renderer.set_atlas(&p.terminal.router.atlas());
                // #199 Part 2 / F2-07 两趟合成:Kitty Graphics / Sixel inline
                // images composited in z-order inside the same RenderPass,
                // clipped to this pane's scissor rect. 负 z(`under_text`)
                // 图像先于文本批绘制(文本叠加其上),其余保持在文本批之后
                // ——与 core 侧 `VisibleImage::under_text()` 的分层契约一致。
                // Zero overhead when the pane has no active images.
                let visible = if p.terminal.term.has_images() {
                    let mut v = p.terminal.term.visible_images();
                    v.sort_by_key(|v| (v.z_index, v.placement_id));
                    Some(v)
                } else {
                    None
                };
                if let Some(ref visible) = visible {
                    draw_image_pass(
                        &mut gpu.renderer,
                        *pane_id,
                        visible,
                        true,
                        Some(*scissor),
                        batch.offset,
                        batch.opacity,
                        p.terminal.metrics.cell_width,
                        p.terminal.metrics.line_height,
                        &p.terminal.term,
                    );
                }
                gpu.renderer.draw_batch_with_offset_and_opacity(
                    insts,
                    Some(*scissor),
                    batch.offset,
                    batch.opacity,
                );
                if let Some(ref visible) = visible {
                    draw_image_pass(
                        &mut gpu.renderer,
                        *pane_id,
                        visible,
                        false,
                        Some(*scissor),
                        batch.offset,
                        batch.opacity,
                        p.terminal.metrics.cell_width,
                        p.terminal.metrics.line_height,
                        &p.terminal.term,
                    );
                }
            });
        }
        // strip + 搜索 overlay:焦点图集,无 scissor(strip 在 pane 区外)
        let strip_insts = &strip_buf;
        if !strip_insts.is_empty() {
            TABS.with(|tabs| {
                let guard = tabs.borrow();
                let Some(p) = guard
                    .iter()
                    .find(|tab| tab.panes.iter().any(|p| p.id == strip_pane))
                    .and_then(|tab| tab.panes.iter().find(|p| p.id == strip_pane))
                else {
                    return;
                };
                gpu.renderer.set_atlas(&p.terminal.router.atlas());
                gpu.renderer.draw_batch(strip_insts, None);
            });
        }
        gpu.renderer.end_frame();
    });
    // 池归还:clear 保容量,下一帧 repack_into 直接复用
    for batch in pane_batches {
        return_inst_buf(batch.insts);
    }
    return_inst_buf(strip_buf);
}

/// F2-07:按 `VisibleImage::under_text()` 标记绘制图像子集(单趟)。
/// 负 z(z<0)批次在文本批**之前**调用、非负 z 批次在文本批**之后**
/// 调用,同一 RenderPass 内按提交序合成即得"文本叠加在图上"的分层。
#[allow(clippy::too_many_arguments)]
fn draw_image_pass(
    renderer: &mut Renderer,
    pane_id: u64,
    visible: &[mica_core::protocol::graphics::VisibleImage],
    under_text: bool,
    scissor: Option<(u32, u32, u32, u32)>,
    offset: [f32; 2],
    opacity: f32,
    cell_width: f32,
    line_height: f32,
    term: &mica_core::surface::Surface,
) {
    let [ox, oy] = offset;
    for vis in visible.iter().filter(|v| v.under_text() == under_text) {
        if let Some(stored) = term.image_data(vis.image_id) {
            let dest = [
                ox + vis.col as f32 * cell_width,
                oy + vis.row as f32 * line_height,
                vis.cols as f32 * cell_width,
                vis.rows as f32 * line_height,
            ];
            renderer.draw_stored_image(pane_id, stored, dest, scissor, opacity);
        }
    }
}

#[cfg(test)]
mod titlebar_perf {
    use super::*;
    use mica_render::frame::{StripExtras, StripMetrics};
    #[test]
    #[ignore = "CPU titlebar layout benchmark using DirectWrite"]
    fn titlebar_build_time() {
        let mut router =
            DwriteRouter::new_ui(11.0, &["Segoe UI", "Microsoft YaHei UI"], 600, None).unwrap();
        let mut hint_router =
            DwriteRouter::new_ui(9.625, &["Segoe UI", "Microsoft YaHei UI"], 600, None).unwrap();
        let sm = StripMetrics::default();
        let metrics = router.metrics();
        let palette = Palette::DEFAULT;
        for (name, title) in [
            ("short", "PowerShell".to_string()),
            ("long", "构建日志/Application/".repeat(256)),
        ] {
            let titles = [
                (title, true),
                ("tests".to_string(), false),
                ("docs".to_string(), false),
            ];
            let title_refs: Vec<(&str, bool)> = titles
                .iter()
                .map(|(s, active)| (s.as_str(), *active))
                .collect();
            for animated in [false, true] {
                let mut cache = mica_render::strip_cache::StripCache::default();
                let mut samples = Vec::new();
                for _ in 0..6 {
                    let start = std::time::Instant::now();
                    for i in 0..150 {
                        let extras = StripExtras {
                            caption_x: Some(840.0),
                            focus: if animated {
                                (i % 20) as f32 / 20.0
                            } else {
                                1.0
                            },
                            ..Default::default()
                        };
                        let mut out = Vec::new();
                        let key = {
                            let a = router.atlas();
                            (a.identity(), a.version())
                        };
                        out.extend_from_slice(cache.get(
                            &title_refs,
                            &mut router,
                            &mut hint_router,
                            &metrics,
                            &palette,
                            &sm,
                            extras,
                            key,
                        ));
                        std::hint::black_box(out);
                    }
                    samples.push(start.elapsed().as_nanos() / 150);
                }
                samples.remove(0);
                samples.sort_unstable();
                eprintln!(
                    "TITLEBAR {name} animated={animated} median_ns={}",
                    samples[2]
                );
            }
        }
    }
}
