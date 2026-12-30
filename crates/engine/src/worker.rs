//! The worker thread: obtains a machine at the play screen (snapshot or boot), then keeps the
//! ring filled with DSP frames and applies queued MIDI at the right cycle.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use machine::Machine;
use machine::dsp::{CPU_HZ, SAMPLE_RATE};

use crate::patchbay::Patch;
use crate::controllers::CONTROLLER_SETTLE_CYCLES;
use crate::disk::DiskWorker;
use crate::flow::{FlowRunner, Restored};
use crate::card_sysex::{self, CardImage, Model, PatchNames, SysexOutbox, SysexParser};
use crate::cache;
use crate::engine::{CardMode, Config, Options, PanelInput, Status};
use crate::framebuffer::Framebuffer;
use crate::load_mute::{Load, LoadHold, LoadHolds};
use crate::p00::{PatchFile, PatchLoadResult};
use crate::pc_card::CardSlot;
use crate::port::TimedMidi;
use crate::setup;
use crate::shared::Shared;
use crate::state::{self, RestoreReport, StateQueue, StateRequest};
use crate::synth_state::{self, ClockDt1, SynthState};

/// Full scale of a DSP output word: the chip's 24-bit sample sits in the top 24 bits of the
/// 32-bit word (`GRAM << 8`), so full scale is 2^31. (2^28 is the scale of the pre-DSP voice
/// slots, not of the DSP output; using it here made the output 18 dB too hot and clipped.)
const FULL_SCALE: f32 = 2_147_483_648.0;
/// Cycles per boot step; the stop flag is checked between steps.
const BOOT_STEP_CYCLES: u64 = 100_000_000;
/// Settle time after a forwarded Program Change before the card is asked for its patch: 100 ms.
const PATCH_SETTLE_CYCLES: u64 = CPU_HZ / 10;
/// How often a VC card's temporary area is read again while nothing else is queued, so the image
/// follows patch changes from the host's MIDI and edits made on the firmware's own screen.
const CARD_REFRESH_CYCLES: u64 = CPU_HZ * 3 / 2;
/// How long a queued flow waits for the clock source to be parked before it starts anyway.
const PARK_TIMEOUT_CYCLES: u64 = CPU_HZ * 2;
/// Most guard lines kept between two takes (profiling builds only).
#[cfg(feature = "profiling")]
const GUARD_LINES: usize = 32;
/// Sleep when the ring is full.
const IDLE_SLEEP: Duration = Duration::from_micros(500);
/// The longest the worker produces audio without a pass of its main loop, which takes the panel's
/// and the host's messages and moves the disk and the flows on. A host that pulls faster than the
/// machine runs keeps the ring short of its fill, so without this limit nothing was served for as
/// long as the underruns lasted, and a disk operation ran out of time waiting.
const SERVE_EVERY: Duration = Duration::from_millis(5);
/// Framebuffer publishing interval (~60 Hz for snappy HD & LCD responsiveness).
const FB_INTERVAL: Duration = Duration::from_millis(16);
/// How often the native DSP's counters are published.
const DSP_INTERVAL: Duration = Duration::from_millis(250);
/// Time the firmware gets to answer the last `SysEx` sent, after it has been sent: 100 ms.
const REPLY_CYCLES: u64 = CPU_HZ / 10;
/// How long, from the card's start, the worker keeps giving the machine time while stored patch
/// names are still missing: 10 s. The firmware answers the 64 name requests more slowly than they
/// are sent, so its replies trail the last request by about a second.
const NAMES_CYCLES: u64 = CPU_HZ * 10;
/// How long the ring must have stayed full before the host is taken to have stopped pulling audio.
/// While the host is stopped, queued card work still needs machine time, so the worker runs it.
const HOST_IDLE_AFTER: Duration = Duration::from_millis(250);

/// Extra external input frames kept beyond one chunk's worth, so a chunk never runs short of input.
const EXT_INPUT_MARGIN_FRAMES: usize = 256;

/// Compile threads once the warm-up queue has drained. Two threads drain the warm list at start (one
/// thread tripled the startup dropout at the Lowest buffer); after that one thread spreads the
/// program-change compile bursts out, which lowers the process's CPU peaks.
const STEADY_COMPILE_THREADS: usize = 1;

/// A MIDI message with the machine cycle at which it takes effect.
struct Scheduled {
    cycle: u64,
    msg: TimedMidi,
}

/// What the audio side and the editor send to the worker.
pub(crate) struct Inputs<'a> {
    pub in_frames: &'a mut rtrb::Consumer<[f32; 2]>,
    pub midi: &'a mut rtrb::Consumer<TimedMidi>,
    pub panel: &'a mpsc::Receiver<PanelInput>,
    pub state: &'a mpsc::Receiver<StateRequest>,
}

/// Worker entry point. Errors become `Status::Failed`.
pub(crate) fn run(
    config: &Config,
    shared: &Arc<Shared>,
    stop: &AtomicBool,
    frames: &mut rtrb::Producer<[f32; 2]>,
    inputs: &mut Inputs<'_>,
    ring_capacity: usize,
    boot: LoadHold,
) {
    let started = Instant::now();
    // Dropped with everything else here when the worker ends, however it ends.
    let mut holds = LoadHolds::starting(boot);
    // The card's file is read on a helper thread while the machine is loaded.
    let mut card_slot = CardSlot::new(config.pc_card.clone());
    card_slot.publish(&shared.card_status, &shared.card_results);
    if config.pc_card.is_some() {
        shared.card_pending_in.fetch_sub(1, Ordering::AcqRel);
    }
    let outcome = (|| -> Result<()> {
        let hash = cache::hash_file(&config.package)
            .with_context(|| format!("hashing {}", config.package.display()))?;
        fs::create_dir_all(&config.cache_dir)
            .with_context(|| format!("creating {}", config.cache_dir.display()))?;
        // An older build's plain snapshot becomes the sealed one before anything reads the cache.
        cache::adopt_plain_snapshot(&config.cache_dir, &hash, CardMode::VSynth);
        if config.card != CardMode::VSynth {
            cache::adopt_plain_snapshot(&config.cache_dir, &hash, config.card);
        }
        let base_snap = cache::snapshot_path_for(&config.cache_dir, &hash, CardMode::VSynth);
        let snap = cache::snapshot_path_for(&config.cache_dir, &hash, config.card);
        // A saved state is rebuilt on the cached boot snapshot (booted first if the cache has none).
        // When it cannot be used, the engine starts as it would without one, and says why.
        let mut booted: Option<Machine> = None;
        let restored = match config.restore.as_deref() {
            None => None,
            Some(delta) => {
                // A snapshot that does not open here (missing, an older build's plain file, or another
                // computer's) is rebuilt first, so the saved state is not dropped for it. The machine this
                // start boots is kept: it is the fallback when the file it wrote does not open.
                if state::base_payload(&snap, &hash).is_err() {
                    match boot_card(config, shared, stop, &hash, &base_snap, &snap)? {
                        Some(m) => booted = Some(m),
                        None => return Ok(()),
                    }
                }
                Some(restore_saved(delta, &hash, &snap, booted.as_ref()))
            }
        };
        let (mut m, from_cache, report) = match restored {
            Some(Ok(m)) => {
                cache::remove_stale_snapshots(&config.cache_dir, &hash, config.card, &snap);
                (m, booted.is_none(), RestoreReport::Restored)
            }
            other => {
                let report = match other {
                    Some(Err(reason)) => RestoreReport::Fresh(reason),
                    _ => RestoreReport::NotRequested,
                };
                if let Some(fresh) = booted {
                    // This start booted, so the machine is as fresh as it gets: no second boot.
                    (fresh, false, report)
                } else {
                    let cached = if snap.is_file() {
                        shared.set_status(Status::LoadingSnapshot);
                        cache::load_snapshot(&snap, &hash).ok()
                    } else {
                        None
                    };
                    match cached {
                        Some(m) => {
                            cache::remove_stale_snapshots(&config.cache_dir, &hash, config.card, &snap);
                            (m, true, report)
                        }
                        None => match boot_card(config, shared, stop, &hash, &base_snap, &snap)? {
                            Some(m) => (m, false, report),
                            None => return Ok(()),
                        },
                    }
                }
            }
        };
        // The card's tables are checked against its disk files on the machine as the boot snapshot
        // holds it: a restored state's tables hold the user's changes (see `card_tables::verify`).
        let card_check = CardCheck::start(config, &hash, &snap, &m, report == RestoreReport::Restored);
        let mut peek = None;
        if report == RestoreReport::Restored {
            state::resume(&mut m, &config.options).map_err(anyhow::Error::msg)?;
            state::release_held_notes(&mut m);
            peek = RestorePeek::start(config, &hash, &snap, &m);
        } else {
            prepare(&mut m, &config.options)?;
        }
        // Before any code is compiled, because it is compiled around the stops that this needs.
        let patch = config.patchbay.as_ref().map(|slot| Patch::new(slot, &mut m, config.options.chunk_cycles));
        attach_code_cache(&mut m, config, &hash);
        let warm = crate::warm::warm_up(
            &mut m,
            &config.options,
            &config.cache_dir,
            &hash,
            config.card,
            stop,
            shared,
        );
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let learner = config
            .options
            .warm_jit
            .then(|| Learner::new(crate::warm::learned_path(&config.cache_dir, &hash, config.card), &m));
        // Publish static catalog (512 patches + PCM waveforms), initial live synth state, and an
        // initial 320×240 LCD frame before reporting Ready so frame 1 is instantaneous in both skins.
        let mut synth_sync = SynthSync::init(&m, shared, &config.framebuffer);
        let mut card = CardSync::new(config.card);
        let origin = m.cycles;
        state::prepare(&m, shared);
        shared.set_restore(report);
        shared.set_status(Status::Ready { from_cache, elapsed: started.elapsed() });
        // Compact the code file after Ready, on its writer thread, when it holds many stale copies.
        if let Some(cache) = m.jit.as_deref().and_then(|jit| jit.code_cache()).filter(|c| c.needs_compaction()) {
            cache.compact_in_background(warm);
        }
        let ring = Ring {
            capacity: ring_capacity,
            target: config.options.target_fill_frames,
            preroll: config.options.preroll_frames,
            max_target: config.options.max_fill_frames.max(config.options.target_fill_frames),
        };
        let state_queue = StateQueue {
            rx: inputs.state,
            package: Arc::from(hash.as_str()),
            snap: Arc::from(snap.as_path()),
            spare: &shared.state_buffer,
            preset_spare: &shared.preset_buffer,
            card: card_check.finish(),
            threads: &shared.delta_threads,
            parked: &shared.parked_buffers,
        };
        let queues = Queues {
            frames,
            in_frames: &mut *inputs.in_frames,
            midi: &mut *inputs.midi,
            panel: inputs.panel,
            state: state_queue,
        };
        play(&mut m, origin, config, shared, stop, queues, ring, &mut synth_sync, &mut card, &mut card_slot, &mut holds, learner, peek, patch);
        // The card's last changes reach its file, and the file is released, before the engine ends.
        card_slot.shutdown(Some(&mut m));
        Ok(())
    })();
    card_slot.shutdown(None);
    card_slot.publish(&shared.card_status, &shared.card_results);
    if let Err(e) = outcome {
        shared.set_status(Status::Failed(format!("{e:#}")));
    }
}

/// The check that a card's tables are where [`card_tables::verify`] expects them, on the machine as
/// the boot snapshot holds it, and the card it gives the tables of.
struct CardCheck {
    /// The card whose tables a card read may copy, once settled: `None` for the V-Synth OS or a
    /// check that failed.
    model: Option<Model>,
    /// The check's helper thread while it runs (see [`CardCheck::start`]); its answer replaces
    /// `model`.
    running: Option<JoinHandle<Option<Model>>>,
}

impl CardCheck {
    /// A check settled at once.
    const fn done(model: Option<Model>) -> Self {
        Self { model, running: None }
    }

    /// Start the check for the card the engine runs. `m` is the boot machine unless `restored`: a
    /// restored machine's tables hold the user's changes and its disk may too, so the boot snapshot
    /// `snap` is loaded for the check, on a helper thread that runs while the worker warms up the
    /// JIT, and [`finish`](Self::finish) waits for it.
    fn start(config: &Config, hash: &str, snap: &Path, m: &Machine, restored: bool) -> Self {
        let Some(model) = Model::from_card(config.card) else { return Self::done(None) };
        if !restored {
            return Self::done(crate::card_tables::verify(m, model).then_some(model));
        }
        let (hash, snap) = (hash.to_owned(), snap.to_path_buf());
        std::thread::Builder::new()
            .name("vxt-card-check".into())
            .spawn(move || {
                let _utility = crate::qos::set_utility();
                let boot = cache::load_snapshot(&snap, &hash).ok()?;
                crate::card_tables::verify(&boot, model).then_some(model)
            })
            .map_or(Self::done(None), |handle| Self { model: None, running: Some(handle) })
    }

    /// The card whose tables a card read may copy, once the check has ended.
    fn finish(mut self) -> Option<Model> {
        match self.running.take() {
            Some(handle) => handle.join().ok().flatten(),
            None => self.model,
        }
    }
}

/// A check dropped before [`CardCheck::finish`] (the worker left its start early: a failed resume
/// or preparation, or a stop during the warm-up) waits for its thread, so no thread of the engine
/// runs once the worker has ended, as `Hub::stop` promises the host.
impl Drop for CardCheck {
    fn drop(&mut self) {
        if let Some(handle) = self.running.take() {
            let _ = handle.join();
        }
    }
}

/// Whether the internal disk and the PC card have been idle long enough for a card read: the gate as
/// the flows' settling waits use it (see [`crate::flow`]), noted once per chunk.
fn disk_quiet(gate: &mut crate::disk::QuietGate, m: &Machine) -> bool {
    gate.observe(m);
    gate.is_quiet(m) && (m.card().is_none() || gate.is_quiet_on(m, crate::disk::Backing::Card))
}

/// The look at where the V-Synth OS of a machine just restored from `config.restore` is (see
/// [`crate::flow::peek_restored`]), taken on a helper thread (`vxt-peek`) while the worker starts
/// up, so it adds nothing to the start. It runs on a second machine restored from the same delta:
/// the worker's machine is not touched. Dropping it cancels the look and joins the thread.
struct RestorePeek {
    rx: mpsc::Receiver<Restored>,
    cancel: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// When the look started (wall time), for the give-up.
    started: Instant,
    /// Set once the look was dropped unanswered: how long it ran.
    gave_up_after: Option<Duration>,
}

/// Wall time a restore look may run before it is dropped, and the state left as it is. A state saved
/// on a DISK screen then stays on that screen (silent, and deaf to MIDI) until EXIT is pressed on the
/// panel.
const PEEK_GIVE_UP: Duration = Duration::from_secs(10);

/// The threads of looks given up, joined when the guard drops: at the worker's exit, and as `play`
/// unwinds. A look is never joined where it is given up (see [`settle_peek`]).
#[derive(Default)]
struct AbandonedLooks(Vec<(Duration, JoinHandle<()>)>);

impl Drop for AbandonedLooks {
    fn drop(&mut self) {
        for (_, handle) in self.0.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Take the look's answer once it is in, or once it has run out of time (see [`RestorePeek::poll_at`]).
/// A look given up keeps its thread in `abandoned`, joined when the worker exits, never here.
fn settle_peek(
    peek: &mut Option<RestorePeek>,
    now: Instant,
    abandoned: &mut Vec<(Duration, JoinHandle<()>)>,
) -> Option<Restored> {
    let answer = peek.as_mut()?.poll_at(now)?;
    if let Some(mut look) = peek.take()
        && let Some(handle) = look.handle.take()
    {
        abandoned.push((look.gave_up_after.unwrap_or_default(), handle));
    }
    Some(answer)
}

/// Whether captures and preset reads are held busy: a flow runs, or a restore look is in progress.
fn flow_or_peek_busy(flow_busy: bool, peek: Option<&RestorePeek>) -> bool {
    flow_busy || peek.is_some()
}

impl RestorePeek {
    /// Start the look, unless `m` runs a card OS (no DISK screens the flows know) or the thread
    /// cannot be started (then the state is left as it is, as before).
    fn start(config: &Config, hash: &str, snap: &Path, m: &Machine) -> Option<Self> {
        if config.card != CardMode::VSynth || !crate::synth_state::is_vsynth_os_active(m) {
            return None;
        }
        let delta = config.restore.clone()?;
        let (hash, snap) = (hash.to_owned(), snap.to_path_buf());
        // Without the JIT (compiling for one look costs more than it saves), with idle skipping.
        let options = Options { jit: false, ..config.options.clone() };
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let stop = Arc::clone(&cancel);
        let handle = std::thread::Builder::new()
            .name("vxt-peek".into())
            .spawn(move || {
                let _utility = crate::qos::set_utility();
                let _gone = tx.send(peek_copy(&delta, &hash, &snap, &options, &stop));
            })
            .ok()?;
        Some(Self { rx, cancel, handle: Some(handle), started: Instant::now(), gave_up_after: None })
    }

    /// Where the OS was found, once the look has ended. A look still unanswered after `PEEK_GIVE_UP`
    /// is cancelled and counts as `Elsewhere`.
    fn poll_at(&mut self, now: Instant) -> Option<Restored> {
        let restored = match self.rx.try_recv() {
            Ok(restored) => restored,
            Err(mpsc::TryRecvError::Empty) if now.saturating_duration_since(self.started) >= PEEK_GIVE_UP => {
                // Not joined here: the thread may be starved, and the worker must not wait for it.
                self.cancel.store(true, Ordering::Relaxed);
                self.gave_up_after = Some(now.saturating_duration_since(self.started));
                return Some(Restored::Elsewhere);
            }
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Restored::Elsewhere,
        };
        // The answer is sent last, so the thread is at its end: the join is quick.
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        Some(restored)
    }
}

impl Drop for RestorePeek {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Restore `delta` again on a machine of its own and look where its OS is.
fn peek_copy(delta: &[u8], hash: &str, snap: &Path, options: &Options, cancel: &AtomicBool) -> Restored {
    let Ok(mut copy) = state::restore(delta, hash, snap) else { return Restored::Elsewhere };
    if cancel.load(Ordering::Relaxed) {
        return Restored::Elsewhere;
    }
    if state::resume(&mut copy, options).is_err() || cancel.load(Ordering::Relaxed) {
        return Restored::Elsewhere;
    }
    // Its audio is never heard: none is kept.
    copy.board.dsp.set_capture_limit(0);
    crate::flow::peek_restored(&mut copy, cancel)
}

/// Boot the requested card (`VSynth`, `Vc1`, or `Vc2`) and cache its snapshot atomically.
///
/// For `Vc1` (D-50) and `Vc2` (Vocal Designer), starts from the cached V-Synth 2.0 boot snapshot
/// (booting V-Synth first if not cached), opens the Live Switching screen via `Switch::Transform`,
/// touches the selected card tile, runs until the card's play screen settles, and caches the result.
fn boot_card(
    config: &Config,
    shared: &Shared,
    stop: &AtomicBool,
    hash: &str,
    base_snap: &Path,
    target_snap: &Path,
) -> Result<Option<Machine>> {
    if config.card == CardMode::VSynth {
        return boot(config, shared, stop, hash, target_snap);
    }
    let mut m = if base_snap.is_file() {
        shared.set_status(Status::LoadingSnapshot);
        match cache::load_snapshot(base_snap, hash) {
            Ok(m) => {
                cache::remove_stale_snapshots(&config.cache_dir, hash, CardMode::VSynth, base_snap);
                m
            }
            Err(_) => match boot(config, shared, stop, hash, base_snap)? {
                Some(m) => m,
                None => return Ok(None),
            },
        }
    } else {
        match boot(config, shared, stop, hash, base_snap)? {
            Some(m) => m,
            None => return Ok(None),
        }
    };
    prepare(&mut m, &config.options)?;
    m.set_block_timing(false);
    if m.board.model != machine::Model::VSynthXt {
        anyhow::bail!("VC-1 and VC-2 cards are only built into V-Synth XT OS packages");
    }

    // Step 1: Tap TRANSFORM to open the Live Switching screen.
    m.tap_switch(machine::panel::Switch::Transform);
    let t_menu = m.cycles + 80_000_000;
    m.run_cycles(t_menu);
    m.board.dsp.take_capture();
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }

    // Step 2: Touch the target V-Card tile on the Live Switching screen.
    let (tx, ty) = match config.card {
        CardMode::Vc1 => (160.0, 135.0),
        CardMode::Vc2 => (263.0, 135.0),
        CardMode::VSynth => unreachable!(),
    };
    m.set_touch(tx, ty, true);
    let t_rel = m.cycles + 25_000_000;
    m.run_cycles(t_rel);
    m.set_touch(tx, ty, false);
    m.board.dsp.take_capture();

    // Step 3: Run until the card boots to its stable play screen (~3.2B-3.6B cycles).
    let switch_start = m.cycles;
    let vc_boot_cycles: u64 = match config.card {
        CardMode::Vc1 => 3_800_000_000,
        CardMode::Vc2 => 3_600_000_000,
        CardMode::VSynth => unreachable!(),
    };
    let step: u64 = 100_000_000;
    let mut last_vram = m.board.video.writes;
    let mut last_dma1 = m.board.soc.dmac.stats[1].completed;
    let mut quiet = 0u32;

    while m.cycles - switch_start < vc_boot_cycles {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let next = (m.cycles + step).min(switch_start + vc_boot_cycles);
        m.run_cycles(next);
        m.board.dsp.take_capture();

        let elapsed = m.cycles - switch_start;
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "a percentage")]
        let percent = (elapsed as f64 / vc_boot_cycles as f64 * 100.0).min(99.0) as f32;
        shared.set_status(Status::Booting { percent });

        // For VC-2 we can finish slightly early once DMA audio is steady and VRAM has settled.
        if config.card == CardMode::Vc2 && elapsed >= 2_400_000_000 {
            let vw = m.board.video.writes;
            let d1 = m.board.soc.dmac.stats[1].completed;
            let app_state = m.board.ram_value(0x080F_21B4, 4).unwrap_or(0);
            if app_state == 2 && d1.saturating_sub(last_dma1) > 50 && vw == last_vram {
                quiet += 1;
                if quiet >= 3 {
                    break;
                }
            } else {
                quiet = 0;
            }
            last_vram = vw;
            last_dma1 = d1;
        }
    }

    // The card is only booted if its OS replaced V-Synth. A missed touch or shifted timing leaves the
    // V-Synth OS (or a half-switched machine) running, which must never be cached under the card name.
    if crate::synth_state::is_vsynth_os_active(&m) {
        let card = match config.card {
            CardMode::Vc1 => "VC-1",
            CardMode::Vc2 => "VC-2",
            CardMode::VSynth => unreachable!(),
        };
        anyhow::bail!(
            "{card} did not start: the V-Synth OS is still running after the card switch \
             (the Live Switching tap may have missed)"
        );
    }

    cache_snapshot(config, &m, hash, config.card, target_snap);
    m.set_block_timing(config.options.jit && config.options.jit_block_timing);
    Ok(Some(m))
}

/// Rebuild a saved state on the boot snapshot at `snap`. The file is the base when it opens. When it does
/// not, and this start booted (`booted`), the machine that was booted is the base instead: its snapshot
/// bytes are the ones the file was written from, so the saved state still restores exactly.
fn restore_saved(delta: &[u8], hash: &str, snap: &Path, booted: Option<&Machine>) -> Result<Machine, String> {
    match booted {
        Some(fresh) if state::base_payload(snap, hash).is_err() => {
            let base = fresh
                .snapshot_bytes()
                .and_then(|bytes| machine::delta::snapshot_payload_from(bytes.as_slice()))
                .map_err(|e| format!("reading the boot snapshot: {e}"))?;
            state::restore_on(delta, hash, &base)
        }
        _ => state::restore(delta, hash, snap),
    }
}

/// Write a machine's boot snapshot to `target` for `hash` and `card`, sealed (see [`cache::save_snapshot`]),
/// which writes through a temp file of its own, then renames it. A failed write does not fail the start:
/// the machine runs on without a cache file. After a successful write, the other snapshots of this hash
/// and card are removed.
fn cache_snapshot(config: &Config, m: &Machine, hash: &str, card: CardMode, target: &Path) {
    if cache::save_snapshot(m, target, hash).is_ok() {
        cache::remove_stale_snapshots(&config.cache_dir, hash, card, target);
    }
}

/// Boot the package to the play screen and save the snapshot atomically (see [`cache_snapshot`]).
/// Returns `None` if stopped first.
fn boot(config: &Config, shared: &Shared, stop: &AtomicBool, hash: &str, snap: &Path) -> Result<Option<Machine>> {
    let opts = &config.options;
    let pkg = vsynth_pkg::load(&config.package)
        .with_context(|| format!("loading {}", config.package.display()))?;
    let xt = matches!(pkg.model, vsynth_pkg::Model::VSynthXt);
    let nand = setup::nand_image(&pkg)?;
    let mut m = Machine::new(pkg.flash, setup::machine_model(pkg.model), xt.then_some(nand.raw));
    m.board.log_new_io = false;
    prepare(&mut m, opts)?;
    // Boots run in exact timing: the snapshot must not depend on when the compile threads install
    // code, because saved states are deltas against it (block timing resumes once it is written).
    m.set_block_timing(false);
    #[allow(clippy::cast_precision_loss, reason = "boot cycle counts stay far below 2^52")]
    let total = opts.boot_cycles.max(1) as f64;
    while m.cycles < opts.boot_cycles {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let target = (m.cycles + BOOT_STEP_CYCLES).min(opts.boot_cycles);
        m.run_cycles(target);
        m.board.dsp.take_capture();
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "a percentage")]
        #[allow(clippy::cast_precision_loss, reason = "a percentage")]
        let percent = (m.cycles as f64 / total * 100.0).min(100.0) as f32;
        shared.set_status(Status::Booting { percent });
    }
    // A boot is always of V-Synth 2.0, whichever card is requested: a card's boot starts from this file.
    cache_snapshot(config, &m, hash, CardMode::VSynth, snap);
    m.set_block_timing(opts.jit && opts.jit_block_timing);
    Ok(Some(m))
}

/// Open the JIT code file of this package, hash and card under the JIT's block-timing mode, and attach
/// it to the machine's JIT (see [`sh4_jit::Jit::attach_code_cache`]). Called once at start, after the
/// machine's JIT is set up for play, so the file is never opened during play. Nothing is attached
/// unless the option is on and the JIT compiles on its worker. Errors are silent: the JIT then
/// compiles as it would without a cache. Other code files of this hash and card are removed when the
/// file can be written, since their keys no longer match this build. The file's key and each entry's MAC
/// are bound to this computer and the firmware, so a file copied from elsewhere is never used.
fn attach_code_cache(m: &mut Machine, config: &Config, hash: &str) {
    if !config.options.jit_code_cache {
        return;
    }
    let Some(jit) = m.jit.as_deref_mut() else { return };
    if !jit.is_async() {
        return;
    }
    let block_timing = jit.block_timing();
    let Some(key) = cache::code_cache_key(jit.backend(), block_timing, hash, &config.cache_dir) else { return };
    let Some(mac) = crate::machine_id::cache_key(crate::machine_id::KeyPurpose::CodeCache, hash, &config.cache_dir)
    else {
        return;
    };
    let path = cache::code_cache_path(&config.cache_dir, hash, config.card, key);
    let code = sh4_jit::code_cache::CodeCache::open(&path, key, jit.backend(), block_timing, sh4_jit::code_cache::MacKey(mac));
    if code.is_writable() {
        cache::remove_stale_code_caches(&config.cache_dir, hash, config.card, &path);
    }
    jit.attach_code_cache(code);
}

/// Configure a machine at the play screen the way the engine runs it: idle skipping, JIT, native
/// DSP and the audio interrupt. Used for a booted machine and for a loaded snapshot alike, so both
/// start from the same state.
fn prepare(m: &mut Machine, opts: &Options) -> Result<()> {
    m.idle_skip = opts.idle_skip;
    m.idle_profile = false;
    if opts.jit && m.jit_stats().is_none() {
        m.enable_jit().map_err(|e| anyhow::anyhow!("enabling the JIT: {e}"))?;
    }
    if opts.jit {
        m.set_jit_async(opts.jit_async).map_err(|e| anyhow::anyhow!("the JIT compile thread: {e}"))?;
        m.set_block_timing(opts.jit_block_timing);
    }
    m.board.dsp_enabled = true;
    m.board.dsp.set_native_background_compile(opts.jit_async);
    m.board.dsp.set_engine(opts.dsp_engine);
    m.board.irl_sources.clear();
    setup::enable_audio(m, opts.audio_period);
    m.board.audio_capture.clear();
    Ok(())
}

/// The queues the worker talks through.
struct Queues<'a> {
    frames: &'a mut rtrb::Producer<[f32; 2]>,
    in_frames: &'a mut rtrb::Consumer<[f32; 2]>,
    midi: &'a mut rtrb::Consumer<TimedMidi>,
    panel: &'a mpsc::Receiver<PanelInput>,
    state: StateQueue<'a>,
}

/// Ring geometry as the worker sees it.
#[derive(Clone, Copy)]
struct Ring {
    /// Exact capacity of the rtrb ring.
    capacity: usize,
    /// Fill the worker keeps queued once the audio side has started.
    target: usize,
    /// Fill that opens the audio side.
    preroll: usize,
    /// Largest fill the margin may grow to after underruns.
    max_target: usize,
}

