//! `HOME` page: the patch number in big numerals with prev/next, the name and category, the signal
//! path as hairline nodes (each one opens its page) and the eight E1–E8 controls as value rings.
//!
//! E1–E8 edit the same parameters and send the same `SysEx` as the badges 1–8 on the old PLAY page:
//! E1/E2 and E3/E4 are the first two knobs of OSC 1 and OSC 2, E5/E6 and E7/E8 the two primary
//! macro parameters of COSM 1 and COSM 2 (see [`ENCODERS`]).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "HOME layout arithmetic on bounded 592-point content geometry"
)]

use egui::{Align2, Color32, Pos2, Rect, Sense, Stroke, UiBuilder, Vec2};
use zerosize_ui::metrics::SPACE_4;
use zerosize_ui::{Type, paint_tracked, tracked_width};
use vxt_engine::synth_state::{
    ANALOG_WAVES, CATEGORIES, CHORUS_TYPES, COSM_TYPES, MFX_TYPES, MOD_TYPES, OscState, REVERB_TYPES, SynthCatalog, addr_cosm,
    addr_zone, dt1_biased, dt1_nib4_biased, dt1_u7,
};

use super::kit::{self, RingSize, RingSpec};
use super::page_filter::{TB_RESONANCE_DEFAULT, cosm_default, cosm_param_specs};
use super::random_run::{Progress, RunKind};
use super::theme;
use super::{CosmSel, NativeAction, NativeUiState, OscSel, Page, page_amp, typed};

/// One of the eight E1–E8 controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoder {
    /// First knob of an oscillator: TIME for PCM, PW / MOD for analog.
    OscFirst { osc2: bool },
    /// Second knob of an oscillator: FORMANT for PCM, FAT for analog.
    OscSecond { osc2: bool },
    /// Primary macro parameter `slot` (0 or 1) of a COSM block.
    Cosm { cosm2: bool, slot: usize },
}

/// E1..E8 in order: OSC 1 (TIME/PW, FORMANT/FAT), OSC 2, COSM 1 (two), COSM 2 (two).
pub(crate) const ENCODERS: [Encoder; 8] = [
    Encoder::OscFirst { osc2: false },
    Encoder::OscSecond { osc2: false },
    Encoder::OscFirst { osc2: true },
    Encoder::OscSecond { osc2: true },
    Encoder::Cosm { cosm2: false, slot: 0 },
    Encoder::Cosm { cosm2: false, slot: 1 },
    Encoder::Cosm { cosm2: true, slot: 0 },
    Encoder::Cosm { cosm2: true, slot: 1 },
];

/// What an encoder currently shows: its group, caption, value and range.
pub(crate) struct EncoderView {
    pub group: &'static str,
    pub label: &'static str,
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    pub signed: bool,
}

/// Primary 2 macro parameter slots `(idx, label, min, max, default)` for a given COSM type.
pub(crate) fn cosm_primary_pair(cosm_type: u8) -> [(usize, &'static str, i32, i32, i32); 2] {
    match cosm_type {
        10 => [(4, "CUTOFF", 0, 127, 64), (1, "RESO", 0, 127, 0)],
        11 => [(5, "CUTOFF", 0, 127, 64), (1, "RESO", 0, 127, 0)],
        16 => [(0, "CUTOFF", 0, 127, 90), (4, "RESO", 0, 127, TB_RESONANCE_DEFAULT)],
        9 => [(1, "FILTER 1", 0, 127, 80), (6, "FILTER 2", 0, 127, 100)],
        // The other types' two main parameters, as on the FILTER page
        _ => match *cosm_param_specs(cosm_type) {
            [first, second, ..] => [first, second],
            [only] => [only, (1, "PARAM 2", 0, 127, 0)],
            [] => [(0, "PARAM 1", 0, 127, 0), (1, "PARAM 2", 0, 127, 0)],
        },
    }
}

fn osc_group(osc2: bool) -> &'static str {
    if osc2 { "OSC 2" } else { "OSC 1" }
}

fn cosm_group(cosm2: bool) -> &'static str {
    if cosm2 { "COSM 2" } else { "COSM 1" }
}

/// Whether the section an encoder belongs to is on in the active zone.
fn is_on(state: &NativeUiState, enc: Encoder) -> bool {
    let z = &state.local.zones[usize::from(state.active_zone)];
    match enc {
        Encoder::OscFirst { osc2 } | Encoder::OscSecond { osc2 } => if osc2 { z.osc2.sw } else { z.osc1.sw },
        Encoder::Cosm { cosm2, .. } => if cosm2 { z.cosm2.sw } else { z.cosm1.sw },
    }
}

