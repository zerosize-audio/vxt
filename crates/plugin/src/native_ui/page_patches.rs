//! PATCHES page: the patches as a named list, 64 per page in 4 columns × 16 rows. Each entry is its
//! three-digit number and its name. The loaded patch is orange, the hovered one lights up with a
//! faint background, and the header shows the hovered patch's name (otherwise the loaded one's).
//! Small page tabs select each block of 64, the search field narrows the list to matching patches
//! and a click loads the patch exactly as the old list did (`NativeUiState::select_patch`).
//!
//! The category button narrows the list to one category (kept while the editor is closed). SAVE PATCH
//! writes the sound being edited into a slot under a name: the title becomes the name field, and a click
//! in the list picks the slot (`save_patch`).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "patch grid geometry operates on bounded 1200 x 780 point coordinates"
)]

use std::time::Instant;

use nih_plug_egui::egui::{self, Align2, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use vxt_engine::patch_save::VSYNTH_NAME_LEN;
use vxt_engine::synth_state::{CATEGORIES, SynthCatalog};
use zerosize_ui::metrics::{BUTTON_H, FIELD_H, SPACE_4};
use zerosize_ui::{Type, paint_tracked};

use super::kit;
use super::save_patch::{self, Charset, Labels, usable};
use super::theme::{self, font_ui_bold};
use super::{ActivePicker, NativeAction, NativeUiState};

/// Patches per page: a 4 × 16 list.
const PER_PAGE: usize = 64;
/// Patch count when no catalog is loaded.
const FALLBACK_PATCHES: usize = 512;
/// Top of the list, relative to the page's top edge: below the page tabs.
const GRID_Y: f32 = 136.0;
/// Width of the search field, top right.
const SEARCH_W: f32 = 320.0;
/// Top of the row of buttons (CATEGORY, SAVE PATCH, or CANCEL and SAVE), below the search field.
const BUTTON_ROW_Y: f32 = 52.0;
/// Width of the category button, left of SAVE PATCH.
const CATEGORY_W: f32 = 260.0;
/// The header's name row: its height, and the caption under it.
const NAME_H: f32 = 56.0;
const CAPTION_Y: f32 = 72.0;

/// Draw the PATCHES page inside `rect` (the 1200 × 780 body).
pub fn draw(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, catalog: Option<&SynthCatalog>, actions: &mut Vec<NativeAction>) {
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let now = Instant::now();

    // The save screen's keys, unless a picker is open over the page. Before the search field is drawn: it
    // gives up the focus on Enter, and the key would then look like the save screen's.
    if state.save.is_open()
        && state.picker.is_none()
        && let Some(press) = save_patch::keys(ui, "patch")
    {
        state.save.press(press, now, actions);
    }

    // Search field, top right
    let search_r = Rect::from_min_size(Pos2::new(right - SEARCH_W, top), Vec2::new(SEARCH_W, FIELD_H));
    draw_search(ui, search_r, state);

    let query = state.patch_search.trim().to_ascii_lowercase();
    let searching = !query.is_empty();
    let category = state.patch_category;
    let filtering = searching || category.is_some();
    let total = catalog.map_or(FALLBACK_PATCHES, |c| c.patches.len().max(1));
    let matches: Vec<u16> = if filtering {
        (0..total as u16)
            .filter(|&p| in_category(catalog, p, category) && (!searching || matches_query(catalog, p, &query)))
            .collect()
    } else {
        Vec::new()
    };
    let item_count = if filtering { matches.len() } else { total };
    let pages = item_count.div_ceil(PER_PAGE).max(1);
    let loaded = state.local.patch_num;

    // Page tabs, one per block of 64. The page follows the loaded patch when it changes, and starts at the
    // first page when the filter changes.
    let page_id = ui.scope_id().with("patch_page");
    let stored: Option<(usize, u16, Option<u8>, String)> = ui.data(|d| d.get_temp(page_id));
    let same_filter = matches!(&stored, Some((_, _, cat, q)) if *cat == category && *q == query);
    let mut page = match stored {
        Some((p, last, _, _)) if same_filter && (last == loaded || filtering) => p,
        _ if filtering => 0,
        _ => usize::from(loaded) / PER_PAGE,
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
    ui.data_mut(|d| d.insert_temp(page_id, (page, loaded, category, query.clone())));

    // The buttons of the header's row: the category and SAVE PATCH, or CANCEL and SAVE in save mode
    let save_r = save_patch::button_rect(right, top + BUTTON_ROW_Y, 0);
    let can_save = state.has_state && !state.is_random_running() && state.awaited_patch_at(now).is_none();
    if state.save.is_open() {
        let can_save_name = usable(&state.save.name);
        if let Some(press) = save_patch::buttons(ui, right, top + BUTTON_ROW_Y, &state.save, can_save_name) {
            state.save.press(press, now, actions);
        }
        // The category the sound is saved in, left of the two buttons
        let category_r = Rect::from_min_size(
            Pos2::new(right - 2.0 * (save_patch::BUTTON_W + save_patch::BUTTON_GAP) - CATEGORY_W, top + BUTTON_ROW_Y),
            Vec2::new(CATEGORY_W, BUTTON_H),
        );
        let label = state.save.category.map_or_else(String::new, category_name);
        if kit::outline_button(ui, "save_category", category_r, &label, !state.save.is_waiting()) {
            state.open_picker(ActivePicker::SaveCategory);
        }
    } else {
        let category_r = Rect::from_min_size(
            Pos2::new(save_r.left() - save_patch::BUTTON_GAP - CATEGORY_W, top + BUTTON_ROW_Y),
            Vec2::new(CATEGORY_W, BUTTON_H),
        );
        let category_label = category.map_or_else(|| "ALL CATEGORIES".to_owned(), category_name);
        if kit::outline_button(ui, "patch_category", category_r, &category_label, true) {
            state.open_picker(ActivePicker::PatchCategory);
        }
        if save_patch::save_patch_button(ui, save_r, can_save && !state.save.is_open()) {
            state.save.open(loaded, &state.local.patch_name, Charset::Ascii, VSYNTH_NAME_LEN);
            state.save.category = Some(state.local.category);
        }
    }

    // The named list: 4 × 16 patches of this page, each a number then its name
    let start = page * PER_PAGE;
    let end = (start + PER_PAGE).min(item_count);
    let shown: Vec<u16> = if filtering { matches[start..end].to_vec() } else { (start..end).map(|i| i as u16).collect() };
    let entries: Vec<(String, Option<String>)> = shown.iter().map(|&p| (format!("{:03}", p + 1), Some(patch_name(catalog, p)))).collect();
    let save_open = state.save.is_open();
    let loaded_k = shown.iter().position(|&p| p == loaded);
    let target_k = if save_open { shown.iter().position(|&p| p == state.save.target) } else { None };
    let grid = Rect::from_min_max(Pos2::new(left, top + GRID_Y), Pos2::new(right, bottom - SPACE_4));
    let (hover_k, click_k) = kit::patch_list(ui, "patch_cell", grid, &entries, loaded_k, target_k);
    let hovered: Option<u16> = hover_k.map(|k| shown[k]);
    let picked: Option<u16> = click_k.map(|k| shown[k]);

    // Header: the title, and a caption under it
    let painter = ui.painter().clone();
    let name_r = Rect::from_min_max(Pos2::new(left, top), Pos2::new(search_r.left() - SPACE_4 * 2.0, top + NAME_H));
    let caption_pos = Pos2::new(left, top + CAPTION_Y);
    if save_open {
        let labels = save_labels(catalog, loaded, state.save.target);
        save_patch::title(ui, "patch", save_patch::field_rect(name_r), &mut state.save, &labels, Type::TITLE);
        let (caption, color) = state.save.caption(&labels);
        paint_tracked(&painter, caption_pos, Align2::LEFT_CENTER, &caption, Type::CAPTION, color);
    } else {
        let (name, caption) = if let Some(p) = hovered {
            (patch_name(catalog, p), format!("PATCH {:03}  •  CLICK TO LOAD", p + 1))
        } else {
            let shown_name = if state.local.patch_name.is_empty() { "Init Patch".to_owned() } else { state.local.patch_name.clone() };
            (shown_name, status_caption(state, item_count, searching, category, total))
        };
        let (shown_name, style) = zerosize_ui::text::fit(&painter, Type::TITLE, &name, name_r.width(), 32.0);
        paint_tracked(&painter, Pos2::new(name_r.left(), top + 28.0), Align2::LEFT_CENTER, &shown_name, style, theme::INK);
        paint_tracked(&painter, caption_pos, Align2::LEFT_CENTER, &caption, Type::CAPTION, theme::INK_SEC);
    }

    if let Some(p) = picked {
        if save_open {
            state.save.pick(p);
        } else {
            pick(state, actions, catalog, p);
        }
    }
}

/// The header's caption in list mode: the save's result for a few seconds, then what the list shows.
fn status_caption(state: &NativeUiState, item_count: usize, searching: bool, category: Option<u8>, total: usize) -> String {
    if let Some(slot) = state.save.saved_into() {
        return format!("SAVED INTO {:03}", slot + 1);
    }
    if item_count == 0 {
        return "NO PATCHES MATCH".to_owned();
    }
    match (category, searching) {
        (Some(c), true) => format!("{item_count} MATCHES IN {}", category_name(c)),
        (Some(c), false) => format!("{item_count} IN {}", category_name(c)),
        (None, true) => format!("{item_count} MATCHES"),
        (None, false) => format!("LOADED {:03}  •  {total} PATCHES", state.local.patch_num + 1),
    }
}

/// The words of save mode for `target`: its slot, the name it holds and whether it is the loaded patch.
fn save_labels(catalog: Option<&SynthCatalog>, loaded: u16, target: u16) -> Labels {
    Labels {
        slot: format!("{:03}", target + 1),
        holds: patch_name(catalog, target),
        own: target == loaded,
        limit: VSYNTH_NAME_LEN,
        charset: Charset::Ascii,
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

/// The category's name as the button and the captions show it: capitals.
fn category_name(category: u8) -> String {
    CATEGORIES.get(usize::from(category)).map_or_else(String::new, |name| name.to_uppercase())
}

/// Whether `patch` is in `category`; every patch is, with no category chosen. A patch without a category
/// is in none.
fn in_category(catalog: Option<&SynthCatalog>, patch: u16, category: Option<u8>) -> bool {
    category.is_none_or(|c| catalog.and_then(|cat| cat.patches.get(usize::from(patch))).and_then(|e| e.category) == Some(c))
}

/// The rows of the category picker: ALL with every patch, then each category with its count. The
/// lower-case query `q` filters by name.
pub(crate) fn category_items(catalog: Option<&SynthCatalog>, q: &str) -> Vec<(u16, String)> {
    let count = |c: Option<u8>| catalog.map_or(0, |cat| cat.patches.iter().filter(|e| e.category == c).count());
    let total = catalog.map_or(FALLBACK_PATCHES, |cat| cat.patches.len());
    let mut items = Vec::new();
    if q.is_empty() || "all".contains(q) {
        items.push((0, format!("ALL  ({total})")));
    }
    for (i, name) in CATEGORIES.iter().enumerate() {
        if q.is_empty() || name.to_ascii_lowercase().contains(q) {
            let value = i as u16 + 1;
            items.push((value, format!("{}  ({})", name.to_uppercase(), count(Some(i as u8)))));
        }
    }
    items
}

/// The rows of the save screen's category list.
pub(crate) fn save_category_items(q: &str) -> Vec<(u16, String)> {
    (0..).zip(CATEGORIES).filter(|(_, name)| name.to_ascii_lowercase().contains(q)).map(|(i, name)| (i, name.to_uppercase())).collect()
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

/// The save screen and the category filter, driven through the page with the typed harness.
#[cfg(test)]
mod save_tests {
    use std::time::{Duration, Instant};

    use nih_plug_egui::egui::{Event, Key, Modifiers, Pos2, Rect, Vec2};
    use vxt_engine::patch_save::{PatchSave, PatchSaveResult};

    use super::*;
    use crate::native_ui::Page;
    use crate::native_ui::picker;
    use crate::native_ui::save_patch::Press;
    use crate::native_ui::tests::sample_state;
    use crate::native_ui::typed::harness::{Screen, click, text, texts};

    fn body() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 780.0))
    }

    fn catalog() -> SynthCatalog {
        sample_state().1
    }

    /// A loaded V-Synth on patch 1 (`Studio Patch 001`), with its catalog.
    fn loaded() -> (NativeUiState, SynthCatalog) {
        let (mut st, catalog) = sample_state();
        st.has_state = true;
        st.local.patch_num = 0;
        st.local.patch_name = "Studio Patch 001".into();
        st.page = Page::Patches;
        (st, catalog)
    }

    fn save_center() -> Pos2 {
        save_patch::button_rect(1200.0, BUTTON_ROW_Y, 0).center()
    }

    fn cancel_center() -> Pos2 {
        save_patch::button_rect(1200.0, BUTTON_ROW_Y, 1).center()
    }

    /// The centre of the list cell of entry `k` on the page.
    fn cell_center(k: usize) -> Pos2 {
        let grid = Rect::from_min_max(Pos2::new(0.0, GRID_Y), Pos2::new(1200.0, 780.0 - SPACE_4));
        let (cell_w, cell_h) = (grid.width() / 4.0, grid.height() / 16.0);
        Pos2::new(grid.left() + (k % 4) as f32 * cell_w + cell_w / 2.0, grid.top() + (k / 4) as f32 * cell_h + cell_h / 2.0)
    }

    fn enter() -> Event {
        Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    /// One frame of the PATCHES page: what it sent, and the text it painted.
    fn frame(screen: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, events: Vec<Event>) -> (Vec<NativeAction>, Vec<String>) {
        let (actions, out) = screen.frame_output(events, Modifiers::NONE, |ui| {
            let mut actions = Vec::new();
            draw(ui, body(), st, Some(catalog), &mut actions);
            actions
        });
        (actions, texts(&out))
    }

    /// A frame of the whole editor, for what ends save mode outside the page.
    fn editor_frame(screen: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, setup: bool) {
        let rect = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        screen.frame(Vec::new(), Modifiers::NONE, |ui| {
            let _ = crate::native_ui::draw(ui, rect, st, Some(catalog), true, setup);
        });
    }

    /// A click on `at`, after a frame in which the page is laid out: egui hit-tests against the last frame.
    fn tap(screen: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, at: Pos2) -> (Vec<NativeAction>, Vec<String>) {
        frame(screen, st, catalog, Vec::new());
        frame(screen, st, catalog, click(at, Modifiers::NONE))
    }

    fn open_save(screen: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog) {
        tap(screen, st, catalog, save_center());
        assert!(st.save.is_open(), "SAVE PATCH opens save mode");
    }

    #[test]
    fn the_vsynth_name_takes_twelve_printable_characters() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        assert_eq!(st.save.name, "Studio Patch", "the name is cut to twelve characters");
        frame(&mut screen, &mut st, &catalog, vec![text("ABCDEFGHIJKLMNOP")]);
        assert_eq!(st.save.name, "ABCDEFGHIJKL");
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "12 / 12"), "the count reads 12 / 12: {texts:?}");
    }

    #[test]
    fn typing_keeps_only_printable_ascii() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        frame(&mut screen, &mut st, &catalog, vec![text("ü~")]);
        assert!(st.save.name.chars().all(|c| matches!(c, ' '..='~')), "{:?}", st.save.name);
        assert!(!st.save.name.contains('ü'));
    }

    #[test]
    fn enter_in_the_search_field_saves_nothing() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, Pos2::new(1200.0 - SEARCH_W / 2.0, FIELD_H / 2.0));
        frame(&mut screen, &mut st, &catalog, vec![text("12")]);
        assert_eq!(st.patch_search, "12", "the search field has the focus");
        let (actions, _) = frame(&mut screen, &mut st, &catalog, vec![enter()]);
        assert!(actions.is_empty() && st.save.is_open() && !st.save.is_waiting(), "{actions:?}");
    }

    #[test]
    fn enter_in_the_name_saves() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        frame(&mut screen, &mut st, &catalog, vec![text("Mine")]);
        let (actions, _) = frame(&mut screen, &mut st, &catalog, vec![enter()]);
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 0, name, .. })] if name == "Mine"), "{actions:?}");
    }

    /// The save starts in the sound's own category, and the list on the save screen changes it.
    #[test]
    fn a_sound_is_saved_in_the_category_chosen() {
        let (mut st, catalog) = loaded();
        st.local.category = 3;
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        assert_eq!(st.save.category, Some(3));
        let at = Pos2::new(1200.0 - 2.0 * (save_patch::BUTTON_W + save_patch::BUTTON_GAP) - CATEGORY_W / 2.0, BUTTON_ROW_Y + BUTTON_H / 2.0);
        let (mut actions, _) = tap(&mut screen, &mut st, &catalog, at);
        assert_eq!(st.picker, Some(ActivePicker::SaveCategory));
        picker::commit(&mut st, &mut actions, ActivePicker::SaveCategory, 6);
        assert!(actions.is_empty() && st.picker.is_none());
        assert_eq!((st.save.category, st.patch_category), (Some(6), None), "the list's filter is another thing");
        let (actions, _) = tap(&mut screen, &mut st, &catalog, save_center());
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { category: Some(6), .. })]), "{actions:?}");
        st.patch_save_result(PatchSaveResult::Saved { slot: 0, selected: false }, Instant::now());
        assert_eq!(st.local.category, 6);
    }

    /// The selected name is marked in the grey of the value fields, and nothing of it leaves the frame.
    #[test]
    fn the_selected_name_is_grey_and_inside_its_frame() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        frame(&mut screen, &mut st, &catalog, Vec::new());
        let (_, out) = screen.frame_output(Vec::new(), Modifiers::NONE, |ui| draw(ui, body(), &mut st, Some(&catalog), &mut Vec::new()));
        let (clip, text) = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "Studio Patch" => Some((s.clip_rect, t.clone())),
                _ => None,
            })
            .expect("the name field");
        let colours: Vec<_> = text.galley.rows.iter().flat_map(|row| row.visuals.mesh.vertices.iter().map(|v| v.color)).collect();
        assert!(colours.contains(&theme::INK_MUTED), "no grey selection");
        assert!(!colours.contains(&egui::Visuals::dark().selection.bg_fill), "the default blue selection");
        let field = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, save_patch::TITLE_FIELD_H));
        assert!(field.contains_rect(clip), "{clip:?} is not inside {field:?}");
    }

    #[test]
    fn picking_a_target_does_not_load_it() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        let (actions, _) = tap(&mut screen, &mut st, &catalog, cell_center(11));
        assert_eq!(st.save.target, 11);
        assert!(actions.is_empty(), "no Program Change: {actions:?}");
        assert_eq!(st.local.patch_num, 0);
        assert!(st.save.is_open());
    }

    #[test]
    fn a_save_into_the_own_slot_is_sent_at_once() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        let (actions, _) = tap(&mut screen, &mut st, &catalog, save_center());
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 0, name, .. })] if name == "Studio Patch"), "{actions:?}");
        assert!(st.save.is_waiting());
    }

    #[test]
    fn a_save_into_another_slot_asks_and_enter_does_not_confirm() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, cell_center(11));
        let (actions, _) = tap(&mut screen, &mut st, &catalog, save_center());
        assert!(actions.is_empty(), "no save before the replacement is asked for");
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "REPLACE 012 STUDIO PATCH 012?"), "{texts:?}");
        let (actions, _) = frame(&mut screen, &mut st, &catalog, vec![enter()]);
        assert!(actions.is_empty(), "Enter never confirms the replacement");
        assert!(st.save.is_open());
        let (actions, texts) = tap(&mut screen, &mut st, &catalog, cancel_center());
        assert!(actions.is_empty(), "BACK sends nothing");
        assert!(st.save.is_open(), "BACK goes one step back, to the name");
        assert!(texts.iter().any(|t| t == "SAVE INTO 012  •  NOW HOLDS STUDIO PATCH 012"), "{texts:?}");
    }

    #[test]
    fn replace_sends_the_save_into_the_other_slot() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, cell_center(11));
        st.save.press(Press::Save, Instant::now(), &mut Vec::new());
        let replace = save_patch::button_rect(1200.0, BUTTON_ROW_Y, 0).center();
        let (actions, _) = tap(&mut screen, &mut st, &catalog, replace);
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 11, .. })]), "{actions:?}");
    }

    #[test]
    fn cancel_leaves_save_mode_without_saving() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        let (actions, _) = tap(&mut screen, &mut st, &catalog, cancel_center());
        assert!(actions.is_empty(), "nothing is sent: {actions:?}");
        assert!(!st.save.is_open());
    }

    #[test]
    fn an_empty_name_disables_save() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        st.save.name = "   ".to_owned();
        let (actions, _) = tap(&mut screen, &mut st, &catalog, save_center());
        assert!(actions.is_empty());
        let (actions, _) = frame(&mut screen, &mut st, &catalog, vec![enter()]);
        assert!(actions.is_empty(), "Enter does not save an empty name either");
    }

    #[test]
    fn while_a_save_waits_the_screen_says_so_and_nothing_is_sent_again() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, save_center());
        let (actions, texts) = tap(&mut screen, &mut st, &catalog, save_center());
        assert!(actions.is_empty());
        assert!(texts.iter().any(|t| t == "SAVING…"), "{texts:?}");
    }

    /// Each answer that writes nothing keeps save mode with its sentence.
    #[test]
    fn each_result_reads_as_its_sentence() {
        for (result, sentence) in [
            (PatchSaveResult::PatchChanged, "ANOTHER PATCH WAS SELECTED. NOTHING WAS SAVED."),
            (PatchSaveResult::Busy, "THE SYNTH IS BUSY WITH ITS DISK. TRY AGAIN."),
            (PatchSaveResult::Unsupported, "THIS SYNTH'S PATCHES CANNOT BE SAVED HERE."),
        ] {
            let (mut st, catalog) = loaded();
            let mut screen = Screen::new();
            open_save(&mut screen, &mut st, &catalog);
            tap(&mut screen, &mut st, &catalog, save_center());
            st.patch_save_result(result, Instant::now());
            let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
            assert!(st.save.is_open(), "{sentence}: save mode stays");
            assert!(texts.iter().any(|t| t == sentence), "{sentence}: {texts:?}");
            assert!(!st.save.is_waiting());
        }
    }

    #[test]
    fn no_answer_in_ten_seconds_says_so() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, save_center());
        st.save.tick(Instant::now() + Duration::from_secs(10), 0, false);
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "THE SYNTH DID NOT ANSWER."), "{texts:?}");
    }

    /// A save into another slot, answered as selected: the editor follows the slot without a Program
    /// Change and waits for the patch it selected.
    #[test]
    fn a_saved_selected_slot_is_followed_and_awaited() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, cell_center(11));
        st.save.press(Press::Save, Instant::now(), &mut Vec::new());
        st.save.press(Press::Replace, Instant::now(), &mut Vec::new());
        let now = Instant::now();
        st.patch_save_result(PatchSaveResult::Saved { slot: 11, selected: true }, now);
        assert_eq!(st.local.patch_num, 11);
        assert_eq!(st.local.patch_name, "Studio Patch");
        assert!(!st.save.is_open());
        assert_eq!(st.awaited_patch_at(now), Some(11), "the editor waits for the selected patch");
        let (_, texts) = frame(&mut screen, &mut st, &catalog, vec![Event::PointerMoved(Pos2::new(600.0, 30.0))]);
        assert!(texts.iter().any(|t| t == "SAVED INTO 012"), "{texts:?}");
    }

    /// Into the loaded patch's own slot: the saved state is the new reference the knobs reset to.
    #[test]
    fn a_saved_own_slot_becomes_the_reference() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, save_center());
        st.patch_save_result(PatchSaveResult::Saved { slot: 0, selected: false }, Instant::now());
        assert_eq!(st.local.patch_num, 0);
        assert_eq!(st.local.patch_name, "Studio Patch");
        assert_eq!(st.known_reference(), Some(&st.local.clone()));
        assert!(!st.save.is_open());
    }

    /// Save mode ends without saving: SETUP opens, the page is left, the patch changes by itself, a run
    /// starts, or the engine restarts.
    #[test]
    fn save_mode_ends_when_setup_opens_the_page_is_left_or_the_patch_changes() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        editor_frame(&mut screen, &mut st, &catalog, true);
        assert!(!st.save.is_open(), "SETUP");

        open_save(&mut screen, &mut st, &catalog);
        st.page = Page::Osc;
        editor_frame(&mut screen, &mut st, &catalog, false);
        assert!(!st.save.is_open(), "the page is left");

        st.page = Page::Patches;
        open_save(&mut screen, &mut st, &catalog);
        st.local.patch_num = 5;
        editor_frame(&mut screen, &mut st, &catalog, false);
        assert!(!st.save.is_open(), "the patch changed by itself");

        st.local.patch_num = 0;
        open_save(&mut screen, &mut st, &catalog);
        st.start_roll(Some(&catalog), 7);
        assert!(st.is_random_running(), "a run starts");
        editor_frame(&mut screen, &mut st, &catalog, false);
        assert!(!st.save.is_open(), "a RANDOM run starts");

        let (mut st, catalog) = loaded();
        open_save(&mut screen, &mut st, &catalog);
        st.reset();
        assert!(!st.save.is_open(), "the engine restarts");
    }

    #[test]
    fn save_patch_is_disabled_without_state_or_during_a_patch_load() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        st.has_state = false;
        tap(&mut screen, &mut st, &catalog, save_center());
        assert!(!st.save.is_open(), "no state: no save");

        st.has_state = true;
        st.select_patch(&mut Vec::new(), 9, Some(&catalog));
        tap(&mut screen, &mut st, &catalog, save_center());
        assert!(!st.save.is_open(), "a patch is loading: no save");
    }

    #[test]
    fn the_list_keeps_working_in_save_mode() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        open_save(&mut screen, &mut st, &catalog);
        st.patch_search = "patch 00".to_owned();
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "SAVE INTO 001  •  THE PATCH YOU ARE EDITING"), "{texts:?}");
        assert!(st.save.is_open(), "search does not end save mode");
        assert!(!st.patch_search.is_empty());
    }

    #[test]
    fn the_category_filter_narrows_the_list_and_reads_its_count() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        st.patch_category = Some(3);
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "63 IN PAD / STRINGS"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "001–063"), "one page: {texts:?}");
        assert!(texts.iter().any(|t| t == "PAD / STRINGS"), "the button names the category: {texts:?}");
        st.patch_search = "studio".to_owned();
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "59 MATCHES IN PAD / STRINGS"), "{texts:?}");
        st.patch_search = "501".to_owned();
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "NO PATCHES MATCH"), "{texts:?}");
    }

    /// The filter in force stays while save mode is open: the save screen's buttons do not touch it.
    #[test]
    fn the_filter_stays_in_save_mode() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        st.patch_category = Some(3);
        open_save(&mut screen, &mut st, &catalog);
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "063") && !texts.iter().any(|t| t == "064"), "the list keeps the filter: {texts:?}");
        assert_eq!(st.patch_category, Some(3));
    }

    #[test]
    fn the_category_list_sets_the_filter_without_sending_anything() {
        let (mut st, _) = loaded();
        let mut actions = Vec::new();
        picker::commit(&mut st, &mut actions, ActivePicker::PatchCategory, 4);
        assert_eq!(st.patch_category, Some(3));
        assert!(actions.is_empty());
        picker::commit(&mut st, &mut actions, ActivePicker::PatchCategory, 0);
        assert_eq!(st.patch_category, None, "ALL");
        assert!(actions.is_empty());
    }

    #[test]
    fn the_category_rows_show_each_count_and_all() {
        let items = category_items(Some(&catalog()), "");
        assert_eq!(items[0], (0, "ALL  (512)".to_owned()));
        assert!(items.contains(&(4, "PAD / STRINGS  (63)".to_owned())), "{items:?}");
        assert_eq!(items.len(), 17);
        assert_eq!(category_items(Some(&catalog()), "pad"), vec![(4, "PAD / STRINGS  (63)".to_owned())]);
    }

    /// With no category chosen every patch shows, including those without one; a category shows only
    /// its own patches.
    #[test]
    fn a_patch_without_a_category_shows_under_all_only() {
        let catalog = catalog();
        assert!(in_category(Some(&catalog), 505, None));
        assert!(!in_category(Some(&catalog), 505, Some(3)));
        assert!(in_category(Some(&catalog), 0, Some(3)));
    }

    #[test]
    fn the_caption_follows_the_save_and_its_three_seconds() {
        let (mut st, catalog) = loaded();
        let mut screen = Screen::new();
        let now = Instant::now();
        open_save(&mut screen, &mut st, &catalog);
        tap(&mut screen, &mut st, &catalog, save_center());
        st.patch_save_result(PatchSaveResult::Saved { slot: 0, selected: false }, now);
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(texts.iter().any(|t| t == "SAVED INTO 001"), "{texts:?}");
        st.save.tick(now + Duration::from_secs(4), 0, false);
        let (_, texts) = frame(&mut screen, &mut st, &catalog, Vec::new());
        assert!(!texts.iter().any(|t| t == "SAVED INTO 001"), "{texts:?}");
    }
}
