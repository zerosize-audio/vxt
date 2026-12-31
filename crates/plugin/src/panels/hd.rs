//! The HD skin's panel: the screen is the whole window. It shows the loading view, the native HD
//! editor (the V-Synth's, or the VC-1 / VC-2 editor) or, until an editor has its data, the
//! firmware's LCD. The editors carry the LCD, SETUP and PANIC keys at the right end of their status
//! line; over the loading view and the firmware's LCD the same keys float in the top-right corner.

use nih_plug_egui::egui::{self, CornerRadius, Rect, Sense, Vec2};
use zerosize_ui::metrics::BUTTON_H;

use crate::editor::{self, State};
use crate::hub::Snapshot;
use crate::native_ui::{self, theme};

/// Height of the strip the floating keys sit in: a kit button, as the editors' keys are.
const KEYS_H: f32 = BUTTON_H;
/// Width of the floating keys' backing: the key group, its right margin and the level rings.
const KEYS_W: f32 = native_ui::SYSTEM_KEYS_W + native_ui::BODY_MARGIN + native_ui::LEVEL_RINGS_SPAN;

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
    let _ = ui.interact(strip, ui.scope_id().with("hd-floating-keys"), Sense::click_and_drag());
    let engine = editor::engine_info(state, snap);
    let mut actions = Vec::new();
    native_ui::system_keys(ui, strip, &engine, &mut actions);
    editor::dispatch(state, actions);
}

/// The floating keys' strip in a window `rect`.
fn strip_of(rect: Rect) -> Rect {
    Rect::from_min_size(rect.right_top() - Vec2::new(KEYS_W, 0.0), Vec2::new(KEYS_W, KEYS_H))
}

/// Where SETUP's page sits over the loading view and the firmware's LCD: below the floating keys'
/// strip with a gap of 20 pt, inside the editors' side margins and bottom margin.
pub(crate) fn page_body(rect: Rect) -> Rect {
    let top = KEYS_H + 20.0;
    Rect::from_min_max(
        rect.min + Vec2::new(native_ui::BODY_MARGIN, top),
        rect.max - Vec2::new(native_ui::BODY_MARGIN, native_ui::BODY_MARGIN),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nih_plug_egui::egui::Pos2;

    #[test]
    fn the_floating_keys_sit_in_the_top_right_corner() {
        let window = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let strip = strip_of(window);
        assert!((strip.right() - crate::native_ui::CANVAS.x).abs() < 1e-3 && strip.top().abs() < 1e-3);
        // The key group sits a body margin from the strip's right end, with the level rings beside it.
        assert!(strip.width() >= native_ui::SYSTEM_KEYS_W + native_ui::BODY_MARGIN, "the key group fits in the strip");
        assert!(strip.height() >= BUTTON_H, "the keys' strip is a kit button high");
    }

    /// The SETUP page over the loading view sits below the floating keys, inside the editors' margins.
    #[test]
    fn the_setup_page_sits_below_the_floating_keys() {
        let window = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let body = page_body(window);
        assert!(body.top() >= strip_of(window).bottom() + 20.0, "a gap below the keys");
        assert!((body.left() - native_ui::BODY_MARGIN).abs() < 1e-3);
        assert!((body.right() - (native_ui::CANVAS.x - native_ui::BODY_MARGIN)).abs() < 1e-3);
        assert!((body.bottom() - (native_ui::CANVAS.y - native_ui::BODY_MARGIN)).abs() < 1e-3);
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
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(std::sync::Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(std::sync::Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(std::sync::Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(std::sync::Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(std::sync::Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(std::sync::Arc::clone(&hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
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
