//! Titlebar / tab-strip geometry, animations, hit-testing, hover tracking,
//! overflow scrolling, and tab title presentation.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;

thread_local! {
    static WINDOW_DRAGGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SHORTCUTS: RefCell<Option<(Keymap,Vec<Option<String>>)>> = const { RefCell::new(None) };
}

pub(super) fn set_window_dragging(dragging: bool) {
    if WINDOW_DRAGGING.replace(dragging) != dragging {
        draw_frame();
    }
}

pub(super) fn shortcuts_hidden() -> bool {
    WINDOW_DRAGGING.get() || DRAG_TAB.get().is_some() || tab_drag::drop_slot().is_some()
}

/// Show only numeric accelerators that actually select this tab.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn tab_shortcuts(count: usize) -> Vec<Option<String>> {
    let mut out = Vec::new();
    fill_tab_shortcuts(count, &mut out);
    out
}

/// 复用调用方 `Vec<Option<String>>` 与其内部 `String` 容量,避免每帧克隆 9 个快捷键标签。
pub(super) fn fill_tab_shortcuts(count: usize, out: &mut Vec<Option<String>>) {
    if shortcuts_hidden() {
        out.clear();
        return;
    }
    KEYMAP.with(|keys| {
        let keys = keys.borrow();
        SHORTCUTS.with(|memo| {
            let mut memo = memo.borrow_mut();
            if memo.as_ref().is_none_or(|(previous, _)| previous != &*keys) {
                let hints = (1..=9)
                    .map(|i| {
                        for mask in 1..16 {
                            let mods = Mods {
                                ctrl: mask & 1 != 0,
                                shift: mask & 2 != 0,
                                alt: mask & 4 != 0,
                                win: mask & 8 != 0,
                            };
                            if keys.lookup(mods, TriggerKey::Digit(i as u8))
                                == Some(Action::GotoTab(i as u8))
                            {
                                let mut label = String::new();
                                for (enabled, name) in [
                                    (mods.ctrl, "⌃"),
                                    (mods.shift, "⇧"),
                                    (mods.alt, "⎇"),
                                    (mods.win, "⊞"),
                                ] {
                                    if enabled {
                                        label.push_str(name);
                                    }
                                }
                                label.push(char::from(b'0' + i as u8));
                                return Some(label);
                            }
                        }
                        None
                    })
                    .collect::<Vec<_>>();
                *memo = Some((keys.clone(), hints));
            }
            let hints = &memo.as_ref().expect("shortcut cache initialized").1;
            out.truncate(count);
            for i in 0..count {
                let src = hints.get(i).and_then(|s| s.as_deref());
                if i < out.len() {
                    match (&mut out[i], src) {
                        (Some(dst), Some(s)) => {
                            if dst.as_str() != s {
                                dst.clear();
                                dst.push_str(s);
                            }
                        }
                        (slot, Some(s)) => *slot = Some(s.to_owned()),
                        (slot, None) => *slot = None,
                    }
                } else {
                    out.push(src.map(str::to_owned));
                }
            }
        })
    })
}

/// A split tab displays its highest-priority pane badge.
pub(super) fn fill_tab_badges(tabs: &[TabState], out: &mut Vec<mica_core::ipc::BadgeState>) {
    out.clear();
    out.extend(tabs.iter().map(|tab| {
        tab.panes
            .iter()
            .filter_map(|pane| pane.terminal.badge.as_ref())
            .map(|badge| badge.state)
            .max()
            .unwrap_or(mica_core::ipc::BadgeState::None)
    }));
}

/// 标签 tooltip 立即失效:点击标签(按下即消费,悬停语义结束)与拖拽
/// 重排(标签几何在动,旧锚点必然漂移)都不得残留旧位置的悬浮文案。
/// 有 tooltip 在挂时顺手重绘一帧。
pub(super) fn clear_tab_tooltip() {
    HOVER_TAB_TIP.with(|h| {
        if h.borrow_mut().take().is_some() {
            draw_frame();
        }
    });
}

/// 标签 tooltip 文案的格预算上限(格按单宽计,CJK/emoji 记 2 格);
/// 渲染层的像素预算(80 格)兜底吸收估算误差。
const TAB_TOOLTIP_CELL_BUDGET: usize = 72;

/// 标签悬停 tooltip 文案:完整标题;pane 徽标带非空备注时以 " · " 拼接
/// (多 pane 取优先级最高且有备注者)。渲染每帧现算——badge 清空后
/// 下一帧即回纯标题,不残留旧文案(单测锁定)。
/// 超长时**备注保全、标题让位**:标题在格预算内以 "…" 截断。
pub(super) fn tab_tooltip_text(title: &str, badges: &[mica_core::ipc::PaneBadge]) -> String {
    let note = badges
        .iter()
        .filter(|b| b.text.as_deref().is_some_and(|t| !t.is_empty()))
        .max_by_key(|b| b.state)
        .map(|b| b.text.clone().unwrap_or_default());
    match note {
        Some(text) => {
            let tail = format!(" · {text}");
            let budget = TAB_TOOLTIP_CELL_BUDGET.saturating_sub(tooltip_cells(&tail));
            format!("{}{tail}", fit_to_cells(title, budget))
        }
        None => fit_to_cells(title, TAB_TOOLTIP_CELL_BUDGET),
    }
}

