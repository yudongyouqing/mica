//! Terminal surface: owns the screen state machine, turns raw pty bytes into
//! grid mutations, and collects events that must leave the terminal
//! (query replies go back to the pty, title changes go to the window).

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::selection::{Selection, SelectionRange};

use crate::protocol::sidecar::{OscProgress, OscProgressKind, SidecarEvent};
/// 滚动指令直通类型(重导出避免壳层直依赖 alacritty_terminal)。
pub use alacritty_terminal::grid::Scroll as ScrollCommand;
/// 选择相关直通类型(同上,app 只认 mica-core 的名字;pub use 亦供本模块内部使用)。
pub use alacritty_terminal::index::{Column, Line, Point, Side};
pub use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::cell::Cell;
pub use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
/// 光标样式直通(DECSCUSR 承载;vte 枚举含 HollowBlock 等变体,
/// 消费方按 Block/Underline/Beam 三类归一)。
pub use alacritty_terminal::vte::ansi::CursorShape;

/// OSC 7 `file://host/path` → 本机路径。T07 修复 + P1-2A POSIX 修复:
/// - 百分号解码先产**字节**再按 UTF-8 解码(旧实现逐字节转 char,中文
///   路径的 %E4%B8%AD 变 latin-1 乱码"ä¸…");
/// - Windows 盘符前的 '/' 剥除(`file:///C:/x` → `C:/x`,与计划用例的
///   接口约定一致);
/// - POSIX 前导 '/' 保留(`file://host/home/a` → `/home/a`,不再剥成
///   `home/a`——盘符剥除只认 `/C:` 形态)。
///
/// 非 UTF-8 字节序列(坏广播)lossy 降级为 U+FFFD,不阻塞。
fn osc7_to_path(url: &str) -> String {
    let rest = url.strip_prefix("file://").unwrap_or(url);
    // 剥 authority 但保留首个 '/':`host/home/a` → `/home/a`(POSIX 根形态)
    let path = match rest.find('/') {
        Some(i) => &rest[i..],
        None => rest,
    };
    // 盘符形 `/C:` → `C:`(host 侧根形式;UNC `//server/share` 保留)
    let path = match path.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &path[1..],
        _ => path,
    };
    let bytes = path.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                decoded.push(v);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// 鼠标上报模式(DECSET 1000/1002/1003,2026-10-07 补课):Off = 本地
/// 交互(选择/滚回);Click = 仅按压上报;Drag = 按压+拖动;Motion = 全
/// 上报。SGR 与否(DECSET 1006)另行查询——编码在 mica_core::input。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    Off,
    Click,
    Drag,
    Motion,
}
pub use alacritty_terminal::vte::ansi::CursorStyle;
use alacritty_terminal::vte::ansi::Processor;

use crate::config::palette::Palette;

/// 视口脏区(Task 8):`Full` = 全屏重建;`Lines` = 仅列出的视口行
/// (0 = 顶,升序、无重复)。行号语义已对齐 alacritty 0.26:`Term::damage()`
/// 迭代器产出的 `LineDamageBounds::line` 已是视口行(滚动出屏的不可见行被
/// 上游过滤),消费方只需按行号增量重建。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    Full,
    Lines(Vec<usize>),
}

/// Current terminal geometry and a bounded tail of its active buffer. Physical
/// rows selected for the tail can become fewer logical lines after soft wraps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub text: String,
    pub truncated: bool,
}

/// Visible screen dimensions. `total_lines` reports the screen only, matching
/// upstream's `TermSize`; scrollback capacity comes from `Config::scrolling_history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenSize {
    pub columns: usize,
    pub screen_lines: usize,
}

impl ScreenSize {
    pub fn new(columns: usize, screen_lines: usize) -> Self {
        Self {
            columns,
            screen_lines,
        }
    }
}

impl Dimensions for ScreenSize {
    fn columns(&self) -> usize {
        self.columns
    }
    fn screen_lines(&self) -> usize {
        self.screen_lines
    }
    fn total_lines(&self) -> usize {
        self.screen_lines
    }
}

/// Palette entries reported for OSC 4/10/11/12 queries.
/// Indices follow `NamedColor`: 0..=15 slots, 256 = foreground,
/// 257 = background, 258 = cursor.
struct ProxyState {
    pty_writes: Vec<String>,
    title: Option<String>,
    /// 自上次排空以来是否收到过 `Event::ResetTitle`(T5):与 `title` 分开
    /// 记,消费方才能区分"无标题事件"与"标题被复位"。
    title_reset: bool,
    /// 收到的 BEL 计数(T5):`take_bell` 排空。只计数不存内容。
    bell_count: u32,
    size: Option<ScreenSize>,
    /// 查询应答用的格子像素尺寸,默认与退役的 8×16 常量一致
    cell: (u16, u16),
    /// OSC 4/10/11/12 应答与渲染同源(单一来源:config::palette)
    palette: Palette,
    /// OSC 52 写向(tmux 远程复制到本机):app 排空时转交系统剪贴板
    clipboard_out: Vec<String>,
    /// OSC 52 读向(终端请求剪贴板内容):app 注册的系统剪贴板读取闭包
    clipboard_provider: Arc<dyn Fn() -> String + Send + Sync>,
}

impl Default for ProxyState {
    fn default() -> Self {
        Self {
            pty_writes: Vec::new(),
            title: None,
            title_reset: false,
            bell_count: 0,
            size: None,
            cell: (8, 16),
            palette: Palette::DEFAULT,
            clipboard_out: Vec::new(),
            clipboard_provider: Arc::new(String::new),
        }
    }
}

/// 锁获取:持锁 panic 只会毒化标记,内部状态并未损坏
/// (无跨字段不变量),取回继续用,别让一个坏事件炸掉整个标签。
fn lock(state: &Mutex<ProxyState>) -> std::sync::MutexGuard<'_, ProxyState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// `Term`'s event sink. Everything the terminal wants to say to the *outside*
/// world lands here so `Surface` can drain it deterministically.
#[derive(Clone, Default)]
pub(crate) struct EventProxy(Arc<Mutex<ProxyState>>);

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let mut state = lock(&self.0);
        match event {
            Event::PtyWrite(s) => state.pty_writes.push(s),
            Event::Title(title) => state.title = Some(title),
            Event::ResetTitle => {
                // T5:RIS/复位清标题——记 `title_reset` 让消费方能观测到复位
                // (仅置 None 会与"无标题事件"不可区分)。
                state.title = None;
                state.title_reset = true;
            }
            Event::Bell => state.bell_count += 1,
            Event::ColorRequest(index, format) => {
                let rgb = state.palette.query(index);
                state.pty_writes.push(format(rgb));
            }
            Event::TextAreaSizeRequest(format) => {
                let size = state.size.unwrap_or(ScreenSize::new(80, 24));
                let ws = WindowSize {
                    num_cols: size.columns as u16,
                    num_lines: size.screen_lines as u16,
                    cell_width: state.cell.0,
                    cell_height: state.cell.1,
                };
                state.pty_writes.push(format(ws));
            }
            Event::ClipboardStore(_ty, text) => {
                // 长度护栏(spec §9):OSC 52 可被恶意流塞爆,超限静默丢弃
                if text.len() <= 100 * 1024 {
                    state.clipboard_out.push(text);
                }
            }
            Event::ClipboardLoad(_ty, fmt) => {
                // 释放锁后再调用外部剪贴板回调,避免 Win32 OpenClipboard 阻塞或重入死锁
                let provider = Arc::clone(&state.clipboard_provider);
                drop(state);
                let text = provider();
                lock(&self.0).pty_writes.push(fmt(&text));
            }
            // M0 ignores: blink, wakeup (window renders on its own
            // cadence), child exit (Task 7 polls the pty child directly).
            _ => {}
        }
    }
}

/// One terminal: a pty-byte sink whose grid can be read for rendering.
pub struct Surface {
    term: Term<EventProxy>,
    parser: Processor,
    proxy: EventProxy,
    size: ScreenSize,
    /// take_damage 首帧哨兵:TermDamageState 构造即 full=true,本应自然
    /// Full,但那是上游实现细节——本层显式保证"第一次消费必是 Full"。
    has_drawn: bool,
    /// 协议旁路(M4b):与主 parser 同源喂入,只认 2026/OSC 133。
    sidecar: crate::protocol::sidecar::SidecarParser,
    /// 图形协议扫描(#199 P1-5A):APC Kitty Graphics / DCS Sixel 旁路。
    graphics_scanner: crate::protocol::graphics::GraphicsScanner,
    /// 有界图像存储(放置 + 像素)。
    graphics: crate::protocol::graphics::GraphicsStore,
    /// 图形 store 自上次 take_damage 后是否突变(突变 → Full 重绘)。
    graphics_dirty: bool,
    /// 最近一次 feed 是否处于同步输出窗口(2026h..2026l),app 据此持帧。
    sync_output: bool,
    /// OSC 7 上报的当前目录(2026-10-07;None = 应用从未广播)。
    cwd: Option<String>,
    /// OSC 133 行属性表(D37):持久累积,超 `MAX_MARKS` 淘汰最旧。
    marks: std::collections::VecDeque<MarkRecord>,
    /// Keep byte-stream order even when a command and its next prompt arrive
    /// together. This queue is independent of persistent scrollback row marks.
    pending_shell_marks: std::collections::VecDeque<crate::protocol::sidecar::ShellMark>,
    pending_notifications: std::collections::VecDeque<crate::protocol::sidecar::OscNotification>,
    shell_mark_overflow: bool,
    /// OSC 9;4 进度(#199 P1-1A):None = 无/已清除。
    progress: Option<OscProgress>,
    /// progress 自上次 `take_progress_change` 后是否变化(变化推送用)。
    progress_dirty: bool,
    /// jump 锚(D37):上次 jump_prompt 的目标(行 + 单调 epoch);手动滚动即重置。
    jump_ref: Option<(i32, i64)>,
    /// 超出 SCROLLBACK_LIMIT 后从历史顶部淘汰的累计行数,用于构造单调 epoch。
    evicted_lines: u64,
    /// 本 surface 的回滚历史上限(T5 `scrollback-limit`;`Surface::new`
    /// 用 `SCROLLBACK_LIMIT` 常量,`new_with_scrollback` 按配置传入)。
    scrollback_limit: usize,
    /// 备用屏追踪(T5):上一次 parser 推进后的 ALT_SCREEN 态,用于
    /// 检测进入备用屏的转换并对齐 `GraphicsStore::clear_screen`。
    alt_active: bool,
    /// 活动选区的端点(begin/update 时记录;extend_edge 用其列——上游
    /// region 私有且 to_range 给的是排序 span,分不出端点在哪侧)。
    sel_end: Point,
    /// 滚动序列扫描器(F1-02):与主 parser 同源同序逐字节推进,跨 feed
    /// 持久——为 `advance_tracked` 提供"本段字节至多推入多少行历史"的
    /// 保守上界(含跨块半截序列的归属)。
    scroll_scan: ScrollScan,
}

/// vte 派生状态子集(F1-02):只镜像与"推入 scrollback 历史"相关的
/// 状态转移。与上游 vte-0.15 状态机逐字节对齐——扫描器与解析器消费
/// 同一字节流,故状态永不失同步。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    /// ESC 已到:等 final(或 `[` → Csi / 字符串引导 → Str)
    Esc,
    /// ESC + 中间字节(0x20-0x2F):此后 final 需空 intermediates 才可能是
    /// IND/NEL,故不再计数
    EscIntermediate,
    /// CSI 序列内(`\x1b[`)
    Csi,
    /// OSC/DCS/SOS/PM/APC 字符串体:内容不进 dispatch,C0 不执行
    Str,
}

/// F1-02:滚动类控制序列的"推行上界"扫描器。
///
/// 背景:`advance_tracked` 需要知道一段字节至多能把多少行推入 scrollback
/// 历史的上界,用于快路径准入与慢路径 headroom。修前只数 `\n` + 折行,
/// 漏计显式滚动序列;历史触顶时上游 `grid::increase_scroll_limit` 静默钳位
/// (无通知/无计数),evicted_lines 少计 → `monotonic_epoch()` 停滞 →
/// marks/图像放置的行号换算永久漂移且不可自愈。
///
/// 覆盖的推行机制(与 vte-0.15 ansi.rs dispatch 表 + alacritty_terminal
/// -0.26 term 实现一一核对):
/// - C0 LF/VT/FF → `linefeed`(execute;Esc/Csi 态内同样 execute,1 行/字节)
/// - ESC D(IND)/ ESC E(NEL)→ `linefeed`(1 行,2 字节)
/// - CSI S(SU):`min(首参数, 屏高)` 行(scroll_up_relative 钳到 region 高)
/// - CSI M(DL):光标在滚动区顶时同样经 `scroll_up_relative` 推历史
/// - CSI b(REP):重复打印首参数个字符;preceding_char 可能是宽字符
///   (2 列/次),折行上界按 ≤ 2×参数/列数 + 1 保守放大
///
/// 其余机制(IL/RI/SD/CR/HT/CUP 等只挪光标不推历史)不计数。带前缀
/// (`CSI ? 1 S`)或中间字节的序列在上游要求空 intermediates 才触发滚动,
/// 不计数。参数饱和于 u16::MAX(与 vte `action_paramnext` 同款)。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ScrollScan {
    state: ScanState,
    /// CSI 首参数累计(饱和于 u16::MAX)
    csi_param: u32,
    /// 首参数已被分隔符(`;` / `:`)终结
    param_frozen: bool,
    /// CSI 只含纯参数(无 `<=>?` 前缀与中间字节)
    plain: bool,
}

