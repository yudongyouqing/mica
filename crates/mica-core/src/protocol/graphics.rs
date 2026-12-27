//! 图形协议解析与有界存储(#199 P1-5A):Kitty Graphics(APC `ESC _ G`)与
//! Sixel(DCS `ESC P ... q`)的纯 Rust 实现,零 GUI 依赖、零 `image` crate。
//!
//! 架构与 sidecar 同构(M4b 双解析思路):
//! - `GraphicsScanner` 只认 APC/DCS 入口,其余字节 SWAR 快筛整块跳过
//!   (快路径零分配;无 `ESC _`/`ESC P` 的普通输出不过解析器);
//! - 事件带字节偏移(T07 流序契约:偏移 = ST 终点在本块内的下一字节,
//!   消费侧先喂 `bytes[..offset]` 再读光标——整块/逐字节 feed 可观察状态
//!   一致,1 字节切分不变性是本模块的硬测试);
//! - `GraphicsStore` 有界存储:64 MiB 总量 LRU 淘汰、单图 4096²/32 MiB
//!   上限、256 placement 上限,恶意流(内存炸弹)在任何切分形态下都干净拒绝。
//!
//! PNG(`f=100`)只验签 + IHDR 取宽高,字节原样存 `ImagePayload::Png`,
//! 真解码在 `mica-render`(它已依赖 `image`)的 GPU 纹理上传时做一次。
//! 光标策略 C:alacritty Term 不经原始字节移光标,放置一律锚定事件时刻
//! 的光标格(恒为 `C=1` 不移光标语义)。kitty 默认(C=0)放置后把光标
//! 右移 cols、下移 rows-1——本层未实现,CPR 可观测点上与 kitty 存在
//! 已知偏差,待 Term 层支持后在 surface 侧合成推进。

use std::collections::HashMap;

// ---- 公共数据类型 ----

/// 像素负载(零 `image` crate 依赖)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImagePayload {
    /// 紧密 RGBA8 像素(`width * height * 4` 字节)。
    Rgba8(Vec<u8>),
    /// 原始 PNG 字节(已验签 + IHDR 尺寸);`mica-render` 上传时解码。
    Png(Vec<u8>),
}

/// `Surface` 持有的图像资产。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredImage {
    pub id: u32,
    /// 单调递增版本号:同 `id` 覆盖重传时递增,供 GPU 纹理缓存精确失效旧纹理。
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub payload: ImagePayload,
}

impl StoredImage {
    pub fn byte_len(&self) -> usize {
        match &self.payload {
            ImagePayload::Rgba8(p) => p.len(),
            ImagePayload::Png(p) => p.len(),
        }
    }
}

/// 供 `mica-render` / `mica-app` 合成的可见放置。坐标在**当前可见视口**
/// 网格(行 0 = 视口顶行,可为负——部分滚出视口顶)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleImage {
    pub image_id: u32,
    pub placement_id: u32,
    /// 左上角单元格列(0 起)。
    pub col: usize,
    /// 左上角视口行(部分滚出顶边可为负)。
    pub row: i32,
    /// 显示宽(终端格,`>= 1`)。
    pub cols: usize,
    /// 显示高(终端格,`>= 1`)。
    pub rows: usize,
    /// 底层图像的自然像素尺寸。
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Kitty z-index(默认 0;负 = 文本之下,>= 0 = 单元格之上)。
    pub z_index: i32,
}

impl VisibleImage {
    /// 负 z 分层标记(kitty 规范:负 z 画在文本之下,文本叠加图像)。
    /// 渲染侧消费须按本标记分两趟绘制——负 z 批次在文本批之前、非负 z
    /// 在文本批之后(app/render.rs 侧协同,当前该处仍统一在文本后合成)。
    pub fn under_text(&self) -> bool {
        self.z_index < 0
    }
}

// ---- 容量护栏 ----

/// 图像单边像素上限(宽与高各自)。
pub const MAX_IMAGE_DIM: u32 = 4096;
/// 单图字节数上限(解码后或编码态)。
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// 图像存储总量上限(LRU 淘汰最旧)。
pub const MAX_STORE_BYTES: usize = 64 * 1024 * 1024;
/// 图像条目数上限。payload 预算只锁字节维度:6 字节 Sixel 流每条仅
/// ~24B,64 MiB 预算可积 ~280 万条目(结构内存 ~300MB,≈17× 放大),
/// 且饱和后每次插入的全表 LRU 扫描 O(n)。条目数上限把两个维度一起钉死。
pub const MAX_IMAGES: usize = 512;
/// 放置数上限(超限丢最旧)。
pub const MAX_PLACEMENTS: usize = 256;
/// 单条 APC/DCS 扫描缓冲上限(超限切丢弃态,不再累积)。
pub const MAX_SCANNER_BUFFER: usize = 32 * 1024 * 1024;

// ---- base64(RFC 4648 标准字母表;容忍空白与缺 padding)----

/// base64 值表;255 = 非法。
const B64_REV: [u8; 256] = {
    let mut t = [255u8; 256];
    let mut i = 0;
    while i < 64 {
        let c = match i {
            0..=25 => b'A' + i,
            26..=51 => b'a' + (i - 26),
            52..=61 => b'0' + (i - 52),
            62 => b'+',
            _ => b'/',
        };
        t[c as usize] = i;
        i += 1;
    }
    t
};

/// 流式 base64 解码器:容忍块边界非 4 倍数(尾字符跨块缓冲)。
/// 空白(\r\n\t 空格)跳过;padding `=` 只认组尾第 2/3 位。
/// 返回 None = 不可恢复的非法输入(调用方整条拒绝)。
#[derive(Debug, Clone, Default)]
pub(crate) struct Base64Decoder {
    /// 未满一组的尾字符值(0..=63;跨块残量)。
    pending: Vec<u8>,
    done: bool,
}

impl Base64Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一段,产出已就绪字节;None = 非法输入。
    pub fn push(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(chunk.len() / 4 * 3);
        for &b in chunk {
            if self.done {
                // padding 之后只容忍空白与更多 padding(`==`)
                if b.is_ascii_whitespace() || b == b'=' {
                    continue;
                }
                return None;
            }
            if b == b'=' {
                // padding 只能出现在组尾第 2/3 位(残量 2 或 3)
                if self.pending.len() < 2 {
                    return None;
                }
                self.done = true;
                continue;
            }
            if b.is_ascii_whitespace() {
                continue;
            }
            let v = B64_REV[b as usize];
            if v == 255 {
                return None;
            }
            self.pending.push(v);
            if self.pending.len() == 4 {
                out.extend_from_slice(&decode_group([
                    self.pending[0],
                    self.pending[1],
                    self.pending[2],
                    self.pending[3],
                ]));
                self.pending.clear();
            }
        }
        Some(out)
    }

    /// 收尾:残组 0/2/3 字符合法(1 个不合法)。padding 分支已保证残组
    /// ≥2,这里统一把残组算出(padding 后的 2/3 字符 = 1/2 字节)。
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        if self.pending.len() == 1 {
            self.pending.clear();
            return None;
        }
        let tail = decode_partial(&self.pending);
        self.pending.clear();
        Some(tail)
    }
}

/// 一组 4 字符 → 3 字节。
fn decode_group(g: [u8; 4]) -> [u8; 3] {
    let n = (u32::from(g[0]) << 18)
        | (u32::from(g[1]) << 12)
        | (u32::from(g[2]) << 6)
        | u32::from(g[3]);
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// 残组(2 或 3 字符)→ 1/2 字节。
fn decode_partial(p: &[u8]) -> Vec<u8> {
    match p.len() {
        2 => {
            let n = (u32::from(p[0]) << 18) | (u32::from(p[1]) << 12);
            vec![(n >> 16) as u8]
        }
        3 => {
            let n = (u32::from(p[0]) << 18) | (u32::from(p[1]) << 12) | (u32::from(p[2]) << 6);
            vec![(n >> 16) as u8, (n >> 8) as u8]
        }
        _ => Vec::new(),
    }
}

// ---- PNG 头校验 ----

/// PNG 8 字节签名。
const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// 验签 + IHDR 宽高。None = 非法 PNG(签名/长度/IHDR 不符或零尺寸)。
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes[..8] != PNG_SIG {
        return None;
    }
    // IHDR 数据在固定偏移:长度(4)+ "IHDR"(4)之后,宽高各 4 字节大端
    if &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

// ---- Kitty 控制键解析 ----

/// Kitty 控制键值对集合(`k1=v1,k2=v2`,分号前;payload 键是纯文本键)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KittyControl {
    pub pairs: Vec<(u8, Vec<u8>)>,
}

/// 解析控制段:空段/空对忽略;`k=v` 与裸 `k` 都收(裸键值为空)。
fn parse_kitty_controls(ctrl: &[u8]) -> KittyControl {
    let mut pairs = Vec::new();
    for pair in ctrl.split(|&b| b == b',') {
        if pair.is_empty() {
            continue;
        }
        match pair.iter().position(|&b| b == b'=') {
            Some(i) => pairs.push((pair[0], pair[i + 1..].to_vec())),
            None => pairs.push((pair[0], Vec::new())),
        }
    }
    KittyControl { pairs }
}

/// 首 `key` 键的原始值。
fn ctrl_raw(c: &KittyControl, key: u8) -> Option<&[u8]> {
    c.pairs
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.as_slice())
}

/// 首 `key` 键解析为 u32(失败/缺失 = def)。
fn ctrl_u32(c: &KittyControl, key: u8, def: u32) -> u32 {
    ctrl_raw(c, key)
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(def)
}

/// 首 `key` 键解析为 i32(失败/缺失 = def)。
fn ctrl_i32(c: &KittyControl, key: u8, def: i32) -> i32 {
    ctrl_raw(c, key)
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(def)
}

/// 首 `key` 键解析为 usize(缺失/非法 = None)。
fn ctrl_usize(c: &KittyControl, key: u8) -> Option<usize> {
    ctrl_raw(c, key)
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
}

/// `key` 键值是否为单字符 `ch`(m=1 / m=0 判定用)。
fn ctrl_char_is(c: &KittyControl, key: u8, ch: u8) -> bool {
    ctrl_raw(c, key) == Some(&[ch][..])
}

/// Kitty 图形动作(`a=`;缺省 `t`,规范与 kitty graphics.c 同款——仅显式
/// `T` 才传输并显示)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyAction {
    /// `t`:只传输不显示(缺省;未知动作字母亦按此处理,不放置)。
    Transmit,
    /// `T`:传输并显示。
    TransmitDisplay,
    /// `p`:放置已有图像。
    Put,
    /// `d`:删除。
    Delete,
    /// `q`:查询能力。
    Query,
}

fn kitty_action(c: &KittyControl) -> KittyAction {
    match ctrl_raw(c, b'a').and_then(|v| v.first()) {
        Some(b'T') => KittyAction::TransmitDisplay,
        Some(b'p') => KittyAction::Put,
        Some(b'd') => KittyAction::Delete,
        Some(b'q') => KittyAction::Query,
        // 缺省(无 a)与未知字母:仅传输,不上屏(kitty 上游 default=t,
        // 未知字母报错;本层按缺省语义处理)
        _ => KittyAction::Transmit,
    }
}

/// Kitty 删除选择器(`d=`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteSelector {
    /// `a`:删除可见放置(图像数据保留)。
    VisiblePlacements,
    /// `A`:删除全部放置并释放图像数据。
    All,
    /// `i`(可选 `p=`):按 id 删;`I` 连数据一起释放。
    ById { free: bool },
    /// `c`/`C`:删除与光标相交的放置。
    Cursor,
}

fn ctrl_delete(c: &KittyControl) -> Option<DeleteSelector> {
    match ctrl_raw(c, b'd').and_then(|v| v.first()) {
        Some(b'a') => Some(DeleteSelector::VisiblePlacements),
        Some(b'A') => Some(DeleteSelector::All),
        Some(b'i') => Some(DeleteSelector::ById { free: false }),
        Some(b'I') => Some(DeleteSelector::ById { free: true }),
        Some(b'c') | Some(b'C') => Some(DeleteSelector::Cursor),
        _ => None,
    }
}

