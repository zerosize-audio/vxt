//! Native HD synth editor rendered with `egui` vector primitives: a 24 px status line, six pages
//! (HOME, PATCHES, OSC, FILTER, AMP, FX) in a 640 × 416 body, and a 40 px navigation line.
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
pub mod card;
pub mod kit;
mod matrix_labels;
mod page_amp;
mod page_filter;
mod page_fx;
mod page_home;
mod page_matrix;
mod page_osc;
mod page_patches;
mod picker;
mod random;
mod random_run;

use std::time::{Duration, Instant};

use nih_plug_egui::egui::{self, Align2, CornerRadius, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2};
use vxt_engine::synth_state::{
    SynthCatalog, SynthState, dt1_biased, dt1_nib4_u16, dt1_u7, midi_select_patch,
};

use crate::controller::ControllerEdit;
use crate::gain::{self, Gain, GainEdit};
use theme::font_mono;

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
}

impl Page {
    pub const ALL: [Self; 7] = [Self::Home, Self::Patches, Self::Osc, Self::Filter, Self::Amp, Self::Fx, Self::Matrix];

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

/// Overlay picker popup currently open inside the `640×480` synth viewport (if any).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivePicker {
    PcmWave { osc2: bool },
    MfxType,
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
    /// Switch to the original `320×240` LCD skin (for Roland utilities, System, Sampling, Write).
    SwitchToLcd,
    /// Open or close the plugin's setup window.
    ToggleSetup,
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
    /// The new release's tag (e.g. `v0.1.2`) when an update is available, else None. Draws the dot
    /// on the SETUP key and names the release in its tooltip.
    pub update: Option<String>,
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
    /// Whether `local` has been seeded from the engine at least once.
    pub has_state: bool,
    /// Last `SynthState::generation` accepted from the engine.
    pub engine_generation: u64,
    /// Timestamp of the last local parameter edit (briefly suppresses stale engine echo during fast drags).
    pub last_local_edit: Option<Instant>,
    /// Patch browser search query.
    pub patch_search: String,
    /// Inline overlay picker search query (for PCM waveforms / MFX types).
    pub picker_search: String,
    /// Currently open inline picker overlay, if any.
    pub picker: Option<ActivePicker>,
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
}

impl Default for NativeUiState {
    fn default() -> Self {
        Self {
            page: Page::Home,
            osc_sel: OscSel::One,
            cosm_sel: CosmSel::One,
            active_zone: 0,
            local: SynthState::default(),
            has_state: false,
            engine_generation: 0,
            last_local_edit: None,
            patch_search: String::new(),
            picker_search: String::new(),
            picker: None,
            last_sent_midi: Vec::new(),
            engine: EngineInfo::default(),
            random_amount: random::AMOUNT_DEFAULT,
            audio_muted: false,
            sysex_queued: 0,
            loading_patch: None,
            random: random_run::RandomRun::default(),
        }
    }
}

/// How long a selected patch the engine has not reported holds back its states, RANDOM and UNDO. The
/// engine publishes no state when a selection leaves it unchanged (e.g. 1 → 2 → 1 before it loads), so
/// the wait must end on its own.
const PATCH_LOAD_TIMEOUT: Duration = Duration::from_secs(2);

impl NativeUiState {
    /// The patch still awaited at `now`: a selection stops being awaited after [`PATCH_LOAD_TIMEOUT`].
    fn awaited_patch_at(&self, now: Instant) -> Option<u16> {
        self.loading_patch
            .filter(|&(_, since)| now.saturating_duration_since(since) < PATCH_LOAD_TIMEOUT)
            .map(|(patch, _)| patch)
    }

    /// Clear cached state when a new engine starts (e.g. package or card switch).
    pub fn reset(&mut self) {
        self.has_state = false;
        self.engine_generation = 0;
        self.last_local_edit = None;
        self.picker = None;
        self.last_sent_midi.clear();
        self.loading_patch = None;
        // A run or undo snapshot belongs to the engine that is going away: drop both (and release
        // the mute a run was holding).
        self.random.forget();
    }

