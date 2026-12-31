//! An [`Editor`] implementation for egui.

use crate::egui::Vec2;
use crate::egui::ViewportCommand;
use crate::EguiState;
use baseview::gl::GlConfig;
use baseview::PhySize;
use baseview::{Size, WindowHandle, WindowOpenOptions, WindowScalePolicy};
use crossbeam::atomic::AtomicCell;
use egui_baseview::egui::{Context, Event as EguiEvent, Key as EguiKey, Modifiers as EguiModifiers, Ui};
use egui_baseview::{EguiWindow, KeyboardBridge};
use nih_plug::prelude::{Editor, GuiContext, ParamSetter, ParentWindowHandle};
use parking_lot::RwLock;
use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// An [`Editor`] implementation that calls an egui draw loop.
pub(crate) struct EguiEditor<T> {
    pub(crate) egui_state: Arc<EguiState>,
    /// The plugin's state. This is kept in between editor openenings.
    pub(crate) user_state: Arc<RwLock<T>>,

    /// The user's build function. Applied once at the start of the application.
    pub(crate) build: Arc<dyn Fn(&Context, &mut T) + 'static + Send + Sync>,
    /// The user's update function.
    pub(crate) update: Arc<dyn Fn(&mut Ui, &ParamSetter, &mut T) + 'static + Send + Sync>,

    /// The scaling factor reported by the host, if any. On macOS this will never be set and we
    /// should use the system scaling factor instead.
    pub(crate) scaling_factor: AtomicCell<Option<f32>>,

    /// Shared keyboard bridge for host-forwarded VST3 `onKeyDown` / `onKeyUp` events.
    pub(crate) keyboard_bridge: Arc<KeyboardBridge>,
}

/// This version of `baseview` uses a different version of `raw_window_handle than NIH-plug, so we
/// need to adapt it ourselves.
struct ParentWindowHandleAdapter(nih_plug::editor::ParentWindowHandle);

unsafe impl HasRawWindowHandle for ParentWindowHandleAdapter {
    fn raw_window_handle(&self) -> RawWindowHandle {
        match self.0 {
            ParentWindowHandle::X11Window(window) => {
                let mut handle = raw_window_handle::XcbWindowHandle::empty();
                handle.window = window;
                RawWindowHandle::Xcb(handle)
            }
            ParentWindowHandle::AppKitNsView(ns_view) => {
                let mut handle = raw_window_handle::AppKitWindowHandle::empty();
                handle.ns_view = ns_view;
                RawWindowHandle::AppKit(handle)
            }
            ParentWindowHandle::Win32Hwnd(hwnd) => {
                let mut handle = raw_window_handle::Win32WindowHandle::empty();
                handle.hwnd = hwnd;
                RawWindowHandle::Win32(handle)
            }
        }
    }
}