/// 一条已解析完整的 Kitty APC G 指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyCommand {
    pub action: KittyAction,
    /// `f`:32(RGBA8,默认)/24(RGB8)/100(PNG)。
    pub format: u32,
    /// `s`/`v`:源像素宽高(f=24/32 必需;f=100 可选,IHDR 优先)。
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// `i`:图像 id(0 = 自动分配)。
    pub image_id: u32,
    /// `p`:放置 id(0 = 匿名/自动)。
    pub placement_id: u32,
    /// `c`/`r`:显示宽高(格);缺一侧按纵横比补,全缺按像素/格换算。
    pub cols: Option<usize>,
    pub rows: Option<usize>,
    /// `m`:1 = 还有后续块,0 = 终块(缺省 0)。
    pub more: bool,
    /// `q`:0 = 全应答,1 = 抑制 OK,2 = 连错误一起抑制。
    pub quiet: u8,
    /// `z`:z-index(缺省 0)。
    pub z_index: i32,
    pub delete: Option<DeleteSelector>,
    /// `t`:传输介质;仅 `d`(直传 base64,缺省)支持。
    pub medium: u8,
    /// payload:分号后到 ST 前的**原样字节**(未 base64 解码)。
    pub payload: Vec<u8>,
}

impl KittyCommand {
    /// 克隆控制元数据但不复制 payload(避免多块/大图像 32MiB 无效拷贝)。
    fn clone_meta(&self) -> Self {
        Self {
            action: self.action,
            format: self.format,
            width: self.width,
            height: self.height,
            image_id: self.image_id,
            placement_id: self.placement_id,
            cols: self.cols,
            rows: self.rows,
            more: self.more,
            quiet: self.quiet,
            z_index: self.z_index,
            delete: self.delete,
            medium: self.medium,
            payload: Vec::new(),
        }
    }
}

/// DCS 参数段 → P2(背景选择;`P1;P2;P3` 取第二参,缺省 0,钳到 0..=2)。
fn parse_dcs_p2(params: &[u8]) -> u8 {
    let s = std::str::from_utf8(params).ok().unwrap_or("");
    match s.split(';').nth(1).and_then(|p| p.parse::<u32>().ok()) {
        Some(n) => n.min(2) as u8,
        None => 0,
    }
}

// ---- 流式扫描器 ----

/// 一条带位置的事件(与 sidecar 的 `LocatedEvent` 同构)。
/// `offset` = 序列终点(ST 之后一字节)在**本块**内的字节位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedGraphicsEvent {
    pub offset: usize,
    pub event: GraphicsEvent,
}

/// APC/DCS 扫描产物(有序)。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GraphicsEvents {
    pub events: Vec<LocatedGraphicsEvent>,
}

/// 扫描器产出的事件。Sixel 原样给字节串,解码在 store 应用时做。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphicsEvent {
    /// Kitty APC G 指令(单块或拼块中的独立块;拼装在 store 侧)。
    Kitty(KittyCommand),
    /// Sixel DCS 数据(P2 背景选择 + `q` 后的 sixel 字节流)。
    Sixel { p2: u8, data: Vec<u8> },
    /// 超限丢弃(扫描缓冲 > MAX_SCANNER_BUFFER 的 APC/DCS);整条作废。
    OverflowDiscarded,
}

/// 扫描器子状态(跨块持久——切分不变性的根基)。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScanState {
    /// 无未决序列。
    Idle,
    /// 已见 `ESC _`,等判别字节(G = Kitty,否则忽略整条)。
    ApcHeader,
    /// Kitty APC `ESC _ G` 累积中(pending = G 之后全部字节)。
    KittyCollect,
    /// 已见 `ESC P`,参数判定期(dcs_param = 参数段;超 16B 判非 Sixel)。
    DcsParam,
    /// Sixel `ESC P <params> q` 累积中(pending = 数据段)。
    SixelCollect { p2: u8 },
    /// 非图形 APC/DCS 或超限丢弃:吞字节直到 ST/CAN/SUB,零分配。
    GenericSkip,
}

/// APC/DCS 流式扫描器。一个实例服务整个会话生命周期。
///
/// 快路径:Idle 态用 SWAR `find_esc` 整块跳过无 ESC 的普通输出(零分配);
/// ESC 后非 `_`/`P` 的序列(CSI/OSC/SS3…)只推进一步继续快筛,不深跑。
pub struct GraphicsScanner {
    state: ScanState,
    /// 未决序列缓冲(Kitty=控制+payload;Sixel=数据)。
    pending: Vec<u8>,
    /// DCS 参数段判定期缓冲(短;≤16B 后判非 Sixel)。
    dcs_param: Vec<u8>,
    /// 块尾裸 ESC 续命(1 字节;次块首字节充当 ESC 跟随字节)。
    esc_carry: bool,
}

impl Default for GraphicsScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphicsScanner {
    pub fn new() -> Self {
        Self {
            state: ScanState::Idle,
            pending: Vec::new(),
            dcs_param: Vec::new(),
            esc_carry: false,
        }
    }

    /// 扫一段字节流,返回这段内的图形事件(带块内偏移,按流序)。
    pub fn scan(&mut self, bytes: &[u8]) -> GraphicsEvents {
        let mut events = GraphicsEvents::default();
        let mut i = 0usize;
        if self.esc_carry {
            self.esc_carry = false;
            if !bytes.is_empty() {
                i = match self.state.clone() {
                    ScanState::Idle => self.consume_esc_follower(bytes, 0),
                    // 累积态的块尾 ESC:次块首字节是它的跟随字节
                    ScanState::KittyCollect => self.carry_st(bytes, 0, &mut events, None),
                    ScanState::SixelCollect { p2 } => {
                        self.carry_st(bytes, 0, &mut events, Some(p2))
                    }
                    // ApcHeader/DcsParam/GenericSkip:主循环按状态消化首字节
                    _ => 0,
                };
            }
        }
        while i < bytes.len() {
            match self.state.clone() {
                ScanState::Idle => {
                    let Some(rel) = find_esc(&bytes[i..]) else {
                        return events; // 整块无 ESC:快路径直出
                    };
                    let pos = i + rel;
                    if pos + 1 == bytes.len() {
                        self.esc_carry = true;
                        return events;
                    }
                    i = self.consume_esc_follower(bytes, pos + 1);
                }
                ScanState::ApcHeader => {
                    // 等判别字节(块首即它)
                    if bytes[i] == b'G' {
                        self.state = ScanState::KittyCollect;
                        self.pending.clear();
                    } else {
                        self.state = ScanState::GenericSkip;
                    }
                    i += 1;
                }
                ScanState::KittyCollect => {
                    i = self.collect_kitty(bytes, i, &mut events);
                }
                ScanState::DcsParam => {
                    i = self.collect_dcs(bytes, i);
                }
                ScanState::SixelCollect { p2 } => {
                    i = self.collect_sixel(bytes, i, p2, &mut events);
                }
                ScanState::GenericSkip => {
                    i = self.collect_generic(bytes, i);
                }
            }
        }
        events
    }

    /// 累积态(Kitty/Sixel)的块尾 ESC 续命收口:本块首字节是跟随字节。
    /// `\` = ST 完成(发事件,偏移 1);CAN/SUB 作废;其余作废并把该字节
    /// 交回主循环(非 ESC,快筛自然跳过)。
    fn carry_st(
        &mut self,
        bytes: &[u8],
        head: usize,
        events: &mut GraphicsEvents,
        sixel_p2: Option<u8>,
    ) -> usize {
        match bytes[head] {
            b'\\' => {
                match sixel_p2 {
                    Some(p2) => events.events.push(LocatedGraphicsEvent {
                        offset: head + 1,
                        event: GraphicsEvent::Sixel {
                            p2,
                            data: std::mem::take(&mut self.pending),
                        },
                    }),
                    None => self.emit_kitty(events, head + 1),
                }
                self.state = ScanState::Idle;
                head + 1
            }
            0x18 | 0x1a => {
                self.pending.clear();
                self.state = ScanState::Idle;
                head + 1
            }
            _ => {
                self.pending.clear();
                self.state = ScanState::Idle;
                head
            }
        }
    }

    /// ESC 的跟随字节已位于 `follower`(块内下标):判 `_`/`P`/其他并
    /// 开局相应状态。返回处理后的游标。块尾裸 ESC 由调用方(esc_carry
    /// 路径)处理——本函数仅在跟随字节存在时被调。
    fn consume_esc_follower(&mut self, bytes: &[u8], follower: usize) -> usize {
        match bytes[follower] {
            b'_' => {
                self.pending.clear();
                if follower + 1 == bytes.len() {
                    self.state = ScanState::ApcHeader; // G 在次块
                    return bytes.len();
                }
                if bytes[follower + 1] == b'G' {
                    self.state = ScanState::KittyCollect;
                    self.pending.clear();
                } else {
                    self.state = ScanState::GenericSkip;
                }
                follower + 2
            }
            b'P' => {
                self.dcs_param.clear();
                self.pending.clear();
                self.state = ScanState::DcsParam;
                follower + 1
            }
            _ => follower + 1, // CSI/OSC/SS3…:推一步,主循环继续快筛
        }
    }

    /// DCS 参数判定期:数字/`;`/`:` 累积,`q` 晋级 Sixel,其他字节判非
    /// Sixel 转忽略(仍等 ST,避免内嵌字节误读)。
    fn collect_dcs(&mut self, bytes: &[u8], start: usize) -> usize {
        let mut i = start;
        while i < bytes.len() {
            let b = bytes[i];
            match b {
                b'0'..=b'9' | b';' | b':' => {
                    if self.dcs_param.len() > 16 {
                        self.state = ScanState::GenericSkip;
                        return i;
                    }
                    self.dcs_param.push(b);
                    i += 1;
                }
                b'q' => {
                    let p2 = parse_dcs_p2(&self.dcs_param);
                    self.state = ScanState::SixelCollect { p2 };
                    self.pending.clear();
                    return i + 1;
                }
                _ => {
                    self.state = ScanState::GenericSkip;
                    return i;
                }
            }
        }
        i
    }

    /// Sixel 数据累积。ST(ESC \\ / 0x9C)收口;CAN/SUB 作废;
    /// ESC 后非 `\\` 作废并从该 ESC 重同步。
    fn collect_sixel(
        &mut self,
        bytes: &[u8],
        start: usize,
        p2: u8,
        events: &mut GraphicsEvents,
    ) -> usize {
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => {
                    if i + 1 == bytes.len() {
                        self.esc_carry = true;
                        return bytes.len();
                    }
                    if bytes[i + 1] == b'\\' {
                        events.events.push(LocatedGraphicsEvent {
                            offset: i + 2,
                            event: GraphicsEvent::Sixel {
                                p2,
                                data: std::mem::take(&mut self.pending),
                            },
                        });
                        self.state = ScanState::Idle;
                        return i + 2;
                    }
                    // 非法重同步:作废,该 ESC 交回主循环重判
                    self.pending.clear();
                    self.state = ScanState::Idle;
                    return i;
                }
                0x9c => {
                    events.events.push(LocatedGraphicsEvent {
                        offset: i + 1,
                        event: GraphicsEvent::Sixel {
                            p2,
                            data: std::mem::take(&mut self.pending),
                        },
                    });
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                0x18 | 0x1a => {
                    self.pending.clear();
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                b => {
                    self.pending.push(b);
                    if self.pending.len() > MAX_SCANNER_BUFFER {
                        self.overflow(events, i + 1);
                        return i + 1;
                    }
                    i += 1;
                }
            }
        }
        i
    }

    /// Kitty APC 累积(控制段与 payload 同缓冲,分号后为 payload)。
    fn collect_kitty(&mut self, bytes: &[u8], start: usize, events: &mut GraphicsEvents) -> usize {
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => {
                    if i + 1 == bytes.len() {
                        self.esc_carry = true;
                        return bytes.len();
                    }
                    if bytes[i + 1] == b'\\' {
                        self.emit_kitty(events, i + 2);
                        self.state = ScanState::Idle;
                        return i + 2;
                    }
                    self.pending.clear();
                    self.state = ScanState::Idle;
                    return i;
                }
                0x9c => {
                    self.emit_kitty(events, i + 1);
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                0x18 | 0x1a => {
                    self.pending.clear();
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                b => {
                    self.pending.push(b);
                    if self.pending.len() > MAX_SCANNER_BUFFER {
                        self.overflow(events, i + 1);
                        return i + 1;
                    }
                    i += 1;
                }
            }
        }
        i
    }

