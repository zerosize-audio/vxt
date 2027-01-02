//! Native HD synth editor rendered with `egui` vector primitives: a 60 px status line, the pages
//! (HOME, PATCHES, OSC, FILTER, AMP, FX, MATRIX, XMOD, ARP, ANALYZER) in a 1200 × 780 body, and an 80 px
//! navigation line, all on the UI kit's 1280 × 960 canvas.
//!
//! Draws directly inside the `640×480` screen well, reading live patch state from
//! `vxt_engine::SynthState` and writing all edits as Roland `SysEx` `DT1` and MIDI Bank Select +
//! Program Change. Zero firmware GUI draw-call hooks and zero JIT overhead.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "native UI screen geometry and 7-bit/16-bit synth parameter conversions are bounded"
)]

pub mod theme;
pub mod bg3d;
pub mod card;
pub mod kit;
pub(crate) mod matrix_labels;
mod page_amp;
pub(crate) mod page_analyzer;
mod arp_record;
mod page_arp;
pub(crate) mod page_filter;
mod page_fx;
mod page_home;
mod page_matrix;
mod page_osc;
mod page_patches;
mod picker;
mod random;
mod random_run;
pub(crate) mod save_patch;
pub(crate) mod typed;
mod zone_map;

use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use zerosize_ui::metrics::{BUTTON_H, SPACE_2, SPACE_3, SPACE_6};
use zerosize_ui::{KnobStyle, Type, paint_ring, paint_tracked, tracked_width};
use vxt_engine::patch_save::{PatchSave, PatchSaveResult};
use vxt_engine::synth_state::{
    SynthCatalog, SynthState, dt1_biased, dt1_nib4_u16, dt1_u7, midi_select_patch,
};

use crate::controller::ControllerEdit;
use crate::record_feed::FeedEvent;
use crate::gain::{self, Gain, GainEdit};

use crate::analyzer::analysis::Analyzer;
use page_analyzer::PageState;

/// Pages of the HD editor, in navigation order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Home,
    Patches,
    Osc,
    Filter,
    Amp,
    Fx,
    Matrix,
    /// Modulation between all synths. The editor draws it, because the synth's place in the studio is not part of the patch.
    Xmod,
    Arp,
    Analyzer,
}

impl Page {
    pub const ALL: [Self; 10] = [Self::Home, Self::Patches, Self::Osc, Self::Filter, Self::Amp, Self::Fx, Self::Matrix, Self::Xmod, Self::Arp, Self::Analyzer];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Home => "HOME",
            Self::Patches => "PATCHES",
            Self::Osc => "OSC",
            Self::Filter => "FILTER",
            Self::Amp => "AMP",
            Self::Fx => "FX",
            Self::Matrix => "MATRIX",
            Self::Xmod => "XMOD",
            Self::Arp => "ARP",
            Self::Analyzer => "ANALYZER",
        }
    }
}

/// Sub-selection of the OSC page: oscillator 1, oscillator 2 or the MOD block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OscSel {
    #[default]
    One,
    Two,
    Mod,
}

/// Sub-selection of the FILTER page: COSM 1 or COSM 2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CosmSel {
    #[default]
    One,
    Two,
}

/// Whether a firmware test that runs on the wall clock is skipped in this build, with a note when it
/// is. A debug build emulates at about 3 % of real time: a wait the test measures in wall time holds
/// a few milliseconds of the synth, and the editor's run limits expire before the firmware answers.
#[cfg(test)]
pub(crate) fn skip_real_time_test() -> bool {
    let skip = cfg!(debug_assertions);
    if skip {
        eprintln!("skipped: runs on the wall clock, which needs an optimized build (cargo test --release)");
    }
    skip
}

/// The entries the PCM wave picker lists for `catalog`, as value and label (for the editor's tests).
#[cfg(test)]
pub(crate) fn pcm_wave_items(catalog: Option<&vxt_engine::SynthCatalog>) -> Vec<(u16, String)> {
    picker::picker_items(ActivePicker::PcmWave { osc2: false }, catalog, "")
}

/// Overlay picker popup currently open inside the `640×480` synth viewport (if any).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivePicker {
    /// The PCM wave of oscillator 1 or 2.
    PcmWave { osc2: bool },
    /// The analog wave of oscillator 1 or 2.
    AnalogWave { osc2: bool },
    MfxType,
    ChorusType,
    ReverbType,
    /// The type of COSM 1 or COSM 2.
    CosmType { cosm2: bool },
    /// The PATCHES page's category filter: ALL, or one of the 16 categories.
    PatchCategory,
    /// The category the sound is saved in, on the PATCHES page's save screen.
    SaveCategory,
    /// The source of matrix slot `slot` (`0..MATRIX_SLOTS`).
    MatrixSource { slot: u8 },
    /// The first (`second` false) or second destination of matrix slot `slot`.
    MatrixDest { slot: u8, second: bool },
}

/// Actions emitted by one frame of the native UI for `editor.rs` to dispatch.
#[derive(Clone, Debug)]
pub enum NativeAction {
    /// Send raw MIDI / Roland `SysEx` `DT1` bytes to the engine's MIDI RX port.
    MidiRaw(Vec<u8>),
    /// Write the sound into a patch slot under a name. The answer comes back to the editor.
    SavePatch(PatchSave),
    /// Open or close SETUP, a page of the screen.
    ToggleSetup,
    /// Open (true) or close (false) SETUP, as a click on the navigation line's SETUP item or on a page
    /// while it is open does.
    SetSetup(bool),
    /// All notes off.
    Panic,
    /// Keep the output muted for the next 500 ms (a random patch is being written).
    HoldMute,
    /// A random patch run has started: the mute's 30 s cap counts from now.
    RestartMuteCap,
    /// End the mute at once (a random patch run has finished or was abandoned).
    ReleaseMute,
    /// A step of a level knob's gesture (the HD rings), applied through the host.
    Gain(GainEdit),
    /// A step of a performance controller's gesture (the CONTROLLERS strip), applied through the host.
    Controller(ControllerEdit),
}

/// The engine's state as the screen's SETUP key shows it: the light in the gear's hub, and the
/// readouts in its tooltip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EngineLight {
    /// Not started.
    #[default]
    Idle,
    /// Starting or loading.
    Busy,
    /// Running.
    Ready,
    /// Stopped with an error, or dropping out.
    Warn,
}

/// What the editor tells the screen about the engine each frame.
#[derive(Clone, Debug, Default)]
pub struct EngineInfo {
    /// The light in the SETUP key.
    pub light: EngineLight,
    /// One line of readouts (state, speed, drop-outs, latency) for the SETUP key's tooltip.
    pub summary: String,
    /// The input and output level knobs, in that order.
    pub levels: [Level; 2],
    /// The five performance controllers' values (C1, C2, Pad X, Pad Y, Beam), in `Controller::ALL` order.
    pub controllers: [u8; 5],
    /// The percent of the JIT backlog compiled, while a backlog is shown; None otherwise. Draws the
    /// COMPILING pill under the system keys.
    pub compiling: Option<f32>,
}

/// One level knob as the screens show it.
#[derive(Clone, Debug, Default)]
pub struct Level {
    /// The parameter's normalized value, `0.0..=1.0`.
    pub normalized: f32,
    /// The normalized value of the parameter's default.
    pub default: f32,
    /// The value with its unit, e.g. `-3.5 dB`.
    pub text: String,
}

/// The loaded patch's state, the value an Alt-click returns a control to.
#[derive(Clone, Debug, PartialEq)]
enum Reference {
    /// Follows the engine: a patch selection, an engine-reported patch change, a reset and the sync that
    /// settles a patch all make the state the sync adopts the reference. `None` until one is adopted.
    Following(Option<SynthState>),
    /// Set by the first local edit, which ends the following. `None` if no state was ever adopted.
    Frozen(Option<SynthState>),
}

impl Default for Reference {
    fn default() -> Self {
        Self::Frozen(None)
    }
}

/// Persistent editor-side state for the native HD synth UI.
pub struct NativeUiState {
    /// Page shown in the body.
    pub page: Page,
    /// OSC page sub-selection (oscillator 1, oscillator 2, MOD).
    pub osc_sel: OscSel,
    /// FILTER page sub-selection (COSM 1 or COSM 2).
    pub cosm_sel: CosmSel,
    /// Currently edited Zone (`0..=15`, displayed as `Z01..Z16`).
    pub active_zone: u8,
    /// Local optimistic copy of the live synth state.
    pub local: SynthState,
    /// The state the loaded patch came with, and whether it still follows the engine.
    reference: Reference,
    /// Whether `local` has been seeded from the engine at least once.
    pub has_state: bool,
    /// Last `SynthState::generation` accepted from the engine.
    pub engine_generation: u64,
    /// Timestamp of the last local parameter edit (briefly suppresses stale engine echo during fast drags).
    pub last_local_edit: Option<Instant>,
    /// Patch browser search query.
    pub patch_search: String,
    /// Inline overlay picker search query (for the picker lists).
    pub picker_search: String,
    /// Currently open inline picker overlay, if any.
    pub picker: Option<ActivePicker>,
    /// Whether the MAP overlay (the 16 zones on one keyboard) is open. Opening it closes a picker, and
    /// opening a picker closes it, except a wave's list opened from the map: that one shows over it.
    pub zone_map: bool,
    /// Set by the editor before each frame while SETUP is open: no picker opens, and an open one
    /// closes (see [`NativeUiState::open_picker`]).
    pub overlays_locked: bool,
    /// Last raw MIDI packet sent (to avoid duplicating identical consecutive messages).
    last_sent_midi: Vec<u8>,
    /// The engine's state, set by the editor before each frame.
    pub engine: EngineInfo,
    /// Amount of the random patch roll, `0.0..=1.0` (not saved with the plugin state).
    pub random_amount: f32,
    /// Whether the audio thread reports the output fully muted, set by the editor before each frame.
    pub audio_muted: bool,
    /// Messages handed to the engine that have not started on the wire, set by the editor before each frame.
    pub sysex_queued: u64,
    /// The patch a selection has asked for while the engine has not reported it yet, and when it was
    /// selected. A roll or undo in that window would mix the old patch's values with the new patch
    /// number. The wait ends after [`PATCH_LOAD_TIMEOUT`].
    loading_patch: Option<(u16, Instant)>,
    /// The random patch run in progress, and the undo snapshot.
    random: random_run::RandomRun,
    /// The PATCHES page's save screen.
    pub(crate) save: save_patch::SaveMode,
    /// The category the PATCHES list shows, `None` for all patches. Kept while the editor is closed.
    pub patch_category: Option<u8>,
    /// The HD ANALYZER page's analysis of the output, fed by the editor while the page is live.
    pub(crate) analyzer: Analyzer,
    /// The HD ANALYZER page's own state: its spectrum tab and whether it follows the output.
    pub(crate) analyzer_page: PageState,
    /// The ARP page's recording, while REAL REC or STEP REC is on.
    arp_rec: Option<arp_record::Recorder>,
    /// What the editor drained from the record feed this frame. See [`RecInput`].
    pub(crate) rec_in: RecInput,
    /// What the recording has seen so far (see [`RecTrack`]).
    rec: RecTrack,
}

/// What the ARP recording has seen: whether the DAW was playing at the last recording frame and the
/// last beat it reported, when the last recorded note found no free line (seconds), and whether the
/// last playing note had no host position.
#[derive(Debug, Default)]
pub(crate) struct RecTrack {
    was_playing: bool,
    last_beat: Option<f64>,
    full_at: Option<f64>,
    no_position: bool,
    /// The recorder wrote something since the ARP page was entered (cleared on leaving it or on a
    /// patch change).
    recorded: bool,
}

/// The record feed as the editor reads it each frame: the events drained since the last frame, the
/// DAW's playing flag and beat, and the events the feed dropped while the editor fell behind.
#[derive(Debug, Default)]
pub(crate) struct RecInput {
    pub events: Vec<FeedEvent>,
    pub playing: bool,
    pub beat: Option<f64>,
    /// DAW SYNC is on: the XT's arp follows the host position.
    pub synced: bool,
    pub dropped: u64,
}

impl Default for NativeUiState {
    fn default() -> Self {
        Self {
            page: Page::Home,
            osc_sel: OscSel::One,
            cosm_sel: CosmSel::One,
            active_zone: 0,
            local: SynthState::default(),
            reference: Reference::default(),
            has_state: false,
            engine_generation: 0,
            last_local_edit: None,
            patch_search: String::new(),
            picker_search: String::new(),
            picker: None,
            zone_map: false,
            overlays_locked: false,
            last_sent_midi: Vec::new(),
            engine: EngineInfo::default(),
            random_amount: random::AMOUNT_DEFAULT,
            audio_muted: false,
            sysex_queued: 0,
            loading_patch: None,
            random: random_run::RandomRun::default(),
            save: save_patch::SaveMode::default(),
            patch_category: None,
            analyzer: Analyzer::new(),
            analyzer_page: PageState::default(),
            arp_rec: None,
            rec_in: RecInput::default(),
            rec: RecTrack::default(),
        }
    }
}

/// How long a selected patch the engine has not reported holds back its states, RANDOM and UNDO. The
/// engine publishes no state when a selection leaves it unchanged (e.g. 1 → 2 → 1 before it loads), so
/// the wait must end on its own.
const PATCH_LOAD_TIMEOUT: Duration = Duration::from_secs(2);

/// How long after an edit the engine's state is kept out, so a readback that predates the edit does
/// not move the control back.
const EDIT_SETTLE: Duration = Duration::from_millis(350);

/// How long a held pointer button extends that wait. Bounded: a host that never reports the release
/// must not freeze the page.
const HELD_EDIT_GUARD: Duration = Duration::from_secs(3);

/// Whether the engine's state may replace the page: no edit since `last_edit`'s time is fresh enough
/// to keep. A held pointer guards only an edit it made recently, since a host that loses the
/// button's release (VCV Rack does) would otherwise keep every later state out.
pub(crate) fn edit_settled(last_edit: Option<Instant>, pointer_down: bool, now: Instant) -> bool {
    last_edit.is_none_or(|t| {
        let age = now.saturating_duration_since(t);
        age > EDIT_SETTLE && !(pointer_down && age < HELD_EDIT_GUARD)
    })
}

impl NativeUiState {
    /// The patch still awaited at `now`: a selection stops being awaited after [`PATCH_LOAD_TIMEOUT`].
    fn awaited_patch_at(&self, now: Instant) -> Option<u16> {
        self.loading_patch
            .filter(|&(_, since)| now.saturating_duration_since(since) < PATCH_LOAD_TIMEOUT)
            .map(|(patch, _)| patch)
    }

    /// Open `picker` with an empty search, unless the overlays are locked (SETUP is open): then the
    /// click that asked for it is ignored.
    pub fn open_picker(&mut self, picker: ActivePicker) {
        if self.overlays_locked {
            return;
        }
        self.zone_map = false;
        self.picker_search.clear();
        self.picker = Some(picker);
    }

    /// Close every overlay of the screen (the open picker and the MAP overlay).
    pub fn close_overlays(&mut self) {
        self.picker = None;
        self.zone_map = false;
    }

    /// Clear cached state when a new engine starts (e.g. package or card switch).
    pub fn reset(&mut self) {
        self.reference = Reference::Following(None);
        self.has_state = false;
        self.engine_generation = 0;
        self.last_local_edit = None;
        self.picker = None;
        self.zone_map = false;
        self.last_sent_midi.clear();
        self.loading_patch = None;
        // A run or undo snapshot belongs to the engine that is going away: drop both (and release
        // the mute a run was holding).
        self.random.forget();
        self.save = save_patch::SaveMode::default();
        self.arp_rec = None;
        self.rec_in = RecInput::default();
        self.rec = RecTrack::default();
    }

    /// Whether the ARP page is recording (REAL REC or STEP REC on): the editor arms the record feed.
    pub(crate) fn rec_armed(&self) -> bool {
        self.arp_rec.is_some()
    }

