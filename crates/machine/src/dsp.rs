//! The ESP effects DSP on the board: host port, frame clock and audio path.
//!
//! The chip is `esp_dsp::Esp19` (GPL-3.0-only, a port of gearmulator's ESP interpreter). The
//! board drives it the way the V-Synth does: host-port bytes arrive through [`Dsp::host_write`]
//! and [`Dsp::host_read`], and the DSP runs one 768-clock program pass per sample at 44.1 kHz.
//!
//! Audio, in the reference frame order (gearmulator `MultiAsic::runForCycles`): program pass,
//! read the outputs, write the inputs for the next frame, frame boundary. The inputs are the 8
//! DMA slots of each frame (area-1 writes, XT), the outputs feed the ch0 window (area-1 reads,
//! XT) and the stereo capture. Frames run only from `advance_devices` (through
//! `Board::run_audio_frames`), so the DSP sees the same cycle boundaries with the interpreter and
//! the JIT (the JIT syncs devices before an access).
//!
//! On the XT the DMA moves one 8-word frame per sample, requested by the gate array (DREQ), so
//! the audio transfer is paced by the sample clock: ch1 moves one unit into the input FIFO just
//! before the frame takes it whole, and ch0 moves one unit of the frame's outputs out just after
//! (see `Board::run_audio_frame`). A frame with no whole input unit runs on zeros and counts as an
//! underrun; an output frame that ch0 does not take is dropped and counted.

use std::collections::VecDeque;

use esp_dsp::{Esp19, FRAME_CLOCKS};
use esp_native::{Compile, Engine as NativeKernels, NativeEsp};

/// SH-4 cycles per second on the board (the CPU clock the timing parameters count).
pub const CPU_HZ: u64 = 240_000_000;
/// DSP sample rate: one program pass per sample.
pub const SAMPLE_RATE: u64 = 44_100;

const fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}
/// `CPU_HZ / SAMPLE_RATE` in lowest terms (800000 / 147). Frame and cycle conversions split their
/// argument by the denominator, so they stay exact in 64 bits without a 128-bit division, which
/// costs about 1% of the emulation thread when it runs for every frame.
const CYCLES_NUM: u64 = CPU_HZ / gcd(CPU_HZ, SAMPLE_RATE);
const CYCLES_DEN: u64 = SAMPLE_RATE / gcd(CPU_HZ, SAMPLE_RATE);

/// `ceil(frames * CPU_HZ / SAMPLE_RATE)`: the cycle at which frame `frames` is due.
const fn frame_to_cycle(frames: u64) -> u64 {
    (frames / CYCLES_DEN) * CYCLES_NUM + (frames % CYCLES_DEN * CYCLES_NUM).div_ceil(CYCLES_DEN)
}

/// `floor(cycle * SAMPLE_RATE / CPU_HZ)`: the frames due by `cycle`.
const fn cycle_to_frames(cycle: u64) -> u64 {
    (cycle / CYCLES_NUM) * CYCLES_DEN + cycle % CYCLES_NUM * CYCLES_DEN / CYCLES_NUM
}
// GRAM layout of the V-Synth program, from its GRAM operations (opcodes 0x20-0x2c, 0x38/0x3c,
// operand m = bits 17:10). A word stored at even offset `m` is read back at `m + 1` one frame
// later, so even offsets are where a writer stores and odd ones where a reader picks it up:
// * core 0 reads 0x21..0x2f (odd): the eight inputs the gate array stores at 0x20..0x2e;
// * core 0 stores 0x70..0x7a, read by core 1 at 0x71..0x7b (core 0 -> core 1 sends);
// * core 1 stores 0xf0..0xfe, read by core 0 at 0xf1..0xff (core 1 -> core 0 returns);
// * core 0 stores its outputs at 0x90..0x9e and 0xa0..0xae (even).
// Writing the inputs anywhere in 0xf0..0xfe overwrites core 1's returns, which removes the
// effects: an earlier layout did that and produced mono, effect-free output.
/// GRAM outputs read each frame for the stereo DAC capture (`0xa0` = Main L, `0xa2` = Main R):
/// core 0's output stores at the even offsets `0xa0..0xae`.
pub const OUTPUT_TAPS: [u8; 8] = [0xa0, 0xa2, 0xa4, 0xa6, 0xa8, 0xaa, 0xac, 0xae];
/// GRAM outputs read each frame for the DMA ch0 return bus back to the SH-4 (used for external
/// audio input routing to `ExtIn`, sampling, and VC-2 Vocal Designer): core 0 stores these at
/// `0x90..0x9e`.
pub const DMA_RETURN_TAPS: [u8; 8] = [0x90, 0x92, 0x94, 0x96, 0x98, 0x9a, 0x9c, 0x9e];
/// GRAM input offset written for each DMA slot of an input frame (slot `j` -> `INPUT_OFFSETS[j]`):
/// the gate-array input words core 0 reads at `0x21..0x2f`.
pub const INPUT_OFFSETS: [u8; 8] = [0x20, 0x22, 0x24, 0x26, 0x28, 0x2a, 0x2c, 0x2e];
/// GRAM input offsets for external stereo Analog Line/Mic Audio In (L, R), read by Core 0 at
/// `0x11` and `0x13` in both V-Synth XT OS and VC-2 Vocal Designer.
pub const EXT_INPUT_OFFSETS: [u8; 2] = [0x10, 0x12];
/// Output taps that form the stereo capture (left, right): GRAM `0xa0` and `0xa2`. With the
/// inputs at 0x20..0x2e these two carry the effected signal and are decorrelated (correlation
/// about 0.99 on patch 1, not 1.0); 0xa8/0xaa repeat them, 0xa4/0xa6 and 0x90..0x9e are silent
/// with the patches tried (0x90..0x9e feed the ch0 DMA return; switching ch0 between them and the
/// DAC taps leaves patch 1's audio bit-identical). Which DAC outputs they drive on the real board is not established.
pub const STEREO_TAPS: (usize, usize) = (0, 1);
/// Most frames in one [`Dsp::run_audio_batch_direct`].
pub(crate) const MAX_BATCH: usize = 32;
/// Words kept in each FIFO; the oldest are dropped beyond this.
const FIFO_LIMIT: usize = 1 << 16;

