//! V-Synth machine model: SH-4 CPU + board.
//!
//! The board is built from images derived from the user's own OS package; this crate never
//! contains Roland data.

pub mod board;
pub mod dmac;
pub mod dsp;
pub mod esp;
pub mod flash;
pub mod hd_gfx;
pub mod idle;
mod lazy;
pub mod nand;
pub mod panel;
pub mod pccard;
pub mod sh7750;
pub mod snapshot;
pub mod uart16550;
pub mod delta;
pub mod video;
pub mod voice_mod;
#[cfg(test)]
mod lazy_tests;
#[cfg(test)]
mod pccard_tests;
#[cfg(test)]
mod xt_check;

pub use board::Board;
/// Counters of the lazy device paths (profiling builds only).
#[cfg(feature = "profiling")]
pub use lazy::LazyStats;
/// Snapshot format version; a cached snapshot is only valid for the version it was written with.
pub use snapshot::VERSION as SNAPSHOT_VERSION;
pub use sh4::Cpu;
pub use sh4_jit::Stats as JitStats;
pub use video::Video;

use std::collections::HashMap;

use sh4::Bus as _;
use sh4_jit::{BlockId, Chain, Jit, JitHost, Key, MAX_STEP_CYCLES, Resume, Start};

/// Roland model whose board is being emulated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Model {
    /// Roland V-Synth (no display controller modelled).
    VSynth,
    /// Roland V-Synth XT (display controller at `0x1800_0000`).
    VSynthXt,
}

/// Outcome of [`Machine::try_cached`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheTry {
    /// No cached proof for this head applied to the current CPU and RAM state.
    Miss,
    /// A cached proof applied, but no whole iteration fit before the next event (or an IRQ was pending).
    MatchedNoSkip,
    /// A cached proof applied and skipped at least one whole iteration.
    Skipped,
}

/// A complete machine.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Machine {
    /// The CPU.
    pub cpu: Cpu,
    /// Everything on the bus.
    pub board: Board,
    /// Steps executed since reset: CPU steps, each one instruction or a delayed branch with its
    /// slot. Skipped idle iterations are not counted here.
    pub steps: u64,
    /// Emulated CPU cycles since reset. Every time-based device runs on this clock, and it is
    /// what the timing parameters (`--irl`, `--dma-latency`, `--serial-at`, `--cycles`) count.
    pub cycles: u64,
    /// Bytes of `board.soc.scif_out` already passed to the front-panel model.
    panel_seen: usize,
    /// Cycles jumped over by idle-loop skipping since reset. Transient.
    #[serde(skip)]
    pub skipped_cycles: u64,
    /// Skip idle loops exactly (see [`idle`]). Transient: set by the caller after loading.
    #[serde(skip)]
    pub idle_skip: bool,
    /// Count identical pure loop iterations in `idle.profile` without skipping. Transient.
    #[serde(skip)]
    pub idle_profile: bool,
    /// The caller needs control at this cycle; skipping never passes it. Transient.
    #[serde(skip)]
    pub stop_at: u64,
    /// Loop-head records, the proof counts and the profile. Transient.
    #[serde(skip)]
    pub idle: idle::Detector,
    /// When to look for an idle loop that the compiled code does not stop at. Transient.
    #[serde(skip)]
    idle_search: idle::Search,
    /// The caller's step limit, as an absolute step count: neither the interpreter nor the
    /// skipper executes past it. Transient; `u64::MAX` for none.
    #[serde(skip, default = "no_step_limit")]
    pub step_limit: u64,
    /// Steps executed at each sampled PC, for steps whose index is a multiple of
    /// [`HOT_PERIOD`]. `None` when sampling is off. Transient.
    #[serde(skip)]
    pub hot: Option<HashMap<u32, u64>>,
    /// The block JIT, when enabled (see [`Machine::enable_jit`]). Transient.
    #[serde(skip)]
    pub jit: Option<Box<Jit>>,
    /// Run compiled code with block timing (see [`Machine::set_block_timing`]). Transient: set by
    /// the caller after loading; off (exact timing) by default.
    #[serde(skip)]
    block_timing: bool,
    /// Live SH-4 `vapp1` 2D draw-call recorder for the 4× HD vector renderer. `None` when disabled
    /// (zero runtime overhead). Transient.
    #[serde(skip)]
    pub hd_recorder: Option<hd_gfx::HdDrawRecorder>,
    /// Last `steps` value passed to `hd_recorder.observe`, preventing duplicate observation on the
    /// same instruction when `observe_and_skip` steps from `run_unit`. Transient.
    #[serde(skip, default = "no_step_limit")]
    hd_observed_step: u64,
    /// Modulation of the voices from outside. `None` when off (see [`Machine::set_voice_mod`]). Transient.
    #[serde(skip)]
    voice_mod: Option<Box<voice_mod::VoiceMod>>,
    /// How `run_unit` spent its units (profiling builds only). Transient.
    #[cfg(feature = "profiling")]
    #[serde(skip)]
    pub dispatch: DispatchStats,
}

/// Counters of the dispatcher in [`Machine::run_unit`] (profiling builds only).
#[cfg(feature = "profiling")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchStats {
    /// `run_unit` calls that ran at least one step with the JIT enabled.
    pub units: u64,
    /// Units that ran `exec_block`.
    pub compiled_units: u64,
    /// Steps the compiled units ran.
    pub compiled_steps: u64,
    /// Calls of `observe_and_skip` made from `run_unit`.
    pub observe_calls: u64,
    /// Change of `steps` across those calls, skipped steps included.
    pub observe_steps: u64,
    /// Fallback units because the CPU was sleeping.
    pub interp_sleep: u64,
    /// Fallback units because an interrupt was acceptable.
    pub interp_irq: u64,
    /// Fallback units because `jit.lookup` found no block.
    pub interp_no_block: u64,
    /// Fallback units because the block's steps exceeded `max_steps`.
    pub interp_steps_cap: u64,
    /// Fallback units because the block's first step would reach the next event (exact timing), or
    /// because the clock had reached it (block timing).
    pub interp_event_cap: u64,
    /// How the lazy device paths were taken (see [`LazyStats`]).
    pub lazy: LazyStats,
}

/// Why `next_block` chose the interpreter for a unit.
#[derive(Clone, Copy)]
enum Fallback {
    /// The CPU is sleeping.
    Sleep,
    /// An interrupt is acceptable.
    Irq,
    /// `jit.lookup` returned no block.
    NoBlock,
    /// The block's steps exceed `max_steps`.
    StepsCap,
    /// The block's first step would reach the next event (exact timing), or the clock has reached
    /// it (block timing).
    EventCap,
}

/// Cycles between front-panel polls (a power of two keeps the check a mask test).
const PANEL_POLL_CYCLES: u64 = 4096;

/// Step interval of the PC sampler (see [`Machine::hot`]).
pub const HOT_PERIOD: u64 = 997;

/// A JIT unit runs at most this many steps when idle skipping is on. Active compute loop heads
/// are suppressed from `jit.stops` once observed changing state, while proven idle heads stay
/// armed; an idle loop that runs without a stop is found by [`idle::Search`].
const IDLE_UNIT: u64 = 1 << 16;

const fn no_step_limit() -> u64 {
    u64::MAX
}

impl Machine {
    /// Power on with the given NOR flash image for `model` (CPU starts at the reset vector `0xA000_0000`).
    ///
    /// `nand_raw` is the raw image of the internal NAND chip. It is attached only on the V-Synth XT;
    /// on other models it is ignored and the NAND ports stay unmodelled.
    #[must_use]
    pub fn new(flash: Vec<u8>, model: Model, nand_raw: Option<Vec<u8>>) -> Self {
        Self {
            cpu: Cpu::new(),
            board: Board::new(flash, model, nand_raw),
            steps: 0,
            cycles: 0,
            panel_seen: 0,
            skipped_cycles: 0,
            idle_skip: false,
            idle_profile: false,
            stop_at: u64::MAX,
            idle: idle::Detector::default(),
            idle_search: idle::Search::default(),
            step_limit: u64::MAX,
            hot: None,
            jit: None,
            block_timing: false,
            hd_recorder: None,
            hd_observed_step: u64::MAX,
            voice_mod: None,
            #[cfg(feature = "profiling")]
            dispatch: DispatchStats::default(),
        }
    }

    /// Enable or disable live SH-4 `vapp1` 2D draw-call interception for the 4× HD vector skin.
    /// When enabled with the JIT active, sets block stops at the 11 hooked graphics entry PCs so
    /// compiled code stays at full speed everywhere else.
    pub fn set_hd_recording(&mut self, on: bool) {
        if on {
            if self.hd_recorder.is_none() {
                self.hd_recorder = Some(hd_gfx::HdDrawRecorder::new());
                self.hd_observed_step = u64::MAX;
            }
        } else {
            self.hd_recorder = None;
            self.hd_observed_step = u64::MAX;
            if let Some(jit) = self.jit.as_mut() {
                jit.set_temp_stops(None, None);
            }
        }
        self.set_hook_stops();
    }

    /// Let the voices be modulated from outside, or stop it (see [`voice_mod`]). Compiled code then stops at
    /// eleven more addresses. That changes no result, but compiled code without the stops is dropped, so turn
    /// it on before the machine plays, and leave it on.
    pub fn set_voice_mod(&mut self, on: bool) {
        if on == self.voice_mod.is_some() {
            return;
        }
        self.settle_voice_mod();
        self.voice_mod = on.then(Box::default);
        self.set_hook_stops();
    }

    /// The modulation of the voices, if it is on.
    pub fn voice_mod_mut(&mut self) -> Option<&mut voice_mod::VoiceMod> {
        self.voice_mod.as_deref_mut()
    }

    /// Put every value that modulation holds changed back to the OS's own. Call it before the state is encoded:
    /// a run may end inside a voice's renderer.
    pub fn settle_voice_mod(&mut self) {
        if let Some(voice_mod) = self.voice_mod.as_deref_mut() {
            voice_mod.settle(&mut self.board);
        }
    }