    /// Pull a fresh `SynthState` from the engine unless the user is holding a pointer button or
    /// just dragged a control (< 350 ms ago).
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
            // old one is void.
            self.random.forget();
        }
        if self.awaited_patch_at(now).is_some_and(|loading| st.patch_num != loading) {
            // The selected patch is still loading: the engine's old state is not adopted.
            self.engine_generation = st.generation;
            return;
        }
        // The selected patch has loaded, or its wait has expired.
        self.loading_patch = None;
        if self.is_random_running() {
            // While a run writes, the engine's readbacks are kept for its settling check only.
            self.engine_generation = st.generation;
            self.note_incoming(st);
            return;
        }
        let patch_changed = !self.has_state || st.patch_num != self.local.patch_num;
        let settled = !pointer_down && self.last_local_edit.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_millis(350));
        if patch_changed || settled {
            self.engine_generation = st.generation;
            self.local = st;
            self.has_state = true;
            // The engine's value may now differ from the last SysEx sent: an identical edit must go
            // out again, or the engine would keep the value it changed to.
            self.last_sent_midi.clear();
        }
    }

    /// Record a local optimistic change and emit its Roland `SysEx` / MIDI message.
    pub(crate) fn emit(&mut self, actions: &mut Vec<NativeAction>, bytes: Vec<u8>) {
        self.last_local_edit = Some(Instant::now());
        if bytes != self.last_sent_midi {
            self.last_sent_midi.clone_from(&bytes);
            actions.push(NativeAction::MidiRaw(bytes));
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
        if let Some(entry) = catalog.and_then(|c| c.patches.get(usize::from(p))) {
            entry.name.clone_into(&mut self.local.patch_name);
        }
        self.last_local_edit = None; // Allow engine's freshly loaded patch state to sync immediately.
        self.last_sent_midi.clear();
        actions.push(NativeAction::MidiRaw(midi_select_patch(p)));
    }
}

/// Height of the status line at the top of the editor.
const STATUS_H: f32 = 24.0;
/// Height of the navigation line at the bottom of the editor.
const NAV_H: f32 = 40.0;
/// Side margin of the page body.
const BODY_MARGIN: f32 = 24.0;
/// Space between the status line's hairline and the first row of every page. Pages draw from the
/// content rect, which starts this far below the body, so all six share it.
const PAGE_TOP: f32 = 16.0;
/// Height of the sub-selector row above OSC and FILTER pages.
const SELECTOR_H: f32 = 24.0;
/// Gap between status line items.
const STATUS_GAP: f32 = 9.0;
/// Widths of the level cells (`IN`, `OUT`: the label, then the ring), their height and the gap
/// between the two. Each is just wide enough for its label, as the V-Synth status line is full.
const LEVEL_CELL_W: [f32; 2] = [24.0, 28.0];
const LEVEL_CELL_H: f32 = 16.0;
const LEVEL_CELL_GAP: f32 = 6.0;
/// Radius of a level ring, to its centre line.
const LEVEL_RING_R: f32 = 6.0;
/// Width the level rings take in a status line, with the gap that follows them.
pub(crate) const LEVEL_RINGS_SPAN: f32 = LEVEL_CELL_W[0] + LEVEL_CELL_W[1] + LEVEL_CELL_GAP + STATUS_GAP;

/// Draw the complete native `640×480` HD synth editor inside `screen_rect`: the 24 px status line,
/// the current page in the 640 × 416 body (24 px side margins, 16 px above the first row) and the 40 px
/// navigation line.
pub fn draw(
    ui: &mut egui::Ui,
    screen_rect: Rect,
    state: &mut NativeUiState,
    catalog: Option<&SynthCatalog>,
) -> Vec<NativeAction> {
    let mut actions = Vec::new();
    state.tick(&mut actions, Instant::now());
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(screen_rect));
    child.set_clip_rect(screen_rect);

    // Canvas backdrop
    child.painter().rect_filled(screen_rect, CornerRadius::ZERO, theme::VOID);

    let status_r = Rect::from_min_size(screen_rect.min, Vec2::new(screen_rect.width(), STATUS_H));
    let nav_r = Rect::from_min_max(Pos2::new(screen_rect.left(), screen_rect.bottom() - NAV_H), screen_rect.max);
    let body_r = Rect::from_min_max(Pos2::new(screen_rect.left(), status_r.bottom()), Pos2::new(screen_rect.right(), nav_r.top()));
    let content = Rect::from_min_max(
        Pos2::new(body_r.left() + BODY_MARGIN, body_r.top() + PAGE_TOP),
        Pos2::new(body_r.right() - BODY_MARGIN, body_r.bottom()),
    );

    draw_status_line(&mut child, status_r, state, &mut actions);
    if let Some(progress) = state.progress() {
        zone_dots(&child, status_r, &progress);
        child.ctx().request_repaint();
    }

    match state.page {
        Page::Home => page_home::draw(&mut child, content, state, catalog, &mut actions),
        Page::Patches => page_patches::draw(&mut child, content, state, catalog, &mut actions),
        Page::Osc => page_osc::draw(&mut child, content, state, catalog, &mut actions),
        Page::Filter => page_filter::draw(&mut child, content, state, catalog, &mut actions),
        Page::Amp => page_amp::draw(&mut child, content, state, catalog, &mut actions),
        Page::Fx => page_fx::draw(&mut child, content, state, catalog, &mut actions),
        Page::Matrix => page_matrix::draw(&mut child, content, state, catalog, &mut actions),
    }

    // Inline overlay picker (PCM waveform or MFX list), if open
    if let Some(picker) = state.picker {
        picker::draw_picker_overlay(&mut child, body_r, state, catalog, picker, &mut actions);
    }

    draw_nav(&mut child, nav_r, state);

    actions
}

