//! Keys that a VST3 host hands to the plugin rather than to its window, as some do with the keys that are
//! shortcuts of theirs.

use egui::{Event, Key, Modifiers};
use nice_plug_egui::{KeyboardBridge, SAME_KEY};

/// Handle a key the host forwarded through `IPlugView::onKeyDown` / `onKeyUp`. Returns whether the
/// host's key is consumed. Only the events that should reach egui are pushed.
pub(crate) fn forward_key(
    bridge: &KeyboardBridge,
    key: u16,
    key_code: i16,
    modifiers: i16,
    pressed: bool,
) -> bool {
    let events = translate_vst3_key(key, key_code, modifiers, pressed);
    let native_handled = bridge.native_key_within(SAME_KEY);
    let (forwarded, consumed) = forward_decision(events, bridge.wants_keyboard(), native_handled);
    if !forwarded.is_empty() {
        bridge.push_events(forwarded);
    }
    consumed
}

/// Which translated events a forwarded key adds to egui, and whether the host's key is consumed.
/// A key the window's own path already gave to egui adds nothing. With no field active only the
/// `Key` event goes in, so Escape and similar keys still reach egui, and no text or clipboard event
/// is added. With a field active the key is consumed and all of its events go in.
fn forward_decision(
    events: Vec<Event>,
    wants_keyboard: bool,
    native_handled: bool,
) -> (Vec<Event>, bool) {
    if native_handled {
        return (Vec::new(), wants_keyboard);
    }
    if wants_keyboard {
        let consumed = !events.is_empty();
        return (events, consumed);
    }
    let keys = events
        .into_iter()
        .filter(|event| matches!(event, Event::Key { .. }))
        .collect();
    (keys, false)
}

/// Translate Steinberg VST3 `IPlugView::onKeyDown` / `onKeyUp` arguments into `egui::Event`s, for
/// this platform.
fn translate_vst3_key(key: u16, key_code: i16, modifiers: i16, pressed: bool) -> Vec<Event> {
    translate_vst3_key_for(key, key_code, modifiers, pressed, cfg!(target_os = "macos"))
}

/// The egui modifiers for VST3's modifier bits: shift 1, alt 2, bit 4 and bit 8. On macOS bit 4 is
/// Command and bit 8 is Control. Elsewhere bit 4 is Control, which egui's `command` follows, and
/// bit 8 (the Windows key) is ignored.
fn vst3_modifiers(modifiers: i16, mac: bool) -> Modifiers {
    let bit = |n: i16| (modifiers & n) != 0;
    let (ctrl, cmd) = if mac {
        (bit(8), bit(4))
    } else {
        (bit(4), false)
    };
    Modifiers {
        alt: bit(2),
        ctrl,
        shift: bit(1),
        mac_cmd: mac && cmd,
        command: if mac { cmd } else { ctrl },
    }
}

