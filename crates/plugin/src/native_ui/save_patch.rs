//! The save screen of the PATCHES pages, shared by the V-Synth and the D-50 (VC-1): the name of the
//! sound being edited is typed into the title, a slot picked in the list takes it, and SAVE sends it
//! to the engine. This file holds the screen's state, the name field, the caption and the buttons;
//! each page places them.
//!
//! Save mode ends without saving when its page is left, SETUP opens, the engine restarts, the patch
//! changes by itself or a RANDOM run starts. A save already sent is still answered: the engine writes
//! it, and the page follows the slot the engine selected.

use std::time::{Duration, Instant};

use nih_plug_egui::egui::{self, Align2, Color32, CornerRadius, Key, Pos2, Rect, Stroke, StrokeKind, Vec2};
use nih_plug_egui::egui::text::CCursor;
use nih_plug_egui::egui::text_selection::CCursorRange;
use vxt_engine::patch_save::{PatchSave, PatchSaveResult};
use zerosize_ui::metrics::{BUTTON_H, SPACE_2, SPACE_4};
use zerosize_ui::{Type, paint_tracked};

use super::NativeAction;
use super::kit;
use super::theme;

/// Width of a button of a PATCHES header: SAVE PATCH, CANCEL, SAVE, BACK and REPLACE.
pub(crate) const BUTTON_W: f32 = 156.0;
/// Gap between two buttons of a header.
pub(crate) const BUTTON_GAP: f32 = SPACE_2;
/// Room for the count after the name field.
pub(crate) const COUNT_W: f32 = 96.0;
/// Widest the name field gets.
const FIELD_MAX_W: f32 = 480.0;
/// Height of the name field in a title.
pub(crate) const TITLE_FIELD_H: f32 = 56.0;
/// How far above the field's middle the typed name sits, so that the tail of a `y` stays inside.
const TAIL_LIFT: f32 = 3.0;
/// How long the caption reads SAVED INTO after a save.
const SAVED_FOR: Duration = Duration::from_secs(3);
/// How long the engine may take to answer a save before the screen stops waiting for it.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// The sentence for a save that wrote nothing.
const PATCH_CHANGED: &str = "ANOTHER PATCH WAS SELECTED. NOTHING WAS SAVED.";
const BUSY: &str = "THE SYNTH IS BUSY WITH ITS DISK. TRY AGAIN.";
const UNSUPPORTED: &str = "THIS SYNTH'S PATCHES CANNOT BE SAVED HERE.";
const NO_ANSWER: &str = "THE SYNTH DID NOT ANSWER.";

/// The characters a name may hold: the V-Synth shows printable ASCII, the D-50 its own set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Charset {
    Ascii,
    D50,
}

impl Charset {
    fn keeps(self, c: char) -> bool {
        match self {
            Self::Ascii => matches!(c, ' '..='~'),
            Self::D50 => c.is_ascii_alphanumeric() || c == ' ' || c == '-',
        }
    }
}

/// A name with the characters the synth cannot take removed, cut to `limit` characters.
#[must_use]
pub(crate) fn clean(name: &str, charset: Charset, limit: usize) -> String {
    name.chars().filter(|&c| charset.keeps(c)).take(limit).collect()
}

/// Whether a name can be saved: it holds something other than spaces.
#[must_use]
pub(crate) fn usable(name: &str) -> bool {
    !name.trim().is_empty()
}

/// What a save asked of the screen once the engine has written it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Written {
    pub name: String,
    pub category: Option<u8>,
    pub slot: u16,
    pub selected: bool,
}

/// A press the save screen answers: one of its buttons, or Enter (SAVE) and Escape (CANCEL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    Cancel,
    Save,
    Back,
    Replace,
}

/// The words of the save screen for one page: the slot as the page names it, the name it holds, whether
/// it is the patch being edited, and the name's length.
pub(crate) struct Labels {
    pub slot: String,
    pub holds: String,
    pub own: bool,
    pub limit: usize,
    pub charset: Charset,
}

