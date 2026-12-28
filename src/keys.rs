//! Translates Windows key presses into the key codes VNC uses, with Mac modifiers.

use std::collections::HashMap;
use winit::event::ElementState;
use winit::keyboard::{Key, KeyCode, KeyLocation, NamedKey, PhysicalKey};

pub const CMD: u32 = 0xffe9; // "Alt" in VNC terms; macOS reads it as Command.
pub const OPTION: u32 = 0xffe7; // "Meta" in VNC terms; macOS reads it as Option.
pub const CONTROL: u32 = 0xffe3;
pub const SHIFT: u32 = 0xffe1;
pub const TAB: u32 = 0xff09;
pub const ESCAPE: u32 = 0xff1b;
pub const UP: u32 = 0xff52;
pub const SPACE: u32 = 0x20;

/// The parts of a key event that matter here, so tests don't need a real keyboard.
pub struct Press<'a> {
    pub physical: PhysicalKey,
    pub logical: &'a Key,
    pub text: Option<&'a str>,
    pub location: KeyLocation,
    pub state: ElementState,
}

#[derive(Default)]
pub struct KeyMapper {
    /// Left Ctrl acts as Command. Right Ctrl and the Windows key then act as Control.
    pub ctrl_is_command: bool,
    /// What we sent for each key that is down, so its release always matches.
    down: HashMap<PhysicalKey, u32>,
}

impl KeyMapper {
    /// Key codes to send, in order, with true for "pressed".
    pub fn map(&mut self, p: Press) -> Vec<(u32, bool)> {
        if p.state == ElementState::Released {
            return self.down.remove(&p.physical).map(|k| (k, false)).into_iter().collect();
        }
        if let Some(modifier) = self.modifier(&p) {
            return match modifier {
                Some(sym) if self.down.insert(p.physical, sym).is_none() => vec![(sym, true)],
                _ => vec![],
            };
        }

        // Use the typed text when there is some: it includes accents typed with dead keys.
        if !self.shortcut_held() {
            if let Some(text) = p.text.filter(|t| t.chars().all(|c| !c.is_control())) {
                let syms: Vec<u32> = text.chars().map(keysym).collect();
                if syms.len() > 1 {
                    return syms.iter().flat_map(|&s| [(s, true), (s, false)]).collect();
                }
                if let Some(&sym) = syms.first() {
                    return self.press(p.physical, sym);
                }
            }
        }
        let shift = self.down.values().any(|&s| s == SHIFT || s == SHIFT + 1);
        let sym = match p.logical {
            // With Caps Lock on, Ctrl+C arrives as "C", which a Mac would read as Shift+Cmd+C.
            Key::Character(c) if self.shortcut_held() && !shift => {
                c.chars().next().map(|c| keysym(c.to_lowercase().next().unwrap_or(c)))
            }
            Key::Character(c) => c.chars().next().map(keysym),
            Key::Named(NamedKey::Enter) if p.location == KeyLocation::Numpad => Some(0xff8d),
            Key::Named(n) => named(*n),
            _ => None,
        };
        sym.map_or(vec![], |s| self.press(p.physical, s))
    }

    /// Let go of everything, for when the window loses focus mid-press.
    pub fn release_all(&mut self) -> Vec<(u32, bool)> {
        self.down.drain().map(|(_, sym)| (sym, false)).collect()
    }

    pub fn command_held(&self) -> bool {
        self.down.values().any(|&s| s == CMD)
    }

    fn shortcut_held(&self) -> bool {
        self.down.values().any(|s| [CMD, OPTION, CONTROL, CONTROL + 1].contains(s))
    }

    fn press(&mut self, key: PhysicalKey, sym: u32) -> Vec<(u32, bool)> {
        match self.down.insert(key, sym) {
            // The character changed while the key was held, such as when Shift was let go.
            Some(old) if old != sym => vec![(old, false), (sym, true)],
            _ => vec![(sym, true)],
        }
    }

    /// None: not a modifier. Some(None): a modifier to swallow.
    fn modifier(&self, p: &Press) -> Option<Option<u32>> {
        let PhysicalKey::Code(code) = p.physical else { return None };
        let swap = self.ctrl_is_command;
        Some(match code {
            KeyCode::ShiftLeft => Some(SHIFT),
            KeyCode::ShiftRight => Some(SHIFT + 1),
            KeyCode::ControlLeft => Some(if swap { CMD } else { CONTROL }),
            KeyCode::ControlRight => Some(CONTROL + 1),
            KeyCode::SuperLeft | KeyCode::SuperRight => Some(if swap { CONTROL } else { CMD }),
            // AltGr types characters such as @ on many layouts; the text already includes it.
            KeyCode::AltRight if *p.logical == Key::Named(NamedKey::AltGraph) => None,
            KeyCode::AltLeft | KeyCode::AltRight => Some(OPTION),
            KeyCode::CapsLock => Some(0xffe5),
            _ => return None,
        })
    }
}

fn keysym(c: char) -> u32 {
    match c as u32 {
        latin @ (0x20..=0x7e | 0xa0..=0xff) => latin,
        other => 0x0100_0000 | other,
    }
}

