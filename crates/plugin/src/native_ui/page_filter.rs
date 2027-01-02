//! FILTER page: COSM 1 or COSM 2 with its type name big, whose click opens the type list. Filter types
//! (TVF, dynamic TVF, TB filter, dual filter) show their cutoff and resonance as two large rings at the
//! left, beside a frequency-response curve that is dragged directly: left/right sets the cutoff, up/down
//! the resonance. Other types show their two main parameters as large rings. The remaining parameters
//! are small rings, the COSM envelope a small line graph, the LFO its wave, rate, delay and key sync.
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

use egui::{Align2, Pos2, Rect, Sense, Shape, Stroke, Vec2};
use vxt_engine::synth_state::{COSM_TYPES, CosmState, SynthCatalog, TVF_MODES, addr_cosm, dt1_nib4_biased, dt1_u7, sysex_dt1};

use super::kit::{self, RingSize, RingSpec};
use super::page_amp::{self, EnvSrc, LfoField, LfoSrc};
use super::theme;
use super::{ActivePicker, CosmSel, NativeAction, NativeUiState, typed};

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
        10 => Some(FilterMap { cutoff: 4, reso: 1, mode: Some(0), named_modes: true }),
        11 => Some(FilterMap { cutoff: 5, reso: 1, mode: Some(0), named_modes: true }),
        16 => Some(FilterMap { cutoff: 0, reso: 4, mode: None, named_modes: false }),
        9 => Some(FilterMap { cutoff: 1, reso: 3, mode: None, named_modes: false }),
        _ => None,
    }
}

/// Default resonance of the TB filter (COSM type 16), shared by the FILTER page and the HOME page's
/// encoder assignments so both show the same value.
pub(crate) const TB_RESONANCE_DEFAULT: i32 = 20;

/// Favourite COSM types of the type bar: label and COSM type index.
const FAVOURITES: [(&str, u8); 7] = [("TVF", 10), ("DUAL", 9), ("TB", 16), ("OD/DS", 1), ("SBF", 6), ("COMP", 12), ("LO-FI", 15)];

