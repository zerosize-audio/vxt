//! AMP page: the TVA envelope as a full-width line graph with draggable nodes, A D S R as mono
//! numerals under it, LEVEL and PAN rings, the zone sends and the TVA LFO as a quiet row.
//!
//! The helpers at the top are shared with FILTER (the COSM envelope and LFO) and FX (numerals and
//! drag). They send the same `SysEx` the old TVA and COSM cards sent: envelopes at `0x9C…0xA1`
//! (TVA), `0x68…` (COSM 1) and `0x82…` (COSM 2); LFOs at `0x20`, `0x10` and `0x18`.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "envelope and drag maths on bounded 0..=127 values and small screen coordinates"
)]

use nih_plug_egui::egui::{self, Align2, Color32, Pos2, Rect, Sense, Vec2};
use vxt_engine::synth_state::{
    EnvState, LFO_WAVES, LfoState, SynthCatalog, addr_env, addr_lfo, addr_zone, dt1_biased, dt1_nib2, dt1_u7,
};

use super::kit::{self, RingSize, RingSpec};
use super::theme::{self, font_mono};
use super::typed;
use super::{NativeAction, NativeUiState};

/// Gap from a big numeral's caption to the numeral's centre, plus the numeral's size times this.
const NUMERAL_GAP: f32 = 16.0;
/// Size of the quiet readouts' numerals: the kit's `VALUE_XL`.
const READOUT_SIZE: f32 = 24.0;
/// Size of the big ADSR numerals on AMP (twice the old 56).
pub(super) const ADSR_SIZE: f32 = 112.0;

/// Caption in the kit's caption type, drawn at `pos`. Returns the drawn rect.
pub(super) fn caption(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, color: Color32) -> Rect {
    zerosize_ui::paint_tracked(painter, pos, align, text, zerosize_ui::Type::CAPTION, color)
}

/// The rect `style` text takes when drawn as `text` at `pos` with `align`, without drawing it.
pub(super) fn text_box(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, style: zerosize_ui::Type) -> Rect {
    let height = painter.fonts_mut(|f| f.row_height(&zerosize_ui::text::resolve(f, style.font())));
    align.anchor_size(pos, Vec2::new(zerosize_ui::tracked_width(painter, style, text), height))
}

/// A wave or type name in the kit's title type, shrunk and then cut to fit `max_w`.
pub(super) fn name_fit(painter: &egui::Painter, text: &str, max_w: f32) -> (String, zerosize_ui::Type) {
    zerosize_ui::text::fit(painter, zerosize_ui::Type::TITLE, text, max_w, 36.0)
}

/// Which envelope an edit targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EnvSrc {
    Tva,
    Cosm { cosm2: bool },
}

impl EnvSrc {
    /// Base offset of the envelope's four parameters (attack; decay is +2, sustain +4, release +5).
    const fn base(self) -> u8 {
        match self {
            Self::Tva => 0x9C,
            Self::Cosm { cosm2: false } => 0x68,
            Self::Cosm { cosm2: true } => 0x82,
        }
    }
}

/// One of the four ADSR parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EnvField {
    Attack,
    Decay,
    Sustain,
    Release,
}

/// Which LFO an edit targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LfoSrc {
    Tva,
    Cosm { cosm2: bool },
}

impl LfoSrc {
    const fn base(self) -> u8 {
        match self {
            Self::Tva => 0x20,
            Self::Cosm { cosm2: false } => 0x10,
            Self::Cosm { cosm2: true } => 0x18,
        }
    }
}

/// One LFO parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LfoField {
    Wave,
    Rate,
    Delay,
    KeySync,
}

/// Result of a drag or scroll on a numeric control: the new value, if it changed, whether the
/// control is being dragged (orange) or hovered (ink), and whether this frame is its double-click
/// (which opens the typed-value field).
pub(super) struct Drag {
    pub value: Option<i32>,
    pub dragging: bool,
    pub hovered: bool,
    pub double_clicked: bool,
}

/// The key of a numeric control's typed-value field: the one [`drag_value`] checks for `id_salt`.
pub(crate) fn drag_key(ui: &egui::Ui, id_salt: &str) -> egui::Id {
    ui.scope_id().with(("drag_value", id_salt)).with("typed")
}

/// The text a numeric control shows for `v`: `+` on positive values of a signed control.
fn shown_text(v: i32, signed: bool) -> String {
    if signed && v > 0 { format!("+{v}") } else { v.to_string() }
}