fn named(k: NamedKey) -> Option<u32> {
    use NamedKey::*;
    Some(match k {
        Space => SPACE,
        Backspace => 0xff08,
        Tab => TAB,
        Enter => 0xff0d,
        Escape => ESCAPE,
        Delete => 0xffff,
        Home => 0xff50,
        ArrowLeft => 0xff51,
        ArrowUp => UP,
        ArrowRight => 0xff53,
        ArrowDown => 0xff54,
        PageUp => 0xff55,
        PageDown => 0xff56,
        End => 0xff57,
        Insert => 0xff63,
        F1 => 0xffbe,
        F2 => 0xffbf,
        F3 => 0xffc0,
        F4 => 0xffc1,
        F5 => 0xffc2,
        F6 => 0xffc3,
        F7 => 0xffc4,
        F8 => 0xffc5,
        F9 => 0xffc6,
        F10 => 0xffc7,
        _ => return None, // F11 and F12 control this app.
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ElementState::{Pressed, Released};

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    fn go(m: &mut KeyMapper, code: KeyCode, key: Key, text: Option<&str>, state: ElementState) -> Vec<(u32, bool)> {
        m.map(Press {
            physical: PhysicalKey::Code(code),
            logical: &key,
            text,
            location: KeyLocation::Standard,
            state,
        })
    }

    fn ctrl() -> Key {
        Key::Named(NamedKey::Control)
    }

    fn mapper(swap: bool) -> KeyMapper {
        KeyMapper { ctrl_is_command: swap, ..Default::default() }
    }

    #[test]
    fn ctrl_c_becomes_command_c() {
        let mut m = mapper(true);
        assert_eq!(go(&mut m, KeyCode::ControlLeft, ctrl(), None, Pressed), [(CMD, true)]);
        assert!(m.command_held());
        // Windows reports a control character as the text here; it must be ignored.
        assert_eq!(go(&mut m, KeyCode::KeyC, ch("c"), Some("\u{3}"), Pressed), [(0x63, true)]);
        assert_eq!(go(&mut m, KeyCode::KeyC, ch("c"), None, Released), [(0x63, false)]);
        assert_eq!(go(&mut m, KeyCode::ControlLeft, ctrl(), None, Released), [(CMD, false)]);
        assert!(!m.command_held());
    }

    #[test]
    fn caps_lock_does_not_add_shift_to_shortcuts() {
        let mut m = mapper(true);
        go(&mut m, KeyCode::ControlLeft, ctrl(), None, Pressed);
        assert_eq!(go(&mut m, KeyCode::KeyC, ch("C"), None, Pressed), [(0x63, true)]);
    }

    #[test]
    fn terminal_mode_keeps_ctrl_as_control() {
        let mut m = mapper(false);
        assert_eq!(go(&mut m, KeyCode::ControlLeft, ctrl(), None, Pressed), [(CONTROL, true)]);
        assert_eq!(
            go(&mut m, KeyCode::SuperLeft, Key::Named(NamedKey::Super), None, Pressed),
            [(CMD, true)]
        );
    }

    #[test]
    fn switching_modes_mid_press_still_releases_the_right_key() {
        let mut m = mapper(true);
        go(&mut m, KeyCode::ControlLeft, ctrl(), None, Pressed);
        m.ctrl_is_command = false;
        assert_eq!(go(&mut m, KeyCode::ControlLeft, ctrl(), None, Released), [(CMD, false)]);
    }

    #[test]
    fn altgr_types_symbols_without_pressing_option() {
        let mut m = mapper(true);
        let altgr = Key::Named(NamedKey::AltGraph);
        assert!(go(&mut m, KeyCode::AltRight, altgr, None, Pressed).is_empty());
        assert_eq!(go(&mut m, KeyCode::KeyQ, ch("@"), Some("@"), Pressed), [(0x40, true)]);
    }

    #[test]
    fn accents_and_other_scripts() {
        let mut m = mapper(true);
        assert_eq!(go(&mut m, KeyCode::KeyA, ch("a"), Some("á"), Pressed), [(0xe1, true)]);
        assert_eq!(go(&mut m, KeyCode::KeyB, ch("€"), Some("€"), Pressed), [(0x0100_20ac, true)]);
    }

    #[test]
    fn key_repeat_and_shift_changes() {
        let mut m = mapper(true);
        go(&mut m, KeyCode::KeyA, ch("A"), Some("A"), Pressed);
        assert_eq!(go(&mut m, KeyCode::KeyA, ch("A"), Some("A"), Pressed), [(0x41, true)]);
        assert_eq!(
            go(&mut m, KeyCode::KeyA, ch("a"), Some("a"), Pressed),
            [(0x41, false), (0x61, true)]
        );
    }

    #[test]
    fn nothing_stays_pressed_after_losing_focus() {
        let mut m = mapper(true);
        go(&mut m, KeyCode::ControlLeft, ctrl(), None, Pressed);
        go(&mut m, KeyCode::KeyC, ch("c"), None, Pressed);
        let mut up = m.release_all();
        up.sort();
        assert_eq!(up, [(0x63, false), (CMD, false)]);
        assert!(go(&mut m, KeyCode::KeyC, ch("c"), None, Released).is_empty());
    }
}
