//! Colour and layout of the HD editor's floating picker: a scrim over the body with a list to choose
//! from. The list is an oscillator's analog or PCM wave, an effect's type (MFX, chorus, reverb), a COSM
//! type, or a MATRIX slot's source or destination, and the D-50 page's PCM wave ([`draw_list`]). Each
//! kind of picker keeps its own scroll position,
//! so a list opened after another starts at its top.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "picker rows are small indices into the wave and effect tables"
)]

use nih_plug_egui::egui::{self, Align2, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use vxt_engine::synth_state::{ANALOG_WAVES, CHORUS_TYPES, COSM_TYPES, MFX_TYPES, MatrixField, REVERB_TYPES, SynthCatalog};
use zerosize_ui::{Icon, Type, metrics};

use super::page_fx::{self, Field, Fx};
use super::page_matrix::{self, Section};
use super::{page_filter, page_osc};
use super::theme::{self, with_alpha};
use super::{ActivePicker, NativeAction, NativeUiState};

/// Crisp obsidian overlay picker for the wave, effect and COSM type lists, and the MATRIX sources and
/// destinations.
///
/// The overlay is drawn on the foreground layer, above the page. Its scrim senses drags as well as clicks,
/// so while the picker is open no pointer event over the body reaches the page controls underneath. The
/// picker closes on the close button or on a click on the scrim outside the dialog.
pub fn draw_picker_overlay(
    ui: &mut egui::Ui,
    body_rect: Rect,
    state: &mut NativeUiState,
    catalog: Option<&SynthCatalog>,
    picker: ActivePicker,
    actions: &mut Vec<NativeAction>,
) {
    let zs = &state.local.zones[usize::from(state.active_zone)];
    let current = match picker {
        ActivePicker::PcmWave { osc2 } => if osc2 { zs.osc2.wave_num } else { zs.osc1.wave_num },
        ActivePicker::AnalogWave { osc2 } => u16::from(if osc2 { zs.osc2.ana_wave } else { zs.osc1.ana_wave }),
        ActivePicker::MfxType => u16::from(state.local.mfx_type),
        ActivePicker::ChorusType => u16::from(state.local.cho_type),
        ActivePicker::ReverbType => u16::from(state.local.rev_type),
        ActivePicker::CosmType { cosm2 } => u16::from(if cosm2 { zs.cosm2.cosm_type } else { zs.cosm1.cosm_type }),
        ActivePicker::MatrixSource { slot } => state.local.matrix.get(usize::from(slot)).map_or(0, |m| u16::from(m.source)),
        ActivePicker::MatrixDest { slot, second } => {
            state.local.matrix.get(usize::from(slot)).map_or(0, |m| u16::from(if second { m.dest2 } else { m.dest1 }))
        }
    };
    let list = List { salt: egui::IdSalt::new(picker), title: &title(picker), current, rows: &|q| picker_rows(picker, catalog, q) };
    match draw_list(ui, body_rect, &list, &mut state.picker_search) {
        Some(Picked::Close) => state.picker = None,
        Some(Picked::Value(val)) => commit(state, actions, picker, val),
        None => {}
    }
}

/// The heading of the list for `picker`.
fn title(picker: ActivePicker) -> String {
    match picker {
        ActivePicker::PcmWave { osc2 } => if osc2 { "SELECT OSC 2 PCM WAVEFORM" } else { "SELECT OSC 1 PCM WAVEFORM" }.to_owned(),
        ActivePicker::AnalogWave { osc2 } => if osc2 { "SELECT OSC 2 ANALOG WAVE" } else { "SELECT OSC 1 ANALOG WAVE" }.to_owned(),
        ActivePicker::MfxType => "SELECT MFX TYPE (42 EFFECTS)".to_owned(),
        ActivePicker::ChorusType => "SELECT CHORUS TYPE".to_owned(),
        ActivePicker::ReverbType => "SELECT REVERB TYPE".to_owned(),
        ActivePicker::CosmType { cosm2 } => if cosm2 { "SELECT COSM 2 TYPE" } else { "SELECT COSM 1 TYPE" }.to_owned(),
        ActivePicker::MatrixSource { slot } => format!("SELECT SOURCE · CONTROL {}", slot + 1),
        ActivePicker::MatrixDest { slot, second } => format!("SELECT DESTINATION {} · CONTROL {}", if second { 2 } else { 1 }, slot + 1),
    }
}

/// A list to choose from: what [`draw_list`] shows.
pub(super) struct List<'a> {
    /// Tells this list's scroll position from the other lists'.
    pub salt: egui::IdSalt,
    pub title: &'a str,
    /// The value the control has now, marked in the list.
    pub current: u16,
    /// The rows for a lower-case search query.
    pub rows: &'a dyn Fn(&str) -> Vec<PickerRow>,
}

