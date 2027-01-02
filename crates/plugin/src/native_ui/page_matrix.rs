//! MATRIX page: the eight modulation slots of the patch, and below them the CONTROLLERS strip: three
//! host-driven rings (C1, C2, BEAM) and the X-Y pad. Rows and strip are laid out on a 1000 × 750
//! design grid, scaled by 1.28 onto the 1280 × 960 canvas, so every grid point is a canvas point.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "slot indices and 7-bit matrix values are small; geometry stays in screen points"
)]

use egui::{Align2, Color32, CornerRadius, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use zerosize_ui::Type;
use vxt_engine::synth_state::{
    MATRIX_SLOTS, MatrixField, MatrixSlot, SynthCatalog, addr_patch_common, dt1_biased, dt1_u7, matrix_pid,
};

use crate::controller::ControllerEdit;

use super::kit::{self, RingSize, RingSpec};
use super::matrix_labels::{self, Group};
use super::theme;
use super::typed;
use super::{ActivePicker, NativeAction, NativeUiState};
use vxt_engine::controllers::Controller;

/// Height kept free at the bottom of the page for the CONTROLLERS strip.
pub(super) const STRIP_H: f32 = 160.0;

/// Design-grid units to screen points.
const K: f32 = 1.28;
/// Where the page rect starts on the 1280 × 960 canvas, in screen points: 40 pt in from the left
/// (the body's side margin) and 100 pt down (the 60 pt status line plus the 40 pt page top
/// padding). [`Canvas::at`] subtracts it, so a grid point lands on the canvas where it is drawn.
const ORIGIN: Vec2 = Vec2::new(40.0, 100.0);

/// Highest source and destination value the firmware stores.
const SOURCE_MAX: i32 = 108;
const DEST_MAX: i32 = 78;
/// Sense range: signed, stored with an offset of 64.
const SENS_MAX: i32 = 63;
const SENS_BIAS: i32 = 64;

/// Centre line of the first row, and the distance between rows (design-grid units).
const ROW0: f32 = 196.0;
const ROW_H: f32 = 48.0;
/// Centre x of each destination's sense ring; the value text sits beside it and the label after it.
const DEST_RING_X: [f32; 2] = [300.0, 640.0];
const VALUE_DX: f32 = 24.0;
const DEST_LABEL_DX: f32 = 80.0;
/// Widths the labels may take, in design-grid units.
const SOURCE_X: f32 = 90.0;
const SOURCE_LABEL_W: f32 = 186.0;
const DEST_LABEL_W: f32 = 236.0;
/// The kit type of the row labels: the short name over its words, the slot's value and the sense.
const SHORT: Type = Type::READOUT;
const WORDS: Type = Type::CAPTION;
const VALUE: Type = Type::READOUT;
const HEADING: Type = Type::CAPTION;

/// The strip's controllers: each host parameter, its caption and the grid x of its ring centre.
/// The ring sits on the strip's middle line, [`RING_Y`]; the caption and value sit to its right.
const CONTROLLER_RINGS: [(Controller, &str, f32); 3] = [(Controller::C1, "C1", 300.0), (Controller::C2, "C2", 430.0), (Controller::Beam, "BEAM", 560.0)];
const RING_Y: f32 = 625.0;
/// Grid x offset of a ring's caption from the ring's centre.
const CAPTION_DX: f32 = 26.0;
/// The X-Y pad's square, as grid corners (top-left and bottom-right).
const PAD_TL: (f32, f32) = (720.0, 574.0);
const PAD_BR: (f32, f32) = (828.0, 682.0);
/// The pad's centre in normalized units: where a released pad without Hold returns.
const PAD_CENTRE: f32 = 64.0 / 127.0;

/// Source groups in picker order, with their headings. `OFF` has no heading: its one entry says it.
const SOURCE_GROUPS: [(Group, &str); 5] = [
    (Group::Off, "OFF"),
    (Group::Cc, "MIDI CC"),
    (Group::BendAft, "BEND / AFT"),
    (Group::VeloKey, "VELO / KEY"),
    (Group::Controllers, "CONTROLLERS"),
];
/// Destination groups in picker order, with their headings.
const DEST_GROUPS: [(Group, &str); 7] = [
    (Group::Off, "OFF"),
    (Group::Osc1, "OSC 1"),
    (Group::Osc2, "OSC 2"),
    (Group::Cosm1, "COSM 1"),
    (Group::Cosm2, "COSM 2"),
    (Group::Amp, "AMP"),
    (Group::Fx, "FX"),
];

/// The painter of the rows (clipped above the strip) and the page rect, with the grid's
/// coordinates mapped onto it.
struct Canvas {
    painter: Painter,
    rect: Rect,
}

impl Canvas {
    /// The screen point of grid position `(x, y)`.
    fn at(&self, x: f32, y: f32) -> Pos2 {
        self.rect.min + (Vec2::new(x, y) * K - ORIGIN)
    }

    /// Text on the grid baseline `base`, at grid `x`, in grid font size `size` and letter
    /// spacing `spacing`.
    fn text(&self, x: f32, base: f32, style: Type, text: &str, color: Color32) {
        let pos = self.baseline(x, base, style);
        let _ = zerosize_ui::paint_tracked(&self.painter, pos, Align2::LEFT_CENTER, text, style, color);
    }

    /// The point at which [`Canvas::text`] centres the capitals of `style` on the grid baseline `base`.
    fn baseline(&self, x: f32, base: f32, style: Type) -> Pos2 {
        let at = self.at(x, base);
        Pos2::new(at.x, zerosize_ui::text::center_for_baseline(at.y, style))
    }

    /// The rect that [`Canvas::text`] draws `text` in at the same grid position and style.
    fn text_rect(&self, x: f32, base: f32, style: Type, text: &str) -> Rect {
        let pos = self.baseline(x, base, style);
        let width = zerosize_ui::tracked_width(&self.painter, style, text);
        Align2::LEFT_CENTER.anchor_size(pos, Vec2::new(width, style.size))
    }

    /// `text` cut short with an ellipsis so that it, in `style`, fits `max_w` design-grid units.
    fn fit(&self, text: &str, style: Type, max_w: f32) -> String {
        zerosize_ui::text::ellipsize(&self.painter, style, text, max_w * K)
    }
}

/// One row of the matrix as its cells see it.
#[derive(Clone, Copy, Debug)]
struct Row {
    /// Slot index, `0..MATRIX_SLOTS`.
    slot: usize,
    /// Centre line of the row, in design-grid units.
    yc: f32,
    /// The source is OFF: the row is dimmed but stays editable.
    off: bool,
}

/// Draw the MATRIX page inside `rect` (the 592 pt wide content area, below the page's top padding).
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, _catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let rows_rect = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.bottom() - STRIP_H));
    let strip_rect = Rect::from_min_max(Pos2::new(rect.left(), rows_rect.bottom()), rect.max);
    let cv = Canvas { painter: ui.painter().with_clip_rect(rows_rect), rect };

    cv.text(36.0, 108.0, Type::TITLE, "MATRIX", theme::INK);
    let used = in_use(&state.local.matrix);
    cv.text(38.0, 128.0, HEADING, &format!("{used} OF {MATRIX_SLOTS} IN USE"), theme::INK_SEC);
    cv.text(SOURCE_X, 166.0, HEADING, "SOURCE", theme::INK_MUTED);
    cv.text(284.0, 166.0, HEADING, "DESTINATION 1 · SENS", theme::INK_MUTED);
    cv.text(624.0, 166.0, HEADING, "DESTINATION 2 · SENS", theme::INK_MUTED);
    for k in 0..MATRIX_SLOTS {
        let y = 172.0 + ROW_H * k as f32;
        cv.painter.line_segment([cv.at(38.0, y), cv.at(962.0, y)], Stroke::new(1.0_f32, theme::HAIRLINE));
    }

    for (slot, m) in state.local.matrix.into_iter().enumerate() {
        let row = Row { slot, yc: ROW0 + ROW_H * slot as f32, off: is_off(m.source) };
        let number_color = if row.off { theme::INK_MUTED } else { theme::INK };
        let _ = zerosize_ui::paint_tracked(&cv.painter, cv.baseline(38.0, row.yc + 8.0, Type::VALUE_XL), Align2::LEFT_CENTER, &(slot + 1).to_string(), Type::VALUE_XL, number_color);

        source_cell(ui, &cv, state, actions, row, m.source);
        for (d, (dest, sens)) in [(m.dest1, m.sens1), (m.dest2, m.sens2)].into_iter().enumerate() {
            sense_cell(ui, &cv, state, actions, row, d, sens);
            dest_cell(ui, &cv, state, actions, row, d, dest);
        }
    }

    let strip = Canvas { painter: ui.painter().with_clip_rect(strip_rect), rect };
    controllers_strip(ui, &strip, state, actions);
}