/// 东亚宽字形启发式(终端栅格同义:CJK/emoji 记 2 格,其余 1 格)——
/// tooltip 预算估算够用,渲染层以真实字形宽度兜底。
fn tooltip_cells(text: &str) -> usize {
    text.chars()
        .map(|c| if is_wide_hint(c) { 2 } else { 1 })
        .sum()
}

fn is_wide_hint(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6)
        || (c as u32) > 0xFFFF // 非 BMP(emoji/扩展表意)按宽算
}

/// 标题在格预算内截断、以 "…" 收尾;预算不足时保底只出省略号,绝不空串。
fn fit_to_cells(text: &str, budget: usize) -> String {
    if tooltip_cells(text) <= budget {
        return text.to_string();
    }
    let mut cells = 0;
    let mut out = String::new();
    for c in text.chars() {
        let w = if is_wide_hint(c) { 2 } else { 1 };
        if cells + w + 1 > budget {
            break;
        }
        out.push(c);
        cells += w;
    }
    out.push('…');
    out
}

/// strip/顶栏运行时几何(DPI 缩放 + 用户配置单源,渲染与 hit-test 同取):
/// 150% 屏上物理常量曾致条高/× 与字体错位(2026-10-06 用户实测);
/// strip-* 配置键热重载时经 STRIP_CFG 生效(2026-10-12 全量可配)
pub(super) fn strip_metrics() -> mica_render::frame::StripMetrics {
    let mut metrics = STRIP_CFG.with(|cfg| {
        mica_render::frame::StripMetrics::from_scale_cfg(DPI_SCALE.get(), &cfg.borrow())
    });
    if WINDOW_MAXIMIZED.get() {
        let extra = metrics.title_maximized_extra_h;
        metrics.title_h += extra;
        metrics.h += extra;
    }
    metrics
}

/// 条总高(动态,2026-10-12):单标签隐藏第二行(上游 hasTabBar 同款;
/// strip-hide-single-tab = false 恒显)——终端区起点/命中上界都取此值;
/// 标签数跨 1↔2 时 draw_frame 的网格兜底重排自然跟进。读 TAB_COUNT
/// Cell(无借用):任意路径安全可调
pub(super) fn strip_h() -> f32 {
    let sm = strip_metrics();
    strip_h_for(&sm)
}

/// 复用已算好的 `StripMetrics` 计算当前条高(含 1→2 / 2→1 过渡高度),避免每帧重复解析配置。
pub(super) fn strip_h_for(sm: &mica_render::frame::StripMetrics) -> f32 {
    let final_h = strip_h_final_for(sm);
    // 1→2 入场:第二行随同一进度从零展开。网格/PTY 在入场开始即按
    // 终态切换(见 strip_h_final),这里只做视觉位移——不逐帧 resize。
    if let Some((_, p)) = new_tab_progress()
        && TAB_COUNT.with(std::cell::Cell::get) == 2
    {
        return sm.title_h + (final_h - sm.title_h) * p;
    }
    // 2→1 关闭收起:第二行从全高平滑收拢至标题行(同上,PTY 一次性切终态)。
    if let Some((_, p)) = close_tab_progress()
        && TAB_COUNT.with(std::cell::Cell::get) == 1
        && sm.hide_single
    {
        return sm.title_h + (sm.h - sm.title_h) * (1.0 - p);
    }
    final_h
}

/// 网格/PTY 换算用的终态条高(单行/双行的二值,与动画无关)。
pub(super) fn strip_h_final() -> f32 {
    let sm = strip_metrics();
    strip_h_final_for(&sm)
}

pub(super) fn strip_h_final_for(sm: &mica_render::frame::StripMetrics) -> f32 {
    if TAB_COUNT.with(std::cell::Cell::get) <= 1 && sm.hide_single {
        sm.title_h
    } else {
        sm.h
    }
}

// 单调时钟(动画用):线程本地原点,CAPS_T0 存相对此刻的秒数,取差即
// 经过时间——Instant 不能进 const Cell,这是等价物
thread_local! {
    static CLOCK0: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    /// 新增标签入场(2026-12-02 定稿):(进入中标签下标, CLOCK0 起点秒)。
    /// 默认 200ms(libadwaita 新页节奏),显式 strip-animation-duration
    /// 覆盖,0 = 直达终态;拖拽/关闭/热重载取消。
    static NEW_TAB: std::cell::Cell<Option<(usize, f64)>> = const { std::cell::Cell::new(None) };
    /// 关闭标签收起(对称于 NEW_TAB):(被关标签原槽位 0..=TAB_COUNT, CLOCK0 起点秒)。
    /// 共用入场时长(0 = 直达终态);新建/拖拽/热重载取消。
    static CLOSE_TAB: std::cell::Cell<Option<(usize, f64)>> = const { std::cell::Cell::new(None) };
}

/// 同一帧的 strip 槽位动画快照(入场/关闭互斥,供命中与关闭按钮同源复用)。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum StripAnim {
    New(usize, f32),
    Close(usize, f32),
}

pub(super) fn strip_anim_snapshot() -> Option<StripAnim> {
    if let Some((idx, p)) = new_tab_progress() {
        Some(StripAnim::New(idx, p))
    } else {
        close_tab_progress().map(|(slot, p)| StripAnim::Close(slot, p))
    }
}

fn now_secs() -> f64 {
    CLOCK0.with(|c| {
        let t0 = c.get().unwrap_or_else(|| {
            let n = std::time::Instant::now();
            c.set(Some(n));
            n
        });
        t0.elapsed().as_secs_f64()
    })
}