/// Under the status line's zone indicator: 16 dots, one per zone, filled ACCENT once the writes of
/// that zone have been sent during a roll or an undo.
fn zone_dots(ui: &egui::Ui, status: Rect, progress: &random_run::Progress) {
    let painter = ui.painter();
    let y = status.bottom() + 5.0;
    for (i, &done) in progress.zones_done.iter().enumerate() {
        let x = status.left() + BODY_MARGIN + 6.0 * i as f32;
        let color = if done { theme::ACCENT } else { theme::TRACK };
        painter.rect_filled(Rect::from_min_size(Pos2::new(x, y), Vec2::new(4.0, 2.0)), CornerRadius::ZERO, color);
    }
}

/// Split a page's content into the selector row on top and the body below it.
pub(crate) fn selector_row(content: Rect) -> (Rect, Rect) {
    let row = Rect::from_min_size(content.min, Vec2::new(content.width(), SELECTOR_H));
    let body = Rect::from_min_max(Pos2::new(content.left(), row.bottom()), content.max);
    (row, body)
}

/// Status line: zone, structure, mono/poly, tempo, octave, ARP, PORTA on the left flow, the
/// original LCD switch on the right. Items are laid out by their measured width.
#[allow(clippy::too_many_lines, reason = "one flowing status row: items are laid out in order")]
fn draw_status_line(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    painter.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0_f32, theme::HAIRLINE));
    let cy = rect.center().y;
    let z_idx = state.active_zone;
    let zi = usize::from(z_idx);
    let mut x = rect.left() + BODY_MARGIN;

    // Zone: `ZONE ‹ Z01 ›`, the chevrons or the scroll wheel step through the 16 zones
    let zone_val = format!("Z{:02}", z_idx + 1);
    let (step, nx) = stepper_item(ui, rect, x, "status_zone", "ZONE", &zone_val, true);
    if step != 0 {
        state.step_zone(step);
    }
    x = nx + STATUS_GAP;

    // Structure: `STRUCT 1 2 3`
    let cap = kit::spaced_label(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, "STRUCT", 7.5, 1.0, theme::INK_SEC);
    let seg_x = x + cap + 6.0;
    let structure = usize::from(state.local.zones[zi].structure);
    if let Some(ns) = kit::segment(ui, "status_struct", Pos2::new(seg_x, cy), &["1", "2", "3"], structure, 9.0) {
        let bytes = page_osc::structure_write(state, ns as u8);
        state.emit(actions, bytes);
    }
    x = seg_x + kit::segment_width(&painter, &["1", "2", "3"], 9.0) + STATUS_GAP;

    // Mono / poly
    let mp_opts = ["MONO", "POLY"];
    if let Some(mp) = kit::segment(ui, "status_mp", Pos2::new(x, cy), &mp_opts, usize::from(state.local.mono_poly), 9.0) {
        let bytes = page_osc::mono_poly_write(state, mp as u8);
        state.emit(actions, bytes);
    }
    x += kit::segment_width(&painter, &mp_opts, 9.0) + STATUS_GAP;

    // Tempo: drag or scroll over `BPM 120.0`
    let cap = kit::spaced_label(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, "BPM", 7.5, 1.0, theme::INK_SEC);
    let tempo_txt = format!("{:.1}", f32::from(state.local.tempo_x10) / 10.0);
    let val_font = font_mono(&painter, 9.5);
    let val_x = x + cap + 6.0;
    let val_w = kit::text_width(&painter, &val_font, &tempo_txt);
    let tempo_r = Rect::from_min_max(Pos2::new(x, rect.top()), Pos2::new(val_x + val_w + 2.0, rect.bottom()));
    let tempo_resp = ui.interact(tempo_r, ui.id().with("status_tempo"), Sense::click_and_drag());
    if tempo_resp.drag_started() {
        ui.ctx().data_mut(|m| m.insert_temp(ui.id().with("status_tempo_acc"), 0.0_f32));
    }
    if tempo_resp.dragged() {
        // Sub-step movement is kept in egui memory, so slow drags add up like `value_ring` does.
        let acc_id = ui.id().with("status_tempo_acc");
        let d = tempo_resp.drag_delta();
        let acc = ui.ctx().data_mut(|m| m.get_temp::<f32>(acc_id).unwrap_or(0.0)) + (d.x - d.y) * 2.0;
        let step = acc.trunc() as i32;
        ui.ctx().data_mut(|m| m.insert_temp(acc_id, acc - step as f32));
        if step != 0 {
            set_tempo(state, actions, i32::from(state.local.tempo_x10) + step);
        }
    } else if tempo_resp.hovered() {
        let scroll = ui.input_mut(|i| {
            let s = i.smooth_scroll_delta.y;
            if s.abs() > 0.01 {
                i.smooth_scroll_delta.y = 0.0;
            }
            s
        });
        if scroll.abs() > 0.5 {
            set_tempo(state, actions, i32::from(state.local.tempo_x10) + if scroll > 0.0 { 10 } else { -10 });
        }
    }
    let tempo_hot = tempo_resp.hovered() || tempo_resp.dragged();
    painter.text(
        Pos2::new(val_x, cy),
        Align2::LEFT_CENTER,
        tempo_txt,
        val_font,
        if tempo_hot { theme::ACCENT } else { theme::INK },
    );
    x = tempo_r.right() + STATUS_GAP;

    // Octave shift: `OCT ‹ +0 ›` (wraps at -3 and +3 like the old stepper)
    let oct_txt = format!("{:+}", state.local.octave_shift);
    let (step, nx) = stepper_item(ui, rect, x, "status_oct", "OCT", &oct_txt, false);
    if step != 0 {
        let oct = (i32::from(state.local.octave_shift) + 3 + step).rem_euclid(7) - 3;
        state.local.octave_shift = oct as i8;
        state.emit(actions, dt1_biased([0x10, 0x00, 0x00, 0x0F], oct, 4));
    }
    x = nx + STATUS_GAP;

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