impl ScrollScan {
    /// 推进扫描器(必须与解析器喂入同段同序),返回本段字节的
    /// "推入 scrollback 历史行数"上界。`screen_lines` 钳 SU/DL 上界,
    /// `cols` 决定 REP 的折行密度。
    fn push(&mut self, slice: &[u8], screen_lines: usize, cols: usize) -> u64 {
        let mut pushed: u64 = 0;
        for &b in slice {
            match self.state {
                ScanState::Ground => match b {
                    0x0A..=0x0C => pushed += 1,
                    0x1B => self.state = ScanState::Esc,
                    _ => {}
                },
                ScanState::Esc => match b {
                    // IND / NEL(vte esc_dispatch 空 intermediates 分支)
                    b'D' | b'E' => {
                        pushed += 1;
                        self.state = ScanState::Ground;
                    }
                    b'[' => {
                        self.state = ScanState::Csi;
                        self.csi_param = 0;
                        self.param_frozen = false;
                        self.plain = true;
                    }
                    // OSC / DCS / SOS / PM / APC 字符串引导
                    b']' | b'P' | b'X' | b'^' | b'_' => self.state = ScanState::Str,
                    // 中间字节:此后 final 带非空 intermediates,IND/NEL 不触发
                    0x20..=0x2F => self.state = ScanState::EscIntermediate,
                    // C0 在 Esc 态内仍 execute(vte advance_esc)——LF/VT/FF
                    // 推 1 行,其余不推;序列继续,原地停留
                    0x0A..=0x0C => pushed += 1,
                    0x00..=0x17 | 0x19 | 0x1C..=0x1F => {}
                    0x1B | 0x7F | 0x80..=0xFF => {}
                    _ => self.state = ScanState::Ground,
                },
                ScanState::EscIntermediate => match b {
                    0x0A..=0x0C => pushed += 1,
                    0x1B => self.state = ScanState::Esc,
                    0x20..=0x2F => {}
                    _ => self.state = ScanState::Ground,
                },
                ScanState::Csi => match b {
                    // C0 在 CSI 态内仍 execute 且序列继续(vte csi_* 表)
                    0x0A..=0x0C => pushed += 1,
                    0x1B => self.state = ScanState::Esc,
                    // CAN/SUB 就地中止序列
                    0x18 | 0x1A => self.state = ScanState::Ground,
                    // 其余 C0 execute 但不推历史(DEL/CR/TAB 等),原地停留
                    0x00..=0x17 | 0x19 | 0x1C..=0x1F => {}
                    b'0'..=b'9' if !self.param_frozen => {
                        self.csi_param =
                            (self.csi_param * 10 + u32::from(b - b'0')).min(u32::from(u16::MAX));
                    }
                    b';' | b':' => self.param_frozen = true,
                    // 前缀(< = > ?)与中间字节:滚动类 final 都要求空
                    // intermediates(`('S', [])` 等),带前缀不触发
                    0x20..=0x2F | 0x3C..=0x3F => self.plain = false,
                    // DEL/高位字节在 CSI 态内被忽略且序列继续
                    0x7F..=0xFF => {}
                    // final byte(0x40..=0x7E):仅纯参数形态可能触发滚动
                    0x40..=0x7E => {
                        if self.plain {
                            match b {
                                // SU / DL:推送钳到 region 高 ≤ 屏高;参数 0 → 缺省 1
                                b'S' | b'M' => {
                                    pushed +=
                                        ((self.csi_param.max(1) as usize).min(screen_lines)) as u64;
                                }
                                // REP:重复打印 N 字符。按宽字符保守放大
                                // (2 列/次):vte 的 REP 是对 preceding_char
                                // 逐次 handler.input,宽字符实占 2 列 + 可能
                                // 换行,折行可达 ~2N/cols;按 1 列/次计在
                                // 窄屏 + 大参数 + 宽字符前趋时低估 ≤2×。
                                // param 已饱和于 u16::MAX,×2 无溢出。
                                b'b' => {
                                    pushed +=
                                        (self.csi_param.max(1) as usize * 2 / cols + 1) as u64;
                                }
                                _ => {}
                            }
                        }
                        self.state = ScanState::Ground;
                    }
                    // 其余(冻结后的后续参数数字等)忽略且序列继续
                    _ => {}
                },
                ScanState::Str => match b {
                    // BEL 终止 OSC(DCS 内 BEL 被忽略——提前落回 Ground 只会
                    // 多计不漏计,保守方向安全);ESC 终止一切字符串
                    0x07 => self.state = ScanState::Ground,
                    0x1B => self.state = ScanState::Esc,
                    0x18 | 0x1A => self.state = ScanState::Ground,
                    // 0x9C(ST 的 C1 字节):vte 的 DcsPassthrough 态在此退出
                    // 到 Ground(vte-0.15 lib.rs advance_dcs_passthrough)。
                    // 扫描器把 OSC/DCS/SOS/PM/APC 合并进同一 Str 态,而上游
                    // 只有 DCS passthrough 对 0x9C 退出(OSC 等态将其当作
                    // 普通体内字节原地停留)——提前落回 Ground 对那些形态
                    // 只会多计后续 LF,保守方向安全;对 DCS 体裸 0x9C 则是
                    // 精确对齐(否则其后 LF 不被计数,快路径低估通道)。
                    0x9C => self.state = ScanState::Ground,
                    _ => {}
                },
            }
        }
        pushed
    }
}

/// OSC 133 标记 + 记录时的光标行(视口行,0=顶,与 `Damage::Lines` 同一
/// 坐标系;上游光标坐标恒在活动屏内,与 display_offset 无关)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowMark {
    pub mark: crate::protocol::sidecar::ShellMark,
    pub line: i32,
}

/// 行属性表的内部记录:行号 + 记录瞬间的单调滚动深度(evicted_lines + history_size)。
/// 消费时换算:`current = line - (epoch_now - epoch)`——即使 scrollback 顶满
/// `SCROLLBACK_LIMIT` 行并淘汰旧历史,单调 epoch 仍与内容上滚保持精确一致。
#[derive(Debug, Clone, Copy)]
struct MarkRecord {
    mark: crate::protocol::sidecar::ShellMark,
    line: i32,
    epoch: i64,
}

/// 滚动历史行数上限(与 Config::scrolling_history 同源)。
pub const SCROLLBACK_LIMIT: usize = 10_000;

/// 行属性表上限:长会话千级 prompt 足够,jump 只关心最近的。
const MAX_MARKS: usize = 4096;

impl Surface {
    pub fn new(size: ScreenSize) -> Self {
        Self::new_with_scrollback(size, SCROLLBACK_LIMIT)
    }

    /// 按配置的回滚历史上限构造(T5 `scrollback-limit`)。`limit` 由
    /// `Settings` 校验(0..=1_000_000);0 = 关回滚。超大值会抬高内存
    /// 上界(≈ 行 × 列 × 单元格字节),由配置层负责合理性。
    pub fn new_with_scrollback(size: ScreenSize, scrollback_limit: usize) -> Self {
        let proxy = EventProxy::default();
        let config = Config {
            scrolling_history: scrollback_limit,
            // kitty keyboard(M4a/D27):激活上游状态机(mode 栈/查询应答);
            // 输入编码器在 protocol::kitty,app 按 kitty_flags() 分流
            kitty_keyboard: true,
            ..Default::default()
        };
        let term = Term::new(config, &size, proxy.clone());
        lock(&proxy.0).size = Some(size);
        Self {
            term,
            parser: Processor::new(),
            proxy,
            size,
            has_drawn: false,
            sidecar: crate::protocol::sidecar::SidecarParser::new(),
            graphics_scanner: crate::protocol::graphics::GraphicsScanner::new(),
            graphics: crate::protocol::graphics::GraphicsStore::new(),
            graphics_dirty: false,
            cwd: None,
            sync_output: false,
            marks: std::collections::VecDeque::new(),
            pending_shell_marks: std::collections::VecDeque::new(),
            pending_notifications: std::collections::VecDeque::new(),
            shell_mark_overflow: false,
            progress: None,
            progress_dirty: false,
            jump_ref: None,
            evicted_lines: 0,
            scrollback_limit,
            alt_active: false,
            sel_end: Point::new(Line(0), Column(0)),
            scroll_scan: ScrollScan::default(),
        }
    }

    fn monotonic_epoch(&self) -> i64 {
        self.evicted_lines as i64 + self.term.grid().history_size() as i64
    }

    /// 喂入解析器并在 scrollback 触顶时精确累计淘汰行数,确保单调 epoch 不停滞。
    fn advance_tracked(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        // F1-02:先单趟扫描滚动类序列(LF/VT/FF、ESC D/E、CSI S/M、CSI b),
        // 得到本段字节"推入历史行数"的保守上界。扫描器与解析器同源同序,
        // 状态跨 feed/跨块持久,半截序列归属到真正 dispatch 的那一段。
        // 修前上界只数 `\n` + 折行,漏计显式滚动序列(`\x1b[10S` 4 字节
        // 10 行、`\x1bD` 2 字节 1 行);历史触顶时上游 increase_scroll_limit
        // 静默钳位,evicted_lines 少计 → monotonic_epoch 停滞 → marks/图像
        // 放置行号换算永久漂移且不可自愈。
        let cols = self.size.columns.max(1);
        let screen_lines = self.size.screen_lines.max(1);
        let scan_before = self.scroll_scan;
        let mut scan = scan_before;
        let slice_bound = scan.push(slice, screen_lines, cols);
        self.scroll_scan = scan;
        // 无 OSC 133 mark 且无图像放置时无需追踪淘汰行 epoch,直接零开销
        // 推进;备用屏同样无 scrollback 淘汰(放置 epoch 依赖精确淘汰计数,
        // 图像存在期间必须走追踪路径,#199 P1-5A)。扫描器仍推进,保持与
        // 解析器字节流一致。
        if (self.marks.is_empty() && self.graphics.is_empty())
            || self.term.mode().contains(TermMode::ALT_SCREEN)
        {
            self.advance_parser(slice);
            return;
        }
        let hist = self.term.grid().history_size();
        // 用行数上界(显式滚动序列扫描 + 折行上限)而非字节数判断快路径,
        // 避免 ≥10KB 大块在历史未满时误退化到慢路径。
        let max_new_lines = slice_bound + (slice.len() / cols + 1) as u64;
        if hist as u64 + max_new_lines + (self.size.screen_lines as u64)
            < self.scrollback_limit as u64
        {
            self.advance_parser(slice);
            return;
        }
        // 临近或已达上限:按 16 KiB 分块放宽上限 → 喂入 → 统计超额淘汰数 → 恢复上限,
        // 相比 4 KiB 块减少 4× update_history 往返。headroom 用同一扫描上界
        // (F1-02:修前与快路径同源失真,SU/IND 密集块会在 limit+headroom
        // 处再次静默钳位,evicted 照样少计)。逐块从整段扫描前快照重扫,
        // 保证跨块半截序列的归属与解析器一致;headroom 只放宽不收紧,
        // 淘汰数仍按真实增长记账。
        const TRACKED_CHUNK: usize = 16 * 1024;
        self.scroll_scan = scan_before;
        for chunk in slice.chunks(TRACKED_CHUNK) {
            let mut chunk_scan = self.scroll_scan;
            let chunk_bound = chunk_scan.push(chunk, screen_lines, cols);
            self.scroll_scan = chunk_scan;
            if self.term.mode().contains(TermMode::ALT_SCREEN) {
                self.advance_parser(chunk);
                continue;
            }
            let headroom = chunk_bound + (chunk.len() / cols + 1) as u64 + 4;
            self.term
                .grid_mut()
                .update_history(self.scrollback_limit + headroom as usize);
            self.advance_parser(chunk);
            if !self.term.mode().contains(TermMode::ALT_SCREEN) {
                let now_hist = self.term.grid().history_size();
                if now_hist > self.scrollback_limit {
                    self.evicted_lines += (now_hist - self.scrollback_limit) as u64;
                }
                self.term.grid_mut().update_history(self.scrollback_limit);
            }
        }
    }

    /// 推进主解析器并观测备用屏转换(T5)。无图像放置时整段零开销推进
    /// (转换不可能要求清理);有放置时按 ESC 边界分段推进、逐段观测——
    /// `?1049l` + `?1049h` 连发在同一段里进出备用屏,只有分段才能看见
    /// "再次进入"的转换。同一 feed 内"进入备用屏 + 放图"时清理先于放置,
    /// 本会话的新放置不受影响。
    fn advance_parser(&mut self, slice: &[u8]) {
        if self.graphics.is_empty() {
            self.parser.advance(&mut self.term, slice);
            self.alt_active = self.term.mode().contains(TermMode::ALT_SCREEN);
            return;
        }
        let mut pos = 0;
        while pos < slice.len() {
            let boundary = slice[pos + 1..]
                .iter()
                .position(|&b| b == 0x1b)
                .map(|rel| pos + 1 + rel)
                .unwrap_or(slice.len());
            self.parser.advance(&mut self.term, &slice[pos..boundary]);
            self.observe_alt_transition();
            pos = boundary;
        }
    }

    /// 备用屏转换观测(T5):进入备用屏时清旧备用屏放置。
    fn observe_alt_transition(&mut self) {
        let now_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if now_alt && !self.alt_active {
            // 进入备用屏:alacritty `swap_alt` 对 inactive_grid 做
            // reset_region(备用屏格子清空)——图像放置与格子对齐,旧备用屏
            // 的放置随格子一起清掉;图像数据保留(仅移除放置),主屏放置不动。
            let gen_before = self.graphics.generation();
            self.graphics.clear_screen(true);
            if self.graphics.generation() != gen_before {
                self.graphics_dirty = true;
            }
        }
        self.alt_active = now_alt;
    }

