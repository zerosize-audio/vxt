//! ARP page: the arpeggio pattern (16 lines × 32 steps) and its settings. Each line is a note or a
//! controller line; each step is empty, a tie, a velocity or a controller value. Every edit is
//! written to the synth as `SysEx` `DT1` (the same way the FX page writes), and the page keeps the
//! local copy in step.
//!
//! The grid shows line 16 on top and line 1 at the bottom, step 1 on the left. A press or a drag
//! paints the brush; double-click types a step's value; Alt-click resets a step to the loaded patch.
//!
//! Addresses: common settings at `10 00 08 dd` (MOTIF `05` through END POINT `0C`), lines at
//! `10 00 (70+line) dd` with the control flag at `00`, the number at `01` and the 32 steps as two
//! nibbles each from `02`.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "pattern indices and 0..=127 values are small"
)]

use nih_plug_egui::egui::{self, Align2, Id, Pos2, Rect, Sense, Vec2};
use vxt_engine::synth_state::{
    ARP_LINES, ARP_STEPS, ArpStep, SynthCatalog, addr_arp_common, addr_arp_line, addr_arp_step, dt1_biased, dt1_nib2, dt1_u7, sysex_dt1,
};
use zerosize_ui::{Button, Cell as StepCell, GridEvent, NumberField, Numeral, Popover, StepGrid, Stepper, Type, metrics, paint_tracked};

use super::arp_record::{Mode, Recorded, Recorder, playhead_at};
use super::card::note_name;
use super::kit::{self, RingSize, RingSpec};
use super::theme;
use super::{NativeAction, NativeUiState};

/// One editable field of the ARP page. Line and step indices are `0`-based (line 1 is `0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArpField {
    Motif,
    Duration,
    ShuffleRate,
    ShuffleRes,
    KbdVelo,
    /// Octave range, `-3..=3`.
    Octave,
    /// Grid resolution, `0..=5`.
    Grid,
    /// End point as steps, `1..=32` (sent as `0..=31`).
    EndPoint,
    LineCtrl(usize),
    LineNumber(usize),
    Step(usize, usize),
}

/// What the brush paints: a raw velocity (`0` is an empty step on a note line) or a tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Brush {
    Value(u8),
    Tie,
}

/// The last press on the grid: where it was, the step's byte before it, when (seconds) and on which
/// patch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LastPress {
    line: usize,
    step: usize,
    before: u8,
    time: f64,
    patch: u16,
}

/// A paint stroke: `Some(brush)` places the brush on empty steps, `None` clears filled steps. The
/// patch it was started on stops it from painting after a patch change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Stroke {
    place: Option<Brush>,
    patch: u16,
}

/// Two presses on one step this close (seconds) are a double-click.
const DOUBLE_CLICK: f64 = 0.3;
/// The brush values the brush row offers, then TIE.
const BRUSH_VALUES: [u8; 5] = [0, 32, 64, 96, 127];
const BRUSH_LABELS: [&str; 6] = ["0", "32", "64", "96", "127", "TIE"];
const MOTIFS: [&str; 8] = ["UP", "DOWN", "UP&DOWN", "RANDOM", "NOTE-ORDER", "RHYTHM", "PHRASE", "AUTO"];
const GRID_LABELS: [&str; 6] = ["1/4", "1/8", "1/8.", "1/16", "1/16.", "1/32"];
const OCTAVE_LABELS: [&str; 7] = ["-3", "-2", "-1", "0", "+1", "+2", "+3"];

/// Write one ARP field into the local state and return its `SysEx` `DT1` bytes.
pub(super) fn write_arp(state: &mut NativeUiState, field: ArpField, v: i32) -> Vec<u8> {
    let a = &mut state.local.arp;
    let v8 = v as u8;
    match field {
        ArpField::Motif => {
            a.motif = v8;
            dt1_u7(addr_arp_common(0x05), v8)
        }
        ArpField::Duration => {
            a.duration = v8;
            dt1_u7(addr_arp_common(0x06), v8)
        }
        ArpField::ShuffleRate => {
            a.shuffle_rate = v8;
            dt1_u7(addr_arp_common(0x07), v8)
        }
        ArpField::ShuffleRes => {
            a.shuffle_res = v8;
            dt1_u7(addr_arp_common(0x08), v8)
        }
        ArpField::KbdVelo => {
            a.kbd_velo = v8;
            dt1_u7(addr_arp_common(0x09), v8)
        }
        ArpField::Octave => {
            a.octave_range = v as i8;
            dt1_biased(addr_arp_common(0x0A), v, 64)
        }
        ArpField::Grid => {
            a.grid = v8;
            dt1_u7(addr_arp_common(0x0B), v8)
        }
        ArpField::EndPoint => {
            let end = (v - 1).clamp(0, 31) as u8;
            a.end_point = end;
            dt1_u7(addr_arp_common(0x0C), end)
        }
        ArpField::LineCtrl(line) => {
            a.lines[line].ctrl = v != 0;
            dt1_u7(addr_arp_line(line as u8, 0x00), u8::from(v != 0))
        }
        ArpField::LineNumber(line) => {
            let number = v8 & 0x7F;
            a.lines[line].number = number;
            dt1_u7(addr_arp_line(line as u8, 0x01), number)
        }
        ArpField::Step(line, step) => {
            a.lines[line].steps[step] = v8;
            dt1_nib2(addr_arp_step(line as u8, step as u8), v8)
        }
    }
}

/// Write one ARP field and send its bytes to the engine.
pub(super) fn apply_arp(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, field: ArpField, v: i32) {
    let bytes = write_arp(state, field, v);
    state.emit(actions, bytes);
}

/// Empty one line's steps; the line's control flag and number stay. One `DT1` message.
pub(super) fn clear_line(state: &mut NativeUiState, line: usize) -> Vec<u8> {
    state.local.arp.lines[line].steps = [0; ARP_STEPS];
    sysex_dt1(addr_arp_line(line as u8, 0x02), &[0; 2 * ARP_STEPS])
}

/// Empty every line's steps: one message per line, control flags and numbers unchanged.
pub(super) fn clear_all(state: &mut NativeUiState) -> Vec<Vec<u8>> {
    (0..ARP_LINES).map(|line| clear_line(state, line)).collect()
}

/// The raw byte a brush writes: on a note line `Value(v)` is `v + 1` (and `Value(0)` is empty) and
/// a tie is `1`; on a control line `Value(v)` is `v + 1` and a tie is `0`.
pub(super) fn brush_byte(brush: Brush, ctrl: bool) -> u8 {
    match (brush, ctrl) {
        (Brush::Tie, true) | (Brush::Value(0), false) => 0,
        (Brush::Value(v), _) => v + 1,
        (Brush::Tie, false) => 1,
    }
}

/// A press on a step: an empty step takes the brush, a filled one is emptied.
pub(super) fn press_byte(current: u8, brush: Brush, ctrl: bool) -> u8 {
    if current == 0 { brush_byte(brush, ctrl) } else { 0 }
}

/// The byte a press writes, with the double-click rule: a press on the same step within 0.3 s of the
/// last one puts back that press's `before` byte instead of toggling again. Returns the byte and the
/// press to remember.
pub(super) fn press_result(last: Option<LastPress>, line: usize, step: usize, current: u8, brush: Brush, ctrl: bool, now: f64, patch: u16) -> (u8, LastPress) {
    let double = last.is_some_and(|p| p.line == line && p.step == step && now - p.time < DOUBLE_CLICK);
    let byte = match last {
        Some(p) if double => p.before,
        _ => press_byte(current, brush, ctrl),
    };
    (
        byte,
        LastPress {
            line,
            step,
            before: current,
            time: now,
            patch,
        },
    )
}

/// A wheel notch on a step: velocities move within `1..=127`, controller values within `0..=127`;
/// empty steps and ties stay.
pub(super) fn scroll_byte(current: u8, ctrl: bool, delta: i32) -> u8 {
    let (lo, hi) = if ctrl {
        if current == 0 {
            return current;
        }
        (1, 128)
    } else {
        if current < 2 {
            return current;
        }
        (2, 128)
    };
    (i32::from(current) + delta).clamp(lo, hi) as u8
}

/// The raw byte typed text stands for, or `None`. Note lines take `""`/`0` (empty), `t`/`T` (tie) or a
/// velocity `1..=127`; control lines take `""` (empty) or a value `0..=127`.
pub(super) fn parse_step(text: &str, ctrl: bool) -> Option<i32> {
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    if !ctrl && (text == "t" || text == "T") {
        return Some(1);
    }
    let v: i32 = text.parse().ok()?;
    if !(0..=127).contains(&v) {
        return None;
    }
    if !ctrl && v == 0 {
        return Some(0);
    }
    Some(v + 1)
}

