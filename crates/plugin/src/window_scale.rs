//! The editor window's scale. Each skin is laid out at a fixed design size (see
//! [`crate::editor_size`]); the window may be any multiple of it, kept at the skin's aspect ratio,
//! and the whole UI is zoomed to fill it. Hosts cannot resize the window themselves (nih-plug
//! reports it as fixed), so a grip in the window's bottom-right corner asks the host for a new
//! size. The window's size is part of the saved plugin state, so the scale is too; the scale a drag
//! settles on is also kept for new instances (see `crate::settings`).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "window sizes are a few thousand logical px, and scales are clamped positive"
)]

use std::sync::Arc;

use nih_plug_egui::egui::{self, Ui};
use nih_plug_egui::EguiState;
use zerosize_ui::window::{self, ScaleLimits};

pub use zerosize_ui::window::{fit_scale, panel_rect};

use crate::skin::layout::SkinMode;

/// The smallest scale the grip goes down to on the LCD skin's panel.
pub const MIN_SCALE: f32 = 0.6;
/// The largest scale the grip goes up to on the LCD skin's panel.
pub const MAX_SCALE: f32 = 2.5;
/// The HD skin's range: its canvas is the UI kit's 1280 × 960, twice the 640 × 480 screen it
/// was, so the same windows (384 × 288 up to 1600 × 1200) are half the scale.
pub const HD_MIN_SCALE: f32 = MIN_SCALE / 2.0;
pub const HD_MAX_SCALE: f32 = MAX_SCALE / 2.0;

/// The scale range of a skin laid out at `design`: [`HD_MIN_SCALE`]..=[`HD_MAX_SCALE`] for the
/// HD canvas, [`MIN_SCALE`]..=[`MAX_SCALE`] otherwise.
#[must_use]
pub fn scale_range(design: (u32, u32)) -> (f32, f32) {
    if design == crate::EDITOR_SIZE {
        (HD_MIN_SCALE, HD_MAX_SCALE)
    } else {
        (MIN_SCALE, MAX_SCALE)
    }
}

/// [`scale_range`] as the kit takes it.
fn scale_limits(design: (u32, u32)) -> ScaleLimits {
    let (min, max) = scale_range(design);
    ScaleLimits::new(min, max)
}

/// The scale the editor opens at when nothing is saved: the HD canvas at 800 x 600, the LCD
/// skin's panel (1560 wide) at 1040 points.
#[must_use]
pub const fn default_scale(skin: SkinMode) -> f32 {
    match skin {
        SkinMode::Hd => 0.625,
        SkinMode::Lcd => 2.0 / 3.0,
    }
}

/// The window size, in logical points, for `design` at `scale`.
#[must_use]
pub fn scaled_size(design: (u32, u32), scale: f32) -> (u32, u32) {
    scale_limits(design).scaled_size(design, scale)
}

/// The scale a window of `window` points has over `design`, or `None` when the window is not the
/// design's shape or is outside the scale range (a size left behind by another skin or build).
#[must_use]
pub fn scale_of(window: (u32, u32), design: (u32, u32)) -> Option<f32> {
    scale_limits(design).scale_of(window, design)
}

/// The scale shown for the editor's current window and `skin`: the window's scale over the
/// skin's design size, or the scale that fits the design in it when the window is another shape.
#[must_use]
pub fn current_scale(state: &EguiState, skin: SkinMode) -> f32 {
    let design = crate::editor_size(skin);
    scale_limits(design).current_scale(state.size(), design)
}

/// Zoom the UI so the skin's design size fills the window. Called first in every pass. The kit
/// lays a pass that changed the zoom or the window out again, and also turns off egui's keyboard
/// zoom, which would zoom the UI without resizing the window.
pub fn apply_zoom(ctx: &egui::Context, state: &EguiState, skin: SkinMode) {
    let design = crate::editor_size(skin);
    window::apply_zoom_within(ctx, state.size(), design, scale_limits(design));
}