/// An underrun grows the fill by what the audio side lacked, rounded up to a multiple of this.
const FILL_GROW_STEP: usize = 512;
/// The most one increase adds: a stall longer than this is not one a margin could ride out.
const FILL_GROW_MAX: usize = 1024;
/// The least time between two increases; what is lacked in between is added up.
const FILL_GROW_INTERVAL: Duration = Duration::from_millis(250);
/// The fill shrinks by this many frames at a time. A lower target moves the MIDI stamps back at
/// once while the machine is still ahead by the old fill, so a message stamped then is applied up
/// to one step late: 64 frames is 1.5 ms, which keeps notes in time.
const FILL_SHRINK_STEP: usize = 64;
/// After an isolated underrun the margin starts to shrink once there has been none for this long.
/// The host is told the setting's latency, so the margin is audio (and notes) played later than
/// the host compensates for: it is kept no longer than it takes to see the underruns have stopped.
const FILL_RETURN_AFTER: Duration = Duration::from_secs(2);
/// Then it shrinks a step this often: 2,560 frames a second, so a margin of 1,536 frames is gone
/// in 0.6 s.
const FILL_RETURN_EVERY: Duration = Duration::from_millis(25);
/// While underruns keep coming (chronic), the margin starts to shrink only after this long without
/// one, so a machine that is too slow for the setting does not glitch again each time it returns.
const FILL_DECAY_AFTER: Duration = Duration::from_secs(15);
/// Then it shrinks a step this often: 256 frames per 15 s.
const FILL_DECAY_EVERY: Duration = Duration::from_millis(3750);
/// After a pre-buffered capture the pre-buffer goes back by this many frames at a time. Like the
/// margin's return it only makes the worker wait (no frame is dropped), and a step moves the MIDI
/// stamps back by 0.7 ms at most, so notes sent meanwhile keep their spacing.
const PREBUFFER_RETURN_STEP: usize = 32;
/// And this often: 4,096 frames in 0.9 s.
const PREBUFFER_RETURN_EVERY: Duration = Duration::from_millis(7);
/// Frames a capture keeps beyond its expected pause and a host callback: 5 ms, for a pause a
/// little longer than the longest recent one.
const CAPTURE_SLACK: usize = 221;
/// Frames beyond a host callback below which a capture gives way: 2 ms. The encode looks every
/// tenth of a millisecond, so the host still has its next callback's worth when the pause ends.
const CAPTURE_FLOOR: usize = 88;
/// Separate underrun episodes within `CHRONIC_WINDOW` that make the underruns chronic.
const CHRONIC_EPISODES: usize = 3;
/// See `CHRONIC_EPISODES`.
const CHRONIC_WINDOW: Duration = Duration::from_secs(30);
/// An episode this soon after a chronic margin came back is chronic again at once, so a slow
/// machine does not cycle between a quick return and new glitches.
const CHRONIC_RELAPSE: Duration = Duration::from_mins(1);

/// The fill the worker keeps queued: the host's setting, plus what it has added to ride out
/// underruns. Pure bookkeeping, so the steps can be tested without an engine.
///
/// A lower target only makes the worker wait: the frames already queued are all played, the ring
/// just drains to the new target before the worker makes more. Nothing is dropped or skipped.
/// A state capture paused the machine, and the ring has not held the target on two looks in a row
/// since: what the audio side lacks meanwhile is the pause's, not a want of margin, so it neither
/// grows the fill nor counts as an episode (it still holds off the shrinking). The second look
/// takes in an underrun of the pause counted just after the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
    /// No pause to make up.
    No,
    /// The ring has not held the target since the pause.
    Short,
    /// The last look found it held; the next that does ends the pause.
    Held,
}

struct FillControl {
    /// The host's setting; the fill never shrinks below it.
    base: usize,
    /// The fill kept now.
    target: usize,
    /// Largest fill the ring can hold.
    max: usize,
    /// Frames the audio side lacked since the last increase.
    shortfall: usize,
    /// Whether a state capture's pause is still being made up (see `Pause`).
    paused: Pause,
    /// The ring has held the target since the last increase. Until it has, the machine is still
    /// short of the margin it has, and a larger one would not be reached either: underruns then
    /// neither add up nor grow the fill, so a long stall is one increase, not one per interval.
    filled: bool,
    last_grow: Instant,
    /// When the last underrun was seen (or the fill last grew).
    quiet_since: Instant,
    last_shrink: Instant,
    /// When the last separate underrun episodes began, newest first. An increase starts a new
    /// episode when the one before it is at least `FILL_RETURN_AFTER` old.
    episodes: [Option<Instant>; CHRONIC_EPISODES],
    /// Underruns keep coming: the margin shrinks slowly, and is kept until it is back at the base.
    chronic: bool,
    /// When a chronic margin last came back to the base (see `CHRONIC_RELAPSE`).
    left_chronic: Option<Instant>,
    /// Frames kept beyond the target for a capture's pause (see `FillControl::prebuffer`).
    boost: usize,
    last_boost_step: Instant,
}

impl FillControl {
    fn new(base: usize, max: usize, now: Instant) -> Self {
        let base = base.min(max);
        Self {
            base,
            target: base,
            max,
            shortfall: 0,
            paused: Pause::No,
            filled: true,
            last_grow: now,
            quiet_since: now,
            last_shrink: now,
            episodes: [None; CHRONIC_EPISODES],
            chronic: false,
            left_chronic: None,
            boost: 0,
            last_boost_step: now,
        }
    }

    /// A state capture paused the machine (see `paused`).
    fn capture_paused(&mut self) {
        self.paused = Pause::Short;
    }

    /// The audio side skipped the pre-buffer (see `AudioPort::skip_boost`): it is dropped at once,
    /// not taken back over the usual steps, so the notes played meanwhile are on time.
    fn drop_boost(&mut self, now: Instant) {
        self.boost = 0;
        self.last_boost_step = now;
    }

    /// The fill the worker keeps now: the target and the pre-buffer, within the ring.
    fn goal(&self) -> usize {
        (self.target + self.boost).min(self.max)
    }

    /// What a capture expected to pause the machine for `pause` needs queued beyond the target:
    /// its floor (`capture_floor`) plus the pause in frames and `CAPTURE_SLACK`, less the target,
    /// so the pause ends with the floor still queued. At most `PREBUFFER` (a note played meanwhile
    /// is at most that late) and the ring. Saturates: any pause and pull give an answer.
    fn capture_boost(&self, pause: Duration, pull: usize) -> usize {
        // `as` saturates a float too large for the type.
        capture_floor(pull, self.target, 0, true)
            .saturating_add(pause_frames(pause))
            .saturating_add(CAPTURE_SLACK)
            .saturating_sub(self.target)
            .min(crate::state::PREBUFFER)
            .min(self.max - self.target)
    }

    /// The fill a capture waits for before it pauses the machine (see `capture_boost`).
    /// How far the fill grew above its base: the margin the machine added after underruns.
    fn margin(&self) -> usize {
        self.target.saturating_sub(self.base)
    }

    fn capture_goal(&self, pause: Duration, pull: usize) -> usize {
        self.target + self.capture_boost(pause, pull)
    }

    /// One look at the pre-buffer: raised to the `wanted` boost while a capture waits for it (never
    /// lowered then), then taken back a step every `PREBUFFER_RETURN_EVERY`. It is apart from the
    /// margin: an underrun neither raises it nor holds its return.
    fn prebuffer(&mut self, wanted: Option<usize>, now: Instant) {
        if let Some(boost) = wanted {
            self.boost = self.boost.max(boost).min(self.max - self.target);
            self.last_boost_step = now;
        } else if self.boost > 0 && now.duration_since(self.last_boost_step) >= PREBUFFER_RETURN_EVERY {
            self.boost = self.boost.saturating_sub(PREBUFFER_RETURN_STEP);
            self.last_boost_step = now;
        }
    }

    /// The host changed its setting. A higher setting lifts the fill to it at once; a lower one
    /// drops what underruns had added too, since the host asked for less latency.
    fn set_base(&mut self, base: usize) {
        let base = base.min(self.max);
        if base != self.base {
            self.target = if base > self.base { self.target.max(base) } else { base };
            self.base = base;
            self.chronic &= self.target > self.base;
        }
    }

    /// One look at the audio side. `lacked` is how many frames it was short since the last look;
    /// `held` whether the ring holds the target now. An underrun grows the fill by what was
    /// missing, rounded up to a step, at most once per `FILL_GROW_INTERVAL` (what is missing in
    /// between is added up) and only once the ring has held the grown target (see `filled`); a
    /// quiet spell shrinks it: quickly after an isolated underrun, slowly while they keep coming.
    ///
    /// `counts` is false for underruns that are not for want of margin: before the audio side has
    /// started, and while the JIT is compiling (the first notes after a start, or a sound that
    /// runs new code, stall the machine for a moment whatever the fill). Those neither grow the
    /// fill nor count as an episode; they only hold off the shrinking.
    fn step(&mut self, lacked: usize, counts: bool, held: bool, now: Instant) {
        self.filled |= held;
        if counts && self.filled && self.paused == Pause::No {
            self.shortfall += lacked;
        }
        self.paused = match (self.paused, held) {
            (Pause::No, _) | (Pause::Held, true) => Pause::No,
            (_, true) => Pause::Held,
            (_, false) => Pause::Short,
        };
        if lacked > 0 {
            self.quiet_since = now;
        }
        if self.shortfall > 0 {
            if now.duration_since(self.last_grow) >= FILL_GROW_INTERVAL {
                self.note_episode(now);
                let by = (self.shortfall.div_ceil(FILL_GROW_STEP).max(1) * FILL_GROW_STEP).min(FILL_GROW_MAX);
                self.target = (self.target + by).min(self.max);
                self.shortfall = 0;
                self.filled = false;
                self.last_grow = now;
                self.quiet_since = now;
                // No margin (the ring is full at the base): nothing for chronic to keep.
                self.chronic &= self.target > self.base;
            }
            return;
        }
        if self.target <= self.base {
            return;
        }
        let (after, every) =
            if self.chronic { (FILL_DECAY_AFTER, FILL_DECAY_EVERY) } else { (FILL_RETURN_AFTER, FILL_RETURN_EVERY) };
        if now.duration_since(self.quiet_since) >= after && now.duration_since(self.last_shrink) >= every {
            self.last_shrink = now;
            self.target = self.target.saturating_sub(FILL_SHRINK_STEP).max(self.base);
            if self.chronic && self.target == self.base {
                self.chronic = false;
                self.left_chronic = Some(now);
            }
        }
    }

    /// An increase at `now`: the start of a new episode unless the last one grew a moment ago.
    /// Enough episodes close together make the underruns chronic, and so does one soon after a
    /// chronic margin came back.
    fn note_episode(&mut self, now: Instant) {
        if self.episodes[0].is_some() && now.duration_since(self.last_grow) < FILL_RETURN_AFTER {
            return;
        }
        self.episodes.rotate_right(1);
        self.episodes[0] = Some(now);
        let close = self.episodes[CHRONIC_EPISODES - 1].is_some_and(|first| now.duration_since(first) < CHRONIC_WINDOW);
        let relapse = self.left_chronic.is_some_and(|left| now.duration_since(left) < CHRONIC_RELAPSE);
        if close || relapse {
            self.chronic = true;
        }
    }
}

/// Whether the JIT is warming up: within `WARM_UP` of the start, it has blocks queued for its
/// compile threads and has installed one lately. Underruns then are the machine running
/// interpreted code, not a lack of margin. A compile thread that stopped (blocks queued, none
/// installed for `COMPILE_STALL`) does not count, and nothing counts after `WARM_UP`, so neither a
/// stuck thread nor a JIT that keeps compiling can keep underruns from growing the fill.
struct CompileWatch {
    pending: usize,
    progress: Instant,
    start: Instant,
}

/// See `CompileWatch`.
const COMPILE_STALL: Duration = Duration::from_secs(2);
/// See `CompileWatch`. The warm-up after a start, measured: its underruns end within about 2 s of
/// the audio side opening.
const WARM_UP: Duration = Duration::from_secs(10);

impl CompileWatch {
    /// A watch from `now`; [`CompileWatch::restart`] moves the start to the audio side opening.
    fn new(now: Instant) -> Self {
        Self { pending: 0, progress: now, start: now }
    }

    /// The warm-up counts from `now` (the audio side has just opened).
    fn restart(&mut self, now: Instant) {
        self.start = now;
        self.progress = now;
    }

    /// The JIT's queue holds `pending` blocks at `now`.
    fn warming(&mut self, pending: usize, now: Instant) -> bool {
        if pending == 0 || pending < self.pending {
            self.progress = now;
        }
        self.pending = pending;
        pending > 0 && now.duration_since(self.progress) < COMPILE_STALL && now.duration_since(self.start) < WARM_UP
    }
}

/// Live synth state & LCD publisher owned by the worker thread.
///
/// Reads bit-packed synth parameters directly from `m.board.xt_ram` (~50 µs, zero firmware GUI
/// hooks, zero JIT stop PCs) and only renders the `320×240` VRAM framebuffer when the LCD skin is
/// active or a non-V-Synth OS (such as VC-1 or VC-2) is running.
struct SynthSync {
    last_state: Option<SynthState>,
    generation: u64,
    was_hd: bool,
}

impl SynthSync {
    fn init(m: &Machine, shared: &Shared, fb: &Framebuffer) -> Self {
        Self::refresh_catalog(m, shared);
        // Seed initial 320×240 VRAM frame so switching to LCD skin (or VC cards) shows immediately.
        if let Ok(mut buf) = shared.framebuffer.lock() {
            buf.resize(fb.pixels(), 0);
            m.board.video.render(&mut buf, fb.width, fb.height, fb.base, fb.stride);
        }
        let mut sync = Self {
            last_state: None,
            generation: 0,
            was_hd: shared.hd_enabled.load(Ordering::Relaxed),
        };
        sync.publish_synth(m, shared);
        sync
    }

    /// Read the static patch and waveform catalog from the machine and publish it. Run at start, and
    /// again after a `.syx` load on the V-Synth, since the load can change the patches it lists.
    fn refresh_catalog(m: &Machine, shared: &Shared) {
        let catalog = Arc::new(synth_state::read_catalog(m));
        if let Ok(mut cat) = shared.synth_catalog.lock() {
            *cat = Some(catalog);
        }
    }

    fn publish_synth(&mut self, m: &Machine, shared: &Shared) -> bool {
        match SynthState::read_from_machine(m) {
            Some(mut current) => {
                let changed = self.last_state.as_ref().is_none_or(|prev| !prev.same_params(&current));
                if changed {
                    self.generation = self.generation.wrapping_add(1).max(1);
                    current.generation = self.generation;
                    if let Ok(mut slot) = shared.synth_state.lock() {
                        *slot = Some(current.clone());
                    }
                    self.last_state = Some(current);
                }
                true
            }
            None => {
                if self.last_state.take().is_some()
                    && let Ok(mut slot) = shared.synth_state.lock()
                {
                    *slot = None;
                }
                false
            }
        }
    }
}

/// How often the worker saves the learned warm list while playing, when the JIT has compiled anything
/// since the last save; once more when the engine stops.
const LEARN_EVERY: Duration = Duration::from_mins(1);

/// Saves the live JIT's entry points for the next start's warm-up (`warm::save_learned`).
struct Learner {
    path: PathBuf,
    last: Instant,
    compiled: u64, // jit.stats.compiled at the last save
    writer: Option<std::thread::JoinHandle<()>>,
}

impl Learner {
    fn new(path: PathBuf, m: &Machine) -> Self {
        let compiled = m.jit.as_ref().map_or(0, |jit| jit.stats.compiled);
        Self { path, last: Instant::now(), compiled, writer: None }
    }

    /// Start a save in the background if it is due and the JIT has compiled since the last one.
    fn step(&mut self, m: &Machine) {
        if self.last.elapsed() < LEARN_EVERY {
            return;
        }
        self.last = Instant::now();
        if self.writer.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let Some(jit) = m.jit.as_ref() else {
            return;
        };
        if jit.stats.compiled == self.compiled {
            return;
        }
        let keys = jit.block_keys();
        self.compiled = jit.stats.compiled;
        let path = self.path.clone();
        // A failed save only means the next start compiles those blocks live.
        let spawned = std::thread::Builder::new().name("vxt-learn".into()).spawn(move || {
            let _ = crate::warm::save_learned(&path, keys);
        });
        if let Ok(handle) = spawned {
            self.writer = Some(handle);
        }
    }

    /// Wait for a running save, then save again if the JIT has compiled since the last one.
    fn finish(mut self, m: &Machine) {
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
        let Some(jit) = m.jit.as_ref() else {
            return;
        };
        if jit.stats.compiled != self.compiled {
            let _ = crate::warm::save_learned(&self.path, jit.block_keys());
        }
    }
}

impl Drop for Learner {
    /// A worker that unwinds past `finish` still waits for a save in progress.
    fn drop(&mut self) {
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
    }
}

/// Keep the ring filled until stopped. Produces whole chunks until the ring reaches the target
/// fill, then sleeps briefly; the audio side drains it at the sample rate. A run of production
/// lasts at most `SERVE_EVERY`: between runs the main loop takes the panel's and the host's
/// messages and moves the disk and the flows on, even while the ring stays short of its target.
#[allow(clippy::too_many_arguments, reason = "internal worker loop state")]
fn play(
    m: &mut Machine,
    mut origin: u64,
    config: &Config,
    shared: &Arc<Shared>,
    stop: &AtomicBool,
    queues: Queues<'_>,
    ring: Ring,
    synth_sync: &mut SynthSync,
    card: &mut CardSync,
    card_slot: &mut CardSlot,
    holds: &mut LoadHolds,
    mut learner: Option<Learner>,
    mut peek: Option<RestorePeek>,
    mut patch: Option<Patch>,
) {
    let Queues { frames, in_frames, midi, panel, state } = queues;
    // Looks given up, whose threads are joined when the worker exits (see `settle_peek`).
    let mut abandoned_looks = AbandonedLooks::default();
    #[cfg(feature = "profiling")]
    let mut abandoned_logged = 0usize;
    let opts = &config.options;
    let mut pending: VecDeque<Scheduled> = VecDeque::new();
    let mut last_fb: Option<Instant> = None;
    let mut last_dsp: Option<Instant> = None;
    let mut prerolled = false;
    // Set once the compile threads have been narrowed to `STEADY_COMPILE_THREADS`.
    let mut narrowed = false;
    // When the ring last became full without the worker having to make audio. `None` while the
    // worker is producing audio.
    let mut full_since: Option<Instant> = None;
    // The fill the worker keeps. It grows after each underrun (the host is then short of frames
    // and a longer margin absorbs the next slow chunk) and shrinks back when the audio is quiet.
    let mut fill = FillControl::new(ring.target, ring.max_target, Instant::now());
    let mut compiles = CompileWatch::new(Instant::now());
    // State requests waiting for a pre-buffer, and whether a capture paused the machine.
    let mut captures = state::Captures::default();
    // Watches the disks for card reads (see `disk_quiet`).
    let mut disk_gate = crate::disk::QuietGate::new(m);

    let mut seen_underruns = shared.underrun_frames.load(Ordering::Relaxed);
    // External input kept queued in the machine: one chunk's frames plus a margin. Host input beyond
    // that is the stale backlog (the host sends a frame for every host frame, but underrun gaps use
    // no engine frame), so it is dropped to keep the input latency from growing.
    let ext_keep = (opts.chunk_cycles * SAMPLE_RATE / CPU_HZ) as usize + EXT_INPUT_MARGIN_FRAMES;
    card.start(m);
    let mut os_watch = OsWatch::starting(crate::synth_state::is_vsynth_os_active(m), m.cycles);
    // The MIDI clock guard: the hang watch, the clock park and the clock source last queued.
    let mut guard = MidiGuard::default();
    // Disk operations: started once the OS leaves the NAND alone, worked on by a helper thread.
    let mut disk = DiskWorker::new();
    // Flows through the OS's Disk screens: one at a time, never while a disk operation runs.
    let mut flows = FlowRunner::new();
    flows.set_card_model(state.card);
    // `.p00` patches were written and their Program Change has not left the outbox yet.
    let mut patches_pending = false;
    let sleeper = crate::qos::IdleSleeper::new();
    while !stop.load(Ordering::Relaxed) {
        // A state saved on a DISK screen: back to PATCH PLAY first, under the load mute.
        if let Some(restored) = settle_peek(&mut peek, Instant::now(), &mut abandoned_looks.0) {
            #[cfg(feature = "profiling")]
            if abandoned_looks.0.len() > abandoned_logged {
                abandoned_logged = abandoned_looks.0.len();
                if let Some((after, _)) = abandoned_looks.0.last() {
                    guard_line(shared, format!("peek gave up after_ms={}", after.as_millis()));
                }
            }
            if restored != Restored::Elsewhere {
                flows.submit_leave_restored(restored);
                holds.begin(Load::Flow);
                shared.flow_busy.store(true, Ordering::Relaxed);
            }
        }
        let clock_external = shared.clock_external.load(Ordering::Relaxed);
        let os_active = crate::synth_state::is_vsynth_os_active(m);
        guard.os_edge(m, card, &flows, shared, clock_external, &os_watch.step(os_active, m.cycles));
        guard.settle(m, card, &flows, shared, clock_external, os_active);
        // The MIDI clock hang watch, judged only while the OS is settled and no flow, load or card work
        // runs (the busy conditions of `note_loads`, plus the setup sent and no restore peek).
        let gate = os_active
            && os_watch.is_assigned()
            && !flows.is_busy()
            && peek.is_none()
            && !patches_pending
            && !card.file_loading
            && shared.file_pending_in.load(Ordering::Acquire) == 0
            && !card_slot.is_busy()
            && shared.card_pending_in.load(Ordering::Acquire) == 0;
        guard.watch(m, card, shared, clock_external, gate);
        let hd_on = shared.hd_enabled.load(Ordering::Relaxed);
        if hd_on != synth_sync.was_hd {
            synth_sync.was_hd = hd_on;
            last_fb = None;
        }
        feed_ext_audio(m, in_frames, ext_keep);
        take_midi(midi, &mut pending, origin, card, shared);
        let mut card_commands = 0u64;
        while let Ok(input) = panel.try_recv() {
            shared.panel_in.fetch_sub(1, Ordering::AcqRel);
            let input = match input {
                PanelInput::PcCard(command) => {
                    holds.begin(Load::Card);
                    card_slot.submit(command);
                    card_commands += 1;
                    continue;
                }
                PanelInput::LoadPatches(patches) => {
                    holds.begin(Load::Patches);
                    load_patches(m, card, shared, &patches);
                    patches_pending = true;
                    continue;
                }
                PanelInput::Disk { target, request } => {
                    disk.submit(target, request);
                    continue;
                }
                PanelInput::Flow { target, request } => {
                    holds.begin(Load::Flow);
                    match target {
                        Some(target) => flows.submit(target, request),
                        None => flows.submit_current(request),
                    }
                    continue;
                }
                // A running flow owns the panel: the user's touches, switches and dial wait out.
                other if flows.intercept(&other) => continue,
                other => other,
            };
            let is_midi = matches!(input, PanelInput::MidiRaw(_));
            let is_file = matches!(input, PanelInput::SysexFile(_) | PanelInput::CancelSysexFile);
            if matches!(input, PanelInput::SysexFile(_)) {
                holds.begin(Load::SysexFile);
            }
            let file_count = match &input {
                PanelInput::SysexFile(messages) => messages.len() as u64,
                _ => 0,
            };
            apply_panel(m, input, card);
            if is_midi {
                card.publish_queued(shared);
                shared.pending_in.fetch_sub(1, Ordering::Release);
            }
            if is_file {
                card.publish_queued(shared);
                shared.file_pending_in.fetch_sub(file_count, Ordering::Release);
            }
        }
        // A flow and a disk operation never overlap: each waits for the other to finish.
        let flow_running = flows.is_running();
        if !flow_running && let Some(done) = disk.poll(m) {
            if let Some(slot) = done.select {
                // Queued like any host message, so it goes out after SysEx already waiting.
                card.midi_raw(m, synth_state::midi_select_patch(slot));
            }
            // Success or failure: a failed operation can leave samples in RAM.
            SynthSync::refresh_catalog(m, shared);
            if let Ok(mut results) = shared.disk_results.lock() {
                results.push_back(done.result);
            }
        }
        guard.park(m, card, shared, &flows);
        // A card flow pushes straight into MIDI IN, so the card's own queue and idle refresh wait
        // until it has ended (the hold is also made on the pass it ends, before the pump).
        let card_flow = flows.is_card_flow();
        flows.note_disk_gate(disk_gate);
        if (flow_running || !disk.is_busy())
            && guard.may_start(m, card, &flows)
            && let Some(done) = flows.poll(m)
        {
            if let Some(slot) = done.select {
                card.midi_raw(m, synth_state::midi_select_patch(slot));
            }
            // A card flow wrote to the card past the readback: its temporary area is read again
            // whatever the result, and its names too once it wrote table entries.
            if done.card_flow {
                card.card_flow_ended(m.cycles, done.card_written);
            }
            // Success or failure: a failed flow can leave samples in RAM.
            SynthSync::refresh_catalog(m, shared);
            if !done.internal
                && let Ok(mut results) = shared.flow_results.lock()
            {
                results.push_back(done.result);
            }
            shared.flow_busy.store(flows.is_busy(), Ordering::Relaxed);
        }
        if card_flow || flows.is_card_flow() {
            card.hold_for_flow(m.cycles);
        }
        card_slot.poll(m);
        card_slot.publish(&shared.card_status, &shared.card_results);
        if card_commands > 0 {
            shared.card_pending_in.fetch_sub(card_commands, Ordering::AcqRel);
        }
        if card.catalog_at.is_some_and(|at| m.cycles >= at) {
            card.catalog_at = None;
            SynthSync::refresh_catalog(m, shared);
        }
        card.pump(m, shared);
        // A capture waits until the ring holds what its pause needs, and gives way at `floor`.
        let pull = shared.host_pull.load(Ordering::Relaxed);
        let mut look = CaptureLook::new(m.cycles, captures.expected_pause(), fill.target, fill.margin());
        let quiet = disk_quiet(&mut disk_gate, m);
        state::serve(
            m,
            &state,
            card_slot,
            flow_or_peek_busy(flows.is_busy(), peek.as_ref()),
            shared.midi_hung.load(Ordering::Acquire),
            quiet,
            &mut captures,
            &mut |pause, boost| capture_ahead(&fill, ring.capacity - frames.slots(), pause, pull_for(shared, boost), boost),
            &mut |start, boost| look.give_way(start, boost, midi, &pending, shared, ring.capacity - frames.slots()),
        );
        // The patches' Program Change has gone out once the outbox is empty.
        patches_pending &= !card.outbox.is_empty();
        note_loads(holds, m.cycles, shared, ring.capacity - frames.slots(), [
            (Load::Flow, flows.is_busy()),
            (Load::Patches, patches_pending),
            (Load::SysexFile, card.file_loading || shared.file_pending_in.load(Ordering::Acquire) > 0),
            (Load::Card, card_slot.is_busy() || shared.card_pending_in.load(Ordering::Acquire) > 0),
        ]);
        fill.set_base(shared.fill_setting.load(Ordering::Relaxed));
        let underruns = shared.underrun_frames.load(Ordering::Relaxed);
        let lacked = usize::try_from(underruns.saturating_sub(seen_underruns)).unwrap_or(usize::MAX);
        seen_underruns = underruns;
        // While the JIT compiles, the machine runs interpreted and a stall is not for want of margin.
        let now = Instant::now();
        let warming = compiles.warming(m.jit.as_ref().map_or(0, |jit| jit.pending_count()), now);
        let held = ring.capacity - frames.slots() >= fill.target;
        if captures.take_paused() {
            fill.capture_paused();
        }
        fill.step(lacked, prerolled && !warming, held, now);
        // A note the audio side skipped the pre-buffer for (see `AudioPort::skip_boost`) takes the
        // pre-buffer away at once, and a capture still waiting for it gives way.
        // While the audio side holds the pre-buffer back (see `AudioPort::set_boost_held`), a capture
        // waiting for one is answered `Behind` now, and none is raised for it.
        let held = shared.boost_held.load(Ordering::Relaxed);
        if held {
            state::refuse_waiting(&state, &mut captures);
        }
        let skips = shared.boost_skips.load(Ordering::Acquire);
        let skipped = skips != shared.boost_skips_done.load(Ordering::Relaxed);
        if skipped {
            fill.drop_boost(now);
            state::yield_waiting(&state, &mut captures);
        }
        let wanted = capture_prebuffer(&fill, captures.is_waiting(), held, captures.expected_pause(), pull);
        #[cfg(feature = "profiling")]
        let boost_before = fill.boost;
        fill.prebuffer(wanted, now);
        #[cfg(feature = "profiling")]
        Shared::add(&shared.capture_boost_raised, fill.boost.saturating_sub(boost_before) as u64);
        shared.publish_fill(fill.goal(), fill.goal() - fill.target);
        if skipped {
            shared.boost_skips_done.store(skips, Ordering::Release);
        }
        let target = fill.goal();
        let goal = if prerolled { target } else { ring.preroll.max(target) };
        if ring.capacity - frames.slots() >= goal {
            if !prerolled {
                // The audio side starts only once the ring holds the target fill, so the first host
                // buffers are not silence while the JIT is still compiling.
                prerolled = true;
                compiles.restart(Instant::now());
                shared.ready.store(true, Ordering::Release);
                // After `ready`: the audio side unmutes onto the OS's first audio, never onto silence.
                holds.started();
            }
            let since = *full_since.get_or_insert_with(Instant::now);
            // A flow needs emulated time too: the OS draws and reads its disk only while it runs.
            if prerolled
                && since.elapsed() >= HOST_IDLE_AFTER
                && (card.wants_time(m.cycles) || flows.is_busy() || card_slot.wants_time())
            {
                // The host has stopped pulling audio, so the ring stays full and no audio is
                // queued. Card work (paced SysEx and its replies) still needs machine cycles, so run
                // one chunk here instead of sleeping. Its audio is discarded, and the MIDI origin is
                // moved past those cycles, since the host never hears them.
                let start = m.cycles;
                feed_ext_audio(m, in_frames, ext_keep);
                if let Some(patch) = &mut patch {
                    patch.rest(m);
                }
                run_chunk(m, start + opts.chunk_cycles, &mut pending, false);
                m.board.dsp.clear_capture();
                origin += m.cycles - start;
                card_slot.poll(m);
                card_slot.publish(&shared.card_status, &shared.card_results);
                let mut look = CaptureLook::new(m.cycles, captures.expected_pause(), fill.target, fill.margin());
                let quiet = disk_quiet(&mut disk_gate, m);
                state::serve(
                    m,
                    &state,
                    card_slot,
                    flow_or_peek_busy(flows.is_busy(), peek.as_ref()),
                    shared.midi_hung.load(Ordering::Acquire),
                    quiet,
                    &mut captures,
                    &mut |pause, boost| capture_ahead(&fill, ring.capacity - frames.slots(), pause, pull_for(shared, boost), boost),
                    &mut |start, boost| look.give_way(start, boost, midi, &pending, shared, ring.capacity - frames.slots()),
                );
                card.pump(m, shared);
                shared.cycles.store(m.cycles, Ordering::Relaxed);
                publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
                continue;
            }
            publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
            sleeper.sleep(IDLE_SLEEP);
            continue;
        }
        let burst = Instant::now();
        while keep_producing(ring.capacity - frames.slots(), goal, burst.elapsed()) && !stop.load(Ordering::Relaxed) {
            full_since = None;
            feed_ext_audio(m, in_frames, ext_keep);
            // Queued MIDI must be read before each chunk, or the chunk can run past its stamp.
            take_midi(midi, &mut pending, origin, card, shared);
            let end = m.cycles + opts.chunk_cycles;
            let busy = Instant::now();
            if let Some(patch) = &mut patch {
                let midi = pending.iter().take_while(|_| prerolled).map(|s| (s.cycle, s.msg.bytes));
                patch.before(m, end, origin, midi);
            }
            run_chunk(m, end, &mut pending, !prerolled);
            if !narrowed && prerolled && m.jit.as_ref().is_some_and(|jit| jit.pending_count() == 0) {
                narrowed = true;
                if let Some(jit) = m.jit.as_deref_mut() {
                    jit.set_compile_threads(STEADY_COMPILE_THREADS);
                }
            }
            if prerolled && let Some(l) = learner.as_mut() {
                l.step(m);
            }
            Shared::add(&shared.busy_nanos, busy.elapsed().as_nanos() as u64);
            card_slot.poll(m);
            card_slot.publish(&shared.card_status, &shared.card_results);
            let mut look = CaptureLook::new(m.cycles, captures.expected_pause(), fill.target, fill.margin());
            let quiet = disk_quiet(&mut disk_gate, m);
            state::serve(
                m,
                &state,
                card_slot,
                flow_or_peek_busy(flows.is_busy(), peek.as_ref()),
                shared.midi_hung.load(Ordering::Acquire),
                quiet,
                &mut captures,
                &mut |pause, boost| capture_ahead(&fill, ring.capacity - frames.slots(), pause, pull_for(shared, boost), boost),
                &mut |start, boost| look.give_way(start, boost, midi, &pending, shared, ring.capacity - frames.slots()),
            );
            card.pump(m, shared);
            let mut produced = 0u64;
            for [l, r] in m.board.dsp.drain_capture() {
                let frame = [to_f32(l), to_f32(r)];
                if let Some(patch) = &mut patch {
                    patch.play(frame);
                }
                if frames.push(frame).is_ok() {
                    produced += 1;
                } else {
                    Shared::add(&shared.dropped_frames, 1);
                }
            }
            Shared::add(&shared.produced_frames, produced);
            shared.cycles.store(m.cycles, Ordering::Relaxed);
            if let Some(j) = m.jit_stats() {
                shared.jit_block_steps.store(j.block_steps, Ordering::Relaxed);
                shared.jit_fallback_steps.store(j.fallback_steps, Ordering::Relaxed);
                shared.jit_compiled.store(j.compiled, Ordering::Relaxed);
                shared.jit_cached.store(j.cache_installs, Ordering::Relaxed);
                let pending = m.jit.as_deref().map_or(0, |jit| jit.pending_jobs().saturating_sub(jit.warm_installs_in_flight()) as u64);
                shared.jit_pending.store(pending, Ordering::Relaxed);
            }
            #[cfg(feature = "profiling")]
            {
                let counters = crate::engine::ProfileCounters {
                    steps: m.steps,
                    cycles: m.cycles,
                    skipped_cycles: m.skipped_cycles,
                    jit: m.jit_stats().unwrap_or_default(),
                    idle: m.idle.stats,
                    dispatch: m.dispatch_stats(),
                };
                match shared.profile.lock() {
                    Ok(mut g) => *g = counters,
                    Err(e) => *e.into_inner() = counters,
                }
            }
            shared.skipped_cycles.store(m.skipped_cycles, Ordering::Relaxed);
            publish_dsp(m, shared, &mut last_dsp);
            publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
        }
        publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
    }
    if let Some(l) = learner {
        l.finish(m);
    }
}

