//! The emulator's saved state, kept in the host's project file.
//!
//! The state is a delta against the cached boot snapshot (see `vxt_engine::StateRequester`). It is
//! stored as base64 text in the `machine-state` persisted field, because the host's JSON would
//! otherwise write each byte as a number.
//!
//! - Host save never waits. The field returns the newest delta the plugin already holds, encoded
//!   once when it was taken, or an empty string before the first one. It never asks the engine for
//!   anything, so a save made while the host holds its audio lock cannot stall on the engine.
//! - Refreshes are taken in the background, by one thread at utility priority: when the state is
//!   dirty (panel input, any MIDI message, or a change since the last delta), at most every
//!   [`REFRESH_EVERY`], only once panel input has been quiet for [`INPUT_QUIET`], only while no
//!   note is held, not within [`NOTE_QUIET`] of a note-on (a sequencer plays notes in patterns), and
//!   not within [`PROGRAM_QUIET`] of a program change (a sequencer changes patches while it plays).
//!   A dirty state is never older than [`MAX_STALE`] in the saved field: past that,
//!   the refresh is taken whatever else is going on. Closing the editor and deactivating the plugin
//!   take one more, if dirty, on a helper thread.
//! - Host load: the stored delta is kept and given to the engine at its next start. It is applied
//!   only if it was made for the same package and emulator version; otherwise the engine boots as
//!   it would without one, and the editor says why.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nih_plug::params::persist::PersistentField;
use nih_plug::prelude::nih_error;
use vxt_engine::{CardMode, StateTiming, usage};

use crate::hub::Hub;

/// How long a refresh may wait for the engine to pause and encode its state. Refreshes run off the
/// host's callbacks, so this bounds how long the refresher waits, not how long a save waits.
pub const REFRESH_TIMEOUT: Duration = Duration::from_millis(1500);
/// Shortest time between two refreshes that the engine is asked for.
pub const REFRESH_EVERY: Duration = Duration::from_secs(30);
/// Panel input counts as activity for this long; refreshes wait for it to settle.
pub const INPUT_QUIET: Duration = Duration::from_secs(2);
/// After a program change, refreshes wait this long.
pub const PROGRAM_QUIET: Duration = Duration::from_secs(10);
/// After any note-on (any channel), refreshes wait this long, even when no note is held.
pub const NOTE_QUIET: Duration = Duration::from_secs(5);
/// A changed state is saved within this long, whatever else is going on (notes held, input).
pub const MAX_STALE: Duration = Duration::from_mins(5);

/// The clock the saved state's times are kept on: nanoseconds from this instant, so they fit the
/// atomics the audio thread writes. Started by `Hub::new`.
static EPOCH: OnceLock<Instant> = OnceLock::new();

pub(crate) fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

/// Nanoseconds from the epoch, saturating at zero (and at `u64::MAX`).
fn ns_since_epoch(at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(epoch()).as_nanos()).unwrap_or(u64::MAX)
}

/// Wall-clock seconds, for the log.
fn wall_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}
/// How often the background refresher looks at the clock.
const REFRESHER_TICK: Duration = Duration::from_millis(500);

/// The persisted `machine-state` field: base64 text of the newest delta.
pub struct MachineState {
    hub: Arc<Hub>,
}

impl MachineState {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

impl PersistentField<'_, String> for MachineState {
    fn set(&self, text: String) {
        match decode_base64(&text) {
            Ok(delta) if delta.is_empty() => {
                // No delta, but the card was restored just before (`card` sorts before this field:
                // the host restores fields in key order, see `Hub::prefer_card`). The engine must
                // run that card, or the screen stays blank and the next save pairs the card with
                // another card's delta. Restarts only when the running card differs.
                if let Some(package) = self.hub.package() {
                    self.hub.ensure_package_and_card(&package, self.hub.card());
                }
            }
            Ok(delta) => self.hub.offer_restore(&delta),
            Err(e) => nih_error!("VXT Emulator: the saved state is not valid base64: {e}"),
        }
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits: see the module docs.
        let text = self.hub.saved_state_text();
        f(&text)
    }
}

