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
pub mod nand;
pub mod panel;
pub mod sh7750;
mod snapshot;
pub mod uart16550;
pub mod delta;
pub mod video;
#[cfg(test)]
mod xt_check;

pub use board::Board;
/// Snapshot format version; a cached snapshot is only valid for the version it was written with.
pub use snapshot::VERSION as SNAPSHOT_VERSION;
pub use sh4::Cpu;
pub use sh4_jit::Stats as JitStats;
pub use video::Video;

use std::collections::HashMap;

use sh4::Bus as _;
use sh4_jit::{BlockId, Chain, Jit, JitHost, Key, Start};

/// Roland model whose board is being emulated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Model {
    /// Roland V-Synth (no display controller modelled).
    VSynth,
    /// Roland V-Synth XT (display controller at `0x1800_0000`).
    VSynthXt,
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
    /// Live SH-4 `vapp1` 2D draw-call recorder for the 4× HD vector renderer. `None` when disabled
    /// (zero runtime overhead). Transient.
    #[serde(skip)]
    pub hd_recorder: Option<hd_gfx::HdDrawRecorder>,
    /// Last `steps` value passed to `hd_recorder.observe`, preventing duplicate observation on the
    /// same instruction when `observe_and_skip` steps from `run_unit`. Transient.
    #[serde(skip, default = "no_step_limit")]
    hd_observed_step: u64,
}

/// Cycles between front-panel polls (a power of two keeps the check a mask test).
const PANEL_POLL_CYCLES: u64 = 4096;

/// Step interval of the PC sampler (see [`Machine::hot`]).
pub const HOT_PERIOD: u64 = 997;

