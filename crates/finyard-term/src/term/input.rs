//! 按键到 xterm 转义序列的编码。

use alacritty_terminal::term::TermMode;

/// 与 UI 框架无关的按键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// F1–F12。
    F(u8),
    Enter,
    Backspace,
    Tab,
    BackTab,
    Escape,
    Char(char),
}

/// 终端语义下的修饰键（macOS 上的 ⌘ 不在这里，由 UI 层当作快捷键处理）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// 鼠标按键；滚轮按 xterm 的约定也当作按键（上报为 64 / 65）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    /// 移动时没有按键按下（只在 MOUSE_MOTION 模式下上报）。
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    /// 移动；按着键移动就是拖动。
    Move,
}

/// 远端是否打开了任一种鼠标上报（点击、拖动、移动）。
pub fn mouse_reporting(mode: TermMode) -> bool {
    mode.intersects(TermMode::MOUSE_MODE)
}

/// 把鼠标事件编码成要发给远端的字节（`col`、`row` 从 0 开始）。
/// 按当前模式决定上不上报、用 SGR 1006 还是 X10 格式；不该上报的事件（比如只开了点击模式时的拖动）返回 `None`。
pub fn encode_mouse(button: MouseButton, action: MouseAction, col: usize, row: usize, mods: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    if !mouse_reporting(mode) {
        return None;
    }
    let mut code = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None if action == MouseAction::Move => 3,
        MouseButton::None => return None,
        MouseButton::WheelUp if action == MouseAction::Press => 64,
        MouseButton::WheelDown if action == MouseAction::Press => 65,
        MouseButton::WheelUp | MouseButton::WheelDown => return None,
    };
    if action == MouseAction::Move {
        if !mode.contains(TermMode::MOUSE_MOTION) && (button == MouseButton::None || !mode.contains(TermMode::MOUSE_DRAG)) {
            return None;
        }
        code += 32;
    } else if action == MouseAction::Release && !mode.contains(TermMode::SGR_MOUSE) {
        code = 3;
    }
    code += 4 * u8::from(mods.shift) + 8 * u8::from(mods.alt) + 16 * u8::from(mods.ctrl);
    let (col, row) = (col.checked_add(1)?, row.checked_add(1)?);
    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if action == MouseAction::Release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{col};{row}{suffix}").into_bytes());
    }
    if mode.contains(TermMode::UTF8_MOUSE) {
        // 1005 只用一至两个 UTF-8 字节，坐标加偏移后最多为 2047。
        if col > 2015 || row > 2015 {
            return None;
        }
        let mut sequence = String::from("\x1b[M");
        for value in [usize::from(code) + 32, col + 32, row + 32] {
            sequence.push(char::from_u32(value as u32)?);
        }
        Some(sequence.into_bytes())
    } else {
        Some(vec![
            0x1b,
            b'[',
            b'M',
            code + 32,
            u8::try_from(col.checked_add(32)?).ok()?,
            u8::try_from(row.checked_add(32)?).ok()?,
        ])
    }
}

/// 把按键编码成要发给远端的字节；无法表示的组合返回 `None`。
pub fn encode_key(key: Key, mods: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    // xterm 的修饰参数：1 + Shift(1) + Alt(2) + Ctrl(4)。
    let m = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    let cursor = |c: char| {
        if m > 1 {
            format!("\x1b[1;{m}{c}")
        } else if mode.contains(TermMode::APP_CURSOR) {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
    };
    let tilde = |n: u8| {
        if m > 1 { format!("\x1b[{n};{m}~") } else { format!("\x1b[{n}~") }
    };
    let alt_prefix = |s: &str| {
        if mods.alt { format!("\x1b{s}") } else { s.to_owned() }
    };

    let seq = match key {
        Key::Up => cursor('A'),
        Key::Down => cursor('B'),
        Key::Right => cursor('C'),
        Key::Left => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F(n @ 1..=4) => {
            let c = ['P', 'Q', 'R', 'S'][usize::from(n - 1)];
            if m > 1 { format!("\x1b[1;{m}{c}") } else { format!("\x1bO{c}") }
        }
        Key::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        Key::F(_) => return None,
        Key::Enter => alt_prefix("\r"),
        Key::Backspace => alt_prefix(if mods.ctrl { "\x08" } else { "\x7f" }),
        Key::Tab => alt_prefix("\t"),
        Key::BackTab => "\x1b[Z".to_owned(),
        Key::Escape => alt_prefix("\x1b"),
        Key::Char(c) if mods.ctrl => {
            let byte = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 & 0x1f,
                '@' | ' ' | '2' => 0x00,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '7' | '/' => 0x1f,
                '8' | '?' => 0x7f,
                _ => return None,
            };
            alt_prefix(&(byte as char).to_string())
        }
        Key::Char(c) => alt_prefix(c.encode_utf8(&mut [0; 4])),
    };
    Some(seq.into_bytes())
}

