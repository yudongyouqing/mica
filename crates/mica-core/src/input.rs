//! Keyboard events -> byte sequences the pty expects.
//! Pure functions so the mapping is testable without a window system.
//!
//! Control characters from Ctrl+letter arrive as WM_CHAR control bytes and are
//! written to the pty verbatim by the shell; this module only owns keys that
//! need *sequence* encoding.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// Win 键修饰(M3b 全局热键用;xterm 编码不含——终端转义序列
    /// 没有 Win 修饰位,encode 侧忽略它)
    pub win: bool,
}

impl Mods {
    pub const NONE: Self = Self {
        shift: false,
        alt: false,
        ctrl: false,
        win: false,
    };

    /// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
    fn xterm_param(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    PageUp,
    PageDown,
    /// 独立 Insert 键(功能键,F1-03:修前零编码路径,按键 0 字节入 pty)。
    Insert,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    /// ` 键(反引号;全局热键/Quick Terminal 用,不进 xterm 编码)。
    Grave,
}

/// Encode a key press into the byte sequence the pty expects.
///
/// `app_cursor` mirrors DECCKM (DECSET 1, application cursor keys): when set
/// and *no* modifier is held, Up/Down/Right/Left/Home/End emit SS3 sequences
/// (`\x1bO…`). SS3 carries no modifier parameter, so any held modifier keeps
/// the CSI form (`\x1b[1;<p><ch>`).
///
/// Alt uses xterm meta encoding: any non-empty sequence gains a leading ESC
/// (Alt+Backspace -> ESC DEL, Alt+Enter -> ESC CR, Alt+Up -> ESC + CSI).
/// Alt+Escape therefore doubles to ESC ESC — indistinguishable from a bare
/// ESC followed by another, the same ambiguity xterm itself has. Alt+Tab
/// would encode as ESC + TAB, but Windows consumes Alt+Tab at the OS level
/// before it ever reaches the window.
/// 鼠标上报编码(DECSET 1000/1002/1003 + 1006/1015,2026-10-07 补课):
/// `button` = 0/1/2(左/中/右)、3(release,仅 legacy)、32|=motion、
/// 64/65=滚轮上/下;修饰位 shift+4 / alt+8 / ctrl+16。SGR(1006)坐标
/// 行内十进制可大;legacy X10 坐标限 33..=255(32+0 起),越界截 255。
/// 坐标一律 1 基(app 层格子换算)。滚轮只发"按压"事件(两协议同款)。
pub fn mouse_report(sgr: bool, pressed: bool, button: u8, x: u16, y: u16, mods: Mods) -> Vec<u8> {
    // button 语义由调用方保证:0/1/2 按钮、32|=motion、64/65 滚轮
    // (不再位掩——0x3f 会把滚轮 64/65 截断成 0/1,测试抓的 bug)
    let mut cb = button as u32;
    if mods.shift {
        cb += 4;
    }
    if mods.alt {
        cb += 8;
    }
    if mods.ctrl {
        cb += 16;
    }
    if sgr {
        let state = if pressed { b'M' } else { b'm' };
        format!("\x1b[<{cb};{x};{y}{}", state as char).into_bytes()
    } else {
        // X10/normal:Cb = 32 + button(+mods);release 用按钮 3 保留修饰位;
        // 坐标 = 32 + 1-based(限 33..=255)
        let mod_bits = (if mods.shift { 4u32 } else { 0 })
            + (if mods.alt { 8 } else { 0 })
            + (if mods.ctrl { 16 } else { 0 });
        let raw_cb = if pressed { cb } else { 3 + mod_bits };
        let b = (32 + raw_cb).min(255) as u8;
        let cx = 32 + x.clamp(1, 223) as u8;
        let cy = 32 + y.clamp(1, 223) as u8;
        vec![0x1b, b'[', b'M', b, cx, cy]
    }
}

pub fn encode(key: Key, mods: Mods, app_cursor: bool) -> Vec<u8> {
    let p = mods.xterm_param();
    let app_nav = app_cursor && mods == Mods::NONE;
    let tilde = |n: u8| {
        if mods == Mods::NONE {
            format!("\x1b[{n}~").into_bytes()
        } else {
            format!("\x1b[{n};{p}~").into_bytes()
        }
    };
    let cs = |letter: char| {
        if mods == Mods::NONE {
            format!("\x1b[{letter}").into_bytes()
        } else {
            format!("\x1b[1;{p}{letter}").into_bytes()
        }
    };
    // ` 有 WM_CHAR 文本路径(普通字符),键盘路径不消费(空串即无输出)
    if matches!(key, Key::Grave) {
        return Vec::new();
    }
    let seq = match key {
        Key::Enter => b"\r".to_vec(),
        Key::Backspace => b"\x7f".to_vec(),
        Key::Tab if mods.shift => b"\x1b[Z".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::Escape => b"\x1b".to_vec(),
        Key::Up if app_nav => b"\x1bOA".to_vec(),
        Key::Down if app_nav => b"\x1bOB".to_vec(),
        Key::Right if app_nav => b"\x1bOC".to_vec(),
        Key::Left if app_nav => b"\x1bOD".to_vec(),
        Key::Home if app_nav => b"\x1bOH".to_vec(),
        Key::End if app_nav => b"\x1bOF".to_vec(),
        Key::Up => cs('A'),
        Key::Down => cs('B'),
        Key::Right => cs('C'),
        Key::Left => cs('D'),
        Key::Home => cs('H'),
        Key::End => cs('F'),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        // F1-03 功能键(xterm 基线):Insert = CSI 2~;F1-F4 无修饰走 SS3
        // OP..OS,带修饰回落 CSI 1;<p>P..S(SS3 无修饰参数位);F5-F12
        // 走 CSI n~(xterm 码位 15/17..21/23/24,无 22)。
        Key::Insert => tilde(2),
        Key::F1 if mods == Mods::NONE => b"\x1bOP".to_vec(),
        Key::F2 if mods == Mods::NONE => b"\x1bOQ".to_vec(),
        Key::F3 if mods == Mods::NONE => b"\x1bOR".to_vec(),
        Key::F4 if mods == Mods::NONE => b"\x1bOS".to_vec(),
        Key::F1 => cs('P'),
        Key::F2 => cs('Q'),
        Key::F3 => cs('R'),
        Key::F4 => cs('S'),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        Key::Grave => unreachable!("Grave 已在函数头早退"),
    };
    if mods.alt {
        let mut out = Vec::with_capacity(seq.len() + 1);
        out.push(b'\x1b');
        out.extend_from_slice(&seq);
        out
    } else {
        seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(key: Key, mods: Mods) -> Vec<u8> {
        encode(key, mods, false)
    }

    /// SGR(1006)编解码:xterm 规范形态 ESC[<b;x;yM/m;滚轮 64/65;
    /// motion=32+btn;ctrl 修饰 +16
    #[test]
    fn mouse_report_sgr_forms() {
        let m = Mods::default();
        assert_eq!(
            mouse_report(true, true, 0, 12, 4, m),
            b"\x1b[<0;12;4M".to_vec()
        );
        assert_eq!(
            mouse_report(true, false, 2, 99, 30, m),
            b"\x1b[<2;99;30m".to_vec()
        );
        // 滚轮只发按压
        assert_eq!(
            mouse_report(true, true, 64, 1, 1, m),
            b"\x1b[<64;1;1M".to_vec()
        );
        // 拖动 motion:32|0
        assert_eq!(
            mouse_report(true, true, 32, 5, 5, m),
            b"\x1b[<32;5;5M".to_vec()
        );
        let mc = Mods {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            mouse_report(true, true, 0, 1, 1, mc),
            b"\x1b[<16;1;1M".to_vec()
        );
    }

    /// legacy X10:ESC [ M Cb Cx Cy,Cb = 32 + button(+mods),release=3,坐标 33..=255
    #[test]
    fn mouse_report_legacy_forms() {
        let m = Mods::default();
        assert_eq!(
            mouse_report(false, true, 0, 1, 1, m),
            vec![0x1b, b'[', b'M', 32, 33, 33]
        );
        assert_eq!(
            mouse_report(false, false, 0, 10, 2, m),
            vec![0x1b, b'[', b'M', 35, 42, 34]
        );
        let mc = Mods {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            mouse_report(false, false, 0, 300, 1, mc),
            vec![0x1b, b'[', b'M', 32 + 3 + 16, 255, 33]
        );
    }

    #[test]
    fn plain_navigation_keys() {
        assert_eq!(enc(Key::Enter, Mods::NONE), b"\r");
        assert_eq!(enc(Key::Backspace, Mods::NONE), b"\x7f");
        assert_eq!(enc(Key::Tab, Mods::NONE), b"\t");
        assert_eq!(enc(Key::Escape, Mods::NONE), b"\x1b");
        assert_eq!(enc(Key::Up, Mods::NONE), b"\x1b[A");
        assert_eq!(enc(Key::Down, Mods::NONE), b"\x1b[B");
        assert_eq!(enc(Key::Right, Mods::NONE), b"\x1b[C");
        assert_eq!(enc(Key::Left, Mods::NONE), b"\x1b[D");
        assert_eq!(enc(Key::Home, Mods::NONE), b"\x1b[H");
        assert_eq!(enc(Key::End, Mods::NONE), b"\x1b[F");
        assert_eq!(enc(Key::Delete, Mods::NONE), b"\x1b[3~");
        assert_eq!(enc(Key::PageUp, Mods::NONE), b"\x1b[5~");
        assert_eq!(enc(Key::PageDown, Mods::NONE), b"\x1b[6~");
    }

    #[test]
    fn shift_tab_is_backtab() {
        assert_eq!(
            enc(
                Key::Tab,
                Mods {
                    shift: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b[Z"
        );
    }

    #[test]
    fn modified_arrows_use_xterm_params() {
        // ctrl = +4 -> param 5
        assert_eq!(
            enc(
                Key::Up,
                Mods {
                    ctrl: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b[1;5A"
        );
        // ctrl+shift = +5 -> param 6
        assert_eq!(
            enc(
                Key::Right,
                Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b[1;6C"
        );
    }

    #[test]
    fn modified_tilde_keys_embed_param() {
        assert_eq!(
            enc(
                Key::Delete,
                Mods {
                    ctrl: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b[3;5~"
        );
        assert_eq!(
            enc(
                Key::PageUp,
                Mods {
                    shift: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b[5;2~"
        );
    }

    #[test]
    fn app_cursor_mode_emits_ss3_for_six_nav_keys() {
        // DECCKM: 无修饰时六个导航键走 SS3(\x1bO<ch>)
        let cases = [
            (Key::Up, b'A'),
            (Key::Down, b'B'),
            (Key::Right, b'C'),
            (Key::Left, b'D'),
            (Key::Home, b'H'),
            (Key::End, b'F'),
        ];
        for (key, ch) in cases {
            assert_eq!(encode(key, Mods::NONE, true), [0x1b, b'O', ch]);
        }
    }

    #[test]
    fn app_cursor_mode_with_any_modifier_stays_csi() {
        // SS3 没有修饰参数;xterm 规范规定带修饰的键回落 CSI
        assert_eq!(
            encode(
                Key::Up,
                Mods {
                    ctrl: true,
                    ..Mods::NONE
                },
                true
            ),
            b"\x1b[1;5A"
        );
        assert_eq!(
            encode(
                Key::End,
                Mods {
                    shift: true,
                    ..Mods::NONE
                },
                true
            ),
            b"\x1b[1;2F"
        );
    }

    #[test]
    fn app_cursor_mode_leaves_non_nav_keys_alone() {
        assert_eq!(encode(Key::Enter, Mods::NONE, true), b"\r");
        assert_eq!(encode(Key::Backspace, Mods::NONE, true), b"\x7f");
        assert_eq!(encode(Key::Delete, Mods::NONE, true), b"\x1b[3~");
        assert_eq!(encode(Key::Escape, Mods::NONE, true), b"\x1b");
    }

    #[test]
    fn alt_prepends_escape_meta_encoding() {
        // xterm meta 编码:任何非空序列前加 ESC
        assert_eq!(
            enc(
                Key::Backspace,
                Mods {
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\x7f"
        );
        assert_eq!(
            enc(
                Key::Enter,
                Mods {
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\r"
        );
        // alt 使方向键走 CSI(参数 3 = 1 + alt),meta 前缀再叠在上面
        assert_eq!(
            enc(
                Key::Up,
                Mods {
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\x1b[1;3A"
        );
    }

    #[test]
    fn alt_escape_and_alt_tab_are_documented_edge_cases() {
        // Alt+Escape 变成 ESC ESC —— 与裸 ESC 难以区分,xterm 的 meta
        // 编码同样如此,接受这个歧义(不改特判)。
        assert_eq!(
            enc(
                Key::Escape,
                Mods {
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\x1b"
        );
        // Alt+Tab 本应编码为 ESC + TAB,但 Windows 在 OS 层就吃掉了
        // Alt+Tab,此路径实际只在测试里可达。
        assert_eq!(
            enc(
                Key::Tab,
                Mods {
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\t"
        );
    }

    #[test]
    fn alt_shift_tab_prepends_escape_to_backtab() {
        assert_eq!(
            enc(
                Key::Tab,
                Mods {
                    shift: true,
                    alt: true,
                    ..Mods::NONE
                }
            ),
            b"\x1b\x1b[Z"
        );
    }

    /// F1-03:功能键 xterm 基线。F1-F4 = SS3 OP..OS(无修饰),
    /// F5-F12 = CSI n~(15/17/18/19/20/21/23/24),Insert = CSI 2~。
    #[test]
    fn function_keys_encode_xterm_baseline() {
        assert_eq!(enc(Key::F1, Mods::NONE), b"\x1bOP");
        assert_eq!(enc(Key::F2, Mods::NONE), b"\x1bOQ");
        assert_eq!(enc(Key::F3, Mods::NONE), b"\x1bOR");
        assert_eq!(enc(Key::F4, Mods::NONE), b"\x1bOS");
        assert_eq!(enc(Key::F5, Mods::NONE), b"\x1b[15~");
        assert_eq!(enc(Key::F6, Mods::NONE), b"\x1b[17~");
        assert_eq!(enc(Key::F7, Mods::NONE), b"\x1b[18~");
        assert_eq!(enc(Key::F8, Mods::NONE), b"\x1b[19~");
        assert_eq!(enc(Key::F9, Mods::NONE), b"\x1b[20~");
        assert_eq!(enc(Key::F10, Mods::NONE), b"\x1b[21~");
        assert_eq!(enc(Key::F11, Mods::NONE), b"\x1b[23~");
        assert_eq!(enc(Key::F12, Mods::NONE), b"\x1b[24~");
        assert_eq!(enc(Key::Insert, Mods::NONE), b"\x1b[2~");
    }

    /// F1-03:功能键带修饰。F1-F4 回落 CSI 1;<p>P..S(SS3 无参数位),
    /// tilde 族嵌参数;Alt 仍是 xterm meta 前缀;DECCKM 不影响功能键。
    #[test]
    fn function_keys_with_modifiers() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::NONE
        };
        let shift = Mods {
            shift: true,
            ..Mods::NONE
        };
        assert_eq!(enc(Key::F1, ctrl), b"\x1b[1;5P");
        assert_eq!(enc(Key::F4, shift), b"\x1b[1;2S");
        assert_eq!(enc(Key::F5, ctrl), b"\x1b[15;5~");
        assert_eq!(enc(Key::F12, shift), b"\x1b[24;2~");
        assert_eq!(enc(Key::Insert, ctrl), b"\x1b[2;5~");
        // Alt meta 前缀叠在序列上;F1-F4 带 Alt 已非"无修饰",回落 CSI
        let alt = Mods {
            alt: true,
            ..Mods::NONE
        };
        assert_eq!(enc(Key::F1, alt), b"\x1b\x1b[1;3P");
        assert_eq!(enc(Key::F5, alt), b"\x1b\x1b[15;3~");
        // DECCKM 只影响导航键,功能键两模式同形
        assert_eq!(encode(Key::F1, Mods::NONE, true), b"\x1bOP");
        assert_eq!(encode(Key::Insert, Mods::NONE, true), b"\x1b[2~");
    }
}