impl<T> Editor for EguiEditor<T>
where
    T: 'static + Send + Sync,
{
    fn spawn(
        &self,
        parent: ParentWindowHandle,
        context: Arc<dyn GuiContext>,
    ) -> Box<dyn std::any::Any + Send> {
        let build = self.build.clone();
        let update = self.update.clone();
        let state = self.user_state.clone();
        let egui_state = self.egui_state.clone();

        let (unscaled_width, unscaled_height) = self.egui_state.size();
        let scaling_factor = self.scaling_factor.load();
        let window = EguiWindow::open_parented_with_bridge(
            &ParentWindowHandleAdapter(parent),
            WindowOpenOptions {
                title: String::from("egui window"),
                // Baseview should be doing the DPI scaling for us
                size: Size::new(unscaled_width as f64, unscaled_height as f64),
                // NOTE: For some reason passing 1.0 here causes the UI to be scaled on macOS but
                //       not the mouse events.
                scale: scaling_factor
                    .map(|factor| WindowScalePolicy::ScaleFactor(factor as f64))
                    .unwrap_or(WindowScalePolicy::SystemScaleFactor),

                #[cfg(feature = "opengl")]
                gl_config: Some(GlConfig {
                    version: (3, 2),
                    red_bits: 8,
                    blue_bits: 8,
                    green_bits: 8,
                    alpha_bits: 8,
                    depth_bits: 24,
                    stencil_bits: 8,
                    samples: None,
                    srgb: true,
                    double_buffer: true,
                    // vxt-plugin: off on Windows, where Intel's OpenGL driver busy-waits for the
                    // vertical blank in `SwapBuffers` and takes most of a core on the host's UI
                    // thread. baseview's 15 ms frame timer paces the frames there.
                    vsync: !cfg!(windows),
                    ..Default::default()
                }),
            },
            Default::default(),
            Some(self.keyboard_bridge.clone()),
            state,
            move |egui_ctx, _queue, state| build(egui_ctx, &mut state.write()),
            move |ui, queue, state| {
                let egui_ctx = &ui.ctx().clone();
                let setter = ParamSetter::new(context.as_ref());

                // If the window was requested to resize
                if let Some(new_size) = egui_state.requested_size.load() {
                    // Ask the plugin host to resize to self.size(). The request stays pending
                    // until the host has answered: the host reads the new size through
                    // `Editor::size()`, which returns the pending request while there is one
                    // (upstream cleared it first, so the host was asked for the old size).
                    if context.request_resize() {
                        // Resize the content of egui window. The queue takes physical pixels
                        // (egui-baseview derives the screen rect and the GL viewport from them),
                        // so the logical size is scaled by the display's pixels per point.
                        // The display's own scale, without the UI's zoom: the window's size is
                        // in the host's logical points.
                        let ppp = egui_ctx.pixels_per_point() / egui_ctx.zoom_factor();
                        let physical = |logical: u32| (logical as f32 * ppp).round() as u32;
                        queue.resize(PhySize::new(physical(new_size.0), physical(new_size.1)));
                        // egui counts the inner size in zoomed points. An update that changes the
                        // zoom asks for the size again, at the new zoom.
                        egui_ctx.send_viewport_cmd(ViewportCommand::InnerSize(
                            Vec2::new(new_size.0 as f32, new_size.1 as f32)
                                / egui_ctx.zoom_factor(),
                        ));

                        // Update the state
                        egui_state.size.store(new_size);
                    }
                    egui_state.requested_size.store(None);
                }

                // For now, just always redraw. Most plugin GUIs have meters, and those almost always
                // need a redraw. Later we can try to be a bit more sophisticated about this. Without
                // this we would also have a blank GUI when it gets first opened because most DAWs open
                // their GUI while the window is still unmapped.
                egui_ctx.request_repaint();
                (update)(ui, &setter, &mut state.write());
            },
        );

        self.egui_state.open.store(true, Ordering::Release);
        Box::new(EguiEditorHandle {
            egui_state: self.egui_state.clone(),
            window,
        })
    }

    /// Size of the editor window
    fn size(&self) -> (u32, u32) {
        let new_size = self.egui_state.requested_size.load();
        // This method will be used to ask the host for new size.
        // If the editor is currently being resized and new size hasn't been consumed and set yet, return new requested size.
        if let Some(new_size) = new_size {
            new_size
        } else {
            self.egui_state.size()
        }
    }

    fn set_scale_factor(&self, factor: f32) -> bool {
        // If the editor is currently open then the host must not change the current HiDPI scale as
        // we don't have a way to handle that. Ableton Live does this.
        if self.egui_state.is_open() {
            return false;
        }

        self.scaling_factor.store(Some(factor));
        true
    }

    fn param_value_changed(&self, _id: &str, _normalized_value: f32) {
        // As mentioned above, for now we'll always force a redraw to allow meter widgets to work
        // correctly. In the future we can use an `Arc<AtomicBool>` and only force a redraw when
        // that boolean is set.
    }

    fn param_modulation_changed(&self, _id: &str, _modulation_offset: f32) {}

    fn param_values_changed(&self) {
        // Same
    }

    fn on_key_down(&self, key: u16, key_code: i16, modifiers: i16) -> bool {
        forward_key(&self.keyboard_bridge, key, key_code, modifiers, true)
    }

    fn on_key_up(&self, key: u16, key_code: i16, modifiers: i16) -> bool {
        forward_key(&self.keyboard_bridge, key, key_code, modifiers, false)
    }
}

/// Handle a key the host forwarded through `IPlugView::onKeyDown` / `onKeyUp`. Returns whether the
/// host's key is consumed. Only the events that should reach egui are pushed.
fn forward_key(
    bridge: &KeyboardBridge,
    key: u16,
    key_code: i16,
    modifiers: i16,
    pressed: bool,
) -> bool {
    let events = translate_vst3_key(key, key_code, modifiers, pressed);
    let native_handled = bridge.native_key_within(Duration::from_millis(8));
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
    events: Vec<EguiEvent>,
    wants_keyboard: bool,
    native_handled: bool,
) -> (Vec<EguiEvent>, bool) {
    if native_handled {
        return (Vec::new(), wants_keyboard);
    }
    if wants_keyboard {
        let consumed = !events.is_empty();
        return (events, consumed);
    }
    let keys = events
        .into_iter()
        .filter(|event| matches!(event, EguiEvent::Key { .. }))
        .collect();
    (keys, false)
}

