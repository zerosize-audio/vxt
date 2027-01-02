//! The emulator's saved state, kept in the host's project file.
//!
//! The state is a delta against the cached boot snapshot (see `vxt_engine::StateRequester`). It is
//! stored as base64 text in the `machine-state` persisted field, because the host's JSON would
//! otherwise write each byte as a number.
//!
//! - Host save never waits. The field returns the newest delta the plugin already holds, encoded
//!   once when it was taken, or an empty string before the first one. It never asks the engine for
//!   anything, so a save made while the host holds its audio lock cannot stall on the engine.
//! - Refreshes (captures) are taken in the background, by one thread at utility priority, and only
//!   for a change: the change log ([`Change`]) records what kinds of change came since the newest
//!   delta (a program change, an edit, a controller, `SysEx`, a disk operation). Playing notes is
//!   no change, so with nothing changed nothing is captured, however long the synth plays. A
//!   capture pauses the engine for 13–77 ms and must never be heard. It is due once the last change
//!   is [`SETTLE`] old and nothing is played ([`SavedState::capture_blocked_by`]: a held note, a
//!   note-on's window); a state changed while the synth is played is captured once that stops.
//!   Sound alone (a held-over tail, a patch that never goes quiet) does not hold the capture back,
//!   and neither does a playing transport. A capture then never raises the engine's pre-buffer
//!   ([`vxt_engine::StateRequester::request_work_with_boost`]): it runs only when the audio already
//!   queued covers its pause, and otherwise is answered `vxt_engine::StateError::Behind` and retried
//!   after the wait for an engine behind. External input at or over [`INPUT_FLOOR`] (about -60 dBFS,
//!   within the last [`INPUT_QUIET`] of processed audio) holds the pre-buffer back the same way, since
//!   a raised one would stamp the host's clock, notes and input late. Under a playing transport or
//!   input in use, a capture runs unboosted: the audio queued must cover one host callback's pull,
//!   the fill's margin, the capture floor and its pause, and the first pause is estimated at 30 ms
//!   (`vxt_engine::StateRequester`). So saves during playback happen only at BUFFER Normal, with
//!   host blocks up to about 1,024 frames and short pauses (around 50 ms or less); 2,048-frame blocks
//!   are refused. At Low and Lowest the queue never covers the pause. A host
//!   whose transport runs all the time (VCV Rack's VCV Host, a DAW looping while the user tweaks a
//!   patch) gets its full state saved only at those settings, and otherwise once the transport stops.
//!   The preset save still covers the patch meanwhile. A fill that underruns chronically takes no
//!   unboosted capture.
//!   Without either hold, the engine keeps the host from running dry through the pause: it first
//!   queues enough audio for the pause it expects (its floor and the pause, up to
//!   [`vxt_engine::PREBUFFER`] frames more than its fill), so a note sent in that short window is
//!   heard up to about 100 ms late, never cut; and
//!   if the audio queued still runs low, the capture gives way (`vxt_engine::StateError::Behind`)
//!   and is tried again after a short wait, longer each time in a row up to 30 s
//!   ([`BEHIND_RETRY`]); a new change starts the waits over. A capture also gives way to any MIDI
//!   or panel input that comes while it runs (`vxt_engine::StateError::Yielded`): it is tried again
//!   after [`YIELD_RETRY`], once nothing holds it back. The playing windows are measured in
//!   processed audio, not in wall time ([`SavedState::note_block`]): an offline render, however
//!   fast or slow, reads as real time does. A host that stops processing while the synth sounds
//!   keeps captures back; one that stops once the output is silent ends a note-on's window after
//!   [`NOTE_QUIET`] without a block (nobody plays through the plugin then). A held note stands as
//!   the last block left it, and so does a playing transport for the work copy's read-back
//!   ([`SavedState::playing_reason`]); a reset, a deactivation or a new engine port forgets them,
//!   so a lost note-off never holds captures back for good. Closing the editor takes one more, if
//!   changed and not playing; deactivating the plugin takes one, if changed, on a helper thread. A
//!   capture begun before the last change settled leaves it logged for the next one.
//! - No state is taken while a flow drives the OS through its Disk screens: the engine answers
//!   busy (`vxt_engine::StateError::Busy`), because a state saved there restores on a Disk screen
//!   where the OS keeps its sound off. The last delta stays the saved one, the state stays dirty,
//!   and the refresh is tried again every [`BUSY_RETRY`] until the flow has ended.
//! - Host load: the stored delta is kept and given to the engine at its next start. It is applied
//!   only if it was made for the same package and emulator version; otherwise the engine boots as
//!   it would without one, rebuilds the user's work from the work copy (see `work_copy`), and the
//!   editor says why. Until that rebuild is decided no delta is kept (`Hub::keep_capture`): the
//!   fresh boot's would restore at the next start and the work would never be rebuilt. A load
//!   empties the change log (those were the replaced machine's changes). A load of no delta is
//!   the factory state: the engine starts again from a fresh boot unless it runs one, untouched
//!   (`Hub::load_factory_state`).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
#[cfg(feature = "profiling")]
use std::time::{SystemTime, UNIX_EPOCH};

use nice_plug::params::persist::PersistentField;
use nice_plug::prelude::nice_error;
#[cfg(feature = "profiling")]
use vxt_engine::usage;
use vxt_engine::{CardMode, StateError, StateTiming};

use crate::hub::Hub;

/// How long a refresh may wait for the engine to pause and encode its state. Refreshes run off the
/// host's callbacks, so this bounds how long the refresher waits, not how long a save waits. It
/// allows for a pre-buffered capture's wait ([`vxt_engine::PREBUFFER_WAIT`]).
pub const REFRESH_TIMEOUT: Duration = Duration::from_millis(2500);
/// A change is captured once no other has come for this long. A panel drag, a run of `SysEx` or a
/// browse through patches moves it on with each step, so one capture follows the edit instead of
/// one per step; short enough that a save made a moment after the edit finds it.
pub const SETTLE: Duration = Duration::from_secs(1);
/// A preset read is due at most this long after the first change not yet read, however the changes
/// keep coming: a controller sweep or a run of `SysEx` must not hold the read back until it stops.
pub const PRESET_CAP: Duration = Duration::from_secs(3);
/// After any note-on (any channel), the synth counts as playing until this much audio has been
/// processed, even when no note is held: a player or a sequencer pauses between notes, and a
/// capture in the gap would land on the next one. Two seconds is a bar at 120 bpm.
pub const NOTE_QUIET: Duration = Duration::from_secs(2);
/// The output counts as sounding until this much audio has been processed below [`SOUND_FLOOR`]: a
/// release or an effect tail that dies away is still sound, and a capture that pauses the engine
/// would cut it.
pub const SOUND_QUIET: Duration = Duration::from_millis(300);
/// The peak of external input that counts as in use: about -60 dBFS (1e-3). Quieter input (a noise
/// floor of an interface with its gain up, from -80 to -60 dBFS) does not hold the pre-buffer back,
/// so a capture may then shift the input's alignment against the output for the length of the boost.
pub const INPUT_FLOOR: f32 = 1e-3;
/// External input counts as in use for this much processed audio after its last block at or over
/// [`INPUT_FLOOR`]: while it does, a capture may not raise the engine's pre-buffer (see
/// [`SavedState::boost_hold`]).
pub const INPUT_QUIET: Duration = Duration::from_secs(1);
/// A block sounds when its swing reaches this (either channel, before the output gain): -80 dBFS,
/// well under anything audible. The swing is the distance from the output's running DC level
/// ([`OutputLevel`]), not from zero: a silent engine still puts out a small DC offset, up to about
/// -70 dBFS on some patches, and that offset is no sound.
pub const SOUND_FLOOR: f32 = 1e-4;
/// The time constant of the running DC level the swing is measured from: long against the
/// period of any note (a 20 Hz tone moves it by under 2 %), short enough that the offset's step
/// at a patch change is under the floor again within about half a second.
pub const DC_TIME: Duration = Duration::from_millis(500);
/// After a refresh failed (the engine did not answer in time), the next is asked this long after:
/// a stalled engine is not asked again every tick.
pub const FAILED_RETRY: Duration = Duration::from_secs(30);
/// After the engine answered busy (a flow runs through the OS's Disk screens), the refresh is
/// tried again after this long.
pub const BUSY_RETRY: Duration = Duration::from_secs(2);
/// After a capture gave way to MIDI or panel input, the refresh is tried again after this long,
/// once nothing holds it back.
pub const YIELD_RETRY: Duration = Duration::from_secs(1);
/// After the engine could not get far enough ahead for a capture's pause, or a capture gave way
/// to the audio queued falling to its floor (`vxt_engine::StateError::Behind`), the refresh waits
/// this long, longer each time in a row (the last repeats), until a capture succeeds. The first
/// waits are short: one such answer under a moment's load must not leave the saved state stale
/// for long (a host saving the project then would save an old patch). A machine too busy for any
/// capture is asked every 30 s at most, each time raising the latency for at most a second and
/// saving nothing. A change to the state starts the waits over (see `SavedState::note_change`).
pub const BEHIND_RETRY: [Duration; 5] =
    [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(30)];
/// A capture that gave way is logged at most this often.
#[cfg(any(test, feature = "profiling"))]
const YIELD_LOG_EVERY: Duration = Duration::from_mins(1);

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

/// Wall-clock seconds, for perf.log. Profiling builds only.
#[cfg(feature = "profiling")]
pub(crate) fn wall_secs() -> f64 {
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
        // The host load's turn, through the whole set: the refresher settles no empty state set
        // again meanwhile (see `Hub::settle_empty_repeat`). A new load drops one waiting.
        let mut turn = self.hub.work.load_turn();
        *turn = None;
        // Whatever the load starts, it is worth a capture without the wait an engine behind set.
        self.hub.saved.forget_behind();
        let decoded = decode_base64(&text);
        // The state the running engine was started from, set again (some hosts set it twice when
        // a project opens; an undo, an A/B compare): the engine keeps running as it is, so its
        // work copy, the rebuild and the pin stay as they are, and the `work-copy` set that
        // follows is passed over.
        let same = decoded.as_ref().is_ok_and(|delta| self.hub.runs_state(delta));
        self.hub.work.note_same_load(same);
        if same {
            // Its `card-work` set changes nothing either: a card's restore keeps its pin.
            self.hub.card_work.pass_over_host_set();
            if let Ok(delta) = &decoded {
                self.hub.offer_restore(delta);
            }
            return;
        }
        // The project's `card-work` set just before takes effect, and a project without one brings
        // no card records: those of the project before are dropped, before any engine start of this
        // load decides a card's restore.
        self.hub.card_work.settle_host_load(Instant::now());
        // An empty state again while the empty load before it rebuilds its copy is the same load
        // only if the copy that follows is the same work too: the `work-copy` set decides, or the
        // refresher once none came (see `Hub::settle_empty_repeat`). Another preset's empty state,
        // with another copy or none, takes effect then.
        let repeat = decoded.as_ref().is_ok_and(Vec::is_empty) && self.hub.rebuilds_empty_load();
        if repeat {
            *turn = Some(Instant::now());
            return;
        }
        self.hub.load_machine_state(decoded, false);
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
        // A host load begins (its `machine-state` set comes next and decides): an empty state set
        // again before it is not settled in between, which would start an engine for nothing.
        *self.hub.work.load_turn() = None;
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

/// The persisted `card-file` field: the path of the PC card image file in the slot (empty for
/// none). It sorts before `machine-state`, so the host restores it first and the engine started
/// for the restore inserts the card again (see [`Hub::prefer_pc_card`]). States saved before the
/// field existed lack it and restore with an empty slot.
pub struct PcCardField {
    hub: Arc<Hub>,
}

impl PcCardField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

impl PersistentField<'_, String> for PcCardField {
    fn set(&self, text: String) {
        // As for `CardField`: a host load begins.
        *self.hub.work.load_turn() = None;
        let path = (!text.is_empty()).then(|| std::path::PathBuf::from(text));
        self.hub.prefer_pc_card(path);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits for the engine: the slot's lock is only held by quick calls.
        let text = self.hub.pc_card_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        f(&text)
    }
}

/// A kind of change to the machine since the newest delta: one bit of the change log. Only these
/// make a capture due; playing (notes, pitch bend, aftertouch, clock) changes nothing that is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Another patch was chosen: a program change, a bank select, the editor's patch list.
    Patch,
    /// The user edited something on the panel or in the editor.
    Edit,
    /// A MIDI controller other than a bank select. Conservative: the OS may store some (a CC that
    /// edits a parameter, or one it keeps as the current value).
    Controller,
    /// A `SysEx` message from the host: it can write any parameter.
    SysEx,
    /// The internal disk or the samples changed: a flow through the Disk screens, an import, a
    /// read-back.
    Disk,
    /// Anything else that has to be captured: a reset, a finished rebuild.
    Other,
}

impl Change {
    #[cfg(feature = "profiling")]
    const ALL: [Self; 6] = [Self::Patch, Self::Edit, Self::Controller, Self::SysEx, Self::Disk, Self::Other];

    pub(crate) const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// The kinds in `bits`, for the log line of a refresh. Profiling builds only.
    #[cfg(feature = "profiling")]
    fn names(bits: u8) -> String {
        let names: Vec<String> = Self::ALL.iter().filter(|c| bits & c.bit() != 0).map(|c| format!("{c:?}").to_lowercase()).collect();
        if names.is_empty() { "none".into() } else { names.join("+") }
    }
}