/// What the user did in a list this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Picked {
    Close,
    Value(u16),
}

/// Draw `list` over `body_rect` in a layer above the page, with `search` in its search field.
pub(super) fn draw_list(ui: &mut egui::Ui, body_rect: Rect, list: &List<'_>, search: &mut String) -> Option<Picked> {
    egui::Area::new(ui.scope_id().with("picker_layer"))
        .order(egui::Order::Foreground)
        .fixed_pos(body_rect.min)
        .movable(false)
        .show(ui.ctx(), |ui| {
            // The layer's area is what egui hit-tests the pointer against. A child Ui takes no space,
            // so without this the area is empty, the pointer counts as over the page below, and the
            // list's scroll area never sees the wheel.
            ui.expand_to_include_rect(body_rect);
            let mut layer = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
            layer.set_clip_rect(body_rect);
            list_layer(&mut layer, body_rect, list, search)
        })
        .inner
}

/// Paint and handle the list inside its layer.
fn list_layer(ui: &mut egui::Ui, body_rect: Rect, list: &List<'_>, search: &mut String) -> Option<Picked> {
    // Scrim backdrop: it takes drags and clicks over the whole body. Registered before the dialog's own
    // widgets, so those win on the dialog's area.
    let scrim = ui.interact(body_rect, ui.scope_id().with("picker_scrim"), Sense::click_and_drag());
    ui.painter().rect_filled(body_rect, CornerRadius::ZERO, with_alpha(theme::VOID, 220));

    let modal = body_rect.shrink2(Vec2::new(48.0, 26.0));
    ui.painter().rect_filled(modal, CornerRadius::same(4), theme::CARD);
    ui.painter().rect_stroke(modal, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);

    let hdr = Rect::from_min_size(modal.min, Vec2::new(modal.width(), HEADER_H));
    ui.painter().rect_filled(hdr, CornerRadius::same(3), theme::CARD_HEADER);
    let _ = zerosize_ui::paint_tracked(ui.painter(), Pos2::new(hdr.left() + PAD, hdr.center().y), Align2::LEFT_CENTER, list.title, Type::BUTTON, theme::INK);

    let close_r = Rect::from_center_size(Pos2::new(hdr.right() - PAD - CLOSE_W / 2.0, hdr.center().y), Vec2::new(CLOSE_W, metrics::BUTTON_H));
    let close_resp = ui.interact(close_r, ui.scope_id().with("picker_close"), Sense::click());
    let close_color = if close_resp.hovered() { theme::INK } else { theme::INK_SEC };
    Icon::Close.paint(ui.painter(), close_r.center(), close_color);
    let click_in_dialog = scrim.interact_pointer_pos().is_some_and(|p| modal.contains(p));
    if close_resp.clicked() || (scrim.clicked() && !click_in_dialog) {
        return Some(Picked::Close);
    }

    let search_r = Rect::from_min_size(Pos2::new(modal.left() + PAD, hdr.bottom() + GAP), Vec2::new(modal.width() - 2.0 * PAD, metrics::FIELD_H));
    ui.painter().rect_filled(search_r, CornerRadius::same(2), theme::TELEMETRY);
    ui.painter().rect_stroke(search_r, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE), StrokeKind::Inside);
    let mut s_ui = ui.new_child(egui::UiBuilder::new().max_rect(search_r.shrink2(Vec2::new(PAD, metrics::SPACE_2))));
    s_ui.add(
        egui::TextEdit::singleline(search)
            .frame(egui::Frame::NONE)
            .font(Type::VALUE_SM.font())
            .hint_text("Filter…")
            .text_color(theme::INK)
            .desired_width(search_r.width() - 2.0 * PAD),
    );

    let q = search.trim().to_ascii_lowercase();
    let list_r = Rect::from_min_max(Pos2::new(modal.left() + PAD, search_r.bottom() + GAP), Pos2::new(modal.right() - PAD, modal.bottom() - PAD));
    let mut l_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_r));
    l_ui.set_clip_rect(list_r);

    let rows = (list.rows)(&q);
    let mut chosen = None;
    let row_h = ROW_H;
    let col_w = (list_r.width() - metrics::SPACE_4) * 0.5;
    egui::ScrollArea::vertical().id_salt(("vxt_picker_scroll", list.salt)).max_height(list_r.height()).show_rows(&mut l_ui, row_h, rows.len(), |ui, range| {
        for r in range {
            let (rr, _) = ui.allocate_exact_size(Vec2::new(list_r.width() - metrics::SPACE_3, row_h), Sense::hover());
            match &rows[r] {
                PickerRow::Heading(text) => {
                    let _ = zerosize_ui::paint_tracked(ui.painter(), Pos2::new(rr.left() + CELL_PAD, rr.center().y), Align2::LEFT_CENTER, text, Type::CAPTION, theme::INK_SEC);
                }
                PickerRow::Pair(cells) => {
                    for (c, cell_item) in cells.iter().enumerate() {
                        let Some((val, lbl)) = cell_item else { continue };
                        let cell = Rect::from_min_size(Pos2::new(rr.left() + c as f32 * (col_w + CELL_GAP), rr.top() + 2.0), Vec2::new(col_w, row_h - 4.0));
                        let resp = ui.interact(cell, ui.scope_id().with(("pick_it", *val)), Sense::click());
                        let sel = *val == list.current;
                        if resp.hovered() || sel {
                            ui.painter().rect_filled(cell, CornerRadius::same(2), if sel { theme::ELEVATED } else { theme::HOVER });
                        }
                        if sel {
                            ui.painter().rect_stroke(cell, CornerRadius::same(2), Stroke::new(1.0_f32, theme::ACCENT), StrokeKind::Inside);
                        }
                        let _ = zerosize_ui::paint_tracked(&ui.painter().with_clip_rect(cell.shrink2(Vec2::new(CELL_PAD, 0.0))), Pos2::new(cell.left() + CELL_PAD, cell.center().y), Align2::LEFT_CENTER, lbl, Type::VALUE_SM, theme::INK);
                        if resp.clicked() {
                            chosen = Some(Picked::Value(*val));
                        }
                    }
                }
            }
        }
    });
    chosen
}

