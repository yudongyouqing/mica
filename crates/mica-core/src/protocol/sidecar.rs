//! 协议旁路监听(M4b/D29/D30 → 2026-11-02 T07 重造):与主 feed 并行的
//! 第二个 vte Parser。
//!
//! alacritty 上游 Term 不认 DECSET 2026 与 OSC 133,改架构拦截成本高;
//! 旁路 Parser 只认这几个序列,其余全丢——上游对未知序列本就忽略,
//! 双解析零冲突。吞吐代价由冒烟基准把关:>5% 回退则前缀快筛(spec D29
//! 备胎条款;2026-10-03 基准实测 25.4%,已启用):
//!
//! 只有块内出现候选前缀(`ESC[?2026` / `ESC]133` / `ESC]7`)才把字节
//! 深喂进 vte,其余字节(SGR 密集的普通输出)整块跳过。正确性依据:
//! - vte 状态机里 ESC 从任何状态回到 Escape 态(序列重同步点),深跑
//!   窗口从 ESC 起始即可,无需历史状态;
//! - 跨块半序列由 carry(块尾未决前缀,≤8B)与 open_seq(**任意**候选
//!   OSC 已开未闭——133 与 7 同待遇,T07 修复:旧实现只给 133 续命,
//!   OSC 7 的 cwd 广播拆块即丢)两个状态续命。
//!
//! T07 流序契约(分块不变性):
//! - 事件**有序**且携带字节偏移(偏移 = 序列终点在块内的下一字节):
//!   消费侧(Surface::feed)按偏移切片喂 Term,在事件位置取光标——
//!   marks 行号不再依赖块起点(旧实现块内所有标记共用块首光标,逐块
//!   与整块 feed 产生不同行号)。
//! - 2026 最终状态由**最后事件**决定(消费侧按序赋值即天然 last-wins;
//!   旧计数式 begin/end 各自独立应用,`l`后`h`会被折叠成关)。
//!
//! 已知近似:DCS 流内嵌的字面候选序列会被误判——真实场景不存在,
//! 接受(快筛以近似换吞吐,D29 既定)。

/// 一次 scan 的产物:有序事件流(字节偏移 + 事件),按流内顺序排列。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SidecarEvents {
    pub events: Vec<LocatedEvent>,
}

/// 一条带位置的事件。`offset` = 序列终点在**本块**内的下一字节位置
/// (消费侧把 `bytes[..offset]` 喂给 Term 后,光标即事件位置)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedEvent {
    pub offset: usize,
    pub event: SidecarEvent,
}

/// OSC 9 / OSC 777 notification source (#195).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscNotificationSource {
    Osc9,
    Osc777,
}

impl OscNotificationSource {
    pub const fn wire_str(self) -> &'static str {
        match self {
            Self::Osc9 => "osc9",
            Self::Osc777 => "osc777",
        }
    }
}

/// Structured terminal notification parsed from `OSC 9;...` or `OSC 777;notify;title;body` (#195).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OscNotification {
    pub title: String,
    pub body: String,
    pub source: OscNotificationSource,
}

/// `OSC 9;4;<state>` 的五态语义(#199;ConEmu / Windows Terminal / Ghostty)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscProgressKind {
    /// state 0:清除进度
    None,
    /// state 1:常规进度(缺省 value = 0)
    Normal,
    /// state 2:错误态进度
    Error,
    /// state 3:不定态(转圈,无 value)
    Indeterminate,
    /// state 4:暂停态进度
    Paused,
}

/// Structured progress parsed from `OSC 9;4;<state>[;<progress>]` (#199).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OscProgress {
    pub state: OscProgressKind,
    /// 0..=100;None = 序列未带(或 state 0/3 本就无值)
    pub value: Option<u8>,
}

/// 旁路识别的事件种类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarEvent {
    /// `CSI ? 2026 h`:进入同步输出(冻结重绘)
    SyncBegin,
    /// `CSI ? 2026 l`:结束同步输出(放帧)
    SyncEnd,
    /// OSC 7 当前目录(file://URL 原文;消费侧解码)
    Cwd(String),
    /// OSC 133 标记(prompt/cmd/output/end)
    Mark(ShellMark),
    /// OSC 9 / OSC 777 通知(`9;4` 进度子命令走 `Progress`,不进通知)
    Notification(OscNotification),
    /// OSC 9;4 进度(#199 P1-1A)
    Progress(OscProgress),
}

/// OSC 133 的 A/B/C/D 语义(prompt/cmd/output/end)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMark {
    /// A:prompt 开始
    PromptStart,
    /// B:命令开始(输入行)
    CommandStart,
    /// C:输出开始
    OutputStart,
    /// D:命令结束;exit code(D37:状态点消费)。FinalTerm 各实现形态
    /// 不一(`err=0` 与裸 `0` 都常见),宽松双形态都收,缺失/不可解析 = None
    CommandEnd { exit: Option<i32> },
}

