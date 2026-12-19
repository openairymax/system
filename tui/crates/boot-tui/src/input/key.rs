// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 键码空间
//
// 取 Linux input-event-codes 的 KEY_* 数值：终端解码、IME 与内核输入共用
// 一套键位编号，中间不再维护转译表。只列本层真正会产生的键，用到再加。
// ===========================================================================

//! 键码常量与单字节定键，数值与 Linux `KEY_*` 一致。

use super::event::{KeyAction, KeyEvent, Mods};

/// Esc。
pub const KEY_ESC: u16 = 1;
pub const KEY_TAB: u16 = 15;
/// Q；会话层的退出键。
pub const KEY_Q: u16 = 16;
/// Up；命令面板向上选择。
pub const KEY_UP: u16 = 103;
/// PageUp；会话流向上翻页。
pub const KEY_PAGEUP: u16 = 104;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
/// End；会话流回到最新一页。
pub const KEY_END: u16 = 107;
/// Down；命令面板向下选择。
pub const KEY_DOWN: u16 = 108;
/// PageDown；会话流向下翻页。
pub const KEY_PAGEDOWN: u16 = 109;
pub const KEY_INSERT: u16 = 110;
pub const KEY_DELETE: u16 = 111;
/// Home；会话流回到最早一页。
pub const KEY_HOME: u16 = 102;
/// F1；打开或关闭命令面板。
pub const KEY_F1: u16 = 59;
/// F2；打开或关闭输入法组合行。
pub const KEY_F2: u16 = 60;
/// F3；开始或结束一次语音采集。
pub const KEY_F3: u16 = 61;
pub const KEY_F4: u16 = 62;
/// F5；整屏重画。
pub const KEY_F5: u16 = 63;
pub const KEY_F6: u16 = 64;
pub const KEY_F7: u16 = 65;
pub const KEY_F8: u16 = 66;
pub const KEY_F9: u16 = 67;
pub const KEY_F10: u16 = 68;
pub const KEY_F11: u16 = 87;
pub const KEY_F12: u16 = 88;
pub const KEY_SPACE: u16 = 57;
/// Enter；执行命令面板里选中的命令。
pub const KEY_ENTER: u16 = 28;
/// Backspace；直通行里删一个字符。
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_MINUS: u16 = 12;
pub const KEY_EQUAL: u16 = 13;
pub const KEY_LEFTBRACE: u16 = 26;
pub const KEY_RIGHTBRACE: u16 = 27;
/// 反斜杠；与 Ctrl 组合时是显式 ASCII 直通的开关。
pub const KEY_BACKSLASH: u16 = 43;
pub const KEY_SEMICOLON: u16 = 39;
/// C；与 Ctrl 组合时是终端惯例的中断键。
pub const KEY_C: u16 = 46;
pub const KEY_APOSTROPHE: u16 = 40;
pub const KEY_GRAVE: u16 = 41;
pub const KEY_COMMA: u16 = 51;
pub const KEY_DOT: u16 = 52;
pub const KEY_SLASH: u16 = 53;

/// 字母键码，按字母序排列；Linux 的 `KEY_A..KEY_Z` 是 QWERTY 顺序，不能靠加法推。
const LETTER: [u16; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];

/// 数字键码，按 0–9 排列；Linux 的 `KEY_1..KEY_0` 同样不连续。
const DIGIT: [u16; 10] = [11, 2, 3, 4, 5, 6, 7, 8, 9, 10];

/// 可打印标点：字节、键码、是否需要 Shift。
const PUNCT: &[(u8, u16, bool)] = &[
    (b'!', 2, true),
    (b'"', KEY_APOSTROPHE, true),
    (b'#', 4, true),
    (b'$', 5, true),
    (b'%', 6, true),
    (b'&', 8, true),
    (b'\'', KEY_APOSTROPHE, false),
    (b'(', 10, true),
    (b')', 11, true),
    (b'*', 9, true),
    (b'+', KEY_EQUAL, true),
    (b',', KEY_COMMA, false),
    (b'-', KEY_MINUS, false),
    (b'.', KEY_DOT, false),
    (b'/', KEY_SLASH, false),
    (b':', KEY_SEMICOLON, true),
    (b';', KEY_SEMICOLON, false),
    (b'<', KEY_COMMA, true),
    (b'=', KEY_EQUAL, false),
    (b'>', KEY_DOT, true),
    (b'?', KEY_SLASH, true),
    (b'@', 3, true),
    (b'[', KEY_LEFTBRACE, false),
    (b'\\', KEY_BACKSLASH, false),
    (b']', KEY_RIGHTBRACE, false),
    (b'^', 7, true),
    (b'_', KEY_MINUS, true),
    (b'`', KEY_GRAVE, false),
    (b'{', KEY_LEFTBRACE, true),
    (b'|', KEY_BACKSLASH, true),
    (b'}', KEY_RIGHTBRACE, true),
    (b'~', KEY_GRAVE, true),
];

