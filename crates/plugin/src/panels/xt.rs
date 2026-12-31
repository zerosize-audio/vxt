//! The LCD skin's panel: a control-for-control copy of the hardware front panel around the
//! firmware's own 320 x 240 screen.
//!
//! The static faceplate is rasterised once by [`crate::skin::xt_chassis`]. This module paints the
//! moving parts over it each frame: the key caps (pre-rendered sprites from [`crate::skin::xt_caps`],
//! up or pressed), the knob marks (a notch on each silver cap and a white index on its skirt), the
//! VALUE dimple and the screen. It also handles their input. The plugin's own controls (SETUP,
//! PANIC and the status readouts) sit small on the left rack ear.

use nih_plug_egui::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Response, Shape, Stroke, StrokeKind, Vec2};
use vxt_engine::{PanelInput, Switch};

use crate::editor::{self, State};
use crate::gain::{self, Gain};
use crate::hub::Snapshot;
use crate::skin::layout::{self, Area};
use crate::skin::xt_caps::{self, CapSprites};
use crate::skin::xt_chassis::{self as geo, Cap, Round};
use crate::skin::{self, Led};

/// The panel's size in logical points: the hardware photo at about 0.93 scale (2.73 : 1).
pub const XT_SIZE: (u32, u32) = (1560, 572);

/// The firmware screen in logical points, the size of the LCD texture.
const LCD_SIZE: Vec2 = Vec2::new(320.0, 240.0);

/// The plugin's extras on the left rack ear: the x of their column and its width.
const EXTRA_X: f32 = 10.0;
const EXTRA_W: f32 = 74.0;

/// The colours of the knob marks, the VALUE dimple and the panel's text.
const NOTCH: Color32 = Color32::from_rgb(28, 28, 30);
const NOTCH_LIT: Color32 = Color32::from_rgba_premultiplied(60, 60, 60, 60);
const INDEX: Color32 = Color32::from_rgb(235, 235, 228);
const DIMPLE: Color32 = Color32::from_rgb(10, 10, 11);
const DIMPLE_LIGHT: Color32 = Color32::from_rgba_premultiplied(35, 35, 35, 35);
const EXTRA_TEXT: Color32 = Color32::from_rgb(196, 192, 184);
const EXTRA_MUTED: Color32 = Color32::from_rgb(128, 124, 118);
const PANIC_TEXT: Color32 = Color32::from_rgb(255, 106, 85);
/// The LATENCY readout while the engine keeps more queued than the setting (after drop-outs).
const LATENCY_RAISED: Color32 = Color32::from_rgb(0xE0, 0x9A, 0x2A);

/// The chassis is painted at whole logical px, so the screen's edges and the labels stay crisp.
const UV: Rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));

/// Lay out, handle and paint the hardware-copy panel.
pub(crate) fn panel(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let ppp = ui.ctx().pixels_per_point();
    let origin = whole(ui.max_rect().min);
    paint_chassis(ui, origin, ppp);
    keys(ui, state, origin, ppp);
    encoders_and_dial(ui, state, origin);
    level_knobs(ui, state, origin);
    extras(ui, state, snap, origin);
    let lcd = Rect::from_min_size(origin + Vec2::new(geo::LCD_AREA.x, geo::LCD_AREA.y), LCD_SIZE);
    editor::screen_area(ui, state, snap, lcd);
}

/// `p` rounded to whole logical px, so the chassis and the screen land on device pixels.
fn whole(p: Pos2) -> Pos2 {
    Pos2::new(p.x.round(), p.y.round())
}

/// The texture scale the display wants: 2 for a scale factor of 1.5 or more, else 1.
fn texture_scale(ppp: f32) -> usize {
    if skin::wants_2x(ppp) { 2 } else { 1 }
}

/// The static chassis, as its two halves, at the scale the display wants.
fn paint_chassis(ui: &egui::Ui, origin: Pos2, ppp: f32) {
    let textures = geo::textures(ui.ctx(), texture_scale(ppp));
    let half = geo::WIDTH / 2.0;
    let painter = ui.painter();
    for (offset, texture) in [0.0, half].into_iter().zip(&textures.halves) {
        let min = origin + Vec2::new(offset, 0.0);
        painter.image(texture.id(), Rect::from_min_size(min, Vec2::new(half, geo::HEIGHT)), UV, Color32::WHITE);
    }
}

