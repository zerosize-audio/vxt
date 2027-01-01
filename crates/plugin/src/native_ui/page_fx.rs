//! FX page: MFX, CHORUS and REVERB as three columns. Each has its type name (a click opens the type's
//! list, a double-click types the name; chevrons step through the types), an on/off toggle, the level as
//! a big numeral over a thin bar (drag or scroll), the sends as small rings and the type's parameters as
//! small rings.
//!
//! Addresses and `SysEx` are those of the old FX rack: switches at `0x10 0x00 0x00 {1D,1E,1F}`,
//! types at `…02 00` (MFX), `…04 00` (chorus), `…06 00` (reverb), levels at `…01`, sends and
//! parameters at the offsets the old knobs used.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "FX parameter indices and 0..=127 values are small"
)]

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};
use zerosize_ui::{Type, metrics};
use vxt_engine::synth_state::{
    CHORUS_TYPES, MFX_TYPES, REVERB_TYPES, SynthCatalog, dt1_nib4_biased, dt1_u7,
};

use super::kit::{self, RingSize, RingSpec};
use super::page_amp;
use super::theme;
use super::typed;
use super::{ActivePicker, NativeAction, NativeUiState};

/// The three effects of the rack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fx {
    Mfx,
    Chorus,
    Reverb,
}

/// One editable field of an effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Switch,
    Type,
    Level,
    /// MFX send to chorus.
    ChoSend,
    /// Send to reverb (MFX or chorus).
    RevSend,
    /// Type parameter `0..` of the effect.
    Param(usize),
}

/// Write one FX field into the local state and return its `SysEx` `DT1` bytes. Returns no bytes for a
/// field the effect does not have.
pub(super) fn write_fx(state: &mut NativeUiState, fx: Fx, field: Field, v: i32) -> Vec<u8> {
    let s = &mut state.local;
    let v8 = v as u8;
    match (fx, field) {
        (Fx::Mfx, Field::Switch) => {
            s.mfx_sw = v != 0;
            dt1_u7([0x10, 0x00, 0x00, 0x1D], u8::from(v != 0))
        }
        (Fx::Mfx, Field::Type) => {
            s.mfx_type = v8;
            dt1_u7([0x10, 0x00, 0x02, 0x00], v8)
        }
        (Fx::Mfx, Field::Level) => {
            s.mfx_level = v8;
            dt1_u7([0x10, 0x00, 0x02, 0x01], v8)
        }
        (Fx::Mfx, Field::ChoSend) => {
            s.mfx_cho_send = v8;
            dt1_u7([0x10, 0x00, 0x02, 0x02], v8)
        }
        (Fx::Mfx, Field::RevSend) => {
            s.mfx_rev_send = v8;
            dt1_u7([0x10, 0x00, 0x02, 0x03], v8)
        }
        (Fx::Mfx, Field::Param(i)) => {
            s.mfx_params[i] = v as i16;
            dt1_nib4_biased([0x10, 0x00, 0x02, 0x04 + (i as u8) * 4], v)
        }
        (Fx::Chorus, Field::Switch) => {
            s.cho_sw = v != 0;
            dt1_u7([0x10, 0x00, 0x00, 0x1E], u8::from(v != 0))
        }
        (Fx::Chorus, Field::Type) => {
            s.cho_type = v8;
            dt1_u7([0x10, 0x00, 0x04, 0x00], v8)
        }
        (Fx::Chorus, Field::Level) => {
            s.cho_level = v8;
            dt1_u7([0x10, 0x00, 0x04, 0x01], v8)
        }
        (Fx::Chorus, Field::RevSend) => {
            s.cho_rev_send = v8;
            dt1_u7([0x10, 0x00, 0x04, 0x02], v8)
        }
        (Fx::Chorus, Field::Param(i)) => {
            s.cho_params[i] = v as i16;
            dt1_nib4_biased([0x10, 0x00, 0x04, 0x03 + (i as u8) * 4], v)
        }
        (Fx::Reverb, Field::Switch) => {
            s.rev_sw = v != 0;
            dt1_u7([0x10, 0x00, 0x00, 0x1F], u8::from(v != 0))
        }
        (Fx::Reverb, Field::Type) => {
            s.rev_type = v8;
            dt1_u7([0x10, 0x00, 0x06, 0x00], v8)
        }
        (Fx::Reverb, Field::Level) => {
            s.rev_level = v8;
            dt1_u7([0x10, 0x00, 0x06, 0x01], v8)
        }
        (Fx::Reverb, Field::Param(i)) => {
            s.rev_params[i] = v as i16;
            dt1_nib4_biased([0x10, 0x00, 0x06, 0x02 + (i as u8) * 4], v)
        }
        _ => Vec::new(),
    }
}

