//! The preset: the selected patch, the edit buffer and the changed user slots, kept in the
//! `preset` persisted field so that a project reopens on the patch it was saved with.
//!
//! The full capture (`machine-state`, see `state`) is taken only once nothing plays. A synth that
//! plays for a long time, or a host that never stops its transport, can change its patch and never
//! be captured, so a project saved then would reopen on the older patch. The preset closes that
//! gap with a light read of the patch memory (`vxt_engine::StateRequester::request_preset`): the
//! selected patch number, the edit buffer and the user slots, copied between two chunks of audio
//! in well under a millisecond, with no pause and no samples. It is read after each patch, edit,
//! `SysEx` or disk change, even while notes are held (controllers do not ask for a read), and every
//! full capture also writes it from its own patch part, so it is never older than the delta.
//!
//! The preset is not a substitute for the capture. It holds no engine state, no samples and no
//! disk, so it cannot restore a sound by itself; the capture still does that, once nothing plays.
//! What the preset adds is the patch the user is on.
//!
//! A read is due a second after the last change, or three seconds after the first change not yet
//! read, whichever comes first (see `SavedState::preset_due`). A busy engine is asked again after
//! `BUSY_RETRY`, a failed one after `FAILED_RETRY`. A read that changed the stored preset is read
//! again one tick later, and so on until two reads in a row agree, because a read can land while
//! the OS is halfway through writing a patch. Each read is kept under the rules of a capture (see
//! `Hub::capture_current`): the same work-copy epoch and engine, no reset or host load in progress,
//! no rebuild pending, and only on the V-Synth OS.
//!
//! A host load sets the saved text as it was given and clears the preset first (see
//! `Hub::load_machine_state`), so the text stands until a read replaces it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nice_plug::params::persist::PersistentField;
use vxt_engine::disk::DiskError;
use vxt_engine::flow::{FlowReply, FlowRequest, FlowResult};
use vxt_engine::p00::BODY_LEN;
use vxt_engine::{CardMode, LoadHold, PatchPart, PresetRead, StateError, WorkCopy};

use crate::hub::{Hub, Owner};
#[cfg(feature = "profiling")]
use crate::state::wall_secs;
use crate::state::{BUSY_RETRY, Change, FAILED_RETRY, decode_base64, encode_base64};
use crate::work_copy::LOAD_FIELDS;

/// How long a preset read may wait for the engine. The copy takes well under a millisecond, so a
/// read that waits this long is stalled. Only the refresher waits for it, never a host callback.
pub(crate) const PRESET_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a preset apply may hold the load mute while it is free to start: no rebuild pending, no
/// host load starting and a ready engine. While one of those holds it back, the count restarts (see
/// `Hub::tend_preset`). Whatever happens, the mute ends after this much free time, and an apply not
/// yet sent ends with it (cancelled), so a decision that never comes cannot mute the output for good.
pub(crate) const PRESET_MUTE_LIMIT: Duration = Duration::from_secs(10);

/// How many times a preset apply is tried in all: a read that times out, or a flow the engine swap
/// refused, is tried again on a later tick, and the last try's short failure ends the apply failed
/// (frozen, as a flow's own failure is). A busy answer is not a try: it is asked again as before.
pub(crate) const PRESET_TRIES: u8 = 3;

/// How long a preset apply may stay pending from its arming, whatever holds it back. Past it the
/// apply ends as cancelled: the mute ends, captures are allowed again, and the field keeps the
/// preset the host set, not frozen. While the plugin is parked the count restarts, so the deadline
/// runs from the unpark and a parked apply is never cancelled by it.
pub(crate) const PRESET_DEADLINE: Duration = Duration::from_mins(1);

/// How long a running `RestorePreset` flow holds the load mute, counted from its send in wall time.
/// The flow takes about 12 s of emulated time at most, so this only ends the mute for an engine that
/// stopped advancing. The apply stays pending until its answer or an engine swap ends it.
pub(crate) const PRESET_FLOW_MUTE: Duration = Duration::from_secs(30);

/// A preset apply in progress: what it has to write and where it stands.
pub(crate) struct Pending {
    /// The preset as the host gave it (its samples are not used).
    preset: WorkCopy,
    /// The work copy's epoch the apply was armed at (or re-stamped at, see
    /// `restamp_pending_preset`).
    epoch: u64,
    /// The patch inputs ([`SavedState::patch_inputs`](crate::state::SavedState::patch_inputs)) the
    /// apply was armed at: a newer one ends the apply.
    inputs: u64,
    /// The load mute the apply holds, and when its free-time count last restarted (see
    /// [`Hub::tend_preset`]).
    hold: Option<(LoadHold, Instant)>,
    /// The engine's generation the `RestorePreset` flow was sent to, once it was.
    running: Option<u64>,
    /// When the flow was sent (set with `running`), for [`PRESET_FLOW_MUTE`].
    flow_at: Option<Instant>,
    /// Tells this apply from a later one, so a result meant for one never ends another.
    serial: u64,
    /// When the apply was armed, and whether the load's `work-copy` set has run for it (see
    /// [`Hub::restamp_pending_preset`]). Until one of them, no decision is made (see `tend_preset`).
    armed_at: Instant,
    /// When the deadline's count started: the arming, or the last tick the plugin was parked (the deadline
    /// runs from the unpark, see `PRESET_DEADLINE`).
    deadline_from: Instant,
    copy_set: bool,
    /// The short failures so far (see [`PRESET_TRIES`]).
    tries: u8,
}

/// A freeze: the apply did not put the preset back, so the project's preset stays as the host set
/// it, and no read replaces it (see `Hub::keep_preset`).
#[derive(Debug)]
pub(crate) struct Freeze {
    /// The logged-changes count the apply ended at: a user change logged after it lifts the freeze.
    logged: u64,
    /// The preset part the first full capture after the freeze recorded. A later full capture that
    /// differs from it lifts the freeze (the user changed the patch by some means).
    baseline: Option<WorkCopy>,
}

/// The preset's state, kept by the hub. The text is the field's saved text; `current` is the same
/// preset decoded, once a read or a set gave one.
#[derive(Default)]
pub(crate) struct PresetState {
    /// The text the field saves; shared, so a save takes it without copying.
    text: Mutex<Arc<String>>,
    /// The preset as a copy record (no samples), or `None` when there is none or it did not decode.
    current: Mutex<Option<WorkCopy>>,
    /// Set when the last read changed the stored preset: the next read confirms it.
    confirm: AtomicBool,
    /// Set when a preset apply last ended without the preset back (see [`Freeze`]).
    frozen: Mutex<Option<Freeze>>,
    /// When the engine last answered busy, and when a read last failed.
    last_busy: Mutex<Option<Instant>>,
    last_failed: Mutex<Option<Instant>>,
    /// The apply that is still to write the machine, if any.
    pending: Mutex<Option<Pending>>,
    /// The generation a preset flow was sent to whose answer is not taken yet. Only one is in
    /// flight at a time, so an answer belongs to the apply that is running (if any).
    flight: Mutex<Option<u64>>,
    /// The serial the next apply takes (see [`Pending::serial`]).
    serial: AtomicU64,
    /// What a finished rebuild moved, as the epoch it moved at and the sample numbers it moved
    /// (saved → new). Only a non-empty move is kept.
    moved: Mutex<Option<(u64, BTreeMap<u16, u16>)>>,
    /// The engine's answer to every read, instead of a ready engine (tests only).
    #[cfg(test)]
    pub(crate) stand_in: Mutex<Option<Result<Option<PresetRead>, StateError>>>,
    /// The `RestorePreset` requests the hub sent, instead of the engine (tests only).
    #[cfg(test)]
    pub(crate) sent: Mutex<Vec<(WorkCopy, BTreeMap<u16, u16>)>>,
    /// Set to refuse the next `RestorePreset` send, as an engine swapped since the request would
    /// (tests only).
    #[cfg(test)]
    pub(crate) refuse_send: AtomicBool,
}

/// A perf.log line for a preset read that changed the stored preset. Profiling builds only.
#[cfg(feature = "profiling")]
fn note_read(wall: Duration, read: &PresetRead) {
    crate::perf::note_line(format!(
        "t={:.3} preset read wall={:.3}ms copy={:.3}ms slots={} changed=true",
        wall_secs(),
        wall.as_secs_f64() * 1e3,
        read.copy.as_secs_f64() * 1e3,
        read.part.slots.len(),
    ));
}

/// A perf.log line for a preset read that failed. Profiling builds only.
#[cfg(feature = "profiling")]
fn note_read_failed(wall: Duration, error: &StateError) {
    crate::perf::note_line(format!(
        "t={:.3} preset read wall={:.3}ms failed ({error})",
        wall_secs(),
        wall.as_secs_f64() * 1e3,
    ));
}

