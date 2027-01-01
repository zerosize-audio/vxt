//! The random patch run: rolls and undos as a state machine the editor ticks once per frame.
//!
//! A run mutes the output, sends the writes that take the synth to the target, waits until the
//! engine reports the target back, and only then lets the sound return:
//!
//! `Muting` (until the output is acknowledged muted, or 50 ms) → `Sending` (all messages handed to
//! the engine; ends when none is still queued, or after `bytes × 1 ms + 5 s`) → `Settling` (ends
//! when the engine's readback matches the target, or after 2 s) → `Unmuting` (held 150 ms more).
//! The mute is requested every frame from `Muting` through `Unmuting`.

use std::time::{Duration, Instant};

use vxt_engine::synth_state::{SynthCatalog, SynthState};

use super::random::{roll, run_messages, same_on_table, same_on_undo_table, Rng};
use super::{NativeAction, NativeUiState};

/// The output is muted this long at most before the writes go out, unless it is acknowledged sooner.
const MUTE_LEAD: Duration = Duration::from_millis(50);
/// Allowance per byte of the messages for the engine to start sending them, on top of [`SEND_SLACK`].
const SEND_PER_BYTE: Duration = Duration::from_millis(1);
/// Fixed allowance for sending, so a stopped engine cannot hang a run.
const SEND_SLACK: Duration = Duration::from_secs(5);
/// The longest wait for the engine's readback to match the target.
const SETTLE_MAX: Duration = Duration::from_secs(2);
/// The mute is held this long after the patch settles.
const UNMUTE_AFTER: Duration = Duration::from_millis(150);

/// What a run does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunKind {
    Roll,
    Undo,
}

/// What the progress line shows about the run in progress.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Progress {
    pub kind: RunKind,
    /// Share of the writes the engine has started sending, `0.0..=1.0`.
    pub fraction: f32,
    /// The zone of the next write to be sent (`None` for patch-wide writes or when none is left).
    pub zone: Option<u8>,
    /// Zones whose writes have all been sent.
    pub zones_done: [bool; 16],
    /// Whether the audio thread reports the output muted.
    pub muted: bool,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Muting { since: Instant },
    Sending { since: Instant },
    Settling { since: Instant },
    Unmuting { since: Instant },
}

/// One run in progress.
#[derive(Clone, Debug)]
struct Run {
    kind: RunKind,
    /// The state the run writes towards.
    target: SynthState,
    /// The latest engine readback that arrived during the run.
    incoming: Option<SynthState>,
    phase: Phase,
    /// The zone of each message, in send order (`None` for patch-wide messages). Empty until sending.
    writes: Vec<Option<u8>>,
    /// For each zone with writes, how many messages had been handed over once its last write was sent.
    zone_ends: [Option<u64>; 16],
    /// The bytes of all the messages, which set the send allowance.
    bytes: u32,
}

/// The run in progress and the undo snapshot the last roll left behind.
#[derive(Clone, Debug, Default)]
pub(crate) struct RandomRun {
    run: Option<Run>,
    /// The patch and the state before the last roll, for UNDO.
    undo: Option<(u16, SynthState)>,
    /// A run was dropped without its own release (abandoned): the next tick releases the mute.
    release_due: bool,
    /// A run started (or replaced one): the next tick restarts the mute's 30 s cap.
    restart_cap_due: bool,
}

impl RandomRun {
    /// Drop any run and the undo snapshot: the patch they belong to is no longer loaded. A run that
    /// was muting the output releases the mute on the next tick.
    pub(crate) fn forget(&mut self) {
        self.release_due |= self.run.take().is_some();
        self.restart_cap_due = false;
        self.undo = None;
    }
}

/// The catalog's PCM wave numbers, which the roll may choose from.
fn waves_of(catalog: Option<&SynthCatalog>) -> Vec<u16> {
    catalog.map(|c| c.waves.iter().map(|w| w.index).collect()).unwrap_or_default()
}

/// Time from `since` to `now`, zero when `now` is earlier.
fn elapsed(since: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(since)
}

impl NativeUiState {
    /// Start a roll at `random_amount` from the current state, seeded by `seed`.
    pub(crate) fn start_roll(&mut self, catalog: Option<&SynthCatalog>, seed: u64) {
        self.start_roll_at(catalog, seed, Instant::now());
    }

    /// [`NativeUiState::start_roll`] at the clock time `now`. A roll while a roll is pending replaces
    /// it; a roll while an undo runs is ignored. A roll that changes nothing does nothing. A roll
    /// before the engine's state has been read, or while a patch is loading, does nothing: it would
    /// roll from the wrong state.
    pub(crate) fn start_roll_at(&mut self, catalog: Option<&SynthCatalog>, seed: u64, now: Instant) {
        if !self.can_roll_at(now) {
            return;
        }
        self.freeze();
        let restarting = self.random.run.as_ref().map(|r| r.kind);
        if restarting == Some(RunKind::Undo) {
            return;
        }
        let waves = waves_of(catalog);
        let target = roll(&self.local, self.random_amount, &mut Rng::new(seed), &waves);
        let mut incoming = None;
        if restarting.is_none() {
            if same_on_table(&self.local, &target) {
                return;
            }
            // The snapshot is what UNDO returns to: the first roll of a run takes it.
            self.random.undo = Some((self.local.patch_num, self.local.clone()));
        } else {
            // A replacing roll keeps the newest readback: when it already shows the target, the new run
            // need not wait for another one.
            incoming = self.random.run.as_ref().and_then(|r| r.incoming.clone());
        }
        self.random.run = Some(new_run(RunKind::Roll, target, now, incoming));
        self.random.restart_cap_due = true;
    }

