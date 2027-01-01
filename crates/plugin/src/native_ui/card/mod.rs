//! Native HD editors for the VC-1 (D-50) and VC-2 (Vocal Designer) cards.
//!
//! The engine keeps a byte image of the card's temporary area, filled from the card's own `DT1`
//! replies (`vxt_engine::CardImage`). This module keeps an optimistic local copy of it, writes every
//! edit as a one-byte Roland `DT1` through the same `NativeAction::MidiRaw` path as the V-Synth
//! editor, and gives the two editors a parameter descriptor ([`Param`]) and widgets that read and
//! write through it, so the pages hold layout and not byte arithmetic.
//!
//! Image offsets are the manuals' addresses packed 7 bits per byte from the temporary area's start:
//! VC-1 `00 01 2E` is offset `1 * 128 + 0x2E`; VC-2 `10 00 03 15` is offset `3 * 128 + 0x15`.
//!
//! Both editors share the HD frame of the V-Synth editor: a 24 px status line, the page body with
//! 24 px side margins and a 40 px navigation line of six words.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "7-bit parameter bytes and small screen coordinates"
)]

mod page_patches;
mod random_run;
pub mod vc1;
pub mod vc2;
pub(crate) mod random;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nih_plug_egui::egui::{self, Align2, Color32, CornerRadius, Pos2, Rect, Vec2};
use vxt_engine::card_sysex::{self, Model};
use vxt_engine::synth_state::SynthCatalog;
use vxt_engine::{CardImage, PatchNames};

use crate::analyzer::analysis::Analyzer;
use super::page_analyzer::PageState;

pub(crate) use page_patches::{patch_save_result, patches_page};

/// The index of the XMOD page in both cards' navigation: the eighth, after their seven pages. The editor draws it.
pub(crate) const XMOD_PAGE: usize = 7;
/// The index of the ANALYZER page, after XMOD.
pub(crate) const ANALYZER_PAGE: usize = 8;
use random_run::CardRandom;
use crate::native_ui::random_run::RunKind;

use super::kit::{self, RingSize, RingSpec};
use super::{BODY_MARGIN, NAV_H, PAGE_TOP, STATUS_H};
use super::theme;
use super::NativeAction;
use super::save_patch;

/// Gap between status line items.
pub(crate) const STATUS_GAP: f32 = zerosize_ui::metrics::SPACE_6;
/// Gap between a status line caption and the item after it.
pub(crate) const CAPTION_GAP: f32 = zerosize_ui::metrics::SPACE_4;

/// A caption in the kit's caption style, anchored at `at`; returns its width.
pub(crate) fn caption_at(painter: &egui::Painter, at: Pos2, align: Align2, text: &str, color: Color32) -> f32 {
    zerosize_ui::paint_tracked(painter, at, align, text, zerosize_ui::Type::CAPTION, color).width()
}

/// How a parameter's raw byte is shown to the player.
#[derive(Clone, Copy)]
pub enum Show {
    /// The raw value.
    Plain,
    /// `raw - centre`, with a `+` on positive values (a bipolar parameter, e.g. centre 50 or 64).
    Signed(i32),
    /// `raw + n` (1-based numbering: `Plus(1)` shows raw 0 as 1).
    Plus(i32),
    /// A note name, raw 0 being the MIDI note `n` (60 is C4).
    Note(i32),
    /// One word per raw value, from 0.
    Words(&'static [&'static str]),
    /// A text made by a function of the raw value.
    Text(fn(i32) -> String),
}

impl Show {
    /// The text for raw value `raw`.
    #[must_use]
    pub fn text(self, raw: i32) -> String {
        match self {
            Self::Plain => raw.to_string(),
            Self::Signed(c) => {
                let v = raw - c;
                if v > 0 { format!("+{v}") } else { v.to_string() }
            }
            Self::Plus(n) => (raw + n).to_string(),
            Self::Note(base) => note_name(raw + base),
            Self::Words(words) => usize::try_from(raw).ok().and_then(|i| words.get(i)).map_or_else(|| raw.to_string(), |w| (*w).to_owned()),
            Self::Text(f) => f(raw),
        }
    }
}