/// Whether a run of production goes on: the ring holds `queued` frames, short of `goal`, and the run
/// has lasted `run`, less than `SERVE_EVERY`.
fn keep_producing(queued: usize, goal: usize, run: Duration) -> bool {
    queued < goal && run < SERVE_EVERY
}

/// Move the host's external audio input into the machine, then trim the machine's backlog to `keep`
/// frames, dropping the oldest. Allocation-free: the machine's FIFO is preallocated.
fn feed_ext_audio(m: &mut Machine, in_frames: &mut rtrb::Consumer<[f32; 2]>, keep: usize) {
    while let Ok([l, r]) = in_frames.pop() {
        m.board.dsp.push_ext_audio([from_f32(l), from_f32(r)]);
    }
    m.board.dsp.trim_ext_audio(keep);
}

/// Apply one front-panel input or raw MIDI/SysEx message.
fn apply_panel(m: &mut Machine, input: PanelInput, card: &mut CardSync) {
    match input {
        PanelInput::Analog { ch, value } => {
            let report = m.board.panel.set_analog(ch, value);
            if !report.is_empty() {
                m.board.soc.serial_rx_push(2, &report);
            }
        }
        PanelInput::Touch { x, y, down } => m.set_touch(f64::from(x), f64::from(y), down),
        PanelInput::Switch { switch, down } => m.set_switch(switch, down),
        PanelInput::Tap { switch } => m.tap_switch(switch),
        PanelInput::Dial { steps } => m.turn_dial(steps),
        PanelInput::Knob { knob, value } => m.set_knob(knob, value),
        PanelInput::MidiRaw(bytes) => card.midi_raw(m, bytes),
        PanelInput::SysexFile(messages) => card.load_file(messages),
        PanelInput::CancelSysexFile => card.outbox.clear_file(),
        // Handled in the panel loop, before this is reached.
        PanelInput::LoadPatches(_) | PanelInput::Disk { .. } | PanelInput::Flow { .. } | PanelInput::PcCard(_) => {}
    }
}

/// Bring the load holds up to date at machine cycle `now` with whether each load is under way (see
/// [`crate::load_mute`]), with `in_ring` frames still queued for the audio side.
fn note_loads(holds: &mut LoadHolds, now: u64, shared: &Shared, in_ring: usize, loads: [(Load, bool); 4]) {
    let queued = shared.produced_frames.load(Ordering::Relaxed);
    for (load, busy) in loads {
        holds.note(load, busy, now, queued);
    }
    holds.played(queued.saturating_sub(in_ring as u64));
}

/// Write `.p00` patches into their user patch slots, select the lowest so the OS loads it, and refresh
/// the catalog names. Nothing is written unless the V-Synth OS keeps its patches where the plugin expects
/// them. The outcome goes to `shared.patch_load`.
fn load_patches(m: &mut Machine, card: &mut CardSync, shared: &Shared, patches: &[PatchFile]) {
    let result = if synth_state::user_slot_names(m).is_none() {
        if synth_state::is_vsynth_os_active(m) { PatchLoadResult::UnknownLayout } else { PatchLoadResult::NotVSynth }
    } else if let Some(lowest) = patches.iter().map(|p| p.slot).min() {
        let mut written = 0;
        for patch in patches {
            // The file's body layout is not the OS's: a slot written with it plays wrong.
            let Some(ram_body) = patch.ram_body() else { continue };
            written += usize::from(synth_state::write_user_slot(&mut m.board.xt_ram, usize::from(patch.slot), &ram_body));
        }
        // Queued like any host message, so it goes out after SysEx already waiting.
        card.midi_raw(m, synth_state::midi_select_patch(lowest));
        SynthSync::refresh_catalog(m, shared);
        PatchLoadResult::Loaded(written)
    } else {
        PatchLoadResult::Loaded(0)
    };
    if let Ok(mut slot) = shared.patch_load.lock() {
        *slot = Some(result);
    }
}

/// Card readback and paced `SysEx` output, owned by the worker. Host `SysEx` (parameter writes and dump
/// requests) goes out one message at a time through `outbox`, on every model. On a VC card the
/// firmware's MIDI OUT is parsed into `readback`, and the card is read again whenever the outbox has
/// been idle for [`CARD_REFRESH_CYCLES`]; on V-Synth 2.0 MIDI OUT is left alone.
struct CardSync {
    outbox: SysexOutbox,
    readback: Option<Readback>,
    /// The machine cycle of the next idle refresh of the card image.
    refresh_at: u64,
    /// The machine cycle until which the firmware is still expected to answer the last `SysEx` sent.
    reply_until: u64,
    /// The machine cycle until which missing stored patch names are still waited for.
    names_until: u64,
    /// `SysEx` a host Program Change must not drop: the controller CC assignments queued while the V-Synth OS is active.
    keep: Vec<Vec<u8>>,
    /// A loaded `.syx` file is being sent. Set by its `SysexFile`, cleared once no file message waits.
    file_loading: bool,
    /// The machine cycle at which the V-Synth catalog is read again after a file load.
    catalog_at: Option<u64>,
    /// The machine cycle the last clock-source `DT1` was pushed into the guest.
    clock_dt1_at: Option<u64>,
    /// The guest ring's write position when that `DT1` was pushed.
    clock_dt1_write: Option<u32>,
    /// The receiver is relinked with its flag clear: no clock-source `DT1` is sent until the unlink at recovery.
    clock_hold: bool,
}

struct Readback {
    model: Model,
    parser: SysexParser,
    image: CardImage,
    names: PatchNames,
    /// Card flows ended so far (see [`CardSync::card_flow_ended`]).
    flows_ended: u64,
    /// The temporary area as received since the last card flow ended, while some of it has not
    /// come back yet; once whole, `image` is marked settled (see [`CardImage::settle_flows`]).
    after_flow: Option<CardImage>,
}

impl CardSync {
    fn new(card: CardMode) -> Self {
        let readback = Model::from_card(card).map(|model| Readback {
            model,
            parser: SysexParser::default(),
            image: CardImage::new(model),
            names: PatchNames::new(model),
            flows_ended: 0,
            after_flow: None,
        });
        // The V-Synth has no readback to wait for, so its host SysEx is paced at twice cable speed.
        let outbox = if Model::from_card(card).is_none() { SysexOutbox::vsynth() } else { SysexOutbox::default() };
        Self {
            outbox,
            readback,
            refresh_at: 0,
            reply_until: 0,
            names_until: 0,
            keep: Vec::new(),
            file_loading: false,
            catalog_at: None,
            clock_dt1_at: None,
            clock_dt1_write: None,
            clock_hold: false,
        }
    }

    /// Queue the messages of a loaded `.syx` file behind what is already waiting, unmerged.
    fn load_file(&mut self, messages: Vec<Vec<u8>>) {
        self.file_loading = true;
        self.outbox.push_file(messages);
    }

    /// The file load has ended (its last message was sent, or it was cancelled). The card's stored
    /// names are read again, or on the V-Synth the catalog is, one second of machine time later.
    fn finish_file_load(&mut self, now: u64) {
        if !self.read_names_again(now) {
            self.catalog_at = Some(now + CPU_HZ);
        }
    }

    /// A card flow is sending to MIDI IN itself: nothing of the outbox goes out until the patch
    /// has settled after the flow's last message (which covers the gap after a `DT1`), and the idle
    /// refresh is pushed back. Called on every pass while the flow runs and on the pass it ends.
    fn hold_for_flow(&mut self, now: u64) {
        self.outbox.hold_until(now + PATCH_SETTLE_CYCLES);
        self.refresh_at = self.refresh_at.max(now + CARD_REFRESH_CYCLES);
    }

    /// Queue the requests for the card's stored patch names, to be waited for as at start. Returns
    /// `false` on the V-Synth, which has no readback.
    fn read_names_again(&mut self, now: u64) -> bool {
        let Some(model) = self.readback.as_ref().map(|rb| rb.model) else { return false };
        for req in card_sysex::name_requests(model) {
            self.outbox.push(req);
        }
        self.names_until = now + NAMES_CYCLES;
        true
    }

    /// A card flow ([`crate::flow::FlowRequest::RestoreCard`]) ended: it pushed its `DT1`s and its program change
    /// straight into MIDI IN, so the card image does not hold what it wrote. The temporary area is
    /// asked for again (the restore's program change did not go through
    /// [`CardSync::after_non_sysex`]), and the image is marked settled once all of it has come
    /// back, so a reader can tell an image from before the flow. When the flow wrote table entries
    /// (`wrote`), the stored names are read again too: the entries came with their own names.
    fn card_flow_ended(&mut self, now: u64, wrote: bool) {
        let Some(rb) = self.readback.as_mut() else { return };
        rb.flows_ended += 1;
        rb.after_flow = Some(CardImage::new(rb.model));
        let model = rb.model;
        self.request_dump(model);
        if wrote {
            self.read_names_again(now);
        }
    }

    /// Queue the controller CC assignments (see `controllers::setup_messages`) behind any `SysEx`
    /// already waiting. They are kept through a host Program Change, so a Program Change that arrives
    /// right after start cannot lose them.
    fn assign_controllers(&mut self, m: &mut Machine, messages: Vec<Vec<u8>>) {
        for msg in &messages {
            self.midi_raw(m, msg.clone());
        }
        self.keep = messages;
    }

    /// Hold the clock source from the trip, kept through every relink until a good unlink: queued non-file
    /// clock-source DT1s are dropped, and the ones the guest ring still holds are rewritten to the internal
    /// value (see `synth_state::hold_clock_dt1`).
    fn hold_clock(&mut self, m: &mut Machine) {
        self.clock_hold = true;
        self.outbox.clear_where(is_clock_source_message);
        synth_state::hold_clock_dt1(&mut m.board.xt_ram);
    }

    /// The host's clock source changed after the setup: queue the new setting. The setting still
    /// waiting in `keep` for the old value is replaced, so a Program Change cannot revive it.
    /// Nothing is queued while the clock is held (see `hold_clock`).
    fn set_clock_source(&mut self, m: &mut Machine, external: bool) {
        if self.clock_hold {
            return;
        }
        let msg = crate::controllers::clock_source_message(external);
        self.keep.retain(|k| k.get(..10) != msg.get(..10));
        self.keep.push(msg.clone());
        self.midi_raw(m, msg);
    }

    /// The V-Synth OS went away: its System RAM is lost, so the assignments are no longer
    /// protected from a Program Change and the plugin must stop sending controller CCs.
    fn clear_controllers(&mut self, shared: &Shared) {
        self.keep.clear();
        shared.controllers_assigned.store(false, Ordering::Release);
    }

    /// Whether the card needs machine time at `now`: `SysEx` is still queued, the last message's
    /// reply is still expected, or stored patch names requested at start are still missing (until
    /// [`NAMES_CYCLES`] after the start). Machine time only advances while the worker runs the
    /// machine, so while the host is not pulling audio this is what keeps the paced queue moving.
    /// Applies to every model, since host `SysEx` goes through the same outbox.
    fn wants_time(&self, now: u64) -> bool {
        let names_missing = now < self.names_until && self.readback.as_ref().is_some_and(|rb| !rb.names.is_complete());
        !self.outbox.is_empty() || now < self.reply_until || names_missing || self.catalog_at.is_some()
    }

    /// Called when the machine reaches the play screen (booted or from a snapshot): start with an
    /// empty MIDI OUT, ask the card for its temporary area, and ask once for its stored patch names.
    fn start(&mut self, m: &mut Machine) {
        if let Some(model) = self.readback.as_ref().map(|rb| rb.model) {
            m.board.soc.sci_out.clear();
            self.request_dump(model);
            for req in card_sysex::name_requests(model) {
                self.outbox.push(req);
            }
            self.refresh_at = m.cycles + CARD_REFRESH_CYCLES;
            self.names_until = m.cycles + NAMES_CYCLES;
        }
    }

    fn request_dump(&mut self, model: Model) {
        for req in card_sysex::dump_requests(model) {
            self.outbox.push(req);
        }
    }

    /// Parse the MIDI OUT bytes produced since the last call into the card image, publishing the
    /// image when a byte changed, then send the next `SysEx` if it is due.
    fn pump(&mut self, m: &mut Machine, shared: &Shared) {
        if let Some(rb) = self.readback.as_mut() {
            let bytes = std::mem::take(&mut m.board.soc.sci_out);
            let mut changed = false;
            let mut names_changed = false;
            for dt1 in rb.parser.push(&bytes) {
                changed |= rb.image.apply(&dt1);
                names_changed |= rb.names.apply(&dt1);
                if let Some(fresh) = rb.after_flow.as_mut() {
                    fresh.apply(&dt1);
                }
            }
            if rb.after_flow.as_ref().is_some_and(CardImage::is_complete) {
                rb.after_flow = None;
                rb.image.settle_flows(rb.flows_ended);
                changed = true;
            }
            if changed
                && let Ok(mut slot) = shared.card_image.lock()
            {
                *slot = Some(rb.image.clone());
            }
            if names_changed
                && let Ok(mut slot) = shared.card_names.lock()
            {
                *slot = Some(rb.names.clone());
            }
        }
        if let Some(model) = self.readback.as_ref().map(|rb| rb.model) {
            if !self.outbox.is_empty() {
                self.refresh_at = m.cycles + CARD_REFRESH_CYCLES;
            } else if m.cycles >= self.refresh_at {
                self.request_dump(model);
                self.refresh_at = m.cycles + CARD_REFRESH_CYCLES;
            }
        }
        if self.clock_hold {
            self.outbox.clear_where(is_clock_source_message);
        }
        // A held head waits in its place for the release, and everything behind it with it.
        let held = self.clock_hold && self.outbox.head_is(is_held_clock_message);
        let due = if held {
            None
        } else {
            self.outbox.due(m.cycles)
        };
        if let Some(msg) = due {
            self.reply_until = m.cycles + self.outbox.message_cycles(msg.len()) + REPLY_CYCLES;
            if is_clock_source_message(&msg) {
                self.clock_dt1_at = Some(m.cycles);
                self.clock_dt1_write = synth_state::midi_ring(&m.board.xt_ram).map(|ring| ring.write);
                // The relay goes back to the head first, so the receiver's removal cannot strand a
                // broadcast (see `synth_state::keep_midi_relay_first`).
                #[cfg(feature = "profiling")]
                if synth_state::keep_midi_relay_first(&mut m.board.xt_ram) {
                    guard_line(shared, "rotate at=pump".into());
                }
                #[cfg(not(feature = "profiling"))]
                synth_state::keep_midi_relay_first(&mut m.board.xt_ram);
            }
            m.board.soc.serial_rx_push(1, &msg);
            if msg[0] != 0xF0 {
                self.after_non_sysex(m, &msg);
            }
        }
        if self.file_loading && self.outbox.file_len() == 0 {
            self.file_loading = false;
            self.finish_file_load(m.cycles);
        }
        if !shared.controllers_assigned.load(Ordering::Relaxed) && assignments_sent(&self.outbox, &self.keep) {
            shared.controllers_assigned.store(true, Ordering::Release);
        }
        self.publish_queued(shared);
    }

    /// Publish the outbox lengths for [`EngineHandle::sysex_queued`] and [`EngineHandle::sysex_file_remaining`].
    fn publish_queued(&self, shared: &Shared) {
        shared.sysex_queued.store(self.outbox.len() as u64, Ordering::Release);
        shared.file_queued.store(self.outbox.file_len() as u64, Ordering::Release);
    }

    /// A host Program Change was taken off the MIDI queue. On the V-Synth (the only card with no
    /// readback) the `SysEx` still waiting belongs to the patch being replaced, so it is dropped, except
    /// the controller assignments in `keep`, and the new queue length is published. The VC cards keep
    /// their queue.
    fn drop_pending_sysex(&mut self, shared: &Shared) {
        if self.readback.is_none() {
            self.outbox.clear_sysex_except(&self.keep);
            self.publish_queued(shared);
        }
    }

    /// A `MidiRaw` input. `SysEx` is queued and paced. Other bytes reach MIDI IN at once when no `SysEx`
    /// is waiting; otherwise they queue behind it, so a Program Change cannot overtake a parameter write
    /// sent before it. A Program Change on a card schedules a dump after the patch has had time to load.
    fn midi_raw(&mut self, m: &mut Machine, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if bytes[0] == 0xF0 {
            self.outbox.push(bytes);
            return;
        }
        if !self.outbox.is_empty() {
            self.outbox.push_non_sysex(bytes);
            return;
        }
        m.board.soc.serial_rx_push(1, &bytes);
        self.after_non_sysex(m, &bytes);
    }

    /// After a non-`SysEx` message reached MIDI IN: a Program Change on a card holds the next message
    /// for the patch to load, then asks for a dump.
    fn after_non_sysex(&mut self, m: &mut Machine, bytes: &[u8]) {
        let program_change = bytes.iter().any(|&b| (b & 0xF0) == 0xC0);
        if program_change && let Some(model) = self.readback.as_ref().map(|rb| rb.model) {
            self.outbox.hold_until(m.cycles + PATCH_SETTLE_CYCLES);
            self.request_dump(model);
        }
    }
}

/// Whether `msg` is a System DT1 (`02 00 00 xx`, `xx` up to the clock-source address `08`) whose data covers
/// that address, so it writes the clock source too.
fn reaches_clock_address(msg: &[u8]) -> bool {
    const HEADER: [u8; 6] = [0xF0, 0x41, 0x10, 0x00, 0x53, 0x12];
    // Header and address come first, the checksum and `F7` last: the data is what lies between.
    msg.len() > 12
        && msg[..6] == HEADER
        && msg[6..9] == [0x02, 0x00, 0x00]
        && msg[9] <= 0x08
        && usize::from(msg[9]) + (msg.len() - 12) > 0x08
}

/// A message the clock hold keeps at the outbox head: a clock-source DT1, file or not, or a DT1 that writes it
/// through a System bulk. The hold keeps it until the release.
fn is_held_clock_message(msg: &[u8]) -> bool {
    is_clock_source_message(msg) || reaches_clock_address(msg)
}

/// Whether `msg` is the clock-source `DT1` (`controllers::clock_source_message`), either value.
fn is_clock_source_message(msg: &[u8]) -> bool {
    let off = crate::controllers::clock_source_message(false);
    msg.len() == off.len() && msg.get(..10) == off.get(..10)
}

/// Whether the controller CC assignments in `keep` (non-empty only on the V-Synth) have all left
/// `outbox`. Once they have, a CC the host sends reaches the firmware after them.
fn assignments_sent(outbox: &SysexOutbox, keep: &[Vec<u8>]) -> bool {
    !keep.is_empty() && keep.iter().all(|k| !outbox.contains(k))
}

/// What the worker does about the controller setup after one look at the V-Synth OS.
#[derive(Debug, PartialEq, Eq)]
enum OsEdge {
    None,
    /// The OS has stayed active for the settle time: queue the controller setup.
    Assign,
    /// The OS went away after the setup was queued: forget the assignments.
    Clear,
}

/// Follows whether the V-Synth OS is running and decides when the controller setup is due.
#[derive(Default)]
struct OsWatch {
    /// The machine cycle from which the setup is due, while the OS stays active: the cycle it was
    /// first seen active plus the settle time.
    due_at: Option<u64>,
    /// The setup was queued for the current activity.
    assigned: bool,
}

impl OsWatch {
    /// Whether the controller setup was queued for the current activity.
    fn is_assigned(&self) -> bool {
        self.assigned
    }

    /// A watch for a machine that starts at cycle `now`. An OS already running then (a snapshot or a
    /// finished boot) has long finished starting up, so it counts as settled.
    fn starting(active: bool, now: u64) -> Self {
        Self { due_at: active.then_some(now), assigned: false }
    }

    fn step(&mut self, active: bool, now: u64) -> OsEdge {
        if !active {
            self.due_at = None;
            return if std::mem::take(&mut self.assigned) { OsEdge::Clear } else { OsEdge::None };
        }
        let due = *self.due_at.get_or_insert(now + CONTROLLER_SETTLE_CYCLES);
        if !self.assigned && now >= due {
            self.assigned = true;
            return OsEdge::Assign;
        }
        OsEdge::None
    }
}

/// Guest time the MIDI-in ring may hold unread entries without the read position moving before the MIDI
/// task counts as hung. A trip needs three things: the ring unmoved for this long, the gate open for this
/// long, and a clock-source DT1 in the ring that the read has not finished (see `synth_state::clock_dt1_state`).
/// The list must also have the hang's shape (`synth_state::midi_list_hang_shape`).
const MIDI_STALL_CYCLES: u64 = CPU_HZ * 3;
/// Guest time the MIDI-in ring may hold unread entries without the read position moving before
/// captures are refused (the hang is not yet judged, see `MIDI_STALL_CYCLES`).
const MIDI_REFUSE_CYCLES: u64 = CPU_HZ / 4;
/// Relinks made again after a rescue's first one, while the ring stays at the held read (see
/// `MidiHangWatch::relink_again`).
const MAX_RELINKS: u32 = 3;
/// The longest a `SysEx` being read (its body waiting for its F7) holds off the refusal: past it, a
/// ring wedged on a truncated `SysEx` is refused too.
const SYSEX_REFUSE_CYCLES: u64 = CPU_HZ;
/// Guest time a rescued MIDI backlog may wait for an idle input and no `SysEx` being read, before it is
/// left unread.
const DRAIN_WAIT: u64 = CPU_HZ * 2;
/// Guest time past `DRAIN_WAIT` a relink that does not fit the hang's list shape is retried, before the
/// rescue fails.
const RELINK_RETRY: u64 = CPU_HZ;

/// The longest the clock stays held after a refused unlink (see `MidiGuard::unlink_refused_at`).
const CLOCK_HOLD_LIMIT: u64 = 5 * CPU_HZ;

/// After a drained rescue: the controller setup kept for Program Changes is queued again behind any
/// waiting `SysEx`, and CC 123 (all notes off) goes out on every channel.
fn resume_after_drain(m: &mut Machine, card: &mut CardSync) {
    // The clock source is left out: the receiver is relinked with its flag clear, and the clock source
    // goes out only once the ring moves (see `MidiGuard::watch`).
    let keep: Vec<Vec<u8>> = card.keep.iter().filter(|k| !is_clock_source_message(k)).cloned().collect();
    card.assign_controllers(m, keep);
    all_notes_off(m, card);
}

/// CC 123 (all notes off) on every channel, queued behind any backlog.
fn all_notes_off(m: &mut Machine, card: &mut CardSync) {
    for ch in 0..16u8 {
        card.midi_raw(m, vec![0xB0 | ch, 123, 0]);
    }
}

/// Watches the OS's MIDI-in ring for the clock-source hang (see `MidiHangWatch::step`).
#[derive(Default)]
struct MidiHangWatch {
    /// The read position last seen, and the cycle it was first seen at.
    last_read: Option<(u32, u64)>,
    /// Tripped and not yet recovered.
    tripped: bool,
    /// The read position the hang was seen at: captures are refused until it moves away from here.
    held: Option<u32>,
    /// The cycle of the rescue, while its effect is awaited.
    rescued_at: Option<u64>,
    /// A rescue did not get the ring moving: stays hung, no further rescue.
    failed: bool,
    /// The cycle the gate last opened, while it stays open (see `step`).
    gate_open_since: Option<u64>,
    /// The cycle of a trip whose rescue waits for an idle input (see [`MidiHangWatch::rescue`]).
    pending_rescue: Option<u64>,
    /// The trip found the read on a clock-source DT1's entries: its rescue relinks the receiver and nothing else.
    relink_only: bool,
    /// Relinks made again after the first one, while the ring stays at the held read (see `relink_again`).
    relinks: u32,
    /// The cycle the last clock-source `DT1` was pushed into the guest, copied from the card each pass.
    clock_dt1_at: Option<u64>,
    /// The guest ring's write position when that `DT1` was pushed, copied from the card each pass.
    clock_dt1_write: Option<u32>,
    /// The cycle of the trip, for the recovery's log line (profiling builds only).
    #[cfg(feature = "profiling")]
    tripped_at: u64,
}

