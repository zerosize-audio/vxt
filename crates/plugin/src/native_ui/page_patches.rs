//! PATCHES page: the patches as a named list, 64 per page in 4 columns × 16 rows. Each entry is its
//! three-digit number and its name. The loaded patch is orange, the hovered one lights up with a
//! faint background, and the header shows the hovered patch's name (otherwise the loaded one's).
//! Small page tabs select each block of 64, the search field narrows the list to matching patches
//! and a click loads the patch exactly as the old list did (`NativeUiState::select_patch`).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "patch grid geometry operates on bounded 1200 x 780 point coordinates"
)]

use nih_plug_egui::egui::{self, Align2, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use vxt_engine::synth_state::SynthCatalog;
use zerosize_ui::metrics::{BUTTON_H, FIELD_H, SPACE_4};
use zerosize_ui::{Type, paint_tracked};

use super::kit;
use super::theme::{self, font_ui_bold};
use super::{NativeAction, NativeUiState};

/// Patches per page: a 4 × 16 list.
const PER_PAGE: usize = 64;
/// Patch count when no catalog is loaded.
const FALLBACK_PATCHES: usize = 512;
/// Top of the list, relative to the page's top edge: below the page tabs.
const GRID_Y: f32 = 136.0;
/// Width of the search field, top right.
const SEARCH_W: f32 = 320.0;

/// Draw the PATCHES page inside `rect` (the 1200 × 780 body).
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());

    // Search field, top right
    let search_r = Rect::from_min_size(Pos2::new(right - SEARCH_W, top), Vec2::new(SEARCH_W, FIELD_H));
    draw_search(ui, search_r, state);

    let query = state.patch_search.trim().to_ascii_lowercase();
    let searching = !query.is_empty();
    let total = catalog.map_or(FALLBACK_PATCHES, |c| c.patches.len().max(1));
    let matches: Vec<u16> = if searching {
        (0..total as u16).filter(|&p| matches_query(catalog, p, &query)).collect()
    } else {
        Vec::new()
    };
    let item_count = if searching { matches.len() } else { total };
    let pages = item_count.div_ceil(PER_PAGE).max(1);

    // Page tabs, one per block of 64; the page follows the loaded patch when it changes
    let page_id = ui.scope_id().with("patch_page");
    let stored: Option<(usize, u16)> = ui.data(|d| d.get_temp(page_id));
    let mut page = match stored {
        Some((p, last)) if last == state.local.patch_num || searching => p,
        _ => usize::from(state.local.patch_num) / PER_PAGE,
    };
    page = page.min(pages - 1);
    let labels: Vec<String> = (0..pages)
        .map(|i| {
            let first = i * PER_PAGE + 1;
            let last = ((i + 1) * PER_PAGE).min(item_count).max(first);
            format!("{first:03}–{last:03}")
        })
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    if let Some(i) = kit::segment(ui, "patch_page", Pos2::new(left, top + 104.0), &label_refs, page, Type::SEGMENT) {
        page = i;
    }
    ui.data_mut(|d| d.insert_temp(page_id, (page, state.local.patch_num)));

    // The named list: 4 × 16 patches of this page, each a number then its name
    let start = page * PER_PAGE;
    let end = (start + PER_PAGE).min(item_count);
    let shown: Vec<u16> = if searching { matches[start..end].to_vec() } else { (start..end).map(|i| i as u16).collect() };
    let entries: Vec<(String, Option<String>)> = shown.iter().map(|&p| (format!("{:03}", p + 1), Some(patch_name(catalog, p)))).collect();
    let loaded = shown.iter().position(|&p| p == state.local.patch_num);
    let grid = Rect::from_min_max(Pos2::new(left, top + GRID_Y), Pos2::new(right, bottom - SPACE_4));
    let (hover_k, click_k) = kit::patch_list(ui, "patch_cell", grid, &entries, loaded);
    let hovered: Option<u16> = hover_k.map(|k| shown[k]);
    let picked: Option<u16> = click_k.map(|k| shown[k]);

    // Header: the hovered patch's name, otherwise the loaded one; a caption under it
    let painter = ui.painter().clone();
    let name_r = Rect::from_min_max(Pos2::new(left, top), Pos2::new(search_r.left() - SPACE_4 * 2.0, top + 56.0));
    let (name, caption) = if let Some(p) = hovered {
        (patch_name(catalog, p), format!("PATCH {:03}  •  CLICK TO LOAD", p + 1))
    } else {
        let loaded = if state.local.patch_name.is_empty() { "Init Patch".to_owned() } else { state.local.patch_name.clone() };
        let caption = if searching {
            format!("{} MATCHES", matches.len())
        } else {
            format!("LOADED {:03}  •  {} PATCHES", state.local.patch_num + 1, total)
        };
        (loaded, caption)
    };
    let (shown_name, style) = zerosize_ui::text::fit(&painter, Type::TITLE, &name, name_r.width(), 32.0);
    paint_tracked(&painter, Pos2::new(name_r.left(), top + 28.0), Align2::LEFT_CENTER, &shown_name, style, theme::INK);
    paint_tracked(&painter, Pos2::new(name_r.left(), top + 72.0), Align2::LEFT_CENTER, &caption, Type::CAPTION, theme::INK_SEC);

    if let Some(p) = picked {
        pick(state, actions, catalog, p);
    }
}