/// Which implementation runs the chip. Both hold the same state and produce the same output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DspEngine {
    /// gearmulator's C++ ESP engine with its asmjit kernels (`esp-native`). The default.
    #[default]
    Native,
    /// The Rust interpreter (`esp-dsp`).
    Interpreter,
}

/// The chip in one of the two engines. The state moves between them through the chip state image
/// (`esp_dsp::Esp::export_image`), so switching engines loses nothing.
enum Chip {
    Interpreter(Box<Esp19>),
    Native(Box<NativeEsp>),
}

impl Chip {
    /// A chip in power-on state, in `engine`, with the board's 44.1 kHz external clock present
    /// (required by VC-1 D-50, which leaves ESP internal clock bit `cfg[2].7` clear).
    fn power_on(engine: DspEngine, background: bool) -> Self {
        match engine {
            DspEngine::Interpreter => {
                let mut c = Box::new(Esp19::new());
                c.set_external_clock(true);
                Self::Interpreter(c)
            }
            DspEngine::Native => {
                let mut c = Box::new(native_chip(background));
                c.set_external_clock(true);
                Self::Native(c)
            }
        }
    }

    /// A chip in `engine` with the state of `image` (a chip state image from either engine).
    fn from_image(engine: DspEngine, background: bool, image: &[u8]) -> Self {
        let mut chip = Self::power_on(engine, background);
        chip.import(image);
        chip.set_external_clock(true);
        chip
    }

    fn set_external_clock(&mut self, present: bool) {
        match self {
            Self::Interpreter(c) => c.set_external_clock(present),
            Self::Native(c) => c.set_external_clock(present),
        }
    }

    fn engine(&self) -> DspEngine {
        match self {
            Self::Interpreter(_) => DspEngine::Interpreter,
            Self::Native(_) => DspEngine::Native,
        }
    }

    fn export(&self) -> Vec<u8> {
        match self {
            Self::Interpreter(c) => c.export_image(),
            Self::Native(c) => c.export_image(),
        }
    }

    fn import(&mut self, image: &[u8]) {
        // The image comes from `export` of a chip of the same layout, so a failure is a bug.
        match self {
            Self::Interpreter(c) => c.import_image(image).expect("chip state image of this layout"),
            Self::Native(c) => c.import_image(image).expect("chip state image of this layout"),
        }
    }

    /// The chip state as the Rust interpreter's chip, the canonical form the snapshot stores.
    fn canonical(&self) -> Box<Esp19> {
        let mut c = Box::new(Esp19::new());
        c.import_image(&self.export()).expect("chip state image of this layout");
        c
    }

    fn host_write(&mut self, addr: u32, value: u8) {
        match self {
            Self::Interpreter(c) => c.host_write(addr, value),
            Self::Native(c) => c.host_write(addr, value),
        }
    }

    fn host_read(&self, addr: u32) -> u8 {
        match self {
            Self::Interpreter(c) => c.host_read(addr),
            Self::Native(c) => c.host_read(addr),
        }
    }

    fn run_program(&mut self) {
        match self {
            Self::Interpreter(c) => c.run_program(FRAME_CLOCKS),
            Self::Native(c) => c.run_program(FRAME_CLOCKS),
        }
    }

    fn sync(&mut self) {
        match self {
            Self::Interpreter(c) => c.sync(),
            Self::Native(c) => c.sync(),
        }
    }

    fn read_gram(&self, offset: u8) -> i32 {
        match self {
            Self::Interpreter(c) => c.read_gram(offset),
            Self::Native(c) => c.read_gram(offset),
        }
    }

    fn write_gram(&mut self, value: i32, offset: u8) {
        match self {
            Self::Interpreter(c) => c.write_gram(value, offset),
            Self::Native(c) => c.write_gram(value, offset),
        }
    }

    fn read_dint(&self) -> u8 {
        match self {
            Self::Interpreter(c) => c.read_dint(),
            Self::Native(c) => c.read_dint(),
        }
    }

