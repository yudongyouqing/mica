//! kitty keyboard protocol 编码器(M4a/D27):key+mods+kind → CSI-u 序列。
//!
//! 协议事实(见 plan §Global Constraints):
//! - `CSI key-code[:modifiers[:event-type]] [;text] u`;键码 = unshifted
//!   Unicode 或功能键常量;modifiers = 1+shift(1)+alt(2)+ctrl(4)+super(8)
//! - event-type 仅 REPORT_EVENT_TYPES 开启时发(repeat 亦然);all-keys-as-esc
//!   开启时普通字符也编码,否则可打印键回 None(调用方走 legacy 文本路径)
//! - associated text 仅 press 携带(unshifted 原则:shift+1 的 text 是 "!")
//!   且 ctrl/alt 组合不携带(各终端语义不一,保守省略)

use crate::input::{Key, Mods};

/// 输入事件类别(kitty event-type:1 press/2 repeat/3 release)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Press,
    Repeat,
    Release,
}

/// TermMode 的 kitty flag 位值(与上游 mod.rs:75-85 锁死,T2 有运行时对齐测试)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KittyFlags(pub u32);

impl KittyFlags {
    pub const NONE: Self = Self(0);
    pub const DISAMBIGUATE: Self = Self(1 << 18);
    pub const REPORT_EVENT_TYPES: Self = Self(1 << 19);
    pub const ALL_KEYS_AS_ESC: Self = Self(1 << 21);
    pub const REPORT_ASSOCIATED_TEXT: Self = Self(1 << 22);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// 任一 kitty 位开启(路由判定:非零才考虑 kitty 编码)。
    pub fn any(self) -> bool {
        self.0 != 0
    }

    /// disambiguate 开启时,Esc/Enter/Tab/Backspace 等产生歧义的键走编码
    /// (普通可打印字符仍 None;Enter/Tab/Backspace 无修饰按规范 legacy
    /// 例外发原字节,见 `kitty_encode`)。
    pub fn disambiguate(self) -> bool {
        self.contains(Self::DISAMBIGUATE) || self.contains(Self::ALL_KEYS_AS_ESC)
    }
}

/// 功能键 keysym 常量(kitty 协议 functional 编号)。
/// Key::Grave 不在其中——反引号是可打印字符,走 WM_CHAR 文本路径,
/// kitty 协议下同样不发编码序列(除非 all-keys,M4a 不扩 Key 枚举)。
/// 修饰参数位:kitty = 1 + shift + alt*2 + ctrl*4 + super*8。
fn kitty_mods(mods: Mods) -> u32 {
    1 + u32::from(mods.shift)
        + 2 * u32::from(mods.alt)
        + 4 * u32::from(mods.ctrl)
        + 8 * u32::from(mods.win)
}