/// What a rescue attempt did (see [`MidiHangWatch::rescue`]).
#[derive(Debug, PartialEq, Eq)]
enum RescueStep {
    None,
    /// The backlog was dropped and the receiver relinked, in the same call.
    Drained,
    /// The receiver was relinked without a drain: the input stayed busy for `DRAIN_WAIT`.
    Relinked,
    /// The receiver could not be relinked in time: the hang stays refused.
    Failed,
}

/// What the watch saw at one check (see [`MidiHangWatch::step`]).
#[derive(Debug, PartialEq, Eq)]
enum HangStep {
    None,
    /// The MIDI task is hung: the caller refuses captures and rescues the listener list.
    Trip,
    /// The ring moved again after a trip.
    Recovered,
    /// The rescue did not get the ring moving.
    RescueFailed,
}

impl MidiHangWatch {
    /// Whether captures are refused: the MIDI task is held as hung, until its read position moves
    /// away from the one the hang was seen at.
    fn refusing(&self) -> bool {
        self.held.is_some()
    }

    /// The rescue of a trip, judged at each pass: when the MIDI input is idle and no `SysEx` is being
    /// read and the list still has the hang's shape, the backlog is dropped and the receiver relinked in the
    /// same call (never a drain without the relink). Otherwise the rescue
    /// waits (the hang stays refused) and at `DRAIN_WAIT` relinks without a drain, needing only the
    /// list's shape; a list that is no longer that shape is retried for `RELINK_RETRY`, then fails.
    fn rescue(&mut self, ram: &mut [u8], now: u64, input_idle: bool) -> RescueStep {
        let Some(since) = self.pending_rescue else {
            return self.relink_again(ram, now);
        };
        if self.relink_only {
            if synth_state::rescue_midi_list(ram) {
                return self.rescued(ram, now, RescueStep::Relinked);
            }
            return if now.saturating_sub(since) >= RELINK_RETRY { self.fail() } else { RescueStep::None };
        }
        if input_idle && synth_state::midi_hang_shape(ram) && synth_state::drain_midi_ring(ram) {
            return if synth_state::rescue_midi_hang(ram) {
                self.rescued(ram, now, RescueStep::Drained)
            } else {
                self.fail()
            };
        }
        let waited = now.saturating_sub(since);
        if waited < DRAIN_WAIT {
            return RescueStep::None;
        }
        if synth_state::rescue_midi_list(ram) {
            return self.rescued(ram, now, RescueStep::Relinked);
        }
        if waited >= DRAIN_WAIT + RELINK_RETRY {
            return self.fail();
        }
        RescueStep::None
    }

    /// A relink the MIDI task has undone (the list back in the hang's shape) while the ring is still at the held
    /// read: relinked again, up to `MAX_RELINKS` times. Past that the rescue waits to fail (see
    /// `HangStep::RescueFailed`).
    fn relink_again(&mut self, ram: &mut [u8], now: u64) -> RescueStep {
        let held_still = self.held.is_some_and(|held| {
            synth_state::midi_ring(ram).is_some_and(|ring| ring.read == held)
        });
        if self.tripped
            && self.rescued_at.is_some()
            && self.relinks < MAX_RELINKS
            && held_still
            && synth_state::midi_list_hang_shape(ram)
            && synth_state::rescue_midi_list(ram)
        {
            self.relinks += 1;
            return self.rescued(ram, now, RescueStep::Relinked);
        }
        RescueStep::None
    }

    /// The receiver is relinked: the rescue is noted, and a drained watch follows the drained read position.
    fn rescued(&mut self, ram: &[u8], now: u64, done: RescueStep) -> RescueStep {
        self.pending_rescue = None;
        self.rescued_at = Some(now);
        if done == RescueStep::Drained
            && let (Some(ring), Some(_)) = (synth_state::midi_ring(ram), self.held)
        {
            self.held = Some(ring.read);
        }
        done
    }

    /// The rescue did not get the receiver relinked: no further rescue, and captures stay refused.
    fn fail(&mut self) -> RescueStep {
        self.pending_rescue = None;
        self.failed = true;
        RescueStep::Failed
    }

    /// One check at guest cycle `now`. `gate` says the conditions of the watch's gate hold (no flow,
    /// no load, the setup sent): while it does not, the stall timer restarts when it opens again.
    fn step(&mut self, ram: &[u8], now: u64, gate: bool) -> HangStep {
        // The gate's open time: a trip needs the gate open for the whole stall, so a load that just
        // ended does not trip on the stall it waited through.
        if !gate {
            self.gate_open_since = None;
        } else if self.gate_open_since.is_none() {
            self.gate_open_since = Some(now);
        }
        let Some(ring) = synth_state::midi_ring(ram) else {
            self.last_read = None;
            return HangStep::None;
        };
        // A move away from the read position the hang was seen at: the MIDI task runs again. This is
        // judged whatever the gate says, so a recovery is seen during a flow too.
        if self.held.is_some_and(|held| held != ring.read) {
            let tripped = std::mem::take(&mut self.tripped);
            self.relinks = 0;
            self.held = None;
            self.rescued_at = None;
            self.pending_rescue = None;
            self.failed = false;
            self.last_read = Some((ring.read, now));
            return if tripped { HangStep::Recovered } else { HangStep::None };
        }
        if self.last_read.is_none_or(|(read, _)| read != ring.read) || ring.write == ring.read {
            self.last_read = Some((ring.read, now));
            return HangStep::None;
        }
        let since = self.last_read.map_or(now, |(_, at)| at);
        // The trip is judged first, with the gate open for the whole stall. It needs the ring unmoved for
        // the stall time, and a clock-source DT1 that the ring has not finished reading: one still unread
        // for the stall time, or one the read position is on. A DT1 the read has passed, or one not yet
        // written, is no hang. The list's shape alone decides (a SysEx byte left set by the hang does not
        // hold a trip back).
        let open_since = self.gate_open_since.unwrap_or(now);
        let dt1 = self.clock_dt1_write.and_then(|written| synth_state::clock_dt1_state(ram, written));
        let dt1_trips = match dt1 {
            Some(ClockDt1::Unread) => self.clock_dt1_at.is_some_and(|at| now.saturating_sub(at) >= MIDI_STALL_CYCLES),
            Some(ClockDt1::AtRead) => true,
            _ => false,
        };
        if gate
            && !self.tripped
            && now.saturating_sub(since) >= MIDI_STALL_CYCLES
            && now.saturating_sub(open_since) >= MIDI_STALL_CYCLES
            && dt1_trips
            && synth_state::midi_list_hang_shape(ram)
        {
            self.tripped = true;
            self.held = Some(ring.read);
            self.pending_rescue = Some(now);
            self.relink_only = dt1 == Some(ClockDt1::AtRead);
            self.relinks = 0;
            return HangStep::Trip;
        }
        // The refusal runs whatever the gate says: a SysEx being read waits for its F7 in the ring,
        // for a second at most.
        let refuse_after = if ring.sysex { SYSEX_REFUSE_CYCLES } else { MIDI_REFUSE_CYCLES };
        if !self.tripped && self.held.is_none() && now.saturating_sub(since) >= refuse_after {
            self.held = Some(ring.read);
            return HangStep::None;
        }
        if !gate {
            return HangStep::None;
        }
        if self.tripped && !self.failed && let Some(at) = self.rescued_at && now.saturating_sub(at) >= MIDI_STALL_CYCLES {
            self.failed = true;
            return HangStep::RescueFailed;
        }
        HangStep::None
    }
}

/// The clock source is parked at internal while a queued flow waits, so the OS never removes the clock
/// receiver from the MIDI-in list mid-broadcast (see `play`).
#[derive(Default)]
struct ClockPark {
    /// Parked: the internal clock is queued for a flow.
    parked: bool,
    /// The cycle the park began: the wait for the receiver to leave the port times out from it.
    since: u64,
}

/// Whether a flow is queued or running, as the clock park sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlowState {
    Idle,
    /// Queued, not started.
    Queued,
    Running,
}

/// What the worker sees at one pass, for the clock park.
#[derive(Clone, Copy)]
struct ParkLook {
    now: u64,
    flow: FlowState,
    /// The clock source sent to the OS is MIDI and the MIDI-in list is the relay first with the receiver
    /// behind it (`synth_state::midi_relay_head`): the layout is known and can be parked.
    may_park: bool,
    /// The clock receiver has left the MIDI-in port.
    rx_off: bool,
    /// No message waits in the card's outbox and the guest's MIDI-in ring holds no unread entry
    /// (read == write; a layout that is not known counts as empty).
    drained: bool,
}

/// The MIDI clock guard's state across passes, and its per-pass work (see `play`): the OS edge, the
/// settle before the inputs, the hang watch with its rescue, and the clock park around the flows.
#[derive(Default)]
struct MidiGuard {
    hang: MidiHangWatch,
    park: ClockPark,
    /// The clock source last queued for the V-Synth OS, once it has been.
    clock_sent: Option<bool>,
    /// A drain-less relink owes CC 123 on every channel, sent once the ring moves (see `HangStep::Recovered`).
    notes_off_at_recovery: bool,
    /// The guest cycle at which a refused unlink at recovery kept the clock held. While the list stays unsafe
    /// (see `clock_rx_unsafe_to_write`) the unlink is retried each pass, and the hold is released after
    /// `CLOCK_HOLD_LIMIT` at the latest, so the outbox head is never held longer.
    unlink_refused_at: Option<u64>,
}

impl MidiGuard {
    /// The OS's edge at this pass. Assigned: the controller setup and the clock source go out. Cleared:
    /// the OS is gone or restarting, so its controllers and any hang in its RAM go with it.
    fn os_edge(
        &mut self,
        m: &mut Machine,
        card: &mut CardSync,
        flows: &FlowRunner,
        shared: &Shared,
        clock_external: bool,
        edge: &OsEdge,
    ) {
        match edge {
            OsEdge::None => {}
            OsEdge::Assign => {
                let clock = burst_clock(clock_external, &self.park, flows.is_busy());
                let mut setup = crate::controllers::setup_messages();
                setup.push(crate::controllers::clock_source_message(clock));
                card.assign_controllers(m, setup);
                self.clock_sent = Some(clock);
            }
            OsEdge::Clear => {
                card.clear_controllers(shared);
                card.clock_hold = false;
                self.clock_sent = None;
                self.hang = MidiHangWatch::default();
                self.notes_off_at_recovery = false;
                self.unlink_refused_at = None;
            }
        }
    }

    /// Before the panel and card inputs: a clock parked for a flow that has ended is released, the host's
    /// clock source is sent again when the park allows it, and the relay goes back to the head while the
    /// OS runs and the guest's MIDI ring reads empty.
    fn settle(
        &mut self,
        m: &mut Machine,
        card: &mut CardSync,
        flows: &FlowRunner,
        shared: &Shared,
        clock_external: bool,
        os_active: bool,
    ) {
        #[cfg(not(feature = "profiling"))]
        let _ = shared;
        if self.park.unpark_if_idle(self.look(m, card, flows)) == ParkEdge::Unpark {
            #[cfg(feature = "profiling")]
            guard_line(shared, "unpark".into());
        }
        if !card.clock_hold
            && !self.park.keeps_clock_parked(flows.is_busy())
            && self.clock_sent.is_some_and(|sent| sent != clock_external)
        {
            card.set_clock_source(m, clock_external);
            self.clock_sent = Some(clock_external);
        }
        // A DISK screen may have moved the relay off the head: it goes back first, but only once the
        // guest's MIDI ring is read empty, so a broadcast still reading its entries is not cut short.
        if os_active && guest_ring_empty(&m.board.xt_ram) {
            #[cfg(feature = "profiling")]
            if synth_state::keep_midi_relay_first(&mut m.board.xt_ram) {
                guard_line(shared, "rotate at=loop".into());
            }
            #[cfg(not(feature = "profiling"))]
            synth_state::keep_midi_relay_first(&mut m.board.xt_ram);
        }
    }

    /// The hang watch's pass: the trip and the recovery, then the rescue, which relinks the receiver
    /// (with the drain, when the input is idle) and sends the clock source again.
    fn watch(&mut self, m: &mut Machine, card: &mut CardSync, shared: &Shared, clock_external: bool, gate: bool) {
        self.hang.clock_dt1_at = card.clock_dt1_at;
        self.hang.clock_dt1_write = card.clock_dt1_write;
        let hang_step = self.hang.step(&m.board.xt_ram, m.cycles, gate);
        shared.midi_hung.store(self.hang.refusing(), Ordering::Release);
        match hang_step {
            HangStep::Trip => {
                // A note-off owed by an earlier relink is not due on this trip's recovery.
                self.notes_off_at_recovery = false;
                // The clock is held from here, before the relink waits for the input (see `hold_clock`).
                card.hold_clock(m);
                self.unlink_refused_at = None;
                // Captures are refused from here on. The relay is the head once the list is relinked
                // behind it, so the receiver's removal by the clock DT1 below is safe.
                #[cfg(feature = "profiling")]
                {
                    self.hang.tripped_at = m.cycles;
                    let since = self.hang.last_read.map_or(m.cycles, |(_, at)| at);
                    let (read, write) = synth_state::midi_ring(&m.board.xt_ram).map_or((0, 0), |r| (r.read, r.write));
                    let stall_ms = (m.cycles - since) * 1000 / CPU_HZ;
                    guard_line(shared, format!("trip stall_ms={stall_ms} read={read:x} write={write:x}"));
                }
            }
            HangStep::Recovered => {
                if std::mem::take(&mut self.notes_off_at_recovery) {
                    all_notes_off(m, card);
                }
                // The relinked receiver is unlinked again, and only then the clock source goes out.
                if synth_state::unlink_relinked_receiver(&mut m.board.xt_ram) {
                    self.release_clock(m, card, clock_external);
                } else if synth_state::clock_rx_unsafe_to_write(&m.board.xt_ram) {
                    self.unlink_refused_at = Some(m.cycles);
                    #[cfg(feature = "profiling")]
                    guard_line(
                        shared,
                        String::from("recovered list not unlinked, clock held"),
                    );
                } else {
                    self.release_clock(m, card, clock_external);
                    #[cfg(feature = "profiling")]
                    guard_line(
                        shared,
                        String::from("recovered list not unlinked, clock released"),
                    );
                }
                #[cfg(feature = "profiling")]
                guard_line(shared, format!("recovered after_ms={}", (m.cycles - self.hang.tripped_at) * 1000 / CPU_HZ));
            }
            // A rescue that did not help leaves the machine hung: no capture, and no second rescue.
            HangStep::RescueFailed => {
                #[cfg(feature = "profiling")]
                {
                    let ring = synth_state::midi_ring(&m.board.xt_ram);
                    guard_line(
                        shared,
                        format!(
                            "rescue failed shape={} relay_head={} subscribed={:?} read={:x} write={:x}",
                            synth_state::midi_list_hang_shape(&m.board.xt_ram),
                            synth_state::midi_relay_head(&m.board.xt_ram),
                            synth_state::clock_rx_subscribed(&m.board.xt_ram),
                            ring.map_or(0, |r| r.read),
                            ring.map_or(0, |r| r.write),
                        ),
                    );
                }
            }
            HangStep::None => {}
        }
        // A refused unlink keeps the clock held while the list is unsafe: each pass retries the unlink, and the
        // hold is released once the list is safe or `CLOCK_HOLD_LIMIT` has passed.
        if let Some(since) = self.unlink_refused_at {
            let timed_out = m.cycles.saturating_sub(since) >= CLOCK_HOLD_LIMIT;
            let safe = synth_state::unlink_relinked_receiver(&mut m.board.xt_ram)
                || !synth_state::clock_rx_unsafe_to_write(&m.board.xt_ram);
            if safe || timed_out {
                self.release_clock(m, card, clock_external);
                #[cfg(feature = "profiling")]
                guard_line(
                    shared,
                    format!(
                        "refused unlink released after_ms={}",
                        (m.cycles - since) * 1000 / CPU_HZ
                    ),
                );
            }
        }
        if card.clock_hold {
            synth_state::hold_clock_dt1(&mut m.board.xt_ram);
        }
        match self.hang.rescue(&mut m.board.xt_ram, m.cycles, m.cycles >= card.reply_until) {
            RescueStep::Drained => {
                card.hold_clock(m);
                self.notes_off_at_recovery = false;
                resume_after_drain(m, card);
                #[cfg(feature = "profiling")]
                guard_line(shared, String::from("rescue drained and relinked"));
            }
            RescueStep::Relinked => {
                // The receiver is linked with its flag clear, so nothing is sent until the ring moves: the
                // clock source and, for a drain-less relink of an unread DT1, the notes-off burst (see
                // `HangStep::Recovered`).
                card.hold_clock(m);
                self.notes_off_at_recovery |= !self.hang.relink_only;
                #[cfg(feature = "profiling")]
                guard_line(shared, String::from("rescue relinked without a drain"));
            }
            RescueStep::Failed => {
                #[cfg(feature = "profiling")]
                guard_line(shared, String::from("rescue failed"));
            }
            RescueStep::None => {}
        }
    }

    /// Release the clock hold and send the host's clock source (behind any message the head still holds).
    fn release_clock(&mut self, m: &mut Machine, card: &mut CardSync, clock_external: bool) {
        self.unlink_refused_at = None;
        card.clock_hold = false;
        card.set_clock_source(m, clock_external);
        self.clock_sent = Some(clock_external);
    }

    /// After the panel inputs: a flow queued in this pass parks the clock, so the OS never removes the
    /// receiver mid-broadcast (see `ClockPark::edge`).
    fn park(&mut self, m: &mut Machine, card: &mut CardSync, shared: &Shared, flows: &FlowRunner) {
        #[cfg(not(feature = "profiling"))]
        let _ = shared;
        // While the clock is held no park is recorded. A flow queued in the meantime starts unparked.
        if card.clock_hold {
            return;
        }
        match self.park.edge(self.look(m, card, flows)) {
            ParkEdge::Park => {
                card.set_clock_source(m, false);
                self.clock_sent = Some(false);
                #[cfg(feature = "profiling")]
                guard_line(shared, "park".into());
            }
            ParkEdge::Unpark => {
                #[cfg(feature = "profiling")]
                guard_line(shared, "unpark".into());
            }
            ParkEdge::None => {}
        }
    }

    /// Whether a flow may start at this pass (see `ClockPark::flow_may_start`).
    fn may_start(&self, m: &Machine, card: &CardSync, flows: &FlowRunner) -> bool {
        self.park.flow_may_start(self.look(m, card, flows))
    }

    /// The park's look at this pass.
    fn look(&self, m: &Machine, card: &CardSync, flows: &FlowRunner) -> ParkLook {
        park_look(m, card, flows, self.clock_sent)
    }
}

/// Whether the guest's MIDI-in ring holds no unread entry (read == write). A layout that is not known
/// counts as empty.
///
/// This is the loop model the relay rotation relies on: a MIDI broadcast remembers the node it started
/// from, so moving the relay back to the head only changes where the next broadcast starts. The gate only
/// keeps that move from happening while a broadcast is still reading the ring.
fn guest_ring_empty(ram: &[u8]) -> bool {
    synth_state::midi_ring(ram).is_none_or(|ring| ring.read == ring.write)
}

/// The clock source a setup burst sends: the host's, unless a flow has the clock parked, then internal
/// until the park ends (the resync then sends the host's).
fn burst_clock(external: bool, park: &ClockPark, flow_busy: bool) -> bool {
    external && !park.keeps_clock_parked(flow_busy)
}

/// The clock park's look at the machine now.
fn park_look(m: &Machine, card: &CardSync, flows: &FlowRunner, clock_sent: Option<bool>) -> ParkLook {
    let flow = match (flows.is_running(), flows.is_busy()) {
        (true, _) => FlowState::Running,
        (false, true) => FlowState::Queued,
        (false, false) => FlowState::Idle,
    };
    ParkLook {
        now: m.cycles,
        flow,
        may_park: clock_sent == Some(true) && synth_state::midi_relay_head(&m.board.xt_ram),
        rx_off: synth_state::clock_rx_subscribed(&m.board.xt_ram) == Some(false),
        drained: card.outbox.is_empty()
            && guest_ring_empty(&m.board.xt_ram),
    }
}

/// What the clock park does at one pass.
#[derive(Debug, PartialEq, Eq)]
enum ParkEdge {
    None,
    /// The internal clock is queued for a flow that waits.
    Park,
    /// The queue is empty again: the host's clock source may be sent.
    Unpark,
}

impl ClockPark {
    /// Park or unpark at this pass. Parks only a flow that waits (not started) on a MIDI clock with the
    /// relay first; an unknown layout is never parked.
    fn edge(&mut self, look: ParkLook) -> ParkEdge {
        if !self.parked && look.flow == FlowState::Queued && look.may_park {
            self.parked = true;
            self.since = look.now;
            return ParkEdge::Park;
        }
        if self.parked && look.flow == FlowState::Idle {
            self.parked = false;
            return ParkEdge::Unpark;
        }
        ParkEdge::None
    }

    /// Unpark at the top of a pass when no flow is queued or running any more, before the clock source
    /// is resynced, so a flow queued later in the pass parks again with a fresh timer (see `edge`).
    fn unpark_if_idle(&mut self, look: ParkLook) -> ParkEdge {
        if self.parked && look.flow == FlowState::Idle {
            self.parked = false;
            return ParkEdge::Unpark;
        }
        ParkEdge::None
    }

    /// Whether a flow may start at this pass: a parked flow waits for the receiver to leave the port, the
    /// outbox to drain and the guest's MIDI ring to be read empty, or for the park's timeout.
    fn flow_may_start(&self, look: ParkLook) -> bool {
        !self.parked
            || look.flow == FlowState::Running
            || (look.drained && look.rx_off)
            || look.now.saturating_sub(self.since) >= PARK_TIMEOUT_CYCLES
    }

    /// Whether the clock source is held at internal, so the host's clock is not resent, at this pass.
    fn keeps_clock_parked(&self, busy: bool) -> bool {
        self.parked && busy
    }
}

/// Keep a line about the MIDI clock guard for perf.log (profiling builds only), stamped with wall
/// time. Past `GUARD_LINES` the oldest is dropped (`StateRequester::take_guard_lines`).
#[cfg(feature = "profiling")]
fn guard_line(shared: &Shared, line: String) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    if let Ok(mut lines) = shared.guard_lines.lock() {
        if lines.len() == GUARD_LINES {
            lines.pop_front();
        }
        lines.push_back((stamp, line));
    }
}

/// Whether `msg` plays the synth, for a capture to give way to (see `state::serve`): anything but
/// clock ticks and Active Sensing. Those keep coming while nothing is played (a DAW's clock runs on
/// while its transport is stopped: a tick every 21 ms at 120 bpm), so counting them would stop
/// every capture before it finished.
fn is_music(msg: &TimedMidi) -> bool {
    !matches!(msg.bytes[0], 0xF8 | 0xFE)
}

/// Whether a message that plays the synth waits in `midi`. Looks without taking: the messages stay
/// queued.
fn music_waiting(midi: &mut rtrb::Consumer<TimedMidi>) -> bool {
    let Ok(queued) = midi.read_chunk(midi.slots()) else { return false };
    let (first, second) = queued.as_slices();
    first.iter().chain(second).any(is_music)
}

/// What the captures of one `state::serve` call look at to know whether to give way.
struct CaptureLook {
    /// The machine cycle the capture's pause would let the machine reach: a message taken into
    /// `pending` for a later cycle would not have played during the pause anyway.
    due_by: u64,
    /// The audio queued at this capture's first look: less later means the host is pulling.
    first: Option<usize>,
    /// The fill the worker keeps without a capture (its chronic growth included).
    target: usize,
    /// How far the fill grew above its base, which an unboosted capture keeps (see `capture_floor`).
    margin: usize,
}

impl CaptureLook {
    /// For captures at machine cycle `now`, expected to pause the machine for `pause`.
    fn new(now: u64, pause: Duration, target: usize, margin: usize) -> Self {
        let pause = u64::try_from(pause.as_nanos().saturating_mul(u128::from(CPU_HZ)) / 1_000_000_000).unwrap_or(u64::MAX);
        Self { due_by: now.saturating_add(pause), first: None, target, margin }
    }

    /// Whether the capture must give way now, with `queued` frames of audio queued (see
    /// [`give_way`]); `start` for a capture's first look.
    ///
    /// Boosted, the floor (`capture_floor`) is at least the fill target, so a block larger than any
    /// before, sent mid-capture, finds at least what it would have found without the capture: it plays
    /// if it would have played anyway. Unboosted, it is the pull plus the fill's margin. The host's pull in it is read at every look, so a pull above
    /// the target (a host's first blocks, before the fill follows them) ends the capture at the
    /// next look.
    ///
    /// Messages in `pending` count once the host is seen pulling audio (less is queued than at
    /// this capture's first look) and only those due within the pause: with the host stopped the
    /// machine would not have run them meanwhile, so one left there (a host that stopped right
    /// after a MIDI block) does not keep every capture, and the save at a deactivation, from being
    /// taken. The first pull comes within a host block of the start, so a note there gives way at
    /// most that late.
    fn give_way(
        &mut self,
        start: bool,
        boost: bool,
        midi: &mut rtrb::Consumer<TimedMidi>,
        pending: &VecDeque<Scheduled>,
        shared: &Shared,
        queued: usize,
    ) -> Option<state::GiveWay> {
        if start {
            self.first = None;
        }
        let pulled = queued < *self.first.get_or_insert(queued);
        let floor = capture_floor(pull_for(shared, boost), self.target, self.margin, boost);
        give_way(midi, pending, shared, queued, floor, pulled.then_some(self.due_by))
    }
}

/// What the worker queues beyond its target for a capture: the boost a request `waiting` needs for
/// its `pause` (see `FillControl::capture_boost`). None while none waits, and none for a capture
/// that cannot start however much is queued (see `capture_possible`).
fn capture_prebuffer(fill: &FillControl, waiting: bool, held: bool, pause: Duration, pull: usize) -> Option<usize> {
    (waiting && !held && capture_possible(fill, pause, pull, true)).then(|| fill.capture_boost(pause, pull))
}

/// The pull a capture keeps queued (see `capture_floor`): the host's for a boosted one; for an
/// unboosted one, at least the least fill the plugin keeps (`fill_floor`), so the margin the plugin
/// adds for a late engine thread is kept too. Zero while either is not known: an unboosted capture
/// is then refused (see `capture_possible`) until the plugin has pushed its floor.
fn pull_for(shared: &Shared, boost: bool) -> usize {
    let host = shared.host_pull.load(Ordering::Relaxed);
    let least = shared.fill_floor.load(Ordering::Relaxed);
    if boost {
        host
    } else if host == 0 || least == 0 {
        0
    } else {
        host.max(least)
    }
}

/// `pause` in engine frames, rounded up.
fn pause_frames(pause: Duration) -> usize {
    // `as` saturates a float too large for the type.
    (pause.as_secs_f64() * crate::ENGINE_RATE).ceil() as usize
}

/// The queue a capture needs before it may run (see `capture_ahead`): its boosted goal
/// (`FillControl::capture_goal`), or, unboosted, what covers one host callback's `pull` past the
/// floor (`capture_floor`) and the pause with its slack, with no pre-buffer raised for it.
fn capture_need(fill: &FillControl, pause: Duration, pull: usize, boost: bool) -> usize {
    if boost {
        fill.capture_goal(pause, pull)
    } else {
        capture_floor(pull, fill.target, fill.margin(), false)
            .saturating_add(pause_frames(pause))
            .saturating_add(CAPTURE_SLACK)
    }
}

/// Whether a capture expected to pause the machine for `pause` can start at all with the host
/// pulling up to `pull` frames a callback: not while `pull` is zero (its block size is not known),
/// and not while the capture's goal (`FillControl::capture_goal`, capped) has no room beyond its
/// floor (`capture_floor`) for a pause of at least `CAPTURE_SLACK`: such a capture would give way
/// at once. Such a capture (a host pull far above what the fill and `PREBUFFER` can queue) is
/// answered `Behind` after the wait, without pausing the machine and without queueing ahead for
/// it.
/// Unboosted (`boost` false), `pull` must be known, the fill not chronic, and the need (`capture_need`)
/// within `max`; no pre-buffer is raised for it.
fn capture_possible(fill: &FillControl, pause: Duration, pull: usize, boost: bool) -> bool {
    if boost {
        pull > 0 && fill.capture_goal(pause, pull) >= capture_floor(pull, fill.target, 0, true).saturating_add(CAPTURE_SLACK)
    } else {
        pull > 0 && !fill.chronic && capture_need(fill, pause, pull, false) <= fill.max
    }
}

/// Whether a capture expected to pause the machine for `pause` may start with `queued` frames
/// queued and the host pulling up to `pull` frames a callback: once it can at all
/// (`capture_possible`) and `queued` reaches its goal (see `FillControl::capture_goal`), or, unboosted,
/// its need (`capture_need`).
fn capture_ahead(fill: &FillControl, queued: usize, pause: Duration, pull: usize, boost: bool) -> bool {
    capture_possible(fill, pause, pull, boost) && queued >= capture_need(fill, pause, pull, boost)
}

/// The audio a capture never lets the queue fall below, with `CAPTURE_FLOOR` on top. Boosted: the
/// fill `target` (its growth after underruns included) or one host callback's `pull` if that is
/// more. A capture then never leaves the host less than it would have had without one: any block
/// that would have played without a capture plays with one, a larger block than any before included.
/// Unboosted: `pull` plus the margin the fill grew above its base (`margin`), which the capture keeps.
/// That guarantees one callback's pull and the margin, not the boosted headroom, and it is why an
/// unboosted capture runs only where the fill is not chronic (see `capture_possible`).
fn capture_floor(pull: usize, target: usize, margin: usize, boost: bool) -> usize {
    if boost { pull.max(target) } else { pull.saturating_add(margin) }.saturating_add(CAPTURE_FLOOR)
}

