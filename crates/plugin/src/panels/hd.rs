//! The HD skin's panel: the screen is the whole window. It shows the loading view, the native HD
//! editor (the V-Synth's, or the VC-1 / VC-2 editor) or, until an editor has its data, the
//! firmware's LCD. The editors carry the LCD, SETUP and PANIC keys at the right end of their status
//! line; over the loading view and the firmware's LCD the same keys float in the top-right corner.

use nih_plug_egui::egui::{self, CornerRadius, Rect, Sense, Vec2};

use crate::editor::{self, State};
use crate::hub::Snapshot;
use crate::native_ui::{self, theme};

/// Height of the strip the floating keys sit in, as in the editors' status line.
const KEYS_H: f32 = 24.0;
/// Width of the floating keys' backing: the key group and its margins, and the level rings.
const KEYS_W: f32 = 116.0 + native_ui::LEVEL_RINGS_SPAN;

/// Lay out, handle and paint the HD panel.
pub(crate) fn panel(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let rect = ui.max_rect();
    editor::screen_area(ui, state, snap, rect);

    // The editors draw their own keys; elsewhere they float over the screen's top-right corner.
    if editor::shows_native_ui(state) {
        return;
    }
    let strip = strip_of(rect);
    ui.painter().rect_filled(strip, CornerRadius { sw: 4, ..CornerRadius::ZERO }, theme::with_alpha(theme::VOID, 230));
    // Clicks on the backing do not reach the firmware's LCD under it.
    let _ = ui.interact(strip, ui.id().with("hd-floating-keys"), Sense::click_and_drag());
    let engine = editor::engine_info(state, snap);
    let mut actions = Vec::new();
    native_ui::system_keys(ui, strip, &engine, &mut actions);
    editor::dispatch(state, actions);
}

/// The floating keys' strip in a window `rect`.
fn strip_of(rect: Rect) -> Rect {
    Rect::from_min_size(rect.right_top() - Vec2::new(KEYS_W, 0.0), Vec2::new(KEYS_W, KEYS_H))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nih_plug_egui::egui::Pos2;

    #[test]
    fn the_floating_keys_sit_in_the_top_right_corner() {
        let window = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let strip = strip_of(window);
        assert!((strip.right() - 640.0).abs() < 1e-3 && strip.top().abs() < 1e-3);
        // The key group is 84 pt wide and sits 24 pt from the strip's right end.
        assert!(strip.width() >= 84.0 + 24.0, "the key group fits in the strip");
    }

    /// Render the whole HD window while it waits for the engine (the loading view and the floating
    /// keys) to `$NATIVE_UI_OUT/hd_loading.png`, at 2x.
    #[test]
    #[ignore = "writes a PNG preview to $NATIVE_UI_OUT for visual inspection"]
    fn render_hd_loading_preview() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no preview written");
            return;
        };
        let dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&dir).expect("create preview directory");
        let hub = std::sync::Arc::new(crate::hub::Hub::new());
        let params = crate::VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(std::sync::Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            card: crate::state::CardField::new(std::sync::Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(std::sync::Arc::clone(&hub)),
            machine_state_kept: crate::state::KeptStates::new(std::sync::Arc::clone(&hub)),
        };
        let mut state = State::new(hub, std::sync::Arc::new(params));
        let snap = state.hub.snapshot();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut atlas = crate::native_ui::tests::Atlas::default();
        let rgba = crate::native_ui::tests::render_screen(&ctx, &mut atlas, &mut |ui, _| panel(ui, &mut state, &snap));
        crate::native_ui::tests::write_png(&dir.join("hd_loading.png"), 1280, 960, &rgba);
    }
}