/// Current label, value and range of an encoder in the active zone. Its default is the loaded patch's
/// value of the same field.
pub(crate) fn view(state: &NativeUiState, enc: Encoder) -> EncoderView {
    let zi = usize::from(state.active_zone);
    let z = &state.local.zones[zi];
    let loaded = &state.stored().zones[zi];
    match enc {
        Encoder::OscFirst { osc2 } => {
            let (osc, loaded_osc) = if osc2 { (z.osc2, loaded.osc2) } else { (z.osc1, loaded.osc1) };
            let (label, value, default) = if osc.osc_type == 1 {
                ("TIME", i32::from(osc.time), i32::from(loaded_osc.time))
            } else {
                ("PW / MOD", i32::from(osc.pw), i32::from(loaded_osc.pw))
            };
            EncoderView { group: osc_group(osc2), label, value, min: -63, max: 63, default, signed: true }
        }
        Encoder::OscSecond { osc2 } => {
            let (osc, loaded_osc) = if osc2 { (z.osc2, loaded.osc2) } else { (z.osc1, loaded.osc1) };
            if osc.osc_type == 1 {
                EncoderView {
                    group: osc_group(osc2),
                    label: "FORMANT",
                    value: i32::from(osc.formant),
                    min: -63,
                    max: 63,
                    default: i32::from(loaded_osc.formant),
                    signed: true,
                }
            } else {
                EncoderView {
                    group: osc_group(osc2),
                    label: "FAT",
                    value: i32::from(osc.fat),
                    min: 0,
                    max: 127,
                    default: i32::from(loaded_osc.fat),
                    signed: false,
                }
            }
        }
        Encoder::Cosm { cosm2, slot } => {
            let cosm = if cosm2 { z.cosm2 } else { z.cosm1 };
            let loaded_cosm = if cosm2 { loaded.cosm2 } else { loaded.cosm1 };
            let (pidx, label, min, max, spec_default) = cosm_primary_pair(cosm.cosm_type)[slot];
            EncoderView {
                group: cosm_group(cosm2),
                label,
                value: i32::from(cosm.params[pidx]),
                min,
                max,
                default: cosm_default(&loaded_cosm, &cosm, pidx, spec_default),
                signed: min < 0,
            }
        }
    }
}

/// Write an encoder's new value into the active zone (optimistic local copy) and return the
/// Roland `SysEx` `DT1` bytes for it.
pub(crate) fn write(state: &mut NativeUiState, enc: Encoder, v: i32) -> Vec<u8> {
    let z_idx = state.active_zone;
    let zi = usize::from(z_idx);
    match enc {
        Encoder::OscFirst { osc2 } => {
            let dd: u8 = if osc2 { 0x34 } else { 0x00 };
            let osc = if osc2 { &mut state.local.zones[zi].osc2 } else { &mut state.local.zones[zi].osc1 };
            if osc.osc_type == 1 {
                osc.time = v as i8;
                dt1_biased(addr_zone(z_idx, 0x34 + dd), v, 64)
            } else {
                osc.pw = v as i8;
                dt1_biased(addr_zone(z_idx, 0x20 + dd), v, 64)
            }
        }
        Encoder::OscSecond { osc2 } => {
            let dd: u8 = if osc2 { 0x34 } else { 0x00 };
            let osc = if osc2 { &mut state.local.zones[zi].osc2 } else { &mut state.local.zones[zi].osc1 };
            if osc.osc_type == 1 {
                osc.formant = v as i8;
                dt1_biased(addr_zone(z_idx, 0x39 + dd), v, 64)
            } else {
                osc.fat = v as u8;
                dt1_u7(addr_zone(z_idx, 0x24 + dd), v as u8)
            }
        }
        Encoder::Cosm { cosm2, slot } => {
            let cosm_type = if cosm2 { state.local.zones[zi].cosm2.cosm_type } else { state.local.zones[zi].cosm1.cosm_type };
            let (pidx, ..) = cosm_primary_pair(cosm_type)[slot];
            let cosm = if cosm2 { &mut state.local.zones[zi].cosm2 } else { &mut state.local.zones[zi].cosm1 };
            cosm.params[pidx] = v as i16;
            dt1_nib4_biased(addr_cosm(z_idx, cosm2, 0x02 + (pidx as u8) * 4), v)
        }
    }
}

/// Apply an encoder change: update the local state and emit its `SysEx` (deduplicated by `emit`).
pub(crate) fn apply(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, enc: Encoder, v: i32) {
    let bytes = write(state, enc, v);
    state.emit(actions, bytes);
}

/// Where a signal-path node leads.
#[derive(Clone, Copy)]
enum Hop {
    Osc(OscSel),
    Filter(CosmSel),
    Amp,
    Fx,
}