    /// 通用忽略(GenericSkip):找 ST/CAN/SUB 收口,不累积。
    /// ESC 后非 `\\` 时回退游标到该 ESC 交主循环重判(可能是新序列)。
    fn collect_generic(&mut self, bytes: &[u8], start: usize) -> usize {
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => {
                    if i + 1 == bytes.len() {
                        self.esc_carry = true;
                        return bytes.len();
                    }
                    if bytes[i + 1] == b'\\' {
                        self.state = ScanState::Idle;
                        return i + 2;
                    }
                    self.state = ScanState::Idle;
                    return i;
                }
                0x9c => {
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                0x18 | 0x1a => {
                    self.state = ScanState::Idle;
                    return i + 1;
                }
                _ => i += 1,
            }
        }
        i
    }

    /// 超限:发 OverflowDiscarded,转丢弃态(缓冲即刻释放)。
    fn overflow(&mut self, events: &mut GraphicsEvents, offset: usize) {
        self.pending = Vec::new();
        self.state = ScanState::GenericSkip;
        events.events.push(LocatedGraphicsEvent {
            offset,
            event: GraphicsEvent::OverflowDiscarded,
        });
    }

    /// Kitty 序列完成:pending = `G` 之后已累积的全部字节;分号前控制、
    /// 后 payload(G 本体在开局已消费,不再剥)。
    fn emit_kitty(&mut self, events: &mut GraphicsEvents, offset: usize) {
        let mut body = std::mem::take(&mut self.pending);
        let (ctrl, payload) = match body.iter().position(|&b| b == b';') {
            Some(semi) => {
                let payload = body.split_off(semi + 1);
                body.truncate(semi);
                (body, payload)
            }
            None => (body, Vec::new()),
        };
        let c = parse_kitty_controls(&ctrl);
        let cmd = KittyCommand {
            action: kitty_action(&c),
            format: ctrl_u32(&c, b'f', 32),
            width: ctrl_usize(&c, b's').and_then(|v| u32::try_from(v).ok()),
            height: ctrl_usize(&c, b'v').and_then(|v| u32::try_from(v).ok()),
            image_id: ctrl_u32(&c, b'i', 0),
            placement_id: ctrl_u32(&c, b'p', 0),
            cols: ctrl_usize(&c, b'c'),
            rows: ctrl_usize(&c, b'r'),
            more: ctrl_char_is(&c, b'm', b'1'),
            quiet: ctrl_u32(&c, b'q', 0).min(2) as u8,
            z_index: ctrl_i32(&c, b'z', 0),
            // `C`(光标策略)不解析:本层放置恒不移光标(见模块头注释),
            // 字段已移除
            delete: ctrl_delete(&c),
            medium: ctrl_raw(&c, b't')
                .and_then(|v| v.first().copied())
                .unwrap_or(b'd'),
            payload,
        };
        events.events.push(LocatedGraphicsEvent {
            offset,
            event: GraphicsEvent::Kitty(cmd),
        });
    }
}

/// 8 字节 SWAR 定位下一个 `ESC(0x1b)`(与 sidecar.rs 同一形态)。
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

// ---- Sixel 解码(纯 Rust → RGBA8)----

/// VT340 默认 16 色调色板(未重定义寄存器时的渲染基色;DEC 经典表,
/// xterm/libsixel 同源)。16..=255 初始为不透明黑。
const fn default_sixel_palette() -> [[u8; 4]; 256] {
    let mut p = [[0u8, 0, 0, 255]; 256];
    let base: [[u8; 3]; 16] = [
        [0, 0, 0],
        [0, 0, 170],
        [0, 170, 0],
        [0, 170, 170],
        [170, 0, 0],
        [170, 0, 170],
        [170, 85, 0],
        [170, 170, 170],
        [85, 85, 85],
        [85, 85, 255],
        [85, 255, 85],
        [85, 255, 255],
        [255, 85, 85],
        [255, 85, 255],
        [255, 255, 85],
        [255, 255, 255],
    ];
    let mut i = 0;
    while i < 16 {
        p[i] = [base[i][0], base[i][1], base[i][2], 255];
        i += 1;
    }
    p
}

/// HLS(DEC 形态:h 0..=360,l/s 0..=100)→ RGB8。
fn hls_to_rgb(h: u32, l: u32, s: u32) -> [u8; 3] {
    let hue = (h.min(360) as f64) / 60.0;
    let lig = (l.min(100) as f64) / 100.0;
    let sat = (s.min(100) as f64) / 100.0;
    let c = (1.0 - (2.0 * lig - 1.0).abs()) * sat;
    let xp = c * (1.0 - ((hue % 2.0) - 1.0).abs());
    let m = lig - c / 2.0;
    let (r, g, b) = match (h.min(360) / 60) % 6 {
        0 => (c, xp, 0.0),
        1 => (xp, c, 0.0),
        2 => (0.0, c, xp),
        3 => (0.0, xp, c),
        4 => (xp, 0.0, c),
        _ => (c, 0.0, xp),
    };
    [
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// 颜色空间百分比 0..=100 → 0..=255(四舍五入)。
fn pct_to_u8(p: u32) -> u8 {
    ((p.min(100) as f64) * 2.55).round().clamp(0.0, 255.0) as u8
}

/// Sixel 流解码器:行跨度画布 + 几何扩容,预算硬顶 MAX_IMAGE_BYTES。
struct SixelDecoder {
    palette: [[u8; 4]; 256],
    active: usize,
    x: usize,
    y: usize,
    /// 分配宽度(像素;行跨度)。
    stride: usize,
    /// 分配高度(像素)。
    height: usize,
    /// RGBA8 画布(stride * height * 4;行主序)。
    buf: Vec<u8>,
    /// 已写像素的最大 extents(排他)。
    max_x: usize,
    max_y: usize,
    /// 数据字符触达的带底(sixel 6px 带粒度:只画 bit0 的带也占 6 行)。
    band_bottom: usize,
    /// P2 == 0:收尾时未触像素填最终寄存器 0 色;否则保持透明。
    fill_background: bool,
}

impl SixelDecoder {
    fn new(p2: u8) -> Self {
        Self {
            palette: default_sixel_palette(),
            active: 0,
            x: 0,
            y: 0,
            stride: 0,
            height: 0,
            buf: Vec::new(),
            max_x: 0,
            max_y: 0,
            band_bottom: 0,
            fill_background: p2 == 0,
        }
    }

    /// 扩容画布到至少 `need_w × need_h`;false = 超护栏(调用方放弃)。
    /// 宽度翻倍增长摊薄重排成本;任何时刻 stride*height*4 ≤ MAX_IMAGE_BYTES。
    fn ensure(&mut self, need_w: usize, need_h: usize) -> bool {
        let dim = MAX_IMAGE_DIM as usize;
        if need_w == 0 || need_h == 0 || need_w > dim || need_h > dim {
            return false;
        }
        let target_stride = if need_w > self.stride {
            let mut new_stride = if self.stride == 0 {
                64
            } else {
                self.stride.saturating_mul(2)
            };
            new_stride = new_stride.max(need_w).min(dim);
            new_stride
        } else {
            self.stride
        };
        let target_h = self.height.max(need_h);
        // 分配前先做字节预算检查,防止 4096×4096 Sixel 先分配 64MiB 再拒绝
        if target_stride
            .checked_mul(target_h)
            .and_then(|v| v.checked_mul(4))
            .is_none_or(|bytes| bytes > MAX_IMAGE_BYTES)
        {
            return false;
        }
        if target_stride > self.stride {
            // 重排:逐行搬迁
            let mut new_buf = vec![0u8; target_stride * self.height * 4];
            for row in 0..self.height {
                let src = row * self.stride * 4;
                let dst = row * target_stride * 4;
                new_buf[dst..dst + self.stride * 4]
                    .copy_from_slice(&self.buf[src..src + self.stride * 4]);
            }
            self.buf = new_buf;
            self.stride = target_stride;
        }
        if need_h > self.height {
            self.buf.resize(self.stride * need_h * 4, 0);
            self.height = need_h;
        }
        true
    }

    /// 写一个像素(画布已保证容量)。
    #[inline]
    fn put(&mut self, px: usize, py: usize, rgba: [u8; 4]) {
        let off = (py * self.stride + px) * 4;
        self.buf[off..off + 4].copy_from_slice(&rgba);
        self.max_x = self.max_x.max(px + 1);
        self.max_y = self.max_y.max(py + 1);
    }

    /// 写一个 sixel 列(6 个垂直像素),含扩容。false = 超护栏。
    fn write_column(&mut self, bits: u32) -> bool {
        if bits == 0 {
            return true;
        }
        let color = self.palette[self.active];
        let highest = bits.ilog2() as usize; // 最高置位位(0..=5)
        if !self.ensure(self.x + 1, self.y + highest + 1) {
            return false;
        }
        for bit in 0..6 {
            if bits & (1 << bit) != 0 {
                self.put(self.x, self.y + bit, color);
            }
        }
        true
    }

    /// 收尾:裁剪到已写 extents(高度对齐 6px 带粒度),紧密 RGBA8。
    /// None = 空画布(无有效数据字符)。超出已分配区的带行按未触处理。
    fn finish(self) -> Option<(u32, u32, Vec<u8>)> {
        let h = self.max_y.max(self.band_bottom);
        if self.max_x == 0 || h == 0 {
            return None;
        }
        let (w, h) = (self.max_x, h);
        let bg = self.palette[0];
        let mut out = Vec::with_capacity(w * h * 4);
        for row in 0..h {
            for col in 0..w {
                let mut px = if row < self.height && col < self.stride {
                    let off = (row * self.stride + col) * 4;
                    [
                        self.buf[off],
                        self.buf[off + 1],
                        self.buf[off + 2],
                        self.buf[off + 3],
                    ]
                } else {
                    [0, 0, 0, 0]
                };
                // 未触像素(alpha 0;sixel 寄存器色恒不透明)按 P2 语义补底
                if px[3] == 0 && self.fill_background {
                    px = bg;
                }
                out.extend_from_slice(&px);
            }
        }
        Some((w as u32, h as u32, out))
    }
}

/// 从 `data[*i..]` 解析十进制数(消费数字;无数字 = None,不推进)。
fn parse_decimal(data: &[u8], i: &mut usize) -> Option<u32> {
    let start = *i;
    let mut n: u64 = 0;
    while *i < data.len() && data[*i].is_ascii_digit() {
        n = (n * 10 + u64::from(data[*i] - b'0')).min(u64::from(u32::MAX));
        *i += 1;
    }
    (*i > start).then_some(n as u32)
}

/// 解码完整 sixel 数据段 → `(w, h, RGBA8)`。None = 空数据/超护栏。
pub(crate) fn decode_sixel(data: &[u8], p2: u8) -> Option<(u32, u32, Vec<u8>)> {
    let mut d = SixelDecoder::new(p2);
    let mut i = 0usize;
    while i < data.len() {
        match data[i] {
            b'#' => {
                i += 1;
                let Some(reg) = parse_decimal(data, &mut i) else {
                    continue; // `#` 后非数字:畸形,吞掉继续
                };
                if reg > 255 {
                    continue;
                }
                if i < data.len() && data[i] == b';' {
                    // #Pc;Pu;Px;Py;Pz 颜色定义(定义后该寄存器同时激活)
                    i += 1;
                    let pu = parse_decimal(data, &mut i).unwrap_or(0);
                    while i < data.len() && data[i] == b';' {
                        i += 1;
                    }
                    // 三个颜色分量依次解析(容错:分隔形态不一)
                    let mut comps = [0u32; 3];
                    for c in comps.iter_mut() {
                        *c = parse_decimal(data, &mut i).unwrap_or(0);
                        while i < data.len() && data[i] == b';' {
                            i += 1;
                        }
                    }
                    let rgba = match pu {
                        1 => {
                            let [r, g, b] = hls_to_rgb(comps[0], comps[1], comps[2]);
                            [r, g, b, 255]
                        }
                        _ => [
                            // Pu == 2(RGB 百分比);其余未知空间按 RGB 容错
                            pct_to_u8(comps[0]),
                            pct_to_u8(comps[1]),
                            pct_to_u8(comps[2]),
                            255,
                        ],
                    };
                    d.palette[reg as usize] = rgba;
                }
                d.active = reg as usize;
            }
            b'!' => {
                i += 1;
                let count = parse_decimal(data, &mut i).unwrap_or(1).min(MAX_IMAGE_DIM) as usize; // RLE 炸弹钳制
                if i < data.len() && (0x3f..=0x7e).contains(&data[i]) {
                    let bits = u32::from(data[i] - 0x3f);
                    i += 1;
                    d.band_bottom = d.band_bottom.max(d.y + 6);
                    for _ in 0..count {
                        if !d.write_column(bits) {
                            return None;
                        }
                        d.x += 1;
                        if d.x > MAX_IMAGE_DIM as usize {
                            return None;
                        }
                    }
                }
            }
            b'$' => {
                d.x = 0;
                i += 1;
            }
            b'-' => {
                d.x = 0;
                d.y += 6;
                if d.y >= MAX_IMAGE_DIM as usize {
                    return None;
                }
                i += 1;
            }
            b'"' => {
                // "Pan;Pad;Ph;Pv:光栅属性(宽高提示,只作初始画布尺寸)
                i += 1;
                let mut params = [0u32; 4];
                for p in params.iter_mut() {
                    *p = parse_decimal(data, &mut i).unwrap_or(0);
                    while i < data.len() && data[i] == b';' {
                        i += 1;
                    }
                }
                let (ph, pv) = (params[2], params[3]);
                if ph > 0
                    && pv > 0
                    && !d.ensure(
                        ph.min(MAX_IMAGE_DIM) as usize,
                        pv.min(MAX_IMAGE_DIM) as usize,
                    )
                {
                    return None;
                }
            }
            0x3f..=0x7e => {
                let bits = u32::from(data[i] - 0x3f);
                i += 1;
                d.band_bottom = d.band_bottom.max(d.y + 6);
                if !d.write_column(bits) {
                    return None;
                }
                d.x += 1;
                if d.x > MAX_IMAGE_DIM as usize {
                    return None;
                }
            }
            _ => {
                i += 1; // 空白/控制字节忽略
            }
        }
    }
    d.finish()
}

// ---- 有界存储 ----

/// LRU 条目(image + 最近使用时钟)。
struct StoredImageEntry {
    image: StoredImage,
    last_used: u64,
}

/// 放置记录:放置瞬间的光标位置(视口系)+ 单调 epoch(换算式同
/// `MarkRecord`:`current_row = row - (epoch_now - epoch)`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub col: usize,
    /// 放置时光标行(视口行,0=顶;与 `RowMark` 同系)。
    pub row: i32,
    /// 放置瞬间的单调滚动深度(evicted_lines + history_size)。
    pub epoch: i64,
    pub alt_screen: bool,
    pub cols: usize,
    pub rows: usize,
    pub z_index: i32,
}

/// Kitty 多块传输(`m=1` … `m=0`)拼装态:首块控制模板 + 流式 base64。
struct PendingKittyChunk {
    template: KittyCommand,
    b64: Base64Decoder,
    decoded: Vec<u8>,
}

/// 应用一条图形事件所需的终端上下文(`Surface::feed` 组装)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsContext {
    pub cursor_col: usize,
    pub cursor_row: i32,
    pub epoch: i64,
    pub alt_screen: bool,
    pub cell_width: u32,
    pub cell_height: u32,
}