    /// Drain the DINT edges of the last frame, calling `f(before, after)` for each.
    fn drain_dint(&mut self, mut f: impl FnMut(u8, u8)) {
        match self {
            Self::Interpreter(c) => c.drain_dint_edges().for_each(|e| f(e.before, e.after)),
            Self::Native(c) => c.drain_dint_edges().into_iter().for_each(|e| f(e.before, e.after)),
        }
    }
}

/// The native engine's chip: synchronous by default so tests and offline renders do not depend on
/// timing, or background-compiled when driving real-time audio so patch changes do not stall the
/// audio worker thread.
fn native_chip(background: bool) -> NativeEsp {
    let mode = if background { Compile::Background } else { Compile::Synchronous };
    NativeEsp::new(19, NativeKernels::Native, mode).expect("ERAM 2^19 is a supported size")
}

/// Most external audio input frames held at once. Older frames are dropped beyond this.
const EXT_FIFO_LIMIT: usize = 8192;
/// Most frames of [`Dsp::mix_ext_audio`] held at once, 6 ms.
const EXT_MIX_LIMIT: usize = 256;

/// The external input of the next frame, silence where there is none.
fn next_ext(input: &mut VecDeque<[i32; 2]>, mix: &mut VecDeque<i32>) -> [i32; 2] {
    let mix = mix.pop_front().unwrap_or(0);
    input.pop_front().unwrap_or([0, 0]).map(|x| x.saturating_add(mix))
}

/// The DSP chip, its frame count and the audio FIFOs between the board's DMA and the chip.
pub struct Dsp {
    chip: Chip,
    /// Frames run since power-on (frame `k` covers cycles `[k, k+1) * CPU_HZ / SAMPLE_RATE`).
    frames: u64,
    /// Input words from the DMA (slot order), consumed 8 per frame.
    in_words: VecDeque<i32>,
    /// External stereo audio input frames (`[left, right]`, 24-bit left-justified in `i32`),
    /// written to ESP GRAM `0x10`/`0x12` (Analog In L/R) before each frame sync. Transient.
    ext_in_frames: VecDeque<[i32; 2]>,
    /// Audio of other synths, one sample per frame, that is added to the external input. Transient.
    ext_mix: VecDeque<i32>,
    /// Set once external audio has been pushed (cleared by [`Dsp::clear_ext_audio`]). Until then
    /// GRAM `0x10`/`0x12` are left to the program, as before external input existed. Transient.
    ext_active: bool,
    /// Output words for the ch0 window, produced 8 per frame.
    out_words: VecDeque<i32>,
    /// Stereo capture (left, right) per frame, while `capture_limit` allows. Transient.
    capture: Vec<[i32; 2]>,
    /// Frames to capture (0 disables the capture). Transient.
    capture_limit: usize,
    /// All eight output taps per frame, while `taps_limit` allows (diagnostics). Transient.
    taps: Vec<[i32; 8]>,
    /// Frames whose eight taps are kept (0 disables the tap capture). Transient.
    taps_limit: usize,
    /// Frames that ran without a whole input frame (8 words) queued; zeros were fed. Transient.
    underruns: u64,
    /// Output frames dropped because the DREQ-paced ch0 had no unit to take them. Transient.
    dropped: u64,
    /// Stale FIFO words discarded before a DREQ-paced transfer (left by job-mode transfers or a
    /// snapshot). Transient.
    discarded: u64,
    /// IRQ0 falling edges since power-on (diagnostics, not snapshotted).
    irq0_total: u64,
    /// DINT edges of either line since power-on (diagnostics, not snapshotted).
    dint_total: u64,
    /// Whether `frame_program` times each DSP pass (off by default to avoid per-sample clock calls).
    pub time_program: bool,
    /// Wall time spent in the chip's program pass, per frame (diagnostics, not snapshotted).
    run_time: std::time::Duration,
    /// Whether `DspEngine::Native` compiles ESP kernels on a background thread (off by default for
    /// deterministic tests; enabled by the real-time engine worker). Transient.
    native_background: bool,
}

/// The DSP cost report of [`Dsp::cost`].
#[derive(Clone, Debug)]
pub struct DspCost {
    /// Frames run since power-on.
    pub frames: u64,
    /// Wall time spent running frames in this process.
    pub run_time: std::time::Duration,
    /// Native engine only: kernel and interpreter frames, compiles and failures.
    pub native: Option<esp_native::Statistics>,
    /// Native engine only: the kernel gate's last decision (empty before the first frame).
    pub gate: Option<String>,
}

impl Dsp {
    fn with_chip(chip: Chip, frames: u64, in_words: VecDeque<i32>, out_words: VecDeque<i32>) -> Self {
        Self {
            chip,
            frames,
            in_words,
            ext_in_frames: VecDeque::with_capacity(EXT_FIFO_LIMIT),
            ext_mix: VecDeque::with_capacity(EXT_MIX_LIMIT),
            ext_active: false,
            out_words,
            capture: Vec::new(),
            capture_limit: 0,
            taps: Vec::new(),
            taps_limit: 0,
            underruns: 0,
            dropped: 0,
            discarded: 0,
            irq0_total: 0,
            dint_total: 0,
            time_program: false,
            run_time: std::time::Duration::ZERO,
            native_background: false,
        }
    }

