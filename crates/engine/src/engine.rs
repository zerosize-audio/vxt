//! The engine handle: starts the worker thread, hands out the audio port and reports status.

use std::io;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use machine::dsp::DspEngine;
pub use machine::panel::Switch;

use crate::card_sysex::{self, CardImage, Model, PatchNames};
use crate::framebuffer::Framebuffer;
use crate::load_mute::LoadMute;
use crate::disk::{DiskRequest, DiskResult, DiskTarget};
use crate::flow::{FlowRequest, FlowResult};
use crate::p00::{PatchFile, PatchLoadResult};
use crate::pc_card::{CardCommand, CardFileResult, CardStatus};
use crate::patchbay::PatchSlot;
use crate::port::AudioPort;
use crate::shared::Shared;
use crate::state::{RestoreReport, StateError, StateRequest, StateRequester};
use crate::synth_state::{SynthCatalog, SynthState};
use crate::{setup, worker};

/// MIDI messages that can wait for the worker at once. The worker drains the queue only while it
/// runs its chunk loop, so a long boot or a slow chunk lets it fill up. A full queue makes
/// `AudioPort::send_midi` return `false` (the caller keeps the message and retries), so this size
/// is a latency bound, not a loss bound.
const MIDI_CAPACITY: usize = 8192;
/// Frames the worker may produce in one chunk, beyond the target fill.
const HEADROOM_FRAMES: usize = 64;

/// Tuning of the engine. The defaults match the play snapshot the batch runner makes.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::struct_excessive_bools, reason = "independent switches, each read in one place")]
pub struct Options {
    /// CPU cycle at which the package reaches the play screen; the snapshot is taken here.
    pub boot_cycles: u64,
    /// Audio interrupt period in CPU cycles (`--irl 13:P --dma-latency P`).
    pub audio_period: u64,
    /// Stereo frames (44.1 kHz) the worker keeps queued ahead of the audio side at the start. This
    /// is the steady latency: 4096 frames is about 93 ms. The host can change it while the engine
    /// runs (`AudioPort::set_target_fill`).
    pub target_fill_frames: usize,
    /// Frames the worker must queue before the audio side starts, so a cold JIT or a slow chunk
    /// does not reach the host as silence. The worker holds up to this much after the start.
    pub preroll_frames: usize,
    /// CPU cycles run per worker iteration. Bounds how late a MIDI message can be applied.
    pub chunk_cycles: u64,
    /// Run the block JIT.
    pub jit: bool,
    /// Skip idle loops exactly (results are identical; it only saves host time).
    pub idle_skip: bool,
    /// DSP implementation. The native engine is the one used for the play snapshot.
    pub dsp_engine: DspEngine,
    /// Run the worker in the user-interactive `QoS` class (macOS), so a busy host does not push it
    /// off the performance cores.
    pub worker_qos: bool,
    /// Queue the blocks of a scripted session for compilation when the engine starts (see `warm`).
    /// With `jit_async` they are installed by the workers while audio plays; without it they are
    /// compiled on the calling thread before the engine reports ready.
    pub warm_jit: bool,
    /// The most engine frames the host takes in one callback, as far as known at the start (see
    /// `AudioPort::set_host_pull`); zero for not known yet: no state capture pauses the machine
    /// until the host has said, since one could not tell how much audio the pause needs queued.
    /// The default assumes a 512-frame block.
    pub host_pull_frames: usize,
    /// Largest fill (stereo frames) the worker may grow to after underruns. Growth is not reported
    /// to the host as latency; the default latency is `target_fill_frames`.
    pub max_fill_frames: usize,
    /// Executions a block needs before the JIT compiles it. The default, 1, compiles a block on
    /// first use (on the compile threads, with `jit_async`): an interpreted step costs far more
    /// than a compiled one. In exact timing compiled code stops exactly at the next device event,
    /// so the tail of a block that a run resumes in the middle is compiled once and then runs
    /// compiled.
    pub jit_hot_after: u32,
    /// Compile on a worker thread, so the emulation thread never generates code. A block is
    /// interpreted until its compile is installed (see `sh4_jit::Jit::set_async`).
    pub jit_async: bool,
    /// Run compiled code with block timing (see `machine::Machine::set_block_timing`): a compiled
    /// block runs whenever the clock is before the next device event, and runs to its end, instead
    /// of stopping exactly where the interpreter would. It saves the per-step cycle checks and the
    /// interpreted steps at every event boundary. What it trades: device events, and the interrupts
    /// they raise, are handled up to one compiled unit late (at most 64 steps, about half a
    /// microsecond of emulated time), and a chunk may end that much after its end cycle. Results
    /// are never wrong, every instruction computes exactly, but the output is no longer the
    /// interpreter's bit for bit; exact timing (off) matches the interpreter bit for bit.
    pub jit_block_timing: bool,
    /// Keep compiled blocks in a code file in the cache directory (see `cache::code_cache_path`), so a
    /// later start installs them without compiling. Used with `jit_async`; the file is opened once, when
    /// the engine starts, and never during play.
    pub jit_code_cache: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            boot_cycles: 15_000_000_000,
            audio_period: setup::AUDIO_PERIOD_CYCLES,
            target_fill_frames: 4096,
            preroll_frames: 44_100,
            chunk_cycles: 200_000,
            jit: true,
            idle_skip: true,
            dsp_engine: DspEngine::Native,
            worker_qos: true,
            warm_jit: true,
            max_fill_frames: 22_050,
            host_pull_frames: crate::shared::DEFAULT_HOST_PULL,
            jit_hot_after: 1,
            jit_async: true,
            jit_block_timing: true,
            jit_code_cache: true,
        }
    }
}