/// Draw the HOME page inside `rect` (the 1200 × 780 content area between the status and nav lines).
#[allow(clippy::too_many_lines, reason = "one screen: number, signal path and E1-E8 rings laid out in order")]
pub fn draw(
    ui: &mut egui::Ui,
    rect: Rect,
    state: &mut NativeUiState,
    catalog: Option<&SynthCatalog>,
    actions: &mut Vec<NativeAction>,
) {
    let left = rect.left();
    let top = rect.top();
    let right = rect.right();

    // 1. Patch number in big numerals between chevrons, the name beside it
    let num_cy = top + 96.0;
    let num_text = format!("{:03}", state.local.patch_num + 1);
    let num_x = left + NUMERAL_X;
    let num_w = tracked_width(ui.painter(), Type::PATCH_NUMBER, &num_text);
    let num_at = Rect::from_min_size(Pos2::new(num_x, num_cy - NUMERAL_H / 2.0), Vec2::new(num_w, NUMERAL_H));
    let prev_r = Rect::from_min_size(Pos2::new(left, num_cy - CHEVRON_H / 2.0), Vec2::new(CHEVRON_W, CHEVRON_H));
    let next_r = Rect::from_min_size(Pos2::new(num_at.right() + SPACE_4, num_cy - CHEVRON_H / 2.0), Vec2::new(CHEVRON_W, CHEVRON_H));

    for (r, dir, delta, id) in [(prev_r, -1i8, -1i32, "home_prev"), (next_r, 1i8, 1i32, "home_next")] {
        let resp = ui.interact(r, ui.scope_id().with(id), Sense::click());
        let col = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        kit::draw_chevron(ui.painter(), r.center(), dir, col);
        if resp.clicked() {
            step_patch(state, actions, catalog, delta);
        }
    }

    let num_resp = ui.interact(num_at, ui.scope_id().with("home_num"), Sense::click());
    let num_double = num_resp.double_clicked() && !ui.input(|i| i.modifiers.alt);
    let typed_patch = page_amp::numeral_entry(
        ui,
        "home_patch",
        num_at,
        i32::from(state.local.patch_num),
        (0, 511),
        &|v| format!("{:03}", v + 1),
        num_double,
    );
    let patch_open = typed::is_open(ui.ctx(), page_amp::drag_key(ui, "home_patch"));
    if !patch_open {
        paint_tracked(ui.painter(), Pos2::new(num_x, num_cy), Align2::LEFT_CENTER, &num_text, Type::PATCH_NUMBER, theme::INK);
    }
    if let Some(patch) = typed_patch {
        state.select_patch(actions, patch as u16, catalog);
    }

    // The name column sits right of the largest (3-digit) number and its chevrons.
    let name_x = left + NAME_X;
    let name_r = Rect::from_min_max(Pos2::new(name_x, top + 20.0), Pos2::new(right, top + 112.0));
    let name_resp = ui.interact(name_r, ui.scope_id().with("home_name"), Sense::click());
    let title = if state.local.patch_name.is_empty() { "Init Patch".to_owned() } else { state.local.patch_name.clone() };
    let painter = ui.painter().clone();
    // Long names shrink to 32 pt at the least, then end in an ellipsis: never clipped mid-glyph.
    let (title, title_style) = zerosize_ui::text::fit(&painter, Type::TITLE, &title, name_r.width(), 32.0);
    paint_tracked(
        &painter,
        Pos2::new(name_x, top + 52.0),
        Align2::LEFT_CENTER,
        &title,
        title_style,
        if name_resp.hovered() { theme::INK_SEC } else { theme::INK },
    );
    let category = CATEGORIES.get(usize::from(state.local.category)).copied().unwrap_or("Patch").to_uppercase();
    paint_tracked(&painter, Pos2::new(name_x, top + 96.0), Align2::LEFT_CENTER, &category, Type::CAPTION, theme::INK_SEC);
    random_row(ui, name_x, right, top + 140.0, state, catalog);

    if name_resp.clicked() {
        state.page = Page::Patches;
        state.picker = None;
    }
    if !patch_open && (num_resp.hovered() || name_resp.hovered()) {
        let scroll = crate::native_ui::kit::wheel(ui);
        if scroll.abs() > 0.5 {
            step_patch(state, actions, catalog, if scroll > 0.0 { 1 } else { -1 });
        }
    }

    // 2. Signal path, centred in the band between the name and the E1–E8 rings. Under each node the
    // module's current type in tiny grey caps (muted when the module is off). OSC 1 and OSC 2 are
    // stacked in the first column.
    let divider_y = rect.bottom() - RingSize::Large.slot_height() - 52.0;
    let band_top = top + 184.0;
    let band_bot = divider_y - 24.0;
    let y_c = f32::midpoint(band_top, band_bot) - 20.0;
    let col_w = (right - left) / 6.0;
    let col_x = |i: usize| left + col_w * (i as f32 + 0.5);
    let z = state.local.zones[usize::from(state.active_zone)];
    let fx_on = state.local.mfx_sw || state.local.cho_sw || state.local.rev_sw;
    let now_writing = writing(state.progress().as_ref());
    let zone_pulse = (now_writing == Some(Writing::Zone)).then(|| pulse(ui));
    let fx_pulse = (now_writing == Some(Writing::Fx)).then(|| pulse(ui));
    ui.painter().line_segment([Pos2::new(col_x(0), y_c), Pos2::new(col_x(5), y_c)], Stroke::new(1.0_f32, theme::HAIRLINE));

    let mut hop: Option<Hop> = None;
    let osc_cy = [y_c - 44.0, y_c + 44.0];
    let osc_text_x = col_x(0) + 48.0;
    let osc_caption_w = col_x(1) - osc_text_x - 12.0;
    let osc_hit = |cy: f32| Rect::from_min_max(Pos2::new(col_x(0) - 32.0, cy - 32.0), Pos2::new(col_x(0) + 112.0, cy + 32.0));
    for (i, (id, label, osc, sel)) in [("osc1", "OSC 1", z.osc1, OscSel::One), ("osc2", "OSC 2", z.osc2, OscSel::Two)].into_iter().enumerate() {
        let cy = osc_cy[i];
        if path_node(ui, id, Pos2::new(col_x(0), cy), label, Pos2::new(osc_text_x, cy - 10.0), Align2::LEFT_CENTER, osc.sw, osc_hit(cy), zone_pulse) {
            hop = Some(Hop::Osc(sel));
        }
        let text = osc_type_name(&osc, catalog);
        module_caption(ui.painter(), Pos2::new(osc_text_x, cy + 12.0), Align2::LEFT_CENTER, &text, osc_caption_w, osc.sw);
    }

    let single = |i: usize| {
        let c = Pos2::new(col_x(i), y_c);
        let hit = Rect::from_min_max(Pos2::new(c.x - 72.0, c.y - 36.0), Pos2::new(c.x + 72.0, c.y + 84.0));
        (c, hit, Pos2::new(c.x, c.y + 46.0), Pos2::new(c.x, c.y + 68.0))
    };
    let caption_w = col_w - 8.0;
    let (c, hit, lp, cp) = single(1);
    if path_node(ui, "mod", c, "MOD", lp, Align2::CENTER_CENTER, z.mod_sw, hit, zone_pulse) {
        hop = Some(Hop::Osc(OscSel::Mod));
    }
    let mod_name = MOD_TYPES.get(usize::from(z.mod_type)).copied().unwrap_or("MOD");
    module_caption(ui.painter(), cp, Align2::CENTER_CENTER, mod_name, caption_w, z.mod_sw);

    let (c, hit, lp, cp) = single(2);
    if path_node(ui, "cosm1", c, "COSM 1", lp, Align2::CENTER_CENTER, z.cosm1.sw, hit, zone_pulse) {
        hop = Some(Hop::Filter(CosmSel::One));
    }
    module_caption(ui.painter(), cp, Align2::CENTER_CENTER, cosm_name(z.cosm1.cosm_type), caption_w, z.cosm1.sw);

    let (c, hit, lp, cp) = single(3);
    if path_node(ui, "cosm2", c, "COSM 2", lp, Align2::CENTER_CENTER, z.cosm2.sw, hit, zone_pulse) {
        hop = Some(Hop::Filter(CosmSel::Two));
    }
    module_caption(ui.painter(), cp, Align2::CENTER_CENTER, cosm_name(z.cosm2.cosm_type), caption_w, z.cosm2.sw);

    let (c, hit, lp, cp) = single(4);
    if path_node(ui, "amp", c, "AMP", lp, Align2::CENTER_CENTER, z.tva_sw, hit, zone_pulse) {
        hop = Some(Hop::Amp);
    }
    module_caption(ui.painter(), cp, Align2::CENTER_CENTER, "TVA", caption_w, z.tva_sw);

    let (c, hit, lp, cp) = single(5);
    if path_node(ui, "fx", c, "FX", lp, Align2::CENTER_CENTER, fx_on, hit, fx_pulse) {
        hop = Some(Hop::Fx);
    }
    module_caption(ui.painter(), cp, Align2::CENTER_CENTER, &fx_names(&state.local), caption_w, fx_on);

    if let Some(h) = hop {
        state.picker = None;
        match h {
            Hop::Osc(sel) => {
                state.page = Page::Osc;
                state.osc_sel = sel;
            }
            Hop::Filter(sel) => {
                state.page = Page::Filter;
                state.cosm_sel = sel;
            }
            Hop::Amp => state.page = Page::Amp,
            Hop::Fx => state.page = Page::Fx,
        }
    }

    // 3. E1–E8 as value rings along the bottom, under a hairline. The rings of a section that is off
    // are disabled: dimmed, and no gesture changes them.
    ui.painter().line_segment([Pos2::new(left, divider_y), Pos2::new(right, divider_y)], Stroke::new(1.0_f32, theme::HAIRLINE));
    let slot_w = (right - left) / 8.0;
    let ring_top = rect.bottom() - RingSize::Large.slot_height() - 16.0;
    for (i, &enc) in ENCODERS.iter().enumerate() {
        let v = view(state, enc);
        let cx = left + slot_w * (i as f32 + 0.5);
        let slot = Rect::from_min_size(Pos2::new(left + slot_w * i as f32, ring_top), Vec2::new(slot_w, RingSize::Large.slot_height()));
        let tag = format!("E{} {}", i + 1, v.group);
        let on = is_on(state, enc);
        let tag_ink = if on { theme::INK_SEC } else { theme::INK_MUTED };
        paint_tracked(ui.painter(), Pos2::new(cx, ring_top - 14.0), Align2::CENTER_CENTER, &tag, Type::CAPTION, tag_ink);
        let spec = RingSpec { label: v.label, value: v.value, min: v.min, max: v.max, default: v.default, signed: v.signed, entry_at: None };
        let mut ring_ui = ui.new_child(UiBuilder::new().id_salt(("home_ring", i)).max_rect(slot));
        if !on {
            ring_ui.disable();
        }
        if let Some(nv) = kit::value_ring(&mut ring_ui, &format!("home_e{}", i + 1), slot, RingSize::Large, &spec) {
            apply(state, actions, enc, nv);
        }
    }
}

