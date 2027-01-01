//! PATCHES page, shared by the VC-1 and VC-2 editors: the card's 64 stored patches as the V-Synth
//! PATCHES list (number, then name). The header shows the hovered patch's name, otherwise the loaded
//! one's. A click returns the patch; the editor loads it with a Program Change. The VC-1 also saves the
//! sound being edited into a slot under a name (SAVE PATCH, see `save_patch`); the VC-2 does not.

use std::time::Instant;

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Vec2};
use vxt_engine::card_sysex::{self, Model};
use vxt_engine::patch_save::{PatchSaveResult, VC1_NAME_LEN};
use vxt_engine::PatchNames;

use super::CardUiState;
use super::vc1::params::{PATCH_BASE, PATCH_NAME};
use crate::native_ui::kit;
use crate::native_ui::save_patch::{self, Charset, Labels, usable};
use crate::native_ui::theme::{self, font_ui_bold};
use crate::native_ui::NativeAction;

/// Stored patches per card (VC-1 and VC-2 each hold 64).
const PATCHES: u8 = 64;
/// Top of the list, below the header (relative to the content's top edge).
const LIST_TOP: f32 = 128.0;
/// Space kept under the list.
const LIST_BOTTOM: f32 = 28.0;
/// The header's name row (its centre at 44 px) and the caption under it, relative to the content's top.
const NAME_TOP: f32 = 16.0;
const NAME_CENTRE: f32 = 44.0;
const CAPTION_Y: f32 = 92.0;
/// The row of buttons, below the header's top edge.
const BUTTON_ROW_Y: f32 = 52.0;
/// Where the name of the loaded sound is in the card image: the patch block's name, in D-50 codes.
const NAME_AT: usize = PATCH_BASE + PATCH_NAME;

/// Draw the PATCHES page inside `content`. `label` gives a patch's display number and `program` is the
/// loaded patch (0..=63). Returns the patch clicked this frame to be loaded, if any.
pub fn patches_page(
    ui: &mut egui::Ui,
    id_salt: &str,
    content: Rect,
    st: &mut CardUiState,
    label: fn(u8) -> String,
    program: u8,
    actions: &mut Vec<NativeAction>,
) -> Option<u8> {
    let painter = ui.painter().clone();
    let now = Instant::now();
    let saves = st.model() == Some(Model::Vc1);
    let (top, right) = (content.top(), content.right());
    if saves && st.save.is_open() && let Some(press) = save_patch::keys(ui, id_salt) {
        st.save.press(press, now, actions);
    }
    let names = st.names.as_ref();
    let reading = !names.is_some_and(PatchNames::is_complete);
    let entries: Vec<(String, Option<String>)> = (0..PATCHES)
        .map(|p| (label(p), names.and_then(|n| n.name(usize::from(p))).map(str::to_owned)))
        .collect();
    let holds = |p: u8| entries.get(usize::from(p)).and_then(|e| e.1.clone()).unwrap_or_else(|| "—".to_owned());

    // The save buttons sit at the right edge, and the name leaves room for them.
    let name_w = if saves { content.width() - 2.0 * save_patch::BUTTON_W - save_patch::BUTTON_GAP - zerosize_ui::metrics::SPACE_4 } else { content.width() };
    if saves {
        if st.save.is_open() {
            if let Some(press) = save_patch::buttons(ui, right, top + BUTTON_ROW_Y, &st.save, usable(&st.save.name)) {
                st.save.press(press, now, actions);
            }
        } else if save_patch::save_patch_button(ui, save_patch::button_rect(right, top + BUTTON_ROW_Y, 0), st.has_state && !st.is_random_running()) {
            let name = card_sysex::d50_name(st.bytes(NAME_AT, VC1_NAME_LEN));
            st.save.open(u16::from(program), &name, Charset::D50, VC1_NAME_LEN);
        }
    }

    let save_open = saves && st.save.is_open();
    let target_k = save_open.then(|| usize::from(st.save.target));
    let grid = Rect::from_min_max(Pos2::new(content.left(), top + LIST_TOP), Pos2::new(right, content.bottom() - LIST_BOTTOM));
    let (hover_k, click_k) = kit::patch_list(ui, &format!("{id_salt}_list"), grid, &entries, Some(usize::from(program)), target_k);

    // Header: the title (the name field in save mode), otherwise the hovered patch's name, or the loaded
    // one's, and a caption under it.
    let name_r = Rect::from_min_size(Pos2::new(content.left(), top + NAME_TOP), Vec2::new(name_w, save_patch::TITLE_FIELD_H));
    let caption_at = Pos2::new(content.left(), top + CAPTION_Y);
    if save_open {
        let target = st.save.target;
        let labels = Labels {
            slot: label(u8::try_from(target).unwrap_or(0)),
            holds: holds(u8::try_from(target).unwrap_or(0)),
            own: target == u16::from(program),
            limit: VC1_NAME_LEN,
            charset: Charset::D50,
        };
        save_patch::title(ui, id_salt, save_patch::field_rect(name_r), &mut st.save, &labels, zerosize_ui::Type::TITLE);
        let (caption, color) = st.save.caption(&labels);
        let _ = zerosize_ui::paint_tracked(&painter, caption_at, Align2::LEFT_CENTER, &caption, zerosize_ui::Type::CAPTION, color);
    } else {
        let (name, caption) = if let Some(k) = hover_k {
            (holds(u8::try_from(k).unwrap_or(0)), format!("PATCH {}  •  CLICK TO LOAD", label(u8::try_from(k).unwrap_or(0))))
        } else {
            let caption = if let Some(slot) = st.save.saved_into() {
                format!("SAVED INTO {}", label(u8::try_from(slot).unwrap_or(0)))
            } else if reading {
                "READING NAMES FROM THE CARD…".to_owned()
            } else {
                format!("LOADED {}  •  {PATCHES} PATCHES", label(program))
            };
            (holds(program), caption)
        };
        let (shown, size) = kit::fit_name(&painter, &name, name_w, 52.0, 28.0);
        painter.text(Pos2::new(content.left(), top + NAME_CENTRE), Align2::LEFT_CENTER, shown, font_ui_bold(&painter, size), theme::INK);
        let _ = super::caption_at(&painter, caption_at, Align2::LEFT_CENTER, &caption, theme::INK_SEC);
    }

    // A click picks the slot in save mode and loads the patch otherwise.
    let picked = click_k.and_then(|k| u8::try_from(k).ok());
    if st.save.is_open() {
        if let Some(p) = picked {
            st.save.pick(u16::from(p));
        }
        return None;
    }
    picked
}