/// A perf.log line for an apply decision (`matched`, `sent`, `cancelled`, `failed`, `done`).
/// Profiling builds only.
#[cfg(feature = "profiling")]
fn note_apply(what: &str) {
    crate::perf::note_line(format!("t={:.3} preset apply {what}", wall_secs()));
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PresetState {
    /// The saved text (empty for no preset). Only clones a pointer.
    pub(crate) fn text(&self) -> Arc<String> {
        Arc::clone(&lock(&self.text))
    }

    /// No preset: empty text, nothing decoded, no apply pending or frozen, and nothing to confirm.
    /// Locked in the order `current`, `text`, `frozen`, `pending`, as every other user takes them.
    pub(crate) fn clear(&self) {
        let mut current = lock(&self.current);
        let mut text = lock(&self.text);
        let mut frozen = lock(&self.frozen);
        let mut pending = lock(&self.pending);
        *current = None;
        *text = Arc::default();
        *frozen = None;
        *pending = None;
        self.confirm.store(false, Ordering::Relaxed);
    }
}

/// The preset of a patch part: the selected patch, the edit buffer, its edited mark and the
/// changed user slots. Its samples are left out, and it is not pinned: a read does not look at
/// samples, and nothing is rebuilt from a preset.
pub(crate) fn preset_from_part(part: &PatchPart) -> WorkCopy {
    WorkCopy {
        current_patch: part.current_patch,
        edit_buffer: part.edit_buffer,
        edited: part.edited,
        project_saved: false,
        pinned: false,
        slots: part.slots.clone(),
        samples: Vec::new(),
    }
}

/// Whether two presets hold the same patch work: the selected patch, the whole edit buffer and
/// the changed slots. The edit buffer's first byte is its edited mark, so the mark is compared
/// with the rest of the buffer; the copy's `edited` flag is not compared on its own.
pub(crate) fn same_preset(a: &WorkCopy, b: &WorkCopy) -> bool {
    a.current_patch == b.current_patch && a.edit_buffer == b.edit_buffer && a.slots == b.slots
}

/// What writes the machine for `machine` (a preset read): `target` itself, whose slots and edit
/// buffer are the preset's own work (and are remapped by a rebuild's moves), and the boot
/// snapshot's body of each slot the machine has changed but `target` does not list (written as
/// they are: they are not the preset's). The boot bodies are sorted by slot.
pub(crate) fn preset_writes(target: &WorkCopy, machine: &PresetRead) -> (WorkCopy, Vec<(u16, [u8; BODY_LEN])>) {
    let mut boot: Vec<(u16, [u8; BODY_LEN])> = machine
        .part
        .slots
        .iter()
        .filter(|(slot, _)| !target.slots.iter().any(|(s, _)| s == slot))
        .filter_map(|(slot, _)| machine.boot_slots.iter().find(|(s, _)| s == slot).map(|(_, body)| (*slot, *body)))
        .collect();
    boot.sort_by_key(|(slot, _)| *slot);
    (target.clone(), boot)
}

/// Whether the machine (a preset read) already holds `target`: no write is needed.
pub(crate) fn machine_holds(target: &WorkCopy, machine: &PresetRead) -> bool {
    same_preset(target, &preset_from_part(&machine.part))
}

/// Whether the freeze in `frozen` lifts for a preset read or a full capture (`capture`) of `copy`,
/// with `logged` user changes logged so far. A user change logged since the freeze lifts it. A
/// full capture lifts it once its preset differs from the baseline, which the first full capture
/// after the freeze records (and which keeps the freeze). Nothing frozen: nothing to lift.
fn freeze_lifts(frozen: &mut Option<Freeze>, logged: u64, capture: bool, copy: &WorkCopy) -> bool {
    let Some(freeze) = frozen.as_mut() else { return true };
    if freeze.logged != logged {
        return true;
    }
    if !capture {
        return false;
    }
    match &freeze.baseline {
        None => {
            freeze.baseline = Some(copy.clone());
            false
        }
        Some(baseline) => !same_preset(baseline, copy),
    }
}

/// What a preset read came to (see [`Hub::keep_preset`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    /// The stored preset is now the one read, and it differs from the one stored before.
    Changed,
    /// Nothing to store: the read is the stored preset, or the engine or a freeze says no to this
    /// read for good. A later change asks again.
    Unchanged,
    /// Not kept for now (an apply, a rebuild, a host load or a newer epoch): the read's change is
    /// still due, and the read is asked again.
    Refused,
}

/// The persisted `preset` field: base64 text of the preset (empty for none). See the module docs.
pub struct PresetField {
    hub: Arc<Hub>,
}

impl PresetField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

impl PersistentField<'_, String> for PresetField {
    fn set(&self, text: String) {
        let state = &self.hub.preset;
        if text.trim().is_empty() {
            state.clear();
            return;
        }
        // Kept as the host gave it, whether or not it decodes: an unreadable preset is saved again
        // as it is, and only ignored here.
        let decoded = decode_base64(&text)
            .and_then(|bytes| WorkCopy::decode(&bytes).map_err(|e| e.to_string()));
        let mut current = lock(&state.current);
        let copy = match decoded {
            Ok(copy) => copy,
            Err(error) => {
                *current = None;
                // The host replaced the preset: an apply of the one before does not go ahead.
                self.hub.cancel_preset();
                *lock(&state.text) = Arc::new(text);
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: the saved preset is unreadable ({error}); kept");
                }
                return;
            }
        };
        // The same machine state set again, and the preset it already held: nothing to write.
        let unchanged = self.hub.work.is_same_load()
            && current.as_ref().is_some_and(|old| same_preset(old, &copy));
        // Armed under the `current` guard: a keep of a read (which takes `current` first) cannot
        // slip in between the store and the arm and overwrite the text the host just gave.
        if !unchanged {
            self.hub.arm_preset(copy.clone());
        }
        *current = Some(copy);
        *lock(&state.text) = Arc::new(text);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits: the text was encoded by the refresher, or kept as the host gave it.
        let text = self.hub.preset.text();
        f(&text)
    }
}

/// The load mute of a pending apply, on one refresher tick (`now`, with `held_back` as
/// [`Hub::apply_held_back`] says). A running flow holds the mute for at most [`PRESET_FLOW_MUTE`]
/// from its send; the apply itself stays pending until the answer or an engine swap. Otherwise the
/// mute limit counts only while the apply is free to start. Returns `true` when that limit runs out
/// on an apply not yet sent: the caller cancels it, since ending the mute with the apply still
/// pending would let the loaded state sound before the preset is written. Whoever holds the apply
/// back (`held_back`, which includes a parked plugin) restarts the count instead.
fn tick_mute(p: &mut Pending, now: Instant, held_back: bool) -> bool {
    let Some((_, at)) = p.hold.as_mut() else { return false };
    if p.running.is_some() {
        if p.flow_at.is_some_and(|sent| now.saturating_duration_since(sent) >= PRESET_FLOW_MUTE) {
            p.hold = None;
        } else {
            *at = now;
        }
        false
    } else if held_back {
        *at = now;
        false
    } else {
        now.saturating_duration_since(*at) >= PRESET_MUTE_LIMIT
    }
}

impl Hub {
    /// Whether a preset apply is still to write the machine (or wait for the decision).
    pub(crate) fn preset_pending(&self) -> bool {
        lock(&self.preset.pending).is_some()
    }

    /// Arm the apply of `copy`, the preset a host load gave, at the work copy's epoch and the
    /// current patch inputs. The load mute is held until the apply is decided (see the module
    /// docs). Replaces any older apply, whose mute drops with it.
    pub(crate) fn arm_preset(&self, copy: WorkCopy) {
        let serial = self.preset.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let armed = Instant::now();
        let pending = Pending {
            preset: copy,
            epoch: self.work.epoch(),
            inputs: self.saved.patch_inputs(),
            hold: Some((self.hold_load_mute(), Instant::now())),
            running: None,
            flow_at: None,
            serial,
            armed_at: armed,
            deadline_from: armed,
            copy_set: false,
            tries: 0,
        };
        *lock(&self.preset.pending) = Some(pending);
    }

    /// A work copy `copy` is set or restored: an apply not yet sent whose preset it equals ends,
    /// as the work is back (its mute with it).
    pub(crate) fn preset_matches_copy(&self, copy: &WorkCopy) {
        let mut pending = lock(&self.preset.pending);
        if pending.as_ref().is_some_and(|p| p.running.is_none() && same_preset(&p.preset, copy)) {
            *pending = None;
            #[cfg(feature = "profiling")]
            note_apply("matched (copy)");
        }
    }

    /// Re-stamp the pending apply at the work copy's epoch, at the end of the host's `work-copy`
    /// set. The host sets `preset` before `work-copy` (keys in order), and the copy's own set moves
    /// the epoch after the apply was armed: that move is part of the same load, not a newer one.
    /// This also says the load's copy has come, so `tend_preset` may decide.
    pub(crate) fn restamp_pending_preset(&self) {
        if let Some(p) = lock(&self.preset.pending).as_mut() {
            p.epoch = self.work.epoch();
            p.copy_set = true;
        }
    }