/// The text of a raw step byte, the inverse of [`parse_step`].
pub(super) fn step_text(byte: u8, ctrl: bool) -> String {
    match ArpStep::decode(ctrl, byte) {
        ArpStep::Empty => String::new(),
        ArpStep::Tie => "T".to_owned(),
        ArpStep::Velocity(v) | ArpStep::Cc(v) => v.to_string(),
    }
}

/// The note typed text stands for: a name (`C4`, `c#4`) or a plain number `0..=127`; `None` for
/// anything else or a note out of range.
pub(super) fn parse_note(text: &str) -> Option<i32> {
    let text = text.trim();
    if let Ok(n) = text.parse::<i32>() {
        return (0..=127).contains(&n).then_some(n);
    }
    let mut chars = text.chars();
    let base = match chars.next()?.to_ascii_uppercase() {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return None,
    };
    let rest = chars.as_str();
    let (shift, octave) = match rest.strip_prefix('#') {
        Some(octave) => (1, octave),
        None => (0, rest),
    };
    let note = (octave.parse::<i32>().ok()? + 1) * 12 + base + shift;
    (0..=127).contains(&note).then_some(note)
}

/// The controller number typed text stands for: `74` or `CC 74`.
fn parse_cc(text: &str) -> Option<i32> {
    let text = text.trim();
    let digits = text.get(..2).filter(|p| p.eq_ignore_ascii_case("cc")).map_or(text, |_| &text[2..]);
    digits.trim().parse().ok().filter(|n| (0..=127).contains(n))
}

/// The line CLEAR LINE clears: the line of the last press, unless the patch changed since.
pub(super) fn clear_line_target(last: Option<LastPress>, patch: u16) -> Option<usize> {
    last.filter(|p| p.patch == patch).map(|p| p.line)
}

/// The `DT1` bytes of painting `stroke` on step `step` of `line`, with the local copy updated. `None`
/// when the stroke belongs to another patch or the step would not change.
pub(super) fn paint_bytes(state: &mut NativeUiState, stroke: Stroke, line: usize, step: usize) -> Option<Vec<u8>> {
    if stroke.patch != state.local.patch_num {
        return None;
    }
    let ctrl = state.local.arp.lines[line].ctrl;
    let current = state.local.arp.lines[line].steps[step];
    let next = match stroke.place {
        Some(brush) if current == 0 => brush_byte(brush, ctrl),
        None if current != 0 => 0,
        _ => return None,
    };
    (next != current).then(|| write_arp(state, ArpField::Step(line, step), i32::from(next)))
}

/// The stroke a press starts: a press on an empty step places the brush, on a filled step it clears.
/// Decided from the step before the press, so a brush that writes nothing still places.
pub(super) fn stroke_for_press(current: u8, brush: Brush) -> Option<Brush> {
    if current == 0 { Some(brush) } else { None }
}

/// Gap between the END marker's column line and its label.
const END_GAP: f32 = 6.0;

/// The step numbers shown above the grid (every fourth, from 1) that the END label does not cover.
/// The label starts `END_GAP` right of the end column's line and is `end_w` wide; a number is
/// centred on its step and is `number_w(step)` wide. A number whose text reaches into the label is
/// dropped.
pub(super) fn visible_step_numbers(end_point: u8, cell_w: f32, end_w: f32, number_w: &dyn Fn(usize) -> f32) -> Vec<usize> {
    let label_left = (f32::from(end_point) + 1.0) * cell_w + END_GAP;
    let label_right = label_left + end_w;
    (1..=ARP_STEPS)
        .step_by(4)
        .filter(|&s| {
            let centre = (s as f32 - 0.5) * cell_w;
            let half = number_w(s) / 2.0;
            centre + half <= label_left || centre - half >= label_right
        })
        .collect()
}

/// What a step looks like on the grid.
fn step_cell(ctrl: bool, byte: u8) -> StepCell {
    match ArpStep::decode(ctrl, byte) {
        ArpStep::Empty => StepCell::Empty,
        ArpStep::Tie => StepCell::Tie,
        ArpStep::Velocity(v) => StepCell::Fill(f32::from(v) / 127.0),
        ArpStep::Cc(c) => StepCell::Bar(f32::from(c) / 127.0),
    }
}

/// Row centres and frame of the page, relative to the top (see the approved layout).
const ROW1_Y: f32 = 18.0;
const ROW2_Y: f32 = 78.0;
const BRUSH_Y: f32 = 138.0;
const GRID_TOP: f32 = 196.0;
const HEADER_W: f32 = 176.0;
const RING_GAP: f32 = 40.0;
/// Width of the CLEAR LINE and CLEAR ALL buttons.
const CLEAR_W: f32 = 150.0;
/// Width of the REAL REC and STEP REC buttons, and the gap between the brush row's controls.
const REC_W: f32 = 140.0;
const REC_GAP: f32 = 16.0;
/// Width of the TIE and REST buttons that replace the brush in STEP REC.
const STEP_BTN_W: f32 = 84.0;
/// How long "16 LINES USED" stays after a recorded note found no free line (seconds).
const FULL_NOTICE: f64 = 2.0;
/// The step-number strip above the grid: a click in it moves the STEP REC cursor.
const STEP_ROW_H: f32 = 20.0;

/// Where the brush row's record and step buttons sit this frame, for the tests to press.
#[cfg_attr(not(test), allow(dead_code, reason = "only the tests read where the buttons were drawn"))]
#[derive(Clone, Copy, Debug)]
struct RecLayout {
    real: Rect,
    step: Rect,
    tie: Rect,
    rest: Rect,
}

const REC_LAYOUT: &str = "arp_rec_layout";

const LAST_PRESS: &str = "arp_last_press";
const STROKE: &str = "arp_stroke";
const BRUSH: &str = "arp_brush";
const CONFIRM: &str = "arp_confirm_clear";