/// Patch number: the numeral's height, its left end, and the chevrons beside it.
const NUMERAL_H: f32 = 128.0;
const NUMERAL_X: f32 = 56.0;
const CHEVRON_W: f32 = 40.0;
const CHEVRON_H: f32 = 64.0;
/// Left end of the name column: right of the largest number and its chevrons.
const NAME_X: f32 = 376.0;
/// Radius of a signal-path node: the kit's node, 56 pt across.
const NODE_R: f32 = 28.0;

/// Name of the oscillator's current source: the analog wave, the PCM wave or "EXT IN".
pub(crate) fn osc_type_name(osc: &OscState, catalog: Option<&SynthCatalog>) -> String {
    match osc.osc_type {
        0 => ANALOG_WAVES.get(usize::from(osc.ana_wave)).copied().unwrap_or("SAW").to_owned(),
        1 if osc.wave_num == 0 => "OFF".to_owned(),
        1 => catalog
            .and_then(|c| c.waves.iter().find(|w| w.index == osc.wave_num))
            .map_or_else(|| format!("WAVE {:03}", osc.wave_num), |w| w.name.clone()),
        _ => "EXT IN".to_owned(),
    }
    .to_uppercase()
}

fn cosm_name(cosm_type: u8) -> &'static str {
    COSM_TYPES.get(usize::from(cosm_type)).copied().unwrap_or("THROUGH")
}