/// The keys at the status line's right end, one outlined group: `LCD` (the firmware's own screen,
/// for its utilities), SETUP (a gear whose hub is the engine's light) and PANIC (all notes off).
pub(crate) fn system_keys(ui: &mut egui::Ui, rect: Rect, engine: &EngineInfo, actions: &mut Vec<NativeAction>) {
    const WIDTHS: [f32; 3] = [34.0, 25.0, 25.0];
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let total: f32 = WIDTHS.iter().sum();
    let group = Rect::from_min_size(Pos2::new(rect.right() - BODY_MARGIN - total, cy - 8.0), Vec2::new(total, 16.0));
    let mut x = group.left();
    let mut cells = [Rect::NOTHING; 3];
    for (cell, w) in cells.iter_mut().zip(WIDTHS) {
        *cell = Rect::from_min_size(Pos2::new(x, group.top()), Vec2::new(w, group.height()));
        x += w;
    }
    let [lcd, setup, panic] = cells;
    level_rings(ui, group.left() - STATUS_GAP, cy, &engine.levels, actions);
    let lcd_resp = ui.interact(lcd, ui.id().with("key_lcd"), Sense::click());
    let setup_resp = ui.interact(setup, ui.id().with("key_setup"), Sense::click());
    let panic_resp = ui.interact(panic, ui.id().with("key_panic"), Sense::click());

    for (cell, resp) in [(lcd, &lcd_resp), (setup, &setup_resp), (panic, &panic_resp)] {
        if resp.hovered() {
            painter.rect_filled(cell.shrink(1.0), CornerRadius::same(1), theme::HOVER);
        }
    }
    painter.rect_stroke(group, CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
    for divider in [lcd.right(), setup.right()] {
        painter.line_segment(
            [Pos2::new(divider, group.top() + 3.0), Pos2::new(divider, group.bottom() - 3.0)],
            Stroke::new(1.0_f32, theme::HAIRLINE_HI),
        );
    }
    let ink = |resp: &egui::Response| if resp.hovered() { theme::ACCENT } else { theme::INK_SEC };

    painter.text(lcd.center(), Align2::CENTER_CENTER, "LCD", font_mono(&painter, 7.5), ink(&lcd_resp));

    // SETUP: an eight-toothed gear; its hub is the engine's light.
    let c = setup.center();
    let gear = Stroke::new(1.1_f32, ink(&setup_resp));
    painter.circle_stroke(c, 3.6, gear);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let dir = Vec2::angled(a);
        painter.line_segment([c + dir * 3.6, c + dir * 5.6], Stroke::new(1.6_f32, ink(&setup_resp)));
    }
    let light = match engine.light {
        EngineLight::Idle => theme::INK_MUTED,
        EngineLight::Busy => theme::ACCENT,
        EngineLight::Ready => theme::INK,
        EngineLight::Warn => egui::Color32::from_rgb(0xE0, 0x36, 0x2A),
    };
    painter.circle_filled(c, 1.5, light);
    if engine.update.is_some() {
        // A dot at the key's top-right corner: a newer release is out (see `update`).
        painter.circle_filled(Pos2::new(setup.right() - 3.0, setup.top() + 3.0), 2.2, theme::ACCENT);
    }

    // PANIC: a stop square in a ring.
    let c = panic.center();
    painter.circle_stroke(c, 5.2, Stroke::new(1.1_f32, ink(&panic_resp)));
    painter.rect_filled(Rect::from_center_size(c, Vec2::splat(4.0)), CornerRadius::ZERO, ink(&panic_resp));

    if lcd_resp.clicked() {
        actions.push(NativeAction::SwitchToLcd);
    }
    if setup_resp.clicked() {
        actions.push(NativeAction::ToggleSetup);
    }
    if panic_resp.clicked() {
        actions.push(NativeAction::Panic);
    }
    lcd_resp.on_hover_text("LCD: the firmware's own screen, for System, Sampling, Patch Write and Disk.");
    let base = if engine.summary.is_empty() {
        "SETUP: package, backlight colour and the engine's numbers.".to_owned()
    } else {
        format!("SETUP: package, backlight colour and the engine's numbers.\n{}", engine.summary)
    };
    let tip = match &engine.update {
        Some(tag) => format!("{base}\nUpdate {tag} is available: open SETUP."),
        None => base,
    };
    setup_resp.on_hover_text(tip);
    panic_resp.on_hover_text("PANIC: all notes off, releases every held note.");
}