    /// The JIT has one list of stops, for all hooks together.
    fn set_hook_stops(&mut self) {
        let mut stops = Vec::new();
        if self.hd_recorder.is_some() {
            stops.extend_from_slice(&hd_gfx::pc::ALL);
        }
        if self.voice_mod.is_some() {
            stops.extend_from_slice(&voice_mod::pc::ALL);
        }
        if let Some(jit) = self.jit.as_mut() {
            jit.set_extra_stops(&stops);
        }
    }

    /// Show the next instruction to the hooks.
    #[inline]
    fn observe(&mut self) {
        if let Some(voice_mod) = self.voice_mod.as_deref_mut() {
            voice_mod.observe(&mut self.cpu, &mut self.board, self.steps, self.cycles);
        }
        self.observe_hd_gfx();
    }

    #[inline]
    fn observe_hd_gfx(&mut self) {
        if self.hd_observed_step == self.steps {
            return;
        }
        let Some(rec) = self.hd_recorder.as_mut() else {
            return;
        };
        self.hd_observed_step = self.steps;
        rec.observe(&self.cpu, &self.board);
        if let Some(jit) = self.jit.as_mut() {
            let (a, b) = rec.pending_return_pcs();
            jit.set_temp_stops(a, b);
        }
    }

    /// Turn on the block JIT. Execution through [`Machine::run_unit`] and [`Machine::run_cycles`]
    /// then runs compiled blocks. In exact timing (the default) they run only where they are exact,
    /// and the results are the same as without the JIT; block timing trades that for speed (see
    /// [`Machine::set_block_timing`]; the new JIT takes the mode from this machine). Idle-loop
    /// skipping works with it: the dispatcher looks for loop heads between blocks.
    ///
    /// # Errors
    /// Fails if the code generator cannot start on this host.
    pub fn enable_jit(&mut self) -> Result<(), String> {
        let mut jit = Jit::new()?;
        jit.set_block_timing(self.block_timing);
        self.jit = Some(Box::new(jit));
        self.set_hook_stops();
        Ok(())
    }

    /// Run compiled code with block timing (`on`) or exact timing (off, the default). Applies to the
    /// JIT now if it is enabled, and to a JIT enabled later.
    ///
    /// Exact timing stops compiled code exactly where the interpreter would stop at the next device
    /// event or `stop_at`, so the results are the interpreter's bit for bit. Block timing runs a
    /// compiled block whenever the clock is before the next event, and the block runs to its end
    /// (see `sh4_jit::Jit::set_block_timing`): every step computes what the interpreter computes,
    /// but device events (and the interrupts they raise) are handled up to one compiled unit late,
    /// and a run may end up to one unit after `stop_at`. Changing the mode flushes the JIT's cache.
    pub fn set_block_timing(&mut self, on: bool) {
        self.block_timing = on;
        self.board.lazy.defer_frames = on;
        if let Some(jit) = self.jit.as_deref_mut() {
            jit.set_block_timing(on);
        }
    }

    /// Whether compiled code runs with block timing (see [`Machine::set_block_timing`]).
    #[must_use]
    pub fn block_timing(&self) -> bool {
        self.block_timing
    }

    /// Compile the JIT's blocks on a worker thread (`on`), or on the calling thread (off). A block
    /// is interpreted until its compile is installed, and the results are the same either way (see
    /// [`Jit::set_async`]).
    ///
    /// # Errors
    /// Fails if the JIT is not enabled, or if the worker cannot start.
    pub fn set_jit_async(&mut self, on: bool) -> Result<(), String> {
        match self.jit.as_deref_mut() {
            Some(jit) => jit.set_async(on),
            None => Err("the JIT is not enabled".to_string()),
        }
    }

    /// Counters of the JIT, if it is enabled.
    #[must_use]
    pub fn jit_stats(&self) -> Option<JitStats> {
        self.jit.as_ref().map(|j| j.stats)
    }

    /// Dispatcher counters (profiling builds only).
    #[cfg(feature = "profiling")]
    #[must_use]
    pub fn dispatch_stats(&self) -> DispatchStats {
        DispatchStats { lazy: self.board.lazy.stats, ..self.dispatch }
    }

    /// The machine state as the bytes of its snapshot encoding (uncompressed). Two machines in the
    /// same state give the same bytes; transient fields are not part of it.
    #[must_use]
    pub fn state_bytes(&self) -> Vec<u8> {
        self.assert_flushed();
        bincode::serde::encode_to_vec(self, bincode::config::standard()).unwrap_or_default()
    }