/// One card parameter: its byte in the image, its raw range and default, and how it is shown.
#[derive(Clone, Copy)]
pub struct Param {
    pub offset: usize,
    pub min: u8,
    pub max: u8,
    pub default: u8,
    pub show: Show,
}

impl Param {
    /// A parameter at `offset` with raw range `min..=max`, default `min`, shown plain.
    #[must_use]
    pub const fn new(offset: usize, min: u8, max: u8) -> Self {
        Self { offset, min, max, default: min, show: Show::Plain }
    }

    /// The same parameter with another default.
    #[must_use]
    pub const fn default(self, default: u8) -> Self {
        Self { default, ..self }
    }

    /// The same parameter shown another way.
    #[must_use]
    pub const fn show(self, show: Show) -> Self {
        Self { show, ..self }
    }

    /// The same parameter `delta` bytes further on (the same field in another tone, partial or osc).
    #[must_use]
    pub const fn at(self, delta: usize) -> Self {
        Self { offset: self.offset + delta, ..self }
    }
}

/// `C-1` … `G9` for MIDI note numbers.
#[must_use]
pub fn note_name(note: i32) -> String {
    const NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    format!("{}{}", NAMES[note.rem_euclid(12) as usize], note.div_euclid(12) - 1)
}

/// How long an edit waits for the card to report it back (see [`CardUiState::keep_unconfirmed`]): the
/// 1.5 s between two reads of the card, and the second a card can take to answer.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);

/// Editor-side state of a card editor: the optimistic copy of the card image and each editor's view.
#[derive(Default)]
pub struct CardUiState {
    model: Option<Model>,
    /// The local copy of the card's temporary area, indexed by image offset.
    pub local: Vec<u8>,
    /// Whether `local` holds a complete image of the current card.
    pub has_state: bool,
    /// The last image generation taken from the engine.
    pub engine_generation: u64,
    /// The image the loaded program came with: while `following`, every image the sync adopts.
    /// Alt-click returns a control to its byte.
    reference: Vec<u8>,
    /// Whether the reference follows the engine. Set by a first image, a Program Change and a reset;
    /// cleared by the first local edit or RANDOM roll. Limit: an edit right after a Program Change, before
    /// that program's image arrives, keeps the old program's image as the reference.
    following: bool,
    last_local_edit: Option<Instant>,
    /// The image offsets edited here that the card has not reported back yet, each with its last edit's
    /// time (see [`CardUiState::keep_unconfirmed`]).
    unconfirmed: BTreeMap<usize, Instant>,
    last_sent: Vec<u8>,
    /// The VC-1 editor's page and selections.
    pub vc1: vc1::View,
    /// The VC-2 editor's page and selections.
    pub vc2: vc2::View,
    /// The engine's state, set by the editor before each frame.
    pub engine: super::EngineInfo,
    /// The engine's catalog, set by the editor each frame: on the VC-1 it names the PCM waves.
    pub catalog: Option<Arc<SynthCatalog>>,
    /// The card's 64 stored patch names as read back so far (VC-1 / VC-2 only).
    pub names: Option<PatchNames>,
    /// The last patch-name generation taken from the engine.
    pub names_generation: u64,
    /// The RANDOM state: the AMOUNT slider, the run in progress and the UNDO snapshot.
    pub random: CardRandom,
    /// The patch the VC-1 last reported as selected (see [`Self::follow_program`]).
    reported_program: Option<u8>,
    /// The PATCHES page's save screen (VC-1 only).
    pub(crate) save: save_patch::SaveMode,
    /// The HD ANALYZER page's analysis of the output, fed by the editor while the page is live.
    pub(crate) analyzer: Analyzer,
    /// The HD ANALYZER page's own state, shared by both cards.
    pub(crate) analyzer_page: PageState,
    /// Whether the audio thread reports the output muted, set by the editor each frame.
    pub audio_muted: bool,
    /// The number of MIDI messages the engine has still to send, set by the editor each frame.
    pub sysex_queued: u64,
}

impl CardUiState {
    /// Forget the image and the patch names (a new engine or another card). The views keep their pages.
    pub fn reset(&mut self) {
        self.model = None;
        self.local.clear();
        self.reference.clear();
        self.following = true;
        self.has_state = false;
        self.engine_generation = 0;
        self.last_local_edit = None;
        self.unconfirmed.clear();
        self.last_sent.clear();
        self.names = None;
        self.names_generation = 0;
        self.random.forget();
        self.save = save_patch::SaveMode::default();
        self.reported_program = None;
    }