/// The save screen's state. Each page keeps one, in its editor's state.
#[derive(Debug, Default)]
pub(crate) struct SaveMode {
    /// Save mode is on: the title is the name field.
    open: bool,
    /// The name typed, as it is sent.
    pub name: String,
    /// The category it is saved in, on a synth that has them.
    pub category: Option<u8>,
    /// The slot the sound goes to, 0-based.
    pub target: u16,
    /// The patch that was current when save mode opened.
    from: u16,
    /// The name field takes focus, with its text selected, on the frame save mode opens.
    focus: bool,
    /// A save into another slot waits for REPLACE.
    confirm: bool,
    /// The save sent last, kept until the engine answers it (also after save mode ends).
    pending: Option<PatchSave>,
    /// When the save was sent, while the screen still waits for it.
    sent_at: Option<Instant>,
    /// The sentence that replaces the caption: why the last save wrote nothing.
    notice: Option<&'static str>,
    /// The slot the last save wrote into, and when, for the caption.
    saved: Option<(u16, Instant)>,
}

impl SaveMode {
    #[must_use]
    pub(crate) const fn is_open(&self) -> bool {
        self.open
    }

    /// A save is sent and the engine has not answered it yet.
    #[must_use]
    pub(crate) const fn is_waiting(&self) -> bool {
        self.sent_at.is_some()
    }

    /// The slot the last save wrote into, for the caption, within its few seconds.
    #[must_use]
    pub(crate) fn saved_into(&self) -> Option<u16> {
        self.saved.map(|(slot, _)| slot)
    }

    /// Whether the screen must be drawn again soon: a save is waiting or the caption still shows one.
    #[must_use]
    pub(crate) const fn animating(&self) -> bool {
        self.is_waiting() || self.saved.is_some()
    }

    /// Open save mode on `current`, with `name` in the field and the target at `current`.
    pub(crate) fn open(&mut self, current: u16, name: &str, charset: Charset, limit: usize) {
        self.open = true;
        self.from = current;
        self.target = current;
        self.name = clean(name, charset, limit);
        self.focus = true;
        self.confirm = false;
        self.notice = None;
    }

    /// End save mode without saving. A save already sent stays pending.
    pub(crate) fn close(&mut self) {
        self.open = false;
        self.focus = false;
        self.confirm = false;
        self.notice = None;
        self.sent_at = None;
    }

    /// A click in the list: the sound goes into `slot`. A question or a sentence about another slot is over.
    pub(crate) fn pick(&mut self, slot: u16) {
        if !self.is_waiting() {
            self.target = slot;
            self.confirm = false;
            self.notice = None;
        }
    }

    /// Once a frame: ends save mode when a run goes on or the patch changed by itself, and runs the
    /// timers (no answer after [`ANSWER_WITHIN`], the caption's [`SAVED_FOR`]).
    pub(crate) fn tick(&mut self, now: Instant, current: u16, run_going: bool) {
        // A save refused for a patch change says so first, and the screen goes on with the new patch.
        if self.notice == Some(PATCH_CHANGED) {
            self.from = current;
        }
        if run_going || (self.open && !self.is_waiting() && current != self.from) {
            self.close();
        }
        if let Some(sent) = self.sent_at
            && now.saturating_duration_since(sent) >= ANSWER_WITHIN
        {
            self.sent_at = None;
            self.notice = Some(NO_ANSWER);
        }
        if let Some((_, at)) = self.saved
            && now.saturating_duration_since(at) >= SAVED_FOR
        {
            self.saved = None;
        }
    }