/// `133;D` 第三参解析:`err=<n>` / 裸 `<n>` 双形态。
fn parse_exit(raw: Option<&[u8]>) -> Option<i32> {
    let raw = raw?;
    let digits = raw.strip_prefix(b"err=").unwrap_or(raw);
    if digits.is_empty() || !digits.iter().all(|b| b.is_ascii_digit() || *b == b'-') {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// `OSC 9;4;<state>;<progress>` 的 `<progress>` 解析:trim ASCII 空白后按
/// u16 解析,钳到 0..=100 收窄为 u8。非数字/负数/缺失 = None。
fn parse_progress_value(raw: Option<&[u8]>) -> Option<u8> {
    let raw = std::str::from_utf8(raw?).ok()?;
    let n: u16 = raw.trim_ascii().parse().ok()?;
    Some(n.clamp(0, 100) as u8)
}

struct SidecarRecord {
    events: Vec<SidecarEvent>,
}

impl alacritty_terminal::vte::Perform for SidecarRecord {
    fn csi_dispatch(
        &mut self,
        params: &alacritty_terminal::vte::Params,
        intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        // vte 0.15 实证(源码 lib.rs:207 action_collect):'?'(0x3F)在 CsiParam 态
        // 被 action_collect 收进 **intermediates**(private 标记),params 只收数字——
        // 判定:intermediates == [b'?'] 且首参数为 2026
        if (action == 'h' || action == 'l')
            && intermediates == b"?"
            && params
                .iter()
                .next()
                .is_some_and(|sub| sub.len() == 1 && sub[0] == 2026)
        {
            self.events.push(if action == 'h' {
                SidecarEvent::SyncBegin
            } else {
                SidecarEvent::SyncEnd
            });
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
        // OSC 7 ; file://host/path:工作目录广播(消费侧存 per-surface)
        if params.first().is_some_and(|p| *p == b"7") {
            if let Some(url) = params.get(1).copied()
                && let Ok(url) = std::str::from_utf8(url)
            {
                self.events.push(SidecarEvent::Cwd(url.to_string()));
            }
            return;
        }
        // OSC 133 ; <mark>:params[0] = b"133",params[1] = b"A"/"B"/"C"/"D"
        if params.first().is_some_and(|p| *p == b"133") {
            let mark = match params.get(1).copied() {
                Some(b"A") => ShellMark::PromptStart,
                Some(b"B") => ShellMark::CommandStart,
                Some(b"C") => ShellMark::OutputStart,
                Some(b"D") => ShellMark::CommandEnd {
                    exit: parse_exit(params.get(2).copied()),
                },
                _ => return, // 未知标记丢弃(D30:非法参数丢弃)
            };
            self.events.push(SidecarEvent::Mark(mark));
            return;
        }
        // OSC 9;4;<state>[;<progress>]:ConEmu/WT/Ghostty 进度条(#199 P1-1A)。
        // state 五态;未知/缺失 state 静默丢弃,永不产 Notification。
        if params.first().is_some_and(|p| *p == b"9") && params.get(1).is_some_and(|p| *p == b"4") {
            let value = parse_progress_value(params.get(3).copied());
            let progress = match params.get(2).copied() {
                Some(b"0") => OscProgress {
                    state: OscProgressKind::None,
                    value: None,
                },
                Some(b"1") => OscProgress {
                    state: OscProgressKind::Normal,
                    value: Some(value.unwrap_or(0)),
                },
                Some(b"2") => OscProgress {
                    state: OscProgressKind::Error,
                    value,
                },
                Some(b"3") => OscProgress {
                    state: OscProgressKind::Indeterminate,
                    value: None,
                },
                Some(b"4") => OscProgress {
                    state: OscProgressKind::Paused,
                    value,
                },
                _ => return,
            };
            self.events.push(SidecarEvent::Progress(progress));
            return;
        }
        // OSC 9 ; <body>:通知(`9;4` 进度子命令已在上面分流)
        if params.first().is_some_and(|p| *p == b"9") {
            let body: String = params[1..]
                .iter()
                .filter_map(|p| std::str::from_utf8(p).ok())
                .collect::<Vec<_>>()
                .join(";")
                .trim()
                .chars()
                .take(256)
                .collect();
            if !body.is_empty() {
                self.events
                    .push(SidecarEvent::Notification(OscNotification {
                        title: String::new(),
                        body,
                        source: OscNotificationSource::Osc9,
                    }));
            }
            return;
        }
        // OSC 777 ; notify ; <title> ; <body>
        if params.first().is_some_and(|p| *p == b"777")
            && params
                .get(1)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"notify"))
        {
            let title: String = params
                .get(2)
                .and_then(|p| std::str::from_utf8(p).ok())
                .unwrap_or("")
                .trim()
                .chars()
                .take(128)
                .collect();
            let body: String = if params.len() > 3 {
                params[3..]
                    .iter()
                    .filter_map(|p| std::str::from_utf8(p).ok())
                    .collect::<Vec<_>>()
                    .join(";")
                    .trim()
                    .chars()
                    .take(256)
                    .collect()
            } else {
                String::new()
            };
            if !title.is_empty() || !body.is_empty() {
                self.events
                    .push(SidecarEvent::Notification(OscNotification {
                        title,
                        body,
                        source: OscNotificationSource::Osc777,
                    }));
            }
        }
    }
}

/// 候选判定:块内出现这几个前缀之一(或其块尾截断形)才深跑。
const CSI_START: &[u8] = b"\x1b[?2026";
const OSC_START: &[u8] = b"\x1b]133;";
/// OSC 7 needle(2026-10-07):cwd 广播,新标签继承的数据源
const OSC7_START: &[u8] = b"\x1b]7;";
/// OSC 9 / OSC 777 通知前缀(#195)
const OSC9_START: &[u8] = b"\x1b]9;";
const OSC777_START: &[u8] = b"\x1b]777;";
/// carry 判定:块尾若是这些 needle 的严格前缀(含 `\x1b[?2026` 整体——
/// 终结符 h/l 在下一块),续到下块再判。
const CSI_CARRY: [&[u8]; 2] = [b"\x1b[?2026h", b"\x1b[?2026l"];

/// open_seq 深喂的饱和预算(F2-10)= vte `MAX_OSC_RAW`:待决 OSC 累计
/// 深喂超过该值后,osc_raw 已满、后续内容无论喂否都被截断——纯文本洪流
/// 块改为快筛跳过,终止符到达块再照常收口。
const OPEN_SEQ_FEED_BUDGET: usize = 1024;

/// 增量扫描器(前缀快筛 + 深跑 vte)。一个实例服务整个会话生命周期。
pub struct SidecarParser {
    parser: alacritty_terminal::vte::Parser,
    /// 块尾未决的候选前缀(≤ 8B),下块拼回头部重判。
    carry: Vec<u8>,
    /// 候选 OSC(133/7)已开未闭:参数/终止符还在路上,整块深跑直至
    /// BEL/ST(T07:OSC 7 与 133 同待遇——旧实现 7 拆块即丢事件)。
    open_seq: bool,
    /// open_seq 期间的累计深喂字节数(饱和判定,见 `OPEN_SEQ_FEED_BUDGET`)。
    open_seq_fed: usize,
}

impl Default for SidecarParser {
    fn default() -> Self {
        Self {
            parser: alacritty_terminal::vte::Parser::new(),
            carry: Vec::new(),
            open_seq: false,
            open_seq_fed: 0,
        }
    }
}

impl SidecarParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 扫一段字节流,返回这段内到达的事件(带块内偏移;消费侧按偏移
    /// 与主解析交错)。
    pub fn scan(&mut self, bytes: &[u8]) -> SidecarEvents {
        if self.carry.is_empty() {
            return self.scan_inner(bytes, 0);
        }
        // carry 非空:拼回头部整体重判;偏移换算回**原块**坐标系
        // (carry 已消费,所有权转移防重复拼接)
        let carry_len = self.carry.len();
        let mut input = std::mem::take(&mut self.carry);
        input.extend_from_slice(bytes);

        // 块尾悬置 ESC 的收尾(T5 修复):carry 只剩裸 `\x1b` 时,该 ESC
        // 上一块已喂入 parser(vte 停在 escape 态)。若本块首字节不是候选
        // 前缀的续接字节(仅 `[` / `]`),也不是新候选自身的 ESC,它就是
        // 挂起转义序列的终结字节——典型形态:OSC 的 ST(`ESC \`)恰好拆在
        // ESC 与 `\` 之间。不喂入它,parser 将永远滞留 escape 态且字节被
        // 丢弃;喂入后(单字节不可能触发 osc/csi dispatch)再正常扫余下
        // 字节,偏移 +1 归位。
        if carry_len == 1
            && input.first() == Some(&0x1b)
            && !matches!(input.get(1), Some(b'[') | Some(b']') | Some(0x1b))
            && input.len() > 1
        {
            let mut noop = SidecarRecord { events: Vec::new() };
            self.parser.advance(&mut noop, &input[1..2]);
            let mut events = self.scan_inner(&input[2..], 0);
            for ev in &mut events.events {
                ev.offset += 1;
            }
            return events;
        }
        self.scan_inner(&input, carry_len)
    }

    /// `carry_len`:input 头部有多少字节是上一块遗留——事件偏移要减去
    /// 它,落到调用方传入块的坐标系。
    fn scan_inner(&mut self, input: &[u8], carry_len: usize) -> SidecarEvents {
        self.carry.clear();
        let mut events = SidecarEvents::default();
        let to_chunk = |off: usize| off.saturating_sub(carry_len);

        if self.open_seq {
            // 待决序列的终止符不是"候选起点"——若不切第一段,它的
            // 事件会并入下一候选的段而错位(切点矩阵实证)。先定位本块
            // 内的终止符(可能就是首字节),在它处收口第一段
            let pend = pending_terminator(input);
            // 快筛降级(F2-10):终止符不在本块且 osc_raw 已饱和时不再
            // 整块深喂——超过 vte MAX_OSC_RAW(1024)的 OSC 内容本就被
            // 截断,深喂只剩双解析成本。状态机停在 OscString,终止符
            // 到达块照常收口(事件与偏移不变)
            if pend.is_none() && self.open_seq_fed >= OPEN_SEQ_FEED_BUDGET {
                return events;
            }
            let still_open = self.deep_run(input, 0, 0, true, pend, &mut events);
            if still_open {
                self.open_seq = true;
                self.carry.clear(); // 序列字节已被 parser 消费,不得重喂
                self.open_seq_fed = self.open_seq_fed.saturating_add(input.len());
            } else {
                self.open_seq = false;
                self.open_seq_fed = 0;
                self.update_carry(input);
            }
            for ev in &mut events.events {
                ev.offset = to_chunk(ev.offset);
            }
            return events;
        }

        // 快筛:8 字节 SWAR 定位 ESC + 单字节分支快拒常见 SGR(`ESC[32m` 等),
        // 仅在真正命中候选前缀(`ESC[?2026` / `ESC]133;` / `ESC]7;` 或块尾截断)时深跑。
        let mut i = 0;
        let mut deep_from = None;
        while let Some(rel) = find_esc(&input[i..]) {
            let pos = i + rel;
            let (matched, _) = classify_candidate(&input[pos..]);
            if matched {
                deep_from = Some(pos);
                break;
            }
            i = pos + 1;
        }

        let Some(esc) = deep_from else {
            // 无候选:普通输出(SGR/文本),整块不过 vte。块尾不可能残留
            // needle 前缀——有 ESC 处皆已判否(否 = 块内已见分叉字节,后
            // 缀必同样分叉),无 ESC 处不以前缀起;无需 carry
            return events;
        };

        // 深跑:仅将窗口内候选序列区间喂给 vte(跳过候选间的普通 SGR/文本体),
        // 按候选序列终点定位事件偏移(T07)。carry 拼回时窗口可能从 carry 区
        // 起始——已喂边界换算到窗口坐标(floor 不超过窗口起点则 0)
        let window = &input[esc..];
        let fed_floor = carry_len.saturating_sub(esc);
        let still_open = self.deep_run(window, esc, fed_floor, false, None, &mut events);
        self.update_carry(window);
        // 任一候选 OSC 开了没关(needle 之后无 BEL/ST):下块整块深跑。
        // carry 必须清——序列字节已被 parser 消费,重喂会在半开 OSC 里
        // 触发二次 dispatch(重喂 CSI 前缀无害:ESC 重同步 + 字节同一,
        // 重解析幂等;OSC 无此性质)
        if still_open {
            self.open_seq = true;
            self.carry.clear();
        }
        for ev in &mut events.events {
            ev.offset = to_chunk(ev.offset);
        }
        events
    }

    /// 深跑一段窗口,事件偏移 = 各候选**序列终点**(`base` 为窗口在
    /// input 内的起点)。返回值表示窗口尾是否仍有未闭合的候选 OSC(133/7)。
    ///
    /// 仅向 vte 喂入候选序列自身(或未决 OSC 延续段),候选之间的大段普通
    /// SGR/文本用 SWAR `find_esc` 直接跳过(每段候选均以 ESC 重同步状态机,
    /// 或承接 `fed_floor` 已喂前缀)。
    fn deep_run(
        &mut self,
        window: &[u8],
        base: usize,
        fed_floor: usize,
        open_pending: bool,
        pend: Option<usize>,
        events: &mut SidecarEvents,
    ) -> bool {
        let mut cursor = fed_floor;
        let mut record = SidecarRecord { events: Vec::new() };
        // 待决 OSC 先收口(它不是候选起点,不吃 seq_end 的 skip(1) 语义)
        if open_pending {
            let Some(end) = pend else {
                // 整块都不含 BEL/ESC:待决 OSC 延续整块,必须整块喂入
                if cursor < window.len() {
                    self.parser.advance(&mut record, &window[cursor..]);
                    for event in record.events.drain(..) {
                        events.events.push(LocatedEvent {
                            offset: base + window.len(),
                            event,
                        });
                    }
                }
                return true;
            };
            if end > cursor {
                self.parser.advance(&mut record, &window[cursor..end]);
                for event in record.events.drain(..) {
                    events.events.push(LocatedEvent {
                        offset: base + end,
                        event,
                    });
                }
                cursor = end;
            }
        }

        let mut still_open = false;
        // 扫描起点从 0(含 carry 区)或待决 OSC 收口处开始:carry 拼回的半序列
        // 起点落在 fed_floor 之前,但终点在其后,仍须匹配并以 [fed_floor..end] 喂入。
        let mut scan = if open_pending { cursor } else { 0 };
        while let Some(rel) = find_esc(&window[scan..]) {
            let s = scan + rel;
            let tail = &window[s..];
            let (matched, truncated) = classify_candidate(tail);
            if !matched {
                scan = s + 1;
                continue;
            }
            let (end, unclosed_osc) = seq_end_info(window, s);
            if unclosed_osc {
                still_open = true;
            }
            if end > cursor {
                let seg_start = s.max(cursor);
                if end > seg_start {
                    self.parser.advance(&mut record, &window[seg_start..end]);
                    for event in record.events.drain(..) {
                        events.events.push(LocatedEvent {
                            offset: base + end,
                            event,
                        });
                    }
                }
                cursor = end;
            }
            if truncated {
                break; // 块尾截断形:后面不会再有完整起点
            }
            // 裸 ESC 终止 OSC(终点前一字节即 ESC):vte 已在 ESC 处收口
            // 并转入 Escape 态,该 ESC 同时是新序列的起点——候选扫描退回
            // ESC 重判(F2-06:跟随字节续喂,不再整段吞掉)
            scan = if window[end - 1] == 0x1b {
                end - 1
            } else {
                end.max(s + 1)
            };
        }
        still_open
    }

    /// 块尾若是任一 needle 的严格前缀,截下存 carry。
    fn update_carry(&mut self, buf: &[u8]) {
        // 最长 needle = CSI_CARRY(8B);其余 needle 均不超过它
        let max_len = CSI_CARRY[0].len();
        for k in (1..=max_len.min(buf.len())).rev() {
            let suffix = &buf[buf.len() - k..];
            if CSI_CARRY
                .iter()
                .any(|n| n.starts_with(suffix) && n.len() > k)
                || (OSC_START.starts_with(suffix) && OSC_START.len() > k)
                || (OSC7_START.starts_with(suffix) && OSC7_START.len() > k)
                || (OSC9_START.starts_with(suffix) && OSC9_START.len() > k)
                || (OSC777_START.starts_with(suffix) && OSC777_START.len() > k)
            {
                self.carry = suffix.to_vec();
                return;
            }
        }
    }
}

/// 8 字节 SWAR 定位下一个 `ESC(0x1b)` 字节,无外部依赖且显著快于逐字节扫描。
#[inline]
fn find_esc(bytes: &[u8]) -> Option<usize> {
    const ESC_REPEAT: u64 = 0x1b1b_1b1b_1b1b_1b1b;
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let mut i = 0usize;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        let x = word ^ ESC_REPEAT;
        let hit = x.wrapping_sub(LO) & !x & HI;
        if hit != 0 {
            let lane = if cfg!(target_endian = "little") {
                (hit.trailing_zeros() / 8) as usize
            } else {
                (hit.leading_zeros() / 8) as usize
            };
            return Some(i + lane);
        }
        i += 8;
    }
    rem.iter().position(|&b| b == 0x1b).map(|p| i + p)
}