/// The `IN` and `OUT` level rings, ending at `right`: each a label and a ring that shows the
/// knob's position. Drag or scroll turns the level, and a double-click returns it to 0 dB.
fn level_rings(ui: &mut egui::Ui, right: f32, cy: f32, levels: &[Level; 2], actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let keys = [(Gain::Input, "key_in", "IN"), (Gain::Output, "key_out", "OUT")];
    let mut x = right - LEVEL_CELL_W[0] - LEVEL_CELL_W[1] - LEVEL_CELL_GAP;
    for (((g, salt, label), level), w) in keys.into_iter().zip(levels).zip(LEVEL_CELL_W) {
        let cell = Rect::from_min_size(Pos2::new(x, cy - LEVEL_CELL_H / 2.0), Vec2::new(w, LEVEL_CELL_H));
        let resp = ui.interact(cell, ui.id().with(salt), Sense::click_and_drag());
        let mut edits = Vec::new();
        gain::interact(ui, &resp, g, level.normalized, level.default, &mut edits);
        actions.extend(edits.into_iter().map(NativeAction::Gain));

        let hot = resp.hovered() || resp.dragged();
        let shown = gain::shown(ui, &resp, level.normalized);
        painter.text(
            Pos2::new(cell.left(), cell.center().y),
            Align2::LEFT_CENTER,
            label,
            font_mono(&painter, 7.5),
            if hot { theme::ACCENT } else { theme::INK_SEC },
        );
        let centre = Pos2::new(cell.right() - LEVEL_RING_R, cell.center().y);
        let track = Stroke::new(1.0_f32, theme::HAIRLINE_HI);
        painter.add(Shape::line(ring_arc(centre, LEVEL_RING_R, -135.0, 135.0), track));
        let value = Stroke::new(1.5_f32, theme::ACCENT);
        // 0 dB is the top: the arc runs from there to the level, left for a cut, right for a boost.
        painter.add(Shape::line(ring_arc(centre, LEVEL_RING_R, 0.0, gain::degrees(shown)), value));
        let tip = ring_point(centre, LEVEL_RING_R - 1.0, gain::degrees(shown));
        painter.line_segment([centre, tip], Stroke::new(1.0_f32, theme::INK));

        resp.on_hover_text(format!("{label} {} · drag or scroll, double-click for 0 dB", level.text));
        x += w + LEVEL_CELL_GAP;
    }
}

