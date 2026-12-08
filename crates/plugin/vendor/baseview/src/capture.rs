//! Patched in by vxt-plugin (see crates/plugin/README.md, issue #4): which mouse buttons the window
//! believes are down, and so whether it should hold the mouse capture.
//!
//! The Windows backend captures the mouse on a button down and releases it when the last button
//! comes up. It used a bare counter, and when the capture was taken away mid-drag (another window's
//! `SetCapture`, a menu, Alt-Tab, `WM_CANCELMODE`) the button up went elsewhere: the counter never
//! returned to 0, every later click captured the mouse again and never released it, and the host's
//! window could no longer be moved or clicked. Tracking the buttons themselves lets the window forget
//! them when it loses the capture, and tell the handler which ones to release so a drag ends.
//! Platform-independent so it is tested on every platform; the Win32 calls stay in `win/window.rs`.

use crate::MouseButton;

/// The buttons this window has seen go down and not yet come up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PressedButtons(u8);

const BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Middle,
    MouseButton::Right,
    MouseButton::Back,
    MouseButton::Forward,
];

fn bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 4,
        MouseButton::Back => 8,
        MouseButton::Forward => 16,
        MouseButton::Other(_) => 0,
    }
}

impl PressedButtons {
    /// `button` went down; the caller takes the capture.
    pub(crate) fn press(&mut self, button: MouseButton) {
        self.0 |= bit(button);
    }

    /// `button` came up. Returns whether to release the capture: no button is down any more. A
    /// release of a button not seen going down (it was pressed outside) changes nothing.
    pub(crate) fn release(&mut self, button: MouseButton) -> bool {
        self.0 &= !bit(button);
        self.0 == 0
    }

    /// The window lost the capture: forget the buttons down and return them, to be released to the
    /// handler (they will not come up at this window).
    pub(crate) fn capture_lost(&mut self) -> PressedButtons {
        std::mem::take(self)
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn buttons(self) -> impl Iterator<Item = MouseButton> {
        BUTTONS.iter().copied().filter(move |&button| self.0 & bit(button) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost(pressed: &mut PressedButtons) -> Vec<MouseButton> {
        pressed.capture_lost().buttons().collect()
    }

    #[test]
    fn losing_the_capture_mid_drag_releases_the_button() {
        let mut pressed = PressedButtons::default();
        pressed.press(MouseButton::Left);
        assert_eq!(lost(&mut pressed), [MouseButton::Left]);
        assert!(pressed.is_empty());
        assert!(lost(&mut pressed).is_empty(), "a second loss releases nothing");
    }

    #[test]
    fn only_the_buttons_still_down_are_released() {
        let mut pressed = PressedButtons::default();
        pressed.press(MouseButton::Left);
        pressed.press(MouseButton::Right);
        assert!(!pressed.release(MouseButton::Right), "Left is still down, keep the capture");
        assert_eq!(lost(&mut pressed), [MouseButton::Left]);
    }

    /// `ReleaseCapture` sends `WM_CAPTURECHANGED` to the window itself; by then the state says
    /// nothing is down, so no second release is sent.
    #[test]
    fn a_normal_click_releases_the_capture_and_nothing_else() {
        let mut pressed = PressedButtons::default();
        pressed.press(MouseButton::Left);
        assert!(pressed.release(MouseButton::Left));
        assert!(lost(&mut pressed).is_empty());
    }

    #[test]
    fn a_release_without_a_press_does_not_underflow() {
        let mut pressed = PressedButtons::default();
        assert!(pressed.release(MouseButton::Left));
        assert!(pressed.is_empty());
        assert!(lost(&mut pressed).is_empty());
        pressed.press(MouseButton::Right);
        assert!(!pressed.release(MouseButton::Left), "Right is still down");
        assert_eq!(lost(&mut pressed), [MouseButton::Right]);
    }

    #[test]
    fn a_press_after_a_lost_capture_works_normally() {
        let mut pressed = PressedButtons::default();
        pressed.press(MouseButton::Left);
        assert_eq!(lost(&mut pressed), [MouseButton::Left]);
        pressed.press(MouseButton::Left);
        assert!(!pressed.is_empty());
        assert!(pressed.release(MouseButton::Left), "the click releases the capture again");
        assert!(pressed.is_empty());
    }

    #[test]
    fn a_second_button_during_a_drag_keeps_the_capture() {
        let mut pressed = PressedButtons::default();
        pressed.press(MouseButton::Left);
        pressed.press(MouseButton::Middle);
        pressed.press(MouseButton::Left);
        assert!(!pressed.release(MouseButton::Left));
        assert!(pressed.release(MouseButton::Middle));
    }

    #[test]
    fn every_button_is_tracked() {
        let mut pressed = PressedButtons::default();
        for button in BUTTONS {
            pressed.press(button);
        }
        pressed.press(MouseButton::Other(7));
        assert_eq!(lost(&mut pressed), BUTTONS);
    }
}