/// One COSM parameter: its index, label, lowest and highest value, and the value a newly picked type
/// starts from.
pub(super) type CosmSpec = (usize, &'static str, i32, i32, i32);

/// The COSM parameters the page shows for a type, at most eight, the two main ones of a type without a
/// response curve first. The indices and the values that silence a type (a level or a width of 0) are
/// measured on the V-Synth OS; a slot whose meaning is not established is called `PARAM n`.
pub(super) fn cosm_param_specs(cosm_type: u8) -> &'static [CosmSpec] {
    match cosm_type {
        // Overdrive / Distortion
        1 => &[
            (2, "DRIVE", 0, 127, 64),
            (5, "TONE", 0, 127, 100),
            (0, "DRIVE TYPE", 0, 1, 0),
            (3, "DRIVE LFO", -63, 63, 0),
            (4, "DRIVE ENV", -63, 63, 0),
            (8, "TONE ENV", -63, 63, 0),
            (1, "LEVEL", 0, 127, 127),
        ],
        // Wave Shape
        2 => &[
            (2, "DRIVE", 0, 127, 64),
            (5, "TONE", 0, 127, 100),
            (0, "SHAPE TYPE", 0, 5, 0),
            (3, "DRIVE LFO", -63, 63, 0),
            (4, "DRIVE ENV", -63, 63, 0),
            (8, "TONE ENV", -63, 63, 0),
            (1, "LEVEL", 0, 127, 127),
        ],
        // Amp Simulator
        3 => &[
            (5, "GAIN", 0, 127, 64),
            (1, "BASS", 0, 127, 64),
            (2, "MIDDLE", 0, 127, 64),
            (3, "TREBLE", 0, 127, 64),
            (0, "AMP TYPE", 0, 2, 0),
            (4, "LEVEL", 0, 127, 127),
        ],
        // Speaker Simulator
        4 => &[(0, "SPEAKER TYPE", 0, 11, 0)],
        // Resonator
        5 => &[
            (1, "SIZE", 0, 127, 64),
            (5, "BALANCE", 0, 100, 50),
            (0, "FILTER TYPE", 0, 2, 0),
            (3, "SIZE LFO", -63, 63, 0),
            (4, "SIZE ENV", -63, 63, 0),
        ],
        // 1st SideBandFilter
        6 => &[
            (9, "WIDTH", 0, 127, 64),
            (1, "LPF", 0, 127, 127),
            (0, "HPF", 0, 127, 0),
            (2, "LPF KEY", -20, 20, 0),
            (4, "OCTAVE", 0, 2, 1),
            (3, "PARAM 4", -63, 63, 0),
            (5, "PARAM 6", -63, 63, 0),
        ],
        // 2nd SideBandFilter
        7 => &[
            (8, "WIDTH", 0, 127, 64),
            (1, "LPF", 0, 127, 127),
            (0, "Q", 0, 127, 64),
            (2, "LPF KEY", -20, 20, 0),
            (3, "OCTAVE", 0, 2, 1),
            (4, "PARAM 5", -63, 63, 0),
            (5, "PARAM 6", -63, 63, 0),
        ],
        // Comb Filter
        8 => &[
            (4, "TONE", 0, 127, 0),
            (0, "OCTAVE", 0, 4, 3),
            (1, "PARAM 2", 0, 127, 0),
            (2, "PARAM 3", -63, 63, 0),
            (5, "PARAM 6", -63, 63, 0),
            (6, "PARAM 7", -63, 63, 0),
            (7, "PARAM 8", -63, 63, 0),
        ],
        // Dual Filter
        9 => &[
            (0, "FILTER TYPE", 0, 2, 0),
            (1, "FLT1 CUT", 0, 127, 80),
            (3, "FLT1 RESO", 0, 127, 0),
            (4, "FLT1 LFO", -63, 63, 0),
            (5, "FLT1 ENV", -63, 63, 0),
            (6, "FLT2 CUT", 0, 127, 100),
            (8, "FLT2 RESO", 0, 127, 0),
            (10, "FLT2 ENV", -63, 63, 0),
        ],
        // TVF
        10 => &[
            (0, "MODE", 0, 5, 0),
            (4, "CUTOFF", 0, 127, 64),
            (1, "RESONANCE", 0, 127, 0),
            (5, "KEY FOLLOW", -20, 20, 0),
            (7, "ENV DEPTH", -63, 63, 0),
            (6, "LFO DEPTH", -63, 63, 0),
            (2, "RESO LFO", -63, 63, 0),
            (3, "RESO ENV", -63, 63, 0),
        ],
        // Dynamic TVF
        11 => &[
            (0, "MODE", 0, 5, 0),
            (5, "CUTOFF", 0, 127, 64),
            (1, "RESONANCE", 0, 127, 0),
            (6, "KEY FOLLOW", -20, 20, 0),
            (9, "ENV DEPTH", -63, 63, 0),
            (8, "DYN ENV", -63, 63, 0),
            (7, "LFO DEPTH", -63, 63, 0),
            (4, "RESO ENV", -63, 63, 0),
        ],
        // Compressor
        12 => &[(0, "ATTACK", 0, 127, 64), (1, "SUSTAIN", 0, 127, 64), (2, "LEVEL", 0, 127, 115)],
        // Limiter
        13 => &[
            (0, "THRESHOLD", 0, 127, 64),
            (3, "RELEASE", 0, 127, 64),
            (1, "RATIO", 0, 3, 1),
            (2, "ATTACK", 0, 127, 64),
            (4, "LEVEL", 0, 127, 115),
        ],
        // Frequency Shifter
        14 => &[
            (0, "EFFECT", 0, 127, 64),
            (4, "BALANCE", 0, 100, 100),
            (2, "EFFECT LFO", -63, 63, 0),
            (3, "EFFECT ENV", -63, 63, 0),
        ],
        // Lo-Fi Processor
        15 => &[
            (2, "FILTER", 0, 127, 100),
            (6, "BALANCE", 0, 100, 100),
            (0, "BIT DOWN", 0, 14, 8),
            (1, "RATE DOWN", 0, 5, 3),
            (4, "FILTER LFO", -63, 63, 0),
            (5, "FILTER ENV", -63, 63, 0),
        ],
        // TB Filter: a low-pass filter, then a high-pass filter
        16 => &[
            (0, "CUTOFF", 0, 127, 90),
            (4, "RESONANCE", 0, 127, TB_RESONANCE_DEFAULT),
            (1, "KEY FOLLOW", -20, 20, 0),
            (3, "ENV DEPTH", -63, 63, 0),
            (2, "LFO DEPTH", -63, 63, 0),
            (6, "HPF", 0, 127, 0),
            (9, "HPF ENV", -63, 63, 0),
            (10, "LEVEL", 0, 127, 127),
        ],
        // Through
        _ => &[],
    }
}