/// The kit's resize grip in the bottom-right corner of `ui`'s rect. Dragging it asks the host
/// for a window at the scale under the pointer; a double-click asks for the skin's default scale.
///
/// Returns the scale the user settled on: at the end of a drag (not on every frame of it) or on a
/// double-click, and `None` otherwise.
pub fn resize_grip(ui: &mut Ui, editor_state: &Arc<EguiState>, skin: SkinMode) -> Option<f32> {
    let design = crate::editor_size(skin);
    let grip = window::resize_grip_within(
        ui,
        editor_state.size(),
        design,
        default_scale(skin),
        scale_limits(design),
    );
    if let Some(size) = grip.request {
        editor_state.set_requested_size(size);
    }
    grip.settled
}

#[cfg(test)]
mod tests {
    use nih_plug_egui::egui::{Pos2, Rect, Vec2};

    use super::*;

    const DESIGN: (u32, u32) = crate::EDITOR_SIZE;

    fn scale_for(pointer: Vec2, design: (u32, u32)) -> f32 {
        scale_limits(design).scale_for_pointer(pointer, design)
    }

    #[test]
    fn the_design_size_is_scale_one() {
        assert!(scale_of(DESIGN, DESIGN).is_some_and(|s| (s - 1.0).abs() < 1e-6));
        assert_eq!(scaled_size(DESIGN, 1.0), DESIGN);
    }

    #[test]
    fn a_scaled_size_reads_back_as_its_scale() {
        for scale in [HD_MIN_SCALE, 0.5, 0.625, 0.75, 1.0, HD_MAX_SCALE] {
            let size = scaled_size(DESIGN, scale);
            let back = scale_of(size, DESIGN).expect("a scaled size has a scale");
            assert!((back - scale).abs() < 0.005, "{scale} came back as {back}");
        }
    }

    #[test]
    fn a_size_of_another_shape_or_out_of_range_has_no_scale() {
        assert_eq!(scale_of((760, 700), DESIGN), None);
        assert_eq!(scale_of(scaled_size(DESIGN, 1.0), (1200, 600)), None);
        assert_eq!(scale_of((DESIGN.0 * 4, DESIGN.1 * 4), DESIGN), None);
        assert_eq!(scale_of((DESIGN.0 / 4, DESIGN.1 / 4), DESIGN), None);
    }