/// Draw the ARP page inside `rect`: the settings in two rows with the three rings on the right, the
/// brush row, and the pattern grid with a header per line.
#[allow(clippy::too_many_lines, reason = "one page: the settings, the brush row and the grid laid out in order")]
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, _catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    let x0 = rect.left();
    let top = rect.top();
    let stored = state.stored().arp.clone();
    let caption = |x: f32, y: f32, t: &str| paint_tracked(&painter, Pos2::new(x, y), Align2::LEFT_CENTER, t, Type::CAPTION, theme::INK_SEC).width();

    // Row 1: ARP and HOLD, MOTIF, END POINT.
    let arp_on = state.local.arp_sw;
    if kit::toggle(
        ui,
        "arp_sw",
        Rect::from_min_size(Pos2::new(x0, top + ROW1_Y - 18.0), Vec2::new(120.0, 36.0)),
        "ARP",
        arp_on,
    ) {
        state.local.arp_sw = !arp_on;
        state.emit(actions, dt1_u7([0x10, 0x00, 0x08, 0x03], u8::from(!arp_on)));
    }
    let hold_on = state.local.arp_hold;
    if kit::toggle(
        ui,
        "arp_hold",
        Rect::from_min_size(Pos2::new(x0 + 136.0, top + ROW1_Y - 18.0), Vec2::new(120.0, 36.0)),
        "HOLD",
        hold_on,
    ) {
        state.local.arp_hold = !hold_on;
        state.emit(actions, dt1_u7([0x10, 0x00, 0x08, 0x04], u8::from(!hold_on)));
    }
    let mx = x0 + 300.0;
    let w = caption(mx, top + ROW1_Y, "MOTIF");
    let motif_rect = Rect::from_min_size(Pos2::new(mx + w + 28.0, top + ROW1_Y - 18.0), Vec2::new(230.0, 36.0));
    let mut motif = i32::from(state.local.arp.motif.min(7));
    let before = motif;
    let motif_label = |v: i32| MOTIFS.get(v.clamp(0, 7) as usize).copied().unwrap_or("").to_owned();
    let _ = ui.put(
        motif_rect,
        Stepper::new(&mut motif, 0..=7)
            .caption("")
            .format(&motif_label)
            .default(i32::from(stored.motif))
            .id_salt("arp_motif"),
    );
    if motif != before {
        apply_arp(state, actions, ArpField::Motif, motif);
    }
    let ex = motif_rect.right() + 36.0;
    let w = caption(ex, top + ROW1_Y, "END POINT");
    let mut end = i32::from(state.local.arp.end_point) + 1;
    let before = end;
    let end_rect = Rect::from_min_size(Pos2::new(ex + w + 20.0, top + ROW1_Y - 18.0), Vec2::new(88.0, metrics::BUTTON_H));
    let _ = ui.put(
        end_rect,
        NumberField::new(&mut end, 1..=32, "arp_end")
            .default(i32::from(stored.end_point) + 1)
            .size(88.0, metrics::BUTTON_H),
    );
    if end != before {
        apply_arp(state, actions, ArpField::EndPoint, end);
    }

    // Row 2: GRID and OCTAVE segments.
    let mut rx = x0;
    let w = caption(rx, top + ROW2_Y, "GRID");
    let grid_sel = usize::from(state.local.arp.grid.min(5));
    if let Some(i) = kit::segment(ui, "arp_grid", Pos2::new(rx + w + 16.0, top + ROW2_Y), &GRID_LABELS, grid_sel, Type::SEGMENT) {
        apply_arp(state, actions, ArpField::Grid, i as i32);
    }
    rx += w + 16.0 + kit::segment_width(&painter, &GRID_LABELS, Type::SEGMENT) + 44.0;
    let w = caption(rx, top + ROW2_Y, "OCTAVE");
    let oct_sel = (i32::from(state.local.arp.octave_range) + 3).clamp(0, 6) as usize;
    if let Some(i) = kit::segment(ui, "arp_oct", Pos2::new(rx + w + 16.0, top + ROW2_Y), &OCTAVE_LABELS, oct_sel, Type::SEGMENT) {
        apply_arp(state, actions, ArpField::Octave, i as i32 - 3);
    }

    // The rings on the right: KBD VELO (0 is REAL), DURATION, SHUFFLE.
    let ring_d = RingSize::Dense.diameter();
    let mut kx = rect.right() - 3.0 * ring_d - 2.0 * RING_GAP;
    let velo = i32::from(state.local.arp.kbd_velo);
    let velo_spec = RingSpec {
        label: "KBD VELO",
        value: velo,
        min: 0,
        max: 127,
        default: i32::from(stored.kbd_velo),
        signed: false,
        entry_at: None,
    };
    let slot = Rect::from_min_size(Pos2::new(kx, top), Vec2::new(ring_d, RingSize::Dense.slot_height()));
    if let Some(v) = kit::value_ring_with(ui, "arp_velo", slot, RingSize::Dense, &velo_spec, &|v| {
        if v == 0 { "REAL".to_owned() } else { v.to_string() }
    }) {
        apply_arp(state, actions, ArpField::KbdVelo, v);
    }
    kx += ring_d + RING_GAP;
    let dur = i32::from(state.local.arp.duration);
    let dur_spec = RingSpec {
        label: "DURATION",
        value: dur,
        min: 0,
        max: 100,
        default: i32::from(stored.duration),
        signed: false,
        entry_at: None,
    };
    let slot = Rect::from_min_size(Pos2::new(kx, top), Vec2::new(ring_d, RingSize::Dense.slot_height()));
    if let Some(v) = kit::value_ring(ui, "arp_dur", slot, RingSize::Dense, &dur_spec) {
        apply_arp(state, actions, ArpField::Duration, v);
    }
    kx += ring_d + RING_GAP;
    let shuffle = i32::from(state.local.arp.shuffle_rate);
    let shuffle_spec = RingSpec {
        label: "SHUFFLE",
        value: shuffle,
        min: 0,
        max: 100,
        default: i32::from(stored.shuffle_rate),
        signed: false,
        entry_at: None,
    };
    let slot = Rect::from_min_size(Pos2::new(kx, top), Vec2::new(ring_d, RingSize::Dense.slot_height()));
    if let Some(v) = kit::value_ring(ui, "arp_shuffle", slot, RingSize::Dense, &shuffle_spec) {
        apply_arp(state, actions, ArpField::ShuffleRate, v);
    }
    let res_labels = ["16TH", "8TH"];
    let res_w = kit::segment_width(&painter, &res_labels, Type::SEGMENT);
    let res_origin = Pos2::new(rect.right() - res_w - 12.0, top + BRUSH_Y);
    let res_sel = usize::from(state.local.arp.shuffle_res.min(1));
    if let Some(i) = kit::segment(ui, "arp_res", res_origin, &res_labels, res_sel, Type::SEGMENT) {
        apply_arp(state, actions, ArpField::ShuffleRes, i as i32);
    }

    // Brush row: the brush (TIE and REST while STEP REC is on), REAL REC, STEP REC, CLEAR LINE and
    // CLEAR ALL.
    let brush: Brush = ctx.data(|d| d.get_temp(Id::unique(BRUSH))).unwrap_or(Brush::Value(127));
    let brush_sel = match brush {
        Brush::Tie => 5,
        Brush::Value(v) => BRUSH_VALUES.iter().position(|&b| b == v).unwrap_or(4),
    };
    let now = ui.input(|i| i.time);
    let rec_mode = state.arp_rec.as_ref().map(Recorder::mode);
    let w = caption(x0, top + BRUSH_Y, "BRUSH");
    let brush_origin = Pos2::new(x0 + w + 20.0, top + BRUSH_Y);
    // STEP REC puts TIE and REST where the brush values are; they step the cursor on.
    let tie_rect = Rect::from_min_size(Pos2::new(brush_origin.x, top + BRUSH_Y - 18.0), Vec2::new(STEP_BTN_W, metrics::BUTTON_H));
    let rest_rect = tie_rect.translate(Vec2::new(STEP_BTN_W + 8.0, 0.0));
    if rec_mode == Some(Mode::Step) {
        let tie_clicked = kit::outline_button(ui, "arp_tie", tie_rect, "TIE", true);
        let rest_clicked = kit::outline_button(ui, "arp_rest", rest_rect, "REST", true);
        if let Some(is_tie) = (tie_clicked || rest_clicked).then_some(tie_clicked)
            && let Some(mut rec) = state.arp_rec.take()
        {
            let out = if is_tie { rec.tie(&state.local.arp) } else { rec.rest(&state.local.arp) };
            state.arp_rec = Some(rec);
            apply_recorded(state, actions, out, now);
        }
    } else if let Some(i) = kit::segment(ui, "arp_brush", brush_origin, &BRUSH_LABELS, brush_sel, Type::SEGMENT) {
        let new = if i == 5 { Brush::Tie } else { Brush::Value(BRUSH_VALUES[i]) };
        ctx.data_mut(|d| d.insert_temp(Id::unique(BRUSH), new));
    }
    let clr_right = res_origin.x - 48.0;
    let line_rect = Rect::from_min_size(Pos2::new(clr_right - 2.0 * CLEAR_W - 16.0, top + BRUSH_Y - 18.0), Vec2::new(CLEAR_W, 36.0));
    let all_rect = Rect::from_min_size(Pos2::new(clr_right - CLEAR_W, top + BRUSH_Y - 18.0), Vec2::new(CLEAR_W, 36.0));
    // REAL REC and STEP REC sit left of CLEAR LINE. Turning one on makes the recorder for it; the
    // lit one turns off.
    let rec_size = Vec2::new(REC_W, metrics::BUTTON_H);
    let step_rect = Rect::from_min_size(Pos2::new(line_rect.left() - REC_GAP - REC_W, top + BRUSH_Y - 18.0), rec_size);
    let real_rect = Rect::from_min_size(Pos2::new(step_rect.left() - REC_GAP - REC_W, top + BRUSH_Y - 18.0), rec_size);
    ctx.data_mut(|d| {
        d.insert_temp(
            Id::unique(REC_LAYOUT),
            RecLayout {
                real: real_rect,
                step: step_rect,
                tie: tie_rect,
                rest: rest_rect,
            },
        );
    });
    let real_on = rec_mode == Some(Mode::Real);
    if ui.put(real_rect, Button::new("REAL REC").width(REC_W).active(real_on)).clicked() {
        state.arp_rec = (!real_on).then(|| Recorder::new(Mode::Real));
        state.rec.no_position = false;
        state.rec.full_at = None;
    }
    let step_on = rec_mode == Some(Mode::Step);
    if ui.put(step_rect, Button::new("STEP REC").width(REC_W).active(step_on)).clicked() {
        state.arp_rec = (!step_on).then(|| Recorder::new(Mode::Step));
        state.rec.no_position = false;
        state.rec.full_at = None;
    }
    // CLEAR LINE clears the line of the last step pressed on the grid (of this patch); with none
    // pressed it is muted and inert.
    let target = clear_line_target(ctx.data(|d| d.get_temp::<LastPress>(Id::unique(LAST_PRESS))), state.local.patch_num);
    let line_label = target.map_or_else(|| "CLEAR LINE".to_owned(), |l| format!("CLEAR LINE {}", l + 1));
    if kit::outline_button(ui, "arp_clr_line", line_rect, &line_label, target.is_some())
        && let Some(line) = target
    {
        let bytes = clear_line(state, line);
        state.emit(actions, bytes);
    }
    if kit::outline_button(ui, "arp_clr_all", all_rect, "CLEAR ALL", true) {
        ctx.data_mut(|d| d.insert_temp(Id::unique(CONFIRM), true));
    }
    confirm_clear(&ctx, all_rect, state, actions);
    painter.line_segment(
        [Pos2::new(x0, top + BRUSH_Y + 30.0), Pos2::new(rect.right(), top + BRUSH_Y + 30.0)],
        egui::Stroke::new(1.0_f32, theme::HAIRLINE),
    );

    // The grid: a header per line (number, NOTE/CTRL, note or CC number) and the 16 × 32 steps.
    let grid_rect = grid_of(rect);
    // STEP REC: a click on the step-number strip above the grid moves the cursor to its column.
    let strip_top = grid_rect.top() - STEP_ROW_H;
    let strip = Rect::from_min_max(Pos2::new(grid_rect.left(), strip_top), Pos2::new(grid_rect.right(), grid_rect.top()));
    let strip_resp = ui.interact(strip, Id::unique("arp_step_row"), Sense::click());
    if strip_resp.clicked()
        && let Some(at) = strip_resp.interact_pointer_pos()
        && let Some(rec) = state.arp_rec.as_mut()
        && rec.mode() == Mode::Step
    {
        let cw = grid_rect.width() / ARP_STEPS as f32;
        let col = ((at.x - grid_rect.left()) / cw).floor().clamp(0.0, (ARP_STEPS - 1) as f32);
        rec.set_cursor(col as usize);
    }
    if state.arp_rec.is_some() {
        ctx.request_repaint();
    }
    feed_recorder(state, actions, now);
    let row_h = grid_rect.height() / ARP_LINES as f32;
    let arp = state.local.arp.clone();
    let marker = step_marker(state);
    if marker.is_some() && state.arp_rec.is_none() {
        ctx.request_repaint();
    }
    for row in 0..ARP_LINES {
        let line = ARP_LINES - 1 - row;
        draw_header(
            ui,
            state,
            actions,
            &painter,
            rect,
            x0,
            grid_rect.top() + row as f32 * row_h + row_h * 0.5,
            line,
            &arp,
            &stored,
        );
    }
    let cell_of = |row: usize, col: usize| {
        let l = &arp.lines[ARP_LINES - 1 - row];
        step_cell(l.ctrl, l.steps[col])
    };
    let text_of = |row: usize, col: usize| {
        let l = &arp.lines[ARP_LINES - 1 - row];
        step_text(l.steps[col], l.ctrl)
    };
    let parse_of = |row: usize, text: &str| parse_step(text, arp.lines[ARP_LINES - 1 - row].ctrl);
    let out = StepGrid::new(ARP_LINES, ARP_STEPS, &cell_of)
        .end(Some(usize::from(arp.end_point) + 1))
        .marker(marker)
        .text(&text_of)
        .parse(&parse_of)
        .id_salt("arp_grid")
        .show_at(ui, grid_rect);
    for event in out.events {
        grid_event(state, &ctx, brush, event, now, actions);
    }
    let cw = grid_rect.width() / ARP_STEPS as f32;
    let end_w = zerosize_ui::tracked_width(&painter, Type::SUBLABEL, "END");
    let number_w = |s: usize| zerosize_ui::tracked_width(&painter, Type::SUBLABEL, &s.to_string());
    for s in visible_step_numbers(arp.end_point, cw, end_w, &number_w) {
        let x = grid_rect.left() + (s as f32 - 0.5) * cw;
        let _ = paint_tracked(
            &painter,
            Pos2::new(x, grid_rect.top() - 12.0),
            Align2::CENTER_CENTER,
            &s.to_string(),
            Type::SUBLABEL,
            theme::INK_MUTED,
        );
    }
    let end_x = grid_rect.left() + (f32::from(arp.end_point) + 1.0) * cw;
    let _ = paint_tracked(
        &painter,
        Pos2::new(end_x + 6.0, grid_rect.top() - 12.0),
        Align2::LEFT_CENTER,
        "END",
        Type::SUBLABEL,
        theme::INK_SEC,
    );
    if let Some((text, live)) = rec_status(state, now) {
        let color = if live { theme::ACCENT } else { theme::INK };
        let _ = paint_tracked(&painter, Pos2::new(x0, grid_rect.top() - 12.0), Align2::LEFT_CENTER, &text, Type::SUBLABEL, color);
    }
    if let Some(text) = motif_hint(state) {
        let _ = paint_tracked(
            &painter,
            Pos2::new(x0, (top + BRUSH_Y + 30.0 + grid_rect.top() - 12.0) * 0.5),
            Align2::LEFT_CENTER,
            &text,
            Type::SUBLABEL,
            theme::INK_SEC,
        );
    }
    if let Some((row, col)) = out.hovered {
        let line = ARP_LINES - 1 - row;
        let l = &arp.lines[line];
        let what = if l.ctrl { format!("CC {}", l.number) } else { note_name(i32::from(l.number)) };
        let value = match ArpStep::decode(l.ctrl, l.steps[col]) {
            ArpStep::Empty => "EMPTY".to_owned(),
            ArpStep::Tie => "TIE".to_owned(),
            ArpStep::Velocity(v) => format!("VELO {v}"),
            ArpStep::Cc(c) => format!("VALUE {c}"),
        };
        let text = format!("LINE {}  {}  STEP {}  {}", line + 1, what, col + 1, value);
        // Between the brush row's rule and the step numbers, right-aligned to the grid: the brush row
        // holds the REC buttons.
        let _ = paint_tracked(
            &painter,
            Pos2::new(rect.right(), (top + BRUSH_Y + 30.0 + grid_rect.top() - 12.0) * 0.5),
            Align2::RIGHT_CENTER,
            &text,
            Type::SUBLABEL,
            theme::INK_SEC,
        );
    }
}