/// A JIT unit runs at most this many steps when idle skipping is on. Loop heads are stops of the
/// JIT (see `Jit::set_loop_stops`), so the heads are seen without this cap; the cap is still needed
/// for the live bench to skip, which is measured, not explained (see docs/jit.md).
const IDLE_UNIT: u64 = 256;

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
            step_limit: u64::MAX,
            hot: None,
            jit: None,
            hd_recorder: None,
            hd_observed_step: u64::MAX,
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
            if let Some(jit) = self.jit.as_mut() {
                jit.set_extra_stops(&hd_gfx::pc::ALL);
            }
        } else {
            self.hd_recorder = None;
            self.hd_observed_step = u64::MAX;
            if let Some(jit) = self.jit.as_mut() {
                jit.set_temp_stops(None, None);
                jit.set_extra_stops(&[]);
            }
        }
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
    /// then runs compiled blocks where they are exact; the results are the same as without it.
    /// Idle-loop skipping works with it: the dispatcher looks for loop heads between blocks.
    ///
    /// # Errors
    /// Fails if the code generator cannot start on this host.
    pub fn enable_jit(&mut self) -> Result<(), String> {
        let mut jit = Jit::new()?;
        if self.hd_recorder.is_some() {
            jit.set_extra_stops(&hd_gfx::pc::ALL);
        }
        self.jit = Some(Box::new(jit));
        Ok(())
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

    /// The machine state as the bytes of its snapshot encoding (uncompressed). Two machines in the
    /// same state give the same bytes; transient fields are not part of it.
    #[must_use]
    pub fn state_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard()).unwrap_or_default()
    }

    /// The state split into named parts, each as its encoding, for diagnosing divergence.
    #[must_use]
    pub fn state_parts(&self) -> Vec<(&'static str, Vec<u8>)> {
        fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
            bincode::serde::encode_to_vec(v, bincode::config::standard()).unwrap_or_default()
        }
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
    /// fields that the caller controls (stop point, idle settings, logging) are copied as well.
    ///
    /// # Errors
    /// Fails if the state cannot be encoded or decoded.
    pub fn fork(&self) -> Result<Machine, String> {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard()).map_err(|e| e.to_string())?;
        let (mut m, _): (Machine, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).map_err(|e| e.to_string())?;
        m.stop_at = self.stop_at;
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
        Ok(m)
    }

    /// Write a compressed snapshot to `path`.
    ///
    /// # Errors
    /// Fails if the file cannot be created or written, or if the state cannot be encoded.
    pub fn save_state(&self, path: &std::path::Path) -> std::io::Result<()> {
        snapshot::save(self, path)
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

    pub fn step(&mut self) {
        self.observe_hd_gfx();
        self.step_inner();
    }

    fn step_inner(&mut self) {
        let from = self.cpu.pc;
        self.sample();
        self.board.pc = from;
        self.board.step = self.steps;
        let cycles = u64::from(self.cpu.step(&mut self.board));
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
        self.observe_hd_gfx();
        self.sample();
        let from = self.cpu.pc;
        self.board.pc = from;
        self.board.step = self.steps;
        let cycles = u64::from(self.cpu.step(&mut idle::Recorder { board: &mut self.board, obs }));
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

    /// Run until the cycle clock reaches `target`. Skipping, if enabled, stops exactly at `target`.
    pub fn run_cycles(&mut self, target: u64) {
        self.stop_at = target;
        while self.cycles < target {
            self.run_unit(u64::MAX);
        }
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
        if self.try_cached(head) {
            return;
        }
        let start = self.cpu.clone();
        let (c0, s0, r0) = (self.cycles, self.steps, self.cpu.retired);
        let store0 = self.cpu.store_ops();
        let mut obs = idle::Observation::default();
        let mut pcs = Vec::new();
        let mut ends = Vec::new();
        // `None`: the budget ran out before the iteration ended (the caller's step limit, its
        // stop point, or the iteration length). That says nothing about the loop.
        let verdict: Option<Result<(), idle::Reject>> = loop {
            if self.steps >= self.step_limit || self.cycles >= self.stop_at || self.steps - s0 >= idle::MAX_ITERATION_STEPS {
                break None;
            }
            pcs.push(self.cpu.pc);
            self.step_recorded(&mut obs);
            ends.push(self.cycles - c0);
            if self.cpu.pc == head {
                break Some(if !self.cpu.same_architectural_state(&start) {
                    Err(idle::Reject::State)
                } else if self.cpu.store_ops() != store0 {
                    Err(idle::Reject::Store)
                } else {
                    idle::check(&obs, &self.board)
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
                let fp = idle::Footprint::of(&obs, &pcs);
                let (n, len, instructions) = (self.steps - s0, self.cycles - c0, self.cpu.retired - r0);
                self.idle.stats.observed += 1;
                self.idle.stats.accepted += 1;
                // The proof is built before the skip, from the bytes the iteration left as it found them.
                match idle::CachedProof::build(start, pcs.clone(), ends.clone(), (n, len, instructions), fp.clone(), &self.board) {
                    Some(proof) => {
                        self.skip_proven(&proof.pcs, &proof.ends, &proof.fp, (n, len, instructions));
                        self.idle.keep(proof);
                    }
                    None => self.skip_proven(&pcs, &ends, &fp, (n, len, instructions)),
                }
            }
        }
    }

    /// Skip a proven loop again from its head without executing it, when the cached proof of
    /// `head` applies (see [`idle`]). False when there is none, it does not apply, or no whole
    /// iteration fits before the next event; the caller then observes the iteration.
    fn try_cached(&mut self, head: u32) -> bool {
        let Some(proof) = self.idle.take_cached(head) else {
            return false;
        };
        let hit = proof.applies(&self.cpu, &self.board) && !self.interrupt_would_be_taken();
        let skipped = hit && {
            let before = self.steps;
            self.skip_proven(&proof.pcs, &proof.ends, &proof.fp, (proof.n, proof.len, proof.instructions));
            self.steps > before
        };
        if skipped {
            self.idle.accepted_at(head);
            self.idle.stats.cached += 1;
        }
        self.idle.keep(proof);
        skipped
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
        let frames = self.board.dsp.frames();
        self.jump_proven(now + k * len, pcs, ends, self.steps, len);
        self.idle.stats.quiet_frames += self.board.dsp.frames() - frames;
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
    fn event_cap(&self, now: u64) -> u64 {
        event_cap(&self.board, self.panel_seen, self.stop_at, now)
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
        loop {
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
    /// Without the JIT this is one [`Machine::step`]. With it, a compiled block runs when the
    /// block cannot observe the difference: no interrupt is acceptable, the CPU is awake, the
    /// block's worst-case cycles end before the next device event or `stop_at`, and its steps
    /// fit `max_steps`. Otherwise the unit is one interpreter step. With idle skipping on, a unit
    /// is at most [`IDLE_UNIT`] steps, and a unit that starts at a candidate loop head is an
    /// observed iteration (see [`Machine::observe_and_skip`]).
    pub fn run_unit(&mut self, max_steps: u64) -> u64 {
        let max_steps = max_steps.min(self.step_limit.saturating_sub(self.steps));
        if max_steps == 0 {
            return 0;
        }
        self.observe_hd_gfx();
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
            max_steps = max_steps.min(IDLE_UNIT);
            if self.idle.candidate(&self.cpu) {
                let before = self.steps;
                self.observe_and_skip();
                if self.steps > before {
                    return self.steps - before;
                }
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
        if let Some((id, cap)) = next {
            self.sample();
            self.exec_block(id, cap, max_steps)
        } else {
            if let Some(jit) = self.jit.as_mut() {
                jit.stats.fallback_steps += 1;
            }
            let before = self.steps;
            self.step_inner();
            self.steps - before
        }
    }

    /// Run a compiled block, chaining into the blocks that follow it while the next event `cap`
    /// and the step budget allow, and bring the machine counters and devices up to the end.
    fn exec_block(&mut self, id: BlockId, cap: u64, max_steps: u64) -> u64 {
        let Self { cpu, board, jit, panel_seen, cycles, steps, .. } = self;
        let jit = jit.as_deref_mut().expect("jit checked by run_unit");
        let start_cycles = *cycles;
        let start = Start { cycles: start_cycles, steps: *steps };
        let chain = Chain {
            cycle_limit: if cap == u64::MAX { u64::MAX } else { cap - start_cycles },
            step_limit: max_steps,
        };
        let outcome = {
            let mut host = Host { board: &mut *board, panel_seen: &mut *panel_seen };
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

/// Advance every time-based device from cycle `prev` to `now`, in the order the machine has
/// always used: on-chip timers, DMA completion, a new job-mode DMA job, the DSP frames due by `now`
/// (each with its DREQ-paced units, see [`Board::run_audio_frames`]), IRL raises, panel poll.
fn advance_devices(board: &mut Board, panel_seen: &mut usize, prev: u64, now: u64) {
    let delta = now - prev;
    if delta == 0 {
        return;
    }
    board.soc.tick(delta);
    board.soc.dmac.advance(delta);
    if let Some(job) = board.soc.dmac.take_job_except(board.paced_mask()) {
        board.run_dma(job);
    }
    board.run_audio_frames(now);
    board.uart.tick(delta);
    if !board.irl_sources.is_empty() {
        board.tick_irl(prev, now);
    }
    if prev / PANEL_POLL_CYCLES != now / PANEL_POLL_CYCLES {
        poll_panel(board, panel_seen, now);
    }
}

/// The earliest cycle after `now` at which a device or the caller could change what the CPU
/// sees: a timer underflow or overflow, an IRL raise, a DMA completion, the next DSP frame while
/// a DREQ-paced channel is armed, a pending panel reply, or `stop_at`. `u64::MAX` when none is
/// scheduled.
fn event_cap(board: &Board, panel_seen: usize, stop_at: u64, now: u64) -> u64 {
    let mut cap = event_cap_base(board, panel_seen, stop_at, now);
    if board.dreq_pending() {
        // A DREQ-paced unit moves at a frame boundary: no block or skip may run past it.
        cap = cap.min(board.dsp.next_frame_cycle());
    }
    cap
}

/// [`event_cap`] without the DSP frame boundaries: the events that end a proven idle loop's skip
/// whatever the DMA does. Frames are bounded separately (see `Board::quiet_horizon`).
fn event_cap_base(board: &Board, panel_seen: usize, stop_at: u64, now: u64) -> u64 {
    let mut cap = stop_at;
    if let Some(c) = board.soc.cycles_to_timer_event() {
        cap = cap.min(now + c);
    }
    if let Some(r) = board.next_irl_raise(now) {
        cap = cap.min(r);
    }
    if let Some(d) = board.soc.dmac.cycles_to_event() {
        cap = cap.min(now + d);
    }
    if let Some(u) = board.uart.cycles_to_event() {
        cap = cap.min(now + u);
    }
    if board.soc.scif_out.len() > panel_seen {
        cap = cap.min((now / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES);
    }
    cap = cap.min(touch_cap(board, now));
    cap = cap.min(switch_cap(board, now));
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
) -> Option<(BlockId, u64)> {
    if cpu.is_sleeping() {
        return None;
    }
    if cpu.sr & sh4::cpu::sr::BL == 0
        && let Some((level, _)) = board.pending_interrupt()
        && u32::from(level) > (cpu.sr & sh4::cpu::sr::IMASK) >> 4
    {
        return None;
    }
    let id = jit.lookup(board, cpu.pc, Key::of_cpu(cpu))?;
    let info = jit.info(id);
    if u64::from(info.steps) > max_steps {
        return None;
    }
    // Strictly before the next event: the block's devices are advanced only at its end.
    let cap = event_cap(board, panel_seen, stop_at, now);
    if cap != u64::MAX && now.saturating_add(info.max_cycles) >= cap {
        return None;
    }
    Some((id, cap))
}

/// The host view the JIT runs against: the board and the poll bookkeeping of the machine.
struct Host<'a> {
    board: &'a mut Board,
    panel_seen: &'a mut usize,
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