    /// Whether a roll may start: the engine's state has been read and no patch is still loading.
    pub(crate) fn can_roll(&self) -> bool {
        self.can_roll_at(Instant::now())
    }

    /// [`NativeUiState::can_roll`] at the clock time `now`.
    pub(crate) fn can_roll_at(&self, now: Instant) -> bool {
        self.has_state && !self.is_patch_loading_at(now)
    }

    /// Whether a selected patch is still waiting for the engine to report it, at the clock time `now`.
    pub(crate) fn is_patch_loading_at(&self, now: Instant) -> bool {
        self.awaited_patch_at(now).is_some()
    }

    /// Start UNDO: write the state from before the last roll back.
    pub(crate) fn start_undo(&mut self) {
        self.start_undo_at(Instant::now());
    }

    /// [`NativeUiState::start_undo`] at the clock time `now`. Ignored while a run is in progress or
    /// when there is nothing to undo; one level of undo.
    pub(crate) fn start_undo_at(&mut self, now: Instant) {
        if self.is_random_running() || self.is_patch_loading_at(now) {
            return;
        }
        self.freeze();
        let Some((patch, target)) = self.random.undo.clone() else {
            return;
        };
        if patch != self.local.patch_num || same_on_undo_table(&self.local, &target) {
            return;
        }
        self.random.undo = None;
        self.random.run = Some(new_run(RunKind::Undo, target, now, None));
        self.random.restart_cap_due = true;
    }

    /// Whether UNDO has a snapshot to return to, on the patch that is loaded, with no run going and no
    /// patch still loading.
    pub(crate) fn can_undo(&self) -> bool {
        !self.is_random_running()
            && !self.is_patch_loading_at(Instant::now())
            && self.random.undo.as_ref().is_some_and(|(patch, _)| *patch == self.local.patch_num)
    }

    /// Whether a roll or an undo is in progress.
    pub(crate) fn is_random_running(&self) -> bool {
        self.random.run.is_some()
    }

    /// What the progress line shows; `None` when no run is in progress.
    #[allow(clippy::cast_precision_loss, reason = "message counts are far below f32's exact range")]
    pub(crate) fn progress(&self) -> Option<Progress> {
        let run = self.random.run.as_ref()?;
        let mut p = Progress { kind: run.kind, fraction: 0.0, zone: None, zones_done: [false; 16], muted: self.audio_muted };
        let total = u64::try_from(run.writes.len()).unwrap_or(u64::MAX);
        let sent = match run.phase {
            Phase::Muting { .. } => return Some(p),
            Phase::Sending { .. } => total.saturating_sub(self.sysex_queued).min(total),
            Phase::Settling { .. } | Phase::Unmuting { .. } => total,
        };
        p.fraction = if total == 0 { 1.0 } else { sent as f32 / total as f32 };
        p.zone = usize::try_from(sent).ok().and_then(|i| run.writes.get(i)).copied().flatten();
        for (done, end) in p.zones_done.iter_mut().zip(run.zone_ends) {
            *done = end.is_some_and(|e| sent >= e);
        }
        Some(p)
    }

    /// Advance the run by one frame at `now`, pushing the messages and the mute requests it needs.
    /// Called once per frame from `draw`, before the page is drawn.
    pub(crate) fn tick(&mut self, actions: &mut Vec<NativeAction>, now: Instant) {
        if std::mem::take(&mut self.random.release_due) {
            actions.push(NativeAction::ReleaseMute);
        }
        if std::mem::take(&mut self.random.restart_cap_due) {
            actions.push(NativeAction::RestartMuteCap);
        }
        let Some(mut run) = self.random.run.take() else {
            return;
        };
        let phase = run.phase;
        let next = match phase {
            Phase::Muting { since } => {
                if self.audio_muted || elapsed(since, now) >= MUTE_LEAD {
                    self.send_writes(&mut run, actions, now)
                } else {
                    phase
                }
            }
            Phase::Sending { since } => {
                let limit = SEND_PER_BYTE.saturating_mul(run.bytes) + SEND_SLACK;
                if self.sysex_queued == 0 || elapsed(since, now) >= limit {
                    Phase::Settling { since: now }
                } else {
                    phase
                }
            }
            Phase::Settling { since } => {
                let matched = run.incoming.as_ref().is_some_and(|s| matches_target(run.kind, s, &run.target));
                if matched || elapsed(since, now) >= SETTLE_MAX {
                    Phase::Unmuting { since: now }
                } else {
                    phase
                }
            }
            Phase::Unmuting { since } => {
                if elapsed(since, now) >= UNMUTE_AFTER {
                    // Done: the mute is released once, and the run is over. The engine's state is read
                    // again even if its generation was already seen during the run: the run's
                    // readback may differ from the target (a timeout, or a change made meanwhile).
                    self.last_sent_midi.clear();
                    self.engine_generation = 0;
                    actions.push(NativeAction::ReleaseMute);
                    return;
                }
                phase
            }
        };
        run.phase = next;
        actions.push(NativeAction::HoldMute);
        self.random.run = Some(run);
    }