/// Writes one recorder call's result through `apply_arp`, in order, and notes what it reports.
fn apply_recorded(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, out: Recorded, now: f64) {
    if !out.writes.is_empty() {
        state.rec.recorded = true;
    }
    for (field, value) in out.writes {
        apply_arp(state, actions, field, value);
    }
    if out.full {
        state.rec.full_at = Some(now);
    }
    if out.no_position {
        state.rec.no_position = true;
    }
}

/// The hint under the brush row when the pattern will not play what was recorded: the motif is
/// neither RHYTHM nor PHRASE, and either a recording is on or the recorder wrote something since
/// the page was entered.
fn motif_hint(state: &NativeUiState) -> Option<String> {
    let m = state.local.arp.motif.min(7);
    if m == 5 || m == 6 {
        return None;
    }
    if state.arp_rec.is_none() && !state.rec.recorded {
        return None;
    }
    Some(format!("MOTIF {} PLAYS THE KEYS YOU HOLD. SET RHYTHM OR PHRASE TO HEAR THE RECORDED NOTES.", MOTIFS[usize::from(m)]))
}

/// Feeds the recorder the notes and controllers the editor drained this frame, and ends the held
/// Real Rec notes when the DAW stops (at its last beat).
fn feed_recorder(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, now: f64) {
    let Some(mut rec) = state.arp_rec.take() else {
        // Nothing records: events drained in the frame recording ended go, so arming again later
        // cannot replay them.
        state.rec_in.events.clear();
        return;
    };
    for ev in std::mem::take(&mut state.rec_in.events) {
        if ev.beat.is_some() {
            state.rec.no_position = false;
        }
        let out = rec.event(ev, &state.local.arp);
        apply_recorded(state, actions, out, now);
    }
    if !state.rec_in.playing && state.rec.was_playing {
        let out = rec.stopped(state.rec.last_beat.unwrap_or(0.0), &state.local.arp);
        apply_recorded(state, actions, out, now);
    }
    state.rec.was_playing = state.rec_in.playing;
    if let Some(beat) = state.rec_in.beat {
        state.rec.last_beat = Some(beat);
    }
    state.arp_rec = Some(rec);
}

/// The line beside the step numbers while recording, and whether it is the accent (REC). A full
/// pattern, a missing host position and dropped events show first; Step Rec shows nothing else.
fn rec_status(state: &NativeUiState, now: f64) -> Option<(String, bool)> {
    let rec = state.arp_rec.as_ref()?;
    if state.rec.full_at.is_some_and(|t| now - t < FULL_NOTICE) {
        return Some(("16 LINES USED".to_owned(), false));
    }
    if state.rec.no_position {
        return Some(("NO HOST POSITION".to_owned(), false));
    }
    if state.rec_in.dropped > 0 {
        return Some((format!("MISSED {} EVENTS", state.rec_in.dropped), false));
    }
    match rec.mode() {
        Mode::Real if state.rec_in.playing => Some(("REC".to_owned(), true)),
        Mode::Real => Some(("WAITING FOR PLAY".to_owned(), false)),
        Mode::Step => None,
    }
}