    /// A DSP in power-on state, running `engine`.
    #[must_use]
    pub fn new(engine: DspEngine) -> Self {
        Self::with_chip(Chip::power_on(engine, false), 0, VecDeque::new(), VecDeque::new())
    }

    /// The engine running the chip.
    #[must_use]
    pub fn engine(&self) -> DspEngine {
        self.chip.engine()
    }

    /// Switch the chip to `engine`, keeping its state (through the chip state image). Frames,
    /// FIFOs and capture are unchanged.
    pub fn set_engine(&mut self, engine: DspEngine) {
        if self.chip.engine() != engine {
            let image = self.chip.export();
            self.chip = Chip::from_image(engine, self.native_background, &image);
        }
    }

    /// Choose whether `DspEngine::Native` compiles newly loaded ESP microcode on a background
    /// thread (`true`, used by the real-time engine worker so patch switches do not stall audio)
    /// or synchronously (`false`, the default for deterministic tests and offline renders).
    pub fn set_native_background_compile(&mut self, background: bool) {
        if self.native_background == background {
            return;
        }
        self.native_background = background;
        if self.chip.engine() == DspEngine::Native {
            let image = self.chip.export();
            self.chip = Chip::from_image(DspEngine::Native, background, &image);
        }
    }

    /// Host-bus write of byte `addr & 0x3fff` (see `esp_dsp::Esp::host_write`).
    pub fn host_write(&mut self, addr: u32, value: u8) {
        self.chip.host_write(addr, value);
    }

    /// Host-bus read of byte `addr & 3` of the 32-bit host read register.
    #[must_use]
    pub fn host_read(&self, addr: u32) -> u8 {
        self.chip.host_read(addr)
    }

    /// Queue one DMA input word (area-1 write, in slot order).
    pub fn push_input(&mut self, word: i32) {
        if self.in_words.len() >= FIFO_LIMIT {
            self.in_words.pop_front();
        }
        self.in_words.push_back(word);
    }

    /// Queue one external stereo audio input frame (`[left, right]`, 24-bit left-justified `i32`,
    /// same scaling as capture output: full scale `2^31`). Consumed 1 frame per DSP pass at 44.1 kHz.
    pub fn push_ext_audio(&mut self, frame: [i32; 2]) {
        if self.ext_in_frames.len() >= EXT_FIFO_LIMIT {
            self.ext_in_frames.pop_front();
        }
        self.ext_in_frames.push_back(frame);
        self.ext_active = true;
    }

    /// Queue mono audio to be added to both sides of the external input, one sample per frame. It is a queue of
    /// its own, so it needs no input from the host and does not move it.
    pub fn mix_ext_audio(&mut self, samples: impl IntoIterator<Item = i32>) {
        self.ext_mix.extend(samples);
        while self.ext_mix.len() > EXT_MIX_LIMIT {
            self.ext_mix.pop_front();
        }
        self.ext_active = true;
    }

    /// Number of external audio input frames queued and not yet consumed by the DSP.
    #[must_use]
    pub fn ext_audio_backlog(&self) -> usize {
        self.ext_in_frames.len()
    }

    /// Drop the oldest queued external audio input frames until at most `keep` remain. Used by the
    /// worker so the input backlog (and so the input latency) stays bounded when the host has sent
    /// more input than the DSP consumed. Never allocates.
    pub fn trim_ext_audio(&mut self, keep: usize) {
        while self.ext_in_frames.len() > keep {
            self.ext_in_frames.pop_front();
        }
    }

    /// Clear any queued external audio input frames.
    pub fn clear_ext_audio(&mut self) {
        self.ext_in_frames.clear();
        self.ext_mix.clear();
        self.ext_active = false;
    }

    /// Cycle at which the next DSP frame is due: frame `k` runs at `ceil(k * CPU_HZ / SAMPLE_RATE)`,
    /// the first cycle `catch_up` runs it at.
    #[must_use]
    pub fn next_frame_cycle(&self) -> u64 {
        self.frame_cycle(0)
    }

    /// Frames due by cycle `now` that have not run.
    #[must_use]
    pub(crate) fn frames_due(&self, now: u64) -> u64 {
        cycle_to_frames(now).saturating_sub(self.frames)
    }

    /// Cycle at which the frame `ahead` frames after the next one is due (`0` is the next frame).
    #[must_use]
    pub fn frame_cycle(&self, ahead: u64) -> u64 {
        frame_to_cycle(self.frames + 1 + ahead)
    }

    /// Next output word for the ch0 window (area-1 read); 0 when none is ready.
    pub fn pop_output(&mut self) -> i32 {
        self.out_words.pop_front().unwrap_or(0)
    }

    /// Capture the stereo output of the next `frames` frames (0 turns the capture off).
    pub fn set_capture_limit(&mut self, frames: usize) {
        self.capture_limit = frames;
    }

    /// Capture all eight output taps of the next `frames` frames (0 turns the capture off).
    pub fn set_taps_limit(&mut self, frames: usize) {
        self.taps_limit = frames;
    }