/// Whether a capture must give way now (see `state::serve`): the audio `queued` has fallen below
/// `floor` (see `capture_floor`; the capture ends there: boosted, the host never has less queued than it would
/// have had without the capture), or a message for the synth waits: from the host, queued,
/// or (with `due_by`) taken into `pending` for a cycle up to `due_by` but not yet played, or from
/// the panel.
fn give_way(
    midi: &mut rtrb::Consumer<TimedMidi>,
    pending: &VecDeque<Scheduled>,
    shared: &Shared,
    queued: usize,
    floor: usize,
    due_by: Option<u64>,
) -> Option<state::GiveWay> {
    let due = |by: u64| pending.iter().take_while(|s| s.cycle <= by).any(|s| is_music(&s.msg));
    if queued < floor {
        Some(state::GiveWay::Behind)
    } else if music_waiting(midi) || due_by.is_some_and(due) || shared.panel_in.load(Ordering::Acquire) > 0 {
        Some(state::GiveWay::Music)
    } else {
        None
    }
}

/// Move every queued MIDI message into `pending`, dropping sysex that a new program change would
/// otherwise have to wait behind.
fn take_midi(
    midi: &mut rtrb::Consumer<TimedMidi>,
    pending: &mut VecDeque<Scheduled>,
    origin: u64,
    card: &mut CardSync,
    shared: &Shared,
) {
    while let Ok(msg) = midi.pop() {
        if matches!(msg.bytes[0], 0xC0..=0xCF) {
            card.drop_pending_sysex(shared);
        }
        schedule(pending, origin, msg);
    }
}

/// Queue a message at its cycle, keeping the queue ordered.
fn schedule(pending: &mut VecDeque<Scheduled>, origin: u64, msg: TimedMidi) {
    let cycle = origin + msg.frame.saturating_mul(CPU_HZ) / SAMPLE_RATE;
    let at = pending.partition_point(|s| s.cycle <= cycle);
    pending.insert(at, Scheduled { cycle, msg });
}

/// Run to `end`, stopping at every queued MIDI cycle so the message lands on time. While `hold` is set
/// (before the audio side starts) queued MIDI waits, so a note sent during pre-roll is not applied
/// at the snapshot instant, where the firmware did not act on it.
fn run_chunk(m: &mut Machine, end: u64, pending: &mut VecDeque<Scheduled>, hold: bool) {
    while m.cycles < end {
        if !hold {
            apply_due(m, pending);
        }
        let stop_at = if hold { end } else { pending.front().map_or(end, |s| s.cycle.min(end)) };
        m.run_cycles(stop_at);
    }
    if !hold {
        apply_due(m, pending);
    }
}

/// Deliver every message whose cycle has been reached. A message that is already late goes in now.
fn apply_due(m: &mut Machine, pending: &mut VecDeque<Scheduled>) {
    while pending.front().is_some_and(|s| s.cycle <= m.cycles) {
        if let Some(s) = pending.pop_front() {
            m.board.soc.serial_rx_push(1, &s.msg.bytes[..usize::from(s.msg.len)]);
        }
    }
}

#[allow(clippy::cast_precision_loss, reason = "a 32-bit sample is converted to f32 with bounded error")]
fn to_f32(word: i32) -> f32 {
    (word as f32 / FULL_SCALE).clamp(-1.0, 1.0)
}

#[allow(clippy::cast_possible_truncation, reason = "clamped to [-1.0, 1.0] before scaling to 32-bit signed")]
pub(crate) fn from_f32(sample: f32) -> i32 {
    (sample.clamp(-1.0, 1.0) * 2_147_483_520.0) as i32
}

/// Publish the native DSP's counters and gate decision, at most every [`DSP_INTERVAL`] (the gate
/// report is a string copy).
fn publish_dsp(m: &Machine, shared: &Shared, last: &mut Option<Instant>) {
    let now = Instant::now();
    if last.is_some_and(|t| now.duration_since(t) < DSP_INTERVAL) {
        return;
    }
    *last = Some(now);
    let cost = m.board.dsp.cost();
    if let Some(n) = cost.native {
        shared.dsp_interpreted.store(n.interpreted, Ordering::Relaxed);
        shared.dsp_native.store(n.native, Ordering::Relaxed);
        shared.dsp_compiles.store(n.compiles, Ordering::Relaxed);
        shared.dsp_failed.store(n.failed, Ordering::Relaxed);
    }
    if let Some(gate) = cost.gate
        && let Ok(mut g) = shared.dsp_gate.lock()
        && *g != gate
    {
        *g = gate;
    }
}