/// Runs the typed-value field of the control `id` over `at`, the rect of its drawn numeral. It opens on
/// the double-click frame with `label(value)` and reads back with `label` over `range`; returns the
/// value Enter read.
pub(crate) fn numeral_entry(
    ui: &mut egui::Ui,
    id: &str,
    at: Rect,
    value: i32,
    range: (i32, i32),
    label: &dyn Fn(i32) -> String,
    double_clicked: bool,
) -> Option<i32> {
    let open = double_clicked.then(|| label(value));
    let read = |t: &str| typed::read(t, range.0, range.1, label);
    typed::entry(ui, drag_key(ui, id), open, at, &read)
}

pub(super) fn env_of(state: &NativeUiState, src: EnvSrc) -> EnvState {
    let zs = &state.local.zones[usize::from(state.active_zone)];
    match src {
        EnvSrc::Tva => zs.tva_env,
        EnvSrc::Cosm { cosm2: false } => zs.cosm1.env,
        EnvSrc::Cosm { cosm2: true } => zs.cosm2.env,
    }
}

fn env_mut(state: &mut NativeUiState, src: EnvSrc) -> &mut EnvState {
    let zs = &mut state.local.zones[usize::from(state.active_zone)];
    match src {
        EnvSrc::Tva => &mut zs.tva_env,
        EnvSrc::Cosm { cosm2: false } => &mut zs.cosm1.env,
        EnvSrc::Cosm { cosm2: true } => &mut zs.cosm2.env,
    }
}

/// Write one ADSR field into the active zone and return its `SysEx` `DT1` bytes.
pub(super) fn write_env(state: &mut NativeUiState, src: EnvSrc, field: EnvField, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    let base = src.base();
    let env = env_mut(state, src);
    match field {
        EnvField::Attack => {
            env.attack = v as u8;
            dt1_nib2(addr_env(z, base), v as u8)
        }
        EnvField::Decay => {
            env.decay = v as u8;
            dt1_nib2(addr_env(z, base + 2), v as u8)
        }
        EnvField::Sustain => {
            env.sustain = v as u8;
            dt1_u7(addr_env(z, base + 4), v as u8)
        }
        EnvField::Release => {
            env.release = v as u8;
            dt1_nib2(addr_env(z, base + 5), v as u8)
        }
    }
}

fn lfo_of(state: &NativeUiState, src: LfoSrc) -> LfoState {
    let zs = &state.local.zones[usize::from(state.active_zone)];
    match src {
        LfoSrc::Tva => zs.tva_lfo,
        LfoSrc::Cosm { cosm2: false } => zs.cosm1.lfo,
        LfoSrc::Cosm { cosm2: true } => zs.cosm2.lfo,
    }
}

fn lfo_mut(state: &mut NativeUiState, src: LfoSrc) -> &mut LfoState {
    let zs = &mut state.local.zones[usize::from(state.active_zone)];
    match src {
        LfoSrc::Tva => &mut zs.tva_lfo,
        LfoSrc::Cosm { cosm2: false } => &mut zs.cosm1.lfo,
        LfoSrc::Cosm { cosm2: true } => &mut zs.cosm2.lfo,
    }
}

/// Write one LFO field into the active zone and return its `SysEx` `DT1` bytes.
pub(super) fn write_lfo(state: &mut NativeUiState, src: LfoSrc, field: LfoField, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    let base = src.base();
    let lfo = lfo_mut(state, src);
    match field {
        LfoField::Wave => {
            lfo.wave = v as u8;
            dt1_u7(addr_lfo(z, base), v as u8)
        }
        LfoField::Rate => {
            lfo.rate = v as u8;
            dt1_nib2(addr_lfo(z, base + 1), v as u8)
        }
        LfoField::Delay => {
            lfo.delay = v as u8;
            dt1_u7(addr_lfo(z, base + 4), v as u8)
        }
        LfoField::KeySync => {
            lfo.key_sync = v != 0;
            dt1_u7(addr_lfo(z, base + 7), u8::from(v != 0))
        }
    }
}

/// Envelope well with draggable nodes (the shared layout of [`kit::env_graph`]). Writes every field
/// the drag changed.
pub(super) fn env_well(ui: &mut egui::Ui, id: &str, rect: Rect, state: &mut NativeUiState, actions: &mut Vec<NativeAction>, src: EnvSrc) {
    let env = env_of(state, src);
    let Some(new) = kit::env_graph(ui, id, rect, env) else {
        return;
    };
    let changes = [
        (EnvField::Attack, env.attack, new.attack),
        (EnvField::Decay, env.decay, new.decay),
        (EnvField::Sustain, env.sustain, new.sustain),
        (EnvField::Release, env.release, new.release),
    ];
    for (field, old, next) in changes {
        if old != next {
            let bytes = write_env(state, src, field, i32::from(next));
            state.emit(actions, bytes);
        }
    }
}