    /// The eight output taps so far, one array per frame (slot `j` is `OUTPUT_TAPS[j]`).
    #[must_use]
    pub fn taps(&self) -> &[[i32; 8]] {
        &self.taps
    }

    /// The stereo capture so far, one `[left, right]` pair per frame.
    #[must_use]
    pub fn capture(&self) -> &[[i32; 2]] {
        &self.capture
    }

    /// Take the stereo capture so far (live playback drains it every chunk).
    pub fn take_capture(&mut self) -> Vec<[i32; 2]> {
        std::mem::take(&mut self.capture)
    }

    /// Drain the stereo capture so far while keeping the buffer allocation for the next chunk.
    pub fn drain_capture(&mut self) -> std::vec::Drain<'_, [i32; 2]> {
        self.capture.drain(..)
    }

    /// Discard the stereo capture so far while keeping the buffer allocation.
    pub fn clear_capture(&mut self) {
        self.capture.clear();
    }

    /// Run every frame that is due by absolute CPU cycle `now`.
    pub fn catch_up(&mut self, now: u64) {
        let due = cycle_to_frames(now);
        while self.frames < due {
            self.run_frame();
        }
    }

    /// Diagnostics: the DSP cost so far (frames, wall time in the chip's program pass, and for the native
    /// engine its kernel bookkeeping and the kernel gate's last decision). Not snapshotted.
    #[must_use]
    pub fn cost(&self) -> DspCost {
        let (native, gate) = match &self.chip {
            Chip::Native(c) => (Some(c.statistics()), Some(c.gate_report())),
            Chip::Interpreter(_) => (None, None),
        };
        DspCost { frames: self.frames, run_time: self.run_time, native, gate }
    }

    /// One frame with the input and output FIFOs only (no DMA between the phases).
    fn run_frame(&mut self) {
        let (outs, dma_outs) = self.frame_program();
        self.frame_inputs();
        self.frame_outputs(outs, dma_outs);
    }

    /// Combined fast path for one DREQ-paced audio frame on the native ESP engine: runs the
    /// program pass, reads the 8 DAC taps and 8 DMA return taps, writes the 8 DMA inputs (and
    /// optional external stereo inputs), syncs, captures stereo/tap outputs, and drains DINT edges
    /// in a single FFI call without touching the input/output FIFOs.
    pub(crate) fn run_audio_frame_direct(&mut self, in_words: &[i32; 8]) -> [i32; 8] {
        let ext = if self.ext_active { Some(next_ext(&mut self.ext_in_frames, &mut self.ext_mix)) } else { None };
        let start = self.time_program.then(std::time::Instant::now);
        let (dac_outs, dma_outs, edges, falls) = match &mut self.chip {
            Chip::Native(c) => c.run_audio_frame(FRAME_CLOCKS, Some(in_words), ext.as_ref()),
            Chip::Interpreter(c) => {
                c.run_program(FRAME_CLOCKS);
                let dac = OUTPUT_TAPS.map(|o| c.read_gram(o) << 8);
                let dma = DMA_RETURN_TAPS.map(|o| c.read_gram(o) << 8);
                for (&k, &v) in INPUT_OFFSETS.iter().zip(in_words) {
                    c.write_gram(v >> 8, k);
                }
                if let Some(ext) = ext {
                    c.write_gram(ext[0] >> 8, EXT_INPUT_OFFSETS[0]);
                    c.write_gram(ext[1] >> 8, EXT_INPUT_OFFSETS[1]);
                }
                c.sync();
                let (mut f, mut e) = (0u64, 0u64);
                for edge in c.drain_dint_edges() {
                    e += 1;
                    f += u64::from(edge.before & 1 != 0 && edge.after & 1 == 0);
                }
                (dac, dma, e, f)
            }
        };
        if let Some(start) = start {
            self.run_time += start.elapsed();
        }
        self.frames += 1;
        if self.capture.len() < self.capture_limit {
            self.capture.push([dac_outs[STEREO_TAPS.0], dac_outs[STEREO_TAPS.1]]);
        }
        if self.taps.len() < self.taps_limit {
            self.taps.push(dac_outs);
        }
        self.irq0_total += falls;
        self.dint_total += edges;
        dma_outs
    }

    /// [`Dsp::run_audio_frame_direct`] for each frame of `in_words` in a row (at most
    /// [`MAX_BATCH`]), one FFI call on the native engine.
    pub(crate) fn run_audio_batch_direct(&mut self, in_words: &[[i32; 8]], dma_outs: &mut [[i32; 8]]) {
        let n = in_words.len();
        let Chip::Native(chip) = &mut self.chip else {
            for (words, outs) in in_words.iter().zip(dma_outs) {
                *outs = self.run_audio_frame_direct(words);
            }
            return;
        };
        let mut ext = [[0i32; 2]; MAX_BATCH];
        if self.ext_active {
            for e in &mut ext[..n] {
                *e = next_ext(&mut self.ext_in_frames, &mut self.ext_mix);
            }
        }
        let ext = self.ext_active.then_some(&ext[..n]);
        let mut dac = [[0i32; 8]; MAX_BATCH];
        let start = self.time_program.then(std::time::Instant::now);
        let (edges, falls) = chip.run_audio_frames(FRAME_CLOCKS, in_words, ext, &mut dac[..n], dma_outs);
        if let Some(start) = start {
            self.run_time += start.elapsed();
        }
        self.frames += n as u64;
        let room = self.capture_limit.saturating_sub(self.capture.len());
        self.capture.extend(dac[..n].iter().take(room).map(|d| [d[STEREO_TAPS.0], d[STEREO_TAPS.1]]));
        let room = self.taps_limit.saturating_sub(self.taps.len());
        self.taps.extend(dac[..n].iter().take(room));
        self.irq0_total += falls;
        self.dint_total += edges;
    }

    /// First phase of a frame, in the reference order (gearmulator `MultiAsic::runForCycles`):
    /// the program pass, then the read of the eight DAC outputs (`0xa0..0xae`) and eight DMA ch0
    /// return outputs (`0x90..0x9e`). The DMA may run between the phases.
    pub(crate) fn frame_program(&mut self) -> ([i32; 8], [i32; 8]) {
        if self.time_program {
            let start = std::time::Instant::now();
            self.chip.run_program();
            self.run_time += start.elapsed();
        } else {
            self.chip.run_program();
        }
        // The chip's 24-bit samples are left-justified in the 32-bit DMA word, as the DMA reads them.
        let dac_outs = OUTPUT_TAPS.map(|o| self.chip.read_gram(o) << 8);
        let dma_outs = DMA_RETURN_TAPS.map(|o| self.chip.read_gram(o) << 8);
        (dac_outs, dma_outs)
    }

    /// Second phase: the inputs of the next frame are written from one whole frame of the input
    /// FIFO (8 words, oldest first) plus the stereo external audio input (`GRAM[0x10], GRAM[0x12]`).
    /// With fewer than 8 DMA words queued the frame runs on zeros and counts as an underrun; the
    /// FIFO is left alone, so a frame is never split. Then the frame boundary.
    pub(crate) fn frame_inputs(&mut self) {
        let whole = self.in_words.len() >= INPUT_OFFSETS.len();
        if !whole {
            self.underruns += 1;
        }
        for &k in &INPUT_OFFSETS {
            let v = if whole { self.in_words.pop_front().unwrap_or(0) } else { 0 };
            // The DMA word carries the 24-bit sample above a 8-bit tail (the output is shifted back).
            self.chip.write_gram(v >> 8, k);
        }
        // Only once external audio is connected: an underrun then reads as silence (0), not as a
        // held sample.
        if self.ext_active {
            let ext = next_ext(&mut self.ext_in_frames, &mut self.ext_mix);
            self.chip.write_gram(ext[0] >> 8, EXT_INPUT_OFFSETS[0]);
            self.chip.write_gram(ext[1] >> 8, EXT_INPUT_OFFSETS[1]);
        }
        self.chip.sync();
        self.frames += 1;
    }

    /// Third phase: the eight DMA return outputs (`0x90..0x9e`) go to the ch0 FIFO, the DAC
    /// outputs (`0xa0..0xae`) go to the stereo capture and taps, and the DINT edges are counted.
    pub(crate) fn frame_outputs(&mut self, outs: [i32; 8], dma_outs: [i32; 8]) {
        for &w in &dma_outs {
            if self.out_words.len() >= FIFO_LIMIT {
                self.out_words.pop_front();
            }
            self.out_words.push_back(w);
        }
        if self.capture.len() < self.capture_limit {
            self.capture.push([outs[STEREO_TAPS.0], outs[STEREO_TAPS.1]]);
        }
        if self.taps.len() < self.taps_limit {
            self.taps.push(outs);
        }
        // DINT edges are counted for diagnostics only: the audio interrupt comes from the board's
        // IRL source (see `--irl`), not from DINT (no DINT edge occurs in the play state).
        let (mut falls, mut edges) = (0u64, 0u64);
        self.chip.drain_dint(|before, after| {
            edges += 1;
            falls += u64::from(before & 1 != 0 && after & 1 == 0);
        });
        self.irq0_total += falls;
        self.dint_total += edges;
    }

    /// Drop the queued input words before a DREQ-paced unit is pushed, so that the unit is the
    /// whole next frame: a leftover count would shift every later slot.
    pub(crate) fn discard_inputs(&mut self) {
        self.discarded += self.in_words.len() as u64;
        self.in_words.clear();
    }

    /// Drop the queued output words before a DREQ-paced ch0 takes the frame's outputs (see
    /// [`Dsp::discard_inputs`]).
    pub(crate) fn discard_outputs(&mut self) {
        self.discarded += self.out_words.len() as u64;
        self.out_words.clear();
    }

    /// The frame's outputs were not taken by a DREQ-paced ch0: drop the eight words just queued.
    pub(crate) fn drop_output_frame(&mut self) {
        for _ in 0..OUTPUT_TAPS.len() {
            self.out_words.pop_back();
        }
        self.dropped += 1;
    }

    /// Rebuild the chip after a snapshot load: the chip is put in the default engine, from its
    /// state image (which rebuilds the decoded program and the caches), with the board's external
    /// 44.1 kHz clock enabled.
    pub fn after_load(&mut self) {
        self.set_engine(DspEngine::default());
        self.chip.set_external_clock(true);
    }

    /// An independent copy with the same state and engine (a serialise/deserialise round trip).
    ///
    /// # Errors
    /// Fails if the state cannot be encoded or decoded.
    pub fn duplicate(&self) -> Result<Self, String> {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard()).map_err(|e| e.to_string())?;
        let (mut d, _): (Self, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).map_err(|e| e.to_string())?;
        d.set_native_background_compile(self.native_background);
        d.set_engine(self.engine());
        Ok(d)
    }

    /// Diagnostics: (frames, DINT edges, IRQ0 falling edges, DINT level) since power-on.
    #[must_use]
    pub fn stats(&self) -> (u64, u64, u64, u8) {
        (self.frames, self.dint_total, self.irq0_total, self.chip.read_dint())
    }

    /// Diagnostics: frames that ran without a whole input frame (8 words), since power-on.
    #[must_use]
    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    /// Diagnostics: stale FIFO words discarded before DREQ-paced transfers (0 in a clean run).
    #[must_use]
    pub fn discarded_words(&self) -> u64 {
        self.discarded
    }

    /// Diagnostics: output frames dropped by a DREQ-paced ch0 with no unit armed.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped
    }

    /// Diagnostics: one GRAM word of the chip.
    #[must_use]
    pub fn read_gram(&self, offset: u8) -> i32 {
        self.chip.read_gram(offset)
    }

    /// One frame in the reference order (gearmulator `MultiAsic::runForCycles`): program pass,
    /// read the outputs `0x80..=0xFF`, write the given input, then the frame boundary. Diagnostics
    /// and probes only; the board never calls it.
    pub fn probe_frame(&mut self, inputs: &[(u8, i32)]) -> Vec<i32> {
        self.chip.run_program();
        let outs = (0x80..=0xffu16).map(|o| self.chip.read_gram(o as u8)).collect();
        for &(k, v) in inputs {
            self.chip.write_gram(v, k);
        }
        self.chip.sync();
        self.frames += 1;
        self.chip.drain_dint(|_, _| ());
        outs
    }

    /// Frames run since power-on.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Diagnostics: OR and maximum of the ERAM addresses formed so far (19-bit space). Only the
    /// interpreter tracks them; the native engine reports zeros.
    #[must_use]
    pub fn eram_addr_stats(&self) -> (u32, u32) {
        match &self.chip {
            Chip::Interpreter(c) => (c.runtime().eram.addr_seen_or, c.runtime().eram.addr_seen_max),
            Chip::Native(_) => (0, 0),
        }
    }
}