/// Translate Steinberg VST3 `IPlugView::onKeyDown` / `onKeyUp` arguments into `egui::Event`s, for
/// this platform.
fn translate_vst3_key(key: u16, key_code: i16, modifiers: i16, pressed: bool) -> Vec<EguiEvent> {
    translate_vst3_key_for(key, key_code, modifiers, pressed, cfg!(target_os = "macos"))
}

/// The egui modifiers for VST3's modifier bits: shift 1, alt 2, bit 4 and bit 8. On macOS bit 4 is
/// Command and bit 8 is Control. Elsewhere bit 4 is Control, which egui's `command` follows, and
/// bit 8 (the Windows key) is ignored.
fn vst3_modifiers(modifiers: i16, mac: bool) -> EguiModifiers {
    let bit = |n: i16| (modifiers & n) != 0;
    let (ctrl, cmd) = if mac {
        (bit(8), bit(4))
    } else {
        (bit(4), false)
    };
    EguiModifiers {
        alt: bit(2),
        ctrl,
        shift: bit(1),
        mac_cmd: mac && cmd,
        command: if mac { cmd } else { ctrl },
    }
}

fn translate_vst3_key_for(
    key: u16,
    key_code: i16,
    modifiers: i16,
    pressed: bool,
    mac: bool,
) -> Vec<EguiEvent> {
    let egui_mods = vst3_modifiers(modifiers, mac);

    let mut out = Vec::new();
    // Control characters and the private-use range (macOS sends function and arrow keys there) are
    // not text.
    let ch = char::from_u32(key as u32)
        .filter(|&c| !c.is_control() && !('\u{E000}'..='\u{F8FF}').contains(&c));

    let egui_key = match key_code {
        1 => Some(EguiKey::Backspace),      // KEY_BACK
        2 => Some(EguiKey::Tab),            // KEY_TAB
        4 | 19 => Some(EguiKey::Enter),     // KEY_RETURN | KEY_ENTER
        6 => Some(EguiKey::Escape),         // KEY_ESCAPE
        7 => Some(EguiKey::Space),          // KEY_SPACE
        8 | 16 => Some(EguiKey::PageDown),  // KEY_NEXT | KEY_PAGEDOWN
        9 => Some(EguiKey::End),            // KEY_END
        10 => Some(EguiKey::Home),          // KEY_HOME
        11 => Some(EguiKey::ArrowLeft),
        12 => Some(EguiKey::ArrowUp),
        13 => Some(EguiKey::ArrowRight),
        14 => Some(EguiKey::ArrowDown),
        15 => Some(EguiKey::PageUp),
        21 => Some(EguiKey::Insert),
        22 => Some(EguiKey::Delete),
        24 => Some(EguiKey::Num0),
        25 => Some(EguiKey::Num1),
        26 => Some(EguiKey::Num2),
        27 => Some(EguiKey::Num3),
        28 => Some(EguiKey::Num4),
        29 => Some(EguiKey::Num5),
        30 => Some(EguiKey::Num6),
        31 => Some(EguiKey::Num7),
        32 => Some(EguiKey::Num8),
        33 => Some(EguiKey::Num9),
        35 => Some(EguiKey::Plus),
        37 => Some(EguiKey::Minus),
        38 => Some(EguiKey::Period),
        39 => Some(EguiKey::Slash),
        _ => ch.and_then(|c| match c.to_ascii_lowercase() {
            ' ' => Some(EguiKey::Space),
            '-' => Some(EguiKey::Minus),
            '+' => Some(EguiKey::Plus),
            '=' => Some(EguiKey::Equals),
            '.' => Some(EguiKey::Period),
            ',' => Some(EguiKey::Comma),
            '/' => Some(EguiKey::Slash),
            ';' => Some(EguiKey::Semicolon),
            ':' => Some(EguiKey::Colon),
            '0' => Some(EguiKey::Num0),
            '1' => Some(EguiKey::Num1),
            '2' => Some(EguiKey::Num2),
            '3' => Some(EguiKey::Num3),
            '4' => Some(EguiKey::Num4),
            '5' => Some(EguiKey::Num5),
            '6' => Some(EguiKey::Num6),
            '7' => Some(EguiKey::Num7),
            '8' => Some(EguiKey::Num8),
            '9' => Some(EguiKey::Num9),
            'a' => Some(EguiKey::A),
            'b' => Some(EguiKey::B),
            'c' => Some(EguiKey::C),
            'd' => Some(EguiKey::D),
            'e' => Some(EguiKey::E),
            'f' => Some(EguiKey::F),
            'g' => Some(EguiKey::G),
            'h' => Some(EguiKey::H),
            'i' => Some(EguiKey::I),
            'j' => Some(EguiKey::J),
            'k' => Some(EguiKey::K),
            'l' => Some(EguiKey::L),
            'm' => Some(EguiKey::M),
            'n' => Some(EguiKey::N),
            'o' => Some(EguiKey::O),
            'p' => Some(EguiKey::P),
            'q' => Some(EguiKey::Q),
            'r' => Some(EguiKey::R),
            's' => Some(EguiKey::S),
            't' => Some(EguiKey::T),
            'u' => Some(EguiKey::U),
            'v' => Some(EguiKey::V),
            'w' => Some(EguiKey::W),
            'x' => Some(EguiKey::X),
            'y' => Some(EguiKey::Y),
            'z' => Some(EguiKey::Z),
            _ => None,
        }),
    };

    if let Some(ek) = egui_key {
        out.push(EguiEvent::Key {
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
            24..=33 => char::from_digit((key_code - 24) as u32, 10),
            35 => Some('+'),
            37 => Some('-'),
            38 => Some('.'),
            39 => Some('/'),
            _ => None,
        });
        if let Some(c) = text_ch {
            out.push(EguiEvent::Text(c.to_string()));
        }
    } else if pressed && egui_mods.command {
        if let Some(c) = ch.map(|c| c.to_ascii_lowercase()) {
            match c {
                'x' => out.push(EguiEvent::Cut),
                'c' => out.push(EguiEvent::Copy),
                _ => {}
            }
        }
    }

    out
}