/// 活跃标签胶囊当前横移量(动画值):ease-out cubic;时长可配
/// (strip-animation-duration,0 = 关);过期 = 0
pub(super) fn capsule_dx_now() -> f32 {
    let t0 = CAPS_T0.with(std::cell::Cell::get);
    if t0 < 0.0 {
        return 0.0;
    }
    let dur = STRIP_CFG.with(|c| c.borrow().anim_ms).max(1.0) / 1000.0;
    let k = (((now_secs() - t0) as f32) / dur).clamp(0.0, 1.0);
    let ease = 1.0 - (1.0 - k).powi(3);
    CAPS_START.with(std::cell::Cell::get) * (1.0 - ease)
}

/// 新增标签入场时长:显式 `strip-new-tab-animation-duration` 优先,
/// 其次兼容显式 `strip-animation-duration`,否则默认 200ms。
pub(super) fn new_tab_anim_ms() -> f32 {
    STRIP_CFG.with(|c| {
        let cfg = c.borrow();
        if cfg.new_tab_anim_explicit {
            cfg.new_tab_anim_ms
        } else if cfg.anim_explicit {
            cfg.anim_ms
        } else {
            cfg.new_tab_anim_ms
        }
    })
}

/// 武装新增标签入场(时长 0 = 不武装,调用方回落胶囊滑动)。
pub(super) fn arm_new_tab(index: usize) {
    cancel_close_tab();
    if new_tab_anim_ms() <= 0.0 {
        return;
    }
    CAPS_T0.set(-1.0);
    NEW_TAB.with(|n| n.set(Some((index, now_secs()))));
    ensure_anim_timer();
}

pub(super) fn cancel_new_tab() {
    NEW_TAB.with(|n| n.set(None));
}

/// 当前入场 (下标, 缓动进度);到期或下标越界(动画中被关掉)自动作废。
pub(super) fn new_tab_progress() -> Option<(usize, f32)> {
    let (idx, t0) = NEW_TAB.with(std::cell::Cell::get)?;
    let ms = new_tab_anim_ms();
    let t = ((now_secs() - t0) * 1000.0) as f32 / ms.max(1.0);
    if t >= 1.0 || idx >= TAB_COUNT.with(std::cell::Cell::get) {
        NEW_TAB.with(|n| n.set(None));
        return None;
    }
    Some((idx, mica_render::frame::ease_css(t)))
}

/// 武装关闭标签收起(时长 0 = 不武装,调用方回落胶囊滑动)。
pub(super) fn arm_close_tab(closed_slot: usize) {
    cancel_new_tab();
    if new_tab_anim_ms() <= 0.0 {
        return;
    }
    CAPS_T0.set(-1.0);
    CLOSE_TAB.with(|c| c.set(Some((closed_slot, now_secs()))));
    ensure_anim_timer();
}

pub(super) fn cancel_close_tab() {
    CLOSE_TAB.with(|c| c.set(None));
}

/// 当前关闭收起 (原槽位, 缓动进度);到期或槽位越界自动作废。
pub(super) fn close_tab_progress() -> Option<(usize, f32)> {
    let (slot, t0) = CLOSE_TAB.with(std::cell::Cell::get)?;
    let ms = new_tab_anim_ms();
    let t = ((now_secs() - t0) * 1000.0) as f32 / ms.max(1.0);
    if t >= 1.0 || slot > TAB_COUNT.with(std::cell::Cell::get) {
        CLOSE_TAB.with(|c| c.set(None));
        return None;
    }
    Some((slot, mica_render::frame::ease_css(t)))
}

/// 起一次胶囊滑动(切换/新建/关闭标签后调用):从旧活跃位滑到新活跃位
pub(super) fn prime_capsule_slide(old_idx: usize, new_idx: usize) {
    if old_idx == new_idx || STRIP_CFG.with(|c| c.borrow().anim_ms) <= 0.0 {
        return; // 动画关闭(strip-animation-duration = 0)
    }
    let sm = strip_metrics();
    let area_w = GPU
        .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
        .unwrap_or(0.0);
    let n = TAB_COUNT.with(std::cell::Cell::get).max(1);
    let w = mica_render::frame::tab_w_now(n, area_w, &sm);
    let dx = (old_idx as f32 - new_idx as f32) * (w + sm.tab_gap);
    CAPS_START.with(|c| c.set(dx));
    CAPS_T0.with(|t| t.set(now_secs()));
}

/// 拖拽排列:被拖标签占 slot,其余按原序填空(与渲染层同构)
pub(super) fn tab_order(n: usize, di: usize, slot: usize) -> Vec<usize> {
    if di >= n {
        return (0..n).collect();
    }
    let mut v: Vec<usize> = (0..n).filter(|i| *i != di).collect();
    v.insert(slot.min(v.len()), di);
    v
}

/// 武装 strip 动画定时器(timer 5,15ms):有动画在跑时反复调用无害
pub(super) fn ensure_anim_timer() {
    if let Some(slot) = SHARED_HWND.with(|s| s.borrow().clone())
        && let Some(raw) = *slot.lock().unwrap_or_else(|e| e.into_inner())
    {
        // SAFETY: 哨兵非空即窗口存活(run() 退出序先置 None)
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                Some(windows::Win32::Foundation::HWND(raw as _)),
                5,
                15,
                None,
            );
        }
    }
}