/// Geometry of the picker: the header and close button, the gaps between the header, the search field
/// and the list, the padding inside a cell and the rows of the list (the kit's sizes, doubled).
const HEADER_H: f32 = 56.0;
const PAD: f32 = metrics::SPACE_6;
const GAP: f32 = metrics::SPACE_3;
const CLOSE_W: f32 = 40.0;
const ROW_H: f32 = 44.0;
const CELL_PAD: f32 = metrics::SPACE_3;
const CELL_GAP: f32 = metrics::SPACE_2;

/// One row of a picker's list: a heading over a group, or up to two entries side by side.
pub(super) enum PickerRow {
    Heading(&'static str),
    Pair([Option<(u16, String)>; 2]),
}

/// The rows of the list for `picker`, filtered by the lower-case query `q`.
fn picker_rows(picker: ActivePicker, catalog: Option<&SynthCatalog>, q: &str) -> Vec<PickerRow> {
    match picker {
        ActivePicker::MatrixSource { .. } => section_rows(page_matrix::source_sections(q)),
        ActivePicker::MatrixDest { .. } => section_rows(page_matrix::dest_sections(q)),
        ActivePicker::PcmWave { .. }
        | ActivePicker::AnalogWave { .. }
        | ActivePicker::MfxType
        | ActivePicker::ChorusType
        | ActivePicker::ReverbType
        | ActivePicker::CosmType { .. } => pair_rows(picker_items(picker, catalog, q)),
    }
}

/// Each group as its heading (when it has one) and its entries two to a row.
fn section_rows(sections: Vec<Section>) -> Vec<PickerRow> {
    let mut rows = Vec::new();
    for section in sections {
        if let Some(heading) = section.heading {
            rows.push(PickerRow::Heading(heading));
        }
        rows.extend(pair_rows(section.items));
    }
    rows
}

/// The entries two to a row.
pub(super) fn pair_rows(items: Vec<(u16, String)>) -> Vec<PickerRow> {
    let mut rows = Vec::with_capacity(items.len().div_ceil(2));
    let mut it = items.into_iter();
    while let Some(first) = it.next() {
        let second = it.next();
        rows.push(PickerRow::Pair([Some(first), second]));
    }
    rows
}

/// The entries of the wave, effect and COSM type pickers, filtered by the lower-case query `q`. Each is
/// its value and its label. The matrix pickers list their sections instead (see [`picker_rows`]).
pub(super) fn picker_items(picker: ActivePicker, catalog: Option<&SynthCatalog>, q: &str) -> Vec<(u16, String)> {
    match picker {
        ActivePicker::MatrixSource { .. } | ActivePicker::MatrixDest { .. } => Vec::new(),
        ActivePicker::AnalogWave { .. } => numbered(ANALOG_WAVES, 1, q),
        ActivePicker::MfxType => numbered(MFX_TYPES, 0, q),
        ActivePicker::ChorusType => numbered(CHORUS_TYPES, 0, q),
        ActivePicker::ReverbType => numbered(REVERB_TYPES, 0, q),
        ActivePicker::CosmType { .. } => numbered(COSM_TYPES, 0, q),
        ActivePicker::PcmWave { .. } => {
            let mut v = vec![(0u16, "000: OFF".to_owned())];
            if let Some(cat) = catalog {
                for w in &cat.waves {
                    let s = format!("{:03}: {}", w.index, w.name);
                    if q.is_empty() || s.to_ascii_lowercase().contains(q) {
                        v.push((w.index, s));
                    }
                }
            }
            v
        }
    }
}

/// A named table as its entries: each label is its index from `first` and its name, and its value is
/// the index. Filtered by the lower-case query `q`.
pub(super) fn numbered<S: std::fmt::Display>(names: &[S], first: usize, q: &str) -> Vec<(u16, String)> {
    let digits = if names.len() > 99 { 3 } else { 2 };
    names
        .iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let s = format!("{:0digits$}: {name}", i + first);
            (q.is_empty() || s.to_ascii_lowercase().contains(q)).then_some((i as u16, s))
        })
        .collect()
}