    /// The state split into named parts, each as its encoding, for diagnosing divergence.
    #[must_use]
    pub fn state_parts(&self) -> Vec<(&'static str, Vec<u8>)> {
        fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
            bincode::serde::encode_to_vec(v, bincode::config::standard()).unwrap_or_default()
        }
        self.assert_flushed();
        vec![
            ("cpu", enc(&self.cpu)),
            ("steps/cycles", enc(&(self.steps, self.cycles))),
            ("soc", enc(&self.board.soc)),
            ("video", enc(&self.board.video)),
            ("panel", enc(&self.board.panel)),
            ("nand", enc(&self.board.nand)),
            ("nand_stats", enc(&self.board.nand_stats)),
            ("nand_latch", enc(&self.board.nand_latch)),
            ("uart", enc(&self.board.uart)),
            ("flash", enc(&self.board.flash)),
            ("sdram", enc(&self.board.sdram)),
            ("xt_ram", enc(&self.board.xt_ram)),
            ("io_log", enc(&self.board.io_log)),
            ("irq_counts", enc(&self.board.irq_counts)),
            ("irl_sources", enc(&self.board.irl_sources)),
            ("audio_capture", enc(&self.board.audio_capture)),
            ("audio_dma_jobs", enc(&self.board.audio_dma_jobs)),
            ("dsp", enc(&self.board.dsp)),
            ("board.pc", enc(&self.board.pc)),
            ("board.step", enc(&self.board.step)),
            ("board.log_new_io", enc(&self.board.log_new_io)),
            ("board.audio_capture_limit", enc(&(self.board.audio_capture_limit, self.board.audio_dma_jobs))),
            ("panel_seen", enc(&self.panel_seen)),
        ]
    }

    /// An independent copy of this machine in the same state, without the JIT. The transient
    /// fields that the caller controls (stop point, idle settings, the timing mode a JIT enabled on
    /// the copy will use, logging) are copied as well, and so is the card in the PC card slot.
    ///
    /// # Errors
    /// Fails if the state cannot be encoded or decoded.
    pub fn fork(&self) -> Result<Machine, String> {
        self.assert_flushed();
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard()).map_err(|e| e.to_string())?;
        let (mut m, _): (Machine, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).map_err(|e| e.to_string())?;
        m.stop_at = self.stop_at;
        m.set_block_timing(self.block_timing);
        m.idle_skip = self.idle_skip;
        m.idle_profile = self.idle_profile;
        m.step_limit = self.step_limit;
        m.hot.clone_from(&self.hot);
        m.skipped_cycles = self.skipped_cycles;
        m.board.log_new_io = self.board.log_new_io;
        m.board.pc = self.board.pc;
        m.board.step = self.board.step;
        m.board.impure_ops = self.board.impure_ops;
        m.board.dsp = self.board.dsp.duplicate()?;
        m.board.esp.log_enabled = self.board.esp.log_enabled;
        m.board.esp.log_limit = self.board.esp.log_limit;
        m.board.card.clone_from(&self.board.card);
        m.board.ptea = self.board.ptea;
        m.board.soc.card_present = self.board.soc.card_present;
        if self.voice_mod.is_some() {
            // The copy gets the OS's own values back, and offsets of its own.
            m.voice_mod.clone_from(&self.voice_mod);
            m.settle_voice_mod();
            m.voice_mod = Some(Box::default());
        }
        Ok(m)
    }

    /// Write a compressed snapshot to `path`.
    ///
    /// # Errors
    /// Fails if the file cannot be created or written, or if the state cannot be encoded.
    pub fn save_state(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.assert_flushed();
        snapshot::save(self, path)
    }

    /// The bytes [`Machine::save_state`] writes, in memory.
    ///
    /// # Errors
    /// Fails if the state cannot be encoded.
    pub fn snapshot_bytes(&self) -> std::io::Result<Vec<u8>> {
        self.assert_flushed();
        let mut out = Vec::new();
        snapshot::save_to(self, &mut out)?;
        Ok(out)
    }

    /// Load a snapshot written by [`Machine::save_state`].
    ///
    /// # Errors
    /// Fails if the file cannot be read, or is not a snapshot of this format version, or is
    /// truncated or corrupt (`InvalidData` for the magic, version and trailing-data checks).
    pub fn load_state(path: &std::path::Path) -> std::io::Result<Machine> {
        snapshot::load(path)
    }

    /// Execute one CPU step and advance peripherals. With `idle_skip` or `idle_profile` set, a
    /// backward branch may start the idle-loop check (see [`idle`]).
    #[inline]
    /// Move the pen to LCD pixel `(x, y)` with it down, or lift it. Takes effect at the current
    /// cycle; the panel reports it on its own schedule (see [`panel::Panel::touch_reports`]).
    pub fn set_touch(&mut self, x: f64, y: f64, down: bool) {
        let now = self.cycles;
        self.board.panel.set_touch(now, x, y, down);
    }

    /// Press or release a front-panel switch at the current cycle. The panel sends the packet on
    /// its next poll (`91 b1 b2 00` for a press, `90 b1 b2 00` for a release); see
    /// [`panel::Switch`].
    pub fn set_switch(&mut self, switch: panel::Switch, down: bool) {
        let now = self.cycles;
        self.board.panel.set_switch(now, switch, down);
    }

    /// Tap a front-panel switch: press now, release [`panel::SWITCH_TAP_CYCLES`] later.
    pub fn tap_switch(&mut self, switch: panel::Switch) {
        let now = self.cycles;
        self.board.panel.tap_switch(now, switch);
    }

    /// Turn the value dial by `steps` detents at the current cycle: `+` up, `-` down. Each detent is
    /// one `95` packet, sent on the panel poll (see [`panel::dial_packet`]).
    pub fn turn_dial(&mut self, steps: i8) {
        let now = self.cycles;
        self.board.panel.turn_dial(now, steps);
    }

    /// Set edit knob `knob` (0..8, the LCD number minus one) to `value` (0..=127) at the current
    /// cycle; see [`panel::knob_packet`].
    pub fn set_knob(&mut self, knob: u8, value: u8) {
        let now = self.cycles;
        self.board.panel.set_knob(now, knob, value);
    }

    /// Insert a `CompactFlash` card holding `image` (a raw disk image, sector 0 first, as
    /// `fat16::format` makes) into the PC card slot, between run calls. Card detect goes
    /// low at once; the XT's OS looks at it at boot and when a DISK screen opens the card. Until
    /// the first card goes in, card detect keeps the level builds without the slot had (low), so
    /// boots and card-less states are theirs bit for bit (see [`sh7750::Sh7750::card_present`]).
    ///
    /// The card is not part of the machine state: snapshots, [`Machine::state_bytes`] and deltas
    /// leave it out, and a restored machine has an empty slot. To keep a card across a restore,
    /// insert its image into the restored machine.
    ///
    /// # Errors
    /// If a card is already inserted, or the image is empty, not whole sectors or too large
    /// ([`pccard::MAX_CARD_BYTES`]).
    pub fn insert_card(&mut self, image: Vec<u8>) -> Result<(), pccard::CardError> {
        if self.board.card.is_some() {
            return Err(pccard::CardError::SlotOccupied);
        }
        let card = pccard::PcCard::new(image)?;
        // The board follows PTEA from its writes; a machine restored since the last one starts
        // from the CPU's register.
        self.board.ptea = self.cpu.ccn.ptea;
        self.board.card = Some(card);
        self.board.card_lines();
        self.board.soc.card_present = Some(true);
        Ok(())
    }

    /// Take the card out of the slot, between run calls, and return its image with every write
    /// the OS made. Card detect goes high (with no card in, nothing changes). Changed sectors not yet taken with
    /// [`Machine::take_card_writes`] are in the image but no longer reported.
    pub fn eject_card(&mut self) -> Option<Vec<u8>> {
        if self.board.card.is_some() {
            self.board.soc.card_present = Some(false);
        }
        self.board.card.take().map(pccard::PcCard::into_image)
    }

    /// The card in the slot.
    #[must_use]
    pub fn card(&self) -> Option<&pccard::PcCard> {
        self.board.card.as_ref()
    }

    /// Whether the card is in the data phase of an ATA command (the OS is part-way through a
    /// sector transfer). That phase is not in the machine state, so a snapshot or delta taken now
    /// and restored with the card inserted again would find the transfer gone; take snapshots
    /// while this is false (run on in small steps until it is: a phase lasts microseconds of
    /// emulated time). False with no card.
    #[must_use]
    pub fn card_busy(&self) -> bool {
        self.board.card.as_ref().is_some_and(pccard::PcCard::busy)
    }

    /// The sectors the OS wrote to the card since the last call, as contiguous runs with their
    /// current contents, and forget them. Empty with no card.
    pub fn take_card_writes(&mut self) -> Vec<pccard::CardWrite> {
        self.board.card.as_mut().map(pccard::PcCard::take_writes).unwrap_or_default()
    }

    /// Write `data` into the card's image at byte `offset` from outside the OS (a file put on the
    /// card between run calls), as if the OS had written those sectors: they are reported by
    /// [`Machine::take_card_writes`] like the OS's own. Returns `false`, writing nothing, with no
    /// card, while it is busy ([`Machine::card_busy`]), or when the range is not whole sectors
    /// inside the image.
    pub fn write_card(&mut self, offset: u64, data: &[u8]) -> bool {
        self.board.card.as_mut().is_some_and(|c| c.write_image(offset, data))
    }

    pub fn step(&mut self) {
        self.enter();
        self.observe();
        self.step_inner();
        self.leave();
    }

    /// Start of a public run call. The caller may have changed anything since the last one, so
    /// every cached device decision is dropped, and the devices are at the clock (see [`lazy`]).
    fn enter(&mut self) {
        let lazy = &mut self.board.lazy;
        debug_assert_eq!(lazy.from, lazy.to, "a run call started with lagging devices");
        lazy.active = !lazy.eager;
        lazy.from = self.cycles;
        lazy.to = self.cycles;
        lazy.epoch += 1;
    }

    /// End of a public run call: the devices catch up with the clock, and nothing stays cached for
    /// the caller to invalidate.
    fn leave(&mut self) {
        self.board.flush_lag();
        let lazy = &mut self.board.lazy;
        lazy.active = false;
        lazy.epoch += 1;
    }

    /// The board is not lagging (true between run calls).
    fn assert_flushed(&self) {
        debug_assert_eq!(self.board.lazy.from, self.board.lazy.to, "the board is encoded with lagging devices");
    }

    fn step_inner(&mut self) {
        let from = self.cpu.pc;
        self.sample();
        self.board.pc = from;
        self.board.step = self.steps;
        let cycles = {
            let scoped = self.jit.as_deref().is_some_and(Jit::hw_dn_scoped);
            let _pause = sh4_jit::HwDnPause::pause(scoped, self.cpu.fpscr & sh4::cpu::fpscr::DN != 0);
            u64::from(self.cpu.step(&mut self.board))
        };
        self.account(cycles);
        if self.idle_skip || self.idle_profile {
            if self.cpu.pc < from {
                self.idle_backedge(from);
            } else if self.idle_skip && self.cpu.is_sleeping() {
                self.skip_sleep();
            }
        }
    }

    /// Execute one CPU step like [`Machine::step`] but without the idle check, logging its bus
    /// accesses into `obs`. The machine ends in the same state as after `step`.
    pub fn step_recorded(&mut self, obs: &mut idle::Observation) {
        self.enter();
        self.step_recorded_inner(obs);
        self.leave();
    }

    /// [`Machine::step_recorded`] inside a run call.
    fn step_recorded_inner(&mut self, obs: &mut idle::Observation) {
        self.observe();
        self.sample();
        let from = self.cpu.pc;
        self.board.pc = from;
        self.board.step = self.steps;
        let cycles = {
            let scoped = self.jit.as_deref().is_some_and(Jit::hw_dn_scoped);
            let _pause = sh4_jit::HwDnPause::pause(scoped, self.cpu.fpscr & sh4::cpu::fpscr::DN != 0);
            u64::from(self.cpu.step(&mut idle::Recorder { board: &mut self.board, obs }))
        };
        self.account(cycles);
    }

    /// The bookkeeping of one CPU step that took `cycles` cycles: step count, clock and devices.
    #[inline]
    fn account(&mut self, cycles: u64) {
        self.steps += 1;
        let prev = self.cycles;
        self.cycles += cycles;
        self.advance_devices(prev, self.cycles);
    }

    /// Record the PC about to execute if this step is a sample point (see [`Machine::hot`]).
    #[inline]
    fn sample(&mut self) {
        if let Some(hot) = self.hot.as_mut()
            && self.steps.is_multiple_of(HOT_PERIOD)
        {
            *hot.entry(self.cpu.pc).or_default() += 1;
        }
    }

    /// Run until the cycle clock reaches `target`. Skipping, if enabled, stops exactly at `target`;
    /// so does compiled code in exact timing. With block timing (see [`Machine::set_block_timing`])
    /// the clock may end up to one compiled unit after `target`.
    pub fn run_cycles(&mut self, target: u64) {
        self.stop_at = target;
        self.enter();
        let dn_guard = sh4_jit::HwDnGuard::enter(self.jit.is_some() && self.cpu.fpscr & sh4::cpu::fpscr::DN != 0);
        if dn_guard.is_active()
            && let Some(jit) = self.jit.as_deref_mut()
        {
            jit.set_hw_dn_scoped(true);
        }
        while self.cycles < target {
            self.unit(u64::MAX);
        }
        if dn_guard.is_active()
            && let Some(jit) = self.jit.as_deref_mut()
        {
            jit.set_hw_dn_scoped(false);
        }
        drop(dn_guard);
        self.leave();
    }

    /// Advance every time-based device from cycle `prev` to `now` (see [`advance_devices`]).
    fn advance_devices(&mut self, prev: u64, now: u64) {
        advance_devices(&mut self.board, &mut self.panel_seen, prev, now);
    }

    /// Backward branch to `cpu.pc`, from `from`: profile it, or check whether the loop head is a
    /// candidate for an exact skip.
    #[inline(never)]
    fn idle_backedge(&mut self, from: u32) {
        if self.idle_profile {
            let counts = (self.cpu.store_ops(), self.board.impure_ops);
            self.idle.observe_profile(&self.cpu, counts, self.cycles, self.cpu.retired, from);
        } else if self.idle.candidate(&self.cpu) {
            self.observe_and_skip();
        }
    }

    /// The candidate loop head is `cpu.pc`. Execute one iteration from it through the recording
    /// bus, prove that it is idle (see [`idle`]), and when it is, skip the whole iterations that
    /// end before the next event. The observed iteration is a real execution, so this is exact
    /// whatever the outcome. Never executes past `step_limit`.
    fn observe_and_skip(&mut self) {
        let head = self.cpu.pc;
        if self.steps >= self.step_limit {
            return;
        }
        if self.try_cached(head) != CacheTry::Miss {
            return;
        }
        let start = self.cpu.clone();
        let (c0, s0, r0) = (self.cycles, self.steps, self.cpu.retired);
        let store0 = self.cpu.store_ops();
        let (ccn0, exc0) = (self.cpu.ccn_reads(), self.cpu.exceptions());
        let mut obs = std::mem::take(&mut self.idle.obs_scratch);
        obs.log.clear();
        obs.undo.clear();
        obs.acks = 0;
        obs.failed = None;
        let mut pcs = std::mem::take(&mut self.idle.pcs_scratch);
        pcs.clear();
        let mut ends = std::mem::take(&mut self.idle.ends_scratch);
        ends.clear();
        // `None`: the caller's step limit or stop point ran out before the iteration ended.
        let verdict: Option<Result<(), idle::Reject>> = loop {
            if self.steps >= self.step_limit || self.cycles >= self.stop_at {
                break None;
            }
            if self.steps - s0 >= idle::MAX_ITERATION_STEPS {
                break Some(Err(idle::Reject::State));
            }
            pcs.push(self.cpu.pc);
            self.step_recorded_inner(&mut obs);
            ends.push(self.cycles - c0);
            if let Some(why) = obs.failed {
                break Some(Err(why));
            }
            if self.cpu.store_ops() != store0 {
                break Some(Err(idle::Reject::Store));
            }
            if self.cpu.pc == head {
                break Some(if self.cpu.same_architectural_state(&start) {
                    idle::check(&obs, &self.board)
                } else {
                    Err(idle::Reject::State)
                });
            }
        };
        // An interrupt that the CPU would accept before the next instruction (raised by an event
        // during the iteration, and unmasked) makes the next iteration differ: it starts with the
        // acceptance. The iteration is not idle then.
        let verdict = match verdict {
            Some(Ok(())) if self.interrupt_would_be_taken() => Some(Err(idle::Reject::Acknowledge)),
            other => other,
        };
        match verdict {
            None => {}
            Some(Err(why)) => {
                self.idle.stats.observed += 1;
                self.idle.stats.rejected[why as usize] += 1;
                self.idle.rejected_at(head, why);
            }
            Some(Ok(())) => {
                self.idle.accepted_at(head);
                if let Some(jit) = self.jit.as_deref_mut() {
                    jit.add_idle_stop(head);
                }
                let internal = (self.cpu.ccn_reads() - ccn0, self.cpu.exceptions() - exc0);
                let counts = (self.steps - s0, self.cycles - c0, self.cpu.retired - r0);
                self.idle.stats.observed += 1;
                self.idle.stats.accepted += 1;
                // Fast path: if an existing cached proof matches the exact shape, refresh its
                // `start` and `data_bytes` in place without rebuilding Footprint / Uses.
                if let Some(proof) =
                    self.idle.refresh_matching_cached(head, &start, &pcs, &ends, counts, &obs, &self.board, internal)
                {
                    self.skip_proven(&proof.pcs, &proof.ends, &proof.fp, counts);
                    self.idle.keep(proof);
                } else {
                    let fp = idle::Footprint::of(&obs, &pcs, &self.board);
                    match idle::CachedProof::build(start, pcs.clone(), ends.clone(), counts, fp.clone(), &self.board, internal) {
                        Some(proof) => {
                            self.skip_proven(&proof.pcs, &proof.ends, &proof.fp, counts);
                            self.idle.keep(Box::new(proof));
                        }
                        None => self.skip_proven(&pcs, &ends, &fp, counts),
                    }
                }
            }
        }
        self.idle.obs_scratch = obs;
        self.idle.pcs_scratch = pcs;
        self.idle.ends_scratch = ends;
    }

    /// Skip a proven loop again from its head without executing it, when a cached proof of
    /// `head` applies (see [`idle`]).
    fn try_cached(&mut self, head: u32) -> CacheTry {
        let Some(proof) = self.idle.take_matching_cached(&self.cpu, &self.board) else {
            return CacheTry::Miss;
        };
        let skipped = !self.interrupt_would_be_taken() && {
            let before = self.steps;
            self.skip_proven(&proof.pcs, &proof.ends, &proof.fp, (proof.n, proof.len, proof.instructions));
            self.steps > before
        };
        if skipped {
            // The skipped iterations leave the registers they write as the proof's iteration did.
            proof.restore_written(&mut self.cpu);
            self.idle.accepted_at(head);
            self.idle.stats.cached += 1;
        }
        self.idle.keep(proof);
        if skipped { CacheTry::Skipped } else { CacheTry::MatchedNoSkip }
    }

    /// Whether the CPU would accept an interrupt before its next instruction: unmasked by BL and
    /// above IMASK. Pure: reads the board's pending state.
    fn interrupt_would_be_taken(&mut self) -> bool {
        self.cpu.sr & sh4::cpu::sr::BL == 0
            && matches!(sh4::Bus::pending_interrupt(&mut self.board),
                Some((level, _)) if u32::from(level) > (self.cpu.sr & sh4::cpu::sr::IMASK) >> 4)
    }

    /// Skip the whole iterations of a loop proven idle. The iteration has `n` steps, `len` cycles
    /// and `instructions` retired instructions, its PCs are `pcs`, the cycle at the end of each
    /// step `ends` (from its start), its memory footprint `fp`; the machine is at its head. DREQ-paced
    /// frames that are quiet for `fp` do not end the skip: they run inside the jump (see
    /// `Board::quiet_horizon` and [`Machine::jump_proven`]).
    fn skip_proven(&mut self, pcs: &[u32], ends: &[u64], fp: &idle::Footprint, (n, len, instructions): (u64, u64, u64)) {
        let now = self.cycles;
        // The horizon reads the devices at the clock. Frames may stay behind: it predicts the units of
        // those too.
        self.board.flush_devices();
        let cap = self.board.quiet_horizon(fp, event_cap_base(&self.board, self.panel_seen, self.stop_at, now));
        if cap == u64::MAX || n == 0 || len == 0 {
            return;
        }
        // Strictly before the event: the last skipped iteration ends at or before `cap - 1`.
        let by_cycles = cap.saturating_sub(now + 1) / len;
        let by_steps = self.step_limit.saturating_sub(self.steps) / n;
        let k = by_cycles.min(by_steps);
        if k == 0 {
            return;
        }
        if let Some(hot) = self.hot.as_mut() {
            // Samples that the skipped steps would have taken: the PC of step `i` of the
            // iteration is `pcs[(i - steps) % n]`, `steps` being the step count at the head.
            let (first, end) = (self.steps, self.steps + k * n);
            let mut i = first.next_multiple_of(HOT_PERIOD);
            while i < end {
                let pc = pcs[((i - first) % n) as usize];
                *hot.entry(pc).or_default() += 1;
                i += HOT_PERIOD;
            }
        }
        // Whether they run now or lag.
        self.idle.stats.quiet_frames += self.board.dsp.frames_due(now + k * len) - self.board.dsp.frames_due(now);
        self.jump_proven(now + k * len, pcs, ends, self.steps, len);
        self.steps += k * n;
        self.cpu.retired += k * instructions;
        self.idle.stats.skipped_iterations += k;
    }

    /// A sleeping CPU wakes only on a device event: skip its idle steps up to the next one. Each
    /// sleeping step costs one cycle and one step and changes nothing else.
    fn skip_sleep(&mut self) {
        if sh4::Bus::pending_interrupt(&mut self.board).is_some() {
            return;
        }
        let now = self.cycles;
        let cap = self.event_cap(now);
        if cap == u64::MAX {
            return;
        }
        let k = cap.saturating_sub(now + 1).min(self.step_limit.saturating_sub(self.steps));
        if k == 0 {
            return;
        }
        if let Some(hot) = self.hot.as_mut() {
            let pc = self.cpu.pc;
            let end = self.steps + k;
            let mut i = self.steps.next_multiple_of(HOT_PERIOD);
            while i < end {
                *hot.entry(pc).or_default() += 1;
                i += HOT_PERIOD;
            }
        }
        self.jump(now + k);
        self.steps += k;
    }

    /// The earliest cycle after `now` at which a device or the caller could change what the CPU
    /// sees (see [`event_cap`]).
    fn event_cap(&mut self, now: u64) -> u64 {
        event_cap_cached(&mut self.board, self.panel_seen, self.stop_at, now)
    }

    /// Move the clock to `target` without executing instructions. The caller guarantees that no
    /// event falls in between and that the CPU state at `target` equals the state now.
    fn jump(&mut self, target: u64) {
        let now = self.cycles;
        self.advance_devices(now, target);
        self.skipped_cycles += target - now;
        self.cycles = target;
        self.idle.reset();
    }

    /// [`Machine::jump`] over whole iterations of a proven loop, which may contain quiet DSP
    /// frames (see `Board::quiet_horizon`). The loop runs from the head `now` with `pcs.len()` steps
    /// and `len` cycles per iteration, `steps` steps at the head; `ends` are the step end cycles of
    /// the iteration, relative to its start. Each frame runs at the step that the stepped run would
    /// run it in, so the devices see the same step number and PC (the ESP log records both).
    fn jump_proven(&mut self, target: u64, pcs: &[u32], ends: &[u64], steps: u64, len: u64) {
        let now = self.cycles;
        let n = pcs.len() as u64;
        let mut at = now;
        // Frames that may lag need no position of their own.
        while !self.board.lazy.defer_frames || self.board.esp.log_enabled {
            let frame = self.board.dsp.next_frame_cycle();
            if frame > target {
                break;
            }
            // Iteration `i` from `now` holds the frame: it ends at or after the frame, and the step
            // that ends first at or after it runs the frame.
            let i = (frame - now - 1) / len;
            let within = frame - (now + i * len);
            let j = ends.partition_point(|&e| e < within);
            self.board.step = steps + i * n + j as u64;
            self.board.pc = pcs[j];
            self.advance_devices(at, frame);
            at = frame;
        }
        self.advance_devices(at, target);
        self.skipped_cycles += target - now;
        self.cycles = target;
        self.idle.reset();
    }

    /// Execute one unit of work of at most `max_steps` steps and return the steps it executed
    /// (at least one, unless `max_steps` is zero or the step limit is reached).
    ///
    /// Without the JIT this is one [`Machine::step`]. With it, a compiled block runs when no
    /// interrupt is acceptable, the CPU is awake, its steps fit `max_steps`, and the cycle rule of
    /// the timing mode holds (see [`Machine::set_block_timing`]): in exact timing, the block's
    /// first step ends before the next device event or `stop_at` (every later step checks that cap
    /// itself and ends the run before it), so the block cannot observe the difference; in block
    /// timing, the clock is before that cap, and the run may end up to one unit past it (the
    /// devices then catch up at its end). Otherwise the unit is one interpreter step. With idle
    /// skipping on, a unit is at most [`IDLE_UNIT`] steps, and a unit that starts at a candidate
    /// loop head is an observed iteration (see [`Machine::observe_and_skip`]).
    pub fn run_unit(&mut self, max_steps: u64) -> u64 {
        self.enter();
        let steps = self.unit(max_steps);
        self.leave();
        steps
    }

    /// Run the idle-loop cache / candidate check at the start of a JIT unit. Returns `Some(steps)`
    /// when a skip or recorded observation consumed the unit.
    fn try_idle_unit(&mut self) -> Option<u64> {
        let pc = self.cpu.pc;
        let cache_try = if self.idle.has_cached(pc) && self.steps < self.step_limit {
            let before = self.steps;
            let res = self.try_cached(pc);
            if res == CacheTry::Skipped && self.steps > before {
                #[cfg(feature = "profiling")]
                {
                    self.dispatch.observe_calls += 1;
                    self.dispatch.observe_steps += self.steps - before;
                    self.dispatch.units += 1;
                }
                return Some(self.steps - before);
            }
            res
        } else {
            CacheTry::Miss
        };
        if cache_try == CacheTry::Miss {
            match self.idle.candidate_or_suppress(&self.cpu) {
                idle::Candidate::Yes => {
                    let before = self.steps;
                    self.observe_and_skip();
                    #[cfg(feature = "profiling")]
                    {
                        self.dispatch.observe_calls += 1;
                        self.dispatch.observe_steps += self.steps - before;
                    }
                    if self.steps > before {
                        #[cfg(feature = "profiling")]
                        {
                            self.dispatch.units += 1;
                        }
                        return Some(self.steps - before);
                    }
                }
                idle::Candidate::Suppress => {
                    if let Some(jit) = self.jit.as_deref_mut() {
                        jit.suppress_loop_stop(pc);
                    }
                }
                idle::Candidate::No => {}
            }
        }
        None
    }

    /// [`Machine::run_unit`] inside a run call.
    fn unit(&mut self, max_steps: u64) -> u64 {
        let max_steps = max_steps.min(self.step_limit.saturating_sub(self.steps));
        if max_steps == 0 {
            return 0;
        }
        self.observe();
        if self.jit.is_none() {
            let before = self.steps;
            self.step_inner();
            return self.steps - before;
        }
        let mut max_steps = max_steps;
        if self.hot.is_some() {
            // Units end on sample points, so the sampler sees the PC at every multiple.
            max_steps = max_steps.min(HOT_PERIOD - self.steps % HOT_PERIOD);
        }
        if let Some(jit) = self.jit.as_mut()
            && jit.loop_stops() != self.idle_skip
        {
            jit.set_loop_stops(self.idle_skip);
        }
        if self.idle_skip {
            // No block is longer, and a run with no more steps than that ends after one.
            let unit = if self.idle_search.active() { sh4_jit::MAX_BLOCK_STEPS as u64 } else { IDLE_UNIT };
            max_steps = max_steps.min(unit);
            if let Some(steps) = self.try_idle_unit() {
                return steps;
            }
        }
        let next = {
            let Self { cpu, board, jit, panel_seen, cycles, stop_at, .. } = self;
            let Some(jit) = jit.as_deref_mut() else {
                return 0;
            };
            // Code or flash changed since the last unit (CPU stores, DMA, flash programming).
            let dirty = board.take_dirty_code_pages();
            if !dirty.is_empty() {
                jit.invalidate_pages(&dirty);
            }
            if board.take_flash_written() {
                jit.invalidate_all();
            }
            next_block(jit, cpu, board, *panel_seen, *stop_at, *cycles, max_steps)
        };
        #[cfg(feature = "profiling")]
        {
            self.dispatch.units += 1;
        }
        if let Ok((id, cap)) = next {
            self.sample();
            let steps = self.exec_block(id, cap, max_steps);
            self.idle_search.ran(steps);
            #[cfg(feature = "profiling")]
            {
                self.dispatch.compiled_units += 1;
                self.dispatch.compiled_steps += steps;
            }
            steps
        } else {
            #[cfg(feature = "profiling")]
            if let Err(reason) = next {
                let d = &mut self.dispatch;
                match reason {
                    Fallback::Sleep => d.interp_sleep += 1,
                    Fallback::Irq => d.interp_irq += 1,
                    Fallback::NoBlock => d.interp_no_block += 1,
                    Fallback::StepsCap => d.interp_steps_cap += 1,
                    Fallback::EventCap => d.interp_event_cap += 1,
                }
            }
            if let Some(jit) = self.jit.as_mut() {
                jit.stats.fallback_steps += 1;
            }
            let before = self.steps;
            self.step_inner();
            self.steps - before
        }
    }

    /// Run a compiled block, chaining into the blocks that follow it while the next event `cap`
    /// and the step budget allow, and bring the machine counters and devices up to the end. In
    /// block timing the end may lie past `cap`: the events in between (DSP frames included) are
    /// handled by that final device advance, late by at most one unit.
    fn exec_block(&mut self, id: BlockId, cap: u64, max_steps: u64) -> u64 {
        let Self { cpu, board, jit, panel_seen, cycles, steps, stop_at, block_timing, .. } = self;
        let jit = jit.as_deref_mut().expect("jit checked by run_unit");
        let start_cycles = *cycles;
        let start = Start { cycles: start_cycles, steps: *steps };
        let chain = Chain {
            cycle_limit: if cap == u64::MAX { u64::MAX } else { cap - start_cycles },
            step_limit: max_steps,
        };
        let outcome = {
            let mut host =
                Host { board: &mut *board, panel_seen: &mut *panel_seen, stop_at: *stop_at, resumes: *block_timing };
            jit.run(id, cpu, &mut host, start, chain)
        };
        // The interpreter leaves the board at the PC and step of the last step it ran.
        board.pc = outcome.last_pc;
        board.step = *steps + outcome.steps - 1;
        let end = start_cycles + outcome.cycles;
        advance_devices(board, panel_seen, outcome.synced, end);
        *steps += outcome.steps;
        *cycles = end;
        outcome.steps
    }

    /// Execute `n` steps, calling `trace` with the CPU state and opcode before each one.
    /// Steps are not skipped here: this is the stepped path used by tracing and tests.
    pub fn run(&mut self, n: u64, mut trace: Option<&mut dyn FnMut(&Cpu, u16)>) {
        for _ in 0..n {
            if let Some(t) = trace.as_deref_mut() {
                let op = sh4::Bus::read16(&mut self.board, self.cpu.pc & 0x1FFF_FFFF);
                t(&self.cpu, op);
            }
            self.step();
        }
    }
}