impl Default for Dsp {
    fn default() -> Self {
        Self::new(DspEngine::default())
    }
}

/// The snapshot form of the DSP: the chip in the canonical (interpreter) state layout, the frame
/// count and the FIFOs. The layout is the one of version 3 and 4 snapshots, whichever engine runs.
impl serde::Serialize for Dsp {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Wire<'a> {
            chip: &'a Esp19,
            frames: u64,
            in_words: &'a VecDeque<i32>,
            out_words: &'a VecDeque<i32>,
        }
        let canonical;
        let chip: &Esp19 = match &self.chip {
            Chip::Interpreter(c) => c,
            Chip::Native(_) => {
                canonical = self.chip.canonical();
                &canonical
            }
        };
        Wire { chip, frames: self.frames, in_words: &self.in_words, out_words: &self.out_words }.serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for Dsp {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Wire {
            chip: Box<Esp19>,
            frames: u64,
            in_words: VecDeque<i32>,
            out_words: VecDeque<i32>,
        }
        let w = Wire::deserialize(d)?;
        // Decoded state: the caller runs `after_load` to rebuild the caches and pick the engine.
        Ok(Self::with_chip(Chip::Interpreter(w.chip), w.frames, w.in_words, w.out_words))
    }
}

/// The snapshot layout of version 3 (chip and frame count only); see `snapshot.rs`.
#[derive(serde::Deserialize)]
pub(crate) struct DspV3 {
    chip: Box<Esp19>,
    frames: u64,
}