/// The window handle used for [`EguiEditor`].
struct EguiEditorHandle {
    egui_state: Arc<EguiState>,
    window: WindowHandle,
}

/// The window handle enum stored within 'WindowHandle' contains raw pointers. Is there a way around
/// having this requirement?
unsafe impl Send for EguiEditorHandle {}

impl Drop for EguiEditorHandle {
    fn drop(&mut self) {
        self.egui_state.open.store(false, Ordering::Release);
        // XXX: This should automatically happen when the handle gets dropped, but apparently not
        self.window.close();
    }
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
            EguiEvent::Key { key: EguiKey::Num7, pressed: true, .. }
        ));
        assert_eq!(events[1], EguiEvent::Text("7".into()));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn backspace_is_a_key_without_text() {
        let events = translate_vst3_key(0, 1, 0, true);
        assert!(matches!(events[0], EguiEvent::Key { key: EguiKey::Backspace, .. }));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn a_shifted_letter_gives_the_letter_with_shift_and_its_text() {
        let events = translate_vst3_key('A' as u16, 0, SHIFT, true);
        match &events[0] {
            EguiEvent::Key { key, modifiers, .. } => {
                assert_eq!(*key, EguiKey::A);
                assert!(modifiers.shift);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], EguiEvent::Text("A".into()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_c_on_mac_copies_and_has_no_text() {
        let events = translate_vst3_key('c' as u16, 0, CMD, true);
        match &events[0] {
            EguiEvent::Key { key, modifiers, .. } => {
                assert_eq!(*key, EguiKey::C);
                assert!(modifiers.command && modifiers.mac_cmd);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], EguiEvent::Copy);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn a_key_release_gives_the_key_unpressed_and_no_text() {
        let events = translate_vst3_key('7' as u16, 31, 0, false);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            EguiEvent::Key { key: EguiKey::Num7, pressed: false, .. }
        ));
    }

    #[test]
    fn key_code_4_is_enter() {
        let events = translate_vst3_key(0, 4, 0, true);
        assert!(matches!(events[0], EguiEvent::Key { key: EguiKey::Enter, .. }));
    }

    #[test]
    fn off_mac_bit_4_is_control_so_ctrl_c_copies_without_text() {
        // Off macOS, VST3 bit 4 is the Control key.
        let events = translate_vst3_key_for('c' as u16, 0, 4, true, false);
        match &events[0] {
            EguiEvent::Key { key, modifiers, .. } => {
                assert_eq!(*key, EguiKey::C);
                assert!(modifiers.ctrl && modifiers.command && !modifiers.mac_cmd);
            }
            other => panic!("expected a key event, got {other:?}"),
        }
        assert_eq!(events[1], EguiEvent::Copy);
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
        assert!(events.iter().all(|e| !matches!(e, EguiEvent::Text(_))));
    }

    #[test]
    fn with_no_field_active_only_the_key_is_forwarded() {
        let events = translate_vst3_key('a' as u16, 0, 0, true);
        let (forwarded, consumed) = forward_decision(events, false, false);
        assert!(!consumed);
        assert_eq!(forwarded.len(), 1);
        assert!(matches!(forwarded[0], EguiEvent::Key { key: EguiKey::A, .. }));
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
