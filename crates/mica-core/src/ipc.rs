//! 单实例 IPC 协议(M3a → 2026-11-02 T06 重造):named pipe 上的版本化
//! JSON 帧,请求-响应一一对应。
//!
//! 帧格式:`u32 LE payload 长度 + JSON 单行`。纯逻辑零 IO——管道读写由
//! 壳层负责(app/src/ipc.rs),编解码在这里 TDD。
//!
//! T06 语义:
//! - 请求带 `id`(request_id);响应带同 `id` + `status`——客户端必须校验
//!   应答与请求对应,成功返回不再"证明命令执行"(旧客户端读到任意字节
//!   即 Ok,服务端从未写 ACK)。
//! - 响应分级:`queued`(已入队,UI 将处理)/`applied`(UI 已执行)/
//!   `error:<code>`(拒绝或失败)。`send-text` 成功只承诺字节写入 PTY,
//!   不承诺 shell 执行完毕。
//! - 帧长上限 `MAX_FRAME_BYTES`(1 MiB):长度前缀越界、非法 JSON、未知
//!   操作必须立即拒绝——解码器区分 `NeedMore / Complete / Invalid`,
//!   坏帧不得当"未到齐"无限累积。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 单帧上限(含长度前缀)。正常请求(几 KB 内的 profile 名/粘贴文本)
/// 远低于此;越界立即拒绝,坏客户端不能借半帧把服务端缓冲撑到无界。
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Snapshot budget before JSON escaping. A control character can expand to six
/// bytes in JSON; 128 KiB leaves ample room for the envelope below 1 MiB.
pub const READ_TEXT_MAX_BYTES: usize = 128 * 1024;

/// 当前线上协议版本(F4-01)。2 = id + 全部现行 op 字段契约;新客户端经
/// `IpcRequest::new` 自动携带。版本并存的判定权在服务端:显式携带且不
/// 被认识的版本在解码层即拒([`IpcError::VersionMismatch`]),不再静默
/// 忽略新语义字段造成"错路由 + 假 applied"。
pub const IPC_PROTOCOL_VERSION: u32 = 2;

/// 旧客户端(协议版本化之前)不带 `v` 字段,serde default 落到该哨兵:
/// 服务端按既有路由语义处理(pane 归属/活跃窗口)并记一条进程级日志。
pub const IPC_PROTOCOL_VERSION_LEGACY: u32 = 0;

/// 版本拒绝哨兵:反序列化器以它构造 custom serde 错误,解码层按消息前缀
/// 映射专用错误码(serde_json 保留 custom 消息原文,仅追加行列号)。
const IPC_VERSION_REJECT_REASON: &str = "unsupported ipc protocol version";

/// 旧客户端(无 `v` 字段)走 legacy 路径;进程内只记一次日志(CLI 轮询
/// 场景防刷屏),之后静默降级。
fn legacy_protocol_version_default() -> u32 {
    static LOGGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if LOGGED.set(()).is_ok() {
        eprintln!(
            "mica-core: IPC request without protocol version field (legacy client); \
             applying legacy routing semantics"
        );
    }
    IPC_PROTOCOL_VERSION_LEGACY
}