/// Which internal V-Synth XT system / V-Card OS to boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CardMode {
    /// V-Synth System Version 2.0 (default).
    #[default]
    VSynth,
    /// Built-in VC-1 Roland D-50 Linear Synthesizer card.
    Vc1,
    /// Built-in VC-2 Vocal Designer card (vocoder & vocal modeling).
    Vc2,
}

impl CardMode {
    pub const ALL: [Self; 3] = [Self::VSynth, Self::Vc1, Self::Vc2];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::VSynth => "vsynth",
            Self::Vc1 => "vc1",
            Self::Vc2 => "vc2",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::VSynth => "V-Synth 2.0",
            Self::Vc1 => "VC-1 (D-50)",
            Self::Vc2 => "VC-2 (Vocal Designer)",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "vsynth" | "v-synth" | "" => Some(Self::VSynth),
            "vc1" | "vc-1" | "d50" | "d-50" => Some(Self::Vc1),
            "vc2" | "vc-2" | "vocal" => Some(Self::Vc2),
            _ => None,
        }
    }
}

/// Everything the engine needs to start.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// The user's V-Synth OS package (the ZIP file; directories are not hashed).
    pub package: PathBuf,
    /// Directory for boot snapshots. Created if missing.
    pub cache_dir: PathBuf,
    /// Which internal XT OS / V-Card to boot (`V-Synth 2.0`, `VC-1 D-50`, or `VC-2 Vocal Designer`).
    pub card: CardMode,
    /// Tuning.
    pub options: Options,
    /// Display framebuffer published by the worker when enabled.
    pub framebuffer: Framebuffer,
    /// A saved state to continue from instead of the boot (a delta made by
    /// [`EngineHandle::request_state`]). Used only if it matches this package and the cached boot
    /// snapshot; otherwise the engine starts fresh and [`EngineHandle::restore_report`] says why.
    pub restore: Option<Vec<u8>>,
    /// A PC card image file to insert at start (the card the saved state was made with, or the one
    /// the engine this replaces had). The card is not part of the saved state: its file is read
    /// again. A file that is gone (or held by another instance) leaves the slot empty, and
    /// [`EngineHandle::card_status`] and [`EngineHandle::take_card_result`] say why.
    pub pc_card: Option<PathBuf>,
    /// The output mute the engine holds while it starts and while a load runs (see
    /// [`crate::load_mute`]). The plugin passes its own, so the mute outlives an engine restart.
    pub load_mute: LoadMute,
    /// What connects the synth to others (see [`crate::patchbay`]). Without it the engine does not look at the voices.
    pub patchbay: Option<PatchSlot>,
}

impl Config {
    /// A configuration with default tuning and framebuffer, starting fresh on V-Synth 2.0.
    pub fn new(package: impl Into<PathBuf>, cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            package: package.into(),
            cache_dir: cache_dir.into(),
            card: CardMode::VSynth,
            options: Options::default(),
            framebuffer: Framebuffer::default(),
            restore: None,
            pc_card: None,
            load_mute: LoadMute::new(),
            patchbay: None,
        }
    }
}

/// Progress of the worker.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// The worker has not started the package yet.
    Starting,
    /// Booting from the package; `percent` of `Options::boot_cycles`.
    Booting { percent: f32 },
    /// Reading the cached boot snapshot for this package.
    LoadingSnapshot,
    /// Compiling the warm-up blocks the code cache did not hold; `percent` of them done. Only on a full compile.
    Compiling { percent: f32 },
    /// Producing audio. `from_cache` tells whether a snapshot was loaded instead of booting.
    Ready { from_cache: bool, elapsed: Duration },
    /// Startup or a worker error. The engine produces no audio after this.
    Failed(String),
}

