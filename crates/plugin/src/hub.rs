//! The engine slot shared by the plugin (audio thread and lifecycle) and the editor (GUI thread).
//!
//! Three parties touch the engine, and none of them waits for another:
//!
//! - The **slot** mutex holds the engine handle. Only the plugin's lifecycle and the GUI take it;
//!   the audio thread never does.
//! - The **handoff** mutex carries a freshly started [`AudioPort`] from the lifecycle or GUI thread
//!   to the audio thread, and the port it replaces back again. The audio thread only ever
//!   `try_lock`s it and keeps the port it already has when that fails, so a restart never silences
//!   the block or loses its MIDI. Ports are dropped on the lifecycle thread, never on the audio
//!   thread.
//! - The audio thread owns the live [`AudioPort`] outright (see `lib.rs`).
//!
//! Lifetime: the engine belongs to one plugin instance. It is stopped when the instance is dropped,
//! and when the host deactivates the instance and does not activate it again within
//! [`PARK_GRACE`] (see [`Hub::park`]). A parked engine is not logged. Its newest state is kept, so
//! the next start restores it. Every helper thread the instance starts is joined before its drop
//! returns (see `helpers` and [`Hub::stop`]), because the host may unload the library right after.
//!
//! The engine answers flows, and disk requests, through one queue each, in the order they were
//! sent. The editor and the hub's own work on the work copy (the rebuild, the read-back) both send
//! them, so the hub keeps who sent each and hands every answer to its sender (see [`Owner`]).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use vxt_engine::disk::{DiskRequest, DiskResult, DiskTarget};
use vxt_engine::flow::{FlowRequest, FlowResult};
use vxt_engine::p00::{PatchFile, PatchLoadResult};
use vxt_engine::patch_save::{PatchSave, PatchSaveResult};
use vxt_engine::patchbay::PatchSlot;
use vxt_engine::{
    AudioPort, CardFileResult, CardMode, CardStatus, Config, Engine, EngineHandle, LoadHold, LoadMute, Options,
    PanelInput, RestoreReport, StateRequester, Stats, Status, SynthCatalog, SynthState,
};

use crate::analyzer::tap::Tap;
use crate::config;
use crate::state::Change;
use crate::helpers::Helpers;
use crate::card_work::CardWorkState;
use crate::preset::PresetState;
use crate::state::SavedState;
use crate::work_copy::{SampleStore, WorkCopyState};
use crate::xmod::Seat;

/// How long a deactivated plugin keeps its engine before the engine is stopped. A host that
/// activates the instance again within this time gets the running engine back, without a boot.
pub const PARK_GRACE: Duration = Duration::from_secs(5);

/// The longest one mute may last, counted from when it began. The editor asks for more while a
/// random patch is written, and the output must not stay muted for good if it keeps asking.
const MUTE_CAP: Duration = Duration::from_secs(30);

/// A duration in nanoseconds, saturating.
fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Engine handle and what the editor needs to describe it.
#[derive(Default)]
struct Slot {
    package: Option<PathBuf>,
    /// The V-Card the hub should run: the one the project or the editor chose. A running engine may
    /// still run another card until it is restarted; see `engine_card`.
    card: CardMode,
    /// The card the engine in `engine` was started with.
    engine_card: CardMode,
    engine: Option<EngineHandle>,
    error: Option<String>,
    /// The project's PC card image file: the card the next engine start inserts and the project
    /// saves (see [`Hub::pc_card_path`]). Only an eject, or a card that went in, changes it; a card
    /// that could not go in (its drive not mounted, its file held by another instance) stays the
    /// project's card, so a save does not drop it.
    pc_card: Option<PathBuf>,
}

impl Slot {
    /// Bring `pc_card` up to date with the running engine's card slot (see [`wanted_pc_card`]).
    fn note_pc_card(&mut self) -> Option<PathBuf> {
        if let Some(engine) = &self.engine
            && matches!(engine.status(), Status::Ready { .. })
        {
            self.pc_card = wanted_pc_card(self.pc_card.take(), &engine.card_status());
        }
        self.pc_card.clone()
    }
}

/// The project's card after looking at the engine's slot: the card in the slot once no card
/// operation is under way, and otherwise the card the project had. An empty slot does not clear
/// it: only an eject does (see [`Hub::eject_pc_card`]).
fn wanted_pc_card(wanted: Option<PathBuf>, status: &CardStatus) -> Option<PathBuf> {
    match &status.path {
        Some(path) if !status.busy => Some(path.clone()),
        _ => wanted,
    }
}

/// Who sent a flow or a disk request, so its answer reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The editor (the SOUNDS tab), and tests that drive the hub as it does.
    Editor,
    /// The hub's own work on the work copy, run by the refresher: the rebuild, the read-back.
    Hub,
    /// The preset apply, run by the refresher (see `preset`).
    Preset,
}

/// The answers of one kind (flows, or disk requests) of the engine of `generation`, by sender:
/// the senders in the order their requests went, and the answers already taken from the engine
/// that their sender has not taken yet. A replaced engine's are forgotten with it.
struct Routed<T> {
    generation: u64,
    owners: VecDeque<Owner>,
    editor: VecDeque<T>,
    hub: VecDeque<T>,
    preset: VecDeque<T>,
}

impl<T> Default for Routed<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            owners: VecDeque::new(),
            editor: VecDeque::new(),
            hub: VecDeque::new(),
            preset: VecDeque::new(),
        }
    }
}

impl<T> Routed<T> {
    /// Start over when the engine is another one.
    fn sync(&mut self, generation: u64) {
        if generation != self.generation {
            *self = Self { generation, ..Self::default() };
        }
    }

    /// Whether a request decided for the engine of `expected` (any engine with `None`) may go to
    /// the engine of `generation`, the one running now.
    fn admit(&mut self, generation: u64, expected: Option<u64>) -> bool {
        self.sync(generation);
        expected.is_none_or(|g| g == generation)
    }

    /// `owner` sent a request.
    fn sent(&mut self, owner: Owner) {
        self.owners.push_back(owner);
    }

    /// The engine's next answer: it belongs to the oldest request without one. An answer with no
    /// request known is dropped: handing it to either sender would pair it with a request it does
    /// not answer.
    fn arrived(&mut self, answer: T) {
        match self.owners.pop_front() {
            Some(Owner::Editor) => self.editor.push_back(answer),
            Some(Owner::Hub) => self.hub.push_back(answer),
            Some(Owner::Preset) => self.preset.push_back(answer),
            None => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: dropped an engine answer with no request known for it");
                }
            }
        }
    }

    /// The oldest answer for `owner`.
    fn take(&mut self, owner: Owner) -> Option<T> {
        match owner {
            Owner::Editor => self.editor.pop_front(),
            Owner::Hub => self.hub.pop_front(),
            Owner::Preset => self.preset.pop_front(),
        }
    }
}

/// One engine as [`Hub::engine_view`] read it: its generation, card and restore report together,
/// so a decision made from them is about that engine and no other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngineView {
    pub generation: u64,
    pub card: Option<CardMode>,
    pub report: Option<RestoreReport>,
}

/// Why the engine is (re)started, for the rebuild of the work copy and the restore of a card's
/// record: the first start after the host loads a state, and a V-Card switch, may put the saved
/// work back (see `work_copy` and `card_work`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Start {
    /// For the host: its saved state, or the plugin's activation.
    Host,
    /// The user switched the V-Card (the saved state is not applied; the card's own saved work is).
    Card,
    /// The user chose another package.
    Package,
    /// Reset to factory (no saved state).
    Reset,
}

/// Ports moving between the lifecycle and the audio thread. See the module docs.
#[derive(Default)]
struct Handoff {
    /// The port the audio thread should switch to at its next block.
    incoming: Option<AudioPort>,
    /// The port the audio thread switched away from. Dropped by the lifecycle thread.
    retired: Option<AudioPort>,
}

/// Engine state as the editor shows it. Taken under the lock, so the values are consistent.
pub struct Snapshot {
    /// The package the engine runs (or is starting with), if any.
    pub package: Option<PathBuf>,
    /// Worker status. `None` when no engine is running.
    pub status: Option<Status>,
    /// Why the engine could not be started, if it could not.
    pub error: Option<String>,
    /// Counters since the engine started.
    pub stats: Option<Stats>,
}