/// 待决 OSC 在本块内的终止符(排他下标;含首扫描——终止符可能就是
/// 块首字节)。None = 本块仍未闭合。ESC 只在后随 `\`(ST)时消费两字节;
/// 裸 ESC(后随非 `\` 或块尾)不消费——该 ESC 交回候选循环重判,vte
/// 在此收口待决 OSC(F2-06:旧实现无条件 +2,吞掉后续序列头两字节)。
fn pending_terminator(input: &[u8]) -> Option<usize> {
    input
        .iter()
        .position(|&b| b == 0x07 || b == 0x1b)
        .map(|k| match input[k] {
            0x07 => k + 1,
            0x1b if input.get(k + 1) == Some(&b'\\') => k + 2,
            _ => k,
        })
}

/// 判定以 `ESC(0x1b)` 开头的切片是否为候选前缀或其块尾截断形。
/// 返回 `(matched, is_truncated_tail)`。
#[inline]
fn classify_candidate(tail: &[u8]) -> (bool, bool) {
    match tail.len() {
        0 => (false, false),
        1 => (true, true), // 块尾裸 ESC:任意候选前缀的截断
        2 => {
            let ok = matches!(tail[1], b'[' | b']');
            (ok, ok)
        }
        _ => match (tail[1], tail[2]) {
            (b'[', b'?') => {
                if tail.starts_with(CSI_START) {
                    (true, false)
                } else if CSI_START.starts_with(tail) {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            (b']', b'1') => {
                if tail.starts_with(OSC_START) {
                    (true, false)
                } else if OSC_START.starts_with(tail) {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            (b']', b'7') => {
                if tail.starts_with(OSC7_START) || tail.starts_with(OSC777_START) {
                    (true, false)
                } else if OSC7_START.starts_with(tail) || OSC777_START.starts_with(tail) {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            (b']', b'9') => {
                if tail.starts_with(OSC9_START) {
                    (true, false)
                } else if OSC9_START.starts_with(tail) {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            _ => (false, false),
        },
    }
}

/// 序列终点(排他下标)与"是否未闭合的完整候选 OSC":
/// CSI 2026 固定 8B(h/l 紧随 needle);OSC 找 BEL(0x07,+1) 或 ST 的
/// ESC(+2);裸 ESC(后随非 `\` 或块尾)终点停在 ESC 之后一字节——该
/// ESC 已喂入(vte 在此收口 OSC 并转 Escape 态),其跟随字节交回候选
/// 循环重判(F2-06:旧实现无条件 +2,吞掉后续序列头两字节)。
/// 未闭合返回 `(window.len(), is_full_osc)`(截断前缀交给 `carry`,不置 `open_seq`)。
fn seq_end_info(window: &[u8], start: usize) -> (usize, bool) {
    let tail = &window[start..];
    if tail.starts_with(CSI_START) {
        return ((start + CSI_START.len() + 1).min(window.len()), false);
    }
    let is_full_osc = tail.starts_with(OSC_START)
        || tail.starts_with(OSC7_START)
        || tail.starts_with(OSC9_START)
        || tail.starts_with(OSC777_START);
    for (k, &b) in tail.iter().enumerate().skip(1) {
        if b == 0x07 {
            return ((start + k + 1).min(window.len()), false);
        }
        if b == 0x1b {
            if tail.get(k + 1) == Some(&b'\\') {
                // ESC \(ST)——含转义符本体
                return ((start + k + 2).min(window.len()), false);
            }
            // 裸 ESC:喂到 ESC 为止(OSC 已收口);跟随字节留给候选循环
            return ((start + k + 1).min(window.len()), false);
        }
    }
    (window.len(), is_full_osc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(bytes: &[u8]) -> SidecarEvents {
        SidecarParser::new().scan(bytes)
    }

    /// 事件序(略偏移)——多数语义测试只关心种类与顺序。
    fn kinds(e: &SidecarEvents) -> Vec<SidecarEvent> {
        e.events.iter().map(|le| le.event.clone()).collect()
    }

    #[test]
    fn detects_2026_set_and_reset() {
        assert_eq!(kinds(&scan(b"\x1b[?2026h")), vec![SidecarEvent::SyncBegin]);
        assert_eq!(kinds(&scan(b"\x1b[?2026l")), vec![SidecarEvent::SyncEnd]);
    }

    #[test]
    fn ordinary_2024_and_private_others_ignored() {
        assert_eq!(
            scan(b"\x1b[?2004h\x1b[?1h\x1b[?25l"),
            SidecarEvents::default()
        );
    }

    #[test]
    fn split_sequence_across_chunks() {
        let mut p = SidecarParser::new();
        assert_eq!(
            p.scan(b"\x1b[?20"),
            SidecarEvents::default(),
            "半序列不产事件"
        );
        assert_eq!(
            kinds(&p.scan(b"26h")),
            vec![SidecarEvent::SyncBegin],
            "续块完成序列"
        );
    }

    /// T5 修复:OSC 的 ST 终止符(`ESC \`)恰好拆在 ESC(块尾)与 `\`
    /// (下块首)之间——事件恰好一次(ESC 处 vte 即结束 OSC),补字节被
    /// 喂入 parser(否则 parser 滞留 escape 态且该字节被丢弃),后续
    /// 候选不受影响;事件与偏移和整块喂入一致。
    #[test]
    fn osc_st_terminator_split_between_chunks() {
        let stream = b"\x1b]133;A\x1b\\\x1b[?2026h\x1b]7;file:///C:/x\x07";
        let mut whole = SidecarParser::new();
        let whole_events = whole.scan(stream);
        assert_eq!(
            whole_events
                .events
                .iter()
                .map(|le| le.event.clone())
                .collect::<Vec<_>>(),
            vec![
                SidecarEvent::Mark(ShellMark::PromptStart),
                SidecarEvent::SyncBegin,
                SidecarEvent::Cwd("file:///C:/x".into()),
            ]
        );
        // 整块参考偏移(序列终点):A@9(含 ST)、Sync@17、Cwd@34
        let whole_offsets: Vec<usize> = whole_events.events.iter().map(|le| le.offset).collect();
        assert_eq!(whole_offsets, vec![9, 17, 34]);

        // 精确拆分:ESC 在块 1 结尾,`\` 是块 2 首字节。
        let mut split = SidecarParser::new();
        let e1 = split.scan(b"\x1b]133;A\x1b");
        assert_eq!(
            kinds(&e1),
            vec![SidecarEvent::Mark(ShellMark::PromptStart)],
            "ESC 到达即结束 OSC(vte osc_end 语义)"
        );
        assert_eq!(e1.events[0].offset, 8, "块内偏移指向 ESC 之后");
        let e2 = split.scan(b"\\");
        assert_eq!(e2, SidecarEvents::default(), "补字节不产事件");
        let e3 = split.scan(b"\x1b[?2026h\x1b]7;file:///C:/x\x07");
        assert_eq!(
            kinds(&e3),
            vec![
                SidecarEvent::SyncBegin,
                SidecarEvent::Cwd("file:///C:/x".into())
            ],
            "补字节喂入后后续候选照常解析"
        );
        // 块 3 内偏移:Sync@8、Cwd@25(流偏移 17+8 / 17+25 与整块一致)
        assert_eq!(
            e3.events.iter().map(|le| le.offset).collect::<Vec<_>>(),
            vec![8, 25]
        );

        // 逐字节形态(每个字节一块)与整块等价。
        let mut bytewise = SidecarParser::new();
        let mut bytewise_events = Vec::new();
        for b in stream.iter() {
            bytewise_events.extend(bytewise.scan(&[*b]).events);
        }
        assert_eq!(
            bytewise_events
                .iter()
                .map(|le| le.event.clone())
                .collect::<Vec<_>>(),
            whole_events
                .events
                .iter()
                .map(|le| le.event.clone())
                .collect::<Vec<_>>(),
            "逐字节喂入事件一致"
        );
    }

    #[test]
    fn osc133_all_marks() {
        let e = scan(b"\x1b]133;A\x1b\\\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D\x1b\\");
        assert_eq!(
            kinds(&e),
            vec![
                SidecarEvent::Mark(ShellMark::PromptStart),
                SidecarEvent::Mark(ShellMark::CommandStart),
                SidecarEvent::Mark(ShellMark::OutputStart),
                SidecarEvent::Mark(ShellMark::CommandEnd { exit: None }),
            ]
        );
    }

    #[test]
    fn osc133_unknown_and_plain_text_ignored() {
        assert_eq!(kinds(&scan(b"\x1b]133;E\x07")), Vec::<SidecarEvent>::new());
        assert_eq!(
            kinds(&scan(b"hello \x1b[31m world")),
            Vec::<SidecarEvent>::new()
        );
        assert_eq!(scan(b"\x1b]0;title\x07"), SidecarEvents::default());
    }

    #[test]
    fn osc133_exit_code_dual_forms() {
        let mark = |e: &SidecarEvents| kinds(e);
        assert_eq!(
            mark(&scan(b"\x1b]133;D;err=0\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd { exit: Some(0) })]
        );
        assert_eq!(
            mark(&scan(b"\x1b]133;D;127\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd {
                exit: Some(127)
            })]
        );
        assert_eq!(
            mark(&scan(b"\x1b]133;D;err=-1\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd { exit: Some(-1) })]
        );
        assert_eq!(
            mark(&scan(b"\x1b]133;D;err=x\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd { exit: None })]
        );
        assert_eq!(
            mark(&scan(b"\x1b]133;D\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd { exit: None })]
        );
    }

    #[test]
    fn interleaved_with_normal_output() {
        let e = scan(b"line1\n\x1b]133;A\x1b\\PS> \x1b[?2026h big blob \x1b[?2026l\n");
        assert_eq!(
            kinds(&e),
            vec![
                SidecarEvent::Mark(ShellMark::PromptStart),
                SidecarEvent::SyncBegin,
                SidecarEvent::SyncEnd,
            ]
        );
    }

    /// T07 核心契约:同一字节流,任意切点(整块/对半/逐字节)产生的
    /// 事件**序列**一致。可观察状态(grid/marks/sync/cwd)的一致性由
    /// tests/stream_invariance.rs 在 Surface 层另锁。
    #[test]
    fn event_order_is_chunk_invariant() {
        let input =
            b"line1\n\x1b]133;A\x1b\\PS> \x1b[?2026h blob \x1b[?2026l \x1b]7;file:///C:/w\x07 tail";
        let whole = kinds(&scan(input));
        let mut p = SidecarParser::new();
        let mut bytewise = Vec::new();
        for b in input.iter() {
            bytewise.extend(kinds(&p.scan(&[*b])));
        }
        assert_eq!(whole, bytewise, "逐字节与整块事件序一致");
        let mut p2 = SidecarParser::new();
        let mut halves = Vec::new();
        halves.extend(kinds(&p2.scan(&input[..input.len() / 2])));
        halves.extend(kinds(&p2.scan(&input[input.len() / 2..])));
        assert_eq!(whole, halves, "对半切与整块事件序一致");
    }

    /// OSC 7 跨块(T07 修复:7 与 133 同待遇续命,旧实现拆块即丢)。
    #[test]
    fn osc7_survives_arbitrary_splits() {
        let input = b"\x1b]7;file:///C:/%E4%B8%AD%E6%96%87\x07";
        let whole = kinds(&scan(input));
        assert_eq!(whole.len(), 1);
        // 计划用例:偏移 4 与 25 处切
        for split in [4usize, 25] {
            let mut p = SidecarParser::new();
            let mut got = Vec::new();
            got.extend(kinds(&p.scan(&input[..split])));
            got.extend(kinds(&p.scan(&input[split..])));
            assert_eq!(whole, got, "OSC 7 在偏移 {split} 处切分必须不丢事件");
        }
        // 逐字节极端形态
        let mut p = SidecarParser::new();
        let mut got = Vec::new();
        for b in input.iter() {
            got.extend(kinds(&p.scan(&[*b])));
        }
        assert_eq!(whole, got, "OSC 7 逐字节 feed 不丢事件");
    }

    /// 偏移语义:事件 offset = 序列终点的下一字节(喂完 bytes[..offset]
    /// 后光标即事件位置)。
    #[test]
    fn offsets_point_past_sequence_end() {
        let input = b"abc\x1b]133;A\x07def";
        let e = scan(input);
        assert_eq!(e.events.len(), 1);
        // 序列 8 字节(ESC ] 1 3 3 ; A BEL),起于 3,排他终点 11
        assert_eq!(e.events[0].offset, 11);
        assert_eq!(&input[..11], b"abc\x1b]133;A\x07");
    }

    // ---- 前缀快筛(D29 备胎)----

    #[test]
    fn gate_skips_sgr_dense_chunks() {
        let mut p = SidecarParser::new();
        // SGR 密集的普通输出:无候选,整块不过 vte
        assert_eq!(
            p.scan(b"\x1b[32mgreen\x1b[0m plain \x1b[1mbold\x1b[m tail\r\n"),
            SidecarEvents::default()
        );
        // 快筛不污染后续检测
        assert_eq!(
            kinds(&p.scan(b"\x1b[?2026h")),
            vec![SidecarEvent::SyncBegin]
        );
    }

    #[test]
    fn gate_split_csi_across_chunks() {
        let mut p = SidecarParser::new();
        assert_eq!(p.scan(b"\x1b[?20"), SidecarEvents::default());
        assert_eq!(
            kinds(&p.scan(b"26h")),
            vec![SidecarEvent::SyncBegin],
            "carry 续块完成序列"
        );
    }

    #[test]
    fn gate_split_osc133_across_chunks() {
        let mut p = SidecarParser::new();
        assert_eq!(p.scan(b"text\x1b]13"), SidecarEvents::default());
        assert_eq!(
            kinds(&p.scan(b"3;D\x07")),
            vec![SidecarEvent::Mark(ShellMark::CommandEnd { exit: None })]
        );
    }

    #[test]
    fn gate_osc133_open_until_terminator() {
        let mut p = SidecarParser::new();
        // OSC 133 开而未闭:参数跨块,BEL 终止后才 dispatch
        assert_eq!(
            p.scan(b"\x1b]133;A;cwd=/home/user"),
            SidecarEvents::default()
        );
        assert_eq!(
            kinds(&p.scan(b"/proj\x07rest \x1b[32mcolors\x1b[m")),
            vec![SidecarEvent::Mark(ShellMark::PromptStart)]
        );
        // 终止后回到快筛路径
        assert_eq!(p.scan(b"\x1b[31mred\x1b[m"), SidecarEvents::default());
    }

    #[test]
    fn gate_lone_esc_carries() {
        let mut p = SidecarParser::new();
        assert_eq!(p.scan(b"tail\x1b"), SidecarEvents::default());
        assert_eq!(kinds(&p.scan(b"[?2026l")), vec![SidecarEvent::SyncEnd]);
    }

    #[test]
    fn gate_csi_finalizer_next_chunk() {
        let mut p = SidecarParser::new();
        // 完整 needle 落在块尾,终结符 h 在下一块
        assert_eq!(p.scan(b"\x1b[?2026"), SidecarEvents::default());
        assert_eq!(kinds(&p.scan(b"h")), vec![SidecarEvent::SyncBegin]);
    }

    /// F2-06:OSC 以裸 ESC 终止(后随非 `\`)——ESC 处收口本 OSC,其
    /// 跟随字节交回候选循环续判:后续候选序列不再被吞,parser 不滞留。
    #[test]
    fn osc_bare_esc_terminator_keeps_following_candidate() {
        // 整块:Mark@8(ESC 排他终点),SyncBegin@15(旧实现被吞)
        let e = scan(b"\x1b]133;A\x1b[?2026h");
        assert_eq!(
            kinds(&e),
            vec![
                SidecarEvent::Mark(ShellMark::PromptStart),
                SidecarEvent::SyncBegin,
            ]
        );
        assert_eq!(
            e.events.iter().map(|le| le.offset).collect::<Vec<_>>(),
            vec![8, 15]
        );
        // 收口后 parser 不滞留:普通 SGR 不产事件
        assert_eq!(scan(b"\x1b[31mred\x1b[m"), SidecarEvents::default());

        // 分块形态:OSC 开在块 1,裸 ESC + CSI 在块 2(pending_terminator
        // 不消费裸 ESC,该 ESC 由候选循环重判并一并收口)
        let mut p = SidecarParser::new();
        assert_eq!(p.scan(b"\x1b]133;A"), SidecarEvents::default());
        let e2 = p.scan(b"\x1b[?2026h");
        assert_eq!(
            kinds(&e2),
            vec![
                SidecarEvent::Mark(ShellMark::PromptStart),
                SidecarEvent::SyncBegin,
            ]
        );
        assert_eq!(
            e2.events.iter().map(|le| le.offset).collect::<Vec<_>>(),
            vec![8, 8]
        );

        // 裸 ESC 后随非候选 ESC 序列:本 OSC 照常收口,不悬挂
        let e3 = scan(b"\x1b]133;A\x1bXtail");
        assert_eq!(kinds(&e3), vec![SidecarEvent::Mark(ShellMark::PromptStart)]);
        assert_eq!(e3.events[0].offset, 8);

        // 逐字节切分事件序一致
        let input = b"\x1b]133;A\x1b[?2026h";
        let mut p = SidecarParser::new();
        let mut got = Vec::new();
        for b in input.iter() {
            got.extend(kinds(&p.scan(&[*b])));
        }
        assert_eq!(got, kinds(&scan(input)), "逐字节与整块事件序一致");
    }

    /// F2-10:open_seq 深喂饱和(vte osc_raw 1024 上限)后纯文本块不再
    /// 整块深喂;终止符到达块照常收口,事件与偏移不变,收口后快筛恢复。
    #[test]
    fn open_osc_saturated_feed_skips_but_keeps_events() {
        let mut p = SidecarParser::new();
        // OSC 开而未闭(头部参数已喂)
        assert_eq!(p.scan(b"\x1b]133;A;cwd=/tmp"), SidecarEvents::default());
        // 饱和后的纯文本洪流块(无 BEL/ESC):不深喂、不产事件
        let blob = vec![b'x'; 4096];
        assert_eq!(p.scan(&blob), SidecarEvents::default());
        assert_eq!(p.scan(&blob), SidecarEvents::default());
        // 终止符到达:Mark 照常,offset 指向 BEL 之后
        let e = p.scan(b"\x07tail");
        assert_eq!(kinds(&e), vec![SidecarEvent::Mark(ShellMark::PromptStart)]);
        assert_eq!(e.events[0].offset, 1);
        // 收口后快筛恢复
        assert_eq!(p.scan(b"\x1b[31mred\x1b[m"), SidecarEvents::default());
        assert_eq!(kinds(&p.scan(b"\x1b[?2026l")), vec![SidecarEvent::SyncEnd]);
    }

    #[test]
    fn csi2026_offsets_point_past_finalizer() {
        let input = b"ab\x1b[?2026hmiddle\x1b[?2026ltail";
        let e = scan(input);
        assert_eq!(
            kinds(&e),
            vec![SidecarEvent::SyncBegin, SidecarEvent::SyncEnd]
        );
        assert_eq!(e.events[0].offset, 10);
        assert_eq!(&input[..e.events[0].offset], b"ab\x1b[?2026h");
        assert_eq!(e.events[1].offset, 24);
        assert_eq!(
            &input[..e.events[1].offset],
            b"ab\x1b[?2026hmiddle\x1b[?2026l"
        );
    }

    #[test]
    fn osc9_osc94_progress_and_osc777_coexist_with_1b_split_invariance() {
        let stream =
            b"hi\x1b]9;Build ready\x07\x1b]9;4;1;65\x07\x1b]777;notify;Agent;Need approval\x1b\\ok";
        let whole = kinds(&scan(stream));
        assert_eq!(
            whole,
            vec![
                SidecarEvent::Notification(OscNotification {
                    title: String::new(),
                    body: "Build ready".into(),
                    source: OscNotificationSource::Osc9,
                }),
                SidecarEvent::Progress(OscProgress {
                    state: OscProgressKind::Normal,
                    value: Some(65),
                }),
                SidecarEvent::Notification(OscNotification {
                    title: "Agent".into(),
                    body: "Need approval".into(),
                    source: OscNotificationSource::Osc777,
                }),
            ]
        );

        // 1-byte chunk-split invariance
        let mut p = SidecarParser::new();
        let mut by_byte = Vec::new();
        for b in stream {
            by_byte.extend(kinds(&p.scan(&[*b])));
        }
        assert_eq!(by_byte, whole);
    }

    /// OSC 9;4 五态 + 钳制 + 缺省参 + 非法 state 静默 + 双终止符 + 不串味成通知。
    #[test]
    fn osc94_progress_all_states_clamping_and_terminators() {
        let progress = |bytes: &[u8]| -> Vec<SidecarEvent> { kinds(&scan(bytes)) };
        // 五态(state 0..=4;BEL 终止)
        assert_eq!(
            progress(b"\x1b]9;4;0\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::None,
                value: None,
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;1;65\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(65),
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;2;85\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Error,
                value: Some(85),
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;3\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Indeterminate,
                value: None,
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;4;30\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Paused,
                value: Some(30),
            })]
        );
        // ST(ESC \)终止符同效
        assert_eq!(
            progress(b"\x1b]9;4;3\x1b\\"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Indeterminate,
                value: None,
            })]
        );
        // 钳制:>100 → 100;边界 0/100 原样
        assert_eq!(
            progress(b"\x1b]9;4;1;250\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(100),
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;4;101\x1b\\"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Paused,
                value: Some(100),
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;1;0\x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(0),
            })
        );
        // 缺省 progress:state 1 补 0,2/4 保持 None
        assert_eq!(
            progress(b"\x1b]9;4;1\x07"),
            vec![SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(0),
            })]
        );
        assert_eq!(
            progress(b"\x1b]9;4;2\x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Error,
                value: None,
            })
        );
        assert_eq!(
            progress(b"\x1b]9;4;4\x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Paused,
                value: None,
            })
        );
        // 空白 trim;非数字/负数按缺失处理(state 1 → 0)
        assert_eq!(
            progress(b"\x1b]9;4;1; 42 \x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(42),
            })
        );
        assert_eq!(
            progress(b"\x1b]9;4;1;abc\x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Normal,
                value: Some(0),
            })
        );
        assert_eq!(
            progress(b"\x1b]9;4;2;-5\x07")[0],
            SidecarEvent::Progress(OscProgress {
                state: OscProgressKind::Error,
                value: None,
            })
        );
        // 非法/缺失 state:静默忽略,不产任何事件
        assert_eq!(progress(b"\x1b]9;4;5;50\x07"), Vec::<SidecarEvent>::new());
        assert_eq!(progress(b"\x1b]9;4;x;50\x07"), Vec::<SidecarEvent>::new());
        assert_eq!(progress(b"\x1b]9;4\x07"), Vec::<SidecarEvent>::new());
        assert_eq!(progress(b"\x1b]9;4;\x07"), Vec::<SidecarEvent>::new());
        // 全部 9;4 形态都不得串味成 OscNotification
        for seq in [
            &b"\x1b]9;4;0\x07"[..],
            b"\x1b]9;4;1;65\x07",
            b"\x1b]9;4;2;85\x07",
            b"\x1b]9;4;3\x07",
            b"\x1b]9;4;4;30\x07",
            b"\x1b]9;4;5;50\x07",
        ] {
            assert!(
                !progress(seq)
                    .iter()
                    .any(|e| matches!(e, SidecarEvent::Notification(_))),
                "{seq:?} 不得产 Notification"
            );
        }
    }

    /// OSC 9;4 逐字节/对半切与整块事件序一致(跨块续命走 open_seq 机制)。
    #[test]
    fn osc94_progress_chunk_split_invariance() {
        let input = b"\x1b]9;4;1;20\x07mid\x1b]9;4;4;60\x1b\\tail\x1b]9;4;0\x07";
        let whole = kinds(&scan(input));
        assert_eq!(
            whole,
            vec![
                SidecarEvent::Progress(OscProgress {
                    state: OscProgressKind::Normal,
                    value: Some(20),
                }),
                SidecarEvent::Progress(OscProgress {
                    state: OscProgressKind::Paused,
                    value: Some(60),
                }),
                SidecarEvent::Progress(OscProgress {
                    state: OscProgressKind::None,
                    value: None,
                }),
            ]
        );
        // 逐字节
        let mut p = SidecarParser::new();
        let mut by_byte = Vec::new();
        for b in input {
            by_byte.extend(kinds(&p.scan(&[*b])));
        }
        assert_eq!(by_byte, whole, "逐字节与整块事件序一致");
        // 对半切(切点落在半序列内部)
        for split in [1usize, 8, 12, 20, 27] {
            let mut p2 = SidecarParser::new();
            let mut got = Vec::new();
            got.extend(kinds(&p2.scan(&input[..split])));
            got.extend(kinds(&p2.scan(&input[split..])));
            assert_eq!(whole, got, "偏移 {split} 处切分事件序一致");
        }
    }

    #[test]
    #[ignore = "Round 2 DECSET-2026 TUI sidecar throughput benchmark"]
    fn bench_sidecar_decset2026_tui() {
        // Build a realistic 4 KiB DECSET-2026 wrapped TUI frame (SGR + status + text)
        let mut frame = Vec::with_capacity(4200);
        frame.extend_from_slice(b"\x1b[?2026h");
        for row in 0..40 {
            frame.extend_from_slice(
                format!("\x1b[{};1H\x1b[38;2;180;200;220m[INFO] 2026-12-06 01:23:{row:02} worker::pool handled request id={row:04} latency=1.2ms\x1b[0m", row + 1).as_bytes(),
            );
        }
        frame.extend_from_slice(b"\x1b[?2026l");
        let mut parser = SidecarParser::new();
        // Warmup
        for _ in 0..100 {
            std::hint::black_box(parser.scan(&frame));
        }
        let iters = 20_000usize;
        let t0 = std::time::Instant::now();
        let mut total_events = 0usize;
        for _ in 0..iters {
            let ev = parser.scan(&frame);
            total_events += ev.events.len();
            std::hint::black_box(ev);
        }
        let elapsed = t0.elapsed();
        let mb_per_sec = (frame.len() * iters) as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64();
        eprintln!(
            "BENCH_SIDECAR_2026 mb_per_sec={mb_per_sec:.1} total_ms={:.2} events={total_events}",
            elapsed.as_secs_f64() * 1e3
        );
        assert_eq!(total_events, iters * 2);
    }
}