/// 有界图像存储:LRU 淘汰 + 放置表 + generation 计数(app/render 廉价
/// 探变更)。所有突变动作都过护栏,恶意流无法撑爆内存。
pub struct GraphicsStore {
    images: HashMap<u32, StoredImageEntry>,
    placements: Vec<ImagePlacement>,
    total_bytes: usize,
    generation: u64,
    /// 自动图像 id 起点:高位段避开客户端显式指定的低位 id。
    next_auto_id: u32,
    next_placement_id: u32,
    /// LRU 时钟(touch/insert 递增)。
    tick: u64,
    pending_kitty: Option<PendingKittyChunk>,
}

impl Default for GraphicsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphicsStore {
    pub fn new() -> Self {
        Self {
            images: HashMap::new(),
            placements: Vec::new(),
            total_bytes: 0,
            generation: 0,
            next_auto_id: 0x8000_0001,
            next_placement_id: 1,
            tick: 0,
            pending_kitty: None,
        }
    }

    /// generation(每次图像/放置突变递增;app/render 探变更用)。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 空 = 无图像无放置无拼装态(epoch 追踪可停)。
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.placements.is_empty() && self.pending_kitty.is_none()
    }

    /// 只读取图(渲染侧按 id 取像素)。
    pub fn image(&self, id: u32) -> Option<&StoredImage> {
        self.images.get(&id).map(|e| &e.image)
    }

    /// 应用一条扫描事件,返回应写回 pty 的 Kitty 应答(无 = None)。
    pub fn apply(&mut self, event: &GraphicsEvent, ctx: &GraphicsContext) -> Option<String> {
        match event {
            GraphicsEvent::Kitty(cmd) => self.apply_kitty(cmd, ctx),
            GraphicsEvent::Sixel { p2, data } => {
                self.apply_sixel(*p2, data, ctx);
                None
            }
            GraphicsEvent::OverflowDiscarded => None,
        }
    }

    fn apply_kitty(&mut self, cmd: &KittyCommand, ctx: &GraphicsContext) -> Option<String> {
        match cmd.action {
            KittyAction::Query => self.reply_ok(cmd.quiet, cmd.image_id),
            KittyAction::Delete => {
                self.apply_delete(cmd, ctx);
                None // kitty 语义:删除不应答
            }
            KittyAction::Put => self.apply_put(cmd, ctx),
            KittyAction::Transmit | KittyAction::TransmitDisplay => self.apply_transmit(cmd, ctx),
        }
    }

    /// OK 应答(quiet==0 且(i>0 或 a=q)才发;i=0 用裸 `;OK` 形态)。
    fn reply_ok(&self, quiet: u8, id: u32) -> Option<String> {
        if quiet != 0 {
            return None;
        }
        Some(if id > 0 {
            format!("\x1b_Gi={id};OK\x1b\\")
        } else {
            "\x1b_G;OK\x1b\\".to_string()
        })
    }

    /// 错误应答(quiet<2 才发;id 已知则带 i= 前缀)。
    fn reply_err(&self, quiet: u8, id: u32, code: &str, msg: &str) -> Option<String> {
        if quiet >= 2 {
            return None;
        }
        Some(if id > 0 {
            format!("\x1b_Gi={id};{code}:{msg}\x1b\\")
        } else {
            format!("\x1b_G;{code}:{msg}\x1b\\")
        })
    }

    /// 传输(a=t/T):单块直收,多块拼装;成功后按动作决定是否放置。
    fn apply_transmit(&mut self, cmd: &KittyCommand, ctx: &GraphicsContext) -> Option<String> {
        // 介质:仅 d(直传 base64)支持;f/t/s(文件/shm)干净拒绝
        if cmd.medium != b'd' {
            return self.reply_err(
                cmd.quiet,
                cmd.image_id,
                "EINVAL",
                "unsupported transmission medium",
            );
        }
        if cmd.more {
            // 首块/续块:模板取未决前缀(首块带全套控制键;续块按规范只
            // 带 m/q,其余键忽略——kitty INIT_CHUNKED_LOAD 语义,身份键
            // 一律以首块为准,防交错流错配)
            let (mut template, mut b64, mut decoded) = match self.pending_kitty.take() {
                Some(p) => (p.template, p.b64, p.decoded),
                None => (cmd.clone_meta(), Base64Decoder::new(), Vec::new()),
            };
            if cmd.quiet != 0 {
                template.quiet = cmd.quiet; // 续块仅 q 被采纳(kitty 同款)
            }
            match b64.push(&cmd.payload) {
                Some(frag) => {
                    if decoded.len().saturating_add(frag.len()) > MAX_IMAGE_BYTES {
                        return self.reply_err(
                            cmd.quiet,
                            template.image_id,
                            "EINVAL",
                            "image exceeds byte budget",
                        );
                    }
                    decoded.extend_from_slice(&frag);
                }
                None => {
                    return self.reply_err(
                        cmd.quiet,
                        template.image_id,
                        "EINVAL",
                        "invalid base64 payload",
                    );
                }
            }
            self.pending_kitty = Some(PendingKittyChunk {
                template,
                b64,
                decoded,
            });
            return None; // 续块不应答(终块统一应答)
        }
        // 终块(m=0):拼上未决前缀(若有)
        let (template, bytes) = if let Some(mut p) = self.pending_kitty.take() {
            let frag = match p.b64.push(&cmd.payload) {
                Some(f) => f,
                None => {
                    return self.reply_err(
                        cmd.quiet,
                        p.template.image_id,
                        "EINVAL",
                        "invalid base64 payload",
                    );
                }
            };
            p.decoded.extend_from_slice(&frag);
            let tail = match p.b64.finish() {
                Some(t) => t,
                None => {
                    return self.reply_err(
                        cmd.quiet,
                        p.template.image_id,
                        "EINVAL",
                        "truncated base64 payload",
                    );
                }
            };
            p.decoded.extend_from_slice(&tail);
            (p.template, p.decoded)
        } else {
            let mut b64 = Base64Decoder::new();
            let frag = match b64.push(&cmd.payload) {
                Some(f) => f,
                None => {
                    return self.reply_err(
                        cmd.quiet,
                        cmd.image_id,
                        "EINVAL",
                        "invalid base64 payload",
                    );
                }
            };
            let tail = match b64.finish() {
                Some(t) => t,
                None => {
                    return self.reply_err(
                        cmd.quiet,
                        cmd.image_id,
                        "EINVAL",
                        "truncated base64 payload",
                    );
                }
            };
            let mut bytes = frag;
            bytes.extend_from_slice(&tail);
            (cmd.clone_meta(), bytes)
        };
        // 终块仅 q 可覆盖模板(F2-09:规范 "Subsequent chunks must have
        // only the m and optionally q keys";i/p/c/r/z 一律忽略,防终块
        // 改写身份键劫持既有图像/放置)。单块直传不经此路径(cmd 即模板)。
        let mut merged = template;
        if cmd.quiet != 0 {
            merged.quiet = cmd.quiet;
        }
        let id = match self.store_image(&merged, bytes) {
            Ok(id) => id,
            Err((code, msg)) => return self.reply_err(merged.quiet, merged.image_id, &code, &msg),
        };
        let reply = if merged.image_id > 0 {
            self.reply_ok(merged.quiet, id)
        } else {
            None
        };
        if merged.action == KittyAction::TransmitDisplay {
            self.place(id, &merged, ctx);
        }
        reply
    }

    /// 按格式构建并入库(f=24/32/100)。Err = (错误码, 文案)。
    fn store_image(&mut self, cmd: &KittyCommand, bytes: Vec<u8>) -> Result<u32, (String, String)> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(("EINVAL".into(), "image exceeds byte budget".into()));
        }
        let (w, h, payload) = match cmd.format {
            24 => {
                let (Some(w), Some(h)) = (cmd.width, cmd.height) else {
                    return Err(("EINVAL".into(), "s,v required for f=24".into()));
                };
                if w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
                    return Err(("EINVAL".into(), "image dimensions exceed limit".into()));
                }
                let Some(expect) = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|px| px.checked_mul(3))
                else {
                    return Err(("EINVAL".into(), "image dimensions overflow".into()));
                };
                if bytes.len() != expect {
                    return Err(("EINVAL".into(), "payload size != s*v*3".into()));
                }
                let decoded_budget = (w as usize) * (h as usize) * 4;
                if decoded_budget > MAX_IMAGE_BYTES {
                    return Err(("EINVAL".into(), "image exceeds byte budget".into()));
                }
                let mut rgba = Vec::with_capacity(decoded_budget);
                let (pixels, _) = bytes.as_chunks::<3>();
                for px in pixels {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
                (w, h, ImagePayload::Rgba8(rgba))
            }
            32 => {
                let (Some(w), Some(h)) = (cmd.width, cmd.height) else {
                    return Err(("EINVAL".into(), "s,v required for f=32".into()));
                };
                if w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
                    return Err(("EINVAL".into(), "image dimensions exceed limit".into()));
                }
                let Some(expect) = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|px| px.checked_mul(4))
                else {
                    return Err(("EINVAL".into(), "image dimensions overflow".into()));
                };
                if bytes.len() != expect {
                    return Err(("EINVAL".into(), "payload size != s*v*4".into()));
                }
                (w, h, ImagePayload::Rgba8(bytes))
            }
            100 => {
                let Some((w, h)) = png_dimensions(&bytes) else {
                    return Err(("EINVAL".into(), "invalid PNG".into()));
                };
                if w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
                    return Err(("EINVAL".into(), "image dimensions exceed limit".into()));
                }
                (w, h, ImagePayload::Png(bytes))
            }
            f => return Err(("EINVAL".into(), format!("unsupported format f={f}"))),
        };
        let byte_len = match &payload {
            ImagePayload::Rgba8(p) => p.len(),
            ImagePayload::Png(p) => p.len(),
        };
        let decoded_budget = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if byte_len > MAX_IMAGE_BYTES || decoded_budget > MAX_IMAGE_BYTES {
            return Err(("EINVAL".into(), "image exceeds byte budget".into()));
        }
        let id = if cmd.image_id > 0 {
            cmd.image_id
        } else {
            self.alloc_image_id()
        };
        // 同 id 重传:替换旧图(扣减旧字节计数并连带清理旧放置)
        if let Some(old) = self.images.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.image.byte_len());
            self.placements.retain(|p| p.image_id != id);
            self.generation += 1;
        }
        self.evict_for(byte_len);
        self.total_bytes += byte_len;
        self.tick += 1;
        self.images.insert(
            id,
            StoredImageEntry {
                image: StoredImage {
                    id,
                    revision: self.tick,
                    width: w,
                    height: h,
                    payload,
                },
                last_used: self.tick,
            },
        );
        self.generation += 1;
        Ok(id)
    }

    /// 自动 id:高位段单调递增,跳过已被显式 id 占用的槽。
    fn alloc_image_id(&mut self) -> u32 {
        loop {
            let id = self.next_auto_id;
            self.next_auto_id = self.next_auto_id.wrapping_add(1).max(1);
            if !self.images.contains_key(&id) {
                return id;
            }
        }
    }

    /// LRU 淘汰至装得下 new_bytes 且条目数留出空位(单图 ≤ 32 MiB <
    /// 64 MiB 上限,清空必可容;条目维度由 MAX_IMAGES 收口——小 payload
    /// 洪流只涨条目不涨字节,字节预算对其失明)。
    fn evict_for(&mut self, new_bytes: usize) {
        while self.total_bytes + new_bytes > MAX_STORE_BYTES || self.images.len() >= MAX_IMAGES {
            let victim = self
                .images
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(&id, _)| id);
            match victim {
                Some(id) => self.remove_image(id),
                None => break,
            }
        }
    }

    /// 删除图像及其放置(字节账目同步)。
    fn remove_image(&mut self, id: u32) {
        if let Some(e) = self.images.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(e.image.byte_len());
            self.placements.retain(|p| p.image_id != id);
            self.generation += 1;
        }
    }

    /// 放置(a=T/a=p/Sixel 共用):同 placement_id 更新,匿名则新分配。
    fn place(&mut self, image_id: u32, cmd: &KittyCommand, ctx: &GraphicsContext) {
        let Some(entry) = self.images.get(&image_id) else {
            return;
        };
        let (pw, ph) = (entry.image.width, entry.image.height);
        let (cols, rows) =
            compute_placement_size(cmd.cols, cmd.rows, pw, ph, ctx.cell_width, ctx.cell_height);
        // 放置唯一性 = (image_id, placement_id) 二元组(kitty 只在目标图
        // 自己的 refs 内找 placement_id):跨图同号不劫持,各自共存
        if cmd.placement_id > 0
            && let Some(p) = self
                .placements
                .iter_mut()
                .find(|p| p.image_id == image_id && p.placement_id == cmd.placement_id)
        {
            p.col = ctx.cursor_col;
            p.row = ctx.cursor_row;
            p.epoch = ctx.epoch;
            p.alt_screen = ctx.alt_screen;
            p.cols = cols;
            p.rows = rows;
            p.z_index = cmd.z_index;
            self.tick += 1;
            if let Some(e) = self.images.get_mut(&image_id) {
                e.last_used = self.tick;
            }
            self.generation += 1;
            return;
        }
        let placement_id = if cmd.placement_id > 0 {
            cmd.placement_id
        } else {
            let pid = self.next_placement_id;
            self.next_placement_id = self.next_placement_id.wrapping_add(1).max(1);
            pid
        };
        self.tick += 1;
        if let Some(e) = self.images.get_mut(&image_id) {
            e.last_used = self.tick;
        }
        self.placements.push(ImagePlacement {
            image_id,
            placement_id,
            col: ctx.cursor_col,
            row: ctx.cursor_row,
            epoch: ctx.epoch,
            alt_screen: ctx.alt_screen,
            cols,
            rows,
            z_index: cmd.z_index,
        });
        while self.placements.len() > MAX_PLACEMENTS {
            self.placements.remove(0);
        }
        self.generation += 1;
    }

    /// a=p:显示已有图像(i 必填);不存在 → ENOENT。
    fn apply_put(&mut self, cmd: &KittyCommand, ctx: &GraphicsContext) -> Option<String> {
        if cmd.image_id == 0 {
            return self.reply_err(cmd.quiet, 0, "EINVAL", "a=p requires i=<id>");
        }
        if self.images.contains_key(&cmd.image_id) {
            self.place(cmd.image_id, cmd, ctx);
            self.reply_ok(cmd.quiet, cmd.image_id)
        } else {
            self.reply_err(cmd.quiet, cmd.image_id, "ENOENT", "image not found")
        }
    }

    /// a=d:删除选择器。任何 delete 都先中止未决多块拼装(kitty
    /// handle_delete_command 首行同款;规范:partial upload must be aborted)。
    fn apply_delete(&mut self, cmd: &KittyCommand, ctx: &GraphicsContext) {
        self.pending_kitty = None;
        match cmd.delete {
            Some(DeleteSelector::VisiblePlacements) => {
                let before = self.placements.len();
                self.placements.retain(|p| p.alt_screen != ctx.alt_screen);
                if self.placements.len() != before {
                    self.generation += 1;
                }
            }
            Some(DeleteSelector::All) => {
                if !self.images.is_empty() || !self.placements.is_empty() {
                    self.images.clear();
                    self.placements.clear();
                    self.total_bytes = 0;
                    self.generation += 1;
                }
            }
            Some(DeleteSelector::ById { free }) => {
                if cmd.placement_id > 0 {
                    self.placements.retain(|p| {
                        !(p.image_id == cmd.image_id && p.placement_id == cmd.placement_id)
                    });
                } else {
                    self.placements.retain(|p| p.image_id != cmd.image_id);
                }
                if free {
                    self.remove_image(cmd.image_id);
                } else {
                    self.generation += 1;
                }
            }
            Some(DeleteSelector::Cursor) => {
                let before = self.placements.len();
                self.placements.retain(|p| {
                    let row = placement_row_now(p, ctx.epoch);
                    !(ctx.cursor_col >= p.col
                        && ctx.cursor_col < p.col + p.cols
                        && ctx.cursor_row >= row
                        && ctx.cursor_row < row + p.rows as i32)
                });
                if self.placements.len() != before {
                    self.generation += 1;
                }
            }
            None => {}
        }
    }

    /// Sixel:解码 → 自动 id 入库 → 锚定光标放置。空/超限数据静默忽略。
    fn apply_sixel(&mut self, p2: u8, data: &[u8], ctx: &GraphicsContext) {
        let Some((w, h, rgba)) = decode_sixel(data, p2) else {
            return;
        };
        let cmd = KittyCommand {
            action: KittyAction::TransmitDisplay,
            format: 32,
            width: Some(w),
            height: Some(h),
            image_id: 0,
            placement_id: 0,
            cols: None,
            rows: None,
            more: false,
            quiet: 1, // Sixel 无应答通道
            z_index: 0,
            delete: None,
            medium: b'd',
            payload: Vec::new(),
        };
        let Ok(id) = self.store_image(&cmd, rgba) else {
            return;
        };
        self.place(id, &cmd, ctx);
    }

    /// 清屏辅助(备用屏切换/复位时调用方可选触发)。
    pub fn clear_screen(&mut self, alt_screen: bool) {
        let before = self.placements.len();
        self.placements.retain(|p| p.alt_screen != alt_screen);
        if self.placements.len() != before {
            self.generation += 1;
        }
    }

    /// 主屏放置滚出 scrollback 上限后丢弃(与 `shell_marks` 同一淘汰语义)。
    pub fn prune_scrolled_out(&mut self, now_epoch: i64, history_size: usize) {
        let floor = -(history_size as i64);
        let before = self.placements.len();
        self.placements.retain(|p| {
            p.alt_screen || i64::from(placement_row_now(p, now_epoch)) + p.rows as i64 > floor
        });
        if self.placements.len() != before {
            self.generation += 1;
        }
    }

    /// 当前可见放置(`Surface::visible_images` 组装参数)。
    /// 行坐标 = epoch 换算 + display_offset;只留与视口相交者。
    pub fn visible(
        &self,
        now_epoch: i64,
        display_offset: i64,
        screen_lines: i64,
        alt_screen: bool,
    ) -> Vec<VisibleImage> {
        let mut out = Vec::new();
        for p in &self.placements {
            if p.alt_screen != alt_screen {
                continue;
            }
            let row = i64::from(placement_row_now(p, now_epoch)) + display_offset;
            if row + p.rows as i64 <= 0 || row >= screen_lines {
                continue;
            }
            let Some(entry) = self.images.get(&p.image_id) else {
                continue;
            };
            out.push(VisibleImage {
                image_id: p.image_id,
                placement_id: p.placement_id,
                col: p.col,
                row: row as i32,
                cols: p.cols,
                rows: p.rows,
                pixel_width: entry.image.width,
                pixel_height: entry.image.height,
                z_index: p.z_index,
            });
        }
        out
    }
}