    /// The card the image is of, once one is in.
    #[must_use]
    pub const fn model(&self) -> Option<Model> {
        self.model
    }

    /// Take a newer image from the engine, unless a local edit is still fresh (see
    /// [`super::edit_settled`]): the engine's copy may not have it yet. A first image, or one of
    /// another card, is always taken.
    pub fn sync_from_engine(&mut self, incoming: Option<CardImage>, pointer_down: bool) {
        self.sync_from_engine_at(incoming, pointer_down, Instant::now());
    }

    /// [`Self::sync_from_engine`] at the clock time `now`. During a run the image is kept for the run
    /// instead, and `local` keeps showing the run's target.
    pub(crate) fn sync_from_engine_at(&mut self, incoming: Option<CardImage>, pointer_down: bool, now: Instant) {
        let Some(image) = incoming else { return };
        let Some(model) = Model::from_card(image.card()) else { return };
        if self.is_random_running() {
            if self.model == Some(model) {
                self.engine_generation = image.generation;
                self.note_readback(image, now);
            }
            return;
        }
        let first = self.model != Some(model) || !self.has_state;
        let settled = super::edit_settled(self.last_local_edit, pointer_down, now);
        if !(first || settled) {
            return;
        }
        let len = model.image_len();
        let mut incoming: Vec<u8> = (0..len).map(|i| image.byte(i).unwrap_or(0)).collect();
        if first {
            self.following = true;
            self.unconfirmed.clear();
        }
        self.keep_unconfirmed(&mut incoming, now);
        self.local = incoming;
        if self.following && self.reference != self.local {
            self.reference.clone_from(&self.local);
        }
        self.model = Some(model);
        self.has_state = image.is_complete();
        // With an edit still unconfirmed the image is not done with: it is offered again each frame, so
        // that its bytes show once the wait ends, even if the card never sends another image.
        if self.unconfirmed.is_empty() {
            self.engine_generation = image.generation;
        }
        self.last_sent.clear();
    }

    /// Put the edits the card has not reported back yet over `incoming`. A card's image is read about
    /// every 1.5 s, so one that arrives after an edit can still be from before it, and taking it whole
    /// would move the control back. An edit is done with once an image carries it, or after
    /// [`CONFIRM_TIMEOUT`]: then the card did not take it, and its own value shows.
    fn keep_unconfirmed(&mut self, incoming: &mut [u8], now: Instant) {
        let local = &self.local;
        self.unconfirmed.retain(|&offset, &mut edited| {
            let (Some(&mine), Some(theirs)) = (local.get(offset), incoming.get_mut(offset)) else { return false };
            if *theirs == mine || now.saturating_duration_since(edited) >= CONFIRM_TIMEOUT {
                return false;
            }
            *theirs = mine;
            true
        });
    }

    /// The byte of `p` in the image the loaded program came with, clamped to the parameter's range;
    /// `None` before any image is adopted.
    #[must_use]
    pub fn reference_value(&self, p: &Param) -> Option<u8> {
        self.reference.get(p.offset).map(|&b| b.clamp(p.min, p.max))
    }

    /// The raw byte at `offset` (0 outside the image).
    #[must_use]
    pub fn get(&self, offset: usize) -> u8 {
        self.local.get(offset).copied().unwrap_or(0)
    }

