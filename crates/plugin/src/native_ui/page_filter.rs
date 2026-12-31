//! FILTER page: COSM 1 or COSM 2 with its type name big. Filter types (TVF, dynamic TVF, TB filter,
//! dual filter) show a frequency-response curve that is dragged directly: left/right sets the
//! cutoff, up/down the resonance. Other types show their two main parameters as large rings. The
//! remaining parameters are small rings, the COSM envelope a small line graph, the LFO its wave and
//! rate.
//!
//! Parameter addresses, ranges and `SysEx` are those of the old COSM knobs (`0x02 + 4 × index` for
//! the parameter, `0x00` switch, `0x01` type; envelopes and LFOs as in [`super::page_amp`]).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "frequency response and drag maths on bounded parameter ranges and small screen coordinates"
)]

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Shape, Stroke, Vec2};
use vxt_engine::synth_state::{COSM_TYPES, CosmState, SynthCatalog, TVF_MODES, addr_cosm, dt1_nib4_biased, dt1_u7};

use super::kit::{self, RingSize, RingSpec};
use super::page_amp::{self, EnvSrc, LfoField, LfoSrc};
use super::theme;
use super::{CosmSel, NativeAction, NativeUiState, typed};

/// Filter-type layout: which parameters form the curve and whether the mode is a named segment.
struct FilterMap {
    cutoff: usize,
    reso: usize,
    /// Parameter that selects the response shape (`0` LP, `1` BP, `2` HP, `3` notch, `4`/`5` steep LP).
    mode: Option<usize>,
    /// The mode is shown as a segment of the TVF mode names.
    named_modes: bool,
}

fn filter_map(cosm_type: u8) -> Option<FilterMap> {
    match cosm_type {
        10 | 11 => Some(FilterMap { cutoff: 4, reso: 1, mode: Some(0), named_modes: true }),
        16 => Some(FilterMap { cutoff: 0, reso: 1, mode: None, named_modes: false }),
        9 => Some(FilterMap { cutoff: 1, reso: 2, mode: Some(0), named_modes: false }),
        _ => None,
    }
}

/// Default resonance of the TB filter (COSM type 16), shared by the FILTER page and the HOME page's
/// encoder assignments so both show the same value.
pub(crate) const TB_RESONANCE_DEFAULT: i32 = 20;

/// Favourite COSM types of the type bar: label and COSM type index.
const FAVOURITES: [(&str, u8); 7] = [("TVF", 10), ("DUAL", 9), ("TB", 16), ("OD/DS", 1), ("SBF", 6), ("COMP", 12), ("LO-FI", 15)];