/// 显式携带的版本只认当前值;其余一律拒绝——这是"未知版本显式报错而非
/// 静默忽略"的落点(字段级 `deny_unknown` 语义,仅作用于 `v`)。
fn deserialize_protocol_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = u32::deserialize(deserializer)?;
    if raw == IPC_PROTOCOL_VERSION {
        return Ok(raw);
    }
    Err(serde::de::Error::custom(format_args!(
        "{IPC_VERSION_REJECT_REASON}: {raw} (server speaks {IPC_PROTOCOL_VERSION})"
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptState {
    Idle,
    Running,
    Unknown,
}

/// Declaration order is also the tab aggregation priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeState {
    None = 0,
    Idle = 1,
    Running = 2,
    Attention = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneBadge {
    pub state: BadgeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub sticky: bool,
}

impl PaneBadge {
    pub fn new(state: BadgeState, text: Option<String>, sticky: bool) -> Self {
        Self {
            state,
            text: text.map(|text| text.chars().take(32).collect()),
            sticky,
        }
    }
}

/// `split` 的分屏方向(线格式 snake_case:`right`/`down`)。
/// CLI 别名沿用 Windows Terminal 的分割线取向命名:`vertical` ≡ right
/// (竖分割线,新 pane 在右),`horizontal` ≡ down(横分割线,新 pane
/// 在下)——别名在 CLI 解析层归一,线上只传规范值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    Right,
    Down,
}

impl SplitDirection {
    /// CLI `--direction` 取值归一(right/down + horizontal/vertical 别名)。
    pub fn from_cli_label(label: &str) -> Option<Self> {
        match label {
            "right" | "vertical" => Some(Self::Right),
            "down" | "horizontal" => Some(Self::Down),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub window_id: u64,
    pub is_quick_terminal: bool,
    pub tab_index: usize,
    pub pane_id: u64,
    pub pid: Option<u32>,
    pub title: String,
    pub cwd: Option<String>,
    pub prompt_state: PromptState,
    pub is_active_tab: bool,
    pub is_focused_pane: bool,
    pub exited: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<PaneBadge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadTextResult {
    pub pane_id: u64,
    pub cols: usize,
    pub rows: usize,
    pub text: String,
    pub truncated: bool,
}

impl ReadTextResult {
    /// Keep the latest UTF-8 text and bound the *escaped* JSON response, not just
    /// its raw text. All metadata is fixed-size numeric/boolean data.
    pub fn into_response(mut self, id: u64) -> IpcResponse {
        if self.text.len() > READ_TEXT_MAX_BYTES {
            let mut start = self.text.len() - READ_TEXT_MAX_BYTES;
            while !self.text.is_char_boundary(start) {
                start += 1;
            }
            self.text.drain(..start);
            self.truncated = true;
        }
        let response = IpcResponse::applied_with_data(
            id,
            serde_json::to_value(self).expect("read-text fields are serializable"),
        );
        debug_assert!(encode_frame(&response).len() <= MAX_FRAME_BYTES);
        response
    }
}

/// 客户端 → 服务端。op 语义:
/// - `activate`:聚焦既有窗口(二次启动/new-tab 默认附带)
/// - `new-tab`:开新标签;profile 缺省走默认 shell;font_size 覆盖
///   启动字号(M5a/T9 每标签字号,pt;None = 跟随全局)
/// - `new-window`:既有实例起第二个窗口
/// - `split`:目标 pane(`pane_id`,缺省活跃窗口焦点 pane)旁分出
///   新 pane(direction 缺省 right);cwd/env/command 契约与 new-tab
///   一致,响应返回新 pane 的 PaneInfo
/// - `close-pane`:关闭目标 pane(`pane_id`)或整标签(`tab`)——
///   复用手动关闭管线,每个被关 pane 都发 `pane_closed`(订阅方
///   瞬间解绑);Quick Terminal 目标安全拒绝(bad_target),不误杀
///   主窗;最后一个标签关掉即窗口退出(与点 × 同语义)
/// - `set-title`:设置目标 pane 所在标签的自定义标题(`title`)或
///   清除回落 shell/OSC 标题(`title_clear`),与手动重命名同语义;
///   响应 data 回带生效标题与 tab_index
/// - `send-text`:向目标 pane 注入输入(tmux send-keys 同义)——
///   成功仅承诺字节写入 PTY
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    /// 请求标识:响应必须回带同一个 id(客户端校验对应关系)
    pub id: u64,
    /// 线上协议版本(F4-01):新客户端发 [`IPC_PROTOCOL_VERSION`];缺省
    /// (legacy 客户端)按既有路由语义处理并记日志;显式携带未知版本在
    /// 解码层即拒 [`IpcError::VersionMismatch`],不会静默错路由。
    #[serde(
        default = "legacy_protocol_version_default",
        deserialize_with = "deserialize_protocol_version"
    )]
    pub v: u32,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f32>,
    /// #44 send-text:注入的文本(CLI 侧已做转义展开)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// #44 send-text 目标:None = 活跃标签,Some(n) = 第 n 标签,
    /// Some(-1) = Quick Terminal
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_scrollback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge_state: Option<BadgeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge_sticky: Option<bool>,
    /// `split` 分屏方向;None = 默认 right
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SplitDirection>,
    /// `set-title` 要写入标签的自定义标题(与手动重命名同语义,OSC 0/2
    /// 仍可随后覆盖)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `set-title` 清除自定义标题,回落 shell/OSC 驱动标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_clear: Option<bool>,
    /// `zoom` 显式开关(#190):None = 切换,Some(true) = 最大化,Some(false) = 还原
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<bool>,
    /// `resize-pane` 移动方向(#191)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_dir: Option<crate::layout::ResizeDir>,
    /// `resize-pane` 步长(0.01..=0.5,默认 0.05)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<f32>,
    /// `resize-pane` 一键均分(#191)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equalize: Option<bool>,
    /// `swap-pane` 显式交换对端 pane id(None = 先序下一个)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_pane_id: Option<u64>,
    /// 目标窗口 id(Phase B 多窗 IPC 寻址):None = 既有路由(pane 归属 /
    /// 活跃窗口),Some(id) = 定向投递到该窗口(id 与 `mica list` 的
    /// WINDOW 列同源);窗口不存在时 bad_target
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
}

impl IpcRequest {
    pub fn new(id: u64, op: &str) -> Self {
        Self {
            id,
            v: IPC_PROTOCOL_VERSION,
            op: op.into(),
            profile: None,
            font_size: None,
            text: None,
            tab: None,
            cwd: None,
            command: None,
            env: None,
            pane_id: None,
            lines: None,
            include_scrollback: None,
            badge_state: None,
            badge_text: None,
            badge_sticky: None,
            direction: None,
            title: None,
            title_clear: None,
            zoom: None,
            resize_dir: None,
            delta: None,
            equalize: None,
            target_pane_id: None,
            window_id: None,
        }
    }

    /// 服务端已知的操作集合(未知 op 在入队前即拒绝)。
    pub fn is_known_op(op: &str) -> bool {
        matches!(
            op,
            "activate"
                | "new-tab"
                | "new-window"
                | "split"
                | "close-pane"
                | "set-title"
                | "send-text"
                | "list"
                | "focus"
                | "read-text"
                | "set-badge"
                | "zoom"
                | "resize-pane"
                | "swap-pane"
                | "break-pane"
        )
    }
}

/// 响应状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcStatus {
    /// 已入队(UI 将处理;服务端无法同步确认执行时的过渡态)
    Queued,
    /// UI 已执行(activate/new-tab/new-window/send-text 写入成功)
    Applied,
    /// 拒绝或失败,detail 携带错误码(见 IpcError)
    Error,
}

/// 错误码(error status 的 detail)。CLI 以非零退出 + 文案表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    /// 帧长超过 MAX_FRAME_BYTES
    FrameTooLarge,
    /// 长度前缀后的 JSON 不合法
    BadJson,
    /// 请求声明的协议版本服务端不支持(F4-01):未来客户端连旧服务端时
    /// 显式拒绝,而非静默按旧语义解释新字段造成错路由 + 假成功
    VersionMismatch,
    /// 未知操作
    UnknownOp,
    /// send-text 目标(tab 序号/QT)不存在
    BadTarget,
    /// profile 名不存在
    BadProfile,
    /// font_size 非有限值或超合理范围
    BadFontSize,
    /// 无存活窗口可执行(进程退出中)
    NoWindow,
    /// UI 已入队但未在期限内应答——请求**可能已执行**,勿盲目重试
    Timeout,
    /// 管道不存在(无运行实例)——唯一可安全自启的形态
    NoInstance,
    /// 管道存在但占用超预算(实例活着,勿自启)
    Busy,
    /// 打开管道被拒(权限/提升边界不匹配)
    AccessDenied,
    /// 请求已发出后连接断开——**结果未知**,勿盲目重试
    Disconnected,
    /// 会话回收通道故障态(DEGRADED),暂不能建新会话
    Degraded,
    /// shell/pty 创建失败
    SpawnFailed,
    /// pty 写入失败
    PtyWrite,
    /// 输入通道饱和(队列+暂存都满),字节被整体拒收
    InputOverflow,
    /// 其余传输层失败
    Transport,
}