    /// The engine's answer to the save sent last. Returns what it wrote, when it wrote the sound;
    /// the caller then follows the slot. Other answers leave save mode open with their sentence.
    pub(crate) fn answer(&mut self, result: PatchSaveResult, now: Instant) -> Option<Written> {
        let pending = self.pending.take()?;
        self.sent_at = None;
        match result {
            PatchSaveResult::Saved { slot, selected } => {
                self.close();
                self.saved = Some((slot, now));
                Some(Written { name: pending.name, category: pending.category, slot, selected })
            }
            PatchSaveResult::PatchChanged => {
                self.notice = Some(PATCH_CHANGED);
                None
            }
            PatchSaveResult::Busy => {
                self.notice = Some(BUSY);
                None
            }
            PatchSaveResult::Unsupported => {
                self.notice = Some(UNSUPPORTED);
                None
            }
        }
    }

    /// Answer a press. Nothing happens while a save waits. Enter never confirms a replacement.
    pub(crate) fn press(&mut self, press: Press, now: Instant, actions: &mut Vec<NativeAction>) {
        if self.is_waiting() || !self.open {
            return;
        }
        match press {
            Press::Cancel if self.confirm => self.confirm = false,
            Press::Cancel => self.close(),
            Press::Back => self.confirm = false,
            Press::Save if self.confirm => {}
            Press::Save if !usable(&self.name) => {}
            Press::Save if self.target == self.from => self.send(now, actions),
            Press::Save => {
                self.confirm = true;
                self.notice = None;
            }
            Press::Replace if self.confirm => self.send(now, actions),
            Press::Replace => {}
        }
    }

    fn send(&mut self, now: Instant, actions: &mut Vec<NativeAction>) {
        let save = PatchSave { slot: self.target, from: self.from, name: self.name.clone(), category: self.category };
        self.pending = Some(save.clone());
        self.sent_at = Some(now);
        self.confirm = false;
        self.notice = None;
        actions.push(NativeAction::SavePatch(save));
    }

    /// The caption under the title, and its colour.
    pub(crate) fn caption(&self, labels: &Labels) -> (String, Color32) {
        if let Some(sentence) = self.notice {
            return (sentence.to_owned(), theme::INK);
        }
        if self.is_waiting() {
            return ("SAVING…".to_owned(), theme::INK_SEC);
        }
        if self.confirm {
            return (format!("REPLACE {} {}?", labels.slot, labels.holds.to_uppercase()), theme::ACCENT);
        }
        if labels.own {
            (format!("SAVE INTO {}  •  THE PATCH YOU ARE EDITING", labels.slot), theme::INK_SEC)
        } else {
            (format!("SAVE INTO {}  •  NOW HOLDS {}", labels.slot, labels.holds.to_uppercase()), theme::INK_SEC)
        }
    }
}

/// The name field of a title that takes the row `name_r`: the widest it gets, with room for the count.
#[must_use]
pub(crate) fn field_rect(name_r: Rect) -> Rect {
    let width = (name_r.width() - COUNT_W).clamp(0.0, FIELD_MAX_W);
    Rect::from_min_size(name_r.min, Vec2::new(width, TITLE_FIELD_H))
}

/// The rect of button `index` of a header row that ends at `right` (0 is the rightmost).
#[must_use]
pub(crate) fn button_rect(right: f32, top: f32, index: usize) -> Rect {
    let x = right - BUTTON_W * (index + 1) as f32 - BUTTON_GAP * index as f32;
    Rect::from_min_size(Pos2::new(x, top), Vec2::new(BUTTON_W, BUTTON_H))
}

/// The SAVE PATCH button. Returns `true` when clicked.
pub(crate) fn save_patch_button(ui: &mut egui::Ui, rect: Rect, enabled: bool) -> bool {
    kit::outline_button(ui, "save_patch", rect, "SAVE PATCH", enabled)
}

/// The two buttons of save mode in a header row ending at `right`: CANCEL and SAVE, or BACK and
/// REPLACE while a replacement waits. SAVE is disabled unless `can_save`.
pub(crate) fn buttons(ui: &mut egui::Ui, right: f32, top: f32, mode: &SaveMode, can_save: bool) -> Option<Press> {
    let waiting = mode.is_waiting();
    if mode.confirm {
        if kit::outline_button(ui, "save_back", button_rect(right, top, 1), "BACK", !waiting) {
            return Some(Press::Back);
        }
        if kit::outline_button(ui, "save_replace", button_rect(right, top, 0), "REPLACE", !waiting) {
            return Some(Press::Replace);
        }
        return None;
    }
    if kit::outline_button(ui, "save_cancel", button_rect(right, top, 1), "CANCEL", !waiting) {
        return Some(Press::Cancel);
    }
    if kit::outline_button(ui, "save_go", button_rect(right, top, 0), "SAVE", can_save && !waiting) {
        return Some(Press::Save);
    }
    None
}