/// key + mods + kind → kitty CSI-u 序列。
/// None = 当前 flags 下不走 kitty(调用方回 legacy `input::encode`/文本路径)。
pub fn kitty_encode(key: Key, mods: Mods, kind: EventKind, flags: KittyFlags) -> Option<Vec<u8>> {
    // release 仅在 REPORT_EVENT_TYPES 开启时上报;未开时 repeat 仍按普通按键发送
    // (否则长按 Backspace/Enter/Esc 在 disambiguate 模式下会被吞掉)。
    if !flags.contains(KittyFlags::REPORT_EVENT_TYPES) && matches!(kind, EventKind::Release) {
        return None;
    }
    // 功能键在 disambiguate 任一形态开启时编码;全关时功能键本来就不歧义
    // (legacy CSI 序列已覆盖),回 None。
    if !flags.disambiguate() {
        return None;
    }
    let m = kitty_mods(mods);
    // 规范 legacy 例外(F2-05):无修饰的 Enter/Tab/Backspace 在
    // disambiguate 下仍发 legacy 字节(\r / \t / 0x7f)——保证旗标泄漏后
    // 用户能在 shell 里键入 reset 自救。本编码器直接产出 legacy 字节
    // (而非回 None 走 WM_CHAR 文本路径:调用方在 disambiguate 下吞伴生
    // C0,本函数是这三键的唯一出口)。release 事件仍仅 all-keys 放行
    // (规范:三键无 release,除非 Report all keys as escape codes)。
    if matches!(key, Key::Enter | Key::Tab | Key::Backspace)
        && !flags.contains(KittyFlags::ALL_KEYS_AS_ESC)
    {
        if matches!(kind, EventKind::Release) {
            return None;
        }
        if m == 1 {
            return Some(
                match key {
                    Key::Enter => b"\r",
                    Key::Tab => b"\t",
                    _ => b"\x7f",
                }
                .to_vec(),
            );
        }
    }
    // kitty 规范的 legacy 功能键形态:箭头/Home/End 用字母终结符
    // (CSI 1;m A/B/C/D/H/F),PgUp/Ins/Del 族用 CSI n;m~,Enter/Tab/
    // Backspace/Escape(unicode 码位键)用 CSI n;m u。修饰位分号连接、
    // 事件类型冒号连接且在终结符前。57344+ 的 PUA 码是应答身份码,
    // 不是编码形态——曾误用 ESC[57344:1u,Claude Code 这类严格 kitty
    // 解析器整类丢弃(方向键全失灵,2026-10-07 实测修复)
    let (params, tail): (u32, &str) = match key {
        Key::Up => (1, "A"),
        Key::Down => (1, "B"),
        Key::Right => (1, "C"),
        Key::Left => (1, "D"),
        Key::Home => (1, "H"),
        Key::End => (1, "F"),
        Key::PageUp => (5, "~"),
        Key::PageDown => (6, "~"),
        Key::Delete => (3, "~"),
        // F1-03 功能键:沿用 kitty 规范的 legacy 功能键形态(与上方
        // PgUp/Del 同一策略)——Insert = CSI 2~;F1-F4 = CSI 1;m P..S;
        // F5-F12 = CSI n~(xterm 码位 15/17..21/23/24)。57346+ PUA 码
        // 仅应答身份用,此处不产。
        Key::Insert => (2, "~"),
        Key::F1 => (1, "P"),
        Key::F2 => (1, "Q"),
        Key::F3 => (1, "R"),
        Key::F4 => (1, "S"),
        Key::F5 => (15, "~"),
        Key::F6 => (17, "~"),
        Key::F7 => (18, "~"),
        Key::F8 => (19, "~"),
        Key::F9 => (20, "~"),
        Key::F10 => (21, "~"),
        Key::F11 => (23, "~"),
        Key::F12 => (24, "~"),
        Key::Escape => (27, "u"),
        Key::Enter => (13, "u"),
        Key::Tab => (9, "u"),
        Key::Backspace => (127, "u"),
        // 可打印字符(反引号)走 WM_CHAR 文本路径,协议编码不覆盖
        Key::Grave => return None,
    };
    let mut seq = format!("\x1b[{params};{m}");
    if flags.contains(KittyFlags::REPORT_EVENT_TYPES) {
        let et = match kind {
            EventKind::Press => 1,
            EventKind::Repeat => 2,
            EventKind::Release => 3,
        };
        seq.push_str(&format!(":{et}"));
    }
    seq.push_str(tail);
    Some(seq.into_bytes())
}
#[cfg(test)]
mod tests {
    use super::*;

    const ALL: KittyFlags = KittyFlags(0);
    fn flags(bits: u32) -> KittyFlags {
        KittyFlags(bits)
    }

    fn plain() -> Mods {
        Mods::NONE
    }

    fn ctrl() -> Mods {
        Mods {
            ctrl: true,
            ..Mods::NONE
        }
    }

    fn shift_ctrl() -> Mods {
        Mods {
            shift: true,
            ctrl: true,
            ..Mods::NONE
        }
    }

    #[test]
    fn flags_off_yields_none() {
        assert_eq!(kitty_encode(Key::Up, plain(), EventKind::Press, ALL), None);
        assert_eq!(
            kitty_encode(Key::Up, plain(), EventKind::Press, flags(1 << 22)),
            None,
            "associated-text 单开不算 disambiguate"
        );
    }

    #[test]
    fn disambiguate_encodes_functional_press() {
        assert_eq!(
            kitty_encode(Key::Up, plain(), EventKind::Press, KittyFlags::DISAMBIGUATE),
            Some(b"\x1b[1;1A".to_vec())
        );
    }

    #[test]
    fn modifiers_sum() {
        assert_eq!(
            kitty_encode(
                Key::Right,
                ctrl(),
                EventKind::Press,
                KittyFlags::DISAMBIGUATE
            ),
            Some(b"\x1b[1;5C".to_vec()),
            "ctrl = 1+4"
        );
        assert_eq!(
            kitty_encode(
                Key::Left,
                shift_ctrl(),
                EventKind::Press,
                KittyFlags::DISAMBIGUATE
            ),
            Some(b"\x1b[1;6D".to_vec()),
            "shift+ctrl = 1+1+4"
        );
    }

    #[test]
    fn win_modifier_counts() {
        let mods = Mods {
            win: true,
            ..Mods::NONE
        };
        assert_eq!(
            kitty_encode(Key::Up, mods, EventKind::Press, KittyFlags::DISAMBIGUATE),
            Some(b"\x1b[1;9A".to_vec()),
            "super = 1+8"
        );
    }