/// Load patch `patch` (0-based) on the synth: the same Bank Select and Program Change as the old list.
pub(crate) fn pick(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, catalog: Option<&SynthCatalog>, patch: u16) {
    state.select_patch(actions, patch, catalog);
}

fn patch_name(catalog: Option<&SynthCatalog>, patch: u16) -> String {
    catalog
        .and_then(|c| c.patches.get(usize::from(patch)))
        .map_or_else(|| format!("Patch {:03}", patch + 1), |entry| entry.name.clone())
}

/// Search matches by name or by the three-digit number (the old search rule).
fn matches_query(catalog: Option<&SynthCatalog>, patch: u16, query: &str) -> bool {
    let number = format!("{:03}", patch + 1);
    number.contains(query) || patch_name(catalog, patch).to_ascii_lowercase().contains(query)
}

fn draw_search(ui: &mut egui::Ui, r: Rect, state: &mut NativeUiState) {
    ui.painter().rect_stroke(r, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
    let clear_w = if state.patch_search.is_empty() { 0.0 } else { BUTTON_H * 0.6 };
    let mut field = ui.new_child(egui::UiBuilder::new().max_rect(r.shrink2(Vec2::new(SPACE_4 * 0.75, SPACE_4 * 0.5))));
    field.add(
        egui::TextEdit::singleline(&mut state.patch_search)
            .frame(egui::Frame::NONE)
            .font(Type::VALUE_SM.font())
            .hint_text("SEARCH PATCHES")
            .text_color(theme::INK)
            .desired_width(r.width() - SPACE_4 * 1.5 - clear_w),
    );
    if !state.patch_search.is_empty() {
        let clear = Rect::from_min_max(Pos2::new(r.right() - BUTTON_H * 0.6, r.top()), r.max);
        let resp = ui.interact(clear, ui.scope_id().with("patch_clear"), Sense::click());
        let color = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        ui.painter().text(clear.center(), Align2::CENTER_CENTER, "×", font_ui_bold(ui.painter(), 18.0), color);
        if resp.clicked() {
            state.patch_search.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::synth_state::midi_select_patch;

    /// A click on a patch sends the same Bank Select + Program Change as the old list: the patch
    /// byte pair from `midi_select_patch`, and the loaded patch number follows.
    #[test]
    fn a_patch_click_sends_the_same_bank_select_and_program_change_as_the_old_list() {
        let mut st = NativeUiState::default();
        let mut actions = Vec::new();
        pick(&mut st, &mut actions, None, 131);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            NativeAction::MidiRaw(bytes) => assert_eq!(bytes, &midi_select_patch(131)),
            other => panic!("expected a MIDI message, got {other:?}"),
        }
        assert_eq!(st.local.patch_num, 131);
    }

    #[test]
    fn search_matches_names_and_numbers() {
        assert!(matches_query(None, 0, "001"));
        assert!(matches_query(None, 130, "131"));
        assert!(!matches_query(None, 130, "patch 200"));
        assert!(matches_query(None, 2, "patch 003"));
    }
}