/// Names of the effects that are on, joined by a dot; `OFF` when none is.
fn fx_names(local: &vxt_engine::synth_state::SynthState) -> String {
    let mut names: Vec<&str> = Vec::new();
    if local.mfx_sw {
        names.push(MFX_TYPES.get(usize::from(local.mfx_type)).copied().unwrap_or("MFX"));
    }
    if local.cho_sw {
        names.push(CHORUS_TYPES.get(usize::from(local.cho_type)).copied().unwrap_or("CHORUS"));
    }
    if local.rev_sw {
        names.push(REVERB_TYPES.get(usize::from(local.rev_type)).copied().unwrap_or("REVERB"));
    }
    if names.is_empty() { "OFF".to_owned() } else { names.join(" · ").to_uppercase() }
}

/// Tiny grey caption under a signal path node: the module's current type, ellipsised to `max_w`. Muted
/// when the module is off.
fn module_caption(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, max_w: f32, on: bool) {
    let shown = zerosize_ui::text::ellipsize(painter, Type::SUBLABEL, &text.to_uppercase(), max_w);
    let color = if on { theme::INK_SEC } else { theme::INK_MUTED };
    paint_tracked(painter, pos, align, &shown, Type::SUBLABEL, color);
}

fn step_patch(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, catalog: Option<&SynthCatalog>, delta: i32) {
    let next = (i32::from(state.local.patch_num) + delta).rem_euclid(512) as u16;
    state.select_patch(actions, next, catalog);
}

/// The signal-path blocks a run is writing: a zone's blocks (OSC, MOD, COSM, AMP) while its writes
/// are sent, or the FX chain for the patch-wide writes after them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writing {
    Zone,
    Fx,
}

/// What the run writes now, from its progress. A zone write comes with its zone; a write with no zone
/// is FX while the run is part way (fraction `0..1`), and nothing once everything has been sent.
fn writing(progress: Option<&Progress>) -> Option<Writing> {
    let p = progress?;
    match p.zone {
        Some(_) => Some(Writing::Zone),
        None if p.fraction > 0.0 && p.fraction < 1.0 => Some(Writing::Fx),
        None => None,
    }
}

/// ACCENT breathing between a third and full strength, about 1.5 times a second.
fn pulse(ui: &egui::Ui) -> Color32 {
    let t = ui.input(|i| i.time) as f32;
    let k = 0.5 + 0.5 * (t * std::f32::consts::TAU * 1.5).sin();
    theme::with_alpha(theme::ACCENT, (255.0 * (0.35 + 0.65 * k)) as u8)
}

/// Hairline circle with a label. On: white ring with a dot and white caption. Off: muted. While
/// `busy` (its block is being written), the ring, dot and caption take that colour instead.
/// Returns `true` when clicked.
#[allow(clippy::too_many_arguments, reason = "explicit node geometry and state")]
fn path_node(
    ui: &mut egui::Ui,
    id: &str,
    center: Pos2,
    label: &str,
    label_pos: Pos2,
    label_align: Align2,
    on: bool,
    hit: Rect,
    busy: Option<Color32>,
) -> bool {
    let resp = ui.interact(hit, ui.scope_id().with(("home_path", id)), Sense::click());
    let hot = resp.hovered();
    let painter = ui.painter();
    painter.circle_filled(center, NODE_R, theme::VOID);
    let ring: Color32 = if let Some(c) = busy {
        c
    } else if on {
        theme::INK
    } else if hot {
        theme::INK_SEC
    } else {
        theme::HAIRLINE_HI
    };
    painter.circle_stroke(center, NODE_R, Stroke::new(1.0_f32, ring));
    if let Some(c) = busy.or(on.then_some(theme::INK)) {
        painter.circle_filled(center, 6.0, c);
    }
    let caption = busy.unwrap_or(if on {
        theme::INK
    } else if hot {
        theme::INK_SEC
    } else {
        theme::INK_MUTED
    });
    paint_tracked(painter, label_pos, label_align, label, Type::BUTTON, caption);
    resp.clicked()
}