/// Shared engine state. Created once per plugin instance and cloned into the editor.
pub struct Hub {
    slot: Mutex<Slot>,
    handoff: Mutex<Handoff>,
    /// Whether the editor is open and wants the engine to publish its synth state.
    editor_open: AtomicBool,
    /// Bumped whenever the engine is replaced, so the editor can re-send its panel state.
    generation: AtomicU64,
    /// The generation of the engine the newest reset replaces ([`NO_RESET`] before any reset).
    /// Set before the reset clears the work copy, so a capture of that engine is not kept from
    /// then on (see [`Hub::replaced_by_reset`]).
    reset_replaces: AtomicU64,
    /// Latency reported to the host, in milliseconds, as `f32` bits.
    latency_ms: AtomicU32,
    /// The BUFFER choice and the host block's floor under it (see `buffer`).
    buffer: crate::buffer::Setting,
    /// The most engine frames one host callback takes, as the audio side last said (see
    /// `VxtEmulator::host_pull`): an engine started later begins with it. Zero before `initialize`.
    host_pull: AtomicUsize,
    /// Set by the editor's PANIC key; the audio thread sends all-notes-off and clears it.
    all_notes_off: AtomicBool,
    /// The value last sent on each analog panel channel, plus one; zero for none yet. The editor
    /// sends every channel again to each new engine: a value already sent is no change to save
    /// (see [`Hub::panel_input`]).
    analog_sent: [AtomicU32; ANALOG_CHANNELS],
    /// The saved state: the newest delta, the one waiting for the next start, the refresher's
    /// bookkeeping. See `state`.
    pub(crate) saved: SavedState,
    /// The output copy for the HD ANALYZER page, written only while the editor holds a lease.
    pub(crate) analyzer: Tap,
    /// The notes and controllers the host plays, copied for the ARP page while it records. See
    /// `record_feed`.
    pub(crate) record: crate::record_feed::RecordFeed,
    /// The work copy: the sample store, the saved text, the pin, the rebuild and the read-back.
    /// See `work_copy`.
    pub(crate) work: WorkCopyState,
    /// The preset: the selected patch and its edits, read after each change. See `preset`.
    pub(crate) preset: PresetState,
    /// The saved record of each V-Card's user patches. See `card_work`.
    pub(crate) card_work: CardWorkState,
    /// The card read's timing and last read. See `card_work`.
    pub(crate) card_read: crate::card_work::CardReadState,
    /// The restore of a card's record at a card engine's start, and its note. See `card_work`.
    pub(crate) card_restore: crate::card_work::CardRestoreState,
    /// The engine's flow answers, and its disk answers, by sender (see [`Owner`]). Taken before
    /// the slot, never after it.
    flows: Mutex<Routed<FlowResult>>,
    disks: Mutex<Routed<DiskResult>>,
    /// Set while the host has deactivated the plugin and the engine is kept only for the grace
    /// period. Cleared by any engine change or activation.
    parked: AtomicBool,
    /// Bumped by every park and unpark, so a pending release knows whether it was superseded.
    park_generation: AtomicU64,
    /// Origin of the mute clock: the mute times below are nanoseconds since this instant.
    mute_epoch: Instant,
    /// When the current mute lapses, in mute-clock nanoseconds. Zero when none was ever requested.
    mute_deadline_ns: AtomicU64,
    /// When the current mute began, in mute-clock nanoseconds. The 30 s cap counts from here.
    mute_begin_ns: AtomicU64,
    /// Set by the audio thread while the output is fully muted.
    mute_acknowledged: AtomicBool,
    /// Held while anything loads: an engine start, a flow, a `.p00` or `.syx` load, a PC card
    /// operation (see `vxt_engine::load_mute`). Every engine this hub starts shares it. Unlike the
    /// random-patch mute it has no cap: it ends when the load ends, and every hold is dropped with
    /// the engine or thread that keeps it.
    load_mute: LoadMute,
    /// The synth's place in XMOD, and the engine's end of its cables. Every engine this hub starts gets them in turn.
    pub(crate) xmod: Seat,
    patchbay: PatchSlot,
    /// Every helper thread this instance starts (refresher, park, flush, perf log, engine stops),
    /// joined by [`Hub::stop`]. See `helpers`.
    pub(crate) helpers: Helpers,
    /// A step a test runs once at a named point of a host load or a reset (tests only).
    #[cfg(test)]
    point: Mutex<Option<(&'static str, TestStep)>>,
    /// The snapshot cache the engines of this hub use instead of the application support folder's,
    /// so a test against the firmware writes nothing there (tests only).
    #[cfg(test)]
    pub(crate) cache: Mutex<Option<PathBuf>>,
}

/// The panel's analog channels (see `vxt_engine::PanelInput::Analog`).
const ANALOG_CHANNELS: usize = 32;

/// [`Hub::reset_replaces`] before any reset: no engine has this generation.
const NO_RESET: u64 = u64::MAX;

/// A step [`Hub::at_point`] runs (tests only).
#[cfg(test)]
type TestStep = Box<dyn Fn(&Hub) + Send>;

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    #[must_use]
    pub fn new() -> Self {
        let xmod = Seat::default();
        Self {
            slot: Mutex::new(Slot::default()),
            handoff: Mutex::new(Handoff::default()),
            editor_open: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            reset_replaces: AtomicU64::new(NO_RESET),
            latency_ms: AtomicU32::new(0),
            buffer: crate::buffer::Setting::new(),
            host_pull: AtomicUsize::new(0),
            all_notes_off: AtomicBool::new(false),
            analog_sent: std::array::from_fn(|_| AtomicU32::new(0)),
            analyzer: Tap::new(),
            record: crate::record_feed::RecordFeed::new(),
            saved: {
                // Start the saved state's clock here, not on the audio thread's first MIDI message.
                crate::state::epoch();
                SavedState::default()
            },
            work: WorkCopyState::default(),
            preset: PresetState::default(),
            card_work: CardWorkState::default(),
            card_read: crate::card_work::CardReadState::default(),
            card_restore: crate::card_work::CardRestoreState::default(),
            flows: Mutex::new(Routed::default()),
            disks: Mutex::new(Routed::default()),
            parked: AtomicBool::new(false),
            park_generation: AtomicU64::new(0),
            mute_epoch: Instant::now(),
            mute_deadline_ns: AtomicU64::new(0),
            mute_begin_ns: AtomicU64::new(0),
            mute_acknowledged: AtomicBool::new(false),
            load_mute: LoadMute::new(),
            patchbay: xmod.slot(),
            xmod,
            helpers: Helpers::default(),
            #[cfg(test)]
            point: Mutex::new(None),
            #[cfg(test)]
            cache: Mutex::new(None),
        }
    }

    /// Start the engine for `package` and `card` unless it already runs that exact combination.
    pub fn ensure_package(&self, package: &Path) {
        let card = self.lock_slot().card;
        self.ensure_package_and_card(package, card);
    }

    /// Start the engine for `package` and `card` unless it already runs both.
    pub fn ensure_package_and_card(&self, package: &Path, card: CardMode) {
        self.unpark();
        if !self.runs_package_and_card(package, card) {
            self.set_package_and_card(package, card, Start::Host);
        }
    }

    /// Whether an engine runs `package` on `card`.
    fn runs_package_and_card(&self, package: &Path, card: CardMode) -> bool {
        let slot = self.lock_slot();
        slot.package.as_deref() == Some(package) && slot.engine_card == card && slot.engine.is_some()
    }

    /// Record the V-Card to run, without restarting the engine. A running engine keeps its card
    /// until the next start: a restore offered with the project restarts it on this card, and so
    /// does [`Hub::ensure_package_and_card`].
    pub fn prefer_card(&self, card: CardMode) {
        self.lock_slot().card = card;
    }

    /// Switch the active V-Card (`V-Synth 2.0`, `VC-1 D-50`, or `VC-2 Vocal Designer`).
    /// Restarts the engine with the selected card's cached boot snapshot if a package is active and
    /// the running engine is on another card.
    pub fn set_card(&self, card: CardMode) {
        let pkg = {
            let mut slot = self.lock_slot();
            slot.card = card;
            match &slot.package {
                Some(package) if slot.engine.is_none() || slot.engine_card != card => Some(package.clone()),
                _ => None,
            }
        };
        if let Some(package) = pkg {
            // The card being left: its patch work is read once more, before its engine goes.
            self.keep_last_card_read();
            // Another machine: captured once its engine is ready. Logged before the start: the
            // new engine runs its fresh boot, unchanged (see `SavedState::engine_changed`).
            self.saved.note_change(Change::Other);
            // Do not apply a saved delta from a different card OS onto the newly chosen card.
            self.set_package_and_card(&package, card, Start::Card);
        }
    }

    /// The V-Card the hub should run (see [`Hub::prefer_card`]).
    #[must_use]
    pub fn card(&self) -> CardMode {
        self.lock_slot().card
    }

    /// Replace the engine with one that runs `package` on the current card: the user chose a
    /// package.
    pub fn set_package(&self, package: &Path) {
        let card = self.lock_slot().card;
        // Another machine: captured once its engine is ready. Logged before the start: the new
        // engine runs its fresh boot, unchanged (see `SavedState::engine_changed`).
        self.saved.note_change(Change::Other);
        self.set_package_and_card(package, card, Start::Package);
    }

    /// The host loaded no machine state: the factory state, on the card restored just before it
    /// (`card` sorts before `machine-state`: the host restores fields in key order, see
    /// [`Hub::prefer_card`]). Nothing waits for the next start and nothing is saved.
    ///
    /// With no engine (not activated yet, or released after a deactivation) nothing is started:
    /// the next activation boots fresh, and an engine started here would never be released. An
    /// engine that runs that package and card from a fresh boot, `untouched` since (no change
    /// made to it, captured or not), already runs the factory state and is kept: the first load
    /// of a session finds the engine the activation just booted. It is the load's start, so a work
    /// copy that follows is rebuilt into it as into a new one. Any other engine starts again from
    /// a fresh boot, so the preset takes effect.
    ///
    /// A parked plugin (deactivated, within the grace) stays parked: its release is not cancelled
    /// and nothing is started. An engine that runs the factory state is kept until the release;
    /// any other goes now, as the release would let it go but keeping nothing, so the next
    /// activation boots fresh.
    pub(crate) fn load_factory_state(&self, untouched: bool) {
        let fresh = untouched && self.saved.runs_fresh_boot();
        self.saved.set_factory();
        let Some(package) = self.package() else { return };
        if !self.has_engine() {
            return;
        }
        let card = self.card();
        if fresh && self.runs_package_and_card(&package, card) {
            self.work_started(self.generation(), card, Start::Host);
        } else if self.is_parked() {
            let engine = {
                let mut slot = self.lock_slot();
                slot.note_pc_card();
                slot.engine.take()
            };
            if let Some(engine) = engine {
                self.stop_in_background(engine);
            }
        } else {
            self.set_package_and_card(&package, card, Start::Host);
        }
    }

    /// Restart the engine on `package` and the current card for the state the host gave.
    pub(crate) fn restart_for_host(&self, package: &Path) {
        let card = self.lock_slot().card;
        self.set_package_and_card(package, card, Start::Host);
    }

    /// Replace the engine with one that runs `package` and `card`. The old engine is stopped on a
    /// helper thread, because joining its worker can take a while. The audio thread switches to the
    /// new port at its next block, without losing MIDI on the way. A card switch and a reset do
    /// not apply the state waiting for the next start.
    fn set_package_and_card(&self, package: &Path, card: CardMode, why: Start) {
        // The plugin is being dropped: no engine is started any more.
        if self.saved.is_stopping() {
            return;
        }
        // The output fades out before the old engine goes, and stays muted until the new engine's
        // own start hold (taken in `Engine::start`) has taken over.
        let _restart = self.hold_load_mute();
        self.unpark();
        let (old, pc_card, generation) = {
            let mut slot = self.lock_slot();
            slot.package = Some(package.to_path_buf());
            slot.card = card;
            slot.error = None;
            // The new engine takes over the card; it waits for the old one to release the file.
            let pc_card = slot.note_pc_card();
            // The generation changes with the engine, under the slot lock: whoever holds the lock
            // and sees an engine sees that engine's generation.
            let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
            // The new engine runs what it starts from: no change made to it yet.
            self.saved.engine_started();
            (slot.engine.take(), pc_card, generation)
        };
        self.work_started(generation, card, why);
        // The port the audio thread last retired is no longer needed; drop it here, not there.
        let retired = self.lock_handoff().retired.take();
        drop(retired);
        if let Some(old) = old {
            self.stop_in_background(old);
        }

        let pending = self.saved.take_pending();
        let restore = if matches!(why, Start::Card | Start::Reset) { None } else { pending };
        let host_pull = self.host_pull.load(Ordering::Relaxed);
        // The folder the boot snapshots are cached in; a test may give its own.
        #[cfg(test)]
        let cache = lock(&self.cache).clone().or_else(config::cache_dir);
        #[cfg(not(test))]
        let cache = {
            config::prune_other_caches();
            config::cache_dir()
        };
        let started = match cache {
            Some(cache) => Self::start(package, card, &cache, restore, (self.fill_frames(), host_pull), pc_card, (self.load_mute.clone(), self.patchbay.clone())),
            None => Err("no application support folder for the snapshot cache".to_owned()),
        };
        match started {
            Ok(mut handle) => {
                handle.set_state_publishing(self.editor_open.load(Ordering::Relaxed));
                let audio = handle.take_audio();
                let mut slot = self.lock_slot();
                if self.saved.is_stopping() {
                    drop(slot);
                    self.stop_in_background(handle);
                    return;
                }
                let displaced = slot.engine.replace(handle);
                slot.engine_card = card;
                if let Some(audio) = audio {
                    self.offer_audio(audio);
                }
                drop(slot);
                if let Some(displaced) = displaced {
                    self.stop_in_background(displaced);
                }
            }
            Err(e) => {
                self.lock_slot().error = Some(e);
            }
        }
    }