/// The CONTROLLERS strip: the C1, C2 and BEAM rings and the X-Y pad, read from the engine's
/// controller values and the Pad Hold switch.
fn controllers_strip(ui: &mut egui::Ui, cv: &Canvas, state: &mut NativeUiState, actions: &mut Vec<NativeAction>) {
    cv.painter.line_segment([cv.at(38.0, 562.0), cv.at(962.0, 562.0)], Stroke::new(1.0_f32, theme::HAIRLINE));
    cv.text(38.0, 610.0, Type::BUTTON, "CONTROLLERS", theme::INK);
    cv.text(38.0, 632.0, HEADING, "HOST PARAMETERS", theme::INK_MUTED);
    let engine = state.engine.controllers;
    for (c, name, x) in CONTROLLER_RINGS {
        controller_ring(ui, cv, actions, c, name, x, controller_value(engine, c));
    }
    let pad = (controller_value(engine, Controller::PadX), controller_value(engine, Controller::PadY));
    xy_pad(ui, cv, actions, state.local.pad_hold, pad);
}

/// The engine's value of controller `c`, from `EngineInfo.controllers` in [`Controller::ALL`] order.
fn controller_value(engine: [u8; 5], c: Controller) -> u8 {
    Controller::ALL.iter().position(|&k| k == c).and_then(|i| engine.get(i)).copied().unwrap_or(0)
}

/// One controller as a mini ring with its caption and value beside it. A drag, scroll, typed value or
/// Alt-click queues the gesture's edits. Double-click to type, Alt-click to reset.
fn controller_ring(ui: &mut egui::Ui, cv: &Canvas, actions: &mut Vec<NativeAction>, c: Controller, name: &str, x: f32, engine: u8) {
    let id = ui.scope_id().with(("mx_ctl", name));
    let running: Option<u8> = get_temp(ui, id);
    let pressed = ui.input(|i| i.pointer.primary_down());
    let ring = Rect::from_center_size(cv.at(x, RING_Y), Vec2::splat(RingSize::Mini.diameter()));
    let before = running.unwrap_or(engine);
    let value_pos = cv.baseline(x + CAPTION_DX, 642.0, VALUE);
    let entry_at = value_rect(&cv.painter, value_pos, VALUE, &before.to_string());
    let spec = RingSpec { label: "", value: i32::from(before), min: 0, max: 127, default: 0, signed: false, entry_at: Some(entry_at) };
    let salt = format!("mx_ctl_{name}");
    let changed = kit::value_ring(ui, &salt, ring, RingSize::Mini, &spec).map(|v| v.clamp(0, 127) as u8);
    let (edits, next) = ring_gesture(c, running, changed, pressed);
    set_temp(ui, id, next);
    actions.extend(edits.into_iter().map(NativeAction::Controller));

    let shown = changed.or(running).unwrap_or(engine);
    cv.text(x + CAPTION_DX, RING_Y - 4.0, HEADING, name, theme::INK_SEC);
    if !kit::ring_typing(ui, &salt) {
        cv.text(x + CAPTION_DX, 642.0, VALUE, &shown.to_string(), if shown == 0 { theme::INK_MUTED } else { theme::INK });
    }
}

/// The rect a value `text` covers in `style`, its left edge at `pos` and centred on it vertically:
/// the field that types the value centres on this.
fn value_rect(painter: &Painter, pos: Pos2, style: Type, text: &str) -> Rect {
    let width = zerosize_ui::tracked_width(painter, style, text);
    Rect::from_min_size(pos - Vec2::new(0.0, style.size * 0.5), Vec2::new(width, style.size))
}