/// 放置的当前行(epoch 换算;备用屏不换算——其内容不进 scrollback,
/// 主屏滚动不改变其锚定内容)。
fn placement_row_now(p: &ImagePlacement, now_epoch: i64) -> i32 {
    if p.alt_screen {
        p.row
    } else {
        (i64::from(p.row) - (now_epoch - p.epoch)) as i32
    }
}

/// 放置尺寸:`c`/`r` 给全用之;缺一侧按纵横比补;全缺按像素/格换算。
/// 格尺寸取 max(1)(Surface 未设 metrics 时默认 8×16)。
fn compute_placement_size(
    cols: Option<usize>,
    rows: Option<usize>,
    pw: u32,
    ph: u32,
    cell_w: u32,
    cell_h: u32,
) -> (usize, usize) {
    let cw = u64::from(cell_w.max(1));
    let ch = u64::from(cell_h.max(1));
    let (pw, ph) = (u64::from(pw.max(1)), u64::from(ph.max(1)));
    match (cols, rows) {
        (Some(c), Some(r)) => (c.max(1), r.max(1)),
        (Some(c), None) => {
            let c = u64::try_from(c.max(1)).unwrap_or(1);
            let r = (c * ph).div_ceil(pw).max(1);
            (c as usize, r as usize)
        }
        (None, Some(r)) => {
            let r = u64::try_from(r.max(1)).unwrap_or(1);
            let c = (r * pw).div_ceil(ph).max(1);
            (c as usize, r as usize)
        }
        (None, None) => (
            pw.div_ceil(cw).max(1) as usize,
            ph.div_ceil(ch).max(1) as usize,
        ),
    }
}