    /// The raw bytes at `offset..offset + len` (shorter at the image's end).
    #[must_use]
    pub fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        let end = (offset + len).min(self.local.len());
        self.local.get(offset.min(end)..end).unwrap_or(&[])
    }

    /// The value of `p`, clamped to its range.
    #[must_use]
    pub fn value(&self, p: &Param) -> u8 {
        self.get(p.offset).clamp(p.min, p.max)
    }

    /// Write `value` to `offset`: the local copy now, and a `DT1` to the card. An identical message
    /// to the last one is not sent again.
    pub fn set(&mut self, actions: &mut Vec<NativeAction>, offset: usize, value: u8) {
        self.set_bytes(actions, offset, &[value & 0x7F]);
    }

    /// Write several bytes from `offset` in one `DT1` (a name).
    pub fn set_bytes(&mut self, actions: &mut Vec<NativeAction>, offset: usize, values: &[u8]) {
        let Some(model) = self.model else { return };
        if offset + values.len() > self.local.len() {
            return;
        }
        self.local[offset..offset + values.len()].copy_from_slice(values);
        self.following = false;
        let now = Instant::now();
        self.last_local_edit = Some(now);
        self.unconfirmed.extend((offset..offset + values.len()).map(|i| (i, now)));
        let msg = card_sysex::dt1(model, model.address_of(offset), values);
        if msg != self.last_sent {
            self.last_sent.clone_from(&msg);
            actions.push(NativeAction::MidiRaw(msg));
        }
    }

    /// Send a Program Change on MIDI channel 1 (`program` 0..=127), and a bank select first when
    /// `bank` is given. The engine re-reads the card after it. Returns `false` and sends nothing while a
    /// RANDOM run is in progress; otherwise the UNDO snapshot is dropped and the program is the card's.
    #[must_use]
    pub fn program_change(&mut self, actions: &mut Vec<NativeAction>, bank: Option<(u8, u8)>, program: u8) -> bool {
        if self.is_random_running() {
            return false;
        }
        self.adopt_program();
        let mut bytes = Vec::with_capacity(8);
        if let Some((msb, lsb)) = bank {
            bytes.extend_from_slice(&[0xB0, 0x00, msb & 0x7F, 0xB0, 0x20, lsb & 0x7F]);
        }
        bytes.extend_from_slice(&[0xC0, program & 0x7F]);
        actions.push(NativeAction::MidiRaw(bytes));
        true
    }

    /// A new program is loaded, on the card or by the editor's own Program Change: the UNDO snapshot is
    /// dropped, the edits still waiting for the card are dropped, and the images that follow are the
    /// program's own.
    pub(crate) fn adopt_program(&mut self) {
        self.random.clear_undo();
        self.following = true;
        self.last_local_edit = None;
        self.unconfirmed.clear();
        self.last_sent.clear();
    }

    /// Follow the patch the VC-1 reports: the host's program changes and a restored project select one
    /// too. Only a change of the report counts, so a program the editor has just asked for is not taken
    /// back while the card still loads it.
    pub(crate) fn follow_program(&mut self, reported: Option<u8>) {
        if reported == self.reported_program || self.is_random_running() {
            return;
        }
        self.reported_program = reported;
        if let Some(p) = reported
            && p != self.vc1.program
        {
            self.vc1.program = p;
            self.adopt_program();
        }
    }

    /// Write `bytes` into the local copy at `offset`, without a `DT1`: the card already holds them.
    pub(crate) fn write_local(&mut self, offset: usize, bytes: &[u8]) {
        if let Some(dst) = self.local.get_mut(offset..offset + bytes.len()) {
            dst.copy_from_slice(bytes);
        }
    }

    /// The loaded program is the image as it is now: the reference the Alt-click resets to.
    pub(crate) fn keep_reference(&mut self) {
        self.reference.clone_from(&self.local);
    }
}

/// A value ring bound to `p`: drag, scroll or a typed value write the parameter; Alt-click resets it to
/// the default. Double-click to type, Alt-click to reset.
#[allow(clippy::too_many_arguments, reason = "a widget: its place, look, label, state and parameter")]
pub fn ring(ui: &mut egui::Ui, id: &str, slot: Rect, size: RingSize, label: &str, st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param) {
    let show = p.show;
    let spec = RingSpec {
        label,
        value: i32::from(st.value(p)),
        min: i32::from(p.min),
        max: i32::from(p.max),
        default: i32::from(st.reference_value(p).unwrap_or(p.default)),
        signed: false,
        entry_at: None,
    };
    if let Some(v) = kit::value_ring_with(ui, id, slot, size, &spec, &|raw| show.text(raw)) {
        st.set(actions, p.offset, v.clamp(i32::from(p.min), i32::from(p.max)) as u8);
    }
}