/// The output's running DC level, per channel, and each block's swing around it: the level the
/// refresher reads as sound ([`SavedState::note_output`]). Kept across blocks by the audio thread,
/// so a block of any size, one frame too, is measured the same way.
pub struct OutputLevel {
    dc: [f32; 2],
    /// The one-pole filter's step per frame: `1 - exp(-1 / (DC_TIME * rate))`.
    alpha: f32,
    /// Whether `dc` has a sample yet: the first one starts it, so the first block is not swing.
    primed: bool,
}

impl OutputLevel {
    /// The DC tracker for output at `sample_rate` frames a second.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, reason = "a filter step between 0 and 1")]
    pub fn new(sample_rate: f32) -> Self {
        let frames = DC_TIME.as_secs_f64() * f64::from(sample_rate.max(1.0));
        Self { dc: [0.0; 2], alpha: (1.0 - (-1.0 / frames).exp()) as f32, primed: false }
    }

    /// The block's swing: the largest distance of a sample from the running DC level, which each
    /// sample moves on. A sample that is not finite (NaN, infinity) is infinite swing, sound: it is
    /// not taken into the level. Allocation-free: the audio thread calls it once per block.
    pub fn swing(&mut self, frames: &[[f32; 2]]) -> f32 {
        let mut swing = 0.0f32;
        for frame in frames {
            if !(frame[0].is_finite() && frame[1].is_finite()) {
                swing = f32::INFINITY;
                continue;
            }
            if !self.primed {
                self.dc = *frame;
                self.primed = true;
            }
            for (dc, &x) in self.dc.iter_mut().zip(frame) {
                swing = swing.max((x - *dc).abs());
                *dc += self.alpha * (x - *dc);
            }
        }
        swing
    }
}