    /// Pull a fresh `SynthState` from the engine unless the user just edited a control (less than
    /// [`EDIT_SETTLE`] ago, or less than [`HELD_EDIT_GUARD`] ago with a pointer button still held).
    pub fn sync_from_engine(&mut self, incoming: Option<SynthState>, pointer_down: bool) {
        self.sync_from_engine_at(incoming, pointer_down, Instant::now());
    }

    /// [`NativeUiState::sync_from_engine`] at the clock time `now`.
    pub(crate) fn sync_from_engine_at(&mut self, incoming: Option<SynthState>, pointer_down: bool, now: Instant) {
        let Some(st) = incoming else {
            return;
        };
        if st.patch_num != self.local.patch_num {
            // Another patch was loaded (by the front panel or another host): a roll or undo for the
            // old one is void, and a recording stops rather than write into the new patch.
            self.random.forget();
            self.arp_rec = None;
            self.rec.recorded = false;
        }
        if self.awaited_patch_at(now).is_some_and(|loading| st.patch_num != loading) {
            // The selected patch is still loading: the engine's old state is not adopted.
            self.engine_generation = st.generation;
            return;
        }
        // The awaited patch has arrived, or its wait has expired. An edit made while it loaded ended the
        // following, so the arrival takes the reference back.
        let arrived = self.loading_patch.is_some_and(|(patch, _)| patch == st.patch_num);
        self.loading_patch = None;
        if self.is_random_running() {
            // While a run writes, the engine's readbacks are kept for its settling check only.
            self.engine_generation = st.generation;
            self.note_incoming(st);
            return;
        }
        let patch_changed = !self.has_state || st.patch_num != self.local.patch_num;
        let settled = edit_settled(self.last_local_edit, pointer_down, now);
        if patch_changed || arrived {
            self.follow();
        }
        if let Reference::Following(reference) = &mut self.reference
            && (patch_changed || settled || arrived)
            && reference.as_ref() != Some(&st)
        {
            *reference = Some(st.clone());
        }
        // A patch the user picked replaces the page whatever the pointer does: the click that picked
        // it is no drag to protect.
        if patch_changed || arrived || settled {
            self.engine_generation = st.generation;
            self.leave_unused_zone(&st, patch_changed || arrived);
            self.local = st;
            self.has_state = true;
            // The engine's value may now differ from the last SysEx sent: an identical edit must go
            // out again, or the engine would keep the value it changed to.
            self.last_sent_midi.clear();
        }
    }

    /// Go back to zone 1 when a patch is loaded that plays no keys in the selected zone: such a zone
    /// usually has every section off, so the pages would show a patch that seems silent. `loaded`: `st` is
    /// known to be another patch than `local`. One loaded into the same slot is told by its name, or by
    /// the selected zone losing its keys.
    fn leave_unused_zone(&mut self, st: &SynthState, loaded: bool) {
        let plays = |st: &SynthState| zone_map::zone_keys(&st.zone_splits)[usize::from(self.active_zone)].is_some();
        if !plays(st) && (loaded || st.patch_name != self.local.patch_name || plays(&self.local)) {
            self.active_zone = 0;
        }
    }

    /// The state of the loaded patch: the value an Alt-click returns a control to. Before a patch is
    /// adopted it is `local`.
    pub(crate) fn stored(&self) -> &SynthState {
        self.known_reference().unwrap_or(&self.local)
    }

    /// The patch as it was loaded, or `None` while the engine has not reported one.
    pub(crate) fn known_reference(&self) -> Option<&SynthState> {
        match &self.reference {
            Reference::Following(state) | Reference::Frozen(state) => state.as_ref(),
        }
    }

    /// Resume following the engine: the reference keeps its state until the next adopted one replaces it.
    fn follow(&mut self) {
        let state = match std::mem::take(&mut self.reference) {
            Reference::Following(state) | Reference::Frozen(state) => state,
        };
        self.reference = Reference::Following(state);
    }

    /// End the following: the reference stays the state it has until the next patch.
    fn freeze(&mut self) {
        if let Reference::Following(state) = std::mem::take(&mut self.reference) {
            self.reference = Reference::Frozen(state);
        }
    }

    /// Record a local optimistic change and emit its Roland `SysEx` / MIDI message.
    pub(crate) fn emit(&mut self, actions: &mut Vec<NativeAction>, bytes: Vec<u8>) {
        self.last_local_edit = Some(Instant::now());
        self.freeze();
        if bytes != self.last_sent_midi {
            self.last_sent_midi.clone_from(&bytes);
            actions.push(NativeAction::MidiRaw(bytes));
        }
    }

    /// The engine's answer to a save. A sound written into another slot is followed there, as a
    /// selection is (the engine has selected it already); one written into the patch being edited
    /// becomes the reference the knobs reset to.
    pub(crate) fn patch_save_result(&mut self, result: PatchSaveResult, now: Instant) {
        let Some(written) = self.save.answer(result, now) else { return };
        if let Some(category) = written.category {
            self.local.category = category;
        }
        if written.selected {
            self.random.forget();
            if self.local.patch_num != written.slot {
                self.loading_patch = Some((written.slot, now));
                self.local.patch_num = written.slot;
            }
            self.local.patch_name = written.name;
            self.follow();
            self.last_local_edit = None;
            self.last_sent_midi.clear();
        } else {
            self.local.patch_name = written.name;
            self.reference = Reference::Following(Some(self.local.clone()));
        }
    }

    /// Emit a patch change via MIDI Bank Select + PC (always sent even if repeated).
    pub(crate) fn select_patch(&mut self, actions: &mut Vec<NativeAction>, patch_0based: u16, catalog: Option<&SynthCatalog>) {
        self.select_patch_at(actions, patch_0based, catalog, Instant::now());
    }

    /// [`NativeUiState::select_patch`] at the clock time `now`, which starts the load wait.
    pub(crate) fn select_patch_at(&mut self, actions: &mut Vec<NativeAction>, patch_0based: u16, catalog: Option<&SynthCatalog>, now: Instant) {
        if self.is_random_running() {
            return;
        }
        let p = patch_0based.min(511);
        // A different patch is loading until the engine reports it, or until the wait expires. Selecting
        // the loaded patch again does not wait: the engine may not publish a state that is unchanged.
        if p != self.local.patch_num {
            self.loading_patch = Some((p, now));
        }
        // The undo snapshot and any run belong to the patch that is leaving.
        self.random.forget();
        self.local.patch_num = p;
        self.follow();
        if let Some(entry) = catalog.and_then(|c| c.patches.get(usize::from(p))) {
            entry.name.clone_into(&mut self.local.patch_name);
        }
        self.last_local_edit = None; // Allow engine's freshly loaded patch state to sync immediately.
        self.last_sent_midi.clear();
        actions.push(NativeAction::MidiRaw(midi_select_patch(p)));
    }
}

/// The HD editor's canvas in points: the UI kit's 1280 × 960.
#[cfg(test)]
pub(crate) const CANVAS: Vec2 = Vec2::new(zerosize_ui::metrics::CANVAS_W, zerosize_ui::metrics::CANVAS_H);
/// Height of the status line at the top of the editor: the UI kit's header.
const STATUS_H: f32 = zerosize_ui::metrics::HEADER_H;
/// Height of the navigation line at the bottom of the editor: the UI kit's tab bar.
pub(crate) const NAV_H: f32 = zerosize_ui::metrics::TABBAR_H;
/// Side margin of the page body: the UI kit's content inset.
pub(crate) const BODY_MARGIN: f32 = zerosize_ui::metrics::SPACE_10;
/// Space between the status line's hairline and the first row of every page. Pages draw from the
/// content rect, which starts this far below the body, so all of them share it.
const PAGE_TOP: f32 = zerosize_ui::metrics::SPACE_10;
/// Height of the sub-selector row above OSC and FILTER pages.
const SELECTOR_H: f32 = 48.0;
/// Gap between status line items: the kit's `SPACE_6`.
pub(crate) const STATUS_GAP: f32 = SPACE_6;
/// Gap between a status-line caption and the value or control after it.
pub(crate) const CAPTION_GAP: f32 = SPACE_3;
/// Height of a status-line value's box, for the typed field and the hover.
const STATUS_TEXT_H: f32 = 24.0;
/// Width of a stepper's chevron hit area.
const CHEVRON_W: f32 = 16.0;
/// Widths of the level cells (`IN`, `OUT`: the label on the left, the ring at the right), their height
/// and the gap between the two. The rings are twice the old size, so the cells are too.
const LEVEL_CELL_W: [f32; 2] = [52.0, 60.0];
const LEVEL_CELL_H: f32 = 32.0;
const LEVEL_CELL_GAP: f32 = SPACE_3;
/// Radius of a level ring, to its centre line.
const LEVEL_RING_R: f32 = 12.0;
/// Width the level rings take in a status line, with the gap that follows them.
pub(crate) const LEVEL_RINGS_SPAN: f32 = LEVEL_CELL_W[0] + LEVEL_CELL_W[1] + LEVEL_CELL_GAP + STATUS_GAP;
/// The widths of the system keys (SETUP, PANIC) and of their group.
pub(crate) const SYSTEM_KEY_WIDTHS: [f32; 2] = [40.0, 40.0];
pub(crate) const SYSTEM_KEYS_W: f32 = SYSTEM_KEY_WIDTHS[0] + SYSTEM_KEY_WIDTHS[1];

/// The label of SETUP in a navigation line.
pub(crate) const SETUP_LABEL: &str = "SETUP";