/// The persisted `card` field: the V-Card's name (`vsynth`, `vc1` or `vc2`). Setting it tells the hub
/// which card to run, before the `machine-state` field is set (the host restores fields in key
/// order), so a restore is applied to the card it was saved with. See [`Hub::prefer_card`].
pub struct CardField {
    text: Mutex<String>,
    hub: Arc<Hub>,
}

impl CardField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { text: Mutex::new(String::new()), hub }
    }

    /// The stored name, locked for reading or writing (the editor's V-Card selector writes it).
    pub fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, String>> {
        self.text.lock()
    }
}

impl PersistentField<'_, String> for CardField {
    fn set(&self, text: String) {
        if let Some(card) = CardMode::from_name(&text) {
            self.hub.prefer_card(card);
        }
        *SavedState::lock(&self.text) = text;
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        let text = SavedState::lock(&self.text);
        f(&text)
    }
}

/// The outcome of asking the engine for a delta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// The engine is not ready (booting, or stopped); nothing was asked.
    NotReady,
    /// A new delta is the newest state; the timing of its request.
    Taken(StateTiming),
    /// The engine did not answer in time, or the delta could not be made.
    Failed,
}

/// The newest delta, the delta waiting for the next engine start, and the refresh bookkeeping.
#[derive(Default)]
pub struct SavedState {
    /// The newest delta, base64 encoded. Shared, so a save takes it without copying or encoding.
    newest: Mutex<Arc<String>>,
    pending: Mutex<Option<Vec<u8>>>,
    /// Fingerprint of the delta the running engine was started from, if any.
    applied: Mutex<Option<u64>>,
    last_input: Mutex<Option<Instant>>,
    last_refresh: Mutex<Option<Instant>>,
    /// Set by any change to the machine's state since the newest delta was taken.
    dirty: AtomicBool,
    /// When the state became dirty, in nanoseconds from the epoch (meaningful while dirty).
    dirty_since: AtomicU64,
    /// One bit per (channel, note): set while the note is held. 16 channels x 128 notes.
    held: [AtomicU64; 32],
    /// When the last program change came, as nanoseconds from the epoch plus one; zero for none.
    last_program: AtomicU64,
    /// When the last note-on came (any channel), in the same form as `last_program`.
    last_note_on: AtomicU64,
    /// Held while a refresh runs, so the refresher and a flush never ask the engine at once.
    turn: Mutex<()>,
    refresher_started: AtomicBool,
    stopping: AtomicBool,
}

impl SavedState {
    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keep `delta` as the state to save. Encoded here, before the lock is taken.
    pub fn store(&self, delta: &[u8]) {
        let text = Arc::new(encode_base64(delta));
        *Self::lock(&self.newest) = text;
    }

    /// The newest delta as base64 text (empty when there is none). Only clones a pointer.
    #[must_use]
    pub fn text(&self) -> Arc<String> {
        Arc::clone(&Self::lock(&self.newest))
    }

    /// Queue `delta` for the next engine start, and keep it as the state to save.
    pub fn set_pending(&self, delta: &[u8]) {
        self.store(delta);
        *Self::lock(&self.pending) = Some(delta.to_vec());
    }

    /// The delta to start the engine from, taken once.
    pub fn take_pending(&self) -> Option<Vec<u8>> {
        let delta = Self::lock(&self.pending).take();
        *Self::lock(&self.applied) = delta.as_deref().map(fingerprint);
        delta
    }

    /// Whether the running engine was started from `delta`.
    #[must_use]
    pub fn applied_is(&self, delta: &[u8]) -> bool {
        *Self::lock(&self.applied) == Some(fingerprint(delta))
    }

    /// Panel input happened: the state changed, and it is refreshed once the input settles.
    pub fn note_input(&self) {
        *Self::lock(&self.last_input) = Some(Instant::now());
        self.note_change();
    }

    /// The machine's state changed (a MIDI message, a panel input, a restore). Atomics only.
    pub fn note_change(&self) {
        if !self.dirty.swap(true, Ordering::Relaxed) {
            self.dirty_since.store(ns_since_epoch(Instant::now()), Ordering::Relaxed);
        }
    }