    /// A reload of the machine state (an empty state set again) that keeps the host's preset: its
    /// saved text and decoded copy, and the apply still pending, are put back after the reload, so
    /// the clear it makes does not take the preset the host set with it.
    pub(crate) fn load_machine_state_keeping_preset(&self, decoded: Result<Vec<u8>, String>, restart: bool) {
        let state = &self.preset;
        let current = lock(&state.current).clone();
        let text = Arc::clone(&lock(&state.text));
        let armed = lock(&state.pending).as_ref().map(|p| p.preset.clone());
        self.load_machine_state(decoded, restart);
        *lock(&state.current) = current;
        *lock(&state.text) = text;
        if let Some(copy) = armed {
            self.arm_preset(copy);
        }
    }

    /// Drop the apply and its mute without writing anything (a card or package switch).
    pub(crate) fn cancel_preset(&self) {
        if lock(&self.preset.pending).take().is_some() {
            #[cfg(feature = "profiling")]
            note_apply("cancelled");
        }
    }

    /// Keep what a rebuild moved at the current epoch, for an apply to follow: the sample numbers
    /// `Hub::finish_rebuild` gave them, saved → new. Nothing moved, nothing kept.
    pub(crate) fn note_rebuild_moves(&self, moves: BTreeMap<u16, u16>) {
        if !moves.is_empty() {
            *lock(&self.preset.moved) = Some((self.work.epoch(), moves));
        }
    }

    /// Drop the apply `serial` (if it is still the pending one), its mute with it.
    fn drop_preset_if(&self, serial: u64) {
        let mut pending = lock(&self.preset.pending);
        if pending.as_ref().is_some_and(|p| p.serial == serial) {
            *pending = None;
        }
    }

    /// End the apply `serial` (if it is still pending) with the flow's `result`: a preset that is
    /// back logs a change and unmutes; anything else keeps the project's preset as its saved text
    /// until the user changes something (`frozen`), and unmutes.
    pub(crate) fn finish_preset(&self, serial: u64, result: &FlowResult) {
        let state = &self.preset;
        let mut frozen = lock(&state.frozen);
        let mut pending = lock(&state.pending);
        if pending.as_ref().is_none_or(|p| p.serial != serial) {
            return;
        }
        *pending = None;
        let back = matches!(result, Ok(FlowReply::WorkRestored(_)));
        #[cfg(feature = "profiling")]
        note_apply(if back { "done" } else { "failed" });
        if !back {
            *frozen = Some(Freeze { logged: self.saved.logged_changes(), baseline: None });
            if cfg!(any(debug_assertions, feature = "profiling")) {
                log::warn!("VXT Emulator: the saved preset could not be put back ({result:?})");
            }
        }
        drop(pending);
        drop(frozen);
        if back {
            self.saved.note_change(Change::Other);
        }
    }

    /// Take the answer of the preset flow in flight, if it came: its apply (if it still runs) is
    /// finished with it. A lost answer (an engine replaced since the send) is a short failure of
    /// the apply instead (see `lost_answer`).
    fn collect_preset_answer(&self) {
        let Some(sent) = *lock(&self.preset.flight) else { return };
        // An engine replaced since the send answers nothing: the flow's result is lost.
        let answer = if sent == self.generation() {
            match self.take_flow(Owner::Preset) {
                Some(answer) => Some(answer),
                // Still in flight while the engine can answer; an engine that cannot is lost with it.
                None if self.engine_answers() => return,
                None => None,
            }
        } else {
            None
        };
        *lock(&self.preset.flight) = None;
        let running = lock(&self.preset.pending).as_ref().and_then(|p| p.running.map(|_| p.serial));
        let Some(serial) = running else { return };
        match answer {
            Some(answer) => self.finish_preset(serial, &answer),
            None => self.lost_answer(serial),
        }
    }

    /// The answer of the apply `serial` was lost to an engine swap. The apply's own epoch rule comes
    /// first: a clear or a newer load since it was armed cancels it, and only otherwise is the lost
    /// answer a try.
    fn lost_answer(&self, serial: u64) {
        let epoch = self.work.epoch();
        let moved = lock(&self.preset.pending).as_ref().filter(|p| p.serial == serial).map(|p| p.epoch != epoch);
        match moved {
            Some(true) => self.drop_preset_if(serial),
            Some(false) => self.short_failure(serial, DiskError::Internal),
            None => {}
        }
    }

    /// A short failure of the apply `serial` (a read that timed out or failed, a flow the engine
    /// swap refused, or a lost answer): the apply is tried again on a later tick, unless its tries
    /// ([`PRESET_TRIES`]) are used up, when it ends failed with `error` (see `finish_preset`).
    fn short_failure(&self, serial: u64, error: DiskError) {
        let spent = {
            let mut pending = lock(&self.preset.pending);
            let Some(p) = pending.as_mut().filter(|p| p.serial == serial) else { return };
            p.running = None;
            p.tries = p.tries.saturating_add(1);
            p.tries >= PRESET_TRIES
        };
        if spent {
            self.finish_preset(serial, &Err(error));
        }
    }

    /// Whether a preset apply is held back from starting: a rebuild is pending, a host load is
    /// starting, or no engine is ready to be asked. A test's stand-in answers for a ready engine.
    fn apply_held_back(&self) -> bool {
        self.rebuild_pending() || self.host_load_starting() || !self.engine_answers()
    }

    /// Whether the engine can answer a flow or a read: it is ready. A test's stand-in answers for a
    /// ready engine.
    fn engine_answers(&self) -> bool {
        #[cfg(test)]
        if lock(&self.preset.stand_in).is_some() {
            return true;
        }
        self.engine_ready()
    }

    /// Each refresher tick (`now`, and whether the plugin is `parked`): the apply, if one is
    /// pending. An apply not yet sent that is past [`PRESET_DEADLINE`] from its arming ends as
    /// cancelled; a sent one (its flow running) is not cut. Its mute ends after
    /// [`PRESET_MUTE_LIMIT`] of free time (see the constant), which does not run while parked: a parked
    /// apply is never cancelled by the limit, and an apply not yet sent that runs out of free time is
    /// cancelled with its mute. A running flow holds the mute for [`PRESET_FLOW_MUTE`] from its send,
    /// then the mute ends while the apply stays pending.
    /// Otherwise, and only when not parked: a pending apply ends when its
    /// epoch moved (a clear or a newer load) or a newer patch input came before it was sent; the
    /// flow's answer is taken; and once the rebuild is idle, no host load is starting and the
    /// engine is ready, the machine is read and the preset written (`RestorePreset`), unless the
    /// machine already holds it.
    pub(crate) fn tend_preset(&self, now: Instant, parked: bool) {
        // Read before the pending lock: these take other locks, which come first in the order.
        let held_back = self.apply_held_back();
        {
            let mut pending = lock(&self.preset.pending);
            if let Some(p) = pending.as_mut() {
                // Parked, the deadline's count restarts as the mute's does, so the deadline runs from the
                // unpark (see `PRESET_DEADLINE`). `armed_at` keeps the arming time.
                if parked {
                    p.deadline_from = now;
                }
                // A flow that runs is not cut: its answer, or an engine swap, ends the apply.
                let deadline = p.running.is_none() && now.saturating_duration_since(p.deadline_from) >= PRESET_DEADLINE;
                // The mute limit cancels an apply not yet sent (see `tick_mute`).
                let muted_out = !deadline && tick_mute(p, now, held_back || parked);
                if deadline || muted_out {
                    *pending = None;
                    #[cfg(feature = "profiling")]
                    note_apply("cancelled");
                }
            }
        }
        if parked {
            return;
        }
        self.collect_preset_answer();
        let (preset, epoch, serial) = {
            let mut pending = lock(&self.preset.pending);
            let Some(p) = pending.as_ref() else { return };
            // Nothing is decided before the host's `work-copy` set of this load has run, or
            // `LOAD_FIELDS` passed: that set moves the epoch after the apply was armed, and a
            // decision in between would drop the apply (or send a restore the copy then replaces).
            if p.running.is_none() && !p.copy_set && now.saturating_duration_since(p.armed_at) < LOAD_FIELDS {
                return;
            }
            if self.work.epoch() != p.epoch || (p.running.is_none() && self.saved.patch_inputs() != p.inputs) {
                *pending = None;
                #[cfg(feature = "profiling")]
                note_apply("cancelled");
                return;
            }
            if p.running.is_some() {
                return;
            }
            (p.preset.clone(), p.epoch, p.serial)
        };
        // Gated on a pending rebuild, not on an idle phase: a start with no copy to rebuild leaves
        // the phase active until a capture, which this apply refuses, so waiting for idle deadlocks.
        if self.rebuild_pending() || self.host_load_starting() || lock(&self.preset.flight).is_some() {
            return;
        }
        let Some(card) = self.engine_card() else { return };
        if card != CardMode::VSynth {
            self.drop_preset_if(serial);
            #[cfg(feature = "profiling")]
            note_apply("cancelled");
            return;
        }
        // The refresh turn, as a read of the preset in `read_preset`: no two requests at once.
        let asked = {
            let _turn = self.saved.hold_turn();
            self.ask_preset()
        };
        let Some((answer, generation)) = asked else { return };
        let read = match answer {
            Ok(Some(read)) => read,
            Ok(None) => {
                self.drop_preset_if(serial);
                #[cfg(feature = "profiling")]
                note_apply("cancelled");
                return;
            }
            Err(StateError::Busy) => return,
            Err(e) => {
                self.short_failure(serial, DiskError::Os(e.to_string()));
                return;
            }
        };
        let moved = lock(&self.preset.moved).as_ref().filter(|(e, _)| *e == epoch).map(|(_, m)| m.clone());
        if moved.is_none() && machine_holds(&preset, &read) {
            self.drop_preset_if(serial);
            #[cfg(feature = "profiling")]
            note_apply("matched");
            return;
        }
        let (writes, boot) = preset_writes(&preset, &read);
        let moved = moved.unwrap_or_default();
        #[cfg(test)]
        lock(&self.preset.sent).push((writes.clone(), moved.clone()));
        let request = FlowRequest::RestorePreset { copy: Box::new(writes), moved, boot };
        #[cfg(test)]
        let sent = {
            let _ = &request;
            (!self.preset.refuse_send.swap(false, Ordering::Relaxed)).then_some(generation)
        };
        #[cfg(not(test))]
        let sent = self.send_flow(Owner::Preset, Some(generation), None, request);
        match sent {
            Some(g) => {
                *lock(&self.preset.flight) = Some(g);
                if let Some(p) = lock(&self.preset.pending).as_mut().filter(|p| p.serial == serial) {
                    p.running = Some(g);
                    p.flow_at = Some(now);
                }
                #[cfg(feature = "profiling")]
                note_apply("sent");
            }
            None => self.short_failure(serial, DiskError::Internal),
        }
    }

