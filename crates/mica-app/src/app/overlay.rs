//! Scrollback search bar, tab rename bar, and clickable path/hyperlink detection.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PathHover {
    pub(super) pane_id: u64,
    pub(super) line: i32,
    pub(super) column: usize,
    pub(super) cells: usize,
}

pub(super) fn path_hover_rect(
    hover: PathHover,
    pane_id: u64,
    rect: mica_core::layout::Rect,
    metrics: &FontMetrics,
    offset: usize,
    rows: u16,
) -> Option<mica_core::layout::Rect> {
    let view = hover.line + offset as i32;
    (hover.pane_id == pane_id && (0..i32::from(rows)).contains(&view)).then(|| {
        mica_core::layout::Rect::new(
            rect.x + hover.column as f32 * metrics.cell_width,
            rect.y + view as f32 * metrics.line_height,
            hover.cells as f32 * metrics.cell_width,
            metrics.line_height,
        )
    })
}

type HoverCellKey = (u64, i32, usize, usize, u64);

thread_local! {
    pub(super) static SEARCH_PANE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// WM_MOUSEMOVE 悬停路径格级缓存:同 `(pane_id, line, col, display_offset, content_gen)`
    /// 内微移直接短路,避免像素级重扫整行字符串与路径/URL 分配。
    static HOVER_CELL_CACHE: std::cell::Cell<Option<HoverCellKey>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn search_bar_geometry(
    r: mica_core::layout::Rect,
    m: &FontMetrics,
) -> (mica_core::layout::Rect, f32) {
    let h = (m.line_height + 4.0).min(r.h);
    let w = (52.0 * m.cell_width).min(r.w);
    (
        mica_core::layout::Rect::new(r.x, r.y + r.h - h, w, h),
        (m.cell_width * 3.0).min(w / 4.0),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchControl {
    Query,
    Previous,
    Next,
    Close,
}

thread_local! {
    static PRESSED: std::cell::Cell<Option<(u64, SearchControl)>> = const { std::cell::Cell::new(None) };
}

fn search_control_at(x: i32, y: i32) -> Option<(u64, SearchControl)> {
    if !SEARCH_OPEN.get() {
        return None;
    }
    let rects = active_pane_rects();
    TABS.with(|tabs| {
        let tabs = tabs.borrow();
        let tab = tabs.get(ACTIVE.get())?;
        let id = tab.active_pane_id()?;
        let (_, r) = rects.iter().find(|(p, _)| *p == id)?;
        let (bar, button) = search_bar_geometry(*r, &tab.active_pane_ref()?.metrics);
        let (x, y) = (x as f32, y as f32);
        let end = bar.x + bar.w;
        if x < bar.x || x >= end || y < bar.y || y >= bar.y + bar.h {
            return None;
        }
        let control = if x >= end - button {
            SearchControl::Close
        } else if x >= end - 2.0 * button {
            SearchControl::Next
        } else if x >= end - 3.0 * button {
            SearchControl::Previous
        } else {
            SearchControl::Query
        };
        Some((id, control))
    })
}

pub(super) fn search_press(hwnd: HWND, x: i32, y: i32) -> bool {
    let Some(hit) = search_control_at(x, y) else {
        return false;
    };
    PRESSED.set(Some(hit));
    unsafe {
        let _ = SetCapture(hwnd);
    }
    true
}

pub(super) fn cancel_search_press() {
    PRESSED.take();
}

pub(super) fn search_release(x: i32, y: i32) -> bool {
    let Some(pressed) = PRESSED.take() else {
        return false;
    };
    unsafe {
        let _ = ReleaseCapture();
    }
    if Some(pressed) == search_control_at(x, y) {
        match pressed.1 {
            SearchControl::Close => search_close(),
            SearchControl::Next => search_jump(true),
            SearchControl::Previous => search_jump(false),
            SearchControl::Query => {}
        }
    }
    true
}

/// #57 打开搜索:清查询/命中,首帧空条
pub(super) fn search_open() {
    SEARCH_PANE.set(TABS.with(|tabs| {
        tabs.borrow()
            .get(ACTIVE.get())
            .and_then(TabState::active_pane_id)
    }));
    SEARCH_OPEN.with(|o| o.set(true));
    SEARCH_QUERY.with(|q| q.borrow_mut().clear());
    SEARCH_MATCHES.with(|m| m.borrow_mut().clear());
    SEARCH_IDX.with(|i| i.set(0));
    draw_frame();
}

/// #57 关闭搜索
pub(super) fn search_close() {
    SEARCH_OPEN.with(|o| o.set(false));
    SEARCH_MATCHES.with(|m| m.borrow_mut().clear());
    draw_frame();
}

/// #57 重扫:查询变更后全 buffer(历史+视口)大小写不敏感匹配。
/// 命中表 = (buffer 行, 列, 宽)——列/宽均按**屏幕列**计(row_fold 的
/// span:宽字符 2 列,高亮矩形直接乘 cell_width);旧实现把小写化串的
/// 字节偏移当列、needle 字符数当宽,CJK/emoji/变长折叠(İ)三重错位。
/// buffer 行坐标与 jump_prompt 同构(Line 负 = 历史)。扫完跳首个命中
fn search_rescan() {
    let query = SEARCH_QUERY.with(|q| q.borrow().clone());
    let mut matches: Vec<(i32, usize, usize)> = Vec::new();
    if !query.is_empty() {
        let needle = mica_render::frame::fold_search(&query);
        TABS.with(|tabs| {
            let guard = tabs.borrow();
            if let Some(t) = guard
                .get(ACTIVE.get())
                .and_then(|tab| tab.active_pane_ref())
            {
                let (hist, rows, grid) = t.term.grid_dims();
                let cols = usize::from(t.cols);
                let mut hay = Vec::with_capacity(cols);
                let mut spans = Vec::with_capacity(cols);
                let mut row_hits = Vec::new();
                for l in -(hist as i32)..rows as i32 {
                    mica_render::frame::row_fold_into(grid, l, &mut hay, &mut spans);
                    mica_render::frame::find_row_matches_into(&hay, &spans, &needle, &mut row_hits);
                    for &(col, len) in &row_hits {
                        matches.push((l, col, len));
                    }
                }
            }
        });
    }
    SEARCH_MATCHES.with(|m| *m.borrow_mut() = matches);
    SEARCH_IDX.with(|i| i.set(0));
    // 首搜定位第一个命中(旧版误调 search_jump(false) 倒跳 n-1)
    search_show();
}

/// #57 定位到 SEARCH_IDX 当前命中(不推进游标):滚视口 + 重绘
fn search_show() {
    // 滚到 **SEARCH_IDX 当前**命中(首版误取 first()——Enter 步进后
    // 视口钉死在第一个命中,用户实报"不往下走")
    let target = SEARCH_MATCHES.with(|m| {
        let guard = m.borrow();
        SEARCH_IDX
            .with(std::cell::Cell::get)
            .checked_rem(guard.len())
            .and_then(|i| guard.get(i).map(|(l, _, _)| *l))
    });
    if let Some(line) = target {
        TABS.with(|tabs| {
            if let Some(t) = tabs
                .borrow_mut()
                .get_mut(ACTIVE.get())
                .and_then(|tab| tab.active_pane())
            {
                t.term.scroll_to_line(line);
                t.force_full = true;
            }
        });
    }
    draw_frame();
}

/// #57 跳命中:forward = 下一(Enter)/上一(Shift+Enter);跳到即滚视口
fn search_jump(forward: bool) {
    let n = SEARCH_MATCHES.with(|m| m.borrow().len());
    if n == 0 {
        draw_frame(); // 空命中也要刷条(计数显示 0/0)
        return;
    }
    let old = SEARCH_IDX.with(std::cell::Cell::get);
    let new = if forward {
        (old + 1) % n
    } else {
        (old + n.saturating_sub(1)) % n
    };
    SEARCH_IDX.with(|i| i.set(new));
    search_show();
}

/// #57 WM_CHAR 的搜索态拦截:消费则返回 true(调用方吞掉不进 pty)。
/// 可打印入查询;CR 跳下一;退格删字;Esc 关闭
pub(super) fn search_char(ch: char) -> bool {
    if !SEARCH_OPEN.with(std::cell::Cell::get) {
        return false;
    }
    match ch {
        '\r' => {
            search_jump(!current_mods().shift);
        }
        '\n' => {}
        '\u{8}' => {
            SEARCH_QUERY.with(|q| {
                q.borrow_mut().pop();
            });
            search_rescan();
        }
        '\u{1b}' => {
            search_close();
        }
        c if (c as u32) >= 0x20 => {
            SEARCH_QUERY.with(|q| {
                q.borrow_mut().push(c);
            });
            search_rescan();
        }
        _ => {}
    }
    true
}

/// #87 重命名态 WM_CHAR 拦截:同搜索条(Enter 确认/Esc 关/退格/可打印)
pub(super) fn rename_char(ch: char) -> bool {
    if !RENAME_OPEN.with(std::cell::Cell::get) {
        return false;
    }
    match ch {
        '\r' => {
            let name = RENAME_QUERY.with(|q| q.borrow().clone());
            let idx = RENAME_IDX.with(std::cell::Cell::get);
            if !name.trim().is_empty() {
                TABS.with(|tabs| {
                    let mut guard = tabs.borrow_mut();
                    if let Some(tab) = guard.get_mut(idx) {
                        tab.title = name.clone();
                        // F10-07:确认即锁定标题(pane id 键,下标漂移免疫)
                        // ——下次 OSC 0/2 到达时,覆写点(app.rs:1922 /
                        // mux_bridge.rs:686 / window_ipc.rs:786,归其他
                        // 代理)按 `tabs::is_tab_title_pinned(idx)` 跳过
                        // 覆写;用户命名存活到再次改名或标签关闭(#87 闭环)
                        let ids: Vec<u64> = tab.panes.iter().map(|p| p.id).collect();
                        pin_tab_title(&ids, name.trim());
                    }
                });
            }
            RENAME_OPEN.with(|o| o.set(false));
            draw_frame();
        }
        '\x1b' => {
            RENAME_OPEN.with(|o| o.set(false));
            draw_frame();
        }
        '\u{8}' => {
            RENAME_QUERY.with(|q| {
                q.borrow_mut().pop();
            });
            draw_frame();
        }
        c if (c as u32) >= 0x20 => {
            RENAME_QUERY.with(|q| {
                q.borrow_mut().push(c);
            });
            draw_frame();
        }
        _ => {}
    }
    true
}

/// #57 WM_KEYDOWN 的搜索态拦截:Up/Down = 命中步进;消费返回 true
pub(super) fn search_key(vk: u32) -> bool {
    if !SEARCH_OPEN.with(std::cell::Cell::get) {
        return false;
    }
    if vk == VK_UP.0 as u32 {
        search_jump(false);
        return true;
    }
    if vk == VK_DOWN.0 as u32 {
        search_jump(true);
        return true;
    }
    false
}

/// #58 行内全部路径 span(静态下划线):同时支持引号内含空格路径
/// (`"C:\Project folder\..."`)与裸盘符/目录路径中的目录空格。
pub(super) fn all_path_spans(text: &str, cell_of: &[usize]) -> Vec<(usize, usize)> {
    scan_path_matches(text, cell_of)
        .into_iter()
        .map(|(col, cells, _)| (col, cells))
        .collect()
}

/// 统一路径扫描器:返回 `(col_start, cell_width, normalized_path)`。
/// 1) 优先识别成对引号(`"..."` / `'...'`)内的含空格完整路径(不含引号本身);
/// 2) 识别未加引号的路径,当盘符/目录路径后跟随单空格且后续目录段继续
///    出现路径分隔符或文件扩展名时自动并入同一路径,避免在空格处腰斩。
fn scan_path_matches(text: &str, cell_of: &[usize]) -> Vec<(usize, usize, String)> {
    if !text.contains(['/', '\\']) {
        return Vec::new();
    }
    let bytes: Vec<char> = text.chars().collect();
    let is_word = |i: usize| {
        let c = bytes[i];
        c.is_alphanumeric()
            || matches!(c, '.' | '/' | '\\' | ':' | '_' | '-' | '+' | '@')
            // Combining characters belong to the preceding grid cell. Keep
            // their exact spelling instead of splitting a Unicode filename.
            || (i > 0 && cell_of.get(i).zip(cell_of.get(i - 1)).is_some_and(|(a, b)| a == b))
    };
    let span_cells = |start: usize, end: usize| -> (usize, usize) {
        let c0 = *cell_of.get(start).unwrap_or(&start);
        let c_end = cell_of
            .get(end)
            .copied()
            .unwrap_or_else(|| cell_of.get(end.saturating_sub(1)).copied().unwrap_or(c0) + 1);
        (c0, c_end.saturating_sub(c0))
    };

    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // 1) 引号包裹的路径("C:\Project folder\项目\mica\docs\previews" 或 '...')
        if matches!(bytes[i], '"' | '\'') {
            let quote = bytes[i];
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&c| c == quote) {
                let q_end = i + 1 + rel_end;
                let inner = &bytes[i + 1..q_end];
                if !inner.is_empty()
                    && !inner[0].is_whitespace()
                    && !inner[inner.len() - 1].is_whitespace()
                    && !inner
                        .iter()
                        .any(|&c| c.is_control() || matches!(c, '<' | '>' | '|' | '?' | '*'))
                    && inner.iter().any(|&c| matches!(c, '/' | '\\'))
                {
                    let token: String = inner.iter().collect();
                    if let Some(path) = normalize_path_token(&token) {
                        let (c0, width) = span_cells(i + 1, q_end);
                        if width > 0 {
                            out.push((c0, width, path));
                        }
                        i = q_end + 1;
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }
        if !is_word(i) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word(i) {
            i += 1;
        }
        // 2) 未加引号的含空格路径扩展(如 `C:\Project folder\项目\mica\docs\previews`):
        //    仅当起始段已带盘符/前导斜杠/分隔符时尝试向后合并单空格连接的目录段或带扩展名末段。
        let mut end = i;
        if can_extend_spaced_path(&bytes[start..end]) {
            let mut probe = end;
            let mut pending_words = 0usize;
            while probe + 1 < bytes.len() && bytes[probe] == ' ' && is_word(probe + 1) {
                let seg_start = probe + 1;
                let mut seg_end = seg_start;
                while seg_end < bytes.len() && is_word(seg_end) {
                    seg_end += 1;
                }
                let seg = &bytes[seg_start..seg_end];
                // 遇到新盘符根路径或 URL 时绝不跨路径合并
                if starts_drive_or_url(seg) {
                    break;
                }
                if seg.iter().any(|&c| matches!(c, '/' | '\\')) {
                    // 空格之后继续出现分隔符,说明空格位于目录名内部(如 `Project folder\...`)
                    end = seg_end;
                    probe = seg_end;
                    pending_words = 0;
                    continue;
                }
                if segment_has_file_ext(seg) {
                    // 空格之后是带扩展名的文件名(如 `my report.md:12:4`)
                    end = seg_end;
                    break;
                }
                pending_words += 1;
                if pending_words >= 4 {
                    break;
                }
                probe = seg_end;
            }
        }
        let token: String = bytes[start..end].iter().collect();
        if let Some(path) = normalize_path_token(&token) {
            let (c0, width) = span_cells(start, end);
            if width > 0 {
                out.push((c0, width, path));
            }
        }
        i = end;
    }
    out
}

fn can_extend_spaced_path(head: &[char]) -> bool {
    if starts_drive_root(head) {
        return true;
    }
    head.starts_with(&['\\', '\\'])
        || head.starts_with(&['.', '/'])
        || head.starts_with(&['.', '\\'])
        || head.starts_with(&['.', '.', '/'])
        || head.starts_with(&['.', '.', '\\'])
        || (head.len() >= 2 && matches!(head[0], '/' | '\\'))
}

fn starts_drive_root(chars: &[char]) -> bool {
    chars.len() >= 3
        && chars[0].is_ascii_alphabetic()
        && chars[1] == ':'
        && matches!(chars[2], '/' | '\\')
}

fn starts_drive_or_url(chars: &[char]) -> bool {
    starts_drive_root(chars)
        || chars.windows(3).any(|w| w == [':', '/', '/'])
        || chars.starts_with(&['\\', '\\'])
}

fn segment_has_file_ext(seg: &[char]) -> bool {
    // 剥离尾部 :line[:col] 后判断是否存在合理文件扩展名(.ext, 1..=8 位 ASCII 字母数字)
    let mut s = seg;
    while let Some(pos) = s.iter().rposition(|&c| c == ':') {
        let tail = &s[pos + 1..];
        if !tail.is_empty() && tail.iter().all(|c| c.is_ascii_digit()) {
            s = &s[..pos];
        } else {
            break;
        }
    }
    let Some(dot) = s.iter().rposition(|&c| c == '.') else {
        return false;
    };
    let stem = &s[..dot];
    let ext = &s[dot + 1..];
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.iter().all(|c| c.is_ascii_alphanumeric())
}

/// 双击语义选区增强:当双击落在可识别 URL 或路径(含引号内/裸路径中的空格)上时
/// 返回整条目标的 `(起始列, 占格宽)`,避免按空格把路径截成两半。
pub(super) fn semantic_click_span(
    surface: &Surface,
    line: i32,
    col: usize,
) -> Option<(usize, usize)> {
    let grid = surface.grid();
    let cell = &grid[Line(line)][Column(col)];
    if cell.flags.contains(mica_core::surface::CellFlags::HIDDEN) {
        return None;
    }
    let (text, cell_of) = mica_render::frame::row_string(grid, line);
    let (start, width) =
        detect_url_span(&text, &cell_of, col).or_else(|| span_of_token(&text, &cell_of, col))?;
    let row = &grid[Line(line)];
    if (start..start + width).any(|c| {
        row[Column(c)]
            .flags
            .contains(mica_core::surface::CellFlags::HIDDEN)
    }) {
        return None;
    }
    Some((start, width))
}

pub(super) fn clear_hover_path_cache() {
    HOVER_CELL_CACHE.set(None);
}

pub(super) fn update_hover_path(px: i32, py: i32) -> bool {
    let Some(span) = hover_path_span_cached(px, py) else {
        return false; // 同格且内容未变:命中格级缓存,零分配直接返回
    };
    HOVER_PATH.with(|h| {
        let mut old = h.borrow_mut();
        if *old == span {
            false
        } else {
            *old = span;
            true
        }
    })
}

/// 返回 `None` 表示命中同格缓存无需更新;`Some(hover)` 表示新计算出的悬停结果。
fn hover_path_span_cached(px: i32, py: i32) -> Option<Option<PathHover>> {
    let Some((pane_id, r)) = active_pane_rects().into_iter().find(|(_, r)| {
        (px as f32) >= r.x
            && (px as f32) < r.x + r.w
            && (py as f32) >= r.y
            && (py as f32) < r.y + r.h
    }) else {
        HOVER_CELL_CACHE.set(None);
        return Some(None);
    };
    TABS.with(|tabs| {
        let guard = tabs.borrow();
        let Some(t) = guard
            .get(ACTIVE.get())
            .and_then(|tab| tab.panes.iter().find(|p| p.id == pane_id))
            .map(|p| &p.terminal)
        else {
            HOVER_CELL_CACHE.set(None);
            return Some(None);
        };
        let display_offset = t.term.display_offset();
        // rows 传 usize::MAX = 不钳下界:悬停/链接命中依赖下方自带的
        // 越界判定拒绝 pane 外的光标,钳位反而会让底缘外误命中末行链接
        let (point, _) = px_to_buffer_point(
            px as f32 - r.x,
            py as f32 - r.y,
            &t.metrics,
            display_offset,
            usize::MAX,
        );
        if point.column.0 >= t.cols as usize
            || point.line.0 + display_offset as i32 >= t.rows as i32
        {
            HOVER_CELL_CACHE.set(None);
            return Some(None);
        }
        let cache_key = Some((
            pane_id,
            point.line.0,
            point.column.0,
            display_offset,
            t.content_gen,
        ));
        if HOVER_CELL_CACHE.get() == cache_key {
            return None;
        }
        HOVER_CELL_CACHE.set(cache_key);
        let (text, cell_of) = mica_render::frame::row_string(t.term.grid(), point.line.0);
        let Some((column, cells)) = detect_url_span(&text, &cell_of, point.column.0)
            .or_else(|| span_of_token(&text, &cell_of, point.column.0))
        else {
            return Some(None);
        };
        let row = &t.term.grid()[point.line];
        if (column..column + cells).any(|c| {
            row[Column(c)]
                .flags
                .contains(mica_core::surface::CellFlags::HIDDEN)
        }) {
            return Some(None);
        }
        Some(Some(PathHover {
            pane_id,
            line: point.line.0,
            column,
            cells,
        }))
    })
}

/// 命中 token 的 (col_start, cell 宽):重扫一遍行找覆盖 cursor_col 的
/// token 边界(detect 判定已过,这里只取几何)
pub(super) fn span_of_token(
    text: &str,
    cell_of: &[usize],
    cursor_col: usize,
) -> Option<(usize, usize)> {
    all_path_spans(text, cell_of)
        .into_iter()
        .find(|(start, width)| (*start..*start + *width).contains(&cursor_col))
}

/// 客户区坐标处的 OSC 8 URI 或可点击路径(Ctrl+Click 与 hover 气泡共用;None = 无链接)。
pub(super) fn link_at(px: i32, py: i32) -> Option<String> {
    let (pane_id, r) = active_pane_rects().into_iter().find(|(_, r)| {
        (px as f32) >= r.x
            && (px as f32) < r.x + r.w
            && (py as f32) >= r.y
            && (py as f32) < r.y + r.h
    })?;
    TABS.with(|tabs| {
        let guard = tabs.borrow();
        let t = &guard
            .get(ACTIVE.get())?
            .panes
            .iter()
            .find(|p| p.id == pane_id)?
            .terminal;
        // rows 传 usize::MAX = 不钳下界:悬停/链接命中依赖下方自带的
        // 越界判定拒绝 pane 外的光标,钳位反而会让底缘外误命中末行链接
        let (point, _) = px_to_buffer_point(
            px as f32 - r.x,
            py as f32 - r.y,
            &t.metrics,
            t.term.display_offset(),
            usize::MAX,
        );
        if point.column.0 >= t.cols as usize
            || point.line.0 + t.term.display_offset() as i32 >= t.rows as i32
        {
            return None;
        }
        let (line, col) = (point.line.0, point.column.0);
        let cell = &t.term.grid()[Line(line)][Column(col)];
        if cell.flags.contains(mica_core::surface::CellFlags::HIDDEN) {
            return None;
        }
        if let Some(l) = cell.hyperlink()
            // F10-05:OSC 8 URI 走与纯文本 URL 同一 scheme 白名单
            && let Some(uri) = osc8_open_target(l.uri())
        {
            return Some(uri);
        }
        // 纯文本 http(s):// URL 与编译器裸路径(#58)检测(白名单外
        // 的 OSC 8 URI 不吃链接分支,降级到这条同源路径)
        let (text, cell_of) = mica_render::frame::row_string(t.term.grid(), line);
        if let Some(url) = detect_url_token(&text, &cell_of, col) {
            return Some(url);
        }
        path_at_in_row(t, &text, &cell_of, col)
    })
}

/// F10-05:OSC 8 超链接打开白名单。OSC 8 的显示文本与真实 URI 相互
/// 独立(可伪装成 `https://example.com`),不设限则任意程序可经转义
/// 序列让用户"点击即打开"任意协议处理器(`ms-msdt:`/`search-ms:` 等
/// Follina 类利用链)或本地可执行路径。与纯文本 URL 检测
/// ([`all_url_spans`])的既有意图对齐:仅 `http`/`https`/`file` 放行;
/// 无 scheme 的 URI 按本地/相对路径处理(与纯文本路径点击同语义);
/// 单字母 scheme 视作 Windows 盘符路径。其余一律 None(拒绝打开)。
fn osc8_open_target(uri: &str) -> Option<String> {
    let allowed = match uri.split_once(':') {
        None => true,
        Some((scheme, _)) => {
            (scheme.len() == 1
                && scheme
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic()))
                || scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("file")
        }
    };
    allowed.then(|| uri.to_string())
}

/// 纯文本 http:// / https:// / file:// URL 扫描:返回 (起始列, 占格宽, 规范 URL)。
/// 剥离末尾标点(如句号/逗号/引号),并按括号配平保留维基/文档链接里的 `(...)`。
pub(super) fn all_url_spans(text: &str, cell_of: &[usize]) -> Vec<(usize, usize, String)> {
    if !text.contains("://") {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let is_url_char = |c: char| {
        c.is_ascii()
            && !c.is_ascii_control()
            && !c.is_ascii_whitespace()
            && !matches!(c, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '^')
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (scheme_len, is_file) = if starts_with_ascii_ci(&chars[i..], "https://") {
            (8, false)
        } else if starts_with_ascii_ci(&chars[i..], "http://") {
            (7, false)
        } else if starts_with_ascii_ci(&chars[i..], "file://") {
            (7, true)
        } else {
            i += 1;
            continue;
        };
        let start = i;
        let mut end = i + scheme_len;
        while end < chars.len() && is_url_char(chars[end]) {
            end += 1;
        }
        while end > start + scheme_len {
            let last = chars[end - 1];
            let strip = match last {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => {
                    let slice = &chars[start..end];
                    slice.iter().filter(|&&c| c == ')').count()
                        > slice.iter().filter(|&&c| c == '(').count()
                }
                ']' => {
                    let slice = &chars[start..end];
                    slice.iter().filter(|&&c| c == ']').count()
                        > slice.iter().filter(|&&c| c == '[').count()
                }
                _ => false,
            };
            if strip {
                end -= 1;
            } else {
                break;
            }
        }
        let valid_first = end > start + scheme_len
            && (chars[start + scheme_len].is_ascii_alphanumeric()
                || chars[start + scheme_len] == '['
                || (is_file && chars[start + scheme_len] == '/'));
        if valid_first {
            let url: String = chars[start..end].iter().collect();
            let c0 = *cell_of.get(start).unwrap_or(&start);
            let c_end = cell_of
                .get(end)
                .copied()
                .unwrap_or_else(|| cell_of.get(end - 1).copied().unwrap_or(c0) + 1);
            if c_end > c0 {
                out.push((c0, c_end - c0, url));
            }
        }
        i = end.max(start + 1);
    }
    out
}

/// 将 `ShellExecuteW` 的打开目标规范化:Windows `ShellExecuteW("open", ...)`
/// 遇到带百分号编码、`#L10` 锚点或本地 `.html` 的 `file:///` URI 常静默失败,
/// 此处将其转为本机 Windows 路径(`C:\...` 或 UNC `\\server\share\...`),
/// 其他协议(`http://`/`https://` 等)与普通路径原样透传。
pub(super) fn resolve_shell_open_target(uri: &str) -> String {
    let Some(rest) = uri
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .map(|_| &uri[7..])
    else {
        return uri.to_string();
    };
    let path_part = rest.split(['#', '?']).next().unwrap_or(rest);
    let (is_unc, raw_path) = if path_part.starts_with('/') {
        (false, path_part)
    } else if let Some(after_local) = path_part
        .get(..10)
        .filter(|p| p.eq_ignore_ascii_case("localhost/"))
        .map(|_| &path_part[9..])
    {
        (false, after_local)
    } else {
        (true, path_part)
    };
    let decoded = percent_decode_utf8(raw_path);
    if is_unc {
        format!(r"\\{}", decoded.replace('/', "\\"))
    } else {
        let stripped = match decoded.as_bytes() {
            [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &decoded[1..],
            _ => decoded.as_str(),
        };
        stripped.replace('/', "\\")
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn starts_with_ascii_ci(chars: &[char], prefix: &str) -> bool {
    let mut it = chars.iter();
    for want in prefix.chars() {
        let Some(&got) = it.next() else {
            return false;
        };
        if !got.eq_ignore_ascii_case(&want) {
            return false;
        }
    }
    true
}

pub(super) fn detect_url_span(
    text: &str,
    cell_of: &[usize],
    cursor_col: usize,
) -> Option<(usize, usize)> {
    all_url_spans(text, cell_of)
        .into_iter()
        .find(|(start, width, _)| (*start..*start + *width).contains(&cursor_col))
        .map(|(start, width, _)| (start, width))
}

pub(super) fn detect_url_token(text: &str, cell_of: &[usize], cursor_col: usize) -> Option<String> {
    all_url_spans(text, cell_of)
        .into_iter()
        .find(|(start, width, _)| (*start..*start + *width).contains(&cursor_col))
        .map(|(_, _, url)| url)
}

/// 裸路径检测(#58)入口:命中 token 后相对路径用 OSC 7 cwd 补全
fn path_at_in_row(
    t: &Terminal,
    text: &str,
    cell_of: &[usize],
    cursor_col: usize,
) -> Option<String> {
    let path = detect_path_token(text, cell_of, cursor_col)?;
    Some(match path.chars().next() {
        Some('/') | Some('\\') => path,
        _ => {
            let c = path.as_str();
            if c.len() > 2 && c.as_bytes()[1] == b':' {
                path // 盘符绝对路径
            } else {
                match t.term.cwd() {
                    Some(cwd) => format!("{}\\{}", cwd.trim_end_matches('\\'), path),
                    None => path,
                }
            }
        }
    })
}

/// #58 纯检测(不碰 Terminal,可 TDD):token 化 → 模式判定 →
/// 定位剥离(:line[:col])→ 光标覆盖判定
pub(super) fn detect_path_token(
    text: &str,
    cell_of: &[usize],
    cursor_col: usize,
) -> Option<String> {
    scan_path_matches(text, cell_of)
        .into_iter()
        .find(|(start, width, _)| (*start..*start + *width).contains(&cursor_col))
        .map(|(_, _, path)| path)
}

/// token → 文件系统路径:剥离尾部 :line[:col],按模式判定是否路径。
/// None = 不是路径(误报防线)
pub(super) fn normalize_path_token(token: &str) -> Option<String> {
    if token.contains("://") {
        return None;
    }
    // 剥离 :N[:N] 定位后缀(仅当剩余部分像路径)
    let mut path = token;
    while let Some(idx) = path.rfind(':') {
        let tail = &path[idx + 1..];
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            path = &path[..idx];
        } else {
            break;
        }
    }
    if path.is_empty() {
        return None;
    }
    let slashes = path.matches(['/']).count() + path.matches(['\\']).count();
    let looks_abs = {
        let b = path.as_bytes();
        b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
    };
    let rel_start = path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with(".\\")
        || path.starts_with("..\\")
        || path.starts_with('/')
        || path.starts_with('\\');
    let has_ext = path.rsplit(['/', '\\']).next().is_some_and(|f| {
        let f = f.rsplit_once('.');
        f.is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 8)
    });
    // 单斜杠无扩展名(a/b)太弱不吃;多斜杠(嵌套目录)放行
    let is_path = looks_abs || rel_start || has_ext || slashes >= 2;
    if !is_path || slashes == 0 && !looks_abs && !rel_start {
        return None; // 无任何分隔符的裸词
    }
    Some(path.replace('/', "\\"))
}

#[cfg(test)]
mod osc8_scheme_tests {
    use super::*;

    /// F10-05 回归:OSC 8 超链接打开白名单——仅 http/https/file(及无
    /// scheme 的本地路径、单字母盘符路径)放行。OSC 8 的显示文本与真实
    /// URI 相互独立(可伪装成 `https://example.com`),不设限则任意程序
    /// 可经转义序列让用户"点击即打开"任意协议处理器(Follina 类利用链)。
    /// link_at 的 hyperlink 分支经此把关,拒绝时降级到纯文本同源检测。
    #[test]
    fn osc8_hyperlink_allows_only_http_https_file_and_paths() {
        assert!(osc8_open_target("https://example.com/docs?a=1#L10").is_some());
        assert!(osc8_open_target("HTTP://EXAMPLE.COM/path").is_some());
        assert!(osc8_open_target("file:///C:/docs/report.html#L10").is_some());
        assert!(osc8_open_target(r"C:\Project folder\项目\mica\README.md").is_some());
        assert!(osc8_open_target("README.md").is_some());
        assert!(osc8_open_target(r"\\server\share\note.txt").is_some());

        // 攻击面:协议处理器调度 / 脚本 URI / 自定义 scheme
        assert!(osc8_open_target("ms-msdt:OfficeRepair").is_none());
        assert!(osc8_open_target("search-ms:query=payload").is_none());
        assert!(osc8_open_target("ms-officecmd:launch").is_none());
        assert!(osc8_open_target("shell:Downloads").is_none());
        assert!(osc8_open_target("vbscript:msgbox(1)").is_none());
        assert!(osc8_open_target("mica-app:custom-handler").is_none());
    }
}