/// `(parameter index, label, min, max, default)` of each COSM parameter, per type (as the old
/// COSM page laid them out).
pub(super) fn cosm_param_specs(cosm_type: u8) -> [(usize, &'static str, i32, i32, i32); 8] {
    match cosm_type {
        // TVF (10) / Dynamic TVF (11)
        10 | 11 => [
            (0, "MODE", 0, 5, 0),
            (4, "CUTOFF", 0, 127, 64),
            (1, "RESONANCE", 0, 127, 0),
            (5, "KEY FOLLOW", -100, 100, 0),
            (7, "ENV DEPTH", -63, 63, 0),
            (6, "LFO DEPTH", -63, 63, 0),
            (2, "RESO LFO", -63, 63, 0),
            (3, "RESO ENV", -63, 63, 0),
        ],
        // TB Filter (16)
        16 => [
            (0, "CUTOFF", 0, 127, 64),
            (1, "RESONANCE", 0, 127, TB_RESONANCE_DEFAULT),
            (2, "ENV MOD", -63, 63, 0),
            (3, "DECAY", 0, 127, 40),
            (4, "ACCENT", 0, 127, 0),
            (5, "KEY FOLLOW", -100, 100, 0),
            (6, "LFO DEPTH", -63, 63, 0),
            (7, "LEVEL", 0, 127, 127),
        ],
        // Dual Filter (9)
        9 => [
            (0, "FLT1 MODE", 0, 5, 0),
            (1, "FLT1 CUT", 0, 127, 64),
            (2, "FLT1 RESO", 0, 127, 0),
            (3, "FLT1 ENV", -63, 63, 0),
            (4, "FLT2 MODE", 0, 5, 0),
            (5, "FLT2 CUT", 0, 127, 64),
            (6, "FLT2 RESO", 0, 127, 0),
            (7, "BALANCE", -63, 63, 0),
        ],
        // Overdrive / Distortion (1)
        1 => [
            (0, "DRIVE", 0, 127, 40),
            (1, "TONE", 0, 127, 64),
            (2, "AMP TYPE", 0, 3, 0),
            (3, "LEVEL", 0, 127, 100),
            (4, "PARAM 5", 0, 127, 0),
            (5, "PARAM 6", 0, 127, 0),
            (6, "PARAM 7", 0, 127, 0),
            (7, "PARAM 8", 0, 127, 0),
        ],
        // Compressor (12) / Limiter (13)
        12 | 13 => [
            (0, "ATTACK", 0, 127, 20),
            (1, "SUSTAIN", 0, 127, 64),
            (2, "POST GAIN", 0, 127, 64),
            (3, "LEVEL", 0, 127, 127),
            (4, "PARAM 5", 0, 127, 0),
            (5, "PARAM 6", 0, 127, 0),
            (6, "PARAM 7", 0, 127, 0),
            (7, "PARAM 8", 0, 127, 0),
        ],
        // Generic 8-param bank for all other COSM models
        _ => [
            (0, "PARAM 1", 0, 127, 64),
            (1, "PARAM 2", 0, 127, 64),
            (2, "PARAM 3", 0, 127, 64),
            (3, "PARAM 4", 0, 127, 64),
            (4, "PARAM 5", 0, 127, 64),
            (5, "PARAM 6", 0, 127, 64),
            (6, "PARAM 7", 0, 127, 64),
            (7, "PARAM 8", 0, 127, 64),
        ],
    }
}

fn cosm_of(state: &NativeUiState, cosm2: bool) -> CosmState {
    let zs = &state.local.zones[usize::from(state.active_zone)];
    if cosm2 { zs.cosm2 } else { zs.cosm1 }
}

/// The Alt-click default of COSM parameter `pidx`: the loaded patch's value while the COSM still has
/// its loaded type, else `spec_default`, the current type's own default (the loaded value belongs to
/// another type's parameter then).
pub(crate) fn cosm_default(loaded: &CosmState, cosm: &CosmState, pidx: usize, spec_default: i32) -> i32 {
    if loaded.cosm_type == cosm.cosm_type { i32::from(loaded.params[pidx]) } else { spec_default }
}

/// The COSM of the active zone as the loaded patch had it: the Alt-click defaults of its controls.
fn loaded_cosm(state: &NativeUiState, cosm2: bool) -> CosmState {
    let zs = &state.stored().zones[usize::from(state.active_zone)];
    if cosm2 { zs.cosm2 } else { zs.cosm1 }
}

fn cosm_mut(state: &mut NativeUiState, cosm2: bool) -> &mut CosmState {
    let zs = &mut state.local.zones[usize::from(state.active_zone)];
    if cosm2 { &mut zs.cosm2 } else { &mut zs.cosm1 }
}

/// Filter cutoff of the selected COSM, 0..1, for the 3D background's cutoff slice: the cutoff
/// parameter over 127. A COSM whose type has no cutoff gives 0.64, the background's default.
pub(crate) fn bg_cutoff(state: &NativeUiState) -> f32 {
    const NO_CUTOFF: f32 = 0.64;
    let cosm = cosm_of(state, state.cosm_sel == CosmSel::Two);
    filter_map(cosm.cosm_type).map_or(NO_CUTOFF, |map| {
        f32::from(cosm.params[map.cutoff].clamp(0, 127)) / 127.0
    })
}

/// Write one COSM parameter (`0x02 + 4 × index`) and return its `SysEx` bytes.
pub(super) fn write_cosm_param(state: &mut NativeUiState, cosm2: bool, pidx: usize, v: i32) -> Vec<u8> {
    let z = state.active_zone;
    cosm_mut(state, cosm2).params[pidx] = v as i16;
    dt1_nib4_biased(addr_cosm(z, cosm2, 0x02 + (pidx as u8) * 4), v)
}

/// Write a COSM type (`0x01`) and return its `SysEx` bytes.
pub(super) fn write_cosm_type(state: &mut NativeUiState, cosm2: bool, t: u8) -> Vec<u8> {
    let z = state.active_zone;
    cosm_mut(state, cosm2).cosm_type = t;
    dt1_u7(addr_cosm(z, cosm2, 0x01), t)
}

/// Write the COSM switch (`0x00`) and return its `SysEx` bytes.
pub(super) fn write_cosm_sw(state: &mut NativeUiState, cosm2: bool, on: bool) -> Vec<u8> {
    let z = state.active_zone;
    cosm_mut(state, cosm2).sw = on;
    dt1_u7(addr_cosm(z, cosm2, 0x00), u8::from(on))
}

/// Gain in amplitude of a second-order response at `x` (0..1 on the log frequency axis) for a
/// cutoff at `xc` and quality `q`. Shapes: 0 LP, 1 BP, 2 HP, 3 notch, 4 and 5 steeper LP.
fn response(x: f32, xc: f32, q: f32, mode: usize) -> f32 {
    let w = 10f32.powf(3.0 * (x - xc));
    let w2 = w * w;
    let den = ((1.0 - w2).powi(2) + (w / q).powi(2)).sqrt().max(1e-6);
    match mode {
        1 => (w / q) / den,
        2 => w2 / den,
        3 => (1.0 - w2).abs() / den,
        4 => (1.0 / den).powi(2),
        5 => (1.0 / den).powi(3),
        _ => 1.0 / den,
    }
}

/// Normalised height (0 bottom, 1 top) of a response amplitude, over -30 dB..+18 dB.
fn height_of(amp: f32) -> f32 {
    let db = 20.0 * amp.max(1e-4).log10();
    ((db + 30.0) / 48.0).clamp(0.0, 1.0)
}

/// Quality from the resonance value (0..=127): 0.6 (flat) to 8 (strong peak).
fn quality(reso: i32) -> f32 {
    let r = (reso.clamp(0, 127) as f32) / 127.0;
    0.6 + 7.4 * r * r
}

/// Cutoff and resonance (both `0..=127`) for a pointer at `p` over the plot: horizontal is the
/// cutoff, vertical the resonance. Pure, so the drag mapping can be tested.
fn curve_values(plot: Rect, p: Pos2) -> (i32, i32) {
    let cut = ((p.x - plot.left()) / plot.width()).clamp(0.0, 1.0) * 127.0;
    let reso = ((plot.bottom() - p.y) / plot.height()).clamp(0.0, 1.0) * 127.0;
    (cut.round() as i32, reso.round() as i32)
}

/// Frequency-response curve over `plot` and the cutoff marker. Returns the drag result as
/// `(cutoff, resonance)` values when the pointer moved them.
fn response_curve(
    ui: &mut egui::Ui,
    hero: Rect,
    plot: Rect,
    cosm: &CosmState,
    map: &FilterMap,
) -> Option<(i32, i32)> {
    let resp = ui.interact(hero, ui.scope_id().with("filter_curve"), Sense::click_and_drag());
    let mut changed = None;
    if resp.dragged()
        && let Some(p) = ui.input(|i| i.pointer.interact_pos())
    {
        changed = Some(curve_values(plot, p));
    }

    let cut_now = i32::from(cosm.params[map.cutoff]);
    let reso_now = i32::from(cosm.params[map.reso]);
    let mode = map.mode.map_or(0, |m| usize::from(cosm.params[m].clamp(0, 5) as u8));
    let (xc, q) = (cut_now.clamp(0, 127) as f32 / 127.0, quality(reso_now));

    let n = 96;
    let line: Vec<Pos2> = (0..=n)
        .map(|i| {
            let x = i as f32 / n as f32;
            let y = height_of(response(x, xc, q, mode));
            Pos2::new(plot.left() + x * plot.width(), plot.bottom() - y * plot.height())
        })
        .collect();

    let painter = ui.painter();
    for i in 1..8 {
        for j in 1..4 {
            let p = Pos2::new(plot.left() + plot.width() * (i as f32 / 8.0), plot.top() + plot.height() * (j as f32 / 4.0));
            painter.circle_filled(p, 0.6, theme::GRID);
        }
    }
    let ink = if cosm.sw { theme::INK } else { theme::INK_MUTED };
    painter.add(Shape::line(line, Stroke::new(1.5_f32, ink)));

    let marker = Pos2::new(
        plot.left() + xc * plot.width(),
        plot.bottom() - height_of(response(xc, xc, q, mode)) * plot.height(),
    );
    let dragging = resp.dragged();
    painter.circle_filled(marker, if dragging { 3.2 } else { 2.4 }, if dragging { theme::ACCENT } else { theme::INK });

    changed
}

/// Draw the FILTER page inside `rect` (1200 × 780 content area, below the page top padding).
///
/// Rhythm, relative to the top: the selector row (0–48) with the COSM switch, the type name (96), the
/// favourites (136), the readouts (172), the hero (190–350), the small rings (368–480), then the COSM
/// envelope and LFO band (520–660).
#[allow(clippy::too_many_lines, reason = "one screen: header, curve or rings, envelope and LFO laid out in order")]
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, _catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let (row, _body) = super::selector_row(rect);
    let order = [CosmSel::One, CosmSel::Two];
    let idx = usize::from(state.cosm_sel == CosmSel::Two);
    if let Some(i) = kit::segment(ui, "cosm_sel", Pos2::new(row.left(), row.center().y), &["1", "2"], idx, zerosize_ui::Type::SEGMENT) {
        state.cosm_sel = order[i];
    }
    let cosm2 = state.cosm_sel == CosmSel::Two;
    let cosm = cosm_of(state, cosm2);
    let left = rect.left();
    let right = rect.right();
    let top = rect.top();

    // Switch, top right of the selector row
    let sw = Rect::from_min_size(Pos2::new(right - 160.0, row.top() + 6.0), Vec2::new(160.0, 36.0));
    if kit::toggle(ui, "filter_sw", sw, if cosm.sw { "COSM ON" } else { "COSM OFF" }, cosm.sw) {
        let on = !cosm.sw;
        let bytes = write_cosm_sw(state, cosm2, on);
        state.emit(actions, bytes);
    }

    // Type name big, with prev/next chevrons on the right edge
    let type_idx = usize::from(cosm.cosm_type).min(COSM_TYPES.len() - 1);
    let count = COSM_TYPES.len();
    let name_y = top + 96.0;
    let cname = COSM_TYPES[type_idx];
    let painter = ui.painter().clone();
    let (shown, style) = page_amp::name_fit(&painter, cname, right - left - 200.0);
    let name_at = page_amp::text_box(&painter, Pos2::new(left, name_y), Align2::LEFT_CENTER, &shown, style);
    // The type name types in by double-click, like the chorus and reverb names; Enter sets the type.
    let name_resp = ui.interact(name_at, ui.scope_id().with(("filter_name", cosm2)), Sense::click());
    let type_label = |v: i32| COSM_TYPES.get(v as usize).copied().unwrap_or("").to_owned();
    let read_type = |t: &str| typed::read(t, 0, count as i32 - 1, &type_label);
    let type_entry = typed::name_entry(ui, &name_resp, name_at, cname, &read_type, false);
    if let Some(v) = type_entry.value {
        let bytes = write_cosm_type(state, cosm2, v as u8);
        state.emit(actions, bytes);
    }
    if !type_entry.editing {
        zerosize_ui::paint_tracked(&painter, Pos2::new(left, name_y), Align2::LEFT_CENTER, &shown, style, theme::INK);
    }
    for (id, dir, c_x, next) in [
        ("filter_prev", -1i8, right - 64.0, if type_idx == 0 { count - 1 } else { type_idx - 1 }),
        ("filter_next", 1i8, right - 24.0, (type_idx + 1) % count),
    ] {
        let hit = Rect::from_center_size(Pos2::new(c_x, name_y), Vec2::new(28.0, 40.0));
        let resp = ui.interact(hit, ui.scope_id().with(id), Sense::click());
        let col = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        kit::draw_chevron(ui.painter(), hit.center(), dir, col);
        if resp.clicked() {
            let bytes = write_cosm_type(state, cosm2, next as u8);
            state.emit(actions, bytes);
        }
    }

    // Favourite types as a segment under the name
    let fav_names: Vec<&str> = FAVOURITES.iter().map(|f| f.0).collect();
    let selected = FAVOURITES.iter().position(|f| f.1 == cosm.cosm_type).unwrap_or(usize::MAX);
    if let Some(i) = kit::segment(ui, "filter_fav", Pos2::new(left, top + 136.0), &fav_names, selected, zerosize_ui::Type::SEGMENT) {
        let bytes = write_cosm_type(state, cosm2, FAVOURITES[i].1);
        state.emit(actions, bytes);
    }

    // Hero: the response curve for filter types, two large rings otherwise
    let specs = cosm_param_specs(cosm.cosm_type);
    let loaded = loaded_cosm(state, cosm2);
    let map = filter_map(cosm.cosm_type);
    let mut hidden: Vec<usize> = Vec::new();
    if let Some(m) = &map {
        let hero = Rect::from_min_max(Pos2::new(left, top + 190.0), Pos2::new(right, top + 350.0));
        let plot = Rect::from_min_max(Pos2::new(left, top + 200.0), Pos2::new(right, top + 350.0));
        if let Some((cut, reso)) = response_curve(ui, hero, plot, &cosm, m) {
            for (pidx, v, cur) in [(m.cutoff, cut, cosm.params[m.cutoff]), (m.reso, reso, cosm.params[m.reso])] {
                if i32::from(cur) != v {
                    let bytes = write_cosm_param(state, cosm2, pidx, v);
                    state.emit(actions, bytes);
                }
            }
        }
        let cut = i32::from(cosm.params[m.cutoff]);
        let reso = i32::from(cosm.params[m.reso]);
        // `CUTOFF n    RESO n`: each number types in by double-click; Alt-click returns it to the loaded value.
        let line_y = top + 172.0;
        let painter = ui.painter().clone();
        let mut x = left;
        for (label, pidx, value) in [("CUTOFF", m.cutoff, cut), ("RESO", m.reso, reso)] {
            let label_at = page_amp::caption(&painter, Pos2::new(x, line_y), Align2::LEFT_CENTER, label, theme::INK_SEC);
            x = label_at.right() + 14.0;
            let shown = value.to_string();
            let at = page_amp::text_box(&painter, Pos2::new(x, line_y), Align2::LEFT_CENTER, &shown, zerosize_ui::Type::READOUT);
            let spec_default = specs.iter().find(|spec| spec.0 == pidx).map_or(0, |spec| spec.4);
            let default = cosm_default(&loaded, &cosm, pidx, spec_default);
            let num_resp = ui.interact(at, ui.scope_id().with(("filter_num", cosm2, pidx)), Sense::click());
            let read = |t: &str| typed::read(t, 0, 127, &|v: i32| v.to_string());
            let entry = typed::name_entry(ui, &num_resp, at, &shown, &read, false);
            let next = if let Some(v) = entry.value {
                Some(v)
            } else if typed::alt_clicked(ui, &num_resp) {
                Some(default)
            } else {
                None
            };
            if let Some(v) = next.filter(|&v| v != value) {
                let bytes = write_cosm_param(state, cosm2, pidx, v);
                state.emit(actions, bytes);
            }
            if !entry.editing {
                zerosize_ui::paint_tracked(&painter, Pos2::new(x, line_y), Align2::LEFT_CENTER, &shown, zerosize_ui::Type::READOUT, theme::INK_SEC);
            }
            x = at.right() + 48.0;
        }
        hidden.push(m.cutoff);
        hidden.push(m.reso);
        if m.named_modes {
            let seg_w = kit::segment_width(ui.painter(), TVF_MODES, zerosize_ui::Type::SEGMENT);
            let mode_pidx = m.mode.unwrap_or(0);
            let mode = usize::from(cosm.params[mode_pidx].clamp(0, 5) as u8);
            if let Some(i) = kit::segment(ui, "filter_mode", Pos2::new(right - seg_w, line_y), TVF_MODES, mode, zerosize_ui::Type::SEGMENT) {
                let bytes = write_cosm_param(state, cosm2, mode_pidx, i as i32);
                state.emit(actions, bytes);
            }
            hidden.push(mode_pidx);
        }
    } else {
        // Two main parameters as large rings, centred in the hero
        let ring_w = 200.0;
        let first = left + (rect.width() - 2.0 * ring_w) * 0.5;
        for (i, &(pidx, label, min, max, spec_default)) in specs.iter().take(2).enumerate() {
            let slot = Rect::from_min_size(Pos2::new(first + ring_w * i as f32, top + 196.0), Vec2::new(ring_w, RingSize::Large.slot_height()));
            let default = cosm_default(&loaded, &cosm, pidx, spec_default);
            let spec = RingSpec { label, value: i32::from(cosm.params[pidx]), min, max, default, signed: min < 0, entry_at: None };
            if let Some(v) = kit::value_ring(ui, &format!("filter_hero{i}"), slot, RingSize::Large, &spec) {
                let bytes = write_cosm_param(state, cosm2, pidx, v);
                state.emit(actions, bytes);
            }
        }
        hidden.push(specs[0].0);
        hidden.push(specs[1].0);
    }

    // Remaining parameters as small rings, six to a row
    let others: Vec<(usize, &str, i32, i32, i32)> = specs
        .iter()
        .copied()
        .filter(|s| !hidden.contains(&s.0))
        .collect();
    let slot_w = rect.width() / 6.0;
    let ring_top = top + 368.0;
    for (i, &(pidx, label, min, max, spec_default)) in others.iter().enumerate() {
        let slot = Rect::from_min_size(Pos2::new(left + slot_w * i as f32, ring_top), Vec2::new(slot_w, RingSize::Small.slot_height()));
        let default = cosm_default(&loaded, &cosm, pidx, spec_default);
        let spec = RingSpec { label, value: i32::from(cosm.params[pidx]), min, max, default, signed: min < 0, entry_at: None };
        if let Some(v) = kit::value_ring(ui, &format!("filter_p{pidx}_{cosm2}"), slot, RingSize::Small, &spec) {
            let bytes = write_cosm_param(state, cosm2, pidx, v);
            state.emit(actions, bytes);
        }
    }

    // Bottom: COSM envelope graph on the left, LFO wave and rate on the right
    let _ = page_amp::caption(ui.painter(), Pos2::new(left, top + 520.0), Align2::LEFT_CENTER, "COSM ENVELOPE", theme::INK_SEC);
    let env_well = Rect::from_min_max(Pos2::new(left, top + 540.0), Pos2::new(left + 600.0, top + 660.0));
    page_amp::env_well(ui, if cosm2 { "filter_env2" } else { "filter_env1" }, env_well, state, actions, EnvSrc::Cosm { cosm2 });

    let lfo_x = left + 640.0;
    let lfo_src = LfoSrc::Cosm { cosm2 };
    let _ = page_amp::caption(ui.painter(), Pos2::new(lfo_x, top + 520.0), Align2::LEFT_CENTER, "COSM LFO", theme::INK_SEC);
    page_amp::lfo_wave_row(ui, if cosm2 { "filter_lfo_w2" } else { "filter_lfo_w1" }, Pos2::new(lfo_x, top + 552.0), zerosize_ui::Type::SEGMENT, state, actions, lfo_src);
    let lfo = page_amp::lfo_snapshot(state, lfo_src);
    if let Some(v) = page_amp::readout(
        ui,
        if cosm2 { "filter_lfo_rate2" } else { "filter_lfo_rate1" },
        Pos2::new(lfo_x, top + 592.0),
        "RATE",
        i32::from(lfo.rate),
        (0, 127),
        i32::from(loaded.lfo.rate),
        false,
    ) {
        let bytes = page_amp::write_lfo(state, lfo_src, LfoField::Rate, v);
        state.emit(actions, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::synth_state::{addr_cosm, dt1_nib4_biased};

    fn plot() -> Rect {
        Rect::from_min_max(Pos2::new(24.0, 168.0), Pos2::new(616.0, 272.0))
    }

    /// A drag to the point where cutoff 100 and resonance 30 sit gives those values, and sends the
    /// same bytes as the old COSM knobs (`0x02 + 4 × index`, nibble-encoded) for them.
    #[test]
    fn curve_drag_sends_the_same_sysex_as_the_old_knobs() {
        let pl = plot();
        let p = Pos2::new(pl.left() + pl.width() * 100.0 / 127.0, pl.bottom() - pl.height() * 30.0 / 127.0);
        let (cut, reso) = curve_values(pl, p);
        assert_eq!((cut, reso), (100, 30));

        let mut st = NativeUiState::default();
        let bytes_cut = write_cosm_param(&mut st, false, 4, cut);
        let bytes_reso = write_cosm_param(&mut st, false, 1, reso);
        assert_eq!(bytes_cut, dt1_nib4_biased(addr_cosm(0, false, 0x02 + 4 * 4), 100));
        assert_eq!(bytes_reso, dt1_nib4_biased(addr_cosm(0, false, 0x02 + 4), 30));
        assert_eq!(st.local.zones[0].cosm1.params[4], 100);
        assert_eq!(st.local.zones[0].cosm1.params[1], 30);
    }

    /// The curve clamps to the plot: a pointer beyond the corners gives the extreme values.
    #[test]
    fn curve_values_clamp_to_the_plot() {
        let pl = plot();
        assert_eq!(curve_values(pl, Pos2::new(-500.0, 1000.0)), (0, 0));
        assert_eq!(curve_values(pl, Pos2::new(5000.0, -1000.0)), (127, 127));
    }

    /// Filter-type layouts point at the parameters the old COSM page called cutoff and resonance.
    #[test]
    fn filter_maps_match_the_old_cutoff_and_resonance_params() {
        let tvf = filter_map(10).expect("TVF is a filter");
        assert_eq!((tvf.cutoff, tvf.reso), (4, 1));
        let tb = filter_map(16).expect("TB filter is a filter");
        assert_eq!((tb.cutoff, tb.reso), (0, 1));
        assert!(filter_map(1).is_none(), "overdrive is not a filter");
    }

    /// The background's cutoff is the selected COSM's cutoff over 127, and 0.64 for a COSM without one.
    /// The Alt-click default of a COSM parameter is the loaded value only while the COSM has the loaded
    /// type; after a type change it is the new type's own default.
    #[test]
    fn a_cosm_parameter_defaults_to_its_own_types_default_after_a_type_change() {
        let loaded = CosmState { cosm_type: 10, params: [77; 16], ..CosmState::default() };
        let same = CosmState { cosm_type: 10, ..CosmState::default() };
        let other = CosmState { cosm_type: 1, ..CosmState::default() };
        assert_eq!(cosm_default(&loaded, &same, 0, 40), 77);
        assert_eq!(cosm_default(&loaded, &other, 0, 40), 40);
    }

    #[test]
    fn bg_cutoff_follows_the_selected_cosm() {
        let mut st = NativeUiState::default();
        st.local.zones[0].cosm1.cosm_type = 10;
        st.local.zones[0].cosm1.params[4] = 127;
        st.local.zones[0].cosm2.cosm_type = 1;
        assert!((bg_cutoff(&st) - 1.0).abs() < 1e-6, "cosm 1 cutoff");
        st.cosm_sel = CosmSel::Two;
        assert!((bg_cutoff(&st) - 0.64).abs() < 1e-6, "no cutoff");
        st.cosm_sel = CosmSel::One;
        st.local.zones[0].cosm1.params[4] = 0;
        assert!(bg_cutoff(&st).abs() < 1e-6, "cutoff 0");
    }

    /// Resonance raises the low-pass peak: quality 8 at the cutoff is much larger than quality 0.6.
    #[test]
    fn resonance_raises_the_low_pass_peak() {
        let flat = response(0.5, 0.5, quality(0), 0);
        let peaky = response(0.5, 0.5, quality(127), 0);
        assert!(peaky > flat * 4.0);
        assert!(height_of(peaky) > height_of(flat));
    }
}