/// Apply a choice made in the picker: the list's value, written by the page's own writer (local copy
/// and `SysEx`), and the list closes.
pub(super) fn commit(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, picker: ActivePicker, val: u16) {
    let bytes = match picker {
        ActivePicker::PcmWave { osc2 } => page_osc::pcm_wave_write(state, osc2, val),
        ActivePicker::AnalogWave { osc2 } => page_osc::ana_wave_write(state, osc2, val as u8),
        ActivePicker::MfxType => page_fx::write_fx(state, Fx::Mfx, Field::Type, i32::from(val)),
        ActivePicker::ChorusType => page_fx::write_fx(state, Fx::Chorus, Field::Type, i32::from(val)),
        ActivePicker::ReverbType => page_fx::write_fx(state, Fx::Reverb, Field::Type, i32::from(val)),
        ActivePicker::CosmType { cosm2 } => page_filter::write_cosm_type(state, cosm2, val as u8),
        ActivePicker::MatrixSource { slot } => page_matrix::write(state, usize::from(slot), MatrixField::Source, i32::from(val)),
        ActivePicker::MatrixDest { slot, second } => {
            let field = if second { MatrixField::Dest2 } else { MatrixField::Dest1 };
            page_matrix::write(state, usize::from(slot), field, i32::from(val))
        }
    };
    state.emit(actions, bytes);
    state.picker = None;
}