/// Advance every time-based device from cycle `prev` to `now`, lazily (see [`lazy`]): before the
/// devices' next due cycle this only records the lag; at or past it the devices catch up to `prev`
/// and [`advance_now`] does the whole advance `prev..now`, events included.
#[inline]
fn advance_devices(board: &mut Board, panel_seen: &mut usize, prev: u64, now: u64) {
    if now == prev {
        return;
    }
    let lazy = &board.lazy;
    if lazy.due_epoch == lazy.epoch && now < lazy.due {
        lag(board, *panel_seen, prev, now);
        return;
    }
    advance_slow(board, panel_seen, prev, now);
}

/// Record that the devices lag up to `now`; the advance `prev..now` holds no event.
#[inline]
fn lag(board: &mut Board, panel_seen: usize, prev: u64, now: u64) {
    if lazy::CHECK {
        board.check_lag(panel_seen, prev, now);
    }
    #[cfg(feature = "profiling")]
    {
        board.lazy.stats.lagged += 1;
    }
    board.lazy.to = now;
}

/// [`advance_devices`] without a valid due cycle, or with an event due by `now`.
#[inline(never)]
fn advance_slow(board: &mut Board, panel_seen: &mut usize, prev: u64, now: u64) {
    if board.lazy.active {
        if board.lazy.due_epoch != board.lazy.epoch {
            // The devices are at `from`; their due cycle is absolute (see `lazy`).
            let (due, cap) = lazy::due_and_cap(board, *panel_seen, board.lazy.from);
            let lazy = &mut board.lazy;
            (lazy.due, lazy.cap) = (due, cap);
            (lazy.due_epoch, lazy.cap_epoch) = (lazy.epoch, lazy.epoch);
            if now < board.lazy.due {
                #[cfg(feature = "profiling")]
                {
                    board.lazy.stats.lagged_after_due += 1;
                }
                lag(board, *panel_seen, prev, now);
                return;
            }
        }
        debug_assert_eq!(board.lazy.to, prev, "an advance does not start where the last ended");
        board.flush_devices();
    }
    #[cfg(feature = "profiling")]
    {
        board.lazy.stats.full += 1;
    }
    advance_now(board, panel_seen, prev, now);
    let lazy = &mut board.lazy;
    lazy.from = now;
    lazy.to = now;
    lazy.epoch += 1;
}