/// The engine's answer to a save from the VC-1's PATCHES page. A sound written into another slot is
/// followed to it, as a selection is (the engine has selected it already). One written into the patch
/// being edited becomes the reference the knobs reset to.
pub(crate) fn patch_save_result(st: &mut CardUiState, result: PatchSaveResult, now: Instant) {
    if result == PatchSaveResult::PatchChanged {
        st.reported_program = None;
    }
    let Some(written) = st.save.answer(result, now) else { return };
    if written.selected {
        st.vc1.program = u8::try_from(written.slot).unwrap_or(0);
        st.adopt_program();
    } else {
        st.write_local(NAME_AT, &card_sysex::d50_name_codes::<VC1_NAME_LEN>(&written.name));
        st.keep_reference();
    }
}

#[cfg(test)]
mod tests {
    use nih_plug_egui::egui::{self, Pos2, Rect};
    use vxt_engine::card_sysex::Model;

    use super::*;
    use crate::native_ui::card::{sample_names, sample_state};

    fn screen() -> Rect {
        Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)
    }

    fn three_digits(p: u8) -> String {
        format!("{:03}", p + 1)
    }

    /// Draws the page once for `st` and returns the shapes it produced.
    fn draws(st: &mut CardUiState, program: u8, label: fn(u8) -> String) -> usize {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput { screen_rect: Some(screen()), ..Default::default() };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                let content = Rect::from_min_max(Pos2::new(24.0, 40.0), Pos2::new(616.0, 440.0));
                let _ = patches_page(ui, "test", content, st, label, program, &mut Vec::new());
            });
        });
        out.textures_delta.clear();
        out.shapes.len()
    }

    /// The PATCHES page draws for both cards with the complete synthetic name list.
    #[test]
    fn the_patches_page_draws_for_both_cards_with_names() {
        for model in [Model::Vc1, Model::Vc2] {
            let mut st = sample_state(model, |_| 0);
            st.names = Some(sample_names(model));
            assert!(st.names.as_ref().is_some_and(PatchNames::is_complete));
            assert!(draws(&mut st, 0, three_digits) > 0, "{model:?}: no shapes");
        }
    }

    /// Without names, or with only some of them, the page still draws (dashes and the reading caption).
    #[test]
    fn the_patches_page_draws_without_names() {
        for model in [Model::Vc1, Model::Vc2] {
            let mut st = sample_state(model, |_| 0);
            assert!(draws(&mut st, 0, three_digits) > 0, "{model:?}: no names");
            st.names = Some(vxt_engine::PatchNames::new(model));
            assert!(draws(&mut st, 63, three_digits) > 0, "{model:?}: empty names");
        }
    }

    /// The synthetic names read back by number: patch 1 is `SYNTH 01` and patch 64 is `SYNTH 64`.
    #[test]
    fn synthetic_names_read_back_by_patch() {
        for model in [Model::Vc1, Model::Vc2] {
            let names = sample_names(model);
            assert_eq!(names.name(0), Some("SYNTH 01"));
            assert_eq!(names.name(63), Some("SYNTH 64"));
        }
    }
}