/// strip 动推进一步(timer 5,15ms):focus 相位渐近 + 胶囊滑移衰减;
/// 返回 true = 还有动画在跑(timer 续命),false = 全部到位(可停表)
pub(super) fn strip_anim_step() -> bool {
    let mut busy = false;
    // focus 渐近(默认 150ms;strip-focus-animation-duration 可配,0 = 直达)
    let fp = FOCUS_PHASE.with(std::cell::Cell::get);
    let ft = FOCUS_TARGET.with(std::cell::Cell::get);
    let ms = STRIP_CFG.with(|c| c.borrow().focus_ms);
    if (fp - ft).abs() > 0.004 && ms > 0.0 {
        let step = 0.015 / (ms / 1000.0);
        let nf = if fp < ft {
            (fp + step).min(ft)
        } else {
            (fp - step).max(ft)
        };
        FOCUS_PHASE.with(|f| f.set(nf));
        busy = true;
    } else if fp != ft {
        FOCUS_PHASE.with(|f| f.set(ft));
    }
    // 胶囊:由时间驱动,只在未到期时算忙
    let t0 = CAPS_T0.with(std::cell::Cell::get);
    if t0 >= 0.0 && capsule_dx_now().abs() > 0.5 {
        busy = true;
    } else if t0 >= 0.0 {
        CAPS_T0.with(|t| t.set(-1.0));
    }
    // 新增标签入场 / 关闭标签收起:进度推进中即忙(timer 续命)
    if new_tab_progress().is_some() || close_tab_progress().is_some() {
        busy = true;
    }
    // 邻位滑移:指数衰减(15ms 一拍 ×0.72 ≈ 105ms 收敛),全落定即停
    TAB_DX.with(|d| {
        let mut d = d.borrow_mut();
        if d.iter().any(|v| v.abs() > 0.5) {
            for v in d.iter_mut() {
                *v *= 0.72;
            }
            busy = true;
        } else {
            d.clear();
        }
    });
    busy
}

/// 单个标签在标签空间(相对 `tabs_x0 - shift`)的 `(左缘, 宽度)`。
/// 渲染、`strip_hit` 与关闭按钮命中同源取此几何,避免入场/关闭动画中途点击
/// 标签正文时因终态等宽坐标错位而误关标签。
pub(super) fn tab_slot_span(
    idx: usize,
    n: usize,
    area_w: f32,
    sm: &mica_render::frame::StripMetrics,
    anim: Option<StripAnim>,
) -> (f32, f32) {
    match anim {
        Some(StripAnim::New(entering, p)) if entering < n => {
            let (w_enter, w_rest, enter_gap) =
                mica_render::frame::anim_tab_geometry(n, area_w, sm, entering, p);
            let mut cursor = 0.0f32;
            for i in 0..n {
                let (w, gap) = if i == entering {
                    (w_enter, enter_gap)
                } else {
                    (w_rest, sm.tab_gap)
                };
                if i == idx {
                    return (cursor, w);
                }
                cursor += w + gap;
            }
        }
        Some(StripAnim::Close(closed_slot, p)) if closed_slot <= n => {
            let (w_closing, w_rest, closing_gap) =
                mica_render::frame::close_tab_geometry(n, area_w, sm, p);
            let mut cursor = 0.0f32;
            for i in 0..n {
                if i == closed_slot {
                    cursor += w_closing + closing_gap;
                }
                if i == idx {
                    return (cursor, w_rest);
                }
                cursor += w_rest + sm.tab_gap;
            }
        }
        _ => {}
    }
    let w = mica_render::frame::tab_w_now(n, area_w, sm);
    (idx as f32 * (w + sm.tab_gap), w)
}

/// 判断点击是否在指定标签的 `×` 关闭区内(使用与本次 `strip_hit` 同一帧的
/// `anim` 快照,杜绝动画边界处的时序漂移与误关)。
pub(super) fn hit_tab_close(
    px: i32,
    idx: usize,
    n: usize,
    area_w: f32,
    sm: &mica_render::frame::StripMetrics,
    scroll: i32,
    anim: Option<StripAnim>,
) -> bool {
    let (slot_left, slot_w) = tab_slot_span(idx, n, area_w, sm, anim);
    if slot_w < sm.tab_close_w {
        return false;
    }
    let shift = scroll as f32 * sm.tab_min_w;
    let local = px as f32 + shift - mica_render::frame::tabs_x0(sm) - slot_left;
    local >= 0.0 && local < sm.tab_close_w
}

/// strip 命中(双行形制,#39 起含溢出箭头):Some(StripTabHit) = 第二行
/// 的标签/加号/箭头;None = 第一行(标题/caption = 拖拽或系统钮)或终端区
/// (单标签时第二行整行隐藏,上界取动态 strip_h)。
/// 布局常量单源在 frame(tabs_x0/plus_x/tab_w_now/arrow_w)。
pub(super) fn strip_hit(px: i32, py: i32) -> Option<mica_render::frame::StripTabHit> {
    strip_hit_with_anim(px, py, strip_anim_snapshot())
}