/// Machine-level counters for the cpu-profile workflow (profiling builds only).
#[cfg(feature = "profiling")]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProfileCounters {
    /// Machine steps executed since reset.
    pub steps: u64,
    /// Machine cycles run since reset.
    pub cycles: u64,
    /// Cycles jumped over by idle-loop skipping.
    pub skipped_cycles: u64,
    /// The JIT's counters (zero when the JIT is off).
    pub jit: machine::JitStats,
    /// The idle skipper's counters.
    pub idle: machine::idle::Stats,
    /// How the dispatcher spent its units.
    pub dispatch: machine::DispatchStats,
}

/// Counters since the engine started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Audio calls that found too few frames.
    pub underrun_calls: u64,
    /// Frames the audio side filled with silence.
    pub underrun_frames: u64,
    /// Engine frames the audio side skipped: the pre-buffer of a state capture, dropped for a note
    /// (see `AudioPort::skip_boost`). Not heard; `consumed` counts them, and they are not underruns.
    pub skipped_frames: u64,
    /// Skips the audio side took, silent and forced alike (profiling builds only). The forced ones are
    /// also in `skips_forced`.
    #[cfg(feature = "profiling")]
    pub skips_popped: u64,
    /// See `skips_popped` (profiling builds only).
    #[cfg(feature = "profiling")]
    pub skips_loud: u64,
    /// Skips taken for loud excess while the transport plays or input is used (profiling builds only).
    #[cfg(feature = "profiling")]
    pub skips_forced: u64,
    /// Frames of pre-buffer raised for state captures (profiling builds only).
    #[cfg(feature = "profiling")]
    pub capture_boost_raised: u64,
    /// Stereo frames the worker has produced.
    pub produced_frames: u64,
    /// MIDI sends refused because the queue was full (attempts; the plugin retries them).
    pub dropped_midi: u64,
    /// Frames the worker could not queue (zero unless the ring is misjudged).
    pub dropped_frames: u64,
    /// Machine cycles run since reset, as of the last worker chunk.
    pub cycles: u64,
    /// Cycles jumped over by idle-loop skipping, as of the last worker chunk.
    pub skipped_cycles: u64,
    /// Nanoseconds the worker spent running the machine (excluding sleeps), since start.
    pub worker_busy_nanos: u64,
    /// Steps the JIT ran inside compiled blocks, and steps the host interpreted instead.
    pub jit_block_steps: u64,
    pub jit_fallback_steps: u64,
    /// Blocks compiled by the JIT so far.
    pub jit_compiled: u64,
    /// Blocks the JIT installed from the code cache so far, and the length of the warm-up list: the scripted
    /// plus learned entry points, including those `precompile` skips as covered by a block already queued.
    pub jit_cached: u64,
    pub jit_warm_entries: u64,
    /// JIT compile jobs sent to the compile worker and not yet installed. Loads from the on-disk
    /// code cache are not counted.
    pub jit_pending: u64,
    /// Native DSP: frames run by the interpreter and by kernels, kernel compiles, failed compiles
    /// (refreshed a few times a second).
    pub dsp_interpreted: u64,
    pub dsp_native: u64,
    pub dsp_compiles: u64,
    pub dsp_failed: u64,
    /// Fill (engine frames) the host's setting asks the worker to keep queued.
    pub fill_setting: usize,
    /// Fill the worker keeps now: the setting, or more for a while after underruns. What exceeds
    /// the setting is latency the host is not told about.
    pub fill_live: usize,
    /// What of `fill_live` is queued ahead for a state capture's pause (see `Shared::publish_fill`).
    pub fill_boost: usize,
}

/// An input to the front-panel microcontroller model or internal MIDI RX. The worker applies these
/// between chunks, in the order they were sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelInput {
    /// Set analog channel `ch` (0..32) to a 10-bit `value`. The panel reports the change to the
    /// host over SCIF channel 2, as the real panel does.
    Analog { ch: u8, value: u16 },
    /// Pen on the LCD at pixel `(x, y)` (0..320 by 0..240), down or lifted. The panel converts the
    /// pixel to raw touch values with the firmware's calibration and reports them over SCIF.
    Touch { x: u16, y: u16, down: bool },
    /// Press (`down`) or release a front-panel switch. Repeat keys (INC, DEC, the cursor keys) keep
    /// repeating while held.
    Switch { switch: Switch, down: bool },
    /// Tap a front-panel switch: press, then release after 100 ms.
    Tap { switch: Switch },
    /// Turn the value dial by `steps` detents (`+` up, `-` down). Each detent is one encoder packet.
    Dial { steps: i8 },
    /// Set edit knob `knob` (0..8, the number shown on the LCD minus one) to `value` (0..=127). The
    /// knob acts on the parameter shown at that number on the current page.
    Knob { knob: u8, value: u8 },
    /// Raw MIDI bytes (e.g. Roland SysEx `DT1` parameter writes or Bank Select + Program Change)
    /// pushed directly to MIDI serial RX (`SCIF ch 1`).
    MidiRaw(Vec<u8>),
    /// The `SysEx` messages of a loaded `.syx` file, sent in order at the outbox's pace. They are never
    /// merged or dropped against each other or against host writes.
    SysexFile(Vec<Vec<u8>>),
    /// Drop the loaded-file messages still waiting. The card or synth is then read again, as after a load.
    CancelSysexFile,
    /// `.p00` patches to write into their user patch slots on the V-Synth, then select the lowest one
    /// so the OS loads it. The outcome is read back with [`EngineHandle::take_patch_load`].
    LoadPatches(Vec<PatchFile>),
    /// A disk operation on a project folder (see [`crate::disk`]). It runs once the OS leaves the
    /// disk alone, and its outcome is read back with [`EngineHandle::take_disk_result`].
    Disk { target: DiskTarget, request: DiskRequest },
    /// A flow through the OS's Disk screens on a project folder, or on the project the OS has
    /// current when `target` is `None` (see [`crate::flow`]). Its outcome is read back with
    /// [`EngineHandle::take_flow_result`].
    Flow { target: Option<DiskTarget>, request: FlowRequest },
    /// An operation on the PC card slot's file (see [`crate::pc_card`]). Its outcome is read back
    /// with [`EngineHandle::take_card_result`].
    PcCard(CardCommand),
}