fn field_id(ui: &egui::Ui, id_salt: &str) -> egui::Id {
    ui.scope_id().with(("save_name", id_salt))
}

/// Enter saves and Escape cancels, while save mode is open. Enter in another field, such as the search,
/// is that field's own.
pub(crate) fn keys(ui: &egui::Ui, id_salt: &str) -> Option<Press> {
    let own = field_id(ui, id_salt);
    let elsewhere = ui.memory(|m| m.focused()).is_some_and(|id| id != own);
    ui.input(|i| {
        if i.key_pressed(Key::Enter) && !elsewhere {
            Some(Press::Save)
        } else if i.key_pressed(Key::Escape) {
            Some(Press::Cancel)
        } else {
            None
        }
    })
}

/// The title of save mode in `field`: the name field, with its count after it, while the name can be
/// typed; the name as text while the save waits or asks to replace.
pub(crate) fn title(ui: &mut egui::Ui, id_salt: &str, field: Rect, mode: &mut SaveMode, labels: &Labels, style: Type) {
    let painter = ui.painter().clone();
    if mode.is_waiting() || mode.confirm {
        let (shown, size) = zerosize_ui::text::fit(&painter, style, &mode.name, field.width(), 32.0);
        paint_tracked(&painter, Pos2::new(field.left(), field.center().y), Align2::LEFT_CENTER, &shown, size, theme::INK);
        return;
    }
    painter.rect_filled(field, CornerRadius::same(2), theme::TELEMETRY);
    painter.rect_stroke(field, CornerRadius::same(2), Stroke::new(1.0_f32, theme::ACCENT), StrokeKind::Inside);
    let id = field_id(ui, id_salt);
    // The name keeps the title's size, or the largest that fits. A text field is as tall as its font's line,
    // so it is centred on the frame, which that line may pass, and cut off there.
    let (_, style) = zerosize_ui::text::fit(&painter, style, &mode.name, field.width() - 2.0 * SPACE_4, 32.0);
    let line = ui.ctx().fonts_mut(|f| f.row_height(&style.font()));
    let inner = Rect::from_center_size(field.center() - Vec2::new(0.0, TAIL_LIFT), Vec2::new(field.width() - 2.0 * SPACE_4, line));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
    child.set_clip_rect(field.shrink(1.0).intersect(ui.clip_rect()));
    let resp = egui::TextEdit::singleline(&mut mode.name)
        .id(id)
        .frame(egui::Frame::NONE)
        .font(style.font())
        .margin(egui::Margin::ZERO)
        .char_limit(labels.limit)
        .text_color(theme::INK)
        .desired_width(inner.width())
        .show(&mut child)
        .response;
    if mode.focus {
        resp.request_focus();
        select_all(ui.ctx(), id, mode.name.chars().count());
        mode.focus = false;
    }
    mode.name = clean(&mode.name, labels.charset, labels.limit);
    let count = format!("{} / {}", mode.name.chars().count(), labels.limit);
    paint_tracked(&painter, Pos2::new(field.right() + SPACE_4, field.center().y), Align2::LEFT_CENTER, &count, Type::CAPTION, theme::INK_SEC);
}