pub(super) fn strip_hit_with_anim(
    px: i32,
    py: i32,
    anim_raw: Option<StripAnim>,
) -> Option<mica_render::frame::StripTabHit> {
    use mica_render::frame::StripTabHit;
    let sm = strip_metrics();
    let final_h = strip_h_final();
    let cur_h = match anim_raw {
        Some(StripAnim::New(_, p)) if TAB_COUNT.with(std::cell::Cell::get) == 2 => {
            sm.title_h + (final_h - sm.title_h) * p
        }
        Some(StripAnim::Close(_, p))
            if TAB_COUNT.with(std::cell::Cell::get) == 1 && sm.hide_single =>
        {
            sm.title_h + (sm.h - sm.title_h) * (1.0 - p)
        }
        _ => final_h,
    };
    if py < 0 || py as f32 >= cur_h {
        return None; // 不在 strip 区
    }
    if (py as f32) < sm.title_h {
        return None; // 第一行:标题/caption(点击 = 拖拽或系统钮,非客户区)
    }
    // 第二行:固定视口坐标的加号/溢出箭头优先,再在标签可视域内换算滚动后的标签槽
    let area_w = GPU
        .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
        .unwrap_or(0.0);
    let n = TABS.with(|tabs| tabs.borrow().len());
    let x = px.max(0) as f32;
    let p_x = mica_render::frame::plus_x(area_w, &sm);
    if x >= p_x && x < p_x + sm.plus_w {
        return Some(StripTabHit::Plus);
    }
    let w = mica_render::frame::tab_w_now(n, area_w, &sm);
    let span = w + sm.tab_gap;
    let right = mica_render::frame::tabs_right(area_w, &sm);
    // 溢出才显箭头(与渲染同判据);箭头绘制在固定屏幕坐标 [2k, 2k+arrow_w) /
    // [right-arrow_w, right),不随 TAB_SCROLL 偏移
    if mica_render::frame::tab_scroll_max(n, area_w, &sm) > 0 {
        if x >= 2.0 * sm.k && x < 2.0 * sm.k + sm.arrow_w {
            return Some(StripTabHit::ArrowLeft);
        }
        if x >= right - sm.arrow_w && x < right {
            return Some(StripTabHit::ArrowRight);
        }
    }
    let x0 = mica_render::frame::tabs_x0(&sm);
    if x < x0 || x >= right {
        return None;
    }
    let shift = TAB_SCROLL.with(std::cell::Cell::get) as f32 * sm.tab_min_w;
    let local = x + shift - x0;
    // 入场/关闭期间逐格宽度或占位不等:按实际几何走格,与渲染同源
    match anim_raw {
        Some(StripAnim::New(entering, p)) if entering < n => {
            let (w_enter, w_rest, enter_gap) =
                mica_render::frame::anim_tab_geometry(n, area_w, &sm, entering, p);
            let mut cursor = 0.0f32;
            for i in 0..n {
                let end = cursor
                    + if i == entering {
                        w_enter + enter_gap
                    } else {
                        w_rest + sm.tab_gap
                    };
                if local >= cursor && local < end {
                    return Some(StripTabHit::Tab(i));
                }
                cursor = end;
            }
            return None;
        }
        Some(StripAnim::Close(closed_slot, p)) if closed_slot <= n => {
            let (w_closing, w_rest, closing_gap) =
                mica_render::frame::close_tab_geometry(n, area_w, &sm, p);
            let mut cursor = 0.0f32;
            for i in 0..n {
                if i == closed_slot {
                    let gap_end = cursor + w_closing + closing_gap;
                    if local >= cursor && local < gap_end {
                        return None; // 收起中的空槽不得误命中邻位标签
                    }
                    cursor = gap_end;
                }
                let end = cursor + w_rest + sm.tab_gap;
                if local >= cursor && local < end {
                    return Some(StripTabHit::Tab(i));
                }
                cursor = end;
            }
            return None;
        }
        _ => {}
    }
    let idx = (local / span).floor();
    if idx >= 0.0 && (idx as usize) < n {
        Some(StripTabHit::Tab(idx as usize))
    } else {
        None
    }
}

/// strip 悬停命中(2026-10 UI 对标):第一行 = caption 三键(右端),
/// 第二行 = 标签/加号。与 strip_hit 同几何单源。
pub(super) fn strip_hover_at(px: i32, py: i32) -> mica_render::frame::StripHover {
    use mica_render::frame::{CaptionBtn, StripHover};
    let mut h = StripHover::default();
    let sm = strip_metrics();
    if py < 0 || py as f32 >= strip_h() {
        return h;
    }
    if (py as f32) < sm.title_h {
        let w = GPU
            .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as i32))
            .unwrap_or(0);
        let left = w - (sm.caption_w * 3.0) as i32;
        if px >= left {
            h.caption = Some(match ((px - left) as f32 / sm.caption_w) as i32 {
                0 => CaptionBtn::Min,
                1 => CaptionBtn::Max,
                _ => CaptionBtn::Close,
            });
        }
        return h;
    }
    match strip_hit(px, py) {
        Some(mica_render::frame::StripTabHit::Tab(i)) => h.tab = Some(i),
        Some(mica_render::frame::StripTabHit::Plus) => h.plus = true,
        Some(mica_render::frame::StripTabHit::ArrowLeft) => h.arrow_l = true,
        Some(mica_render::frame::StripTabHit::ArrowRight) => h.arrow_r = true,
        None => {}
    }
    h
}