/// The grid of a page drawn in `page`: the 16 lines' rows and the 32 steps, below the step numbers.
fn grid_of(page: Rect) -> Rect {
    Rect::from_min_max(Pos2::new(page.left() + HEADER_W, page.top() + GRID_TOP + 20.0), Pos2::new(page.right(), page.bottom() - 8.0))
}

/// Where line `line`'s note or CC number sits on a page drawn in `page`: a box centred on the
/// line's row, left of the steps.
fn number_rect(page: Rect, line: usize) -> Rect {
    let grid = grid_of(page);
    let row_h = grid.height() / ARP_LINES as f32;
    let cy = grid.top() + (ARP_LINES - 1 - line) as f32 * row_h + row_h * 0.5;
    Rect::from_min_size(Pos2::new(page.left() + 80.0, cy - 7.0), Vec2::new(64.0, 14.0))
}

/// The header of one grid row: the line number, the NOTE/CTRL choice and the note or CC number.
#[allow(clippy::too_many_arguments, reason = "one row's header: its place, the line and the stored copy")]
fn draw_header(
    ui: &mut egui::Ui,
    state: &mut NativeUiState,
    actions: &mut Vec<NativeAction>,
    painter: &egui::Painter,
    page: Rect,
    x0: f32,
    cy: f32,
    line: usize,
    arp: &vxt_engine::synth_state::ArpState,
    stored: &vxt_engine::synth_state::ArpState,
) {
    let l = &arp.lines[line];
    let _ = paint_tracked(
        painter,
        Pos2::new(x0, cy),
        Align2::LEFT_CENTER,
        &format!("{:>2}", line + 1),
        Type::VALUE_SM,
        theme::INK_MUTED,
    );

    // NOTE or CTRL: one plain word, clicked to switch the line's kind.
    let word = if l.ctrl { "CTRL" } else { "NOTE" };
    let word_rect = Rect::from_min_size(Pos2::new(x0 + 40.0, cy - 8.0), Vec2::new(40.0, 16.0));
    let resp = ui.interact(word_rect, Id::unique(("arp_kind", line)), egui::Sense::click());
    let color = if resp.hovered() || l.ctrl { theme::INK } else { theme::INK_SEC };
    let _ = paint_tracked(painter, word_rect.left_center(), Align2::LEFT_CENTER, word, Type::SUBLABEL, color);
    if resp.clicked() {
        apply_arp(state, actions, ArpField::LineCtrl(line), i32::from(!l.ctrl));
    }

    // The note or CC number: unboxed, typed as the label reads ("C4" or "74" for CC 74).
    let fmt_note = |n: i32| note_name(n);
    let fmt_cc = |n: i32| format!("CC {n}");
    let format: &dyn Fn(i32) -> String = if l.ctrl { &fmt_cc } else { &fmt_note };
    let mut number = i32::from(l.number);
    let before = number;
    let default = i32::from(stored.lines[line].number);
    let at = number_rect(page, line);
    let parse: &dyn Fn(&str) -> Option<i32> = if l.ctrl { &parse_cc } else { &parse_note };
    let mut ui_at = ui.new_child(egui::UiBuilder::new().max_rect(at).layout(egui::Layout::left_to_right(egui::Align::Center)));
    let _ = ui_at.add(
        Numeral::new(&mut number, 0..=127)
            .style(Type::VALUE_SM)
            .default(default)
            .format(format)
            .parse(parse)
            .list(if l.ctrl { 16 } else { 12 })
            .list_within(page)
            .id_salt(("arp_number", line)),
    );
    if number != before {
        apply_arp(state, actions, ArpField::LineNumber(line), number);
    }
}

/// The CLEAR ALL confirmation: a popover under the button, with CLEAR ALL to go ahead and CANCEL or
/// Escape to back out.
fn confirm_clear(ctx: &egui::Context, button: Rect, state: &mut NativeUiState, actions: &mut Vec<NativeAction>) {
    let key = Id::unique(CONFIRM);
    if !ctx.data(|d| d.get_temp::<bool>(key)).unwrap_or(false) {
        return;
    }
    let at = button.left_bottom() + Vec2::new(0.0, 8.0);
    let mut confirmed = false;
    let popover = Popover::new("CLEAR ALL").width(CONFIRM_W).id_salt("arp_clear_all").show(ctx, at, |ui| {
        let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), egui::Sense::hover());
        let _ = paint_tracked(
            ui.painter(),
            row.left_center(),
            Align2::LEFT_CENTER,
            "CLEAR ALL 16 LINES? THIS CANNOT BE UNDONE.",
            Type::CAPTION,
            theme::INK_SEC,
        );
        ui.add_space(metrics::SPACE_3);
        let (buttons, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), metrics::BUTTON_H), egui::Sense::hover());
        let half = (buttons.width() - metrics::SPACE_3) / 2.0;
        let yes = Rect::from_min_size(buttons.left_top(), Vec2::new(half, metrics::BUTTON_H));
        let no = Rect::from_min_size(
            Pos2::new(buttons.left() + half + metrics::SPACE_3, buttons.top()),
            Vec2::new(half, metrics::BUTTON_H),
        );
        confirmed = kit::outline_button(ui, "arp_clear_yes", yes, "CLEAR ALL", true);
        if kit::outline_button(ui, "arp_clear_no", no, "CANCEL", true) {
            ctx.data_mut(|d| d.insert_temp(key, false));
        }
    });
    if confirmed {
        for bytes in clear_all(state) {
            state.emit(actions, bytes);
        }
    }
    if confirmed || popover.close {
        ctx.data_mut(|d| d.insert_temp(key, false));
    }
}

/// The width of the CLEAR ALL confirmation.
const CONFIRM_W: f32 = 380.0;

/// Apply one grid event: a press paints the brush (or clears), a drag paints the same, a wheel steps
/// the value, Alt-click resets to the loaded patch and a typed value is written as it is.
fn grid_event(state: &mut NativeUiState, ctx: &egui::Context, brush: Brush, event: GridEvent, now: f64, actions: &mut Vec<NativeAction>) {
    let (row, col) = match event {
        GridEvent::Press { row, col }
        | GridEvent::Paint { row, col }
        | GridEvent::Scroll { row, col, .. }
        | GridEvent::Reset { row, col }
        | GridEvent::Typed { row, col, .. } => (row, col),
    };
    let (line, step) = (ARP_LINES - 1 - row, col);
    let ctrl = state.local.arp.lines[line].ctrl;
    let current = state.local.arp.lines[line].steps[step];
    let bytes = match event {
        GridEvent::Press { .. } => {
            let last = ctx.data(|d| d.get_temp::<LastPress>(Id::unique(LAST_PRESS)));
            let (byte, press) = press_result(last, line, step, current, brush, ctrl, now, state.local.patch_num);
            ctx.data_mut(|d| d.insert_temp(Id::unique(LAST_PRESS), press));
            let stroke = Stroke {
                place: stroke_for_press(current, brush),
                patch: state.local.patch_num,
            };
            ctx.data_mut(|d| d.insert_temp(Id::unique(STROKE), stroke));
            (byte != current).then(|| write_arp(state, ArpField::Step(line, step), i32::from(byte)))
        }
        GridEvent::Paint { .. } => {
            let stroke = ctx.data(|d| d.get_temp::<Stroke>(Id::unique(STROKE)));
            stroke.and_then(|s| paint_bytes(state, s, line, step))
        }
        GridEvent::Scroll { delta, .. } => {
            let byte = scroll_byte(current, ctrl, delta);
            (byte != current).then(|| write_arp(state, ArpField::Step(line, step), i32::from(byte)))
        }
        GridEvent::Reset { .. } => {
            let byte = state.stored().arp.lines[line].steps[step];
            (byte != current).then(|| write_arp(state, ArpField::Step(line, step), i32::from(byte)))
        }
        GridEvent::Typed { value, .. } => (value != i32::from(current)).then(|| write_arp(state, ArpField::Step(line, step), value)),
    };
    if let Some(bytes) = bytes {
        state.emit(actions, bytes);
    }
}