/// The edits of one frame of a ring gesture, and the value the gesture holds afterwards. A value
/// changed while the button is held starts the gesture (`Begin`) and continues it (`Set`). A change
/// with the button up (a scroll step, a typed value, an Alt-click) is a gesture of its own, closed at once.
/// Releasing the button closes the gesture.
fn ring_gesture(c: Controller, running: Option<u8>, changed: Option<u8>, pressed: bool) -> (Vec<ControllerEdit>, Option<u8>) {
    let mut edits = Vec::new();
    let mut next = running;
    if let Some(v) = changed {
        if running.is_none() {
            edits.push(ControllerEdit::Begin(c));
        }
        edits.push(ControllerEdit::Set(c, f32::from(v) / 127.0));
        next = Some(v);
    }
    if !pressed && next.is_some() {
        edits.push(ControllerEdit::End(c));
        next = None;
    }
    (edits, next)
}

/// The X-Y pad: a square whose position sets both controllers. A press or drag anywhere on it moves
/// the dot, clamped to the square; releasing it returns the pad to the centre unless Pad Hold is on.
fn xy_pad(ui: &mut egui::Ui, cv: &Canvas, actions: &mut Vec<NativeAction>, hold: bool, engine: (u8, u8)) {
    let square = Rect::from_min_max(cv.at(PAD_TL.0, PAD_TL.1), cv.at(PAD_BR.0, PAD_BR.1));
    let id = ui.scope_id().with("mx_pad");
    let resp = ui.interact(square, id, Sense::click_and_drag());
    let running: Option<(u8, u8)> = get_temp(ui, id);
    let down = resp.is_pointer_button_down_on();
    let pointed = resp.interact_pointer_pos().map(|p| pad_value(square, p));
    let (edits, next) = pad_gesture(running, pointed, down, hold);
    set_temp(ui, id, next);
    actions.extend(edits.into_iter().map(NativeAction::Controller));

    let (x, y) = next.or(running).unwrap_or(engine);
    let dot = Pos2::new(square.left() + f32::from(x) / 127.0 * square.width(), square.bottom() - f32::from(y) / 127.0 * square.height());
    let painter = &cv.painter;
    painter.rect_filled(square, CornerRadius::ZERO, theme::ELEVATED);
    painter.rect_stroke(square, CornerRadius::ZERO, Stroke::new(1.0_f32, theme::HAIRLINE), StrokeKind::Inside);
    let centre_line = Stroke::new(1.0_f32, theme::with_alpha(theme::HAIRLINE, 170));
    painter.line_segment([Pos2::new(square.center().x, square.top()), Pos2::new(square.center().x, square.bottom())], centre_line);
    painter.line_segment([Pos2::new(square.left(), square.center().y), Pos2::new(square.right(), square.center().y)], centre_line);
    let cross = Stroke::new(1.0_f32, theme::with_alpha(theme::ACCENT, 90));
    painter.line_segment([Pos2::new(dot.x, square.top()), Pos2::new(dot.x, square.bottom())], cross);
    painter.line_segment([Pos2::new(square.left(), dot.y), Pos2::new(square.right(), dot.y)], cross);
    painter.circle_filled(dot, 6.0 * K, theme::ACCENT);

    cv.text(846.0, 592.0, HEADING, "PAD", theme::INK_SEC);
    cv.text(846.0, 618.0, VALUE, &format!("X {x}"), theme::INK);
    cv.text(846.0, 642.0, VALUE, &format!("Y {y}"), theme::INK);
}

/// The normalized value of the pad's X and Y for a point `p` on `square`: X grows to the right, Y to
/// the top, both `0..=127`, and a point past an edge clamps to that edge.
pub(super) fn pad_value(square: Rect, p: Pos2) -> (u8, u8) {
    let fx = ((p.x - square.left()) / square.width()).clamp(0.0, 1.0);
    let fy = ((square.bottom() - p.y) / square.height()).clamp(0.0, 1.0);
    ((fx * 127.0).round() as u8, (fy * 127.0).round() as u8)
}

/// The edits sent when the pad is released: both axes back to the centre, unless Pad Hold keeps the
/// dot where it was left (`None`).
pub(super) fn pad_release(hold: bool) -> Option<[ControllerEdit; 2]> {
    (!hold).then_some([ControllerEdit::Set(Controller::PadX, PAD_CENTRE), ControllerEdit::Set(Controller::PadY, PAD_CENTRE)])
}

/// The edits of one frame of a pad gesture, and the position the gesture holds afterwards. A press
/// or drag (`down`, with the pointer's `pointer` position on the pad) begins the gesture on both axes
/// and follows the pointer. Releasing closes it: the release edits, then one `End` per axis.
fn pad_gesture(running: Option<(u8, u8)>, pointer: Option<(u8, u8)>, down: bool, hold: bool) -> (Vec<ControllerEdit>, Option<(u8, u8)>) {
    let mut edits = Vec::new();
    let mut next = running;
    if down {
        if let Some((x, y)) = pointer {
            if running.is_none() {
                edits.extend([ControllerEdit::Begin(Controller::PadX), ControllerEdit::Begin(Controller::PadY)]);
            }
            edits.extend([ControllerEdit::Set(Controller::PadX, f32::from(x) / 127.0), ControllerEdit::Set(Controller::PadY, f32::from(y) / 127.0)]);
            next = Some((x, y));
        }
    } else if running.is_some() {
        edits.extend(pad_release(hold).into_iter().flatten());
        edits.extend([ControllerEdit::End(Controller::PadX), ControllerEdit::End(Controller::PadY)]);
        next = None;
    }
    (edits, next)
}

/// The value a widget keeps in egui's memory between frames, if it has one.
fn get_temp<T: Clone + Send + Sync + 'static>(ui: &egui::Ui, id: egui::Id) -> Option<T> {
    ui.data(|d| d.get_temp::<T>(id))
}

/// Keep `value` in egui's memory for the widget `id`, or forget it when `None`.
fn set_temp<T: Clone + Send + Sync + 'static>(ui: &egui::Ui, id: egui::Id, value: Option<T>) {
    ui.data_mut(|d| match value {
        Some(v) => {
            d.insert_temp(id, v);
        }
        None => d.remove::<T>(id),
    });
}