/// NC 悬停离开武装(TME_NONCLIENT):caption 按钮区被 NCHITTEST 判为非客户
/// 区,离开事件是 WM_NCMOUSELEAVE 而非 WM_MOUSELEAVE
pub(super) fn arm_nc_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_NONCLIENT | TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: OS 追踪注册;失败只是收不到 NC leave,悬停态由下一帧覆盖
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// 标签溢出滚动调整(T8):步进 1 个标签宽,clamp 到 [0, max];返回是否变化。
/// 可视域 = tabs_x0 到 tabs_right(第二行,"+" 左缘)。
pub(super) fn tab_scroll_adjust(delta: i32) -> bool {
    let area_w = GPU
        .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
        .unwrap_or(0.0);
    let sm = strip_metrics();
    let n = TABS.with(|tabs| tabs.borrow().len());
    let max = mica_render::frame::tab_scroll_max(n, area_w, &sm);
    let old = TAB_SCROLL.with(std::cell::Cell::get);
    let new = old.saturating_add(delta).clamp(0, max);
    if new != old {
        TAB_SCROLL.with(|s| s.set(new));
        true
    } else {
        false
    }
}

/// 活跃标签滚入可视区(T8 自动跟随):切换/新建标签时调用。
pub(super) fn tab_follow_active() {
    let area_w = GPU
        .with(|g| g.borrow().as_ref().map(|gpu| gpu.config.width as f32))
        .unwrap_or(0.0);
    let sm = strip_metrics();
    let n = TABS.with(|tabs| tabs.borrow().len());
    let cur = TAB_SCROLL.get();
    let want = mica_render::frame::tab_follow_scroll(n, ACTIVE.get(), cur, area_w, &sm);
    TAB_SCROLL.set(want);
}

/// 标签显示名(#81 导出文件名用):手动重命名锁定(F10-07)优先,
/// 其次 TITLE_LOCK,回退标签自身标题
pub(super) fn tab_title_safe(tab: &TabState) -> String {
    if let Some(pinned) = pinned_title_of_tab(tab) {
        return pinned;
    }
    TITLE_LOCK
        .with(|t| t.borrow().clone())
        .unwrap_or_else(|| tab.title.clone())
}