/// Entry point: `Engine::start(config)` returns a running engine.
pub struct Engine;

impl Engine {
    /// Start the worker thread. Booting or loading happens on that thread; poll [`EngineHandle::status`].
    ///
    /// # Errors
    /// Fails only if the thread cannot be spawned.
    pub fn start(config: Config) -> io::Result<EngineHandle> {
        let pixels = config.framebuffer.pixels();
        let shared = Arc::new(Shared::new(pixels, config.options.target_fill_frames));
        shared.host_pull.store(config.options.host_pull_frames, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let target = config.options.target_fill_frames;
        let bound = (config.options.chunk_cycles * machine::dsp::SAMPLE_RATE / machine::dsp::CPU_HZ) as usize
            + HEADROOM_FRAMES;
        let max_fill = config.options.max_fill_frames.max(target);
        let ring_capacity = max_fill.max(config.options.preroll_frames) + 2 * bound;
        let (mut frame_tx, frame_rx) = rtrb::RingBuffer::new(ring_capacity);
        let (in_frame_tx, mut in_frame_rx) = rtrb::RingBuffer::new(ring_capacity);
        let (midi_tx, mut midi_rx) = rtrb::RingBuffer::new(MIDI_CAPACITY);
        let (panel_tx, panel_rx) = mpsc::channel();
        let (state_tx, state_rx) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker_qos = config.options.worker_qos;
        let card = config.card;
        // What a reset starts from: everything but the saved state (not copied).
        let mut config = config;
        let restore = config.restore.take();
        let kept = config.clone();
        config.restore = restore;
        if config.pc_card.is_some() {
            // The card given at start shows as under way until the worker reports on it.
            shared.card_pending_in.fetch_add(1, Ordering::AcqRel);
        }
        // Held from here, so the mute starts before the worker does; the worker lets it go once
        // the OS runs and its first audio is queued (dropped with the closure if no thread starts).
        let boot = config.load_mute.hold();
        let thread = std::thread::Builder::new().name("vxt-engine".into()).spawn(move || {
            if worker_qos {
                // User-interactive: in VCV Rack a user-initiated worker ran at about 0.6x the speed
                // it gets alone (executed cycles per busy second), so heavy patches fell behind.
                // The host's real-time audio threads still outrank this class.
                let _promoted = crate::qos::set_user_interactive();
            }
            let mut inputs = worker::Inputs {
                in_frames: &mut in_frame_rx,
                midi: &mut midi_rx,
                panel: &panel_rx,
                state: &state_rx,
            };
            worker::run(&config, &worker_shared, &worker_stop, &mut frame_tx, &mut inputs, ring_capacity, boot);
        })?;
        let audio = AudioPort::new(frame_rx, in_frame_tx, midi_tx, Arc::clone(&shared));
        Ok(EngineHandle {
            shared,
            stop,
            thread: Some(thread),
            audio: Some(audio),
            panel: panel_tx,
            state: state_tx,
            started: Instant::now(),
            card,
            config: kept,
        })
    }
}

/// One published 4× HD vector framebuffer update (either a full `1280×960` frame or a dirty
/// sub-rectangle patch when `full == false`).
#[derive(Clone, Debug)]
pub struct HdFrame {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub full: bool,
    pub rgba: Vec<u8>,
    pub generation: u64,
}

/// A running engine. Dropping it stops and joins the worker.
pub struct EngineHandle {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    audio: Option<AudioPort>,
    panel: mpsc::Sender<PanelInput>,
    state: mpsc::Sender<StateRequest>,
    started: Instant,
    card: CardMode,
    /// What the engine was started with, without the saved state: [`EngineHandle::reset`] starts
    /// from it again.
    config: Config,
}

impl EngineHandle {
    /// Save the engine's state: the delta of its current state against the cached boot snapshot.
    /// The worker pauses for the time it takes to encode the state (it is not making audio then);
    /// the delta is computed on another thread. The whole call is bounded by `timeout`, so it
    /// fails rather than waits when the worker is busy booting or stalled. Call it from a
    /// non-audio thread.
    ///
    /// # Errors
    /// [`StateError::Busy`] at once while a flow through the OS's Disk screens is queued or
    /// running. [`StateError::Failed`] if the engine has no state to give (still booting, or
    /// stopped), does not reach a chunk boundary in time, or the cached boot snapshot is missing or
    /// unreadable.
    pub fn request_state(&self, timeout: Duration) -> Result<Vec<u8>, StateError> {
        self.state_requester().request(timeout)
    }