/// The change a MIDI message makes to the machine's saved state, if any: a program change or a bank
/// select (CC 0, CC 32) chooses a patch, any other controller may be stored, `SysEx` may write
/// anything. Notes, aftertouch, pitch bend, all-notes-off and all-sound-off (CC 123, 120), clock and
/// the other system messages change nothing. Allocation-free: the audio thread calls it.
#[must_use]
pub fn midi_change(bytes: &[u8]) -> Option<Change> {
    let &status = bytes.first()?;
    match status {
        0xF0 => Some(Change::SysEx),
        0xF1..=0xFF => None,
        _ => match (status & 0xF0, bytes.get(1)) {
            (0xC0, _) | (0xB0, Some(0 | 32)) => Some(Change::Patch),
            (0xB0, Some(120 | 123)) => None,
            (0xB0, _) => Some(Change::Controller),
            _ => None,
        },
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
    /// A flow runs through the OS's Disk screens, so the engine gives no state: the last delta is
    /// kept and the refresh is tried again once the flow has ended.
    Busy,
    /// The capture gave way to input for the synth: tried again after [`YIELD_RETRY`].
    Yielded,
    /// The engine could not get far enough ahead for the capture's pause: tried again after
    /// [`BEHIND_RETRY`].
    Behind,
}

/// The newest delta, the delta waiting for the next engine start, and the refresh bookkeeping.
#[derive(Default)]
pub struct SavedState {
    /// The newest delta, base64 encoded. Shared, so a save takes it without copying or encoding.
    newest: Mutex<Arc<String>>,
    pending: Mutex<Option<Vec<u8>>>,
    /// Fingerprint of the delta the running engine was started from, if any.
    applied: Mutex<Option<u64>>,
    /// When the engine last answered a refresh busy (see [`BUSY_RETRY`]).
    last_busy: Mutex<Option<Instant>>,
    /// When a refresh last failed (see [`FAILED_RETRY`]).
    last_failed: Mutex<Option<Instant>>,
    /// When a capture last gave way (see [`YIELD_RETRY`]).
    last_yield: Mutex<Option<Instant>>,
    /// When the engine last could not get ahead for a capture, how many times in a row (see
    /// [`BEHIND_RETRY`]) and at which `behind_resets`; cleared by a capture taken.
    behind: Mutex<Option<(Instant, usize, u64)>>,
    /// Counts what makes an engine behind worth asking again at once (see
    /// [`SavedState::forget_behind`]): a wait or count from before is void. An atomic, so the
    /// audio thread can count a new floor.
    behind_resets: AtomicU64,
    /// `behind_resets` when the running refresh began: an engine behind is recorded against what
    /// held when it was asked, so a reset during the refresh (the host's first block, a BUFFER
    /// choice) makes the next refresh come at once.
    refresh_resets: AtomicU64,
    /// The run of engine-behind answers in progress (numbered from 1 by `behind_runs`), zero for
    /// none: from the first such answer until a capture is taken.
    behind_run: AtomicU64,
    /// How many runs of engine-behind answers there have been.
    behind_runs: AtomicU64,
    /// The run whose waits a change has started over already (see [`SavedState::note_change`]).
    change_reset_run: AtomicU64,
    /// When a capture that gave way was last logged (see `YIELD_LOG_EVERY`). Read by perf.log only.
    #[cfg(any(test, feature = "profiling"))]
    yield_logged: Mutex<Option<Instant>>,
    /// The change log: one bit per [`Change`] kind made since the newest delta was taken.
    changes: AtomicU8,
    /// When the last change came, as nanoseconds from the epoch plus one; zero for none.
    last_change: AtomicU64,
    /// When the first change not yet read by a preset read came, in the same form as
    /// `last_change`; zero for none. Set only while zero, so it keeps the first change of a run.
    /// Only a patch, edit, `SysEx` or disk change sets it: a controller never makes a read due.
    preset_first: AtomicU64,
    /// The same as `preset_first`, for the V-Card's card read (see `Hub::tend_card_work`): its own
    /// stamp, so a card read and a preset read each take their change without the other's.
    card_first: AtomicU64,
    /// When the last patch, edit, `SysEx` or disk change came, in the same form as `last_change`.
    /// The settle of a preset read waits for these only, so controllers never delay it.
    preset_last: AtomicU64,
    /// How many patch inputs (a [`Change::Patch`], [`Change::Edit`] or [`Change::SysEx`]) have
    /// come since the plugin was created. Never reset: a preset apply keeps the count it was armed
    /// at and ends when it moves. Counted on the audio thread, read by the preset read.
    patch_inputs: AtomicU64,
    /// How many user changes have been logged (a [`Change::Patch`], [`Change::Edit`],
    /// [`Change::SysEx`] or [`Change::Disk`]), since the plugin was created (never reset). Controllers
    /// and other changes are not counted: a stream of them must not lift a failed apply's freeze. A
    /// failed preset apply keeps the count it ended at, so a user change logged after it lifts the
    /// freeze on the stored preset.
    logged: AtomicU64,
    /// One bit per (channel, note): set while the note is held. 16 channels x 128 notes.
    held: [AtomicU64; 32],
    /// How much audio the host has processed, in nanoseconds at the host's rate: the clock the
    /// note-on and sound windows are measured on ([`SavedState::note_block`]).
    processed: AtomicU64,
    /// Where `processed` stood when the last note-on came (any channel), plus one; zero for none.
    last_note_on: AtomicU64,
    /// Whether the host's transport played in the last audio block. It holds no capture back, but
    /// it counts as playing for the work copy's read-back ([`SavedState::playing_reason`]).
    transport_playing: AtomicBool,
    /// When the last audio block came (wall time), in the same form as `last_change` (see
    /// [`SavedState::last_block_age`]).
    last_block: AtomicU64,
    /// Set by any change since the running engine started (cleared by [`SavedState::engine_started`]):
    /// unlike the change log, a capture does not clear it, so it says whether the engine still
    /// runs the state it started with.
    engine_changed: AtomicBool,
    /// Moved by each host load: the changes a refresh took before a load are not put back after
    /// it ([`SavedState::clear_changes_for_load`]).
    load_epoch: AtomicU64,
    /// The `load_epoch` the running refresh began in.
    refresh_epoch: AtomicU64,
    /// Where `processed` stood after the last block whose swing reached [`SOUND_FLOOR`], in the
    /// same form as `last_note_on`.
    last_sound: AtomicU64,
    /// Where `processed` stood after the last block of external input at or over [`INPUT_FLOOR`] (its
    /// peak reached it), in the same form as `last_note_on`. See [`SavedState::note_input`].
    last_input: AtomicU64,
    /// Held while a refresh runs, so the refresher and a flush never ask the engine at once.
    turn: Mutex<()>,
    refresher_started: AtomicBool,
    stopping: AtomicBool,
    /// A delta every capture gives, standing in for a booted engine's (no OS boots in unit
    /// tests): set, a refresh captures it whether or not an engine is ready.
    #[cfg(test)]
    pub(crate) stand_in: Mutex<Option<Vec<u8>>>,
    /// How many flushes `Hub::save_soon` started (tests only).
    #[cfg(test)]
    pub(crate) flushes: AtomicU64,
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

    /// Keep `delta` as the state to save if `keep` says so, asked under the lock a host load's
    /// [`set_pending`](Self::set_pending) takes to store its delta: the check and the store are
    /// one step against a load. Encoded before the lock is taken. Returns whether it was kept.
    pub fn store_if(&self, delta: &[u8], keep: impl FnOnce() -> bool) -> bool {
        let text = Arc::new(encode_base64(delta));
        let mut newest = Self::lock(&self.newest);
        if !keep() {
            return false;
        }
        *newest = text;
        true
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

    /// Whether the running engine was started from no delta (a fresh boot) and none was taken
    /// since: with no change logged either, it runs the factory state.
    #[must_use]
    pub(crate) fn runs_fresh_boot(&self) -> bool {
        Self::lock(&self.applied).is_none() && self.text().is_empty()
    }

    /// A host load of no machine state: the factory state is the one to save and to start from.
    pub(crate) fn set_factory(&self) {
        self.store(&[]);
        *Self::lock(&self.pending) = None;
    }

    /// The machine's state changed by a `change`: logged, and captured once the changes have
    /// settled and the synth is not playing. The first change in a run of engine-behind answers
    /// starts the waits ([`BEHIND_RETRY`]) over, so the newest change is captured as soon as the
    /// machine is idle and able; later changes in the same run do not, so changes that keep
    /// coming (a controller, a user tweaking) on a machine that cannot get ahead still let the
    /// waits grow to their 30 s, instead of a capture tried every couple of seconds. Atomics
    /// only, safe on the audio thread.
    pub fn note_change(&self, change: Change) {
        self.engine_changed.store(true, Ordering::Relaxed);
        self.changes.fetch_or(change.bit(), Ordering::Relaxed);
        let stamp = ns_since_epoch(Instant::now()).saturating_add(1);
        self.last_change.store(stamp, Ordering::Relaxed);
        if matches!(change, Change::Patch | Change::Edit | Change::SysEx | Change::Disk) {
            self.logged.fetch_add(1, Ordering::Relaxed);
        }
        if matches!(change, Change::Patch | Change::Edit | Change::SysEx) {
            self.patch_inputs.fetch_add(1, Ordering::Relaxed);
        }
        if matches!(change, Change::Patch | Change::Edit | Change::SysEx | Change::Disk) {
            self.preset_last.store(stamp, Ordering::Relaxed);
            let _ = self.preset_first.compare_exchange(0, stamp, Ordering::Relaxed, Ordering::Relaxed);
            let _ = self.card_first.compare_exchange(0, stamp, Ordering::Relaxed, Ordering::Relaxed);
        }
        let run = self.behind_run.load(Ordering::Relaxed);
        if run != 0 && self.change_reset_run.swap(run, Ordering::Relaxed) != run {
            self.forget_behind();
        }
    }

    /// A MIDI message from the host: its change to the saved state, if any ([`midi_change`]), and
    /// what it says about playing (held notes, the last note-on). Atomics only, safe on the audio
    /// thread.
    pub fn note_midi(&self, bytes: &[u8]) {
        if let Some(change) = midi_change(bytes) {
            self.note_change(change);
        }
        let Some((&status, data)) = bytes.split_first() else {
            return;
        };
        let channel = usize::from(status & 0x0F);
        match (status & 0xF0, data) {
            (0x90, [note, velocity]) if *velocity > 0 => {
                self.last_note_on.store(self.processed_stamp(), Ordering::Relaxed);
                self.set_held(channel, *note, true);
            }
            (0x90 | 0x80, [note, _]) => self.set_held(channel, *note, false),
            // All sound off, all notes off: nothing on the channel is held any more.
            (0xB0, [120 | 123, _]) => {
                self.held[channel * 2].store(0, Ordering::Relaxed);
                self.held[channel * 2 + 1].store(0, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// An audio block of `frames` at the host's `rate`, begun at `at`, and whether the host's
    /// transport plays in it. Called before the block's events and output are noted, so it moves
    /// the processed-audio clock on by the whole block first: a note-on or a sound in the block
    /// counts from the block's end. Atomics only.
    ///
    /// The note-on and sound windows ([`NOTE_QUIET`], [`SOUND_QUIET`]) count only processed audio,
    /// so they read the same whether the host renders in real time or offline, faster or slower,
    /// and a host that stops processing leaves them where they stood (but for a silent note-on's,
    /// see [`SavedState::playing_reason`]). The transport and the held
    /// notes stand as the last block left them too, until a block, a reset, a deactivation or a new
    /// engine port changes them ([`SavedState::note_stopped`]). The transport alone holds no
    /// capture back ([`SavedState::capture_blocked_by`]).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a block is far below 2^52 frames, and a non-positive rate adds nothing"
    )]
    pub fn note_block(&self, playing: bool, frames: usize, rate: f64, at: Instant) {
        let held = self.boost_hold().is_some();
        self.transport_playing.store(playing, Ordering::Relaxed);
        self.last_block.store(ns_since_epoch(at).saturating_add(1), Ordering::Relaxed);
        if rate > 0.0 {
            let ns = (frames as f64 * 1e9 / rate).round() as u64;
            self.processed.fetch_add(ns, Ordering::Relaxed);
        }
        // The hold ending (the transport stopped with no input in use, or the input went quiet) ends the
        // wait a held capture left: the next capture is asked at once. A stop while the hold runs on does not.
        if held && self.boost_hold().is_none() {
            self.forget_behind();
        }
    }

    /// The processed-audio clock now, as a stamp: plus one, so zero stays "never".
    fn processed_stamp(&self) -> u64 {
        self.processed.load(Ordering::Relaxed).saturating_add(1)
    }

    /// Whether less than `window` of audio has been processed since `stamp` (a
    /// [`processed_stamp`](Self::processed_stamp), zero for never).
    fn processed_within(&self, stamp: &AtomicU64, window: Duration) -> bool {
        let last = stamp.load(Ordering::Relaxed);
        last != 0
            && Duration::from_nanos(self.processed.load(Ordering::Relaxed).saturating_sub(last - 1)) < window
    }

    /// How long ago (wall time) the last audio block came, if any came. Only a silent note-on's
    /// window ends with it ([`SavedState::playing_reason`]): a host that stops processing while
    /// the synth sounds, plays or holds a note keeps captures back until it processes again or
    /// resets.
    #[must_use]
    pub fn last_block_age(&self, now: Instant) -> Option<Duration> {
        let last = self.last_block.load(Ordering::Relaxed);
        (last != 0).then(|| Duration::from_nanos(ns_since_epoch(now).saturating_sub(last - 1)))
    }

    /// A CLAP choke on `channel` and `note`: the note is no longer held. 255 (CLAP's -1) is any
    /// channel, or any note. Atomics only.
    pub fn note_choke(&self, channel: u8, note: u8) {
        let channels = if channel == 255 { 0..16 } else { usize::from(channel & 0x0F)..usize::from(channel & 0x0F) + 1 };
        for ch in channels {
            if note == 255 {
                self.held[ch * 2].store(0, Ordering::Relaxed);
                self.held[ch * 2 + 1].store(0, Ordering::Relaxed);
            } else {
                self.set_held(ch, note, false);
            }
        }
    }

    /// A new engine starts: no change has been made to it yet.
    pub(crate) fn engine_started(&self) {
        self.engine_changed.store(false, Ordering::Relaxed);
        self.forget_behind();
    }

    /// What made the engine behind may have changed (a new engine, a BUFFER choice or floor, a
    /// host load, the hold ending after it kept a capture back: see [`SavedState::note_block`]), or a new change waits to be
    /// captured: the next capture is asked for without the wait [`BEHIND_RETRY`] set, and counts
    /// from the first wait again. Lock-free: the audio thread calls it for a new floor.
    pub(crate) fn forget_behind(&self) {
        self.behind_resets.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether a change was made since the running engine started, captured or not.
    #[must_use]
    pub(crate) fn engine_changed(&self) -> bool {
        self.engine_changed.load(Ordering::Relaxed)
    }

    /// Processing stopped or started over (the host's reset or deactivation, a new engine port):
    /// no note is held and the transport is not playing until a block says so again. A note-off
    /// lost on the way would otherwise hold every capture back, and a transport left playing would
    /// hold the work copy's read-back back for good.
    pub fn note_stopped(&self) {
        self.clear_held();
        self.transport_playing.store(false, Ordering::Relaxed);
    }

    /// The swing of the output of the block [`note_block`](Self::note_block) last noted
    /// ([`OutputLevel::swing`]): a block at or over [`SOUND_FLOOR`] is sound, and so is one whose
    /// swing is not a number. Silence is then only the processed blocks after it. Atomics only.
    pub fn note_output(&self, swing: f32) {
        if swing >= SOUND_FLOOR || swing.is_nan() {
            self.last_sound.store(self.processed_stamp(), Ordering::Relaxed);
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

    /// How many patch inputs have come since the plugin was created (see `patch_inputs`).
    #[must_use]
    pub(crate) fn patch_inputs(&self) -> u64 {
        self.patch_inputs.load(Ordering::Relaxed)
    }

    /// How many user changes have been logged (see `logged`).
    #[must_use]
    pub(crate) fn logged_changes(&self) -> u64 {
        self.logged.load(Ordering::Relaxed)
    }

    /// Whether a preset read is due at `now`: a change not yet read is [`SETTLE`] old with no
    /// newer one, or [`PRESET_CAP`] old whatever came since. Unlike [`SavedState::refresh_due`] it
    /// waits for no quiet: notes held, the transport playing and note-ons do not hold it back.
    #[must_use]
    pub(crate) fn preset_due(&self, now: Instant) -> bool {
        self.read_due(&self.preset_first, now)
    }

    /// Whether the read whose first unread change is stamped in `first` is due at `now`: by the
    /// rule of [`SavedState::preset_due`], which every read of the machine's patches shares.
    fn read_due(&self, first: &AtomicU64, now: Instant) -> bool {
        first.load(Ordering::Relaxed) != 0
            && (!Self::within(&self.preset_last, now, SETTLE) || !Self::within(first, now, PRESET_CAP))
    }

    /// Whether a card read is due at `now`: by the same rule and the same changes as a preset read
    /// ([`SavedState::preset_due`]), taken apart from it.
    #[must_use]
    pub(crate) fn card_due(&self, now: Instant) -> bool {
        self.read_due(&self.card_first, now)
    }

    /// Takes the pending card read, as [`SavedState::begin_preset_read`] takes the preset's.
    pub(crate) fn begin_card_read(&self) -> u64 {
        self.card_first.swap(0, Ordering::Relaxed)
    }

    /// Puts back the stamp a card read that did not end took, as [`SavedState::preset_read_failed`].
    pub(crate) fn card_read_failed(&self, taken: u64) {
        let _ = self.card_first.compare_exchange(0, taken, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Takes the pending preset read: clears the first change not yet read and returns its stamp
    /// (zero when none was pending). A read that fails puts the stamp back with
    /// [`SavedState::preset_read_failed`].
    pub(crate) fn begin_preset_read(&self) -> u64 {
        self.preset_first.swap(0, Ordering::Relaxed)
    }

    /// Puts back the stamp a failed preset read took, so it is due again, unless a change has
    /// since started a new one.
    pub(crate) fn preset_read_failed(&self, taken: u64) {
        let _ = self.preset_first.compare_exchange(0, taken, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Whether the state changed since the newest delta was taken: the change log is not empty.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.changes() != 0
    }

    /// The change log: the [`Change`] bits made since the newest delta.
    #[must_use]
    pub fn changes(&self) -> u8 {
        self.changes.load(Ordering::Relaxed)
    }

    /// Whether the background refresher should take a delta now: the change log is not empty, the
    /// last change is [`SETTLE`] old, no note is held and no note-on's window is open
    /// ([`SavedState::capture_blocked_by`]; a playing transport alone does not hold it back), and
    /// no busy answer within [`BUSY_RETRY`], given-way capture within [`YIELD_RETRY`], engine
    /// behind within [`BEHIND_RETRY`] or failure within [`FAILED_RETRY`] holds it back. Nothing
    /// overrides playing.
    #[must_use]
    pub fn refresh_due(&self, now: Instant) -> bool {
        if !self.is_dirty() {
            return false;
        }
        // A flow runs: no state can be had until it ends. A stalled engine is not asked every tick.
        let recent = |at: &Mutex<Option<Instant>>, window| Self::lock(at).is_some_and(|t| now.saturating_duration_since(t) < window);
        if recent(&self.last_busy, BUSY_RETRY)
            || recent(&self.last_yield, YIELD_RETRY)
            || recent(&self.last_failed, FAILED_RETRY)
            || self.behind_holds(now)
        {
            return false;
        }
        self.capture_blocked_by(now).is_none() && !Self::within(&self.last_change, now, SETTLE)
    }

    /// What a logged change waits for at `now`, for the log: the first rule that holds the capture
    /// back, or `None` when nothing is logged or nothing holds it back.
    #[must_use]
    #[cfg(any(test, feature = "profiling"))]
    pub fn capture_waits_for(&self, now: Instant) -> Option<&'static str> {
        if !self.is_dirty() {
            return None;
        }
        let recent = |at: &Mutex<Option<Instant>>, window| Self::lock(at).is_some_and(|t| now.saturating_duration_since(t) < window);
        if recent(&self.last_busy, BUSY_RETRY) {
            return Some("busy");
        }
        if recent(&self.last_failed, FAILED_RETRY) {
            return Some("failed");
        }
        if recent(&self.last_yield, YIELD_RETRY) {
            return Some("yielded");
        }
        if self.behind_holds(now) {
            return Some("behind");
        }
        if let Some(playing) = self.capture_blocked_by(now) {
            return Some(playing);
        }
        if Self::within(&self.last_change, now, SETTLE) {
            return Some("settle");
        }
        None
    }

    /// What says the synth plays at `now`, if anything: the last block's transport plays, a note
    /// is held, less than [`NOTE_QUIET`] of audio was processed since the last note-on (the last
    /// two as in [`SavedState::capture_blocked_by`]), or less than [`SOUND_QUIET`] since the
    /// output last sounded. The transport counts here, though it
    /// holds no capture back: the work copy's read-back from the internal disk copies the whole
    /// disk on the emulation thread without the capture's pre-buffering or giving way, so it
    /// waits for the transport to stop too ([`SavedState::is_quiet`]). Measured in processed audio
    /// (see [`SavedState::note_block`]), with one exception: the note-on window also ends once the
    /// output has been silent for [`SOUND_QUIET`] of processed audio and no block has come for
    /// [`NOTE_QUIET`] of wall time at `now`. Nobody plays through the plugin then (a host that
    /// stops processing once a short note has died away); a host that stops while the output
    /// still sounds, the transport plays or a note is held keeps captures back.
    ///
    /// An instance that never sounded has `last_sound` zero (never), so it is silent; the same for
    /// `last_note_on`.
    pub(crate) fn playing_reason(&self, now: Instant) -> Option<&'static str> {
        if self.transport_playing.load(Ordering::Relaxed) {
            Some("transport")
        } else {
            self.capture_blocked_by(now).or_else(|| self.sounding().then_some("sound"))
        }
    }

    /// What holds the engine's pre-buffer back, if anything: the host's transport plays in the last
    /// block (`"transport"`), or external input at or over [`INPUT_FLOOR`] came in the last [`INPUT_QUIET`]
    /// of processed audio (`"input"`). A capture asked while this holds is run only if the audio
    /// queued already covers its pause, and the engine raises nothing for it: the pre-buffer would
    /// stamp the notes and the input late. Atomics only.
    #[must_use]
    pub fn boost_hold(&self) -> Option<&'static str> {
        if self.transport_playing.load(Ordering::Relaxed) {
            Some("transport")
        } else if self.processed_within(&self.last_input, INPUT_QUIET) {
            Some("input")
        } else {
            None
        }
    }

    /// Note the peak level of a block of external input that was fed to the engine: a peak at or
    /// over [`INPUT_FLOOR`] is input in use (so is one whose peak is not a number). Atomics only.
    pub fn note_input(&self, peak: f32) {
        if peak >= INPUT_FLOOR || peak.is_nan() {
            self.last_input.store(self.processed_stamp(), Ordering::Relaxed);
        }
    }

    /// Whether less than [`SOUND_QUIET`] of audio was processed since the output last sounded.
    fn sounding(&self) -> bool {
        self.processed_within(&self.last_sound, SOUND_QUIET)
    }

    /// Whether the wait after the engine was last behind ([`BEHIND_RETRY`]) still runs at `now`.
    fn behind_holds(&self, now: Instant) -> bool {
        let resets = self.behind_resets.load(Ordering::Relaxed);
        Self::lock(&self.behind).is_some_and(|(at, times, since)| {
            let wait = BEHIND_RETRY[times.clamp(1, BEHIND_RETRY.len()) - 1];
            since == resets && now.saturating_duration_since(at) < wait
        })
    }

    /// Whether a capture that gave way at `now` gets a log line: at most one per `YIELD_LOG_EVERY`.
    #[cfg(any(test, feature = "profiling"))]
    fn log_yield(&self, now: Instant) -> bool {
        let mut logged = Self::lock(&self.yield_logged);
        let due = logged.is_none_or(|at| now.saturating_duration_since(at) >= YIELD_LOG_EVERY);
        if due {
            *logged = Some(now);
        }
        due
    }

    /// What holds a capture back at `now`, if anything: a note is held, or a note-on's window is
    /// open. Sound alone does not: the engine queues enough audio ahead for the pause first (see
    /// the module docs). A playing transport does not either: the engine pre-buffers for the pause
    /// and a capture gives way to any MIDI or panel input, so a host whose transport runs all the
    /// time (VCV Rack's VCV Host, a DAW looping while the user tweaks a patch) still gets its state
    /// saved, while the notes keep captures off while the synth is played.
    #[must_use]
    pub fn capture_blocked_by(&self, now: Instant) -> Option<&'static str> {
        let sounding = self.sounding();
        let idle = self.last_block_age(now).is_none_or(|age| age >= NOTE_QUIET);
        if self.held_notes() > 0 {
            Some("held notes")
        } else if self.processed_within(&self.last_note_on, NOTE_QUIET) && (sounding || !idle) {
            Some("note-on")
        } else {
            None
        }
    }

    /// Whether the synth plays at `now` ([`SavedState::playing_reason`]). No capture runs then.
    #[must_use]
    pub fn is_playing(&self, now: Instant) -> bool {
        self.playing_reason(now).is_some()
    }

    /// Whether the synth is not playing ([`SavedState::is_playing`]) and the last change is
    /// [`SETTLE`] old at `now`. Captures wait for this; so does the work copy's read-back from the
    /// internal disk, which pauses the engine as a capture does.
    #[must_use]
    pub fn is_quiet(&self, now: Instant) -> bool {
        !self.is_playing(now) && !Self::within(&self.last_change, now, SETTLE)
    }

    /// Take the change log before a refresh starts: the refresh covers these changes. A change made
    /// during the refresh is logged again, so the next refresh saves it.
    pub(crate) fn begin_refresh(&self) -> u8 {
        self.refresh_epoch.store(self.load_epoch.load(Ordering::Acquire), Ordering::Relaxed);
        self.refresh_resets.store(self.behind_resets.load(Ordering::Relaxed), Ordering::Relaxed);
        self.changes.swap(0, Ordering::Relaxed)
    }

    /// A host load replaces the machine: the changes logged before it are the old machine's, so
    /// the log is emptied, and a refresh running now puts back none of what it took. Returns the
    /// changes that were logged.
    pub(crate) fn clear_changes_for_load(&self) -> u8 {
        self.load_epoch.fetch_add(1, Ordering::AcqRel);
        self.changes.swap(0, Ordering::Relaxed)
    }

    /// The bookkeeping after a refresh begun at `now`, covering the changes `taken` (from
    /// [`SavedState::begin_refresh`]), ended with `outcome`. A delta clears them; otherwise they go
    /// back into the log. A failure holds the next refresh back for [`FAILED_RETRY`], a busy answer
    /// (a flow runs) for [`BUSY_RETRY`], a capture that gave way for [`YIELD_RETRY`] and an engine
    /// behind for [`BEHIND_RETRY`], longer each time in a row until a capture is taken.
    fn refresh_ended(&self, outcome: Refresh, taken: u8, now: Instant) {
        match outcome {
            // Begun before the last change had settled (a flush: the editor closed, the plugin
            // was deactivated), the capture may predate the change's effect on the machine: the
            // changes stay logged, and the refresher takes them again once they have settled.
            Refresh::Taken(_) if Self::within(&self.last_change, now, SETTLE) => {
                *Self::lock(&self.behind) = None;
                self.behind_run.store(0, Ordering::Relaxed);
                self.keep_changes(taken);
            }
            Refresh::Taken(_) => {
                *Self::lock(&self.behind) = None;
                self.behind_run.store(0, Ordering::Relaxed);
            }
            Refresh::Failed => {
                *Self::lock(&self.last_failed) = Some(now);
                self.keep_changes(taken);
            }
            Refresh::Busy => {
                *Self::lock(&self.last_busy) = Some(now);
                self.keep_changes(taken);
            }
            Refresh::Yielded => {
                *Self::lock(&self.last_yield) = Some(now);
                self.keep_changes(taken);
            }
            Refresh::Behind => {
                let resets = self.refresh_resets.load(Ordering::Relaxed);
                let mut behind = Self::lock(&self.behind);
                let times = behind.filter(|&(_, _, since)| since == resets).map_or(1, |(_, times, _)| times + 1);
                *behind = Some((now, times, resets));
                drop(behind);
                if self.behind_run.load(Ordering::Relaxed) == 0 {
                    self.behind_run.store(self.behind_runs.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
                }
                self.keep_changes(taken);
            }
            Refresh::NotReady => self.keep_changes(taken),
        }
    }

    /// Put `taken` back into the change log: the refresh saved none of them. Not after a host
    /// load since the refresh began: those changes were the replaced machine's.
    fn keep_changes(&self, taken: u8) {
        if self.load_epoch.load(Ordering::Acquire) == self.refresh_epoch.load(Ordering::Relaxed) {
            self.changes.fetch_or(taken, Ordering::Relaxed);
        }
    }

    /// Hold the refresh turn, as a refresh in progress does: no two requests to the engine at once.
    pub(crate) fn hold_turn(&self) -> MutexGuard<'_, ()> {
        Self::lock(&self.turn)
    }

    /// The refresh turn if it is free now, or becomes free before `deadline`; `None` otherwise.
    /// For a caller that must not wait longer than that (see `Hub::keep_last_card_read`).
    pub(crate) fn hold_turn_until(&self, deadline: Instant) -> Option<MutexGuard<'_, ()>> {
        loop {
            match self.turn.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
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
    /// A host load of the machine state `decoded` (see `MachineState::set`): the running engine
    /// is replaced, or the delta waits for the next start. `restart` starts an engine that runs an
    /// untouched fresh boot again for an empty state too (it may already rebuild a replaced copy).
    pub(crate) fn load_machine_state(&self, decoded: Result<Vec<u8>, String>, restart: bool) {
        self.work.note_load_empty(decoded.as_ref().is_ok_and(Vec::is_empty));
        // The engine start this load brings is the one that may rebuild the work. Noted before
        // the clear: from here until that start moves the generation, no capture is kept (see
        // `Hub::keep_capture`), also one that reads the epoch after the clear and captures the
        // engine this load replaces, which would write its work as this project's copy.
        self.note_host_load();
        // The changes logged so far were the replaced machine's: none of them is captured now.
        // Whether any was made since the running engine started says if it is still as it booted
        // (a capture empties the log, not this).
        let untouched = !restart && !self.saved.engine_changed();
        self.saved.clear_changes_for_load();
        // A loaded state replaces the instance's work too. The `work-copy` field sorts after this
        // one, so the project's copy, if it has one, is set next; a project saved before that
        // field existed has none, and must not keep this instance's.
        self.clear_work_copy();
        // The `preset` field sorts after this one and is set next, if the project has one.
        self.preset.clear();
        #[cfg(test)]
        self.run_point("host load cleared");
        match decoded {
            // No delta: the factory state, on the card restored just before (see
            // `Hub::load_factory_state`).
            Ok(delta) if delta.is_empty() => self.load_factory_state(untouched),
            Ok(delta) => {
                // Until the `work-copy` set that follows brings the project's copy.
                self.work.note_copy_missing(true);
                self.offer_restore(&delta);
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nice_error!("VXT Emulator: the saved state is not valid base64: {e}");
                }
            }
        }
        self.host_load_set();
    }

    /// The newest delta as base64 text, empty when there is none. Never waits for the engine, and
    /// never takes the engine's lock: the host calls this from its save path.
    #[must_use]
    pub fn saved_state_text(&self) -> Arc<String> {
        self.saved.text()
    }

    /// Ask the running engine for a fresh delta within `timeout` and keep it as the newest, with the
    /// work copy read from the same capture (see `work_copy`). Blocks for up to `timeout`, so only
    /// the refresher and the flush helper call it, never a host callback.
    ///
    /// Also returns the hold (see `SavedState::boost_hold`) the capture was asked under: `None` when it
    /// may raise the pre-buffer.
    pub(crate) fn take_delta(&self, timeout: Duration) -> (Refresh, Option<&'static str>) {
        // Read before the requester: a reset or a load after it keeps its work copy and its delta.
        let epoch = self.work.epoch();
        #[cfg(test)]
        if let Some(delta) = SavedState::lock(&self.saved.stand_in).clone() {
            let outcome = self.take_delta_from(epoch, self.generation(), || Ok((delta, StateTiming::default(), None)));
            return (outcome, None);
        }
        let Some((requester, generation)) = self.ready_requester() else {
            return (Refresh::NotReady, None);
        };
        // A capture while the transport plays or input is in use may not raise the pre-buffer: the
        // engine runs it only if the audio queued already covers its pause (see `boost_hold`).
        let held = self.saved.boost_hold();
        let outcome = self.take_delta_from(epoch, generation, || requester.request_work_with_boost(timeout, held.is_none()));
        (outcome, held)
    }

    /// [`Hub::take_delta`] from the `capture` of the ready engine of `generation`, requested at the
    /// work copy's `epoch`.
    pub(crate) fn take_delta_from(
        &self,
        epoch: u64,
        generation: u64,
        capture: impl FnOnce() -> Result<(Vec<u8>, StateTiming, Option<vxt_engine::PatchPart>), StateError>,
    ) -> Refresh {
        // The machine before the rebuild is decided, or before it finished, is no state to keep
        // (see `keep_capture`): asked again, like a busy engine, once it is. The same for a card
        // before its restore has answered.
        if self.rebuild_pending() || self.preset_pending() || self.card_restore_pending() {
            return Refresh::Busy;
        }
        match capture() {
            Ok((delta, timing, part)) => {
                if self.keep_capture(&delta, part.as_ref(), epoch, generation) {
                    Refresh::Taken(timing)
                } else {
                    Refresh::Busy
                }
            }
            // Not a failure: the last delta is the one to keep while a flow runs.
            Err(StateError::Busy) => Refresh::Busy,
            // Not a failure either: the music came first.
            Err(StateError::Yielded) => Refresh::Yielded,
            // Neither: the machine is too busy for the pause; asked again much later.
            Err(StateError::Behind) => Refresh::Behind,
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: no fresh state ({e}); the last one is kept");
                }
                Refresh::Failed
            }
        }
    }

    /// Keep what a capture read (at the work copy's `epoch`): `delta` as the newest state, and the
    /// work copy of the same moment, left as it is on a card OS. Nothing is kept while the rebuild
    /// of a copy the host gave is still to be decided or to finish ([`Hub::rebuild_pending`]): the
    /// machine is then a fresh boot without all of the user's work, and its delta, saved with the
    /// copy or made the next start's (a release after a long deactivation), would restore at the
    /// next start and leave the copy unrebuilt. The host's delta stays the saved one, so that
    /// start is fresh again and the rebuild still due. Nor is a capture requested before a host load, a reset or
    /// a work-copy load (the work copy's epoch moved since `epoch`): it read the machine they
    /// replace. A host load bumps the epoch before it stores its delta, and the check is made
    /// under the lock that store takes ([`SavedState::store_if`]), so a capture either lands
    /// before the load's delta (which replaces it) or is dropped.
    ///
    /// Nor, either, is a capture of an engine that is no longer the running one (`generation`, the
    /// requester's, taken with it under the slot lock): a load or a reset keeps the engine it
    /// replaces in the slot until its restart, after the epoch moved and its delta was stored, so
    /// a refresh that starts in between reads the new epoch but captures the old machine. While
    /// a host load's restart is still to come ([`Hub::host_load_starting`], noted before the
    /// load's clear) nothing is kept either: the generation has not moved yet. The same holds for
    /// the engine a reset replaces ([`Hub::replaced_by_reset`], marked before the reset's clear).
    /// Returns whether it was kept.
    pub(crate) fn keep_capture(&self, delta: &[u8], part: Option<&vxt_engine::PatchPart>, epoch: u64, generation: u64) -> bool {
        if !self.saved.store_if(delta, || self.capture_current(epoch, generation)) {
            return false;
        }
        if let Some(card) = self.engine_card() {
            self.keep_work_copy(part, card, epoch);
            // The card's patch work is read once after each capture (see `Hub::tend_card_work`).
            self.note_card_capture();
            // The preset is written from the same patch part, so it is never older than the delta.
            if let Some(part) = part {
                self.keep_capture_preset(part, epoch, generation);
            }
        }
        true
    }

    /// Whether a capture (or a preset read) requested at the work copy's `epoch` from the engine of
    /// `generation` is still the one to keep: the same epoch and engine, not replaced by a reset,
    /// no host load's start pending, no rebuild pending and no card restore pending (see
    /// [`Hub::card_restore_pending`]). See [`Hub::keep_capture`].
    pub(crate) fn capture_current(&self, epoch: u64, generation: u64) -> bool {
        self.work.epoch() == epoch
            && self.generation() == generation
            && !self.replaced_by_reset(generation)
            && !self.host_load_starting()
            && !self.rebuild_pending()
            && !self.preset_pending()
            && !self.card_restore_pending()
    }

    /// Write the MIDI clock guard's lines the worker kept into perf.log, with their wall times
    /// (profiling builds only; see `StateRequester::take_guard_lines`).
    #[cfg(feature = "profiling")]
    fn flush_guard_lines(&self) {
        if let Some((requester, _)) = self.ready_requester() {
            for (stamp, line) in requester.take_guard_lines() {
                crate::perf::note_line(format!("t={stamp:.3} midi-guard {line}"));
            }
        }
    }

    /// One refresh: take the change log, take a delta, and record how it went
    /// ([`SavedState::refresh_ended`]).
    #[allow(clippy::cast_precision_loss, reason = "sizes and times for a log line")]
    pub(crate) fn run_refresh(&self, now: Instant) {
        let _turn = SavedState::lock(&self.saved.turn);
        let taken = self.saved.begin_refresh();
        #[cfg(feature = "profiling")]
        let before = usage::process_usage().unwrap_or_default();
        #[cfg(feature = "profiling")]
        let started = Instant::now();
        let (outcome, held) = self.take_delta(REFRESH_TIMEOUT);
        #[cfg(not(feature = "profiling"))]
        let _ = held;
        #[cfg(feature = "profiling")]
        let wall = started.elapsed();
        #[cfg(feature = "profiling")]
        let after = usage::process_usage().unwrap_or_default();
        self.saved.refresh_ended(outcome, taken, now);
        #[cfg(feature = "profiling")]
        {
            self.flush_guard_lines();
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
                     payload={:.1}MB delta={:.1}KB minflt=+{faults} majflt=+{major} peak_rss=+{:.1}MB changes={}",
                    wall_secs(),
                    ms(wall),
                    payload as f64 / 1e6,
                    delta_bytes as f64 / 1e3,
                    rss_grow as f64 / 1e6,
                    Change::names(taken),
                ));
            };
            match outcome {
                Refresh::Taken(t) => line("ok", Some(t)),
                Refresh::Failed => line("failed", None),
                // Every 2 s while the synth gets input at the wrong moments: one line a minute is enough.
                Refresh::Yielded if self.saved.log_yield(now) => line("gave way", None),
                Refresh::Behind => match held {
                    Some(why) => line(&format!("behind (held: {why} plays, no pre-buffer)"), None),
                    None => line("behind", None),
                },
                // Asked again every `BUSY_RETRY` while a flow runs: not worth a line each time.
                Refresh::Yielded | Refresh::Busy | Refresh::NotReady => {}
            }
        }
    }

    /// Take a delta now, on a helper thread, if the state changed since the newest one. Used when
    /// the editor closes and when the plugin is deactivated; neither waits for the refresh.
    /// Refused once the plugin is being dropped (the state would not be saved any more), and while
    /// a note is held or a note-on's window is open unless the plugin is parked
    /// ([`SavedState::capture_blocked_by`]; a playing transport alone does not refuse it): a
    /// capture pauses the engine, and a deactivated plugin plays nothing. The refresher captures
    /// the change once playing stops.
    pub fn save_soon(self: &Arc<Self>) {
        if !self.flush_allowed() {
            return;
        }
        #[cfg(test)]
        self.saved.flushes.fetch_add(1, Ordering::Relaxed);
        let weak = Arc::downgrade(self);
        let _ = self.helpers.spawn("vxt-flush", move || {
            let _utility = vxt_engine::qos::set_utility();
            if let Some(hub) = weak.upgrade()
                && hub.flush_allowed()
            {
                hub.run_refresh(Instant::now());
            }
        });
    }

    /// Whether [`Hub::save_soon`] may capture now: changed, not stopping, and parked or not played.
    fn flush_allowed(&self) -> bool {
        self.saved.is_dirty()
            && !self.saved.is_stopping()
            && (self.is_parked() || self.saved.capture_blocked_by(Instant::now()).is_none())
    }

    /// Whether an engine runs that was started from `delta` (not empty): setting it again
    /// restarts nothing.
    pub(crate) fn runs_state(&self, delta: &[u8]) -> bool {
        !delta.is_empty() && self.has_engine() && self.saved.applied_is(delta)
    }

    /// The host gave the plugin a saved state: restore the engine from it now if it runs another
    /// state, or at its next start.
    pub fn offer_restore(&self, delta: &[u8]) {
        self.saved.set_pending(delta);
        if self.has_engine()
            && !self.saved.applied_is(delta)
            && let Some(package) = self.package()
        {
            self.restart_for_host(&package);
        }
    }

    /// Start the background refresher (once per plugin instance). It holds the hub weakly, and the
    /// hub's stop wakes it from its tick and joins it, so it ends with the plugin.
    pub fn start_refresher(self: &Arc<Self>) {
        if self.saved.is_stopping() || !self.saved.claim_refresher() {
            return;
        }
        // Nothing is captured until something changes: a state the host gave stays the saved one,
        // and a new instance saves none (it opens as a fresh boot, which is what it runs).
        let weak = Arc::downgrade(self);
        let signal = self.helpers.signal();
        let _ = self.helpers.spawn("vxt-state", move || {
            let _utility = vxt_engine::qos::set_utility();
            #[cfg(feature = "profiling")]
            let mut log = RefresherLog::default();
            while signal.sleep(REFRESHER_TICK) {
                let Some(hub) = weak.upgrade() else { break };
                if hub.saved.is_stopping() {
                    break;
                }
                let now = Instant::now();
                // A parked engine (deactivated, within its grace period) is neither refreshed nor
                // logged: it does no work, and its counters would only repeat.
                let parked = hub.is_parked();
                // An empty state set again that no copy followed takes effect, parked or not, and
                // so does a `card-work` set that no machine state followed.
                hub.settle_empty_repeat(now);
                hub.card_work.settle_lone_set(now);
                // That may have started an engine: what follows reads the clock after it.
                let now = Instant::now();
                // The rebuild, the read-back and a card's restore first: a refresh after the
                // rebuild's end then finds the copy unpinned, and a card read after the restore's
                // answer reads the restored card.
                if !parked {
                    hub.tend_work_copy(now);
                    hub.tend_card_restore();
                }
                // The preset's mute ends by its limit even when parked, so this runs each tick.
                hub.tend_preset(now, parked);
                if !parked {
                    hub.read_preset(now);
                    hub.tend_card_work(now);
                }
                if !parked && hub.saved.refresh_due(now) {
                    hub.run_refresh(now);
                }
                #[cfg(feature = "profiling")]
                {
                    hub.flush_guard_lines();
                    log.note(&hub, parked, now);
                }
            }
        });
    }
}

/// What the refresher writes to perf.log (profiling builds only): why a capture waits, when that
/// changes, and the engine's counters every fourth tick (JIT compiles especially).
#[cfg(feature = "profiling")]
#[derive(Default)]
struct RefresherLog {
    ticks: u32,
    last: Option<(vxt_engine::Stats, Instant)>,
    last_gate: String,
    last_waits: Option<&'static str>,
}

#[cfg(feature = "profiling")]
impl RefresherLog {
    fn note(&mut self, hub: &Hub, parked: bool, now: Instant) {
        // What a logged change waits for, when that changes: why a state is not captured.
        let waits = if parked { None } else { hub.saved.capture_waits_for(now) };
        if waits != self.last_waits {
            // How long ago the host processed: a guard that holds while no block comes.
            let age = hub
                .saved
                .last_block_age(now)
                .map_or_else(|| "never".to_owned(), |d| format!("{:.1} s ago", d.as_secs_f64()));
            crate::perf::note_line(format!(
                "t={:.3} capture waits for: {} (changes={}, last block {age})",
                wall_secs(),
                waits.unwrap_or("nothing"),
                Change::names(hub.saved.changes())
            ));
            self.last_waits = waits;
        }
        self.ticks = self.ticks.wrapping_add(1);
        if parked {
            self.last = None;
        } else if self.ticks.is_multiple_of(4)
            && let Some(stats) = hub.engine_stats()
        {
            let at = Instant::now();
            if let Some((prev, prev_at)) = self.last.take() {
                crate::perf::note_line(engine_line(&prev, &stats, at.duration_since(prev_at)));
            }
            self.last = Some((stats, at));
            if let Some(gate) = hub.dsp_gate()
                && gate != self.last_gate
            {
                crate::perf::note_line(format!("t={:.3} dsp gate: {gate}", wall_secs()));
                self.last_gate = gate;
            }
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
#[cfg(feature = "profiling")]
fn engine_line(prev: &vxt_engine::Stats, now: &vxt_engine::Stats, wall: Duration) -> String {
    let wall = wall.as_secs_f64().max(1e-6);
    let cycles = now.cycles.saturating_sub(prev.cycles) as f64;
    let skipped = now.skipped_cycles.saturating_sub(prev.skipped_cycles) as f64;
    let busy = now.worker_busy_nanos.saturating_sub(prev.worker_busy_nanos) as f64 / 1e9;
    let block = now.jit_block_steps.saturating_sub(prev.jit_block_steps);
    let fallback = now.jit_fallback_steps.saturating_sub(prev.jit_fallback_steps);
    format!(
        "t={:.3} engine speed={:.2}x busy={:.0}% run_mhz={:.0} interp={:.1}% skip={:.1}% jit_compiled=+{} total={} underrun_frames=+{} skipped_frames=+{} skips=+{} skips_loud=+{} skips_forced=+{} capture_boost=+{} produced=+{} dsp_interp=+{} dsp_native=+{} dsp_compiles=+{} dsp_failed=+{}",
        wall_secs(),
        cycles / wall / 240e6,
        busy / wall * 100.0,
        (cycles - skipped) / busy.max(1e-6) / 1e6,
        fallback as f64 * 100.0 / (block + fallback).max(1) as f64,
        skipped * 100.0 / cycles.max(1.0),
        now.jit_compiled.saturating_sub(prev.jit_compiled),
        now.jit_compiled,
        now.underrun_frames.saturating_sub(prev.underrun_frames),
        now.skipped_frames.saturating_sub(prev.skipped_frames),
        now.skips_popped.saturating_sub(prev.skips_popped),
        now.skips_loud.saturating_sub(prev.skips_loud),
        now.skips_forced.saturating_sub(prev.skips_forced),
        now.capture_boost_raised.saturating_sub(prev.capture_boost_raised),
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

    /// The `card-file` field round-trips the slot's file with no engine running, an empty text is
    /// an empty slot, and a reset with no package does nothing.
    #[test]
    fn the_card_file_field_remembers_the_slot_for_the_next_start() {
        let hub = Arc::new(Hub::new());
        let field = PcCardField::new(Arc::clone(&hub));
        assert_eq!(field.map(String::clone), "");
        field.set("/cards/My Card.img".into());
        assert_eq!(hub.pc_card_path(), Some(std::path::PathBuf::from("/cards/My Card.img")));
        assert_eq!(field.map(String::clone), "/cards/My Card.img");
        field.set(String::new());
        assert_eq!(hub.pc_card_path(), None);
        assert!(!hub.reset_to_factory());
        hub.stop();
    }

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

    /// A host load of no machine state loads the factory state: an engine that runs anything else
    /// (a project's delta, changes not captured yet, a captured change) starts again from a fresh
    /// boot, and a save afterwards holds no delta. An untouched fresh boot is kept, so a load
    /// made twice, or the first one after the activation, restarts nothing.
    #[test]
    fn a_load_of_no_machine_state_runs_the_factory_state() {
        let empty = || String::new();
        let hub = Arc::new(Hub::new());
        hub.set_package(std::path::Path::new(MISSING));
        hub.saved.begin_refresh();
        let fresh = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert_eq!(hub.generation(), fresh, "an untouched fresh boot is the factory state");
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert_eq!(hub.generation(), fresh, "set twice: still nothing");

        // Changed, not captured yet: started again.
        hub.saved.note_change(Change::Patch);
        MachineState::new(Arc::clone(&hub)).set(empty());
        let after_change = hub.generation();
        assert!(after_change > fresh, "a changed machine starts again");
        assert!(!hub.saved.is_dirty(), "the old machine's changes are gone");

        // A captured change: started again, and the save holds no delta.
        hub.saved.store(&[1, 2, 3]);
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(hub.generation() > after_change, "a captured change starts again");
        assert!(hub.saved.text().is_empty(), "a save afterwards holds the factory state");

        // A change a refresh has already taken from the log still counts: the edited engine is not
        // the factory state, though the log is empty when the load comes.
        MachineState::new(Arc::clone(&hub)).set(empty());
        let edited = {
            hub.saved.note_change(Change::Edit);
            hub.saved.begin_refresh();
            hub.generation()
        };
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(hub.generation() > edited, "an edit a refresh took starts again");

        // A project's delta: started again from a fresh boot, with nothing pending.
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[7u8; 32]));
        let from_delta = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(hub.generation() > from_delta, "the project's machine starts again");
        assert!(hub.saved.take_pending().is_none(), "no delta waits for the next start");
        assert!(hub.saved.text().is_empty());

        // Parked (deactivated, within the grace): the park stands and nothing starts. A fresh boot
        // is kept until the release; an engine that runs the replaced machine goes now.
        hub.set_package(std::path::Path::new(MISSING));
        hub.saved.begin_refresh();
        let booted = hub.generation();
        hub.park_for(Duration::from_mins(1));
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(hub.is_parked(), "the park stands");
        assert!(hub.has_engine() && hub.generation() == booted, "the fresh boot is kept");
        hub.saved.note_change(Change::Edit);
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(hub.is_parked(), "the park stands");
        assert_eq!(hub.generation(), booted, "nothing is started");
        assert!(!hub.has_engine(), "the replaced machine is let go");
        assert!(hub.saved.take_pending().is_none() && hub.saved.text().is_empty(), "the next start boots fresh");

        // Released after a deactivation: nothing is started (it would never be released); the
        // next activation boots fresh.
        hub.saved.note_change(Change::Edit);
        hub.drop_engine();
        let released = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(empty());
        assert!(!hub.has_engine(), "no engine is started for it");
        assert_eq!(hub.generation(), released);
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

    /// The host's save and load go through nice-plug's JSON helpers with the field as `T = String`.
    #[test]
    fn persist_field_round_trips_through_the_host_json() {
        use nice_plug::params::persist::{deserialize_field, serialize_field};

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

    /// MIDI from the host: notes, note off, aftertouch, pitch bend, all-notes-off, clock and the
    /// other system messages are no change; a program change and a bank select choose a patch;
    /// other controllers and `SysEx` are logged as theirs.
    #[test]
    fn midi_messages_are_classified() {
        for playing in [
            &[0x90, 60, 100][..],
            &[0x80, 60, 0],
            &[0x93, 64, 0],
            &[0xA0, 60, 40],
            &[0xD0, 40],
            &[0xE0, 0, 64],
            &[0xB0, 123, 0],
            &[0xB5, 120, 0],
            &[0xF8],
            &[0xFA],
            &[0xF2, 0, 0],
            &[],
        ] {
            assert_eq!(midi_change(playing), None, "{playing:02X?} is no change");
        }
        assert_eq!(midi_change(&[0xC3, 7]), Some(Change::Patch));
        assert_eq!(midi_change(&[0xB0, 0, 1]), Some(Change::Patch), "bank select MSB");
        assert_eq!(midi_change(&[0xB0, 32, 0]), Some(Change::Patch), "bank select LSB");
        assert_eq!(midi_change(&[0xB0, 74, 90]), Some(Change::Controller));
        assert_eq!(midi_change(&[0xF0, 0x41, 0x10, 0xF7]), Some(Change::SysEx));

        // Notes alone leave the log empty; a program change logs a patch change.
        let saved = SavedState::default();
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_midi(&[0xE0, 0, 70]);
        saved.note_midi(&[0x80, 60, 0]);
        saved.note_midi(&[0xF8]);
        assert_eq!(saved.changes(), 0, "playing is no change");
        saved.note_midi(&[0xB0, 0, 0]);
        saved.note_midi(&[0xC0, 7]);
        assert_eq!(saved.changes(), Change::Patch.bit());
        saved.note_midi(&[0xB0, 7, 100]);
        assert_eq!(saved.changes(), Change::Patch.bit() | Change::Controller.bit());
    }

    /// With nothing changed nothing is ever captured, whatever was played and however long after.
    #[test]
    fn no_capture_with_an_empty_log() {
        let saved = SavedState::default();
        let t0 = Instant::now();
        assert!(!saved.refresh_due(t0 + Duration::from_hours(1)), "a new instance captures nothing");
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_output(0.5);
        saved.note_midi(&[0x80, 60, 0]);
        assert!(!saved.refresh_due(t0 + Duration::from_hours(1)), "notes played, nothing changed");
    }

    /// A patch change on a silent synth is captured once it has settled for [`SETTLE`], and the
    /// capture empties the log.
    #[test]
    fn a_capture_is_due_a_second_after_a_patch_change_when_silent() {
        let saved = SavedState::default();
        saved.note_midi(&[0xC0, 7]);
        let t0 = Instant::now();
        assert!(!saved.refresh_due(t0 + Duration::from_millis(500)), "not settled yet");
        assert!(saved.refresh_due(t0 + SETTLE), "due once the change is a second old");
        let taken = saved.begin_refresh();
        assert_eq!(taken, Change::Patch.bit());
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, t0 + SETTLE);
        assert!(!saved.is_dirty());
        assert!(!saved.refresh_due(t0 + Duration::from_hours(1)), "nothing more to capture");

        // A browse through patches moves the settle on with each step: one capture, after the last.
        saved.note_midi(&[0xC0, 8]);
        let t1 = Instant::now();
        assert!(!saved.refresh_due(t1 + Duration::from_millis(900)));
        saved.note_midi(&[0xC0, 9]);
        let t2 = Instant::now();
        assert!(!saved.refresh_due(t2 + Duration::from_millis(900)), "the next patch moved it on");
        assert!(saved.refresh_due(t2 + SETTLE));
    }

    /// The swing is measured from the output's running DC level: a flat offset, like the one a
    /// silent engine puts out, is no sound, and a quiet tone over it is. The same output gives the
    /// same answer in blocks of any size, one frame too. A sample that is not a number sounds.
    #[test]
    fn an_idle_dc_offset_is_no_sound() {
        let rate = 48_000.0;
        // A silent engine's offset, about -70 dBFS, after a second of it.
        let offset = vec![[3e-4f32, 2e-4]; 48_000];
        let tone: Vec<[f32; 2]> = (0..4800u16).map(|i| [3e-4 + 1e-3 * (f32::from(i) * 0.1).sin(), 2e-4]).collect();
        for block in [1, 64, 512, 4096] {
            let mut level = OutputLevel::new(rate);
            let swing = offset.chunks(block).map(|b| level.swing(b)).fold(0.0f32, f32::max);
            assert!(swing < SOUND_FLOOR, "a flat offset is no sound ({block}-frame blocks): {swing}");
            let swing = tone.chunks(block).map(|b| level.swing(b)).fold(0.0f32, f32::max);
            assert!(swing >= SOUND_FLOOR, "a tone over the offset sounds ({block}-frame blocks): {swing}");
        }
        let mut level = OutputLevel::new(rate);
        assert!(level.swing(&[[f32::NAN, 0.0]]).is_infinite(), "NaN sounds");
        assert!(level.swing(&[[0.0, f32::INFINITY]]).is_infinite(), "infinity sounds");
        assert!(level.swing(&[[3e-4, 2e-4]; 64]) < SOUND_FLOOR, "the level is not spoilt by them");

        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let settled = Instant::now() + SETTLE;
        saved.note_output(f32::NAN);
        assert!(saved.is_playing(settled), "a NaN swing is sound");
        render(&saved, false, SOUND_QUIET, 0.0);
        assert!(!saved.is_playing(settled));
        assert!(saved.refresh_due(settled));
    }

    /// A capture may not raise the engine's pre-buffer while the host's transport plays in the last
    /// block, or while external input at or over [`INPUT_FLOOR`] came in the last [`INPUT_QUIET`] of
    /// processed audio. Neither holds a capture back: the boost is what is held.
    #[test]
    fn a_playing_transport_or_external_input_holds_the_boost() {
        let saved = SavedState::default();
        assert_eq!(saved.boost_hold(), None);
        render(&saved, true, BLOCK, 0.0);
        assert_eq!(saved.boost_hold(), Some("transport"), "the transport played in the last block");
        render(&saved, false, BLOCK, 0.0);
        assert_eq!(saved.boost_hold(), None, "stopped");

        saved.note_input(INPUT_FLOOR / 2.0);
        assert_eq!(saved.boost_hold(), None, "input under the threshold holds nothing");
        saved.note_input(INPUT_FLOOR);
        assert_eq!(saved.boost_hold(), Some("input"), "input at the threshold");
        render(&saved, false, INPUT_QUIET.saturating_sub(BLOCK), 0.0);
        assert_eq!(saved.boost_hold(), Some("input"), "less than a second of processed audio since");
        render(&saved, false, BLOCK, 0.0);
        assert_eq!(saved.boost_hold(), None, "a second of processed audio after it");

        saved.note_input(0.5);
        render(&saved, true, BLOCK, 0.0);
        assert_eq!(saved.boost_hold(), Some("transport"), "the transport is named first");
    }

    /// A transport that stops after holding a capture back ends the wait that the held capture left
    /// (the engine answered it `Behind`): the next capture is asked at once, as after a host load.
    #[test]
    fn a_transport_that_stops_ends_the_wait_it_left() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let t0 = Instant::now() + SETTLE;
        render(&saved, true, BLOCK, 0.0);
        saved.refresh_ended(Refresh::Behind, Change::Patch.bit(), t0);
        assert!(saved.behind_holds(t0 + BEHIND_RETRY[0] / 2), "the first wait runs");
        render(&saved, false, BLOCK, 0.0);
        assert!(!saved.behind_holds(t0 + BEHIND_RETRY[0] / 2), "the transport stopped: asked again at once");
    }

    /// The back-off a held capture left ends when the hold ends (the transport stops with no input in
    /// use, or the input goes quiet with the transport stopped), not at every stop of the transport.
    #[test]
    fn the_back_off_ends_when_the_hold_ends_not_at_every_stop() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let t0 = Instant::now() + SETTLE;
        saved.note_input(0.5);
        render(&saved, false, BLOCK, 0.0);
        saved.refresh_ended(Refresh::Behind, Change::Patch.bit(), t0);
        render(&saved, true, BLOCK, 0.0);
        render(&saved, false, BLOCK, 0.0);
        assert_eq!(saved.boost_hold(), Some("input"), "the transport stopped, the input still holds");
        assert!(saved.behind_holds(t0 + BEHIND_RETRY[0] / 2), "no reset while the hold runs");
        render(&saved, false, INPUT_QUIET, 0.0);
        assert_eq!(saved.boost_hold(), None, "the input went quiet");
        assert!(!saved.behind_holds(t0 + BEHIND_RETRY[0] / 2), "the hold ended: asked again at once");
    }

    /// Process `audio` in 10 ms blocks (480 frames at 48 kHz), each with the output swing `swing`
    /// and the transport `playing`, all stamped at the same wall time: only the audio counts.
    fn render(saved: &SavedState, playing: bool, audio: Duration, swing: f32) {
        let blocks = audio.as_millis() / 10;
        assert_eq!(Duration::from_millis(u64::try_from(blocks).unwrap() * 10), audio, "whole blocks");
        for _ in 0..blocks {
            saved.note_block(playing, 480, 48_000.0, Instant::now());
            saved.note_output(swing);
        }
    }

    const BLOCK: Duration = Duration::from_millis(10);

    /// While a note is held, less than [`NOTE_QUIET`] of audio was processed since a note-on, or
    /// less than [`SOUND_QUIET`] since the output sounded, no capture is due, however long ago the
    /// change was. A playing transport alone holds no capture back.
    #[test]
    fn never_due_while_playing_however_long() {
        let saved = SavedState::default();
        saved.note_midi(&[0xC0, 7]);
        let later = Instant::now() + Duration::from_hours(1);

        render(&saved, true, BLOCK, 0.0);
        assert!(saved.is_playing(later), "the transport plays");
        assert!(saved.refresh_due(later), "but holds no capture back");

        saved.note_midi(&[0x91, 60, 100]);
        assert!(!saved.refresh_due(later), "a note is held");
        saved.note_midi(&[0x82, 60, 0]);
        assert_eq!(saved.held_notes(), 1, "a note-off on another channel leaves the note held");
        saved.note_midi(&[0x81, 60, 0]);
        // Read while blocks come: a host that stops processing ends a silent note-on's window.
        let soon = || Instant::now() + SETTLE;
        assert!(!saved.refresh_due(soon()), "no audio processed since the note-on");
        render(&saved, false, NOTE_QUIET.saturating_sub(BLOCK), 0.0);
        assert!(!saved.refresh_due(soon()), "less than NOTE_QUIET of audio since the note-on");
        render(&saved, false, BLOCK, 0.0);
        assert!(saved.refresh_due(soon()), "due once NOTE_QUIET of audio was processed after it");

        render(&saved, false, BLOCK, 0.01);
        assert!(saved.is_playing(later), "the output sounds");
        render(&saved, false, SOUND_QUIET.saturating_sub(BLOCK), 0.0);
        assert!(saved.is_playing(later), "less than SOUND_QUIET of silent audio");
        render(&saved, false, BLOCK, 0.0);
        assert!(saved.refresh_due(later), "due once SOUND_QUIET of silent audio was processed");
        render(&saved, false, BLOCK, SOUND_FLOOR / 2.0);
        assert!(saved.refresh_due(later), "under the floor is silence");

        // Held notes: all-notes-off and panic release them.
        saved.note_midi(&[0x92, 60, 90]);
        saved.note_midi(&[0xB2, 123, 0]);
        assert_eq!(saved.held_notes(), 0, "all notes off on the channel releases its notes");
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_midi(&[0x90, 64, 0]);
        assert_eq!(saved.held_notes(), 1, "note on with velocity zero is a note off");
        saved.clear_held();
        assert_eq!(saved.held_notes(), 0, "panic forgets every held note");
    }

    /// A host that stops processing (a gap of ten seconds and more, a stalled or suspended render)
    /// lapses no guard: the transport and a held note stand as the last block left them, and the
    /// note-on and sound windows wait for audio to be processed. Only a stop (reset, deactivation,
    /// a new engine port) forgets the transport and the held notes. The transport holds no capture
    /// back, but it still counts as playing for the read-back.
    #[test]
    fn the_guards_hold_across_a_gap_in_the_blocks() {
        let saved = SavedState::default();
        assert_eq!(saved.last_block_age(Instant::now()), None, "no block yet");
        saved.note_change(Change::Patch);
        let t0 = Instant::now() + SETTLE;
        let gap = t0 + Duration::from_secs(10);
        let long = t0 + Duration::from_hours(1);

        render(&saved, true, BLOCK, 0.0);
        assert_eq!(saved.playing_reason(gap), Some("transport"), "the transport played in the last block");
        assert!(saved.is_playing(long), "and stands across the gap");
        assert!(saved.refresh_due(gap) && saved.refresh_due(long), "but holds no capture back");
        render(&saved, false, BLOCK, 0.0);
        assert_eq!(saved.playing_reason(gap), None, "the last block stopped it");

        saved.note_midi(&[0x90, 60, 100]);
        render(&saved, false, NOTE_QUIET, 0.0);
        assert_eq!(saved.playing_reason(gap), Some("held notes"));
        assert!(!saved.refresh_due(gap) && !saved.refresh_due(long), "a held note stands");
        saved.note_midi(&[0x80, 60, 0]);
        assert!(saved.refresh_due(gap), "released");

        render(&saved, false, BLOCK, 0.5);
        assert!(saved.is_playing(gap) && saved.is_playing(long), "the last block sounded");
        render(&saved, false, SOUND_QUIET, 0.0);
        assert!(saved.refresh_due(gap), "silent audio after it");

        // A note-on, silent: its window stands while blocks come (a pause between notes), and
        // ends once no block has come for NOTE_QUIET (nobody plays through the plugin).
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_midi(&[0x80, 60, 0]);
        assert_eq!(saved.playing_reason(Instant::now()), Some("note-on"));
        assert!(!saved.refresh_due(t0), "a block came a second ago");
        assert!(saved.refresh_due(gap), "silent, and no block for NOTE_QUIET");
        render(&saved, false, NOTE_QUIET, 0.0);
        assert!(saved.refresh_due(t0), "NOTE_QUIET of audio after it");

        // A stop forgets a held note and the transport, however the last block left them.
        saved.note_midi(&[0x90, 60, 100]);
        render(&saved, true, NOTE_QUIET, 0.0);
        assert_eq!(saved.playing_reason(gap), Some("transport"));
        saved.note_stopped();
        assert_eq!(saved.held_notes(), 0, "a stop forgets the held notes");
        assert!(saved.refresh_due(gap), "and the transport");

        // The hook for a later rule: how long ago the host processed.
        let at = Instant::now();
        saved.note_block(false, 480, 48_000.0, at);
        assert_eq!(saved.last_block_age(at + Duration::from_secs(10)), Some(Duration::from_secs(10)));
    }

    /// A short note dies away and the host stops processing (some ignore the plugin's keep-alive):
    /// after `SOUND_QUIET` of processed silence and `NOTE_QUIET` of wall time with no block, nobody
    /// plays through the plugin, so the note-on's window no longer holds captures back. A host
    /// that stops while the note still sounds holds them, however long.
    #[test]
    fn a_host_that_stops_after_a_note_died_away_lets_captures_run() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        saved.note_midi(&[0x90, 60, 100]);
        render(&saved, false, Duration::from_millis(100), 0.3);
        saved.note_midi(&[0x80, 60, 0]);
        render(&saved, false, Duration::from_secs(1), 0.0);
        let last = Instant::now();
        assert_eq!(saved.playing_reason(last), Some("note-on"), "blocks come: a pause between notes");
        assert_eq!(saved.playing_reason(last + Duration::from_millis(1900)), Some("note-on"));
        let gap = last + Duration::from_secs(3);
        assert_eq!(saved.playing_reason(gap), None, "no block for 3 s after 1 s of silence");
        assert!(saved.refresh_due(gap));

        // The same without the silent audio: the host stopped while the note sounded.
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        saved.note_midi(&[0x90, 60, 100]);
        render(&saved, false, Duration::from_millis(100), 0.3);
        saved.note_midi(&[0x80, 60, 0]);
        let gap = Instant::now() + Duration::from_secs(3);
        assert_eq!(saved.playing_reason(gap), Some("note-on"));
        assert!(!saved.refresh_due(gap) && !saved.refresh_due(gap + Duration::from_hours(1)), "still held");
    }

    /// Sound alone holds no capture back (the engine queues audio ahead for the pause), and neither
    /// does a playing transport. Being played still holds it back: a held note or a note-on's
    /// window, sound or not.
    #[test]
    fn sound_holds_no_capture_back_and_playing_still_does() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let settled = || Instant::now() + SETTLE;
        render(&saved, false, NOTE_QUIET, 0.5);
        assert_eq!(saved.capture_blocked_by(settled()), None, "sound alone");
        assert!(saved.refresh_due(settled()), "due while it sounds");
        assert!(saved.is_playing(settled()), "the disk read-back still waits for silence");
        render(&saved, false, SOUND_QUIET, 0.0);

        saved.note_midi(&[0x90, 60, 100]);
        render(&saved, false, BLOCK, 0.5);
        assert_eq!(saved.capture_blocked_by(settled()), Some("held notes"));
        assert!(!saved.refresh_due(settled()));
        saved.note_midi(&[0x80, 60, 0]);
        assert_eq!(saved.capture_blocked_by(settled()), Some("note-on"), "the note-on's window, sounding");
        render(&saved, false, NOTE_QUIET, 0.5);
        assert_eq!(saved.capture_blocked_by(settled()), None);
        render(&saved, true, BLOCK, 0.0);
        assert_eq!(saved.capture_blocked_by(settled()), None, "the transport alone");
        assert_eq!(saved.capture_waits_for(settled()), None);
        assert!(saved.refresh_due(settled()), "due while the transport plays");
        assert_eq!(saved.playing_reason(settled()), Some("transport"), "the read-back still waits for it");
    }

    /// A host whose transport runs all the time still gets its state saved: a change is captured
    /// between the notes of a sequenced pattern, not during them. Held notes and the note-on window
    /// keep captures off while the synth is played, and once the pattern stops and [`NOTE_QUIET`] of
    /// audio was processed, the capture is due although the transport still plays.
    #[test]
    fn a_running_transport_alone_holds_no_capture_back() {
        let saved = SavedState::default();
        saved.note_midi(&[0xC0, 7]);
        let later = || Instant::now() + SETTLE;
        for _ in 0..4 {
            saved.note_midi(&[0x90, 60, 100]);
            render(&saved, true, Duration::from_millis(200), 0.2);
            assert!(!saved.refresh_due(later()), "a note is held");
            assert!(matches!(saved.capture_waits_for(later()), Some("held notes")), "held");
            saved.note_midi(&[0x80, 60, 0]);
            render(&saved, true, Duration::from_millis(300), 0.2);
            assert!(!saved.refresh_due(later()), "the note-on's window is open");
            assert!(matches!(saved.capture_waits_for(later()), Some("note-on")), "the note-on's window");
        }

        render(&saved, true, NOTE_QUIET, 0.0);
        assert!(saved.refresh_due(later()), "due once the pattern stopped, the transport still plays");
        assert_eq!(saved.capture_waits_for(later()), None);
        assert!(saved.is_playing(later()), "the transport still counts for the read-back");
        assert_eq!(saved.playing_reason(later()), Some("transport"));

        saved.note_midi(&[0x90, 60, 100]);
        assert_eq!(saved.capture_blocked_by(later()), Some("held notes"), "a held note still blocks");
        assert!(!saved.refresh_due(later()));
        saved.note_midi(&[0x80, 60, 0]);
    }

    /// An engine behind for a capture keeps the changes and waits longer each time in a row: 1 s,
    /// 2 s, 5 s, 10 s, then 30 s at most. A capture taken ends the run; a capture that gave way to
    /// input does not count.
    #[test]
    fn an_engine_behind_is_asked_again_later_each_time() {
        let secs = |s| Duration::from_secs(s);
        assert_eq!(BEHIND_RETRY, [secs(1), secs(2), secs(5), secs(10), secs(30)]);
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let mut now = Instant::now() + SETTLE;
        for (k, wait) in BEHIND_RETRY.iter().chain(&[BEHIND_RETRY[4]]).enumerate() {
            let taken = saved.begin_refresh();
            saved.refresh_ended(Refresh::Behind, taken, now);
            assert_eq!(saved.changes(), taken, "the changes are kept");
            assert!(!saved.refresh_due(now + wait.saturating_sub(Duration::from_millis(1))), "time {k}: held for {wait:?}");
            assert_eq!(saved.capture_waits_for(now + *wait / 2), Some("behind"));
            now += *wait;
            assert!(saved.refresh_due(now), "time {k}: asked again after {wait:?}");
        }
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, now);
        saved.note_change(Change::Patch);
        now += SETTLE;
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Behind, taken, now);
        assert!(saved.refresh_due(now + BEHIND_RETRY[0]), "a capture taken started the run over");
    }

    /// A capture that gave way (the audio queued fell to its floor, or input for the synth came)
    /// is asked again within about a second, once nothing holds it back.
    #[test]
    fn a_capture_that_gave_way_is_asked_again_within_a_second() {
        for outcome in [Refresh::Behind, Refresh::Yielded] {
            let saved = SavedState::default();
            saved.note_change(Change::Patch);
            let now = Instant::now() + SETTLE;
            let taken = saved.begin_refresh();
            saved.refresh_ended(outcome, taken, now);
            assert!(saved.refresh_due(now + Duration::from_secs(1)), "{outcome:?}: asked again");
        }
    }

    /// Changes coming on and on while the engine is behind (a controller's CCs, a user tweaking)
    /// start the waits over once, for the first of them; then the waits grow as before, to 30 s,
    /// so a machine that cannot get ahead is not asked every couple of seconds. A capture taken
    /// ends the run: the first change after the next behind starts it over again.
    #[test]
    fn a_stream_of_changes_while_behind_starts_the_waits_over_once() {
        let saved = SavedState::default();
        let behind = |at: Instant| {
            let taken = saved.begin_refresh();
            saved.refresh_ended(Refresh::Behind, taken, at);
        };
        saved.note_change(Change::Patch);
        let t0 = Instant::now();
        behind(t0);
        behind(t0);
        saved.note_change(Change::Edit);
        assert!(!saved.behind_holds(t0), "the first change starts the waits over");
        for (k, wait) in BEHIND_RETRY.iter().chain(&[BEHIND_RETRY[4]]).enumerate() {
            behind(t0);
            saved.note_change(Change::Edit);
            assert!(saved.behind_holds(t0 + wait.saturating_sub(Duration::from_millis(1))), "time {k}: a later change keeps the {wait:?} wait");
            assert!(!saved.behind_holds(t0 + *wait), "time {k}: never longer");
        }
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, t0);
        behind(t0);
        behind(t0);
        saved.note_change(Change::Edit);
        assert!(!saved.behind_holds(t0), "after a capture taken, the first change starts them over again");
    }

    /// A change while the engine is behind starts the waits over: the newest change is captured as
    /// soon as it has settled and nothing is played, not after the long wait the run had reached.
    #[test]
    fn a_change_while_behind_starts_the_waits_over() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let t0 = Instant::now();
        for _ in 0..4 {
            let taken = saved.begin_refresh();
            saved.refresh_ended(Refresh::Behind, taken, t0);
        }
        assert!(saved.behind_holds(t0 + BEHIND_RETRY[3] / 2), "the fourth wait runs");
        saved.note_change(Change::Patch);
        let settled = Instant::now() + SETTLE;
        assert!(settled < t0 + BEHIND_RETRY[3], "within that wait");
        assert!(saved.refresh_due(settled), "asked once the change has settled");
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Behind, taken, settled);
        assert!(saved.behind_holds(settled + BEHIND_RETRY[0] / 2) && !saved.behind_holds(settled + BEHIND_RETRY[0]), "the first wait again");
    }

    /// A new engine, a BUFFER choice or floor and a host load each void the wait an engine behind
    /// set, and the run of waits starts over from the first.
    #[test]
    fn what_may_get_the_engine_ahead_asks_again_at_once() {
        type Reset<'a> = (&'a str, &'a dyn Fn(&Arc<Hub>));
        let hub = Arc::new(Hub::new());
        let behind = |hub: &Hub, now: Instant| {
            let taken = hub.saved.begin_refresh();
            hub.saved.refresh_ended(Refresh::Behind, taken, now);
        };
        let resets: [Reset<'_>; 4] = [
            ("a new engine", &|hub| hub.saved.engine_started()),
            ("a BUFFER choice", &|hub| hub.set_buffer(crate::buffer::Buffer::Lowest)),
            ("a new floor", &|hub| hub.set_fill_floor(2000)),
            ("a host load", &|hub| MachineState::new(Arc::clone(hub)).set(String::new())),
        ];
        for (what, reset) in resets {
            let now = Instant::now();
            behind(&hub, now);
            behind(&hub, now);
            assert!(hub.saved.behind_holds(now + BEHIND_RETRY[0]), "{what}: the second wait is longer");
            reset(&hub);
            assert!(!hub.saved.behind_holds(now), "{what}: no wait");
            behind(&hub, now);
            assert!(hub.saved.behind_holds(now + BEHIND_RETRY[0] / 2), "{what}: behind again waits");
            assert!(!hub.saved.behind_holds(now + BEHIND_RETRY[0]), "{what}: the first wait again");
        }
        // A reset while a refresh runs: its engine-behind answer holds nothing back.
        let now = Instant::now();
        let taken = hub.saved.begin_refresh();
        hub.saved.forget_behind();
        hub.saved.refresh_ended(Refresh::Behind, taken, now);
        assert!(!hub.saved.behind_holds(now), "reset during the refresh: no wait");
    }

    /// A capture that gave way is logged once a minute at most.
    #[test]
    fn a_capture_that_gave_way_is_logged_once_a_minute() {
        let saved = SavedState::default();
        let now = Instant::now();
        assert!(saved.log_yield(now));
        assert!(!saved.log_yield(now + YIELD_RETRY));
        assert!(saved.log_yield(now + YIELD_LOG_EVERY));
    }

    /// A capture that gave way keeps its changes and is tried again after `YIELD_RETRY`.
    #[test]
    fn a_capture_that_gave_way_is_tried_again() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let now = Instant::now() + SETTLE;
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Yielded, taken, now);
        assert_eq!(saved.changes(), taken, "the changes are kept");
        assert!(!saved.refresh_due(now + YIELD_RETRY / 2));
        assert_eq!(saved.capture_waits_for(now + YIELD_RETRY / 2), Some("yielded"));
        assert!(saved.refresh_due(now + YIELD_RETRY), "tried again");
    }

    /// Silence is processed silent audio: wall time alone ends no sound, and a sounding block
    /// starts the silence over.
    #[test]
    fn silence_is_processed_silent_audio() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let long = Instant::now() + Duration::from_hours(1);
        render(&saved, false, BLOCK, 0.5);
        assert!(saved.is_playing(long), "an hour of wall time and no audio: still sounding");
        render(&saved, false, Duration::from_millis(200), 0.0);
        render(&saved, false, BLOCK, 0.5);
        render(&saved, false, Duration::from_millis(200), 0.0);
        assert!(saved.is_playing(long), "a sounding block started the silence over");
        render(&saved, false, Duration::from_millis(100), 0.0);
        assert!(!saved.is_playing(long), "SOUND_QUIET of silent audio since the last sound");
        saved.note_output(f32::NAN);
        assert!(saved.is_playing(long), "a NaN swing is sound");
    }

    /// A fast offline bounce (large blocks at another rate, all at one wall-clock instant) reads
    /// exactly as the same audio played in real time (small blocks, a block's length apart): the
    /// guards are measured in processed audio. Compared at every 2048 frames at 48 kHz.
    #[test]
    fn a_fast_offline_bounce_reads_as_real_time() {
        let realtime = SavedState::default();
        let bounce = SavedState::default();
        let t0 = Instant::now();
        let step = Duration::from_secs_f64(512.0 / 48_000.0);
        let mut at = t0;
        let mut last = t0;
        let mut reasons = Vec::new();
        // In 2048-frame steps at 48 kHz (42.7 ms): the transport plays, then a note, then its
        // release sounds, then silence.
        for i in 0..200u32 {
            let playing = i < 20;
            let sounding = (20..40).contains(&i);
            if i == 20 {
                realtime.note_midi(&[0x90, 60, 100]);
                bounce.note_midi(&[0x90, 60, 100]);
            }
            if i == 30 {
                realtime.note_midi(&[0x80, 60, 0]);
                bounce.note_midi(&[0x80, 60, 0]);
            }
            let swing = if sounding { 0.2 } else { 0.0 };
            for _ in 0..4 {
                realtime.note_block(playing, 512, 48_000.0, at);
                realtime.note_output(swing);
                last = at;
                at += step;
            }
            bounce.note_block(playing, 4096, 96_000.0, t0);
            bounce.note_output(swing);
            // Each read as the block ends.
            let reason = realtime.playing_reason(last);
            assert_eq!(bounce.playing_reason(t0), reason, "step {i}");
            reasons.push(reason);
        }
        // Each guard held where it should: the held note until its note-off (step 30), the note-on
        // for NOTE_QUIET of audio after its step (20) began, through step 65; the release sound
        // (to step 39) ends within that.
        assert_eq!(reasons[19], Some("transport"));
        assert_eq!(reasons[25], Some("held notes"));
        assert_eq!(reasons[35], Some("note-on"));
        assert_eq!(reasons[65], Some("note-on"));
        assert_eq!(reasons[66], None, "NOTE_QUIET of audio after the note-on");
        assert!(reasons[66..].iter().all(Option::is_none), "nothing after");
        realtime.note_change(Change::Edit);
        bounce.note_change(Change::Edit);
        let quiet = Instant::now() + SETTLE;
        assert!(bounce.refresh_due(quiet) && realtime.refresh_due(quiet), "both due once settled");
    }

    /// A host load empties the change log, and a refresh running across the load puts back none of
    /// what it took: those changes were the replaced machine's.
    #[test]
    fn a_host_load_empties_the_change_log() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let taken = saved.begin_refresh();
        saved.note_change(Change::Patch);
        assert_eq!(saved.clear_changes_for_load(), Change::Patch.bit());
        saved.refresh_ended(Refresh::Busy, taken, Instant::now() + SETTLE);
        assert_eq!(saved.changes(), 0, "the replaced machine's changes are gone");

        // Without a load between, a busy refresh puts its changes back.
        saved.note_change(Change::Edit);
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::NotReady, taken, Instant::now() + SETTLE);
        assert_eq!(saved.changes(), Change::Edit.bit());
    }

    /// A flush begun before the last change settled (the editor closed right after an edit) may
    /// predate the edit's effect: the change stays logged, and the refresher captures it again.
    #[test]
    fn a_capture_before_the_change_settled_keeps_it_logged() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let now = Instant::now();
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, now);
        assert_eq!(saved.changes(), Change::Edit.bit(), "taken before it settled: still logged");
        assert!(saved.refresh_due(now + SETTLE), "captured again once settled");
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, now + SETTLE);
        assert_eq!(saved.changes(), 0, "a settled capture covers it");
    }

    /// The editor's close flushes a change only while the synth is not playing; a deactivation
    /// parks the plugin first, and a parked plugin plays nothing, so its flush runs.
    #[test]
    fn a_flush_waits_for_playing_to_stop_unless_parked() {
        let hub = Arc::new(Hub::new());
        assert!(!hub.flush_allowed(), "nothing changed");
        hub.saved.note_change(Change::Edit);
        hub.saved.note_midi(&[0x90, 60, 100]);
        hub.saved.note_block(true, 512, 48_000.0, Instant::now());
        assert!(!hub.flush_allowed(), "the editor closes while the synth plays: refused");
        hub.park_for(Duration::from_mins(1));
        assert!(hub.flush_allowed(), "parked: allowed");
        hub.saved.stop();
        assert!(!hub.flush_allowed(), "stopping: refused");
        hub.stop();
    }

    /// While a flow runs the engine answers busy: the last good delta stays the saved one, the
    /// change stays logged, the refresh is tried again after [`BUSY_RETRY`], and once the flow has
    /// ended the change is saved. A change made during a refresh stays logged after it.
    #[test]
    fn a_busy_answer_keeps_the_last_delta_and_saves_the_change_after_the_flow() {
        let saved = SavedState::default();
        saved.store(&[1, 2, 3]);
        let good = saved.text();
        saved.note_change(Change::Disk);
        let t0 = Instant::now() + SETTLE;
        assert!(saved.refresh_due(t0));

        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Busy, taken, t0);
        assert_eq!(saved.text(), good, "the last good delta is still the saved one");
        assert_eq!(saved.changes(), Change::Disk.bit(), "the change is still to be saved");
        assert!(!saved.refresh_due(t0 + Duration::from_secs(1)), "not asked again at once");

        let retry = t0 + BUSY_RETRY;
        assert!(saved.refresh_due(retry), "asked again after BUSY_RETRY");
        let taken = saved.begin_refresh();
        saved.note_change(Change::Edit);
        saved.refresh_ended(Refresh::Busy, taken, retry);
        assert_eq!(saved.changes(), Change::Disk.bit() | Change::Edit.bit(), "both are still to be saved");

        // The flow has ended: the next attempt gets a delta, which becomes the saved state. An
        // edit made during that capture stays logged.
        let after = retry + BUSY_RETRY;
        assert!(saved.refresh_due(after));
        let taken = saved.begin_refresh();
        saved.note_change(Change::Edit);
        saved.store(&[4, 5, 6]);
        saved.refresh_ended(Refresh::Taken(StateTiming::default()), taken, after);
        assert_eq!(*saved.text(), encode_base64(&[4, 5, 6]));
        assert_eq!(saved.changes(), Change::Edit.bit(), "the change made during the capture");
    }

    /// A failed refresh keeps its changes and is not asked again within [`FAILED_RETRY`].
    #[test]
    fn a_failed_refresh_waits_out_the_retry() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let t0 = Instant::now() + SETTLE;
        let taken = saved.begin_refresh();
        saved.refresh_ended(Refresh::Failed, taken, t0);
        assert_eq!(saved.changes(), Change::Patch.bit());
        assert!(!saved.refresh_due(t0 + Duration::from_secs(10)));
        assert!(saved.refresh_due(t0 + FAILED_RETRY));
    }

    #[test]
    fn a_saved_delta_is_served_as_encoded_text() {
        let saved = SavedState::default();
        assert!(saved.text().is_empty());
        saved.store(&[1, 2, 3, 4]);
        assert_eq!(*saved.text(), encode_base64(&[1, 2, 3, 4]));
    }

    /// The clock stamp [`SavedState::note_change`] writes for `at`.
    fn stamp(at: Instant) -> u64 {
        ns_since_epoch(at).saturating_add(1)
    }

    /// A preset read is due a [`SETTLE`] after the last change, not before.
    #[test]
    fn preset_read_due_a_settle_after_the_last_change() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let t0 = Instant::now();
        assert!(!saved.preset_due(t0 + Duration::from_millis(900)), "not settled yet");
        assert!(saved.preset_due(t0 + SETTLE), "due a second after the edit");
    }

    /// Changes that keep coming do not hold a preset read back past [`PRESET_CAP`] after the first
    /// change not yet read: the read is due although the last change is 0.1 s old.
    #[test]
    fn preset_read_due_after_cap_even_while_changes_continue() {
        let saved = SavedState::default();
        saved.note_change(Change::Edit);
        let t0 = Instant::now();
        saved.preset_first.store(stamp(t0), Ordering::Relaxed);
        // An edit every 0.3 s, the last at 2.9 s: 0.1 s old at 3.0 s.
        for ms in (200..=2900).step_by(300) {
            saved.preset_last.store(stamp(t0 + Duration::from_millis(ms)), Ordering::Relaxed);
        }
        assert!(!saved.preset_due(t0 + Duration::from_millis(2950)), "cap not reached yet");
        assert!(saved.preset_due(t0 + PRESET_CAP), "due at the cap, last change still recent");
    }

    /// A held note and a playing transport do not hold a preset read back: it is due a settle
    /// after the change all the same.
    #[test]
    fn preset_read_ignores_held_notes_and_the_transport() {
        let saved = SavedState::default();
        saved.note_midi(&[0x90, 60, 100]);
        saved.note_block(true, 64, 48_000.0, Instant::now());
        saved.note_midi(&[0xC0, 7]);
        let t0 = Instant::now();
        assert_eq!(saved.held_notes(), 1);
        assert!(saved.preset_due(t0 + SETTLE), "playing and a note held do not wait for quiet");
    }

    /// A preset read that failed is due again: the read took the pending stamp, and putting it
    /// back makes the read due once settled.
    #[test]
    fn a_failed_preset_read_is_due_again() {
        let saved = SavedState::default();
        saved.note_change(Change::Patch);
        let t0 = Instant::now();
        assert!(!saved.preset_due(t0 + Duration::from_millis(100)));
        let taken = saved.begin_preset_read();
        assert_ne!(taken, 0, "the read took the stamp of the first change");
        assert!(!saved.preset_due(t0 + Duration::from_hours(1)), "taken, so not due");
        saved.preset_read_failed(taken);
        assert!(saved.preset_due(t0 + SETTLE), "due again once settled, after the failure");
    }

    /// A controller or any other change never makes a preset read due: a sustain pedal or a mod
    /// wheel must not ask the engine for a preset every second. The full capture still saves them.
    #[test]
    fn controllers_and_other_changes_do_not_make_a_preset_read_due() {
        let saved = SavedState::default();
        saved.note_change(Change::Controller);
        saved.note_change(Change::Other);
        let later = Instant::now() + Duration::from_hours(1);
        assert!(!saved.preset_due(later), "no preset read for a controller or another change");
        assert_eq!(saved.begin_preset_read(), 0, "no first change is pending for a read");
        assert_ne!(saved.changes() & Change::Controller.bit(), 0, "the full capture still logs it");
    }

    /// A controller does not delay a preset read past its settle: the settle waits for patch, edit,
    /// `SysEx` and disk changes only.
    #[test]
    fn a_controller_does_not_delay_a_preset_read_past_its_settle() {
        let saved = SavedState::default();
        let t0 = Instant::now();
        saved.preset_first.store(stamp(t0), Ordering::Relaxed);
        saved.preset_last.store(stamp(t0), Ordering::Relaxed);
        // A controller 0.1 s before the settle is over.
        saved.last_change.store(stamp(t0 + Duration::from_millis(900)), Ordering::Relaxed);
        assert!(saved.preset_due(t0 + SETTLE + Duration::from_millis(50)), "due a settle after the edit");
    }

    /// Only a patch, an edit and a `SysEx` message count as patch inputs; a controller, the disk
    /// and anything else do not.
    #[test]
    fn only_patch_edit_and_sysex_count_as_patch_inputs() {
        let saved = SavedState::default();
        assert_eq!(saved.patch_inputs(), 0);
        for change in [Change::Controller, Change::Disk, Change::Other] {
            saved.note_change(change);
            assert_eq!(saved.patch_inputs(), 0, "{change:?} is not a patch input");
        }
        for (change, count) in [(Change::Patch, 1), (Change::Edit, 2), (Change::SysEx, 3)] {
            saved.note_change(change);
            assert_eq!(saved.patch_inputs(), count, "{change:?} is a patch input");
        }
    }
}