/// The amount row under the name, centred on `cy`: `AMOUNT` and its slider, then RANDOM and UNDO,
/// ending at `right`. While a run is in progress RANDOM carries it: its caption (`ROLLING Z03 · 41%`
/// or `UNDOING…`), a 2 px ACCENT bar along its bottom edge growing with the fraction, and a `MUTED` tag
/// above it on the category line while the output is muted.
fn random_row(ui: &mut egui::Ui, x: f32, right: f32, cy: f32, state: &mut NativeUiState, catalog: Option<&SynthCatalog>) {
    let progress = state.progress();
    // A roll pressed during an undo is ignored by the state, so RANDOM stays live. Before the engine's
    // state has been read, or while a selected patch is still loading, there is nothing to roll from,
    // so RANDOM is off.
    let caption = progress.as_ref().map_or_else(|| "RANDOM".to_owned(), progress_label);
    let controls = kit::RandomControls {
        caption: &caption,
        fraction: progress.as_ref().map(|p| p.fraction),
        muted: progress.as_ref().is_some_and(|p| p.muted),
        can_roll: state.can_roll(),
        can_undo: state.can_undo(),
    };
    let (roll, undo) = kit::random_controls(ui, "home", x, right, cy, &mut state.random_amount, &controls);
    if roll {
        state.start_roll(catalog, roll_seed());
    }
    if undo {
        state.start_undo();
    }
}

/// RANDOM's caption while a run is in progress: `ROLLING Z03 · 41%` (the zone of the next write, or
/// `ROLLING · 41%` for a patch-wide write), or `UNDOING…`.
fn progress_label(p: &Progress) -> String {
    match p.kind {
        RunKind::Undo => "UNDOING…".to_owned(),
        RunKind::Roll => {
            let pct = (p.fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
            match p.zone {
                Some(z) => format!("ROLLING Z{:02} · {pct}%", u32::from(z) + 1),
                None => format!("ROLLING · {pct}%"),
            }
        }
    }
}

/// A seed for a roll from the clock's nanoseconds, so each press rolls a different patch.
pub(crate) fn roll_seed() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}



#[cfg(test)]
mod tests {
    use super::*;

    /// Each E control writes the same parameter address and value encoding the PLAY page used.
    #[test]
    fn e_controls_send_the_same_sysex_as_the_old_play_badges() {
        let mut st = NativeUiState::default();
        st.local.zones[0].osc1.osc_type = 1; // PCM: E1 TIME, E2 FORMANT
        st.local.zones[0].osc2.osc_type = 0; // analog: E3 PW / MOD, E4 FAT

        assert_eq!(write(&mut st, ENCODERS[0], 12), dt1_biased(addr_zone(0, 0x34), 12, 64));
        assert_eq!(write(&mut st, ENCODERS[1], -5), dt1_biased(addr_zone(0, 0x39), -5, 64));
        assert_eq!(write(&mut st, ENCODERS[2], 7), dt1_biased(addr_zone(0, 0x20 + 0x34), 7, 64));
        assert_eq!(write(&mut st, ENCODERS[3], 90), dt1_u7(addr_zone(0, 0x24 + 0x34), 90));
        assert_eq!(write(&mut st, ENCODERS[4], 33), dt1_nib4_biased(addr_cosm(0, false, 0x02), 33));
        assert_eq!(write(&mut st, ENCODERS[5], 44), dt1_nib4_biased(addr_cosm(0, false, 0x06), 44));
        assert_eq!(write(&mut st, ENCODERS[6], 55), dt1_nib4_biased(addr_cosm(0, true, 0x02), 55));
        assert_eq!(write(&mut st, ENCODERS[7], 66), dt1_nib4_biased(addr_cosm(0, true, 0x06), 66));

        assert_eq!(st.local.zones[0].osc1.time, 12);
        assert_eq!(st.local.zones[0].osc1.formant, -5);
        assert_eq!(st.local.zones[0].osc2.pw, 7);
        assert_eq!(st.local.zones[0].osc2.fat, 90);
    }

    #[test]
    fn progress_caption_names_the_zone_and_the_percent() {
        let mut p = Progress { kind: RunKind::Roll, fraction: 0.41, zone: Some(2), zones_done: [false; 16], muted: true };
        assert_eq!(progress_label(&p), "ROLLING Z03 · 41%");
        p.zone = None;
        assert_eq!(progress_label(&p), "ROLLING · 41%");
        p.kind = RunKind::Undo;
        assert_eq!(progress_label(&p), "UNDOING…");
    }