/// Advance every time-based device from cycle `prev` to `now`, in the order the machine has
/// always used: on-chip timers, DMA completion, a new job-mode DMA job, the DSP frames due by `now`
/// (each with its DREQ-paced units, see [`Board::run_audio_frames`]), IRL raises, panel poll.
fn advance_now(board: &mut Board, panel_seen: &mut usize, prev: u64, now: u64) {
    let delta = now - prev;
    if delta == 0 {
        return;
    }
    board.soc.tick(delta);
    board.soc.dmac.advance(delta);
    if let Some(job) = board.soc.dmac.take_job_except(board.paced_mask()) {
        board.run_dma(job);
    }
    // An event tells the CPU the time, so no frame may lag past it.
    // Cleared first: moving their DMA units is a device access, which must not start them again.
    board.lazy.frames_behind = false;
    board.run_audio_frames(now);
    board.uart.tick(delta);
    if !board.irl_sources.is_empty() {
        board.tick_irl(prev, now);
    }
    if prev / PANEL_POLL_CYCLES != now / PANEL_POLL_CYCLES {
        poll_panel(board, panel_seen, now);
    }
}

/// [`event_cap`] from the cache while nothing changed since it was computed. The value without
/// `stop_at` is the same at every cycle of the lag (see [`lazy`]), and is computed from the lagging
/// devices with their device-relative event times counted from the cycle they are at.
#[inline]
fn event_cap_cached(board: &mut Board, panel_seen: usize, stop_at: u64, now: u64) -> u64 {
    let lazy = &board.lazy;
    let cap = if lazy.cap_epoch == lazy.epoch {
        #[cfg(feature = "profiling")]
        {
            board.lazy.stats.cap_hits += 1;
        }
        board.lazy.cap
    } else {
        event_cap_miss(board, panel_seen, now)
    }
    .min(stop_at);
    if lazy::CHECK {
        let fresh = board.with_eager(|b| event_cap(b, panel_seen, stop_at, now));
        assert_eq!(cap, fresh, "lazy devices: the event cap differs from the eager one");
    }
    cap
}