fn publish_display(
    m: &Machine,
    shared: &Shared,
    fb: &Framebuffer,
    synth_sync: &mut SynthSync,
    last: &mut Option<Instant>,
) {
    if !shared.framebuffer_enabled.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now();
    if last.is_some_and(|t| now.duration_since(t) < FB_INTERVAL) {
        return;
    }
    *last = Some(now);
    let hd_on = shared.hd_enabled.load(Ordering::Relaxed);
    let has_synth = synth_sync.publish_synth(m, shared);
    // Only rasterize the 320×240 VRAM LCD when in LCD skin OR when no native synth state is active
    // (e.g., VC-1 D-50 or VC-2 Vocal Designer mode). In Native HD V-Synth mode, zero VRAM cost!
    if (!hd_on || !has_synth)
        && let Ok(mut buf) = shared.framebuffer.lock()
    {
        buf.resize(fb.pixels(), 0);
        m.board.video.render(&mut buf, fb.width, fb.height, fb.base, fb.stride);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::setup_messages;

    fn fill(base: usize, max: usize) -> (FillControl, Instant) {
        let t0 = Instant::now();
        (FillControl::new(base, max, t0), t0)
    }

    #[test]
    fn an_underrun_grows_the_fill_by_the_shortfall_rounded_up_to_a_step() {
        let (mut f, t0) = fill(2048, 22_050);
        let later = t0 + FILL_GROW_INTERVAL;
        f.step(37, true, true, later);
        assert_eq!(f.target, 2048 + 512, "a small shortfall still costs one step");
        let later = later + FILL_GROW_INTERVAL;
        f.step(513, true, true, later);
        assert_eq!(f.target, 2048 + 512 + 1024, "513 frames round up to two steps");
        f.step(1024, true, true, later + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 2048 + 512 + 1024 + 1024, "an exact multiple is not rounded further");
    }

    #[test]
    fn shortfalls_inside_the_interval_are_added_up_and_applied_once() {
        let (mut f, t0) = fill(2048, 22_050);
        f.step(400, true, true, t0 + FILL_GROW_INTERVAL);
        let after_first = f.target;
        let soon = t0 + FILL_GROW_INTERVAL + Duration::from_millis(10);
        f.step(300, true, true, soon);
        f.step(300, true, true, soon + Duration::from_millis(10));
        assert_eq!(f.target, after_first, "no second increase before the interval has passed");
        f.step(0, true, true, t0 + FILL_GROW_INTERVAL * 2);
        assert_eq!(f.target, after_first + 1024, "the 600 frames lacked in between make two steps");
    }

    #[test]
    fn growth_stops_at_the_ring_and_waits_for_the_preroll() {
        let (mut f, t0) = fill(2048, 3000);
        f.step(5000, false, true, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 2048, "underruns before the audio side starts do not count");
        f.step(5000, true, true, t0 + FILL_GROW_INTERVAL * 2);
        assert_eq!(f.target, 3000);
    }

    #[test]
    fn a_long_stall_grows_the_fill_by_a_capped_step() {
        let (mut f, t0) = fill(1024, 22_050);
        f.step(20_000, true, true, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 1024 + FILL_GROW_MAX, "a stall longer than any margin adds the cap only");
    }

    #[test]
    fn underruns_while_compiling_neither_grow_the_fill_nor_make_it_chronic() {
        let (mut f, t0) = fill(1024, 22_050);
        let mut now = t0 + Duration::from_secs(1);
        // The warm-up stall: frames missing for a second and a half while the JIT compiles.
        for _ in 0..30 {
            now += Duration::from_millis(50);
            f.step(2000, false, true, now);
        }
        assert_eq!(f.target, 1024, "no growth for a compile stall");
        // Two isolated glitches after it are still isolated, and each returns quickly.
        for _ in 0..2 {
            now += Duration::from_secs(5);
            f.step(300, true, true, now);
            assert!(f.target > 1024);
            let _ = quiet(&mut f, now, now + Duration::from_secs(4), Duration::from_millis(10));
            now += Duration::from_secs(4);
            assert_eq!(f.target, 1024);
        }
        assert!(!f.chronic);
        // A compile stall holds off the shrinking without adding to the margin (a glitch later
        // than the chronic window, so it is isolated too).
        now += CHRONIC_WINDOW;
        f.step(300, true, true, now);
        let grown = f.target;
        for _ in 0..60 {
            now += Duration::from_millis(50);
            f.step(100, false, true, now);
        }
        assert_eq!(f.target, grown, "held while compiling");
        let _ = quiet(&mut f, now, now + Duration::from_secs(4), Duration::from_millis(10));
        assert_eq!(f.target, 1024);
    }

    #[test]
    fn a_large_margin_returns_within_seconds_after_an_isolated_stall() {
        let (mut f, t0) = fill(1024, 22_050);
        let mut now = t0 + Duration::from_secs(10);
        for _ in 0..8 {
            f.step(5000, true, true, now);
            now += FILL_GROW_INTERVAL;
        }
        assert_eq!(f.target, 1024 + 8 * FILL_GROW_MAX);
        // The worker looks every half millisecond or so.
        let seen = quiet(&mut f, now, now + Duration::from_secs(10), Duration::from_millis(1));
        let back = seen.iter().find(|(_, t)| *t == 1024).map(|(d, _)| *d).expect("back at the setting");
        // 2 s of quiet, then 8,192 frames at 2,560 a second.
        assert!(back <= Duration::from_millis(5300), "back at the setting after {back:?}");
    }

    #[test]
    fn compiling_counts_as_warming_up_only_while_blocks_get_installed() {
        let t0 = Instant::now();
        let mut w = CompileWatch::new(t0);
        assert!(!w.warming(0, t0), "nothing queued");
        assert!(w.warming(40, t0 + Duration::from_millis(1)), "a burst of blocks queued");
        // Installs keep it warming for as long as they go on.
        for (i, pending) in (1..=39).rev().enumerate() {
            assert!(w.warming(pending, t0 + Duration::from_millis(100 * (i as u64 + 2))));
        }
        // A compile thread that stopped: blocks stay queued, none is installed.
        let stuck = t0 + Duration::from_secs(4);
        assert!(w.warming(1, stuck));
        assert!(!w.warming(1, stuck + COMPILE_STALL), "a stuck queue does not hold off growth");
        assert!(!w.warming(3, stuck + COMPILE_STALL + Duration::from_millis(1)), "more queued is not progress");
        assert!(w.warming(2, stuck + COMPILE_STALL + Duration::from_millis(2)), "an install is");
        // However long it keeps compiling, the warm-up ends `WARM_UP` after the audio side opened.
        let opened = t0 + Duration::from_secs(9);
        w.restart(opened);
        for k in 1..=60u64 {
            let at = opened + Duration::from_millis(250 * k);
            assert_eq!(w.warming(100 - usize::try_from(k).unwrap_or(0), at), at < opened + WARM_UP, "at {k}");
        }
    }

    #[test]
    fn a_glitch_soon_after_a_chronic_margin_came_back_is_chronic_again() {
        let (mut f, t0) = fill(1024, 22_050);
        let mut now = t0 + Duration::from_secs(10);
        for _ in 0..CHRONIC_EPISODES {
            f.step(100, true, true, now);
            now += Duration::from_secs(3);
        }
        assert!(f.chronic);
        // 1,536 frames at 256 per 15 s, after 15 s of quiet: 105 s.
        let _ = quiet(&mut f, now, now + Duration::from_mins(2), Duration::from_millis(100));
        now += Duration::from_mins(2);
        assert_eq!(f.target, 1024);
        assert!(!f.chronic, "back at the setting");
        f.step(100, true, true, now + Duration::from_secs(5));
        assert!(f.chronic, "one glitch soon after is chronic at once");
        let (mut g, u0) = fill(1024, 22_050);
        let mut later = u0 + Duration::from_secs(10);
        for _ in 0..CHRONIC_EPISODES {
            g.step(100, true, true, later);
            later += Duration::from_secs(3);
        }
        let _ = quiet(&mut g, later, later + Duration::from_mins(2), Duration::from_millis(100));
        assert_eq!(g.target, 1024);
        g.step(100, true, true, later + Duration::from_mins(2) + CHRONIC_RELAPSE);
        assert!(!g.chronic, "much later it is isolated again");
    }

    #[test]
    fn with_no_room_to_grow_nothing_is_chronic() {
        let (mut f, t0) = fill(3000, 3000);
        for k in 0..CHRONIC_EPISODES as u32 {
            f.step(100, true, true, t0 + Duration::from_secs(3 * (k as u64 + 1)));
        }
        assert_eq!(f.target, 3000);
        assert!(!f.chronic, "a ring already full at the setting keeps no margin");
    }

    /// Steps `f` every `tick` from `from` until `until`, with no underrun; the targets seen.
    /// A stall far longer than any margin (the host pulls faster than the machine runs for 20 s):
    /// the fill grows once, since the ring never reaches even that, and not once per interval up
    /// to the ring's size, which would put every note half a second late until it shrank back.
    #[test]
    fn a_long_starve_grows_the_fill_once() {
        let t0 = Instant::now();
        let mut f = FillControl::new(1024, 22_050, t0);
        let tick = Duration::from_millis(5);
        let mut now = t0;
        let mut peak = f.target;
        while now < t0 + Duration::from_secs(20) {
            now += tick;
            // Half the frames of each look are missing, and the ring is never back at the target.
            f.step(110, true, false, now);
            peak = peak.max(f.target);
        }
        assert_eq!(peak, 1024 + FILL_GROW_MAX, "one increase for the whole stall");
        assert!(!f.chronic, "one stall is one episode");
        // The machine catches up: the ring holds the target again, and the margin goes.
        let back = now;
        while f.target > 1024 && now < back + Duration::from_secs(5) {
            now += tick;
            f.step(0, true, true, now);
        }
        assert_eq!(f.target, 1024);
        assert!(now - back <= FILL_RETURN_AFTER + Duration::from_millis(500), "back in {:?}", now - back);
    }

    /// The worker's loop on a simulated clock: a machine at half speed for 20 s, then three times
    /// real time. The main loop (which takes the panel's messages and runs the disk and flows)
    /// still comes round every `SERVE_EVERY` while the ring is short, the fill grows by one step
    /// only, and once the machine keeps up again the fill is back at the setting with no underrun.
    #[test]
    #[allow(clippy::cast_precision_loss, reason = "frame counts")]
    fn a_starved_worker_serves_every_few_ms_and_grows_the_fill_once() {
        const CHUNK: usize = 37;
        const BLOCK: usize = 128;
        fn pull(queued: &mut usize, lacked: &mut usize, next: &mut Duration, clock: Duration) {
            let block = Duration::from_secs_f64(BLOCK as f64 / 44_100.0);
            while *next <= clock {
                let got = (*queued).min(BLOCK);
                *queued -= got;
                *lacked += BLOCK - got;
                *next += block;
            }
        }
        let t0 = Instant::now();
        let base = 1024;
        let mut f = FillControl::new(base, 22_050, t0);
        let (mut queued, mut lacked, mut next, mut clock) = (base, 0usize, Duration::ZERO, Duration::ZERO);
        let (mut passes, mut peak, mut late_lack) = (Vec::new(), base, 0usize);
        while clock < Duration::from_secs(30) {
            let speed = if clock < Duration::from_secs(20) { 0.5 } else { 3.0 };
            passes.push(clock);
            let held = queued >= f.target;
            let lack = std::mem::take(&mut lacked);
            if clock > Duration::from_secs(25) {
                late_lack += lack;
            }
            f.step(lack, true, held, t0 + clock);
            peak = peak.max(f.target);
            let goal = f.target;
            if queued >= goal {
                clock += IDLE_SLEEP;
                pull(&mut queued, &mut lacked, &mut next, clock);
                continue;
            }
            let run = clock;
            while keep_producing(queued, goal, clock.saturating_sub(run)) {
                clock += Duration::from_secs_f64(CHUNK as f64 / 44_100.0 / speed);
                queued += CHUNK;
                pull(&mut queued, &mut lacked, &mut next, clock);
            }
        }
        let gap = passes.windows(2).map(|w| w[1].saturating_sub(w[0])).max().unwrap_or_default();
        let chunk = Duration::from_secs_f64(CHUNK as f64 / 44_100.0 / 0.5);
        assert!(gap <= SERVE_EVERY + chunk, "the main loop waited {gap:?}");
        assert_eq!(peak, base + FILL_GROW_MAX, "one increase for the whole stall");
        assert_eq!(f.target, base, "back at the setting");
        assert_eq!(late_lack, 0, "no underrun once the machine keeps up");
    }

    fn quiet(f: &mut FillControl, from: Instant, until: Instant, tick: Duration) -> Vec<(Duration, usize)> {
        let mut seen = Vec::new();
        let mut now = from;
        while now < until {
            now += tick;
            f.step(0, true, true, now);
            seen.push((now.duration_since(from), f.target));
        }
        seen
    }

    #[test]
    fn an_isolated_underrun_returns_to_the_setting_within_seconds() {
        let (mut f, t0) = fill(1024, 22_050);
        // One glitch: two growths 250 ms apart, as a long stall gives.
        let first = t0 + Duration::from_secs(10);
        f.step(300, true, true, first);
        f.step(600, true, true, first + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 1024 + 512 + 1024);
        let grown_at = first + FILL_GROW_INTERVAL;
        let seen = quiet(&mut f, grown_at, grown_at + Duration::from_secs(10), Duration::from_millis(10));
        let held = seen.iter().take_while(|(_, t)| *t == 2560).last().map(|(d, _)| *d).unwrap();
        assert!(held + Duration::from_millis(20) >= FILL_RETURN_AFTER, "the margin is kept a moment: {held:?}");
        let back = seen.iter().find(|(_, t)| *t == 1024).map(|(d, _)| *d).expect("back at the setting");
        assert!(back <= Duration::from_secs(4), "back at the setting after {back:?}");
        assert!(
            seen.windows(2).all(|w| w[0].1 - w[1].1 <= ((w[0].1 - 1024) / 2).max(FILL_SHRINK_STEP)),
            "at most half the margin at a time"
        );
        assert!(seen.iter().all(|(_, t)| *t >= 1024), "never below the setting");
        assert!(!f.chronic);
    }

    #[test]
    fn repeated_underruns_keep_the_margin_and_shrink_slowly() {
        let (mut f, t0) = fill(1024, 22_050);
        let mut now = t0 + Duration::from_secs(10);
        // Separate glitches 5 s apart: the first ones are isolated, the fill comes back each time.
        for _ in 1..CHRONIC_EPISODES {
            f.step(100, true, true, now);
            let _ = quiet(&mut f, now, now + Duration::from_secs(5), Duration::from_millis(10));
            now += Duration::from_secs(5);
            assert_eq!(f.target, 1024);
            assert!(!f.chronic);
        }
        f.step(1000, true, true, now);
        assert!(f.chronic, "{CHRONIC_EPISODES} glitches within {CHRONIC_WINDOW:?} are chronic");
        assert_eq!(f.target, 1024 + 1024);
        let held_until = now + FILL_DECAY_AFTER.saturating_sub(Duration::from_millis(20));
        let seen = quiet(&mut f, now, held_until, Duration::from_millis(10));
        assert!(seen.iter().all(|(_, t)| *t == 2048), "the margin is kept while the machine struggles");
        let later = now + FILL_DECAY_AFTER * 2 + Duration::from_millis(20);
        let _ = quiet(&mut f, held_until, later, Duration::from_millis(10));
        // From 15 s on, a step every 3.75 s: at 15, 18.75, 22.5, 26.25 and 30 s.
        assert_eq!(f.target, 2048 - 5 * FILL_SHRINK_STEP, "256 frames per {FILL_DECAY_AFTER:?}");
        // Back at the setting, the struggle is over.
        let _ = quiet(&mut f, later, later + FILL_DECAY_AFTER * 3, Duration::from_millis(100));
        assert_eq!(f.target, 1024);
        assert!(!f.chronic);
    }

    #[test]
    fn two_glitches_far_apart_are_both_isolated() {
        let (mut f, t0) = fill(1024, 22_050);
        let a = t0 + Duration::from_secs(10);
        f.step(100, true, true, a);
        let _ = quiet(&mut f, a, a + Duration::from_secs(20), Duration::from_millis(10));
        let b = a + Duration::from_secs(20);
        f.step(100, true, true, b);
        let _ = quiet(&mut f, b, b + Duration::from_secs(4), Duration::from_millis(10));
        assert_eq!(f.target, 1024);
        assert!(!f.chronic);
    }

    /// Notes `EVERY` frames apart, stamped as the plugin stamps them (`consumed + target_fill +
    /// offset`, never before the last stamp) and applied as the worker applies them (at the stamp,
    /// or where the machine is if it is already past), over blocks of `BLOCK` host frames while `f`
    /// runs from `now`. Returns the most two neighbours moved against each other, in frames, once
    /// the fill is back at `base` (or after `notes` notes when it never moved).
    #[allow(clippy::cast_precision_loss, reason = "a block is 128 frames")]
    fn note_spacing(mut f: FillControl, mut now: Instant, base: usize, notes: usize) -> u64 {
        const BLOCK: u64 = 128;
        const EVERY: u64 = 441;
        let chunk = Options::default().chunk_cycles * SAMPLE_RATE / CPU_HZ;
        let block = Duration::from_secs_f64(BLOCK as f64 / 44_100.0);
        let (mut consumed, mut machine) = (0u64, f.goal() as u64);
        let (mut last_at, mut next_note, mut host) = (0u64, 0u64, 0u64);
        let mut pending: VecDeque<u64> = VecDeque::new();
        let mut applied = Vec::new();
        while f.goal() > base || applied.len() < notes {
            assert!(host < 44_100 * 30, "the fill came back");
            // The plugin: notes due in this block, stamped from the block start.
            while next_note < host + BLOCK {
                let at = (consumed + f.goal() as u64 + (next_note.max(host) - host)).max(last_at);
                pending.push_back(at);
                last_at = at;
                next_note += EVERY;
            }
            consumed += BLOCK;
            host += BLOCK;
            now += block;
            f.step(0, true, true, now);
            f.prebuffer(None, now);
            // The worker: whole chunks until the ring holds the target; MIDI read before each.
            while machine - consumed < f.goal() as u64 {
                while pending.front().is_some_and(|&at| at < machine + chunk) {
                    let at = pending.pop_front().unwrap();
                    applied.push(at.max(machine));
                }
                machine += chunk;
            }
        }
        applied.windows(2).map(|w| (w[1] as i64 - w[0] as i64 - EVERY as i64).unsigned_abs()).max().unwrap()
    }

    /// A capture gives way to a note, a controller or Start, not to the clock ticks a stopped
    /// DAW keeps sending; looking takes nothing from the queue.
    #[test]
    fn a_capture_gives_way_to_music_not_to_the_clock() {
        let (mut tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(16);
        let msg = |bytes: [u8; 3], len: u8| TimedMidi { frame: 0, len, bytes };
        assert!(!music_waiting(&mut rx), "nothing queued");
        tx.push(msg([0xF8, 0, 0], 1)).unwrap();
        tx.push(msg([0xFE, 0, 0], 1)).unwrap();
        tx.push(msg([0xF8, 0, 0], 1)).unwrap();
        assert!(!music_waiting(&mut rx), "clock ticks and Active Sensing");
        assert_eq!(rx.slots(), 3, "still queued");
        tx.push(msg([0x90, 60, 100], 3)).unwrap();
        assert!(music_waiting(&mut rx), "a note behind the ticks");
        for bytes in [[0xB0, 1, 64], [0xFA, 0, 0], [0xFC, 0, 0]] {
            let (mut tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(4);
            tx.push(msg(bytes, 1)).unwrap();
            assert!(music_waiting(&mut rx), "{bytes:02X?}");
        }
        assert_eq!(rx.slots(), 4);
    }

    /// What a capture's own pause leaves the audio side short of is no want of margin: it neither
    /// grows the fill nor counts as an episode, until the ring has held the target on two looks in a
    /// row (one counted just after the first is still the pause's). An underrun after that counts
    /// as any other.
    #[test]
    fn a_capture_pause_neither_grows_the_fill_nor_counts_as_an_episode() {
        let (mut f, t0) = fill(1024, 22_050);
        f.capture_paused();
        for k in 1..=8u32 {
            f.step(3000, true, false, t0 + FILL_GROW_INTERVAL * k);
        }
        assert_eq!(f.target, 1024, "the pause's underruns");
        assert!(f.episodes[0].is_none(), "no episode");
        f.step(0, true, true, t0 + FILL_GROW_INTERVAL * 9);
        // An underrun of the pause counted just after the ring held the target again.
        f.step(600, true, true, t0 + FILL_GROW_INTERVAL * 10);
        f.step(0, true, true, t0 + FILL_GROW_INTERVAL * 11);
        assert_eq!(f.target, 1024, "a straggler of the pause");
        f.step(600, true, true, t0 + FILL_GROW_INTERVAL * 12);
        f.step(0, true, true, t0 + FILL_GROW_INTERVAL * 13);
        assert_eq!(f.target, 1024 + FILL_GROW_MAX, "a later underrun grows it");
    }

    /// A capture's pre-buffer: the fill goes up by it while it is wanted, and afterwards goes back
    /// in small steps within a second, apart from the margin (an underrun meanwhile grows the
    /// margin, not the pre-buffer).
    #[test]
    fn the_prebuffer_is_kept_while_wanted_and_gone_within_a_second() {
        use crate::state::PREBUFFER;
        let (mut f, t0) = fill(1024, 22_050);
        f.prebuffer(Some(PREBUFFER), t0);
        assert_eq!(f.goal(), 1024 + PREBUFFER);
        f.prebuffer(Some(100), t0 + Duration::from_millis(500));
        assert_eq!(f.goal(), 1024 + PREBUFFER, "kept while wanted");
        let ended = t0 + Duration::from_millis(500);
        let mut now = ended;
        let mut last = f.goal();
        while f.goal() > 1024 {
            now += Duration::from_millis(1);
            f.step(0, true, true, now);
            f.prebuffer(None, now);
            assert!(last - f.goal() <= PREBUFFER_RETURN_STEP, "small steps");
            last = f.goal();
        }
        assert!(now - ended <= Duration::from_secs(1), "gone in {:?}", now - ended);
        // Within a small ring the pre-buffer stops at its end.
        let (mut small, t1) = fill(1024, 4096);
        small.prebuffer(Some(PREBUFFER), t1);
        assert_eq!(small.goal(), 4096);
    }

    /// A skip of the pre-buffer (`AudioPort::skip_boost`) drops it at once: the goal is the target,
    /// with no step back to it.
    #[test]
    fn dropping_the_boost_takes_the_goal_to_the_target_at_once() {
        let t0 = Instant::now();
        let mut f = FillControl::new(1024, 22_050, t0);
        f.prebuffer(Some(4000), t0);
        assert_eq!(f.goal(), 1024 + 4000);
        f.drop_boost(t0 + Duration::from_millis(1));
        assert_eq!(f.goal(), f.target, "no boost left");
        assert_eq!(f.boost, 0);
    }

    /// A capture's pre-buffer is sized to its pause: the expected pause, one host callback and the
    /// slack, less the fill; nothing at a large setting, at most `PREBUFFER` and the ring.
    #[test]
    fn a_capture_boost_is_sized_to_its_pause() {
        use crate::state::{FIRST_PAUSE, PREBUFFER};
        let ms = |n| Duration::from_millis(n);
        // The floor: the target (more than a 768-frame pull) and CAPTURE_FLOOR; 25 ms are 1,103
        // frames, FIRST_PAUSE 3,528; then the slack.
        let (lowest, _) = fill(1024, 22_050);
        assert_eq!(lowest.capture_boost(ms(25), 768), CAPTURE_FLOOR + 1103 + CAPTURE_SLACK);
        assert_eq!(lowest.capture_goal(ms(25), 768), 1024 + CAPTURE_FLOOR + 1103 + CAPTURE_SLACK);
        assert_eq!(lowest.capture_boost(FIRST_PAUSE, 768), CAPTURE_FLOOR + 3528 + CAPTURE_SLACK);
        assert_eq!(lowest.capture_boost(ms(500), 768), PREBUFFER, "at most PREBUFFER");
        // A pull above the target counts instead.
        assert_eq!(lowest.capture_boost(ms(25), 2000), 2000 + CAPTURE_FLOOR + 1103 + CAPTURE_SLACK - 1024);
        let (normal, _) = fill(4096, 22_050);
        assert_eq!(normal.capture_boost(ms(25), 768), CAPTURE_FLOOR + 1103 + CAPTURE_SLACK, "the pause, above the target");
        assert_eq!(normal.capture_goal(FIRST_PAUSE, 832), 4096 + CAPTURE_FLOOR + 3528 + CAPTURE_SLACK);
        let (small, _) = fill(1024, 2048);
        assert_eq!(small.capture_boost(FIRST_PAUSE, 768), 1024, "within the ring");
        assert_eq!(lowest.capture_boost(Duration::MAX, usize::MAX), PREBUFFER, "saturates");
        assert_eq!(lowest.capture_boost(crate::state::MAX_PAUSE, 768), PREBUFFER);
    }

    /// A capture runs on with the host pulling `block`-frame blocks and `pull` told; at every
    /// look that lets it run on, a `larger` block than any before, sent then, must find what it
    /// takes queued. Returns the frames queued when it gave way.
    fn run_capture(f: &FillControl, pull: usize, block: usize, larger: usize) -> usize {
        let shared = Shared::new(0, 4096);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let none = VecDeque::new();
        let pause = Duration::from_millis(25);
        shared.host_pull.store(pull, Ordering::Relaxed);
        let mut queued = f.capture_goal(pause, pull);
        let mut look = CaptureLook::new(0, pause, f.target, 0);
        let mut start = true;
        while look.give_way(std::mem::take(&mut start), true, &mut rx, &none, &shared, queued).is_none() {
            assert!(queued >= larger, "a {larger}-frame block now would find {queued} queued: the host would run dry");
            queued -= block;
        }
        queued
    }

    /// A capture never takes the queue below what the worker keeps without one (the fill target),
    /// so a block larger than any before, sent mid-capture, still plays: at Normal with 512-frame
    /// blocks so far, a first 2048-frame block.
    #[test]
    fn a_larger_block_than_ever_mid_capture_at_normal_does_not_run_dry() {
        let (normal, _) = fill(4096, 22_050);
        let left = run_capture(&normal, 512 + 256 + 64, 512, 2048);
        assert!(left + 512 >= capture_floor(832, normal.target, 0, true), "gave way within a block of its floor ({left})");
    }

    /// Tiny first blocks (64 frames; the pull without the plugin's 512-frame minimum), then a
    /// 512-frame block mid-capture: still played, at Lowest.
    #[test]
    fn a_512_frame_block_after_tiny_ones_mid_capture_does_not_run_dry() {
        let (lowest, _) = fill(1024, 22_050);
        run_capture(&lowest, 64 + 256 + 64, 64, 512);
    }

    /// A host that declares 8192-frame blocks but sends 512: the pull follows the 512 (832 frames),
    /// so at BUFFER 4096 and at LOWEST a capture's goal is within the cover, at least the floor and
    /// the pause, the worker queues up to it, and the capture starts once that is queued. Before the
    /// host has processed a block (pull zero) none starts, however much is queued.
    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a few thousand frames")]
    fn a_capture_starts_once_the_hosts_blocks_are_known_and_covered() {
        use crate::state::{FIRST_PAUSE, PREBUFFER};
        let pull = 512 + 256 + 64;
        let pause = (FIRST_PAUSE.as_secs_f64() * crate::ENGINE_RATE).ceil() as usize;
        // About 7.9k frames at BUFFER 4096, 4.9k at LOWEST: within the cover.
        for (target, about) in [(4096, 7933), (1024, 4861)] {
            let (mut f, t0) = fill(target, 22_050);
            let goal = f.capture_goal(FIRST_PAUSE, pull);
            assert_eq!(goal, about, "{target}");
            assert!(goal >= capture_floor(pull, target, 0, true) + pause, "{target}: goal {goal} covers the floor and the pause");
            assert!(goal - target < PREBUFFER, "{target}: within the cover");
            f.prebuffer(Some(f.capture_boost(FIRST_PAUSE, pull)), t0);
            assert_eq!(f.goal(), goal, "{target}: the worker queues up to it");
            assert!(!capture_ahead(&f, goal - 1, FIRST_PAUSE, pull, true), "{target}");
            assert!(capture_ahead(&f, goal, FIRST_PAUSE, pull, true), "{target}");
            assert!(!capture_ahead(&f, 22_050, FIRST_PAUSE, 0, true), "{target}: no block processed yet");
        }
    }

    /// A pull the capped goal cannot cover with room for a pause (8,192-frame blocks above the
    /// fill) starts no capture, however much is queued; 512-frame blocks do, at BUFFER 4096 (about
    /// 7.9k frames) and at LOWEST.
    #[test]
    fn a_pull_beyond_the_cover_starts_no_capture() {
        use crate::state::FIRST_PAUSE;
        let huge = 8192 + 256 + 64;
        let sent = 512 + 256 + 64;
        for target in [4096, 1024] {
            let (f, _) = fill(target, 22_050);
            assert!(!capture_ahead(&f, 22_050, FIRST_PAUSE, huge, true), "{target}: would give way at once");
            assert!(!capture_ahead(&f, 22_050, Duration::from_millis(1), huge, true), "{target}: even a short pause");
            assert!(capture_ahead(&f, f.capture_goal(FIRST_PAUSE, sent), FIRST_PAUSE, sent, true), "{target}: its blocks");
        }
    }

    /// The worker pre-buffers for a waiting capture only once it may start: not while the host's
    /// pull is unknown, and not with no capture waiting.
    #[test]
    fn no_prebuffer_for_a_capture_that_cannot_start() {
        use crate::state::FIRST_PAUSE;
        let (f, _) = fill(1024, 22_050);
        assert_eq!(capture_prebuffer(&f, true, false, FIRST_PAUSE, 0), None, "the pull is not known");
        assert_eq!(capture_prebuffer(&f, true, false, FIRST_PAUSE, 8192 + 320), None, "beyond the cover");
        assert_eq!(capture_prebuffer(&f, false, false, FIRST_PAUSE, 832), None, "none waits");
        assert_eq!(capture_prebuffer(&f, true, false, FIRST_PAUSE, 832), Some(f.capture_boost(FIRST_PAUSE, 832)));
        assert_eq!(capture_prebuffer(&f, true, true, FIRST_PAUSE, 832), None, "held back by the audio side: none raised");
    }

    /// A capture gives way when the audio queued falls below the floor, and to a message for the
    /// synth whether it is still queued, already taken but not yet played, or from the panel; not
    /// to clock ticks.
    #[test]
    fn a_capture_gives_way_to_the_floor_and_to_music_taken_or_not() {
        use crate::state::GiveWay;
        let shared = Shared::new(0, 4096);
        let (mut tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let msg = |bytes: [u8; 3]| TimedMidi { frame: 0, len: 3, bytes };
        let mut pending = VecDeque::new();
        let by = Some(100);
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, by), None);
        assert_eq!(give_way(&mut rx, &pending, &shared, 899, 900, by), Some(GiveWay::Behind));
        pending.push_back(Scheduled { cycle: 0, msg: msg([0xF8, 0, 0]) });
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, by), None, "a clock tick taken");
        pending.push_back(Scheduled { cycle: 9, msg: msg([0x90, 60, 100]) });
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, by), Some(GiveWay::Music), "a note taken");
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, Some(8)), None, "a note due after the pause");
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, None), None, "taken, the host not pulling");
        pending.clear();
        tx.push(msg([0x90, 60, 100])).unwrap();
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, None), Some(GiveWay::Music), "a note queued");
        let _ = rx.pop();
        shared.panel_in.store(1, Ordering::SeqCst);
        assert_eq!(give_way(&mut rx, &pending, &shared, 1000, 900, None), Some(GiveWay::Music), "a panel input");
    }

    /// A note taken into `pending` that the host's stop left there (past the machine's position,
    /// no audio pulled) does not make every capture give way; once the host pulls, one due within
    /// the pause does, and one due after it does not.
    #[test]
    fn a_note_left_pending_holds_a_capture_back_only_while_the_host_pulls() {
        use crate::state::GiveWay;
        let shared = Shared::new(0, 4096);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let note = TimedMidi { frame: 0, len: 3, bytes: [0x90, 60, 100] };
        let at = 1_000_000;
        // 25 ms at the CPU clock.
        let pause = Duration::from_millis(25);
        let within = VecDeque::from([Scheduled { cycle: at + CPU_HZ / 100, msg: note }]);
        let after = VecDeque::from([Scheduled { cycle: at + CPU_HZ / 20, msg: note }]);
        // The floor: 812 + CAPTURE_FLOOR = 900.
        shared.host_pull.store(900 - CAPTURE_FLOOR, Ordering::Relaxed);
        let mut look = CaptureLook::new(at, pause, 1024, 0);
        assert_eq!(look.give_way(true, true, &mut rx, &within, &shared, 3000), None, "a capture starts");
        for _ in 0..100 {
            assert_eq!(look.give_way(false, true, &mut rx, &within, &shared, 3000), None, "the host stopped");
        }
        assert_eq!(look.give_way(false, true, &mut rx, &within, &shared, 2900), Some(GiveWay::Music), "pulled: due in the pause");
        // The next capture looks afresh: what the last one saw pulled is not a pull for it.
        assert_eq!(look.give_way(true, true, &mut rx, &within, &shared, 2900), None, "the next capture starts");
        assert_eq!(look.give_way(false, true, &mut rx, &within, &shared, 2900), None, "nothing pulled since");
        let mut look = CaptureLook::new(at, pause, 1024, 0);
        assert_eq!(look.give_way(true, true, &mut rx, &after, &shared, 3000), None);
        assert_eq!(look.give_way(false, true, &mut rx, &after, &shared, 2900), None, "pulled: due after the pause");
        assert_eq!(look.give_way(false, true, &mut rx, &after, &shared, 899), Some(GiveWay::Behind));
        let mut far = CaptureLook::new(u64::MAX - 5, Duration::MAX, 1024, 0);
        assert_eq!(far.give_way(true, true, &mut rx, &after, &shared, 3000), None, "no overflow");
    }

    /// The floor follows the host's pull at every look: a larger block than any before, sent
    /// mid-capture, makes the capture give way at the next look.
    #[test]
    fn a_larger_block_mid_capture_raises_the_floor_at_once() {
        use crate::state::GiveWay;
        let shared = Shared::new(0, 4096);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let none = VecDeque::new();
        shared.host_pull.store(512 + 256 + 64, Ordering::Relaxed);
        let mut look = CaptureLook::new(0, Duration::from_millis(25), 1024, 0);
        assert_eq!(look.give_way(true, true, &mut rx, &none, &shared, 3000), None);
        assert_eq!(look.give_way(false, true, &mut rx, &none, &shared, 2500), None, "a 512-frame block pulled");
        shared.host_pull.store(4096 + 256 + 64, Ordering::Relaxed);
        assert_eq!(look.give_way(false, true, &mut rx, &none, &shared, 2500), Some(GiveWay::Behind), "a 4096-frame block comes");
    }

    /// Notes sent while the pre-buffer goes back keep their spacing: off by at most the chunk the
    /// machine rounds to and one step, 69 frames (1.6 ms).
    #[test]
    fn notes_keep_their_spacing_while_the_prebuffer_returns() {
        let chunk = Options::default().chunk_cycles * SAMPLE_RATE / CPU_HZ;
        let (mut f, t0) = fill(1024, 22_050);
        let now = t0 + Duration::from_secs(10);
        f.prebuffer(Some(crate::state::PREBUFFER), now);
        let returning = note_spacing(f, now, 1024, 200);
        assert!(returning <= chunk + PREBUFFER_RETURN_STEP as u64, "{returning} frames off");
    }

    /// A lower target moves the stamps back at once while the machine is still ahead by the old
    /// fill, so the fill shrinks in small steps: notes keep their spacing within a step (1.5 ms)
    /// beyond the chunk the machine already rounds to when the fill does not move.
    #[test]
    fn notes_keep_their_spacing_while_the_fill_shrinks() {
        let (f, t0) = fill(1024, 22_050);
        let steady = note_spacing(f, t0 + Duration::from_secs(10), 1024, 200);
        let (mut f, t0) = fill(1024, 22_050);
        let now = t0 + Duration::from_secs(10);
        f.step(1500, true, true, now);
        f.step(1500, true, true, now + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 1024 + 2 * FILL_GROW_MAX);
        let shrinking = note_spacing(f, now + FILL_GROW_INTERVAL, 1024, 0);
        assert!(
            shrinking <= steady + FILL_SHRINK_STEP as u64,
            "notes moved by up to {shrinking} frames against each other while shrinking, {steady} at a steady fill"
        );
    }

    /// The worker's rule (produce whole chunks while the ring holds less than the target, else
    /// wait) against the real audio port: a shrinking target never loses or repeats a frame.
    #[test]
    #[allow(clippy::cast_precision_loss, clippy::float_cmp, reason = "frame numbers below 2^24 are exact in f32")]
    fn shrinking_the_fill_only_makes_the_worker_wait() {
        const CAP: usize = 22_050;
        const CHUNK: usize = 64;
        const BLOCK: usize = 512;
        let (mut port, mut tx) = crate::port::AudioPort::detached(CAP);
        let (mut f, t0) = fill(1024, CAP);
        let mut next = 0u32;
        let produce = |tx: &mut rtrb::Producer<[f32; 2]>, next: &mut u32, target: usize| {
            while CAP - tx.slots() < target {
                for _ in 0..CHUNK {
                    tx.push([1.0, *next as f32]).unwrap();
                    *next += 1;
                }
            }
        };
        produce(&mut tx, &mut next, f.target);
        let mut heard = Vec::new();
        let mut out = vec![[0.0f32; 2]; BLOCK];
        let block = Duration::from_secs_f64(BLOCK as f64 / 44_100.0);
        let mut now = t0 + Duration::from_secs(10);
        let mut lacks = Vec::new();
        let mut targets = Vec::new();
        for i in 0..800 {
            now += block;
            let got = port.pop_frames(&mut out);
            // The port fades in after the gap: the frame's number is the ratio of its channels.
            heard.extend(out[..got].iter().map(|fr| (fr[1] / fr[0]).round()));
            lacks.push(BLOCK - got);
            f.step(BLOCK - got, true, true, now);
            targets.push(f.target);
            // A stall: the worker makes nothing for three blocks, so the port runs dry once.
            if !(100..103).contains(&i) {
                produce(&mut tx, &mut next, f.target);
            }
        }
        assert!(targets.iter().any(|&t| t > 1024), "the stall grew the fill");
        assert_eq!(targets.last().copied(), Some(1024), "and it came back to the setting");
        assert!(targets.windows(2).any(|w| w[1] < w[0]), "by shrinking");
        let short: Vec<_> = lacks.iter().enumerate().filter(|(_, n)| **n > 0).collect();
        assert!(short.iter().all(|(i, _)| (100..104).contains(i)), "short only in the stall: {short:?}");
        assert!(heard.iter().enumerate().all(|(i, &v)| v == i as f32), "every frame played once, in order");
        assert_eq!(heard.len() + port.available(), next as usize, "nothing dropped");
    }

    #[test]
    fn a_new_setting_lifts_the_fill_at_once_and_a_lower_one_drops_the_growth() {
        let (mut f, t0) = fill(1024, 22_050);
        f.step(100, true, true, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 1536);
        f.set_base(4096);
        assert_eq!((f.base, f.target), (4096, 4096));
        f.step(100, true, true, t0 + FILL_GROW_INTERVAL * 2);
        assert_eq!(f.target, 4096 + 512);
        f.set_base(2048);
        assert_eq!((f.base, f.target), (2048, 2048), "a lower setting wins over what underruns added");
        f.set_base(1_000_000);
        assert_eq!(f.base, 22_050, "the setting is held to what the ring can queue");
    }

    #[test]
    fn the_assignments_count_as_sent_only_once_they_leave_the_outbox() {
        let keep = setup_messages();
        let mut outbox = SysexOutbox::vsynth();
        for msg in &keep {
            outbox.push(msg.clone());
        }
        let mut now = 0;
        for _ in &keep {
            assert!(!assignments_sent(&outbox, &keep), "still waiting in the outbox");
            assert!(outbox.due(now).is_some());
            now += 1_000_000;
        }
        assert!(assignments_sent(&outbox, &keep));
    }

    #[test]
    fn the_setup_waits_for_the_settle_time_and_is_assigned_once() {
        let mut w = OsWatch::default();
        assert_eq!(w.step(false, 0), OsEdge::None);
        assert_eq!(w.step(true, 100), OsEdge::None);
        assert_eq!(w.step(true, 100 + CONTROLLER_SETTLE_CYCLES - 1), OsEdge::None);
        assert_eq!(w.step(true, 100 + CONTROLLER_SETTLE_CYCLES), OsEdge::Assign);
        assert_eq!(w.step(true, 100 + 3 * CONTROLLER_SETTLE_CYCLES), OsEdge::None);
    }

    #[test]
    fn an_os_running_at_start_is_assigned_at_once() {
        let mut w = OsWatch::starting(true, 5_000);
        assert_eq!(w.step(true, 5_000), OsEdge::Assign);
        let mut w = OsWatch::starting(false, 5_000);
        assert_eq!(w.step(true, 5_000), OsEdge::None);
    }

    #[test]
    fn a_flicker_shorter_than_the_settle_time_assigns_nothing() {
        let mut w = OsWatch::default();
        assert_eq!(w.step(true, 0), OsEdge::None);
        assert_eq!(w.step(true, CONTROLLER_SETTLE_CYCLES - 1), OsEdge::None);
        assert_eq!(w.step(false, CONTROLLER_SETTLE_CYCLES), OsEdge::None);
        // The wait starts over when the OS comes back.
        assert_eq!(w.step(true, CONTROLLER_SETTLE_CYCLES + 10), OsEdge::None);
        assert_eq!(w.step(true, 2 * CONTROLLER_SETTLE_CYCLES + 9), OsEdge::None);
        assert_eq!(w.step(true, 2 * CONTROLLER_SETTLE_CYCLES + 10), OsEdge::Assign);
    }

    #[test]
    fn losing_the_os_clears_and_its_return_assigns_again() {
        let mut w = OsWatch::default();
        assert_eq!(w.step(true, 0), OsEdge::None);
        assert_eq!(w.step(true, CONTROLLER_SETTLE_CYCLES), OsEdge::Assign);
        assert_eq!(w.step(false, CONTROLLER_SETTLE_CYCLES + 1), OsEdge::Clear);
        assert_eq!(w.step(false, CONTROLLER_SETTLE_CYCLES + 2), OsEdge::None);
        let back = 10 * CONTROLLER_SETTLE_CYCLES;
        assert_eq!(w.step(true, back), OsEdge::None);
        assert_eq!(w.step(true, back + CONTROLLER_SETTLE_CYCLES), OsEdge::Assign);
    }

    #[test]
    fn a_program_change_keeps_the_queued_controller_setup() {
        let shared = Shared::new(0, 4096);
        let mut card = CardSync::new(CardMode::VSynth);
        let setup = setup_messages();
        for msg in &setup {
            card.outbox.push(msg.clone());
        }
        card.outbox.push(vec![0xF0, 0x41, 0xF7]);
        card.keep = setup.clone();
        card.drop_pending_sysex(&shared);
        for msg in &setup {
            assert!(card.outbox.contains(msg), "a queued assignment was dropped");
        }
        assert!(!card.outbox.contains(&[0xF0, 0x41, 0xF7]));
        card.clear_controllers(&shared);
        assert!(card.keep.is_empty());
    }

    #[test]
    fn a_card_flow_holds_the_outbox_and_the_idle_refresh() {
        let mut card = CardSync::new(CardMode::Vc1);
        let rq1 = card_sysex::rq1(Model::Vc1, 0, 64);
        card.outbox.push(rq1.clone());
        let mut now = 1_000_000;
        card.refresh_at = now;
        // Passes while the flow runs: nothing goes out, however long it takes.
        for _ in 0..50 {
            card.hold_for_flow(now);
            assert_eq!(card.outbox.due(now), None, "a message went out during the flow");
            assert!(card.refresh_at > now, "the idle refresh came due during the flow");
            now += CPU_HZ / 100;
        }
        // The flow ended on the last pass: the first message waits out the settle time after it.
        let last = now - CPU_HZ / 100;
        assert_eq!(card.outbox.due(last + PATCH_SETTLE_CYCLES - 1), None);
        assert_eq!(card.outbox.due(last + PATCH_SETTLE_CYCLES), Some(rq1));
        assert!(PATCH_SETTLE_CYCLES >= card_sysex::SYSEX_GAP_CYCLES);
    }

    /// A card check dropped before it finished (the worker leaving its start early) waits for its
    /// thread.
    #[test]
    fn a_dropped_card_check_joins_its_thread() {
        let done = Arc::new(AtomicBool::new(false));
        let check = {
            let done = Arc::clone(&done);
            CardCheck {
                model: None,
                running: Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(50));
                    done.store(true, Ordering::Release);
                    None
                })),
            }
        };
        drop(check);
        assert!(done.load(Ordering::Acquire), "the drop returned before the check's thread ended");
        let finished = CardCheck { model: None, running: Some(std::thread::spawn(|| Some(Model::Vc2))) };
        assert_eq!(finished.finish(), Some(Model::Vc2));
    }

    /// The end of a card flow asks for the temporary area again (and the names, once it wrote
    /// entries), and the image is marked settled only once every block has come back after it,
    /// with a new generation even when no byte changed.
    #[test]
    fn a_card_flow_end_reads_the_card_again_and_settles_the_image() {
        let shared = Shared::new(0, 4096);
        let model = Model::Vc2;
        let dump = card_sysex::dump_requests(model);
        let mut card = CardSync::new(CardMode::Vc2);
        card.card_flow_ended(1_000, false);
        assert_eq!(card.outbox.len(), dump.len(), "a refused restore: the temporary area only");
        assert!(dump.iter().all(|r| card.outbox.contains(r)));
        card.card_flow_ended(2_000, true);
        // The outbox keeps one of each request.
        assert_eq!(card.outbox.len(), dump.len() + card_sysex::name_requests(model).len(), "and the names");
        assert_eq!(card.names_until, 2_000 + NAMES_CYCLES);

        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        let image = || shared.card_image.lock().expect("the image slot").clone().expect("an image");
        let send = |m: &mut Machine, blocks: &[card_sysex::Block]| {
            for b in blocks {
                m.board.soc.sci_out.extend(card_sysex::dt1(model, model.address_of(b.offset), &vec![5; b.len]));
            }
        };
        let (first, rest) = model.blocks().split_at(1);
        // The image as the card's start dump left it: whole, and from before any flow.
        let mut before = CardSync::new(CardMode::Vc2);
        send(&mut m, model.blocks());
        before.pump(&mut m, &shared);
        assert!(image().is_complete());
        assert_eq!(image().flows_settled(), 0);

        // The same bytes after the flows: settled once all of them are back.
        card.readback.as_mut().expect("a readback").image = image();
        let generation = image().generation;
        send(&mut m, first);
        card.pump(&mut m, &shared);
        assert_eq!(image().flows_settled(), 0, "part of the temporary area is not back yet");
        assert_eq!(image().generation, generation, "nothing changed yet");
        send(&mut m, rest);
        card.pump(&mut m, &shared);
        assert_eq!(image().flows_settled(), 2, "settled after the second flow");
        assert!(image().generation > generation, "a new generation, though no byte changed");

        let mut vsynth = CardSync::new(CardMode::VSynth);
        vsynth.card_flow_ended(1_000, true);
        assert!(vsynth.outbox.is_empty(), "the V-Synth has no card to read");
    }

    #[test]
    fn a_new_clock_source_replaces_the_one_kept_for_program_changes() {
        let shared = Shared::new(0, 4096);
        let mut card = CardSync::new(CardMode::VSynth);
        card.keep = vec![crate::controllers::clock_source_message(false)];
        card.keep.extend(setup_messages());
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        card.set_clock_source(&mut m, true);
        let clocks: Vec<&Vec<u8>> = card.keep.iter().filter(|k| k.get(6..10) == Some(&[0x02, 0x00, 0x00, 0x08][..])).collect();
        assert_eq!(clocks, vec![&crate::controllers::clock_source_message(true)]);
        card.drop_pending_sysex(&shared);
        assert!(card.outbox.contains(&crate::controllers::clock_source_message(true)));
    }

    #[test]
    fn a_file_load_queues_unmerged_and_ends_with_a_name_refresh() {
        let mut card = CardSync::new(CardMode::Vc1);
        let msg = card_sysex::dt1(Model::Vc1, 128, &[0x01]);
        card.load_file(vec![msg.clone(), msg]);
        assert!(card.file_loading);
        assert_eq!(card.outbox.file_len(), 2);
        // Cancel drops what waits; the end of the load then refreshes the stored names.
        card.outbox.clear_file();
        card.finish_file_load(1_000);
        assert_eq!(card.outbox.len(), 64);
        assert_eq!(card.names_until, 1_000 + NAMES_CYCLES);
        assert!(card.catalog_at.is_none());
    }

    #[test]
    fn a_vsynth_file_load_schedules_a_catalog_read_one_second_later() {
        let mut card = CardSync::new(CardMode::VSynth);
        card.finish_file_load(5_000);
        assert_eq!(card.catalog_at, Some(5_000 + CPU_HZ));
        assert!(card.outbox.is_empty());
    }

    #[test]
    fn no_assignments_means_none_sent() {
        assert!(!assignments_sent(&SysexOutbox::vsynth(), &[]));
    }

    /// The scripted session's fork (`warm::record`) must not carry the code cache: `Machine::fork`
    /// drops the JIT (it is not serialized), and the fork's own JIT is a new one with no cache.
    #[test]
    fn a_fork_of_a_machine_carries_no_jit_and_so_no_code_cache() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.enable_jit().unwrap();
        m.set_jit_async(true).unwrap();
        let path = std::env::temp_dir().join(format!("vxt-fork-cache-{}.code", std::process::id()));
        let backend = m.jit.as_deref().unwrap().backend();
        let key = sh4_jit::code_cache::code_key(backend, false).unwrap();
        let code = sh4_jit::code_cache::CodeCache::open(&path, key, backend, false, sh4_jit::code_cache::MacKey([7; 32]));
        m.jit.as_deref_mut().unwrap().attach_code_cache(code);
        let mut fork = m.fork().unwrap();
        assert!(fork.jit.is_none());
        fork.enable_jit().unwrap();
        assert!(fork.jit.as_ref().is_some_and(|jit| !jit.is_async()));
        drop(m);
        drop(fork);
        let _ = std::fs::remove_file(&path);
        let mut lock = path.into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }

    /// An unboosted capture runs where the queue already covers its pause, one host callback and the
    /// floor: nothing is raised for it. A steady queue at a roomy setting (about 4,096 frames)
    /// covers a 30 ms pause; at the lowest setting (about 1,024) it never does. A boosted capture still
    /// needs its whole goal.
    #[test]
    fn an_unboosted_capture_runs_only_where_the_queue_already_covers_its_pause() {
        let pause = Duration::from_millis(30);
        let pull = 832;
        let (roomy, _) = fill(4096, 8192);
        let (lowest, _) = fill(1024, 8192);
        assert!(capture_ahead(&roomy, 4133, pause, pull, false), "roomy: the steady queue covers the pause");
        assert!(!capture_ahead(&lowest, 1061, pause, pull, false), "lowest: a steady queue of about 1,061 never does");
        assert!(!capture_ahead(&roomy, 4133, pause, pull, true), "boosted: the whole goal is still needed");
        assert!(!capture_ahead(&roomy, 0, pause, pull, false), "an empty queue");
        assert!(!capture_ahead(&roomy, 4133, pause, 0, false), "the pull is not known");
    }

    /// An unboosted capture gives way only below the host's pull and the floor, not below the fill
    /// target: the queue dips under the target during the pause, as the host pulls it down.
    #[test]
    fn an_unboosted_capture_gives_way_only_to_the_pull_floor() {
        let shared = Shared::new(0, 4096);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let pending = VecDeque::new();
        let pause = Duration::from_millis(30);
        shared.host_pull.store(832, Ordering::Relaxed);
        shared.fill_floor.store(832, Ordering::Relaxed);
        let mut look = CaptureLook::new(0, pause, 4096, 0);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 3000), None, "unboosted: above pull + floor");
        let mut look = CaptureLook::new(0, pause, 4096, 0);
        assert_eq!(look.give_way(true, true, &mut rx, &pending, &shared, 3000), Some(crate::state::GiveWay::Behind), "boosted: below the target's floor");
        let mut look = CaptureLook::new(0, pause, 4096, 0);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 800), Some(crate::state::GiveWay::Behind), "unboosted: below pull + floor");
    }

    /// The audio side holding the pre-buffer back (`held`) raises none for a capture waiting for one.
    #[test]
    fn a_held_back_pre_buffer_is_never_raised_for_a_waiting_capture() {
        let (f, _) = fill(1024, 8192);
        assert!(capture_prebuffer(&f, true, false, crate::state::FIRST_PAUSE, 832).is_some());
        assert_eq!(capture_prebuffer(&f, true, true, crate::state::FIRST_PAUSE, 832), None);
    }

    /// An unboosted capture keeps the margin the fill grew above its base: its floor is the pull, that
    /// margin and `CAPTURE_FLOOR`, so a queue that underran at the grown fill is not taken below it.
    #[test]
    fn an_unboosted_capture_keeps_the_fill_margin_above_the_pull() {
        let shared = Shared::new(0, 4096);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let pending = VecDeque::new();
        let pause = Duration::from_millis(30);
        shared.host_pull.store(832, Ordering::Relaxed);
        shared.fill_floor.store(832, Ordering::Relaxed);
        // target 2048 grown from base 1024: the margin is 1024, the floor 832 + 1024 + 88 = 1944.
        let mut look = CaptureLook::new(0, pause, 2048, 1024);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 1900), Some(crate::state::GiveWay::Behind), "below the floor");
        let mut look = CaptureLook::new(0, pause, 2048, 1024);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 2000), None, "above the floor");
    }

    /// No unboosted capture while the fill is chronic: its underruns already need the margin.
    #[test]
    fn a_chronic_fill_takes_no_unboosted_capture() {
        let (mut f, _) = fill(4096, 8192);
        let pause = Duration::from_millis(30);
        assert!(capture_ahead(&f, 4096, pause, 832, false), "not chronic: it runs");
        f.chronic = true;
        assert!(!capture_ahead(&f, 10_000, pause, 832, false), "chronic: no unboosted capture, however much is queued");
        assert!(capture_ahead(&f, f.capture_goal(pause, 832), pause, 832, true), "boosted: unchanged");
    }

    /// A fresh control at Normal, with the 30 ms first estimate for an unboosted capture, runs on a
    /// steady queue; the 80 ms default would not (its need is above the steady queue).
    #[test]
    fn a_fresh_unboosted_capture_runs_at_normal_with_a_steady_queue() {
        let (normal, _) = fill(4096, 8192);
        let estimate = crate::state::UNBOOSTED_FIRST_PAUSE;
        assert!(capture_ahead(&normal, 4096, estimate, 832, false), "Normal: the first unboosted capture runs");
        assert!(!capture_ahead(&normal, 4096, crate::state::FIRST_PAUSE, 832, false), "with the 80 ms default it would not");
        let (lowest, _) = fill(1024, 8192);
        assert!(!capture_ahead(&lowest, 1061, estimate, 832, false), "Lowest: Behind");
    }

    /// An unboosted capture keeps at least the plugin's least fill (its BUFFER floor with the stall
    /// margin, `fill_floor`) and the fill's margin, plus `CAPTURE_FLOOR`; a boosted one keeps the host's
    /// pull as before. A host pull of zero (not known) stays zero.
    #[test]
    fn an_unboosted_floor_is_the_least_fill_plus_the_margin_and_the_capture_floor() {
        let shared = Shared::new(0, 4096);
        shared.host_pull.store(832, Ordering::Relaxed);
        shared.fill_floor.store(1377, Ordering::Relaxed);
        assert_eq!(pull_for(&shared, false), 1377, "unboosted: the least fill");
        assert_eq!(pull_for(&shared, true), 832, "boosted: the host's pull");
        shared.host_pull.store(0, Ordering::Relaxed);
        assert_eq!(pull_for(&shared, false), 0, "not known: zero");
        // The floor with a margin of 0: 1377 + 88 = 1465.
        shared.host_pull.store(832, Ordering::Relaxed);
        let (_tx, mut rx) = rtrb::RingBuffer::<TimedMidi>::new(8);
        let pending = VecDeque::new();
        let pause = Duration::from_millis(30);
        let mut look = CaptureLook::new(0, pause, 4096, 0);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 1400), Some(crate::state::GiveWay::Behind), "below the least fill's floor");
        let mut look = CaptureLook::new(0, pause, 4096, 0);
        assert_eq!(look.give_way(true, false, &mut rx, &pending, &shared, 1500), None, "above it");
    }

    /// The 30 ms first estimate admits an unboosted capture at Normal with a small host block (its
    /// least fill about 1,377 frames at 512-frame blocks), and not with a host block of about 2,048
    /// frames (least fill about 2,970), which needs more than a Normal queue holds.
    #[test]
    fn a_30_ms_first_pause_admits_at_normal_with_a_small_host_block_only() {
        let (normal, _) = fill(4096, 8192);
        let estimate = crate::state::UNBOOSTED_FIRST_PAUSE;
        assert!(capture_ahead(&normal, 4096, estimate, 1377, false), "512-frame blocks: it runs");
        assert!(!capture_ahead(&normal, 4096, estimate, 2970, false), "about 2,048-frame blocks: Behind");
    }

    /// Until the plugin has pushed its least fill, no unboosted capture is admitted: its pull is zero
    /// (so `capture_possible` refuses it), while a boosted one keeps the host's pull as before.
    #[test]
    fn an_unknown_least_fill_admits_no_unboosted_capture() {
        let shared = Shared::new(0, 4096);
        shared.host_pull.store(832, Ordering::Relaxed);
        assert_eq!(pull_for(&shared, false), 0, "unboosted, the least fill not known: refused");
        assert_eq!(pull_for(&shared, true), 832, "boosted: the host's pull");
        let (normal, _) = fill(4096, 8192);
        let estimate = crate::state::UNBOOSTED_FIRST_PAUSE;
        assert!(!capture_ahead(&normal, 4096, estimate, pull_for(&shared, false), false), "no unboosted capture");
    }

    /// Both values of the clock-source `DT1` are recognised. The controller setup messages and a
    /// truncated clock-source message are not.
    #[test]
    fn the_clock_source_message_is_recognised_for_both_values() {
        use crate::controllers::clock_source_message;
        assert!(is_clock_source_message(&clock_source_message(true)));
        assert!(is_clock_source_message(&clock_source_message(false)));
        for msg in setup_messages() {
            assert!(!is_clock_source_message(&msg));
        }
        let off = clock_source_message(false);
        assert!(!is_clock_source_message(&off[..off.len() - 1]), "truncated");
        assert!(!is_clock_source_message(&[]));
    }

    /// A worker's MIDI watch: the ring read at `step` with `pending` entries, the listener shape a
    /// hang leaves (`hung`) or the healthy list.
    fn midi_watch_ram(hung: bool, step: u32, pending: bool) -> Vec<u8> {
        let mut ram = if hung { crate::synth_state::hung_midi_ram() } else { crate::synth_state::healthy_midi_ram() };
        crate::synth_state::set_midi_ring(&mut ram, step, pending);
        crate::synth_state::put_clock_dt1(&mut ram, 1);
        ram
    }

    /// A hang with entries pending trips once the ring has stood still for the stall time, and not
    /// before. It trips once.
    #[test]
    fn watch_trips_after_the_stall_on_the_hang_shape() {
        let ram = midi_watch_ram(true, 0, true);
        let mut watch = watch_after_a_dt1();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES - 1, true), HangStep::None);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES, true), HangStep::Trip);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES + 10, true), HangStep::None, "once");
    }

    /// A ring whose read position moves on every check is never a stall.
    #[test]
    fn watch_never_trips_on_a_moving_ring() {
        let mut watch = watch_after_a_dt1();
        for i in 0..10u32 {
            let ram = midi_watch_ram(true, i, true);
            assert_ne!(watch.step(&ram, u64::from(i) * MIDI_STALL_CYCLES, true), HangStep::Trip, "step {i}");
        }
    }

    /// A stalled ring with the healthy list (the relay first, the receiver subscribed) is no hang.
    #[test]
    fn watch_never_trips_without_the_shape() {
        let ram = midi_watch_ram(false, 0, true);
        let mut watch = watch_after_a_dt1();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_ne!(watch.step(&ram, 5 * MIDI_STALL_CYCLES, true), HangStep::Trip);
    }

    /// While the gate is shut nothing is judged, and the stall time starts again when it opens.
    #[test]
    fn watch_never_trips_while_gated() {
        let ram = midi_watch_ram(true, 0, true);
        let mut watch = watch_after_a_dt1();
        assert_eq!(watch.step(&ram, 0, false), HangStep::None);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES, false), HangStep::None);
        assert_eq!(watch.step(&ram, 5 * MIDI_STALL_CYCLES, true), HangStep::None, "the gate opens: the timer starts");
        assert_eq!(watch.step(&ram, 6 * MIDI_STALL_CYCLES - 1, true), HangStep::None);
        assert_eq!(watch.step(&ram, 6 * MIDI_STALL_CYCLES, true), HangStep::Trip);
    }

    /// After a trip, the ring moving again is a recovery, once.
    #[test]
    fn watch_recovers_when_the_ring_moves() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_STALL_CYCLES, true), HangStep::Trip);
        let moved = midi_watch_ram(true, 1, true);
        assert_eq!(watch.step(&moved, MIDI_STALL_CYCLES + 1, true), HangStep::Recovered);
        assert_eq!(watch.step(&moved, MIDI_STALL_CYCLES + 2, true), HangStep::None);
    }

    /// A rescue that does not get the ring moving is reported once, and no second rescue is asked.
    #[test]
    fn watch_reports_a_failed_rescue_once() {
        let mut watch = watch_after_a_dt1();
        let ram = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES, true), HangStep::Trip);
        watch.rescued_at = Some(MIDI_STALL_CYCLES);
        assert_eq!(watch.step(&ram, 2 * MIDI_STALL_CYCLES, true), HangStep::RescueFailed);
        assert_eq!(watch.step(&ram, 3 * MIDI_STALL_CYCLES, true), HangStep::None);
    }

    /// Guard lines reach the requester in order, stamped in wall time, at most `GUARD_LINES` of them
    /// with the newest kept, and are taken once.
    #[cfg(feature = "profiling")]
    #[test]
    fn guard_lines_keep_the_newest_ones_stamped_and_are_taken_once() {
        let shared = Arc::new(Shared::new(0, 4096));
        let (tx, _rx) = std::sync::mpsc::channel();
        let requester = crate::state::StateRequester::new(tx, Arc::clone(&shared));
        for i in 0..GUARD_LINES + 5 {
            guard_line(&shared, format!("line {i}"));
        }
        let taken = requester.take_guard_lines();
        assert_eq!(taken.len(), GUARD_LINES);
        assert_eq!(taken.first().map(|(_, line)| line.as_str()), Some("line 5"));
        assert_eq!(taken.last().map(|(_, line)| line.as_str()), Some(format!("line {}", GUARD_LINES + 4).as_str()));
        assert!(taken.iter().all(|(stamp, _)| *stamp > 0.0), "each line carries its wall time");
        assert!(taken.windows(2).all(|w| w[0].0 <= w[1].0), "stamps in order");
        assert!(requester.take_guard_lines().is_empty());
    }

    /// A rescue that does not get the ring moving stays refused through a gate cycle: nothing but a
    /// move of the read position from the trip clears the hang.
    #[test]
    fn a_failed_rescue_stays_refused_through_a_gate_cycle() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_STALL_CYCLES, true), HangStep::Trip);
        watch.rescued_at = Some(MIDI_STALL_CYCLES);
        assert_eq!(watch.step(&stalled, 2 * MIDI_STALL_CYCLES, true), HangStep::RescueFailed);
        assert_eq!(watch.step(&stalled, 3 * MIDI_STALL_CYCLES, false), HangStep::None, "gate shut");
        assert_eq!(watch.step(&stalled, 4 * MIDI_STALL_CYCLES, true), HangStep::None, "gate open again");
        assert!(watch.refusing(), "still refused");
        assert_eq!(watch.step(&stalled, 5 * MIDI_STALL_CYCLES, true), HangStep::None, "no second rescue");
    }

    /// Without a rescue, a gate cycle with the ring still at the trip position is no recovery.
    #[test]
    fn a_gate_cycle_after_a_trip_is_no_recovery() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_STALL_CYCLES, true), HangStep::Trip);
        assert_eq!(watch.step(&stalled, 2 * MIDI_STALL_CYCLES, false), HangStep::None);
        assert_eq!(watch.step(&stalled, 3 * MIDI_STALL_CYCLES, true), HangStep::None);
        assert!(watch.refusing());
    }

    /// A move of the read position while the gate is shut still counts as a recovery.
    #[test]
    fn a_move_during_a_shut_gate_is_a_recovery() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_STALL_CYCLES, true), HangStep::Trip);
        let moved = midi_watch_ram(true, 1, true);
        assert_eq!(watch.step(&moved, MIDI_STALL_CYCLES + 1, false), HangStep::Recovered);
        assert!(!watch.refusing());
    }

    /// A fresh watch, as after the OS went away, refuses nothing.
    #[test]
    fn a_reset_watch_refuses_nothing() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_STALL_CYCLES, true), HangStep::Trip);
        watch = MidiHangWatch::default();
        assert!(!watch.refusing());
    }

    fn look(now: u64, flow: FlowState, may_park: bool, rx_off: bool, outbox_empty: bool) -> ParkLook {
        ParkLook { now, flow, may_park, rx_off, drained: outbox_empty }
    }

    /// A flow queued behind a MIDI clock parks the clock once, and only that.
    #[test]
    fn a_queued_flow_on_a_midi_clock_parks_once() {
        let mut park = ClockPark::default();
        let queued = look(10, FlowState::Queued, true, false, false);
        assert_eq!(park.edge(queued), ParkEdge::Park);
        assert!(park.keeps_clock_parked(true));
        assert_eq!(park.edge(queued), ParkEdge::None, "already parked");
    }

    /// With an unknown layout (the relay not first) nothing is parked: the flow runs as before.
    #[test]
    fn an_unknown_layout_is_never_parked() {
        let mut park = ClockPark::default();
        assert_eq!(park.edge(look(10, FlowState::Queued, false, false, false)), ParkEdge::None);
        assert!(!park.keeps_clock_parked(true));
    }

    /// A running flow, an idle queue or an internal clock parks nothing.
    #[test]
    fn a_running_flow_an_empty_queue_or_an_internal_clock_parks_nothing() {
        let mut park = ClockPark::default();
        assert_eq!(park.edge(look(10, FlowState::Running, true, false, false)), ParkEdge::None, "running");
        assert_eq!(park.edge(look(10, FlowState::Idle, true, false, false)), ParkEdge::None, "no flow");
        assert_eq!(park.edge(look(10, FlowState::Queued, false, false, false)), ParkEdge::None, "internal clock");
        assert!(!park.parked);
    }

    /// A parked flow starts once the receiver is off the port and the outbox has drained, or at the timeout.
    #[test]
    fn a_parked_flow_waits_for_the_receiver_and_the_outbox_or_the_timeout() {
        let mut park = ClockPark::default();
        assert_eq!(park.edge(look(0, FlowState::Queued, true, false, false)), ParkEdge::Park);
        assert!(!park.flow_may_start(look(1, FlowState::Queued, true, false, true)), "receiver still on the port");
        assert!(!park.flow_may_start(look(1, FlowState::Queued, true, true, false)), "outbox not drained");
        assert!(park.flow_may_start(look(1, FlowState::Queued, true, true, true)), "receiver off and drained");
        assert!(park.flow_may_start(look(PARK_TIMEOUT_CYCLES, FlowState::Queued, true, false, false)), "timeout");
        assert!(park.flow_may_start(look(1, FlowState::Running, true, false, false)), "running: never held");
    }

    /// The park ends when the queue empties, whether the flow finished or failed (both leave nothing queued).
    #[test]
    fn the_park_ends_when_the_queue_empties() {
        let mut park = ClockPark::default();
        assert_eq!(park.edge(look(0, FlowState::Queued, true, false, false)), ParkEdge::Park);
        assert_eq!(park.edge(look(5, FlowState::Running, true, false, false)), ParkEdge::None, "the flow runs");
        assert!(park.keeps_clock_parked(true), "held while the flow runs");
        assert_eq!(park.edge(look(9, FlowState::Idle, true, true, true)), ParkEdge::Unpark, "the queue emptied");
        assert!(!park.keeps_clock_parked(false));
        assert_eq!(park.edge(look(10, FlowState::Idle, true, true, true)), ParkEdge::None);
    }

    /// A setup burst while a flow has the clock parked keeps the clock internal; otherwise it sends the
    /// host's clock.
    #[test]
    fn a_setup_burst_during_a_park_keeps_the_clock_internal() {
        let mut park = ClockPark::default();
        assert!(burst_clock(true, &park, false), "no park: the host's clock");
        assert_eq!(park.edge(look(0, FlowState::Queued, true, false, false)), ParkEdge::Park);
        assert!(!burst_clock(true, &park, true), "parked and busy: internal");
        assert_eq!(park.edge(look(1, FlowState::Idle, true, true, true)), ParkEdge::Unpark);
        assert!(burst_clock(true, &park, false), "unparked: the host's clock again");
    }

    /// A stall of a quarter second with entries pending refuses captures at once, without a trip.
    #[test]
    fn a_short_stall_refuses_captures_without_a_trip() {
        let mut watch = watch_after_a_dt1();
        let healthy = midi_watch_ram(false, 0, true);
        assert_eq!(watch.step(&healthy, 0, true), HangStep::None);
        assert_eq!(watch.step(&healthy, MIDI_REFUSE_CYCLES - 1, true), HangStep::None);
        assert!(!watch.refusing(), "not yet");
        assert_eq!(watch.step(&healthy, MIDI_REFUSE_CYCLES, true), HangStep::None);
        assert!(watch.refusing(), "refused at a quarter second");
        assert_eq!(watch.step(&healthy, 5 * MIDI_STALL_CYCLES, true), HangStep::None, "no trip without the shape");
        assert!(watch.refusing());
    }

    /// The refusal lifts as soon as the read position moves, and a trip follows the stall time as before.
    #[test]
    fn the_short_refusal_lifts_on_movement_and_the_trip_keeps_its_time() {
        let mut watch = watch_after_a_dt1();
        let stalled = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&stalled, 0, true), HangStep::None);
        assert_eq!(watch.step(&stalled, MIDI_REFUSE_CYCLES, true), HangStep::None);
        assert!(watch.refusing());
        let moved = midi_watch_ram(true, 1, true);
        assert_eq!(watch.step(&moved, MIDI_REFUSE_CYCLES + 1, true), HangStep::None);
        assert!(!watch.refusing(), "lifted by the move");
        let again = MIDI_REFUSE_CYCLES + 2;
        assert_eq!(watch.step(&stalled, again, true), HangStep::None, "a new stall starts");
        assert!(!watch.refusing(), "not yet refused");
        push_dt1(&mut watch, again);
        assert_eq!(watch.step(&stalled, again + MIDI_REFUSE_CYCLES, true), HangStep::None);
        assert!(watch.refusing(), "refused again after a quarter second");
        assert_eq!(watch.step(&stalled, again + MIDI_STALL_CYCLES, true), HangStep::Trip);
    }

    /// A `SysEx` being read (its body waits for its F7) is no stall.
    #[test]
    fn a_sysex_in_progress_is_no_stall() {
        let mut watch = watch_after_a_dt1();
        let mut ram = midi_watch_ram(false, 0, true);
        crate::synth_state::set_midi_ring_sysex(&mut ram, true);
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_eq!(watch.step(&ram, 2 * MIDI_REFUSE_CYCLES, true), HangStep::None);
        assert!(!watch.refusing());
        // Past a second the SysEx is no longer waited for: a ring wedged on a truncated SysEx is refused.
        assert_eq!(watch.step(&ram, SYSEX_REFUSE_CYCLES, true), HangStep::None);
        assert!(watch.refusing(), "refused once the SysEx has been waited for a second");
    }

    /// A watch with a clock-source `DT1` pushed at cycle 0, before the stalls the tests make.
    fn watch_after_a_dt1() -> MidiHangWatch {
        let mut watch = MidiHangWatch::default();
        push_dt1(&mut watch, 0);
        watch
    }

    /// Records a clock-source `DT1` pushed at cycle `at` while the ring's write was at its start, where
    /// `midi_watch_ram` puts the DT1.
    fn push_dt1(watch: &mut MidiHangWatch, at: u64) {
        watch.clock_dt1_at = Some(at);
        watch.clock_dt1_write = Some(crate::synth_state::MIDI_RING_START_VA);
    }

    /// A healthy synth on its internal clock leaves the list in the hang's unsubscribed shape, but no
    /// clock-source `DT1` was pushed since the ring last moved: the stall is no hang, so nothing trips,
    /// relinks or drains.
    #[test]
    fn a_stall_without_a_clock_dt1_since_the_ring_moved_is_no_hang() {
        let mut ram = midi_watch_ram(true, 0, true);
        let mut watch = MidiHangWatch::default();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_eq!(watch.step(&ram, 3 * MIDI_STALL_CYCLES, true), HangStep::None, "no trip");
        assert!(!watch.tripped, "not tripped");
        let before = ram.clone();
        assert_eq!(watch.rescue(&mut ram, 3 * MIDI_STALL_CYCLES, true), RescueStep::None);
        assert_eq!(ram, before, "RAM untouched");
    }

    /// A clock-source `DT1` pushed after the ring last moved makes the same stall a hang: it trips.
    #[test]
    fn a_clock_dt1_pushed_during_the_stall_trips_the_hang() {
        let ram = midi_watch_ram(true, 0, true);
        let mut watch = MidiHangWatch::default();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        push_dt1(&mut watch, 1);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES + 1, true), HangStep::Trip, "the DT1 is 3 s old");
    }

    /// A hang that leaves the `SysEx` byte set trips on the list's shape alone, with a clock `DT1` pushed.
    #[test]
    fn a_hang_with_the_sysex_byte_set_trips_on_the_list_shape() {
        let mut ram = midi_watch_ram(true, 0, true);
        crate::synth_state::set_midi_ring_sysex(&mut ram, true);
        let mut watch = MidiHangWatch::default();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        push_dt1(&mut watch, 1);
        assert_eq!(watch.step(&ram, MIDI_STALL_CYCLES + 1, true), HangStep::Trip, "the DT1 is 3 s old");
    }

    /// A clock `DT1` pushed into a stall that is already three seconds long is not a hang at once: the DT1
    /// must stand unread for the stall time too, and then the watch trips.
    #[test]
    fn a_dt1_pushed_into_a_long_stall_trips_only_once_it_has_stood_unread() {
        let ram = midi_watch_ram(true, 0, true);
        let mut watch = MidiHangWatch::default();
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        let pushed = 3 * MIDI_STALL_CYCLES;
        push_dt1(&mut watch, pushed);
        assert_eq!(watch.step(&ram, pushed, true), HangStep::None, "the DT1 is new");
        assert_eq!(watch.step(&ram, pushed + MIDI_STALL_CYCLES - 1, true), HangStep::None, "not yet 3 s unread");
        assert_eq!(watch.step(&ram, pushed + MIDI_STALL_CYCLES, true), HangStep::Trip, "3 s unread");
    }

    /// The `DT1`'s own read can move the ring just before its broadcast hangs: the read on its entries
    /// trips a stall after it, however long after its push the read came.
    #[test]
    fn a_dt1_read_as_the_last_move_trips_a_later_stall() {
        let mut watch = MidiHangWatch::default();
        let first = midi_watch_ram(true, 0, true);
        assert_eq!(watch.step(&first, 0, true), HangStep::None);
        push_dt1(&mut watch, 0);
        let moved = midi_watch_ram(true, 1, true);
        assert_eq!(watch.step(&moved, 1, true), HangStep::None, "the DT1's read moves the ring");
        assert_eq!(watch.step(&moved, 1 + MIDI_STALL_CYCLES, true), HangStep::Trip, "3 s stall after the read");
    }

    /// A `DT1` the ring read more than a second after its push, and then left stuck, still trips.
    #[test]
    fn a_dt1_read_long_after_its_push_still_trips_when_stuck() {
        let mut watch = MidiHangWatch::default();
        push_dt1(&mut watch, 0);
        assert_eq!(watch.step(&midi_watch_ram(true, 0, true), 0, true), HangStep::None);
        let read_at = 2 * CPU_HZ;
        let moved = midi_watch_ram(true, 1, true);
        assert_eq!(watch.step(&moved, read_at, true), HangStep::None, "the DT1 is read two seconds after its push");
        assert_eq!(watch.step(&moved, read_at + MIDI_STALL_CYCLES, true), HangStep::Trip, "stuck on its entries");
    }

    /// A `DT1` the ring has read past its last body entry is no hang, however long the stall.
    #[test]
    fn a_dt1_read_past_its_last_body_entry_is_no_hang() {
        let mut watch = MidiHangWatch::default();
        push_dt1(&mut watch, 0);
        let passed = midi_watch_ram(true, 6, true);
        assert_eq!(watch.step(&passed, 0, true), HangStep::None);
        assert_eq!(watch.step(&passed, 3 * MIDI_STALL_CYCLES, true), HangStep::None, "no trip");
        assert!(!watch.tripped, "not tripped");
    }

    /// A `DT1` not yet written into the ring is no hang, however long the stall.
    #[test]
    fn a_dt1_not_yet_written_is_no_hang() {
        let mut ram = crate::synth_state::hung_midi_ram();
        crate::synth_state::set_midi_ring(&mut ram, 0, true);
        let mut watch = MidiHangWatch::default();
        push_dt1(&mut watch, 0);
        assert_eq!(watch.step(&ram, 0, true), HangStep::None);
        assert_eq!(watch.step(&ram, 3 * MIDI_STALL_CYCLES, true), HangStep::None, "no trip");
        assert!(!watch.tripped, "not tripped");
    }

    /// Pumping a clock-source `DT1` into the guest records the cycle it was pushed at.
    #[test]
    fn pumping_a_clock_dt1_records_its_cycle() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        let mut card = CardSync::new(CardMode::VSynth);
        let shared = Shared::new(0, 4096);
        card.outbox.push(crate::controllers::clock_source_message(false));
        m.cycles = 42;
        card.pump(&mut m, &shared);
        assert_eq!(card.clock_dt1_at, Some(42));
    }

    /// Pumping a clock-source `DT1` records the guest ring's write position with its cycle.
    #[test]
    fn pumping_a_clock_dt1_records_the_ring_write() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = crate::synth_state::healthy_midi_ram();
        let mut card = CardSync::new(CardMode::VSynth);
        let shared = Shared::new(0, 4096);
        card.outbox.push(crate::controllers::clock_source_message(false));
        m.cycles = 42;
        card.pump(&mut m, &shared);
        assert_eq!(card.clock_dt1_write, Some(crate::synth_state::MIDI_RING_START_VA));
    }

    /// The hung listener list with a clock-source `DT1` in the ring (entry 1), as the card leaves it.
    fn hung_with_dt1() -> Vec<u8> {
        let mut ram = synth_state::hung_midi_ram();
        synth_state::put_clock_dt1(&mut ram, 1);
        ram
    }

    /// `hung_with_dt1`, with the read on the entry before the DT1 and one entry pending: a trip is judged on it.
    fn hung_pending_with_dt1() -> Vec<u8> {
        let mut ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut ram, 0, true);
        ram
    }

    /// Tripped on a hang with entries pending, with the given input state at the trip pass. The read is
    /// before the DT1 (Unread), so the trip drains.
    fn tripped_watch(ram: &mut [u8]) -> (MidiHangWatch, u64) {
        synth_state::set_midi_ring(ram, 0, true);
        let mut watch = watch_after_a_dt1();
        assert_eq!(watch.step(ram, 0, true), HangStep::None);
        let trip = MIDI_STALL_CYCLES;
        assert_eq!(watch.step(ram, trip, true), HangStep::Trip);
        (watch, trip)
    }

    /// Idle at the trip: the backlog is drained and the receiver relinked in one pass.
    #[test]
    fn idle_at_the_trip_drains_and_relinks_in_one_call() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        assert_eq!(watch.rescue(&mut ram, trip, true), RescueStep::Drained);
        let ring = synth_state::midi_ring(&ram).expect("the ring is known");
        assert_eq!(ring.read, ring.write, "the backlog is dropped");
        assert_eq!(synth_state::clock_rx_subscribed(&ram), Some(false), "the receiver is relinked");
        assert_eq!(watch.held, Some(ring.write), "held at the drained position");
        assert_eq!(watch.rescue(&mut ram, trip + 1, true), RescueStep::None, "nothing is left to do");
    }

    /// Busy at the trip: nothing is touched until the input is idle, and the hang stays refused.
    #[test]
    fn busy_at_the_trip_leaves_the_hang_untouched_until_idle() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        let before = ram.clone();
        assert_eq!(watch.rescue(&mut ram, trip, false), RescueStep::None);
        assert_eq!(ram, before, "no drain, no relink");
        assert!(watch.refusing(), "captures stay refused");
        assert_eq!(watch.rescue(&mut ram, trip + 1, true), RescueStep::Drained, "drained once idle");
        assert_eq!(synth_state::clock_rx_subscribed(&ram), Some(false));
    }

    /// Still busy after `DRAIN_WAIT`: the receiver is relinked without a drain, the backlog left unread.
    #[test]
    fn still_busy_after_two_seconds_relinks_without_a_drain() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        let read_before = synth_state::midi_ring(&ram).expect("the ring is known").read;
        assert_eq!(watch.rescue(&mut ram, trip + DRAIN_WAIT - 1, false), RescueStep::None);
        assert_eq!(watch.rescue(&mut ram, trip + DRAIN_WAIT, false), RescueStep::Relinked);
        assert_eq!(synth_state::clock_rx_subscribed(&ram), Some(false), "relinked");
        assert_eq!(synth_state::midi_ring(&ram).expect("the ring is known").read, read_before, "not drained");
    }

    /// Resuming after a drain re-sends the kept controller setup and resets every channel's CC 123.
    #[test]
    fn resuming_after_a_drain_resends_the_kept_setup_and_resets_the_channels() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        let mut card = CardSync::new(CardMode::VSynth);
        card.outbox.push(vec![0xF0, 1, 0xF7]);
        card.keep = vec![vec![0xB0, 0x10, 0x01]];
        resume_after_drain(&mut m, &mut card);
        assert!(card.keep.contains(&vec![0xB0, 0x10, 0x01]), "the kept setup stays");
        assert!(card.outbox.contains(&[0xB0, 0x10, 0x01]), "and is sent again");
        for ch in 0..16u8 {
            assert!(card.outbox.contains(&[0xB0 | ch, 123, 0]), "CC 123 on channel {ch}");
        }
    }

    /// A look that has not answered in ten seconds of wall time is dropped, and the state is left as
    /// it is (as an unreadable one would be).
    #[test]
    fn the_restore_peek_gives_up_after_ten_seconds() {
        let (tx, rx) = mpsc::channel::<Restored>();
        let t0 = Instant::now();
        let mut peek = RestorePeek {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            handle: None,
            started: t0,
            gave_up_after: None,
        };
        assert_eq!(peek.poll_at(t0 + Duration::from_secs(9)), None);
        assert_eq!(peek.poll_at(t0 + Duration::from_secs(10)), Some(Restored::Elsewhere));
        assert_eq!(peek.gave_up_after, Some(Duration::from_secs(10)));
        drop(tx);
    }

    /// A look whose thread never answers is given up without waiting for the thread: the worker
    /// keeps the handle for its exit, and captures stop being held busy for the look.
    #[test]
    fn a_look_that_never_answers_is_abandoned_without_blocking() {
        let (release, released) = mpsc::channel::<()>();
        let (_answers, rx) = mpsc::channel::<Restored>();
        let t0 = Instant::now();
        let handle = std::thread::spawn(move || {
            let _ = released.recv();
        });
        let mut peek = Some(RestorePeek {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            handle: Some(handle),
            started: t0,
            gave_up_after: None,
        });
        assert!(flow_or_peek_busy(false, peek.as_ref()), "a look in progress holds captures");
        let mut abandoned = Vec::new();
        let begun = Instant::now();
        assert_eq!(settle_peek(&mut peek, t0 + PEEK_GIVE_UP, &mut abandoned), Some(Restored::Elsewhere));
        assert!(begun.elapsed() < Duration::from_millis(100), "the worker does not wait for the thread");
        assert!(peek.is_none(), "the look is gone");
        assert!(!flow_or_peek_busy(false, peek.as_ref()), "captures and preset reads are answered again");
        assert_eq!(abandoned.len(), 1, "its thread is kept for the worker's exit");
        assert_eq!(abandoned[0].0, Duration::from_secs(10), "the measured time it ran");
        release.send(()).ok();
        for (_, handle) in abandoned {
            let _ = handle.join();
        }
    }

    /// The threads of given-up looks are joined when the stack unwinds too, not only at a normal exit.
    #[test]
    fn abandoned_looks_are_joined_as_the_worker_unwinds() {
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut looks = AbandonedLooks::default();
            looks.0.push((Duration::ZERO, std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                flag.store(true, Ordering::Relaxed);
            })));
            panic!("the worker unwinds");
        }));
        assert!(unwound.is_err());
        assert!(done.load(Ordering::Relaxed), "the abandoned thread finished before the unwind went on");
    }

    /// A trip on a DT1 the read is on (`AtRead`) only relinks the receiver, at once: the backlog is not
    /// drained, no CC 123 is sent and nothing is re-queued, while the input is busy.
    #[test]
    fn an_at_read_trip_only_relinks_at_once() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 3, true);
        let read = synth_state::midi_ring(&m.board.xt_ram).map(|r| r.read);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.tripped, "tripped");
        assert!(!synth_state::midi_list_hang_shape(&m.board.xt_ram), "relinked at once");
        assert!(card.outbox.is_empty(), "no CC 123 and no clock source");
        assert!(card.keep.is_empty(), "nothing re-queued");
        m.cycles = MIDI_STALL_CYCLES + DRAIN_WAIT;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert_eq!(synth_state::midi_ring(&m.board.xt_ram).map(|r| r.read), read, "the backlog is not drained");
        assert!(card.outbox.is_empty(), "still nothing sent");
    }

    /// A DT1 the read has taken through its last body entry, the ring then idle a long spell, and an entry
    /// queued and left unread: the stall trips relink-only, even with the input idle, and never drains.
    #[test]
    fn an_at_read_trip_after_an_idle_spell_only_relinks() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 4, false);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = 0;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        for k in 0..=6u64 {
            m.cycles = k * MIDI_STALL_CYCLES;
            guard.watch(&mut m, &mut card, &shared, false, true);
        }
        synth_state::set_midi_ring(&mut m.board.xt_ram, 4, true);
        m.cycles = 6 * MIDI_STALL_CYCLES + 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!guard.hang.tripped, "not yet: the entry has only just arrived");
        m.cycles = 7 * MIDI_STALL_CYCLES + 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.tripped, "tripped");
        assert!(!synth_state::midi_list_hang_shape(&m.board.xt_ram), "relinked");
        assert_eq!(
            synth_state::midi_ring(&m.board.xt_ram).map(|r| r.read),
            Some(synth_state::MIDI_RING_START_VA + 4 * 4),
            "the backlog is not drained"
        );
        assert!(card.outbox.is_empty(), "no CC 123 and no clock source");
        assert!(card.keep.is_empty(), "nothing re-queued");
    }

    /// A relink leaves the receiver linked with its flag clear, so no clock-source DT1 goes out until the
    /// ring moves: the clock source then follows the unlink at the recovery.
    #[test]
    fn the_clock_source_waits_for_the_recovery_after_a_relink() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 0, true);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES + DRAIN_WAIT;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert_eq!(synth_state::clock_rx_subscribed(&m.board.xt_ram), Some(false), "relinked with the flag clear");
        assert!(!card.outbox.contains(&crate::controllers::clock_source_message(false)), "no clock source yet");
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(synth_state::midi_list_hang_shape(&m.board.xt_ram), "unlinked again at the recovery");
        assert!(card.outbox.contains(&crate::controllers::clock_source_message(false)), "the clock source goes out");
    }

    /// A drain rescue (the input idle) re-queues the kept setup but not the clock source: the receiver is
    /// relinked with its flag clear, and the clock source goes out only at the recovery.
    #[test]
    fn a_drain_leaves_the_clock_source_to_the_recovery() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 0, true);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.keep = vec![crate::controllers::clock_source_message(false)];
        card.reply_until = 0;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.tripped, "tripped");
        assert_eq!(synth_state::clock_rx_subscribed(&m.board.xt_ram), Some(false), "relinked with the flag clear");
        assert!(!card.outbox.contains(&crate::controllers::clock_source_message(false)), "no clock source yet");
        synth_state::set_midi_ring(&mut m.board.xt_ram, 2, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(card.outbox.contains(&crate::controllers::clock_source_message(false)), "the clock source goes out");
    }

    /// A hang shape that returns after a relink, with the ring still at the held read, is relinked again,
    /// up to three times; after that the rescue fails.
    #[test]
    fn a_relink_undone_while_the_ring_is_held_is_relinked_up_to_three_times() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 0, true);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        let undo = |m: &mut Machine| {
            m.board.xt_ram = hung_with_dt1();
            synth_state::set_midi_ring(&mut m.board.xt_ram, 0, true);
        };
        let first = MIDI_STALL_CYCLES + DRAIN_WAIT;
        m.cycles = first;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!synth_state::midi_list_hang_shape(&m.board.xt_ram), "relinked");
        for k in 1..=3 {
            undo(&mut m);
            m.cycles = first + k;
            guard.watch(&mut m, &mut card, &shared, false, true);
            assert!(!synth_state::midi_list_hang_shape(&m.board.xt_ram), "relinked again, number {k}");
        }
        undo(&mut m);
        m.cycles = first + 4;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(synth_state::midi_list_hang_shape(&m.board.xt_ram), "not relinked a fourth time");
        m.cycles = first + 3 + MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.failed, "the rescue fails");
    }

    /// A trip clears the CC 123 owed by an earlier drain-less relink: the relink-only rescue that follows
    /// sends none.
    #[test]
    fn a_trip_clears_the_notes_off_an_earlier_relink_owed() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard { notes_off_at_recovery: true, ..MidiGuard::default() };
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.relink_only, "an AtRead trip");
        card.outbox.push(vec![0xF0, 0x7E, 0xF7]);
        synth_state::set_midi_ring(&mut m.board.xt_ram, 2, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!card.outbox.contains(&[0xB0, 123, 0]), "no notes-off owed by the earlier relink");
    }

    /// A busy drain-less relink of the trip on `ram`'s unread DT1, at `DRAIN_WAIT`: the state a relink holds.
    fn drain_less_relink(ram: Vec<u8>) -> (Machine, CardSync, Shared, MidiGuard) {
        drain_less_relink_queued(ram, Vec::new())
    }

    /// `drain_less_relink`, with `queued` waiting in the outbox before the trip.
    fn drain_less_relink_queued(
        ram: Vec<u8>,
        queued: Vec<Vec<u8>>,
    ) -> (Machine, CardSync, Shared, MidiGuard) {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = ram;
        let mut card = CardSync::new(CardMode::VSynth);
        for msg in queued {
            card.outbox.push(msg);
        }
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES + DRAIN_WAIT;
        guard.watch(&mut m, &mut card, &shared, false, true);
        (m, card, shared, guard)
    }

    /// From the relink on, the clock is held: settle, park and the pump queue no clock-source DT1, and a
    /// clock-source DT1 already queued is not sent.
    #[test]
    fn a_held_clock_sends_no_clock_source_from_settle_park_or_pump() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = synth_state::midi_ram(&[synth_state::MIDI_RELAY_NODE_VA]);
        let shared = Shared::new(0, 4096);
        let flows = FlowRunner::new();
        let mut card = CardSync::new(CardMode::VSynth);
        let mut guard = MidiGuard::default();
        card.clock_hold = true;
        card.set_clock_source(&mut m, true);
        assert!(card.outbox.is_empty(), "set_clock_source sends nothing while held");
        guard.clock_sent = Some(false);
        guard.settle(&mut m, &mut card, &flows, &shared, true, true);
        assert!(card.outbox.is_empty(), "settle sends nothing while held");
        assert_eq!(guard.clock_sent, Some(false), "settle records nothing sent");
        let mut queued = FlowRunner::new();
        queued.submit_leave_restored(Restored::OnDisk);
        guard.clock_sent = Some(true);
        guard.park(&mut m, &mut card, &shared, &queued);
        assert!(!card.outbox.contains(&crate::controllers::clock_source_message(false)), "no park while held");
        card.outbox.push(crate::controllers::clock_source_message(true));
        card.pump(&mut m, &shared);
        assert_eq!(card.clock_dt1_at, None, "the pump sends no clock-source DT1");
    }

    /// The control for the park test: the same relay-alone list parks the clock when it is not held.
    #[test]
    fn park_parks_the_clock_when_not_held() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = synth_state::midi_ram(&[synth_state::MIDI_RELAY_NODE_VA]);
        let shared = Shared::new(0, 4096);

        let mut card = CardSync::new(CardMode::VSynth);
        let mut guard = MidiGuard::default();
        let mut queued = FlowRunner::new();
        queued.submit_leave_restored(Restored::OnDisk);
        guard.clock_sent = Some(true);
        guard.park(&mut m, &mut card, &shared, &queued);
        assert!(card.outbox.contains(&crate::controllers::clock_source_message(false)), "parked");
    }

    /// A clock-source DT1 queued before the relink is dropped at the relink.
    #[test]
    fn a_queued_clock_source_message_is_dropped_at_the_relink() {
        let queued = crate::controllers::clock_source_message(true);
        let (_m, card, _shared, _guard) =
            drain_less_relink_queued(hung_pending_with_dt1(), vec![queued.clone()]);
        assert!(!card.outbox.contains(&queued), "dropped at the relink");
    }

    /// A clock = MIDI DT1 in the unread span is rewritten to the internal value, with its checksum, at a
    /// relink without a drain.
    #[test]
    fn a_clock_midi_dt1_in_the_unread_span_is_rewritten_at_a_relink_without_a_drain() {
        let mut ram = hung_with_dt1();
        synth_state::put_dt1_at(&mut ram, 6, &crate::controllers::clock_source_message(true));
        synth_state::set_midi_ring_span(&mut ram, 0, 7);
        let (m, _card, _shared, _guard) = drain_less_relink(ram);
        assert_eq!(
            synth_state::ring_dt1_bytes(&m.board.xt_ram, 6),
            crate::controllers::clock_source_message(false),
            "rewritten to internal"
        );
    }

    /// The same rewrite at a relink-only trip, the read on a clock = MIDI DT1's first entry.
    #[test]
    fn a_clock_midi_dt1_in_the_unread_span_is_rewritten_at_a_relink_only_trip() {
        let mut ram = synth_state::hung_midi_ram();
        synth_state::put_dt1_at(&mut ram, 1, &crate::controllers::clock_source_message(true));
        synth_state::set_midi_ring_span(&mut ram, 1, 5);
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = ram;
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.relink_only, "an AtRead trip");
        assert_eq!(
            synth_state::ring_dt1_bytes(&m.board.xt_ram, 1),
            crate::controllers::clock_source_message(false),
            "rewritten to internal"
        );
    }

    /// A clock = MIDI DT1 that lands in the ring after the relink is rewritten on the next pass.
    #[test]
    fn a_clock_midi_dt1_that_lands_after_the_relink_is_rewritten_on_the_next_pass() {
        let (mut m, mut card, shared, mut guard) = drain_less_relink(hung_pending_with_dt1());
        synth_state::put_dt1_at(&mut m.board.xt_ram, 8, &crate::controllers::clock_source_message(true));
        synth_state::set_midi_ring_span(&mut m.board.xt_ram, 0, 9);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert_eq!(
            synth_state::ring_dt1_bytes(&m.board.xt_ram, 8),
            crate::controllers::clock_source_message(false),
            "rewritten on the next pass"
        );
    }

    /// A refused unlink on a list that is not linked behind the relay with its flag clear releases the hold
    /// at once, and the host's clock goes out.
    #[test]
    fn a_refused_unlink_off_the_flag_zero_link_releases_the_hold_at_once() {
        let (mut m, mut card, shared, mut guard) = drain_less_relink(hung_pending_with_dt1());
        synth_state::set_clock_rx_subscribed(&mut m.board.xt_ram, 1);
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!card.clock_hold, "released at once");
        assert_eq!(
            card.outbox
                .count(&crate::controllers::clock_source_message(false)),
            1,
            "the host's clock goes out once"
        );
    }

    /// A refused unlink with the layout unknown keeps the clock held, retries on each pass, and releases after
    /// five seconds of guest time; a file clock DT1 held at the head goes out by then. Recovery cannot read the
    /// ring on an unknown layout, so the refusal is set as recovery records it.
    #[test]
    fn a_refused_unlink_with_an_unknown_layout_keeps_the_hold_until_five_seconds() {
        let (mut m, mut card, shared, mut guard) = drain_less_relink(hung_pending_with_dt1());
        let file_clock = crate::controllers::clock_source_message(true);
        card.outbox.push_file(vec![file_clock.clone()]);
        synth_state::break_midi_layout(&mut m.board.xt_ram);
        let refused = m.cycles + 1;
        guard.unlink_refused_at = Some(refused);
        m.cycles = refused;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(card.clock_hold, "held while the layout is unknown");
        m.cycles = refused + 5 * CPU_HZ - 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        card.pump(&mut m, &shared);
        assert!(card.clock_hold, "still held before five seconds");
        assert!(
            card.outbox.contains(&file_clock),
            "the file clock waits at the head"
        );
        m.cycles = refused + 5 * CPU_HZ;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!card.clock_hold, "released at five seconds");
        assert_eq!(
            card.outbox
                .count(&crate::controllers::clock_source_message(false)),
            1,
            "the host's clock goes out once"
        );
        for _ in 0..4 {
            m.cycles += CPU_HZ;
            card.pump(&mut m, &shared);
        }
        assert!(
            !card.outbox.contains(&file_clock),
            "the file clock goes out after the release"
        );
    }

    /// A good unlink at recovery releases the hold and sends the host's clock.
    #[test]
    fn recovered_after_a_good_unlink_releases_the_hold_and_sends_the_host_clock() {
        let (mut m, mut card, shared, mut guard) = drain_less_relink(hung_pending_with_dt1());
        assert!(card.clock_hold, "held from the relink");
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!card.clock_hold, "released by the unlink");
        assert_eq!(
            card.outbox
                .count(&crate::controllers::clock_source_message(false)),
            1,
            "the host's clock goes out once"
        );
    }

    /// A DT1 with `address` and `data`, as a System bulk or a parameter write sends it (checksum left zero).
    fn dt1_to(address: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut msg = vec![0xF0, 0x41, 0x10, 0x00, 0x53, 0x12];
        msg.extend_from_slice(&address);
        msg.extend_from_slice(data);
        msg.extend_from_slice(&[0x00, 0xF7]);
        msg
    }

    /// A file's clock-source DT1 queued while the clock is held waits at the outbox head, and goes out once
    /// the hold is released.
    #[test]
    fn a_file_clock_dt1_waits_at_the_head_while_held_and_goes_out_after_the_release() {
        let (mut m, mut card, shared, mut guard) = drain_less_relink(hung_pending_with_dt1());
        let file_clock = crate::controllers::clock_source_message(true);
        card.outbox.push_file(vec![file_clock.clone()]);
        for _ in 0..3 {
            m.cycles += CPU_HZ;
            card.pump(&mut m, &shared);
        }
        assert!(
            card.outbox.contains(&file_clock),
            "waits at the head while held"
        );
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(!card.clock_hold, "released by the unlink");
        // The held message goes first, and the host's clock stays queued behind it, so the host's clock is what
        // stays applied.
        let host_clock = crate::controllers::clock_source_message(false);
        m.cycles += CPU_HZ;
        card.pump(&mut m, &shared);
        assert!(
            !card.outbox.contains(&file_clock),
            "the held message goes first"
        );
        assert_eq!(
            card.outbox.count(&host_clock),
            1,
            "the host's clock waits behind it"
        );
        for _ in 0..20 {
            m.cycles += CPU_HZ;
            card.pump(&mut m, &shared);
        }
        assert!(
            !card.outbox.contains(&host_clock),
            "the host's clock goes out last"
        );
    }

    /// A System bulk DT1 whose range covers the clock-source address waits at the head while held, as a file message.
    #[test]
    fn a_system_bulk_dt1_covering_the_clock_address_waits_while_held() {
        let (mut m, mut card, shared, _guard) = drain_less_relink(hung_pending_with_dt1());
        let bulk = dt1_to([0x02, 0x00, 0x00, 0x00], &[0; 9]);
        card.outbox.push_file(vec![bulk.clone()]);
        m.cycles += CPU_HZ;
        card.pump(&mut m, &shared);
        assert!(card.outbox.contains(&bulk), "covers 02 00 00 08: held");
    }

    /// A System bulk DT1 that stops short of the clock-source address is sent while held.
    #[test]
    fn a_system_bulk_dt1_short_of_the_clock_address_is_sent_while_held() {
        let (mut m, mut card, shared, _guard) = drain_less_relink(hung_pending_with_dt1());
        let bulk = dt1_to([0x02, 0x00, 0x00, 0x00], &[0; 8]);
        card.outbox.push_file(vec![bulk.clone()]);
        m.cycles += CPU_HZ;
        card.pump(&mut m, &shared);
        assert!(
            !card.outbox.contains(&bulk),
            "does not cover 02 00 00 08: sent"
        );
    }

    /// The hold starts at the trip: a clock-source DT1 queued during the drain wait is never pushed before
    /// the busy relink.
    #[test]
    fn a_clock_dt1_queued_during_the_drain_wait_is_never_pushed() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_pending_with_dt1();
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(card.clock_hold, "held from the trip");
        card.outbox
            .push(crate::controllers::clock_source_message(true));
        card.clock_dt1_at = None;
        m.cycles = MIDI_STALL_CYCLES + 1;
        card.pump(&mut m, &shared);
        assert_eq!(card.clock_dt1_at, None, "not pushed while the relink waits");
        m.cycles = MIDI_STALL_CYCLES + DRAIN_WAIT;
        guard.watch(&mut m, &mut card, &shared, false, true);
        card.pump(&mut m, &shared);
        assert_eq!(card.clock_dt1_at, None, "not pushed by the relink either");
    }

    /// A relink without a drain (the backlog left unread) also sends CC 123 on every channel, so a note
    /// whose note-off was lost when the ring was full cannot stick.
    #[test]
    fn a_relink_without_a_drain_sends_all_notes_off_once_the_ring_moves() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = hung_with_dt1();
        synth_state::set_midi_ring(&mut m.board.xt_ram, 0, true);
        let mut card = CardSync::new(CardMode::VSynth);
        card.clock_dt1_at = Some(0);
        card.clock_dt1_write = Some(synth_state::MIDI_RING_START_VA);
        card.reply_until = u64::MAX;
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard::default();
        m.cycles = 0;
        guard.watch(&mut m, &mut card, &shared, false, true);
        m.cycles = MIDI_STALL_CYCLES;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert!(guard.hang.tripped, "tripped");
        m.cycles = MIDI_STALL_CYCLES + DRAIN_WAIT;
        guard.watch(&mut m, &mut card, &shared, false, true);
        assert_eq!(synth_state::clock_rx_subscribed(&m.board.xt_ram), Some(false), "relinked without a drain");
        assert!(!card.outbox.contains(&[0xB0, 123, 0]), "no CC 123 while the ring is still held");
        // A backlog is waiting when the MIDI task runs again: the notes-off burst goes out behind it.
        card.outbox.push(vec![0xF0, 0x7E, 0xF7]);
        synth_state::set_midi_ring(&mut m.board.xt_ram, 1, true);
        m.cycles += 1;
        guard.watch(&mut m, &mut card, &shared, false, true);
        for ch in 0..16u8 {
            assert!(card.outbox.contains(&[0xB0 | ch, 123, 0]), "CC 123 on channel {ch}");
        }
    }

    /// A flow that ends unparks the clock at the top of the next pass, so a flow queued in that pass
    /// (or the one after) is parked again with a fresh timer, not started on the stale one.
    #[test]
    fn a_flow_queued_after_an_unpark_is_parked_again_with_a_fresh_timer() {
        let mut park = ClockPark::default();
        assert_eq!(park.edge(look(0, FlowState::Queued, true, false, false)), ParkEdge::Park);
        let long = PARK_TIMEOUT_CYCLES * 3;
        assert_eq!(park.edge(look(long, FlowState::Running, true, false, false)), ParkEdge::None);
        assert_eq!(park.unpark_if_idle(look(long + 1, FlowState::Idle, true, false, false)), ParkEdge::Unpark);
        assert_eq!(park.edge(look(long + 1, FlowState::Queued, true, false, false)), ParkEdge::Park, "parked again");
        assert!(!park.flow_may_start(look(long + 1, FlowState::Queued, true, false, false)), "waits for the receiver");
        assert!(park.flow_may_start(look(long + 1 + PARK_TIMEOUT_CYCLES, FlowState::Queued, true, false, false)));
    }

    /// A stall with the gate shut for a load is refused at once, and never tripped while the gate is shut.
    #[test]
    fn a_stall_with_the_gate_shut_is_refused_but_not_tripped() {
        let ram = midi_watch_ram(true, 0, true);
        let mut watch = watch_after_a_dt1();
        assert_eq!(watch.step(&ram, 0, false), HangStep::None);
        assert_eq!(watch.step(&ram, MIDI_REFUSE_CYCLES, false), HangStep::None);
        assert!(watch.refusing(), "refused while the gate is shut");
        assert_eq!(watch.step(&ram, 10 * MIDI_STALL_CYCLES, false), HangStep::None);
        assert!(!watch.tripped, "no trip while the gate is shut");
    }

    /// A parked flow starts only once the guest MIDI ring is empty as well as the outbox (the receiver
    /// is off the port): unread entries in the ring hold it, and it starts when they are read.
    #[test]
    fn a_parked_flow_waits_for_the_guest_midi_ring_to_empty() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = synth_state::midi_ram(&[synth_state::MIDI_RELAY_NODE_VA]);
        let mut card = CardSync::new(CardMode::VSynth);
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard { clock_sent: Some(true), ..MidiGuard::default() };
        let mut flows = FlowRunner::new();
        flows.submit_leave_restored(Restored::OnDisk);
        guard.park(&mut m, &mut card, &shared, &flows);
        assert!(guard.park.parked);
        let mut at = 0;
        while !card.outbox.is_empty() {
            at += 1 << 40;
            card.outbox.due(at);
        }
        synth_state::set_midi_ring(&mut m.board.xt_ram, 3, true);
        assert!(!guard.may_start(&m, &card, &flows), "the outbox is empty but the ring is not");
        synth_state::set_midi_ring(&mut m.board.xt_ram, 4, false);
        assert!(guard.may_start(&m, &card, &flows), "the ring is read");
    }

    /// A flow queued while the list is the relay alone and the clock-1 DT1 is still queued (right after
    /// an unpark) is parked, through the same `MidiGuard::park` that `play` calls.
    #[test]
    fn a_flow_queued_on_the_relay_alone_right_after_an_unpark_is_parked() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        m.board.xt_ram = synth_state::midi_ram(&[synth_state::MIDI_RELAY_NODE_VA]);
        let mut card = CardSync::new(CardMode::VSynth);
        let shared = Shared::new(0, 4096);
        let mut guard = MidiGuard { clock_sent: Some(true), ..MidiGuard::default() };
        let mut flows = FlowRunner::new();
        flows.submit_leave_restored(Restored::OnDisk);
        guard.park(&mut m, &mut card, &shared, &flows);
        assert!(guard.park.parked, "parked although the receiver is not yet on the port");
        assert_eq!(guard.clock_sent, Some(false), "the internal clock is queued");
    }

    /// The play loop's rotation of the MIDI-in head waits while the guest's MIDI ring holds entries, and
    /// runs once it reads empty.
    #[test]
    fn the_loop_rotates_the_midi_head_only_once_the_guest_ring_is_read_empty() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        let shared = Shared::new(0, 4096);
        let flows = FlowRunner::new();
        let mut card = CardSync::new(CardMode::VSynth);
        let mut guard = MidiGuard::default();
        let receiver_first = [synth_state::CLOCK_RX_NODE_VA, synth_state::MIDI_RELAY_NODE_VA];
        m.board.xt_ram = synth_state::midi_ram(&receiver_first);
        synth_state::set_midi_ring(&mut m.board.xt_ram, 3, true);
        guard.settle(&mut m, &mut card, &flows, &shared, false, true);
        assert!(!synth_state::midi_relay_head(&m.board.xt_ram), "entries queued: the head is left alone");
        synth_state::set_midi_ring(&mut m.board.xt_ram, 4, false);
        guard.settle(&mut m, &mut card, &flows, &shared, false, true);
        assert!(synth_state::midi_relay_head(&m.board.xt_ram), "read empty: the relay goes back to the head");
    }

    /// Past the drain deadline the receiver is relinked even while a `SysEx` arrives: only the list's shape
    /// is needed for that.
    #[test]
    fn the_deadline_relink_ignores_a_sysex_arriving_at_that_moment() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        synth_state::set_midi_ring_sysex(&mut ram, true);
        assert_eq!(watch.rescue(&mut ram, trip + DRAIN_WAIT, false), RescueStep::Relinked);
        assert_eq!(synth_state::clock_rx_subscribed(&ram), Some(false), "relinked");
    }

    /// The list breaking while the rescue waits for an idle input leaves the ring untouched: nothing is
    /// drained without the relink, the rescue retries for `RELINK_RETRY`, then fails.
    #[test]
    fn a_list_broken_while_waiting_for_idle_is_not_drained() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        synth_state::unlink_midi_list(&mut ram);
        let before = ram.clone();
        assert_eq!(watch.rescue(&mut ram, trip, true), RescueStep::None, "no drain on a broken list");
        assert_eq!(ram, before, "the ring is untouched");
        assert_eq!(watch.rescue(&mut ram, trip + DRAIN_WAIT, true), RescueStep::None, "retried");
        assert_eq!(ram, before, "still untouched");
        assert_eq!(watch.rescue(&mut ram, trip + DRAIN_WAIT + RELINK_RETRY, true), RescueStep::Failed);
        assert!(watch.refusing(), "captures stay refused");
        assert_eq!(ram, before, "never drained");
    }

    /// A list that is no longer the hang's shape at the deadline is retried for `RELINK_RETRY`, then the
    /// rescue fails; captures stay refused throughout.
    #[test]
    fn a_broken_list_at_the_deadline_is_retried_then_the_rescue_fails() {
        let mut ram = hung_with_dt1();
        let (mut watch, trip) = tripped_watch(&mut ram);
        synth_state::unlink_midi_list(&mut ram);
        let deadline = trip + DRAIN_WAIT;
        assert_eq!(watch.rescue(&mut ram, deadline, false), RescueStep::None, "retried");
        assert_eq!(watch.rescue(&mut ram, deadline + RELINK_RETRY - 1, false), RescueStep::None, "still retried");
        assert!(watch.refusing(), "captures stay refused");
        assert_eq!(watch.rescue(&mut ram, deadline + RELINK_RETRY, false), RescueStep::Failed);
        assert!(watch.failed, "no further rescue");
        assert!(watch.refusing(), "captures stay refused after the failure");
        assert_eq!(watch.rescue(&mut ram, deadline + RELINK_RETRY + 1, true), RescueStep::None);
    }

    /// A shut gate clears the open time on every pass, even one that returns early (no ring to read).
    #[test]
    fn a_shut_gate_clears_the_open_time_even_on_a_pass_without_a_ring() {
        let mut watch = watch_after_a_dt1();
        let open = midi_watch_ram(false, 0, true);
        assert_eq!(watch.step(&open, 0, true), HangStep::None);
        assert_eq!(watch.gate_open_since, Some(0));
        let no_ring = vec![0u8; 0x20000];
        assert_eq!(watch.step(&no_ring, 1, false), HangStep::None);
        assert_eq!(watch.gate_open_since, None, "the gate shut: no open time survives");
    }
}