    /// The host deactivated the plugin. The engine keeps running for [`PARK_GRACE`], and is then
    /// stopped unless the plugin is activated again first. Its newest state is kept for the next
    /// start. A plugin the host has parked but never destroys therefore holds no engine for good.
    pub fn park(self: &Arc<Self>) {
        self.park_for(PARK_GRACE);
    }

    pub(crate) fn park_for(self: &Arc<Self>, grace: Duration) {
        if self.saved.is_stopping() {
            return;
        }
        self.parked.store(true, Ordering::Release);
        let generation = self.park_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let weak = Arc::downgrade(self);
        let signal = self.helpers.signal();
        // Refused once the hub has stopped: then there is no engine left to release.
        let _ = self.helpers.spawn("vxt-park", move || {
            // A stop wakes the wait at once: the plugin is being destroyed, nothing is released.
            if signal.sleep(grace)
                && let Some(hub) = weak.upgrade()
            {
                hub.release_if_parked(generation);
            }
        });
    }

    /// Stop the engine if the park `generation` is still the current one. Runs on the park thread.
    fn release_if_parked(&self, generation: u64) {
        if self.park_generation.load(Ordering::Acquire) != generation || self.saved.is_stopping() {
            return;
        }
        // A rebuild that answered while the plugin was parked is finished first (the refresher
        // does not tend then): the refresh below then keeps the rebuilt machine. Left running,
        // the guard would keep nothing, the engine holding the work would go, and the next start
        // would rebuild it all again.
        self.take_rebuild_answer();
        // Take the newest state while the engine still runs, if it changed since the last delta.
        if self.saved.is_dirty() {
            self.run_refresh(Instant::now());
        }
        let engine = {
            let mut slot = self.lock_slot();
            if self.park_generation.load(Ordering::Acquire) != generation {
                return;
            }
            self.saved.keep_newest_for_restart();
            slot.note_pc_card();
            slot.engine.take()
        };
        drop(engine);
    }