/// The labels of a navigation line: the editor's pages, then SETUP.
#[must_use]
pub(crate) fn nav_labels(pages: &[&'static str]) -> Vec<&'static str> {
    let mut labels = pages.to_vec();
    labels.push(SETUP_LABEL);
    labels
}

/// What a click on navigation item `item` of a line of `pages` pages (SETUP is the item after them)
/// does while SETUP is `setup` open: the page it selects (none for SETUP) and the SETUP action it
/// sends. A page leaves SETUP when it is open; SETUP opens it.
#[must_use]
pub(crate) fn nav_click(item: usize, pages: usize, setup: bool) -> (Option<usize>, Option<NativeAction>) {
    if item == pages {
        (None, Some(NativeAction::SetSetup(true)))
    } else {
        (Some(item), setup.then_some(NativeAction::SetSetup(false)))
    }
}

/// An editor's navigation line: its `pages`, then SETUP. `page` is the page shown; while `setup` is
/// open SETUP is the active item instead. Returns the page clicked, and pushes the SETUP action the
/// click sends.
pub(crate) fn nav_line_with_setup(
    ui: &mut egui::Ui,
    id: &str,
    rect: Rect,
    pages: &[&'static str],
    page: usize,
    setup: bool,
    actions: &mut Vec<NativeAction>,
) -> Option<usize> {
    let labels = nav_labels(pages);
    let active = if setup { pages.len() } else { page };
    let item = kit::nav_line(ui, id, rect, &labels, active)?;
    let (page, action) = nav_click(item, pages.len(), setup);
    actions.extend(action);
    page
}

/// Draw the complete native `640×480` HD synth editor inside `screen_rect`: the 24 px status line,
/// the current page in the 640 × 416 body (24 px side margins, 16 px above the first row) and the 40 px
/// navigation line. The opaque backdrop is painted only when `backdrop` is set: a 3D background
/// behind the editor is drawn in its place. While `setup` is open the body is left empty for SETUP's
/// page, and SETUP is the active navigation item. Returns the actions and the body's rect.
pub fn draw(
    ui: &mut egui::Ui,
    screen_rect: Rect,
    state: &mut NativeUiState,
    catalog: Option<&SynthCatalog>,
    backdrop: bool,
    setup: bool,
) -> (Vec<NativeAction>, Rect) {
    let mut actions = Vec::new();
    state.tick(&mut actions, Instant::now());
    // Leaving the ARP page, or opening SETUP over it, ends the recording; events not read then go.
    if state.page != Page::Arp {
        state.arp_rec = None;
        state.rec.recorded = false;
    }
    if state.page != Page::Arp || setup {
        state.rec_in.events.clear();
    }
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(screen_rect));
    child.set_clip_rect(screen_rect);

    // Canvas backdrop
    if backdrop {
        child.painter().rect_filled(screen_rect, CornerRadius::ZERO, theme::VOID);
    }

    let status_r = Rect::from_min_size(screen_rect.min, Vec2::new(screen_rect.width(), STATUS_H));
    let nav_r = Rect::from_min_max(Pos2::new(screen_rect.left(), screen_rect.bottom() - NAV_H), screen_rect.max);
    let body_r = Rect::from_min_max(Pos2::new(screen_rect.left(), status_r.bottom()), Pos2::new(screen_rect.right(), nav_r.top()));
    let content = Rect::from_min_max(
        Pos2::new(body_r.left() + BODY_MARGIN, body_r.top() + PAGE_TOP),
        Pos2::new(body_r.right() - BODY_MARGIN, body_r.bottom()),
    );

    zerosize_ui::bands(&child, screen_rect);
    draw_status_line(&mut child, status_r, state, &mut actions);
    if let Some(progress) = state.progress() {
        zone_dots(&child, status_r, &progress);
        child.ctx().request_repaint();
    }
    // While SETUP is open no picker or map opens, and an open one closes.
    if state.overlays_locked {
        state.close_overlays();
    }

    // Save mode ends when SETUP opens, the page is left, a RANDOM run starts or the patch changes.
    if setup || state.page != Page::Patches {
        state.save.close();
    }
    state.save.tick(Instant::now(), state.local.patch_num, state.is_random_running());
    if state.save.animating() {
        child.ctx().request_repaint_after(Duration::from_millis(100));
    }

    if !setup {
        match state.page {
            Page::Home => page_home::draw(&mut child, content, state, catalog, &mut actions),
            Page::Patches => page_patches::draw(&mut child, content, state, catalog, &mut actions),
            Page::Osc => page_osc::draw(&mut child, content, state, catalog, &mut actions),
            Page::Filter => page_filter::draw(&mut child, content, state, catalog, &mut actions),
            Page::Amp => page_amp::draw(&mut child, content, state, catalog, &mut actions),
            Page::Fx => page_fx::draw(&mut child, content, state, catalog, &mut actions),
            Page::Matrix => page_matrix::draw(&mut child, content, state, catalog, &mut actions),
            Page::Xmod => {}
            Page::Arp => page_arp::draw(&mut child, content, state, catalog, &mut actions),
            Page::Analyzer => page_analyzer::draw(&mut child, content, &mut state.analyzer, &mut state.analyzer_page),
        }

        // The open picker, or else the MAP overlay: a wave's list opened from the map shows over it.
        if let Some(picker) = state.picker {
            picker::draw_picker_overlay(&mut child, body_r, state, catalog, picker, &mut actions);
        } else if state.zone_map {
            zone_map::draw_zone_map(&mut child, body_r, state, catalog);
        }
    }

    draw_nav(&mut child, nav_r, state, setup, &mut actions);

    (actions, content)
}

/// Pitch of the zone dots under the status line's zone indicator.
const ZONE_DOT_PITCH: f32 = 10.0;

/// A status-line caption (`Type::CAPTION`, tracked) with its left end at `pos`, in `color`. Returns its width.
fn status_caption(painter: &egui::Painter, pos: Pos2, text: &str, color: Color32) -> f32 {
    paint_tracked(painter, pos, Align2::LEFT_CENTER, text, Type::CAPTION, color).width()
}

/// Width of a status-line value (`Type::READOUT`).
fn status_readout_width(painter: &egui::Painter, text: &str) -> f32 {
    tracked_width(painter, Type::READOUT, text)
}

/// The box a status-line value `width` wide at `x` takes, centred on `cy`: where a typed field centres.
fn status_text_rect(x: f32, cy: f32, width: f32) -> Rect {
    Rect::from_min_size(Pos2::new(x, cy - STATUS_TEXT_H / 2.0), Vec2::new(width, STATUS_TEXT_H))
}

/// Under the status line's zone indicator: 16 dots, one per zone, filled ACCENT once the writes of
/// that zone have been sent during a roll or an undo.
fn zone_dots(ui: &egui::Ui, status: Rect, progress: &random_run::Progress) {
    let painter = ui.painter();
    let y = status.bottom() + 6.0;
    for (i, &done) in progress.zones_done.iter().enumerate() {
        let x = status.left() + BODY_MARGIN + ZONE_DOT_PITCH * i as f32;
        let color = if done { theme::ACCENT } else { theme::TRACK };
        painter.rect_filled(Rect::from_min_size(Pos2::new(x, y), Vec2::new(6.0, 3.0)), CornerRadius::ZERO, color);
    }
}

/// Split a page's content into the selector row on top and the body below it.
pub(crate) fn selector_row(content: Rect) -> (Rect, Rect) {
    let row = Rect::from_min_size(content.min, Vec2::new(content.width(), SELECTOR_H));
    let body = Rect::from_min_max(Pos2::new(content.left(), row.bottom()), content.max);
    (row, body)
}

/// Status line: zone, structure, mono/poly, tempo, octave, ARP, PORTA on the left flow, the system
/// keys on the right. Items are laid out by their measured width.
#[allow(clippy::too_many_lines, reason = "one flowing status row: items are laid out in order")]
fn draw_status_line(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let z_idx = state.active_zone;
    let zi = usize::from(z_idx);
    let mut x = rect.left() + BODY_MARGIN;

    // Zone: `ZONE ‹ Z01 ›`, the chevrons or the scroll wheel step through the 16 zones
    let zone_val = format!("Z{:02}", z_idx + 1);
    let zone = stepper_item(ui, rect, x, "status_zone", "ZONE", &zone_val, true);
    if zone.step != 0 {
        state.step_zone(zone.step);
    }
    if let Some(z) = stepper_entry(ui, "status_zone", &zone, &zone_val, (0, 15), &|v| format!("Z{:02}", v + 1)) {
        state.step_zone(z - i32::from(z_idx));
    }
    x = zone.end + STATUS_GAP;

    // MAP: the zone overlay, orange while it is open. Opening it closes a picker.
    let (map, map_end) = status_switch(ui, "status_map", x, cy, "MAP", state.zone_map);
    if map && !state.overlays_locked {
        state.zone_map = !state.zone_map;
        state.picker = None;
    }
    x = map_end + STATUS_GAP;

    // Structure: `STRUCT 1 2 3`
    let seg_x = x + status_caption(&painter, Pos2::new(x, cy), "STRUCT", theme::INK_SEC) + CAPTION_GAP;
    let structure = usize::from(state.local.zones[zi].structure);
    if let Some(ns) = kit::segment(ui, "status_struct", Pos2::new(seg_x, cy), &["1", "2", "3"], structure, Type::SEGMENT) {
        let bytes = page_osc::structure_write(state, ns as u8);
        state.emit(actions, bytes);
    }
    x = seg_x + kit::segment_width(&painter, &["1", "2", "3"], Type::SEGMENT) + STATUS_GAP;

    // Mono / poly
    let mp_opts = ["MONO", "POLY"];
    if let Some(mp) = kit::segment(ui, "status_mp", Pos2::new(x, cy), &mp_opts, usize::from(state.local.mono_poly), Type::SEGMENT) {
        let bytes = page_osc::mono_poly_write(state, mp as u8);
        state.emit(actions, bytes);
    }
    x += kit::segment_width(&painter, &mp_opts, Type::SEGMENT) + STATUS_GAP;

    // Tempo: drag or scroll over `BPM 120.0`
    let cap_w = status_caption(&painter, Pos2::new(x, cy), "BPM", theme::INK_SEC);
    let tempo_txt = tenths_text(i32::from(state.local.tempo_x10));
    let val_x = x + cap_w + CAPTION_GAP;
    let val_w = status_readout_width(&painter, &tempo_txt);
    let tempo_r = Rect::from_min_max(Pos2::new(x, rect.top()), Pos2::new(val_x + val_w + 2.0, rect.bottom()));
    let tempo_resp = ui.interact(tempo_r, ui.scope_id().with("status_tempo"), Sense::click_and_drag());
    let tempo_key = status_typing_key(ui, "status_tempo");
    if typed::alt_clicked(ui, &tempo_resp) {
        set_tempo(state, actions, 1200);
    } else if !typed::is_open(ui.ctx(), tempo_key) {
        if tempo_resp.drag_started() {
            ui.ctx().data_mut(|m| m.insert_temp(ui.scope_id().with("status_tempo_acc"), 0.0_f32));
        }
        if tempo_resp.dragged() {
            // Sub-step movement is kept in egui memory, so slow drags add up like `value_ring` does.
            let acc_id = ui.scope_id().with("status_tempo_acc");
            let d = tempo_resp.drag_delta();
            let acc = ui.ctx().data_mut(|m| m.get_temp::<f32>(acc_id).unwrap_or(0.0)) + (d.x - d.y) * 2.0;
            let step = acc.trunc() as i32;
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, acc - step as f32));
            if step != 0 {
                set_tempo(state, actions, i32::from(state.local.tempo_x10) + step);
            }
        } else if tempo_resp.hovered() {
            let scroll = crate::native_ui::kit::wheel(ui);
            if scroll.abs() > 0.5 {
                set_tempo(state, actions, i32::from(state.local.tempo_x10) + if scroll > 0.0 { 10 } else { -10 });
            }
        }
    }
    let tempo_value_r = status_text_rect(val_x, cy, val_w);
    let open = (tempo_resp.double_clicked() && !ui.input(|i| i.modifiers.alt)).then(|| tempo_txt.clone());
    if let Some(v) = typed::entry(ui, tempo_key, open, tempo_value_r, &|t| typed::read(t, 200, 2500, &tenths_text)) {
        set_tempo(state, actions, v);
    }
    let tempo_hot = tempo_resp.hovered() || tempo_resp.dragged();
    if !typed::is_open(ui.ctx(), tempo_key) {
        let color = if tempo_hot { theme::ACCENT } else { theme::INK };
        paint_tracked(&painter, Pos2::new(val_x, cy), Align2::LEFT_CENTER, &tempo_txt, Type::READOUT, color);
    }
    x = tempo_r.right() + STATUS_GAP;

    // Octave shift: `OCT ‹ +0 ›` (wraps at -3 and +3 like the old stepper)
    let oct_txt = format!("{:+}", state.local.octave_shift);
    let oct = stepper_item(ui, rect, x, "status_oct", "OCT", &oct_txt, false);
    let cur = i32::from(state.local.octave_shift);
    let typed_oct = stepper_entry(ui, "status_oct", &oct, &oct_txt, (-3, 3), &|v| format!("{v:+}"));
    let next_oct = if oct.alt_clicked {
        Some(0)
    } else if oct.step != 0 {
        Some((cur + 3 + oct.step).rem_euclid(7) - 3)
    } else {
        typed_oct
    };
    if let Some(next) = next_oct.filter(|&o| o != cur) {
        state.local.octave_shift = next as i8;
        state.emit(actions, dt1_biased([0x10, 0x00, 0x00, 0x0F], next, 4));
    }
    x = oct.end + STATUS_GAP;

    // ARP and PORTA: text switches like the segments around them, orange when on. Outlined
    // capsules would not leave room for the level rings.
    let (arp, nx) = status_switch(ui, "status_arp", x, cy, "ARP", state.local.arp_sw);
    if arp {
        state.local.arp_sw = !state.local.arp_sw;
        state.emit(actions, dt1_u7([0x10, 0x00, 0x08, 0x03], u8::from(state.local.arp_sw)));
    }
    let (porta, _) = status_switch(ui, "status_porta", nx + STATUS_GAP, cy, "PORTA", state.local.porta_sw);
    if porta {
        state.local.porta_sw = !state.local.porta_sw;
        state.emit(actions, dt1_u7([0x10, 0x00, 0x00, 0x12], u8::from(state.local.porta_sw)));
    }

    system_keys(ui, rect, &state.engine, actions);
}

/// The keys at the status line's right end, one outlined group: SETUP (a gear whose hub is the
/// engine's light) and PANIC (all notes off). The group is a kit button's height, centred in `rect`,
/// and the level rings sit to its left.
pub(crate) fn system_keys(ui: &mut egui::Ui, rect: Rect, engine: &EngineInfo, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let group = Rect::from_min_size(
        Pos2::new(rect.right() - BODY_MARGIN - SYSTEM_KEYS_W, cy - BUTTON_H / 2.0),
        Vec2::new(SYSTEM_KEYS_W, BUTTON_H),
    );
    let mut x = group.left();
    let mut cells = [Rect::NOTHING; 2];
    for (cell, w) in cells.iter_mut().zip(SYSTEM_KEY_WIDTHS) {
        *cell = Rect::from_min_size(Pos2::new(x, group.top()), Vec2::new(w, group.height()));
        x += w;
    }
    let [setup, panic] = cells;
    level_rings(ui, group.left() - STATUS_GAP, cy, &engine.levels, actions);
    let setup_resp = ui.interact(setup, ui.scope_id().with("key_setup"), Sense::click());
    let panic_resp = ui.interact(panic, ui.scope_id().with("key_panic"), Sense::click());

    for (cell, resp) in [(setup, &setup_resp), (panic, &panic_resp)] {
        if resp.hovered() {
            painter.rect_filled(cell.shrink(1.0), CornerRadius::same(1), theme::HOVER);
        }
    }
    painter.rect_stroke(group, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
    let divider = setup.right();
    painter.line_segment(
        [Pos2::new(divider, group.top() + 6.0), Pos2::new(divider, group.bottom() - 6.0)],
        Stroke::new(1.0_f32, theme::HAIRLINE_HI),
    );
    let ink = |resp: &egui::Response| if resp.hovered() { theme::ACCENT } else { theme::INK_SEC };

    // SETUP: an eight-toothed gear; its hub is the engine's light.
    let c = setup.center();
    let gear = Stroke::new(1.4_f32, ink(&setup_resp));
    painter.circle_stroke(c, 6.0, gear);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let dir = Vec2::angled(a);
        painter.line_segment([c + dir * 6.0, c + dir * 10.0], Stroke::new(2.2_f32, ink(&setup_resp)));
    }
    let light = match engine.light {
        EngineLight::Idle => theme::INK_MUTED,
        EngineLight::Busy => theme::ACCENT,
        EngineLight::Ready => theme::INK,
        EngineLight::Warn => egui::Color32::from_rgb(0xE0, 0x36, 0x2A),
    };
    painter.circle_filled(c, 2.5, light);

    // PANIC: a stop square in a ring.
    let c = panic.center();
    painter.circle_stroke(c, 9.0, Stroke::new(1.4_f32, ink(&panic_resp)));
    painter.rect_filled(Rect::from_center_size(c, Vec2::splat(7.0)), CornerRadius::ZERO, ink(&panic_resp));

    if setup_resp.clicked() {
        actions.push(NativeAction::ToggleSetup);
    }
    if panic_resp.clicked() {
        actions.push(NativeAction::Panic);
    }
    let tip = if engine.summary.is_empty() {
        "SETUP: package, sounds, display and the engine's numbers.".to_owned()
    } else {
        format!("SETUP: package, sounds, display and the engine's numbers.\n{}", engine.summary)
    };
    setup_resp.on_hover_text(tip);
    panic_resp.on_hover_text("PANIC: all notes off, releases every held note.");
    if let Some(percent) = engine.compiling {
        compiling_pill(ui, group, percent);
    }
}

/// The text of the COMPILING pill: the backlog's percent, to the nearest whole number.
pub(crate) fn compiling_label(percent: f32) -> String {
    format!("COMPILING {percent:.0}%")
}

/// The COMPILING pill under the system keys, right-aligned to `keys`: the text, and a bar along the
/// bottom edge that fills with the percent. It is painted on the foreground layer so the panel
/// beneath does not cover it, and its hover says why the CPU runs high.
fn compiling_pill(ui: &mut egui::Ui, keys: Rect, percent: f32) {
    let text = compiling_label(percent);
    let width = tracked_width(ui.painter(), Type::STATUS, &text) + 24.0;
    let rect = Rect::from_min_size(Pos2::new(keys.right() - width, keys.bottom() + 8.0), Vec2::new(width, 24.0));
    let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, ui.scope_id().with("compiling_pill")));
    painter.rect_filled(rect, CornerRadius::same(2), theme::with_alpha(theme::VOID, 230));
    painter.rect_stroke(rect, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
    paint_tracked(&painter, rect.center(), Align2::CENTER_CENTER, &text, Type::STATUS, theme::ACCENT);
    let fill = (rect.width() - 2.0) * percent.clamp(0.0, 100.0) / 100.0;
    let bar = Rect::from_min_size(Pos2::new(rect.left() + 1.0, rect.bottom() - 3.0), Vec2::new(fill, 2.0));
    painter.rect_filled(bar, CornerRadius::ZERO, theme::ACCENT);
    ui.interact(rect, ui.scope_id().with("compiling_pill"), Sense::hover()).on_hover_text(crate::skin::COMPILING_TIP);
}

/// A level in tenths of a dB as the typed field shows it: `-3.5`, `+1.5`, `0.0` for zero.
fn db_text(tenths: i32) -> String {
    format!("{:+.1}", tenths as f32 / 10.0).replace("+0.0", "0.0")
}

/// The `IN` and `OUT` level rings, ending at `right`: each a label and a ring that shows the
/// knob's position. Drag or scroll turns the level, a double-click opens a field to type it in dB,
/// and Alt-click returns it to 0 dB.
fn level_rings(ui: &mut egui::Ui, right: f32, cy: f32, levels: &[Level; 2], actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let keys = [(Gain::Input, "key_in", "IN"), (Gain::Output, "key_out", "OUT")];
    let mut x = right - LEVEL_CELL_W[0] - LEVEL_CELL_W[1] - LEVEL_CELL_GAP;
    for (((g, salt, label), level), w) in keys.into_iter().zip(levels).zip(LEVEL_CELL_W) {
        let cell = Rect::from_min_size(Pos2::new(x, cy - LEVEL_CELL_H / 2.0), Vec2::new(w, LEVEL_CELL_H));
        let resp = ui.interact(cell, ui.scope_id().with(salt), Sense::click_and_drag());
        let key = status_typing_key(ui, salt);
        let mut edits = Vec::new();
        if !typed::is_open(ui.ctx(), key) {
            gain::interact(ui, &resp, g, level.normalized, level.default, &mut edits);
        }
        let double_clicked = resp.double_clicked() && !ui.input(|i| i.modifiers.alt);
        let open = double_clicked.then(|| db_text((gain::db_of(level.normalized) * 10.0).round() as i32));
        let read = |t: &str| typed::read(t, -120, 120, &db_text);
        if let Some(tenths) = typed::entry(ui, key, open, cell, &read) {
            gain::set_gesture(ui, resp.id, g, gain::normalized_of(tenths as f32 / 10.0), &mut edits);
        }
        actions.extend(edits.into_iter().map(NativeAction::Gain));

        let hot = resp.hovered() || resp.dragged();
        let shown = gain::shown(ui, &resp, level.normalized);
        paint_tracked(&painter, Pos2::new(cell.left(), cell.center().y), Align2::LEFT_CENTER, label, Type::CAPTION, if hot { theme::ACCENT } else { theme::INK_SEC });
        // The kit's knob drawn at the cell's right end: 0 dB is the top, the arc runs from there to the
        // level, left for a cut, right for a boost.
        let centre = Pos2::new(cell.right() - LEVEL_RING_R, cell.center().y);
        let frac = (gain::degrees(shown) + 135.0) / 270.0;
        paint_ring(&painter, &theme::SKIN, centre, LEVEL_RING_R, frac, 0.5, hot, KnobStyle::Dot);

        resp.on_hover_text(format!("{label} {} · drag or scroll, double-click to type, Alt-click for 0 dB", level.text));
        x += w + LEVEL_CELL_GAP;
    }
}