    /// Keep `part`, read at the work copy's `epoch` from the engine of `generation`, as the
    /// preset. Nothing is kept unless the same rules as a capture hold (see
    /// [`Hub::capture_current`]), the engine runs the V-Synth OS, and no preset apply is pending.
    /// A part an apply has just written is not kept either, until another change is logged after
    /// the apply ended (`frozen`). See [`Kept`] for the answer.
    pub(crate) fn keep_preset(&self, part: &PatchPart, epoch: u64, generation: u64) -> Kept {
        self.keep_preset_from(part, epoch, generation, false)
    }

    /// Keep the preset of a full capture (see [`Hub::keep_preset`]). Besides a read's rules, the
    /// first full capture after a freeze records its part as the freeze's baseline, and a later one
    /// that differs from the baseline lifts the freeze (see [`freeze_lifts`]).
    pub(crate) fn keep_capture_preset(&self, part: &PatchPart, epoch: u64, generation: u64) -> Kept {
        self.keep_preset_from(part, epoch, generation, true)
    }

    fn keep_preset_from(&self, part: &PatchPart, epoch: u64, generation: u64, capture: bool) -> Kept {
        if self.engine_card() != Some(CardMode::VSynth) {
            return Kept::Unchanged;
        }
        if self.preset_pending() || !self.capture_current(epoch, generation) {
            return Kept::Refused;
        }
        let logged = self.saved.logged_changes();
        let copy = preset_from_part(part);
        let text = encode_base64(&copy.encode());
        let state = &self.preset;
        // Under the locks the preset is stored with, and the epoch checked again under them: a
        // clear or a host load since `epoch` keeps nothing (its clear takes the same locks).
        let mut current = lock(&state.current);
        let mut saved = lock(&state.text);
        let mut frozen = lock(&state.frozen);
        // The apply is checked again under these locks: one armed since the check above must not
        // be overwritten by a read of the machine it replaces.
        if lock(&state.pending).is_some() || self.work.epoch() != epoch {
            return Kept::Refused;
        }
        if !freeze_lifts(&mut frozen, logged, capture, &copy) {
            return Kept::Unchanged;
        }
        *frozen = None;
        let changed = current.as_ref().is_none_or(|old| !same_preset(old, &copy));
        *current = Some(copy);
        *saved = Arc::new(text);
        if changed { Kept::Changed } else { Kept::Unchanged }
    }