// ---- 单元测试 ----

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_at(col: usize, row: i32) -> GraphicsContext {
        GraphicsContext {
            cursor_col: col,
            cursor_row: row,
            alt_screen: false,
            epoch: 0,
            cell_width: 8,
            cell_height: 16,
        }
    }

    /// 扫描 + 应用全流程(固定光标 (0,0));返回回复串。
    fn run(store: &mut GraphicsStore, scanner: &mut GraphicsScanner, bytes: &[u8]) -> Vec<String> {
        let events = scanner.scan(bytes);
        let ctx = ctx_at(0, 0);
        events
            .events
            .iter()
            .filter_map(|le| store.apply(&le.event, &ctx))
            .collect()
    }

    fn kitty_seq(ctrl: &str, payload: &[u8]) -> Vec<u8> {
        let mut v = format!("\x1b_G{ctrl}").into_bytes();
        if !payload.is_empty() {
            v.push(b';');
            v.extend_from_slice(payload);
        }
        v.extend_from_slice(b"\x1b\\");
        v
    }

    fn encode_b64(bytes: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .encode(bytes)
            .into_bytes()
    }

    // ---- 扫描器:形态与偏移 ----

    #[test]
    fn scanner_offset_points_past_st_and_interleaves_text() {
        let mut s = GraphicsScanner::new();
        let input = b"hi\x1b_Ga=T;AAAA\x1b\\tail\x1b_Ga=q\x1b\\end";
        let ev = s.scan(input);
        assert_eq!(ev.events.len(), 2);
        // 首序列 2+13 字节(ESC _ G a=T;AAAA ESC \),排他终点 15
        assert_eq!(ev.events[0].offset, 15);
        assert_eq!(&input[..15], b"hi\x1b_Ga=T;AAAA\x1b\\");
        // 次序列 = 15 + "tail"(4) + ESC _ G a=q ESC \(8)→ 27
        assert_eq!(ev.events[1].offset, 27);
        assert_eq!(&input[..27], b"hi\x1b_Ga=T;AAAA\x1b\\tail\x1b_Ga=q\x1b\\");
    }

    #[test]
    fn scanner_st_bel_c1_and_can_abort_forms() {
        let mut s = GraphicsScanner::new();
        // C1 ST(0x9C)同效
        let ev = s.scan(b"\x1b_Ga=q\x9c");
        assert_eq!(ev.events.len(), 1);
        assert_eq!(ev.events[0].offset, 7);
        // CAN(0x18)作废:不产事件,后续序列正常
        let mut s = GraphicsScanner::new();
        let ev = s.scan(b"\x1b_Ga=T;AAAA\x18\x1b_Ga=q\x1b\\");
        assert_eq!(ev.events.len(), 1);
        assert!(matches!(ev.events[0].event, GraphicsEvent::Kitty(_)));
    }

    #[test]
    fn scanner_ignores_non_kitty_apc_and_non_sixel_dcs() {
        let mut s = GraphicsScanner::new();
        // 非 Kitty APC(ESC _ 非 G)
        assert_eq!(s.scan(b"\x1b_Xsome\x1b\\").events.len(), 0);
        // 非 Sixel DCS(XTGETTCAP:`ESC P + q ...`)
        assert_eq!(s.scan(b"\x1bP+q544e\x1b\\").events.len(), 0);
        // 空参/多参 Sixel 都认
        let ev = s.scan(b"\x1bPq~\x1b\\");
        assert!(matches!(
            ev.events[0].event,
            GraphicsEvent::Sixel { p2: 0, .. }
        ));
        let ev = s.scan(b"\x1bP0;1;0q~\x1b\\");
        assert!(matches!(
            ev.events[0].event,
            GraphicsEvent::Sixel { p2: 1, .. }
        ));
        // CSI/OSC/SS3 不误触
        assert_eq!(s.scan(b"\x1b[32m\x1b]0;t\x07\x1bOAtext").events.len(), 0);
    }

    /// 1 字节切分不变性:同流整块 vs 逐字节,事件**序列**(略偏移)一致。
    #[test]
    fn scanner_chunk_split_invariance_bytewise() {
        let input = b"txt\x1b_Gf=32,s=1,v=1,a=T;AAAA\x1b\\\x1bPq#1;2;100;0;0~\x1b\\\x1b_Xskip\x1b\\\x1b_Ga=q\x07";
        let whole = GraphicsScanner::new().scan(input);
        let mut p = GraphicsScanner::new();
        let mut bytewise = Vec::new();
        for b in input.iter() {
            bytewise.extend(p.scan(&[*b]).events);
        }
        let strip =
            |e: Vec<LocatedGraphicsEvent>| e.into_iter().map(|le| le.event).collect::<Vec<_>>();
        assert_eq!(strip(whole.events), strip(bytewise));
    }

    // ---- Kitty 传输 ----

    #[test]
    fn kitty_transmit_display_rgba8_pixels_and_placement() {
        // 2×2 RGBA:红/绿/蓝半透明/黄
        let px: Vec<u8> = vec![
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 128, //
            255, 255, 0, 255,
        ];
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=2,v=2", &encode_b64(&px)),
        );
        assert!(
            replies.is_empty(),
            "i=0 自动 id 的成功不回 OK(仅错误/查询回)"
        );
        let id = store.visible(0, 0, 24, false)[0].image_id;
        let img = store.image(id).expect("图像已入库");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(img.payload, ImagePayload::Rgba8(px));
        // 放置:锚定光标 (0,0);2×2px + 8×16 格 → 1×1 格
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 1);
        assert_eq!((vis[0].col, vis[0].row), (0, 0));
        assert_eq!((vis[0].cols, vis[0].rows), (1, 1));
        assert_eq!((vis[0].pixel_width, vis[0].pixel_height), (2, 2));
        assert_eq!(vis[0].z_index, 0);
    }

    #[test]
    fn kitty_rgb24_expands_to_opaque_rgba() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=24,s=2,v=1", &encode_b64(&[10, 20, 30, 40, 50, 60])),
        );
        let id = store.visible(0, 0, 24, false)[0].image_id;
        let img = store.image(id).unwrap();
        assert_eq!(
            img.payload,
            ImagePayload::Rgba8(vec![10, 20, 30, 255, 40, 50, 60, 255])
        );
    }

    /// 最小合法 PNG 头(签名 + 长度 + IHDR + 宽高;后续 chunk 本层不解析)。
    fn fake_png(w: u32, h: u32) -> Vec<u8> {
        let mut v = PNG_SIG.to_vec();
        v.extend_from_slice(&[0, 0, 0, 13]);
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v
    }

    #[test]
    fn kitty_png_stored_raw_with_ihdr_dims() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let png = fake_png(16, 9);
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=100,i=42", &encode_b64(&png)),
        );
        let img = store.image(42).unwrap();
        assert_eq!((img.width, img.height), (16, 9));
        assert_eq!(img.payload, ImagePayload::Png(png));
    }

    #[test]
    fn kitty_invalid_png_rejects_with_einval() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let bad = b"not a png at all........".to_vec();
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=100,i=42", &encode_b64(&bad)),
        );
        assert_eq!(
            replies,
            vec!["\x1b_Gi=42;EINVAL:invalid PNG\x1b\\".to_string()]
        );
        assert!(store.image(42).is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn kitty_oversized_dimensions_rejected() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // s=5000 超 MAX_IMAGE_DIM:EINVAL
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=24,i=9,s=5000,v=1", &encode_b64(&[0; 3])),
        );
        assert_eq!(replies.len(), 1);
        assert!(replies[0].contains("EINVAL"));
        // f=24 缺 s/v:EINVAL
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=24,i=9", &encode_b64(&[0; 3])),
        );
        assert!(replies[0].contains("EINVAL"));
        // 尺寸不符:EINVAL
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,i=9,s=2,v=2", &encode_b64(&[0; 15])),
        );
        assert!(replies[0].contains("EINVAL"));
        // 不支持的格式 f=13
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=13,i=9", &encode_b64(&[0; 3])),
        );
        assert!(replies[0].contains("EINVAL"));
        // 文件介质拒绝
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,t=f,i=9", &encode_b64(&[0; 3])),
        );
        assert!(replies[0].contains("EINVAL"));
    }

    #[test]
    fn kitty_multichunk_unaligned_base64_assembles() {
        // 12 字节负载(f=24 的 2×2)→ base64 16 字符;按 3/4/5/4 切(非 4 倍边界)
        let px: Vec<u8> = (0..12u8).collect();
        let b64 = encode_b64(&px);
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let mut consumed = 0usize;
        let parts = [3usize, 4, 5, 4];
        for (idx, len) in parts.iter().enumerate() {
            let last = idx == parts.len() - 1;
            let seg = &b64[consumed..consumed + len];
            consumed += len;
            let ctrl = if idx == 0 {
                "a=T,f=24,s=2,v=2,m=1,i=77"
            } else if last {
                "m=0"
            } else {
                "m=1"
            };
            let bytes = kitty_seq(ctrl, seg);
            let replies = run(&mut store, &mut scanner, &bytes);
            if last {
                assert_eq!(
                    replies,
                    vec!["\x1b_Gi=77;OK\x1b\\".to_string()],
                    "终块带 i 应答"
                );
            } else {
                assert!(replies.is_empty(), "续块不应答");
            }
        }
        let img = store.image(77).unwrap();
        assert_eq!(
            img.payload,
            ImagePayload::Rgba8(vec![
                0, 1, 2, 255, //
                3, 4, 5, 255, //
                6, 7, 8, 255, //
                9, 10, 11, 255,
            ])
        );
    }

    /// 多块传输的 1 字节切分不变性(块边界非 4 倍数时跨块残量正确)。
    #[test]
    fn kitty_multichunk_bytewise_invariance() {
        let px: Vec<u8> = (0..24u8).collect(); // 3×2 RGBA
        let b64 = encode_b64(&px);
        let stream = [
            kitty_seq("a=T,f=32,s=3,v=2,m=1,i=5", &b64[..7]),
            kitty_seq("m=1", &b64[7..15]),
            kitty_seq("m=0", &b64[15..]),
        ]
        .concat();
        let whole = {
            let mut store = GraphicsStore::new();
            let mut scanner = GraphicsScanner::new();
            run(&mut store, &mut scanner, &stream);
            store
        };
        let bytewise = {
            let mut store = GraphicsStore::new();
            let mut scanner = GraphicsScanner::new();
            for b in stream.iter() {
                run(&mut store, &mut scanner, &[*b]);
            }
            store
        };
        let a = whole.image(5).cloned();
        let b = bytewise.image(5).cloned();
        assert_eq!(a, b, "逐字节与整块的图像一致");
        assert_eq!(
            whole.visible(0, 0, 24, false),
            bytewise.visible(0, 0, 24, false)
        );
    }

    // ---- 查询与静默 ----

    #[test]
    fn kitty_query_replies_and_quiet_suppression() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // a=q,i=31:带 id OK
        assert_eq!(
            run(
                &mut store,
                &mut scanner,
                &kitty_seq("a=q,i=31,s=1,v=1,f=24", b"AAAA")
            ),
            vec!["\x1b_Gi=31;OK\x1b\\".to_string()]
        );
        // a=q,i=0:能力探测裸 `;OK`
        assert_eq!(
            run(&mut store, &mut scanner, &kitty_seq("a=q", b"")),
            vec!["\x1b_G;OK\x1b\\".to_string()]
        );
        // q=1:抑制 OK
        assert!(run(&mut store, &mut scanner, &kitty_seq("a=q,q=1", b"")).is_empty());
        // q=2:连错误也抑制
        assert!(
            run(
                &mut store,
                &mut scanner,
                &kitty_seq("a=T,f=100,i=3,q=2", &encode_b64(b"xxxx"))
            )
            .is_empty()
        );
        // q=1 错误仍回(只抑制 OK)
        let r = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=100,i=3,q=1", &encode_b64(b"xxxx")),
        );
        assert_eq!(r.len(), 1);
        assert!(r[0].contains("EINVAL"));
    }

    // ---- 放置与删除 ----

    #[test]
    fn kitty_put_missing_image_replies_enoent() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let r = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=p,i=404,c=2,r=2", b""),
        );
        assert_eq!(
            r,
            vec!["\x1b_Gi=404;ENOENT:image not found\x1b\\".to_string()]
        );
    }

    #[test]
    fn kitty_delete_selectors() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=7", &px),
        );
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=8", &px),
        );
        assert_eq!(store.visible(0, 0, 24, false).len(), 2);
        // d=i,i=7:只删 7 的放置(数据保留)
        run(&mut store, &mut scanner, &kitty_seq("a=d,d=i,i=7", b""));
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].image_id, 8);
        assert!(store.image(7).is_some(), "小写 d=i 不释放数据");
        // a=p 复活 7 的放置
        run(&mut store, &mut scanner, &kitty_seq("a=p,i=7", b""));
        assert_eq!(store.visible(0, 0, 24, false).len(), 2);
        // d=a:清全部可见放置(数据保留)
        run(&mut store, &mut scanner, &kitty_seq("a=d,d=a", b""));
        assert_eq!(store.visible(0, 0, 24, false).len(), 0);
        assert!(store.image(7).is_some() && store.image(8).is_some());
        // d=A:连数据一起释放
        run(&mut store, &mut scanner, &kitty_seq("a=p,i=7", b""));
        run(&mut store, &mut scanner, &kitty_seq("a=d,d=A", b""));
        assert!(store.is_empty());
        // d=I,i=8:释放指定图
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=8", &px),
        );
        run(&mut store, &mut scanner, &kitty_seq("a=d,d=I,i=8", b""));
        assert!(store.image(8).is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn kitty_delete_cursor_intersect() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        // 放在光标 (5,5):1×1 格
        let events = scanner.scan(&kitty_seq("a=T,f=32,s=1,v=1,i=7", &px));
        let ctx = ctx_at(5, 5);
        for le in &events.events {
            store.apply(&le.event, &ctx);
        }
        assert_eq!(store.visible(0, 0, 24, false).len(), 1);
        // 光标不相交 (0,0):不删
        let events = scanner.scan(b"\x1b_Ga=d,d=c\x1b\\");
        let ctx = ctx_at(0, 0);
        for le in &events.events {
            store.apply(&le.event, &ctx);
        }
        assert_eq!(store.visible(0, 0, 24, false).len(), 1);
        // 相交 (5,5):删
        let events = scanner.scan(b"\x1b_Ga=d,d=c\x1b\\");
        let ctx = ctx_at(5, 5);
        for le in &events.events {
            store.apply(&le.event, &ctx);
        }
        assert_eq!(store.visible(0, 0, 24, false).len(), 0);
    }

    #[test]
    fn kitty_placement_size_aspect_and_zindex() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // 16×16px,格 8×16:全缺 → 2×1 格;z=-3 透传
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=16,v=16,i=1,z=-3", &encode_b64(&[7u8; 1024])),
        );
        // 16×32px,只给 c=2:r = ceil(2*32/16) = 4
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=16,v=32,i=2,c=2", &encode_b64(&[7u8; 2048])),
        );
        // 32×16px,只给 r=2:c = ceil(2*32/16) = 4
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=32,v=16,i=3,r=2", &encode_b64(&[7u8; 2048])),
        );
        let vis = store.visible(0, 0, 24, false);
        let find = |id: u32| vis.iter().find(|v| v.image_id == id).cloned().unwrap();
        let v1 = find(1);
        assert_eq!((v1.cols, v1.rows), (2, 1));
        assert_eq!(v1.z_index, -3);
        assert_eq!((find(2).cols, find(2).rows), (2, 4));
        assert_eq!((find(3).cols, find(3).rows), (4, 2));
    }

    #[test]
    fn kitty_transmit_only_does_not_place() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=t,f=32,s=1,v=1,i=7", &encode_b64(&[1u8; 4])),
        );
        assert_eq!(
            replies,
            vec!["\x1b_Gi=7;OK\x1b\\".to_string()],
            "显式 i 的成功回 OK"
        );
        assert!(store.image(7).is_some());
        assert_eq!(store.visible(0, 0, 24, false).len(), 0);
    }

    /// F2-02:缺省(无 `a`)与未知动作字母按规范缺省 `t` 处理——只入库
    /// 不上屏(kitty 上游仅显式 `T` 才放置)。
    #[test]
    fn kitty_default_and_unknown_action_transmit_only() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // 无 a:规范缺省 t
        let replies = run(
            &mut store,
            &mut scanner,
            &kitty_seq("f=32,s=1,v=1,i=11", &encode_b64(&[1u8; 4])),
        );
        assert_eq!(replies, vec!["\x1b_Gi=11;OK\x1b\\".to_string()]);
        assert!(store.image(11).is_some());
        assert_eq!(
            store.visible(0, 0, 24, false).len(),
            0,
            "缺省动作不得放置上屏"
        );
        // 未知动作字母 a=x:同按仅传输
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=x,f=32,s=1,v=1,i=12", &encode_b64(&[1u8; 4])),
        );
        assert!(store.image(12).is_some());
        assert_eq!(store.visible(0, 0, 24, false).len(), 0);
    }

    /// F2-03:放置唯一性 = (image_id, placement_id) 二元组——跨图同号
    /// 不劫持既有放置,同图同号才更新(kitty 只在目标图自己的 refs 内找)。
    #[test]
    fn kitty_placement_update_scoped_to_image_pair() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=1,p=5", &px),
        );
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=t,f=32,s=2,v=2,i=2", &encode_b64(&[2u8; 16])),
        );
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].image_id, 1);
        // 跨图同号 a=p:图 2 新建同号放置,图 1 的放置原样共存
        run(&mut store, &mut scanner, &kitty_seq("a=p,i=2,p=5,c=3", b""));
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 2, "(图,放置) 二元组共存");
        let p1 = vis.iter().find(|v| v.image_id == 1).unwrap();
        let p2 = vis.iter().find(|v| v.image_id == 2).unwrap();
        assert_eq!(p1.placement_id, 5);
        assert_eq!(p2.placement_id, 5);
        assert_eq!((p2.cols, p2.rows), (3, 3), "按图 2 自身像素补纵横比");
        // 同图同号 a=p:更新既有放置
        run(&mut store, &mut scanner, &kitty_seq("a=p,i=2,p=5,c=1", b""));
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 2, "更新不新增条目");
        let p2 = vis.iter().find(|v| v.image_id == 2).unwrap();
        assert_eq!(p2.cols, 1);
    }

    /// F2-04:delete 无条件中止未决多块拼装(规范/kitty 首行同款)——
    /// 已删除的图像不得随后续块到达而复活。
    #[test]
    fn kitty_delete_aborts_pending_multichunk() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let b64 = encode_b64(&(0..12u8).collect::<Vec<_>>());
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=24,s=2,v=2,m=1,i=9", &b64[..8]),
        );
        run(&mut store, &mut scanner, &kitty_seq("a=d,d=A", b""));
        assert!(store.is_empty(), "d=A 连未决拼装一并中止");
        run(&mut store, &mut scanner, &kitty_seq("m=0", &b64[8..]));
        assert!(store.image(9).is_none(), "已删除图像不得随终块入库");
        assert!(store.visible(0, 0, 24, false).is_empty());
    }

    /// F2-09:未决期间终块仅 q 可覆盖模板(kitty INIT_CHUNKED_LOAD 语义);
    /// 交错续块的 i 忽略、payload 并入首块流。终块换 i 不再劫持既有图像
    /// 或清除其放置。
    #[test]
    fn kitty_multichunk_pending_ignores_identity_keys() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        // 既有图 7 带显式放置(劫持回归的哨兵)
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=7,p=2", &px),
        );
        let b64 = encode_b64(&(0..12u8).collect::<Vec<_>>());
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=24,s=2,v=2,m=1,i=5", &b64[..5]),
        );
        // 交错流:i=9 被忽略,payload 并入图 5 的流
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,i=9,m=1", &b64[5..10]),
        );
        // 终块换 i/p/z/c:一律忽略,仍以首块模板入库
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("i=7,p=3,z=9,c=8,m=0", &b64[10..]),
        );
        let img = store.image(5).expect("图 5 按首块模板入库");
        assert_eq!(
            img.payload,
            ImagePayload::Rgba8(vec![
                0, 1, 2, 255, //
                3, 4, 5, 255, //
                6, 7, 8, 255, //
                9, 10, 11, 255,
            ])
        );
        assert!(store.image(9).is_none(), "交错 id 不入库");
        assert!(store.image(7).is_some(), "既有图 7 不被终块 i=7 劫持覆盖");
        let vis = store.visible(0, 0, 24, false);
        let p7 = vis.iter().find(|v| v.image_id == 7).expect("图 7 放置仍在");
        assert_eq!(p7.placement_id, 2, "终块 p=3 不得清除既有放置");
        let p5 = vis
            .iter()
            .find(|v| v.image_id == 5)
            .expect("模板 a=T 放置图 5");
        assert_eq!(
            (p5.cols, p5.rows),
            (1, 1),
            "终块 c=8 不覆盖模板尺寸(2×2px → 1×1 格)"
        );
        assert_eq!(p5.z_index, 0, "终块 z=9 不覆盖模板");
    }

    /// F2-01:小 payload 洪流(6 字节 Sixel 流每条 ~24B)受条目数上限
    /// 收口——字节预算对条目维度失明,全表 LRU 扫描规模随之钉死。
    #[test]
    fn safety_image_count_capped_on_small_payload_flood() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        for _ in 0..(MAX_IMAGES + 100) {
            run(&mut store, &mut scanner, &sixel_seq("", "~"));
        }
        assert!(
            store.images.len() <= MAX_IMAGES,
            "条目数不得超过 MAX_IMAGES"
        );
        assert!(store.total_bytes <= MAX_STORE_BYTES);
        assert!(!store.images.is_empty(), "淘汰逐出最旧,新图仍可入库");
        assert!(store.visible(0, 0, 24, false).len() <= MAX_PLACEMENTS);
    }

    /// F2-07:负 z 分层契约数据(core 侧)——`under_text()` 标记随
    /// visible() 正确透传,渲染侧(app/render.rs,F11 协同)据此分两趟。
    #[test]
    fn visible_under_text_flag_follows_z_index() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=1,z=-1", &encode_b64(&[1u8; 4])),
        );
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=2,z=2", &encode_b64(&[1u8; 4])),
        );
        let vis = store.visible(0, 0, 24, false);
        assert_eq!(vis.len(), 2);
        let neg = vis.iter().find(|v| v.image_id == 1).unwrap();
        let pos = vis.iter().find(|v| v.image_id == 2).unwrap();
        assert!(neg.under_text(), "z=-1 → 文本之下");
        assert!(!pos.under_text(), "z=2 → 单元格之上");
    }

    // ---- Sixel 解码 ----

    fn sixel_seq(p2_header: &str, data: &str) -> Vec<u8> {
        format!("\x1bP{p2_header}q{data}\x1b\\").into_bytes()
    }

    fn sixel_pixels(store: &GraphicsStore) -> Option<(u32, u32, Vec<u8>)> {
        let id = store.visible(0, 0, 24, false).first()?.image_id;
        let img = store.image(id)?;
        match &img.payload {
            ImagePayload::Rgba8(p) => Some((img.width, img.height, p.clone())),
            _ => None,
        }
    }

    #[test]
    fn sixel_rgb_register_rle_cr_and_nl() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // 红(100% RGB)!5 列 RLE → 5×6;`$` 回 CR、`-` 换带,`@` 画 (0,6)。
        // 高度按 6px 带粒度:两个带 → 12 行。
        run(
            &mut store,
            &mut scanner,
            &sixel_seq("", "#1;2;100;0;0!5~$-@"),
        );
        let (w, h, px) = sixel_pixels(&store).expect("有效图像");
        assert_eq!((w, h), (5, 12));
        let at = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * w as usize + x) * 4;
            [px[o], px[o + 1], px[o + 2], px[o + 3]]
        };
        // 带 0(rows 0..6)5 列全红;带 1 仅 (0,6) 红
        for y in 0..6 {
            for x in 0..5 {
                assert_eq!(at(x, y), [255, 0, 0, 255], "({x},{y})");
            }
        }
        assert_eq!(at(0, 6), [255, 0, 0, 255]);
        assert_eq!(at(1, 6), [0, 0, 0, 255], "P2=0 未触像素填寄存器 0");
        assert_eq!(at(0, 11), [0, 0, 0, 255], "带粒度内的未触行同为背景");
    }

    #[test]
    fn sixel_hls_color_and_default_palette() {
        // 每形态独立 store:visible 取首张,混放会误读
        let decode = |data: &str| -> Vec<u8> {
            let mut store = GraphicsStore::new();
            let mut scanner = GraphicsScanner::new();
            run(&mut store, &mut scanner, &sixel_seq("", data));
            sixel_pixels(&store).unwrap().2
        };
        // HLS h=0 l=50 s=100 → 纯红
        assert_eq!(&decode("#5;1;0;50;100~")[..4], &[255, 0, 0, 255]);
        // HLS h=120 l=50 s=100 → 纯绿
        assert_eq!(&decode("#6;1;120;50;100~")[..4], &[0, 255, 0, 255]);
        // 默认调色板寄存器 3 = (0,170,170)
        assert_eq!(&decode("#3~")[..4], &[0, 170, 170, 255]);
    }

    #[test]
    fn sixel_p2_1_transparency() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        // P2=1(`ESC P ;1 q`):@ = 仅 bit0 → 行 0 画,行 1..5 未触保持透明
        run(&mut store, &mut scanner, &sixel_seq(";1", "#1;2;100;0;0@"));
        let (w, h, px) = sixel_pixels(&store).unwrap();
        assert_eq!((w, h), (1, 6));
        assert_eq!(&px[0..4], &[255, 0, 0, 255]);
        assert_eq!(&px[4..8], &[0, 0, 0, 0], "P2=1 未触像素透明");
    }

    #[test]
    fn sixel_raster_attributes_hint() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        run(&mut store, &mut scanner, &sixel_seq("", "\"1;1;100;50#1~"));
        let (w, h, _) = sixel_pixels(&store).unwrap();
        assert_eq!((w, h), (1, 6), "光栅属性只是提示;最终尺寸取已写 extents");
    }

    #[test]
    fn sixel_bytewise_invariance() {
        let stream = sixel_seq(";1", "#1;2;100;0;0!7~$-#2;1;240;50;100?@\"1;1;9;9-@");
        let whole = {
            let mut store = GraphicsStore::new();
            let mut scanner = GraphicsScanner::new();
            run(&mut store, &mut scanner, &stream);
            sixel_pixels(&store)
        };
        let bytewise = {
            let mut store = GraphicsStore::new();
            let mut scanner = GraphicsScanner::new();
            for b in stream.iter() {
                run(&mut store, &mut scanner, &[*b]);
            }
            sixel_pixels(&store)
        };
        assert_eq!(whole, bytewise, "逐字节与整块解码一致");
    }

    // ---- 安全/OOM 护栏 ----

    #[test]
    fn safety_rle_bomb_clamped() {
        let (w, h, _) = decode_sixel(b"!999999~", 0).expect("钳制后仍完整");
        assert_eq!((w, h), (4096, 6), "重复数钳到 MAX_IMAGE_DIM");
        // 两个满宽列 → 超护栏拒绝
        assert!(decode_sixel(b"!4096~!5~", 0).is_none());
        // 带高炸弹:连续 `-` 换带
        let mut bomb = Vec::new();
        bomb.extend_from_slice(b"~");
        for _ in 0..(MAX_IMAGE_DIM / 6 + 2) {
            bomb.extend_from_slice(b"-~");
        }
        assert!(decode_sixel(&bomb, 1).is_none());
    }

    #[test]
    fn safety_oversized_kitty_dims_rejected() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let r = run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,i=1,s=4097,v=1", &encode_b64(&[0; 4])),
        );
        assert!(r[0].contains("EINVAL"));
    }

    #[test]
    fn safety_oversized_unterminated_sequences_discard() {
        // 32 MiB + 1 无终止 APC:溢出事件 + 干净丢弃;后续序列照常
        let mut scanner = GraphicsScanner::new();
        let mut head = b"\x1b_Ga=T,f=32,s=1,v=1,m=1;".to_vec();
        let over = vec![b'A'; MAX_SCANNER_BUFFER + 1];
        let mut stream = head.clone();
        stream.extend_from_slice(&over);
        stream.extend_from_slice(b"\x1b\\");
        stream.extend_from_slice(b"\x1b_Ga=q,i=9\x1b\\");
        let ev = scanner.scan(&stream);
        assert!(matches!(
            ev.events[0].event,
            GraphicsEvent::OverflowDiscarded
        ));
        assert!(matches!(ev.events[1].event, GraphicsEvent::Kitty(_)));
        assert!(ev.events[1].offset > over.len());
        // 同流对半切(超限点附近):仍是 1 溢出 + 1 kitty
        let split = head.len() + MAX_SCANNER_BUFFER / 2;
        let mut scanner2 = GraphicsScanner::new();
        let ev2a = scanner2.scan(&stream[..split]);
        let ev2b = scanner2.scan(&stream[split..]);
        assert_eq!(ev2a.events.len(), 0, "前半块尚在累积,未触限");
        assert_eq!(ev2b.events.len(), 2);
        assert!(matches!(
            ev2b.events[0].event,
            GraphicsEvent::OverflowDiscarded
        ));
        assert!(matches!(ev2b.events[1].event, GraphicsEvent::Kitty(_)));
        // DCS 同待遇
        head = b"\x1bPq".to_vec();
        let mut stream2 = head.clone();
        stream2.extend_from_slice(&over);
        stream2.extend_from_slice(b"\x1b\\x");
        let ev3 = GraphicsScanner::new().scan(&stream2);
        assert!(matches!(
            ev3.events[0].event,
            GraphicsEvent::OverflowDiscarded
        ));
        assert_eq!(ev3.events.len(), 1);
    }

    #[test]
    fn safety_lru_eviction_oldest_images_and_placements() {
        let mut store = GraphicsStore::new();
        // 三张 ~24 MiB(3000×2000×4):1+2 装得下(48 ≤ 64),3 触发淘汰 1
        let bytes = vec![9u8; 3000 * 2000 * 4];
        let cmd = |id: u32, c: usize| KittyCommand {
            action: KittyAction::Transmit,
            format: 32,
            width: Some(3000),
            height: Some(2000),
            image_id: id,
            placement_id: 0,
            cols: Some(c),
            rows: Some(1),
            more: false,
            quiet: 1,
            z_index: 0,
            delete: None,
            medium: b'd',
            payload: Vec::new(),
        };
        let ctx = ctx_at(0, 0);
        for id in [1u32, 2, 3] {
            store.store_image(&cmd(id, 1), bytes.clone()).unwrap();
            // a=t 不放置;用 a=p 放一张验证淘汰连带放置
            let put = KittyCommand {
                action: KittyAction::Put,
                ..cmd(id, 1)
            };
            store.apply(&GraphicsEvent::Kitty(put), &ctx);
        }
        assert!(store.image(1).is_none(), "最旧的 1 被 LRU 淘汰");
        assert!(store.image(2).is_some() && store.image(3).is_some());
        let vis: Vec<u32> = store
            .visible(0, 0, 24, false)
            .iter()
            .map(|v| v.image_id)
            .collect();
        assert_eq!(vis, vec![2, 3], "淘汰连带放置清理");
        assert!(store.total_bytes <= MAX_STORE_BYTES);
        // 单图超 MAX_IMAGE_BYTES:拒绝
        let huge = vec![9u8; MAX_IMAGE_BYTES + 1];
        let err = store.store_image(&cmd(4, 1), huge).unwrap_err();
        assert_eq!(err.0, "EINVAL");
    }

    #[test]
    fn placements_capped_at_256() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        run(
            &mut store,
            &mut scanner,
            &kitty_seq("a=T,f=32,s=1,v=1,i=7", &px),
        );
        let put = "\x1b_Ga=p,i=7\x1b\\";
        for _ in 0..(MAX_PLACEMENTS + 50) {
            scanner.scan(put.as_bytes());
            store.apply(
                &GraphicsEvent::Kitty(KittyCommand {
                    action: KittyAction::Put,
                    format: 32,
                    width: None,
                    height: None,
                    image_id: 7,
                    placement_id: 0,
                    cols: None,
                    rows: None,
                    more: false,
                    quiet: 2,
                    z_index: 0,
                    delete: None,
                    medium: b'd',
                    payload: Vec::new(),
                }),
                &ctx_at(0, 0),
            );
        }
        assert!(store.visible(0, 0, 24, false).len() <= MAX_PLACEMENTS);
    }

    #[test]
    fn base64_decoder_tolerates_whitespace_and_padding() {
        let mut d = Base64Decoder::new();
        let mut out = d.push(b"QUJD").unwrap();
        out.extend(d.push(b"RA==\n").unwrap());
        out.extend(d.finish().unwrap());
        assert_eq!(out, b"ABCD");
        // 跨块非对齐 + 无 padding
        let mut d = Base64Decoder::new();
        let mut out = d.push(b"QUJ").unwrap();
        out.extend(d.push(b"DRA").unwrap());
        out.extend(d.finish().unwrap());
        assert_eq!(out, b"ABCD");
        // 非法字符
        let mut d = Base64Decoder::new();
        assert!(d.push(b"AB*G").is_none());
        // 残 1 字符收尾非法
        let mut d = Base64Decoder::new();
        assert!(d.push(b"A").is_some());
        assert!(d.finish().is_none());
    }

    #[test]
    fn prune_scrolled_out_drops_placements_past_history() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let px = encode_b64(&[1u8; 4]);
        // epoch 100 时在行 0 放置
        let events = scanner.scan(&kitty_seq("a=T,f=32,s=1,v=1,i=7", &px));
        let ctx = GraphicsContext {
            cursor_col: 0,
            cursor_row: 0,
            alt_screen: false,
            epoch: 100,
            cell_width: 8,
            cell_height: 16,
        };
        for le in &events.events {
            store.apply(&le.event, &ctx);
        }
        // 现在 epoch = 150,history = 40:行 0 - 50 = -50 < -40 → 淘汰
        store.prune_scrolled_out(150, 40);
        assert_eq!(store.placements.len(), 0);
        // epoch = 105,history = 40:行 -5 仍在 scrollback 内 → 保留
        //(视口 offset 0 下不可见是正常语义,看 placements 判定)
        let mut store2 = GraphicsStore::new();
        let mut scanner2 = GraphicsScanner::new();
        let events = scanner2.scan(&kitty_seq("a=T,f=32,s=1,v=1,i=7", &px));
        for le in &events.events {
            store2.apply(&le.event, &ctx);
        }
        store2.prune_scrolled_out(105, 40);
        assert_eq!(store2.placements.len(), 1);
        assert_eq!(
            store2.visible(105, 5, 24, false).len(),
            1,
            "offset 5 时可见"
        );
    }

    #[test]
    fn overwrite_same_image_id_keeps_total_bytes_exact_and_bumps_revision() {
        let mut store = GraphicsStore::new();
        let mut scanner = GraphicsScanner::new();
        let ctx = GraphicsContext {
            cursor_col: 0,
            cursor_row: 0,
            alt_screen: false,
            epoch: 0,
            cell_width: 8,
            cell_height: 16,
        };
        let px1 = encode_b64(&[1u8; 64]); // 4x4 RGBA8 = 64B
        let ev1 = scanner.scan(&kitty_seq("a=T,f=32,s=4,v=4,i=9", &px1));
        for le in &ev1.events {
            store.apply(&le.event, &ctx);
        }
        let rev1 = store.image(9).expect("img 9").revision;
        assert_eq!(store.total_bytes, 64);

        // Overwrite id=9 with a smaller 2x2 RGBA8 (16B): total_bytes must shrink to 16 and revision must increase.
        let px2 = encode_b64(&[2u8; 16]);
        let ev2 = scanner.scan(&kitty_seq("a=T,f=32,s=2,v=2,i=9", &px2));
        for le in &ev2.events {
            store.apply(&le.event, &ctx);
        }
        let rev2 = store.image(9).expect("img 9 replaced").revision;
        assert!(rev2 > rev1, "overwriting same id must bump revision");
        assert_eq!(
            store.total_bytes, 16,
            "overwriting same id must subtract old image byte_len"
        );
    }
}