    /// A zone write lights the zone blocks; FX lights only once the zone writes are done, and only
    /// while the run is part way.
    #[test]
    fn the_node_being_written_follows_the_progress() {
        let p = |fraction: f32, zone: Option<u8>| Progress { kind: RunKind::Roll, fraction, zone, zones_done: [false; 16], muted: true };
        assert_eq!(writing(None), None);
        assert_eq!(writing(Some(&p(0.0, Some(0)))), Some(Writing::Zone));
        assert_eq!(writing(Some(&p(0.5, Some(15)))), Some(Writing::Zone));
        assert_eq!(writing(Some(&p(0.9, None))), Some(Writing::Fx));
        assert_eq!(writing(Some(&p(1.0, None))), None, "nothing is written once every message is sent");
        assert_eq!(writing(Some(&p(0.0, None))), None, "nothing is written before the first message");
    }

    /// A COSM encoder after its type was changed: its Alt-click default is the new type's own default,
    /// not the loaded value of the old type's parameter.
    #[test]
    fn a_cosm_encoder_defaults_to_the_new_types_default_after_a_type_change() {
        use vxt_engine::synth_state::SynthState;
        let mut st = NativeUiState::default();
        let mut loaded = SynthState::default();
        loaded.zones[0].cosm1.cosm_type = 10; // TVF: its slot 0 is MODE
        loaded.zones[0].cosm1.params[0] = 77;
        loaded.zones[0].cosm1.params[4] = 77; // TVF slot 0 is CUTOFF (idx 4)
        st.sync_from_engine(Some(loaded), false);
        st.local.zones[0].cosm1.cosm_type = 1; // OD/DS: DRIVE, starts at 64
        let v = view(&st, ENCODERS[4]);
        assert_eq!(v.label, "DRIVE");
        assert_eq!(v.default, 64);
        st.local.zones[0].cosm1.cosm_type = 10; // back to the loaded type: its own loaded value
        assert_eq!(view(&st, ENCODERS[4]).default, 77);
    }

    #[test]
    fn encoder_views_follow_the_oscillator_type() {
        let mut st = NativeUiState::default();
        st.local.zones[0].osc1.osc_type = 1;
        assert_eq!(view(&st, ENCODERS[0]).label, "TIME");
        assert_eq!(view(&st, ENCODERS[1]).label, "FORMANT");
        st.local.zones[0].osc1.osc_type = 0;
        assert_eq!(view(&st, ENCODERS[0]).label, "PW / MOD");
        assert_eq!(view(&st, ENCODERS[1]).label, "FAT");
        assert!(!view(&st, ENCODERS[1]).signed);
    }

    /// Alt-click on an E ring returns it to the loaded patch's value: the ring is scrolled off that value,
    /// then reset, and the message it sends carries the loaded value.
    #[test]
    fn alt_click_returns_an_e_ring_to_the_loaded_patch() {
        use crate::native_ui::typed::harness::{Screen, click};
        use egui::Modifiers;
        use vxt_engine::synth_state::SynthState;

        let mut st = NativeUiState::default();
        let mut loaded = SynthState::default();
        loaded.zones[0].osc1.osc_type = 1; // PCM: E1 is TIME
        loaded.zones[0].osc1.time = 12;
        st.sync_from_engine(Some(loaded), false);
        st.local.zones[0].osc1.sw = true;
        st.local.zones[0].osc1.time = 40; // scrolled away from the loaded value

        let rect = Rect::from_min_size(Pos2::new(40.0, 100.0), Vec2::new(1200.0, 780.0));
        // E1 is the first of eight rings across the bottom of the page (see `draw`).
        let slot_w = rect.width() / 8.0;
        let ring_top = rect.bottom() - RingSize::Large.slot_height() - 16.0;
        let centre = Pos2::new(rect.left() + slot_w * 0.5, ring_top + RingSize::Large.diameter() * 0.5);
        let mut actions = Vec::new();
        let mut s = Screen::new();
        s.frame(vec![], Modifiers::NONE, |ui| draw(ui, rect, &mut st, None, &mut actions)); // lays the page out
        s.frame(click(centre, Modifiers::ALT), Modifiers::ALT, |ui| draw(ui, rect, &mut st, None, &mut actions));

        assert_eq!(st.local.zones[0].osc1.time, 12, "the ring is back on the loaded value");
        let sent = dt1_biased(addr_zone(0, 0x34), 12, 64);
        assert!(actions.iter().any(|a| matches!(a, NativeAction::MidiRaw(b) if *b == sent)), "the loaded value is sent: {actions:?}");
    }