/// Drag up/down (or left/right) and scroll change a numeric value over `rect`; Alt-click resets it to
/// `default`, and a double-click opens its typed-value field (the caller opens it). Nothing is dragged
/// or scrolled while that field is open. Drags are accumulated in egui memory so small moves add up.
/// Shift makes the drag finer. The whole range takes 130 points of drag, whatever its span.
pub(super) fn drag_value(ui: &egui::Ui, id_salt: &str, rect: Rect, value: i32, min: i32, max: i32, default: i32) -> Drag {
    drag_value_over(ui, id_salt, rect, value, min, max, default, 130.0)
}

/// [`drag_value`] with the drag length of the whole range given in points: `full_points` of drag move
/// the value across `min..=max` (Shift takes four times as many points). Used where the steps should be
/// a fixed number of points, such as one wave per 6 points.
#[allow(clippy::too_many_arguments, reason = "the drag of drag_value plus the length of the whole range")]
pub(super) fn drag_value_over(
    ui: &egui::Ui,
    id_salt: &str,
    rect: Rect,
    value: i32,
    min: i32,
    max: i32,
    default: i32,
    full_points: f32,
) -> Drag {
    let resp = ui.interact(rect, ui.scope_id().with(("drag_value", id_salt)), Sense::click_and_drag());
    let acc_id = resp.id.with("acc");
    let double_clicked = resp.double_clicked() && !ui.input(|i| i.modifiers.alt);
    let mut next = None;
    if typed::alt_clicked(ui, &resp) {
        let reset = default.clamp(min, max);
        if reset != value {
            next = Some(reset);
        }
    } else if !double_clicked && !typed::is_open(ui.ctx(), drag_key(ui, id_salt)) {
        if resp.drag_started() {
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, value as f32));
        }
        if resp.dragged() {
            let d = resp.drag_delta();
            let fine = ui.input(|i| i.modifiers.shift);
            let span = (max - min).max(1) as f32;
            let full = if fine { full_points * 4.0 } else { full_points };
            let dv = (d.x * 0.5 - d.y) * span / full;
            let acc: f32 = ui.ctx().data_mut(|m| m.get_temp(acc_id).unwrap_or(value as f32));
            let acc = (acc + dv).clamp(min as f32, max as f32);
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, acc));
            let rounded = acc.round() as i32;
            if rounded != value {
                next = Some(rounded);
            }
        }
        if resp.hovered() {
            let scroll = crate::native_ui::kit::wheel(ui);
            if scroll.abs() > 0.5 {
                let stepped = (value + if scroll > 0.0 { 1 } else { -1 }).clamp(min, max);
                if stepped != value {
                    next = Some(stepped);
                }
            }
        }
    }
    Drag { value: next, dragging: resp.dragged(), hovered: resp.hovered(), double_clicked }
}

/// Tiny spaced caption over a big mono numeral. `origin` is the caption's left-centre point; the
/// numeral of `size` points sits under it and is the drag target. Returns the drag result.
#[allow(clippy::too_many_arguments, reason = "one numeral: caption, value range and size")]
pub(super) fn big_value(
    ui: &mut egui::Ui,
    id: &str,
    origin: Pos2,
    width: f32,
    label: &str,
    value: i32,
    range: (i32, i32),
    default: i32,
    size: f32,
) -> Option<i32> {
    let painter = ui.painter();
    let _ = caption(painter, origin, Align2::LEFT_CENTER, label, theme::INK_SEC);
    let numeral_y = origin.y + NUMERAL_GAP + size * 0.55;
    let hit = Rect::from_min_max(Pos2::new(origin.x, origin.y + 8.0), Pos2::new(origin.x + width, numeral_y + size * 0.5));
    let d = drag_value(ui, id, hit, value, range.0, range.1, default);
    let shown = d.value.unwrap_or(value);
    let signed = range.0 < 0;
    let numeral_at = Pos2::new(origin.x, numeral_y);
    let at = kit::numeral_rect(ui.painter(), numeral_at, Align2::LEFT_CENTER, &shown_text(value, signed), size);
    let picked = numeral_entry(ui, id, at, value, range, &|v| shown_text(v, signed), d.double_clicked);
    if typed::is_open(ui.ctx(), drag_key(ui, id)) {
        return picked;
    }
    let color = if d.dragging {
        theme::ACCENT
    } else if d.hovered {
        theme::INK_SEC
    } else {
        theme::INK
    };
    let text = shown_text(shown, signed);
    let painter = ui.painter();
    let _ = kit::big_numeral(painter, Pos2::new(origin.x, numeral_y), Align2::LEFT_CENTER, &text, size, color);
    picked.or(d.value)
}