/// The AMOUNT slider with RANDOM and UNDO on a card's HOME page, from `x` to `right`, centred on `cy`.
/// RANDOM shows the run in progress and UNDO starts the snapshot's return.
pub(crate) fn random_row(ui: &mut egui::Ui, id: &str, x: f32, right: f32, cy: f32, st: &mut CardUiState) {
    let progress = st.progress();
    let caption = match progress {
        None => "RANDOM".to_owned(),
        Some(p) => match p.kind {
            RunKind::Undo => "UNDOING…".to_owned(),
            RunKind::Roll => format!("ROLLING · {}%", (p.fraction.clamp(0.0, 1.0) * 100.0).round() as u32),
        },
    };
    let controls = kit::RandomControls {
        caption: &caption,
        fraction: progress.map(|p| p.fraction),
        muted: progress.is_some_and(|p| p.muted),
        can_roll: st.can_roll(),
        can_undo: st.can_undo(),
    };
    let (roll, undo) = kit::random_controls(ui, id, x, right, cy, &mut st.random.amount, &controls);
    if roll {
        st.start_roll_at(crate::native_ui::page_home::roll_seed(), Instant::now());
    }
    if undo {
        st.start_undo_at(Instant::now());
    }
}

/// A row of value rings, evenly spread across `row` (its height is the ring's slot height).
pub fn ring_row(ui: &mut egui::Ui, id: &str, row: Rect, size: RingSize, st: &mut CardUiState, actions: &mut Vec<NativeAction>, items: &[(&str, Param)]) {
    if items.is_empty() {
        return;
    }
    let w = row.width() / items.len() as f32;
    for (i, (label, p)) in items.iter().enumerate() {
        let slot = Rect::from_min_size(Pos2::new(row.left() + w * i as f32, row.top()), Vec2::new(w, size.slot_height()));
        ring(ui, &format!("{id}_{i}"), slot, size, label, st, actions, p);
    }
}

/// A segment selector bound to `p`, whose `Show` must be `Words` (the words are the options, raw
/// `p.min` being the first). `origin` is the left end of the baseline centre. Returns the width.
pub fn words(ui: &mut egui::Ui, id: &str, origin: Pos2, size: zerosize_ui::Type, st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param) -> f32 {
    let Show::Words(all) = p.show else { return 0.0 };
    let lo = usize::from(p.min);
    let hi = (usize::from(p.max) + 1).min(all.len());
    let options = &all[lo.min(hi)..hi];
    let selected = usize::from(st.value(p)).saturating_sub(lo);
    if let Some(i) = kit::segment(ui, id, origin, options, selected, size) {
        st.set(actions, p.offset, (lo + i) as u8);
    }
    kit::segment_width(ui.painter(), options, size)
}

/// An on/off capsule bound to `p` (0 off, anything else on; a click writes 1 or 0).
pub fn switch(ui: &mut egui::Ui, id: &str, rect: Rect, label: &str, st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param) {
    let on = st.get(p.offset) != 0;
    if kit::toggle(ui, id, rect, label, on) {
        st.set(actions, p.offset, u8::from(!on));
    }
}

/// The status line's right end: the SETUP and PANIC keys.
pub fn system_keys(ui: &mut egui::Ui, rect: Rect, st: &CardUiState, actions: &mut Vec<NativeAction>) {
    super::system_keys(ui, rect, &st.engine, actions);
}

/// The frame's three rects inside `screen`: the status line, the page content (with the body's
/// margins applied) and the navigation line.
#[must_use]
pub fn frame(screen: Rect) -> (Rect, Rect, Rect) {
    let status = Rect::from_min_size(screen.min, Vec2::new(screen.width(), STATUS_H));
    let nav = Rect::from_min_max(Pos2::new(screen.left(), screen.bottom() - NAV_H), screen.max);
    let content = Rect::from_min_max(
        Pos2::new(screen.left() + BODY_MARGIN, status.bottom() + PAGE_TOP),
        Pos2::new(screen.right() - BODY_MARGIN, nav.top()),
    );
    (status, content, nav)
}

