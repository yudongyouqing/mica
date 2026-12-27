//! Win32 剪贴板薄封装:只做 CF_UNICODETEXT 的读写。
//! 失败全部静默降级(返回 None / bool)——剪贴板被占用是常态(其他
//! 进程持有),终端不能为此弹窗或卡输入路径。

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
/// CF_UNICODETEXT(=13;Ole feature 只为这个常量不值得开)
const CF_UNICODETEXT: u32 = 13;

use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

/// 打开剪贴板(重试 3 次,其他进程常短暂持有)。
fn with_clipboard<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    unsafe {
        for _ in 0..3 {
            if OpenClipboard(None).is_ok() {
                let result = f();
                let _ = CloseClipboard();
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        None
    }
}

/// 读剪贴板文本(空剪贴板/非文本格式 → None)。
pub fn get_text() -> Option<String> {
    with_clipboard(|| unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        // F10-10:NUL 扫描以 `GlobalSize` 分配上界封顶——剪贴板是进程间
        // 信任边界,"CF_UNICODETEXT 保证 NUL 结尾"只对守规矩的写入方
        // 成立,本机任意进程可放入未按 NUL 结尾(或长度与内容不符)的块;
        // 无上界前扫会越过分配边界(越界读/把堆垃圾拼进粘贴载荷,读到
        // 未提交页即 access violation)。上界内无 NUL → 按"剪贴板不可读"
        // 返回 None。
        let max_u16 = GlobalSize(hglobal) / 2;
        let Some(len) = nul_bounded_len(ptr, max_u16) else {
            let _ = GlobalUnlock(hglobal);
            return None;
        };
        // SAFETY:len ≤ GlobalSize/2,均落在 GlobalLock 返回的分配块内
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hglobal);
        Some(text)
    })
}

/// F10-10 回归锚点:有界 NUL 扫描。`max_u16` = GlobalSize/2(分配块内
/// 最多可读的 u16 数);返回 None = 上界内无 NUL(数据不可信,拒绝读取)。
/// 抽成纯指针函数以便脱离真实剪贴板做单测。
unsafe fn nul_bounded_len(ptr: *const u16, max_u16: usize) -> Option<usize> {
    let mut len = 0usize;
    while len < max_u16 {
        // SAFETY:len < max_u16 ≤ 分配块的实际 u16 容量
        if unsafe { *ptr.add(len) } == 0 {
            return Some(len);
        }
        len += 1;
    }
    None
}

/// 写剪贴板文本。
pub fn set_text(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    with_clipboard(|| unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes).ok()?;
        let ptr = GlobalLock(handle) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(Some(handle));
            return None;
        }
        // SAFETY:handle 按 bytes 分配,wide 恰好 bytes/2 个 u16
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(handle);
        // SetClipboardData 成功后由系统接管句柄所有权;任一步失败需自释
        if EmptyClipboard().is_err()
            || SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0))).is_err()
        {
            let _ = GlobalFree(Some(handle));
            return None;
        }
        Some(())
    })
    .is_some()
}

/// F10-01:粘贴载荷消毒——剔除控制字符,阻断 bracketed paste 注入。
/// 恶意网页/文档可经 `navigator.clipboard.writeText` 把 ESC(0x1B)写进
/// 剪贴板;若不剥离,shell 在载荷内嵌的 `ESC[201~` 处提前结束粘贴保护,
/// 其后 `\r\n` 引导的命令按普通键入**立即执行**(与 Windows Terminal /
/// Alacritty 已修补的 paste-injection 同类)。保留 `\t`/`\n`/`\r`(语义
/// 空白,`\r` 交由 [`normalize_paste`] 做既有 CRLF 归一);ESC 与其余
/// C0、DEL、C1(`char::is_control` = Unicode Cc 全集,含 U+009B 单字节
/// CSI 形态)一律剔除。
///
/// pub 复用点(F10-01 旁路包裹点,均为无过滤同病):
/// - `app/quickterm.rs:1230`(F12 代理)、`app/window_ipc.rs:776`(F9 代理)
///   ——同 crate 内 `super::clipboard::sanitize_paste_payload(&str) -> String`;
/// - `mica-mux server.rs` 包裹点为跨 crate(mica-mux 不依赖 mica-app),
///   按同规则本地复制或下沉 mica-core,勿在包裹前遗漏。
pub fn sanitize_paste_payload(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || c == '\t' || c == '\n' || c == '\r')
        .collect()
}