    /// A handle that can request state without borrowing the engine, for use on other threads.
    #[must_use]
    pub fn state_requester(&self) -> StateRequester {
        StateRequester::new(self.state.clone(), Arc::clone(&self.shared))
    }

    /// Whether the saved state given in [`Config::restore`] was used, or why it was not.
    #[must_use]
    pub fn restore_report(&self) -> RestoreReport {
        self.shared.restore()
    }

    /// Current worker status.
    #[must_use]
    pub fn status(&self) -> Status {
        self.shared.status()
    }

    /// Time since the engine was started.
    #[must_use]
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// The audio end of the engine. Available once; move it to the audio thread.
    pub fn take_audio(&mut self) -> Option<AudioPort> {
        self.audio.take()
    }

    /// Counters since start.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let (fill_live, fill_boost) = self.shared.load_fill();
        Stats {
            underrun_calls: self.shared.underrun_calls.load(Ordering::Relaxed),
            underrun_frames: self.shared.underrun_frames.load(Ordering::Relaxed),
            skipped_frames: self.shared.skipped_frames.load(Ordering::Relaxed),
            #[cfg(feature = "profiling")]
            skips_popped: self.shared.skips_popped.load(Ordering::Relaxed),
            #[cfg(feature = "profiling")]
            skips_loud: self.shared.skips_loud.load(Ordering::Relaxed),
            #[cfg(feature = "profiling")]
            skips_forced: self.shared.skips_forced.load(Ordering::Relaxed),
            #[cfg(feature = "profiling")]
            capture_boost_raised: self.shared.capture_boost_raised.load(Ordering::Relaxed),
            produced_frames: self.shared.produced_frames.load(Ordering::Relaxed),
            dropped_midi: self.shared.dropped_midi.load(Ordering::Relaxed),
            dropped_frames: self.shared.dropped_frames.load(Ordering::Relaxed),
            cycles: self.shared.cycles.load(Ordering::Relaxed),
            skipped_cycles: self.shared.skipped_cycles.load(Ordering::Relaxed),
            worker_busy_nanos: self.shared.busy_nanos.load(Ordering::Relaxed),
            jit_block_steps: self.shared.jit_block_steps.load(Ordering::Relaxed),
            jit_fallback_steps: self.shared.jit_fallback_steps.load(Ordering::Relaxed),
            jit_compiled: self.shared.jit_compiled.load(Ordering::Relaxed),
            jit_cached: self.shared.jit_cached.load(Ordering::Relaxed),
            jit_warm_entries: self.shared.jit_warm_entries.load(Ordering::Relaxed),
            jit_pending: self.shared.jit_pending.load(Ordering::Relaxed),
            dsp_interpreted: self.shared.dsp_interpreted.load(Ordering::Relaxed),
            dsp_native: self.shared.dsp_native.load(Ordering::Relaxed),
            dsp_compiles: self.shared.dsp_compiles.load(Ordering::Relaxed),
            dsp_failed: self.shared.dsp_failed.load(Ordering::Relaxed),
            fill_setting: self.shared.fill_setting.load(Ordering::Relaxed),
            fill_live,
            fill_boost,
        }
    }

    /// Machine-level counters as of the last worker chunk (profiling builds only).
    #[cfg(feature = "profiling")]
    #[must_use]
    pub fn profile_counters(&self) -> ProfileCounters {
        self.shared.profile.lock().map_or_else(|e| *e.into_inner(), |g| *g)
    }