impl From<DspV3> for Dsp {
    fn from(v: DspV3) -> Self {
        Self::with_chip(Chip::Interpreter(v.chip), v.frames, VecDeque::new(), VecDeque::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_and_cycle_conversions_match_the_wide_arithmetic() {
        let wide_cycle = |f: u64| (u128::from(f) * u128::from(CPU_HZ)).div_ceil(u128::from(SAMPLE_RATE)) as u64;
        let wide_frames = |c: u64| (u128::from(c) * u128::from(SAMPLE_RATE) / u128::from(CPU_HZ)) as u64;
        let far = [1u64 << 40, 1 << 44, 3_000_000_000_000];
        for base in [0u64, 147 * 1000, 44_100 * 3600 * 24].into_iter().chain(far) {
            for f in base..base + 600 {
                assert_eq!(frame_to_cycle(f), wide_cycle(f), "frame {f}");
                let c = wide_cycle(f);
                for cycle in [c.saturating_sub(1), c, c + 1, c + 5441] {
                    assert_eq!(cycle_to_frames(cycle), wide_frames(cycle), "cycle {cycle}");
                }
            }
        }
    }

    /// Program the chip the way the firmware does: mode 0x34 (program word) at slot 0 and a few
    /// more slots, then the clock and run bits, and a non-trivial GRAM input.
    fn programmed() -> Dsp {
        let mut d = Dsp::default();
        d.host_write(0x2000, 0xfb);
        d.host_write(0x2001, 0x80);
        d.host_write(0x2002, 0x80);
        d.host_write(0x2003, 0x34);
        d.host_write(0x2004, 0xcf);
        d.host_write(0x2005, 0x0f);
        for slot in 0..8u32 {
            let word = 0x0010_0000 + slot * 0x0001_1111;
            for lane in 0..4 {
                d.host_write(4 * slot + lane, (word >> (8 * lane)) as u8);
            }
        }
        d.chip.write_gram(0x0012_3456, 17);
        d
    }

    #[test]
    fn frames_follow_the_cycle_clock() {
        let mut d = Dsp::default();
        d.catch_up(0);
        assert_eq!(d.frames(), 0);
        // A frame completes once `now` passes its sample boundary (5442.9 cycles).
        d.catch_up(CPU_HZ / SAMPLE_RATE);
        assert_eq!(d.frames(), 0);
        d.catch_up(CPU_HZ / SAMPLE_RATE + 1);
        assert_eq!(d.frames(), 1);
        d.catch_up(CPU_HZ);
        assert_eq!(d.frames(), SAMPLE_RATE);
    }

    #[test]
    fn trim_ext_audio_keeps_the_newest_frames_and_never_grows_the_fifo() {
        let mut d = Dsp::default();
        for i in 0..100 {
            d.push_ext_audio([i, -i]);
        }
        d.trim_ext_audio(10);
        assert_eq!(d.ext_audio_backlog(), 10);
        assert_eq!(d.ext_in_frames.front(), Some(&[90, -90]));
        assert_eq!(d.ext_in_frames.back(), Some(&[99, -99]));
        // Trimming to a larger bound than the backlog changes nothing.
        d.trim_ext_audio(64);
        assert_eq!(d.ext_audio_backlog(), 10);
    }

    #[test]
    fn next_frame_cycle_is_the_first_cycle_catch_up_runs_the_frame() {
        let mut d = Dsp::default();
        for k in 0..2000u64 {
            let at = d.next_frame_cycle();
            assert_eq!(at, ((k + 1) * CPU_HZ).div_ceil(SAMPLE_RATE), "frame {k}");
            d.catch_up(at - 1);
            assert_eq!(d.frames(), k, "frame {k} ran early");
            d.catch_up(at);
            assert_eq!(d.frames(), k + 1, "frame {k} did not run at its boundary");
        }
    }

    #[test]
    fn restored_chip_continues_exactly() {
        let mut original = programmed();
        original.catch_up(40 * CPU_HZ / SAMPLE_RATE);
        let mut restored = original.duplicate().expect("duplicate");
        let bytes = bincode::serde::encode_to_vec(&original, bincode::config::standard()).expect("encode");
        let (mut decoded, _): (Dsp, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).expect("decode");
        decoded.after_load();
        original.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        restored.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        decoded.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        let a = bincode::serde::encode_to_vec(&original, bincode::config::standard()).expect("encode");
        let b = bincode::serde::encode_to_vec(&restored, bincode::config::standard()).expect("encode");
        let c = bincode::serde::encode_to_vec(&decoded, bincode::config::standard()).expect("encode");
        assert!(a == b, "duplicate diverges");
        assert!(a == c, "decoded snapshot diverges");
    }

    /// Chip state moves between the engines: an interpreter run that switches to the native
    /// engine half way, and a snapshot taken on one engine and resumed on the other, all match
    /// the uninterrupted interpreter run byte for byte.
    #[test]
    fn engines_exchange_state_exactly() {
        let encode = |d: &Dsp| bincode::serde::encode_to_vec(d, bincode::config::standard()).expect("encode");
        let mut reference = programmed();
        reference.set_engine(DspEngine::Interpreter);
        reference.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        let want = encode(&reference);

        let mut switched = programmed();
        switched.set_engine(DspEngine::Interpreter);
        switched.catch_up(40 * CPU_HZ / SAMPLE_RATE);
        switched.set_engine(DspEngine::Native);
        let snap = encode(&switched);
        switched.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        assert!(encode(&switched) == want, "native continuation after a switch differs");

        let (mut resumed, _): (Dsp, usize) =
            bincode::serde::decode_from_slice(&snap, bincode::config::standard()).expect("decode");
        resumed.after_load();
        assert_eq!(resumed.engine(), DspEngine::Native);
        resumed.catch_up(90 * CPU_HZ / SAMPLE_RATE);
        assert!(encode(&resumed) == want, "snapshot resumed on the native engine differs");
    }
}