/// Draw the editor of the card the image is of inside `screen` (640 × 480). The opaque backdrop is
/// painted only when `backdrop` is set (see `native_ui::draw`). While `setup` is open the body is left
/// empty for SETUP's page. Returns the actions and the body's rect, where that page goes.
pub fn draw(ui: &mut egui::Ui, screen: Rect, st: &mut CardUiState, backdrop: bool, setup: bool) -> (Vec<NativeAction>, Rect) {
    let mut actions = Vec::new();
    st.tick(&mut actions, Instant::now());
    if st.is_random_running() {
        ui.ctx().request_repaint();
    }
    // Save mode ends when SETUP opens, the PATCHES page is left or the card is not the VC-1's.
    if setup || st.model != Some(Model::Vc1) || st.vc1.page != vc1::PATCHES_PAGE {
        st.save.close();
    }
    st.save.tick(Instant::now(), u16::from(st.vc1.program), st.is_random_running());
    if st.save.animating() {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(screen));
    child.set_clip_rect(screen);
    if backdrop {
        child.painter().rect_filled(screen, CornerRadius::ZERO, theme::VOID);
    }
    match st.model {
        Some(Model::Vc1) => vc1::draw(&mut child, screen, st, &mut actions, setup),
        Some(Model::Vc2) => vc2::draw(&mut child, screen, st, &mut actions, setup),
        None => {}
    }
    let (_, content, _) = frame(screen);
    (actions, content)
}

/// Shared by both editors' preview tests: a complete image of `model` filled by `fill`.
#[cfg(test)]
pub(crate) fn sample_state(model: Model, fill: impl Fn(usize) -> u8) -> CardUiState {
    let mut image = CardImage::new(model);
    for block in model.blocks() {
        let data: Vec<u8> = (block.offset..block.offset + block.len).map(&fill).collect();
        let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
    }
    let mut st = CardUiState::default();
    st.sync_from_engine(Some(image), false);
    st
}