/// The switch caps: the function keys, the number pad, the editing keys and the cursor keys. Each
/// sends its switch while held. The DEC and INC clicks also move the VALUE dimple.
fn keys(ui: &mut egui::Ui, state: &mut State, origin: Pos2, ppp: f32) {
    let sprites = xt_caps::sprites(ui.ctx(), texture_scale(ppp));
    let plain = [
        (geo::V_CARD, Switch::Transform, "V-CARD (TRANSFRM): the firmware's Transform switch, opens the Live Switching screen."),
        (geo::PREVIEW, Switch::Preview, "PREVIEW: the preview switch."),
        (geo::KEY_PAD, Switch::KeyFunc, "KEY PAD (FUNC): toggles the NUMERIC and PALETTE pages."),
    ];
    for (cap, switch, hint) in plain {
        key(ui, state, origin, &sprites, cap, switch, hint);
    }
    for (cap, switch) in geo::NUM.iter().zip(editor::NUM_SWITCHES) {
        key(ui, state, origin, &sprites, *cap, switch, "NUM: a numeric key of the current page.");
    }
    key(ui, state, origin, &sprites, geo::BANK_DOWN, Switch::BankDown, "BANK-: the bank down switch.");
    key(ui, state, origin, &sprites, geo::BANK_UP, Switch::BankUp, "BANK+: the bank up switch.");

    key(ui, state, origin, &sprites, geo::MODE, Switch::Mode, "MODE: opens the MODE menu. EXIT closes it.");
    key(ui, state, origin, &sprites, geo::CTRL, Switch::Menu, "CTRL (MENU): opens the menu page. Press again, or EXIT, to close it.");
    key(ui, state, origin, &sprites, geo::EXIT, Switch::Exit, "EXIT: closes the PATCH List and the menus.");

    if key(ui, state, origin, &sprites, geo::DEC, Switch::Dec, "DEC: one step down on the patch number; repeats while held.").clicked() {
        state.dial_turn -= 1;
    }
    key(ui, state, origin, &sprites, geo::UP, Switch::Up, "UP: the PATCH List cursor; repeats while held.");
    if key(ui, state, origin, &sprites, geo::INC, Switch::Inc, "INC: one step up on the patch number; repeats while held.").clicked() {
        state.dial_turn += 1;
    }

    key(ui, state, origin, &sprites, geo::SHIFT, Switch::Shift, "SHIFT: the shift switch.");
    key(ui, state, origin, &sprites, geo::LEFT, Switch::Left, "LEFT: the PATCH List column; repeats while held.");
    key(ui, state, origin, &sprites, geo::DOWN, Switch::Down, "DOWN: the PATCH List cursor; repeats while held.");
    key(ui, state, origin, &sprites, geo::RIGHT, Switch::Right, "RIGHT: the PATCH List column; repeats while held.");
}

/// One switch cap: its input first (the switch is held while the pointer is down), then its paint
/// from that state.
fn key(
    ui: &mut egui::Ui,
    state: &mut State,
    origin: Pos2,
    sprites: &CapSprites,
    cap: Cap,
    switch: Switch,
    hint: &str,
) -> Response {
    let response = editor::hit(ui, origin, cap.spot.area(), ("xt-key", switch as u8));
    let down = response.is_pointer_button_down_on();
    editor::sync_switch(state, switch, down);
    paint_cap(ui.painter(), origin, sprites, cap, down);
    response.on_hover_text(hint)
}

/// A cap: its sprite, the up or the pressed cell of its row in the sheet.
fn paint_cap(painter: &egui::Painter, origin: Pos2, sprites: &CapSprites, cap: Cap, down: bool) {
    let Some(index) = xt_caps::index_of(cap) else { return };
    let rect = Rect::from_min_size(origin + Vec2::from(xt_caps::anchor(cap)), Vec2::from(xt_caps::CELL));
    painter.image(sprites.texture.id(), rect, xt_caps::uv(index, down), Color32::WHITE);
}

/// The eight edit knobs and the VALUE dial. A knob turns with a drag or a scroll and its pointer
/// shows its value. The VALUE dial turns the patch number, and a click (not a drag) presses ENTER.
fn encoders_and_dial(ui: &mut egui::Ui, state: &mut State, origin: Pos2) {
    for (index, knob) in geo::ENCODERS.iter().enumerate() {
        let response = editor::hit(ui, origin, knob.bounds(), ("xt-encoder", index));
        editor::turn_knob(ui, state, index, &response);
        let degrees = layout::encoder_degrees(state.knobs[index]);
        paint_knob_marks(ui.painter(), origin, *knob, degrees);
        response.on_hover_text(format!("Edit knob {}: drag up or right, or scroll up, to turn it up.", index + 1));
    }

    let value = editor::hit(ui, origin, geo::VALUE_DIAL.bounds(), "xt-value");
    editor::turn_dial(ui, state, &value);
    if value.clicked() {
        state.hub.panel_input(PanelInput::Tap { switch: Switch::Enter });
    }
    paint_dimple(ui.painter(), origin, geo::VALUE_DIAL, editor::dimple_degrees(state.dial_turn));
    value.on_hover_text(
        "VALUE dial: drag up or right, or scroll up, to step the patch number up; down or left to step it down. Click to press ENTER.",
    );
}