const NONE: Mods = Mods {
    shift: false,
    ctrl: false,
    alt: false,
};
const CTRL: Mods = Mods {
    shift: false,
    ctrl: true,
    alt: false,
};

/// 终端控制字节表；其余字节按可打印字符解析。
///
/// 0x1c–0x1f 是 Ctrl-\、Ctrl-]、Ctrl-6、Ctrl--，不在 Ctrl-A..Ctrl-Z
/// 的连号区间里，只能逐个登记。表驱动让单字节定键保持一条主路径。
const CTRL_BYTES: [(u8, u16, Mods); 11] = [
    (0x00, KEY_SPACE, CTRL),
    (0x08, KEY_BACKSPACE, NONE),
    (0x7f, KEY_BACKSPACE, NONE),
    (0x09, KEY_TAB, NONE),
    (0x0a, KEY_ENTER, NONE),
    (0x0d, KEY_ENTER, NONE),
    (0x1b, KEY_ESC, NONE),
    (0x1c, KEY_BACKSLASH, CTRL),
    (0x1d, KEY_RIGHTBRACE, CTRL),
    (0x1e, 7, CTRL),
    (0x1f, KEY_MINUS, CTRL),
];

/// 单字节定键：控制键按终端惯例，可打印字符按 US 布局。
///
/// `/dev/tty` 的 raw 模式只给字节；ESC 序列先交给 [`super::escape`]，
/// 这里处理其余字节。非 ASCII 字节不定键——中文只能经 IME 提交或显式
/// ASCII 直通成为文本（SSoT §10.2）。US 布局是当前版本的键位口径，非 US
/// 布局要等键位资产引入后再重映射。
pub fn key_byte(byte: u8) -> Option<KeyEvent> {
    control(byte).or_else(|| printed(byte))
}

/// 控制字节定键：先查表，再落到 Ctrl-A..Ctrl-Z 的连号区间。
fn control(byte: u8) -> Option<KeyEvent> {
    if let Some((_, code, mods)) = CTRL_BYTES.iter().find(|row| row.0 == byte) {
        return Some(key_of(*code, *mods));
    }
    alpha(byte)
}

/// Ctrl-A..Ctrl-Z 的连号区间。
fn alpha(byte: u8) -> Option<KeyEvent> {
    if !(0x01..=0x1a).contains(&byte) {
        return None;
    }
    Some(key_of(LETTER[usize::from(byte) - 1], CTRL))
}

/// 反向定键：一次按键在 US 布局下对应哪个可打印字节。
///
/// 组合区把按键送进输入法，必须给出「用户按的是哪个字母」；正向表已经
/// 是唯一 SSoT，这里由同一组表反查，不另维护一份键位映射。松键、Ctrl
/// 与 Alt 组合、非可打印键一律返回 `None`——它们不是文本产物。
pub fn key_byte_of(key: &KeyEvent) -> Option<u8> {
    if !text_key(key) {
        return None;
    }
    if key.code == KEY_SPACE {
        return Some(b' ');
    }
    letter_of(key)
        .or_else(|| digit_of(key))
        .or_else(|| punct_of(key))
}

/// 只有按下状态的普通键才可能产出文本，松键与 Ctrl/Alt 组合都不算。
fn text_key(key: &KeyEvent) -> bool {
    key.action != KeyAction::Release && !key.mods.ctrl && !key.mods.alt
}

fn letter_of(key: &KeyEvent) -> Option<u8> {
    let at = LETTER.iter().position(|code| *code == key.code)?;
    let letter = b'a' + u8::try_from(at).ok()?;
    Some(if key.mods.shift {
        letter.to_ascii_uppercase()
    } else {
        letter
    })
}

fn digit_of(key: &KeyEvent) -> Option<u8> {
    if key.mods.shift {
        return None;
    }
    let at = DIGIT.iter().position(|code| *code == key.code)?;
    Some(b'0' + u8::try_from(at).ok()?)
}

fn punct_of(key: &KeyEvent) -> Option<u8> {
    PUNCT
        .iter()
        .find(|row| row.1 == key.code && row.2 == key.mods.shift)
        .map(|row| row.0)
}

fn printed(byte: u8) -> Option<KeyEvent> {
    let (code, shift) = glyph(byte)?;
    Some(key_of(code, shift_mods(shift)))
}

/// 可打印字节到键码与 Shift 标记；字母、数字、空格与标点各归其表。
fn glyph(byte: u8) -> Option<(u16, bool)> {
    match byte {
        b'a'..=b'z' => Some((LETTER[usize::from(byte - b'a')], false)),
        b'A'..=b'Z' => Some((LETTER[usize::from(byte - b'A')], true)),
        b'0'..=b'9' => Some((DIGIT[usize::from(byte - b'0')], false)),
        b' ' => Some((KEY_SPACE, false)),
        _ => PUNCT
            .iter()
            .find(|row| row.0 == byte)
            .map(|row| (row.1, row.2)),
    }
}