/// 粘贴：开启 bracketed paste 时包上标记并去掉 ESC，防止粘贴内容伪造结束标记执行命令。
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(key: Key, mods: Modifiers, mode: TermMode) -> String {
        String::from_utf8(encode_key(key, mods, mode).unwrap()).unwrap()
    }

    #[test]
    fn arrows_follow_cursor_key_mode() {
        let none = Modifiers::default();
        assert_eq!(enc(Key::Up, none, TermMode::NONE), "\x1b[A");
        assert_eq!(enc(Key::Up, none, TermMode::APP_CURSOR), "\x1bOA");
        let shift = Modifiers { shift: true, ..none };
        assert_eq!(enc(Key::Left, shift, TermMode::APP_CURSOR), "\x1b[1;2D");
    }

    #[test]
    fn control_and_alt_characters() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(enc(Key::Char('c'), ctrl, TermMode::NONE), "\x03");
        assert_eq!(enc(Key::Char('['), ctrl, TermMode::NONE), "\x1b");
        assert_eq!(enc(Key::Char(' '), ctrl, TermMode::NONE), "\0");
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(enc(Key::Char('b'), alt, TermMode::NONE), "\x1bb");
        assert_eq!(enc(Key::Backspace, Modifiers::default(), TermMode::NONE), "\x7f");
        assert_eq!(enc(Key::F(5), Modifiers::default(), TermMode::NONE), "\x1b[15~");
        assert_eq!(enc(Key::F(1), Modifiers::default(), TermMode::NONE), "\x1bOP");
    }

    #[test]
    fn paste_strips_escape_in_bracketed_mode() {
        assert_eq!(encode_paste("a\x1b[201~b", true), b"\x1b[200~a[201~b\x1b[201~");
        assert_eq!(encode_paste("l1\nl2\r\n", false), b"l1\rl2\r");
    }

    #[test]
    fn mouse_reporting_requires_an_event_mode() {
        for mode in [TermMode::NONE, TermMode::SGR_MOUSE, TermMode::UTF8_MOUSE] {
            assert!(!mouse_reporting(mode));
            assert_eq!(encode_mouse(MouseButton::Left, MouseAction::Press, 0, 0, Modifiers::default(), mode), None);
        }
        for mode in [TermMode::MOUSE_REPORT_CLICK, TermMode::MOUSE_DRAG, TermMode::MOUSE_MOTION] {
            assert!(mouse_reporting(mode));
            for action in [MouseAction::Press, MouseAction::Release] {
                assert!(encode_mouse(MouseButton::Left, action, 0, 0, Modifiers::default(), mode).is_some());
            }
        }
    }

    #[test]
    fn sgr_mouse_encodes_real_button_release_and_every_modifier_combination() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        for bits in 0..8 {
            let mods = Modifiers {
                shift: bits & 1 != 0,
                alt: bits & 2 != 0,
                ctrl: bits & 4 != 0,
            };
            let offset = 4 * bits;
            for (button, code) in [(MouseButton::Left, 0), (MouseButton::Middle, 1), (MouseButton::Right, 2)] {
                for (action, suffix) in [(MouseAction::Press, 'M'), (MouseAction::Release, 'm')] {
                    assert_eq!(
                        encode_mouse(button, action, 9, 19, mods, mode).unwrap(),
                        format!("\x1b[<{};10;20{suffix}", code + offset).as_bytes()
                    );
                }
            }
        }
    }

    #[test]
    fn x10_mouse_encodes_press_release_drag_wheel_and_modifiers() {
        for bits in 0..8 {
            let mods = Modifiers {
                shift: bits & 1 != 0,
                alt: bits & 2 != 0,
                ctrl: bits & 4 != 0,
            };
            let offset = 4 * bits;
            for (button, code) in [(MouseButton::Left, 0), (MouseButton::Middle, 1), (MouseButton::Right, 2)] {
                for (action, code) in [(MouseAction::Press, code), (MouseAction::Release, 3), (MouseAction::Move, code + 32)] {
                    assert_eq!(
                        encode_mouse(button, action, 9, 19, mods, TermMode::MOUSE_DRAG).unwrap(),
                        [0x1b, b'[', b'M', 32 + code + offset, 42, 52]
                    );
                }
            }
            for (button, code) in [(MouseButton::WheelUp, 64), (MouseButton::WheelDown, 65)] {
                assert_eq!(
                    encode_mouse(button, MouseAction::Press, 0, 0, mods, TermMode::MOUSE_REPORT_CLICK).unwrap(),
                    [0x1b, b'[', b'M', 32 + code + offset, 33, 33]
                );
            }
        }
    }

    #[test]
    fn mouse_motion_obeys_click_drag_and_all_motion_modes() {
        for format in [TermMode::NONE, TermMode::SGR_MOUSE, TermMode::UTF8_MOUSE] {
            for (mode, drag, motion) in [
                (TermMode::MOUSE_REPORT_CLICK, false, false),
                (TermMode::MOUSE_DRAG, true, false),
                (TermMode::MOUSE_MOTION, true, true),
            ] {
                for (button, report) in [(MouseButton::Left, drag), (MouseButton::None, motion)] {
                    assert_eq!(
                        encode_mouse(button, MouseAction::Move, 0, 0, Modifiers::default(), mode | format).is_some(),
                        report
                    );
                }
                for button in [MouseButton::WheelUp, MouseButton::WheelDown] {
                    assert!(encode_mouse(button, MouseAction::Press, 0, 0, Modifiers::default(), mode | format).is_some());
                    for action in [MouseAction::Move, MouseAction::Release] {
                        assert_eq!(encode_mouse(button, action, 0, 0, Modifiers::default(), mode | format), None);
                    }
                }
                for action in [MouseAction::Press, MouseAction::Release] {
                    assert_eq!(encode_mouse(MouseButton::None, action, 0, 0, Modifiers::default(), mode | format), None);
                }
            }
        }
        let mode = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 0, 0, Modifiers::default(), mode).unwrap(),
            b"\x1b[<35;1;1M"
        );
        assert_eq!(
            encode_mouse(MouseButton::Right, MouseAction::Move, 1, 2, Modifiers::default(), mode).unwrap(),
            b"\x1b[<34;2;3M"
        );
        for (button, code) in [(MouseButton::WheelUp, 64), (MouseButton::WheelDown, 65)] {
            assert_eq!(
                encode_mouse(button, MouseAction::Press, 0, 0, Modifiers::default(), mode).unwrap(),
                format!("\x1b[<{code};1;1M").as_bytes()
            );
        }
    }

    #[test]
    fn mouse_coordinate_limits_and_utf8_encoding() {
        let encode = |col, row, format| {
            encode_mouse(
                MouseButton::Left,
                MouseAction::Press,
                col,
                row,
                Modifiers::default(),
                TermMode::MOUSE_REPORT_CLICK | format,
            )
        };
        assert_eq!(encode(222, 222, TermMode::NONE).unwrap(), [0x1b, b'[', b'M', 32, 255, 255]);
        for (col, row) in [(223, 0), (0, 223), (usize::MAX, 0), (0, usize::MAX)] {
            assert_eq!(encode(col, row, TermMode::NONE), None);
        }
        assert_eq!(encode(223, 300, TermMode::UTF8_MOUSE).unwrap(), "\x1b[M \u{100}\u{14d}".as_bytes());
        assert_eq!(encode(2014, 2014, TermMode::UTF8_MOUSE).unwrap(), "\x1b[M \u{7ff}\u{7ff}".as_bytes());
        for (col, row) in [(2015, 0), (0, 2015), (usize::MAX, 0)] {
            assert_eq!(encode(col, row, TermMode::UTF8_MOUSE), None);
        }
        assert_eq!(encode(100_000, 500_000, TermMode::SGR_MOUSE).unwrap(), b"\x1b[<0;100001;500001M");
        assert_eq!(encode(3000, 4000, TermMode::SGR_MOUSE | TermMode::UTF8_MOUSE).unwrap(), b"\x1b[<0;3001;4001M");
        assert_eq!(encode(usize::MAX, 0, TermMode::SGR_MOUSE), None);
    }
}