    /// Cancel a pending release: the plugin is active, or its engine is being replaced.
    fn unpark(&self) {
        self.parked.store(false, Ordering::Release);
        self.park_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the host has deactivated the plugin and the engine is only kept for the grace period.
    pub(crate) fn is_parked(&self) -> bool {
        self.parked.load(Ordering::Acquire)
    }

    fn start(
        package: &Path,
        card: CardMode,
        cache: &Path,
        restore: Option<Vec<u8>>,
        (fill, host_pull_frames): (usize, usize),
        pc_card: Option<PathBuf>,
        (load_mute, patchbay): (LoadMute, PatchSlot),
    ) -> Result<EngineHandle, String> {
        // `host_pull_frames`: the host's pull as last said (zero before `initialize`: no capture
        // pauses the new engine until the audio side says it).
        let options = Options { target_fill_frames: fill, host_pull_frames, ..Options::default() };
        let config = Config { card, options, restore, pc_card, load_mute, patchbay: Some(patchbay), ..Config::new(package, cache) };
        Engine::start(config).map_err(|e| format!("could not start the engine thread: {e}"))
    }

    /// The PC card image file in the slot: the running engine's card, or while a card operation is
    /// under way (or no engine runs) the file last asked for. Saved with the project.
    #[must_use]
    pub fn pc_card_path(&self) -> Option<PathBuf> {
        self.lock_slot().note_pc_card()
    }

    /// The project's PC card file (or none), restored before its machine state. Recorded for the
    /// next engine start; a running engine with another card swaps it now (the restore that
    /// usually follows restarts the engine anyway, and the new engine reads the file again).
    pub fn prefer_pc_card(&self, path: Option<PathBuf>) {
        let mut slot = self.lock_slot();
        let current = slot.note_pc_card();
        slot.pc_card.clone_from(&path);
        if current == path {
            return;
        }
        if let Some(engine) = &slot.engine {
            if current.is_some() {
                engine.eject_card();
            }
            if let Some(path) = path {
                engine.insert_card(path);
            }
        }
    }

    /// Format a new card image file of `size_bytes` at `path` and insert it (see
    /// [`EngineHandle::create_card`]). It becomes the project's card once it is in. `false` with
    /// no engine.
    pub fn create_pc_card(&self, path: &Path, size_bytes: u64) -> bool {
        let slot = self.lock_slot();
        slot.engine.as_ref().is_some_and(|e| e.create_card(path, size_bytes))
    }

    /// Insert the card image file at `path` (see [`EngineHandle::insert_card`]). It becomes the
    /// project's card once it is in; a file that cannot go in leaves the project's card as it
    /// was. `false` with no engine.
    pub fn insert_pc_card(&self, path: &Path) -> bool {
        let slot = self.lock_slot();
        slot.engine.as_ref().is_some_and(|e| e.insert_card(path))
    }

    /// Eject the card (see [`EngineHandle::eject_card`]): the project has no card from now on. With
    /// no engine, the slot is just emptied. A card the engine keeps because its file could not be
    /// written stays the project's card.
    pub fn eject_pc_card(&self) -> bool {
        let mut slot = self.lock_slot();
        slot.pc_card = None;
        slot.engine.as_ref().is_none_or(EngineHandle::eject_card)
    }

    /// Forget the project's card without touching the slot: for a card that could not go in (see
    /// [`Hub::pc_card_missing`]).
    pub fn forget_pc_card(&self) {
        self.lock_slot().pc_card = None;
    }

    /// The project's card file when it is not in the slot: the engine is ready, no card operation
    /// is under way, and the file could not be inserted (it is missing, or another instance holds
    /// it). The SOUNDS tab shows it, and CHOOSE… or EJECT resolves it.
    #[must_use]
    pub fn pc_card_missing(&self) -> Option<PathBuf> {
        let mut slot = self.lock_slot();
        let wanted = slot.note_pc_card()?;
        let engine = slot.engine.as_ref()?;
        if !matches!(engine.status(), Status::Ready { .. }) {
            return None;
        }
        let status = engine.card_status();
        (!status.busy && status.path.is_none()).then_some(wanted)
    }

    /// The card slot as the engine shows it (empty with no engine).
    #[must_use]
    pub fn pc_card_status(&self) -> CardStatus {
        self.lock_slot().engine.as_ref().map(EngineHandle::card_status).unwrap_or_default()
    }

    /// The outcome of the oldest finished card operation, if any.
    #[must_use]
    pub fn take_pc_card_result(&self) -> Option<CardFileResult> {
        self.lock_slot().engine.as_ref()?.take_card_result()
    }

    /// Return the instance to the factory state: a new engine from the clean boot snapshot, with no
    /// saved state (the internal disk as the package builds it, factory user patches). The card
    /// stays in the slot; the new engine reads its file again. The state saved from now on is the
    /// factory state until the machine changes. `false` with no package.
    pub fn reset_to_factory(&self) -> bool {
        let Some(package) = self.package() else { return false };
        let card = self.card();
        // Marked before anything else: from here a capture of the engine the reset replaces is
        // not kept (see `Hub::keep_capture`). Such a capture can read the epoch after the clear
        // below and still finish before the restart moves the generation, and it would replace
        // the factory state's delta. A reset always replaces that engine, so the mark stays: once
        // the generation moved, the generation check drops the capture anyway.
        self.reset_replaces.store(self.generation(), Ordering::Release);
        // The user's work goes with it: the factory state has none. Its epoch drops a capture
        // requested before the reset.
        self.clear_work_copy();
        // An empty delta restores as a fresh boot; the refresher takes a real one once it runs.
        self.saved.store(&[]);
        // The preset goes with the user's work too.
        self.preset.clear();
        #[cfg(test)]
        self.run_point("reset stored");
        self.set_package_and_card(&package, card, Start::Reset);
        // Changed from here on, with the new engine in the slot, whatever a refresh during the
        // reset did: the refresher retries until that engine is ready and its state is kept.
        self.saved.note_change(Change::Other);
        true
    }

    /// The work copy's saved text (empty for none). Never waits for the engine: the host's save
    /// calls this.
    #[must_use]
    pub fn work_copy_text(&self) -> Arc<String> {
        self.work.text()
    }

    /// The copy the host loaded, if it could be read.
    #[must_use]
    pub fn offered_work_copy(&self) -> Option<vxt_engine::WorkCopy> {
        self.work.offered()
    }

    /// Why the work copy the host loaded could not be read, for the editor's note.
    #[must_use]
    pub fn work_copy_error(&self) -> Option<String> {
        self.work.error()
    }

    /// Whether the refresher leaves the saved work copy as it is.
    #[must_use]
    pub fn work_copy_pinned(&self) -> bool {
        self.work.pinned()
    }

    /// Keep the saved work copy as it is through refreshes (`true`), or let them replace it again.
    pub fn pin_work_copy(&self, pinned: bool) {
        self.work.pin(pinned);
    }

    /// Forget the work copy and the sample files: an empty copy, unpinned.
    pub fn clear_work_copy(&self) {
        self.work.clear();
    }

    /// Run `f` on the sample store (SOUNDS fills it from import replies). A change marks the state
    /// dirty, so the refresher saves the files even when the refresh after the flow came first.
    /// (The refresher's own prune needs no mark: the copy it encodes already has it.)
    pub(crate) fn with_sample_store<R>(&self, f: impl FnOnce(&mut SampleStore) -> R) -> R {
        let (result, changed) = self.work.with_store(|store| {
            let before = store.generation();
            let result = f(store);
            (result, store.generation() != before)
        });
        if changed {
            self.saved.note_change(Change::Disk);
        }
        result
    }

    /// The samples the OS listed at the last refresh (see `WorkCopyState::listed`).
    pub(crate) fn listed_samples(&self) -> Arc<Vec<vxt_engine::synth_state::UserSample>> {
        self.work.listed()
    }

    /// The card the running engine was started with; `None` with no engine.
    pub(crate) fn engine_card(&self) -> Option<CardMode> {
        let slot = self.lock_slot();
        slot.engine.as_ref().map(|_| slot.engine_card)
    }

    /// Whether an engine handle is held (started or starting).
    pub(crate) fn has_engine(&self) -> bool {
        self.lock_slot().engine.is_some()
    }

    /// The package the engine was started with, if any.
    pub(crate) fn package(&self) -> Option<PathBuf> {
        self.lock_slot().package.clone()
    }

    /// A requester for the engine, if it is ready, with the engine's generation (read under the
    /// same slot lock: the generation of that engine). The slot lock is released before any
    /// waiting.
    pub(crate) fn ready_requester(&self) -> Option<(StateRequester, u64)> {
        let slot = self.lock_slot();
        let engine = slot.engine.as_ref()?;
        matches!(engine.status(), Status::Ready { .. }).then(|| (engine.state_requester(), self.generation()))
    }

    /// Whether a reset replaces, or has replaced, the engine of `generation`: no capture of it is
    /// kept. The reset marks it before it clears the work copy, whose epoch a capture reads after
    /// (Release here, Acquire there through the epoch).
    pub(crate) fn replaced_by_reset(&self, generation: u64) -> bool {
        self.reset_replaces.load(Ordering::Acquire) == generation
    }

    /// Whether the engine is ready (booted, and not stopped).
    pub(crate) fn engine_ready(&self) -> bool {
        self.lock_slot().engine.as_ref().is_some_and(|e| matches!(e.status(), Status::Ready { .. }))
    }

    /// The running engine's generation, card (`None` with no engine) and restore report (`None`
    /// until it is ready), read under one slot lock: all three are of the same engine.
    pub(crate) fn engine_view(&self) -> EngineView {
        let slot = self.lock_slot();
        let engine = slot.engine.as_ref();
        EngineView {
            generation: self.generation(),
            card: engine.map(|_| slot.engine_card),
            report: engine.filter(|e| matches!(e.status(), Status::Ready { .. })).map(EngineHandle::restore_report),
        }
    }

    /// Why the engine did or did not use its saved state, once it is ready.
    pub(crate) fn engine_restore_report(&self) -> Option<RestoreReport> {
        let slot = self.lock_slot();
        let engine = slot.engine.as_ref()?;
        matches!(engine.status(), Status::Ready { .. }).then(|| engine.restore_report())
    }

    /// Stop the engine now (used when the plugin is dropped), join every helper thread, and free
    /// the cached snapshot payload. When this returns no thread of this instance is running, and
    /// none starts later: the host may unload the library right after.
    ///
    /// Sleeping helpers (the refresher, a pending park, the perf logger) are woken at once. The
    /// engine is stopped before the helpers are joined, so a refresh waiting on the engine fails at
    /// once instead of waiting out its timeout; a delta already being computed, a flush or an
    /// engine stop in progress is waited for.
    pub fn stop(&self) {
        self.saved.stop();
        self.helpers.raise();
        let old = self.lock_slot().engine.take();
        let handoff = std::mem::take(&mut *self.lock_handoff());
        drop(handoff);
        drop(old);
        self.helpers.close_and_join();
        // An engine a racing thread started before it saw the stop (see `set_package_and_card`).
        let late = self.lock_slot().engine.take();
        drop(late);
        vxt_engine::release_snapshot_base();
    }

    /// Audio thread, once per block: if a new port is waiting, switch `current` to it and hand the
    /// old one back for the lifecycle thread to drop. Returns `true` when the port changed.
    ///
    /// Never blocks: if the handoff lock is busy, the current port stays and this returns `false`.
    /// The caller must not drop anything it gets back here, and must not allocate.
    pub fn exchange_audio(&self, current: &mut Option<AudioPort>) -> bool {
        let Ok(mut handoff) = self.handoff.try_lock() else {
            return false;
        };
        // Do not overwrite a retired port the lifecycle thread has not taken yet.
        if handoff.incoming.is_none() || handoff.retired.is_some() {
            return false;
        }
        let old = std::mem::replace(current, handoff.incoming.take());
        handoff.retired = old;
        true
    }

    /// Queue `audio` for the audio thread. Any port still waiting there is dropped here.
    pub(crate) fn offer_audio(&self, audio: AudioPort) {
        let superseded = self.lock_handoff().incoming.replace(audio);
        drop(superseded);
    }

    /// Keep the output muted for at least `by` from now. The editor calls this every frame while a
    /// random patch is written; once the calls stop, the mute lapses after `by`. See `mute`.
    pub fn extend_mute(&self, by: Duration) {
        self.extend_mute_at(Instant::now(), by);
    }

    /// [`Hub::extend_mute`] at the clock time `now`. The deadline becomes the later of the old one
    /// and `now + by`, capped at [`MUTE_CAP`] after the mute began. A mute begins when the deadline
    /// had already passed, so a request after a lapse starts a new one; that clears the
    /// acknowledgement, which only the audio thread may set again.
    fn extend_mute_at(&self, now: Instant, by: Duration) {
        // Only the editor thread extends the mute, so a load and a store cannot race another writer.
        let now_ns = self.mute_ns(now);
        let deadline = self.mute_deadline_ns.load(Ordering::Acquire);
        let begin = if deadline <= now_ns {
            self.mute_begin_ns.store(now_ns, Ordering::Relaxed);
            // The output is not muted yet for this mute: the audio thread has to report it again.
            self.mute_acknowledged.store(false, Ordering::Release);
            now_ns
        } else {
            self.mute_begin_ns.load(Ordering::Relaxed)
        };
        let cap = begin.saturating_add(nanos(MUTE_CAP));
        let wanted = now_ns.saturating_add(nanos(by));
        self.mute_deadline_ns.store(deadline.max(wanted).min(cap), Ordering::Release);
    }

    /// Start the 30 s cap again from now, while a mute is in progress. A chained random run asks for
    /// the mute for longer than one cap, so the cap counts from the latest run start instead.
    pub fn restart_mute_cap(&self) {
        self.restart_mute_cap_at(Instant::now());
    }

    /// [`Hub::restart_mute_cap`] at the clock time `now`. Does nothing when no mute is in progress.
    fn restart_mute_cap_at(&self, now: Instant) {
        let now_ns = self.mute_ns(now);
        if self.mute_deadline_ns.load(Ordering::Acquire) > now_ns {
            self.mute_begin_ns.store(now_ns, Ordering::Relaxed);
        }
    }

    /// End the mute at once: `mute_wanted` turns false now, whatever the hold still had to run. It
    /// does not start a mute, and the acknowledgement is left to the audio thread.
    pub fn release_mute(&self) {
        self.release_mute_at(Instant::now());
    }

    /// [`Hub::release_mute`] at the clock time `now`.
    fn release_mute_at(&self, now: Instant) {
        self.mute_deadline_ns.store(self.mute_ns(now), Ordering::Release);
    }

    /// Whether the output should be muted now: something loads, or a random-patch request is still
    /// within its hold. Called by the audio thread: atomics and the clock only, no lock.
    #[must_use]
    pub fn mute_wanted(&self) -> bool {
        self.load_mute.is_held() || self.mute_wanted_at(Instant::now())
    }

    /// Whether the random-patch request is still within its hold at the clock time `now`.
    fn mute_wanted_at(&self, now: Instant) -> bool {
        self.mute_ns(now) < self.mute_deadline_ns.load(Ordering::Acquire)
    }

    /// Mute the output until the returned hold is dropped (see `load_mute`).
    pub(crate) fn hold_load_mute(&self) -> LoadHold {
        self.load_mute.hold()
    }

    /// Whether anything that loads holds the mute now.
    #[must_use]
    pub fn loading(&self) -> bool {
        self.load_mute.is_held()
    }

    /// Set by the audio thread: `true` once the output is fully muted, `false` while it is not.
    pub fn set_mute_acknowledged(&self, on: bool) {
        self.mute_acknowledged.store(on, Ordering::Release);
    }

    /// Whether the audio thread reports the output fully muted. Never `true` while the gain is
    /// ramping, including the block in which an unmute begins.
    #[must_use]
    pub fn mute_acknowledged(&self) -> bool {
        self.mute_acknowledged.load(Ordering::Acquire)
    }

    /// `now` on the mute clock, in nanoseconds since `mute_epoch`.
    fn mute_ns(&self, now: Instant) -> u64 {
        nanos(now.saturating_duration_since(self.mute_epoch))
    }

    /// Ask the audio thread to release every note (the PANIC key).
    pub fn request_all_notes_off(&self) {
        self.all_notes_off.store(true, Ordering::Release);
    }

    /// Take the pending all-notes-off request, if any. Called once per audio block.
    pub fn take_all_notes_off(&self) -> bool {
        self.all_notes_off.swap(false, Ordering::AcqRel)
    }

    /// Forget the analog values sent so far. An editor that opens again starts its panel at the
    /// power-on values, so its first value for each channel is its position, not a move (see
    /// [`Hub::panel_input`]).
    pub(crate) fn forget_analog_sent(&self) {
        for sent in &self.analog_sent {
            sent.store(0, Ordering::Relaxed);
        }
    }

    /// Queue an input for the front-panel model. `false` when no engine is running.
    pub fn panel_input(&self, input: PanelInput) -> bool {
        // An analog value already sent changes nothing: the editor sends them all again to each
        // new engine. A channel's first value is the editor's position, sent as it opens, which may
        // not be the machine's: it is logged as a change to capture, but not as a patch input, since
        // the user did not move anything (a preset apply is not cancelled by it). A later value that
        // differs is a move. A channel the panel does not have changes nothing.
        let change = match input {
            PanelInput::Analog { ch, value } => match self.analog_sent.get(usize::from(ch)) {
                None => None,
                Some(sent) => match sent.swap(u32::from(value) + 1, Ordering::Relaxed) {
                    0 => Some(Change::Other),
                    previous if previous == u32::from(value) + 1 => None,
                    _ => Some(Change::Edit),
                },
            },
            _ => Some(Change::Edit),
        };
        if let Some(change) = change {
            self.saved.note_change(change);
        }
        self.lock_slot().engine.as_ref().is_some_and(|e| e.send_panel_input(input))
    }

    /// Whether an editor window is open: the engine publishes its synth state while one is. Applied
    /// now and to every engine started later.
    pub fn set_editor_open(&self, on: bool) {
        self.editor_open.store(on, Ordering::Relaxed);
        if let Some(engine) = self.lock_slot().engine.as_ref() {
            engine.set_state_publishing(on);
        }
    }

    /// Queue raw MIDI bytes (Roland `SysEx` `DT1` or Bank Select + PC) to the engine's MIDI RX.
    pub fn send_midi_raw(&self, bytes: Vec<u8>) -> bool {
        // The editor's MIDI is a patch choice (bank select and program change) or an edit (`SysEx`).
        let change = crate::state::midi_change(&bytes).filter(|c| *c == Change::Patch).unwrap_or(Change::Edit);
        self.saved.note_change(change);
        self.lock_slot().engine.as_ref().is_some_and(|e| e.send_midi_raw(bytes))
    }

    /// Queue the messages of a loaded `.syx` file to the engine. Returns `false` with no engine running.
    pub fn send_sysex_file(&self, messages: Vec<Vec<u8>>) -> bool {
        self.saved.note_change(Change::SysEx);
        self.lock_slot().engine.as_ref().is_some_and(|e| e.send_sysex_file(messages))
    }

    /// Drop the `.syx` file messages still waiting in the engine. Returns `false` with no engine running.
    pub fn cancel_sysex_file(&self) -> bool {
        self.lock_slot().engine.as_ref().is_some_and(vxt_engine::EngineHandle::cancel_sysex_file)
    }

    /// `.syx` file messages not yet sent. Zero with no engine running.
    pub fn sysex_file_remaining(&self) -> u64 {
        self.lock_slot().engine.as_ref().map_or(0, vxt_engine::EngineHandle::sysex_file_remaining)
    }

    /// Queue parsed `.p00` patches to be written into their slots. `false` with no engine running.
    pub fn load_patches(&self, patches: Vec<PatchFile>) -> bool {
        self.saved.note_change(Change::Patch);
        self.lock_slot().engine.as_ref().is_some_and(|e| e.load_patches(patches))
    }

    /// The outcome of the last [`Hub::load_patches`], once. `None` with no engine running or none waiting.
    pub fn take_patch_load(&self) -> Option<PatchLoadResult> {
        self.lock_slot().engine.as_ref()?.take_patch_load()
    }

    /// Write the sound into a patch slot under a name (see [`vxt_engine::patch_save`]). `false` with no
    /// engine running. The answer comes back through [`Hub::take_patch_save`].
    pub fn save_patch(&self, save: PatchSave) -> bool {
        self.saved.note_change(Change::Patch);
        self.lock_slot().engine.as_ref().is_some_and(|e| e.save_patch(save))
    }

    /// The patch the VC-1 has selected (see [`EngineHandle::card_program`]).
    pub fn card_program(&self) -> Option<u8> {
        self.lock_slot().engine.as_ref()?.card_program()
    }

    /// The outcome of the last [`Hub::save_patch`], once. A save that wrote the sound is a change of the
    /// patches, which the project's saved state notes when the engine says so.
    pub fn take_patch_save(&self) -> Option<PatchSaveResult> {
        let result = self.lock_slot().engine.as_ref()?.take_patch_save()?;
        if matches!(result, PatchSaveResult::Saved { .. }) {
            self.saved.note_change(Change::Patch);
        }
        Some(result)
    }

    /// Run a flow through the OS's Disk screens on the project the OS has open (see
    /// [`EngineHandle::run_flow`]), for the editor. `false` with no engine running.
    pub fn run_flow(&self, request: FlowRequest) -> bool {
        self.send_flow(Owner::Editor, None, None, request).is_some()
    }

    /// Run a flow on the project folder at `target`, for tests that set up a card project the
    /// way the OS's own Save Project does. `false` with no engine running.
    #[cfg(test)]
    pub fn run_flow_on(&self, target: DiskTarget, request: FlowRequest) -> bool {
        self.send_flow(Owner::Editor, None, Some(target), request).is_some()
    }

    /// Send a flow for `owner`, on `target` or the project the OS has open, to the engine of
    /// generation `expected` (any engine with `None`). Its answer comes from [`Hub::take_flow`]
    /// for that owner. The generation the flow went to; `None` with no engine running, or another
    /// engine than the one the request was decided for (it would act on a machine it was not
    /// meant for).
    pub(crate) fn send_flow(
        &self,
        owner: Owner,
        expected: Option<u64>,
        target: Option<DiskTarget>,
        request: FlowRequest,
    ) -> Option<u64> {
        let mut routed = lock(&self.flows);
        let slot = self.lock_slot();
        let generation = self.generation();
        if !routed.admit(generation, expected) {
            return None;
        }
        // Logged once admitted: a refused flow asks the machine for nothing.
        self.saved.note_change(Change::Disk);
        let sent = slot.engine.as_ref().is_some_and(|e| match target {
            Some(target) => e.run_flow_on(target, request),
            None => e.run_flow(request),
        });
        drop(slot);
        sent.then(|| {
            routed.sent(owner);
            generation
        })
    }

    /// The oldest finished flow `owner` sent, once. The machine changed, so the saved state is
    /// refreshed once it settles.
    pub(crate) fn take_flow(&self, owner: Owner) -> Option<FlowResult> {
        let mut routed = lock(&self.flows);
        let slot = self.lock_slot();
        routed.sync(self.generation());
        if let Some(engine) = slot.engine.as_ref() {
            while let Some(result) = engine.take_flow_result() {
                routed.arrived(result);
                self.saved.note_change(Change::Disk);
            }
        }
        drop(slot);
        routed.take(owner)
    }

    /// Send a disk request for `owner` to the engine of generation `expected` (any engine with
    /// `None`); its answer comes from [`Hub::take_disk`] for that owner. The generation it went
    /// to, as for [`Hub::send_flow`].
    pub(crate) fn send_disk(&self, owner: Owner, expected: Option<u64>, request: DiskRequest) -> Option<u64> {
        let mut routed = lock(&self.disks);
        let slot = self.lock_slot();
        let generation = self.generation();
        if !routed.admit(generation, expected) {
            return None;
        }
        let sent = slot.engine.as_ref().is_some_and(|e| e.run_disk(request));
        drop(slot);
        sent.then(|| {
            routed.sent(owner);
            generation
        })
    }

    /// The oldest finished disk request `owner` sent, once.
    pub(crate) fn take_disk(&self, owner: Owner) -> Option<DiskResult> {
        let mut routed = lock(&self.disks);
        let slot = self.lock_slot();
        routed.sync(self.generation());
        if let Some(engine) = slot.engine.as_ref() {
            while let Some(result) = engine.take_disk_result() {
                routed.arrived(result);
            }
        }
        drop(slot);
        routed.take(owner)
    }

    /// Whether a flow is queued or running (false with no engine).
    pub fn flow_busy(&self) -> bool {
        self.lock_slot().engine.as_ref().is_some_and(EngineHandle::flow_busy)
    }

    /// The outcome of the oldest finished flow the editor sent, once (see [`Hub::take_flow`]).
    pub fn take_flow_result(&self) -> Option<FlowResult> {
        self.take_flow(Owner::Editor)
    }

    /// Ask for the internal disk's free space, the OS's open project and its free sample memory
    /// ([`DiskRequest::Info`], read-only), for the editor. The answer comes from
    /// [`Hub::take_disk_result`]. The generation of the engine asked; `None` with no engine running.
    pub fn request_disk_info(&self) -> Option<u64> {
        self.send_disk(Owner::Editor, None, DiskRequest::Info)
    }

    /// The outcome of the oldest finished disk request the editor sent, once.
    pub fn take_disk_result(&self) -> Option<DiskResult> {
        self.take_disk(Owner::Editor)
    }

    /// Latest live V-Synth XT Temporary Patch state when newer than `seen_generation`.
    pub fn synth_state(&self, seen_generation: u64) -> Option<SynthState> {
        self.lock_slot().engine.as_ref()?.synth_state(seen_generation)
    }

    /// Whether the running engine publishes a V-Synth XT synth state: false with no engine, on
    /// VC-1 / VC-2, and on an OS that is not 2.02.
    pub fn has_synth_state(&self) -> bool {
        self.lock_slot().engine.as_ref().is_some_and(|e| e.has_synth_state())
    }

    /// Messages handed to the engine that have not started on the wire yet (0 with no engine).
    pub fn sysex_queued(&self) -> u64 {
        self.lock_slot().engine.as_ref().map_or(0, vxt_engine::EngineHandle::sysex_queued)
    }

    /// The VC card's temporary-area image when newer than `seen_generation` (VC-1 / VC-2 only).
    pub fn card_image(&self, seen_generation: u64) -> Option<vxt_engine::CardImage> {
        self.lock_slot().engine.as_ref()?.card_image(seen_generation)
    }

    /// The VC card's stored patch names when newer than `seen_generation` (VC-1 / VC-2 only).
    pub fn card_patch_names(&self, seen_generation: u64) -> Option<vxt_engine::PatchNames> {
        self.lock_slot().engine.as_ref()?.card_patch_names(seen_generation)
    }

    /// Static 512-patch + PCM waveform catalog loaded once from NAND and `xt_ram`.
    pub fn synth_catalog(&self) -> Option<Arc<SynthCatalog>> {
        self.lock_slot().engine.as_ref()?.synth_catalog()
    }

    /// Changes each time the engine is replaced.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// The BUFFER choice (see `buffer`). Applied to the engine by the next audio block.
    pub fn set_buffer(&self, buffer: crate::buffer::Buffer) {
        self.buffer.set_buffer(buffer);
        // Another fill may get the engine far enough ahead for a capture.
        self.saved.forget_behind();
    }

    pub fn buffer(&self) -> crate::buffer::Buffer {
        self.buffer.buffer()
    }

    /// The host's pull for a capture (see `VxtEmulator::host_pull`), for engines started later.
    /// Lock-free: the audio thread says it.
    pub fn set_host_pull(&self, frames: usize) {
        self.host_pull.store(frames, Ordering::Relaxed);
    }

    /// The least fill the host is kept at (the BUFFER floor with its stall margin): an unboosted state
    /// capture keeps it queued (see `AudioPort::set_fill_floor`).
    pub fn least_fill(&self) -> usize {
        self.buffer.floor()
    }

    /// Record the host's block size as a floor under the BUFFER choice (see `buffer::fill_floor`).
    pub fn set_fill_floor(&self, frames: usize) {
        self.buffer.set_floor(frames);
        // As for `set_buffer`; lock-free, for the audio thread.
        self.saved.forget_behind();
    }

    /// Engine frames the engine should keep queued: the choice, not below the floor.
    pub fn fill_frames(&self) -> usize {
        self.buffer.fill_frames()
    }

    pub fn set_latency_ms(&self, ms: f32) {
        self.latency_ms.store(ms.to_bits(), Ordering::Relaxed);
    }

    pub fn latency_ms(&self) -> f32 {
        f32::from_bits(self.latency_ms.load(Ordering::Relaxed))
    }

    /// The running engine's counters, if one runs. Takes the slot lock: not for the audio thread.
    /// Profiling builds only (perf.log).
    #[cfg(feature = "profiling")]
    pub(crate) fn engine_stats(&self) -> Option<Stats> {
        self.lock_slot().engine.as_ref().map(EngineHandle::stats)
    }

    /// The native DSP kernel gate's last decision, for perf.log. Profiling builds only.
    #[cfg(feature = "profiling")]
    pub(crate) fn dsp_gate(&self) -> Option<String> {
        self.lock_slot().engine.as_ref().map(EngineHandle::dsp_gate)
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let slot = self.lock_slot();
        Snapshot {
            package: slot.package.clone(),
            status: slot.engine.as_ref().map(EngineHandle::status),
            error: slot.error.clone(),
            stats: slot.engine.as_ref().map(EngineHandle::stats),
        }
    }

    /// Stop an engine on a helper thread: joining its worker can take a while. Once the hub has
    /// stopped no helper starts, and the engine is stopped here, on the caller's thread.
    fn stop_in_background(&self, engine: EngineHandle) {
        if let Err(refused) = self.helpers.spawn("vxt-stop", move || drop(engine)) {
            drop(refused.0);
        }
    }

    fn lock_slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Lock the handoff once before the audio thread does (see `Vxt::warm_locks`).
    pub(crate) fn warm_handoff(&self) {
        drop(self.lock_handoff());
    }

    fn lock_handoff(&self) -> MutexGuard<'_, Handoff> {
        self.handoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// An answer for `owner` from the engine running now, waiting to be taken (tests only).
    #[cfg(test)]
    pub(crate) fn plant_flow_answer(&self, owner: Owner, answer: FlowResult) {
        let mut routed = lock(&self.flows);
        routed.sync(self.generation());
        routed.sent(owner);
        routed.arrived(answer);
    }

    /// Run `step` once, when a host load or a reset reaches the point `name` (tests only).
    #[cfg(test)]
    pub(crate) fn at_point(&self, name: &'static str, step: impl Fn(&Self) + Send + 'static) {
        *lock(&self.point) = Some((name, Box::new(step)));
    }

    /// The step set for the point `name`, if any, taken and run with no lock held (tests only).
    #[cfg(test)]
    pub(crate) fn run_point(&self, name: &str) {
        let step = lock(&self.point).take_if(|(at, _)| *at == name);
        if let Some((_, step)) = step {
            step(self);
        }
    }

    /// Let the engine go as a park's release does, keeping its newest state for the next start.
    #[cfg(test)]
    pub(crate) fn drop_engine(&self) {
        self.saved.keep_newest_for_restart();
        let engine = self.lock_slot().engine.take();
        drop(engine);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::cast_possible_truncation, reason = "test indices are small")]