fn key_of(code: u16, mods: Mods) -> KeyEvent {
    KeyEvent {
        code,
        mods,
        action: KeyAction::Press,
    }
}

fn shift_mods(shift: bool) -> Mods {
    Mods {
        shift,
        ctrl: false,
        alt: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(byte: u8) -> KeyEvent {
        key_byte(byte).unwrap_or_else(|| panic!("{byte:#04x} 应当定键"))
    }

    #[test]
    fn letters_follow_qwerty_codes() {
        assert_eq!(ev(b'a').code, 30);
        assert_eq!(ev(b'q').code, 16);
        assert_eq!(ev(b'z').code, 44);
        assert_eq!(ev(b'm').code, 50);
        assert_eq!(ev(b'Z').code, 44);
        assert!(ev(b'Z').mods.shift);
        assert!(!ev(b'z').mods.shift);
    }

    #[test]
    fn digits_and_punctuation() {
        assert_eq!(ev(b'0').code, 11);
        assert_eq!(ev(b'1').code, 2);
        assert_eq!(ev(b'9').code, 10);
        assert_eq!(ev(b' ').code, KEY_SPACE);
        assert_eq!(ev(b'-').code, KEY_MINUS);
        assert_eq!(ev(b'_').code, KEY_MINUS);
        assert!(ev(b'_').mods.shift);
        assert_eq!(ev(b'?').code, KEY_SLASH);
        assert_eq!(ev(b'/').code, KEY_SLASH);
        assert_eq!(ev(b'@').code, 3);
        assert_eq!(ev(b'!').code, 2);
        assert_eq!(ev(b'~').code, KEY_GRAVE);
        assert_eq!(ev(b'`').code, KEY_GRAVE);
    }

    #[test]
    fn control_bytes_follow_terminal_usage() {
        assert_eq!(ev(0x01).code, 30);
        assert!(ev(0x01).mods.ctrl);
        assert_eq!(ev(0x1a).code, 44);
        assert_eq!(ev(0x09).code, KEY_TAB);
        assert_eq!(ev(0x0a).code, KEY_ENTER);
        assert_eq!(ev(0x0d).code, KEY_ENTER);
        assert_eq!(ev(0x08).code, KEY_BACKSPACE);
        assert_eq!(ev(0x7f).code, KEY_BACKSPACE);
        assert_eq!(ev(0x00).code, KEY_SPACE);
        assert!(ev(0x00).mods.ctrl);
        assert_eq!(ev(0x1b).code, KEY_ESC);
        assert_eq!(ev(0x1c).code, KEY_BACKSLASH);
        assert!(ev(0x1c).mods.ctrl);
        assert_eq!(ev(0x1f).code, KEY_MINUS);
        assert!(ev(0x1f).mods.ctrl);
    }

    #[test]
    fn non_ascii_is_not_a_key() {
        for byte in [0x80, 0xc3, 0xe4, 0xff] {
            assert!(key_byte(byte).is_none(), "{byte:#04x}");
        }
    }

    #[test]
    fn every_printable_byte_roundtrips() {
        for byte in 0x20..=0x7e {
            let key = ev(byte);
            assert_eq!(key_byte_of(&key), Some(byte), "{byte:#04x}");
        }
    }

    #[test]
    fn shifted_pairs_roundtrip() {
        assert_eq!(key_byte_of(&ev(b'A')), Some(b'A'));
        assert_eq!(key_byte_of(&ev(b'z')), Some(b'z'));
        assert_eq!(key_byte_of(&ev(b'!')), Some(b'!'));
        assert_eq!(key_byte_of(&ev(b'1')), Some(b'1'));
        assert_eq!(key_byte_of(&ev(b'_')), Some(b'_'));
        assert_eq!(key_byte_of(&ev(b'-')), Some(b'-'));
    }

    #[test]
    fn chords_and_navigation_are_not_text() {
        assert_eq!(key_byte_of(&ev(0x01)), None);
        assert_eq!(key_byte_of(&ev(0x1b)), None);
        assert_eq!(key_byte_of(&ev(0x09)), None);
        assert_eq!(
            key_byte_of(&KeyEvent {
                code: 103,
                mods: NONE,
                action: KeyAction::Press,
            }),
            None
        );
        assert_eq!(
            key_byte_of(&KeyEvent {
                code: KEY_BACKSLASH,
                mods: CTRL,
                action: KeyAction::Press,
            }),
            None
        );
    }

    #[test]
    fn alt_bytes_are_not_text() {
        assert_eq!(
            key_byte_of(&KeyEvent {
                code: 30,
                mods: Mods {
                    shift: false,
                    ctrl: false,
                    alt: true,
                },
                action: KeyAction::Press,
            }),
            None
        );
    }
}