/// A status line on/off switch drawn as a segment option: orange when on. Returns whether it was
/// clicked and the x where it ends.
fn status_switch(ui: &mut egui::Ui, id: &str, x: f32, cy: f32, label: &str, on: bool) -> (bool, f32) {
    let w = kit::segment_width(ui.painter(), &[label], Type::SEGMENT);
    let hit = Rect::from_min_max(Pos2::new(x - SPACE_2, cy - BUTTON_H / 2.0), Pos2::new(x + w + SPACE_2, cy + BUTTON_H / 2.0));
    let resp = ui.interact(hit, ui.scope_id().with(id), Sense::click());
    let color = if on {
        theme::ACCENT
    } else if resp.hovered() {
        theme::INK
    } else {
        theme::INK_SEC
    };
    paint_tracked(ui.painter(), Pos2::new(x, cy), Align2::LEFT_CENTER, label, Type::SEGMENT, color);
    (resp.clicked(), x + w)
}





/// One `CAPTION ‹ value ›` stepper as drawn this frame. `step` is what a chevron click or a scroll
/// asked for (`-1`, `0` or `1`), and `end` is where the item ends. `value` is the value's own area,
/// which senses the double-click that opens the typed-value field and the Alt-click that resets.
pub(crate) struct Stepper {
    pub step: i32,
    pub end: f32,
    pub value: Rect,
    pub double_clicked: bool,
    pub alt_clicked: bool,
}

/// The key of the typed-value field of the status or stepper control `id`, the same for every frame of it.
pub(crate) fn status_typing_key(ui: &egui::Ui, id: &str) -> egui::Id {
    ui.scope_id().with((id, "typed"))
}

/// A level in tenths of a BPM as the tempo shows it: `120.0`.
pub(crate) fn tenths_text(x10: i32) -> String {
    format!("{:.1}", x10 as f32 / 10.0)
}

/// Runs the typed-value field of the stepper `id` over its value. It opens on the double-click frame
/// showing `shown`, and returns the value Enter read.
pub(crate) fn stepper_entry(ui: &mut egui::Ui, id: &str, s: &Stepper, shown: &str, range: (i32, i32), label: &dyn Fn(i32) -> String) -> Option<i32> {
    let key = status_typing_key(ui, id);
    let open = s.double_clicked.then(|| shown.to_owned());
    let read = |t: &str| typed::read(t, range.0, range.1, label);
    typed::entry(ui, key, open, s.value, &read)
}

/// Tiny stepper for the status line and the VC-2 card: `CAPTION ‹ value ›`. A chevron click or a
/// scroll step is reported as `-1` or `1`. Nothing steps while the value's field is open.
pub(crate) fn stepper_item(ui: &mut egui::Ui, rect: Rect, x: f32, id: &str, caption: &str, value: &str, accent: bool) -> Stepper {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let cap_w = status_caption(&painter, Pos2::new(x, cy), caption, theme::INK_SEC);
    let val_w = status_readout_width(&painter, value);
    let chevron = |left: f32| Rect::from_min_size(Pos2::new(left, cy - BUTTON_H / 2.0), Vec2::new(CHEVRON_W, BUTTON_H));
    let dec_r = chevron(x + cap_w + CAPTION_GAP);
    let val_x = dec_r.right() + SPACE_2;
    let inc_r = chevron(val_x + val_w + SPACE_2);
    let value_r = status_text_rect(val_x, cy, val_w);
    let dec = ui.interact(dec_r, ui.scope_id().with((id, "dec")), Sense::click());
    let inc = ui.interact(inc_r, ui.scope_id().with((id, "inc")), Sense::click());
    let area = ui.interact(Rect::from_min_max(dec_r.min, inc_r.max), ui.scope_id().with((id, "area")), Sense::hover());
    let value_resp = ui.interact(value_r, ui.scope_id().with((id, "value")), Sense::click());
    let alt_clicked = typed::alt_clicked(ui, &value_resp);
    let double_clicked = value_resp.double_clicked() && !alt_clicked;
    let open = typed::is_open(ui.ctx(), status_typing_key(ui, id));

    kit::draw_chevron(&painter, dec_r.center(), -1, if dec.hovered() { theme::INK } else { theme::INK_SEC });
    kit::draw_chevron(&painter, inc_r.center(), 1, if inc.hovered() { theme::INK } else { theme::INK_SEC });
    if !open {
        let color = if accent { theme::ACCENT } else { theme::INK };
        paint_tracked(&painter, Pos2::new(val_x, cy), Align2::LEFT_CENTER, value, Type::READOUT, color);
    }

    // While the field is open it takes the value: no chevron click or wheel step until it closes.
    let mut step = 0;
    if !open && dec.clicked() {
        step = -1;
    } else if !open && inc.clicked() {
        step = 1;
    } else if !open && area.hovered() {
        let scroll = crate::native_ui::kit::wheel(ui);
        if scroll.abs() > 0.5 {
            step = if scroll > 0.0 { 1 } else { -1 };
        }
    }
    Stepper { step, end: inc_r.right(), value: value_r, double_clicked, alt_clicked }
}

/// Set the tempo (`20.0..250.0` BPM, stored ×10) and emit it when it changed.
fn set_tempo(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, raw: i32) {
    let next = raw.clamp(200, 2500) as u16;
    if next != state.local.tempo_x10 {
        state.local.tempo_x10 = next;
        state.emit(actions, dt1_nib4_u16([0x10, 0x00, 0x00, 0x17], next));
    }
}