#[inline(never)]
fn event_cap_miss(board: &mut Board, panel_seen: usize, now: u64) -> u64 {
    #[cfg(feature = "profiling")]
    {
        board.lazy.stats.cap_misses += 1;
    }
    if !board.lazy.active {
        return event_cap_at(board, panel_seen, u64::MAX, now, now);
    }
    // The devices are at `from`; both cycles are absolute (see `lazy`).
    let (due, cap) = lazy::due_and_cap(board, panel_seen, board.lazy.from);
    let lazy = &mut board.lazy;
    (lazy.due, lazy.cap) = (due, cap);
    (lazy.due_epoch, lazy.cap_epoch) = (lazy.epoch, lazy.epoch);
    cap
}

/// The earliest cycle after `now` at which a device or the caller could change what the CPU
/// sees: a timer underflow or overflow, an IRL raise, a DMA completion, the next DSP frame while
/// a DREQ-paced channel is armed, a pending panel reply, or `stop_at`. `u64::MAX` when none is
/// scheduled.
fn event_cap(board: &Board, panel_seen: usize, stop_at: u64, now: u64) -> u64 {
    event_cap_at(board, panel_seen, stop_at, now, now)
}

/// [`event_cap`] at `now` for devices advanced to `at` (`at <= now`, no event in between).
fn event_cap_at(board: &Board, panel_seen: usize, stop_at: u64, at: u64, now: u64) -> u64 {
    let mut cap = event_cap_base_at(board, panel_seen, stop_at, at, now);
    if board.dreq_pending() {
        // A DREQ-paced unit moves at a frame boundary: no skip, and no block in exact timing, may run past
        // it. In block timing that is the frame that ends a transfer (see `Board::frames_due`), and a block may
        // run past it: the frame then runs late, in the device advance at the end of the run (`exec_block`),
        // before anything else is dispatched.
        cap = cap.min(board.frames_due());
    }
    cap
}

/// [`event_cap`] without the DSP frame boundaries: the events that end a proven idle loop's skip
/// whatever the DMA does. Frames are bounded separately (see `Board::quiet_horizon`).
fn event_cap_base(board: &Board, panel_seen: usize, stop_at: u64, now: u64) -> u64 {
    event_cap_base_at(board, panel_seen, stop_at, now, now)
}

/// [`event_cap_base`] at `now` for devices advanced to `at`: the device-relative event times count
/// from `at`.
fn event_cap_base_at(board: &Board, panel_seen: usize, stop_at: u64, at: u64, now: u64) -> u64 {
    let mut cap = stop_at;
    if let Some(c) = board.soc.cycles_to_timer_event() {
        cap = cap.min(at + c);
    }
    if let Some(r) = board.next_irl_raise(now) {
        cap = cap.min(r);
    }
    if let Some(d) = board.soc.dmac.cycles_to_event() {
        cap = cap.min(at + d);
    }
    if let Some(u) = board.uart.cycles_to_event() {
        cap = cap.min(at + u);
    }
    cap.min(panel_cap(board, panel_seen, now))
}