    /// One frame of HOME on `s`: the actions it sent, and the id of the frame's root `Ui`.
    fn home_frame(
        s: &mut crate::native_ui::typed::harness::Screen,
        st: &mut NativeUiState,
        rect: Rect,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
    ) -> (Vec<NativeAction>, egui::Id) {
        let (mut actions, mut root) = (Vec::new(), None);
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            draw(ui, rect, st, None, &mut actions);
        });
        (actions, root.expect("the frame drew HOME"))
    }

    /// Typing a patch number on HOME selects that patch, and sends nothing else.
    #[test]
    fn typing_a_patch_number_selects_it() {
        use crate::native_ui::typed::{self, harness::{Screen, click, enter, text}};
        use egui::Modifiers;
        use vxt_engine::synth_state::midi_select_patch;

        let rect = Rect::from_min_size(Pos2::new(40.0, 100.0), Vec2::new(1200.0, 780.0));
        let mut st = NativeUiState::default();
        let mut s = Screen::new();
        let root = home_frame(&mut s, &mut st, rect, vec![], Modifiers::NONE).1;
        let at = s.ctx.read_response(root.with("home_num")).expect("HOME laid out").rect.center();
        home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
        let (opened, _) = home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(opened.is_empty(), "the double-click sends nothing: {opened:?}");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("001"), "the field opens on the patch as shown");
        home_frame(&mut s, &mut st, rect, vec![text("7")], Modifiers::NONE);
        let (sent, _) = home_frame(&mut s, &mut st, rect, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.patch_num, 6, "patch 007 is number 6");
        assert_eq!(sent.len(), 1, "only the patch select is sent: {sent:?}");
        assert!(matches!(&sent[0], NativeAction::MidiRaw(b) if *b == midi_select_patch(6)), "{sent:?}");
    }

    /// E1–E8 stop with their section: with OSC 1, OSC 2, COSM 1 or COSM 2 off, no gesture on its two
    /// rings changes a value, and the other sections' rings still work.
    #[test]
    fn the_rings_of_a_section_that_is_off_do_not_react() {
        use crate::native_ui::typed::{self, harness::{Screen, click}};
        use egui::{Event, Modifiers, MouseWheelSource, MouseWheelUnit, TouchPhase};
        use vxt_engine::synth_state::SynthState;

        let rect = Rect::from_min_size(Pos2::new(40.0, 100.0), Vec2::new(1200.0, 780.0));
        let slot_w = rect.width() / 8.0;
        let ring_y = rect.bottom() - RingSize::Large.slot_height() - 16.0 + RingSize::Large.diameter() * 0.5;
        let wheel = Event::MouseWheel { unit: MouseWheelUnit::Line, delta: Vec2::new(0.0, 1.0), phase: TouchPhase::Move, modifiers: Modifiers::NONE, source: MouseWheelSource::Unknown };
        for off in 0..4 {
            for (i, &enc) in ENCODERS.iter().enumerate() {
                let mut st = NativeUiState::default();
                // A loaded patch, for Alt-click to go back to.
                st.sync_from_engine(Some(SynthState::default()), false);
                let z = &mut st.local.zones[0];
                (z.osc1.sw, z.osc2.sw, z.cosm1.sw, z.cosm2.sw) = (off != 0, off != 1, off != 2, off != 3);
                write(&mut st, enc, 20);
                let live = i / 2 != off;
                let at = Pos2::new(rect.left() + slot_w * (i as f32 + 0.5), ring_y);
                let mut s = Screen::new();
                home_frame(&mut s, &mut st, rect, vec![Event::PointerMoved(at)], Modifiers::NONE);
                let (wheeled, _) = home_frame(&mut s, &mut st, rect, vec![wheel.clone()], Modifiers::NONE);
                assert_eq!(!wheeled.is_empty(), live, "wheel on E{} with section {off} off: {wheeled:?}", i + 1);
                let (reset, _) = home_frame(&mut s, &mut st, rect, click(at, Modifiers::ALT), Modifiers::ALT);
                assert_eq!(!reset.is_empty(), live, "Alt-click on E{} with section {off} off: {reset:?}", i + 1);
                let mut s = Screen::new();
                home_frame(&mut s, &mut st, rect, vec![], Modifiers::NONE);
                home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
                home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
                assert_eq!(typed::open_text(&s.ctx).is_some(), live, "double-click on E{} with section {off} off", i + 1);
            }
        }
    }

    /// A section switched off while one of its values is typed: the field closes and nothing is sent.
    #[test]
    fn switching_a_section_off_closes_its_open_value() {
        use crate::native_ui::typed::{self, harness::{Screen, click, enter, text}};
        use egui::Modifiers;

        let rect = Rect::from_min_size(Pos2::new(40.0, 100.0), Vec2::new(1200.0, 780.0));
        let at = Pos2::new(
            rect.left() + rect.width() / 8.0 * 4.5,
            rect.bottom() - RingSize::Large.slot_height() - 16.0 + RingSize::Large.diameter() * 0.5,
        );
        let mut st = NativeUiState::default();
        st.local.zones[0].cosm1.sw = true;
        let mut s = Screen::new();
        home_frame(&mut s, &mut st, rect, vec![], Modifiers::NONE);
        home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
        home_frame(&mut s, &mut st, rect, click(at, Modifiers::NONE), Modifiers::NONE);
        home_frame(&mut s, &mut st, rect, vec![text("9")], Modifiers::NONE);
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("9"));
        st.local.zones[0].cosm1.sw = false;
        for events in [vec![], vec![], vec![enter()]] {
            let (sent, _) = home_frame(&mut s, &mut st, rect, events, Modifiers::NONE);
            assert!(sent.is_empty(), "{sent:?}");
        }
        assert_eq!(typed::open_text(&s.ctx), None);
    }
}