    #[test]
    fn event_types_gate_release_and_repeat() {
        assert_eq!(
            kitty_encode(
                Key::Up,
                plain(),
                EventKind::Release,
                KittyFlags::DISAMBIGUATE
            ),
            None,
            "release 仅 REPORT_EVENT_TYPES 开启时发"
        );
        assert_eq!(
            kitty_encode(
                Key::Up,
                plain(),
                EventKind::Release,
                KittyFlags(1 << 18 | 1 << 19)
            ),
            Some(b"\x1b[1;1:3A".to_vec())
        );
        assert_eq!(
            kitty_encode(
                Key::Backspace,
                plain(),
                EventKind::Repeat,
                KittyFlags::DISAMBIGUATE
            ),
            Some(b"\x7f".to_vec()),
            "无修饰三键 repeat 走 legacy 例外(同 press,发原字节)"
        );
        assert_eq!(
            kitty_encode(
                Key::Backspace,
                ctrl(),
                EventKind::Repeat,
                KittyFlags::DISAMBIGUATE
            ),
            Some(b"\x1b[127;5u".to_vec()),
            "带修饰键不受 legacy 例外约束,repeat 无事件类型时按 press 编码"
        );
        assert_eq!(
            kitty_encode(
                Key::Down,
                plain(),
                EventKind::Repeat,
                KittyFlags(1 << 18 | 1 << 19)
            ),
            Some(b"\x1b[1;1:2B".to_vec()),
            "repeat with REPORT_EVENT_TYPES carries :2"
        );
    }

    #[test]
    fn all_keys_as_esc_also_disambiguates() {
        assert_eq!(
            kitty_encode(
                Key::Enter,
                plain(),
                EventKind::Press,
                KittyFlags::ALL_KEYS_AS_ESC
            ),
            Some(b"\x1b[13;1u".to_vec())
        );
    }

    /// 规范 legacy 例外(F2-05):disambiguate 下无修饰 Enter/Tab/Backspace
    /// 仍发 legacy 字节(\r/\t/0x7f),保证旗标泄漏后 shell 可键入 reset;
    /// 仅 all-keys 下三键才进 CSI-u。三键的 release 事件仅 all-keys 放行。
    #[test]
    fn enter_tab_backspace_legacy_exception() {
        for key in [Key::Enter, Key::Tab, Key::Backspace] {
            let legacy: &[u8] = match key {
                Key::Enter => b"\r",
                Key::Tab => b"\t",
                _ => b"\x7f",
            };
            assert_eq!(
                kitty_encode(key, plain(), EventKind::Press, KittyFlags::DISAMBIGUATE),
                Some(legacy.to_vec()),
                "{key:?} 无修饰 press 发 legacy 字节"
            );
            assert_eq!(
                kitty_encode(key, plain(), EventKind::Repeat, KittyFlags::DISAMBIGUATE),
                Some(legacy.to_vec()),
                "{key:?} 无修饰 repeat 同 press"
            );
            assert_eq!(
                kitty_encode(
                    key,
                    plain(),
                    EventKind::Release,
                    KittyFlags(1 << 18 | 1 << 19)
                ),
                None,
                "{key:?} 无 all-keys 不上报 release"
            );
            assert!(
                kitty_encode(key, ctrl(), EventKind::Press, KittyFlags::DISAMBIGUATE).is_some(),
                "{key:?} 带修饰仍是歧义键,走 CSI-u"
            );
            assert!(
                kitty_encode(
                    key,
                    plain(),
                    EventKind::Release,
                    KittyFlags(KittyFlags::ALL_KEYS_AS_ESC.0 | KittyFlags::REPORT_EVENT_TYPES.0)
                )
                .is_some(),
                "{key:?} all-keys 下 release 放行(release 前置门要求事件类型位)"
            );
        }
    }

    #[test]
    fn every_key_variant_encodes() {
        for key in [
            Key::Enter,
            Key::Backspace,
            Key::Tab,
            Key::Escape,
            Key::Up,
            Key::Down,
            Key::Left,
            Key::Right,
            Key::Home,
            Key::End,
            Key::Delete,
            Key::PageUp,
            Key::PageDown,
            Key::Insert,
            Key::F1,
            Key::F2,
            Key::F3,
            Key::F4,
            Key::F5,
            Key::F6,
            Key::F7,
            Key::F8,
            Key::F9,
            Key::F10,
            Key::F11,
            Key::F12,
        ] {
            assert!(
                kitty_encode(key, plain(), EventKind::Press, KittyFlags::DISAMBIGUATE).is_some(),
                "{key:?} 应可编码"
            );
        }
    }
}