    use std::sync::atomic::AtomicBool;

    use super::*;

    /// A package that does not exist: the engine starts, and its worker reports that it cannot
    /// load, so no emulator boots. Enough to exercise the engine's lifetime.
    pub(crate) const MISSING: &str = "/nonexistent/vxt-lifetime-test.package";

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Choosing another card or package is a change to save, once the new engine is ready.
    #[test]
    fn a_card_or_package_choice_is_logged() {
        let hub = Hub::new();
        hub.set_package(Path::new(MISSING));
        assert_eq!(hub.saved.changes(), Change::Other.bit(), "a package");
        hub.saved.begin_refresh();
        hub.set_card(CardMode::Vc1);
        assert_eq!(hub.saved.changes(), Change::Other.bit(), "a card");
        hub.saved.begin_refresh();
        hub.set_card(CardMode::Vc1);
        assert_eq!(hub.saved.changes(), 0, "the card it runs: nothing changes");
        hub.stop();
    }

    /// The editor sends every analog channel again to each new engine: a value already sent is no
    /// change; a channel's first value (the editor opens, or a first move with no engine yet) is a
    /// capture only, and a moved slider is an edit.
    #[test]
    fn an_analog_value_sent_again_is_no_change() {
        let hub = Hub::new();
        assert!(!hub.panel_input(PanelInput::Analog { ch: 3, value: 512 }), "no engine yet");
        assert_eq!(hub.saved.changes(), Change::Other.bit(), "a channel's first value is captured, not a move");
        hub.saved.begin_refresh();
        hub.panel_input(PanelInput::Analog { ch: 3, value: 512 });
        assert_eq!(hub.saved.changes(), 0, "sent again to a new engine");
        hub.panel_input(PanelInput::Analog { ch: 3, value: 600 });
        assert_eq!(hub.saved.changes(), Change::Edit.bit(), "the slider moved");
        hub.saved.begin_refresh();
        hub.panel_input(PanelInput::Tap { switch: vxt_engine::Switch::Enter });
        assert_eq!(hub.saved.changes(), Change::Edit.bit(), "a key is an edit");
        hub.saved.begin_refresh();
        hub.panel_input(PanelInput::Analog { ch: 200, value: 1 });
        assert_eq!(hub.saved.changes(), 0, "a channel out of range is no change");
        hub.stop();
    }