/// The earliest panel poll after `now` that could give the CPU something, `u64::MAX` for none.
fn panel_cap(board: &Board, panel_seen: usize, now: u64) -> u64 {
    let mut cap = touch_cap(board, now).min(switch_cap(board, now));
    if board.soc.scif_out.len() > panel_seen {
        cap = cap.min((now / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES);
    }
    cap
}

/// Hand host bytes written to SCIF since the last poll to the front-panel model and inject its
/// reply, if any, into SCIF channel 2.
#[inline(never)]
fn poll_panel(board: &mut Board, panel_seen: &mut usize, now: u64) {
    let mut reply = Vec::new();
    if board.soc.scif_out.len() > *panel_seen {
        let fresh = board.soc.scif_out[*panel_seen..].to_vec();
        reply = board.panel.host_bytes(&fresh);
        *panel_seen = board.soc.scif_out.len();
    }
    reply.extend(board.panel.touch_reports(now));
    reply.extend(board.panel.switch_reports(now));
    if !reply.is_empty() {
        board.soc.serial_rx_push(2, &reply);
    }
}

/// The first poll boundary at which a queued switch packet is due, `u64::MAX` when none is queued.
fn switch_cap(board: &Board, now: u64) -> u64 {
    board.panel.next_switch_due().map_or(u64::MAX, |due| (due.max(now) / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES)
}

/// The earliest poll boundary at which a touch report is due, `u64::MAX` when the pen is up and
/// no release is waiting. Reports go out at the first poll on or after their due cycle.
fn touch_cap(board: &Board, now: u64) -> u64 {
    let touch = &board.panel.touch;
    if touch.release_pending {
        return (now / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES;
    }
    if touch.down {
        let due = touch.next_due.max(now);
        return (due / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES;
    }
    u64::MAX
}

/// The block to run at `now` and the next event cycle `cap` (`u64::MAX` for none), if the JIT can
/// run one exactly (see [`Machine::run_unit`]).
#[allow(clippy::too_many_arguments, reason = "the machine state the decision reads, passed split for borrowing")]
fn next_block(
    jit: &mut Jit,
    cpu: &Cpu,
    board: &mut Board,
    panel_seen: usize,
    stop_at: u64,
    now: u64,
    max_steps: u64,
) -> Result<(BlockId, u64), Fallback> {
    if cpu.is_sleeping() {
        return Err(Fallback::Sleep);
    }
    if cpu.sr & sh4::cpu::sr::BL == 0
        && let Some((level, _)) = board.pending_interrupt()
        && u32::from(level) > (cpu.sr & sh4::cpu::sr::IMASK) >> 4
    {
        return Err(Fallback::Irq);
    }
    let id = jit.lookup(board, cpu.pc, Key::of_cpu(cpu)).ok_or(Fallback::NoBlock)?;
    if u64::from(jit.info(id).steps) > max_steps {
        return Err(Fallback::StepsCap);
    }
    let cap = event_cap_cached(board, panel_seen, stop_at, now);
    let enters = if jit.block_timing() {
        // Block timing: the run may start while the clock is before the next event, and its last
        // unit may end past it (the devices catch up at the end of the run, see `exec_block`).
        now < cap
    } else {
        // Exact timing: strictly before the next event, because the block's devices are advanced
        // only at its end. The first step must fit; every later step checks the cap itself and
        // ends the run before it.
        cap == u64::MAX || now.saturating_add(MAX_STEP_CYCLES) < cap
    };
    if !enters {
        return Err(Fallback::EventCap);
    }
    Ok((id, cap))
}

/// The host view the JIT runs against: the board and the poll bookkeeping of the machine.
struct Host<'a> {
    board: &'a mut Board,
    panel_seen: &'a mut usize,
    /// The machine's [`Machine::stop_at`].
    stop_at: u64,
    /// Runs go on after device accesses and events (block timing).
    resumes: bool,
}

impl JitHost for Host<'_> {
    type Bus = Board;
    fn bus(&mut self) -> &mut Board {
        &mut *self.board
    }
    fn set_position(&mut self, pc: u32, step: u64) {
        self.board.pc = pc;
        self.board.step = step;
    }
    fn advance(&mut self, from: u64, to: u64) {
        advance_devices(self.board, self.panel_seen, from, to);
    }
    fn resumes(&self) -> bool {
        self.resumes
    }
    fn resume(&mut self, cpu: &Cpu, now: u64) -> Option<Resume> {
        if cpu.is_sleeping() || self.board.code_pages_dirty() || self.board.flash_dirty() {
            return None;
        }
        let irq = self.board.pending_interrupt().map_or(0, |(level, _)| u32::from(level) << 4);
        if cpu.sr & (sh4::cpu::sr::BL | sh4::cpu::sr::IMASK) < irq {
            return None;
        }
        let limit = event_cap_cached(self.board, *self.panel_seen, self.stop_at, now);
        (now < limit).then_some(Resume { limit, irq })
    }
    fn event_state(&self) -> Option<u64> {
        self.resumes.then_some(self.board.lazy.epoch)
    }
}

#[cfg(test)]
mod idle_skip_tests {
    use super::*;

    const HEAD: u32 = 0x0C00_1000;

    /// `bra target` placed at `from`, with its delay slot filled by `nop` by the caller.
    fn bra(from: u32, target: u32) -> u16 {
        let disp = (i64::from(target) - i64::from(from) - 4) / 2;
        0xA000 | ((disp as u16) & 0x0FFF)
    }

    /// A machine with `code` at `HEAD`, the PC there and `r4 = addr`. No timers run, so the only
    /// event cap is the caller's `stop_at`.
    fn machine(code: &[u16], addr: u32) -> Machine {
        let mut m = Machine::new(vec![0; 0x20000], Model::VSynthXt, None);
        for (i, &op) in code.iter().enumerate() {
            sh4::Bus::write16(&mut m.board, HEAD + 2 * i as u32, op);
        }
        m.cpu.pc = HEAD;
        m.cpu.r[4] = addr;
        m
    }

    /// `head: mov.l @r4,r5; mov r5,r6; bra head; nop`: a RAM load and a register move. Its
    /// iteration reads RAM and changes nothing.
    fn stable_loop(addr: u32) -> Machine {
        machine(&[0x6542, 0x6653, bra(HEAD + 4, HEAD), 0x0009], addr)
    }

    /// Run `a` and `b` to the same cycle, `b` with idle skipping and `a` stepping, and check that
    /// their complete state, counters included, is the same.
    fn same_as_stepping(mut a: Machine, mut b: Machine, cycles: u64) -> Machine {
        a.run_cycles(cycles);
        b.idle_skip = true;
        b.run_cycles(cycles);
        assert_eq!(a.state_bytes(), b.state_bytes(), "skipping changed the machine state");
        assert_eq!(a.steps, b.steps);
        assert_eq!(a.cpu.retired, b.cpu.retired);
        b
    }

    #[test]
    fn stable_ram_loop_skips_and_matches_stepping() {
        let b = same_as_stepping(stable_loop(0x0C00_2000), stable_loop(0x0C00_2000), 100_000);
        assert!(b.skipped_cycles > 90_000, "the loop should be skipped: {} cycles", b.skipped_cycles);
        assert!(b.idle.stats.accepted > 0);
    }

    /// A wait loop like the firmware's: `mov.l @r4,r1; tst r1,r1; bt skip; mov.l @r7,r0;
    /// mov r0,r6; cmp/eq r6,r5; skip: bra head; nop`. With the flag at `@r4` set it loads the word
    /// at `@r7` into r0, copies it to r6 and compares it with r5; with the flag clear it leaves r0
    /// and r6 alone. r5 equals the word, so T is set at the head on both paths.
    fn wait_loop() -> Machine {
        let code = [0x6142, 0x2118, 0x8902, 0x6072, 0x6603, 0x3560, bra(HEAD + 12, HEAD), 0x0009];
        let mut m = machine(&code, 0x0C00_2000);
        sh4::Bus::write32(&mut m.board, 0x0C00_2000, 1);
        sh4::Bus::write32(&mut m.board, 0x0C00_2010, 0x1234);
        (m.cpu.r[5], m.cpu.r[7]) = (0x1234, 0x0C00_2010);
        m
    }

    #[test]
    fn a_proof_is_reused_when_only_overwritten_or_unused_state_differs() {
        let mut a = wait_loop();
        let mut b = wait_loop();
        b.idle_skip = true;
        a.run_cycles(100_000);
        b.run_cycles(100_000);
        assert_eq!(a.state_bytes(), b.state_bytes());
        assert!(b.idle.stats.accepted > 0, "the loop is proven on its first entry");
        // Enter again from other code, which leaves different values in r0, r6, FPUL, SPC and
        // INTEVT and clears the flag: the loop now skips the load. One iteration and the load of
        // the next run, then the flag is set again (as a DMA transfer or another CPU path would):
        // the next head visit repeats the previous one, with the stale registers, and the next
        // iteration takes the loading path of the first entry.
        for m in [&mut a, &mut b] {
            m.cpu.pc = HEAD;
            (m.cpu.r[0], m.cpu.r[6], m.cpu.fpul, m.cpu.spc) = (0xDEAD, 0xBEEF, 0x77, 0x0C00_3000);
            m.cpu.ccn.intevt = 0x400;
            sh4::Bus::write32(&mut m.board, 0x0C00_2000, 0);
            for _ in 0..5 {
                m.step();
            }
            assert_eq!(m.cpu.pc, HEAD + 2, "just after the flag load");
            sh4::Bus::write32(&mut m.board, 0x0C00_2000, 1);
        }
        assert_eq!(a.state_bytes(), b.state_bytes());
        let cached = b.idle.stats.cached;
        let stop = a.cycles + 100_000;
        a.run_cycles(stop);
        b.run_cycles(stop);
        assert_eq!(a.state_bytes(), b.state_bytes(), "skipping changed the machine state");
        assert_eq!((a.steps, a.cycles, a.cpu.retired), (b.steps, b.cycles, b.cpu.retired));
        assert!(a.cpu.same_architectural_state(&b.cpu));
        assert_eq!((b.cpu.r[0], b.cpu.r[6], b.cpu.fpul), (0x1234, 0x1234, 0x77));
        assert!(b.idle.stats.cached > cached, "the second entry reuses the first proof: {:?}", b.idle.stats);
        assert!(b.skipped_cycles > 180_000, "both entries are skipped: {} cycles", b.skipped_cycles);
    }

    #[test]
    fn step_limit_is_respected_with_skipping() {
        let mut a = stable_loop(0x0C00_2000);
        let mut b = stable_loop(0x0C00_2000);
        b.idle_skip = true;
        a.step_limit = 5_001;
        b.step_limit = 5_001;
        a.stop_at = u64::MAX;
        b.stop_at = u64::MAX;
        while a.steps < 5_001 {
            a.run_unit(u64::MAX);
        }
        while b.steps < 5_001 {
            b.run_unit(u64::MAX);
        }
        assert_eq!(a.steps, 5_001);
        assert_eq!(b.steps, 5_001);
        assert_eq!(a.state_bytes(), b.state_bytes());
    }

    #[test]
    fn counter_in_ram_is_not_skipped() {
        // head: mov.l @r4,r5; add #1,r5; mov.l r5,@r4; mov #0,r5; bra head; nop
        // The registers repeat at the head, but RAM changes every iteration.
        let code = [0x6542, 0x7501, 0x2452, 0xE500, bra(HEAD + 8, HEAD), 0x0009];
        let b = same_as_stepping(machine(&code, 0x0C00_2000), machine(&code, 0x0C00_2000), 50_000);
        assert_eq!(b.skipped_cycles, 0, "a changing counter must not be skipped");
        assert!(b.idle.stats.rejected[idle::Reject::Net as usize] > 0);
    }

    #[test]
    fn soc_register_read_is_not_skipped() {
        // TMU TCNT0: a counter that changes with time.
        let b = same_as_stepping(stable_loop(0xFFD8_000C), stable_loop(0xFFD8_000C), 50_000);
        assert_eq!(b.skipped_cycles, 0, "a time-varying read must not be skipped");
        assert!(b.idle.stats.rejected[idle::Reject::Load as usize] > 0);
    }

    #[test]
    fn no_op_stores_are_skipped() {
        // head: mov.l @r4,r5; mov.l r5,@r7; bra head; nop. The store writes back the value the
        // RAM word already holds, so the iteration changes nothing and is skipped.
        let make = || {
            let mut m = machine(&[0x6542, 0x2752, bra(HEAD + 4, HEAD), 0x0009], 0x0C00_2000);
            m.cpu.r[7] = 0x0C00_2100;
            m
        };
        let b = same_as_stepping(make(), make(), 50_000);
        assert!(b.skipped_cycles > 40_000, "no-op stores must not block skipping: {} cycles", b.skipped_cycles);
    }

    #[test]
    fn timer_underflow_bounds_the_skip() {
        // TMU channel 0 counts down from 1000 and underflows many times in the run. The loop reads
        // no timer, so only the timer event cap keeps the skip before each underflow.
        let make = || {
            let mut m = stable_loop(0x0C00_2000);
            sh4::Bus::write32(&mut m.board, 0xFFD8_0008, 1_000); // TCOR0
            sh4::Bus::write32(&mut m.board, 0xFFD8_000C, 1_000); // TCNT0
            sh4::Bus::write8(&mut m.board, 0xFFD8_0004, 1); // TSTR: start channel 0
            m
        };
        let b = same_as_stepping(make(), make(), 60_000);
        assert!(b.skipped_cycles > 0, "the loop should still be skipped between underflows");
        let mut b = b;
        let tcr = sh4::Bus::read16(&mut b.board, 0xFFD8_0010); // TCR0: UNF is bit 8
        assert!(tcr & 0x100 != 0, "the timer must underflow in the run");
    }

    #[test]
    fn soc_fifo_read_is_not_skipped() {
        // SCIF receive FIFO data register: a read pops a byte.
        let b = same_as_stepping(stable_loop(0xFFE8_000C), stable_loop(0xFFE8_000C), 50_000);
        assert_eq!(b.skipped_cycles, 0, "a FIFO read must not be skipped");
    }

    #[test]
    fn soc_register_write_is_not_skipped() {
        // head: mov.l r5,@r4; mov r5,r6; bra head; nop, with r4 = a TMU register.
        let code = [0x2452, 0x6653, bra(HEAD + 4, HEAD), 0x0009];
        let b = same_as_stepping(machine(&code, 0xFFD8_0004), machine(&code, 0xFFD8_0004), 50_000);
        assert_eq!(b.skipped_cycles, 0, "a device store must not be skipped");
        assert!(b.idle.stats.rejected[idle::Reject::Store as usize] > 0);
    }

    #[test]
    fn unmasked_interrupts_match_stepping() {
        // Unmasked IRL interrupts at several clock offsets within the loop. The handler at
        // VBR + 0x600 returns at once (`rte`), so the loop runs again after each interrupt. A
        // raise that is still pending at the end of an observed iteration must not be skipped
        // over; the play run (see the report) is what exercises that case in practice.
        for period in [1_000u64, 1_500] {
            for offset in (0..80u64).step_by(9) {
                let make = || {
                    let mut m = stable_loop(0x0C00_2000);
                    m.cpu.sr &= !(sh4::cpu::sr::BL | sh4::cpu::sr::IMASK);
                    m.cpu.vbr = 0x0C00_3000;
                    sh4::Bus::write16(&mut m.board, 0x0C00_3600, 0x002B); // rte
                    sh4::Bus::write16(&mut m.board, 0x0C00_3602, 0x0009); // nop (delay slot)
                    m.board.irl_sources.push(board::IrlSource::new(13, period));
                    m.cycles = offset;
                    m
                };
                let b = same_as_stepping(make(), make(), offset + 3_000);
                assert!(b.board.irl_sources[0].raised > 0, "the interrupt source must raise");
            }
        }
    }

    /// The XT audio DMA as the firmware sets it: ch1 reads 32-byte units from `src` into the DSP
    /// input window, ch0 writes 32-byte units from the DSP output window to `dst`, `count` units each.
    fn paced(m: &mut Machine, src: u32, dst: u32, count: u32) {
        m.board.soc.dmac.enabled = true;
        sh4::Bus::write32(&mut m.board, 0xFFA0_0040, 1); // DMAOR: DME
        for (ch, from, to) in [(1u32, src, 0x0400_0000u32), (0, 0x0401_0000, dst)] {
            let base = 0xFFA0_0000 + 0x10 * ch;
            sh4::Bus::write32(&mut m.board, base, from);
            sh4::Bus::write32(&mut m.board, base + 4, to);
            sh4::Bus::write32(&mut m.board, base + 8, count);
            sh4::Bus::write32(&mut m.board, base + 0xC, 0x9_5045); // external request, 32 bytes, inc/inc, IE
        }
    }

    /// [`same_as_stepping`] for a paced run, also comparing the DSP frame counters.
    fn same_with_frames(mut a: Machine, mut b: Machine, cycles: u64) -> Machine {
        a.run_cycles(cycles);
        b.idle_skip = true;
        b.run_cycles(cycles);
        assert_eq!(a.state_bytes(), b.state_bytes(), "skipping changed the machine state");
        assert_eq!(a.steps, b.steps);
        assert_eq!(a.cpu.retired, b.cpu.retired);
        assert_eq!(a.board.dsp.frames(), b.board.dsp.frames(), "the DSP ran a different number of frames");
        assert_eq!(a.board.dsp.underruns(), b.board.dsp.underruns());
        assert_eq!(a.board.dsp.dropped_frames(), b.board.dsp.dropped_frames());
        assert_eq!(a.board.esp.audio_bytes, b.board.esp.audio_bytes, "area-1 traffic differs");
        assert_eq!(format!("{:?}", a.board.io_log), format!("{:?}", b.board.io_log), "unmodelled I/O differs");
        b
    }

    #[test]
    fn quiet_frames_do_not_end_a_skip() {
        // The loop reads 0x0C002000; the DMA moves 0x0C003000 to the DSP and writes 0x0C004000.
        let b = same_with_frames(
            {
                let mut m = stable_loop(0x0C00_2000);
                paced(&mut m, 0x0C00_3000, 0x0C00_4000, 200);
                m
            },
            {
                let mut m = stable_loop(0x0C00_2000);
                paced(&mut m, 0x0C00_3000, 0x0C00_4000, 200);
                m
            },
            200_000,
        );
        assert!(b.board.dsp.frames() >= 30, "the run must cross frames: {}", b.board.dsp.frames());
        assert!(b.idle.stats.quiet_frames >= 20, "frames must be run inside skips: {}", b.idle.stats.quiet_frames);
        assert!(b.skipped_cycles > 150_000, "the loop should be skipped across frames: {} cycles", b.skipped_cycles);
    }

    #[test]
    fn a_frame_writing_the_loop_read_stops_the_skip() {
        // The loop reads 0x0C002000, which holds 5; ch0 writes the DSP output (zero) there at the
        // first frame, 5442 cycles in. A skip that carried the frame would leave the loaded 5 in the
        // register until the loop's next load, so stops across the frame, at every phase of the
        // loop, must find the register as stepping does.
        let make = || {
            let mut m = stable_loop(0x0C00_2000);
            sh4::Bus::write32(&mut m.board, 0x0C00_2000, 5);
            paced(&mut m, 0x0C00_3000, 0x0C00_2000, 64);
            m
        };
        for stop in 5_500..5_540 {
            let b = same_with_frames(make(), make(), stop);
            let mut a = make();
            a.run_cycles(stop);
            assert_eq!(b.cpu.r[5], a.cpu.r[5], "stop at {stop}");
        }
        let b = same_with_frames(make(), make(), 60_000);
        assert_eq!(b.cpu.r[5], 0, "the frame's zero is loaded by the loop");
        assert!(b.skipped_cycles > 0);
    }

    #[test]
    fn transfer_end_stops_the_skip_at_its_frame() {
        // Both paced transfers end after 3 units: TE at the third frame sets DMTE, which is taken at
        // once with interrupts unmasked. The handler at VBR + 0x600 is an `rte`. The skip must
        // stop before that frame, so the interrupt is taken at the same cycle as when stepping.
        let make = || {
            let mut m = stable_loop(0x0C00_2000);
            m.cpu.sr &= !(sh4::cpu::sr::BL | sh4::cpu::sr::IMASK);
            m.cpu.vbr = 0x0C00_3000;
            sh4::Bus::write16(&mut m.board, 0x0C00_3600, 0x002B); // rte
            sh4::Bus::write16(&mut m.board, 0x0C00_3602, 0x0009); // nop (delay slot)
            sh4::Bus::write16(&mut m.board, 0xFFD0_000C, 0x0500); // IPRC: DMAC level 5
            paced(&mut m, 0x0C00_3000, 0x0C00_4000, 3);
            m
        };
        // The third frame is due at cycle 16327 (`frame_cycle(2)`): stops before it see the units
        // in flight, stops after it see TE, and the sweep covers every phase of the loop there.
        for stop in (16_320..16_340).chain([12_000, 40_000]) {
            let b = same_with_frames(make(), make(), stop);
            let tcr = b.board.soc.dmac.channels[0].tcr;
            assert_eq!(tcr, u32::from(stop < 16_327), "ch0 units left at {stop}");
        }
        let b = same_with_frames(make(), make(), 40_000);
        assert_ne!(b.board.soc.dmac.channels[0].chcr & 2, 0, "ch0 reached TE");
        assert!(b.skipped_cycles > 0, "the loop is still skipped between the frames");
    }

    /// `head: add #1,r0; mov.l r0,@r4; add r0,r1; bra head; nop`: a counting loop with a RAM store.
    fn counting_loop() -> Machine {
        machine(&[0x7001, 0x2402, 0x310C, bra(HEAD + 6, HEAD), 0x0009], 0x0C00_2000)
    }

    /// The JIT in exact timing stops at the stop point like the interpreter; in block timing a run
    /// may end past it, by less than one unit, and the machine is then the interpreter's after the
    /// same number of steps.
    #[test]
    fn block_timing_may_pass_the_stop_point_and_computes_exactly() {
        let mut passed = 0;
        for stop in [1_001u64, 4_097, 20_011, 100_003] {
            let mut reference = counting_loop();
            reference.run_cycles(stop);
            let mut exact = counting_loop();
            exact.enable_jit().expect("JIT");
            exact.run_cycles(stop);
            assert!(exact.jit_stats().is_some_and(|j| j.block_steps > 0), "stop {stop}: no compiled steps");
            assert_eq!(exact.state_bytes(), reference.state_bytes(), "stop {stop}: exact timing differs");

            let mut block = counting_loop();
            block.set_block_timing(true);
            block.enable_jit().expect("JIT");
            assert!(block.jit.as_ref().is_some_and(|j| j.block_timing()), "the JIT takes the machine's mode");
            block.run_cycles(stop);
            assert!(block.cycles >= stop, "stop {stop}: ended at {}", block.cycles);
            assert!(block.cycles < stop + 2 * sh4_jit::MAX_BLOCK_STEPS as u64, "stop {stop}: ended at {}", block.cycles);
            if block.cycles > stop {
                passed += 1;
            }
            let mut stepped = counting_loop();
            while stepped.steps < block.steps {
                stepped.step();
            }
            assert_eq!(stepped.cycles, block.cycles, "stop {stop}: cycles after the same steps");
            assert_eq!(stepped.state_bytes(), block.state_bytes(), "stop {stop}: block timing differs");
        }
        assert!(passed > 0, "no run ended past its stop point");
    }

    #[test]
    fn stop_point_is_respected_with_skipping() {
        // Stop at cycles that fall inside an iteration: the skipper must stop before it.
        for stop in [1_001u64, 4_097, 20_011] {
            let b = same_as_stepping(stable_loop(0x0C00_2000), stable_loop(0x0C00_2000), stop);
            assert_eq!(b.cycles, {
                let mut a = stable_loop(0x0C00_2000);
                a.run_cycles(stop);
                a.cycles
            });
        }
    }
}

#[cfg(test)]
mod uart_event_tests {
    use super::*;

    #[test]
    fn a_character_leaving_the_shifter_is_an_event_and_advances_with_the_devices() {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynthXt, None);
        b.log_new_io = false;
        let mut seen = 0;
        let u = 0x1100_0000;
        for (reg, v) in [(3, 0x80), (0, 12), (1, 0), (3, 0x03), (4, 0x08), (0, 0xB0)] {
            sh4::Bus::write8(&mut b, u + reg, v);
        }
        // One 8N1 character at 31,250 baud is 76,800 CPU cycles at 240 MHz.
        assert_eq!(event_cap_base(&b, seen, u64::MAX, 0), 76_800);
        advance_devices(&mut b, &mut seen, 0, 76_799);
        assert!(b.uart.tx_log.is_empty());
        advance_devices(&mut b, &mut seen, 76_799, 76_800);
        assert_eq!(b.uart.tx_log, vec![0xB0]);
        assert_eq!(event_cap_base(&b, seen, u64::MAX, 76_800), u64::MAX);
    }
}