/// Quiet readout: a tiny caption, and under it a mono numeral that drags or scrolls.
#[allow(clippy::too_many_arguments, reason = "one readout: caption, value range and sign")]
pub(super) fn readout(
    ui: &mut egui::Ui,
    id: &str,
    origin: Pos2,
    label: &str,
    value: i32,
    range: (i32, i32),
    default: i32,
    signed: bool,
) -> Option<i32> {
    let painter = ui.painter();
    let _ = caption(painter, origin, Align2::LEFT_CENTER, label, theme::INK_SEC);
    let hit = Rect::from_min_size(Pos2::new(origin.x, origin.y + 18.0), Vec2::new(96.0, 32.0));
    let d = drag_value(ui, id, hit, value, range.0, range.1, default);
    let shown = d.value.unwrap_or(value);
    let numeral_at = Pos2::new(origin.x, origin.y + 34.0);
    let at = kit::numeral_rect(ui.painter(), numeral_at, Align2::LEFT_CENTER, &shown_text(value, signed), READOUT_SIZE);
    let picked = numeral_entry(ui, id, at, value, range, &|v| shown_text(v, signed), d.double_clicked);
    if typed::is_open(ui.ctx(), drag_key(ui, id)) {
        return picked;
    }
    let color = if d.dragging {
        theme::ACCENT
    } else if d.hovered {
        theme::INK_SEC
    } else {
        theme::INK
    };
    let text = shown_text(shown, signed);
    let painter = ui.painter();
    painter.text(numeral_at, Align2::LEFT_CENTER, text, font_mono(painter, READOUT_SIZE), color);
    picked.or(d.value)
}

/// LFO wave as a row of words (`TRI SIN …`); the active one is orange.
pub(super) fn lfo_wave_row(
    ui: &mut egui::Ui,
    id: &str,
    origin: Pos2,
    size: zerosize_ui::Type,
    state: &mut NativeUiState,
    actions: &mut Vec<NativeAction>,
    src: LfoSrc,
) {
    let wave = usize::from(lfo_of(state, src).wave).min(LFO_WAVES.len() - 1);
    if let Some(i) = kit::segment(ui, id, origin, LFO_WAVES, wave, size) {
        let bytes = write_lfo(state, src, LfoField::Wave, i as i32);
        state.emit(actions, bytes);
    }
}

/// Current LFO snapshot, for pages that lay out their own LFO row.
pub(super) fn lfo_snapshot(state: &NativeUiState, src: LfoSrc) -> LfoState {
    lfo_of(state, src)
}


