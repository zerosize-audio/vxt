//! The worker thread: obtains a machine at the play screen (snapshot or boot), then keeps the
//! ring filled with DSP frames and applies queued MIDI at the right cycle.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use machine::Machine;
use machine::dsp::{CPU_HZ, SAMPLE_RATE};

use crate::controllers::CONTROLLER_SETTLE_CYCLES;
use crate::card_sysex::{self, CardImage, Model, PatchNames, SysexOutbox, SysexParser};
use crate::cache;
use crate::engine::{CardMode, Config, Options, PanelInput, Status};
use crate::framebuffer::Framebuffer;
use crate::p00::{PatchFile, PatchLoadResult};
use crate::port::TimedMidi;
use crate::setup;
use crate::shared::Shared;
use crate::state::{self, RestoreReport, StateQueue, StateRequest};
use crate::synth_state::{self, SynthState};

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
/// Sleep when the ring is full.
const IDLE_SLEEP: Duration = Duration::from_micros(500);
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
) {
    let started = Instant::now();
    let outcome = (|| -> Result<()> {
        let hash = cache::hash_file(&config.package)
            .with_context(|| format!("hashing {}", config.package.display()))?;
        fs::create_dir_all(&config.cache_dir)
            .with_context(|| format!("creating {}", config.cache_dir.display()))?;
        let base_snap = cache::snapshot_path_for(&config.cache_dir, &hash, CardMode::VSynth);
        let snap = cache::snapshot_path_for(&config.cache_dir, &hash, config.card);
        // A saved state is rebuilt on the cached boot snapshot (booted first if the cache has none).
        // When it cannot be used, the engine starts as it would without one, and says why.
        let restored = match config.restore.as_deref() {
            None => None,
            Some(delta) => {
                if !snap.is_file() && boot_card(config, shared, stop, &base_snap, &snap)?.is_none() {
                    return Ok(());
                }
                Some(state::restore(delta, &hash, &snap))
            }
        };
        let (mut m, from_cache, report) = match restored {
            Some(Ok(m)) => (m, true, RestoreReport::Restored),
            other => {
                let report = match other {
                    Some(Err(reason)) => RestoreReport::Fresh(reason),
                    _ => RestoreReport::NotRequested,
                };
                let cached = if snap.is_file() {
                    shared.set_status(Status::LoadingSnapshot);
                    Machine::load_state(&snap).ok()
                } else {
                    None
                };
                match cached {
                    Some(m) => (m, true, report),
                    None => match boot_card(config, shared, stop, &base_snap, &snap)? {
                        Some(m) => (m, false, report),
                        None => return Ok(()),
                    },
                }
            }
        };
        if report == RestoreReport::Restored {
            state::resume(&mut m, &config.options).map_err(anyhow::Error::msg)?;
            state::release_held_notes(&mut m);
        } else {
            prepare(&mut m, &config.options)?;
        }
        // Only run V-Synth warm-up script for V-Synth 2.0 (VC-1 and VC-2 have distinct firmware code).
        if config.card == CardMode::VSynth {
            crate::warm::warm_up(&mut m, &config.options, &config.cache_dir, &hash, stop);
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let learner = (config.card == CardMode::VSynth && config.options.warm_jit)
            .then(|| Learner::new(crate::warm::learned_path(&config.cache_dir, &hash), &m));
        // Publish static catalog (512 patches + PCM waveforms), initial live synth state, and an
        // initial 320×240 LCD frame before reporting Ready so frame 1 is instantaneous in both skins.
        let mut synth_sync = SynthSync::init(&m, shared, &config.framebuffer);
        let mut card = CardSync::new(config.card);
        let origin = m.cycles;
        state::prepare(&m, shared);
        shared.set_restore(report);
        shared.set_status(Status::Ready { from_cache, elapsed: started.elapsed() });
        let ring = Ring {
            capacity: ring_capacity,
            target: config.options.target_fill_frames,
            preroll: config.options.preroll_frames,
            max_target: config.options.max_fill_frames.max(config.options.target_fill_frames),
        };
        let state_queue = StateQueue { rx: inputs.state, package: hash.clone(), snap: snap.clone() };
        let queues = Queues {
            frames,
            in_frames: &mut *inputs.in_frames,
            midi: &mut *inputs.midi,
            panel: inputs.panel,
            state: state_queue,
        };
        play(&mut m, origin, config, shared, stop, queues, ring, &mut synth_sync, &mut card, learner);
        Ok(())
    })();
    if let Err(e) = outcome {
        shared.set_status(Status::Failed(format!("{e:#}")));
    }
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
    base_snap: &Path,
    target_snap: &Path,
) -> Result<Option<Machine>> {
    if config.card == CardMode::VSynth {
        return boot(config, shared, stop, target_snap);
    }
    let mut m = if base_snap.is_file() {
        shared.set_status(Status::LoadingSnapshot);
        match Machine::load_state(base_snap) {
            Ok(m) => m,
            Err(_) => match boot(config, shared, stop, base_snap)? {
                Some(m) => m,
                None => return Ok(None),
            },
        }
    } else {
        match boot(config, shared, stop, base_snap)? {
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

    let tmp = target_snap.with_extension("snap.tmp");
    m.save_state(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, target_snap).with_context(|| format!("renaming snapshot to {}", target_snap.display()))?;
    m.set_block_timing(config.options.jit && config.options.jit_block_timing);
    Ok(Some(m))
}

/// Boot the package to the play screen and save the snapshot atomically (temp file, then rename).
/// Returns `None` if stopped first.
fn boot(config: &Config, shared: &Shared, stop: &AtomicBool, snap: &Path) -> Result<Option<Machine>> {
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
    let tmp = snap.with_extension("snap.tmp");
    m.save_state(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, snap).with_context(|| format!("renaming snapshot to {}", snap.display()))?;
    m.set_block_timing(opts.jit && opts.jit_block_timing);
    Ok(Some(m))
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

/// The fill grows in steps of this many frames after an underrun, and shrinks by `FILL_SHRINK_STEP`.
const FILL_GROW_STEP: usize = 512;
const FILL_SHRINK_STEP: usize = 256;
/// The least time between two increases.
const FILL_GROW_INTERVAL: Duration = Duration::from_millis(250);
/// The margin shrinks back by one step after this long without an underrun.
const FILL_DECAY_AFTER: Duration = Duration::from_secs(15);

/// The fill the worker keeps queued: the host's setting, plus what it has added to ride out
/// underruns. Pure bookkeeping, so the steps can be tested without an engine.
struct FillControl {
    /// The host's setting; the fill never shrinks below it.
    base: usize,
    /// The fill kept now.
    target: usize,
    /// Largest fill the ring can hold.
    max: usize,
    /// Frames the audio side lacked since the last increase.
    shortfall: usize,
    last_grow: Instant,
    quiet_since: Instant,
}

impl FillControl {
    fn new(base: usize, max: usize, now: Instant) -> Self {
        let base = base.min(max);
        Self { base, target: base, max, shortfall: 0, last_grow: now, quiet_since: now }
    }

    /// The host changed its setting. A higher setting lifts the fill to it at once; a lower one
    /// drops what underruns had added too, since the host asked for less latency.
    fn set_base(&mut self, base: usize) {
        let base = base.min(self.max);
        if base != self.base {
            self.target = if base > self.base { self.target.max(base) } else { base };
            self.base = base;
        }
    }

    /// One look at the audio side. `lacked` is how many frames it was short since the last look.
    /// An underrun grows the fill by what was missing, rounded up to a step, at most once per
    /// `FILL_GROW_INTERVAL` (what is missing in between is added up); a quiet spell shrinks it.
    fn step(&mut self, lacked: usize, prerolled: bool, now: Instant) {
        if prerolled {
            self.shortfall += lacked;
        }
        if lacked > 0 {
            self.quiet_since = now;
        }
        if self.shortfall > 0 {
            if now.duration_since(self.last_grow) >= FILL_GROW_INTERVAL {
                let by = self.shortfall.div_ceil(FILL_GROW_STEP).max(1) * FILL_GROW_STEP;
                self.target = (self.target + by).min(self.max);
                self.shortfall = 0;
                self.last_grow = now;
                self.quiet_since = now;
            }
        } else if self.target > self.base && now.duration_since(self.quiet_since) >= FILL_DECAY_AFTER {
            self.quiet_since = now;
            self.target = self.target.saturating_sub(FILL_SHRINK_STEP).max(self.base);
        }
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
/// fill, then sleeps briefly; the audio side drains it at the sample rate.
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
    mut learner: Option<Learner>,
) {
    let Queues { frames, in_frames, midi, panel, state } = queues;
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
    let mut seen_underruns = shared.underrun_frames.load(Ordering::Relaxed);
    // External input kept queued in the machine: one chunk's frames plus a margin. Host input beyond
    // that is the stale backlog (the host sends a frame for every host frame, but underrun gaps use
    // no engine frame), so it is dropped to keep the input latency from growing.
    let ext_keep = (opts.chunk_cycles * SAMPLE_RATE / CPU_HZ) as usize + EXT_INPUT_MARGIN_FRAMES;
    card.start(m);
    let mut os_watch = OsWatch::starting(crate::synth_state::is_vsynth_os_active(m), m.cycles);
    // The clock source last queued for the V-Synth OS, once it has been.
    let mut clock_sent: Option<bool> = None;
    while !stop.load(Ordering::Relaxed) {
        let clock_external = shared.clock_external.load(Ordering::Relaxed);
        match os_watch.step(crate::synth_state::is_vsynth_os_active(m), m.cycles) {
            OsEdge::None => {}
            OsEdge::Assign => {
                let mut setup = crate::controllers::setup_messages();
                setup.push(crate::controllers::clock_source_message(clock_external));
                card.assign_controllers(m, setup);
                clock_sent = Some(clock_external);
            }
            OsEdge::Clear => {
                card.clear_controllers(shared);
                clock_sent = None;
            }
        }
        if clock_sent.is_some_and(|sent| sent != clock_external) {
            card.set_clock_source(m, clock_external);
            clock_sent = Some(clock_external);
        }
        let hd_on = shared.hd_enabled.load(Ordering::Relaxed);
        if hd_on != synth_sync.was_hd {
            synth_sync.was_hd = hd_on;
            last_fb = None;
        }
        feed_ext_audio(m, in_frames, ext_keep);
        take_midi(midi, &mut pending, origin, card, shared);
        while let Ok(input) = panel.try_recv() {
            if let PanelInput::LoadPatches(patches) = input {
                load_patches(m, card, shared, &patches);
                continue;
            }
            let is_midi = matches!(input, PanelInput::MidiRaw(_));
            let is_file = matches!(input, PanelInput::SysexFile(_) | PanelInput::CancelSysexFile);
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
        if card.catalog_at.is_some_and(|at| m.cycles >= at) {
            card.catalog_at = None;
            SynthSync::refresh_catalog(m, shared);
        }
        card.pump(m, shared);
        state::serve(m, &state);
        fill.set_base(shared.fill_setting.load(Ordering::Relaxed));
        let underruns = shared.underrun_frames.load(Ordering::Relaxed);
        let lacked = usize::try_from(underruns.saturating_sub(seen_underruns)).unwrap_or(usize::MAX);
        seen_underruns = underruns;
        fill.step(lacked, prerolled, Instant::now());
        shared.fill_live.store(fill.target, Ordering::Relaxed);
        let target = fill.target;
        let goal = if prerolled { target } else { ring.preroll.max(target) };
        if ring.capacity - frames.slots() >= goal {
            if !prerolled {
                // The audio side starts only once the ring holds the target fill, so the first host
                // buffers are not silence while the JIT is still compiling.
                prerolled = true;
                shared.ready.store(true, Ordering::Release);
            }
            let since = *full_since.get_or_insert_with(Instant::now);
            if prerolled && since.elapsed() >= HOST_IDLE_AFTER && card.wants_time(m.cycles) {
                // The host has stopped pulling audio, so the ring stays full and no audio is
                // queued. Card work (paced SysEx and its replies) still needs machine cycles, so run
                // one chunk here instead of sleeping. Its audio is discarded, and the MIDI origin is
                // moved past those cycles, since the host never hears them.
                let start = m.cycles;
                feed_ext_audio(m, in_frames, ext_keep);
                run_chunk(m, start + opts.chunk_cycles, &mut pending, false);
                let _ = m.board.dsp.take_capture();
                origin += m.cycles - start;
                state::serve(m, &state);
                card.pump(m, shared);
                shared.cycles.store(m.cycles, Ordering::Relaxed);
                publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
                continue;
            }
            publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }
        while ring.capacity - frames.slots() < goal && !stop.load(Ordering::Relaxed) {
            full_since = None;
            feed_ext_audio(m, in_frames, ext_keep);
            // Queued MIDI must be read before each chunk, or the chunk can run past its stamp.
            take_midi(midi, &mut pending, origin, card, shared);
            let end = m.cycles + opts.chunk_cycles;
            let busy = Instant::now();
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
            state::serve(m, &state);
            card.pump(m, shared);
            let mut produced = 0u64;
            for [l, r] in m.board.dsp.take_capture() {
                if frames.push([to_f32(l), to_f32(r)]).is_ok() {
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
            let flash = &m.board.nand_stats.commands;
            let writes = [0x10, 0xD0].iter().filter_map(|c| flash.get(c)).sum::<u64>();
            shared.storage_writes.store(writes, Ordering::Relaxed);
            publish_dsp(m, shared, &mut last_dsp);
            publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
        }
        publish_display(m, shared, &config.framebuffer, synth_sync, &mut last_fb);
    }
    if let Some(l) = learner {
        l.finish(m);
    }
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
        // Handled by `load_patches` in the panel loop, before this is reached.
        PanelInput::LoadPatches(_) => {}
    }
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
            written +=
                usize::from(synth_state::write_user_slot(&mut m.board.xt_ram, usize::from(patch.slot), &patch.body));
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
}

struct Readback {
    model: Model,
    parser: SysexParser,
    image: CardImage,
    names: PatchNames,
}

impl CardSync {
    fn new(card: CardMode) -> Self {
        let readback = Model::from_card(card).map(|model| Readback {
            model,
            parser: SysexParser::default(),
            image: CardImage::new(model),
            names: PatchNames::new(model),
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
        if let Some(model) = self.readback.as_ref().map(|rb| rb.model) {
            for req in card_sysex::name_requests(model) {
                self.outbox.push(req);
            }
            self.names_until = now + NAMES_CYCLES;
        } else {
            self.catalog_at = Some(now + CPU_HZ);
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

    /// The host's clock source changed after the setup: queue the new setting. The setting still
    /// waiting in `keep` for the old value is replaced, so a Program Change cannot revive it.
    fn set_clock_source(&mut self, m: &mut Machine, external: bool) {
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
        if let Some(msg) = self.outbox.due(m.cycles) {
            self.reply_until = m.cycles + self.outbox.message_cycles(msg.len()) + REPLY_CYCLES;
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
fn from_f32(sample: f32) -> i32 {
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
        f.step(37, true, later);
        assert_eq!(f.target, 2048 + 512, "a small shortfall still costs one step");
        let later = later + FILL_GROW_INTERVAL;
        f.step(513, true, later);
        assert_eq!(f.target, 2048 + 512 + 1024, "513 frames round up to two steps");
        f.step(1024, true, later + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 2048 + 512 + 1024 + 1024, "an exact multiple is not rounded further");
    }

    #[test]
    fn shortfalls_inside_the_interval_are_added_up_and_applied_once() {
        let (mut f, t0) = fill(2048, 22_050);
        f.step(400, true, t0 + FILL_GROW_INTERVAL);
        let after_first = f.target;
        let soon = t0 + FILL_GROW_INTERVAL + Duration::from_millis(10);
        f.step(300, true, soon);
        f.step(300, true, soon + Duration::from_millis(10));
        assert_eq!(f.target, after_first, "no second increase before the interval has passed");
        f.step(0, true, t0 + FILL_GROW_INTERVAL * 2);
        assert_eq!(f.target, after_first + 1024, "the 600 frames lacked in between make two steps");
    }

    #[test]
    fn growth_stops_at_the_ring_and_waits_for_the_preroll() {
        let (mut f, t0) = fill(2048, 3000);
        f.step(5000, false, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 2048, "underruns before the audio side starts do not count");
        f.step(5000, true, t0 + FILL_GROW_INTERVAL * 2);
        assert_eq!(f.target, 3000);
    }

    #[test]
    fn the_fill_shrinks_a_step_per_quiet_interval_and_never_below_the_setting() {
        let (mut f, t0) = fill(2048, 22_050);
        f.step(1500, true, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 2048 + 1536);
        let mut now = t0 + FILL_GROW_INTERVAL;
        let mut seen = vec![f.target];
        for _ in 0..8 {
            now += FILL_DECAY_AFTER;
            f.step(0, true, now);
            seen.push(f.target);
        }
        assert_eq!(&seen[..3], &[3584, 3328, 3072]);
        assert_eq!(seen.last().copied(), Some(2048));
        assert!(seen.windows(2).all(|w| w[0] - w[1] <= FILL_SHRINK_STEP));
        // Not before the interval has passed.
        let (mut g, u0) = fill(2048, 22_050);
        g.step(100, true, u0 + FILL_GROW_INTERVAL);
        g.step(0, true, u0 + FILL_GROW_INTERVAL + Duration::from_secs(14));
        assert_eq!(g.target, 2048 + 512);
    }

    #[test]
    fn a_new_setting_lifts_the_fill_at_once_and_a_lower_one_drops_the_growth() {
        let (mut f, t0) = fill(1024, 22_050);
        f.step(100, true, t0 + FILL_GROW_INTERVAL);
        assert_eq!(f.target, 1536);
        f.set_base(4096);
        assert_eq!((f.base, f.target), (4096, 4096));
        f.step(100, true, t0 + FILL_GROW_INTERVAL * 2);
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
}