/// Apply an FX change: local state and `SysEx`. Fields an effect does not have are ignored.
fn apply(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, fx: Fx, field: Field, v: i32) {
    let bytes = write_fx(state, fx, field, v);
    if !bytes.is_empty() {
        state.emit(actions, bytes);
    }
}

/// Everything one column shows, read from the local state.
struct Column {
    caption: &'static str,
    names: &'static [&'static str],
    on: bool,
    type_idx: usize,
    level: i32,
    level_default: i32,
    /// `(label, field, value, default)` of each send ring; the default is the loaded patch's.
    sends: Vec<(&'static str, Field, i32, i32)>,
    /// `(label, value, default)` of each type parameter ring (parameter `i` is `Field::Param(i)`).
    params: Vec<(&'static str, i32, i32)>,
}

/// The column of `fx`: its values from the local copy, and each one's Alt-click default from the
/// loaded patch.
fn column(state: &NativeUiState, fx: Fx) -> Column {
    let s = &state.local;
    let r = state.stored();
    match fx {
        Fx::Mfx => Column {
            caption: "MFX",
            names: MFX_TYPES,
            on: s.mfx_sw,
            type_idx: usize::from(s.mfx_type),
            level: i32::from(s.mfx_level),
            level_default: i32::from(r.mfx_level),
            sends: vec![
                ("CHO SEND", Field::ChoSend, i32::from(s.mfx_cho_send), i32::from(r.mfx_cho_send)),
                ("REV SEND", Field::RevSend, i32::from(s.mfx_rev_send), i32::from(r.mfx_rev_send)),
            ],
            params: (0..6).map(|i| (PARAM_LABELS[i], i32::from(s.mfx_params[i]), param_default(s.mfx_type == r.mfx_type, r.mfx_params[i]))).collect(),
        },
        Fx::Chorus => Column {
            caption: "CHORUS",
            names: CHORUS_TYPES,
            on: s.cho_sw,
            type_idx: usize::from(s.cho_type),
            level: i32::from(s.cho_level),
            level_default: i32::from(r.cho_level),
            sends: vec![("REV SEND", Field::RevSend, i32::from(s.cho_rev_send), i32::from(r.cho_rev_send))],
            params: (0..4).map(|i| (PARAM_LABELS[i], i32::from(s.cho_params[i]), param_default(s.cho_type == r.cho_type, r.cho_params[i]))).collect(),
        },
        Fx::Reverb => Column {
            caption: "REVERB",
            names: REVERB_TYPES,
            on: s.rev_sw,
            type_idx: usize::from(s.rev_type),
            level: i32::from(s.rev_level),
            level_default: i32::from(r.rev_level),
            sends: Vec::new(),
            params: REVERB_PARAM_LABELS
                .iter()
                .enumerate()
                .map(|(i, &l)| (l, i32::from(s.rev_params[i]), param_default(s.rev_type == r.rev_type, r.rev_params[i])))
                .collect(),
        },
    }
}

/// The Alt-click default of a type parameter: the loaded patch's value while the effect still has its
/// loaded type (`same_type`), else 64, the default every such ring had before the typed values. The
/// loaded value of another type's parameter is not a default for this one.
fn param_default(same_type: bool, loaded: i16) -> i32 {
    if same_type { i32::from(loaded) } else { 64 }
}

const PARAM_LABELS: [&str; 6] = ["PARAM 1", "PARAM 2", "PARAM 3", "PARAM 4", "PARAM 5", "PARAM 6"];
const REVERB_PARAM_LABELS: [&str; 5] = ["TIME", "HF DAMP", "PRE DLY", "TONE", "PARAM 5"];

/// Draw the FX page inside `rect` (1200 × 780 content area, below the page top padding): three columns
/// with hairline dividers, all sharing one vertical rhythm (see [`draw_column`]).
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, _catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let col_w = (rect.width() - 2.0 * GAP) / 3.0;
    let top = rect.top();
    for (i, fx) in [Fx::Mfx, Fx::Chorus, Fx::Reverb].into_iter().enumerate() {
        let x = rect.left() + i as f32 * (col_w + GAP);
        if i > 0 {
            let dx = x - GAP / 2.0;
            ui.painter().line_segment([Pos2::new(dx, top), Pos2::new(dx, rect.bottom())], Stroke::new(1.0_f32, theme::HAIRLINE));
        }
        draw_column(ui, x, col_w, top, fx, state, actions);
    }
}