/// The INPUT and VOLUME level knobs: a drag or wheel sets the level, Alt-click returns it to 0 dB, and
/// the pointer shows it.
fn level_knobs(ui: &mut egui::Ui, state: &mut State, origin: Pos2) {
    let knobs = [
        (Gain::Input, geo::INPUT_KNOB, "knob_input", "INPUT"),
        (Gain::Output, geo::VOLUME_KNOB, "knob_volume", "VOLUME"),
    ];
    for (g, knob, salt, name) in knobs {
        let level = gain::level(&state.params, g);
        let response = editor::hit(ui, origin, knob.bounds(), salt);
        gain::interact(ui, &response, g, level.normalized, level.default, &mut state.gain_edits);
        let shown = gain::shown(ui, &response, level.normalized);
        paint_knob_marks(ui.painter(), origin, knob, gain::degrees(shown));
        response.on_hover_text(format!("{name} {}", level.text));
    }
}

/// The marks of a knob turned to `degrees` (0 is up, clockwise positive): a dark notch on the silver
/// cap with a light edge on its lit side, and a white index on the skirt.
fn paint_knob_marks(painter: &egui::Painter, origin: Pos2, knob: Round, degrees: f32) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let dir = Vec2::new(sin, -cos);
    let perp = Vec2::new(cos, sin);
    let centre = origin + Vec2::new(knob.cx, knob.cy);

    let rc = 0.44 * knob.r;
    let tip = centre + dir * (0.52 * rc);
    let base = centre + dir * rc;
    // The lit side is the upper-left one: the base corner on the side of `perp` when it points up or
    // left, otherwise the other corner.
    let lit = if cos < 0.0 || sin < 0.0 { perp } else { -perp };
    let (corner_a, corner_b) = (base + perp * (0.20 * rc), base - perp * (0.20 * rc));
    painter.add(Shape::convex_polygon(vec![tip, corner_a, corner_b], NOTCH, Stroke::NONE));
    painter.line_segment([tip, base + lit * (0.20 * rc)], Stroke::new(0.8_f32, NOTCH_LIT));

    painter.line_segment([centre + dir * (knob.r * 0.60), centre + dir * (knob.r * 0.70)], Stroke::new(1.6_f32, INDEX));
}

/// The VALUE dial's dimple, a concave dot near the rim, turned by the net dial steps: a light
/// crescent below it, then the dark dimple.
fn paint_dimple(painter: &egui::Painter, origin: Pos2, dial: Round, degrees: f32) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let centre = origin + Vec2::new(dial.cx, dial.cy) + Vec2::new(sin, -cos) * (dial.r * 0.60);
    let radius = dial.r * 0.12;
    painter.circle_filled(centre + Vec2::new(0.0, 0.6), radius, DIMPLE_LIGHT);
    painter.circle_filled(centre + Vec2::new(0.0, -0.3), radius, DIMPLE);
}