    /// One preset read, on the refresher and never while parked. Asked when a change is due
    /// ([`SavedState::preset_due`](crate::state::SavedState::preset_due)) or when the last read
    /// changed the preset (to confirm it on the next tick). A read is kept by
    /// [`Hub::keep_preset`]. Busy and failed answers hold the next read back for `BUSY_RETRY` and
    /// `FAILED_RETRY`, and a failed read's change stays due.
    pub(crate) fn read_preset(&self, now: Instant) {
        let state = &self.preset;
        // A busy or failed answer holds the next read back for its retry time.
        let within = |at: &Mutex<Option<Instant>>, wait: Duration| {
            lock(at).is_some_and(|at| now.saturating_duration_since(at) < wait)
        };
        if within(&state.last_busy, BUSY_RETRY) || within(&state.last_failed, FAILED_RETRY) {
            return;
        }
        let due = self.saved.preset_due(now);
        if !due && !state.confirm.load(Ordering::Relaxed) {
            return;
        }
        // A read that would be refused while an apply, a rebuild or a host load runs is not asked:
        // its change stays due, and it is read once they are over.
        if self.preset_pending() || self.rebuild_pending() || self.host_load_starting() {
            return;
        }
        // The refresh turn: a capture and a preset read never ask the engine at once.
        let _turn = self.saved.hold_turn();
        // Taken only once the read is asked, so a read held back keeps its change due.
        let taken = if due { self.saved.begin_preset_read() } else { 0 };
        let epoch = self.work.epoch();
        #[cfg(feature = "profiling")]
        let started = Instant::now();
        let Some((answer, generation)) = self.ask_preset() else {
            self.saved.preset_read_failed(taken);
            return;
        };
        #[cfg(feature = "profiling")]
        let wall = started.elapsed();
        #[cfg(feature = "profiling")]
        if let Err(error) = &answer {
            note_read_failed(wall, error);
        }
        match answer {
            Ok(Some(read)) => {
                let kept = self.keep_preset(&read.part, epoch, generation);
                #[cfg(feature = "profiling")]
                if kept == Kept::Changed {
                    note_read(wall, &read);
                }
                match kept {
                    Kept::Changed => state.confirm.store(true, Ordering::Relaxed),
                    Kept::Unchanged => state.confirm.store(false, Ordering::Relaxed),
                    // Put back, so the read is due again; confirmed by the next read.
                    Kept::Refused => {
                        state.confirm.store(true, Ordering::Relaxed);
                        self.saved.preset_read_failed(taken);
                    }
                }
            }
            // No preset to confirm (not the V-Synth OS): later ticks ask only when a change is due.
            Ok(None) => state.confirm.store(false, Ordering::Relaxed),
            Err(StateError::Busy) => {
                *lock(&state.last_busy) = Some(now);
                self.saved.preset_read_failed(taken);
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: no preset read ({e}); the last one is kept");
                }
                *lock(&state.last_failed) = Some(now);
                self.saved.preset_read_failed(taken);
            }
        }
    }

    /// The engine's answer to a preset read, with the generation of the engine asked. `None` when
    /// no engine is ready.
    fn ask_preset(&self) -> Option<(Result<Option<PresetRead>, StateError>, u64)> {
        #[cfg(test)]
        if let Some(answer) = lock(&self.preset.stand_in).clone() {
            return Some((answer, self.generation()));
        }
        let (requester, generation) = self.ready_requester()?;
        Some((requester.request_preset(PRESET_TIMEOUT), generation))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::hub::tests::MISSING;
    use crate::hub::{Owner, Start};
    use crate::state::{Change, MachineState, Refresh, SETTLE};
    use crate::work_copy::WorkCopyField;
    use vxt_engine::disk::DiskError;
    use vxt_engine::flow::{FlowReply, WorkRestore};
    use vxt_engine::PanelInput;

    fn part(current_patch: u16, edit: u8, slots: Vec<(u16, [u8; BODY_LEN])>) -> PatchPart {
        PatchPart {
            current_patch,
            edit_buffer: [edit; BODY_LEN],
            edited: true,
            project_saved: false,
            slots,
            samples: Vec::new(),
        }
    }

    fn read(part: PatchPart) -> PresetRead {
        PresetRead { part, boot_slots: Vec::new(), copy: Duration::ZERO }
    }

    /// A refresher tick once the host's load fields had time to come (see `Hub::tend_preset`).
    fn tend(hub: &Hub) {
        hub.tend_preset(Instant::now() + LOAD_FIELDS, false);
    }

    /// Wait until the engine start the hub began has released its own load mute (a start with no
    /// package fails at once and releases it), so that a test sees only the preset's mute.
    fn settle(hub: &Hub) {
        let until = Instant::now() + Duration::from_secs(10);
        while hub.loading() {
            assert!(Instant::now() < until, "the engine start did not release its mute");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A hub whose engine runs the V-Synth OS. The engine never boots (its package is missing),
    /// so reads are answered by `stand_in` and the card is what the engine was started with.
    fn vsynth_hub() -> Arc<Hub> {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::VSynth);
        settle(&hub);
        hub
    }

    fn answer(hub: &Hub, answer: Result<Option<PresetRead>, StateError>) {
        *lock(&hub.preset.stand_in) = Some(answer);
    }

    fn decoded(text: &str) -> WorkCopy {
        WorkCopy::decode(&decode_base64(text).expect("base64")).expect("a preset record")
    }

    fn stored(hub: &Hub) -> WorkCopy {
        decoded(&hub.preset.text())
    }

    /// A change while a note is held and the synth plays: the read still happens, a settle after
    /// the change, and the text is the selected patch read.
    #[test]
    fn a_change_while_notes_play_is_read_into_the_preset() {
        let hub = vsynth_hub();
        hub.saved.note_midi(&[0x90, 60, 100]);
        hub.saved.note_midi(&[0xC0, 7]);
        assert_eq!(hub.saved.held_notes(), 1, "a note is held");
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(Instant::now() + SETTLE);
        assert_eq!(stored(&hub).current_patch, 7);
    }

    /// A read that changes the preset is confirmed by a second read one tick later: the identical
    /// second read clears the confirmation and leaves the text as it is.
    #[test]
    fn a_differing_read_is_confirmed_on_the_next_tick() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due);
        assert!(hub.preset.confirm.load(Ordering::Relaxed), "a changed read is confirmed");
        let first = hub.preset.text();
        hub.read_preset(due + Duration::from_millis(500));
        assert!(!hub.preset.confirm.load(Ordering::Relaxed), "an identical read agrees");
        assert_eq!(*hub.preset.text(), *first, "the text is unchanged");
    }

    /// An engine that has no preset ends a confirmation: no further read is asked for it, until a
    /// change is due.
    #[test]
    fn a_read_without_a_preset_ends_the_confirmation() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due);
        answer(&hub, Ok(None));
        hub.read_preset(due + Duration::from_millis(500));
        assert!(!hub.preset.confirm.load(Ordering::Relaxed), "no preset, nothing to confirm");
        answer(&hub, Ok(Some(read(part(9, 4, Vec::new())))));
        hub.read_preset(due + Duration::from_secs(2));
        assert_eq!(stored(&hub).current_patch, 7, "no read is asked for while nothing is due");
    }

    /// A busy engine is not asked again before `BUSY_RETRY`; after it, the change is read.
    #[test]
    fn a_busy_engine_is_asked_again_after_busy_retry() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Patch);
        let due = Instant::now() + SETTLE;
        answer(&hub, Err(StateError::Busy));
        hub.read_preset(due);
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due + Duration::from_secs(1));
        assert!(hub.preset.text().is_empty(), "not asked again before the retry");
        hub.read_preset(due + BUSY_RETRY);
        assert_eq!(stored(&hub).current_patch, 7, "asked again after the retry");
    }

    /// A full capture also writes the preset, from the patch part it read.
    #[test]
    fn a_full_capture_also_writes_the_preset() {
        let hub = vsynth_hub();
        let patch = part(9, 3, vec![(16, [5; BODY_LEN])]);
        let epoch = hub.work.epoch();
        let generation = hub.generation();
        assert!(hub.keep_capture(&[1, 2, 3], Some(&patch), epoch, generation));
        assert_eq!(*lock(&hub.preset.current), Some(preset_from_part(&patch)));
    }

    /// A host load of a new machine state clears the preset: the saved text is empty again.
    #[test]
    fn a_new_host_state_clears_the_preset() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let text = encode_base64(&preset_from_part(&part(7, 4, Vec::new())).encode());
        PresetField::new(Arc::clone(&hub)).set(text);
        assert!(!hub.preset.text().is_empty(), "the preset is set");
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[7u8; 32]));
        assert!(hub.preset.text().is_empty(), "the new state clears it");
        assert!(lock(&hub.preset.current).is_none());
    }

    /// Text that does not decode is kept as the host gave it and ignored.
    #[test]
    fn unreadable_preset_text_is_kept_and_ignored() {
        let hub = Arc::new(Hub::new());
        let field = PresetField::new(Arc::clone(&hub));
        field.set("@@not base64".to_owned());
        assert_eq!(field.map(String::clone), "@@not base64");
        assert!(lock(&hub.preset.current).is_none());
        assert!(!hub.loading(), "an unreadable preset holds no mute");
    }

    /// The text the host gives is the text it reads back, and it decodes to the same preset.
    #[test]
    fn the_preset_field_round_trips() {
        let hub = Arc::new(Hub::new());
        let copy = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        let text = encode_base64(&copy.encode());
        let field = PresetField::new(Arc::clone(&hub));
        field.set(text.clone());
        assert_eq!(field.map(String::clone), text);
        assert_eq!(*lock(&hub.preset.current), Some(copy));
    }

    fn sent(hub: &Hub) -> Vec<(WorkCopy, BTreeMap<u16, u16>)> {
        lock(&hub.preset.sent).clone()
    }

    fn restored() -> FlowReply {
        FlowReply::WorkRestored(WorkRestore {
            patches: 0,
            samples: 0,
            remapped: 0,
            failed: Vec::new(),
            saved: false,
            save_error: None,
            restored: Vec::new(),
        })
    }

    /// The boot bodies go with the request as they are, for the slots the preset does not list;
    /// the preset's own slots stay its own.
    #[test]
    fn preset_writes_puts_boot_bodies_back_for_slots_the_preset_does_not_list() {
        let target = preset_from_part(&part(7, 4, vec![(16, [1; BODY_LEN])]));
        let machine = PresetRead {
            part: part(7, 4, vec![(16, [2; BODY_LEN]), (20, [3; BODY_LEN])]),
            boot_slots: vec![(16, [9; BODY_LEN]), (20, [8; BODY_LEN])],
            copy: Duration::ZERO,
        };
        let (writes, boot) = preset_writes(&target, &machine);
        assert_eq!(writes, target, "the preset's own slots, unchanged");
        assert_eq!(boot, vec![(20, [8; BODY_LEN])], "the boot body of the slot it does not list");
    }

    #[test]
    fn a_matching_machine_drops_the_pending_preset_and_its_mute() {
        let hub = vsynth_hub();
        let copy = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        hub.arm_preset(copy);
        assert!(hub.loading(), "muted while the decision is due");
        answer(&hub, Ok(Some(read(part(7, 4, vec![(16, [5; BODY_LEN])])))));
        tend(&hub);
        assert!(!hub.preset_pending());
        assert!(!hub.loading(), "unmuted");
        assert!(sent(&hub).is_empty(), "nothing is written");
    }

    #[test]
    fn a_differing_machine_sends_restore_preset() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        let requests = sent(&hub);
        assert_eq!(requests.len(), 1, "RestorePreset is sent");
        assert_eq!(requests[0].0.current_patch, 7);
        assert!(requests[0].1.is_empty());
        assert!(hub.preset_pending(), "pending until the flow answers");
        assert!(hub.loading(), "still muted");
        tend(&hub);
        assert_eq!(sent(&hub).len(), 1, "a running apply is not sent again");
    }

    /// The editor sends every analog channel to a new engine, the first value of each being the
    /// machine's position as the editor shows it, not a user's move: it does not end an armed apply.
    #[test]
    fn the_first_analog_value_of_a_channel_does_not_cancel_the_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        hub.panel_input(PanelInput::Analog { ch: 3, value: 512 });
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert!(hub.preset_pending(), "the apply is not cancelled by the editor's resend");
        assert_eq!(sent(&hub).len(), 1, "RestorePreset is still sent");
    }

    /// A second value of an analog channel is a move the user made: it ends the armed apply.
    #[test]
    fn a_second_analog_value_of_a_channel_cancels_the_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        hub.panel_input(PanelInput::Analog { ch: 3, value: 512 });
        hub.panel_input(PanelInput::Analog { ch: 3, value: 600 });
        tend(&hub);
        assert!(!hub.preset_pending(), "a user's panel move cancels the apply");
        assert!(!hub.loading());
        assert!(sent(&hub).is_empty());
    }

    /// The host's `work-copy` set moves the epoch after the apply was armed, in the same load: a
    /// refresher tick between the move and its restamp decides nothing, and the apply waits for
    /// the set to finish.
    #[test]
    fn the_apply_waits_for_the_load_work_copy_set() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        hub.tend_preset(Instant::now(), false);
        assert!(sent(&hub).is_empty(), "no decision before the copy's set");
        assert!(hub.preset_pending());
        hub.clear_work_copy();
        hub.tend_preset(Instant::now(), false);
        assert!(hub.preset_pending(), "a tick between the epoch move and the restamp keeps the apply");
        assert!(sent(&hub).is_empty());
        hub.restamp_pending_preset();
        tend(&hub);
        assert_eq!(sent(&hub).len(), 1, "after the restamp the decision goes ahead");
    }

    /// A project with no `work-copy` field (saved before it) never sets one: the apply decides
    /// once `LOAD_FIELDS` passed since it was armed.
    #[test]
    fn without_a_work_copy_set_the_apply_decides_after_load_fields() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        hub.tend_preset(Instant::now(), false);
        assert!(sent(&hub).is_empty(), "held until the fields had time to come");
        hub.tend_preset(Instant::now() + LOAD_FIELDS, false);
        assert_eq!(sent(&hub).len(), 1);
    }

    /// A change logged by a flow, after a failed apply, lifts the freeze: a preset loaded from
    /// SOUNDS (a disk change) is read again, not kept behind the old one.
    #[test]
    fn a_disk_change_after_a_failed_apply_lifts_the_freeze() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.arm_preset(preset_from_part(&patch));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Err(DiskError::NotVSynth));
        tend(&hub);
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Unchanged, "frozen");
        hub.saved.note_change(Change::Disk);
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Changed, "a disk change lifts the freeze");
    }

    /// A controller or any other change after a failed apply does not lift the freeze: a stream of
    /// controllers while the synth plays must not overwrite the offered preset with the machine.
    #[test]
    fn a_controller_or_other_change_after_a_failed_apply_keeps_the_freeze() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.arm_preset(preset_from_part(&patch));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Err(DiskError::NotVSynth));
        tend(&hub);
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        hub.saved.note_change(Change::Controller);
        hub.saved.note_change(Change::Other);
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Unchanged, "still frozen");
    }

    /// A read that the apply holds back is not asked, and its change stays due: once the apply is
    /// over, the read takes it.
    #[test]
    fn a_read_held_back_for_an_apply_keeps_its_change_due() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Patch);
        let due = Instant::now() + SETTLE;
        hub.arm_preset(preset_from_part(&part(9, 4, Vec::new())));
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due);
        assert!(hub.saved.preset_due(due), "the change is still due");
        assert!(hub.preset.text().is_empty(), "nothing is stored while the apply runs");
        hub.cancel_preset();
        hub.read_preset(due);
        assert_eq!(stored(&hub).current_patch, 7, "read once the apply is over");
    }

    /// The apply's read takes the refresh turn, as a preset read does: it waits while the turn is
    /// held by a refresh in progress.
    #[test]
    fn the_apply_read_waits_for_the_refresh_turn() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                let turn = hub.saved.hold_turn();
                held_tx.send(()).expect("signal");
                std::thread::sleep(Duration::from_millis(200));
                drop(turn);
            })
        };
        held_rx.recv().expect("the turn is held");
        let started = Instant::now();
        tend(&hub);
        assert!(started.elapsed() >= Duration::from_millis(150), "the read waited for the turn");
        holder.join().expect("the holder ends");
        assert_eq!(sent(&hub).len(), 1);
    }

    #[test]
    fn a_copy_equal_to_the_preset_unmutes_at_load() {
        let hub = vsynth_hub();
        let copy = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        hub.arm_preset(copy.clone());
        hub.preset_matches_copy(&copy);
        assert!(!hub.preset_pending());
        assert!(!hub.loading());
    }

    #[test]
    fn a_program_change_during_open_cancels_the_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        hub.saved.note_change(Change::Patch);
        tend(&hub);
        assert!(!hub.preset_pending());
        assert!(!hub.loading());
        assert!(sent(&hub).is_empty());
    }

    #[test]
    fn controllers_and_notes_do_not_cancel_the_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        hub.saved.note_change(Change::Controller);
        hub.saved.note_midi(&[0x90, 60, 100]);
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert!(hub.preset_pending());
        assert_eq!(sent(&hub).len(), 1, "the apply still goes ahead");
    }

    #[test]
    fn a_failed_apply_keeps_the_projects_preset_until_a_change() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.arm_preset(preset_from_part(&patch));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Err(DiskError::NotVSynth));
        tend(&hub);
        assert!(!hub.preset_pending());
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Unchanged, "no read replaces the saved text");
        hub.saved.note_change(Change::Edit);
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Changed, "a change lets reads in again");
        assert_eq!(stored(&hub).current_patch, 7);
    }

    #[test]
    fn a_finished_apply_unmutes_and_logs_a_change() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Ok(restored()));
        tend(&hub);
        assert!(!hub.preset_pending());
        assert!(!hub.loading(), "unmuted once the preset is back");
        assert_ne!(hub.saved.changes() & Change::Other.bit(), 0, "a change is logged");
    }

    /// A parked apply is not cancelled by the mute limit: its count restarts each tick while parked, so the
    /// mute holds until the plugin unparks. Then 10 s of free time with the engine answering Busy cancels it.
    #[test]
    fn a_parked_apply_is_not_cancelled_by_the_mute_limit() {
        let hub = vsynth_hub();
        answer(&hub, Err(StateError::Busy));
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        let parked_at = Instant::now() + PRESET_MUTE_LIMIT + Duration::from_secs(5);
        hub.tend_preset(parked_at, true);
        assert!(hub.preset_pending(), "still pending while parked, past the limit");
        assert!(hub.loading(), "still muted while parked");
        assert!(sent(&hub).is_empty(), "nothing is sent while parked");
        hub.tend_preset(parked_at + Duration::from_secs(9), false);
        assert!(hub.preset_pending() && hub.loading(), "muted within 10 s of free time after unparking");
        hub.tend_preset(parked_at + PRESET_MUTE_LIMIT, false);
        assert!(!hub.preset_pending(), "cancelled after 10 s of free time after unparking");
        assert!(!hub.loading(), "unmuted with the apply gone");
        assert!(sent(&hub).is_empty(), "nothing is written");
    }

    /// An apply the engine keeps answering Busy for is cancelled when the mute limit runs out: the mute
    /// ends with it, so the loaded state is not heard before a preset that is never written.
    #[test]
    fn the_mute_limit_cancels_an_apply_the_engine_keeps_answering_busy() {
        let hub = vsynth_hub();
        answer(&hub, Err(StateError::Busy));
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        hub.tend_preset(Instant::now() + Duration::from_secs(9), false);
        assert!(hub.loading(), "muted within the limit");
        assert!(hub.preset_pending(), "still pending: the engine answers Busy");
        hub.tend_preset(Instant::now() + PRESET_MUTE_LIMIT, false);
        assert!(!hub.preset_pending(), "cancelled at the limit");
        assert!(!hub.loading(), "unmuted with the apply gone");
        assert!(sent(&hub).is_empty(), "nothing is written");
    }

    /// A rebuild that holds the apply back (a pinned copy, its engine started) does not use up the
    /// mute limit: the mute stays past the limit, and once the rebuild is over the apply goes ahead.
    #[test]
    fn a_rebuild_holding_the_apply_back_does_not_use_up_the_mute_limit() {
        let hub = vsynth_hub();
        hub.work.pin(true);
        hub.force_started(hub.generation());
        assert!(hub.rebuild_pending(), "a pinned copy with its engine started is a rebuild pending");
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        hub.tend_preset(armed + PRESET_MUTE_LIMIT + Duration::from_secs(1), false);
        assert!(hub.loading(), "still muted past the limit while the rebuild holds the apply");
        assert!(sent(&hub).is_empty(), "nothing is sent while the rebuild runs");
        hub.work.pin(false);
        hub.tend_preset(armed + PRESET_MUTE_LIMIT + Duration::from_secs(2), false);
        assert_eq!(sent(&hub).len(), 1, "the apply goes ahead once the rebuild is over");
        assert!(hub.preset_pending(), "pending until the flow answers");
        assert!(hub.loading(), "still muted until then");
    }

    /// Without a ready engine the apply is held back too, so the mute limit does not run out there
    /// either.
    #[test]
    fn the_mute_limit_counts_only_while_an_engine_is_ready() {
        let hub = Arc::new(Hub::new());
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        hub.tend_preset(armed + PRESET_MUTE_LIMIT + Duration::from_secs(1), false);
        assert!(hub.loading(), "no engine is ready, so the limit does not run");
        assert!(hub.preset_pending());
    }

    /// A pending apply that a rebuild holds back for good ends at `PRESET_DEADLINE` from its arming,
    /// as cancelled: its mute ends, captures are allowed, and the field keeps the host's preset
    /// without a freeze.
    #[test]
    fn a_pending_apply_ends_at_its_deadline_as_cancelled() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.work.pin(true);
        hub.force_started(hub.generation());
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&patch).encode()));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        hub.tend_preset(armed + Duration::from_secs(59), false);
        assert!(hub.preset_pending(), "still pending a second before the deadline");
        hub.tend_preset(armed + PRESET_DEADLINE, false);
        assert!(!hub.preset_pending(), "the apply ends at its deadline");
        assert!(!hub.loading(), "unmuted");
        assert!(sent(&hub).is_empty(), "nothing is written");
        assert_eq!(stored(&hub).current_patch, 7, "the field keeps the host's preset");
        hub.work.pin(false);
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        let other = part(9, 3, Vec::new());
        assert_eq!(hub.keep_preset(&other, epoch, generation), Kept::Changed, "captures allowed, not frozen");
        assert_eq!(stored(&hub).current_patch, 9);
    }

    /// A parked apply is not cancelled by the deadline either: while parked its count restarts, so the
    /// deadline runs from the unpark.
    #[test]
    fn a_parked_apply_is_not_cancelled_by_the_deadline() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.work.pin(true);
        hub.force_started(hub.generation());
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&patch).encode()));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        let unparked = armed + PRESET_DEADLINE + Duration::from_secs(1);
        hub.tend_preset(unparked, true);
        assert!(hub.preset_pending(), "parked past the deadline: still pending");
        hub.tend_preset(unparked + Duration::from_secs(59), false);
        assert!(hub.preset_pending(), "the deadline counts from the unpark: not yet");
        hub.tend_preset(unparked + PRESET_DEADLINE, false);
        assert!(!hub.preset_pending(), "cancelled a deadline after the unpark");
        assert!(sent(&hub).is_empty(), "nothing is written");
    }

    /// A `RestorePreset` flow that runs is not cut by the deadline, nor is its mute released: past
    /// `PRESET_DEADLINE` the apply is still pending and muted, until the flow's own answer ends it.
    #[test]
    fn a_running_flow_is_not_cut_by_the_deadline() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.work.pin(true);
        hub.force_started(hub.generation());
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&patch).encode()));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        hub.tend_preset(armed + Duration::from_secs(54), false);
        assert!(hub.loading(), "held while the rebuild holds the apply back");
        hub.work.pin(false);
        hub.tend_preset(armed + Duration::from_secs(55), false);
        assert_eq!(sent(&hub).len(), 1, "the flow is sent at 55 s");
        hub.tend_preset(armed + PRESET_DEADLINE + Duration::from_secs(1), false);
        assert!(hub.preset_pending(), "a running flow is not cut by the deadline");
        assert!(hub.loading(), "still muted while the flow runs");
        hub.plant_flow_answer(Owner::Preset, Ok(restored()));
        hub.tend_preset(armed + PRESET_DEADLINE + Duration::from_secs(2), false);
        assert!(!hub.preset_pending(), "the flow's answer ends the apply");
        assert!(!hub.loading(), "unmuted");
    }

    /// A running flow releases the load mute once it has run for `PRESET_FLOW_MUTE`, but the apply
    /// stays pending until the flow's answer or an engine swap ends it.
    #[test]
    fn a_running_flow_past_its_mute_limit_releases_the_mute_but_stays_pending() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.armed_at).expect("armed");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        let sent_at = armed + LOAD_FIELDS;
        hub.tend_preset(sent_at, false);
        assert_eq!(sent(&hub).len(), 1, "the flow is sent");
        hub.tend_preset(sent_at + Duration::from_secs(29), false);
        assert!(hub.loading(), "muted while the flow runs within its limit");
        hub.tend_preset(sent_at + PRESET_FLOW_MUTE, false);
        assert!(!hub.loading(), "unmuted once the flow has run for its limit");
        assert!(hub.preset_pending(), "still pending until the flow answers");
    }

    /// An engine that is no longer ready ends a running apply as a lost answer: its try is counted,
    /// and the apply waits to be sent again rather than staying in flight.
    #[test]
    fn a_not_ready_engine_ends_a_running_apply_as_a_lost_answer() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert_eq!(sent(&hub).len(), 1, "the flow is sent");
        // A test hub's engine never boots: without the stand-in it is not ready.
        *lock(&hub.preset.stand_in) = None;
        tend(&hub);
        assert!(lock(&hub.preset.pending).as_ref().is_some_and(|p| p.running.is_none()), "no longer in flight");
        assert!(hub.preset_pending(), "pending, its try counted");
        assert!(lock(&hub.preset.frozen).is_none(), "not frozen");
    }

    /// An answer lost to an engine swap is tried again, not frozen: the apply is sent again on the
    /// same tick.
    #[test]
    fn a_lost_answer_is_retried_not_frozen() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert_eq!(sent(&hub).len(), 1, "sent");
        *lock(&hub.preset.flight) = Some(hub.generation().wrapping_add(1000));
        tend(&hub);
        assert!(lock(&hub.preset.frozen).is_none(), "not frozen");
        assert!(hub.preset_pending(), "still pending");
        assert_eq!(sent(&hub).len(), 2, "the apply is sent again");
    }

    /// A lost answer after the work copy's epoch moved (a clear) cancels the apply, as the epoch
    /// check does for any other apply, even as the last of its tries: it is not counted, and nothing
    /// is frozen.
    #[test]
    fn a_lost_answer_after_a_clear_cancels_the_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        for _ in 0..PRESET_TRIES - 1 {
            *lock(&hub.preset.flight) = Some(hub.generation().wrapping_add(1000));
            tend(&hub);
        }
        assert!(hub.preset_pending(), "the earlier lost answers are retried");
        *lock(&hub.preset.flight) = Some(hub.generation().wrapping_add(1000));
        hub.clear_work_copy();
        tend(&hub);
        assert!(!hub.preset_pending(), "cancelled by the epoch move");
        assert!(lock(&hub.preset.frozen).is_none(), "not frozen");
    }

    #[test]
    fn preset_is_not_applied_on_a_card_os() {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::Vc1);
        settle(&hub);
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert!(!hub.preset_pending());
        assert!(!hub.loading());
        assert!(sent(&hub).is_empty());
    }

    #[test]
    fn reset_drops_a_pending_preset_and_its_mute() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        assert!(hub.preset_pending());
        assert!(hub.reset_to_factory());
        assert!(!hub.preset_pending());
        settle(&hub);
        assert!(!hub.loading());
    }

    #[test]
    fn no_capture_is_kept_while_a_preset_is_pending() {
        let hub = vsynth_hub();
        let patch = part(9, 3, vec![(16, [5; BODY_LEN])]);
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        hub.arm_preset(preset_from_part(&patch));
        assert!(!hub.keep_capture(&[1, 2, 3], Some(&patch), epoch, generation));
        assert!(hub.saved.text().is_empty(), "no delta is kept");
        let asked = std::cell::Cell::new(false);
        let refresh = hub.take_delta_from(epoch, generation, || {
            asked.set(true);
            Err(StateError::Busy)
        });
        assert!(matches!(refresh, Refresh::Busy));
        assert!(!asked.get(), "the engine is not asked for a capture");
    }

    #[test]
    fn the_same_state_set_again_applies_a_different_preset_on_the_running_engine() {
        let hub = vsynth_hub();
        let first = part(7, 4, Vec::new());
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&first).encode()));
        answer(&hub, Ok(Some(read(first))));
        tend(&hub);
        assert!(!hub.preset_pending(), "the first preset matches the machine");

        hub.work.note_same_load(true);
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&part(9, 4, Vec::new())).encode()));
        assert!(hub.preset_pending(), "a different preset is applied on the running engine");
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        tend(&hub);
        let requests = sent(&hub);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0.current_patch, 9);
        assert!(hub.loading(), "muted until done");
    }

    /// The host sets the fields in key order (`machine-state`, `preset`, `work-copy`): the apply
    /// is still pending and muted after the copy, and only a copy that is the preset ends it.
    #[test]
    fn the_fields_set_in_key_order_leave_the_apply_pending() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let preset = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        let other = WorkCopy { current_patch: 9, ..preset.clone() };
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[7u8; 32]));
        settle(&hub);
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset.encode()));
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&other.encode()));
        assert!(hub.preset_pending(), "the apply waits for the decision");
        assert!(hub.loading(), "muted meanwhile");
        let armed = lock(&hub.preset.pending).as_ref().map(|p| p.epoch);
        assert_eq!(armed, Some(hub.work.epoch()), "the copy's own epoch move does not drop it");

        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&preset.encode()));
        assert!(!hub.preset_pending(), "a copy that is the preset ends the apply");
        assert!(!hub.loading());
    }

    /// The host restores its fields through the parameters, from its map in key order:
    /// `machine-state`, `preset`, then `work-copy`. The apply the preset arms is still pending after
    /// the copy set that follows it, and the preset text is the host's.
    #[test]
    fn a_host_restore_through_the_parameters_keeps_the_armed_preset_through_the_copy_set() {
        use std::collections::BTreeMap;

        use nice_plug::params::persist::serialize_field;
        use nice_plug::prelude::Params;

        use crate::hub::tests::params_on;

        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let params = params_on(&hub);
        let preset = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        let other = WorkCopy { current_patch: 9, ..preset.clone() };
        let preset_text = encode_base64(&preset.encode());
        let mut fields = BTreeMap::new();
        fields.insert(
            "machine-state".to_owned(),
            serialize_field(&encode_base64(&[7u8; 32])).expect("encode the state"),
        );
        fields.insert("preset".to_owned(), serialize_field(&preset_text).expect("encode the preset"));
        fields.insert(
            "work-copy".to_owned(),
            serialize_field(&encode_base64(&other.encode())).expect("encode the copy"),
        );
        params.deserialize_fields(&fields);

        assert!(hub.preset_pending(), "the apply is armed and survives the copy set");
        assert_eq!(*hub.preset.text(), preset_text, "the preset text is the host's");
    }

    #[test]
    fn a_card_switch_drops_a_pending_preset() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        hub.work_started(hub.generation(), CardMode::VSynth, Start::Host);
        assert!(hub.preset_pending(), "a host start keeps it");
        hub.work_started(hub.generation(), CardMode::Vc1, Start::Card);
        assert!(!hub.preset_pending());
        assert!(!hub.loading());
    }

    #[test]
    fn keep_preset_refuses_a_stale_epoch() {
        let hub = vsynth_hub();
        let patch = part(7, 4, Vec::new());
        let (stale, generation) = (hub.work.epoch(), hub.generation());
        hub.clear_work_copy();
        assert_eq!(hub.keep_preset(&patch, stale, generation), Kept::Refused);
        assert!(hub.preset.text().is_empty());
    }

    #[test]
    fn keep_preset_refuses_a_card_os() {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::Vc1);
        settle(&hub);
        let patch = part(7, 4, Vec::new());
        assert_eq!(hub.keep_preset(&patch, hub.work.epoch(), hub.generation()), Kept::Unchanged);
        assert!(hub.preset.text().is_empty());
    }

    /// An empty machine state, a non-empty preset and an empty work copy, set in key order, with
    /// the engine started for the host and no copy to rebuild: the rebuild never ends, so the apply
    /// must not wait for it (the rebuild is pending only with a pinned copy).
    #[test]
    fn a_preset_with_no_delta_or_copy_is_applied_not_stuck() {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::VSynth);
        settle(&hub);
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[]));
        let preset = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset.encode()));
        WorkCopyField::new(Arc::clone(&hub)).set(String::new());
        assert!(hub.preset_pending(), "armed");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        let requests = sent(&hub);
        assert_eq!(requests.len(), 1, "RestorePreset is sent, not held for a rebuild that never comes");
        assert_eq!(requests[0].0.current_patch, 7);
    }

    /// A `work-copy` set that differs while the empty state set again is deferred: its reload must
    /// keep the host's preset and its pending apply.
    #[test]
    fn a_repeated_empty_state_keeps_the_presets_pending_apply() {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::VSynth);
        settle(&hub);
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[]));
        let first = WorkCopy { current_patch: 2, ..preset_from_part(&part(2, 1, Vec::new())) };
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&first.encode()));
        assert!(hub.rebuild_pending(), "the first copy is pinned for a rebuild");
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[]));
        let preset = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset.encode()));
        assert!(hub.preset_pending());
        let other = WorkCopy { current_patch: 9, ..preset_from_part(&part(9, 1, Vec::new())) };
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&other.encode()));
        assert!(hub.preset_pending(), "the reload kept the apply");
        assert_eq!(lock(&hub.preset.pending).as_ref().map(|p| p.preset.current_patch), Some(7));
        assert_eq!(stored(&hub).current_patch, 7, "the preset text is the host's");
    }

    #[test]
    fn a_rebuild_move_is_sent_with_the_restore_and_skips_the_comparison() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        hub.note_rebuild_moves(BTreeMap::from([(200, 210)]));
        answer(&hub, Ok(Some(read(part(7, 4, vec![(16, [5; BODY_LEN])])))));
        tend(&hub);
        let requests = sent(&hub);
        assert_eq!(requests.len(), 1, "a machine that holds the preset is still written after a move");
        assert_eq!(requests[0].1, BTreeMap::from([(200, 210)]));
    }

    #[test]
    fn an_unreadable_preset_drops_the_older_apply() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, Vec::new())));
        PresetField::new(Arc::clone(&hub)).set("@@not base64".to_owned());
        assert!(!hub.preset_pending(), "the host replaced the preset");
        assert!(!hub.loading());
    }

    /// A read that times out during an apply is tried again on a later tick, not frozen: the apply
    /// goes ahead once the engine answers.
    #[test]
    fn a_timed_out_read_during_an_apply_is_retried_not_frozen() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Err(StateError::Failed("the engine did not pause in time".into())));
        tend(&hub);
        assert!(hub.preset_pending(), "still pending after a short failure");
        assert!(lock(&hub.preset.frozen).is_none(), "not frozen");
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        assert_eq!(sent(&hub).len(), 1, "the retry sends the apply");
    }

    /// A flow send the engine swap refused is tried again on a later tick, not frozen.
    #[test]
    fn a_refused_send_during_an_apply_is_retried_not_frozen() {
        let hub = vsynth_hub();
        hub.arm_preset(preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])])));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        hub.preset.refuse_send.store(true, Ordering::Relaxed);
        tend(&hub);
        assert!(hub.preset_pending(), "still pending after a refused send");
        assert!(lock(&hub.preset.frozen).is_none(), "not frozen");
        tend(&hub);
        assert_eq!(sent(&hub).len(), 2, "the second try is sent");
        assert!(hub.preset_pending(), "running now");
    }

    /// An apply whose tries run out ends failed: after `PRESET_TRIES` short failures in all it is
    /// frozen and unmuted, the same as a flow's own failure.
    #[test]
    fn an_apply_whose_tries_run_out_ends_failed() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        hub.arm_preset(preset_from_part(&patch));
        for attempt in 1..PRESET_TRIES {
            answer(&hub, Err(StateError::Failed("the engine did not pause in time".into())));
            tend(&hub);
            assert!(hub.preset_pending(), "try {attempt} of {PRESET_TRIES} is retried");
        }
        answer(&hub, Err(StateError::Failed("the engine did not pause in time".into())));
        tend(&hub);
        assert!(!hub.preset_pending(), "the last try ends the apply");
        assert!(!hub.loading(), "unmuted");
        let (epoch, generation) = (hub.work.epoch(), hub.generation());
        assert_eq!(hub.keep_preset(&patch, epoch, generation), Kept::Unchanged, "frozen");
    }

    /// After a freeze, the first full capture records its preset part as the baseline and keeps the
    /// freeze; a later full capture that differs from the baseline lifts it, and is kept.
    #[test]
    fn a_full_capture_differing_from_the_freeze_baseline_lifts_the_freeze() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&patch).encode()));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Err(DiskError::NotVSynth));
        tend(&hub);
        assert!(lock(&hub.preset.frozen).is_some(), "frozen");
        let machine = part(3, 1, Vec::new());
        assert!(hub.keep_capture(&[1, 2, 3], Some(&machine), hub.work.epoch(), hub.generation()));
        assert!(lock(&hub.preset.frozen).is_some(), "the first capture records the baseline and keeps the freeze");
        assert_eq!(stored(&hub).current_patch, 7, "the host's preset is still the stored one");
        let later = part(9, 2, Vec::new());
        assert!(hub.keep_capture(&[4, 5, 6], Some(&later), hub.work.epoch(), hub.generation()));
        assert!(lock(&hub.preset.frozen).is_none(), "a capture that differs from the baseline lifts the freeze");
        assert_eq!(stored(&hub).current_patch, 9, "and the preset is kept from it");
    }

    /// A full capture that matches the freeze baseline keeps the freeze.
    #[test]
    fn a_full_capture_matching_the_freeze_baseline_keeps_the_freeze() {
        let hub = vsynth_hub();
        let patch = part(7, 4, vec![(16, [5; BODY_LEN])]);
        PresetField::new(Arc::clone(&hub)).set(encode_base64(&preset_from_part(&patch).encode()));
        answer(&hub, Ok(Some(read(part(3, 1, Vec::new())))));
        tend(&hub);
        hub.plant_flow_answer(Owner::Preset, Err(DiskError::NotVSynth));
        tend(&hub);
        let machine = part(3, 1, Vec::new());
        assert!(hub.keep_capture(&[1, 2, 3], Some(&machine), hub.work.epoch(), hub.generation()));
        assert!(hub.keep_capture(&[1, 2, 4], Some(&machine), hub.work.epoch(), hub.generation()));
        assert!(lock(&hub.preset.frozen).is_some(), "the same preset keeps the freeze");
        assert_eq!(stored(&hub).current_patch, 7);
    }
}