    /// Dropping the plugin frees its hub, and stops the engine the hub holds: no thread or emulator
    /// outlives the instance.
    #[test]
    fn a_dropped_hub_is_freed_with_its_engine() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.start_refresher();
        assert!(hub.has_engine());
        let weak = Arc::downgrade(&hub);
        hub.stop();
        drop(hub);
        assert!(weak.upgrade().is_none(), "the hub is still alive after its plugin was dropped");
    }

    /// How long a stop may take with helper threads pending: far below [`PARK_GRACE`] and the
    /// refresher's and perf logger's ticks, so none of them is waited out.
    pub(crate) const STOP_BOUND: Duration = Duration::from_secs(1);

    /// Stop `hub` and check that every helper thread it started has finished, and that the stop
    /// did not wait for a tick or the park grace. Returns how long the stop took.
    fn stop_and_check(hub: &Hub, what: &str) -> Duration {
        let live = hub.helpers.live();
        let started = Instant::now();
        hub.stop();
        let took = started.elapsed();
        eprintln!("{what}: stop took {took:?}");
        assert_eq!(live.load(Ordering::SeqCst), 0, "{what}: a helper thread outlived the stop");
        assert!(took < STOP_BOUND, "{what}: the stop took {took:?}");
        took
    }

    /// A deactivated plugin is destroyed within the grace period (hosts do that right after
    /// deactivating): the pending park is woken and joined, not left to wake up later.
    #[test]
    fn stop_joins_a_pending_park_at_once() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.park();
        assert_eq!(hub.helpers.live().load(Ordering::SeqCst), 1, "the park thread is pending");
        stop_and_check(&hub, "pending park");
        assert!(!hub.has_engine());
    }

    /// A card that could not go in (its drive not mounted, its file held elsewhere) stays the
    /// project's card, so the next host save keeps `card-file`; only a card that went in, or an
    /// eject, changes it.
    #[test]
    fn a_card_that_did_not_go_in_stays_the_projects_card() {
        let gone = Some(PathBuf::from("/Volumes/Gone/Song.img"));
        let other = Some(PathBuf::from("/cards/Other.img"));
        let empty = CardStatus::default();
        assert_eq!(wanted_pc_card(gone.clone(), &empty), gone, "an empty slot does not clear it");
        let busy = CardStatus { busy: true, ..CardStatus::default() };
        assert_eq!(wanted_pc_card(gone.clone(), &busy), gone);
        let inserted = CardStatus { path: other.clone(), size_bytes: 8 << 20, ..CardStatus::default() };
        assert_eq!(wanted_pc_card(gone.clone(), &inserted), other, "a card in the slot is the project's");
        assert_eq!(wanted_pc_card(None, &inserted), other, "a card the engine kept after a failed eject");
        let ejecting = CardStatus { busy: true, ..inserted };
        assert_eq!(wanted_pc_card(None, &ejecting), None, "an eject under way stands");

        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.prefer_pc_card(gone.clone());
        let field = crate::state::PcCardField::new(Arc::clone(&hub));
        let saved = || nice_plug::params::persist::PersistentField::map(&field, Clone::clone);
        assert_eq!(saved(), "/Volumes/Gone/Song.img");
        let _ = hub.insert_pc_card(Path::new("/cards/Other.img"));
        assert_eq!(hub.pc_card_path(), gone, "a choice that has not gone in does not replace it");
        hub.forget_pc_card();
        assert_eq!(saved(), "");
        hub.stop();
    }

    /// The refresher sleeps between ticks; a stop wakes it and joins it.
    #[test]
    fn stop_joins_the_refresher_at_once() {
        let hub = Arc::new(Hub::new());
        hub.start_refresher();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(hub.helpers.live().load(Ordering::SeqCst), 1, "the refresher runs");
        stop_and_check(&hub, "refresher");
    }

    /// A flush that is in the middle of a refresh is waited for: here it waits for the refresh
    /// turn, which another thread holds for 200 ms, as a refresh in progress would.
    #[test]
    fn stop_waits_for_a_flush_in_progress() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = {
            let hub = Arc::clone(&hub);
            std::thread::Builder::new().name("vxt-test-turn".into()).spawn(move || {
                let turn = hub.saved.hold_turn();
                held_tx.send(()).expect("signal");
                std::thread::sleep(Duration::from_millis(200));
                let released = Instant::now();
                drop(turn);
                released
            }).expect("spawn the turn holder")
        };
        held_rx.recv().expect("the refresh turn is held");
        hub.saved.note_change(crate::state::Change::Other);
        hub.save_soon();
        assert_eq!(hub.helpers.live().load(Ordering::SeqCst), 1, "the flush is in flight");
        // Long enough for the flush to reach the refresh and wait for its turn.
        std::thread::sleep(Duration::from_millis(50));
        stop_and_check(&hub, "flush in progress");
        let stopped = Instant::now();
        let released = holder.join().expect("turn holder");
        // Compared with the moment the turn was let go, not with a fixed duration: a slow runner
        // can start the stop late, leaving less of the hold for it to wait through.
        assert!(stopped >= released, "the stop returned {:?} before the flush could finish",
            released - stopped);
    }

    /// An engine replaced by another is stopped on a helper thread, which the stop joins.
    #[test]
    fn stop_joins_a_background_engine_stop() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.set_package(Path::new(MISSING));
        hub.set_card(CardMode::Vc1);
        stop_and_check(&hub, "background engine stop");
    }

    /// Once stopped, the hub starts no helper: a park, a flush or a refresher asked for afterwards
    /// (an editor closed late, a late deactivate) is refused, and an engine started by a racing
    /// thread is stopped on that thread.
    #[test]
    fn a_stopped_hub_starts_no_helper() {
        let hub = Arc::new(Hub::new());
        hub.stop();
        hub.park();
        hub.saved.note_change(crate::state::Change::Other);
        hub.save_soon();
        hub.start_refresher();
        hub.set_package(Path::new(MISSING));
        assert_eq!(hub.helpers.live().load(Ordering::SeqCst), 0, "a helper started after the stop");
        assert!(!hub.has_engine(), "an engine was kept after the stop");
    }

    /// The host deactivates the plugin and never activates it again: the engine is stopped once
    /// the grace period has passed, not kept for as long as the instance lives.
    #[test]
    fn a_parked_engine_is_stopped_after_the_grace_period() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        assert!(hub.has_engine(), "the engine started");
        hub.park_for(Duration::from_millis(300));
        assert!(hub.is_parked());
        std::thread::sleep(Duration::from_millis(50));
        assert!(hub.has_engine(), "the engine is kept during the grace period");
        wait_until("the parked engine to be released", || !hub.has_engine());
        hub.stop();
    }

    /// Activated again within the grace period: the same engine keeps running, and the pending
    /// release does not stop it.
    #[test]
    fn activation_within_the_grace_period_keeps_the_engine() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.park_for(Duration::from_millis(100));
        hub.ensure_package(Path::new(MISSING));
        assert!(!hub.is_parked());
        std::thread::sleep(Duration::from_millis(300));
        assert!(hub.has_engine(), "the engine was released although the plugin is active");
        hub.stop();
    }

    /// The persisted fields of a `VxtParams` wired to `hub`, as the plugin builds them.
    pub(crate) fn params_on(hub: &Arc<Hub>) -> crate::VxtParams {
        crate::VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(hub)),
            daw_sync: Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            bg3d_opacity: nice_plug::prelude::AtomicF32::new(crate::native_ui::bg3d::DEFAULT_OPACITY),
            card: crate::state::CardField::new(Arc::clone(hub)),
            pc_card: crate::state::PcCardField::new(Arc::clone(hub)),
            editor_state: crate::editor_state::EditorState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(hub)),
            preset: crate::preset::PresetField::new(Arc::clone(hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
        }
    }

    /// The engine answers flows (and disk requests) in the order they were sent, through one
    /// queue: each answer reaches whoever sent its request, the editor or the hub's own work, and
    /// a replaced engine's answers are forgotten with it.
    #[test]
    fn answers_reach_who_asked() {
        let mut routed = Routed::default();
        routed.sync(1);
        for owner in [Owner::Editor, Owner::Hub, Owner::Editor] {
            routed.sent(owner);
        }
        for answer in [1, 2, 3] {
            routed.arrived(answer);
        }
        assert_eq!(routed.take(Owner::Hub), Some(2));
        assert_eq!(routed.take(Owner::Hub), None);
        assert_eq!(routed.take(Owner::Editor), Some(1));
        routed.sent(Owner::Hub);
        routed.sync(2);
        routed.arrived(4);
        assert_eq!(routed.take(Owner::Editor), None, "an answer with no request known reaches nobody");
        assert_eq!(routed.take(Owner::Hub), None, "the old engine's answers and owners are gone");
    }

    /// A request the hub decided for one engine is not sent once another engine replaced it
    /// (a restart between the decision and the send), and the new engine's answers stay paired
    /// with the requests that reached it.
    #[test]
    fn a_request_decided_for_a_replaced_engine_is_not_sent() {
        let mut routed = Routed::default();
        assert!(routed.admit(1, Some(1)), "the engine it was decided for");
        routed.sent(Owner::Hub);
        // The engine is replaced before the next request decided for it goes out.
        assert!(!routed.admit(2, Some(1)), "a request decided for the replaced engine");
        assert!(routed.admit(2, None), "the editor's requests go to the engine running");
        routed.sent(Owner::Editor);
        routed.arrived(7);
        assert_eq!(routed.take(Owner::Hub), None, "nothing of the old engine's is left for the hub");
        assert_eq!(routed.take(Owner::Editor), Some(7));

        // Through the hub: the generation the send was decided for must be the running one.
        let hub = Hub::new();
        hub.set_package(Path::new(MISSING));
        let decided = hub.generation();
        hub.set_card(CardMode::Vc1);
        assert_ne!(hub.generation(), decided);
        assert_eq!(hub.send_disk(Owner::Hub, Some(decided), DiskRequest::Info), None);
        assert!(!hub.flow_busy());
        hub.stop();
    }

    #[test]
    fn prefer_card_changes_the_card_without_a_restart() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let started = hub.generation();
        hub.prefer_card(CardMode::Vc1);
        assert_eq!(hub.card(), CardMode::Vc1);
        assert_eq!(hub.generation(), started, "no engine was replaced");
        assert_eq!(hub.lock_slot().engine_card, CardMode::VSynth, "the running engine keeps its card");
        hub.stop();
    }

    /// The host restores fields in key order: `card` comes before `machine-state`, so the restore
    /// reaches an engine already on the saved card instead of the card the instance was running.
    #[test]
    fn a_saved_card_is_applied_before_the_machine_state_that_goes_with_it() {
        use std::collections::BTreeMap;

        use nice_plug::params::persist::serialize_field;
        use nice_plug::prelude::Params;

        use crate::state::encode_base64;

        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        assert_eq!(hub.card(), CardMode::VSynth);
        let started = hub.generation();

        let params = params_on(&hub);
        let mut fields = BTreeMap::new();
        fields.insert("card".to_owned(), serialize_field(&"vc1".to_owned()).expect("encode the card"));
        fields.insert(
            "machine-state".to_owned(),
            serialize_field(&encode_base64(&[7u8; 32])).expect("encode the state"),
        );
        params.deserialize_fields(&fields);

        assert_eq!(hub.card(), CardMode::Vc1);
        assert!(hub.generation() > started, "the engine restarted for the restored state");
        assert_eq!(hub.lock_slot().engine_card, CardMode::Vc1, "the restored engine runs the saved card");
        hub.stop();
    }

    /// A flow the engine is not admitted for (its expected generation is gone) logs no change: the
    /// machine was not asked for anything. An admitted flow logs its change.
    #[test]
    fn only_an_admitted_flow_logs_a_disk_change() {
        let hub = Arc::new(Hub::new());
        let disk = crate::state::Change::Disk.bit();
        let generation = hub.generation();
        assert!(hub.send_flow(Owner::Preset, Some(generation + 1), None, vxt_engine::flow::FlowRequest::SaveProject).is_none());
        assert_eq!(hub.saved.changes() & disk, 0, "a refused flow logs nothing");
        assert!(hub.send_flow(Owner::Preset, Some(generation), None, vxt_engine::flow::FlowRequest::SaveProject).is_none());
        assert_ne!(hub.saved.changes() & disk, 0, "an admitted flow logs its change");
    }

    #[test]
    fn ensure_restarts_only_when_the_engine_runs_another_card() {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::Vc1);
        let started = hub.generation();
        assert_eq!(hub.lock_slot().engine_card, CardMode::Vc1);

        hub.ensure_package_and_card(Path::new(MISSING), CardMode::Vc1);
        assert_eq!(hub.generation(), started, "the engine already runs this card");

        hub.ensure_package_and_card(Path::new(MISSING), CardMode::VSynth);
        assert!(hub.generation() > started, "another card needs a restart");
        assert_eq!(hub.lock_slot().engine_card, CardMode::VSynth);
        hub.stop();
    }

    #[test]
    fn set_card_restarts_a_running_engine_only_for_another_card() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let started = hub.generation();
        hub.set_card(CardMode::VSynth);
        assert_eq!(hub.generation(), started, "the engine already runs this card");

        hub.set_card(CardMode::Vc2);
        assert_eq!(hub.card(), CardMode::Vc2);
        assert!(hub.generation() > started, "the engine restarted on the new card");
        assert_eq!(hub.lock_slot().engine_card, CardMode::Vc2);
        hub.stop();
    }

    use crate::midi::Relay;

    /// Two threads hammer the lifecycle-side accessors while the audio side relays note on/off
    /// pairs through a port swap. Every note-off must reach the engine's MIDI queue, in order, and
    /// no message may be lost.
    #[test]
    fn note_offs_survive_ui_contention_and_a_port_swap() {
        const PAIRS: usize = 200_000;
        let hub = Arc::new(Hub::new());
        let (first, mut tap) = AudioPort::with_midi_tap(4096);
        hub.offer_audio(first);

        let done = Arc::new(AtomicBool::new(false));
        let ui = {
            let hub = Arc::clone(&hub);
            let done = Arc::clone(&done);
            std::thread::Builder::new().name("vxt-test-ui".into()).spawn(move || {
                let mut reads = 0u64;
                while !done.load(Ordering::Relaxed) {
                    let _ = hub.snapshot();
                    let _ = hub.has_synth_state();
                    let _ = hub.generation();
                    hub.set_latency_ms(1.0);
                    let _ = hub.latency_ms();
                    reads += 1;
                }
                reads
            }).expect("spawn the test UI thread")
        };

        let mut current: Option<AudioPort> = None;
        let mut relay = Relay::new();
        let mut expected: Vec<[u8; 3]> = Vec::with_capacity(PAIRS * 2);
        let mut received: Vec<[u8; 3]> = Vec::with_capacity(PAIRS * 2);
        let mut swapped = false;
        for i in 0..PAIRS {
            let note = (i % 128) as u8;
            let channel = (i % 16) as u8;
            let on = [0x90 | channel, note, 100];
            let off = [0x80 | channel, note, 0];
            relay.push(i as u64, on, 3);
            relay.push(i as u64, off, 3);
            expected.push(on);
            expected.push(off);
            if i % 64 == 0 {
                if !swapped && i > PAIRS / 2 {
                    // Mid-run the engine is replaced. The old port's queue is read out completely
                    // first; the relay carries on into the new port in order.
                    if let Some(port) = current.as_mut() {
                        relay.flush(port, 0);
                    }
                    drain(&mut tap, &mut received);
                    let (second, tap2) = AudioPort::with_midi_tap(4096);
                    hub.offer_audio(second);
                    tap = tap2;
                    swapped = true;
                }
                if hub.exchange_audio(&mut current) {
                    relay.new_port();
                }
                if let Some(port) = current.as_mut() {
                    relay.flush(port, 0);
                }
                drain(&mut tap, &mut received);
            }
        }
        // Flush the tail: the audio thread keeps running after the last push.
        for _ in 0..PAIRS {
            if let Some(port) = current.as_mut() {
                relay.flush(port, 0);
            }
            drain(&mut tap, &mut received);
            if relay.pending() == 0 {
                break;
            }
        }
        done.store(true, Ordering::Relaxed);
        let reads = ui.join().expect("ui thread");
        assert!(reads > 0, "the UI side ran");
        assert!(swapped, "the port swap happened mid-run");
        assert_eq!(relay.overflows(), 0);
        assert_eq!(relay.pending(), 0);
        // Exact sequence: no message lost, none duplicated, none reordered, across the swap.
        assert_eq!(received.len(), expected.len());
        assert!(received == expected, "MIDI delivered out of order");
    }

    /// The host's save must return at once even while the engine is busy: here the engine slot is
    /// held by another thread for 400 ms, which is what a stalled or booting engine looks like.
    #[test]
    fn saved_state_map_returns_at_once_while_the_engine_is_busy() {
        use nice_plug::params::persist::PersistentField;

        use crate::state::{decode_base64, encode_base64, MachineState};

        let hub = Arc::new(Hub::new());
        let field = MachineState::new(Arc::clone(&hub));
        field.set(encode_base64(&[9u8; 64]));

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = {
            let hub = Arc::clone(&hub);
            std::thread::Builder::new().name("vxt-test-holder".into()).spawn(move || {
                let _slot = hub.lock_slot();
                locked_tx.send(()).expect("signal");
                std::thread::sleep(std::time::Duration::from_millis(400));
            }).expect("spawn the test holder thread")
        };
        locked_rx.recv().expect("the engine slot is held");

        let started = std::time::Instant::now();
        let text = PersistentField::map(&field, |t: &String| t.clone());
        let took = started.elapsed();
        holder.join().expect("holder");

        assert!(took < std::time::Duration::from_millis(1), "map took {took:?} while the engine was busy");
        assert_eq!(decode_base64(&text).expect("decode"), vec![9u8; 64]);
    }

    /// The deadline is the time the editor last asked for, plus the hold; the output unmutes once it
    /// has passed.
    #[test]
    fn an_expired_deadline_unmutes() {
        let hub = Hub::new();
        let t0 = Instant::now();
        assert!(!hub.mute_wanted_at(t0), "no mute before any request");
        hub.extend_mute_at(t0, Duration::from_millis(500));
        assert!(hub.mute_wanted_at(t0 + Duration::from_millis(499)), "muted while the hold lasts");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_millis(500)), "unmuted once it lapses");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_millis(600)));
    }

    /// An editor that keeps asking for a mute is still unmuted at 30 s: one mute never lasts longer.
    /// A request after the lapse starts a new mute, which again lasts at most 30 s.
    #[test]
    fn a_mute_never_lasts_more_than_30_s() {
        let hub = Hub::new();
        let t0 = Instant::now();
        // The editor asks every 100 ms, as a roll does, for the first 30 s.
        let mut t = t0;
        while t < t0 + Duration::from_secs(30) {
            hub.extend_mute_at(t, Duration::from_millis(500));
            t += Duration::from_millis(100);
        }
        assert!(hub.mute_wanted_at(t0 + Duration::from_millis(29_900)), "still muted before 30 s");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_secs(30)), "unmuted at 30 s although asked");

        // The roll goes on: the next request starts a new mute, which ends 30 s after it began.
        while t < t0 + Duration::from_mins(1) {
            hub.extend_mute_at(t, Duration::from_millis(500));
            t += Duration::from_millis(100);
        }
        assert!(hub.mute_wanted_at(t0 + Duration::from_millis(59_900)), "the new mute is still on");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_mins(1)), "and that one also ends at 30 s");
    }

    /// The acknowledgement from an earlier mute is not read as "muted" for a new one: a mute that
    /// begins clears it, and one that is still running keeps it.
    #[test]
    fn a_new_mute_clears_a_stale_acknowledgement() {
        let hub = Hub::new();
        let t0 = Instant::now();
        hub.extend_mute_at(t0, Duration::from_millis(500));
        hub.set_mute_acknowledged(true);
        hub.extend_mute_at(t0 + Duration::from_millis(100), Duration::from_millis(500));
        assert!(hub.mute_acknowledged(), "a mute that is still running keeps its acknowledgement");
        let later = t0 + Duration::from_secs(2);
        assert!(!hub.mute_wanted_at(later), "the first mute has lapsed");
        hub.extend_mute_at(later, Duration::from_millis(500));
        assert!(!hub.mute_acknowledged(), "the new mute starts unacknowledged");
    }

    /// A chained run restarts the cap at each run start: the mute lasts 30 s from the latest start,
    /// and a restart with no mute in progress starts nothing.
    #[test]
    fn a_restarted_cap_counts_from_the_latest_run_start() {
        let hub = Hub::new();
        let t0 = Instant::now();
        hub.restart_mute_cap_at(t0);
        assert!(!hub.mute_wanted_at(t0), "a restart with no mute starts none");
        // The editor asks every 100 ms until 110 s. Chained runs start at 20, 40, 60 and 80 s, so the
        // last restart (80 s) sets the cap at 110 s. A request at the lapse would begin a new mute.
        let mut restarts = [20_u64, 40, 60, 80].map(|s| t0 + Duration::from_secs(s)).into_iter().peekable();
        let mut t = t0;
        while t < t0 + Duration::from_secs(110) {
            while restarts.peek().is_some_and(|r| *r <= t) {
                hub.restart_mute_cap_at(t);
                restarts.next();
            }
            hub.extend_mute_at(t, Duration::from_millis(500));
            t += Duration::from_millis(100);
        }
        assert!(hub.mute_wanted_at(t0 + Duration::from_secs(31)), "still muted past the first 30 s");
        assert!(hub.mute_wanted_at(t0 + Duration::from_millis(109_900)), "muted until 30 s after the last restart");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_secs(110)), "and no later than that");
    }

    /// Releasing ends a mute at once, even with a hold still running, and does not start one.
    #[test]
    fn release_mute_unmutes_at_once() {
        let hub = Hub::new();
        let t0 = Instant::now();
        hub.release_mute_at(t0);
        assert!(!hub.mute_wanted_at(t0), "releasing with no mute changes nothing");
        hub.extend_mute_at(t0, Duration::from_millis(500));
        hub.release_mute_at(t0 + Duration::from_millis(100));
        assert!(!hub.mute_wanted_at(t0 + Duration::from_millis(100)), "unmuted at the release, not at the 500 ms lapse");
        assert!(!hub.mute_wanted_at(t0 + Duration::from_millis(101)));
        hub.extend_mute_at(t0 + Duration::from_millis(200), Duration::from_millis(500));
        assert!(hub.mute_wanted_at(t0 + Duration::from_millis(201)), "a later request starts a new mute");
    }

    /// A load mutes the output from its start to its end, with no cap; overlapping loads keep it
    /// until the last one ends.
    #[test]
    fn a_load_holds_the_mute_until_it_ends() {
        let hub = Hub::new();
        assert!(!hub.mute_wanted(), "nothing loads, no random patch: no mute");
        let first = hub.hold_load_mute();
        assert!(hub.mute_wanted() && hub.loading());
        let second = hub.hold_load_mute();
        drop(first);
        assert!(hub.mute_wanted(), "the second load still runs");
        drop(second);
        assert!(!hub.mute_wanted() && !hub.loading(), "both loads ended");
    }

    /// The random-patch mute and a load mute add up: either keeps the output muted, and releasing
    /// one leaves the other.
    #[test]
    fn the_random_patch_mute_and_a_load_mute_combine() {
        let hub = Hub::new();
        let t0 = Instant::now();
        hub.extend_mute_at(t0, Duration::from_mins(1));
        let load = hub.hold_load_mute();
        hub.release_mute();
        assert!(hub.mute_wanted(), "the load keeps the output muted after the random patch is written");
        hub.extend_mute(Duration::from_mins(1));
        drop(load);
        assert!(hub.mute_wanted(), "the random patch keeps it muted after the load");
        hub.release_mute();
        assert!(!hub.mute_wanted());
        // The 30 s cap is the random patch's alone: a load lasts as long as it runs.
        let load = hub.hold_load_mute();
        assert!(!hub.mute_wanted_at(t0 + Duration::from_mins(10)) && hub.mute_wanted());
        drop(load);
    }

    /// An engine start holds the mute until the engine is ready; one that fails (here its package
    /// is missing) lets it go when its worker ends, and so does a stop.
    #[test]
    fn a_failed_engine_start_does_not_keep_the_mute() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        wait_until("the failed start to release the mute", || !hub.mute_wanted());
        hub.set_package(Path::new(MISSING));
        hub.stop();
        assert!(!hub.mute_wanted(), "a stopped hub holds no mute");
    }

    #[test]
    fn mute_acknowledgement_is_what_the_audio_side_reports() {
        let hub = Hub::new();
        assert!(!hub.mute_acknowledged());
        hub.set_mute_acknowledged(true);
        assert!(hub.mute_acknowledged());
        hub.set_mute_acknowledged(false);
        assert!(!hub.mute_acknowledged());
    }

    fn drain(tap: &mut vxt_engine::MidiTap, received: &mut Vec<[u8; 3]>) {
        while let Some((_, bytes, len)) = tap.pop() {
            assert_eq!(len, 3);
            received.push(bytes);
        }
    }
}