/// Draw the AMP page inside `rect` (1200 × 780 content area, below the page top padding).
///
/// Rhythm, relative to the top: the switch row (0–36), the envelope well (56–296), its A D S R numerals
/// (328, 112 px), the LEVEL and PAN rings and the zone sends (488–624), a hairline at 646 and the TVA LFO
/// row (664–716).
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, _catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let z = state.active_zone;
    let zi = usize::from(z);
    let zs = state.local.zones[zi];
    let loaded = state.stored().zones[zi];
    let left = rect.left();
    let right = rect.right();
    let top = rect.top();

    // 1. Header: the TVA switch and the caption of the hero
    let tog = Rect::from_min_size(Pos2::new(left, top), Vec2::new(160.0, 36.0));
    if kit::toggle(ui, "amp_tva", tog, if zs.tva_sw { "TVA ON" } else { "TVA OFF" }, zs.tva_sw) {
        let next = !zs.tva_sw;
        state.local.zones[zi].tva_sw = next;
        state.emit(actions, dt1_u7(addr_zone(z, 0x06), u8::from(next)));
    }
    let _ = caption(ui.painter(), Pos2::new(left + 184.0, top + 18.0), Align2::LEFT_CENTER, "TVA ENVELOPE", theme::INK_SEC);

    // 2. Hero: the TVA envelope across the full width, draggable nodes
    let well = Rect::from_min_max(Pos2::new(left, top + 56.0), Pos2::new(right, top + 296.0));
    env_well(ui, "amp_env", well, state, actions, EnvSrc::Tva);

    // 3. A D S R as big numerals under the graph
    let env = env_of(state, EnvSrc::Tva);
    let slot_w = rect.width() / 4.0;
    let fields = [
        ("ATTACK", EnvField::Attack, i32::from(env.attack), i32::from(loaded.tva_env.attack)),
        ("DECAY", EnvField::Decay, i32::from(env.decay), i32::from(loaded.tva_env.decay)),
        ("SUSTAIN", EnvField::Sustain, i32::from(env.sustain), i32::from(loaded.tva_env.sustain)),
        ("RELEASE", EnvField::Release, i32::from(env.release), i32::from(loaded.tva_env.release)),
    ];
    for (i, (label, field, value, default)) in fields.into_iter().enumerate() {
        let origin = Pos2::new(left + slot_w * i as f32, top + 328.0);
        let id = format!("amp_env_{i}");
        if let Some(v) = big_value(ui, &id, origin, slot_w - 24.0, label, value, (0, 127), default, ADSR_SIZE) {
            let bytes = write_env(state, EnvSrc::Tva, field, v);
            state.emit(actions, bytes);
        }
    }

    // 4. LEVEL and PAN as rings, the zone sends as small rings
    let ring_top = top + 488.0;
    let ring_w = rect.width() / 5.0;
    // Large rings start at the row top; small ones are centred on the same axis.
    let slot = |i: usize, size: RingSize| {
        let top = if size == RingSize::Large { ring_top } else { ring_top + (RingSize::Large.diameter() - size.diameter()) / 2.0 };
        Rect::from_min_size(Pos2::new(left + ring_w * i as f32, top), Vec2::new(ring_w, size.slot_height()))
    };

    let level = RingSpec { label: "LEVEL", value: i32::from(zs.tva_level), min: 0, max: 127, default: i32::from(loaded.tva_level), signed: false, entry_at: None };
    if let Some(v) = kit::value_ring(ui, "amp_level", slot(0, RingSize::Large), RingSize::Large, &level) {
        let bytes = level_write(state, v);
        state.emit(actions, bytes);
    }
    let pan = RingSpec { label: "PAN", value: i32::from(zs.tva_pan), min: 0, max: 127, default: i32::from(loaded.tva_pan), signed: false, entry_at: None };
    if let Some(v) = kit::value_ring(ui, "amp_pan", slot(1, RingSize::Large), RingSize::Large, &pan) {
        let bytes = pan_write(state, v);
        state.emit(actions, bytes);
    }
    let sends = [
        ("amp_mfx", "MFX SEND", i32::from(zs.mfx_send), i32::from(loaded.mfx_send), 0x0D_u8),
        ("amp_cho", "CHO SEND", i32::from(zs.cho_send), i32::from(loaded.cho_send), 0x0E),
        ("amp_rev", "REV SEND", i32::from(zs.rev_send), i32::from(loaded.rev_send), 0x0F),
    ];
    for (i, (id, label, value, default, dd)) in sends.into_iter().enumerate() {
        let spec = RingSpec { label, value, min: 0, max: 127, default, signed: false, entry_at: None };
        if let Some(v) = kit::value_ring(ui, id, slot(i + 2, RingSize::Small), RingSize::Small, &spec) {
            let bytes = zone_send_write(state, dd, v);
            state.emit(actions, bytes);
        }
    }

    // 5. TVA LFO as a quiet row at the bottom
    let sep_y = top + 646.0;
    ui.painter().line_segment([Pos2::new(left, sep_y), Pos2::new(right, sep_y)], egui::Stroke::new(1.0_f32, theme::HAIRLINE));
    let _ = caption(ui.painter(), Pos2::new(left, top + 664.0), Align2::LEFT_CENTER, "TVA LFO", theme::INK_SEC);
    lfo_wave_row(ui, "amp_lfo_wave", Pos2::new(left, top + 696.0), zerosize_ui::Type::SEGMENT, state, actions, LfoSrc::Tva);

    let lfo = lfo_snapshot(state, LfoSrc::Tva);
    let rate_at = Pos2::new(left + 600.0, top + 664.0);
    if let Some(v) = readout(ui, "amp_lfo_rate", rate_at, "RATE", i32::from(lfo.rate), (0, 127), i32::from(loaded.tva_lfo.rate), false) {
        let bytes = write_lfo(state, LfoSrc::Tva, LfoField::Rate, v);
        state.emit(actions, bytes);
    }
    let delay_at = Pos2::new(left + 712.0, top + 664.0);
    if let Some(v) = readout(ui, "amp_lfo_delay", delay_at, "DELAY", i32::from(lfo.delay), (0, 127), i32::from(loaded.tva_lfo.delay), false) {
        let bytes = write_lfo(state, LfoSrc::Tva, LfoField::Delay, v);
        state.emit(actions, bytes);
    }
    let depth_at = Pos2::new(left + 824.0, top + 664.0);
    if let Some(v) = readout(ui, "amp_lfo_depth", depth_at, "LVL DEPTH", i32::from(zs.tva_lvl_lfo), (-63, 63), i32::from(loaded.tva_lvl_lfo), true) {
        let bytes = lvl_lfo_write(state, v);
        state.emit(actions, bytes);
    }
    let sync = Rect::from_min_size(Pos2::new(right - 168.0, top + 664.0), Vec2::new(168.0, 36.0));
    if kit::toggle(ui, "amp_lfo_sync", sync, "KEY SYNC", lfo.key_sync) {
        let bytes = write_lfo(state, LfoSrc::Tva, LfoField::KeySync, i32::from(!lfo.key_sync));
        state.emit(actions, bytes);
    }
}