impl IpcError {
    pub fn code(self) -> &'static str {
        match self {
            IpcError::FrameTooLarge => "frame_too_large",
            IpcError::BadJson => "bad_json",
            IpcError::VersionMismatch => "version_mismatch",
            IpcError::UnknownOp => "unknown_op",
            IpcError::BadTarget => "bad_target",
            IpcError::BadProfile => "bad_profile",
            IpcError::BadFontSize => "bad_font_size",
            IpcError::NoWindow => "no_window",
            IpcError::Timeout => "timeout",
            IpcError::NoInstance => "no_instance",
            IpcError::Busy => "busy",
            IpcError::AccessDenied => "access_denied",
            IpcError::Disconnected => "disconnected",
            IpcError::Degraded => "degraded",
            IpcError::SpawnFailed => "spawn_failed",
            IpcError::PtyWrite => "pty_write",
            IpcError::InputOverflow => "input_overflow",
            IpcError::Transport => "transport",
        }
    }
}

/// 服务端 → 客户端。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    /// 与请求同 id;客户端必须校验
    pub id: u64,
    /// 响应侧版本:新服务端恒带 [`IPC_PROTOCOL_VERSION`];旧服务端的响应
    /// 缺该字段,serde default 兜 0(客户端对响应不做版本拒绝——版本
    /// 判定权在服务端,客户端只汇报)。
    #[serde(default)]
    pub v: u32,
    pub status: IpcStatus,
    /// error 时为 IpcError::code;成功时无
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl IpcResponse {
    pub fn queued(id: u64) -> Self {
        Self {
            id,
            v: IPC_PROTOCOL_VERSION,
            status: IpcStatus::Queued,
            detail: None,
            data: None,
        }
    }
    pub fn applied(id: u64) -> Self {
        Self {
            id,
            status: IpcStatus::Applied,
            ..Self::queued(id)
        }
    }
    pub fn applied_with_data(id: u64, data: serde_json::Value) -> Self {
        Self {
            data: Some(data),
            ..Self::applied(id)
        }
    }
    pub fn error(id: u64, e: IpcError) -> Self {
        Self {
            id,
            status: IpcStatus::Error,
            detail: Some(e.code().into()),
            ..Self::queued(id)
        }
    }
}