/// The gap between the three columns, with the hairline divider in its middle.
const GAP: f32 = metrics::SPACE_6 + metrics::SPACE_2;

/// Rows of one column, relative to the top: the switch and caption on one row (0–36), the type name
/// (centre 80), the level caption (120) and its 128 pt numeral, the bar (286), SENDS (316) with the
/// send rings (336), PARAMS (472) and two rows of three Small rings (496 and 620, the second ending at
/// 732).
const SWITCH_H: f32 = metrics::BUTTON_H;
const NAME_Y: f32 = 80.0;
const LEVEL_Y: f32 = 120.0;
const LEVEL_SIZE: f32 = 128.0;
const BAR_Y: f32 = 286.0;
const BAR_H: f32 = 4.0;
const SENDS_Y: f32 = 316.0;
const SENDS_RING_Y: f32 = 336.0;
const PARAMS_Y: f32 = 472.0;
const PARAMS_ROW_Y: f32 = 496.0;
const PARAM_ROW_H: f32 = 124.0;
/// The chevrons' hit areas, the type name's box and the smallest size it shrinks to, and the on/off
/// capsule's width.
const CHEVRON_HIT: Vec2 = Vec2::new(40.0, 48.0);
const NAME_H: f32 = 56.0;
const NAME_MIN: f32 = 24.0;
const SWITCH_W: f32 = 120.0;