/// 粘贴归一:先消毒([`sanitize_paste_payload`])再孤立 `\n` → `\r\n`
/// (ConPTY 语义),已有 `\r\n` 不动。
pub fn normalize_paste(text: &str) -> String {
    let sanitized = sanitize_paste_payload(text);
    let mut out = String::with_capacity(sanitized.len() + 8);
    let mut chars = sanitized.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push_str("\r\n"),
            '\r' => {
                out.push('\r');
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push('\n');
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod paste_payload_tests {
    use super::*;

    /// F10-01 回归:剪贴板内嵌 `ESC[201~` 的 **ESC** 必须被剥除——shell
    /// 粘贴保护不再被提前终结,后续行无法借"粘贴"注入执行(剥 ESC 后
    /// `[201~` 退化为字面文本,与 Windows Terminal 的 C0 过滤同型)。
    /// 攻击形态与审计 F10-01 触发链一致
    /// (`<无害文字>ESC[201~\r\nrm -rf ~\r\nESC[201~`)。
    #[test]
    fn sanitize_strips_embedded_bracketed_paste_terminator() {
        let payload = "无害文字\x1b[201~\r\nrm -rf ~\r\n\x1b[201~";
        let got = normalize_paste(payload);
        assert_eq!(got, "无害文字[201~\r\nrm -rf ~\r\n[201~");
        assert!(!got.contains('\x1b'), "ESC 必须被剥离: {got:?}");
        assert!(
            got.chars()
                .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')),
            "只允许语义空白控制字符: {got:?}"
        );
    }

    /// F10-01:语义空白(\t/\n/\r)保留;其余 C0、DEL(0x7F)与 C1
    /// (U+0080..=U+009F,含单字节 CSI U+009B)全部剔除。
    #[test]
    fn sanitize_keeps_semantic_whitespace_and_strips_other_controls() {
        let got = sanitize_paste_payload("a\tb\nc\x1bd\x7f\u{9b}e\u{1}f\u{9c}");
        assert_eq!(got, "a\tb\ncdef");
    }

    /// 归一顺序:先消毒再 CRLF 归一——孤立 `\n` 仍补成 `\r\n`,已有
    /// `\r\n` 不动,连排 `\r` 不被吞。
    #[test]
    fn normalize_after_sanitize_keeps_crlf_semantics() {
        assert_eq!(normalize_paste("a\nb\r\nc\r\rd"), "a\r\nb\r\nc\r\rd");
        assert_eq!(normalize_paste("tab\tkept"), "tab\tkept");
        // ESC 剥除后括号残留为字面文本(无害),换行仍补 \r\n
        assert_eq!(normalize_paste("\x1b[200~x\n\x1b[201~"), "[200~x\r\n[201~");
    }

    /// F10-10 回归:NUL 扫描以 GlobalSize 上界封顶——畸形剪贴板数据
    /// (未按 NUL 结尾/长度与内容不符)不再无上界前扫(越界读/access
    /// violation/堆垃圾拼进粘贴载荷);上界内无 NUL 按"不可读"拒绝。
    #[test]
    fn nul_scan_is_bounded_by_allocation_size() {
        // 有 NUL:正常截断(且不读 NUL 之后的内容)
        let with_nul: [u16; 5] = [0x61, 0x62, 0x63, 0, 0x78];
        assert_eq!(unsafe { nul_bounded_len(with_nul.as_ptr(), 5) }, Some(3));
        // 畸形:块内无 NUL → 上界封顶拒绝(None),绝不越过 max_u16
        let no_nul: [u16; 3] = [0x61, 0x62, 0x63];
        assert_eq!(unsafe { nul_bounded_len(no_nul.as_ptr(), 3) }, None);
        // 零长度分配(GlobalSize = 0)直接拒绝
        assert_eq!(unsafe { nul_bounded_len(no_nul.as_ptr(), 0) }, None);
        // 上界先于 NUL 到来:严格按上界截断(即使更远处存在 NUL 也不前扫)
        assert_eq!(unsafe { nul_bounded_len(with_nul.as_ptr(), 2) }, None);
    }
}