/// #44 CLI 转义展开(`mica send` 默认模式,--literal 跳过):
/// 反斜杠+r/n 输出 CR(回车),反斜杠+e 输出 ESC,双反斜杠输出反斜杠;
/// 未知转义原样保留,其余 UTF-8 原样。纯函数零 IO,在此 TDD。
pub fn unescape_send(text: &str) -> Vec<u8> {
    let bs = '\\';
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != bs {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('r') | Some('n') => out.push(b'\r'),
            Some('e') => out.push(0x1B),
            Some('\\') => out.push(bs as u8),
            // 未知转义:反斜杠原样保留 + 该字符本身
            Some(other) => {
                out.push(bs as u8);
                let mut buf = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => out.push(bs as u8), // 尾随孤立反斜杠
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 帧编解码
// ---------------------------------------------------------------------------

/// 增量解码状态:半帧继续累积,坏帧立即拒绝,不与"未到齐"混淆。
#[derive(Debug, Clone, PartialEq)]
pub enum FrameDecode<T> {
    /// 不足一帧(消费 0 字节,调用方继续累积)
    NeedMore,
    /// 完整一帧(T + 消费字节数)
    Complete(T, usize),
    /// 立即拒绝(超长/坏 JSON/坏长度头):调用方应回复错误并断开本连接
    Invalid(IpcError),
}

/// 帧编码:4 字节 LE 长度 + JSON。
pub fn encode_frame<T: Serialize>(msg: &T) -> Vec<u8> {
    let json = serde_json::to_vec(msg).expect("IPC 序列化不失败(消息类型受控)");
    let len = (json.len() as u32).to_le_bytes();
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&len);
    out.extend_from_slice(&json);
    out
}

/// 帧解码(通用:请求/响应共用一个壳)。
pub fn decode_frame<T: for<'de> Deserialize<'de>>(buf: &[u8]) -> FrameDecode<T> {
    if buf.len() < 4 {
        return FrameDecode::NeedMore;
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return FrameDecode::Invalid(IpcError::FrameTooLarge);
    }
    if buf.len() < 4 + len {
        return FrameDecode::NeedMore;
    }
    match serde_json::from_slice(&buf[4..4 + len]) {
        Ok(msg) => FrameDecode::Complete(msg, 4 + len),
        Err(err) => {
            // F4-01:未知协议版本按专用错误码显式拒绝(消息由
            // deserialize_protocol_version 注入,serde_json 保留原文)。
            let code = if err.to_string().contains(IPC_VERSION_REJECT_REASON) {
                IpcError::VersionMismatch
            } else {
                IpcError::BadJson
            };
            FrameDecode::Invalid(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_response_roundtrip_with_id() {
        let mut req = IpcRequest::new(42, "new-tab");
        req.profile = Some("cmd".into());
        req.font_size = Some(18.0);
        let enc = encode_frame(&req);
        match decode_frame::<IpcRequest>(&enc) {
            FrameDecode::Complete(got, used) => {
                assert_eq!(got, req);
                assert_eq!(used, enc.len());
            }
            other => panic!("应完整解码,得 {other:?}"),
        }
        let resp = IpcResponse::error(42, IpcError::BadTarget);
        match decode_frame::<IpcResponse>(&encode_frame(&resp)) {
            FrameDecode::Complete(got, _) => {
                assert_eq!(got.id, 42, "响应必须回带请求 id");
                assert_eq!(got.status, IpcStatus::Error);
                assert_eq!(got.detail.as_deref(), Some("bad_target"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Phase B 多窗 IPC:window_id 线上兼容——显式携带时往返保留,缺失时
    /// 解码兜 None(老客户端请求不因新增字段被拒)。
    #[test]
    fn window_target_roundtrips_and_defaults_to_none() {
        let mut req = IpcRequest::new(7, "focus");
        req.window_id = Some(0x1A2B_3C4D);
        match decode_frame::<IpcRequest>(&encode_frame(&req)) {
            FrameDecode::Complete(got, _) => assert_eq!(got.window_id, Some(0x1A2B_3C4D)),
            other => panic!("{other:?}"),
        }
        let legacy = br#"{"id":1,"op":"new-tab"}"#;
        let mut framed = (legacy.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(legacy);
        match decode_frame::<IpcRequest>(&framed) {
            FrameDecode::Complete(got, _) => assert_eq!(got.window_id, None),
            other => panic!("{other:?}"),
        }
    }

    /// 老客户端兼容:缺 id 的请求不通过解码(协议版本化:新服务端拒绝
    /// 无 id 请求为 bad_json——id 缺失不是 JSON 错而是字段错,serde 会拒;
    /// 旧字段其余照常)。
    #[test]
    fn legacy_fields_still_parse_but_id_required() {
        let payload = br#"{"id":1,"op":"new-tab","profile":"cmd"}"#;
        let mut framed = (payload.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(payload);
        match decode_frame::<IpcRequest>(&framed) {
            FrameDecode::Complete(m, _) => {
                assert_eq!(m.profile.as_deref(), Some("cmd"));
                assert_eq!(m.font_size, None, "缺省字段兜 None");
            }
            other => panic!("{other:?}"),
        }
        // 无 id:拒绝(不静默给 0)
        let bad = br#"{"op":"activate"}"#;
        let mut framed = (bad.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(bad);
        assert!(matches!(
            decode_frame::<IpcRequest>(&framed),
            FrameDecode::Invalid(IpcError::BadJson)
        ));
    }

    /// F4-01 回归:线上协议版本三态——新客户端带当前 v 往返保留;旧客户端
    /// 缺 v 落 legacy 哨兵(解码不拒,服务端按既有语义路由);未来客户端
    /// 携带未知版本在解码层即拒 version_mismatch,不再静默按旧语义解释
    /// 新字段造成错路由 + 假 applied。响应侧新服务端恒带 v,旧服务端响应
    /// 缺 v 兜 0。
    #[test]
    fn protocol_version_negotiation_on_wire() {
        assert_eq!(IpcError::VersionMismatch.code(), "version_mismatch");
        // 新客户端:IpcRequest::new 携带当前版本,往返保留。
        let req = IpcRequest::new(9, "new-tab");
        assert_eq!(req.v, IPC_PROTOCOL_VERSION);
        match decode_frame::<IpcRequest>(&encode_frame(&req)) {
            FrameDecode::Complete(got, _) => assert_eq!(got.v, IPC_PROTOCOL_VERSION),
            other => panic!("{other:?}"),
        }
        // 旧客户端:无 v 字段 → legacy(解码放行,兼容路径)。
        let legacy = br#"{"id":1,"op":"new-tab"}"#;
        let mut framed = (legacy.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(legacy);
        match decode_frame::<IpcRequest>(&framed) {
            FrameDecode::Complete(got, _) => {
                assert_eq!(got.v, IPC_PROTOCOL_VERSION_LEGACY, "缺 v 落 legacy 哨兵")
            }
            other => panic!("{other:?}"),
        }
        // 未来客户端:显式未知版本 → 解码层拒绝,专用错误码。
        for raw in ["3", "0", "999"] {
            let payload = format!(r#"{{"id":1,"op":"new-tab","v":{raw}}}"#);
            let mut framed = (payload.len() as u32).to_le_bytes().to_vec();
            framed.extend_from_slice(payload.as_bytes());
            assert!(
                matches!(
                    decode_frame::<IpcRequest>(&framed),
                    FrameDecode::Invalid(IpcError::VersionMismatch)
                ),
                "v={raw} 必须显式拒绝"
            );
        }
        // 响应:新服务端构造器带当前版本。
        let resp = IpcResponse::queued(5);
        assert_eq!(resp.v, IPC_PROTOCOL_VERSION);
        match decode_frame::<IpcResponse>(&encode_frame(&resp)) {
            FrameDecode::Complete(got, _) => assert_eq!(got.v, IPC_PROTOCOL_VERSION),
            other => panic!("{other:?}"),
        }
        // 旧服务端响应缺 v:客户端解码兜 0,不做版本拒绝。
        let old = br#"{"id":5,"status":"queued"}"#;
        let mut framed = (old.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(old);
        match decode_frame::<IpcResponse>(&framed) {
            FrameDecode::Complete(got, _) => assert_eq!(got.v, IPC_PROTOCOL_VERSION_LEGACY),
            other => panic!("{other:?}"),
        }
    }

    /// 半帧:NeedMore 且消费 0(继续累积),不误判坏帧。
    #[test]
    fn partial_frame_is_need_more() {
        let full = encode_frame(&IpcRequest::new(7, "activate"));
        assert_eq!(
            decode_frame::<IpcRequest>(&full[..3]),
            FrameDecode::NeedMore
        );
        assert_eq!(
            decode_frame::<IpcRequest>(&full[..full.len() - 1]),
            FrameDecode::NeedMore
        );
    }

    /// 超长:立即 Invalid,不累积。
    #[test]
    fn overlong_frame_rejected_immediately() {
        let mut buf = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(b"{\"id\":1,\"op\":\"activate\"}");
        assert_eq!(
            decode_frame::<IpcRequest>(&buf),
            FrameDecode::Invalid(IpcError::FrameTooLarge)
        );
        // 恰好在限内(长度头本身不超):走 NeedMore(载荷未到齐)
        let mut ok = (8u32).to_le_bytes().to_vec();
        ok.extend_from_slice(b"1234"); // 只到一半
        assert!(matches!(
            decode_frame::<IpcRequest>(&ok),
            FrameDecode::NeedMore
        ));
    }

    /// 坏 JSON:立即 Invalid。
    #[test]
    fn bad_json_rejected_immediately() {
        let mut buf = (8u32).to_le_bytes().to_vec();
        buf.extend_from_slice(b"not json");
        assert!(matches!(
            decode_frame::<IpcRequest>(&buf),
            FrameDecode::Invalid(IpcError::BadJson)
        ));
    }

    /// 未知操作在入队前拒绝。
    #[test]
    fn unknown_op_is_known_set() {
        assert!(IpcRequest::is_known_op("activate"));
        assert!(IpcRequest::is_known_op("new-tab"));
        assert!(IpcRequest::is_known_op("new-window"));
        assert!(IpcRequest::is_known_op("split"));
        assert!(IpcRequest::is_known_op("close-pane"));
        assert!(IpcRequest::is_known_op("set-title"));
        assert!(IpcRequest::is_known_op("send-text"));
        assert!(!IpcRequest::is_known_op("rm-rf"));
    }

    /// split 契约:方向枚举线上只认 right/down;CLI 别名归一。
    #[test]
    fn split_direction_wire_and_cli_labels() {
        use SplitDirection::*;
        assert_eq!(SplitDirection::from_cli_label("right"), Some(Right));
        assert_eq!(SplitDirection::from_cli_label("vertical"), Some(Right));
        assert_eq!(SplitDirection::from_cli_label("down"), Some(Down));
        assert_eq!(SplitDirection::from_cli_label("horizontal"), Some(Down));
        for bad in ["sideways", "up", "left", ""] {
            assert_eq!(SplitDirection::from_cli_label(bad), None);
        }
        let mut req = IpcRequest::new(5, "split");
        req.direction = Some(Down);
        match decode_frame::<IpcRequest>(&encode_frame(&req)) {
            FrameDecode::Complete(got, _) => assert_eq!(got, req),
            other => panic!("{other:?}"),
        }
        // 坏方向值在解码层即拒(serde 枚举穷尽)
        let bad = br#"{"id":1,"op":"split","direction":"up"}"#;
        let mut framed = (bad.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(bad);
        assert!(matches!(
            decode_frame::<IpcRequest>(&framed),
            FrameDecode::Invalid(IpcError::BadJson)
        ));
    }

    /// #44:send-text 转义展开契约
    #[test]
    fn send_text_unescape() {
        let bs = '\\';
        let hi_cr = format!("hi{bs}r");
        let m = IpcRequest::new(1, "send-text");
        let _ = m;
        assert_eq!(unescape_send("a\\rb\\ec"), b"a\rb\x1bc".to_vec());
        assert_eq!(unescape_send("C:\\\\path"), b"C:\\path".to_vec());
        assert_eq!(unescape_send("w\\q"), b"w\\q".to_vec());
        assert_eq!(unescape_send("end\\"), b"end\\".to_vec());
        let mut want = "中文".as_bytes().to_vec();
        want.push(b'\r');
        assert_eq!(unescape_send("中文\\r"), want);
        assert_eq!(unescape_send(&hi_cr), b"hi\r".to_vec());
    }
}