/// The source's short label over its words. Clicking either opens the source picker; a double-click
/// types a source (`CC07`) and Enter sets it.
fn source_cell(ui: &mut egui::Ui, cv: &Canvas, state: &mut NativeUiState, actions: &mut Vec<NativeAction>, row: Row, source: u8) {
    let (short, words) = label_text(matrix_labels::source(source));
    let hit = Rect::from_min_max(cv.at(SOURCE_X - 6.0, row.yc - 22.0), cv.at(SOURCE_X + SOURCE_LABEL_W, row.yc + 22.0));
    let resp = ui.interact(hit, ui.scope_id().with(("mx_source", row.slot)), Sense::click());
    let at = cv.text_rect(SOURCE_X, row.yc - 3.0, SHORT, short);
    let last = i32::try_from(matrix_labels::SOURCES.len() - 1).unwrap_or(0);
    let read = |t: &str| typed::read(t, 0, last, &|v: i32| matrix_labels::SOURCES[v as usize].short.to_owned());
    let entry = typed::name_entry(ui, &resp, at, short, &read, true);
    if let Some(v) = entry.value {
        let bytes = write(state, row.slot, MatrixField::Source, v);
        state.emit(actions, bytes);
    }
    if entry.list_opens {
        state.open_picker(ActivePicker::MatrixSource { slot: row.slot as u8 });
    }
    let short_color = if row.off {
        theme::INK_MUTED
    } else if resp.hovered() {
        theme::ACCENT
    } else {
        theme::INK
    };
    if !entry.editing {
        cv.text(SOURCE_X, row.yc - 3.0, SHORT, short, short_color);
    }
    let words = cv.fit(words, WORDS, SOURCE_LABEL_W);
    cv.text(SOURCE_X, row.yc + 17.0, WORDS, &words, if row.off { theme::INK_MUTED } else { theme::INK_SEC });
}

/// The sense of destination `d` as a small signed ring, with its value beside it. A change is
/// written to the engine.
fn sense_cell(ui: &mut egui::Ui, cv: &Canvas, state: &mut NativeUiState, actions: &mut Vec<NativeAction>, row: Row, d: usize, sens: i8) {
    let cx = DEST_RING_X[d];
    let ring = Rect::from_center_size(cv.at(cx, row.yc), Vec2::splat(RingSize::Mini.diameter()));
    let value_pos = cv.at(cx + VALUE_DX, row.yc);
    let entry_at = value_rect(&cv.painter, value_pos, VALUE, &sens_text(i32::from(sens)));
    let default = loaded_sense(state, row.slot, d);
    let spec = RingSpec { label: "", value: i32::from(sens), min: -SENS_MAX, max: SENS_MAX, default, signed: true, entry_at: Some(entry_at) };
    let salt = format!("mx_sense{d}_{}", row.slot);
    let changed = kit::value_ring(ui, &salt, ring, RingSize::Mini, &spec);
    if let Some(v) = changed {
        sense_edit(state, actions, row.slot, d, v);
    }
    if !kit::ring_typing(ui, &salt) {
        let shown = changed.unwrap_or(i32::from(sens));
        let color = if row.off || shown == 0 { theme::INK_MUTED } else { theme::INK };
        let _ = zerosize_ui::paint_tracked(&cv.painter, value_pos, Align2::LEFT_CENTER, &sens_text(shown), VALUE, color);
    }
}

/// The sense of destination `d` in row `slot` as the loaded patch has it: the Alt-click default of its ring.
fn loaded_sense(state: &NativeUiState, slot: usize, d: usize) -> i32 {
    let m = state.stored().matrix[slot];
    i32::from(if d == 0 { m.sens1 } else { m.sens2 })
}

/// Write destination `d`'s sense of `slot`. It is the same whether the row's source is OFF or not: an
/// OFF row keeps its destinations and senses editable.
pub(super) fn sense_edit(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, slot: usize, d: usize, v: i32) {
    let field = if d == 0 { MatrixField::Sens1 } else { MatrixField::Sens2 };
    let bytes = write(state, slot, field, v);
    state.emit(actions, bytes);
}

/// The destination's short label over its words. Clicking either opens the destination picker, which
/// Alt-click does not; a double-click types a destination (`TVA-LVL`) and Enter sets it.
fn dest_cell(ui: &mut egui::Ui, cv: &Canvas, state: &mut NativeUiState, actions: &mut Vec<NativeAction>, row: Row, d: usize, dest: u8) {
    let label = matrix_labels::dest(dest);
    let (short, words) = label_text(label);
    let off = row.off || label.is_some_and(|l| l.group == Group::Off);
    let x = DEST_RING_X[d] + DEST_LABEL_DX;
    let hit = Rect::from_min_max(cv.at(x - 6.0, row.yc - 22.0), cv.at(x + DEST_LABEL_W, row.yc + 22.0));
    let resp = ui.interact(hit, ui.scope_id().with(("mx_dest", row.slot, d)), Sense::click());
    let at = cv.text_rect(x, row.yc - 3.0, SHORT, short);
    let last = i32::try_from(matrix_labels::DESTS.len() - 1).unwrap_or(0);
    let read = |t: &str| typed::read(t, 0, last, &|v: i32| matrix_labels::DESTS[v as usize].short.to_owned());
    let entry = typed::name_entry(ui, &resp, at, short, &read, true);
    let second = d == 1;
    if let Some(v) = entry.value {
        let field = if second { MatrixField::Dest2 } else { MatrixField::Dest1 };
        let bytes = write(state, row.slot, field, v);
        state.emit(actions, bytes);
    }
    if entry.list_opens {
        state.open_picker(ActivePicker::MatrixDest { slot: row.slot as u8, second });
    }
    let short_color = if off {
        theme::INK_MUTED
    } else if resp.hovered() {
        theme::ACCENT
    } else {
        theme::INK
    };
    if !entry.editing {
        cv.text(x, row.yc - 3.0, SHORT, short, short_color);
    }
    let words = cv.fit(words, WORDS, DEST_LABEL_W);
    cv.text(x, row.yc + 17.0, WORDS, &words, if off { theme::INK_MUTED } else { theme::INK_SEC });
}