/// Navigation line: the pages and SETUP spread across the bottom at the body margins (see
/// `kit::nav_line`).
fn draw_nav(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, setup: bool, actions: &mut Vec<NativeAction>) {
    let pages = Page::ALL.map(Page::label);
    let current = Page::ALL.iter().position(|&page| page == state.page).unwrap_or(0);
    if let Some(i) = nav_line_with_setup(ui, "nav_page", rect, &pages, current, setup, actions) {
        state.page = Page::ALL[i];
        state.picker = None;
        state.zone_map = false;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use egui::{Event, Modifiers};
    use crate::native_ui::typed::{self, harness::{Screen, click, enter, text}};
    use vxt_engine::synth_state::{MATRIX_SLOTS, MatrixSlot, PatchEntry, WaveEntry};

    /// The ARP page's sample pattern: 16 steps, UP&DOWN motif, with notes, ties and a CC 74 ramp.
    fn sample_arp() -> vxt_engine::synth_state::ArpState {
        use vxt_engine::synth_state::{ARP_LINES, ARP_STEPS, ArpLine, ArpState, ArpStep};
        let mut lines: [ArpLine; ARP_LINES] =
            std::array::from_fn(|_| ArpLine { ctrl: false, number: 60, steps: [0; ARP_STEPS] });
        let mut put = |l: usize, s: usize, step: ArpStep| lines[l].steps[s - 1] = step.encode();
        // Line 1: C3 on the beats, and past the end point.
        for s in [1, 5, 9, 13, 17, 21, 25, 29] {
            put(0, s, ArpStep::Velocity(120));
        }
        // Line 2: E3 off-beats with a tie.
        for (s, v) in [(3, 88), (7, 96), (11, 84), (15, 100)] {
            put(1, s, ArpStep::Velocity(v));
        }
        put(1, 8, ArpStep::Tie);
        // Line 3: G3 sixteenths.
        for (s, v) in [(2, 70), (4, 104), (6, 64), (10, 112), (12, 76), (14, 92), (19, 80), (23, 80)] {
            put(2, s, ArpStep::Velocity(v));
        }
        // Line 4: C4 held over three steps, and two.
        put(3, 1, ArpStep::Velocity(110));
        put(3, 2, ArpStep::Tie);
        put(3, 3, ArpStep::Tie);
        put(3, 9, ArpStep::Velocity(100));
        put(3, 10, ArpStep::Tie);
        // Line 5: D#4 accents.
        put(4, 6, ArpStep::Velocity(127));
        put(4, 14, ArpStep::Velocity(90));
        // Line 6: CTRL CC 74 ramp, starting at CC 0.
        for s in 1..=16 {
            put(5, s, ArpStep::Cc(((s - 1) * 8).min(127) as u8));
        }
        // Line 7: G4 quarter pulses, quiet.
        for s in [4, 8, 12, 16] {
            put(6, s, ArpStep::Velocity(48));
        }
        let numbers = [48, 52, 55, 60, 63, 74, 67];
        for (line, number) in lines.iter_mut().zip(numbers) {
            line.number = number;
        }
        lines[5].ctrl = true;
        ArpState {
            motif: 2,
            duration: 100,
            shuffle_rate: 50,
            shuffle_res: 0,
            kbd_velo: 0,
            octave_range: 0,
            grid: 3,
            end_point: 15,
            lines,
        }
    }

    pub(crate) fn sample_state() -> (NativeUiState, SynthCatalog) {
        let mut st = NativeUiState { has_state: true, ..NativeUiState::default() };
        st.local.patch_num = 0;
        st.local.patch_name = "Test Patch".into();
        st.local.category = 8;
        st.local.tempo_x10 = 1200;
        st.local.mono_poly = 1;
        st.local.mfx_sw = true;
        st.local.mfx_type = 11; // Stereo Delay
        st.local.mfx_level = 96;
        st.local.cho_sw = true;
        st.local.cho_type = 2;
        st.local.cho_level = 48;
        st.local.rev_sw = true;
        st.local.rev_type = 3; // Hall 1
        st.local.rev_level = 56;
        let z = &mut st.local.zones[0];
        z.structure = 0;
        z.mod_sw = true;
        z.mod_type = 3; // Env Ring
        z.mod_orig_lvl = 88;
        z.osc1.sw = true;
        z.osc1.osc_type = 1; // PCM
        z.osc1.wave_num = 117;
        z.osc1.level = 127;
        z.osc1.time = 12;
        z.osc1.formant = -8;
        z.osc1.vari_sw = true;
        z.osc2.sw = true;
        z.osc2.osc_type = 0; // Analog
        z.osc2.ana_wave = 11; // SUPER-SAW
        z.osc2.level = 108;
        z.osc2.pw = 24;
        z.osc2.fat = 72;
        z.cosm1.sw = true;
        z.cosm1.cosm_type = 12; // Compressor
        z.cosm1.params[0] = 28;
        z.cosm1.params[1] = 84;
        z.cosm2.sw = true;
        z.cosm2.cosm_type = 10; // TVF
        z.cosm2.params[4] = 82; // Cutoff
        z.cosm2.params[1] = 44; // Reso
        z.cosm2.params[7] = 32; // Env Depth
        z.tva_sw = true;
        z.tva_level = 120;
        z.tva_pan = 64;
        z.tva_env = vxt_engine::synth_state::EnvState { attack: 14, decay: 62, sustain: 94, release: 52 };
        st.local.matrix = sample_matrix();
        st.engine.controllers = [64, 0, 90, 40, 0];
        st.local.arp_sw = true;
        st.local.arp = sample_arp();

        let catalog = SynthCatalog {
            vc1_waves: Vec::new(),
            patches: (0..512u16)
                .map(|i| PatchEntry {
                    index: i,
                    category: match i {
                        0..=62 => Some(3),
                        500..=511 => None,
                        _ => Some((i % 7) as u8 + 7),
                    },
                    name: match i {
                        0 => "Test Patch".into(),
                        1 => "TEST-PATCH-A".into(),
                        2 => "TEST-PATCH-B".into(),
                        3 => "TEST-PATCH-C".into(),
                        131 => "TEST-PATCH-D".into(),
                        _ => format!("Studio Patch {:03}", i + 1),
                    },
                })
                .collect(),
            waves: vec![
                WaveEntry { index: 1, name: "TEST-WAVE-A".into() },
                WaveEntry { index: 117, name: "TEST-WAVE-B".into() },
            ],
        };
        (st, catalog)
    }

    /// Choosing a patch in the UI takes its reference: the engine's report of it becomes the reference,
    /// though the local copy already names the patch.
    #[test]
    fn selecting_a_patch_from_the_ui_takes_its_reference() {
        let patch = |patch_num: u16, generation: u64, level: u8| {
            let mut st = SynthState { patch_num, generation, ..SynthState::default() };
            st.zones[0].tva_level = level;
            st
        };
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(patch(3, 1, 100)), false);
        let mut actions = Vec::new();
        st.select_patch(&mut actions, 4, None);
        st.sync_from_engine(Some(patch(4, 2, 60)), false);
        assert_eq!(st.stored(), &patch(4, 2, 60));
    }

    /// The reference is the state a patch loaded with: a settled sync of the same patch keeps it, and
    /// the next patch replaces it.
    #[test]
    fn the_reference_is_the_state_a_patch_loaded_with() {
        let patch = |patch_num: u16, generation: u64, level: u8| {
            let mut st = SynthState { patch_num, generation, ..SynthState::default() };
            st.zones[0].tva_level = level;
            st
        };
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(patch(3, 1, 100)), false);
        assert_eq!(st.stored(), &patch(3, 1, 100));

        // The user's first edit ends the following; a settled report of the same patch then does not
        // replace the loaded one.
        let mut actions = Vec::new();
        st.emit(&mut actions, vec![0xF0, 0xF7]);
        st.sync_from_engine_at(Some(patch(3, 2, 20)), false, Instant::now() + Duration::from_secs(1));
        assert_eq!(st.local.zones[0].tva_level, 20);
        assert_eq!(st.stored().zones[0].tva_level, 100);

        st.sync_from_engine(Some(patch(4, 3, 60)), false);
        assert_eq!(st.stored(), &patch(4, 3, 60));
    }

    /// An edit made while a selected patch loads ends the following, but the patch's arrival still
    /// takes its state as the reference.
    #[test]
    fn an_edit_during_a_patch_load_takes_the_arriving_patch_as_reference() {
        let patch = |patch_num: u16, generation: u64, level: u8| {
            let mut st = SynthState { patch_num, generation, ..SynthState::default() };
            st.zones[0].tva_level = level;
            st
        };
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(patch(3, 1, 100)), false);
        let now = Instant::now();
        let mut actions = Vec::new();
        st.select_patch_at(&mut actions, 4, None, now);
        st.emit(&mut actions, vec![0xF0, 0xF7]);
        st.sync_from_engine_at(Some(patch(4, 2, 60)), false, now);
        assert_eq!(st.stored(), &patch(4, 2, 60));
    }

    /// A patch whose zones end at `tops`, as the engine reports it.
    fn zoned(patch_num: u16, name: &str, tops: &[u8]) -> SynthState {
        let mut st = SynthState { patch_num, patch_name: name.to_owned(), zone_splits: [127; 15], ..SynthState::default() };
        st.zone_splits[..tops.len()].copy_from_slice(tops);
        st
    }

    /// Another patch keeps the selected zone when it plays that zone, and goes to zone 1 when it does
    /// not, whether the editor picked the patch or the host did.
    #[test]
    fn a_patch_without_the_selected_zone_goes_back_to_zone_one() {
        for picked in [false, true] {
            let mut st = NativeUiState::default();
            let load = |st: &mut NativeUiState, patch: SynthState| {
                if picked {
                    st.select_patch(&mut Vec::new(), patch.patch_num, None);
                }
                st.sync_from_engine(Some(patch), false);
            };
            load(&mut st, zoned(3, "Three", &[40, 80]));
            st.select_zone(2);
            load(&mut st, zoned(4, "Also Three", &[50, 90]));
            assert_eq!(st.active_zone, 2, "the patch plays zone 3");
            load(&mut st, zoned(18, "One", &[]));
            assert_eq!(st.active_zone, 0, "the patch plays zone 1 only");
        }
    }

    /// A preset loaded into the slot that is playing keeps the patch number: its name or its zones tell
    /// it from the patch before.
    #[test]
    fn a_preset_loaded_into_the_same_slot_goes_back_to_zone_one() {
        let later = Instant::now() + Duration::from_secs(5);
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(zoned(3, "Three", &[40, 80])), false);
        st.select_zone(2);
        st.sync_from_engine_at(Some(zoned(3, "Three", &[])), false, later);
        assert_eq!(st.active_zone, 0, "the zone is gone");
        st.select_zone(5);
        st.sync_from_engine_at(Some(zoned(3, "One", &[])), false, later);
        assert_eq!(st.active_zone, 0, "another patch that plays zone 1 only");
    }

    /// A zone with no keys that is selected on purpose stays selected while its patch is edited.
    #[test]
    fn an_unused_zone_stays_selected_in_its_patch() {
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(zoned(3, "One", &[])), false);
        st.select_zone(5);
        let mut edited = zoned(3, "One", &[]);
        edited.zones[5].osc1.sw = true;
        st.sync_from_engine_at(Some(edited), false, Instant::now() + Duration::from_secs(5));
        assert!(st.local.zones[5].osc1.sw, "the edit is adopted");
        assert_eq!(st.active_zone, 5);
    }

    /// A patch picked while the host still reports the pointer down (VCV Rack loses the release) is
    /// adopted when it arrives.
    #[test]
    fn a_picked_patch_is_adopted_with_the_pointer_down() {
        let patch = |patch_num: u16, generation: u64, level: u8| {
            let mut st = SynthState { patch_num, generation, ..SynthState::default() };
            st.zones[0].tva_level = level;
            st
        };
        let mut st = NativeUiState::default();
        st.sync_from_engine(Some(patch(3, 1, 100)), false);
        let now = Instant::now();
        let mut actions = Vec::new();
        st.emit(&mut actions, vec![0xF0, 0xF7]);
        for (n, generation, level) in [(4, 2, 60), (5, 3, 40), (6, 4, 20)] {
            st.select_patch_at(&mut actions, n, None, now);
            st.sync_from_engine_at(Some(patch(n, generation, level)), true, now);
            assert_eq!(st.local, patch(n, generation, level), "patch {n} is adopted");
            assert_eq!(st.engine_generation, generation);
        }
    }

    /// A held pointer keeps the engine's state out only for a while after an edit, and not at all
    /// without one.
    #[test]
    fn a_held_pointer_guards_a_recent_edit_only() {
        let patch = |generation: u64, level: u8| {
            let mut st = SynthState { patch_num: 3, generation, ..SynthState::default() };
            st.zones[0].tva_level = level;
            st
        };
        let mut st = NativeUiState::default();
        let t = Instant::now();
        st.sync_from_engine_at(Some(patch(1, 100)), true, t);
        st.sync_from_engine_at(Some(patch(2, 90)), true, t);
        assert_eq!(st.local.zones[0].tva_level, 90, "no edit to guard");

        st.last_local_edit = Some(t);
        st.sync_from_engine_at(Some(patch(3, 80)), true, t + Duration::from_secs(1));
        assert_eq!(st.local.zones[0].tva_level, 90, "a held drag keeps its value");
        st.sync_from_engine_at(Some(patch(4, 70)), false, t + Duration::from_millis(200));
        assert_eq!(st.local.zones[0].tva_level, 90, "a fresh edit keeps its value");
        st.sync_from_engine_at(Some(patch(5, 60)), true, t + HELD_EDIT_GUARD + Duration::from_millis(1));
        assert_eq!(st.local.zones[0].tva_level, 60, "a stuck pointer stops guarding");
    }

    /// The engine changes a value after the user set it (a hardware knob). Setting it to the same
    /// value again must send the `SysEx` again: the engine has moved on from what was last sent.
    #[test]
    fn an_edit_is_sent_again_after_the_engine_changed_the_value() {
        let mut st = NativeUiState::default();
        let edit = vec![0xF0, 0x41, 0x10, 0x00, 0xF7];
        let mut actions = Vec::new();

        st.sync_from_engine(Some(SynthState { generation: 1, ..SynthState::default() }), false);
        st.emit(&mut actions, edit.clone());
        assert_eq!(actions.len(), 1, "the first edit is sent");

        st.emit(&mut actions, edit.clone());
        assert_eq!(actions.len(), 1, "the same edit straight after is not sent twice");

        // The edit has settled (no drag in progress), and the engine reports a newer state.
        st.last_local_edit = None;
        st.sync_from_engine(Some(SynthState { generation: 2, ..SynthState::default() }), false);
        assert_eq!(st.engine_generation, 2, "the engine state was accepted");

        st.emit(&mut actions, edit);
        assert_eq!(actions.len(), 2, "after the engine state was accepted, the same edit is sent again");
    }

    /// Six slots in use and two OFF, as the MATRIX page shows them on the page.
    fn sample_matrix() -> [MatrixSlot; MATRIX_SLOTS] {
        let source = |short: &str| matrix_labels::SOURCES.iter().position(|l| l.short == short).expect("source label") as u8;
        let dest = |short: &str| matrix_labels::DESTS.iter().position(|l| l.short == short).expect("destination label") as u8;
        let mut m = [MatrixSlot::default(); MATRIX_SLOTS];
        m[0] = MatrixSlot { source: source("VELO"), dest1: dest("CSM1-PRM1"), sens1: 40, dest2: dest("TVA-LVL"), sens2: 20 };
        m[1] = MatrixSlot { source: source("CC01"), dest1: dest("OSC1-LFO-PCH"), sens1: 24, dest2: 0, sens2: 0 };
        m[2] = MatrixSlot { source: source("AFT"), dest1: dest("CSM1-PRM2"), sens1: 18, dest2: dest("OSC2-FMT/FAT"), sens2: -30 };
        m[3] = MatrixSlot { source: source("BEND"), dest1: dest("OSC1-TIME/PW"), sens1: -12, dest2: 0, sens2: 0 };
        m[4] = MatrixSlot { source: source("KEYF"), dest1: dest("CSM1-ENV1-DCY"), sens1: 10, dest2: 0, sens2: 0 };
        m[5] = MatrixSlot { source: source("KNOB1"), dest1: dest("MFX1"), sens1: 63, dest2: dest("CHO-SEND"), sens2: 32 };
        m
    }

    /// Every page and sub-selection the editor can show: (name, page, OSC selection, COSM selection).
    const VIEWS: [(&str, Page, OscSel, CosmSel); 12] = [
        ("home", Page::Home, OscSel::One, CosmSel::One),
        ("patches", Page::Patches, OscSel::One, CosmSel::One),
        ("osc1", Page::Osc, OscSel::One, CosmSel::One),
        ("osc2", Page::Osc, OscSel::Two, CosmSel::One),
        ("mod", Page::Osc, OscSel::Mod, CosmSel::One),
        ("filter1", Page::Filter, OscSel::One, CosmSel::One),
        ("filter2", Page::Filter, OscSel::One, CosmSel::Two),
        ("amp", Page::Amp, OscSel::One, CosmSel::One),
        ("fx", Page::Fx, OscSel::One, CosmSel::One),
        ("matrix", Page::Matrix, OscSel::One, CosmSel::One),
        ("arp", Page::Arp, OscSel::One, CosmSel::One),
        ("analyzer", Page::Analyzer, OscSel::One, CosmSel::One),
    ];

    fn set_view(st: &mut NativeUiState, page: Page, osc: OscSel, cosm: CosmSel) {
        st.page = page;
        st.osc_sel = osc;
        st.cosm_sel = cosm;
        st.picker = None;
    }

    /// MATRIX control 1's source (`source`) or destination 1 after a wheel scroll of `lines` over that
    /// open picker and then a click at the same spot.
    fn pick_after_wheel(source: bool, lines: f32) -> u8 {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Matrix, OscSel::One, CosmSel::One);
        st.picker = Some(if source { ActivePicker::MatrixSource { slot: 0 } } else { ActivePicker::MatrixDest { slot: 0, second: false } });
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let at = Pos2::new(400.0, 600.0);
        let frame = |st: &mut NativeUiState, events: Vec<egui::Event>| {
            let raw = egui::RawInput { screen_rect: Some(screen), events, predicted_dt: 1.0 / 60.0, ..Default::default() };
            ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    let _ = draw(ui, screen, st, Some(&catalog), true, false);
                });
            }).drop_without_applying_deltas();
        };
        for _ in 0..3 {
            frame(&mut st, vec![egui::Event::PointerMoved(at)]);
        }
        if lines != 0.0 {
            let wheel = egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: Vec2::new(0.0, -lines), modifiers: egui::Modifiers::NONE, phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown };
            frame(&mut st, vec![egui::Event::PointerMoved(at), wheel]);
            for _ in 0..60 {
                frame(&mut st, vec![egui::Event::PointerMoved(at)]);
            }
        }
        let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        frame(&mut st, vec![press(true)]);
        frame(&mut st, vec![press(false)]);
        assert!(st.picker.is_none(), "the click picked an entry");
        if source { st.local.matrix[0].source } else { st.local.matrix[0].dest1 }
    }

    /// One click at `at` on a fresh context, after the pointer has rested there, then frames until
    /// the double-click window of a list name has passed (at 60 frames a second, 0.3 s is 19 frames).
    fn click_at(st: &mut NativeUiState, catalog: &SynthCatalog, at: Pos2) {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let frame = |st: &mut NativeUiState, events: Vec<egui::Event>| {
            let raw = egui::RawInput { screen_rect: Some(screen), events, predicted_dt: 1.0 / 60.0, ..Default::default() };
            ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    let _ = draw(ui, screen, st, Some(catalog), true, false);
                });
            }).drop_without_applying_deltas();
        };
        frame(st, vec![egui::Event::PointerMoved(at)]);
        let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        frame(st, vec![press(true)]);
        frame(st, vec![press(false)]);
        for _ in 0..20 {
            frame(st, vec![]);
        }
    }

    /// While SETUP is open (the editor locks the overlays), a click on the oscillator's wave name
    /// opens no wave picker, and a picker that was open is gone by the next frame. The same click
    /// opens it once SETUP is closed.
    #[test]
    fn no_picker_opens_while_setup_is_open() {
        let fresh = || {
            let (mut st, catalog) = sample_state();
            set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
            (st, catalog)
        };
        // The wave name's centre, as the page lays it out: a click there opens the PCM wave picker.
        let name = {
            let (mut st, catalog) = fresh();
            let mut s = Screen::new();
            let (_, root) = page_frame(&mut s, &mut st, &catalog, page_osc::draw, vec![], Modifiers::NONE);
            centre(&s, root.with(("osc_name", false)))
        };
        let (mut st, catalog) = fresh();
        click_at(&mut st, &catalog, name);
        assert!(matches!(st.picker, Some(ActivePicker::PcmWave { osc2: false })), "a click on the wave name opens the picker");

        let (mut st, catalog) = fresh();
        st.overlays_locked = true;
        click_at(&mut st, &catalog, name);
        assert_eq!(st.picker, None, "the click is ignored while SETUP is open");
        st.open_picker(ActivePicker::MfxType);
        assert_eq!(st.picker, None, "nothing opens a picker while SETUP is open");

        st.overlays_locked = false;
        st.picker = Some(ActivePicker::MfxType);
        st.overlays_locked = true;
        click_at(&mut st, &catalog, Pos2::new(5.0, 5.0));
        assert_eq!(st.picker, None, "an open picker closes while SETUP is open");

        st.overlays_locked = false;
        click_at(&mut st, &catalog, name);
        assert_eq!(st.picker, Some(ActivePicker::PcmWave { osc2: false }), "SETUP closed: the click opens it again");
    }

    /// Waves named with a group stand under its heading, and a click on the group's word over the list
    /// scrolls to it.
    #[test]
    fn a_wave_group_word_scrolls_the_list_to_its_group() {
        let (mut st, mut catalog) = sample_state();
        let wave = |index: u16, name: String| vxt_engine::synth_state::WaveEntry { index, name };
        catalog.waves = (1..=60).map(|i| wave(i, format!("AAA-One{i}"))).collect();
        catalog.waves.extend((61..=120).map(|i| wave(i, format!("BB-Two{i}"))));
        catalog.waves.push(wave(501, "My loop-1".to_owned()));
        set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
        st.open_picker(ActivePicker::PcmWave { osc2: false });
        let mut screen = typed::harness::Screen::new();
        let mut frame = |events| {
            let out = screen.frame_output(events, egui::Modifiers::NONE, |ui| {
                let rect = ui.max_rect();
                let _ = draw(ui, rect, &mut st, Some(&catalog), true, false);
            });
            typed::harness::texts_at(&out.1)
        };
        let _ = frame(Vec::new());
        let before = frame(Vec::new());
        assert!(before.iter().any(|(t, _)| t == "001: AAA-One1") && !before.iter().any(|(t, _)| t == "061: BB-Two61"));
        let word = before.iter().find(|(t, _)| t == "BB").expect("the group's word").1;
        for event in typed::harness::click(word, egui::Modifiers::NONE) {
            let _ = frame(vec![event]);
        }
        let after = frame(Vec::new());
        assert!(after.iter().any(|(t, _)| t == "061: BB-Two61"), "the list shows the group");
        assert!(before.iter().any(|(t, _)| t == "OTHER"), "a name with no group is listed under OTHER");
    }

    #[test]
    fn the_mouse_wheel_scrolls_the_matrix_source_and_destination_pickers() {
        for source in [true, false] {
            let still = pick_after_wheel(source, 0.0);
            let scrolled = pick_after_wheel(source, 10.0);
            assert_ne!(still, scrolled, "source={source}: a click after the wheel picks an entry further down the list");
        }
    }

    #[test]
    fn all_native_ui_pages_render_headlessly_without_panicking() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let (mut ui_state, catalog) = sample_state();
        for (name, page, osc, cosm) in VIEWS {
            set_view(&mut ui_state, page, osc, cosm);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    let _ = draw(ui, Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS), &mut ui_state, Some(&catalog), true, false);
                });
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty(), "page {name} produced no shapes");
        }
    }

    /// One texture mirrored from egui's uploads: row-major RGBA in premultiplied `Color32` form.
    struct Tex {
        px: Vec<u8>,
        w: usize,
        h: usize,
    }

    /// Every texture egui has uploaded, kept across frames so the software rasterizer can sample them.
    #[derive(Default)]
    pub(crate) struct Atlas {
        textures: HashMap<egui::TextureId, Tex>,
    }

    impl Atlas {
        /// Applies one frame's texture uploads, then its frees, in the order egui expects.
        fn apply(&mut self, delta: &mut egui::TexturesDelta) {
            for (id, images) in delta.set.drain() {
                for image in images {
                    self.update(id, &image);
                }
            }
            for id in delta.free.drain() {
                self.textures.remove(&id);
            }
        }

        /// A full upload replaces the texture; a partial one copies its rectangle into the existing texture.
        fn update(&mut self, id: egui::TextureId, delta: &egui::epaint::ImageDelta) {
            let [dw, dh] = delta.image.size();
            let egui::ImageData::Color(image) = &delta.image;
            let src: Vec<[u8; 4]> = image.pixels.iter().map(egui::Color32::to_array).collect();
            if let Some([px, py]) = delta.pos {
                let Some(tex) = self.textures.get_mut(&id) else { return };
                if px + dw > tex.w || py + dh > tex.h {
                    return;
                }
                for y in 0..dh {
                    for x in 0..dw {
                        let di = ((py + y) * tex.w + px + x) * 4;
                        tex.px[di..di + 4].copy_from_slice(&src[y * dw + x]);
                    }
                }
            } else {
                let px = src.iter().flatten().copied().collect();
                self.textures.insert(id, Tex { px, w: dw, h: dh });
            }
        }
    }

    /// Render one frame at 2× Retina and return it as RGBA.
    fn render_rgba(ctx: &egui::Context, ui_state: &mut NativeUiState, catalog: &SynthCatalog, atlas: &mut Atlas) -> Vec<u8> {
        render_screen(ctx, atlas, &mut |ui, screen| {
            let _ = draw(ui, screen, ui_state, Some(catalog), true, false);
        })
    }

    /// Renders `paint` into a `size` screen at `ppp` device pixels per point, and returns the RGBA
    /// pixels with their width and height in device pixels. Two passes run so fonts and layouts settle;
    /// every pass's texture uploads reach `atlas`, and only the last pass is tessellated.
    pub(crate) fn render_view(
        ctx: &egui::Context,
        atlas: &mut Atlas,
        size: Vec2,
        ppp: f32,
        paint: &mut dyn FnMut(&mut egui::Ui, Rect),
    ) -> (Vec<u8>, usize, usize) {
        let w = (size.x * ppp).round() as usize;
        let h = (size.y * ppp).round() as usize;
        let screen = Rect::from_min_size(Pos2::ZERO, size);
        let mut shapes = Vec::new();
        // A second apart, so that a window which fades in as it opens is drawn whole.
        for time in [0.0, 1.0] {
            let mut raw = egui::RawInput { screen_rect: Some(screen), time: Some(time), ..Default::default() };
            raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(ppp);
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    paint(ui, screen);
                });
            });
            atlas.apply(&mut out.textures_delta);
            shapes = out.shapes;
        }
        let primitives = ctx.tessellate(shapes, ppp);
        let mut rgba = vec![0u8; w * h * 4];
        rasterize_primitives(&mut rgba, w, h, ppp, &primitives, atlas);
        (rgba, w, h)
    }

    /// Render the 1280 × 960 canvas drawn by `paint` at 1x, as 1280 × 960 RGBA (two passes, so fonts
    /// and layouts settle): the pixels of the default 800 × 600 window on a 2x display, near enough.
    /// The card editors' previews use it too.
    pub(crate) fn render_screen(ctx: &egui::Context, atlas: &mut Atlas, paint: &mut dyn FnMut(&mut egui::Ui, Rect)) -> Vec<u8> {
        render_view(ctx, atlas, crate::native_ui::CANVAS, 1.0, paint).0
    }

    /// Render 2× Retina PNG previews of every page into `$NATIVE_UI_OUT` for visual inspection.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    fn render_native_ui_previews() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no native UI previews written");
            return;
        };
        let out_dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&out_dir).expect("create preview directory");

        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        theme::SKIN.install(&ctx);
        let (mut ui_state, catalog) = sample_state();
        ui_state.engine.light = EngineLight::Ready;
        let mut atlas = Atlas::default();

        // HD ANALYZER: 2 s of a 110 Hz saw and a 2.2 kHz sine at -12 dB, fed in 1/60 s blocks before
        // the pages are drawn, so the analyzer page shows them.
        let rate = 48_000.0_f32;
        let block = 800_usize;
        for b in 0..120_usize {
            let frames: Vec<[f32; 2]> = (0..block)
                .map(|i| {
                    let t = ((b * block + i) as f32) / rate;
                    let saw = 0.5 * (2.0 * (110.0 * t).fract() - 1.0);
                    let sine = 0.251 * (std::f32::consts::TAU * 2200.0 * t).sin();
                    [saw + sine, saw + sine]
                })
                .collect();
            ui_state.analyzer.feed(&frames, crate::analyzer::tap::Read::Fresh { rate });
            ui_state.analyzer.advance(1.0 / 60.0);
        }

        for (name, page, osc, cosm) in VIEWS {
            set_view(&mut ui_state, page, osc, cosm);
            let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
            write_png(&out_dir.join(format!("native_ui_{name}.png")), 1280, 960, &rgba);
        }

        // The PCM wave list in groups.
        let mut grouped = catalog.clone();
        let groups = ["DLP", "VLP", "GLP", "SBS", "SYN", "PAD", "NZ", "SFX", "KEY", "ORG", "MLT", "AGT", "FLT", "WND", "BRS", "STR", "VOC", "BD", "SN", "TOM", "CYM", "EPRC", "PRC"];
        grouped.waves = (1..=224u16)
            .map(|index| vxt_engine::synth_state::WaveEntry { index, name: format!("{}-Wave {index}", groups[usize::from(index - 1) / 10]) })
            .collect();
        set_view(&mut ui_state, Page::Osc, OscSel::One, CosmSel::One);
        ui_state.open_picker(ActivePicker::PcmWave { osc2: false });
        let rgba = render_rgba(&ctx, &mut ui_state, &grouped, &mut atlas);
        write_png(&out_dir.join("native_ui_wave_groups.png"), 1280, 960, &rgba);
        ui_state.close_overlays();

        // The PATCHES page's save screen: the name being typed, then a replacement asked for, and the
        // category filter, with and without its list open.
        set_view(&mut ui_state, Page::Patches, OscSel::One, CosmSel::One);
        let now = Instant::now();
        ui_state.save.open(0, "Glass Choir", save_patch::Charset::Ascii, vxt_engine::patch_save::VSYNTH_NAME_LEN);
        ui_state.save.target = 11;
        ui_state.save.category = Some(3);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_patches_save.png"), 1280, 960, &rgba);
        ui_state.save.press(save_patch::Press::Save, now, &mut Vec::new());
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_patches_replace.png"), 1280, 960, &rgba);
        ui_state.save.close();
        ui_state.patch_category = Some(3);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_patches_category.png"), 1280, 960, &rgba);
        ui_state.picker = Some(ActivePicker::PatchCategory);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_patches_category_list.png"), 1280, 960, &rgba);
        ui_state.picker = None;
        ui_state.patch_category = None;

        // The ARP page with line 4's note list open, then with line 6's CC list open.
        set_view(&mut ui_state, Page::Arp, OscSel::One, CosmSel::One);
        for (name, line) in [("arp_note_list", 3_usize), ("arp_cc_list", 5)] {
            zerosize_ui::Numeral::set_list_open(&ctx, ("arp_number", line), true);
            let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
            write_png(&out_dir.join(format!("native_ui_{name}.png")), 1280, 960, &rgba);
            zerosize_ui::Numeral::set_list_open(&ctx, ("arp_number", line), false);
        }

        // The ARP page recording: REAL REC with the DAW at beat 2.25 after three played notes, then
        // STEP REC with the cursor on step 5.
        set_view(&mut ui_state, Page::Arp, OscSel::One, CosmSel::One);
        ui_state.arp_rec = Some(arp_record::Recorder::new(arp_record::Mode::Real));
        let played = [
            (0.0, [0x90, 60, 100]),
            (0.25, [0x80, 60, 0]),
            (0.5, [0x90, 64, 100]),
            (0.75, [0x80, 64, 0]),
            (1.0, [0x90, 67, 100]),
            (1.25, [0x80, 67, 0]),
        ];
        ui_state.rec_in.events = played
            .iter()
            .map(|&(beat, bytes)| crate::record_feed::FeedEvent { beat: Some(beat), playing: true, bytes })
            .collect();
        ui_state.rec_in.playing = true;
        ui_state.rec_in.beat = Some(2.25);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_arp_real_rec.png"), 1280, 960, &rgba);
        ui_state.rec_in = RecInput::default();
        let mut step = arp_record::Recorder::new(arp_record::Mode::Step);
        step.set_cursor(4);
        ui_state.arp_rec = Some(step);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_arp_step_rec.png"), 1280, 960, &rgba);
        ui_state.arp_rec = None;

        // The analyzer's 1/3-octave tab, on the full screen.
        set_view(&mut ui_state, Page::Analyzer, OscSel::One, CosmSel::One);
        ui_state.analyzer_page.tab = page_analyzer::Tab::Thirds;
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_analyzer_thirds.png"), 1280, 960, &rgba);
        ui_state.analyzer_page.tab = page_analyzer::Tab::Fft;

        // A long patch name, to check that HOME shrinks and clips the name instead of overflowing.
        ui_state.local.patch_name = "Extremely Long Patch Name That Keeps On Going For A While".into();
        set_view(&mut ui_state, Page::Home, OscSel::One, CosmSel::One);
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_home_long_name.png"), 1280, 960, &rgba);

        // HOME during a roll, with the output muted and 41 % of the writes sent; then with the long name.
        ui_state.local.patch_name = "Test Patch".into();
        ui_state.audio_muted = true;
        let total = queue_writes(&mut ui_state, |s| s.start_roll(Some(&catalog), 7), 0.59);
        assert!(total > 0, "the roll changes the sample patch");
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_home_rolling.png"), 1280, 960, &rgba);
        ui_state.local.patch_name = "Extremely Long Patch Name That Keeps On Going For A While".into();
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_home_rolling_long_name.png"), 1280, 960, &rgba);

        // HOME during an undo of that roll.
        ui_state.local.patch_name = "Test Patch".into();
        finish_run(&mut ui_state);
        let total = queue_writes(&mut ui_state, NativeUiState::start_undo, 0.59);
        assert!(total > 0, "the undo changes the rolled patch back");
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_home_undoing.png"), 1280, 960, &rgba);
        finish_run(&mut ui_state);
        ui_state.audio_muted = false;

        // MAP: one zone over the whole keyboard, then three zones, then sixteen zones of eight keys.
        set_view(&mut ui_state, Page::Home, OscSel::One, CosmSel::One);
        ui_state.local.zone_splits = [127; 15];
        ui_state.active_zone = 0;
        ui_state.zone_map = true;
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_zone_map_one_zone.png"), 1280, 960, &rgba);

        let mut three = [127u8; 15];
        three[0] = 47;
        three[1] = 95;
        ui_state.local.zone_splits = three;
        ui_state.local.zones[1].osc1.sw = true;
        ui_state.local.zones[1].osc1.osc_type = 0;
        ui_state.local.zones[1].osc1.ana_wave = 4;
        ui_state.local.zones[2].osc1.sw = true;
        ui_state.local.zones[2].osc1.osc_type = 1;
        ui_state.local.zones[2].osc1.wave_num = 1;
        ui_state.active_zone = 1;
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_zone_map_three_zones.png"), 1280, 960, &rgba);

        let mut sixteen = [0u8; 15];
        for (i, top) in sixteen.iter_mut().enumerate() {
            *top = 8 * (i as u8 + 1) - 1;
        }
        ui_state.local.zone_splits = sixteen;
        for (z, zone) in ui_state.local.zones.iter_mut().enumerate() {
            zone.osc1.sw = true;
            zone.osc1.osc_type = 0;
            zone.osc1.ana_wave = z as u8;
            zone.osc2.sw = z % 2 == 0;
            zone.osc2.osc_type = 1;
            zone.osc2.wave_num = 1;
        }
        ui_state.active_zone = 9;
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_zone_map_16_zones.png"), 1280, 960, &rgba);
        ui_state.picker = Some(ActivePicker::PcmWave { osc2: true });
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_zone_map_waves.png"), 1280, 960, &rgba);
        ui_state.picker = None;
        ui_state.zone_map = false;
    }

    /// Starts a run (`start`) with the output muted, lets its first tick queue the writes, and sets
    /// the queue so that `left` of them (a fraction) are still waiting to be sent. Returns how many
    /// messages the run queued.
    fn queue_writes(ui_state: &mut NativeUiState, start: impl FnOnce(&mut NativeUiState), left: f32) -> usize {
        start(ui_state);
        let mut actions = Vec::new();
        ui_state.tick(&mut actions, Instant::now());
        let total = actions.iter().filter(|a| matches!(a, NativeAction::MidiRaw(_))).count();
        ui_state.sysex_queued = (total as f32 * left).round() as u64;
        total
    }

    /// Ends the run in progress as if the engine had sent everything and read the target back: the
    /// clock is moved on past each phase's timeout.
    fn finish_run(ui_state: &mut NativeUiState) {
        ui_state.sysex_queued = 0;
        let mut now = Instant::now();
        let mut actions = Vec::new();
        for _ in 0..3 {
            now += Duration::from_secs(3);
            ui_state.tick(&mut actions, now);
        }
    }

    /// Premultiplied RGBA (0..=255) of `tex` at normalised `(u, v)`: nearest-neighbour for glyph
    /// atlases, bilinear with clamp-to-edge for everything else.
    fn sample(tex: &Tex, u: f32, v: f32) -> [f32; 4] {
        let texel = |x: usize, y: usize| {
            let i = (y * tex.w + x) * 4;
            [f32::from(tex.px[i]), f32::from(tex.px[i + 1]), f32::from(tex.px[i + 2]), f32::from(tex.px[i + 3])]
        };
        let lerp = |a: [f32; 4], b: [f32; 4], t: f32| std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t);
        let fx = (u * tex.w as f32 - 0.5).max(0.0);
        let fy = (v * tex.h as f32 - 0.5).max(0.0);
        let x0 = (fx.floor() as usize).min(tex.w - 1);
        let y0 = (fy.floor() as usize).min(tex.h - 1);
        let x1 = (x0 + 1).min(tex.w - 1);
        let y1 = (y0 + 1).min(tex.h - 1);
        let (tx, ty) = (fx - fx.floor(), fy - fy.floor());
        let top = lerp(texel(x0, y0), texel(x1, y0), tx);
        let bottom = lerp(texel(x0, y1), texel(x1, y1), tx);
        lerp(top, bottom, ty)
    }

    fn rasterize_primitives(dst: &mut [u8], w: usize, h: usize, ppp: f32, primitives: &[egui::ClippedPrimitive], atlas: &Atlas) {
        for prim in primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive else { continue };
            let clip_left = (prim.clip_rect.left() * ppp).floor().max(0.0) as i32;
            let clip_top = (prim.clip_rect.top() * ppp).floor().max(0.0) as i32;
            let clip_right = (prim.clip_rect.right() * ppp).ceil().min(w as f32) as i32;
            let clip_bottom = (prim.clip_rect.bottom() * ppp).ceil().min(h as f32) as i32;
            let tex = atlas.textures.get(&mesh.texture_id).filter(|t| t.w > 0 && t.h > 0);

            for tri in mesh.indices.as_chunks::<3>().0 {
                let v0 = mesh.vertices[tri[0] as usize];
                let v1 = mesh.vertices[tri[1] as usize];
                let v2 = mesh.vertices[tri[2] as usize];
                let (x0, y0) = (v0.pos.x * ppp, v0.pos.y * ppp);
                let (x1, y1) = (v1.pos.x * ppp, v1.pos.y * ppp);
                let (x2, y2) = (v2.pos.x * ppp, v2.pos.y * ppp);
                let min_x = (x0.min(x1).min(x2).floor() as i32).max(clip_left);
                let max_x = (x0.max(x1).max(x2).ceil() as i32).min(clip_right - 1);
                let min_y = (y0.min(y1).min(y2).floor() as i32).max(clip_top);
                let max_y = (y0.max(y1).max(y2).ceil() as i32).min(clip_bottom - 1);
                if min_x > max_x || min_y > max_y {
                    continue;
                }
                let area = (x1 - x0) * (y2 - y0) - (y1 - y0) * (x2 - x0);
                if area.abs() < 1e-6 {
                    continue;
                }
                let inv_area = 1.0 / area;
                for py in min_y..=max_y {
                    let cy = py as f32 + 0.5;
                    for px in min_x..=max_x {
                        let cx = px as f32 + 0.5;
                        let w0 = ((x1 - cx) * (y2 - cy) - (y1 - cy) * (x2 - cx)) * inv_area;
                        let w1 = ((x2 - cx) * (y0 - cy) - (y2 - cy) * (x0 - cx)) * inv_area;
                        let w2 = 1.0 - w0 - w1;
                        if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                            continue;
                        }
                        let mut cr = w0 * f32::from(v0.color.r()) + w1 * f32::from(v1.color.r()) + w2 * f32::from(v2.color.r());
                        let mut cg = w0 * f32::from(v0.color.g()) + w1 * f32::from(v1.color.g()) + w2 * f32::from(v2.color.g());
                        let mut cb = w0 * f32::from(v0.color.b()) + w1 * f32::from(v1.color.b()) + w2 * f32::from(v2.color.b());
                        let mut ca = w0 * f32::from(v0.color.a()) + w1 * f32::from(v1.color.a()) + w2 * f32::from(v2.color.a());
                        if let Some(tex) = tex {
                            let u = (w0 * v0.uv.x + w1 * v1.uv.x + w2 * v2.uv.x).clamp(0.0, 1.0);
                            let v = (w0 * v0.uv.y + w1 * v1.uv.y + w2 * v2.uv.y).clamp(0.0, 1.0);
                            // Premultiplied vertex colour times premultiplied texel, as egui's shader does.
                            let [tr, tg, tb, ta] = sample(tex, u, v);
                            cr *= tr / 255.0;
                            cg *= tg / 255.0;
                            cb *= tb / 255.0;
                            ca *= ta / 255.0;
                        }
                        let a = (ca / 255.0).clamp(0.0, 1.0);
                        let di = (py as usize * w + px as usize) * 4;
                        let inv_a = 1.0 - a;
                        // egui vertex colors are premultiplied
                        dst[di] = (cr + f32::from(dst[di]) * inv_a).clamp(0.0, 255.0) as u8;
                        dst[di + 1] = (cg + f32::from(dst[di + 1]) * inv_a).clamp(0.0, 255.0) as u8;
                        dst[di + 2] = (cb + f32::from(dst[di + 2]) * inv_a).clamp(0.0, 255.0) as u8;
                        dst[di + 3] = 255;
                    }
                }
            }
        }
    }

    pub(crate) fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) {
        let file = std::fs::File::create(path).expect("create preview png");
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
    }

    #[test]
    fn the_compiling_pill_rounds_the_percent() {
        assert_eq!(compiling_label(42.4), "COMPILING 42%");
        assert_eq!(compiling_label(99.6), "COMPILING 100%");
    }

    /// The V-Synth navigation line: its nine pages, then SETUP, and the labels fit the 640 pt screen.
    #[test]
    fn the_v_synth_nav_lists_its_pages_then_setup_and_fits_the_screen() {
        let labels = nav_labels(&Page::ALL.map(Page::label));
        assert_eq!(labels, ["HOME", "PATCHES", "OSC", "FILTER", "AMP", "FX", "MATRIX", "XMOD", "ARP", "ANALYZER", "SETUP"]);
        assert!(kit::nav_labels_fit(&labels, crate::native_ui::CANVAS.x));
    }

    /// A click on the navigation line's ANALYZER item shows the analyzer page. The spot is found by
    /// trying the strip's points, as the picker test does.
    #[test]
    fn clicking_analyzer_shows_the_page() {
        let hit = (0..CANVAS.x as i32).step_by(4).map(|x| Pos2::new(x as f32, CANVAS.y - crate::native_ui::NAV_H / 2.0)).find(|&at| {
            let (mut st, catalog) = sample_state();
            click_at(&mut st, &catalog, at);
            st.page == Page::Analyzer
        });
        assert!(hit.is_some(), "some point of the navigation line selects the ANALYZER page");
    }

    /// SETUP is the item after the line's pages, whatever their number: the tenth on the HD editor's
    /// nine, the ninth on a card editor's eight.
    #[test]
    fn setup_is_the_item_after_the_pages() {
        let hd = Page::ALL.len();
        assert_eq!(hd, 10);
        assert!(matches!(nav_click(hd, hd, false), (None, Some(NativeAction::SetSetup(true)))));
        assert!(matches!(nav_click(hd - 1, hd, true), (Some(9), Some(NativeAction::SetSetup(false)))));
        assert!(matches!(nav_click(9, 9, false), (None, Some(NativeAction::SetSetup(true)))), "a card's 9-page nav opens SETUP on item 9");
        assert!(matches!(nav_click(8, 9, true), (Some(8), Some(NativeAction::SetSetup(false)))));
    }

    /// With SETUP open the V-Synth editor leaves its body empty for SETUP's page, and its navigation
    /// line marks SETUP as the active item (the body rect is returned for the page).
    #[test]
    fn with_setup_open_the_v_synth_body_is_left_for_the_setup_page() {
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut st = NativeUiState::default();
        let mut body = Rect::NOTHING;
        let raw = egui::RawInput { screen_rect: Some(screen), ..egui::RawInput::default() };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                let (_, rect) = draw(ui, screen, &mut st, None, true, true);
                body = rect;
            });
        });
        output.textures_delta.clear();
        let mut text = String::new();
        for clipped in &output.shapes {
            if let egui::epaint::Shape::Text(t) = &clipped.shape {
                text.push_str(t.galley.text());
            }
        }
        assert!(text.contains("MATRIX") && text.contains("SETUP"), "the navigation line ends in SETUP: {text:?}");
        assert_eq!(body.left(), BODY_MARGIN);
        assert_eq!(body.right(), CANVAS.x - BODY_MARGIN);
    }

    /// A click on a page leaves SETUP when it is open; a click on SETUP opens it. The page clicked is
    /// the one it selects.
    #[test]
    fn a_nav_click_selects_its_page_and_sets_setup() {
        assert!(matches!(nav_click(2, 9, true), (Some(2), Some(NativeAction::SetSetup(false)))));
        assert!(matches!(nav_click(2, 9, false), (Some(2), None)));
        assert!(matches!(nav_click(9, 9, false), (None, Some(NativeAction::SetSetup(true)))));
    }

    /// One frame of the status line on `s`: the actions it sent, and the id of the frame's root `Ui`
    /// (the widgets' ids hang off it).
    fn status_frame(s: &mut Screen, st: &mut NativeUiState, events: Vec<Event>, modifiers: Modifiers) -> (Vec<NativeAction>, egui::Id) {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(CANVAS.x, STATUS_H));
        let (mut actions, mut root) = (Vec::new(), None);
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            draw_status_line(ui, rect, st, &mut actions);
        });
        (actions, root.expect("the frame drew the status line"))
    }

    /// One frame of the `IN` and `OUT` rings on `s`, at the status line's right end.
    fn level_frame(s: &mut Screen, levels: &[Level; 2], events: Vec<Event>, modifiers: Modifiers) -> (Vec<NativeAction>, egui::Id) {
        let (mut actions, mut root) = (Vec::new(), None);
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            level_rings(ui, 600.0, STATUS_H / 2.0, levels, &mut actions);
        });
        (actions, root.expect("the frame drew the rings"))
    }

    /// The centre of the widget `id`, as the last frame laid it out.
    fn centre(s: &Screen, id: egui::Id) -> Pos2 {
        s.ctx.read_response(id).expect("the widget was laid out").rect.center()
    }

    /// A status line drawn once with nothing sent, so its widgets have places to click.
    fn laid_out(s: &mut Screen, st: &mut NativeUiState) -> egui::Id {
        status_frame(s, st, vec![], Modifiers::NONE).1
    }

    /// Two clicks at `at`, the second a double-click; returns what the second frame sent.
    fn double_click_status(s: &mut Screen, st: &mut NativeUiState, at: Pos2) -> Vec<NativeAction> {
        status_frame(s, st, click(at, Modifiers::NONE), Modifiers::NONE);
        status_frame(s, st, click(at, Modifiers::NONE), Modifiers::NONE).0
    }

    /// Types `typed` into the open field and presses Enter; returns what the Enter frame sent.
    fn type_and_enter(s: &mut Screen, st: &mut NativeUiState, typed: &str) -> Vec<NativeAction> {
        status_frame(s, st, vec![text(typed)], Modifiers::NONE);
        status_frame(s, st, vec![enter()], Modifiers::NONE).0
    }

    fn gain_edits(actions: &[NativeAction]) -> Vec<GainEdit> {
        actions
            .iter()
            .filter_map(|a| match a {
                NativeAction::Gain(e) => Some(*e),
                _ => None,
            })
            .collect()
    }

    fn level(normalized: f32) -> Level {
        Level { normalized, default: 0.5, text: String::new() }
    }

    #[test]
    fn typing_bpm_sets_the_tempo() {
        let mut st = NativeUiState::default();
        st.local.tempo_x10 = 1200;
        let mut s = Screen::new();
        let root = laid_out(&mut s, &mut st);
        let at = centre(&s, root.with("status_tempo"));
        let opened = double_click_status(&mut s, &mut st, at);
        assert!(opened.is_empty(), "the double-click sends nothing: {opened:?}");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("120.0"), "the field opens on the value as shown");
        let sent = type_and_enter(&mut s, &mut st, "128.5");
        assert_eq!(st.local.tempo_x10, 1285);
        assert!(!sent.is_empty(), "the typed tempo is sent");
    }

    #[test]
    fn alt_click_resets_bpm_to_120() {
        let mut st = NativeUiState::default();
        st.local.tempo_x10 = 1500;
        let mut s = Screen::new();
        let root = laid_out(&mut s, &mut st);
        let at = centre(&s, root.with("status_tempo"));
        let (sent, _) = status_frame(&mut s, &mut st, click(at, Modifiers::ALT), Modifiers::ALT);
        assert_eq!(st.local.tempo_x10, 1200);
        assert!(sent.iter().any(|a| matches!(a, NativeAction::MidiRaw(_))), "the reset is sent: {sent:?}");
    }

    #[test]
    fn typing_a_zone_selects_it() {
        let mut st = NativeUiState::default();
        let mut s = Screen::new();
        let root = laid_out(&mut s, &mut st);
        let at = centre(&s, root.with(("status_zone", "value")));
        let opened = double_click_status(&mut s, &mut st, at);
        assert!(opened.is_empty(), "the double-click selects nothing yet: {opened:?}");
        type_and_enter(&mut s, &mut st, "3");
        assert_eq!(st.active_zone, 2);
    }

    /// MAP in the status line opens the zone overlay and closes it again; opening it closes a picker.
    #[test]
    fn the_map_toggle_opens_and_closes_the_overlay_and_closes_a_picker() {
        let mut st = NativeUiState::default();
        let mut s = Screen::new();
        let root = laid_out(&mut s, &mut st);
        let at = centre(&s, root.with("status_map"));
        status_frame(&mut s, &mut st, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(st.zone_map, "MAP opens the overlay");
        status_frame(&mut s, &mut st, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(!st.zone_map, "MAP closes it again");
        st.picker = Some(ActivePicker::MfxType);
        status_frame(&mut s, &mut st, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(st.zone_map && st.picker.is_none(), "MAP closes a picker");
    }

    /// With every status item at its longest value and ARP and PORTA on, the flow still ends before the
    /// IN and OUT rings: the MAP toggle pushes PORTA and the items after it right.
    #[test]
    fn the_map_toggle_leaves_room_before_the_level_rings() {
        let mut st = NativeUiState::default();
        st.local.tempo_x10 = 2500;
        st.local.octave_shift = 3;
        st.local.arp_sw = true;
        st.local.porta_sw = true;
        st.active_zone = 15;
        st.zone_map = true;
        let mut s = Screen::new();
        let root = laid_out(&mut s, &mut st);
        let porta = s.ctx.read_response(root.with("status_porta")).expect("PORTA was laid out").rect;
        let rings = s.ctx.read_response(root.with("key_in")).expect("IN was laid out").rect;
        assert!(porta.right() + STATUS_GAP <= rings.left(), "PORTA ends at {} and the IN ring starts at {}", porta.right(), rings.left());
    }

    /// While the MAP overlay is open, the page under it gets no pointer event: a click where the OSC
    /// page's wave name is opens no picker, and the overlay stays open.
    #[test]
    fn the_map_takes_the_pointer_from_the_page_under_it() {
        let name = {
            let (mut st, catalog) = sample_state();
            set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
            let mut s = Screen::new();
            let (_, root) = page_frame(&mut s, &mut st, &catalog, page_osc::draw, vec![], Modifiers::NONE);
            centre(&s, root.with(("osc_name", false)))
        };
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
        st.zone_map = true;
        let mut s = Screen::new();
        let frame = |s: &mut Screen, st: &mut NativeUiState, events: Vec<Event>| {
            s.frame(events, Modifiers::NONE, |ui| {
                let _ = draw(ui, Rect::from_min_size(Pos2::ZERO, CANVAS), st, Some(&catalog), true, false);
            });
        };
        let press = |pressed| Event::PointerButton { pos: name, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        // A frame to lay the overlay out, so that the pointer meets it first.
        frame(&mut s, &mut st, vec![]);
        frame(&mut s, &mut st, vec![Event::PointerMoved(name)]);
        frame(&mut s, &mut st, vec![press(true)]);
        frame(&mut s, &mut st, vec![press(false)]);
        frame(&mut s, &mut st, vec![]);
        assert_eq!(st.picker, None, "no list opens under the overlay");
        assert!(st.zone_map, "the click on the page is no close");
    }

    #[test]
    fn typing_an_output_level_sends_one_gesture() {
        let mut s = Screen::new();
        let levels = [level(0.5), level(0.5)];
        let root = level_frame(&mut s, &levels, vec![], Modifiers::NONE).1;
        let at = centre(&s, root.with("key_out"));
        level_frame(&mut s, &levels, click(at, Modifiers::NONE), Modifiers::NONE);
        let (opened, _) = level_frame(&mut s, &levels, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(opened.is_empty(), "the double-click sends nothing: {opened:?}");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("0.0"), "the field opens on 0.0");
        level_frame(&mut s, &levels, vec![text("-3.5")], Modifiers::NONE);
        let (sent, _) = level_frame(&mut s, &levels, vec![enter()], Modifiers::NONE);
        let edits = gain_edits(&sent);
        assert_eq!(edits.len(), 3, "one gesture: {edits:?}");
        assert_eq!(edits[0], GainEdit::Begin(Gain::Output));
        assert_eq!(edits[2], GainEdit::End(Gain::Output));
        let GainEdit::Set(Gain::Output, v) = edits[1] else { panic!("the level is set: {edits:?}") };
        assert!((v - 8.5 / 24.0).abs() < 1e-4, "-3.5 dB is {v} normalized");
    }

    #[test]
    fn alt_click_resets_the_output_level() {
        let mut s = Screen::new();
        let levels = [level(0.5), level(0.8)];
        let root = level_frame(&mut s, &levels, vec![], Modifiers::NONE).1;
        let at = centre(&s, root.with("key_out"));
        let (sent, _) = level_frame(&mut s, &levels, click(at, Modifiers::ALT), Modifiers::ALT);
        assert_eq!(gain_edits(&sent), vec![GainEdit::Begin(Gain::Output), GainEdit::Set(Gain::Output, 0.5), GainEdit::End(Gain::Output)]);
    }

    /// The body rect the pages draw in, as [`draw`] lays it out on the 640 × 480 screen.
    pub(crate) fn content_rect() -> Rect {
        let body = Rect::from_min_max(Pos2::new(0.0, STATUS_H), Pos2::new(CANVAS.x, CANVAS.y - NAV_H));
        Rect::from_min_max(Pos2::new(body.left() + BODY_MARGIN, body.top() + PAGE_TOP), Pos2::new(body.right() - BODY_MARGIN, body.bottom()))
    }

    /// A page's `draw`, as [`draw`] calls it.
    type PageDraw = fn(&mut egui::Ui, Rect, &mut NativeUiState, Option<&SynthCatalog>, &mut Vec<NativeAction>);

    /// One frame of `page` on `s` with `events` and `modifiers` held: the actions it sent, and the id of
    /// the frame's root `Ui` (the page's widgets hang off it).
    fn page_frame(
        s: &mut Screen,
        st: &mut NativeUiState,
        catalog: &SynthCatalog,
        page: PageDraw,
        events: Vec<Event>,
        modifiers: Modifiers,
    ) -> (Vec<NativeAction>, egui::Id) {
        let content = content_rect();
        let (mut actions, mut root) = (Vec::new(), None);
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            page(ui, content, &mut *st, Some(catalog), &mut actions);
        });
        (actions, root.expect("the frame drew the page"))
    }

    /// Whether the typed-value field of the name or caption `id` is open.
    fn typing_at(s: &Screen, id: egui::Id) -> bool {
        typed::is_open(&s.ctx, id.with("typed"))
    }

    /// `n` frames with no input: time runs on, and a list whose click was pending opens if it is due.
    fn wait(s: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, page: PageDraw, n: usize) {
        for _ in 0..n {
            page_frame(s, st, catalog, page, vec![], Modifiers::NONE);
        }
    }

    #[test]
    fn typing_a_matrix_source_sets_it_and_opens_no_list() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Matrix, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_matrix::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let source = root.with(("mx_source", 0usize));
        let at = centre(&s, source);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(sent.is_empty(), "the double-click sends nothing: {sent:?}");
        assert!(typing_at(&s, source), "the double-click opens the field");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("cc07")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.matrix[0].source, 7, "CC07 is typed in");
        assert!(!sent.is_empty(), "the typed source is sent");
        wait(&mut s, &mut st, &catalog, page, 8);
        assert_eq!(st.picker, None, "no list opens after the typing");
    }

    #[test]
    fn a_single_click_on_a_matrix_source_opens_its_list_after_the_double_click_window() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Matrix, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_matrix::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let at = centre(&s, root.with(("mx_source", 0usize)));
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        wait(&mut s, &mut st, &catalog, page, 2);
        assert_eq!(st.picker, None, "the list waits out the double-click window");
        wait(&mut s, &mut st, &catalog, page, 5);
        assert_eq!(st.picker, Some(ActivePicker::MatrixSource { slot: 0 }), "the list opens after 0.3 s");
    }

    #[test]
    fn alt_click_on_a_matrix_destination_opens_no_list() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Matrix, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_matrix::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let at = centre(&s, root.with(("mx_dest", 0usize, 0usize)));
        let before = st.local.matrix[0].dest1;
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::ALT), Modifiers::ALT);
        wait(&mut s, &mut st, &catalog, page, 8);
        assert_eq!(st.picker, None, "Alt-click opens no list");
        assert_eq!(st.local.matrix[0].dest1, before, "Alt-click writes nothing");
    }

    #[test]
    fn typing_a_wave_number_on_the_caption_selects_it() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::Two, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_osc::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let caption = root.with(("osc_caption", true));
        let at = centre(&s, caption);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(sent.is_empty(), "the double-click sends nothing: {sent:?}");
        assert!(typing_at(&s, caption), "the double-click opens the field on the caption");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("5")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        let zone = usize::from(st.active_zone);
        assert_eq!(st.local.zones[zone].osc2.ana_wave, 4, "wave 5 is typed in");
        assert!(!sent.is_empty(), "the typed wave is sent");
    }

    /// The caption's typed field centres on the `WAVE nn` number, not on the hint after it.
    #[test]
    fn the_caption_field_centres_on_the_wave_number() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::Two, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_osc::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let caption = root.with(("osc_caption", true));
        let at = centre(&s, caption);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(typing_at(&s, caption), "the field is open");
        let field = typed::field_rect(&s.ctx).expect("the field is drawn");
        assert!((field.center().x - at.x).abs() < 1.0, "the field centres on WAVE nn: {field:?} against {at:?}");
        let hit = s.ctx.read_response(caption).expect("the caption is laid out").rect;
        let painter = egui::Painter::new(s.ctx.clone(), egui::LayerId::background(), Rect::EVERYTHING);
        let text_w = zerosize_ui::tracked_width(&painter, zerosize_ui::Type::CAPTION, "WAVE 117");
        assert!(hit.width() <= text_w + 8.0, "the caption's hit target is the WAVE nn text, not the hint after it: {hit:?}");
    }

    /// The centre of FILTER's cutoff ring: the large ring in the slot at the left of the hero.
    fn filter_cutoff_ring() -> Pos2 {
        let content = content_rect();
        Pos2::new(content.left() + 100.0, content.top() + 196.0 + kit::RingSize::Large.diameter() * 0.5)
    }

    /// FILTER's cutoff ring types in by double-click; Alt-click returns the cutoff to the loaded value.
    #[test]
    fn typing_the_filter_cutoff_sets_it_and_alt_click_returns_it() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Filter, OscSel::One, CosmSel::One);
        st.local.zones[0].cosm1.cosm_type = 10; // TVF: cutoff is param 4
        st.local.zones[0].cosm1.params[4] = 64;
        // The loaded patch is the reference, as the engine's first state makes it.
        st.reset();
        st.sync_from_engine(Some(st.local.clone()), false);
        let mut s = Screen::new();
        let page: PageDraw = page_filter::draw;
        page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let at = filter_cutoff_ring();
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(sent.is_empty(), "the double-click sends nothing: {sent:?}");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("100")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.zones[0].cosm1.params[4], 100, "cutoff 100 is typed in");
        assert!(!sent.is_empty(), "the typed cutoff is sent");
        wait(&mut s, &mut st, &catalog, page, 8);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::ALT), Modifiers::ALT);
        assert_eq!(st.local.zones[0].cosm1.params[4], 64, "Alt-click returns the cutoff to the loaded value");
    }

    /// FILTER's LFO delay ring types in by double-click, and its KEY SYNC switch turns on with a click;
    /// both write the selected COSM's LFO only.
    #[test]
    fn the_cosm_lfo_takes_a_delay_and_key_sync() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Filter, OscSel::One, CosmSel::Two);
        let mut s = Screen::new();
        let page: PageDraw = page_filter::draw;
        page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let content = content_rect();
        let ring_y = content.top() + 580.0 + kit::RingSize::Small.diameter() * 0.5;
        let delay = Pos2::new(content.left() + 640.0 + 210.0, ring_y);
        for _ in 0..2 {
            page_frame(&mut s, &mut st, &catalog, page, click(delay, Modifiers::NONE), Modifiers::NONE);
        }
        page_frame(&mut s, &mut st, &catalog, page, vec![text("33")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.zones[0].cosm2.lfo.delay, 33);
        assert!(!sent.is_empty(), "the delay is sent");
        wait(&mut s, &mut st, &catalog, page, 8);
        let sync = Pos2::new(content.left() + 640.0 + 320.0 + 60.0, ring_y);
        let before = st.local.zones[0].cosm2.lfo.key_sync;
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, click(sync, Modifiers::NONE), Modifiers::NONE);
        assert_eq!(st.local.zones[0].cosm2.lfo.key_sync, !before);
        assert!(!sent.is_empty(), "the switch is sent");
        assert_eq!(st.local.zones[0].cosm1.lfo, vxt_engine::synth_state::LfoState::default(), "COSM 1 is untouched");
    }

    /// FILTER's COSM type name types in by double-click and Enter sets the type.
    #[test]
    fn typing_a_cosm_type_name_selects_it() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Filter, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_filter::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let name = root.with(("filter_name", false));
        let at = centre(&s, name);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(typing_at(&s, name), "the double-click opens the field on the type name");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("Overdrive / Dist")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.zones[0].cosm1.cosm_type, 1, "the type named is set");
        assert!(!sent.is_empty(), "the typed type is sent");
    }

    /// The LFO wave name types in like the other names: a double-click opens the field, Enter sets the wave.
    #[test]
    fn typing_an_lfo_wave_name_selects_it() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_osc::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let name = root.with(("osc_lfo_name", false));
        let at = centre(&s, name);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(sent.is_empty(), "the double-click sends nothing: {sent:?}");
        assert!(typing_at(&s, name), "the double-click opens the field on the LFO wave name");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("rnd")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.zones[usize::from(st.active_zone)].osc1.lfo.wave, 6, "RND is typed in");
        assert!(!sent.is_empty(), "the typed wave is sent");
    }

    /// A single click on the name `name_of` finds on `page`, then frames until the double-click window has
    /// passed: the list the click opened, if any.
    fn list_after_a_click(st: &mut NativeUiState, catalog: &SynthCatalog, page: PageDraw, name_of: impl Fn(egui::Id) -> egui::Id) -> Option<ActivePicker> {
        st.picker = None;
        let mut s = Screen::new();
        let (_, root) = page_frame(&mut s, st, catalog, page, vec![], Modifiers::NONE);
        let at = centre(&s, name_of(root));
        page_frame(&mut s, st, catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        wait(&mut s, st, catalog, page, 2);
        assert_eq!(st.picker, None, "the list waits out the double-click window");
        wait(&mut s, st, catalog, page, 5);
        st.picker
    }

    /// A click on the PCM wave's name opens its list at once, and neither the name nor its number
    /// takes typing.
    #[test]
    fn the_pcm_wave_is_chosen_from_its_list_and_never_typed() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_osc::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let (name, caption) = (root.with(("osc_name", false)), root.with(("osc_caption", false)));
        let at = centre(&s, caption);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(!typing_at(&s, caption), "a double-click on the number opens no field");
        assert_eq!(st.picker, None);
        let at = centre(&s, name);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(!typing_at(&s, name));
        assert_eq!(st.picker, Some(ActivePicker::PcmWave { osc2: false }), "the list opens at once");
    }

    #[test]
    fn a_single_click_on_the_analog_wave_name_opens_its_list_after_the_double_click_window() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::Two, CosmSel::One);
        let opened = list_after_a_click(&mut st, &catalog, page_osc::draw, |root| root.with(("osc_name", true)));
        assert_eq!(opened, Some(ActivePicker::AnalogWave { osc2: true }), "the list opens after 0.3 s");
    }

    #[test]
    fn a_single_click_on_the_fx_type_names_opens_their_lists_after_the_double_click_window() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Fx, OscSel::One, CosmSel::One);
        let page: PageDraw = page_fx::draw;
        assert_eq!(list_after_a_click(&mut st, &catalog, page, |root| root.with(("fx_name", "mfx"))), Some(ActivePicker::MfxType));
        assert_eq!(list_after_a_click(&mut st, &catalog, page, |root| root.with(("fx_name", "cho"))), Some(ActivePicker::ChorusType));
        assert_eq!(list_after_a_click(&mut st, &catalog, page, |root| root.with(("fx_name", "rev"))), Some(ActivePicker::ReverbType));
    }

    #[test]
    fn a_single_click_on_the_cosm_type_name_opens_its_list_after_the_double_click_window() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Filter, OscSel::One, CosmSel::One);
        let opened = list_after_a_click(&mut st, &catalog, page_filter::draw, |root| root.with(("filter_name", false)));
        assert_eq!(opened, Some(ActivePicker::CosmType { cosm2: false }), "the list opens after 0.3 s");
    }

    /// A list click left pending when the page is switched away does not open the list when the page
    /// comes back, however late that is: the pending open expires.
    #[test]
    fn a_list_click_left_behind_by_a_page_switch_opens_no_list() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::Two, CosmSel::One);
        let mut s = Screen::new();
        let (osc, matrix): (PageDraw, PageDraw) = (page_osc::draw, page_matrix::draw);
        let (_, root) = page_frame(&mut s, &mut st, &catalog, osc, vec![], Modifiers::NONE);
        let at = centre(&s, root.with(("osc_name", true)));
        page_frame(&mut s, &mut st, &catalog, osc, click(at, Modifiers::NONE), Modifiers::NONE);
        wait(&mut s, &mut st, &catalog, matrix, 12);
        wait(&mut s, &mut st, &catalog, osc, 1);
        assert_eq!(st.picker, None, "the stale click opens no list on the page's return");
    }

    #[test]
    fn alt_click_on_the_pcm_wave_name_opens_no_list() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Osc, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_osc::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let at = centre(&s, root.with(("osc_name", false)));
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::ALT), Modifiers::ALT);
        wait(&mut s, &mut st, &catalog, page, 8);
        assert_eq!(st.picker, None, "Alt-click opens no list");
    }

    /// A list's choice, committed on a fresh state: the state after it, and the `SysEx` it sent.
    fn committed(picker: ActivePicker, val: u16) -> (NativeUiState, Vec<Vec<u8>>) {
        let mut st = NativeUiState::default();
        let mut actions = Vec::new();
        picker::commit(&mut st, &mut actions, picker, val);
        let sent = actions
            .into_iter()
            .filter_map(|a| match a {
                NativeAction::MidiRaw(bytes) => Some(bytes),
                _ => None,
            })
            .collect();
        (st, sent)
    }

    /// Each new list's choice changes the local copy and sends exactly the bytes its page's writer gives.
    #[test]
    fn each_new_list_commits_what_its_page_writes() {
        let (st, sent) = committed(ActivePicker::AnalogWave { osc2: true }, 5);
        assert_eq!(st.local.zones[0].osc2.ana_wave, 5, "analog wave 5 of osc 2");
        assert_eq!(sent, vec![page_osc::ana_wave_write(&mut NativeUiState::default(), true, 5)]);

        let (st, sent) = committed(ActivePicker::ChorusType, 3);
        assert_eq!(st.local.cho_type, 3, "chorus type 3");
        assert_eq!(sent, vec![page_fx::write_fx(&mut NativeUiState::default(), page_fx::Fx::Chorus, page_fx::Field::Type, 3)]);

        let (st, sent) = committed(ActivePicker::ReverbType, 4);
        assert_eq!(st.local.rev_type, 4, "reverb type 4");
        assert_eq!(sent, vec![page_fx::write_fx(&mut NativeUiState::default(), page_fx::Fx::Reverb, page_fx::Field::Type, 4)]);

        let (st, sent) = committed(ActivePicker::CosmType { cosm2: true }, 10);
        assert_eq!(st.local.zones[0].cosm2.cosm_type, 10, "COSM 2 type TVF");
        assert_eq!(sent, vec![page_filter::write_cosm_type(&mut NativeUiState::default(), true, 10)]);

        let (st, sent) = committed(ActivePicker::MfxType, 2);
        assert_eq!(st.local.mfx_type, 2, "MFX type 2");
        assert_eq!(sent, vec![page_fx::write_fx(&mut NativeUiState::default(), page_fx::Fx::Mfx, page_fx::Field::Type, 2)]);

        let (st, sent) = committed(ActivePicker::PcmWave { osc2: false }, 7);
        assert_eq!(st.local.zones[0].osc1.wave_num, 7, "PCM wave 7 of osc 1");
        assert_eq!(sent, vec![page_osc::pcm_wave_write(&mut NativeUiState::default(), false, 7)]);
    }

    /// Each list has as many entries as its table, and the analog waves are numbered from 01 as the OSC
    /// page shows them.
    #[test]
    fn each_list_has_as_many_items_as_its_table() {
        use vxt_engine::synth_state::{ANALOG_WAVES, CHORUS_TYPES, COSM_TYPES, MFX_TYPES, REVERB_TYPES};
        let items = |p| picker::picker_items(p, None, "");
        let analog = items(ActivePicker::AnalogWave { osc2: false });
        assert_eq!(analog.len(), ANALOG_WAVES.len());
        assert_eq!(analog[0].1, format!("01: {}", ANALOG_WAVES[0]));
        assert_eq!(items(ActivePicker::MfxType).len(), MFX_TYPES.len());
        assert_eq!(items(ActivePicker::ChorusType).len(), CHORUS_TYPES.len());
        assert_eq!(items(ActivePicker::ReverbType).len(), REVERB_TYPES.len());
        assert_eq!(items(ActivePicker::CosmType { cosm2: false }).len(), COSM_TYPES.len());
    }

    #[test]
    fn typing_an_fx_type_name_selects_it() {
        let (mut st, catalog) = sample_state();
        set_view(&mut st, Page::Fx, OscSel::One, CosmSel::One);
        let mut s = Screen::new();
        let page: PageDraw = page_fx::draw;
        let (_, root) = page_frame(&mut s, &mut st, &catalog, page, vec![], Modifiers::NONE);
        let name = root.with(("fx_name", "mfx"));
        let at = centre(&s, name);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        page_frame(&mut s, &mut st, &catalog, page, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(typing_at(&s, name), "the double-click opens the field on the MFX name");
        page_frame(&mut s, &mut st, &catalog, page, vec![text("graphic")], Modifiers::NONE);
        let (sent, _) = page_frame(&mut s, &mut st, &catalog, page, vec![enter()], Modifiers::NONE);
        assert_eq!(st.local.mfx_type, 2, "Graphic EQ is typed in");
        assert!(!sent.is_empty(), "the typed type is sent");
        wait(&mut s, &mut st, &catalog, page, 8);
        assert_eq!(st.picker, None, "no list opens after the typing");
    }
}