    /// Feed raw pty output into the terminal state machine.
    /// 同段字节也过 sidecar(M4b:2026/OSC 133)与 graphics 扫描器
    /// (#199 P1-5A:Kitty Graphics / Sixel)。无图形事件时走原 sidecar
    /// 循环零额外开销;有则按偏移双流归并。
    pub fn feed(&mut self, bytes: &[u8]) {
        // T07 流序契约:sidecar 产**有序带偏移**事件。按偏移把 Term 的
        // 喂入切成段:先喂 bytes[..off] 再在当前位置记录 mark——行号随
        // 事件真实位置,不再依赖块起点(整块/逐块 feed 可观察状态一致)。
        // sync/cwd 是零宽度事件(不挪光标),按序赋值即天然 last-wins
        // (修前 begin/end 计数各自独立应用,`l` 后 `h` 被折叠成关)。
        let events = self.sidecar.scan(bytes);
        let gfx = self.graphics_scanner.scan(bytes);
        if gfx.events.is_empty() {
            // 快路径(99.99% 输出):纯 sidecar 循环
            let mut last = 0usize;
            for le in &events.events {
                self.handle_sidecar_event(&le.event, bytes, &mut last, le.offset);
            }
            self.advance_tracked(&bytes[last..]);
        } else {
            // 图形路径:sidecar 与 graphics 事件按偏移归并(同偏移 sidecar
            // 在前;两条流的事件终点不可能同字节,稳定序只是保险)
            let mut order: Vec<(usize, bool)> =
                Vec::with_capacity(events.events.len() + gfx.events.len());
            for le in &events.events {
                order.push((le.offset, false));
            }
            for le in &gfx.events {
                order.push((le.offset, true));
            }
            order.sort_unstable_by_key(|&(off, is_gfx)| (off, is_gfx));
            let mut last = 0usize;
            let mut si = 0usize;
            let mut gi = 0usize;
            for (off, is_gfx) in order {
                if is_gfx {
                    let le = &gfx.events[gi];
                    gi += 1;
                    // 先喂到序列终点:光标即放置锚点(与 Mark 同一 T07 契约)
                    self.advance_tracked(&bytes[last..off]);
                    last = off;
                    let ctx = {
                        let cell = lock(&self.proxy.0).cell;
                        crate::protocol::graphics::GraphicsContext {
                            cursor_col: self.term.grid().cursor.point.column.0,
                            cursor_row: self.term.grid().cursor.point.line.0,
                            epoch: self.monotonic_epoch(),
                            alt_screen: self.term.mode().contains(TermMode::ALT_SCREEN),
                            cell_width: u32::from(cell.0),
                            cell_height: u32::from(cell.1),
                        }
                    };
                    let gen_before = self.graphics.generation();
                    if let Some(reply) = self.graphics.apply(&le.event, &ctx) {
                        lock(&self.proxy.0).pty_writes.push(reply);
                    }
                    if self.graphics.generation() != gen_before {
                        self.graphics_dirty = true;
                    }
                } else {
                    let le = &events.events[si];
                    si += 1;
                    self.handle_sidecar_event(&le.event, bytes, &mut last, le.offset);
                }
            }
            self.advance_tracked(&bytes[last..]);
        }
        // 主屏放置滚出 scrollback 后自动清理(廉价:≤256 条)
        if !self.graphics.is_empty() && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            let now = self.monotonic_epoch();
            let hist = self.term.grid().history_size();
            self.graphics.prune_scrolled_out(now, hist);
        }
    }

    /// 单条 sidecar 事件的应用(快路径与图形归并路径共用)。
    /// `last` 是 Term 已喂到的字节位置:Mark 需要先推进到事件偏移再读光标。
    fn handle_sidecar_event(
        &mut self,
        event: &SidecarEvent,
        bytes: &[u8],
        last: &mut usize,
        offset: usize,
    ) {
        match event {
            SidecarEvent::SyncBegin => self.sync_output = true,
            SidecarEvent::SyncEnd => {
                // 幂等:end 在超时后到(HELD 已 false)只画不重置
                // (D29 竞态缓解)——赋值语义即"最后事件赢"
                self.sync_output = false;
            }
            SidecarEvent::Cwd(url) => {
                static DEBUG_CWD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let path = osc7_to_path(url);
                if *DEBUG_CWD.get_or_init(|| std::env::var_os("MICA_DEBUG_CWD").is_some()) {
                    eprintln!("[osc7] cwd <- {path}");
                }
                self.cwd = Some(path);
            }
            SidecarEvent::Mark(mark) => {
                if self.pending_shell_marks.len() == MAX_MARKS {
                    self.pending_shell_marks.pop_front();
                    self.shell_mark_overflow = true;
                }
                self.pending_shell_marks.push_back(*mark);
                // 先喂到事件位置,光标即标记行(视口坐标,0=顶)
                self.advance_tracked(&bytes[*last..offset]);
                *last = offset;
                let line = self.term.grid().cursor.point.line.0;
                let epoch = self.monotonic_epoch();
                if self.marks.len() >= MAX_MARKS {
                    self.marks.pop_front();
                }
                self.marks.push_back(MarkRecord {
                    mark: *mark,
                    line,
                    epoch,
                });
            }
            SidecarEvent::Notification(notif) => {
                if self.pending_notifications.len() >= 64 {
                    self.pending_notifications.pop_front();
                }
                self.pending_notifications.push_back(notif.clone());
            }
            SidecarEvent::Progress(p) => {
                // 零宽度事件(不挪光标):state 0 = 清除;与 sync/cwd 同按序
                // 赋值即 last-wins。仅状态或数值变化时置脏(重复同值不打扰)。
                let next = (p.state != OscProgressKind::None).then_some(*p);
                if next != self.progress {
                    self.progress = next;
                    self.progress_dirty = true;
                }
            }
        }
    }

    /// 当前是否处于同步输出窗口(2026h 起 2026l/超时止)。app 的
    /// WM_APP_RENDER 据此跳过 draw(数据照 drain+feed,不丢)。读取侧判断后应配对调用
    /// `mark_sync_flushed` 以便超时释放。简化契约:`sync_output` 只反映最近 feed 的
    /// 状态——超时强制放帧由 app 持有,超时时 app 调 `mark_sync_flushed`。
    pub fn sync_output_active(&self) -> bool {
        self.sync_output
    }

    /// app 侧超时放帧后调用(app 150ms 安全阀)——把状态清掉,后续 feed 正常画。
    pub fn mark_sync_flushed(&mut self) {
        self.sync_output = false;
    }

    /// OSC 133 行属性表(D37):换算到当前视口坐标的标记行,幂等读。
    /// 已滚出历史上限的标记自动过滤;换算恒等式见 `MarkRecord`。
    pub fn shell_marks(&self) -> Vec<RowMark> {
        let now = self.monotonic_epoch();
        let min_line = -(self.term.grid().history_size() as i64);
        self.marks
            .iter()
            .filter_map(|r| {
                let line = i64::from(r.line) - (now - r.epoch);
                (line >= min_line).then_some(RowMark {
                    mark: r.mark,
                    line: line as i32,
                })
            })
            .collect()
    }

    /// OSC 133 input/prompt/end markers mean idle; output means running. Keep
    /// state even when the corresponding old row has left scrollback.
    pub fn prompt_state(&self) -> crate::ipc::PromptState {
        use crate::ipc::PromptState;
        use crate::protocol::sidecar::ShellMark;
        match self.marks.back().map(|record| record.mark) {
            Some(ShellMark::OutputStart) => PromptState::Running,
            Some(_) => PromptState::Idle,
            None => PromptState::Unknown,
        }
    }

    /// Drain newly received OSC 133 transitions once, in byte-stream order.
    pub fn take_shell_mark_events(&mut self) -> Vec<crate::protocol::sidecar::ShellMark> {
        self.pending_shell_marks.drain(..).collect()
    }

    /// Drain newly received OSC 9 / OSC 777 notifications once, in stream order (#195).
    pub fn take_notifications(&mut self) -> Vec<crate::protocol::sidecar::OscNotification> {
        self.pending_notifications.drain(..).collect()
    }

    /// 当前 OSC 9;4 进度(#199;None = 无/已清除)。
    pub fn progress(&self) -> Option<OscProgress> {
        self.progress
    }

    /// 排空一次进度变化(#199):外层 `Some(_)` = 自上次调用后变化过
    /// (内层为当前值,`None` = 已清除),`None` = 无变化。消费即复位脏标记。
    pub fn take_progress_change(&mut self) -> Option<Option<OscProgress>> {
        if self.progress_dirty {
            self.progress_dirty = false;
            Some(self.progress)
        } else {
            None
        }
    }

    /// A bounded producer queue can lose transitions before a subscriber queue
    /// fills. Consumers must invalidate their stream on this signal, then drain
    /// the retained tail; silently treating it as a complete stream is unsafe.
    pub fn take_shell_mark_overflow(&mut self) -> bool {
        std::mem::take(&mut self.shell_mark_overflow)
    }

    /// Read the latest physical rows without changing selection, viewport scroll
    /// or damage. Alternate screens never expose the main buffer's history.
    /// Construct backwards so even huge histories/combining sequences allocate
    /// only the requested byte budget. On overflow, retain a UTF-8 suffix.
    pub fn dump_text(
        &self,
        max_lines: usize,
        include_scrollback: bool,
        max_bytes: usize,
    ) -> TextSnapshot {
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        if cols == 0 {
            return TextSnapshot {
                text: String::new(),
                truncated: false,
                cols: 0,
                rows,
            };
        }
        let history = if include_scrollback && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            grid.history_size()
        } else {
            0
        };
        let available = rows + history;
        let count = max_lines.min(available);
        let mut truncated = count < available;
        // Reversed UTF-8 *bytes*, reversed back once at the end. Never split a
        // scalar, including when the first omitted scalar has several bytes.
        let mut reversed = Vec::with_capacity(max_bytes.min(4096));
        let mut push = |ch: char| {
            if ch.len_utf8() > max_bytes.saturating_sub(reversed.len()) {
                return false;
            }
            let mut bytes = [0; 4];
            reversed.extend(ch.encode_utf8(&mut bytes).as_bytes().iter().rev());
            true
        };
        'lines: for distance in 0..count {
            let line = rows as i32 - 1 - distance as i32;
            let row = &grid[Line(line)];
            let wrapped = row[Column(cols - 1)].flags.contains(CellFlags::WRAPLINE);
            if !wrapped && !push('\n') {
                truncated = true;
                break;
            }
            let mut trim_spaces = !wrapped;
            for column in (0..cols).rev() {
                let cell = &row[Column(column)];
                if cell
                    .flags
                    .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let extra = cell.zerowidth().unwrap_or_default();
                // Alacritty stores HT in its starting blank cell and leaves the
                // cells it crossed intact. Export that one cell as a space;
                // emitting HT plus the crossed cells would expand tabs twice.
                let primary = if cell.c == '\t' { ' ' } else { cell.c };
                for ch in extra.iter().rev().copied().chain(std::iter::once(primary)) {
                    if trim_spaces && ch == ' ' {
                        continue;
                    }
                    trim_spaces = false;
                    if !push(ch) {
                        truncated = true;
                        break 'lines;
                    }
                }
            }
        }
        reversed.reverse();
        TextSnapshot {
            cols,
            rows,
            text: String::from_utf8(reversed).expect("complete UTF-8 scalars reversed twice"),
            truncated,
        }
    }

    /// D37 状态点:最近一个 D 的 exit code;其后的 B(命令开始)清除。
    /// 外层 None = 无点;内层 None = D 带不可解析参数(灰点)。
    /// A/C 不影响状态(继续向前找)。
    pub fn last_exit_code(&self) -> Option<Option<i32>> {
        for m in self.marks.iter().rev() {
            match m.mark {
                crate::protocol::sidecar::ShellMark::CommandEnd { exit } => return Some(exit),
                crate::protocol::sidecar::ShellMark::CommandStart => return None,
                _ => {}
            }
        }
        None
    }

    pub fn resize(&mut self, size: ScreenSize) {
        self.size = size;
        self.term.resize(size);
        lock(&self.proxy.0).size = Some(size);
    }

    /// 查询应答用的格子像素尺寸(dwrite 度量产出自 mica-render,启动后立即设置真值)
    pub fn set_cell_metrics(&mut self, cell_width: u16, cell_height: u16) {
        self.proxy.0.lock().unwrap_or_else(|e| e.into_inner()).cell = (cell_width, cell_height);
    }

    /// 热替换调色板:此后 OSC 4/10/11/12 查询按新 palette 应答。
    /// 渲染侧的同步换肤由调用方(app)一并驱动,两处同源才不各说各话。
    pub fn set_palette(&mut self, palette: &Palette) {
        lock(&self.proxy.0).palette = *palette;
    }

    /// Drain damage accumulated since the last call, then reset the term's
    /// damage state (upstream contract: consume implies reset).
    ///
    /// 视口行以外(滚出屏的历史行)一律丢弃:渲染只见视口。已知语义:上游
    /// `Term::damage()` 恒把当前光标行计入(保守正确),所以经本 API 拿到
    /// 空集 `Lines(vec![])` 不可达;空集分支是 render 层的库级兜底。
    pub fn take_damage(&mut self) -> Damage {
        if !self.has_drawn {
            // 首帧哨兵:无消费历史,强制全量。仍要先消费一次 damage():它的
            // 副作用是把上游 last_cursor 同步到当前光标——若跳过,首帧之后
            // 光标一动,(0,0) 旧位会被误伤一行假脏(对拍测试踩出的坑)。
            // 此时 damage 状态构造即 full,消费结果必为 Full,返回值可弃
            self.has_drawn = true;
            let _ = self.term.damage();
            self.term.reset_damage();
            return Damage::Full;
        }
        let screen_lines = self.size.screen_lines();
        let damage = match self.term.damage() {
            TermDamage::Full => Damage::Full,
            TermDamage::Partial(bounds) => {
                let mut rows: Vec<usize> = bounds
                    .filter_map(|b| (b.line < screen_lines).then_some(b.line))
                    .collect();
                // 上游迭代器按行升序且唯一;显式排序去重把契约钉在本层,
                // 不依赖上游迭代器的实现细节
                rows.sort_unstable();
                rows.dedup();
                Damage::Lines(rows)
            }
        };
        self.term.reset_damage();
        // 图形 store 突变(放置增删/图像替换)不在 Term 脏区模型里:
        // 置过 graphics_dirty 就强制 Full,app 始终重建合成
        if std::mem::take(&mut self.graphics_dirty) {
            Damage::Full
        } else {
            damage
        }
    }

    /// Drain replies that must be written back into the pty (DSR/OSC answers).
    pub fn take_pty_writes(&mut self) -> Vec<String> {
        std::mem::take(&mut lock(&self.proxy.0).pty_writes)
    }

    // ---- 图形协议读取面(#199 P1-5A;合成由 mica-render/app 做)----

    /// 是否存在图像/放置/拼装态。
    pub fn has_images(&self) -> bool {
        !self.graphics.is_empty()
    }

    /// 按 id 只读像素(渲染上传纹理用)。
    pub fn image_data(&self, image_id: u32) -> Option<&crate::protocol::graphics::StoredImage> {
        self.graphics.image(image_id)
    }

    /// 当前可见放置:行坐标已换算到当前视口(含 display_offset 与 epoch),
    /// 过滤备用屏不匹配与完全出视口者。
    pub fn visible_images(&self) -> Vec<crate::protocol::graphics::VisibleImage> {
        self.graphics.visible(
            self.monotonic_epoch(),
            self.term.grid().display_offset() as i64,
            self.size.screen_lines as i64,
            self.term.mode().contains(TermMode::ALT_SCREEN),
        )
    }

    pub fn take_title(&mut self) -> Option<String> {
        std::mem::take(&mut lock(&self.proxy.0).title)
    }

    /// 标题事件排空(T5):`Some(Some(t))` = OSC 0/2 设新标题;
    /// `Some(None)` = 复位(`Event::ResetTitle`,消费方应回退默认标题);
    /// `None` = 自上次调用以来无标题事件。消费即复位。
    pub fn take_title_change(&mut self) -> Option<Option<String>> {
        let mut st = lock(&self.proxy.0);
        if st.title_reset {
            st.title_reset = false;
            Some(st.title.take())
        } else {
            st.title.take().map(Some)
        }
    }

    /// BEL 排空(T5):自上次调用以来是否响过铃(计数语义,重复 BEL
    /// 折叠成一次 true)。消费方据此做视觉/听觉提示或任务栏闪烁。
    pub fn take_bell(&mut self) -> bool {
        let mut st = lock(&self.proxy.0);
        let rang = st.bell_count > 0;
        st.bell_count = 0;
        rang
    }

    /// #57 搜索用尺寸打包:(历史行数, 视口行数, grid 引用)——app 层
    /// 不 import alacritty trait 的取值捷径
    pub fn grid_dims(&self) -> (usize, usize, &Grid<Cell>) {
        let g = self.term.grid();
        (g.history_size(), g.screen_lines(), g)
    }

    pub fn grid(&self) -> &Grid<Cell> {
        self.term.grid()
    }

    /// 当前 kitty keyboard flags(M4a):四渐进位的并集;全零走 legacy。
    pub fn kitty_flags(&self) -> crate::protocol::kitty::KittyFlags {
        let mode = self.term.mode();
        let mut bits = 0u32;
        // 位值与上游 TermMode(1<<18..22)锁死;不能直接读私有位,经 mode
        // contains 判定后重组
        use alacritty_terminal::term::TermMode;
        const KITTY_BITS: [(u32, u32); 4] = [
            (1 << 18, 1 << 18),
            (1 << 19, 1 << 19),
            (1 << 21, 1 << 21),
            (1 << 22, 1 << 22),
        ];
        for (mode_bit, out_bit) in KITTY_BITS {
            if mode.contains(TermMode::from_bits_truncate(mode_bit)) {
                bits |= out_bit;
            }
        }
        crate::protocol::kitty::KittyFlags(bits)
    }

    /// bracketed paste(DECSET 2004)是否激活——粘贴路径据此包裹。
    pub fn bracketed_paste_active(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .mode()
            .contains(TermMode::from_bits_truncate(1 << 4))
    }

    /// DECCKM(DECSET 1)application cursor keys:编码器据此把导航键发成
    /// SS3 而非 CSI。
    pub fn app_cursor_mode(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// DECTCEM (DEC private mode 25). A TUI may move the cursor to repaint
    /// while keeping it hidden; this takes precedence over shape/blink settings.
    pub fn cursor_visible(&self) -> bool {
        self.term.mode().contains(TermMode::SHOW_CURSOR)
    }

    /// 当前光标样式(DECSCUSR;未设走上游默认块状)。
    pub fn cursor_style(&self) -> CursorStyle {
        self.term.cursor_style()
    }

    /// 光标形状三类归一(HollowBlock 等变体并入 Block)。
    pub fn cursor_shape(&self) -> CursorShape {
        match self.cursor_style().shape {
            CursorShape::Underline => CursorShape::Underline,
            CursorShape::Beam => CursorShape::Beam,
            _ => CursorShape::Block,
        }
    }

    /// 视口滚动(scrollback)。Delta(正) 向历史方向,Bottom 归零跟随。
    /// 手动滚动重置 jump 锚(D37:锚只在连续 jump 链中保持)。
    pub fn scroll_display(&mut self, scroll: Scroll) {
        self.jump_ref = None;
        self.term.scroll_display(scroll);
    }

    /// OSC 133 prompt 间跳转(D37)。锚 = 上次跳转目标(经 epoch 换算),
    /// 无锚时取当前视口顶行;目标 prompt 行置于视口顶(负 Line = 历史区,
    /// 活动屏内的目标只能归底跟随——无法滚出负偏移,天然限制)。
    /// next 越过最新 prompt = 回底部跟随。返回是否发生滚动(需重绘)。
    pub fn jump_prompt(&mut self, forward: bool) -> bool {
        let now = self.monotonic_epoch();
        let min_line = -(self.term.grid().history_size() as i64);
        let ref_line = match self.jump_ref {
            Some((l, e)) => (i64::from(l) - (now - e)).max(min_line) as i32,
            None => -(self.term.grid().display_offset() as i32),
        };
        let prompts = self
            .marks
            .iter()
            .filter(|m| matches!(m.mark, crate::protocol::sidecar::ShellMark::PromptStart))
            .filter_map(|m| {
                let line = i64::from(m.line) - (now - m.epoch);
                (line >= min_line).then_some(line as i32)
            });
        let target = if forward {
            prompts.filter(|&l| l > ref_line).min()
        } else {
            prompts.filter(|&l| l < ref_line).max()
        };
        match target {
            Some(l) => {
                let want = (-l).max(0) as usize;
                let delta = want as i32 - self.term.grid().display_offset() as i32;
                if delta != 0 {
                    self.term.scroll_display(Scroll::Delta(delta));
                }
                self.jump_ref = Some((l, now));
                delta != 0
            }
            None => {
                if forward && self.term.grid().display_offset() > 0 {
                    self.term.scroll_display(Scroll::Bottom);
                    self.jump_ref = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 当前滚动偏移(0 = 钉在屏幕底跟随输出)。
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// 视口滚到指定偏移(#57 搜索跳转用):目标行 buffer 坐标 → 置于
    /// 视口上 1/3 处(首尾行留上下文)。line 为 buffer 行(负 = 历史)。
    /// 返回是否滚动(需重绘)。jump 锚重置(与手动滚动同语义)。
    pub fn scroll_to_line(&mut self, line: i32) -> bool {
        let screen = self.term.grid().screen_lines() as i32;
        // line 是视口顶的 buffer 坐标(负 = 历史)。目标 = 让该行出现在
        // 视口上 1/3;clamp 到 [0, history]
        let want_top = line - screen / 3;
        let hist = self.term.grid().history_size() as i32;
        let want = (-want_top).clamp(0, hist) as usize;
        let cur = self.term.grid().display_offset() as i32;
        let delta = want as i32 - cur;
        if delta != 0 {
            self.jump_ref = None;
            self.term.scroll_display(Scroll::Delta(delta));
            true
        } else {
            false
        }
    }

    // ---- 选择(M2a/T3):状态与拼接全用上游成品,这里只做薄封装 ----

    /// 开始一次选择(按下/双击/三击分别传 Simple/Semantic/Lines)。
    /// point 为 buffer 坐标(视口行 + display_offset)。
    pub fn selection_begin(&mut self, ty: SelectionType, point: Point, side: Side) {
        self.sel_end = point;
        self.term.selection = Some(Selection::new(ty, point, side));
    }

    /// 拖动更新选区末端。
    pub fn selection_update(&mut self, point: Point, side: Side) {
        self.sel_end = point;
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, side);
        }
    }

    /// 拖选接续滚轮(M5a/T6):活动选区端点扩到视口顶/底行,列保持端点
    /// 原值。返回是否变化。方向语义:滚轮向上 = 端点跟到视口顶,向下 =
    /// 跟到底——与选区几何无关(anchor 与被推端点间的区域即增长方向)。
    pub fn selection_extend_edge(&mut self, to_top: bool) -> bool {
        if self.term.selection.is_none() {
            return false;
        }
        let rows = self.size.screen_lines() as i32;
        let offset = self.term.grid().display_offset() as i32;
        let line = if to_top { -offset } else { rows - 1 - offset };
        if self.sel_end.line == Line(line) {
            return false; // 已在边缘,幂等
        }
        let point = Point::new(Line(line), self.sel_end.column);
        self.sel_end = point;
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, Side::Left);
        }
        true
    }

    /// 清空选区(点击空白/ESC/复制后)。
    pub fn selection_clear(&mut self) {
        self.term.selection = None;
    }

    /// 是否存在选区锚点。与 `selection_range` 的区别:单击落下的零宽
    /// 锚点也算"有选区"(to_range 对零宽返回 None),Shift+Click 扩选
    /// 依据的是锚点存在,而非已形成非空范围。
    pub fn has_selection(&self) -> bool {
        self.term.selection.is_some()
    }

    /// 选区规范化范围(起点 ≤ 终点),渲染高亮判定用。
    pub fn selection_range(&self) -> Option<SelectionRange> {
        self.term
            .selection
            .as_ref()
            .and_then(|sel| sel.to_range(&self.term))
    }

    /// 注册系统剪贴板读取闭包(OSC 52 读向):主线程排空事件时调用。
    pub fn set_clipboard_provider(&mut self, f: Arc<dyn Fn() -> String + Send + Sync>) {
        lock(&self.proxy.0).clipboard_provider = f;
    }

    /// 排空 OSC 52 的写向文本(app 转交系统剪贴板)。
    pub fn take_clipboard_out(&mut self) -> Vec<String> {
        std::mem::take(&mut lock(&self.proxy.0).clipboard_out)
    }

    /// 选区文本(上游拼接,含 wrap 语义)。
    /// OSC 7 上报的工作目录(新标签继承用;None = 未广播)
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// 应用是否捕获鼠标(见 MouseMode;Shift 绕过由 app 层处理)
    pub fn mouse_mode(&self) -> MouseMode {
        use alacritty_terminal::term::TermMode;
        let m = self.term.mode();
        if m.contains(TermMode::MOUSE_MOTION) {
            MouseMode::Motion
        } else if m.contains(TermMode::MOUSE_DRAG) {
            MouseMode::Drag
        } else if m.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseMode::Click
        } else {
            MouseMode::Off
        }
    }

    /// SGR 鼠标编码(DECSET 1006);false = legacy X10
    pub fn mouse_sgr(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.mode().contains(TermMode::SGR_MOUSE)
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// #81 回看全文(历史 + 视口)导出:行拼接带换行,供 write_scrollback
    /// 写文件用。上游 Term::bounds_to_string 覆盖全 buffer 坐标域即可
    pub fn scrollback_text(&self) -> String {
        let hist = self.term.grid().history_size() as i32;
        let cols = self.term.grid().columns();
        let top = Point::new(Line(-hist), Column(0));
        let bottom = Point::new(
            Line(self.term.grid().screen_lines() as i32 - 1),
            Column(cols.saturating_sub(1)),
        );
        self.term.bounds_to_string(top, bottom)
    }

    pub fn size(&self) -> ScreenSize {
        self.size
    }
}