/// A status line on/off switch drawn as a segment option: orange when on. Returns whether it was
/// clicked and the x where it ends.
fn status_switch(ui: &mut egui::Ui, id: &str, x: f32, cy: f32, label: &str, on: bool) -> (bool, f32) {
    const SIZE: f32 = 9.0;
    let w = kit::segment_width(ui.painter(), &[label], SIZE);
    let hit = Rect::from_min_max(Pos2::new(x - 4.0, cy - SIZE), Pos2::new(x + w + 4.0, cy + SIZE));
    let resp = ui.interact(hit, ui.id().with(id), Sense::click());
    let color = if on {
        theme::ACCENT
    } else if resp.hovered() {
        theme::INK
    } else {
        theme::INK_SEC
    };
    let _ = kit::spaced_label(ui.painter(), Pos2::new(x, cy), Align2::LEFT_CENTER, label, SIZE, 1.0, color);
    (resp.clicked(), x + w)
}

/// A point `r` from `centre` at `degrees` (0 = up, clockwise positive).
fn ring_point(centre: Pos2, r: f32, degrees: f32) -> Pos2 {
    let a = degrees.to_radians();
    centre + Vec2::new(a.sin(), -a.cos()) * r
}

/// An arc of a ring from `from` to `to` degrees, as a polyline.
fn ring_arc(centre: Pos2, r: f32, from: f32, to: f32) -> Vec<Pos2> {
    const STEPS: u8 = 24;
    (0..=STEPS).map(|i| ring_point(centre, r, from + (to - from) * f32::from(i) / f32::from(STEPS))).collect()
}

/// Tiny stepper for the status line: `CAPTION ‹ value ›`. A chevron click or a scroll step returns
/// `-1` or `1`; `0` means no change. Also returns the x where the item ends.
fn stepper_item(ui: &mut egui::Ui, rect: Rect, x: f32, id: &str, caption: &str, value: &str, accent: bool) -> (i32, f32) {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let cap_w = kit::spaced_label(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, caption, 7.5, 1.0, theme::INK_SEC);
    let font = font_mono(&painter, 9.5);
    let val_w = kit::text_width(&painter, &font, value);
    let dec_r = Rect::from_min_size(Pos2::new(x + cap_w + 6.0, rect.top()), Vec2::new(9.0, rect.height()));
    let val_x = dec_r.right() + 3.0;
    let inc_r = Rect::from_min_size(Pos2::new(val_x + val_w + 3.0, rect.top()), Vec2::new(9.0, rect.height()));
    let dec = ui.interact(dec_r, ui.id().with((id, "dec")), Sense::click());
    let inc = ui.interact(inc_r, ui.id().with((id, "inc")), Sense::click());
    let area = ui.interact(Rect::from_min_max(dec_r.min, inc_r.max), ui.id().with((id, "area")), Sense::hover());

    kit::draw_chevron(&painter, dec_r.center(), 3.5, -1, if dec.hovered() { theme::INK } else { theme::INK_SEC });
    kit::draw_chevron(&painter, inc_r.center(), 3.5, 1, if inc.hovered() { theme::INK } else { theme::INK_SEC });
    painter.text(
        Pos2::new(val_x, cy),
        Align2::LEFT_CENTER,
        value,
        font,
        if accent { theme::ACCENT } else { theme::INK },
    );

    let mut step = 0;
    if dec.clicked() {
        step = -1;
    } else if inc.clicked() {
        step = 1;
    } else if area.hovered() {
        let scroll = ui.input_mut(|i| {
            let s = i.smooth_scroll_delta.y;
            if s.abs() > 0.01 {
                i.smooth_scroll_delta.y = 0.0;
            }
            s
        });
        if scroll.abs() > 0.5 {
            step = if scroll > 0.0 { 1 } else { -1 };
        }
    }
    (step, inc_r.right())
}