#[allow(clippy::too_many_lines, reason = "one column: header, type, level, sends and parameters laid out in order")]
fn draw_column(ui: &mut egui::Ui, x: f32, w: f32, top: f32, fx: Fx, state: &mut NativeUiState, actions: &mut Vec<NativeAction>) {
    let col = column(state, fx);
    let tag = match fx {
        Fx::Mfx => "mfx",
        Fx::Chorus => "cho",
        Fx::Reverb => "rev",
    };
    let painter = ui.painter().clone();

    // Caption on the left, on/off switch on the right of the same row
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x, top + SWITCH_H * 0.5), Align2::LEFT_CENTER, col.caption, Type::CAPTION, theme::INK_SEC);
    let sw = Rect::from_min_size(Pos2::new(x + w - SWITCH_W, top), Vec2::new(SWITCH_W, SWITCH_H));
    if kit::toggle(ui, &format!("fx_{tag}_sw"), sw, if col.on { "ON" } else { "OFF" }, col.on) {
        apply(state, actions, fx, Field::Switch, i32::from(!col.on));
    }

    // Type: chevrons either side of the name; the MFX name also opens the picker
    let name_y = top + NAME_Y;
    let count = col.names.len();
    let idx = col.type_idx.min(count.saturating_sub(1));
    for (id, dir, cx, next) in [
        ("prev", -1i8, x + CHEVRON_HIT.x * 0.5, if idx == 0 { count - 1 } else { idx - 1 }),
        ("next", 1i8, x + w - CHEVRON_HIT.x * 0.5, (idx + 1) % count),
    ] {
        let hit = Rect::from_center_size(Pos2::new(cx, name_y), CHEVRON_HIT);
        let resp = ui.interact(hit, ui.scope_id().with(("fx_type", tag, id)), Sense::click());
        let col_c = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        kit::draw_chevron(&painter, hit.center(), dir, col_c);
        if resp.clicked() {
            apply(state, actions, fx, Field::Type, next as i32);
        }
    }
    // The name takes a typed type name, and a click opens the effect's type list.
    let name_rect = Rect::from_min_max(Pos2::new(x + CHEVRON_HIT.x, name_y - NAME_H * 0.5), Pos2::new(x + w - CHEVRON_HIT.x, name_y + NAME_H * 0.5));
    let name_resp = ui.interact(name_rect, ui.scope_id().with(("fx_name", tag)), Sense::click());
    let name = col.names.get(idx).copied().unwrap_or("Off");
    let (shown, style) = zerosize_ui::text::fit(&painter, Type::TITLE, name, name_rect.width(), NAME_MIN);
    let text_w = zerosize_ui::tracked_width(&painter, style, &shown);
    let at = Align2::CENTER_CENTER.anchor_size(Pos2::new(x + w * 0.5, name_y), Vec2::new(text_w, style.size));
    let names = col.names;
    let label = |v: i32| names.get(v as usize).copied().unwrap_or("").to_owned();
    let read = |t: &str| typed::read(t, 0, names.len() as i32 - 1, &label);
    let entry = typed::name_entry(ui, &name_resp, at, name, &read, true);
    if let Some(v) = entry.value {
        apply(state, actions, fx, Field::Type, v);
    }
    if entry.list_opens {
        state.open_picker(match fx {
            Fx::Mfx => ActivePicker::MfxType,
            Fx::Chorus => ActivePicker::ChorusType,
            Fx::Reverb => ActivePicker::ReverbType,
        });
    }
    let name_color = if name_resp.hovered() { theme::INK_SEC } else { theme::INK };
    if !entry.editing {
        let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x + w * 0.5, name_y), Align2::CENTER_CENTER, &shown, style, name_color);
    }

    // Level: big numeral, thin bar underneath
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x, top + LEVEL_Y), Align2::LEFT_CENTER, "LEVEL", Type::CAPTION, theme::INK_SEC);
    if let Some(v) = page_amp::big_value(ui, &format!("fx_{tag}_lvl"), Pos2::new(x, top + LEVEL_Y), w, "", col.level, (0, 127), col.level_default, LEVEL_SIZE) {
        apply(state, actions, fx, Field::Level, v);
    }
    let bar_y = top + BAR_Y;
    let shown_level = match fx {
        Fx::Mfx => i32::from(state.local.mfx_level),
        Fx::Chorus => i32::from(state.local.cho_level),
        Fx::Reverb => i32::from(state.local.rev_level),
    };
    let track = Rect::from_min_size(Pos2::new(x, bar_y), Vec2::new(w, BAR_H));
    painter.rect_filled(track, 0.0, theme::HAIRLINE_HI);
    let fill = Rect::from_min_size(Pos2::new(x, bar_y), Vec2::new(w * shown_level.clamp(0, 127) as f32 / 127.0, BAR_H));
    painter.rect_filled(fill, 0.0, theme::INK);

    // Sends: always two slots, so the parameter rows line up across the columns. A missing send is a
    // dim dash in its slot.
    let slot_w = w / 3.0;
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x, top + SENDS_Y), Align2::LEFT_CENTER, "SENDS", Type::CAPTION, theme::INK_SEC);
    for i in 0..2 {
        let slot = Rect::from_min_size(Pos2::new(x + slot_w * i as f32, top + SENDS_RING_Y), Vec2::new(slot_w, RingSize::Small.slot_height()));
        match col.sends.get(i) {
            Some(&(label, field, value, default)) => {
                let spec = RingSpec { label, value, min: 0, max: 127, default, signed: false, entry_at: None };
                if let Some(v) = kit::value_ring(ui, &format!("fx_{tag}_send{i}"), slot, RingSize::Small, &spec) {
                    apply(state, actions, fx, field, v);
                }
            }
            None => kit::empty_ring(&painter, slot, RingSize::Small),
        }
    }

    // Type parameters: small rings, three to a row, two rows
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x, top + PARAMS_Y), Align2::LEFT_CENTER, "PARAMS", Type::CAPTION, theme::INK_SEC);
    for (i, &(label, value, default)) in col.params.iter().enumerate() {
        let (c, r) = (i % 3, i / 3);
        let slot = Rect::from_min_size(
            Pos2::new(x + slot_w * c as f32, top + PARAMS_ROW_Y + PARAM_ROW_H * r as f32),
            Vec2::new(slot_w, RingSize::Small.slot_height()),
        );
        let spec = RingSpec { label, value, min: 0, max: 127, default, signed: false, entry_at: None };
        if let Some(v) = kit::value_ring(ui, &format!("fx_{tag}_p{i}"), slot, RingSize::Small, &spec) {
            apply(state, actions, fx, Field::Param(i), v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::synth_state::{dt1_nib4_biased, dt1_u7};

    /// A level change on MFX sends the same bytes as the old MFX level knob (`0x10 0x00 0x02 0x01`)
    /// and updates the local copy.
    #[test]
    fn mfx_level_change_sends_the_same_sysex_as_the_old_knob() {
        let mut st = NativeUiState::default();
        let bytes = write_fx(&mut st, Fx::Mfx, Field::Level, 40);
        assert_eq!(bytes, dt1_u7([0x10, 0x00, 0x02, 0x01], 40));
        assert_eq!(st.local.mfx_level, 40);
    }

    /// The reverb and chorus levels and the chorus parameters use the old addresses.
    #[test]
    fn chorus_and_reverb_writes_use_the_old_addresses() {
        let mut st = NativeUiState::default();
        assert_eq!(write_fx(&mut st, Fx::Reverb, Field::Level, 99), dt1_u7([0x10, 0x00, 0x06, 0x01], 99));
        assert_eq!(write_fx(&mut st, Fx::Chorus, Field::Param(2), 70), dt1_nib4_biased([0x10, 0x00, 0x04, 0x03 + 2 * 4], 70));
        assert_eq!(st.local.cho_params[2], 70);
        assert_eq!(st.local.rev_level, 99);
    }

    /// Fields an effect does not have send nothing: reverb has no sends.
    #[test]
    fn reverb_has_no_sends() {
        let mut st = NativeUiState::default();
        assert_eq!(write_fx(&mut st, Fx::Reverb, Field::RevSend, 10), Vec::<u8>::new());
    }
}

#[cfg(test)]
mod default_tests {
    use super::*;

    /// After an effect's type changed, its parameter rings reset to 64 rather than to the loaded value
    /// of the old type's parameter; the loaded type's own rings still reset to the loaded value.
    #[test]
    fn a_type_parameter_after_a_type_change_resets_to_64() {
        let mut st = NativeUiState::default();
        let loaded = vxt_engine::synth_state::SynthState {
            mfx_type: 2,
            mfx_params: [90, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            cho_type: 1,
            cho_params: [30, 0, 0, 0, 0, 0, 0, 0],
            rev_type: 3,
            rev_params: [15, 0, 0, 0, 0, 0, 0, 0],
            ..vxt_engine::synth_state::SynthState::default()
        };
        st.sync_from_engine(Some(loaded), false);
        st.local.mfx_type = 5;
        st.local.cho_type = 4;
        st.local.rev_type = 6;
        assert_eq!(column(&st, Fx::Mfx).params[0].2, 64);
        assert_eq!(column(&st, Fx::Chorus).params[0].2, 64);
        assert_eq!(column(&st, Fx::Reverb).params[0].2, 64);
        st.local.mfx_type = 2;
        assert_eq!(column(&st, Fx::Mfx).params[0].2, 90);
    }
}