    /// What a MIDI message does to the refresh's deferral: note on and off (held notes), a
    /// program change, all notes off. Atomics only, safe on the audio thread.
    pub fn note_midi(&self, bytes: &[u8]) {
        let Some((&status, data)) = bytes.split_first() else {
            return;
        };
        let channel = usize::from(status & 0x0F);
        match (status & 0xF0, data) {
            (0x90, [note, velocity]) if *velocity > 0 => {
                self.last_note_on.store(ns_since_epoch(Instant::now()).saturating_add(1), Ordering::Relaxed);
                self.set_held(channel, *note, true);
            }
            (0x90 | 0x80, [note, _]) => self.set_held(channel, *note, false),
            // All sound off, all notes off: nothing on the channel is held any more.
            (0xB0, [120 | 123, _]) => {
                self.held[channel * 2].store(0, Ordering::Relaxed);
                self.held[channel * 2 + 1].store(0, Ordering::Relaxed);
            }
            (0xC0, _) => self.last_program.store(ns_since_epoch(Instant::now()).saturating_add(1), Ordering::Relaxed),
            _ => {}
        }
    }

    fn set_held(&self, channel: usize, note: u8, on: bool) {
        let index = channel * 128 + usize::from(note & 0x7F);
        let bit = 1u64 << (index % 64);
        let word = &self.held[index / 64];
        if on {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// Forget every held note (the editor's PANIC releases them all on the audio thread).
    pub fn clear_held(&self) {
        for word in &self.held {
            word.store(0, Ordering::Relaxed);
        }
    }

    /// How many notes are held, over all channels.
    #[must_use]
    pub fn held_notes(&self) -> u32 {
        self.held.iter().map(|w| w.load(Ordering::Relaxed).count_ones()).sum()
    }

    /// Whether the stamp (nanoseconds from the epoch plus one, zero for none) is within `window` of
    /// `now`.
    fn within(stamp: &AtomicU64, now: Instant, window: Duration) -> bool {
        let last = stamp.load(Ordering::Relaxed);
        last != 0 && Duration::from_nanos(ns_since_epoch(now).saturating_sub(last - 1)) < window
    }

    /// Whether the state changed since the newest delta was taken.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Whether the background refresher should take a delta now: the state is dirty, panel input
    /// has been quiet for [`INPUT_QUIET`], and [`REFRESH_EVERY`] has passed since the last refresh.
    #[must_use]
    pub fn refresh_due(&self, now: Instant) -> bool {
        if !self.is_dirty() {
            return false;
        }
        // The staleness guarantee overrides every deferral below.
        let dirty_for = Duration::from_nanos(ns_since_epoch(now).saturating_sub(self.dirty_since.load(Ordering::Relaxed)));
        if dirty_for >= MAX_STALE {
            return true;
        }
        let quiet = Self::lock(&self.last_input).is_none_or(|t| now.duration_since(t) >= INPUT_QUIET);
        let spaced = Self::lock(&self.last_refresh).is_none_or(|t| now.duration_since(t) >= REFRESH_EVERY);
        let recent = Self::within(&self.last_program, now, PROGRAM_QUIET) || Self::within(&self.last_note_on, now, NOTE_QUIET);
        quiet && spaced && self.held_notes() == 0 && !recent
    }

    /// Mark the state clean before a refresh starts. Input that arrives during the refresh sets it
    /// dirty again, so it is saved by the next refresh.
    fn begin_refresh(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn refreshed(&self, now: Instant) {
        *Self::lock(&self.last_refresh) = Some(now);
    }

    /// Hold the refresh turn, as a refresh in progress does (tests only).
    #[cfg(test)]
    pub(crate) fn hold_turn(&self) -> MutexGuard<'_, ()> {
        Self::lock(&self.turn)
    }

    /// Start the background refresher once; returns `false` if it already runs.
    fn claim_refresher(&self) -> bool {
        !self.refresher_started.swap(true, Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// Make the newest delta the one the next engine start restores from. Used when an idle engine
    /// is released: the state it had is not lost with it.
    pub(crate) fn keep_newest_for_restart(&self) {
        let text = self.text();
        if let Ok(delta) = decode_base64(&text)
            && !delta.is_empty()
        {
            *Self::lock(&self.pending) = Some(delta);
        }
    }
}

/// A cheap identity for a delta, to tell whether the running engine already has it.
fn fingerprint(delta: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    delta.hash(&mut h);
    h.finish()
}

impl Hub {
    /// The newest delta as base64 text, empty when there is none. Never waits for the engine, and
    /// never takes the engine's lock: the host calls this from its save path.
    #[must_use]
    pub fn saved_state_text(&self) -> Arc<String> {
        self.saved.text()
    }

    /// Ask the running engine for a fresh delta within `timeout` and keep it as the newest. Blocks
    /// for up to `timeout`, so only the refresher and the flush helper call it, never a host callback.
    pub(crate) fn take_delta(&self, timeout: Duration) -> Refresh {
        let Some(requester) = self.ready_requester() else {
            return Refresh::NotReady;
        };
        match requester.request_timed(timeout) {
            Ok((delta, timing)) => {
                self.saved.store(&delta);
                Refresh::Taken(timing)
            }
            Err(e) => {
                log::warn!("VXT Emulator: no fresh state ({e}); the last one is kept");
                Refresh::Failed
            }
        }
    }

    /// One refresh: clean the dirty flag, take a delta, and record when it was tried. A failed
    /// attempt counts as a refresh, so the engine is not asked again for [`REFRESH_EVERY`].
    #[allow(clippy::cast_precision_loss, reason = "sizes and times for a log line")]
    pub(crate) fn run_refresh(&self, now: Instant) {
        let _turn = SavedState::lock(&self.saved.turn);
        self.saved.begin_refresh();
        let before = usage::process_usage().unwrap_or_default();
        let started = Instant::now();
        let outcome = self.take_delta(REFRESH_TIMEOUT);
        let wall = started.elapsed();
        let after = usage::process_usage().unwrap_or_default();
        let faults = after.minor_faults.saturating_sub(before.minor_faults);
        let major = after.major_faults.saturating_sub(before.major_faults);
        let rss_grow = after.peak_rss_bytes.saturating_sub(before.peak_rss_bytes);
        let line = |what: &str, t: Option<StateTiming>| {
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let (encode, wait, delta, payload, delta_bytes) = t.map_or((0.0, 0.0, 0.0, 0, 0), |t| {
                (ms(t.encode), ms(t.wait), ms(t.delta), t.payload_bytes, t.delta_bytes)
            });
            crate::perf::note_line(format!(
                "t={:.3} refresh {what} wall={:.1}ms encode={encode:.1}ms wait={wait:.1}ms delta={delta:.1}ms \
                 payload={:.1}MB delta={:.1}KB minflt=+{faults} majflt=+{major} peak_rss=+{:.1}MB",
                wall_secs(),
                ms(wall),
                payload as f64 / 1e6,
                delta_bytes as f64 / 1e3,
                rss_grow as f64 / 1e6,
            ));
        };
        match outcome {
            Refresh::Taken(t) => {
                self.saved.refreshed(now);
                line("ok", Some(t));
            }
            Refresh::Failed => {
                self.saved.refreshed(now);
                self.saved.note_change();
                line("failed", None);
            }
            Refresh::NotReady => self.saved.note_change(),
        }
    }

    /// Take a delta now, on a helper thread, if the state changed since the newest one. Used when
    /// the editor closes and when the plugin is deactivated; neither waits for the refresh.
    /// Refused once the plugin is being dropped: the state would not be saved any more.
    pub fn save_soon(self: &Arc<Self>) {
        if !self.saved.is_dirty() || self.saved.is_stopping() {
            return;
        }
        let weak = Arc::downgrade(self);
        let _ = self.helpers.spawn("vxt-flush", move || {
            let _utility = vxt_engine::qos::set_utility();
            if let Some(hub) = weak.upgrade()
                && hub.saved.is_dirty()
                && !hub.saved.is_stopping()
            {
                hub.run_refresh(Instant::now());
            }
        });
    }

    /// The host gave the plugin a saved state: restore the engine from it now if it runs another
    /// state, or at its next start.
    pub fn offer_restore(&self, delta: &[u8]) {
        self.saved.set_pending(delta);
        if self.has_engine()
            && !self.saved.applied_is(delta)
            && let Some(package) = self.package()
        {
            self.set_package(&package);
        }
    }

    /// Start the background refresher (once per plugin instance). It holds the hub weakly, and the
    /// hub's stop wakes it from its tick and joins it, so it ends with the plugin.
    pub fn start_refresher(self: &Arc<Self>) {
        if self.saved.is_stopping() || !self.saved.claim_refresher() {
            return;
        }
        // Nothing has been saved yet: the first delta is taken as soon as the engine is ready.
        self.saved.note_change();
        let weak = Arc::downgrade(self);
        let signal = self.helpers.signal();
        let _ = self.helpers.spawn("vxt-state", move || {
            let _utility = vxt_engine::qos::set_utility();
            let mut ticks = 0u32;
            let mut last: Option<(vxt_engine::Stats, Instant)> = None;
            let mut last_gate = String::new();
            while signal.sleep(REFRESHER_TICK) {
                let Some(hub) = weak.upgrade() else { break };
                if hub.saved.is_stopping() {
                    break;
                }
                let now = Instant::now();
                // A parked engine (deactivated, within its grace period) is neither refreshed nor
                // logged: it does no work, and its counters would only repeat.
                let parked = hub.is_parked();
                if !parked && hub.saved.refresh_due(now) {
                    hub.run_refresh(now);
                }
                // Once per two seconds, the engine's counters for the log (JIT compiles especially).
                ticks = ticks.wrapping_add(1);
                if parked {
                    last = None;
                } else if ticks.is_multiple_of(4)
                    && let Some(stats) = hub.engine_stats()
                {
                    let at = Instant::now();
                    if let Some((prev, prev_at)) = last {
                        crate::perf::note_line(engine_line(&prev, &stats, at.duration_since(prev_at)));
                    }
                    last = Some((stats, at));
                    if let Some(gate) = hub.dsp_gate()
                        && gate != last_gate
                    {
                        crate::perf::note_line(format!("t={:.3} dsp gate: {gate}", wall_secs()));
                        last_gate = gate;
                    }
                }
            }
        });
    }

    /// Why the saved state was not used, as a line for the editor; `None` when it was used or
    /// none was given.
    #[must_use]
    pub fn restore_note(&self) -> Option<String> {
        match self.engine_restore_report()? {
            vxt_engine::RestoreReport::Fresh(reason) => {
                Some(format!("Saved state not used: {reason}. Started fresh."))
            }
            _ => None,
        }
    }
}

/// Standard base64 (RFC 4648, with padding).
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut block = [0u8; 4];
        block[1..=chunk.len()].copy_from_slice(chunk);
        let n = u32::from_be_bytes(block);
        for i in 0..4u32 {
            if i as usize <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decode standard base64. Whitespace is ignored.
///
/// # Errors
/// Fails on a character outside the alphabet, misplaced padding, or a length that is not a
/// multiple of four.
pub fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let symbols: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !symbols.len().is_multiple_of(4) {
        return Err("length is not a multiple of four".into());
    }
    let value = |c: u8| -> Result<u32, String> {
        Ok(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("character {:?} is not base64", char::from(c))),
        })
    };
    let mut out = Vec::with_capacity(symbols.len() / 4 * 3);
    for quad in symbols.chunks(4) {
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || quad[..4 - pad].contains(&b'=') {
            return Err("misplaced padding".into());
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = (n << 6) | value(c)?;
        }
        // Missing symbols count as zero bits, so the bytes sit where the encoder put them.
        n <<= 6 * u32::try_from(pad).unwrap_or(0);
        out.extend_from_slice(&n.to_be_bytes()[1..4 - pad]);
    }
    Ok(out)
}

/// The engine's counters over one logging interval, as a perf.log line. `speed` is emulated time
/// over wall time; `busy` is the worker's share of the wall time; `run_mhz` is emulated cycles
/// actually executed (not idle-skipped) per second of worker time, which falls when the worker
/// runs on a slower core or is interrupted, rather than because the patch needs more work.
#[allow(clippy::cast_precision_loss, reason = "rates for a log line")]
fn engine_line(prev: &vxt_engine::Stats, now: &vxt_engine::Stats, wall: Duration) -> String {
    let wall = wall.as_secs_f64().max(1e-6);
    let cycles = now.cycles.saturating_sub(prev.cycles) as f64;
    let skipped = now.skipped_cycles.saturating_sub(prev.skipped_cycles) as f64;
    let busy = now.worker_busy_nanos.saturating_sub(prev.worker_busy_nanos) as f64 / 1e9;
    let block = now.jit_block_steps.saturating_sub(prev.jit_block_steps);
    let fallback = now.jit_fallback_steps.saturating_sub(prev.jit_fallback_steps);
    format!(
        "t={:.3} engine speed={:.2}x busy={:.0}% run_mhz={:.0} interp={:.1}% skip={:.1}% jit_compiled=+{} total={} underrun_frames=+{} produced=+{} dsp_interp=+{} dsp_native=+{} dsp_compiles=+{} dsp_failed=+{}",
        wall_secs(),
        cycles / wall / 240e6,
        busy / wall * 100.0,
        (cycles - skipped) / busy.max(1e-6) / 1e6,
        fallback as f64 * 100.0 / (block + fallback).max(1) as f64,
        skipped * 100.0 / cycles.max(1.0),
        now.jit_compiled.saturating_sub(prev.jit_compiled),
        now.jit_compiled,
        now.underrun_frames.saturating_sub(prev.underrun_frames),
        now.produced_frames.saturating_sub(prev.produced_frames),
        now.dsp_interpreted.saturating_sub(prev.dsp_interpreted),
        now.dsp_native.saturating_sub(prev.dsp_native),
        now.dsp_compiles.saturating_sub(prev.dsp_compiles),
        now.dsp_failed.saturating_sub(prev.dsp_failed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISSING: &str = "/nonexistent/vxt-card-restore-test.package";

    /// A project saved with `card=vc1` and no delta restores onto VC-1, not the card the instance
    /// was running, and a restore with no card to switch to starts nothing.
    #[test]
    fn a_saved_card_without_a_delta_switches_the_engine_to_it() {
        let hub = Arc::new(Hub::new());
        let idle = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(String::new());
        assert_eq!(hub.generation(), idle, "no package, so nothing is started");

        hub.set_package(std::path::Path::new(MISSING));
        let started = hub.generation();
        // As `CardField::set` does for the saved `card` field, just before this one.
        hub.prefer_card(CardMode::Vc1);
        MachineState::new(Arc::clone(&hub)).set(String::new());
        assert!(hub.generation() > started, "the engine is restarted for the saved card");
        assert_eq!(hub.card(), CardMode::Vc1);
        hub.stop();
    }

    #[test]
    fn base64_round_trips_every_length() {
        for len in 0..40usize {
            let bytes: Vec<u8> = (0..len).map(|i| u8::try_from(i * 37 + 11).unwrap_or(0)).collect();
            let text = encode_base64(&bytes);
            assert_eq!(text.len() % 4, 0);
            assert_eq!(decode_base64(&text).expect("decode"), bytes, "length {len}");
        }
        assert_eq!(encode_base64(b"Man"), "TWFu");
        assert_eq!(encode_base64(b"Ma"), "TWE=");
        assert!(decode_base64("TW!u").is_err());
        assert!(decode_base64("TWFuT").is_err());
    }

    /// The host's save and load go through nih-plug's JSON helpers with the field as `T = String`.
    #[test]
    fn persist_field_round_trips_through_the_host_json() {
        use nih_plug::params::persist::{deserialize_field, serialize_field};

        let hub = Arc::new(Hub::new());
        let field = MachineState::new(Arc::clone(&hub));
        let delta: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        field.set(encode_base64(&delta));
        let json = PersistentField::map(&field, serialize_field::<String>).expect("serialize");

        let other = MachineState::new(Arc::new(Hub::new()));
        let text: String = deserialize_field(&json).expect("deserialize");
        other.set(text);
        let saved = PersistentField::map(&other, |t: &String| t.clone());
        assert_eq!(decode_base64(&saved).expect("decode"), delta);
    }

    #[test]
    fn an_empty_saved_state_restores_nothing() {
        let hub = Arc::new(Hub::new());
        let field = MachineState::new(Arc::clone(&hub));
        field.set(String::new());
        assert!(hub.saved.take_pending().is_none());
        assert_eq!(PersistentField::map(&field, |t: &String| t.clone()), "");
    }

    /// The refresh rules: dirty, quiet input for 2 s, and 30 s since the last refresh.
    #[test]
    fn refresh_waits_for_dirty_quiet_input_and_thirty_seconds() {
        let saved = SavedState::default();
        let t0 = Instant::now();
        assert!(!saved.refresh_due(t0), "a clean state is never refreshed");

        saved.note_change();
        assert!(saved.refresh_due(t0), "the first refresh happens as soon as the state is dirty");

        saved.begin_refresh();
        saved.refreshed(t0);
        assert!(!saved.refresh_due(t0 + Duration::from_mins(1)), "clean again after a refresh");

        saved.note_change();
        assert!(!saved.refresh_due(t0 + Duration::from_secs(10)), "not within 30 s of the last refresh");
        assert!(saved.refresh_due(t0 + Duration::from_secs(31)), "due after 30 s with no input");

        *SavedState::lock(&saved.last_input) = Some(t0 + Duration::from_secs(30));
        assert!(!saved.refresh_due(t0 + Duration::from_millis(31_500)), "panel input not yet quiet for 2 s");
        assert!(saved.refresh_due(t0 + Duration::from_secs(33)), "due once input has been quiet for 2 s");
    }

    /// Held notes and program changes defer a refresh; a dirty state older than `MAX_STALE` is
    /// refreshed regardless.
    #[test]
    fn held_notes_and_program_changes_defer_until_the_staleness_limit() {
        let saved = SavedState::default();
        let t0 = Instant::now();
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_change();
        assert_eq!(saved.held_notes(), 1);
        assert!(!saved.refresh_due(t0 + Duration::from_secs(40)), "a held note defers the refresh");
        saved.note_midi(&[0x81, 60, 0]);
        assert_eq!(saved.held_notes(), 1, "a note off on another channel leaves this one");
        saved.note_midi(&[0x80, 60, 0]);
        assert_eq!(saved.held_notes(), 0, "note off clears the note");
        saved.note_midi(&[0x90, 64, 0]);
        assert_eq!(saved.held_notes(), 0, "note on with velocity zero is a note off");
        saved.note_midi(&[0x92, 60, 90]);
        saved.note_midi(&[0xB2, 123, 0]);
        assert_eq!(saved.held_notes(), 0, "all notes off on the channel releases its notes");
        saved.note_midi(&[0x90, 60, 100]);
        saved.clear_held();
        assert_eq!(saved.held_notes(), 0, "panic forgets every held note");

        let t1 = Instant::now();
        saved.note_midi(&[0xC0, 5]);
        saved.note_change();
        assert!(!saved.refresh_due(t1 + Duration::from_secs(4)), "a program change defers for 10 s");
        assert!(saved.refresh_due(t1 + Duration::from_secs(11)), "due once the program has been quiet");

        let t2 = Instant::now();
        saved.note_midi(&[0x90, 62, 100]);
        saved.note_change();
        assert!(saved.refresh_due(t2 + MAX_STALE), "a dirty state is refreshed by MAX_STALE, whatever is held");
    }

    /// A note-on defers the refresh for [`NOTE_QUIET`] even with no note held; afterwards it is due.
    #[test]
    fn a_note_on_defers_the_refresh_for_five_seconds() {
        let saved = SavedState::default();
        let before = Instant::now();
        saved.note_midi(&[0x91, 60, 100]);
        saved.note_midi(&[0x81, 60, 0]);
        assert_eq!(saved.held_notes(), 0, "the note is released again");
        saved.note_change();
        assert!(!saved.refresh_due(before + Duration::from_secs(1)), "a note-on 1 s ago defers the refresh");
        assert!(saved.refresh_due(before + Duration::from_secs(6)), "due 6 s after the note-on");
    }

    #[test]
    fn a_saved_delta_is_served_as_encoded_text() {
        let saved = SavedState::default();
        assert!(saved.text().is_empty());
        saved.store(&[1, 2, 3, 4]);
        assert_eq!(*saved.text(), encode_base64(&[1, 2, 3, 4]));
    }
}