/// The short and words text of a matrix label: `?` and nothing for a value the table does not name.
fn label_text(label: Option<&matrix_labels::Label>) -> (&'static str, &'static str) {
    label.map_or(("?", ""), |l| (l.short, l.words))
}

/// Signed text of a sense: `+40`, `-12`, `0`.
fn sens_text(v: i32) -> String {
    if v > 0 { format!("+{v}") } else { v.to_string() }
}

/// Whether a source value is OFF: the label is OFF (value 0, or the hole at 32). Unknown values
/// are not OFF.
fn is_off(source: u8) -> bool {
    matrix_labels::source(source).is_some_and(|l| l.group == Group::Off)
}

/// The number of slots whose source is not OFF.
pub(super) fn in_use(m: &[MatrixSlot; MATRIX_SLOTS]) -> usize {
    m.iter().filter(|s| !is_off(s.source)).count()
}

/// Set one field of `slot` in the local copy and return its `SysEx` `DT1`: a source or destination
/// is a 7-bit value, a sense is biased by 64. Returns no bytes for a slot past the end.
pub(super) fn write(state: &mut NativeUiState, slot: usize, field: MatrixField, v: i32) -> Vec<u8> {
    let Some(m) = state.local.matrix.get_mut(slot) else {
        return Vec::new();
    };
    let addr = addr_patch_common(matrix_pid(slot, field));
    match field {
        MatrixField::Source => {
            m.source = v.clamp(0, SOURCE_MAX) as u8;
            dt1_u7(addr, m.source)
        }
        MatrixField::Dest1 => {
            m.dest1 = v.clamp(0, DEST_MAX) as u8;
            dt1_u7(addr, m.dest1)
        }
        MatrixField::Dest2 => {
            m.dest2 = v.clamp(0, DEST_MAX) as u8;
            dt1_u7(addr, m.dest2)
        }
        MatrixField::Sens1 => {
            m.sens1 = v.clamp(-SENS_MAX, SENS_MAX) as i8;
            dt1_biased(addr, i32::from(m.sens1), SENS_BIAS)
        }
        MatrixField::Sens2 => {
            m.sens2 = v.clamp(-SENS_MAX, SENS_MAX) as i8;
            dt1_biased(addr, i32::from(m.sens2), SENS_BIAS)
        }
    }
}

/// One group of a picker: its heading (none for OFF) and its entries as `(value, caption)`.
pub(super) struct Section {
    pub heading: Option<&'static str>,
    pub items: Vec<(u16, String)>,
}

/// The source picker's sections, in picker order, filtered by the lower-case query `q`.
pub(super) fn source_sections(q: &str) -> Vec<Section> {
    sections(&matrix_labels::SOURCES, &SOURCE_GROUPS, q, source_caption)
}

/// The destination picker's sections, in picker order, filtered by the lower-case query `q`.
pub(super) fn dest_sections(q: &str) -> Vec<Section> {
    sections(&matrix_labels::DESTS, &DEST_GROUPS, q, dest_caption)
}