    /// Write the run's target into `local` and queue the messages that take the engine there. Returns
    /// the phase that follows: sending. With nothing to write it still sends (an empty phase), so the
    /// run waits for the messages of an earlier run that may still be queued.
    fn send_writes(&mut self, run: &mut Run, actions: &mut Vec<NativeAction>, now: Instant) -> Phase {
        let writes = run_messages(self, &run.target, run.kind == RunKind::Undo);
        let mut zone_ends = [None; 16];
        let mut zones = Vec::with_capacity(writes.len());
        let bytes: usize = writes.iter().map(|w| w.bytes.len()).sum();
        run.bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        for (i, w) in writes.into_iter().enumerate() {
            let handed = u64::try_from(i).unwrap_or(u64::MAX) + 1;
            if let Some(z) = w.zone {
                zone_ends[usize::from(z)] = Some(handed);
            }
            zones.push(w.zone);
            actions.push(NativeAction::MidiRaw(w.bytes));
        }
        run.writes = zones;
        run.zone_ends = zone_ends;
        self.last_sent_midi.clear();
        Phase::Sending { since: now }
    }

    /// Hand an engine readback to the run while one is in progress (it is only kept for `Settling`).
    pub(crate) fn note_incoming(&mut self, st: SynthState) {
        if let Some(run) = self.random.run.as_mut() {
            run.incoming = Some(st);
        }
    }

    /// Step the active zone by `step` (`-1` or `1`), unless a run is in progress.
    pub(crate) fn step_zone(&mut self, step: i32) {
        let z = (i32::from(self.active_zone) + step).rem_euclid(16);
        self.select_zone(u8::try_from(z).unwrap_or(0));
    }

    /// Make zone `zone` (`0..=15`) the active one, unless a run is in progress. The stepper and the
    /// MAP overlay both select zones this way.
    pub(crate) fn select_zone(&mut self, zone: u8) {
        if self.is_random_running() {
            return;
        }
        self.active_zone = zone.min(15);
    }
}

/// A run that starts muting at `now`, with the newest engine readback it already has.
fn new_run(kind: RunKind, target: SynthState, now: Instant, incoming: Option<SynthState>) -> Run {
    Run { kind, target, incoming, phase: Phase::Muting { since: now }, writes: Vec::new(), zone_ends: [None; 16], bytes: 0 }
}

