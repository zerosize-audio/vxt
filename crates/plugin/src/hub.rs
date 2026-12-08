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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use vxt_engine::p00::{PatchFile, PatchLoadResult};
use vxt_engine::{
    AudioPort, CardMode, Config, Engine, EngineHandle, Options, PanelInput, RestoreReport,
    StateRequester, Stats, Status, SynthCatalog, SynthState,
};

use crate::config;
use crate::helpers::Helpers;
use crate::state::SavedState;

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
    /// The engine could not use the project's saved state; it is kept in the project (see
    /// `state::KeptStates`).
    pub old_state_kept: bool,
}

/// Shared engine state. Created once per plugin instance and cloned into the editor.
pub struct Hub {
    slot: Mutex<Slot>,
    handoff: Mutex<Handoff>,
    /// Whether the editor is open and wants the framebuffer published.
    framebuffer_wanted: AtomicBool,
    /// Whether the editor wants the 4× HD vector renderer active (`SkinMode::Hd`).
    hd_wanted: AtomicBool,
    /// Bumped whenever the engine is replaced, so the editor can re-send its panel state.
    generation: AtomicU64,
    /// Latency reported to the host, in milliseconds, as `f32` bits.
    latency_ms: AtomicU32,
    /// The BUFFER choice and the host block's floor under it (see `buffer`).
    buffer: crate::buffer::Setting,
    /// Set by the editor's PANIC key; the audio thread sends all-notes-off and clears it.
    all_notes_off: AtomicBool,
    /// The saved state: the newest delta, the one waiting for the next start, the refresher's
    /// bookkeeping. See `state`.
    pub(crate) saved: SavedState,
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
    /// Every helper thread this instance starts (refresher, park, flush, perf log, engine stops),
    /// joined by [`Hub::stop`]. See `helpers`.
    pub(crate) helpers: Helpers,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(Slot::default()),
            handoff: Mutex::new(Handoff::default()),
            framebuffer_wanted: AtomicBool::new(false),
            hd_wanted: AtomicBool::new(true),
            generation: AtomicU64::new(0),
            latency_ms: AtomicU32::new(0),
            buffer: crate::buffer::Setting::new(),
            all_notes_off: AtomicBool::new(false),
            saved: {
                // Start the saved state's clock here, not on the audio thread's first MIDI message.
                crate::state::epoch();
                SavedState::default()
            },
            parked: AtomicBool::new(false),
            park_generation: AtomicU64::new(0),
            mute_epoch: Instant::now(),
            mute_deadline_ns: AtomicU64::new(0),
            mute_begin_ns: AtomicU64::new(0),
            mute_acknowledged: AtomicBool::new(false),
            helpers: Helpers::default(),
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
        let running = {
            let slot = self.lock_slot();
            slot.package.as_deref() == Some(package) && slot.engine_card == card && slot.engine.is_some()
        };
        if !running {
            self.set_package_and_card(package, card, false);
        }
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
            // A card's state never runs on another card's OS: the running card's state is kept,
            // and the chosen card starts from its own kept state, or fresh.
            self.swap_card_states(card);
            self.set_package_and_card(&package, card, false);
        }
    }

    /// The V-Card the hub should run (see [`Hub::prefer_card`]).
    #[must_use]
    pub fn card(&self) -> CardMode {
        self.lock_slot().card
    }

    /// Replace the engine with one that runs `package` on the current card.
    pub fn set_package(&self, package: &Path) {
        let card = self.lock_slot().card;
        self.set_package_and_card(package, card, false);
    }

    /// Replace the engine with one that runs `package` and `card`. The old engine is stopped on a
    /// helper thread, because joining its worker can take a while. The audio thread switches to the
    /// new port at its next block, without losing MIDI on the way.
    fn set_package_and_card(&self, package: &Path, card: CardMode, discard_pending_restore: bool) {
        // The plugin is being dropped: no engine is started any more.
        if self.saved.is_stopping() {
            return;
        }
        self.unpark();
        let old = {
            let mut slot = self.lock_slot();
            slot.package = Some(package.to_path_buf());
            slot.card = card;
            slot.error = None;
            slot.engine.take()
        };
        self.generation.fetch_add(1, Ordering::Relaxed);
        // The port the audio thread last retired is no longer needed; drop it here, not there.
        let retired = self.lock_handoff().retired.take();
        drop(retired);
        if let Some(old) = old {
            self.stop_in_background(old);
        }

        let pending = self.saved.take_pending();
        let restore = if discard_pending_restore { None } else { pending };
        match Self::start(package, card, restore, self.fill_frames()) {
            Ok(mut handle) => {
                handle.set_framebuffer_enabled(self.framebuffer_wanted.load(Ordering::Relaxed));
                handle.set_hd_enabled(self.hd_wanted.load(Ordering::Relaxed));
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

    fn park_for(self: &Arc<Self>, grace: Duration) {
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

    fn start(package: &Path, card: CardMode, restore: Option<Vec<u8>>, fill: usize) -> Result<EngineHandle, String> {
        let cache = config::cache_dir().ok_or("no application support folder for the snapshot cache")?;
        let options = Options { target_fill_frames: fill, ..Options::default() };
        let config = Config { card, options, restore, ..Config::new(package, cache) };
        Engine::start(config).map_err(|e| format!("could not start the engine thread: {e}"))
    }

    /// Whether an engine handle is held (started or starting).
    pub(crate) fn has_engine(&self) -> bool {
        self.lock_slot().engine.is_some()
    }

    /// The package the engine was started with, if any.
    pub(crate) fn package(&self) -> Option<PathBuf> {
        self.lock_slot().package.clone()
    }

    /// A requester for the engine, if it is ready. The slot lock is released before any waiting.
    pub(crate) fn ready_requester(&self) -> Option<(StateRequester, CardMode)> {
        let slot = self.lock_slot();
        let engine = slot.engine.as_ref()?;
        matches!(engine.status(), Status::Ready { .. }).then(|| (engine.state_requester(), slot.engine_card))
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
    fn offer_audio(&self, audio: AudioPort) {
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

    /// Whether the output should be muted now: a request is still within its hold.
    #[must_use]
    pub fn mute_wanted(&self) -> bool {
        self.mute_wanted_at(Instant::now())
    }

    /// [`Hub::mute_wanted`] at the clock time `now`.
    fn mute_wanted_at(&self, now: Instant) -> bool {
        self.mute_ns(now) < self.mute_deadline_ns.load(Ordering::Acquire)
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

    /// Queue an input for the front-panel model. `false` when no engine is running.
    pub fn panel_input(&self, input: PanelInput) -> bool {
        self.saved.note_input();
        self.lock_slot().engine.as_ref().is_some_and(|e| e.send_panel_input(input))
    }

    /// Turn framebuffer publishing on or off. Applied now and to every engine started later.
    pub fn set_framebuffer_wanted(&self, on: bool) {
        self.framebuffer_wanted.store(on, Ordering::Relaxed);
        if let Some(engine) = self.lock_slot().engine.as_ref() {
            engine.set_framebuffer_enabled(on);
        }
    }

    /// Turn live 4× HD vector rendering on or off. Applied now and to every engine started later.
    pub fn set_hd_wanted(&self, on: bool) {
        self.hd_wanted.store(on, Ordering::Relaxed);
        if let Some(engine) = self.lock_slot().engine.as_ref() {
            engine.set_hd_enabled(on);
        }
    }

    /// Queue raw MIDI bytes (Roland `SysEx` `DT1` or Bank Select + PC) to the engine's MIDI RX.
    pub fn send_midi_raw(&self, bytes: Vec<u8>) -> bool {
        self.saved.note_input();
        self.lock_slot().engine.as_ref().is_some_and(|e| e.send_midi_raw(bytes))
    }

    /// Queue the messages of a loaded `.syx` file to the engine. Returns `false` with no engine running.
    pub fn send_sysex_file(&self, messages: Vec<Vec<u8>>) -> bool {
        self.saved.note_input();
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
        self.saved.note_input();
        self.lock_slot().engine.as_ref().is_some_and(|e| e.load_patches(patches))
    }

    /// The outcome of the last [`Hub::load_patches`], once. `None` with no engine running or none waiting.
    pub fn take_patch_load(&self) -> Option<PatchLoadResult> {
        self.lock_slot().engine.as_ref()?.take_patch_load()
    }

    /// The latest framebuffer (`0x00RRGGBB`), when publishing is on and an engine runs.
    pub fn framebuffer(&self) -> Option<Vec<u32>> {
        self.lock_slot().engine.as_ref()?.framebuffer()
    }

    /// Latest live V-Synth XT Temporary Patch state when newer than `seen_generation`.
    pub fn synth_state(&self, seen_generation: u64) -> Option<SynthState> {
        self.lock_slot().engine.as_ref()?.synth_state(seen_generation)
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
    }

    pub fn buffer(&self) -> crate::buffer::Buffer {
        self.buffer.buffer()
    }

    /// Record the host's block size as a floor under the BUFFER choice (see `buffer::floor_frames`).
    pub fn set_fill_floor(&self, frames: usize) {
        self.buffer.set_floor(frames);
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
    pub(crate) fn engine_stats(&self) -> Option<Stats> {
        self.lock_slot().engine.as_ref().map(EngineHandle::stats)
    }

    /// The native DSP kernel gate's last decision, for perf.log.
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
            old_state_kept: slot.engine.as_ref().is_some_and(|e| {
                matches!(e.status(), Status::Ready { .. }) && matches!(e.restore_report(), RestoreReport::Fresh(_))
            }),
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

    fn lock_handoff(&self) -> MutexGuard<'_, Handoff> {
        self.handoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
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
                let _turn = hub.saved.hold_turn();
                held_tx.send(()).expect("signal");
                std::thread::sleep(Duration::from_millis(200));
            }).expect("spawn the turn holder")
        };
        held_rx.recv().expect("the refresh turn is held");
        hub.saved.note_change();
        hub.save_soon();
        assert_eq!(hub.helpers.live().load(Ordering::SeqCst), 1, "the flush is in flight");
        // Long enough for the flush to reach the refresh and wait for its turn.
        std::thread::sleep(Duration::from_millis(50));
        let took = stop_and_check(&hub, "flush in progress");
        assert!(took >= Duration::from_millis(100), "the stop did not wait for the flush ({took:?})");
        holder.join().expect("turn holder");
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
        hub.saved.note_change();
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
    fn params_on(hub: &Arc<Hub>) -> crate::VxtParams {
        crate::VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: Mutex::new(String::new()),
            backlight: Mutex::new(String::new()),
            skin: Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(hub)),
            daw_sync: Mutex::new(String::new()),
            card: crate::state::CardField::new(Arc::clone(hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(hub)),
            machine_state_kept: crate::state::KeptStates::new(Arc::clone(hub)),
        }
    }

    /// Switching the V-Card keeps the running card's state in the project, and switching back
    /// restores it: a card switch never throws a state away.
    #[test]
    fn a_card_switch_keeps_the_state_and_switching_back_restores_it() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        hub.offer_restore(&[1, 2, 3]);
        let state = crate::state::encode_base64(&[1, 2, 3]);
        assert_eq!(*hub.saved.text(), state);

        hub.set_card(CardMode::Vc1);
        assert!(hub.saved.text().is_empty(), "the VC-1 starts fresh");
        assert_eq!(*hub.saved.kept_text(), format!("vsynth {state}\n"), "the V-Synth state is kept");

        hub.set_card(CardMode::VSynth);
        assert_eq!(*hub.saved.text(), state, "the V-Synth state is back as the state to save");
        assert!(hub.saved.kept_text().is_empty());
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

        use nih_plug::params::persist::serialize_field;
        use nih_plug::prelude::Params;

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
                    let _ = hub.framebuffer();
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
        use nih_plug::params::persist::PersistentField;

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