/// The step column the grid marks: the STEP REC cursor, the REAL REC host playhead while the DAW
/// plays, or, with no recording, the host playhead while the arp runs and DAW SYNC is on.
fn step_marker(state: &NativeUiState) -> Option<usize> {
    let arp = &state.local.arp;
    match state.arp_rec.as_ref() {
        Some(rec) if rec.mode() == Mode::Step => Some(rec.cursor()),
        Some(rec) if rec.mode() == Mode::Real && state.rec_in.playing => state.rec_in.beat.map(|b| playhead_at(b, arp.grid, arp.end_point)),
        None if state.local.arp_sw && state.rec_in.synced && state.rec_in.playing => {
            state.rec_in.beat.map(|b| playhead_at(b, arp.grid, arp.end_point))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::tests::{content_rect, sample_state};
    use crate::native_ui::Page;
    use crate::native_ui::typed::harness::{Screen, click, texts};
    use crate::record_feed::FeedEvent;
    use vxt_engine::synth_state::{addr_arp_step, dt1_biased, dt1_nib2, dt1_u7, sysex_dt1};

    /// END 16 hides the number 17 (its text reaches into the END label); the numbers that do not
    /// meet the label stay, and END 1 hides none.
    #[test]
    fn the_end_label_hides_only_the_step_numbers_it_covers() {
        let cell = 20.0;
        let digits = |s: usize| 6.0 * s.to_string().len() as f32;
        assert_eq!(visible_step_numbers(15, cell, 20.0, &digits), vec![1, 5, 9, 13, 21, 25, 29]);
        assert_eq!(visible_step_numbers(0, cell, 20.0, &digits), vec![1, 5, 9, 13, 17, 21, 25, 29]);
    }

    /// For every END POINT the shown numbers never reach into the label.
    #[test]
    fn no_shown_step_number_meets_the_end_label() {
        let cell = 20.0;
        let end_w = 20.0;
        let digits = |s: usize| 6.0 * s.to_string().len() as f32;
        for end in 0..32u8 {
            let label_left = (f32::from(end) + 1.0) * cell + END_GAP;
            for s in visible_step_numbers(end, cell, end_w, &digits) {
                let centre = (s as f32 - 0.5) * cell;
                let half = digits(s) / 2.0;
                assert!(centre + half <= label_left || centre - half >= label_left + end_w, "end {end} step {s}");
            }
        }
    }

    /// With the arp running and DAW SYNC on, the marker follows the host beat: grid 3 is a quarter
    /// beat, so beat 2.6 is inside step 10 (2.6 / 0.25 = 10.4) of a 16-step arp.
    #[test]
    fn playback_marker_follows_the_host_when_synced() {
        let (mut st, _) = sample_state();
        st.local.arp_sw = true;
        st.local.arp.grid = 3;
        st.local.arp.end_point = 15;
        st.rec_in.synced = true;
        st.rec_in.playing = true;
        st.rec_in.beat = Some(2.6);
        let expected = playhead_at(2.6, 3, 15);
        assert_eq!(step_marker(&st), Some(expected));
        assert_eq!(step_marker(&st), Some(10));
    }

    #[test]
    fn no_playback_marker_when_stopped_unsynced_or_arp_off() {
        let (mut st, _) = sample_state();
        st.local.arp.grid = 3;
        st.local.arp.end_point = 15;
        st.rec_in.beat = Some(2.6);
        st.local.arp_sw = true;
        st.rec_in.synced = true;
        st.rec_in.playing = false;
        assert_eq!(step_marker(&st), None, "stopped");
        st.rec_in.playing = true;
        st.rec_in.synced = false;
        assert_eq!(step_marker(&st), None, "not synced");
        st.rec_in.synced = true;
        st.local.arp_sw = false;
        assert_eq!(step_marker(&st), None, "arp off");
    }

    #[test]
    fn step_rec_cursor_wins_over_playback() {
        let (mut st, _) = sample_state();
        st.local.arp_sw = true;
        st.local.arp.grid = 3;
        st.local.arp.end_point = 15;
        st.rec_in.synced = true;
        st.rec_in.playing = true;
        st.rec_in.beat = Some(2.6);
        st.arp_rec = Some(Recorder::new(Mode::Step));
        assert_eq!(step_marker(&st), Some(0));
    }

    #[test]
    fn write_arp_sends_the_spec_addresses() {
        let mut st = NativeUiState::default();
        assert_eq!(write_arp(&mut st, ArpField::Motif, 2), dt1_u7([0x10, 0, 0x08, 0x05], 2));
        assert_eq!(st.local.arp.motif, 2);
        assert_eq!(write_arp(&mut st, ArpField::Octave, -3), dt1_biased([0x10, 0, 0x08, 0x0A], -3, 64));
        assert_eq!(st.local.arp.octave_range, -3);
        assert_eq!(write_arp(&mut st, ArpField::EndPoint, 16), dt1_u7([0x10, 0, 0x08, 0x0C], 15));
        assert_eq!(st.local.arp.end_point, 15);
        assert_eq!(write_arp(&mut st, ArpField::Step(4, 2), 64), dt1_nib2([0x10, 0, 0x74, 0x06], 64));
        assert_eq!(st.local.arp.lines[4].steps[2], 64);
        assert_eq!(write_arp(&mut st, ArpField::LineCtrl(5), 1), dt1_u7([0x10, 0, 0x75, 0], 1));
        assert!(st.local.arp.lines[5].ctrl);
        assert_eq!(write_arp(&mut st, ArpField::LineNumber(0), 74), dt1_u7([0x10, 0, 0x70, 1], 74));
        assert_eq!(st.local.arp.lines[0].number, 74);
    }

    #[test]
    fn clear_line_zeroes_one_line() {
        let mut st = NativeUiState::default();
        st.local.arp.lines[3].steps = [9; 32];
        st.local.arp.lines[3].number = 50;
        let msgs = clear_line(&mut st, 3);
        assert_eq!(msgs, sysex_dt1([0x10, 0, 0x73, 0x02], &[0; 64]));
        assert_eq!(st.local.arp.lines[3].steps, [0; 32]);
        assert_eq!(st.local.arp.lines[3].number, 50);
    }

    #[test]
    fn clear_all_keeps_kinds_and_numbers() {
        let mut st = NativeUiState::default();
        for (line, l) in st.local.arp.lines.iter_mut().enumerate() {
            l.steps = [7; 32];
            l.number = line as u8;
            l.ctrl = line % 2 == 0;
        }
        let msgs = clear_all(&mut st);
        assert_eq!(msgs.len(), 16);
        for (line, l) in st.local.arp.lines.iter().enumerate() {
            assert_eq!(l.steps, [0; 32]);
            assert_eq!(l.number, line as u8);
            assert_eq!(l.ctrl, line % 2 == 0);
        }
    }

    #[test]
    fn brush_and_press_bytes() {
        assert_eq!(brush_byte(Brush::Value(0), false), 0);
        assert_eq!(brush_byte(Brush::Value(127), false), 128);
        assert_eq!(brush_byte(Brush::Tie, false), 1);
        assert_eq!(brush_byte(Brush::Value(0), true), 1);
        assert_eq!(brush_byte(Brush::Value(50), true), 51);
        assert_eq!(brush_byte(Brush::Tie, true), 0);
        assert_eq!(press_byte(0, Brush::Value(0), false), 0);
        assert_eq!(press_byte(0, Brush::Value(64), false), 65);
        assert_eq!(press_byte(65, Brush::Value(64), false), 0);
        assert_eq!(press_byte(1, Brush::Tie, false), 0);
        assert_eq!(press_byte(0, Brush::Tie, false), 1);
        assert_eq!(press_byte(0, Brush::Tie, true), 0);
        assert_eq!(press_byte(1, Brush::Value(3), true), 0);
    }

    #[test]
    fn double_click_restores_the_cell() {
        let brush = Brush::Value(127);
        let (first, last) = press_result(None, 0, 0, 0, brush, false, 1.0, 0);
        assert_eq!(first, 128);
        let (second, _) = press_result(Some(last), 0, 0, first, brush, false, 1.1, 0);
        assert_eq!(second, 0);
    }

    #[test]
    fn double_click_on_a_filled_cell_puts_the_value_back() {
        let brush = Brush::Value(127);
        let (first, last) = press_result(None, 2, 5, 51, brush, true, 2.0, 0);
        assert_eq!(first, 0);
        let (second, _) = press_result(Some(last), 2, 5, first, brush, true, 2.1, 0);
        assert_eq!(second, 51);
    }

    #[test]
    fn presses_apart_in_time_toggle_twice() {
        let brush = Brush::Value(127);
        let (first, last) = press_result(None, 0, 0, 0, brush, false, 1.0, 0);
        let (second, _) = press_result(Some(last), 0, 0, first, brush, false, 1.5, 0);
        assert_eq!(first, 128);
        assert_eq!(second, 0);
    }

    #[test]
    fn presses_on_another_step_do_not_restore() {
        let brush = Brush::Value(127);
        let (_, last) = press_result(None, 0, 0, 0, brush, false, 1.0, 0);
        let (other, _) = press_result(Some(last), 0, 1, 0, brush, false, 1.1, 0);
        assert_eq!(other, 128);
    }

    #[test]
    fn scroll_stops_at_the_range_ends() {
        assert_eq!(scroll_byte(128, false, 1), 128);
        assert_eq!(scroll_byte(2, false, -1), 2);
        assert_eq!(scroll_byte(100, false, 1), 101);
        assert_eq!(scroll_byte(1, true, -1), 1);
        assert_eq!(scroll_byte(1, false, 1), 1);
        assert_eq!(scroll_byte(0, false, 1), 0);
        assert_eq!(scroll_byte(0, true, 1), 0);
    }

    #[test]
    fn parse_and_text_round_trip() {
        for b in 0..=128u8 {
            for ctrl in [false, true] {
                let text = step_text(b, ctrl);
                assert_eq!(parse_step(&text, ctrl), Some(i32::from(b)), "ctrl={ctrl} byte={b} text={text:?}");
            }
        }
        assert_eq!(parse_step("x", false), None);
        assert_eq!(parse_step("128", true), None);
        assert_eq!(parse_step("t", true), None);
    }

    #[test]
    fn note_names() {
        assert_eq!(note_name(60), "C4");
        assert_eq!(note_name(54), "F#3");
        assert_eq!(note_name(127), "G9");
    }

    #[test]
    fn typed_notes_read_as_names_or_numbers() {
        assert_eq!(parse_note("c4"), Some(60));
        assert_eq!(parse_note("C#4"), Some(61));
        assert_eq!(parse_note("127"), Some(127));
        assert_eq!(parse_note("60"), Some(60));
        assert_eq!(parse_note("H9"), None);
        assert_eq!(parse_note("G#9"), None);
        assert_eq!(parse_note("128"), None);
        assert_eq!(parse_note("-1"), None);
        assert_eq!(parse_cc("CC 74"), Some(74));
        assert_eq!(parse_cc("74"), Some(74));
        assert_eq!(parse_cc("128"), None);
    }

    /// CLEAR LINE has a line only after a press on the current patch.
    #[test]
    fn clear_line_follows_the_last_press_until_the_patch_changes() {
        let (_, press) = press_result(None, 4, 2, 0, Brush::Value(127), false, 1.0, 7);
        assert_eq!(clear_line_target(None, 7), None);
        assert_eq!(clear_line_target(Some(press), 7), Some(4));
        assert_eq!(clear_line_target(Some(press), 8), None);
    }

    /// A press on an empty step starts a Place stroke, even when the brush writes nothing (NOTE
    /// velocity 0, CTRL tie); a press on a filled step starts a Clear stroke.
    #[test]
    fn a_press_on_an_empty_step_places_and_on_a_filled_one_clears() {
        assert_eq!(stroke_for_press(0, Brush::Value(0)), Some(Brush::Value(0)));
        assert_eq!(stroke_for_press(0, Brush::Tie), Some(Brush::Tie));
        assert_eq!(stroke_for_press(128, Brush::Value(127)), None);
        assert_eq!(stroke_for_press(1, Brush::Tie), None);
    }

    #[test]
    fn stroke_ends_when_the_patch_changes() {
        let mut st = NativeUiState::default();
        st.local.patch_num = 5;
        let stale = Stroke {
            place: Some(Brush::Value(127)),
            patch: 4,
        };
        assert_eq!(paint_bytes(&mut st, stale, 1, 1), None);
        assert_eq!(st.local.arp.lines[1].steps[1], 0);
        let current = Stroke {
            place: Some(Brush::Value(127)),
            patch: 5,
        };
        assert_eq!(paint_bytes(&mut st, current, 1, 1), Some(dt1_nib2(addr_arp_step(1, 1), 128)));
        assert_eq!(st.local.arp.lines[1].steps[1], 128);
    }

    #[test]
    fn paint_places_only_on_empty_steps_and_clears_only_filled_ones() {
        let mut st = NativeUiState::default();
        let place = Stroke {
            place: Some(Brush::Value(127)),
            patch: 0,
        };
        assert!(paint_bytes(&mut st, place, 0, 3).is_some());
        assert_eq!(st.local.arp.lines[0].steps[3], 128);
        assert_eq!(paint_bytes(&mut st, place, 0, 3), None);
        let clear = Stroke { place: None, patch: 0 };
        assert_eq!(paint_bytes(&mut st, clear, 0, 4), None);
        assert!(paint_bytes(&mut st, clear, 0, 3).is_some());
        assert_eq!(st.local.arp.lines[0].steps[3], 0);
    }

    /// One frame of the ARP page on `s` with `events`: the actions it sent and the labels it painted.
    fn arp_frame(s: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, events: Vec<egui::Event>) -> (Vec<NativeAction>, Vec<String>) {
        let content = content_rect();
        let (sent, out) = s.frame_output(events, egui::Modifiers::NONE, |ui| {
            let mut actions = Vec::new();
            draw(ui, content, st, Some(catalog), &mut actions);
            actions
        });
        (sent, texts(&out))
    }

    #[test]
    fn a_click_on_a_note_name_lists_every_note_and_a_pick_sets_it() {
        let (mut st, catalog) = sample_state();
        for l in &mut st.local.arp.lines {
            l.ctrl = false;
            l.number = 60;
        }
        let numeral = ("arp_number", 0usize);
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        // The numeral reacts on its text, which starts at the box's left edge.
        let at = number_rect(content_rect(), 0).left_center() + egui::vec2(6.0, 0.0);
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        assert!(Numeral::list_open(&s.ctx, numeral), "a click on the note name opens its list");
        // The list is an egui area, which sizes itself unseen on the frame it opens.
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let d4 = s.ctx.read_response(Numeral::list_id(numeral).with(("zs-list-item", 62usize))).expect("the list draws D4").rect.center();
        let (sent, _) = arp_frame(&mut s, &mut st, &catalog, click(d4, egui::Modifiers::NONE));
        assert_eq!(st.local.arp.lines[0].number, 62, "the pick sets D4");
        assert!(!Numeral::list_open(&s.ctx, numeral), "the pick closes the list");
        assert_eq!(sent.len(), 1, "the pick sends one message: {sent:?}");
        assert!(
            matches!(&sent[0], NativeAction::MidiRaw(bytes) if *bytes == dt1_u7([0x10, 0, 0x70, 1], 62)),
            "the pick sends what typing 62 sends: {sent:?}"
        );
    }

    #[test]
    fn a_ctrl_line_lists_cc_numbers() {
        let (mut st, catalog) = sample_state();
        for l in &mut st.local.arp.lines {
            l.ctrl = false;
            l.number = 60;
        }
        st.local.arp.lines[0].ctrl = true;
        st.local.arp.lines[0].number = 74;
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = number_rect(content_rect(), 0).center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        assert!(Numeral::list_open(&s.ctx, ("arp_number", 0usize)), "a click on the CC number opens its list");
        // The list is an egui area, which sizes itself unseen on the frame it opens.
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("CC 0"), "the list shows CC 0: {painted:?}");
        assert!(painted.concat().contains("CC 127"), "the list shows CC 127: {painted:?}");
        assert!(!painted.concat().contains("C-1"), "a CC list shows no note names: {painted:?}");
    }

    /// The REC and TIE / REST buttons the last frame laid out.
    fn rec_layout(s: &Screen) -> RecLayout {
        s.ctx.data(|d| d.get_temp(Id::unique(REC_LAYOUT))).expect("the page laid out its REC buttons")
    }

    /// The centre of step `col`'s number on the step-number row above the grid.
    fn step_number_at(col: usize) -> Pos2 {
        let grid = grid_of(content_rect());
        let cw = grid.width() / ARP_STEPS as f32;
        Pos2::new(grid.left() + (col as f32 + 0.5) * cw, grid.top() - 10.0)
    }

    fn sent_bytes(sent: &[NativeAction]) -> Vec<Vec<u8>> {
        sent.iter()
            .filter_map(|a| match a {
                NativeAction::MidiRaw(bytes) => Some(bytes.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn real_rec_arms_and_waits_for_play() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::mode), Some(Mode::Real), "REAL REC arms the recorder");
        assert!(st.rec_armed(), "the feed is armed");
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("WAITING FOR PLAY"), "stopped, it waits for play: {painted:?}");
        assert!(painted.concat().contains("REAL REC"), "the button reads REAL REC");
    }

    #[test]
    fn a_played_note_is_written_while_the_daw_plays() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        let ev = FeedEvent {
            beat: Some(0.5),
            playing: true,
            bytes: [0x90, 62, 100],
        };
        // The writes a recorder makes for this note on the same pattern, sent through write_arp.
        let writes = Recorder::new(Mode::Real).event(ev, &st.local.arp).writes;
        let mut scratch = NativeUiState {
            local: st.local.clone(),
            ..NativeUiState::default()
        };
        let expected: Vec<Vec<u8>> = writes.iter().map(|&(field, v)| write_arp(&mut scratch, field, v)).collect();
        assert!(!expected.is_empty(), "a note on a free pattern is written");
        st.rec_in.events.push(ev);
        st.rec_in.playing = true;
        st.rec_in.beat = Some(0.5);
        let (sent, _) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert_eq!(sent_bytes(&sent), expected, "the played note is sent as its recorded writes");
        assert!(st.rec_in.events.is_empty(), "the events are consumed");
        assert_eq!(st.local.arp.lines[0].steps, scratch.local.arp.lines[0].steps);
    }

    #[test]
    fn the_two_rec_buttons_exclude_each_other() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let layout = rec_layout(&s);
        arp_frame(&mut s, &mut st, &catalog, click(layout.step.center(), egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::mode), Some(Mode::Step));
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let layout = rec_layout(&s);
        arp_frame(&mut s, &mut st, &catalog, click(layout.real.center(), egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::mode), Some(Mode::Real), "REAL REC turns STEP REC off");
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let layout = rec_layout(&s);
        arp_frame(&mut s, &mut st, &catalog, click(layout.real.center(), egui::Modifiers::NONE));
        assert!(st.arp_rec.is_none(), "a second click on the lit button turns it off");
    }

    #[test]
    fn step_rec_shows_tie_and_rest_and_rest_moves_the_cursor() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let layout = rec_layout(&s);
        arp_frame(&mut s, &mut st, &catalog, click(layout.step.center(), egui::Modifiers::NONE));
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("TIE") && painted.concat().contains("REST"), "TIE and REST are shown: {painted:?}");
        assert!(!painted.concat().contains("BRUSH0"), "the brush values are replaced: {painted:?}");
        let layout = rec_layout(&s);
        arp_frame(&mut s, &mut st, &catalog, click(layout.rest.center(), egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::cursor), Some(1), "REST moves the cursor on");
        arp_frame(&mut s, &mut st, &catalog, click(layout.tie.center(), egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::cursor), Some(2), "TIE moves the cursor on");
    }

    #[test]
    fn a_click_on_a_step_number_moves_the_cursor() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let step = rec_layout(&s).step.center();
        arp_frame(&mut s, &mut st, &catalog, click(step, egui::Modifiers::NONE));
        arp_frame(&mut s, &mut st, &catalog, click(step_number_at(4), egui::Modifiers::NONE));
        assert_eq!(st.arp_rec.as_ref().map(Recorder::cursor), Some(4), "step 5's number sets the cursor to step 5");
    }

    #[test]
    fn events_left_when_recording_ends_are_not_replayed() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        st.rec_in.events.push(FeedEvent { beat: Some(0.5), playing: true, bytes: [0x90, 62, 100] });
        st.rec_in.playing = true;
        let (sent, _) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(sent.is_empty(), "nothing records: {sent:?}");
        assert!(st.rec_in.events.is_empty(), "the stale event is gone");
    }

    #[test]
    fn a_patch_change_turns_recording_off() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        let mut incoming = st.local.clone();
        incoming.patch_num = st.local.patch_num + 1;
        st.sync_from_engine_at(Some(incoming), false, std::time::Instant::now());
        assert!(st.arp_rec.is_none(), "the patch change turns recording off");
        st.rec_in.events.push(FeedEvent {
            beat: Some(0.5),
            playing: true,
            bytes: [0x90, 62, 100],
        });
        st.rec_in.playing = true;
        let (sent, _) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(sent_bytes(&sent).is_empty(), "nothing is written into the new patch");
    }

    #[test]
    fn leaving_the_page_turns_recording_off() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        assert!(st.arp_rec.is_some());
        st.page = Page::Home;
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let _ = s.frame_output(vec![], egui::Modifiers::NONE, |ui| {
            let _ = crate::native_ui::draw(ui, screen, &mut st, Some(&catalog), false, false);
        });
        assert!(st.arp_rec.is_none(), "another page turns recording off");
    }

    #[test]
    fn sixteen_lines_used_shows_when_full() {
        let (mut st, catalog) = sample_state();
        for (line, l) in st.local.arp.lines.iter_mut().enumerate() {
            l.ctrl = false;
            l.number = line as u8;
            l.steps = [128; ARP_STEPS];
        }
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        st.rec_in.events.push(FeedEvent {
            beat: Some(0.5),
            playing: true,
            bytes: [0x90, 100, 100],
        });
        st.rec_in.playing = true;
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("16 LINES USED"), "a note with no free line says so: {painted:?}");
        for _ in 0..50 {
            arp_frame(&mut s, &mut st, &catalog, vec![]);
        }
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!painted.concat().contains("16 LINES USED"), "the notice clears after 2 s: {painted:?}");
    }

    #[test]
    fn missed_events_show_their_count() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        st.rec_in.dropped = 3;
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("MISSED 3 EVENTS"), "the drops are counted: {painted:?}");
    }

    #[test]
    fn no_host_position_shows_until_a_position_arrives() {
        let (mut st, catalog) = sample_state();
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        st.rec_in.events.push(FeedEvent {
            beat: None,
            playing: true,
            bytes: [0x90, 62, 100],
        });
        st.rec_in.playing = true;
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("NO HOST POSITION"), "a playing note without a position says so: {painted:?}");
        st.rec_in.events.push(FeedEvent {
            beat: Some(1.0),
            playing: true,
            bytes: [0x80, 62, 0],
        });
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!painted.concat().contains("NO HOST POSITION"), "a position clears it: {painted:?}");
    }

    const MOTIF_HINT: &str = "PLAYS THE KEYS YOU HOLD";

    #[test]
    fn motif_hint_shows_while_recording_with_a_key_motif() {
        let (mut st, catalog) = sample_state();
        st.local.arp.motif = 0;
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains("MOTIF UP PLAYS THE KEYS YOU HOLD"), "UP plays the keys while recording: {painted:?}");
    }

    #[test]
    fn no_motif_hint_with_rhythm_or_phrase() {
        for motif in [5u8, 6] {
            let (mut st, catalog) = sample_state();
            st.local.arp.motif = motif;
            let mut s = Screen::new();
            arp_frame(&mut s, &mut st, &catalog, vec![]);
            let at = rec_layout(&s).real.center();
            arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
            let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
            assert!(!painted.concat().contains(MOTIF_HINT), "motif {motif} plays the recording: {painted:?}");
        }
    }

    #[test]
    fn no_motif_hint_without_recording() {
        let (mut st, catalog) = sample_state();
        st.local.arp.motif = 0;
        let mut s = Screen::new();
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!painted.concat().contains(MOTIF_HINT), "no recording, no hint: {painted:?}");
    }

    #[test]
    fn motif_hint_stays_after_rec_off_when_something_was_recorded() {
        let (mut st, catalog) = sample_state();
        st.local.arp.motif = 0;
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        st.rec_in.events.push(FeedEvent {
            beat: Some(0.5),
            playing: true,
            bytes: [0x90, 62, 100],
        });
        st.rec_in.playing = true;
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        // An idle frame between the two clicks, so the second reads as a new click on the lit button.
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        assert!(st.arp_rec.is_none(), "the second click turns REAL REC off");
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(painted.concat().contains(MOTIF_HINT), "the recorded notes stay explained after REC is off: {painted:?}");

        st.page = Page::Home;
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let _ = s.frame_output(vec![], egui::Modifiers::NONE, |ui| {
            let _ = crate::native_ui::draw(ui, screen, &mut st, Some(&catalog), false, false);
        });
        st.page = Page::Arp;
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!painted.concat().contains(MOTIF_HINT), "leaving the page clears the hint: {painted:?}");
    }

    #[test]
    fn rec_off_with_nothing_recorded_drops_the_hint() {
        let (mut st, catalog) = sample_state();
        st.local.arp.motif = 0;
        let mut s = Screen::new();
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        arp_frame(&mut s, &mut st, &catalog, vec![]);
        let at = rec_layout(&s).real.center();
        arp_frame(&mut s, &mut st, &catalog, click(at, egui::Modifiers::NONE));
        let (_, painted) = arp_frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!painted.concat().contains(MOTIF_HINT), "nothing was recorded, so no hint: {painted:?}");
    }
}