/// Shared by the PATCHES previews: the stored names `SYNTH 01` … `SYNTH 64` (synthetic, not card
/// data), filled through `PatchNames::apply` as one `DT1` per name.
#[cfg(test)]
pub(crate) fn sample_names(model: Model) -> PatchNames {
    let mut names = PatchNames::new(model);
    for patch in 0..vxt_engine::CARD_PATCHES {
        let text = format!("SYNTH {:02}", patch + 1);
        let data = match model {
            Model::Vc1 => vxt_engine::card_sysex::d50_name_codes::<18>(&text).to_vec(),
            Model::Vc2 => {
                let mut bytes = text.into_bytes();
                bytes.resize(model.name_len(), b' ');
                bytes
            }
        };
        let _ = names.apply(&card_sysex::Dt1 { model, addr: model.name_address(patch), data });
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The patch number follows the card: after a restart and after the host's program changes. A report
    /// that has not moved does not take back a program the editor has just asked for.
    #[test]
    fn the_patch_number_follows_the_cards_report() {
        let mut st = sample_state(Model::Vc1, |_| 0);
        st.follow_program(Some(12));
        assert_eq!(st.vc1.program, 12, "a restored project");
        st.vc1.program = 20;
        st.follow_program(Some(12));
        assert_eq!(st.vc1.program, 20, "the card still loads what the editor asked for");
        st.follow_program(Some(20));
        st.follow_program(Some(5));
        assert_eq!(st.vc1.program, 5, "the host's program change");
        st.reset();
        st.follow_program(Some(5));
        assert_eq!(st.vc1.program, 5);
    }

    #[test]
    fn shows_write_notes_words_and_signs() {
        assert_eq!(Show::Note(24).text(0), "C1");
        assert_eq!(Show::Note(24).text(13), "C#2");
        assert_eq!(Show::Signed(50).text(57), "+7");
        assert_eq!(Show::Signed(50).text(43), "-7");
        assert_eq!(Show::Plus(1).text(0), "1");
        assert_eq!(Show::Words(&["OFF", "ON"]).text(1), "ON");
    }

    #[test]
    fn an_edit_writes_the_local_copy_and_one_dt1() {
        let mut st = sample_state(Model::Vc1, |_| 10);
        assert!(st.has_state);
        let mut actions = Vec::new();
        st.set(&mut actions, 128, 0x1A);
        st.set(&mut actions, 128, 0x1A);
        assert_eq!(st.get(128), 0x1A);
        assert_eq!(actions.len(), 1, "the identical second edit is not sent again");
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        assert_eq!(bytes, &vec![0xF0, 0x41, 0x00, 0x14, 0x12, 0x00, 0x01, 0x00, 0x1A, 0x65, 0xF7]);
    }

    #[test]
    fn a_vc2_edit_goes_to_the_temporary_patch() {
        let mut st = sample_state(Model::Vc2, |_| 0);
        let mut actions = Vec::new();
        // Vocoder Formant Type, 10 00 05 0C.
        st.set(&mut actions, 5 * 128 + 0x0C, 1);
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        assert_eq!(bytes, &vec![0xF0, 0x41, 0x10, 0x00, 0x00, 0x0D, 0x12, 0x10, 0x00, 0x05, 0x0C, 0x01, 0x5E, 0xF7]);
    }

    /// A pointer the host reports held after its release was lost does not keep the engine's images
    /// out for good.
    #[test]
    fn a_stuck_pointer_does_not_freeze_the_card_page() {
        let model = Model::Vc1;
        let image = |generation: u64, fill: u8| {
            let mut image = CardImage::new(model);
            for block in model.blocks() {
                let data: Vec<u8> = (block.offset..block.offset + block.len).map(|_| fill).collect();
                let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
            }
            image.generation = generation;
            image
        };
        let level = Param::new(128, 0, 127);
        let mut st = CardUiState::default();
        let t = Instant::now();
        st.sync_from_engine_at(Some(image(1, 10)), true, t);
        st.sync_from_engine_at(Some(image(2, 20)), true, t);
        assert_eq!(st.value(&level), 20, "no edit to guard");

        let mut actions = Vec::new();
        st.set(&mut actions, 128, 15);
        st.sync_from_engine_at(Some(image(3, 30)), true, Instant::now() + Duration::from_secs(1));
        assert_eq!(st.value(&level), 15, "a held drag keeps its value");
        st.sync_from_engine_at(Some(image(4, 40)), true, Instant::now() + Duration::from_secs(4));
        assert_eq!(st.value(&level), 40, "a stuck pointer stops guarding");
    }

    /// An image from before an edit, arriving after it, leaves the edited value and takes the rest. The
    /// image that carries the edit ends the wait; after that the card's own changes show again.
    #[test]
    fn a_late_image_does_not_move_an_edit_back() {
        let model = Model::Vc1;
        let image = |generation: u64, fill: u8, edited: u8| {
            let mut image = CardImage::new(model);
            for block in model.blocks() {
                let data: Vec<u8> = (block.offset..block.offset + block.len).map(|i| if i == 128 { edited } else { fill }).collect();
                let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
            }
            image.generation = generation;
            image
        };
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image(1, 10, 10)), false);
        st.set(&mut Vec::new(), 128, 50);
        let t = Instant::now();
        st.sync_from_engine_at(Some(image(2, 20, 10)), false, t + Duration::from_secs(1));
        assert_eq!(st.get(128), 50, "the edit stays");
        assert_eq!(st.get(129), 20, "the other bytes are the card's");
        st.sync_from_engine_at(Some(image(3, 20, 50)), false, t + Duration::from_secs(2));
        assert_eq!(st.engine_generation, 3, "the edit is confirmed");
        st.sync_from_engine_at(Some(image(4, 20, 70)), false, t + Duration::from_millis(2100));
        assert_eq!(st.get(128), 70, "a later change of the card shows at once");
    }

    /// A card that never takes an edit wins after the wait, with no newer image: the unconfirmed image is
    /// offered again until then.
    #[test]
    fn an_edit_the_card_refuses_goes_back_after_the_wait() {
        let model = Model::Vc1;
        let mut image = CardImage::new(model);
        for block in model.blocks() {
            let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data: vec![10; block.len] });
        }
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image.clone()), false);
        st.set(&mut Vec::new(), 128, 50);
        image.generation += 1;
        let t = Instant::now();
        st.sync_from_engine_at(Some(image.clone()), false, t + Duration::from_secs(1));
        assert_eq!(st.get(128), 50);
        assert_ne!(st.engine_generation, image.generation, "the image is offered again");
        st.sync_from_engine_at(Some(image.clone()), false, t + Duration::from_secs(5));
        assert_eq!(st.get(128), 10);
        assert_eq!(st.engine_generation, image.generation);
    }

    /// A Program Change drops the edits still waiting: the new program's values show.
    #[test]
    fn a_program_change_drops_unconfirmed_edits() {
        let model = Model::Vc1;
        let mut image = CardImage::new(model);
        for block in model.blocks() {
            let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data: vec![10; block.len] });
        }
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image.clone()), false);
        let mut actions = Vec::new();
        st.set(&mut actions, 128, 50);
        assert!(st.program_change(&mut actions, None, 5));
        image.generation += 1;
        st.sync_from_engine(Some(image), false);
        assert_eq!(st.get(128), 10);
    }

    /// The reference is the image a program loaded with: the first image, and the images the engine
    /// reports until the user's first edit. A settled image after that edit does not replace it, and a
    /// Program Change makes the following images the new program's.
    #[test]
    fn the_reference_is_the_image_a_program_loaded_with() {
        let model = Model::Vc1;
        let image = |generation: u64, fill: u8| {
            let mut image = CardImage::new(model);
            for block in model.blocks() {
                let data: Vec<u8> = (block.offset..block.offset + block.len).map(|_| fill).collect();
                let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
            }
            image.generation = generation;
            image
        };
        let level = Param::new(128, 0, 127);
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image(1, 10)), false);
        assert_eq!(st.reference_value(&level), Some(10));

        let mut actions = Vec::new();
        st.set(&mut actions, 128, 15);
        st.sync_from_engine_at(Some(image(2, 20)), false, Instant::now() + Duration::from_secs(5));
        assert_eq!(st.value(&level), 20, "the settled image is shown");
        assert_eq!(st.reference_value(&level), Some(10), "but after the edit it is not the loaded program's");

        assert!(st.program_change(&mut actions, None, 5));
        st.sync_from_engine(Some(image(3, 40)), false);
        assert_eq!(st.reference_value(&level), Some(40));
    }

    #[test]
    fn a_reference_byte_is_clamped_to_the_parameter_range() {
        let p = Param::new(128, 0, 100);
        let st = sample_state(Model::Vc1, |_| 120);
        assert_eq!(st.reference_value(&p), Some(100));
        assert_eq!(CardUiState::default().reference_value(&p), None);
    }

    /// After a Program Change every block of the new program is the reference, not only the first one:
    /// the reference equals the last image adopted.
    #[test]
    fn the_reference_takes_every_block_of_a_new_card_program() {
        let model = Model::Vc1;
        let image = |generation: u64, fill: u8| {
            let mut image = CardImage::new(model);
            for block in model.blocks() {
                let data: Vec<u8> = (block.offset..block.offset + block.len).map(|_| fill).collect();
                let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
            }
            image.generation = generation;
            image
        };
        let level = Param::new(128, 0, 127);
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image(1, 10)), false);
        let mut actions = Vec::new();
        assert!(st.program_change(&mut actions, None, 5));
        st.sync_from_engine(Some(image(2, 20)), false);
        st.sync_from_engine(Some(image(3, 30)), false);
        assert_eq!(st.reference_value(&level), Some(30));
    }

    /// An edit freezes the reference: after a Program Change and a local edit, an image that carries the
    /// edit does not replace the reference, which keeps the byte it had before the edit.
    #[test]
    fn an_edit_freezes_the_reference() {
        let model = Model::Vc1;
        let image = |generation: u64, fill: u8, at: Option<(usize, u8)>| {
            let mut image = CardImage::new(model);
            for block in model.blocks() {
                let data: Vec<u8> = (block.offset..block.offset + block.len)
                    .map(|i| match at {
                        Some((offset, value)) if offset == i => value,
                        _ => fill,
                    })
                    .collect();
                let _ = image.apply(&card_sysex::Dt1 { model, addr: model.address_of(block.offset), data });
            }
            image.generation = generation;
            image
        };
        let level = Param::new(128, 0, 127);
        let mut st = CardUiState::default();
        st.sync_from_engine(Some(image(1, 10, None)), false);
        let mut actions = Vec::new();
        assert!(st.program_change(&mut actions, None, 5));
        st.set(&mut actions, 128, 99);
        let later = Instant::now() + Duration::from_secs(1);
        st.sync_from_engine_at(Some(image(2, 10, Some((128, 99)))), false, later);
        assert_eq!(st.value(&level), 99, "the edit is in the local copy");
        assert_eq!(st.reference_value(&level), Some(10), "the reference keeps the byte before the edit");
    }
}