    /// The native DSP kernel gate's last decision, for diagnostics (empty before the first one).
    #[must_use]
    pub fn dsp_gate(&self) -> String {
        self.shared.dsp_gate.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Send `input` on the panel channel, counted in `panel_in` until the worker takes it. Returns
    /// `false` if the worker has stopped.
    fn post(&self, input: PanelInput) -> bool {
        self.shared.panel_in.fetch_add(1, Ordering::AcqRel);
        if self.panel.send(input).is_ok() {
            true
        } else {
            self.shared.panel_in.fetch_sub(1, Ordering::AcqRel);
            false
        }
    }

    /// Queue an input for the front-panel model. Returns `false` if the worker has stopped. Safe to
    /// call from any thread except the audio thread (it takes no locks, but it is not needed there).
    pub fn send_panel_input(&self, input: PanelInput) -> bool {
        self.post(input)
    }

    /// MIDI messages not yet sent to the firmware: those still in the channel from `send_midi_raw`,
    /// plus the outbox entries (host writes, dump requests). Counted from the moment of the send, so
    /// a burst shows up at once. Reaches 0 when the last message starts on the wire.
    #[must_use]
    pub fn sysex_queued(&self) -> u64 {
        // Read `pending_in` first: the worker publishes the outbox count before it decrements
        // `pending_in`, so a decrement seen here makes the matching outbox count visible too.
        let pending = self.shared.pending_in.load(Ordering::Acquire);
        pending + self.shared.sysex_queued.load(Ordering::Acquire)
    }

    /// Queue raw MIDI bytes (Roland SysEx `DT1`, Bank Select + PC) to the engine's MIDI RX port.
    pub fn send_midi_raw(&self, bytes: Vec<u8>) -> bool {
        // Counted before the send so the worker's decrement can never run first.
        self.shared.pending_in.fetch_add(1, Ordering::Release);
        if self.post(PanelInput::MidiRaw(bytes)) {
            true
        } else {
            self.shared.pending_in.fetch_sub(1, Ordering::Release);
            false
        }
    }

    /// Queue the messages of a loaded `.syx` file to the firmware, in order, at the outbox's pace.
    /// Returns `false` if the worker has stopped.
    pub fn send_sysex_file(&self, messages: Vec<Vec<u8>>) -> bool {
        let count = messages.len() as u64;
        // Counted before the send so the worker's decrement can never run first.
        self.shared.file_pending_in.fetch_add(count, Ordering::Release);
        if self.post(PanelInput::SysexFile(messages)) {
            true
        } else {
            self.shared.file_pending_in.fetch_sub(count, Ordering::Release);
            false
        }
    }

    /// Drop the file messages still waiting. Returns `false` if the worker has stopped.
    pub fn cancel_sysex_file(&self) -> bool {
        self.post(PanelInput::CancelSysexFile)
    }

    /// Queue `.p00` patches to be written into their user patch slots (see [`PanelInput::LoadPatches`]).
    /// Returns `false` if the worker has stopped.
    pub fn load_patches(&self, patches: Vec<PatchFile>) -> bool {
        self.post(PanelInput::LoadPatches(patches))
    }

    /// The outcome of the last [`EngineHandle::load_patches`], or `None` if none is waiting. Taken once.
    #[must_use]
    pub fn take_patch_load(&self) -> Option<PatchLoadResult> {
        self.shared.patch_load.lock().ok()?.take()
    }

    /// Queue a disk operation on the internal project (`INTERNAL.PRJ` on the internal disk). Each
    /// request gives one result, in order, through [`EngineHandle::take_disk_result`]. Returns
    /// `false` if the worker has stopped.
    pub fn run_disk(&self, request: DiskRequest) -> bool {
        self.run_disk_on(DiskTarget::internal(), request)
    }

    /// Queue a disk operation on the project folder at `target` (see [`EngineHandle::run_disk`]).
    pub fn run_disk_on(&self, target: DiskTarget, request: DiskRequest) -> bool {
        self.post(PanelInput::Disk { target, request })
    }

    /// The outcome of the oldest finished disk operation, or `None` if none is waiting. Taken once.
    #[must_use]
    pub fn take_disk_result(&self) -> Option<DiskResult> {
        self.shared.disk_results.lock().ok()?.pop_front()
    }

    /// Queue a flow through the OS's Disk screens on the project the OS has current (the one its
    /// Disk screens show as `Current:`, on the internal disk or the card), read when the flow
    /// starts; the internal project when that cannot be read. Each request gives one result, in
    /// order, through [`EngineHandle::take_flow_result`]. While it runs, panel input sent to the
    /// engine is dropped (see [`crate::flow`]). Returns `false` if the worker has stopped.
    pub fn run_flow(&self, request: FlowRequest) -> bool {
        self.send_flow(None, request)
    }

    /// Queue a flow on the project folder at `target` (see [`EngineHandle::run_flow`]).
    pub fn run_flow_on(&self, target: DiskTarget, request: FlowRequest) -> bool {
        self.send_flow(Some(target), request)
    }

    fn send_flow(&self, target: Option<DiskTarget>, request: FlowRequest) -> bool {
        self.shared.flow_busy.store(true, Ordering::Relaxed);
        self.post(PanelInput::Flow { target, request })
    }

    /// Format a new card image of `size_bytes` (see [`crate::pc_card::DEFAULT_CARD_BYTES`]), write
    /// it to `path` (an existing file is never overwritten) and insert it. The outcome comes from
    /// [`EngineHandle::take_card_result`]. Returns `false` if the worker has stopped.
    pub fn create_card(&self, path: impl Into<PathBuf>, size_bytes: u64) -> bool {
        self.send_card(CardCommand::Create { path: path.into(), size_bytes })
    }

    /// Read the card image at `path` (whole sectors, at most 2 GiB, a FAT16 volume), lock the file
    /// for this instance and insert the card into the slot. The outcome comes from
    /// [`EngineHandle::take_card_result`]; a file another instance holds gives
    /// [`crate::CardFileError::InUse`]. Returns `false` if the worker has stopped.
    pub fn insert_card(&self, path: impl Into<PathBuf>) -> bool {
        self.send_card(CardCommand::Insert(path.into()))
    }

    /// Take the card out once the OS is not in the middle of a sector transfer, write its last
    /// changes to its file and release the file. The outcome comes from
    /// [`EngineHandle::take_card_result`]. Returns `false` if the worker has stopped.
    pub fn eject_card(&self) -> bool {
        self.send_card(CardCommand::Eject)
    }

    fn send_card(&self, command: CardCommand) -> bool {
        // Counted before the send, so the status shows the operation from now on.
        self.shared.card_pending_in.fetch_add(1, Ordering::AcqRel);
        if self.post(PanelInput::PcCard(command)) {
            true
        } else {
            self.shared.card_pending_in.fetch_sub(1, Ordering::AcqRel);
            false
        }
    }

    /// The outcome of the oldest finished card operation, or `None` if none is waiting. Taken once.
    #[must_use]
    pub fn take_card_result(&self) -> Option<CardFileResult> {
        self.shared.card_results.lock().ok()?.pop_front()
    }

    /// The PC card slot: the inserted card's file, size and free space, whether an operation is
    /// under way, and the last error. Never waits for the worker.
    #[must_use]
    pub fn card_status(&self) -> CardStatus {
        let mut status = self.shared.card_status.lock().map(|s| s.clone()).unwrap_or_default();
        status.busy |= self.shared.card_pending_in.load(Ordering::Acquire) > 0;
        status
    }

    /// Return the instance to the factory state: stop this engine (its card's changes are written
    /// and its file released) and start a new one from the cached clean boot snapshot, with no
    /// saved state, so the internal disk is the package's and the user patches are the factory
    /// ones. The card stays in the slot: the new engine reads its file again. The returned engine
    /// has a new audio port ([`EngineHandle::take_audio`]); the state a host saves from it is the
    /// factory state.
    ///
    /// # Errors
    /// Fails only if the new worker thread cannot be spawned.
    pub fn reset(mut self) -> io::Result<EngineHandle> {
        let card = self.card_status().path;
        let config = Config { restore: None, pc_card: card, ..std::mem::replace(&mut self.config, Config::new("", "")) };
        drop(self);
        Engine::start(config)
    }

    /// Whether a flow is queued or running: the synth's screen and panel are the flow's then.
    #[must_use]
    pub fn flow_busy(&self) -> bool {
        self.shared.flow_busy.load(Ordering::Relaxed)
    }

    /// The outcome of the oldest finished flow, or `None` if none is waiting. Taken once.
    #[must_use]
    pub fn take_flow_result(&self) -> Option<FlowResult> {
        self.shared.flow_results.lock().ok()?.pop_front()
    }

    /// File messages not yet sent: those still in the channel from `send_sysex_file`, plus those waiting
    /// in the outbox. Reaches 0 when the last one starts on the wire (or after a cancel).
    #[must_use]
    pub fn sysex_file_remaining(&self) -> u64 {
        // Read `file_pending_in` first, for the same reason as `sysex_queued`.
        let pending = self.shared.file_pending_in.load(Ordering::Acquire);
        pending + self.shared.file_queued.load(Ordering::Acquire)
    }

    /// Ask the VC-1 or VC-2 card for its whole temporary area: one RQ1 per block, paced by the
    /// worker, so the answers arrive as DT1s and update [`EngineHandle::card_image`]. The worker
    /// also does this once when the card starts and after each Program Change it forwards. Returns
    /// `false` on V-Synth 2.0 (nothing is requested) or when the worker has stopped.
    pub fn request_card_dump(&self) -> bool {
        let Some(model) = Model::from_card(self.card) else {
            return false;
        };
        card_sysex::dump_requests(model).into_iter().all(|req| self.send_midi_raw(req))
    }

    /// The card temporary-area image when it is newer than `seen_generation`. `None` on V-Synth 2.0,
    /// before the first DT1, or when unchanged.
    #[must_use]
    pub fn card_image(&self, seen_generation: u64) -> Option<CardImage> {
        let guard = self.shared.card_image.lock().ok()?;
        let image = guard.as_ref()?;
        (image.generation != 0 && image.generation != seen_generation).then(|| image.clone())
    }

    /// The stored patch names of the VC-1 or VC-2 card when newer than `seen_generation`. They are read
    /// once when the card starts (and whenever a name changes); the handle does not request them again.
    /// `None` on V-Synth 2.0, before the first name arrives, or when unchanged.
    #[must_use]
    pub fn card_patch_names(&self, seen_generation: u64) -> Option<PatchNames> {
        let guard = self.shared.card_names.lock().ok()?;
        let names = guard.as_ref()?;
        (names.generation != 0 && names.generation != seen_generation).then(|| names.clone())
    }

    /// Latest live V-Synth XT Temporary Patch state when newer than `seen_generation`.
    /// Returns `None` if unchanged, not yet ready, or if a non-V-Synth OS (e.g. VC-1/VC-2) is active.
    #[must_use]
    pub fn synth_state(&self, seen_generation: u64) -> Option<SynthState> {
        let guard = self.shared.synth_state.lock().ok()?;
        let st = guard.as_ref()?;
        (st.generation != 0 && st.generation != seen_generation).then(|| st.clone())
    }

    /// Whether V-Synth XT OS is currently publishing native synth state (`false` on VC-1 / VC-2).
    #[must_use]
    pub fn has_synth_state(&self) -> bool {
        self.shared.synth_state.lock().ok().is_some_and(|g| g.is_some())
    }

    /// Static 512-patch + PCM waveform catalog loaded once from NAND and `xt_ram`.
    #[must_use]
    pub fn synth_catalog(&self) -> Option<Arc<SynthCatalog>> {
        self.shared.synth_catalog.lock().ok()?.clone()
    }

    /// Turn framebuffer publishing on or off (about 30 times per second while on).
    pub fn set_framebuffer_enabled(&self, on: bool) {
        self.shared.framebuffer_enabled.store(on, Ordering::Relaxed);
    }

    /// Turn live 4× HD vector rendering on or off (only active while framebuffer publishing is on).
    pub fn set_hd_enabled(&self, on: bool) {
        self.shared.hd_enabled.store(on, Ordering::Relaxed);
    }

    /// Copy of the latest published framebuffer (`0x00RRGGBB`), or `None` while publishing is off.
    #[must_use]
    pub fn framebuffer(&self) -> Option<Vec<u32>> {
        if !self.shared.framebuffer_enabled.load(Ordering::Relaxed) {
            return None;
        }
        self.shared.framebuffer.lock().ok().map(|f| f.clone())
    }

    /// Copy of the latest published 4× HD RGBA framebuffer when its generation is newer than
    /// `seen_generation`. Returns `None` while HD rendering is disabled, not yet rendered, or
    /// unchanged since `seen_generation`.
    #[must_use]
    pub fn hd_framebuffer(&self, seen_generation: u64) -> Option<HdFrame> {
        if !self.shared.framebuffer_enabled.load(Ordering::Relaxed)
            || !self.shared.hd_enabled.load(Ordering::Relaxed)
        {
            return None;
        }
        let guard = self.shared.hd_framebuffer.lock().ok()?;
        if guard.generation == 0 || guard.generation == seen_generation || guard.rgba.is_empty() {
            return None;
        }
        // Fast path: editor already holds the immediately preceding generation and we have a tight
        // dirty-rect patch -> return only the changed sub-rectangle for `texture.set_partial`.
        if seen_generation > 0
            && seen_generation.wrapping_add(1) == guard.generation
            && guard.patch_gen == guard.generation
        {
            let [x0, y0, x1, y1] = guard.patch_rect;
            let rw = x1.saturating_sub(x0);
            let rh = y1.saturating_sub(y0);
            if rw > 0 && rh > 0 && guard.patch_rgba.len() == rw * rh * 4 {
                return Some(HdFrame {
                    x: x0,
                    y: y0,
                    width: rw,
                    height: rh,
                    full: false,
                    rgba: guard.patch_rgba.clone(),
                    generation: guard.generation,
                });
            }
        }
        Some(HdFrame {
            x: 0,
            y: 0,
            width: guard.width,
            height: guard.height,
            full: true,
            rgba: guard.rgba.clone(),
            generation: guard.generation,
        })
    }

    /// Block until the worker is ready or failed, or until `timeout`. Returns the last status.
    #[must_use]
    pub fn wait_ready(&self, timeout: Duration) -> Status {
        let deadline = Instant::now() + timeout;
        loop {
            let status = self.status();
            if matches!(status, Status::Ready { .. } | Status::Failed(_)) || Instant::now() >= deadline {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for EngineHandle {
    /// Stops and joins the worker, then waits for any state delta still being computed: no thread
    /// of this engine runs on once the handle is gone.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
        self.shared.delta_threads.close_and_join();
    }
}