#[allow(clippy::too_many_lines, reason = "one table of keys")]
fn translate_vst3_key_for(
    key: u16,
    key_code: i16,
    modifiers: i16,
    pressed: bool,
    mac: bool,
) -> Vec<Event> {
    let egui_mods = vst3_modifiers(modifiers, mac);

    let mut out = Vec::new();
    // Control characters and the private-use range (macOS sends function and arrow keys there) are
    // not text.
    let ch = char::from_u32(u32::from(key))
        .filter(|&c| !c.is_control() && !('\u{E000}'..='\u{F8FF}').contains(&c));

    let egui_key = match key_code {
        1 => Some(Key::Backspace),      // KEY_BACK
        2 => Some(Key::Tab),            // KEY_TAB
        4 | 19 => Some(Key::Enter),     // KEY_RETURN | KEY_ENTER
        6 => Some(Key::Escape),         // KEY_ESCAPE
        7 => Some(Key::Space),          // KEY_SPACE
        8 | 16 => Some(Key::PageDown),  // KEY_NEXT | KEY_PAGEDOWN
        9 => Some(Key::End),            // KEY_END
        10 => Some(Key::Home),          // KEY_HOME
        11 => Some(Key::ArrowLeft),
        12 => Some(Key::ArrowUp),
        13 => Some(Key::ArrowRight),
        14 => Some(Key::ArrowDown),
        15 => Some(Key::PageUp),
        21 => Some(Key::Insert),
        22 => Some(Key::Delete),
        24 => Some(Key::Num0),
        25 => Some(Key::Num1),
        26 => Some(Key::Num2),
        27 => Some(Key::Num3),
        28 => Some(Key::Num4),
        29 => Some(Key::Num5),
        30 => Some(Key::Num6),
        31 => Some(Key::Num7),
        32 => Some(Key::Num8),
        33 => Some(Key::Num9),
        35 => Some(Key::Plus),
        37 => Some(Key::Minus),
        38 => Some(Key::Period),
        39 => Some(Key::Slash),
        _ => ch.and_then(|c| match c.to_ascii_lowercase() {
            ' ' => Some(Key::Space),
            '-' => Some(Key::Minus),
            '+' => Some(Key::Plus),
            '=' => Some(Key::Equals),
            '.' => Some(Key::Period),
            ',' => Some(Key::Comma),
            '/' => Some(Key::Slash),
            ';' => Some(Key::Semicolon),
            ':' => Some(Key::Colon),
            '0' => Some(Key::Num0),
            '1' => Some(Key::Num1),
            '2' => Some(Key::Num2),
            '3' => Some(Key::Num3),
            '4' => Some(Key::Num4),
            '5' => Some(Key::Num5),
            '6' => Some(Key::Num6),
            '7' => Some(Key::Num7),
            '8' => Some(Key::Num8),
            '9' => Some(Key::Num9),
            'a' => Some(Key::A),
            'b' => Some(Key::B),
            'c' => Some(Key::C),
            'd' => Some(Key::D),
            'e' => Some(Key::E),
            'f' => Some(Key::F),
            'g' => Some(Key::G),
            'h' => Some(Key::H),
            'i' => Some(Key::I),
            'j' => Some(Key::J),
            'k' => Some(Key::K),
            'l' => Some(Key::L),
            'm' => Some(Key::M),
            'n' => Some(Key::N),
            'o' => Some(Key::O),
            'p' => Some(Key::P),
            'q' => Some(Key::Q),
            'r' => Some(Key::R),
            's' => Some(Key::S),
            't' => Some(Key::T),
            'u' => Some(Key::U),
            'v' => Some(Key::V),
            'w' => Some(Key::W),
            'x' => Some(Key::X),
            'y' => Some(Key::Y),
            'z' => Some(Key::Z),
            _ => None,
        }),
    };

    if let Some(ek) = egui_key {
        out.push(Event::Key {
            key: ek,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui_mods,
        });
    }

    if pressed && !egui_mods.ctrl && !egui_mods.command {
        let text_ch = ch.or_else(|| match key_code {
            7 => Some(' '),
            24..=33 => char::from_digit(u32::from(key_code.unsigned_abs() - 24), 10),
            35 => Some('+'),
            37 => Some('-'),
            38 => Some('.'),
            39 => Some('/'),
            _ => None,
        });
        if let Some(c) = text_ch {
            out.push(Event::Text(c.to_string()));
        }
    } else if pressed && egui_mods.command {
        match ch.map(|c| c.to_ascii_lowercase()) {
            Some('x') => out.push(Event::Cut),
            Some('c') => out.push(Event::Copy),
            _ => {}
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // VST3 modifier bits: shift 1, alt 2, bit 4 (Command on macOS, Control elsewhere), bit 8.
    const SHIFT: i16 = 1;
    #[cfg(target_os = "macos")]
    const CMD: i16 = 4;

    #[test]
    fn a_digit_key_gives_the_digit_and_its_text() {
        let events = translate_vst3_key('7' as u16, 0, 0, true);
        assert!(matches!(
            events[0],
            Event::Key { key: Key::Num7, pressed: true, .. }
        ));
        assert_eq!(events[1], Event::Text("7".into()));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn backspace_is_a_key_without_text() {
        let events = translate_vst3_key(0, 1, 0, true);
        assert!(matches!(events[0], Event::Key { key: Key::Backspace, .. }));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn a_shifted_letter_gives_the_letter_with_shift_and_its_text() {
        let events = translate_vst3_key('A' as u16, 0, SHIFT, true);
        match &events[0] {
            Event::Key { key, modifiers, .. } => {
                assert_eq!(*key, Key::A);
                assert!(modifiers.shift);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], Event::Text("A".into()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_c_on_mac_copies_and_has_no_text() {
        let events = translate_vst3_key('c' as u16, 0, CMD, true);
        match &events[0] {
            Event::Key { key, modifiers, .. } => {
                assert_eq!(*key, Key::C);
                assert!(modifiers.command && modifiers.mac_cmd);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], Event::Copy);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn a_key_release_gives_the_key_unpressed_and_no_text() {
        let events = translate_vst3_key('7' as u16, 31, 0, false);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            Event::Key { key: Key::Num7, pressed: false, .. }
        ));
    }

    #[test]
    fn key_code_4_is_enter() {
        let events = translate_vst3_key(0, 4, 0, true);
        assert!(matches!(events[0], Event::Key { key: Key::Enter, .. }));
    }

    #[test]
    fn off_mac_bit_4_is_control_so_ctrl_c_copies_without_text() {
        // Off macOS, VST3 bit 4 is the Control key.
        let events = translate_vst3_key_for('c' as u16, 0, 4, true, false);
        match &events[0] {
            Event::Key { key, modifiers, .. } => {
                assert_eq!(*key, Key::C);
                assert!(modifiers.ctrl && modifiers.command && !modifiers.mac_cmd);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], Event::Copy);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn off_mac_bit_8_is_ignored() {
        let m = vst3_modifiers(8, false);
        assert!(!m.ctrl && !m.command && !m.mac_cmd);
    }

    #[test]
    fn mac_maps_bit_4_to_command_and_bit_8_to_ctrl() {
        let both = vst3_modifiers(4 | 8, true);
        assert!(both.mac_cmd && both.command && both.ctrl);
        let ctrl_only = vst3_modifiers(8, true);
        assert!(ctrl_only.ctrl && !ctrl_only.command && !ctrl_only.mac_cmd);
    }

    #[test]
    fn a_private_use_character_is_not_text() {
        // macOS sends function and arrow keys as private-use characters.
        let events = translate_vst3_key(0xF704, 40, 0, true);
        assert!(events.is_empty());
    }

    #[test]
    fn a_control_character_is_not_text() {
        let events = translate_vst3_key(7, 0, 0, true);
        assert!(events.iter().all(|e| !matches!(e, Event::Text(_))));
    }

    #[test]
    fn with_no_field_active_only_the_key_is_forwarded() {
        let events = translate_vst3_key('a' as u16, 0, 0, true);
        let (forwarded, consumed) = forward_decision(events, false, false);
        assert!(!consumed);
        assert_eq!(forwarded.len(), 1);
        assert!(matches!(forwarded[0], Event::Key { key: Key::A, .. }));
    }

    #[test]
    fn with_a_field_active_the_key_and_text_are_forwarded_and_consumed() {
        let events = translate_vst3_key('a' as u16, 0, 0, true);
        let (forwarded, consumed) = forward_decision(events.clone(), true, false);
        assert!(consumed);
        assert_eq!(forwarded, events);
    }

    #[test]
    fn a_key_the_native_view_already_handled_is_not_pushed_again() {
        let events = translate_vst3_key('a' as u16, 0, 0, true);
        assert_eq!(forward_decision(events.clone(), true, true), (Vec::new(), true));
        assert_eq!(forward_decision(events, false, true), (Vec::new(), false));
    }

    #[test]
    fn nothing_to_forward_is_not_consumed() {
        assert_eq!(forward_decision(Vec::new(), true, false), (Vec::new(), false));
    }
}