/// The non-empty sections of `labels`: one per group, in the order of `groups`.
fn sections(labels: &[matrix_labels::Label], groups: &[(Group, &'static str)], q: &str, caption: fn(&matrix_labels::Label) -> String) -> Vec<Section> {
    groups
        .iter()
        .filter_map(|&(group, head)| {
            let items = group_items(labels, group, q, caption);
            (!items.is_empty()).then(|| Section { heading: (group != Group::Off).then_some(head), items })
        })
        .collect()
}

/// The entries of `group` in `labels` whose caption or short label matches `q`. Only index 0 is OFF:
/// the hole at 32 is not offered.
fn group_items(labels: &[matrix_labels::Label], group: Group, q: &str, caption: fn(&matrix_labels::Label) -> String) -> Vec<(u16, String)> {
    labels
        .iter()
        .enumerate()
        .filter(|(i, l)| l.group == group && !(group == Group::Off && *i != 0))
        .filter(|(_, l)| q.is_empty() || caption(l).to_ascii_lowercase().contains(q) || l.short.to_ascii_lowercase().contains(q))
        .map(|(i, l)| (i as u16, caption(l)))
        .collect()
}

/// A source's picker caption: `CC01 · MOD WHEEL`.
fn source_caption(l: &matrix_labels::Label) -> String {
    if l.words.is_empty() { l.short.to_owned() } else { format!("{} · {}", l.short, l.words) }
}

/// A destination's picker caption: its words, under the group heading.
fn dest_caption(l: &matrix_labels::Label) -> String {
    if l.words.is_empty() { l.short.to_owned() } else { l.words.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::Sender;
    use crate::native_ui::NativeUiState;
    use crate::native_ui::tests::{Atlas, render_screen};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use vxt_engine::controllers::CHANNEL;
    use vxt_engine::synth_state::{dt1_biased, dt1_u7};
    use vxt_engine::{AudioPort, Config, Engine, EngineHandle, Status};

    #[test]
    fn writing_a_source_sends_its_dt1_and_updates_local() {
        let mut st = NativeUiState::default();
        assert_eq!(write(&mut st, 0, MatrixField::Source, 104), dt1_u7([0x10, 0, 0, 0x4A], 104));
        assert_eq!(st.local.matrix[0].source, 104);
    }

    #[test]
    fn writing_a_sense_biases_by_64() {
        let mut st = NativeUiState::default();
        assert_eq!(write(&mut st, 7, MatrixField::Sens2, -63), dt1_biased([0x10, 0, 0, 0x71], -63, 64));
        assert_eq!(st.local.matrix[7].sens2, -63);
    }

    #[test]
    fn an_off_row_still_writes() {
        let mut st = NativeUiState::default();
        assert_eq!(st.local.matrix[0].source, 0);
        let bytes = write(&mut st, 0, MatrixField::Dest1, 5);
        assert_ne!(bytes, Vec::<u8>::new());
        assert_eq!(st.local.matrix[0].dest1, 5);
    }

    #[test]
    fn a_slot_past_the_end_writes_nothing() {
        let mut st = NativeUiState::default();
        assert_eq!(write(&mut st, MATRIX_SLOTS, MatrixField::Source, 1), Vec::<u8>::new());
    }

    #[test]
    fn in_use_counts_sources_that_are_not_off() {
        let mut m = [MatrixSlot::default(); MATRIX_SLOTS];
        for (slot, source) in m.iter_mut().zip([107, 1, 97, 96, 108, 105]) {
            slot.source = source;
        }
        assert_eq!(in_use(&m), 6);
    }

    #[test]
    fn the_hole_at_32_is_off_and_unknown_values_are_in_use() {
        let mut m = [MatrixSlot::default(); MATRIX_SLOTS];
        m[0].source = 32;
        assert_eq!(in_use(&m), 0);
        m[1].source = 120;
        assert_eq!(in_use(&m), 1);
    }

    #[test]
    fn the_source_picker_lists_off_then_the_groups_without_the_hole() {
        let sections = source_sections("");
        let all: Vec<u16> = sections.iter().flat_map(|s| s.items.iter().map(|(v, _)| *v)).collect();
        assert_eq!(all.len(), 108, "every source but the hole at 32");
        assert!(!all.contains(&32));
        assert_eq!(sections[0].heading, None);
        assert_eq!(sections[0].items, vec![(0, "OFF".to_owned())]);
        assert_eq!(sections[1].heading, Some("MIDI CC"));
    }

    /// A sense ring's Alt-click default is the loaded patch's sense of that destination, not 0.
    #[test]
    fn a_sense_ring_resets_to_the_loaded_patch_sense() {
        let mut st = NativeUiState::default();
        let mut loaded = vxt_engine::synth_state::SynthState::default();
        loaded.matrix[2].sens1 = -17;
        loaded.matrix[2].sens2 = 33;
        st.sync_from_engine(Some(loaded), false);
        st.local.matrix[2].sens1 = 5;
        assert_eq!(loaded_sense(&st, 2, 0), -17);
        assert_eq!(loaded_sense(&st, 2, 1), 33);
    }

    #[test]
    fn an_off_row_still_writes_through_the_sense_control() {
        let mut st = NativeUiState::default();
        assert_eq!(st.local.matrix[0].source, 0, "row 1 is OFF");
        let mut actions = Vec::new();
        sense_edit(&mut st, &mut actions, 0, 0, 5);
        assert_eq!(st.local.matrix[0].sens1, 5);
        assert!(actions.iter().any(|a| matches!(a, NativeAction::MidiRaw(bytes) if !bytes.is_empty())));
    }

    #[test]
    fn the_filter_matches_the_short_label_too() {
        let dest = matrix_labels::DESTS.iter().position(|l| l.short == "OSC1-PITCH").expect("OSC1-PITCH is a destination");
        let found: Vec<u16> = dest_sections("osc1-pitch").iter().flat_map(|s| s.items.iter().map(|(v, _)| *v)).collect();
        assert!(found.contains(&(dest as u16)));
        let knob = matrix_labels::SOURCES.iter().position(|l| l.short == "KNOB1").expect("KNOB1 is a source");
        let found: Vec<u16> = source_sections("knob").iter().flat_map(|s| s.items.iter().map(|(v, _)| *v)).collect();
        assert!(found.contains(&(knob as u16)));
    }

    #[test]
    fn unknown_labels_fall_back_to_a_question_mark() {
        assert!(matrix_labels::source(120).is_none());
        assert!(matrix_labels::dest(90).is_none());
        assert_eq!(label_text(matrix_labels::source(120)), ("?", ""));
        assert_eq!(label_text(matrix_labels::dest(90)), ("?", ""));
    }

    #[test]
    fn pad_corners_map_to_the_range_ends() {
        let square = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::splat(70.0));
        assert_eq!(pad_value(square, square.left_bottom()), (0, 0));
        assert_eq!(pad_value(square, square.right_top()), (127, 127));
        let (x, y) = pad_value(square, square.center());
        assert!((i32::from(x) - 64).abs() <= 1 && (i32::from(y) - 64).abs() <= 1, "centre is ({x}, {y})");
    }

    #[test]
    fn a_drag_past_the_edge_clamps() {
        let square = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::splat(70.0));
        let out = 50.0;
        assert_eq!(pad_value(square, Pos2::new(square.left() - out, square.bottom() + out)), (0, 0));
        assert_eq!(pad_value(square, Pos2::new(square.right() + out, square.top() - out)), (127, 127));
    }

    #[test]
    fn releasing_the_pad_without_hold_returns_to_the_centre() {
        let centre = 64.0 / 127.0;
        assert_eq!(pad_release(false), Some([ControllerEdit::Set(Controller::PadX, centre), ControllerEdit::Set(Controller::PadY, centre)]));
        assert_eq!(pad_release(true), None);
    }

    #[test]
    fn a_pad_drag_begins_sets_and_ends_each_axis_once() {
        let (edits, running) = pad_gesture(None, Some((10, 20)), true, false);
        assert_eq!(
            edits,
            vec![
                ControllerEdit::Begin(Controller::PadX),
                ControllerEdit::Begin(Controller::PadY),
                ControllerEdit::Set(Controller::PadX, 10.0 / 127.0),
                ControllerEdit::Set(Controller::PadY, 20.0 / 127.0),
            ]
        );
        assert_eq!(running, Some((10, 20)));
        let (edits, running) = pad_gesture(running, Some((12, 22)), true, false);
        assert_eq!(edits.len(), 2, "a held drag sends only its Sets");
        assert_eq!(running, Some((12, 22)));
        let (edits, running) = pad_gesture(running, None, false, false);
        assert_eq!(edits.len(), 4, "release sends the centre Sets, then one End per axis");
        assert_eq!(edits[2], ControllerEdit::End(Controller::PadX));
        assert_eq!(edits[3], ControllerEdit::End(Controller::PadY));
        assert_eq!(running, None);
    }

    #[test]
    fn a_ring_drag_is_one_gesture_and_a_scroll_is_one_step() {
        let (edits, running) = ring_gesture(Controller::C1, None, Some(3), true);
        assert_eq!(edits, vec![ControllerEdit::Begin(Controller::C1), ControllerEdit::Set(Controller::C1, 3.0 / 127.0)]);
        assert_eq!(running, Some(3));
        let (edits, running) = ring_gesture(Controller::C1, running, Some(4), true);
        assert_eq!(edits, vec![ControllerEdit::Set(Controller::C1, 4.0 / 127.0)]);
        let (edits, running) = ring_gesture(Controller::C1, running, None, false);
        assert_eq!(edits, vec![ControllerEdit::End(Controller::C1)]);
        assert_eq!(running, None);
        let (edits, running) = ring_gesture(Controller::Beam, None, Some(9), false);
        assert_eq!(
            edits,
            vec![ControllerEdit::Begin(Controller::Beam), ControllerEdit::Set(Controller::Beam, 9.0 / 127.0), ControllerEdit::End(Controller::Beam)]
        );
        assert_eq!(running, None);
    }

    #[test]
    fn unknown_values_render_without_panicking() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut st = NativeUiState::default();
        st.local.matrix[0] = MatrixSlot { source: 120, dest1: 90, sens1: 5, dest2: 78, sens2: -3 };
        let mut atlas = Atlas::default();
        let _ = render_screen(&ctx, &mut atlas, &mut |ui, rect| draw(ui, rect, &mut st, None, &mut Vec::new()));
    }

    /// Plays audio at the real-time rate for `wall` and returns its RMS level.
    fn paced_rms(audio: &mut AudioPort, wall: Duration) -> f64 {
        let start = Instant::now();
        let mut block = [[0.0f32; 2]; 512];
        let mut pulled = 0u64;
        let (mut sum, mut count) = (0.0f64, 0usize);
        while start.elapsed() < wall {
            let n = audio.pop_frames(&mut block);
            for &s in block[..n].iter().flatten() {
                sum += f64::from(s) * f64::from(s);
                count += 1;
            }
            pulled += block.len() as u64;
            let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        (sum / count.max(1) as f64).sqrt()
    }

    /// Plays until the outbox has sent its queued `SysEx`, then a moment more.
    fn settle(engine: &EngineHandle, audio: &mut AudioPort) {
        let start = Instant::now();
        while engine.sysex_queued() > 0 && start.elapsed() < Duration::from_secs(30) {
            let _ = paced_rms(audio, Duration::from_millis(20));
        }
        let _ = paced_rms(audio, Duration::from_millis(100));
    }

    /// Boots the firmware named by `VSYNTH_XT_ZIP` (cache folder `VSYNTH_XT_CACHE`) and waits until
    /// the engine is ready and its controller CCs are assigned. `None` with a skip note when the
    /// variable is unset.
    fn boot_firmware() -> Option<(EngineHandle, AudioPort)> {
        let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
            eprintln!("skipped: VSYNTH_XT_ZIP is unset");
            return None;
        };
        let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| std::env::temp_dir().join("vsynth-xt-cache"), PathBuf::from);
        let mut engine = Engine::start(Config::new(zip, cache)).expect("the engine starts");
        // Without publishing on, the engine keeps no synth state to read back.
        engine.set_state_publishing(true);
        assert!(matches!(engine.wait_ready(Duration::from_mins(15)), Status::Ready { .. }), "the engine is ready");
        let mut audio = engine.take_audio().expect("the audio port");
        let gate = Instant::now();
        while !audio.is_ready() && gate.elapsed() < Duration::from_mins(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(audio.is_ready(), "the audio side never became ready");
        let gate = Instant::now();
        while !audio.controllers_assigned() && gate.elapsed() < Duration::from_mins(2) {
            let _ = paced_rms(&mut audio, Duration::from_millis(100));
        }
        assert!(audio.controllers_assigned(), "the controller CC assignments never left the outbox");
        let _ = paced_rms(&mut audio, Duration::from_secs(1));
        Some((engine, audio))
    }

    #[test]
    fn firmware_matrix_edit_reads_back() {
        let Some((engine, mut audio)) = boot_firmware() else { return };
        let want = MatrixSlot { source: 105, dest1: 65, sens1: -20, dest2: 40, sens2: 12 };
        let mut ui = NativeUiState::default();
        let writes = [
            write(&mut ui, 3, MatrixField::Source, i32::from(want.source)),
            write(&mut ui, 3, MatrixField::Dest1, i32::from(want.dest1)),
            write(&mut ui, 3, MatrixField::Sens1, i32::from(want.sens1)),
            write(&mut ui, 3, MatrixField::Dest2, i32::from(want.dest2)),
            write(&mut ui, 3, MatrixField::Sens2, i32::from(want.sens2)),
        ];
        let waited = Instant::now();
        let before = loop {
            if let Some(s) = engine.synth_state(0) {
                break s;
            }
            assert!(waited.elapsed() < Duration::from_mins(2), "the engine never published a synth state");
            let _ = paced_rms(&mut audio, Duration::from_millis(100));
        };
        assert_ne!(before.matrix[3], want, "the patch already holds the value the test writes");
        for bytes in writes {
            assert!(!bytes.is_empty(), "slot 3 is in range");
            assert!(engine.send_midi_raw(bytes), "the engine takes the message");
        }
        let started = Instant::now();
        let mut seen = before.generation;
        let readback = loop {
            if let Some(s) = engine.synth_state(seen) {
                seen = s.generation;
                if s.matrix[3] == want {
                    break s;
                }
            }
            assert!(started.elapsed() < Duration::from_mins(2), "the readback never shows slot 3: {:?}", engine.synth_state(seen).map(|s| s.matrix[3]));
            let _ = paced_rms(&mut audio, Duration::from_millis(20));
        };
        assert_eq!(readback.matrix[3], want);
    }

    /// On the OS's own patches: the selected zone stays while the next patch plays it, and the editor is
    /// back on a zone that sounds when it does not.
    #[test]
    fn firmware_the_editor_shows_a_zone_the_patch_plays() {
        if crate::native_ui::skip_real_time_test() {
            return;
        }
        let Some((engine, mut audio)) = boot_firmware() else { return };
        let mut ui = NativeUiState::default();
        let mut follow = |ui: &mut NativeUiState, number: u16| {
            let mut actions = Vec::new();
            ui.select_patch(&mut actions, number, None);
            for action in actions {
                if let crate::native_ui::NativeAction::MidiRaw(bytes) = action {
                    assert!(engine.send_midi_raw(bytes));
                }
            }
            // Well past the load, as the editor's frames would follow it.
            for _ in 0..75 {
                let _ = paced_rms(&mut audio, Duration::from_millis(20));
                ui.sync_from_engine(engine.synth_state(ui.engine_generation), false);
            }
            assert_eq!(ui.local.patch_num, number);
        };
        // Patch 003 plays two zones, 005 all sixteen and 019 only the first.
        follow(&mut ui, 2);
        ui.select_zone(1);
        follow(&mut ui, 4);
        assert_eq!(ui.active_zone, 1, "patch 005 plays zone 2");
        follow(&mut ui, 18);
        assert_eq!(ui.active_zone, 0, "patch 019 plays zone 1 only");
        let zone = ui.local.zones[usize::from(ui.active_zone)];
        assert!(zone.osc1.sw && zone.osc2.sw && zone.tva_sw);
    }

    /// A project that was saved on a silent TB filter sounds once the type is picked again, from
    /// another type and over itself: the page's own messages, heard on the emulated synth. It measures
    /// levels over wall-clock windows, so it needs `--release`; a debug build skips it.
    #[test]
    fn firmware_picking_a_silent_tb_filter_makes_it_sound() {
        use crate::native_ui::{NativeAction, Reference, page_filter, page_osc};
        if crate::native_ui::skip_real_time_test() {
            return;
        }
        let Some((engine, mut audio)) = boot_firmware() else { return };
        let note = |audio: &mut AudioPort| {
            settle(&engine, audio);
            assert!(engine.send_midi_raw(vec![0x90, 48, 100]));
            let _ = paced_rms(audio, Duration::from_millis(200));
            let level = paced_rms(audio, Duration::from_millis(500));
            assert!(engine.send_midi_raw(vec![0x80, 48, 0, 0xB0, 120, 0]));
            let _ = paced_rms(audio, Duration::from_millis(600));
            level
        };
        // The saved project: every zone on a TB filter with no level, and no other way out.
        let mut ui = NativeUiState { local: engine.synth_state(0).expect("a synth state"), ..NativeUiState::default() };
        for zone in 0..16 {
            ui.active_zone = zone;
            let mut writes = vec![
                page_osc::structure_write(&mut ui, 0),
                page_filter::write_cosm_sw(&mut ui, false, true),
                page_filter::write_cosm_sw(&mut ui, true, false),
                page_filter::write_cosm_type_only(&mut ui, false, 16),
            ];
            writes.extend((0..16).map(|p| page_filter::write_cosm_param(&mut ui, false, p, if p == 0 { 79 } else { 0 })));
            for bytes in writes {
                assert!(engine.send_midi_raw(bytes));
            }
        }
        let saved = ui.local.clone();
        let silent = note(&mut audio);
        for path in [&[10_u8, 16][..], &[16]] {
            let mut ui = NativeUiState { local: saved.clone(), reference: Reference::Following(Some(saved.clone())), ..NativeUiState::default() };
            let mut actions = Vec::new();
            for zone in 0..16 {
                ui.active_zone = zone;
                for &t in path {
                    let bytes = page_filter::write_cosm_type(&mut ui, false, t);
                    ui.emit(&mut actions, bytes);
                }
            }
            for action in actions {
                if let NativeAction::MidiRaw(bytes) = action {
                    assert!(engine.send_midi_raw(bytes));
                }
            }
            let level = note(&mut audio);
            eprintln!("picked {path:?}: silent {silent:.4}, then {level:.4}");
            assert!(level > silent * 10.0 && level > 0.01, "picked {path:?}: {silent} then {level}");
            // Silent again for the next path.
            for zone in 0..16 {
                ui.active_zone = zone;
                assert!(engine.send_midi_raw(page_filter::write_cosm_param(&mut ui, false, 10, 0)));
            }
            settle(&engine, &mut audio);
        }
    }

    /// C1 at 127 lowers a held note through a KNOB1 -> TVA level slot. It measures the level over
    /// wall-clock windows, so it needs `--release`; a debug build skips it.
    #[test]
    fn firmware_c1_parameter_moves_a_knob1_destination() {
        const KNOB1: i32 = 105;
        const TVA_LEVEL: i32 = 65;
        if crate::native_ui::skip_real_time_test() {
            return;
        }
        let Some((engine, mut audio)) = boot_firmware() else { return };
        let mut ui = NativeUiState::default();
        for bytes in [
            write(&mut ui, 0, MatrixField::Source, KNOB1),
            write(&mut ui, 0, MatrixField::Dest1, TVA_LEVEL),
            write(&mut ui, 0, MatrixField::Sens1, -63),
        ] {
            assert!(engine.send_midi_raw(bytes), "the engine takes the message");
        }
        assert!(engine.send_midi_raw(vec![0x90 | CHANNEL, 60, 100]), "the engine takes the note");
        settle(&engine, &mut audio);

        // Controller values in `Controller::ALL` order: C1, C2, Pad X, Pad Y, Beam.
        let mut sender = Sender::default();
        for msg in sender.changes([0, 0, 64, 64, 0]) {
            assert!(engine.send_midi_raw(msg.to_vec()), "the engine takes the CC");
        }
        settle(&engine, &mut audio);
        let low = paced_rms(&mut audio, Duration::from_millis(400));

        for msg in sender.changes([127, 0, 64, 64, 0]) {
            assert!(engine.send_midi_raw(msg.to_vec()), "the engine takes the CC");
        }
        settle(&engine, &mut audio);
        let high = paced_rms(&mut audio, Duration::from_millis(400));
        assert!(engine.send_midi_raw(vec![0x80 | CHANNEL, 60, 0]), "the engine takes the note off");

        assert!(low > 0.001, "the held note is silent (rms {low:.5})");
        let change = 20.0 * (high.max(1e-9) / low).log10();
        eprintln!("firmware C1 0 -> 127 with KNOB1 -> TVA level: {change:+.1} dB");
        assert!(change <= -6.0, "C1 at 127 did not lower the level by 6 dB: {change:+.1} dB");
    }
}