/// Whether an engine readback shows the run's target: a roll compares the rolled table, an UNDO also
/// the FX parameters it restores.
fn matches_target(kind: RunKind, readback: &SynthState, target: &SynthState) -> bool {
    match kind {
        RunKind::Roll => same_on_table(readback, target),
        RunKind::Undo => same_on_undo_table(readback, target),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use vxt_engine::synth_state::{SysexImage, dt1_biased, sysex_dt1};
    use vxt_engine::{AudioPort, Config, Engine, EngineHandle, Status};

    use super::*;
    use crate::native_ui::random::Write;

    /// A state with some switches and values to start from, so a roll changes many fields.
    fn start_state() -> SynthState {
        let mut s = SynthState::default();
        s.zones[0].osc1.sw = true;
        s.zones[0].tva_level = 100;
        s.mfx_level = 100;
        s
    }

    /// A fresh UI with `start_state` loaded and no run in progress.
    fn ui() -> NativeUiState {
        NativeUiState { has_state: true, local: start_state(), random_amount: 0.25, ..NativeUiState::default() }
    }

    fn t0() -> Instant {
        Instant::now()
    }

    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    /// The `MidiRaw` messages in `actions`.
    fn raw(actions: &[NativeAction]) -> Vec<Vec<u8>> {
        actions
            .iter()
            .filter_map(|a| match a {
                NativeAction::MidiRaw(b) => Some(b.clone()),
                _ => None,
            })
            .collect()
    }

    fn holds_mute(actions: &[NativeAction]) -> bool {
        actions.iter().any(|a| matches!(a, NativeAction::HoldMute))
    }

    /// One frame: tick at `now` and return what it pushed.
    fn frame(ui: &mut NativeUiState, now: Instant) -> Vec<NativeAction> {
        let mut actions = Vec::new();
        ui.tick(&mut actions, now);
        actions
    }

    /// Run a whole roll or undo with a well-behaved engine: muted at once, every message started
    /// at once, and the readback reporting the target. Returns the messages sent.
    fn run_to_idle(ui: &mut NativeUiState, mut now: Instant) -> (Vec<Vec<u8>>, Instant) {
        let mut sent = Vec::new();
        ui.audio_muted = true;
        for _ in 0..10_000 {
            if ui.progress().is_none() {
                return (sent, now);
            }
            let actions = frame(ui, now);
            sent.extend(raw(&actions));
            ui.sysex_queued = 0;
            let target = ui.random.run.as_ref().map(|r| r.target.clone());
            if let Some(target) = target {
                let mut engine = target;
                engine.generation = 1;
                ui.sync_from_engine(Some(engine), false);
            }
            now += Duration::from_millis(10);
        }
        panic!("the run did not end");
    }

    /// Before the engine's state is read, a roll would start from the default state and could send a
    /// partial random patch over the real one: it must do nothing, and leave no UNDO behind.
    #[test]
    fn a_roll_before_the_engine_state_is_read_does_nothing() {
        let mut ui = ui();
        ui.has_state = false;
        ui.start_roll_at(None, 7, t0());
        assert!(!ui.is_random_running(), "no run starts");
        assert!(!ui.can_undo(), "no undo snapshot is taken");
        let actions = frame(&mut ui, t0());
        assert!(raw(&actions).is_empty(), "no messages are sent: {actions:?}");
        assert!(!holds_mute(&actions), "the output is not muted: {actions:?}");
        assert!(ui.progress().is_none());
    }

    #[test]
    fn zero_amount_sends_nothing_and_does_not_mute() {
        let mut ui = ui();
        ui.random_amount = 0.0;
        let before = ui.local.clone();
        ui.start_roll_at(None, 7, t0());
        let actions = frame(&mut ui, t0());
        assert!(actions.is_empty(), "no mute request and no messages: {actions:?}");
        assert!(ui.progress().is_none());
        assert!(!ui.can_undo(), "no undo snapshot for a roll that changes nothing");
        assert_eq!(ui.local, before);
    }

    #[test]
    fn the_roll_waits_for_the_mute() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        let actions = frame(&mut ui, t);
        assert!(holds_mute(&actions), "the mute is requested from the first frame");
        assert!(raw(&actions).is_empty(), "nothing is sent before the output is muted");
        let actions = frame(&mut ui, at(t, 10));
        assert!(raw(&actions).is_empty(), "still nothing sent at 10 ms without an acknowledgement");
        ui.audio_muted = true;
        let actions = frame(&mut ui, at(t, 20));
        assert!(!raw(&actions).is_empty(), "the roll is sent once the output is acknowledged muted");
    }

    #[test]
    fn the_roll_starts_after_50_ms_without_an_acknowledgement() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        assert!(raw(&frame(&mut ui, t)).is_empty());
        assert!(raw(&frame(&mut ui, at(t, 49))).is_empty(), "not before 50 ms");
        assert!(!raw(&frame(&mut ui, at(t, 50))).is_empty(), "sent at 50 ms even though never acknowledged");
    }

    #[test]
    fn progress_counts_sent_writes_and_finished_zones() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        let sent = raw(&frame(&mut ui, t));
        assert!(sent.is_empty(), "the first frame only mutes");
        ui.audio_muted = true;
        let actions = frame(&mut ui, at(t, 10));
        let sent = raw(&actions);
        let total = sent.len() as u64;
        assert!(total > 2, "the roll writes several messages");
        let run = ui.random.run.as_ref().expect("run");
        assert!(matches!(run.phase, Phase::Sending { .. }), "sending");
        let zones = run.writes.clone();
        assert_eq!(zones.len() as u64, total);

        // Nothing has started yet.
        ui.sysex_queued = total;
        let p = ui.progress().expect("progress");
        assert_eq!(p.kind, RunKind::Roll);
        assert!(p.fraction.abs() < f32::EPSILON, "nothing started yet");
        assert_eq!(p.zone, zones[0]);
        assert_eq!(p.zones_done, [false; 16]);

        // All but the last message have started: every zone except the last one's is finished.
        ui.sysex_queued = 1;
        let p = ui.progress().expect("progress");
        let sent_now = total - 1;
        assert!((p.fraction - sent_now as f32 / total as f32).abs() < 1e-6);
        assert_eq!(p.zone, zones[total as usize - 1], "the zone of the next unsent write");
        let last_zone = zones[total as usize - 1];
        for z in 0..16u8 {
            let zone_has_unsent = zones[sent_now as usize..].contains(&Some(z));
            let zone_has_writes = zones.contains(&Some(z));
            assert_eq!(p.zones_done[usize::from(z)], zone_has_writes && !zone_has_unsent, "zone {z} (last {last_zone:?})");
        }
    }

    #[test]
    fn undo_restores_the_snapshot() {
        let mut ui = ui();
        let original = ui.local.clone();
        let (_, now) = run_to_idle_roll(&mut ui, 7);
        assert_ne!(ui.local, original, "the roll changed the state");
        assert!(ui.can_undo());

        ui.start_undo_at(now);
        let (_, _) = run_to_idle(&mut ui, now);
        assert!(same_on_table(&ui.local, &original), "UNDO brings back the state from before the roll");
        assert!(!ui.can_undo(), "one level of undo");
    }

    /// Start a roll with `seed`, then run it to idle. Returns the messages and the time reached.
    fn run_to_idle_roll(ui: &mut NativeUiState, seed: u64) -> (Vec<Vec<u8>>, Instant) {
        let t = t0();
        ui.start_roll_at(None, seed, t);
        run_to_idle(ui, t)
    }

    #[test]
    fn a_second_roll_while_pending_replaces_the_first() {
        // Reference: the second roll alone.
        let mut alone = ui();
        let (expected, _) = run_to_idle_roll(&mut alone, 2);

        // The first roll is started, ticked once (still muting), then replaced by the second.
        let mut ui = ui();
        let original = ui.local.clone();
        let t = t0();
        ui.start_roll_at(None, 1, t);
        frame(&mut ui, t);
        ui.start_roll_at(None, 2, at(t, 5));
        let (sent, _) = run_to_idle(&mut ui, at(t, 5));
        assert_eq!(sent, expected, "only the second roll is written");
        assert!(!sent.is_empty());

        // UNDO still goes back to the state from before the first roll.
        ui.start_undo_at(at(t, 6_000));
        run_to_idle(&mut ui, at(t, 6_000));
        assert!(same_on_table(&ui.local, &original));
    }

    #[test]
    fn a_patch_change_from_the_engine_abandons_the_roll() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        frame(&mut ui, at(t, 10));
        assert!(ui.progress().is_some());

        let mut other = start_state();
        other.patch_num = 9;
        other.patch_name = "OTHER".into();
        ui.sync_from_engine(Some(other.clone()), false);
        assert!(ui.progress().is_none(), "the run is abandoned");
        assert!(!ui.can_undo(), "the undo snapshot is dropped");
        assert_eq!(ui.local.patch_num, 9, "the engine's patch is taken");
        assert_eq!(ui.local, other, "and synced normally");
        let after = frame(&mut ui, at(t, 20));
        assert!(!holds_mute(&after), "no mute request is left");
        assert_eq!(releases(&after), 1, "the mute is released once");
    }

    #[test]
    fn patch_and_zone_changes_are_ignored_while_running() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        assert!(ui.is_random_running());

        let zone = ui.active_zone;
        ui.step_zone(1);
        assert_eq!(ui.active_zone, zone, "zone stepping is ignored");

        let mut actions = Vec::new();
        ui.select_patch(&mut actions, 5, None);
        assert!(actions.is_empty(), "no patch change is sent");
        assert_eq!(ui.local.patch_num, 0, "the patch is unchanged");
        assert!(ui.is_random_running(), "the run goes on");
    }

    #[test]
    fn hold_mute_is_emitted_until_150_ms_after_settling() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        let sent = raw(&frame(&mut ui, at(t, 10)));
        assert!(!sent.is_empty());
        // The engine has started everything and reports the target at 100 ms.
        ui.sysex_queued = 0;
        frame(&mut ui, at(t, 100));
        let target = ui.random.run.as_ref().expect("run").target.clone();
        let mut engine = target;
        engine.generation = 1;
        ui.sync_from_engine(Some(engine), false);
        // Settled at 110 ms: the mute is still requested until 150 ms after that.
        assert!(holds_mute(&frame(&mut ui, at(t, 110))), "held on the settling frame");
        assert!(holds_mute(&frame(&mut ui, at(t, 200))), "held 90 ms after settling");
        assert!(holds_mute(&frame(&mut ui, at(t, 259))), "held until 149 ms after settling");
        assert!(!holds_mute(&frame(&mut ui, at(t, 260))), "released 150 ms after settling");
        assert!(ui.progress().is_none());
    }

    fn releases(actions: &[NativeAction]) -> usize {
        actions.iter().filter(|a| matches!(a, NativeAction::ReleaseMute)).count()
    }

    /// The sound returns 150 ms after the patch settles: the mute is released once then, and nothing
    /// asks for a mute after that.
    #[test]
    fn the_mute_is_released_150_ms_after_settling() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        frame(&mut ui, at(t, 10));
        ui.sysex_queued = 0;
        frame(&mut ui, at(t, 100));
        let mut engine = ui.random.run.as_ref().expect("run").target.clone();
        engine.generation = 1;
        ui.sync_from_engine(Some(engine), false);
        // Settled at 110 ms.
        assert_eq!(releases(&frame(&mut ui, at(t, 110))), 0, "not released while held");
        assert_eq!(releases(&frame(&mut ui, at(t, 259))), 0, "not released 149 ms after settling");
        let at_release = frame(&mut ui, at(t, 260));
        assert_eq!(releases(&at_release), 1, "released once 150 ms after settling");
        assert!(!holds_mute(&at_release));
        let after = frame(&mut ui, at(t, 300));
        assert_eq!(releases(&after), 0, "no second release");
        assert!(!holds_mute(&after), "no mute requested after the release");
        assert!(ui.progress().is_none());
    }

    /// A new engine (package or card switch) during a run: the run's writes are never sent to it, the
    /// undo snapshot is gone, the mute is released once, and the next engine state is taken.
    #[test]
    fn a_reset_during_a_run_drops_it_and_its_undo() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        assert!(ui.is_random_running(), "muting");

        ui.reset();
        let after = frame(&mut ui, at(t, 60));
        assert!(raw(&after).is_empty(), "nothing is written to the new engine");
        assert_eq!(releases(&after), 1, "the mute is released once");
        assert!(!ui.is_random_running());
        assert!(!ui.can_undo(), "the undo snapshot is dropped");
        assert_eq!(releases(&frame(&mut ui, at(t, 70))), 0, "no second release");
        assert!(raw(&frame(&mut ui, at(t, 200))).is_empty(), "still nothing written later");

        ui.sync_from_engine(Some(start_state()), false);
        assert!(ui.has_state, "the new engine's state is taken at once");
    }

    #[test]
    fn a_stopped_engine_does_not_hang_the_roll() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        let sent = raw(&frame(&mut ui, at(t, 10)));
        ui.sysex_queued = sent.len() as u64; // never drains
        let bytes = u32::try_from(sent.iter().map(Vec::len).sum::<usize>()).expect("a roll is a few KB");
        let limit = Duration::from_millis(1) * bytes + Duration::from_secs(5);
        frame(&mut ui, at(t, 10) + limit.saturating_sub(Duration::from_millis(1)));
        assert!(matches!(ui.random.run.as_ref().map(|r| &r.phase), Some(Phase::Sending { .. })));
        frame(&mut ui, at(t, 10) + limit);
        assert!(matches!(ui.random.run.as_ref().map(|r| &r.phase), Some(Phase::Settling { .. })), "moves on at the send limit");
        // The readback never matches: Settling gives up after 2 s.
        frame(&mut ui, at(t, 10) + limit + Duration::from_millis(1_999));
        assert!(matches!(ui.random.run.as_ref().map(|r| &r.phase), Some(Phase::Settling { .. })));
        frame(&mut ui, at(t, 10) + limit + Duration::from_secs(2));
        assert!(matches!(ui.random.run.as_ref().map(|r| &r.phase), Some(Phase::Unmuting { .. })));
    }

    /// The number of `RestartMuteCap` actions.
    fn restarts(actions: &[NativeAction]) -> usize {
        actions.iter().filter(|a| matches!(a, NativeAction::RestartMuteCap)).count()
    }

    /// A readback that never shows the target (a timeout) leaves local on the engine's state, and UNDO
    /// stays available.
    #[test]
    fn a_run_that_times_out_ends_on_the_engine_state() {
        let mut ui = ui();
        let engine = start_state();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        assert!(!raw(&frame(&mut ui, at(t, 10))).is_empty());
        ui.sysex_queued = 0;
        // The engine keeps its own state: the readback never matches the target.
        let mut readback = engine.clone();
        readback.generation = 1;
        ui.sync_from_engine(Some(readback.clone()), false);
        assert!(ui.is_random_running());
        assert_ne!(ui.local, readback, "the run has written its target");
        let mut now = at(t, 20);
        let mut released = 0;
        for _ in 0..1_000 {
            now += Duration::from_millis(10);
            released += releases(&frame(&mut ui, now));
            if released > 0 {
                break;
            }
        }
        assert_eq!(released, 1, "the run ends after the settle timeout");
        assert!(!ui.is_random_running());
        assert_eq!(ui.engine_generation, 0, "the engine's state is read again");

        // The editor passes the engine's state, which it has seen before.
        ui.sync_from_engine(Some(readback.clone()), false);
        assert_eq!(ui.local, readback, "local is the engine's state, not the target");
        assert!(ui.can_undo(), "the undo snapshot from before the roll is kept");
    }

    /// A replacing roll with nothing to write still waits while the first roll's messages are queued:
    /// the mute holds, and the sound returns only once they are sent and the run has settled.
    #[test]
    fn a_replacing_roll_with_no_writes_waits_for_the_queue() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        frame(&mut ui, t);
        ui.audio_muted = true;
        assert!(!raw(&frame(&mut ui, at(t, 10))).is_empty());
        ui.sysex_queued = 3;
        frame(&mut ui, at(t, 20));
        assert!(matches!(ui.random.run.as_ref().map(|r| &r.phase), Some(Phase::Sending { .. })));

        ui.random_amount = 0.0;
        ui.start_roll_at(None, 9, at(t, 30));
        let actions = frame(&mut ui, at(t, 30));
        assert!(raw(&actions).is_empty(), "nothing to write");
        assert!(holds_mute(&actions));
        for ms in (40..=1_000).step_by(10) {
            let actions = frame(&mut ui, at(t, ms));
            assert!(holds_mute(&actions), "held at {ms} ms");
            assert_eq!(releases(&actions), 0, "no release at {ms} ms while messages are queued");
        }
        assert!(ui.is_random_running());

        // The queue drains and the engine reports the state it has.
        ui.sysex_queued = 0;
        let mut readback = ui.local.clone();
        readback.generation = 1;
        ui.sync_from_engine(Some(readback), false);
        frame(&mut ui, at(t, 1_010));
        frame(&mut ui, at(t, 1_020));
        assert_eq!(releases(&frame(&mut ui, at(t, 1_160))), 0, "not yet 150 ms after settling");
        assert_eq!(releases(&frame(&mut ui, at(t, 1_170))), 1, "released 150 ms after settling");
        assert!(ui.progress().is_none());
    }

    /// Each run start restarts the mute's cap: a new roll, a replacing roll and an UNDO. A frame with
    /// no new run does not.
    #[test]
    fn a_run_start_restarts_the_mute_cap() {
        let mut ui = ui();
        let t = t0();
        ui.start_roll_at(None, 7, t);
        assert_eq!(restarts(&frame(&mut ui, t)), 1, "a roll starts");
        ui.start_roll_at(None, 8, at(t, 500));
        assert_eq!(restarts(&frame(&mut ui, at(t, 500))), 1, "a replacing roll restarts it");
        assert_eq!(restarts(&frame(&mut ui, at(t, 510))), 0, "a frame with no new run does not");

        ui.audio_muted = true;
        let (_, now) = run_to_idle(&mut ui, at(t, 600));
        ui.start_undo_at(now);
        assert_eq!(restarts(&frame(&mut ui, now)), 1, "UNDO restarts it");
    }

    /// A roll or undo started while a patch loads does nothing, and RANDOM is off then. The engine's
    /// report of the selected patch ends the loading; the old patch's state is not adopted meanwhile.
    #[test]
    fn a_roll_while_the_patch_loads_does_nothing() {
        let mut same = ui();
        same.select_patch(&mut Vec::new(), 0, None);
        assert!(!same.is_patch_loading_at(t0()), "the loaded patch is not waited for");

        let mut ui = ui();
        let t = t0();
        let mut actions = Vec::new();
        ui.select_patch(&mut actions, 5, None);
        assert!(ui.is_patch_loading_at(t));
        assert!(!ui.can_roll(), "RANDOM is off");
        ui.start_roll_at(None, 7, t);
        assert!(!ui.is_random_running(), "no run starts");
        assert!(raw(&frame(&mut ui, t)).is_empty(), "no messages are sent");
        assert!(!ui.can_undo());

        let mut old = start_state();
        old.generation = 1;
        ui.sync_from_engine(Some(old), false);
        assert!(ui.is_patch_loading_at(t), "the engine still shows the old patch");
        assert_eq!(ui.local.patch_num, 5, "the selected patch stays");

        let mut loaded = start_state();
        loaded.patch_num = 5;
        loaded.generation = 2;
        ui.sync_from_engine(Some(loaded), false);
        assert!(!ui.is_patch_loading_at(t), "the selected patch has loaded");
        ui.start_roll_at(None, 7, at(t, 100));
        assert!(ui.is_random_running(), "a roll starts once it has loaded");
    }

    /// A selected patch the engine never reports stops holding RANDOM back after two seconds: a fast
    /// 1 → 2 → 1 leaves the engine unchanged, so nothing reports the selection.
    #[test]
    fn a_patch_load_that_never_completes_expires() {
        let mut ui = ui();
        let t = t0();
        ui.select_patch_at(&mut Vec::new(), 5, None, t);

        ui.start_roll_at(None, 7, at(t, 1_900));
        assert!(!ui.is_random_running(), "a roll at +1.9 s does nothing");
        assert!(!ui.can_roll_at(at(t, 1_900)), "RANDOM is still off");

        assert!(!ui.is_patch_loading_at(at(t, 2_100)), "the wait has expired");
        assert!(ui.can_roll_at(at(t, 2_100)), "RANDOM is on again");
        ui.start_roll_at(None, 7, at(t, 2_100));
        assert!(ui.is_random_running(), "a roll starts at +2.1 s");
    }

    /// After the wait expires, an engine state for another patch is adopted, and not before.
    #[test]
    fn an_expired_patch_load_lets_the_engine_state_in() {
        let mut ui = ui();
        let t = t0();
        ui.select_patch_at(&mut Vec::new(), 5, None, t);
        let mut other = start_state();
        other.patch_num = 9;
        other.generation = 3;

        ui.sync_from_engine_at(Some(other.clone()), false, at(t, 1_900));
        assert_eq!(ui.local.patch_num, 5, "while loading, the engine's state is held back");

        ui.sync_from_engine_at(Some(other), false, at(t, 2_100));
        assert_eq!(ui.local.patch_num, 9, "after expiry the engine's patch is adopted");
        assert!(!ui.is_patch_loading_at(at(t, 2_100)));
    }

    /// Leaving a patch drops its undo snapshot, so A, B, A leaves no UNDO.
    #[test]
    fn a_patch_round_trip_drops_the_undo() {
        let mut ui = ui();
        run_to_idle_roll(&mut ui, 7);
        assert!(ui.can_undo());
        let mut actions = Vec::new();
        ui.select_patch(&mut actions, 1, None);
        assert!(!ui.can_undo(), "the snapshot is dropped when patch B is selected");
        let mut b = start_state();
        b.patch_num = 1;
        b.generation = 3;
        ui.sync_from_engine(Some(b), false);
        ui.select_patch(&mut actions, 0, None);
        let mut a = start_state();
        a.generation = 4;
        ui.sync_from_engine(Some(a), false);
        assert!(!ui.can_undo(), "and still not after returning to patch A");
    }

    /// UNDO writes the FX parameters of its snapshot as well as the rolled table.
    #[test]
    fn undo_writes_the_fx_parameters_of_its_snapshot() {
        let mut ui = ui();
        let mut snapshot = ui.local.clone();
        snapshot.cho_params[2] = snapshot.cho_params[2].wrapping_add(7);
        ui.random.undo = Some((ui.local.patch_num, snapshot.clone()));
        ui.audio_muted = true;
        ui.start_undo_at(t0());
        let (sent, _) = run_to_idle(&mut ui, t0());
        assert!(!sent.is_empty());
        assert_eq!(ui.local.cho_params, snapshot.cho_params, "the chorus parameter is back");
        assert!(ui.local == snapshot, "the whole state is back");
    }

    /// Plays audio at the real-time pace for `wall`, so the engine keeps running.
    fn play_paced(audio: &mut AudioPort, wall: Duration) {
        let start = Instant::now();
        let mut block = [[0.0f32; 2]; 512];
        let mut pulled = 0u64;
        while start.elapsed() < wall {
            let _ = audio.pop_frames(&mut block);
            pulled += block.len() as u64;
            let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }

    /// Sends `writes` to the engine, then plays audio until the queue drains and the readback
    /// satisfies `done`, up to 3 s after the drain. Returns the last readback and whether `done` held.
    fn send_and_settle(
        engine: &EngineHandle,
        audio: &mut AudioPort,
        writes: &[Write],
        from: &SynthState,
        done: impl Fn(&SynthState) -> bool,
    ) -> (SynthState, bool) {
        let started = Instant::now();
        let bytes: usize = writes.iter().map(|w| w.bytes.len()).sum();
        for w in writes {
            assert!(engine.send_midi_raw(w.bytes.clone()), "the engine takes the message");
        }
        let drained = loop {
            if engine.sysex_queued() == 0 {
                break started.elapsed();
            }
            assert!(started.elapsed() < Duration::from_mins(1), "the queue never drains");
            play_paced(audio, Duration::from_millis(10));
        };
        let mut last = from.clone();
        let reached = loop {
            if let Some(s) = engine.synth_state(last.generation) {
                last = s;
            }
            if done(&last) {
                break true;
            }
            if started.elapsed() > drained + Duration::from_secs(3) {
                break false;
            }
            play_paced(audio, Duration::from_millis(10));
        };
        eprintln!(
            "{} messages, {bytes} bytes, drained in {drained:.2?}, read back in {:.2?}",
            writes.len(),
            started.elapsed()
        );
        (last, reached)
    }

    /// Rolls and UNDO against the firmware: the roll must read back, and UNDO must return to the state
    /// from before the first roll. Skipped unless `VSYNTH_XT_ZIP` names the firmware archive;
    /// `VSYNTH_XT_CACHE` names its cache directory. Needs `--release`: a debug build emulates too
    /// slowly for the queue to drain within its deadline, so it skips the test.
    #[test]
    fn firmware_rolls_and_undo_read_back_as_coalesced_messages() {
        let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
            eprintln!("skipped: VSYNTH_XT_ZIP is unset");
            return;
        };
        if crate::native_ui::skip_real_time_test() {
            return;
        }
        let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| std::env::temp_dir().join("vsynth-xt-cache"), PathBuf::from);
        let mut engine = Engine::start(Config::new(zip, cache)).expect("the engine starts");
        // Without publishing on, the engine keeps no synth state to read back.
        engine.set_state_publishing(true);
        assert!(matches!(engine.wait_ready(Duration::from_mins(2)), Status::Ready { .. }), "the engine is ready");
        let mut audio = engine.take_audio().expect("the audio port");
        while !audio.is_ready() {
            std::thread::sleep(Duration::from_millis(10));
        }
        play_paced(&mut audio, Duration::from_millis(1100));
        let before = loop {
            if let Some(s) = engine.synth_state(0) {
                break s;
            }
            play_paced(&mut audio, Duration::from_millis(100));
        };
        let catalog = engine.synth_catalog();
        let waves = waves_of(catalog.as_deref());

        let mut from = before.clone();
        for (seed, amount) in [(1_u64, 1.0_f32), (2, 1.0), (3, 1.0), (4, 0.3)] {
            let target = roll(&from, amount, &mut Rng::new(seed), &waves);
            let mut ui = NativeUiState { local: from.clone(), ..NativeUiState::default() };
            let writes = run_messages(&mut ui, &target, false);
            let (readback, reached) = send_and_settle(&engine, &mut audio, &writes, &from, |s| same_on_table(s, &target));
            assert!(reached, "seed {seed} amount {amount}: the readback does not show the roll");
            assert_unwritten_image_unchanged(&from.sysex, &readback.sysex, &writes);
            from = readback;
        }

        let mut ui = NativeUiState { local: from.clone(), ..NativeUiState::default() };
        let writes = run_messages(&mut ui, &before, true);
        let (readback, reached) = send_and_settle(&engine, &mut audio, &writes, &from, |s| same_on_undo_table(s, &before));
        assert!(reached, "UNDO: the readback does not show the state from before the roll");
        assert!(same_on_undo_table(&readback, &before));
        assert_unwritten_image_unchanged(&from.sysex, &readback.sysex, &writes);
    }

    /// The image bytes that no message of `writes` covers must read back as they were: a filled gap
    /// rewrites the synth's own bytes, and nothing else may change.
    fn assert_unwritten_image_unchanged(before: &SysexImage, after: &SysexImage, writes: &[Write]) {
        let mut covered = std::collections::HashSet::new();
        for w in writes {
            let prefix = [w.bytes[6], w.bytes[7], w.bytes[8]];
            let data = &w.bytes[10..w.bytes.len() - 2];
            covered.extend((0..data.len()).map(|k| (prefix, usize::from(w.bytes[9]) + k)));
        }
        let mut changed = Vec::new();
        for p in 0..=0x6F_u8 {
            let prefix = [0x10, 0x00, p];
            let (Some(a), Some(b)) = (before.block(prefix), after.block(prefix)) else { continue };
            for (o, (x, y)) in a.iter().zip(b).enumerate() {
                if x != y && !covered.contains(&(prefix, o)) {
                    changed.push(format!("{p:02X}+{o:02X} {x:02X?}->{y:02X?}"));
                }
            }
        }
        assert!(changed.is_empty(), "bytes no message wrote changed: {changed:?}");
    }

    /// The local LFO depth is an edit the engine has not reported: the image still holds the old
    /// byte, between two changed fields. The gap the message fills must carry the local value.
    #[test]
    fn a_gap_filled_from_the_image_carries_the_local_value_of_a_field_it_does_not_change() {
        let lfo = [0x10, 0x00, 0x10, 0x09];
        let mut ui = ui();
        ui.local.zones[0].tva_lvl_lfo = 10;
        let mut block: Vec<Option<u8>> = vec![Some(0x55); 0x20];
        block[0x09] = Some(dt1_biased(lfo, -20, 64)[10]);
        ui.local.sysex = Arc::new(SysexImage::from_iter([([0x10, 0x00, 0x10], block)]));
        let mut target = ui.local.clone();
        target.zones[0].tva_level = 101;
        target.zones[0].tva_pan = 50;
        ui.random.run = Some(new_run(RunKind::Roll, target, t0(), None));
        ui.audio_muted = true;

        let sent = raw(&frame(&mut ui, t0()));

        let lfo_byte = dt1_biased(lfo, 10, 64)[10];
        assert_eq!(sent, [sysex_dt1([0x10, 0x00, 0x10, 0x07], &[101, 0x55, lfo_byte, 50])]);
    }
}