/// The D-50's save screen, driven through the page with the typed harness.
#[cfg(test)]
mod save_tests {
    use std::time::Instant;

    use nih_plug_egui::egui::{Event, Key, Modifiers, Pos2, Rect, Vec2};
    use vxt_engine::card_sysex::{Model, d50_name_codes};
    use vxt_engine::patch_save::{PatchSave, PatchSaveResult};

    use super::*;
    use crate::native_ui::card::{sample_names, sample_state};
    use crate::native_ui::save_patch::Press;
    use crate::native_ui::typed::harness::{Screen, click, text, texts};

    fn content() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 780.0))
    }

    fn label(p: u8) -> String {
        format!("{:02}", p + 11)
    }

    fn save_center() -> Pos2 {
        save_patch::button_rect(1200.0, BUTTON_ROW_Y, 0).center()
    }

    fn cancel_center() -> Pos2 {
        save_patch::button_rect(1200.0, BUTTON_ROW_Y, 1).center()
    }

    /// The centre of the list cell of entry `k`.
    fn cell_center(k: usize) -> Pos2 {
        let grid = Rect::from_min_max(Pos2::new(0.0, LIST_TOP), Pos2::new(1200.0, 780.0 - LIST_BOTTOM));
        let (cell_w, cell_h) = (grid.width() / 4.0, grid.height() / 16.0);
        Pos2::new(grid.left() + (k % 4) as f32 * cell_w + cell_w / 2.0, grid.top() + (k / 4) as f32 * cell_h + cell_h / 2.0)
    }

    /// A VC-1 with its names and a loaded sound called `Synth Bass`, on program 0.
    fn vc1() -> CardUiState {
        let mut st = sample_state(Model::Vc1, |_| 0);
        st.names = Some(sample_names(Model::Vc1));
        st.write_local(NAME_AT, &d50_name_codes::<VC1_NAME_LEN>("Synth Bass"));
        st
    }

    fn tap(screen: &mut Screen, st: &mut CardUiState, at: Pos2) -> (Vec<NativeAction>, Vec<String>) {
        frame(screen, st, Vec::new());
        frame(screen, st, click(at, Modifiers::NONE))
    }

    fn frame(screen: &mut Screen, st: &mut CardUiState, events: Vec<Event>) -> (Vec<NativeAction>, Vec<String>) {
        let (actions, out) = screen.frame_output(events, Modifiers::NONE, |ui| {
            let mut actions = Vec::new();
            let program = st.vc1.program;
            let _ = patches_page(ui, "test", content(), st, label, program, &mut actions);
            actions
        });
        (actions, texts(&out))
    }

    fn enter() -> Event {
        Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    fn open(screen: &mut Screen, st: &mut CardUiState) {
        tap(screen, st, save_center());
        assert!(st.save.is_open(), "SAVE PATCH opens save mode");
    }

    #[test]
    fn the_d50_name_is_the_loaded_sound_and_takes_eighteen_characters() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        assert_eq!(st.save.target, 0);
        let (_, texts) = frame(&mut screen, &mut st, vec![text("Abcdefghijklmnopqrstuvwxyz!")]);
        assert_eq!(st.save.name.chars().count(), 18, "{:?}", st.save.name);
        assert!(st.save.name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-'));
        assert!(texts.iter().any(|t| t == "18 / 18"), "{texts:?}");
    }

    #[test]
    fn picking_a_target_does_not_load_it() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        let (actions, _) = tap(&mut screen, &mut st, cell_center(9));
        assert_eq!(st.save.target, 9);
        assert!(actions.is_empty(), "no Program Change: {actions:?}");
        assert_eq!(st.vc1.program, 0);
    }

    #[test]
    fn a_save_into_the_own_slot_is_sent_at_once_and_another_slot_asks() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        let (actions, _) = tap(&mut screen, &mut st, save_center());
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 0, name, .. })] if name == "Synth Bass"), "{actions:?}");

        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        tap(&mut screen, &mut st, cell_center(9));
        let (actions, texts) = tap(&mut screen, &mut st, save_center());
        assert!(actions.is_empty(), "another slot asks first");
        assert!(texts.iter().any(|t| t == "REPLACE 20 SYNTH 10?"), "{texts:?}");
        let (actions, _) = frame(&mut screen, &mut st, vec![enter()]);
        assert!(actions.is_empty(), "Enter never confirms the replacement");
        let (actions, _) = tap(&mut screen, &mut st, save_center());
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 9, .. })]), "REPLACE sends: {actions:?}");
    }

    #[test]
    fn a_selected_save_is_followed_without_a_program_change() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        tap(&mut screen, &mut st, cell_center(9));
        tap(&mut screen, &mut st, save_center());
        let (actions, _) = tap(&mut screen, &mut st, save_center());
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 9, .. })]), "{actions:?}");
        patch_save_result(&mut st, PatchSaveResult::Saved { slot: 9, selected: true }, Instant::now());
        assert_eq!(st.vc1.program, 9);
        assert!(!st.save.is_open());
        let (_, texts) = frame(&mut screen, &mut st, vec![Event::PointerMoved(Pos2::new(600.0, 30.0))]);
        assert!(texts.iter().any(|t| t == "SAVED INTO 20"), "{texts:?}");
    }

    #[test]
    fn a_save_into_the_loaded_slot_becomes_the_reference() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        tap(&mut screen, &mut st, save_center());
        patch_save_result(&mut st, PatchSaveResult::Saved { slot: 0, selected: false }, Instant::now());
        assert_eq!(st.vc1.program, 0);
        assert_eq!(st.bytes(NAME_AT, VC1_NAME_LEN), &d50_name_codes::<VC1_NAME_LEN>("Synth Bass")[..]);
        assert_eq!(st.reference, st.local, "the saved image is the reference");
    }

    #[test]
    fn an_answer_that_writes_nothing_keeps_save_mode_with_its_sentence() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        tap(&mut screen, &mut st, save_center());
        patch_save_result(&mut st, PatchSaveResult::Busy, Instant::now());
        let (_, texts) = frame(&mut screen, &mut st, Vec::new());
        assert!(st.save.is_open());
        assert!(texts.iter().any(|t| t == "THE SYNTH IS BUSY WITH ITS DISK. TRY AGAIN."), "{texts:?}");
    }

    #[test]
    fn cancel_leaves_without_saving_and_the_page_ends_save_mode() {
        let mut st = vc1();
        let mut screen = Screen::new();
        open(&mut screen, &mut st);
        let (actions, _) = tap(&mut screen, &mut st, cancel_center());
        assert!(actions.is_empty());
        assert!(!st.save.is_open());
        open(&mut screen, &mut st);
        st.save.press(Press::Cancel, Instant::now(), &mut Vec::new());
        assert!(!st.save.is_open());
    }

    #[test]
    fn a_vc2_page_has_no_save_button() {
        let mut st = sample_state(Model::Vc2, |_| 0);
        st.names = Some(sample_names(Model::Vc2));
        let mut screen = Screen::new();
        let (_, texts) = frame(&mut screen, &mut st, Vec::new());
        assert!(!texts.iter().any(|t| t == "SAVE PATCH"), "{texts:?}");
    }

    #[test]
    fn save_patch_needs_a_complete_image_and_no_run() {
        let mut st = vc1();
        st.has_state = false;
        let mut screen = Screen::new();
        tap(&mut screen, &mut st, save_center());
        assert!(!st.save.is_open());
    }
}