/// 标题呈现(Ghostty 语义的 Windows 适配):OSC 0/2 原样信任(Ghostty 的
/// shell 集成会发 user@host:cwd 这类好标题);Windows shell 常发裸 exe
/// 路径(PowerShell 默认),取 basename 去扩展——与 Ghostty direct
/// command 取 argv[0] 同一意图:标题=正在跑的程序名。
/// 命令行形态(bundled ConPTY 的 conhost 会把 title 设为完整命令行,
/// 如 "cmd.exe /Q /K"):按**首 token**判定可执行形态再取 basename,
/// 否则 "/Q" 的斜杠会把 basename 切到参数上。
pub(super) fn pretty_title(raw: &str) -> String {
    let t = raw.trim();
    let lower = t.to_ascii_lowercase();
    let cut = [".exe", ".cmd", ".bat"]
        .iter()
        .filter_map(|ext| lower.find(ext))
        .min();
    match cut {
        // 扩展名固定 4 个 ASCII 字节,按字节切片兼容大写 .EXE/.CMD/.BAT
        Some(idx) if idx + 4 <= t.len() => {
            let exe = &t[..idx + 4];
            let base = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
            base[..base.len() - 4].to_string()
        }
        _ => t.to_string(),
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    #[test]
    fn moving_any_window_hides_hints_until_move_finishes() {
        let original = KEYMAP.with(|keys| keys.replace(Settings::default().keymap));
        for count in [1, 5] {
            assert_eq!(tab_shortcuts(count).len(), count);
            set_window_dragging(true);
            assert!(tab_shortcuts(count).is_empty());
            set_window_dragging(true);
            assert!(tab_shortcuts(count).is_empty());
            set_window_dragging(false);
            assert_eq!(tab_shortcuts(count).len(), count);
        }
        KEYMAP.with(|keys| {
            keys.replace(original);
        });
    }

    #[test]
    fn dragging_a_tab_suppresses_its_accelerator_hints() {
        let original = KEYMAP.with(|keys| keys.replace(Settings::default().keymap));
        DRAG_TAB.set(Some(0));
        assert!(tab_shortcuts(2).is_empty());
        DRAG_TAB.set(None);
        assert_eq!(
            tab_shortcuts(2),
            vec![Some("⌃⇧1".into()), Some("⌃⇧2".into())]
        );
        KEYMAP.with(|keys| {
            keys.replace(original);
        });
    }

    #[test]
    fn accelerators_follow_enabled_numeric_bindings() {
        let original = KEYMAP.with(|keys| keys.replace(Settings::default().keymap));
        assert_eq!(
            tab_shortcuts(2),
            vec![Some("⌃⇧1".into()), Some("⌃⇧2".into())]
        );
        KEYMAP.with(|keys| keys.borrow_mut().clear());
        assert_eq!(tab_shortcuts(2), vec![None, None]);
        let trigger = mica_core::keymap::parse_trigger("alt+1").unwrap();
        KEYMAP.with(|keys| keys.borrow_mut().bind(trigger, Action::GotoTab(1)));
        assert_eq!(tab_shortcuts(2), vec![Some("⎇1".into()), None]);
        KEYMAP.with(|keys| {
            keys.replace(original);
        });
    }

    #[test]
    fn tab_tooltip_appends_badge_note_then_clears_back_to_title() {
        use mica_core::ipc::{BadgeState, PaneBadge};
        let badge =
            |state, text: Option<&str>| PaneBadge::new(state, text.map(str::to_owned), false);
        // 无徽标 = 纯标题
        assert_eq!(tab_tooltip_text("PowerShell", &[]), "PowerShell");
        // 备注为空(state=none 已不入库,空 text 同样不拼)
        assert_eq!(
            tab_tooltip_text("PowerShell", &[badge(BadgeState::Idle, None)]),
            "PowerShell"
        );
        assert_eq!(
            tab_tooltip_text("PowerShell", &[badge(BadgeState::Idle, Some(""))]),
            "PowerShell"
        );
        // 带备注拼接
        assert_eq!(
            tab_tooltip_text("PowerShell", &[badge(BadgeState::Running, Some("构建中"))]),
            "PowerShell · 构建中"
        );
        // 多 pane:取优先级最高且有备注者(attention > running)
        assert_eq!(
            tab_tooltip_text(
                "Mica",
                &[
                    badge(BadgeState::Running, Some("构建中")),
                    badge(BadgeState::Attention, Some("待审批")),
                ]
            ),
            "Mica · 待审批"
        );
        // 高优先级 pane 无备注时不抢低优先级的备注
        assert_eq!(
            tab_tooltip_text(
                "Mica",
                &[
                    badge(BadgeState::Attention, None),
                    badge(BadgeState::Running, Some("构建中")),
                ]
            ),
            "Mica · 构建中"
        );
        // 清空 badge(IPC state=none 把 pane.badge 置 None)→ 立即回纯标题
        assert_eq!(tab_tooltip_text("PowerShell", &[]), "PowerShell");
    }

    #[test]
    fn tab_tooltip_truncates_title_but_never_the_badge_note() {
        use mica_core::ipc::{BadgeState, PaneBadge};
        let badge = || PaneBadge::new(BadgeState::Running, Some("构建中".into()), false);
        // 40 个中文标题 = 80 格,远超 72 格预算;备注 " · 构建中" = 9 格
        // → 标题预算 63 格 = 31 个中文 + "…"
        let title: String = "标".repeat(40);
        let got = tab_tooltip_text(&title, &[badge()]);
        assert!(got.ends_with(" · 构建中"), "备注必须保全: {got}");
        let head = &got[..got.len() - " · 构建中".len()];
        assert_eq!(head.chars().count(), 32, "31 个字 + 省略号");
        assert!(head.starts_with('标'));
        assert!(head.ends_with('…'));
        // 无备注:标题独自享满预算(72 格 = 35 个中文 + "…")
        let got = tab_tooltip_text(&title, &[]);
        assert_eq!(got.chars().count(), 36);
        assert!(got.ends_with('…'));
        // ASCII 长标题按 1 格计:71 字 + "…"
        let got = tab_tooltip_text(&"a".repeat(200), &[]);
        assert_eq!(got.chars().count(), 72);
        assert!(got.ends_with('…'));
        // 短文本原样,无省略号
        assert_eq!(
            tab_tooltip_text("PowerShell", &[badge()]),
            "PowerShell · 构建中"
        );
    }

    #[test]
    fn new_tab_entrance_arms_cancels_and_invalidates() {
        // 入场状态机:武装即有缓动进度;取消即刻无;下标越界(动画中
        // 关掉目标标签)自动作废;显式 0ms 不武装(直达终态)。
        TAB_COUNT.with(|c| c.set(3));
        cancel_new_tab();
        assert_eq!(new_tab_progress(), None);
        arm_new_tab(2);
        let (idx, p) = new_tab_progress().expect("armed");
        assert_eq!(idx, 2);
        assert!(p > 0.0 && p < 1.0, "缓动进度在 (0,1),得 {p}");
        cancel_new_tab();
        assert_eq!(new_tab_progress(), None);
        arm_new_tab(9);
        assert_eq!(new_tab_progress(), None, "越界下标自动作废");
        // 0ms:不武装(调用方回落胶囊滑动)
        TAB_COUNT.with(|c| c.set(3));
        STRIP_CFG.with(|c| {
            c.borrow_mut().anim_explicit = true;
            c.borrow_mut().anim_ms = 0.0;
        });
        arm_new_tab(0);
        assert_eq!(new_tab_progress(), None);
        // 还原全局状态(其他测试不受扰)
        STRIP_CFG.with(|c| {
            c.borrow_mut().anim_explicit = false;
            c.borrow_mut().anim_ms = 120.0;
        });
        cancel_new_tab();
        TAB_COUNT.with(|c| c.set(0));
    }

    #[test]
    fn tab_tooltip_clears_immediately_and_idempotently() {
        // 点击标签(WM_LBUTTONDOWN 按下即消费)与拖拽重排开始
        // (tab_drag::begin)都调 clear_tab_tooltip:旧锚点不得残留。
        HOVER_TAB_TIP.with(|h| *h.borrow_mut() = Some((0, 2, 5.0, 5.0)));
        clear_tab_tooltip();
        assert_eq!(HOVER_TAB_TIP.with(|h| *h.borrow()), None);
        // 幂等:无 tooltip 在挂时再清零不出错、不重绘
        clear_tab_tooltip();
        assert_eq!(HOVER_TAB_TIP.with(|h| *h.borrow()), None);
    }

    #[test]
    fn clicking_tab_body_during_entrance_animation_never_hits_close_zone() {
        let sm = mica_render::frame::StripMetrics::from_scale(1.0);
        let area_w = 1000.0;
        let n = 3;
        // 插入中间标签 1,进度 p=0.2 时旧算法会把标签 2 正文错判为关闭区
        let anim = Some(StripAnim::New(1, 0.2));
        let final_w = mica_render::frame::tab_w_now(n, area_w, &sm);
        let buggy_close_x = (mica_render::frame::tabs_x0(&sm)
            + 2.0 * (final_w + sm.tab_gap)
            + sm.tab_close_w * 0.5) as i32;
        assert!(
            !hit_tab_close(buggy_close_x, 2, n, area_w, &sm, 0, anim),
            "终态关闭区横坐标 {buggy_close_x} 在动画期间位于标签 2 正文内,不得误关"
        );
        // 真正点在动画期标签 2 的左缘 × 上时才命中关闭
        let (slot2_left, _) = tab_slot_span(2, n, area_w, &sm, anim);
        let real_close_x =
            (mica_render::frame::tabs_x0(&sm) + slot2_left + sm.tab_close_w * 0.5) as i32;
        assert!(hit_tab_close(real_close_x, 2, n, area_w, &sm, 0, anim));
        // 尚未展开到关闭按钮宽度的入场标签不得误关
        let (slot1_left, slot1_w) = tab_slot_span(1, n, area_w, &sm, Some(StripAnim::New(1, 0.02)));
        assert!(slot1_w < sm.tab_close_w);
        let entering_x = (mica_render::frame::tabs_x0(&sm) + slot1_left + 1.0) as i32;
        assert!(!hit_tab_close(
            entering_x,
            1,
            n,
            area_w,
            &sm,
            0,
            Some(StripAnim::New(1, 0.02))
        ));
    }

    #[test]
    fn close_tab_animation_arms_cancels_invalidates_and_animates_two_to_one_height() {
        TAB_COUNT.with(|c| c.set(2));
        cancel_new_tab();
        cancel_close_tab();
        assert_eq!(close_tab_progress(), None);

        // 武装关闭动画同时取消进行中的入场动画
        arm_new_tab(1);
        assert!(new_tab_progress().is_some());
        arm_close_tab(1);
        assert_eq!(new_tab_progress(), None);
        let (slot, p) = close_tab_progress().expect("close anim armed");
        assert_eq!(slot, 1);
        assert!(p > 0.0 && p < 1.0, "缓动进度在 (0,1),得 {p}");

        // 新建入场反向取消关闭动画
        arm_new_tab(0);
        assert_eq!(close_tab_progress(), None);
        cancel_new_tab();

        // 2→1 隐藏单标签模式:strip_h 处于 (title_h, h) 之间
        TAB_COUNT.with(|c| c.set(1));
        arm_close_tab(1);
        let sm = strip_metrics();
        assert!(sm.hide_single);
        let h = strip_h();
        assert!(
            h > sm.title_h && h < sm.h,
            "2→1 收起期间 strip_h 应在 ({}, {}) 内, 得 {h}",
            sm.title_h,
            sm.h
        );

        // 槽位越界自动作废
        arm_close_tab(5);
        assert_eq!(close_tab_progress(), None);

        // 显式 0ms 不武装
        TAB_COUNT.with(|c| c.set(2));
        STRIP_CFG.with(|c| {
            c.borrow_mut().anim_explicit = true;
            c.borrow_mut().anim_ms = 0.0;
        });
        arm_close_tab(0);
        assert_eq!(close_tab_progress(), None);

        // 还原全局状态
        STRIP_CFG.with(|c| {
            c.borrow_mut().anim_explicit = false;
            c.borrow_mut().anim_ms = 120.0;
        });
        cancel_close_tab();
        cancel_new_tab();
        TAB_COUNT.with(|c| c.set(0));
    }

    #[test]
    fn close_tab_hit_geometry_matches_collapsing_slot_and_prevents_misclose() {
        let sm = mica_render::frame::StripMetrics::from_scale(1.0);
        let area_w = 1000.0;
        let n = 2; // 原 3 标签关掉中间槽位 1,现剩 0/1 两个标签
        let anim = Some(StripAnim::Close(1, 0.2));
        let (slot0_left, slot0_w) = tab_slot_span(0, n, area_w, &sm, anim);
        let (slot1_left, slot1_w) = tab_slot_span(1, n, area_w, &sm, anim);
        let (w_closing, w_rest, closing_gap) =
            mica_render::frame::close_tab_geometry(n, area_w, &sm, 0.2);
        assert!((slot0_left - 0.0).abs() < 1e-3);
        assert!((slot0_w - w_rest).abs() < 1e-3);
        assert!((slot1_left - (w_rest + sm.tab_gap + w_closing + closing_gap)).abs() < 1e-3);
        assert!((slot1_w - w_rest).abs() < 1e-3);

        // 终态标签 1 的 × 位置在收起期间正落在空槽/偏移前区,不得命中标签 1 关闭按钮
        let final_w = mica_render::frame::tab_w_now(n, area_w, &sm);
        let final_close_x = (mica_render::frame::tabs_x0(&sm)
            + (final_w + sm.tab_gap)
            + sm.tab_close_w * 0.5) as i32;
        assert!(!hit_tab_close(final_close_x, 1, n, area_w, &sm, 0, anim));

        // 真正点在动画期标签 1 左缘 × 上才命中关闭
        let real_close_x =
            (mica_render::frame::tabs_x0(&sm) + slot1_left + sm.tab_close_w * 0.5) as i32;
        assert!(hit_tab_close(real_close_x, 1, n, area_w, &sm, 0, anim));
    }
}