#[cfg(test)]
mod tests {
    // Step 1 的测试原样移入此处
    use super::*;
    use alacritty_terminal::event::Event;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
    use std::sync::Arc;

    fn char_at(surface: &Surface, line: usize, column: usize) -> char {
        surface.grid()[Line(line as i32)][Column(column)].c
    }

    #[test]
    fn printed_text_lands_in_grid() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"hello");
        let row: String = (0..5).map(|c| char_at(&s, 0, c)).collect();
        assert_eq!(row, "hello");
    }

    #[test]
    fn crlf_moves_to_next_line() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"ab\r\ncd");
        let row: String = (0..2).map(|c| char_at(&s, 1, c)).collect();
        assert_eq!(row, "cd");
    }

    #[test]
    fn ansi_sgr_sets_foreground() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"\x1b[31mX");
        let cell = &s.grid()[Line(0)][Column(0)];
        assert_eq!(cell.fg, Color::Named(NamedColor::Red));
    }

    #[test]
    fn resize_preserves_content() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"hello");
        s.resize(ScreenSize::new(20, 5));
        let row: String = (0..5).map(|c| char_at(&s, 0, c)).collect();
        assert_eq!(row, "hello");
        assert_eq!(s.size(), ScreenSize::new(20, 5));
    }

    #[test]
    fn osc_title_is_collected() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"\x1b]0;my title\x07");
        assert_eq!(s.take_title(), Some("my title".to_string()));
    }

    // ---- OSC 7 → 本机路径(P1-2A:POSIX 前导 '/' 保留,盘符形态才剥) ----

    #[test]
    fn osc7_to_path_preserves_posix_leading_slash_with_and_without_host() {
        // 带主机名:旧实现误剥前导 '/',得到 "home/alice/proj"
        assert_eq!(
            osc7_to_path("file://myhost/home/alice/proj"),
            "/home/alice/proj"
        );
        // 空 authority(file:///)同样保留根
        assert_eq!(osc7_to_path("file:///home/alice/proj"), "/home/alice/proj");
        // 根路径本体
        assert_eq!(osc7_to_path("file://myhost/"), "/");
        assert_eq!(osc7_to_path("file:///"), "/");
    }

    #[test]
    fn osc7_to_path_strips_slash_only_before_windows_drive_letter() {
        assert_eq!(osc7_to_path("file:///C:/Users/alice"), "C:/Users/alice");
        assert_eq!(
            osc7_to_path("file://myhost/C:/Users/alice"),
            "C:/Users/alice"
        );
        // 单字母目录不是盘符:前导 '/' 保留
        assert_eq!(osc7_to_path("file://myhost/a/dir"), "/a/dir");
    }

    #[test]
    fn osc7_to_path_percent_decodes_utf8_identically_for_posix_and_windows() {
        // POSIX:中文目录解码后仍带前导 '/'
        assert_eq!(
            osc7_to_path("file://myhost/home/%E4%B8%AD%E6%96%87"),
            "/home/中文"
        );
        assert_eq!(
            osc7_to_path("file:///home/%E7%9B%AE%E5%BD%95"),
            "/home/目录"
        );
        // Windows:盘符形态 + 中文同样适用
        assert_eq!(osc7_to_path("file:///C:/%E4%B8%AD"), "C:/中");
        assert_eq!(
            osc7_to_path("file://myhost/D:/%E9%A1%B9%E7%9B%AE"),
            "D:/项目"
        );
    }

    #[test]
    fn osc7_cwd_broadcast_lands_in_surface_with_leading_slash() {
        // 端到端:sidecar → osc7_to_path → surface.cwd
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"\x1b]7;file://myhost/home/alice/proj\x07");
        assert_eq!(s.cwd(), Some("/home/alice/proj"));
    }

    #[test]
    fn decset_cursor_keys_toggles_app_cursor_mode() {
        // DECSET 1 (DECCKM):编码器据此决定导航键走 SS3 还是 CSI
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert!(!s.app_cursor_mode());
        s.feed(b"\x1b[?1h");
        assert!(s.app_cursor_mode());
        s.feed(b"\x1b[?1l");
        assert!(!s.app_cursor_mode());
    }

    #[test]
    fn dectcem_changes_visibility_without_changing_shape_or_position_queries() {
        let mut s = Surface::new(ScreenSize::new(12, 5));
        assert!(
            s.cursor_visible(),
            "normal terminal starts with a visible cursor"
        );
        s.feed(b"\x1b[6 q\x1b[?25l\x1b[4;7H\x1b[6n");
        assert!(!s.cursor_visible());
        assert_eq!(
            s.cursor_shape(),
            CursorShape::Beam,
            "visibility does not rewrite shape"
        );
        assert_eq!(
            s.take_pty_writes(),
            vec!["\x1b[4;7R"],
            "hidden cursor still has a logical position"
        );
        s.feed(b"\x1b[?25h\x1b[6n");
        assert!(s.cursor_visible());
        assert_eq!(s.cursor_shape(), CursorShape::Beam);
        assert_eq!(
            s.take_pty_writes(),
            vec!["\x1b[4;7R"],
            "show must not move the cursor"
        );
    }

    #[test]
    fn poisoned_proxy_state_is_recovered_not_fatal() {
        let proxy = EventProxy::default();
        // 人为毒化:持锁 panic(静默 panic hook,保持测试输出干净)
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = proxy.0.lock().unwrap();
            panic!("deliberate poison");
        }));
        std::panic::set_hook(prev_hook);
        // 毒化后事件投递必须继续工作,而不是连锁 panic 炸掉标签
        proxy.send_event(Event::Bell);
        assert!(lock(&proxy.0).pty_writes.is_empty());
    }

    #[test]
    fn proxy_answers_color_requests_into_pty_writes() {
        // 直接驱动事件代理,不依赖 Term 对 OSC 查询的具体映射
        let proxy = EventProxy::default();
        let format = Arc::new(|rgb: Rgb| {
            format!(
                "\x1b]10;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}",
                rgb.r >> 4,
                rgb.r & 0xf,
                rgb.g >> 4,
                rgb.g & 0xf,
                rgb.b >> 4,
                rgb.b & 0xf
            )
        });
        proxy.send_event(Event::ColorRequest(256, format));
        let writes = proxy.0.lock().unwrap().pty_writes.clone();
        assert!(writes[0].starts_with("\x1b]10;rgb:"));
    }

    /// 回答应答值的直读格式:6 位 hex,便于断言具体颜色。
    fn fmt_rgb() -> Arc<dyn Fn(Rgb) -> String + Send + Sync> {
        Arc::new(|rgb: Rgb| format!("{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b))
    }

    #[test]
    fn color_request_answers_palette_after_set_palette() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        let mut custom = Palette::DEFAULT;
        custom.apply_pair("palette", "1=#ff5555").unwrap();
        s.set_palette(&custom);
        // OSC 4 查询槽 1:必须答替换后的 palette 值,而非旧的全白
        s.proxy.send_event(Event::ColorRequest(1, fmt_rgb()));
        assert_eq!(s.take_pty_writes(), vec!["ff5555".to_string()]);
    }

    #[test]
    fn color_request_osc12_answers_cursor_color() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        let mut custom = Palette::DEFAULT;
        custom.apply_pair("cursor-color", "#00ff00").unwrap();
        s.set_palette(&custom);
        s.proxy.send_event(Event::ColorRequest(258, fmt_rgb()));
        assert_eq!(s.take_pty_writes(), vec!["00ff00".to_string()]);
    }

    #[test]
    fn mouse_mode_maps_decset_bits() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert_eq!(s.mouse_mode(), MouseMode::Off);
        s.feed(b"\x1b[?1002;1006h");
        assert_eq!(s.mouse_mode(), MouseMode::Drag);
        assert!(s.mouse_sgr(), "1006 = SGR");
        s.feed(b"\x1b[?1003h\x1b[?1002l");
        assert_eq!(s.mouse_mode(), MouseMode::Motion);
        s.feed(b"\x1b[?1000l\x1b[?1003l\x1b[?1006l");
        assert_eq!(s.mouse_mode(), MouseMode::Off);
        assert!(!s.mouse_sgr());
    }

    #[test]
    fn truecolor_bg_reaches_grid() {
        // 连续真彩 SGR:fg(38;2) 后 bg(48;2) 是否丢(claude logo 形态)
        let cases: Vec<(&str, bool)> = vec![
            ("\x1b[38;2;215;119;87m\x1b[48;2;0;0;0m ", true), // 两条分开
            ("\x1b[38;2;215;119;87;48;2;0;0;0m ", true),      // 同一条合并
            ("\x1b[38;5;196m\x1b[48;2;0;0;0m ", true),        // 256色fg + 真彩bg
            ("\x1b[48;2;0;0;0m ", true),                      // 裸 bg(对照,已知过)
        ];
        for (seq, want_bg) in cases {
            let mut s = Surface::new(ScreenSize::new(20, 4));
            s.feed(seq.as_bytes());
            let c = &s.grid()[Line(0)][Column(0)];
            let ok = matches!(c.bg, alacritty_terminal::vte::ansi::Color::Spec(_));
            println!("{seq:?} -> bg={:?} (want_bg={want_bg})", c.bg);
            assert_eq!(ok, want_bg, "{seq:?}");
        }
    }

    #[test]
    fn color_request_default_answers_fg_and_bg() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // 256=前景(白)、257=背景(#282c34,Ghostty 官方默认)——M0 全答白是
        // 欠账,现在按 palette 分流
        s.proxy.send_event(Event::ColorRequest(256, fmt_rgb()));
        assert_eq!(s.take_pty_writes(), vec!["ffffff".to_string()]);
        s.proxy.send_event(Event::ColorRequest(257, fmt_rgb()));
        assert_eq!(s.take_pty_writes(), vec!["282c34".to_string()]);
    }

    #[test]
    fn size_query_uses_construction_dimensions() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        let format = Arc::new(|ws: WindowSize| format!("{}x{}", ws.num_cols, ws.num_lines));
        s.proxy.send_event(Event::TextAreaSizeRequest(format));
        assert_eq!(s.take_pty_writes(), vec!["10x3".to_string()]);
    }

    // ---- Task 8: 脏区跟踪 ----

    #[test]
    fn take_damage_first_frame_is_full() {
        // 首帧哨兵:term 的 damage 状态构造即 full,本应自然 Full;哨兵把该
        // 前提钉死在本层,不赌上游实现
        let mut s = Surface::new(ScreenSize::new(10, 5));
        assert_eq!(s.take_damage(), Damage::Full);
    }

    #[test]
    fn damage_reports_exactly_touched_rows_sorted_deduped() {
        let mut s = Surface::new(ScreenSize::new(10, 5));
        s.take_damage(); // 首帧哨兵烧掉
        s.feed(b"one"); // 行 0(光标同在行 0)
        s.feed(b"\x1b[3;1Htwo"); // HVP 到行 2 写入:行 0 旧光标位 + 行 2
        assert_eq!(s.take_damage(), Damage::Lines(vec![0, 2]));
    }

    #[test]
    fn damage_after_reset_reports_cursor_row_only() {
        // 无输入无移动的帧:上游 Term::damage() 恒伤当前光标行(保守正确),
        // 所以 Lines 空集经这条 API 不可达;空集分支由 frame 层单测覆盖
        let mut s = Surface::new(ScreenSize::new(10, 5));
        s.take_damage(); // 首帧哨兵
        assert_eq!(s.take_damage(), Damage::Lines(vec![0]));
    }

    #[test]
    fn resize_marks_full_damage() {
        // 结构性失配(行数/列数变化)必须全量:Term::resize 标 full,
        // take_damage 如实翻译
        let mut s = Surface::new(ScreenSize::new(10, 5));
        s.take_damage(); // 首帧哨兵
        s.feed(b"hello");
        s.resize(ScreenSize::new(20, 8));
        assert_eq!(s.take_damage(), Damage::Full);
    }

    #[test]
    fn clear_screen_marks_full_damage() {
        // ED 2(cls 等价):上游 clear_screen 走 mark_fully_damaged
        let mut s = Surface::new(ScreenSize::new(10, 5));
        s.take_damage(); // 首帧哨兵
        s.feed(b"hello");
        s.feed(b"\x1b[2J");
        assert_eq!(s.take_damage(), Damage::Full);
    }

    #[test]
    fn sentinel_consumes_damage_so_cursor_chain_stays_synced() {
        // 回归(Task 8 复审):哨兵若不消费 damage(),last_cursor 停在默认
        // (0,0),下一帧光标在非零行时会把 (0,0) 误伤进来。烧哨兵前先把
        // 光标挪到非零行——本用例恰好区分“消费过”与“只 reset 过”
        let mut s = Surface::new(ScreenSize::new(10, 5));
        s.feed(b"\x1b[3;1HX"); // 光标停行 2(哨兵燃烧前)
        assert_eq!(s.take_damage(), Damage::Full); // 哨兵
        assert_eq!(
            s.take_damage(),
            Damage::Lines(vec![2]),
            "last_cursor 已同步到行 2:不得出现 (0,0) 假伤"
        );
    }

    #[test]
    fn selection_spans_lines_and_clears() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"hello\r\nworld");
        use alacritty_terminal::index::{Column, Line};
        // Side::Left = 从该格左缘起(含本格);Right 会跳到下一格右缘
        s.selection_begin(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        s.selection_update(Point::new(Line(1), Column(3)), Side::Left);
        let text = s.selection_text().expect("选区应有文本");
        assert!(text.contains("llo"), "首行尾部: {text:?}");
        assert!(text.contains("wor"), "次行首部: {text:?}");
        let range = s.selection_range().expect("选区应有 range");
        assert!(range.start.line <= range.end.line, "to_range 已规范顺序");
        assert!(range.contains(Point::new(Line(0), Column(4))));
        assert!(!range.contains(Point::new(Line(0), Column(0))));
        s.selection_clear();
        assert!(s.selection_text().is_none());
        assert!(s.selection_range().is_none());
    }

    #[test]
    fn zero_width_anchor_counts_as_selection_but_has_no_range() {
        // 单击落锚(不拖动)是零宽选区:has_selection 必须为 true,
        // 否则 app 层的 Shift+Click 扩选会把"从锚点扩选"误判成"重开
        // 新选区";而 to_range 对零宽返回 None 是上游既定语义。
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"hello\r\nworld");
        s.selection_begin(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        assert!(s.has_selection(), "单击锚点即选区存在");
        assert!(s.selection_range().is_none(), "零宽锚点无规范化范围");
        assert!(s.selection_text().is_none());
    }

    #[test]
    fn anchor_survives_scroll_then_update_spans_screens() {
        // 单击锚点 → 滚动历史 → 对新位置 update:选区必须跨屏拼出完整
        // 文本。这是"单击起点 + 滚屏 + Shift+Click 终点"的核心语义。
        // 坐标约定:update 收 buffer 坐标(视口行 - display_offset),
        // 锚点滚动后钉在原 buffer 行不动。锚点在 col 0 + Left 时其所在
        // 行贡献 0 格,range_simple 会把这条空边界行裁掉——规范化端点
        // 回退到锚点行的上一行行尾,这是上游既定语义,如实断言。
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // 3 屏内容:视口 3 行,历史 6 行;锚点落在偏移 0 时的视口首行
        s.feed(b"aaa\r\nbbb\r\nccc\r\nddd\r\neee\r\nfff\r\nggg\r\nhhh\r\niii");
        s.selection_begin(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        // 滚回两屏(display_offset = 6):视口显示 aaa/bbb/ccc
        s.term.scroll_display(Scroll::Delta(6));
        assert!(s.has_selection(), "滚动不得丢锚点");
        assert!(s.selection_range().is_none(), "仍未拖动,零宽");
        // 终点:当前视口行 1 = buffer 行 -5(bbb),列 2
        s.selection_update(Point::new(Line(-5), Column(2)), Side::Left);
        let range = s.selection_range().expect("扩选后应有 range");
        assert_eq!(range.start.line, Line(-5));
        assert_eq!(range.end.line, Line(-1), "空边界行被上游裁剪");
        let text = s.selection_text().expect("跨屏选区应有文本");
        // -5..-1 跨越两个视口屏(视口仅 3 行)
        assert!(text.contains("ccc"), "中间屏完整行: {text:?}");
        assert!(text.contains("fff"), "锚点侧屏行: {text:?}");
    }

    #[test]
    fn clear_drops_anchor_entirely() {
        // 显式清空后 Shift+Click 必须开新锚点,不得复活旧锚点
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"hello");
        s.selection_begin(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        assert!(s.has_selection());
        s.selection_clear();
        assert!(!s.has_selection(), "清空后无锚点");
        assert!(s.selection_range().is_none());
    }

    #[test]
    fn osc52_store_and_load_roundtrip() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        use alacritty_terminal::term::ClipboardType;
        // 写向:ClipboardStore → take_clipboard_out
        s.proxy.send_event(Event::ClipboardStore(
            ClipboardType::Clipboard,
            "remote-copy".into(),
        ));
        assert_eq!(s.take_clipboard_out(), vec!["remote-copy".to_string()]);
        assert!(s.take_clipboard_out().is_empty(), "排空语义");
        // 读向:provider 提供内容 → 应答进 pty_writes
        s.set_clipboard_provider(Arc::new(|| "board-content".to_string()));
        let fmt = Arc::new(|t: &str| format!("\x1b]52;{t}"));
        s.proxy
            .send_event(Event::ClipboardLoad(ClipboardType::Clipboard, fmt));
        assert_eq!(
            s.take_pty_writes(),
            vec!["\x1b]52;board-content".to_string()]
        );
        // 超限丢弃
        let big = "x".repeat(101 * 1024);
        s.proxy
            .send_event(Event::ClipboardStore(ClipboardType::Clipboard, big));
        assert!(s.take_clipboard_out().is_empty(), "超 100KB 静默丢弃");
    }

    /// 端到端(OSC 字节流 → 事件):不经过 ConPTY,验证 vte 段行为。
    #[test]
    fn osc52_sequence_feed_reaches_store() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // ESC ] 52 ; c ; <base64("hi")> BEL
        s.feed(b"\x1b]52;c;aGk=\x07");
        assert_eq!(
            s.take_clipboard_out(),
            vec!["hi".to_string()],
            "ST 终止符形态也要过:"
        );
        s.feed(b"\x1b]52;c;aGk=\x1b\\");
        assert_eq!(s.take_clipboard_out(), vec!["hi".to_string()]);
    }

    #[test]
    fn kitty_flags_follow_mode_set_and_push() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        use crate::protocol::kitty::KittyFlags;
        assert_eq!(s.kitty_flags(), KittyFlags::NONE, "初始无 kitty 位");
        // set-or 全量替换:CSI = flags u(1 = disambiguate)
        s.feed(b"\x1b[=1u");
        assert_eq!(s.kitty_flags(), KittyFlags::DISAMBIGUATE);
        // 再叠加 event types(全量替换语义:只留 bit19)
        s.feed(b"\x1b[=2u");
        assert_eq!(
            s.kitty_flags(),
            KittyFlags::REPORT_EVENT_TYPES,
            "set-or 全量替换"
        );
        // push/pop:push 置栈顶为该 mode,pop 恢复栈底(set 不入栈,栈空即 NO_MODE)
        s.feed(b"\x1b[>1u");
        assert_eq!(s.kitty_flags(), KittyFlags::DISAMBIGUATE);
        s.feed(b"\x1b[<1u");
        assert_eq!(
            s.kitty_flags(),
            KittyFlags::NONE,
            "栈空回 NO_MODE(set 不入栈)"
        );
    }

    #[test]
    fn bracketed_paste_mode_toggles() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert!(!s.bracketed_paste_active());
        s.feed(b"\x1b[?2004h");
        assert!(s.bracketed_paste_active());
        s.feed(b"\x1b[?2004l");
        assert!(!s.bracketed_paste_active());
    }

    #[test]
    fn sync_output_and_marks_flow_through_surface() {
        use crate::protocol::sidecar::ShellMark;
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert!(!s.sync_output_active());
        assert!(s.shell_marks().is_empty());
        // 2026h + 133;A 同流到达
        s.feed(b"\x1b[?2026h chunk1 \x1b]133;A\x1b\\ prompt");
        assert!(s.sync_output_active(), "2026h 后进入同步窗口");
        assert_eq!(
            s.shell_marks(),
            vec![RowMark {
                mark: ShellMark::PromptStart,
                line: 0
            }],
            "行号按块开始时的光标行记录(新屏光标在顶行)"
        );
        // 2026l 结束窗口
        s.feed(b"tail \x1b[?2026l");
        assert!(!s.sync_output_active());
        // 超时安全阀路径
        s.feed(b"\x1b[?2026h more");
        assert!(s.sync_output_active());
        s.mark_sync_flushed();
        assert!(!s.sync_output_active(), "超时强制放帧后窗口关闭");
    }

    #[test]
    fn marks_record_cursor_line_at_chunk_start() {
        use crate::protocol::sidecar::ShellMark;
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // 前一块把光标推到第 2 行;随后独立到达的 133;C 记录该行号
        s.feed(b"one\r\ntwo\r\n");
        s.feed(b"\x1b]133;C\x07out");
        assert_eq!(
            s.shell_marks(),
            vec![RowMark {
                mark: ShellMark::OutputStart,
                line: 2
            }]
        );
        // 幂等读:重复调用不消耗
        assert_eq!(s.shell_marks().len(), 1);
    }

    #[test]
    fn marks_shift_with_scrollback() {
        use crate::protocol::sidecar::ShellMark;
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // prompt 标记落在第 0 行(epoch 0),随后输出把屏幕滚 3 行
        s.feed(b"\x1b]133;A\x07PS> ");
        s.feed(b"l1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\n");
        let marks = s.shell_marks();
        assert_eq!(marks.len(), 1);
        assert_eq!(
            marks[0].mark,
            ShellMark::PromptStart,
            "标记类型保持;行号换算到当前视口系"
        );
        // 3 行屏:6 行文本+尾换行,前 3 行填屏后滚出 4 行 → history 4,
        // 原 0 行 → 0 - 4 = -4(滚进历史区,负 Line 语义)
        assert_eq!(marks[0].line, -4);
    }

    #[test]
    fn exit_code_state_from_marks() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert_eq!(s.last_exit_code(), None, "无标记无点");
        s.feed(b"\x1b]133;D;err=0\x07");
        assert_eq!(s.last_exit_code(), Some(Some(0)), "绿(0)");
        s.feed(b"\x1b]133;B\x07");
        assert_eq!(s.last_exit_code(), None, "B 清除");
        s.feed(b"\x1b]133;D;127\x07");
        assert_eq!(s.last_exit_code(), Some(Some(127)), "红(裸数字形态)");
        s.feed(b"\x1b]133;C\x07tail");
        assert_eq!(s.last_exit_code(), Some(Some(127)), "C 不影响");
        s.feed(b"\x1b]133;D;err=x\x07");
        assert_eq!(s.last_exit_code(), Some(None), "灰(参数不可解析)");
    }

    /// #199 P1-1A:OSC 9;4 状态机推进(Normal → Paused → Error →
    /// Indeterminate → 清除)与 take_progress_change 排空语义。
    #[test]
    fn progress_transitions_and_take_change_drain() {
        use crate::protocol::sidecar::{OscProgress, OscProgressKind};
        let pr = |state, value| Some(OscProgress { state, value });
        let mut s = Surface::new(ScreenSize::new(10, 3));
        assert_eq!(s.progress(), None, "初始无进度");
        assert_eq!(s.take_progress_change(), None, "初始无变化");

        // Normal(42)
        s.feed(b"\x1b]9;4;1;42\x07");
        assert_eq!(s.progress(), pr(OscProgressKind::Normal, Some(42)));
        assert_eq!(
            s.take_progress_change(),
            Some(pr(OscProgressKind::Normal, Some(42))),
            "变化必须可取到一次"
        );
        assert_eq!(s.take_progress_change(), None, "排空后脏标记复位");

        // 重复同值:不置脏
        s.feed(b"\x1b]9;4;1;42\x07");
        assert_eq!(s.take_progress_change(), None, "重复同值不重复推送");

        // Paused(42)(仅 state 变化)
        s.feed(b"\x1b]9;4;4;42\x07");
        assert_eq!(s.progress(), pr(OscProgressKind::Paused, Some(42)));
        assert_eq!(
            s.take_progress_change(),
            Some(pr(OscProgressKind::Paused, Some(42)))
        );

        // Error(85)
        s.feed(b"\x1b]9;4;2;85\x07");
        assert_eq!(s.progress(), pr(OscProgressKind::Error, Some(85)));
        assert_eq!(
            s.take_progress_change(),
            Some(pr(OscProgressKind::Error, Some(85)))
        );

        // Indeterminate(无值)
        s.feed(b"\x1b]9;4;3\x07");
        assert_eq!(s.progress(), pr(OscProgressKind::Indeterminate, None));
        assert_eq!(
            s.take_progress_change(),
            Some(pr(OscProgressKind::Indeterminate, None))
        );

        // 同块内多段跳变:last-wins,只推最终值
        s.feed(b"\x1b]9;4;1;10\x07\x1b]9;4;1;20\x07");
        assert_eq!(s.progress(), pr(OscProgressKind::Normal, Some(20)));
        assert_eq!(
            s.take_progress_change(),
            Some(pr(OscProgressKind::Normal, Some(20)))
        );

        // 清除(state 0):progress 归 None,但推送本身必须是 Some(None)
        s.feed(b"\x1b]9;4;0\x07");
        assert_eq!(s.progress(), None, "state 0 清除进度");
        assert_eq!(
            s.take_progress_change(),
            Some(None),
            "清除事件必须可观察(内层 None)"
        );
        // 已清除后再清除:无变化
        s.feed(b"\x1b]9;4;0\x07");
        assert_eq!(s.take_progress_change(), None, "重复清除不推送");
    }

    #[test]
    fn selection_extends_to_viewport_edge() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"aaa\r\nbbb\r\nccc\r\nddd\r\neee\r\n");
        // 选中行 1 的 0..3 列,滚轮向上 → 端点应跟到视口顶行(列保持)
        s.selection_begin(
            SelectionType::Simple,
            Point::new(Line(1), Column(0)),
            Side::Left,
        );
        s.selection_update(Point::new(Line(1), Column(3)), Side::Right);
        assert!(s.selection_extend_edge(true));
        let range = s.selection_range().expect("选区仍在");
        // 排序 span:端点 (0,3) < anchor (1,0),故 start 即新端点
        assert_eq!(range.start.line, Line(0), "端点扩到视口顶行");
        assert_eq!(range.start.column, Column(3), "列保持端点原值");
        // 幂等:已在边缘
        assert!(!s.selection_extend_edge(true));
        // 向下跟到底行
        assert!(s.selection_extend_edge(false));
        let range = s.selection_range().expect("选区仍在");
        assert_eq!(range.end.line, Line(2), "端点跟到视口底行");
        // 无选区时 no-op
        s.selection_clear();
        assert!(!s.selection_extend_edge(true));
    }

    /// #57 scroll_to_line 契约:历史目标行应落在视口上 1/3;屏内目标
    /// 不滚出;clamp 不越界
    #[test]
    fn scroll_to_line_places_history_in_view() {
        let mut s = Surface::new(ScreenSize::new(20, 6));
        for i in 0..20 {
            s.feed(format!("line{i}\r\n").as_bytes());
        }
        let hist = s.grid().history_size();
        assert!(hist >= 14, "20 行进 6 行屏,历史 ≥14(得 {hist})");
        // 滚到最老历史行(buffer 行 = -(hist as i32))
        assert!(s.scroll_to_line(-(hist as i32)));
        // 目标行应可见:display_offset 使 oldest 的 view = offset - hist ≥ 0
        let off = s.display_offset() as i32;
        assert!(off > 0, "滚进历史区(offset={off})");
        let view_of_oldest = -(hist as i32) + off;
        assert!(
            (0..6).contains(&view_of_oldest),
            "最老行在视口内(view={view_of_oldest}, offset={off})"
        );
        // 屏内行(底部提示行,line ≥ 0):滚回底或保持可见,不得滚进历史
        let bottom_line = 5; // 视口底行(buffer 坐标在底跟随时 = 屏行)
        s.scroll_to_line(bottom_line);
        let off2 = s.display_offset();
        assert!(
            off2 as i32 + bottom_line >= 0 && (off2 as i32 + bottom_line) < 6 + off2 as i32,
            "屏内目标保持在视口内"
        );
        // clamp:更深的负行不越界(offset ≤ hist)
        s.scroll_to_line(-9999);
        assert!(s.display_offset() <= hist, "clamp 到历史深度");
    }

    #[test]
    fn jump_prompt_steps_through_prompts() {
        let mut s = Surface::new(ScreenSize::new(10, 4));
        s.feed(b"\x1b]133;A\x07p1\r\n");
        s.feed(b"\x1b]133;A\x07p2\r\n");
        s.feed(b"\x1b]133;A\x07p3\r\nout\r\n");
        // hist=1;prompt 当前行:p1=-1(历史)、p2=0、p3=1(活动屏)
        assert!(s.jump_prompt(false), "prev:唯一历史 prompt 命中");
        assert_eq!(s.display_offset(), 1, "目标行置于视口顶");
        assert!(!s.jump_prompt(false), "再往上没有 prompt");
        assert!(s.jump_prompt(true), "next:回到 p2");
        assert_eq!(s.display_offset(), 0);
        assert!(!s.jump_prompt(true), "p3 在活动屏内,无需滚动即命中");
        assert!(!s.jump_prompt(true), "越过最新且已在底:无变化");
    }

    #[test]
    fn jump_prompt_next_past_all_snaps_to_bottom() {
        let mut s = Surface::new(ScreenSize::new(10, 2));
        s.feed(b"\x1b]133;A\x07p1\r\n");
        s.feed(b"\x1b]133;A\x07p2\r\n");
        s.feed(b"x\r\ny\r\nz\r\n");
        // hist=4,p1=-4、p2=-3;滚到顶(offset 4,ref=-4)
        s.scroll_display(ScrollCommand::Top);
        assert_eq!(s.display_offset(), 4);
        assert!(s.jump_prompt(true));
        assert_eq!(s.display_offset(), 3, "跳到 p2");
        // ref=-3,无更靠下的 prompt → 回底跟随
        assert!(s.jump_prompt(true));
        assert_eq!(s.display_offset(), 0, "越过全部 prompt = 回底");
    }

    #[test]
    fn manual_scroll_resets_jump_anchor() {
        let mut s = Surface::new(ScreenSize::new(10, 4));
        s.feed(b"\x1b]133;A\x07p1\r\n");
        s.feed(b"\x1b]133;A\x07p2\r\n");
        s.feed(b"\x1b]133;A\x07p3\r\nout\r\n");
        assert!(s.jump_prompt(false));
        assert_eq!(s.display_offset(), 1);
        // 手动滚回底:锚清除,next 的参照回到视口顶(0)而非锚(-1)
        s.scroll_display(ScrollCommand::Bottom);
        assert_eq!(s.display_offset(), 0);
        assert!(s.jump_prompt(false), "锚已重置,ref=0 再次命中 p1(-1)");
        assert_eq!(s.display_offset(), 1);
    }

    /// D29 吞吐预算:sidecar 双解析的回归。10MB 混合负载(SGR 文本行),
    /// A = `Surface::feed`(含 sidecar),B = 直调主 `Processor::advance`
    /// (单解析基线,同 Term 配置)。回归 >5% 则按 spec 换字节前缀快筛。
    /// 秒级耗时,默认 ignore:`cargo test -p mica-core sidecar_throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn sidecar_throughput_budget() {
        let line =
            b"\x1b[32mhello world 0123456789 abcdefghijklmnopqrstuvwxyz \x1b[0m tail text\r\n";
        let target = 10 * 1024 * 1024;
        let mut data = Vec::with_capacity(target + line.len());
        while data.len() < target {
            data.extend_from_slice(line);
        }
        // 4KB 块:pty 读线程的真实粒度
        let chunks: Vec<&[u8]> = data.chunks(4096).collect();

        let mut a = Surface::new(ScreenSize::new(80, 24));
        let mut dur_a = std::time::Duration::MAX;
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            for c in &chunks {
                a.feed(c);
            }
            dur_a = dur_a.min(t0.elapsed());
        }

        let mut b = Surface::new(ScreenSize::new(80, 24));
        let mut dur_b = std::time::Duration::MAX;
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            for c in &chunks {
                b.parser.advance(&mut b.term, c);
            }
            dur_b = dur_b.min(t0.elapsed());
        }

        let regression = (dur_a.as_secs_f64() / dur_b.as_secs_f64() - 1.0) * 100.0;
        println!("A feed+sidecar = {dur_a:?}   B main-only = {dur_b:?}   回归 = {regression:.1}%");
        // 预算判定只在 release 成立:debug 下门控的字节扫描无优化,比例
        // 失真(实测 debug ~9% vs release ~2%),断言会误报
        if !cfg!(debug_assertions) {
            assert!(regression < 5.0, "D29 吞吐预算超支:{regression:.1}% > 5%");
        }
    }

    /// DECSCUSR(xterm 语义):1|2=块、3|4=下划线、5|6=beam;0=重置默认。
    #[test]
    fn decscusr_changes_cursor_shape() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"\x1b[2 q");
        assert_eq!(s.cursor_shape(), CursorShape::Block);
        s.feed(b"\x1b[3 q");
        assert_eq!(s.cursor_shape(), CursorShape::Underline, "3=下划线");
        s.feed(b"\x1b[4 q");
        assert_eq!(s.cursor_shape(), CursorShape::Underline, "4 仍是下划线");
        s.feed(b"\x1b[5 q");
        assert_eq!(s.cursor_shape(), CursorShape::Beam, "5=beam");
        s.feed(b"\x1b[6 q");
        assert_eq!(s.cursor_shape(), CursorShape::Beam);
        // 样式含闪烁位(奇数=闪烁)——shape 归一后不可见,style 透出
        s.feed(b"\x1b[3 q");
        assert!(s.cursor_style().blinking, "3 = 下划线闪烁");
        s.feed(b"\x1b[2 q");
        assert!(!s.cursor_style().blinking, "2 = 块不闪烁");
    }

    #[test]
    fn size_query_reports_default_then_set_cell_metrics() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        // 默认 8x16,与退役前的常量一致
        let format = Arc::new(|ws: WindowSize| {
            format!(
                "{}x{}x{}x{}",
                ws.num_cols, ws.num_lines, ws.cell_width, ws.cell_height
            )
        });
        s.proxy
            .send_event(Event::TextAreaSizeRequest(format.clone()));
        assert_eq!(s.take_pty_writes(), vec!["10x3x8x16".to_string()]);
        s.set_cell_metrics(12, 24);
        s.proxy.send_event(Event::TextAreaSizeRequest(format));
        assert_eq!(s.take_pty_writes(), vec!["10x3x12x24".to_string()]);
    }

    // ---- 图形协议集成(#199 P1-5A)----

    use crate::protocol::graphics::ImagePayload;

    fn b64(bytes: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .encode(bytes)
            .into_bytes()
    }

    fn kitty_apc(ctrl: &str, payload_b64: &[u8]) -> Vec<u8> {
        let mut v = format!("\x1b_G{ctrl};").into_bytes();
        v.extend_from_slice(payload_b64);
        v.extend_from_slice(b"\x1b\\");
        v
    }

    #[test]
    fn kitty_transmit_via_surface_anchors_at_cursor() {
        let mut s = Surface::new(ScreenSize::new(20, 6));
        s.feed(b"\x1b[3;5Hline"); // 光标 → 行 2 列 4,后随文本
        let px = vec![
            255u8, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 0, 255,
        ];
        s.take_pty_writes(); // 清掉无关应答
        s.feed(&kitty_apc("a=T,f=32,s=2,v=2", &b64(&px)));
        assert!(s.has_images(), "图像已入库");
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!(
            (vis[0].col, vis[0].row),
            (8, 2),
            "锚定序列终点光标(line 后)"
        );
        assert_eq!((vis[0].cols, vis[0].rows), (1, 1), "2×2px @8×16 格");
        assert_eq!((vis[0].pixel_width, vis[0].pixel_height), (2, 2));
        let img = s.image_data(vis[0].image_id).expect("id 可解析");
        assert_eq!(img.payload, ImagePayload::Rgba8(px));
        assert!(s.take_pty_writes().is_empty(), "i=0 自动 id 成功不回 OK");
    }

    #[test]
    fn kitty_query_replies_via_pty_writes_and_quiet_suppresses() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.feed(b"\x1b_Ga=q,i=31,s=1,v=1,f=24;AAAA\x1b\\");
        assert_eq!(s.take_pty_writes(), vec!["\x1b_Gi=31;OK\x1b\\".to_string()]);
        s.feed(b"\x1b_Ga=q\x1b\\");
        assert_eq!(s.take_pty_writes(), vec!["\x1b_G;OK\x1b\\".to_string()]);
        s.feed(b"\x1b_Ga=q,q=1\x1b\\");
        assert!(s.take_pty_writes().is_empty(), "q=1 抑制 OK");
        s.feed(b"\x1b_Ga=T,f=100,i=3,q=2;////\x1b\\");
        assert!(s.take_pty_writes().is_empty(), "q=2 连错误也抑制");
    }

    #[test]
    fn graphics_dirty_forces_full_damage() {
        let mut s = Surface::new(ScreenSize::new(10, 3));
        s.take_damage(); // 烧首帧哨兵
        s.feed(b"plain"); // 无图形:行级脏
        assert_eq!(s.take_damage(), Damage::Lines(vec![0]));
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1", &b64(&[1u8; 4])));
        assert_eq!(s.take_damage(), Damage::Full, "图形突变强制 Full");
        s.feed(b"more"); // 之后回到常规脏区
        assert_eq!(s.take_damage(), Damage::Lines(vec![0]));
    }

    #[test]
    fn graphics_placement_tracks_scrollback_and_display_offset() {
        let mut s = Surface::new(ScreenSize::new(10, 4));
        s.feed(b"\x1b[1;1H");
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1,i=9", &b64(&[1u8; 4])));
        let vis = s.visible_images();
        assert_eq!((vis[0].row, vis[0].col), (0, 0));
        // 8 行进 4 行屏 → history 5:放置换算行 = 0 - 5 = -5(epoch 精确追踪)
        s.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\n");
        assert!(s.has_images(), "放置仍在");
        assert!(s.visible_images().is_empty(), "完全滚出视口顶(行 -5)不可见");
        // 滚回历史:display_offset 精确抬升放置行
        s.scroll_display(ScrollCommand::Top);
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!(
            vis[0].row, 0,
            "滚到顶:放置回到视口行 0(epoch 换算 + offset)"
        );
        s.scroll_display(ScrollCommand::Bottom);
        assert!(s.visible_images().is_empty(), "回底跟随:再次滚出");
        // 滚出 scrollback 上限后清理
        let chunk = "fill line\r\n".repeat(100);
        for _ in 0..((SCROLLBACK_LIMIT / 100) + 2) {
            s.feed(chunk.as_bytes());
        }
        assert!(
            s.visible_images()
                .iter()
                .all(|v| v.row >= -(SCROLLBACK_LIMIT as i32)),
            "滚出历史的放置不再出现"
        );
    }

    #[test]
    fn graphics_alt_screen_isolation() {
        let mut s = Surface::new(ScreenSize::new(10, 4));
        s.feed(b"\x1b[?1049h"); // 进备用屏
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1,i=5", &b64(&[1u8; 4])));
        assert_eq!(s.visible_images().len(), 1, "备用屏内可见");
        s.feed(b"\x1b[?1049l"); // 回主屏
        assert_eq!(s.visible_images().len(), 0, "主屏看不到备用屏放置");
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1,i=6", &b64(&[2u8; 4])));
        assert_eq!(s.visible_images().len(), 1, "主屏自己的放置");
        assert_eq!(s.visible_images()[0].image_id, 6);
        // 再进备用屏:进入即清(alacritty `swap_alt` 对 inactive_grid 做
        // reset_region,备用屏格子清空——放置与格子对齐,旧放置随之清掉,
        // 不在空白格子上显示幻影);本会话新放置正常可见;不见主屏的 6。
        s.feed(b"\x1b[?1049h");
        assert_eq!(s.visible_images().len(), 0, "旧备用屏放置在进入时清空");
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1,i=7", &b64(&[3u8; 4])));
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].image_id, 7);
        assert!(
            s.image_data(5).is_some() && s.image_data(6).is_some(),
            "数据共存"
        );
        s.feed(b"\x1b[?1049l"); // 回主屏:主屏放置不受备用屏生命周期影响
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].image_id, 6);
    }

    /// T5:进入备用屏触发 `GraphicsStore::clear_screen(true)`(与 alacritty
    /// swap_alt 清空 inactive_grid 对齐);离开备用屏不清(放置随下一次
    /// 进入再清);同块"进入 + 放置"时清理先于放置。
    #[test]
    fn graphics_clear_screen_on_alt_entry() {
        let mut s = Surface::new(ScreenSize::new(10, 4));
        s.feed(&kitty_apc("a=T,f=32,s=1,v=1,i=1", &b64(&[1u8; 4])));
        assert_eq!(s.visible_images().len(), 1, "主屏放置");
        // 同一块内进入备用屏并放置:进入清理(此刻无旧备用屏放置)先于放置。
        let mut chunk = b"\x1b[?1049h".to_vec();
        chunk.extend_from_slice(&kitty_apc("a=T,f=32,s=1,v=1,i=2", &b64(&[2u8; 4])));
        s.feed(&chunk);
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1, "本会话放置保留");
        assert_eq!(vis[0].image_id, 2);
        // 离开再进入:旧放置(i=2)清空。
        s.feed(b"\x1b[?1049l\x1b[?1049h");
        assert_eq!(s.visible_images().len(), 0, "再进入清旧备用屏放置");
        // 主屏放置全程不受影响。
        s.feed(b"\x1b[?1049l");
        assert_eq!(s.visible_images().len(), 1);
        assert_eq!(s.visible_images()[0].image_id, 1);
    }

    /// T5 `scrollback-limit`:`new_with_scrollback` 生效——小上限下淘汰
    /// 更早发生(history 钳在新上限),`Surface::new` 仍用 10,000 常量。
    #[test]
    fn new_with_scrollback_caps_history() {
        let mut s = Surface::new_with_scrollback(ScreenSize::new(40, 4), 50);
        let chunk = "fill line\r\n".repeat(100);
        for _ in 0..5 {
            s.feed(chunk.as_bytes());
        }
        assert!(
            s.grid().history_size() <= 50,
            "历史上限应钳在配置值,实测 {}",
            s.grid().history_size()
        );
        let mut d = Surface::new(ScreenSize::new(40, 4));
        d.feed(chunk.as_bytes());
        assert!(d.grid().history_size() < SCROLLBACK_LIMIT);
    }

    /// T5:BEL 计数与 `take_bell` 排空;标题复位经 `take_title_change` 可观测。
    #[test]
    fn bell_and_title_reset_are_observable() {
        let mut s = Surface::new(ScreenSize::new(20, 4));
        assert!(!s.take_bell(), "无 BEL 时排空为 false");
        s.feed(b"\x07ring\x07ring");
        assert!(s.take_bell(), "多次 BEL 折叠成一次 true");
        assert!(!s.take_bell(), "消费即复位");

        s.feed(b"\x1b]0;my title\x07");
        assert_eq!(s.take_title(), Some("my title".to_string()));
        assert_eq!(s.take_title_change(), None, "无新标题事件");
        s.proxy.send_event(Event::ResetTitle);
        assert_eq!(
            s.take_title_change(),
            Some(None),
            "复位事件必须可观测(与无事件区分)"
        );
        // 复位后标题态为空:再设新标题走正常路径。
        s.feed(b"\x1b]2;next\x07");
        assert_eq!(s.take_title_change(), Some(Some("next".to_string())));
    }

    #[test]
    fn sixel_via_surface_anchors_and_decodes() {
        let mut s = Surface::new(ScreenSize::new(20, 6));
        s.feed(b"\x1b[2;3H");
        s.feed(b"\x1bPq#1;2;100;0;0~\x1b\\");
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!((vis[0].col, vis[0].row), (2, 1), "Sixel 锚定光标");
        assert_eq!((vis[0].pixel_width, vis[0].pixel_height), (1, 6));
        let img = s.image_data(vis[0].image_id).unwrap();
        match &img.payload {
            ImagePayload::Rgba8(px) => assert_eq!(&px[..4], &[255, 0, 0, 255]),
            _ => panic!("sixel 产 RGBA8"),
        }
    }

    /// Surface 层 1 字节切分不变性:整块 vs 逐字节,图像与放置一致。
    #[test]
    fn graphics_surface_bytewise_invariance() {
        let b = b64(&[7u8; 16]);
        let stream = [
            b"text\x1b[2;4H".to_vec(),
            kitty_apc("a=T,f=32,s=2,v=2,m=1,i=3", &b[..7]),
            kitty_apc("m=0", &b[7..]),
            b"\r\nmore\x1bP;1q#2;1;120;50;100!3~\x1b\\".to_vec(),
        ]
        .concat();
        let mut whole = Surface::new(ScreenSize::new(20, 6));
        whole.feed(&stream);
        let mut bytewise = Surface::new(ScreenSize::new(20, 6));
        for b in stream.iter() {
            bytewise.feed(&[*b]);
        }
        assert_eq!(whole.visible_images(), bytewise.visible_images());
        let wid = whole.visible_images()[0].image_id;
        let bid = bytewise.visible_images()[0].image_id;
        // 逐字节下自动 id 分配序列一致(同流同序)
        let a = whole.image_data(wid).cloned();
        let b = bytewise.image_data(bid).cloned();
        assert_eq!(a, b, "像素一致");
        assert_eq!(
            whole.take_pty_writes(),
            bytewise.take_pty_writes(),
            "应答一致"
        );
    }

    /// 图形与 OSC 133 同块到达:归并路径下光标读取仍按各自偏移。
    #[test]
    fn graphics_and_marks_interleave_in_one_chunk() {
        let mut s = Surface::new(ScreenSize::new(20, 6));
        let mut stream = b"\x1b]133;A\x07PS> ".to_vec();
        stream.extend_from_slice(&kitty_apc("a=T,f=32,s=1,v=1,i=1", &b64(&[1u8; 4])));
        stream.extend_from_slice(b"\r\n\x1b]133;B\x07cmd\r\nout");
        s.feed(&stream);
        // mark 行号:0(prompt)与 1(cmd)
        let marks = s.shell_marks();
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].line, 0);
        assert_eq!(marks[1].line, 1);
        // 图像锚在 prompt 行(prompt 文本已喂,光标列 4)
        let vis = s.visible_images();
        assert_eq!(vis.len(), 1);
        assert_eq!((vis[0].row, vis[0].col), (0, 4));
    }

    /// 滚回超过 10,000 行上限后:淘汰的历史提示符自动过滤,保留的提示符
    /// 坐标仍精确指向对应文本行且 jump_prompt 不漂移(#136)。
    #[test]
    fn shell_marks_stay_accurate_past_scrollback_cap() {
        let mut s = Surface::new(ScreenSize::new(40, 10));
        // 提示符 A:将被超过 10,000 行的新输出淘汰出历史
        s.feed(b"\x1b]133;A\x07PROMPT_A\r\n");
        let chunk = "fill line\r\n".repeat(200);
        for _ in 0..51 {
            s.feed(chunk.as_bytes());
        }
        // 此时已超过 10,000 行历史上限,再插入提示符 B 与后续 50 行 + 提示符 C
        s.feed(b"\x1b]133;A\x07PROMPT_B\r\n");
        s.feed("after b\r\n".repeat(50).as_bytes());
        s.feed(b"\x1b]133;A\x07PROMPT_C\r\n");

        assert_eq!(
            s.grid().history_size(),
            SCROLLBACK_LIMIT,
            "历史上限应保持 10,000"
        );
        let marks = s.shell_marks();
        assert_eq!(marks.len(), 2, "已淘汰的 PROMPT_A 应被过滤,仅剩 B/C");

        let row_text = |s: &Surface, line: i32| -> String {
            (0..8).map(|c| s.grid()[Line(line)][Column(c)].c).collect()
        };
        assert_eq!(
            row_text(&s, marks[0].line),
            "PROMPT_B",
            "PROMPT_B 坐标应精确"
        );
        assert_eq!(
            row_text(&s, marks[1].line),
            "PROMPT_C",
            "PROMPT_C 坐标应精确"
        );
        assert!(s.jump_prompt(false), "应能跳回 PROMPT_B");
        assert_eq!(
            row_text(&s, -(s.display_offset() as i32)),
            "PROMPT_B",
            "jump_prompt 必须精准落位 PROMPT_B"
        );
    }

    /// F1-02 扫描器单元测试:显式滚动序列的推行上界逐形态核对
    /// (LF/VT/FF、IND/NEL、SU/DL 钳位、REP 折行、前缀/字符串态不计数、
    /// 跨段续接、CAN 中止、Esc/CSI 态内 C0 仍 execute)。
    #[test]
    fn scroll_scan_counts_explicit_scroll_sequences() {
        // 普通换行:LF/CR;VT(0x0B)/FF(0x0C)同走 linefeed
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"hello\nworld\r\n", 24, 80), 2);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x0b\x0c", 24, 80), 2);
        // IND/NEL:1 行/序列
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1bD\x1bD\x1bE", 24, 80), 3);
        // SU:参数即行数,钳到屏高;缺参数/参数 0 → 1
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[10S", 24, 80), 10);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[999S", 24, 80), 24);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[S", 24, 80), 1);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[0;2S", 24, 80), 1);
        // DL(CSI M):光标在滚动区顶时同样推历史,上界同 SU
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[7M", 24, 80), 7);
        // REP:重复打印 N 字符,按宽字符 2 列/次保守放大 → 2N/cols + 1
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[163b", 24, 80), 163 * 2 / 80 + 1);
        // 带前缀(< = > ?)/中间字节的 final 要求空 intermediates 才滚动
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[?2026S\x1b[>1S\x1b[!p", 24, 80), 0);
        // OSC 字符串体内 LF 不执行;BEL 终止后恢复计数
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b]0;title\n\x07\n", 24, 80), 1);
        // F1-02 残余(a):DCS passthrough 体裸 0x9C(ST 的 C1 字节)——
        // vte 在此退回 Ground,其后 LF 恢复计数;体内 LF 是 put 不计数
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1bP1;2|body\x9C\n\n\n", 24, 80), 3);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1bP$q\ncounted-not\x9C\n", 24, 80), 1);
        // 合法 DCS 仍以 ESC \ (ST) 结尾:ESC 路径终止后 LF 照常计数
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1bP1$qbody\x1b\\\n", 24, 80), 1);
        // ESC 后中间字节:ESC ( D 是字符集切换,不是 IND
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b(D", 24, 80), 0);
        // Esc/CSI 态内 C0 仍 execute(vte 状态机行为)
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b\n\nD", 24, 80), 3);
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[\n\n10S", 24, 80), 12);
        // CAN 就地中止序列
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[5\x18S", 24, 80), 0);
        // 跨 feed 续接:参数与 final 分属两段,归属到 dispatch 的一段
        let mut sc = ScrollScan::default();
        assert_eq!(sc.push(b"\x1b[2", 100, 80), 0);
        assert_eq!(sc.push(b"5S", 100, 80), 25);
    }

    /// F1-02 回归:CSI SU 洪流的 evicted_lines 记账精确。12,000 行推送
    /// 饱和 10,000 上限 → 淘汰 2,000;epoch = evicted + history 必须等于
    /// 真实推送总量(修前快路径上界漏计 SU,饱和窗口的推送静默丢失,
    /// epoch 恒偏小且不可自愈)。
    #[test]
    fn su_scrolls_keep_monotonic_epoch_exact() {
        let mut s = Surface::new(ScreenSize::new(40, 10));
        // 标记在册 → 启用淘汰追踪(SU 不挪光标,推送量与光标位置无关)
        s.feed(b"\x1b]133;A\x07PROMPT_A\r\n");
        let su = b"\x1b[5S".repeat(400); // 400 × 5 行 = 2,000 行/feed
        for _ in 0..6 {
            s.feed(&su);
        }
        assert_eq!(s.grid().history_size(), SCROLLBACK_LIMIT);
        assert_eq!(s.monotonic_epoch(), 12_000);
    }

    /// F1-02 回归:ESC D(IND)形态同款。10,500 行推送 → 淘汰 500,
    /// epoch 精确;IND 2 字节/行的密度也覆盖慢路径 headroom 的同源失真。
    #[test]
    fn ind_scrolls_keep_monotonic_epoch_exact() {
        let mut s = Surface::new(ScreenSize::new(40, 10));
        // 光标落底:此后每个 IND/LF 都推 1 行
        s.feed(b"\x1b[10;1H");
        s.feed(b"\x1b]133;A\x07> ");
        let ind = b"\x1bD".repeat(1050); // 1,050 行/feed
        for _ in 0..10 {
            s.feed(&ind);
        }
        assert_eq!(s.grid().history_size(), SCROLLBACK_LIMIT);
        assert_eq!(s.monotonic_epoch(), 10_500);
    }

    /// F1-02 残余(a)回归:REP(CSI b)重复宽字符。宽字符实占 2 列,
    /// 窄屏(20 列)+ 大参数(9,000)下每 feed 折行 900 次(9000 个
    /// 重复字符每 10 个触发一次底部换行推 1 行);按 1 列/次的旧上界
    /// 估 451 行 → 快路径放行至静默钳位,epoch 停滞在 10,456 附近。
    /// 按 2 列/次放大后上界 901 ≥ 实际,淘汰记账精确:12 feeds × 900
    /// = 10,800 行推送 → evicted 800,epoch 必须等于 10,800。
    #[test]
    fn rep_wide_char_scrolls_keep_monotonic_epoch_exact() {
        let mut s = Surface::new(ScreenSize::new(20, 10));
        // 标记在册 → 启用淘汰追踪;光标落底,此后换行即推历史
        s.feed(b"\x1b]133;A\x07");
        s.feed(&b"\n".repeat(9));
        // \r 归零列 + 宽字符前趋 + REP 大参数:每 feed 精确 900 行
        let mut rep = Vec::new();
        rep.extend_from_slice(b"\r");
        rep.extend_from_slice("汉".as_bytes());
        rep.extend_from_slice(b"\x1b[9000b");
        for _ in 0..12 {
            s.feed(&rep);
        }
        assert_eq!(s.grid().history_size(), SCROLLBACK_LIMIT);
        assert_eq!(s.monotonic_epoch(), 10_800);
    }

    /// F1-02 残余(b)回归:DCS passthrough 体裸 0x9C(ST 的 C1 字节)。
    /// vte 在 0x9C 退回 Ground,其后 LF 照常推行;扫描器 Str 态若停留
    /// (旧行为),其后 LF 洪流上界计 0 → 快路径放行至静默钳位,epoch
    /// 停滞(30 feeds × 400 行只记账到 ~10,075)。对齐后每 feed 上界
    /// 400 与实际一致:12,000 行推送 → evicted 2,000,epoch = 12,000。
    #[test]
    fn dcs_bare_st_then_lf_flood_keeps_monotonic_epoch_exact() {
        let mut s = Surface::new(ScreenSize::new(40, 10));
        s.feed(b"\x1b]133;A\x07");
        s.feed(&b"\n".repeat(9));
        // DCS 体(`1;1|q`)以裸 0x9C 结束(合法流不会出现,仅对抗性
        // 构造),随后 400 个 LF 全部在 Ground 态推行
        let mut feed = Vec::new();
        feed.extend_from_slice(b"\x1bP1;1|q\x9C");
        feed.extend_from_slice(&b"\n".repeat(400));
        for _ in 0..30 {
            s.feed(&feed);
        }
        assert_eq!(s.grid().history_size(), SCROLLBACK_LIMIT);
        assert_eq!(s.monotonic_epoch(), 12_000);
    }

    /// F1-02 回归(消费者症状):历史上限临近时 SU 洪流触顶,标记行换算
    /// 不得漂移。修前快路径把 `\x1b[5S`×20 估成 3 行(<100 实际),放行
    /// 后上游静默钳位丢 50 行,epoch 停滞 → PROMPT 被换算到错误行。
    #[test]
    fn su_scrolls_marks_stay_accurate_past_scrollback_cap() {
        let mut s = Surface::new(ScreenSize::new(40, 10));
        // 无标记期先灌 9,950 行历史(未触顶,无标记时不追踪也无害)
        let su = b"\x1b[5S".repeat(199); // 995 行/feed
        for _ in 0..10 {
            s.feed(&su);
        }
        assert_eq!(s.grid().history_size(), 9_950);
        // 标记 A 落在当前屏顶:距上限只剩 50 行裕量
        s.feed(b"\x1b]133;A\x07MARK_A");
        // 100 行 SU 推送:触顶 + 50 行淘汰
        s.feed(&b"\x1b[5S".repeat(20));
        assert_eq!(s.grid().history_size(), SCROLLBACK_LIMIT);
        assert_eq!(s.monotonic_epoch(), 10_050, "9,950 + 100 推送必须全额入账");
        let marks = s.shell_marks();
        assert_eq!(marks.len(), 1);
        let row_text = |s: &Surface, line: i32| -> String {
            (0..6).map(|c| s.grid()[Line(line)][Column(c)].c).collect()
        };
        assert_eq!(
            row_text(&s, marks[0].line),
            "MARK_A",
            "标记行必须精确指向 MARK_A(修前漂移到 -50)"
        );
    }

    /// #188 VT 引擎演进基线剖面(可复现 Release 基准):
    /// 实测当前 `alacritty_terminal` + `SidecarParser` 在 5 类典型负载下的吞吐、
    /// reflow 延迟与单元格内存占用,为 `alacritty_terminal` vs `libghostty-vt` vs
    /// 自研 VT Grid 的 ADR 决策提供真实硬件数据。
    /// 运行:`cargo test --release -p mica-core bench_vt_engine_profile -- --ignored --nocapture`
    #[test]
    #[ignore = "VT engine evolution profiling benchmark (#188)"]
    fn bench_vt_engine_profile() {
        use std::time::Instant;

        let cell_bytes = std::mem::size_of::<Cell>();
        let surface_bytes = std::mem::size_of::<Surface>();
        let grid_10k_120_mib =
            (SCROLLBACK_LIMIT as f64 * 120.0 * cell_bytes as f64) / (1024.0 * 1024.0);
        println!(
            "VT_MEM cell_bytes={cell_bytes} surface_stack_bytes={surface_bytes} scrollback_10k_x_120_mib={grid_10k_120_mib:.2} sessions_100_mib={:.1}",
            grid_10k_120_mib * 100.0
        );

        let measure_mb_s = |name: &str, payload: &[u8]| {
            let mut best = std::time::Duration::MAX;
            for _ in 0..3 {
                let mut s = Surface::new(ScreenSize::new(120, 40));
                let t0 = Instant::now();
                for chunk in payload.chunks(8192) {
                    s.feed(chunk);
                }
                let _ = s.take_damage();
                best = best.min(t0.elapsed());
            }
            let mb = payload.len() as f64 / (1024.0 * 1024.0);
            let mb_s = mb / best.as_secs_f64();
            println!(
                "VT_BENCH workload={name} bytes={} elapsed_ms={:.2} throughput_mbs={mb_s:.1}",
                payload.len(),
                best.as_secs_f64() * 1000.0
            );
        };

        // 1. Plain ASCII log stream (~16 MiB)
        let ascii_line =
            b"2026-12-06T04:15:00.123Z INFO worker=04 req_id=9f8a7b6c status=200 latency=1.2ms\r\n";
        let ascii_payload: Vec<u8> = ascii_line
            .iter()
            .copied()
            .cycle()
            .take(16 * 1024 * 1024)
            .collect();
        measure_mb_s("plain_ascii", &ascii_payload);

        // 2. TrueColor SGR-dense stream (~8 MiB)
        let sgr_line = b"\x1b[38;2;152;195;121;1mINFO\x1b[0m \x1b[38;2;97;175;239msrc/main.rs:42\x1b[0m \x1b[38;2;229;192;123mfn\x1b[0m \x1b[38;2;224;108;117mrender_frame\x1b[0m(x: u32) -> Result<()>\r\n";
        let sgr_payload: Vec<u8> = sgr_line
            .iter()
            .copied()
            .cycle()
            .take(8 * 1024 * 1024)
            .collect();
        measure_mb_s("sgr_dense", &sgr_payload);

        // 3. DECSET-2026 synchronized TUI frames (1,000 frames)
        let mut tui_frame = Vec::with_capacity(4096);
        tui_frame.extend_from_slice(b"\x1b[?2026h\x1b[H");
        for row in 1..=35 {
            tui_frame.extend_from_slice(
                format!("\x1b[{row};1H\x1b[38;2;180;190;254m[{row:02}]\x1b[0m Processing task batch #{row:04} [===================>     ] 78%\x1b[K").as_bytes()
            );
        }
        tui_frame.extend_from_slice(b"\x1b[?2026l");
        let mut tui_payload = Vec::with_capacity(tui_frame.len() * 1000);
        for _ in 0..1000 {
            tui_payload.extend_from_slice(&tui_frame);
        }
        measure_mb_s("decset2026_tui_1000f", &tui_payload);

        // 4. CJK UTF-8 wide-char stream (~8 MiB)
        let cjk_line = "2026-12-06 [构建日志] 正在编译核心渲染管线与终端状态机模块，当前进度 88.5%，耗时 124ms。\r\n".as_bytes();
        let cjk_payload: Vec<u8> = cjk_line
            .iter()
            .copied()
            .cycle()
            .take(8 * 1024 * 1024)
            .collect();
        measure_mb_s("cjk_utf8", &cjk_payload);

        // 5. Resize / Reflow latency on full 10,000-row scrollback history
        let mut s = Surface::new(ScreenSize::new(120, 40));
        let wrap_line = "abcdefghij".repeat(15) + "\r\n"; // 150 cols → wraps across 120-col screen
        for _ in 0..6000 {
            s.feed(wrap_line.as_bytes());
        }
        let history_before = s.grid().history_size();
        let t0 = Instant::now();
        s.resize(ScreenSize::new(80, 40));
        let shrink_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        s.resize(ScreenSize::new(120, 40));
        let expand_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!(
            "VT_REFLOW history_rows={history_before} shrink_120_to_80_ms={shrink_ms:.2} expand_80_to_120_ms={expand_ms:.2}"
        );
    }
}