/// Whether a parameter that lets the sound through, a level or a width, is at 0 in `params`.
fn is_silent(cosm_type: u8, params: &[i16; 16]) -> bool {
    cosm_param_specs(cosm_type).iter().any(|&(pidx, label, ..)| is_gate(label) && params[pidx] <= 0)
}

/// Whether the parameter called `label` silences its type at 0.
fn is_gate(label: &str) -> bool {
    matches!(label, "LEVEL" | "WIDTH")
}

/// Give the COSM the parameters its type starts from: the loaded patch's own when the patch was loaded
/// with that type and lets sound through, else the type's start values. Another type's leftovers can
/// silence it, also when a project was saved with them. `Through` has no parameters and keeps what is
/// there.
pub(super) fn load_start_values(state: &mut NativeUiState, cosm2: bool) {
    let zone = usize::from(state.active_zone);
    let t = cosm_of(state, cosm2).cosm_type;
    let specs = cosm_param_specs(t);
    if specs.is_empty() {
        return;
    }
    let loaded = state.known_reference().map(|st| if cosm2 { st.zones[zone].cosm2 } else { st.zones[zone].cosm1 });
    let params = match loaded {
        Some(c) if c.cosm_type == t && !is_silent(t, &c.params) => c.params,
        _ => {
            let mut params = [0; 16];
            for &(pidx, _, _, _, start) in specs {
                params[pidx] = start as i16;
            }
            params
        }
    };
    cosm_mut(state, cosm2).params = params;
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

/// Write a COSM type alone (`0x01`), its parameters untouched, and return its `SysEx` bytes.
pub(super) fn write_cosm_type_only(state: &mut NativeUiState, cosm2: bool, t: u8) -> Vec<u8> {
    let z = state.active_zone;
    cosm_mut(state, cosm2).cosm_type = t;
    dt1_u7(addr_cosm(z, cosm2, 0x01), t)
}

/// Pick a COSM type: a new type comes with the parameters it starts from ([`load_start_values`]), in
/// one message (`0x01` and the 16 parameters after it). Picking the current type keeps the edits, and
/// turns a level or a width that is at 0 back up.
pub(super) fn write_cosm_type(state: &mut NativeUiState, cosm2: bool, t: u8) -> Vec<u8> {
    let before = cosm_of(state, cosm2);
    let type_only = write_cosm_type_only(state, cosm2, t);
    if before.cosm_type != t {
        load_start_values(state, cosm2);
    } else if is_silent(t, &before.params) {
        for &(pidx, label, _, _, start) in cosm_param_specs(t) {
            if is_gate(label) {
                cosm_mut(state, cosm2).params[pidx] = start as i16;
            }
        }
    }
    if cosm_of(state, cosm2).params == before.params {
        return type_only;
    }
    let mut data = vec![t];
    for v in cosm_of(state, cosm2).params {
        let raw = (i32::from(v) + 0x8000) as u16;
        data.extend([12, 8, 4, 0].map(|shift| (raw >> shift & 0x0F) as u8));
    }
    sysex_dt1(addr_cosm(state.active_zone, cosm2, 0x01), &data)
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

    // The curve shows the values it is being dragged to, in the frame of the drag.
    let (cut_now, reso_now) = changed.unwrap_or((i32::from(cosm.params[map.cutoff]), i32::from(cosm.params[map.reso])));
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

/// Left edge of the response curve, right of the cutoff and resonance rings.
const CURVE_X: f32 = 440.0;
/// Width of one large ring slot of a filter type's cutoff or resonance.
const RING_W: f32 = 200.0;

/// Draw the FILTER page inside `rect` (1200 × 780 content area, below the page top padding).
///
/// Rhythm, relative to the top: the selector row (0–48) with the COSM switch, the type name (96), the
/// favourites (136), the mode segment of a filter type (172), the hero (190–350: for a filter type the
/// cutoff and resonance rings at the left and the curve beside them, otherwise two large rings), the
/// small rings (368–480), then the COSM envelope and LFO band (520–660).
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
    // A click opens the type list; a double-click types the name, and Enter sets the type.
    let name_resp = ui.interact(name_at, ui.scope_id().with(("filter_name", cosm2)), Sense::click());
    let type_label = |v: i32| COSM_TYPES.get(v as usize).copied().unwrap_or("").to_owned();
    let read_type = |t: &str| typed::read(t, 0, count as i32 - 1, &type_label);
    let type_entry = typed::name_entry(ui, &name_resp, name_at, cname, &read_type, true);
    if let Some(v) = type_entry.value {
        let bytes = write_cosm_type(state, cosm2, v as u8);
        state.emit(actions, bytes);
    }
    if type_entry.list_opens {
        state.open_picker(ActivePicker::CosmType { cosm2 });
    }
    if !type_entry.editing {
        let color = if name_resp.hovered() { theme::INK_SEC } else { theme::INK };
        zerosize_ui::paint_tracked(&painter, Pos2::new(left, name_y), Align2::LEFT_CENTER, &shown, style, color);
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
        let hero = Rect::from_min_max(Pos2::new(left + CURVE_X, top + 190.0), Pos2::new(right, top + 350.0));
        let plot = Rect::from_min_max(Pos2::new(left + CURVE_X, top + 200.0), Pos2::new(right, top + 350.0));
        if let Some((cut, reso)) = response_curve(ui, hero, plot, &cosm, m) {
            for (pidx, v, cur) in [(m.cutoff, cut, cosm.params[m.cutoff]), (m.reso, reso, cosm.params[m.reso])] {
                if i32::from(cur) != v {
                    let bytes = write_cosm_param(state, cosm2, pidx, v);
                    state.emit(actions, bytes);
                }
            }
        }
        // The cutoff and resonance rings take the values after the drag, so they are read again here.
        let cosm = cosm_of(state, cosm2);
        for (i, (pidx, id)) in [(m.cutoff, "filter_cut"), (m.reso, "filter_reso")].into_iter().enumerate() {
            let Some(&(_, label, min, max, spec_default)) = specs.iter().find(|spec| spec.0 == pidx) else { continue };
            let slot = Rect::from_min_size(Pos2::new(left + RING_W * i as f32, top + 196.0), Vec2::new(RING_W, RingSize::Large.slot_height()));
            let default = cosm_default(&loaded, &cosm, pidx, spec_default);
            let spec = RingSpec { label, value: i32::from(cosm.params[pidx]), min, max, default, signed: min < 0, entry_at: None };
            if let Some(v) = kit::value_ring(ui, &format!("{id}_{cosm2}"), slot, RingSize::Large, &spec) {
                let bytes = write_cosm_param(state, cosm2, pidx, v);
                state.emit(actions, bytes);
            }
        }
        hidden.push(m.cutoff);
        hidden.push(m.reso);
        // The mode segment sits at the right of the row above the curve.
        let line_y = top + 172.0;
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
        let first = left + (rect.width() - specs.len().min(2) as f32 * ring_w) * 0.5;
        for (i, &(pidx, label, min, max, spec_default)) in specs.iter().take(2).enumerate() {
            let slot = Rect::from_min_size(Pos2::new(first + ring_w * i as f32, top + 196.0), Vec2::new(ring_w, RingSize::Large.slot_height()));
            let default = cosm_default(&loaded, &cosm, pidx, spec_default);
            let spec = RingSpec { label, value: i32::from(cosm.params[pidx]), min, max, default, signed: min < 0, entry_at: None };
            if let Some(v) = kit::value_ring(ui, &format!("filter_hero{i}"), slot, RingSize::Large, &spec) {
                let bytes = write_cosm_param(state, cosm2, pidx, v);
                state.emit(actions, bytes);
            }
        }
        hidden.extend(specs.iter().take(2).map(|spec| spec.0));
    }

    // Remaining parameters as small rings, six to a row
    let others: Vec<CosmSpec> = specs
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

    // Bottom: COSM envelope graph on the left, LFO on the right: wave, rate, delay and key sync
    let _ = page_amp::caption(ui.painter(), Pos2::new(left, top + 520.0), Align2::LEFT_CENTER, "COSM ENVELOPE", theme::INK_SEC);
    let env_well = Rect::from_min_max(Pos2::new(left, top + 540.0), Pos2::new(left + 600.0, top + 660.0));
    page_amp::env_well(ui, if cosm2 { "filter_env2" } else { "filter_env1" }, env_well, state, actions, EnvSrc::Cosm { cosm2 });

    let lfo_x = left + 640.0;
    let lfo_src = LfoSrc::Cosm { cosm2 };
    let _ = page_amp::caption(ui.painter(), Pos2::new(lfo_x, top + 520.0), Align2::LEFT_CENTER, "COSM LFO", theme::INK_SEC);
    page_amp::lfo_wave_row(ui, if cosm2 { "filter_lfo_w2" } else { "filter_lfo_w1" }, Pos2::new(lfo_x, top + 552.0), zerosize_ui::Type::SEGMENT, state, actions, lfo_src);
    let lfo = page_amp::lfo_snapshot(state, lfo_src);
    let suffix = if cosm2 { 2 } else { 1 };
    for (i, (id, label, field, value, default)) in [
        ("rate", "RATE", LfoField::Rate, lfo.rate, loaded.lfo.rate),
        ("delay", "DELAY", LfoField::Delay, lfo.delay, loaded.lfo.delay),
    ]
    .into_iter()
    .enumerate()
    {
        let slot = lfo_ring_slot(lfo_x, top, i);
        let spec = RingSpec { label, value: i32::from(value), min: 0, max: 127, default: i32::from(default), signed: false, entry_at: None };
        if let Some(v) = kit::value_ring(ui, &format!("filter_lfo_{id}{suffix}"), slot, RingSize::Small, &spec) {
            let bytes = page_amp::write_lfo(state, lfo_src, field, v);
            state.emit(actions, bytes);
        }
    }
    // The switch sits beside the rings, level with their centres.
    let ring_centre = lfo_ring_slot(lfo_x, top, 0).top() + RingSize::Small.diameter() * 0.5;
    let sync = Rect::from_min_size(Pos2::new(lfo_x + 2.0 * LFO_RING_W + 40.0, ring_centre - 18.0), Vec2::new(168.0, 36.0));
    if kit::toggle(ui, &format!("filter_lfo_sync{suffix}"), sync, "KEY SYNC", lfo.key_sync) {
        let bytes = page_amp::write_lfo(state, lfo_src, LfoField::KeySync, i32::from(!lfo.key_sync));
        state.emit(actions, bytes);
    }
}

/// Width of one COSM LFO ring's slot.
const LFO_RING_W: f32 = 140.0;

/// The slot of COSM LFO ring `i`, under the row of waves that starts at `x`.
fn lfo_ring_slot(x: f32, top: f32, i: usize) -> Rect {
    Rect::from_min_size(Pos2::new(x + LFO_RING_W * i as f32, top + 580.0), Vec2::new(LFO_RING_W, RingSize::Small.slot_height()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::synth_state::{addr_cosm, dt1_nib4_biased};

    fn plot() -> Rect {
        Rect::from_min_max(Pos2::new(24.0, 168.0), Pos2::new(616.0, 272.0))
    }

    /// docs/index.html, the user guide, names every COSM type with its controls, and every effect.
    #[test]
    fn the_guide_has_every_cosm_type_and_effect() {
        use vxt_engine::synth_state::{CHORUS_TYPES, COSM_TYPES, MFX_TYPES, REVERB_TYPES};
        let page = include_str!("../../../../docs/index.html").replace("&gt;", ">").replace("&amp;", "&");
        for (t, name) in COSM_TYPES.iter().enumerate().skip(1) {
            let named: Vec<_> = cosm_param_specs(t as u8).iter().map(|s| s.1).filter(|l| !l.starts_with("PARAM ")).collect();
            let row = page.lines().find(|l| l.contains(&format!("<th>{name}</th>"))).unwrap_or_else(|| panic!("docs/index.html lacks {name}"));
            assert!(row.contains(&format!("<b>{}</b>", named.join(", "))), "{name}: {named:?}");
        }
        for list in [MFX_TYPES, CHORUS_TYPES, REVERB_TYPES] {
            assert!(page.contains(&list.join(" \u{b7} ")), "docs/index.html lacks one of {list:?}");
        }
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

    /// Filter-type layouts point at each type's cutoff and resonance, as measured on the OS.
    #[test]
    fn filter_maps_point_at_cutoff_and_resonance() {
        let tvf = filter_map(10).expect("TVF is a filter");
        assert_eq!((tvf.cutoff, tvf.reso), (4, 1));
        let tb = filter_map(16).expect("TB filter is a filter");
        assert_eq!((tb.cutoff, tb.reso), (0, 4));
        let dynamic = filter_map(11).expect("the dynamic TVF is a filter");
        assert_eq!((dynamic.cutoff, dynamic.reso), (5, 1));
        let dual = filter_map(9).expect("the dual filter is a filter");
        assert_eq!((dual.cutoff, dual.reso), (1, 3));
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

    /// Every parameter is a slot of its own within the 16, its start value is in range, and the page
    /// has room for all of them: two large rings and a row of six.
    #[test]
    fn the_parameter_tables_are_well_formed() {
        for t in 0..COSM_TYPES.len() as u8 {
            let specs = cosm_param_specs(t);
            assert!(specs.len() <= 8, "type {t}: {} parameters", specs.len());
            let mut seen = [false; 16];
            for &(pidx, label, lo, hi, start) in specs {
                assert!(!std::mem::replace(&mut seen[pidx], true), "type {t}: {label} shares slot {pidx}");
                assert!((lo..=hi).contains(&start), "type {t}: {label} starts at {start}");
            }
        }
    }

    /// Picking the TB filter over another type's leftovers turns its output level up, in one message.
    #[test]
    fn picking_a_type_brings_its_start_values() {
        let mut st = NativeUiState::default();
        st.reference = crate::native_ui::Reference::Following(Some(st.local.clone()));
        st.local.zones[0].cosm1.params = [-63; 16];
        let bytes = write_cosm_type(&mut st, false, 16);
        let params = st.local.zones[0].cosm1.params;
        assert_eq!((params[0], params[3], params[10]), (90, 0, 127), "cutoff, envelope, level");
        assert_eq!(bytes.len(), 12 + 65, "the type and all 16 parameters");
        assert_eq!(bytes[6..11], [0x10, 0x00, 0x50, 0x01, 16]);
        assert_eq!(bytes[11 + 40..11 + 44], [8, 0, 7, 15], "level 127");
    }

    /// Picking the type that is already set keeps the edits, and the loaded type comes back as loaded.
    #[test]
    fn the_loaded_type_comes_back_with_its_loaded_values() {
        let mut st = NativeUiState::default();
        st.local.zones[0].cosm1 = CosmState { cosm_type: 16, params: [33; 16], ..CosmState::default() };
        st.reference = crate::native_ui::Reference::Following(Some(st.local.clone()));
        st.local.zones[0].cosm1.params[0] = 50;
        write_cosm_type(&mut st, false, 16);
        assert_eq!(st.local.zones[0].cosm1.params[0], 50, "the same type keeps the edit");
        write_cosm_type(&mut st, false, 10);
        assert_ne!(st.local.zones[0].cosm1.params, [33; 16]);
        write_cosm_type(&mut st, false, 16);
        assert_eq!(st.local.zones[0].cosm1.params, [33; 16], "the loaded values are back");
    }

    /// A project saved on a TB filter whose level is 0: the type picked again, from another type or
    /// over itself, has its level up.
    #[test]
    fn a_silent_saved_type_is_not_brought_back_silent() {
        let mut st = NativeUiState::default();
        let mut saved = CosmState { cosm_type: 16, ..CosmState::default() };
        saved.params[0] = 79;
        saved.params[3] = 63;
        st.local.zones[0].cosm1 = saved;
        st.reference = crate::native_ui::Reference::Frozen(Some(st.local.clone()));
        write_cosm_type(&mut st, false, 16);
        let params = st.local.zones[0].cosm1.params;
        assert_eq!((params[0], params[3], params[10]), (79, 63, 127), "the same type: only the level changes");
        st.local.zones[0].cosm1 = saved;
        write_cosm_type(&mut st, false, 10);
        write_cosm_type(&mut st, false, 16);
        assert_eq!(st.local.zones[0].cosm1.params[10], 127, "back from the TVF");
    }

    /// Without a loaded patch to compare with (a roll), another type's leftovers do not stay.
    #[test]
    fn leftovers_go_when_no_patch_is_loaded() {
        let mut st = NativeUiState::default();
        st.local.zones[0].cosm1.params = [-63; 16];
        write_cosm_type_only(&mut st, false, 16);
        load_start_values(&mut st, false);
        assert_eq!(st.local.zones[0].cosm1.params[10], 127);
    }
}
