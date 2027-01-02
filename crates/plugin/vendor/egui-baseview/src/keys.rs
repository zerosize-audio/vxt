//! Local patch (see README.md): keys that a host forwards, and which keys become text.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A key that comes both from the window and from the host within this time is one key.
pub const SAME_KEY: Duration = Duration::from_millis(8);

/// Shared bridge allowing host plugin wrappers (e.g. VST3 `IPlugView::onKeyDown`) to query
/// whether egui currently wants keyboard input and inject translated keyboard events when a host
/// intercepts keys before the native view receives them.
#[derive(Default)]
pub struct KeyboardBridge {
    wants_keyboard: AtomicBool,
    events: Mutex<Vec<egui::Event>>,
    last_push: Mutex<Option<Instant>>,
    last_native: Mutex<Option<Instant>>,
}

impl KeyboardBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn wants_keyboard(&self) -> bool {
        self.wants_keyboard.load(Ordering::Acquire)
    }

    pub(crate) fn set_wants_keyboard(&self, wants: bool) {
        self.wants_keyboard.store(wants, Ordering::Release);
    }

    pub fn push_events(&self, mut new_events: Vec<egui::Event>) {
        if new_events.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.events.lock() {
            guard.append(&mut new_events);
        }
        if let Ok(mut ts) = self.last_push.lock() {
            *ts = Some(Instant::now());
        }
    }

    pub(crate) fn pushed_within(&self, window: Duration) -> bool {
        self.last_push
            .lock()
            .ok()
            .and_then(|ts| *ts)
            .is_some_and(|t| t.elapsed() < window)
    }

    /// Records that the window's own key path handled a key, so a bridged copy of the same key is
    /// dropped when it arrives within the same event tick.
    pub(crate) fn mark_native_key(&self) {
        if let Ok(mut ts) = self.last_native.lock() {
            *ts = Some(Instant::now());
        }
    }

    /// Whether the window's own key path handled a key within `window`.
    pub fn native_key_within(&self, window: Duration) -> bool {
        self.last_native
            .lock()
            .ok()
            .and_then(|ts| *ts)
            .is_some_and(|t| t.elapsed() < window)
    }

    /// Drops queued text and paste events, so a character typed while a field was active cannot
    /// land in a field that gets focus later.
    pub(crate) fn discard_text(&self) {
        if let Ok(mut guard) = self.events.lock() {
            guard.retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)));
        }
    }

    /// Whether events wait for the next frame.
    pub(crate) fn has_events(&self) -> bool {
        self.events.lock().is_ok_and(|events| !events.is_empty())
    }

    pub(crate) fn drain(&self, out: &mut Vec<egui::Event>) -> bool {
        if let Ok(mut guard) = self.events.lock() {
            if guard.is_empty() {
                return false;
            }
            out.append(&mut guard);
            true
        } else {
            false
        }
    }
}

/// Whether a native key event should mark the bridge. Only a press of a key egui gets (a character,
/// or a key `translate_virtual_key` maps) counts. Modifier-only events and key releases do not, so a
/// Shift press cannot make the bridge drop a letter the host forwards a moment later.
pub(crate) fn marks_native_key(pressed: bool, key: &keyboard_types::Key) -> bool {
    pressed
        && (matches!(key, keyboard_types::Key::Character(_))
            || crate::translate::translate_virtual_key(key).is_some())
}

/// Whether a key from the window's own path adds its text: only when egui wants the keyboard and
/// neither Control nor Command is held.
pub(crate) fn pushes_text(egui_wants_keyboard: bool, ctrl: bool, command: bool) -> bool {
    egui_wants_keyboard && !ctrl && !command
}

/// A Command+V press that came through the bridge becomes a paste of the clipboard text. The
/// clipboard is read only when such a press is present.
pub(crate) fn bridged_paste(
    events: &[egui::Event],
    clipboard: impl FnOnce() -> Option<String>,
) -> Option<egui::Event> {
    let command_v_pressed = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::V,
                pressed: true,
                modifiers,
                ..
            } if modifiers.command
        )
    });
    if !command_v_pressed {
        return None;
    }
    clipboard().map(egui::Event::Paste)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_v(pressed: bool, command: bool) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::V,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers {
                command,
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_bridged_key_is_drained_once() {
        let bridge = KeyboardBridge::new();
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        let mut out = Vec::new();
        assert!(bridge.drain(&mut out));
        assert_eq!(out.len(), 1);
        assert!(!bridge.drain(&mut Vec::new()));
    }

    #[test]
    fn wants_keyboard_round_trips() {
        let bridge = KeyboardBridge::new();
        assert!(!bridge.wants_keyboard());
        bridge.set_wants_keyboard(true);
        assert!(bridge.wants_keyboard());
        bridge.set_wants_keyboard(false);
        assert!(!bridge.wants_keyboard());
    }

    #[test]
    fn pushed_within_reports_a_recent_push() {
        let bridge = KeyboardBridge::new();
        assert!(!bridge.pushed_within(Duration::from_secs(1)));
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(bridge.pushed_within(Duration::from_secs(1)));
        assert!(!bridge.pushed_within(Duration::ZERO));
    }

    #[test]
    fn a_bridged_command_v_press_pastes_the_clipboard() {
        let paste = bridged_paste(&[command_v(true, true)], || Some("hi".into()));
        assert_eq!(paste, Some(egui::Event::Paste("hi".into())));
    }

    #[test]
    fn a_v_without_command_or_a_release_does_not_paste() {
        let clipboard = || -> Option<String> { panic!("the clipboard must not be read") };
        assert_eq!(bridged_paste(&[command_v(true, false)], clipboard), None);
        assert_eq!(bridged_paste(&[command_v(false, true)], clipboard), None);
    }

    #[test]
    fn an_empty_clipboard_gives_no_paste() {
        assert_eq!(bridged_paste(&[command_v(true, true)], || None), None);
    }

    #[test]
    fn the_bridge_keeps_a_native_key_time_apart_from_a_push_time() {
        let bridge = KeyboardBridge::new();
        bridge.mark_native_key();
        assert!(bridge.native_key_within(Duration::from_secs(1)));
        assert!(!bridge.pushed_within(Duration::from_secs(1)));

        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(bridge.pushed_within(Duration::from_secs(1)));
        assert!(bridge.native_key_within(Duration::from_secs(1)));
    }

    #[test]
    fn a_push_is_not_a_native_key() {
        let bridge = KeyboardBridge::new();
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(!bridge.native_key_within(Duration::from_secs(1)));
    }

    #[test]
    fn discarding_text_keeps_the_other_events() {
        let bridge = KeyboardBridge::new();
        let key = egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        bridge.push_events(vec![
            egui::Event::Text("a".into()),
            key.clone(),
            egui::Event::Paste("x".into()),
        ]);
        bridge.discard_text();
        let mut out = Vec::new();
        assert!(bridge.drain(&mut out));
        assert_eq!(out, vec![key]);
    }

    #[test]
    fn text_is_pushed_only_into_a_wanted_field_with_no_command_held() {
        assert!(pushes_text(true, false, false));
        assert!(!pushes_text(false, false, false));
        assert!(!pushes_text(true, true, false));
        assert!(!pushes_text(true, false, true));
    }

    #[test]
    fn only_a_native_key_press_that_egui_gets_marks_the_bridge() {
        let shift = keyboard_types::Key::Named(keyboard_types::NamedKey::Shift);
        let a = keyboard_types::Key::Character("a".into());
        assert!(!marks_native_key(true, &shift));
        assert!(marks_native_key(true, &a));
        assert!(!marks_native_key(false, &a));
    }
}