    #[test]
    fn a_window_of_another_shape_shows_the_whole_panel_centred() {
        // The LCD skin's wide window holding the HD screen: fitted by height, centred across.
        let scale = fit_scale((1560, 572), DESIGN);
        assert!((scale - 572.0 / DESIGN.1 as f32).abs() < 1e-6);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1560.0, 572.0) / scale);
        let panel = panel_rect(screen, DESIGN);
        assert!((panel.width() - DESIGN.0 as f32).abs() < 1e-3 && (panel.height() - DESIGN.1 as f32).abs() < 1e-3);
        assert!((panel.center().x - screen.center().x).abs() < 1e-3 && panel.top().abs() < 1e-3);
        // A window of the design's shape: the panel is the whole screen.
        let exact = Rect::from_min_size(Pos2::ZERO, Vec2::new(DESIGN.0 as f32, DESIGN.1 as f32));
        assert_eq!(panel_rect(exact, DESIGN), exact);
    }

    #[test]
    fn the_pointer_scale_follows_a_diagonal_drag_and_stops_at_the_ends() {
        let at = |scale: f32| Vec2::new(DESIGN.0 as f32 * scale, DESIGN.1 as f32 * scale);
        assert!((scale_for(at(0.75), DESIGN) - 0.75).abs() < 1e-4);
        assert!((scale_for(at(0.1), DESIGN) - HD_MIN_SCALE).abs() < 1e-6);
        assert!((scale_for(at(9.0), DESIGN) - HD_MAX_SCALE).abs() < 1e-6);
        // Dragging only to the right still grows the window.
        let right = Vec2::new(DESIGN.0 as f32 * 1.2, DESIGN.1 as f32);
        assert!(scale_for(right, DESIGN) > 1.05);
        // The LCD skin's panel keeps the wider range.
        let lcd = crate::editor_size(SkinMode::Lcd);
        let lcd_at = |scale: f32| Vec2::new(lcd.0 as f32 * scale, lcd.1 as f32 * scale);
        assert!((scale_for(lcd_at(9.0), lcd) - MAX_SCALE).abs() < 1e-6);
        assert!((scale_for(lcd_at(0.1), lcd) - MIN_SCALE).abs() < 1e-6);
    }

    /// Dragging the grip asks for sizes as it goes but settles on a scale only at the release.
    #[test]
    fn the_grip_settles_on_a_scale_when_the_drag_ends() {
        use egui::{Event, PointerButton, RawInput};
        let ctx = egui::Context::default();
        let state = EguiState::from_size(DESIGN.0, DESIGN.1);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(DESIGN.0 as f32, DESIGN.1 as f32));
        let button = |pos: Pos2, pressed: bool| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let frame = |events: Vec<Event>| {
            let input = RawInput { screen_rect: Some(screen), events, ..RawInput::default() };
            let mut settled = None;
            ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    settled = settled.or(resize_grip(ui, &state, SkinMode::Hd));
                });
            }).drop_without_applying_deltas();
            settled
        };
        let grip = Pos2::new(DESIGN.0 as f32 - 4.0, DESIGN.1 as f32 - 4.0);
        let target = Pos2::new(DESIGN.0 as f32 * 0.75, DESIGN.1 as f32 * 0.75);
        let halfway = Pos2::new(DESIGN.0 as f32 * 0.9, DESIGN.1 as f32 * 0.9);
        assert_eq!(frame(vec![Event::PointerMoved(grip)]), None);
        assert_eq!(frame(vec![button(grip, true)]), None);
        assert_eq!(frame(vec![Event::PointerMoved(halfway)]), None, "no scale while dragging");
        assert_eq!(frame(vec![Event::PointerMoved(target)]), None, "no scale while dragging");
        let settled = frame(vec![button(target, false)]).expect("the release settles a scale");
        assert!((settled - 0.75).abs() < 0.01, "{settled}");
        assert_eq!(frame(vec![Event::PointerMoved(grip)]), None);
    }

    /// A resize inside a frame, larger and smaller: the frame's last pass is laid out at the design
    /// size in points and the window's size in pixels, and the size last asked of the window (in
    /// egui's zoomed points) is that size.
    #[test]
    fn a_resize_inside_a_frame_lays_it_out_for_the_new_window() {
        let ctx = egui::Context::default();
        let design = Vec2::new(DESIGN.0 as f32, DESIGN.1 as f32);
        let mut size = scaled_size(DESIGN, 0.625);
        for scale in [0.625, 0.75, 1.0, 1.25, 0.9, 0.5, 0.625] {
            // The screen the window gives the frame: its size before the resize, at the zoom then.
            let before = Vec2::new(size.0 as f32, size.1 as f32);
            let resized = size != scaled_size(DESIGN, scale);
            size = scaled_size(DESIGN, scale);
            let state = EguiState::from_size(size.0, size.1);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, before / ctx.zoom_factor())),
                ..egui::RawInput::default()
            };
            let mut laid_out = Rect::NOTHING;
            let mut first = true;
            let mut output = ctx.run_ui(input, |ui| {
                laid_out = ui.ctx().content_rect();
                // As nih_plug_egui's editor does with a granted request, before the update.
                if std::mem::take(&mut first) && resized {
                    let asked = Vec2::new(size.0 as f32, size.1 as f32) / ui.ctx().zoom_factor();
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::InnerSize(asked));
                }
                apply_zoom(ui.ctx(), &state, SkinMode::Hd);
            });
            output.textures_delta.clear();
            let window = Vec2::new(size.0 as f32, size.1 as f32);
            assert!((laid_out.size() - design).length() < 0.5, "{scale}: laid out at {laid_out:?}");
            assert!((laid_out.size() * ctx.zoom_factor() - window).length() < 0.5, "{scale}: pixels");
            let asked = output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .rev()
                .find_map(|command| match command {
                    egui::ViewportCommand::InnerSize(asked) => Some(*asked * ctx.zoom_factor()),
                    _ => None,
                });
            if let Some(asked) = asked {
                assert!((asked - window).length() < 0.5, "{scale}: asked for {asked:?}");
            }
            assert!(asked.is_some() || !resized, "{scale}: no size asked");
        }
    }

    /// The grip pulled out of the window goes on (macOS reports the cursor leaving during a drag),
    /// and a release outside ends the drag.
    #[test]
    fn a_drag_past_the_windows_edge_goes_on_until_the_release() {
        use egui::{Event, PointerButton, RawInput};
        let ctx = egui::Context::default();
        let size = scaled_size(DESIGN, 0.625);
        let state = EguiState::from_size(size.0, size.1);
        let frame = |events: Vec<Event>| {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(DESIGN.0 as f32, DESIGN.1 as f32));
            let input = RawInput { screen_rect: Some(screen), events, ..RawInput::default() };
            let mut settled = None;
            let mut output = ctx.run_ui(input, |ui| {
                apply_zoom(ui.ctx(), &state, SkinMode::Hd);
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    settled = settled.or(resize_grip(ui, &state, SkinMode::Hd));
                });
            });
            output.textures_delta.clear();
            settled
        };
        let button = |pos: Pos2, pressed: bool| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let grip = Pos2::new(DESIGN.0 as f32 - 4.0, DESIGN.1 as f32 - 4.0);
        let outside = Pos2::new(DESIGN.0 as f32 * 1.5, DESIGN.1 as f32 * 1.5);
        frame(vec![]);
        frame(vec![Event::PointerMoved(grip)]);
        frame(vec![button(grip, true)]);
        frame(vec![Event::PointerMoved(grip + Vec2::splat(2.0)), Event::PointerGone]);
        assert_eq!(frame(vec![Event::PointerMoved(outside)]), None, "the drag goes on");
        let asked = state.size();
        let settled = frame(vec![button(outside, false)]).expect("the release outside ends the drag");
        assert!((settled - 0.9375).abs() < 0.01, "{settled}");
        assert_eq!(asked, size, "the size is stored only when the host answers");
    }

    #[test]
    fn the_ui_is_zoomed_to_the_window_scale() {
        let ctx = egui::Context::default();
        let state = EguiState::from_size(scaled_size(DESIGN, 0.75).0, scaled_size(DESIGN, 0.75).1);
        // The zoom is set at once, within the pass that asked for it, and that pass is laid out
        // again (`Context::run` runs a second pass) at the new zoom.
        let passes = std::cell::Cell::new(0_u32);
        let first_zoom = std::cell::Cell::new(0.0_f32);
        let run = |state: &EguiState| {
            ctx.run_ui(egui::RawInput::default(), |_| {
                apply_zoom(&ctx, state, SkinMode::Hd);
                if passes.get() == 0 {
                    first_zoom.set(ctx.zoom_factor());
                }
                passes.set(passes.get() + 1);
            }).drop_without_applying_deltas();
        };
        run(&state);
        assert!((ctx.zoom_factor() - 0.75).abs() < 0.005);
        assert_eq!(passes.get(), 2, "the pass that changed the zoom is discarded and run again");
        assert!((first_zoom.get() - 0.75).abs() < 0.005, "the new zoom applies in the same pass");
        // A window of another shape: the design is fitted inside it.
        run(&EguiState::from_size(1560, 572));
        assert!((ctx.zoom_factor() - 572.0 / DESIGN.1 as f32).abs() < 1e-4);
        // A window already at the zoom needs no second pass.
        passes.set(0);
        run(&EguiState::from_size(1560, 572));
        assert_eq!(passes.get(), 1);
    }
}
