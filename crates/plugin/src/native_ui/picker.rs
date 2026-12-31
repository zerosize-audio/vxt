//! Colour and layout of the HD editor's floating picker: a scrim over the body with a list to choose
//! from. The list is PCM waveforms, MFX types, or a MATRIX slot's source or destination. Each kind of
//! picker keeps its own scroll position, so a list opened after another starts at its top.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "picker rows are small indices into the wave and effect tables"
)]

use nih_plug_egui::egui::{self, Align2, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use vxt_engine::synth_state::{MFX_TYPES, MatrixField, SynthCatalog, addr_zone, dt1_nib4_u16, dt1_u7};
use zerosize_ui::{Icon, Type, metrics};

use super::page_matrix::{self, Section};
use super::theme::{self, with_alpha};
use super::{ActivePicker, NativeAction, NativeUiState};

/// Crisp obsidian overlay picker for PCM waveforms or 42 MFX types.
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
    let mut close = false;
    let mut chosen: Option<u16> = None;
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
            picker_layer(&mut layer, body_rect, state, catalog, picker, &mut close, &mut chosen);
        });
    if close {
        state.picker = None;
    }
    if let Some(val) = chosen {
        commit(state, actions, picker, val);
    }
}

/// Paint and handle the picker inside its layer. Sets `close` or `chosen` instead of changing the state.
fn picker_layer(
    ui: &mut egui::Ui,
    body_rect: Rect,
    state: &mut NativeUiState,
    catalog: Option<&SynthCatalog>,
    picker: ActivePicker,
    close: &mut bool,
    chosen: &mut Option<u16>,
) {
    // Scrim backdrop: it takes drags and clicks over the whole body. Registered before the dialog's own
    // widgets, so those win on the dialog's area.
    let scrim = ui.interact(body_rect, ui.scope_id().with("picker_scrim"), Sense::click_and_drag());
    ui.painter().rect_filled(body_rect, CornerRadius::ZERO, with_alpha(theme::VOID, 220));

    let modal = body_rect.shrink2(Vec2::new(48.0, 26.0));
    ui.painter().rect_filled(modal, CornerRadius::same(4), theme::CARD);
    ui.painter().rect_stroke(modal, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);

    let hdr = Rect::from_min_size(modal.min, Vec2::new(modal.width(), HEADER_H));
    ui.painter().rect_filled(hdr, CornerRadius::same(3), theme::CARD_HEADER);
    let title = match picker {
        ActivePicker::PcmWave { osc2 } => if osc2 { "SELECT OSC 2 PCM WAVEFORM" } else { "SELECT OSC 1 PCM WAVEFORM" }.to_owned(),
        ActivePicker::MfxType => "SELECT MFX TYPE (42 EFFECTS)".to_owned(),
        ActivePicker::MatrixSource { slot } => format!("SELECT SOURCE · CONTROL {}", slot + 1),
        ActivePicker::MatrixDest { slot, second } => format!("SELECT DESTINATION {} · CONTROL {}", if second { 2 } else { 1 }, slot + 1),
    };
    let _ = zerosize_ui::paint_tracked(ui.painter(), Pos2::new(hdr.left() + PAD, hdr.center().y), Align2::LEFT_CENTER, &title, Type::BUTTON, theme::INK);

    let close_r = Rect::from_center_size(Pos2::new(hdr.right() - PAD - CLOSE_W / 2.0, hdr.center().y), Vec2::new(CLOSE_W, metrics::BUTTON_H));
    let close_resp = ui.interact(close_r, ui.scope_id().with("picker_close"), Sense::click());
    let close_color = if close_resp.hovered() { theme::INK } else { theme::INK_SEC };
    Icon::Close.paint(ui.painter(), close_r.center(), close_color);
    let click_in_dialog = scrim.interact_pointer_pos().is_some_and(|p| modal.contains(p));
    if close_resp.clicked() || (scrim.clicked() && !click_in_dialog) {
        *close = true;
        return;
    }

    let search_r = Rect::from_min_size(Pos2::new(modal.left() + PAD, hdr.bottom() + GAP), Vec2::new(modal.width() - 2.0 * PAD, metrics::FIELD_H));
    ui.painter().rect_filled(search_r, CornerRadius::same(2), theme::TELEMETRY);
    ui.painter().rect_stroke(search_r, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE), StrokeKind::Inside);
    let mut s_ui = ui.new_child(egui::UiBuilder::new().max_rect(search_r.shrink2(Vec2::new(PAD, metrics::SPACE_2))));
    s_ui.add(
        egui::TextEdit::singleline(&mut state.picker_search)
            .frame(egui::Frame::NONE)
            .font(Type::VALUE_SM.font())
            .hint_text("Filter…")
            .text_color(theme::INK)
            .desired_width(search_r.width() - 2.0 * PAD),
    );

    let q = state.picker_search.trim().to_ascii_lowercase();
    let list_r = Rect::from_min_max(Pos2::new(modal.left() + PAD, search_r.bottom() + GAP), Pos2::new(modal.right() - PAD, modal.bottom() - PAD));
    let mut l_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_r));
    l_ui.set_clip_rect(list_r);

    let rows = picker_rows(picker, catalog, &q);

    let current = match picker {
        ActivePicker::PcmWave { osc2 } => {
            let zs = &state.local.zones[usize::from(state.active_zone)];
            if osc2 { zs.osc2.wave_num } else { zs.osc1.wave_num }
        }
        ActivePicker::MfxType => u16::from(state.local.mfx_type),
        ActivePicker::MatrixSource { slot } => state.local.matrix.get(usize::from(slot)).map_or(0, |m| u16::from(m.source)),
        ActivePicker::MatrixDest { slot, second } => {
            state.local.matrix.get(usize::from(slot)).map_or(0, |m| u16::from(if second { m.dest2 } else { m.dest1 }))
        }
    };

    let row_h = ROW_H;
    let col_w = (list_r.width() - metrics::SPACE_4) * 0.5;
    egui::ScrollArea::vertical().id_salt(("vxt_picker_scroll", picker)).max_height(list_r.height()).show_rows(&mut l_ui, row_h, rows.len(), |ui, range| {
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
                        let sel = *val == current;
                        if resp.hovered() || sel {
                            ui.painter().rect_filled(cell, CornerRadius::same(2), if sel { theme::ELEVATED } else { theme::HOVER });
                        }
                        if sel {
                            ui.painter().rect_stroke(cell, CornerRadius::same(2), Stroke::new(1.0_f32, theme::ACCENT), StrokeKind::Inside);
                        }
                        let _ = zerosize_ui::paint_tracked(&ui.painter().with_clip_rect(cell.shrink2(Vec2::new(CELL_PAD, 0.0))), Pos2::new(cell.left() + CELL_PAD, cell.center().y), Align2::LEFT_CENTER, lbl, Type::VALUE_SM, theme::INK);
                        if resp.clicked() {
                            *chosen = Some(*val);
                        }
                    }
                }
            }
        }
    });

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
enum PickerRow {
    Heading(&'static str),
    Pair([Option<(u16, String)>; 2]),
}

/// The rows of the list for `picker`, filtered by the lower-case query `q`.
fn picker_rows(picker: ActivePicker, catalog: Option<&SynthCatalog>, q: &str) -> Vec<PickerRow> {
    match picker {
        ActivePicker::MatrixSource { .. } => section_rows(page_matrix::source_sections(q)),
        ActivePicker::MatrixDest { .. } => section_rows(page_matrix::dest_sections(q)),
        ActivePicker::PcmWave { .. } | ActivePicker::MfxType => pair_rows(picker_items(picker, catalog, q)),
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
fn pair_rows(items: Vec<(u16, String)>) -> Vec<PickerRow> {
    let mut rows = Vec::with_capacity(items.len().div_ceil(2));
    let mut it = items.into_iter();
    while let Some(first) = it.next() {
        let second = it.next();
        rows.push(PickerRow::Pair([Some(first), second]));
    }
    rows
}

/// The entries of the PCM wave and MFX type pickers, filtered by the lower-case query `q`. Each is
/// its value and its label.
pub(super) fn picker_items(picker: ActivePicker, catalog: Option<&SynthCatalog>, q: &str) -> Vec<(u16, String)> {
    match picker {
        ActivePicker::MatrixSource { .. } | ActivePicker::MatrixDest { .. } => Vec::new(),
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
        ActivePicker::MfxType => MFX_TYPES
            .iter()
            .enumerate()
            .filter_map(|(i, &name)| {
                let s = format!("{i:02}: {name}");
                (q.is_empty() || s.to_ascii_lowercase().contains(q)).then_some((i as u16, s))
            })
            .collect(),
    }
}

/// Apply a choice made in the picker: the PCM wave of an oscillator or the MFX type, sent as `SysEx`.
fn commit(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, picker: ActivePicker, val: u16) {
    let z = state.active_zone;
    match picker {
        ActivePicker::PcmWave { osc2 } => {
            let dd = if osc2 { 0x34 } else { 0x00 };
            if osc2 {
                state.local.zones[usize::from(z)].osc2.wave_num = val;
            } else {
                state.local.zones[usize::from(z)].osc1.wave_num = val;
            }
            state.emit(actions, dt1_nib4_u16(addr_zone(z, 0x28 + dd), val));
        }
        ActivePicker::MfxType => {
            state.local.mfx_type = val as u8;
            state.emit(actions, dt1_u7([0x10, 0x00, 0x02, 0x00], val as u8));
        }
        ActivePicker::MatrixSource { slot } => {
            let bytes = page_matrix::write(state, usize::from(slot), MatrixField::Source, i32::from(val));
            state.emit(actions, bytes);
        }
        ActivePicker::MatrixDest { slot, second } => {
            let field = if second { MatrixField::Dest2 } else { MatrixField::Dest1 };
            let bytes = page_matrix::write(state, usize::from(slot), field, i32::from(val));
            state.emit(actions, bytes);
        }
    }
    state.picker = None;
}