/// The plugin's extras on the left rack ear: SETUP and PANIC as small buttons, then the status
/// (a dot LED, the state word, and the speed, dropouts and latency readouts).
fn extras(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, origin: Pos2) {
    let setup_area = Area::new(EXTRA_X, 150.0, EXTRA_W, 22.0);
    let setup = editor::hit(ui, origin, setup_area, "xt-setup");
    if setup.clicked() {
        editor::toggle_setup(state);
    }
    let lit = state.setup_open;
    small_button(ui.painter(), origin, setup_area, "SETUP", lit, EXTRA_TEXT);
    setup.on_hover_text("SETUP: package, backlight colour and the engine's numbers.");

    let panic_area = Area::new(EXTRA_X, 178.0, EXTRA_W, 22.0);
    let panic = editor::hit(ui, origin, panic_area, "xt-panic");
    if panic.clicked() {
        state.hub.request_all_notes_off();
    }
    let down = panic.is_pointer_button_down_on();
    small_button(ui.painter(), origin, panic_area, "PANIC", down, PANIC_TEXT);
    panic.on_hover_text("PANIC: all notes off, releases every held note.");

    let (led, word) = skin::state_of(snap, state.compiling);
    let readouts = editor::readouts(state, snap, word);
    let led_colour = match led {
        Led::Ready => Color32::from_rgb(0x5A, 0xA4, 0x2F),
        Led::Warn => Color32::from_rgb(0xE0, 0x36, 0x2A),
        Led::Busy => Color32::from_rgb(0xE0, 0x9A, 0x2A),
        Led::Idle => Color32::from_rgb(0x3A, 0x3F, 0x47),
    };
    let painter = ui.painter();
    let top = origin + Vec2::new(EXTRA_X, 214.0);
    painter.circle_filled(top + Vec2::new(4.0, 6.0), 3.5, led_colour);
    painter.text(top + Vec2::new(13.0, 6.0), Align2::LEFT_CENTER, readouts.state, FontId::proportional(9.0), EXTRA_TEXT);
    // A latency above the setting (raised after drop-outs) is lit amber, with the reason on hover.
    let latency_colour = if readouts.latency_note.is_some() { LATENCY_RAISED } else { EXTRA_TEXT };
    let rows = [
        ("SPEED", readouts.speed, EXTRA_TEXT),
        ("DROPOUTS", readouts.dropouts, EXTRA_TEXT),
        ("LATENCY", readouts.latency, latency_colour),
    ];
    for ((name, value, colour), dy) in rows.into_iter().zip([24.0_f32, 38.0, 52.0]) {
        let y = top.y + dy;
        painter.text(Pos2::new(origin.x + EXTRA_X, y), Align2::LEFT_CENTER, name, FontId::proportional(8.0), EXTRA_MUTED);
        painter.text(Pos2::new(origin.x + EXTRA_X + EXTRA_W, y), Align2::RIGHT_CENTER, value, FontId::proportional(9.0), colour);
    }
    if let Some(note) = readouts.latency_note {
        let area = Area::new(EXTRA_X, 214.0 + 52.0 - 6.0, EXTRA_W, 12.0);
        let _ = ui.interact(editor::area_rect(origin, area), ui.scope_id().with("xt-latency"), egui::Sense::hover()).on_hover_text(note);
    }
    if state.compiling.is_some() {
        // The state word is COMPILING while a JIT backlog is shown: its reason is on hover.
        let area = Area::new(EXTRA_X, 214.0, EXTRA_W, 12.0);
        let _ = ui.interact(editor::area_rect(origin, area), ui.scope_id().with("xt-compiling"), egui::Sense::hover()).on_hover_text(skin::COMPILING_TIP);
    }
}

/// A small text button on the rack ear: a dark face, sunk while pressed or lit.
fn small_button(painter: &egui::Painter, origin: Pos2, area: Area, text: &str, down: bool, colour: Color32) {
    let rect = editor::area_rect(origin, area);
    let face = if down { Color32::from_rgb(30, 31, 34) } else { Color32::from_rgb(46, 48, 53) };
    painter.rect_filled(rect, CornerRadius::same(3), face);
    painter.rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0_f32, Color32::from_rgb(12, 12, 14)), StrokeKind::Inside);
    painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(9.5), colour);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::hub::Hub;
    use crate::VxtParams;

    /// The editor state of an LCD-skin plugin: the same construction as the editor's own tests.
    fn lcd_state() -> State {
        let hub = std::sync::Arc::new(Hub::new());
        let params = VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: Mutex::new(String::new()),
            backlight: Mutex::new(String::new()),
            skin: Mutex::new("lcd".into()),
            buffer: crate::buffer::BufferField::new(std::sync::Arc::clone(&hub)),
            daw_sync: Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(std::sync::Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(std::sync::Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(XT_SIZE.0, XT_SIZE.1),
            machine_state: crate::state::MachineState::new(std::sync::Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(std::sync::Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(std::sync::Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(std::sync::Arc::clone(&hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
        };
        State::new(hub, std::sync::Arc::new(params))
    }

    /// The panel's size matches the chassis and the screen fits inside it.
    #[test]
    fn the_panel_size_is_the_chassis_size() {
        assert_eq!(XT_SIZE, (1560, 572));
        assert_eq!((editor::LCD_WIDTH, editor::LCD_HEIGHT), (320, 240), "the firmware screen");
        assert_eq!(LCD_SIZE, Vec2::new(320.0, 240.0));
        let lcd = geo::LCD_AREA;
        assert!(lcd.x + lcd.w <= geo::WIDTH && lcd.y + lcd.h <= geo::HEIGHT);
    }

    /// One headless frame of the LCD skin uploads the chassis (cached for the next frame), paints
    /// the panel, and runs its input without a window.
    #[test]
    fn one_headless_frame_paints_the_lcd_panel() {
        let ctx = egui::Context::default();
        let mut s = lcd_state();
        assert_eq!(s.skin, skin::layout::SkinMode::Lcd);
        let mut built = false;
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                if !built {
                    editor::build(&ctx, &mut s);
                    built = true;
                }
                editor::draw(ui, &mut s);
            }).drop_without_applying_deltas();
        }
        let cached = ctx.data(|d| d.get_temp::<geo::Textures>(egui::Id::unique(("vxt-xt-chassis", 1))));
        assert!(cached.is_some(), "the chassis textures are cached in egui's memory");
    }
}