/// Set the tempo (`20.0..250.0` BPM, stored ×10) and emit it when it changed.
fn set_tempo(state: &mut NativeUiState, actions: &mut Vec<NativeAction>, raw: i32) {
    let next = raw.clamp(200, 2500) as u16;
    if next != state.local.tempo_x10 {
        state.local.tempo_x10 = next;
        state.emit(actions, dt1_nib4_u16([0x10, 0x00, 0x00, 0x17], next));
    }
}

/// Navigation line: the six pages spread across the bottom at the body margins (see `kit::nav_line`).
fn draw_nav(ui: &mut egui::Ui, rect: Rect, state: &mut NativeUiState) {
    let labels: Vec<&str> = Page::ALL.iter().map(|page| page.label()).collect();
    let active = Page::ALL.iter().position(|&page| page == state.page).unwrap_or(0);
    if let Some(i) = kit::nav_line(ui, "nav_page", rect, &labels, active, BODY_MARGIN) {
        state.page = Page::ALL[i];
        state.picker = None;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use vxt_engine::synth_state::{MATRIX_SLOTS, MatrixSlot, PatchEntry, WaveEntry};

    fn sample_state() -> (NativeUiState, SynthCatalog) {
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

        let catalog = SynthCatalog {
            patches: (0..512u16)
                .map(|i| PatchEntry {
                    index: i,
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
    const VIEWS: [(&str, Page, OscSel, CosmSel); 10] = [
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
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let at = Pos2::new(200.0, 300.0);
        let mut frame = |st: &mut NativeUiState, events: Vec<egui::Event>| {
            let raw = egui::RawInput { screen_rect: Some(screen), events, predicted_dt: 1.0 / 60.0, ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let _ = draw(ui, screen, st, Some(&catalog));
                });
            });
        };
        for _ in 0..3 {
            frame(&mut st, vec![egui::Event::PointerMoved(at)]);
        }
        if lines != 0.0 {
            let wheel = egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: Vec2::new(0.0, -lines), modifiers: egui::Modifiers::NONE };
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
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let _ = draw(ui, Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0)), &mut ui_state, Some(&catalog));
                });
            });
            assert!(!out.shapes.is_empty(), "page {name} produced no shapes");
        }
    }

    /// One texture mirrored from egui's uploads: row-major RGBA in premultiplied `Color32` form.
    struct Tex {
        px: Vec<u8>,
        w: usize,
        h: usize,
        /// Glyph atlases are sampled nearest-neighbour so text stays crisp; other textures are bilinear.
        font: bool,
    }

    /// Every texture egui has uploaded, kept across frames so the software rasterizer can sample them.
    #[derive(Default)]
    pub(crate) struct Atlas {
        textures: HashMap<egui::TextureId, Tex>,
    }

    impl Atlas {
        /// Applies one frame's texture uploads, then its frees, in the order egui expects.
        fn apply(&mut self, delta: &egui::TexturesDelta) {
            for (id, image) in &delta.set {
                self.update(*id, image);
            }
            for id in &delta.free {
                self.textures.remove(id);
            }
        }

        /// A full upload replaces the texture; a partial one copies its rectangle into the existing texture.
        fn update(&mut self, id: egui::TextureId, delta: &egui::epaint::ImageDelta) {
            let [dw, dh] = delta.image.size();
            let font = matches!(delta.image, egui::ImageData::Font(_));
            let src: Vec<[u8; 4]> = match &delta.image {
                egui::ImageData::Color(c) => c.pixels.iter().map(egui::Color32::to_array).collect(),
                egui::ImageData::Font(f) => f.srgba_pixels(None).map(|p| p.to_array()).collect(),
            };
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
                self.textures.insert(id, Tex { px, w: dw, h: dh, font });
            }
        }
    }

    /// Render one frame at 2× Retina and return it as RGBA.
    fn render_rgba(ctx: &egui::Context, ui_state: &mut NativeUiState, catalog: &SynthCatalog, atlas: &mut Atlas) -> Vec<u8> {
        render_screen(ctx, atlas, &mut |ui, screen| {
            let _ = draw(ui, screen, ui_state, Some(catalog));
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
        let mut full_out = None;
        for _ in 0..2 {
            let mut raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(ppp);
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    paint(ui, screen);
                });
            });
            atlas.apply(&out.textures_delta);
            full_out = Some(out);
        }
        let out = full_out.expect("two passes ran");
        let primitives = ctx.tessellate(out.shapes, ppp);
        let mut rgba = vec![0u8; w * h * 4];
        rasterize_primitives(&mut rgba, w, h, ppp, &primitives, atlas);
        (rgba, w, h)
    }

    /// Render one 640 × 480 screen drawn by `paint` at 2x, as 1280 × 960 RGBA (two passes, so fonts
    /// and layouts settle). The card editors' previews use it too.
    pub(crate) fn render_screen(ctx: &egui::Context, atlas: &mut Atlas, paint: &mut dyn FnMut(&mut egui::Ui, Rect)) -> Vec<u8> {
        render_view(ctx, atlas, Vec2::new(640.0, 480.0), 2.0, paint).0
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
        let (mut ui_state, catalog) = sample_state();
        ui_state.engine.light = EngineLight::Ready;
        let mut atlas = Atlas::default();

        for (name, page, osc, cosm) in VIEWS {
            set_view(&mut ui_state, page, osc, cosm);
            let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
            write_png(&out_dir.join(format!("native_ui_{name}.png")), 1280, 960, &rgba);
        }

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
        let total = queue_writes(&mut ui_state, |s| s.start_undo(), 0.59);
        assert!(total > 0, "the undo changes the rolled patch back");
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_home_undoing.png"), 1280, 960, &rgba);
        finish_run(&mut ui_state);
        ui_state.audio_muted = false;

        // The SETUP key with a newer release out: the dot on the gear and the tooltip's line.
        ui_state.local.patch_name = "Test Patch".into();
        set_view(&mut ui_state, Page::Home, OscSel::One, CosmSel::One);
        ui_state.engine.update = Some("v0.1.2".into());
        let rgba = render_rgba(&ctx, &mut ui_state, &catalog, &mut atlas);
        write_png(&out_dir.join("native_ui_update_dot.png"), 1280, 960, &rgba);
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

    /// Renders the LCD skin's whole XT panel at 2x, with the knobs at a spread of values, to
    /// `$NATIVE_UI_OUT/xt_panel.png` for visual inspection.
    #[test]
    #[ignore = "writes the XT panel preview to $NATIVE_UI_OUT for visual inspection"]
    fn render_xt_panel_preview() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no XT panel preview written");
            return;
        };
        let out_dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&out_dir).expect("create preview directory");

        let hub = std::sync::Arc::new(crate::hub::Hub::new());
        let params = crate::VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new("lcd".into()),
            buffer: crate::buffer::BufferField::new(std::sync::Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            card: crate::state::CardField::new(std::sync::Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::panels::xt::XT_SIZE.0, crate::panels::xt::XT_SIZE.1),
            machine_state: crate::state::MachineState::new(std::sync::Arc::clone(&hub)),
            machine_state_kept: crate::state::KeptStates::new(std::sync::Arc::clone(&hub)),
        };
        let mut state = crate::editor::State::new(std::sync::Arc::clone(&hub), std::sync::Arc::new(params));
        state.knobs = [0, 18, 36, 54, 73, 91, 109, 127];
        let snap = state.hub.snapshot();

        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut atlas = Atlas::default();
        let size = Vec2::new(1560.0, 572.0);
        let (rgba, w, h) = render_view(&ctx, &mut atlas, size, 2.0, &mut |ui, _| {
            crate::panels::xt::panel(ui, &mut state, &snap);
        });
        assert_eq!((w, h), (3120, 1144));
        write_png(&out_dir.join("xt_panel.png"), w as u32, h as u32, &rgba);
    }

    /// Premultiplied RGBA (0..=255) of `tex` at normalised `(u, v)`: nearest-neighbour for glyph
    /// atlases, bilinear with clamp-to-edge for everything else.
    fn sample(tex: &Tex, u: f32, v: f32) -> [f32; 4] {
        let texel = |x: usize, y: usize| {
            let i = (y * tex.w + x) * 4;
            [f32::from(tex.px[i]), f32::from(tex.px[i + 1]), f32::from(tex.px[i + 2]), f32::from(tex.px[i + 3])]
        };
        let lerp = |a: [f32; 4], b: [f32; 4], t: f32| std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t);
        if tex.font {
            let tx = ((u * tex.w as f32).floor() as usize).min(tex.w - 1);
            let ty = ((v * tex.h as f32).floor() as usize).min(tex.h - 1);
            return texel(tx, ty);
        }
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

            for tri in mesh.indices.chunks_exact(3) {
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
}