/// Store a zone send (`0x0D` MFX, `0x0E` chorus, `0x0F` reverb) in the active zone; returns its `DT1` bytes.
pub(super) fn zone_send_write(state: &mut NativeUiState, dd: u8, v: i32) -> Vec<u8> {
    let zs = &mut state.local.zones[usize::from(state.active_zone)];
    match dd {
        0x0D => zs.mfx_send = v as u8,
        0x0E => zs.cho_send = v as u8,
        _ => zs.rev_send = v as u8,
    }
    dt1_u7(addr_zone(state.active_zone, dd), v as u8)
}

/// TVA level of the active zone: local copy and `DT1` bytes.
pub(super) fn level_write(state: &mut NativeUiState, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    state.local.zones[usize::from(z)].tva_level = v as u8;
    dt1_u7(addr_zone(z, 0x07), v as u8)
}

/// TVA pan of the active zone: local copy and `DT1` bytes.
pub(super) fn pan_write(state: &mut NativeUiState, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    state.local.zones[usize::from(z)].tva_pan = v as u8;
    dt1_u7(addr_zone(z, 0x0A), v as u8)
}

/// TVA level LFO depth (signed, biased by 64) of the active zone: local copy and `DT1` bytes.
pub(super) fn lvl_lfo_write(state: &mut NativeUiState, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    state.local.zones[usize::from(z)].tva_lvl_lfo = v as i8;
    dt1_biased(addr_zone(z, 0x09), v, 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(a: u8, d: u8, s: u8, r: u8) -> EnvState {
        EnvState { attack: a, decay: d, sustain: s, release: r }
    }

    /// Normalised point where a node of the envelope sits for a given value, as `env_points` draws it.
    fn node_at(e: EnvState, node: usize) -> Pos2 {
        kit::env_points(e).1[node]
    }

    /// Dragging the attack node to where attack 64 sits sends the same bytes as the old attack
    /// fader or ADSR graph for attack 64.
    #[test]
    fn attack_node_drag_sends_the_same_sysex_as_the_old_envelope_control() {
        let mut st = NativeUiState::default();
        let start = env(10, 40, 90, 30);
        st.local.zones[0].tva_env = start;
        let p = Pos2::new(node_at(env(64, 0, 0, 0), 0).x, 1.0);
        let new = kit::env_drag(start, 0, p);
        assert_eq!(new.attack, 64);
        assert_eq!(write_env(&mut st, EnvSrc::Tva, EnvField::Attack, 64), dt1_nib2(addr_env(0, 0x9C), 64));
        assert_eq!(st.local.zones[0].tva_env.attack, 64);
    }

    /// Dragging the decay/sustain node sends decay at 0x9E and sustain at 0xA0, as the old knobs did.
    #[test]
    fn decay_sustain_node_drag_sends_the_same_sysex_as_the_old_envelope_control() {
        let start = env(20, 0, 127, 10);
        let target = env(20, 50, 77, 10);
        let p = node_at(target, 1);
        let new = kit::env_drag(start, 1, p);
        assert_eq!(new.decay, 50);
        assert_eq!(new.sustain, 77);
        let mut st = NativeUiState::default();
        assert_eq!(write_env(&mut st, EnvSrc::Tva, EnvField::Decay, 50), dt1_nib2(addr_env(0, 0x9E), 50));
        assert_eq!(write_env(&mut st, EnvSrc::Tva, EnvField::Sustain, 77), dt1_u7(addr_env(0, 0xA0), 77));
    }

    /// Dragging the release node sends release at 0xA1.
    #[test]
    fn release_node_drag_sends_the_same_sysex_as_the_old_envelope_control() {
        let start = env(20, 30, 100, 0);
        let target = env(20, 30, 100, 90);
        let new = kit::env_drag(start, 2, node_at(target, 2));
        assert_eq!(new.release, 90);
        let mut st = NativeUiState::default();
        assert_eq!(write_env(&mut st, EnvSrc::Tva, EnvField::Release, 90), dt1_nib2(addr_env(0, 0xA1), 90));
    }

    /// Cosm envelopes use the COSM offsets (0x68 / 0x82).
    #[test]
    fn cosm_envelope_writes_use_the_cosm_offsets() {
        let mut st = NativeUiState::default();
        assert_eq!(write_env(&mut st, EnvSrc::Cosm { cosm2: false }, EnvField::Attack, 5), dt1_nib2(addr_env(0, 0x68), 5));
        assert_eq!(write_env(&mut st, EnvSrc::Cosm { cosm2: true }, EnvField::Sustain, 9), dt1_u7(addr_env(0, 0x82 + 4), 9));
        assert_eq!(st.local.zones[0].cosm2.env.sustain, 9);
    }

    /// The LFO rate of the TVA sits at 0x21 and the key sync at 0x27.
    #[test]
    fn tva_lfo_writes_use_the_tva_lfo_offsets() {
        let mut st = NativeUiState::default();
        assert_eq!(write_lfo(&mut st, LfoSrc::Tva, LfoField::Rate, 42), dt1_nib2(addr_lfo(0, 0x21), 42));
        assert_eq!(write_lfo(&mut st, LfoSrc::Tva, LfoField::KeySync, 1), dt1_u7(addr_lfo(0, 0x27), 1));
        assert!(st.local.zones[0].tva_lfo.key_sync);
    }

    use crate::native_ui::typed::{self, harness::{click, enter, text, Screen}};
    use nih_plug_egui::egui::{Event, Modifiers, PointerButton};

    /// Top-left of the readout and of the wide numeral under test.
    const ORIGIN: Pos2 = Pos2::new(200.0, 200.0);

    /// The readout's drag target: its numeral's centre, 96 × 32 under its caption.
    fn readout_hit() -> Pos2 {
        Pos2::new(ORIGIN.x + 48.0, ORIGIN.y + 34.0)
    }

    /// The envelope-number readout for LVL DEPTH (`-63..=63`, signed) showing `value`.
    fn depth_readout(ui: &mut egui::Ui, value: i32) -> Option<i32> {
        readout(ui, "env_depth", ORIGIN, "LVL DEPTH", value, (-63, 63), 0, true)
    }

    /// The wide numeral of the drag tests, showing `value`.
    fn wide_numeral(ui: &mut egui::Ui, value: i32) -> Option<i32> {
        big_value(ui, "drag_open", ORIGIN, 160.0, "LEVEL", value, (0, 127), 0, ADSR_SIZE)
    }

    #[test]
    fn typing_an_envelope_number_sets_it() {
        let mut s = Screen::new();
        s.frame(vec![], Modifiers::NONE, |ui| depth_readout(ui, 0)); // lays the readout out
        s.frame(click(readout_hit(), Modifiers::NONE), Modifiers::NONE, |ui| depth_readout(ui, 0));
        let opened = s.frame(click(readout_hit(), Modifiers::NONE), Modifiers::NONE, |ui| depth_readout(ui, 0));
        assert_eq!(opened, None, "the double-click sends nothing");
        s.frame(vec![text("-12")], Modifiers::NONE, |ui| depth_readout(ui, 0));
        assert_eq!(s.frame(vec![enter()], Modifiers::NONE, |ui| depth_readout(ui, 0)), Some(-12));
    }

    #[test]
    fn alt_click_resets_an_envelope_number() {
        let mut s = Screen::new();
        let alt = Modifiers::ALT;
        s.frame(vec![], Modifiers::NONE, |ui| depth_readout(ui, 40)); // lays the readout out
        assert_eq!(s.frame(click(readout_hit(), alt), alt, |ui| depth_readout(ui, 40)), Some(0));
    }

    /// The field opens centred on the numeral: its centre is within a few points of the centre of the
    /// text as drawn (the same font, size and alignment), not on the control's hit area.
    #[test]
    fn the_open_field_is_centred_on_the_numeral() {
        let mut s = Screen::new();
        let numeral_centre = |s: &mut Screen, draw: &dyn Fn(&mut egui::Ui) -> Rect| s.frame(vec![], Modifiers::NONE, |ui| draw(ui).center());
        let readout_text = Pos2::new(ORIGIN.x, ORIGIN.y + 34.0);
        let want = numeral_centre(&mut s, &|ui| kit::numeral_rect(ui.painter(), readout_text, Align2::LEFT_CENTER, "-12", READOUT_SIZE));
        s.frame(vec![], Modifiers::NONE, |ui| depth_readout(ui, -12));
        s.frame(click(readout_hit(), Modifiers::NONE), Modifiers::NONE, |ui| depth_readout(ui, -12));
        s.frame(click(readout_hit(), Modifiers::NONE), Modifiers::NONE, |ui| depth_readout(ui, -12));
        let field = typed::field_rect(&s.ctx).expect("the field is open");
        assert!((field.center() - want).length() < 3.0, "field centre {:?}, numeral centre {want:?}", field.center());
    }

    #[test]
    fn the_open_field_is_centred_on_the_wide_numeral() {
        let mut s = Screen::new();
        s.frame(vec![], Modifiers::NONE, |ui| wide_numeral(ui, 64)); // lays the numeral out
        let want = s.frame(vec![], Modifiers::NONE, |ui| {
            kit::numeral_rect(ui.painter(), Pos2::new(ORIGIN.x, ORIGIN.y + NUMERAL_GAP + ADSR_SIZE * 0.55), Align2::LEFT_CENTER, "64", ADSR_SIZE).center()
        });
        let centre = Pos2::new(ORIGIN.x + 80.0, ORIGIN.y + NUMERAL_GAP + ADSR_SIZE * 0.55);
        s.frame(click(centre, Modifiers::NONE), Modifiers::NONE, |ui| wide_numeral(ui, 64));
        s.frame(click(centre, Modifiers::NONE), Modifiers::NONE, |ui| wide_numeral(ui, 64));
        let field = typed::field_rect(&s.ctx).expect("the field is open");
        assert!((field.center() - want).length() < 3.0, "field centre {:?}, numeral centre {want:?}", field.center());
    }

    /// Opens a numeral's field, then drags inside it: the drag selects text, sends nothing and leaves the
    /// field open.
    #[test]
    fn drag_inside_an_open_field_sends_nothing() {
        let mut s = Screen::new();
        s.frame(vec![], Modifiers::NONE, |ui| wide_numeral(ui, 64)); // lays the numeral out
        let centre = Pos2::new(ORIGIN.x + 80.0, ORIGIN.y + NUMERAL_GAP + ADSR_SIZE * 0.55);
        s.frame(click(centre, Modifiers::NONE), Modifiers::NONE, |ui| wide_numeral(ui, 64));
        assert_eq!(s.frame(click(centre, Modifiers::NONE), Modifiers::NONE, |ui| wide_numeral(ui, 64)), None, "the double-click opens the field");
        let centre = typed::field_rect(&s.ctx).expect("the field is open").center();
        let press = Event::PointerButton { pos: centre, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        let release = |pos| Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE };
        let mut sent = vec![s.frame(vec![Event::PointerMoved(centre), press], Modifiers::NONE, |ui| wide_numeral(ui, 64))];
        for dy in [-20.0, -40.0, -60.0] {
            let pos = Pos2::new(centre.x, centre.y + dy);
            sent.push(s.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE, |ui| wide_numeral(ui, 64)));
        }
        sent.push(s.frame(vec![release(Pos2::new(centre.x, centre.y - 60.0))], Modifiers::NONE, |ui| wide_numeral(ui, 64)));
        assert!(sent.iter().all(Option::is_none), "a drag sends nothing while the field is open: {sent:?}");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("64"), "the field stays open");
    }

    /// A drag of 60 points up through plain `drag_value` over 0..=127 moves the value 59 (60 of its 130
    /// points for the whole range), as it always has.
    #[test]
    fn plain_drag_value_keeps_its_130_point_range() {
        let mut s = Screen::new();
        let hit = Rect::from_min_size(ORIGIN, Vec2::new(160.0, 60.0));
        let drag = |ui: &mut egui::Ui| drag_value(ui, "drag_plain", hit, 0, 0, 127, 0).value;
        s.frame(vec![], Modifiers::NONE, drag); // lays the control out
        let centre = hit.center();
        let press = Event::PointerButton { pos: centre, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        let mut last = s.frame(vec![Event::PointerMoved(centre), press], Modifiers::NONE, drag);
        for step in 1..=6 {
            let pos = Pos2::new(centre.x, centre.y - 10.0 * step as f32);
            last = s.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE, drag);
        }
        assert_eq!(last, Some(59), "60 points up over 0..=127 is 59 at 130 points for the range");
    }

    /// `drag_value` sends nothing while its typed-value field is open. The field is opened in one frame,
    /// then the drag runs through `drag_value` alone, so the field (drawn over the control) does not
    /// take it.
    #[test]
    fn drag_value_sends_nothing_while_its_field_is_open() {
        let mut s = Screen::new();
        let hit = Rect::from_min_size(ORIGIN, Vec2::new(160.0, 60.0));
        let read = |t: &str| typed::read(t, 0, 127, &|v| v.to_string());
        s.frame(vec![], Modifiers::NONE, |ui| {
            let key = drag_key(ui, "drag_open");
            typed::entry(ui, key, Some("64".to_owned()), hit, &read)
        });
        let centre = hit.center();
        let drag = |ui: &mut egui::Ui| drag_value(ui, "drag_open", hit, 64, 0, 127, 0).value;
        s.frame(vec![], Modifiers::NONE, drag); // lays the control out
        let press = Event::PointerButton { pos: centre, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        let mut sent = vec![s.frame(vec![Event::PointerMoved(centre), press], Modifiers::NONE, drag)];
        for dy in [-20.0, -40.0, -60.0] {
            sent.push(s.frame(vec![Event::PointerMoved(Pos2::new(centre.x, centre.y + dy))], Modifiers::NONE, drag));
        }
        assert!(sent.iter().all(Option::is_none), "drag_value sends nothing while its field is open: {sent:?}");
    }
}