/// Select the whole text of the field `id` (its first `chars` characters).
fn select_all(ctx: &egui::Context, id: egui::Id, chars: usize) {
    if let Some(mut state) = egui::text_edit::TextEditState::load(ctx, id) {
        state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(chars))));
        state.store(ctx, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> Instant {
        Instant::now()
    }

    fn saved_mode(current: u16, name: &str) -> SaveMode {
        let mut mode = SaveMode::default();
        mode.open(current, name, Charset::Ascii, 12);
        mode
    }

    #[test]
    fn names_keep_only_the_synths_characters_and_their_length() {
        assert_eq!(clean("Añb cd~", Charset::Ascii, 12), "Ab cd~");
        assert_eq!(clean("ABCDEFGHIJKLMNOP", Charset::Ascii, 12), "ABCDEFGHIJKL");
        assert_eq!(clean("Sé-t 1+2", Charset::D50, 18), "S-t 12");
        assert_eq!(clean("abcdefghijklmnopqrstuvwxyz", Charset::D50, 18), "abcdefghijklmnopqr");
        assert!(!usable("   "));
        assert!(usable(" a "));
    }

    #[test]
    fn a_pick_ends_the_question_and_the_sentence_about_another_slot() {
        let mut mode = saved_mode(7, "Glass");
        mode.pick(11);
        mode.press(Press::Save, at(), &mut Vec::new());
        assert!(mode.confirm);
        mode.pick(12);
        assert!(!mode.confirm, "REPLACE is asked for slot by slot");
        mode.notice = Some(BUSY);
        mode.pick(13);
        assert_eq!((mode.target, mode.notice), (13, None));
    }

    /// The sentence stays after the patch number has followed, and the old slot is another patch's now.
    #[test]
    fn a_save_refused_for_a_patch_change_says_so_and_asks_before_the_next_one() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        assert!(mode.answer(PatchSaveResult::PatchChanged, now).is_none());
        mode.tick(now, 9, false);
        assert!(mode.is_open());
        assert_eq!(mode.notice, Some(PATCH_CHANGED));
        mode.press(Press::Save, now, &mut actions);
        assert!(mode.confirm && actions.len() == 1, "slot 7 is another patch's now");
    }

    #[test]
    fn opening_targets_the_current_patch_with_its_name() {
        let mode = saved_mode(7, "Glass Choir");
        assert!(mode.is_open());
        assert_eq!((mode.target, mode.name.as_str()), (7, "Glass Choir"));
        assert!(!mode.is_waiting());
    }

    #[test]
    fn a_save_into_the_own_slot_is_sent_at_once() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], NativeAction::SavePatch(PatchSave { slot: 7, name, .. }) if name == "Glass"));
        assert!(mode.is_waiting());
    }

    #[test]
    fn a_save_into_another_slot_asks_first_and_enter_does_not_confirm() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        mode.target = 11;
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        assert!(actions.is_empty(), "no save before the replacement is asked for");
        assert!(mode.confirm);
        mode.press(Press::Save, now, &mut actions);
        assert!(actions.is_empty(), "Enter never confirms the replacement");
        mode.press(Press::Back, now, &mut actions);
        assert!(!mode.confirm, "BACK goes one step back");
        assert!(mode.is_open());
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Cancel, now, &mut actions);
        assert!(!mode.confirm && mode.is_open(), "Escape goes one step back first");
        mode.press(Press::Cancel, now, &mut actions);
        assert!(!mode.is_open());
    }

    #[test]
    fn replace_sends_the_save_into_the_other_slot() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        mode.target = 11;
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Replace, now, &mut actions);
        assert!(matches!(&actions[..], [NativeAction::SavePatch(PatchSave { slot: 11, .. })]));
    }

    #[test]
    fn an_empty_name_cannot_be_saved() {
        let now = at();
        let mut mode = saved_mode(7, "   ");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        assert!(actions.is_empty());
    }

    #[test]
    fn nothing_is_sent_twice_while_a_save_waits() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Cancel, now, &mut actions);
        assert_eq!(actions.len(), 1);
        assert!(mode.is_open(), "the screen waits in save mode");
    }

    #[test]
    fn every_answer_but_saved_stays_in_save_mode_with_its_sentence() {
        let now = at();
        for (result, sentence) in [
            (PatchSaveResult::PatchChanged, PATCH_CHANGED),
            (PatchSaveResult::Busy, BUSY),
            (PatchSaveResult::Unsupported, UNSUPPORTED),
        ] {
            let mut mode = saved_mode(7, "Glass");
            let mut actions = Vec::new();
            mode.press(Press::Save, now, &mut actions);
            assert!(mode.answer(result, now).is_none());
            assert!(mode.is_open() && !mode.is_waiting());
            assert_eq!(mode.caption(&labels("012", false)).0, sentence);
        }
    }

    #[test]
    fn saved_closes_save_mode_and_reads_saved_into_for_three_seconds() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.target = 11;
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Replace, now, &mut actions);
        let written = mode.answer(PatchSaveResult::Saved { slot: 11, selected: true }, now);
        assert_eq!(written, Some(Written { name: "Glass".to_owned(), category: None, slot: 11, selected: true }));
        assert!(!mode.is_open());
        assert_eq!(mode.saved_into(), Some(11));
        mode.tick(now + Duration::from_millis(2900), 7, false);
        assert_eq!(mode.saved_into(), Some(11));
        mode.tick(now + Duration::from_secs(3), 7, false);
        assert_eq!(mode.saved_into(), None);
    }

    #[test]
    fn no_answer_within_ten_seconds_says_so_and_stays_open() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        mode.tick(now + Duration::from_secs(9), 7, false);
        assert!(mode.is_waiting());
        mode.tick(now + Duration::from_secs(10), 7, false);
        assert!(!mode.is_waiting() && mode.is_open());
        assert_eq!(mode.caption(&labels("012", false)).0, NO_ANSWER);
    }

    #[test]
    fn a_late_answer_is_still_taken() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.target = 9;
        mode.press(Press::Save, now, &mut actions);
        mode.press(Press::Replace, now, &mut actions);
        mode.tick(now + Duration::from_secs(11), 7, false);
        let written = mode.answer(PatchSaveResult::Saved { slot: 9, selected: true }, now + Duration::from_secs(11));
        assert_eq!(written.map(|w| w.slot), Some(9));
    }

    #[test]
    fn a_patch_changing_by_itself_or_a_run_ends_save_mode() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        mode.tick(now, 8, false);
        assert!(!mode.is_open());

        let mut mode = saved_mode(7, "Glass");
        mode.tick(now, 7, true);
        assert!(!mode.is_open());
    }

    #[test]
    fn a_patch_change_does_not_end_a_save_that_waits() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        mode.tick(now, 8, false);
        assert!(mode.is_open() && mode.is_waiting());
    }

    #[test]
    fn closing_keeps_a_sent_save_for_its_answer() {
        let now = at();
        let mut mode = saved_mode(7, "Glass");
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        mode.close();
        let written = mode.answer(PatchSaveResult::Saved { slot: 7, selected: false }, now);
        assert_eq!(written.map(|w| w.name), Some("Glass".to_owned()));
    }

    #[test]
    fn the_caption_reads_each_state() {
        let mut mode = saved_mode(7, "Glass");
        assert_eq!(mode.caption(&labels("001", true)).0, "SAVE INTO 001  •  THE PATCH YOU ARE EDITING");
        mode.target = 11;
        assert_eq!(mode.caption(&labels("012", false)).0, "SAVE INTO 012  •  NOW HOLDS STUDIO PATCH 012");
        let now = at();
        let mut actions = Vec::new();
        mode.press(Press::Save, now, &mut actions);
        assert_eq!(mode.caption(&labels("012", false)).0, "REPLACE 012 STUDIO PATCH 012?");
        mode.press(Press::Replace, now, &mut actions);
        assert_eq!(mode.caption(&labels("012", false)).0, "SAVING…");
    }

    fn labels(slot: &str, own: bool) -> Labels {
        Labels { slot: slot.to_owned(), holds: "Studio Patch 012".to_owned(), own, limit: 12, charset: Charset::Ascii }
    }
}
