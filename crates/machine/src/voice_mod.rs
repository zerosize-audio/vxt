//! Modulation of the V-Synth XT OS 2.02's voices from outside, while its own code renders them.
//!
//! The OS renders every sounding voice in one call per 32 output frames, about 1378 times a second. Each
//! parameter that can move while a note sounds is one word of the voice, its *target*: the renderer reads it
//! once and glides to it. [`VoiceMod`] offsets the targets when that call starts and puts them back when it
//! ends, so the OS never sees the offsets, and neither does a patch, a snapshot or a parameter page.
//!
//! Some targets are reached slowly: a send takes 23 ms. The way per step is a fixed share, so the loan aims
//! as far past the wanted value as it takes to land on it within the step.
//!
//! Settings that have no target, such as an envelope's times, go through the OS's own modulation matrix: the
//! offset is added to the sum of the matrix slots, about 90 times a second. No slot is used up.
//!
//! The two oscillators' audio is recorded where the OS has it, before COSM and the amplifier.
//!
//! Without offsets nothing is written to the machine, and its state stays what it is without this module.

#![allow(clippy::cast_precision_loss, reason = "small counts, and samples that are rounded to f32 anyway")]

use sh4::cpu::Cpu;

use crate::board::Board;
use crate::dsp::{CPU_HZ, SAMPLE_RATE};

/// Frames the OS renders in one call.
pub const STEP: usize = 32;
/// Destinations of the OS's matrix, by the number its menu shows, and 0 for "off".
pub const MATRIX: usize = 79;
/// Bytes of one voice.
pub const VOICE_BYTES: u32 = 0x2264;
/// Frames between an oscillator's rendering and its place in [`VoiceMod::read_osc`]: two steps, so that a step
/// that comes late is still in time.
pub const OSC_DELAY: u64 = 2 * STEP as u64;

/// The first voice, as a physical address, and the word that points to the first voice that sounds.
const VOICES: u32 = 0x09fb_1500;
const SOUNDING: u32 = 0x09fa_9078;
/// More voices than the OS has. Nine were seen to sound at once.
const MAX_VOICES: u32 = 64;
/// The largest matrix sum for each destination, by the OS's own numbers.
const LIMITS: u32 = 0x097c_f080;
/// Distance between the same words of the two oscillators and of the two COSMs.
const OSC_STRIDE: u32 = 0x9b4;
const COSM_STRIDE: u32 = 0x164;

/// Share of the way to its target that a value goes in one step.
mod glide {
    pub const LEVEL: f32 = 0.637_95;
    pub const PCM_LEVEL: f32 = 0.395_86;
    pub const SHAPE: f32 = 0.031_25;
    pub const FAST_SHAPE: f32 = 0.2;
    pub const LA: f32 = 0.062;
    pub const SEND: f32 = 0.029_92;
}

/// Where the emulator stops.
pub mod pc {
    /// A voice's renderer starts; the voice is in `r4`.
    pub const VOICE: u32 = 0x894f_7860;
    /// It has returned.
    pub const VOICE_DONE: u32 = 0x894f_4ec6;
    /// An oscillator's 32 stereo frames are ready, at `r14`.
    pub const OSC_DONE: u32 = 0x894f_28b6;
    /// A voice's matrix record is ready for a new note (in `r0`) or for an update (in `r13`).
    pub const RECORD_NEW: u32 = 0x894e_a246;
    /// See [`RECORD_NEW`].
    pub const RECORD: u32 = 0x894e_a318;
    /// The record for the three controls of the multi-effect, which is no voice's, is ready: `r11`.
    pub const RECORD_MFX: u32 = 0x894e_7bd6;
    /// The OS looks if a matrix slot changed: `r9`.
    pub const CHANGED: u32 = 0x894e_6f6c;
    /// The slots of destination `r14` are added up in `r7`.
    pub const SUM: u32 = 0x894e_6fee;
    /// The same for three destinations that have code of their own.
    pub const SUM_CHORUS: u32 = 0x894e_7980;
    /// See [`SUM_CHORUS`].
    pub const SUM_REVERB: u32 = 0x894e_79e0;
    /// See [`SUM_CHORUS`].
    pub const SUM_PAN: u32 = 0x894e_7a42;

    /// All of them, for the JIT, each with the instructions that OS 2.02 has there.
    pub(super) const CODE: [(u32, [u16; 4]); 11] = [
        (VOICE, [0xe017, 0x6143, 0x4018, 0x6753]),
        (VOICE_DONE, [0x60e3, 0xc90f, 0x4008, 0x4008]),
        (OSC_DONE, [0x4f26, 0x6ef6, 0x000b, 0x69f6]),
        (RECORD_NEW, [0x7f04, 0x4f26, 0x6ef6, 0x6df6]),
        (RECORD, [0x4f26, 0x6ef6, 0x6df6, 0x000b]),
        (RECORD_MFX, [0x60d3, 0xc90f, 0x4008, 0x4008]),
        (CHANGED, [0x2998, 0x891a, 0x6583, 0x750c]),
        (SUM, [0xd52d, 0x4e00, 0x60e3, 0x025d]),
        (SUM_CHORUS, [0xd643, 0xe098, 0x600c, 0x026d]),
        (SUM_REVERB, [0xd12b, 0xe09a, 0x600c, 0x021d]),
        (SUM_PAN, [0xd113, 0xe09c, 0x600c, 0x021d]),
    ];

    /// The stops alone.
    pub const ALL: [u32; 11] = {
        let mut all = [0; 11];
        let mut i = 0;
        while i < all.len() {
            all[i] = CODE[i].0;
            i += 1;
        }
        all
    };
}

/// The OS's own number of each destination that its menu shows.
const MENU: [u8; MATRIX] = [
    0, 1, 2, 3, 4, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 5, 6, 7, 8, 29, 30, 31, 32, 33, 34, 35, 36, 37,
    38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 74, 68, 69,
    70, 71, 72, 73, 75, 76, 77, 9, 10, 11, 78,
];
/// The first destination of each group of the OS's "in use" masks.
const GROUPS: [usize; 10] = [1, 5, 9, 12, 24, 29, 41, 46, 57, 68];

/// A parameter with a target, offset once per [`STEP`]. `0` is OSC 1 or COSM 1, `1` the second.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Fast {
    /// In octaves.
    Pitch(u8),
    /// Pulse width of an analog wave, time of a PCM wave; 1 is the whole range.
    Width(u8),
    /// Fat of an analog wave, formant of a PCM wave; 1 is the whole range.
    Fat(u8),
    /// Added to the oscillator's gain, as a share of it.
    Level(u8),
    /// In octaves. Only TVF and the Dual Filter have one.
    Cutoff(u8),
    /// 1 is the whole range. TVF only.
    Resonance(u8),
    /// Added to the amplifier's gain, as a share of it.
    Amp,
    /// 1 is from left to right.
    Pan,
    /// Send to the multi-effect; 1 is the whole range.
    Mfx,
    /// Send to the chorus.
    Chorus,
    /// Send to the reverb.
    Reverb,
}

/// How many [`Fast`] there are.
pub const FAST: usize = 17;

impl Fast {
    /// All of them, in the order of [`Fast::index`].
    pub const ALL: [Self; FAST] = [
        Self::Pitch(0),
        Self::Pitch(1),
        Self::Width(0),
        Self::Width(1),
        Self::Fat(0),
        Self::Fat(1),
        Self::Level(0),
        Self::Level(1),
        Self::Cutoff(0),
        Self::Cutoff(1),
        Self::Resonance(0),
        Self::Resonance(1),
        Self::Amp,
        Self::Pan,
        Self::Mfx,
        Self::Chorus,
        Self::Reverb,
    ];

    /// Its place in [`Fast::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Pitch(i) => i as usize & 1,
            Self::Width(i) => 2 + (i as usize & 1),
            Self::Fat(i) => 4 + (i as usize & 1),
            Self::Level(i) => 6 + (i as usize & 1),
            Self::Cutoff(i) => 8 + (i as usize & 1),
            Self::Resonance(i) => 10 + (i as usize & 1),
            Self::Amp => 12,
            Self::Pan => 13,
            Self::Mfx => 14,
            Self::Chorus => 15,
            Self::Reverb => 16,
        }
    }
}

/// One voice that sounds, as the OS keeps it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Voice {
    /// Its place in the OS's voice memory.
    pub slot: u8,
    /// MIDI key.
    pub key: u8,
    /// OSC 1, OSC 2, COSM 1, COSM 2 and amplifier, −1 to 1. 0 if the part is off.
    pub lfos: [f32; 5],
    /// Pitch, time or pulse width, formant or fat and level of OSC 1, the same of OSC 2, two of COSM 1, two of
    /// COSM 2, and the amplifier; 0 to 1. 0 if the part is off.
    pub envelopes: [f32; 13],
}

/// The renderer of one oscillator, told by the address of its code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wave {
    Off,
    Pcm,
    ExtIn,
    /// Pulse width at `+0x1e8`, from 0 to 1.
    Analog,
    /// The same, but faster, and no fat.
    HqSquare,
    /// Triangle and sine: pulse width from 0 to 0.5.
    Folded,
    /// The LA waves keep the pitch in two other words, and all else in thousandths.
    La,
    /// What the panel calls pulse width is at `+0x26c` for these three.
    Supersaw,
    Feedback,
    CrossMod,
}

/// Offsets of one parameter, one per frame, with the last [`STEP`] frames of the block before.
#[derive(Clone, Default, Debug)]
struct Lane {
    routed: bool,
    values: Vec<f32>,
}

/// A word changed for the length of one call.
#[derive(Clone, Copy, Debug)]
struct Loan {
    addr: u32,
    old: u32,
    new: u32,
}

/// One oscillator's audio of all voices, as a ring over the frames of the machine's clock.
#[derive(Clone, Debug)]
struct Recorder {
    /// Each sample with its frame, so that what nobody took is not added to a lap later.
    ring: Vec<(u64, f32)>,
    /// The frame at which the step being rendered starts, and the voices that are in it.
    step: u64,
    voices: u64,
}

/// Room of a [`Recorder`], in frames. A power of two.
const RING: usize = 4096;

impl Default for Recorder {
    fn default() -> Self {
        Self { ring: vec![(0, 0.0); RING], step: 0, voices: 0 }
    }
}

impl Recorder {
    /// Adds a voice's step, rendered at frame `now`.
    fn add(&mut self, now: u64, slot: u32, samples: &[u8]) {
        let bit = 1 << (slot & 63);
        if self.voices & bit != 0 || now >= self.step + STEP as u64 + STEP as u64 / 2 {
            // Steps follow each other without a gap, although they start a little early or late.
            let next = self.step + STEP as u64;
            self.step = if now.abs_diff(next) <= STEP as u64 { next } else { now };
            self.voices = 0;
        }
        self.voices |= bit;
        for (i, frame) in samples.as_chunks::<8>().0.iter().enumerate() {
            let at = self.step + OSC_DELAY + i as u64;
            let x = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
            let sample = &mut self.ring[at as usize % RING];
            if sample.0 != at {
                *sample = (at, 0.0);
            }
            sample.1 += if x.is_finite() { x / -(i32::MIN as f32) } else { 0.0 };
        }
    }

    fn read(&self, from: u64, out: &mut [f32]) {
        for (at, y) in (from..).zip(out) {
            let (frame, x) = self.ring[at as usize % RING];
            *y = if frame == at { x } else { 0.0 };
        }
    }

    fn clear(&mut self) {
        self.ring.fill((0, 0.0));
        self.voices = 0;
    }
}

/// See the [module](self). It is no part of the machine's state.
#[derive(Clone, Debug)]
pub struct VoiceMod {
    lanes: [Lane; FAST],
    /// First frame of the offsets, on the machine's clock.
    from: u64,
    frames: usize,
    /// By menu number. `None` is not routed.
    matrix: [Option<f32>; MATRIX],
    masks: [u16; GROUPS.len()],
    /// A record was made and the OS has not yet looked for changes in it.
    fresh: bool,
    loans: Vec<Loan>,
    /// Slots whose amplifier was moved in the last step.
    amps: u64,
    recording: [bool; 2],
    osc: [Recorder; 2],
    /// Slot of the voice that renders.
    voice: Option<u32>,
    /// Step at which the last stop was handled, since the dispatcher may look at one twice.
    seen: u64,
}

impl Default for VoiceMod {
    fn default() -> Self {
        Self {
            lanes: Default::default(),
            from: 0,
            frames: 0,
            matrix: [None; MATRIX],
            masks: [0; GROUPS.len()],
            fresh: false,
            loans: Vec::with_capacity(48),
            amps: 0,
            recording: [false; 2],
            osc: Default::default(),
            voice: None,
            seen: u64::MAX,
        }
    }
}

/// The frame that the clock is in.
#[must_use]
pub fn frame_at(cycles: u64) -> u64 {
    (u128::from(cycles) * u128::from(SAMPLE_RATE) / u128::from(CPU_HZ)) as u64
}

fn word(board: &Board, addr: u32) -> u32 {
    board.ram_value(addr & 0x1FFF_FFFF, 4).unwrap_or(0)
}

fn float(board: &Board, addr: u32) -> f32 {
    f32::from_bits(word(board, addr))
}

/// Whether the machine runs the code that this module knows. False while another OS runs, as a card's.
#[must_use]
pub fn is_supported(board: &Board) -> bool {
    pc::CODE.iter().all(|(at, code)| is_code(board, *at, *code))
}

fn is_code(board: &Board, at: u32, code: [u16; 4]) -> bool {
    (at & 0x1FFF_FFFF..).step_by(2).zip(code).all(|(at, op)| board.ram_value(at, 2) == Some(u32::from(op)))
}

/// The voices that sound, newest links first, with the values of their LFOs and envelopes.
pub fn voices(board: &Board) -> impl Iterator<Item = Voice> + '_ {
    let mut next = word(board, SOUNDING) & 0x1FFF_FFFF;
    let mut left = MAX_VOICES;
    std::iter::from_fn(move || {
        let at = next;
        let slot = slot_of(at)?;
        left = left.checked_sub(1)?;
        next = word(board, at) & 0x1FFF_FFFF;
        let on = [0, 1].map(|i| wave(board, at + OSC_STRIDE * i) != Wave::Off);
        let cosm = [0, 1].map(|i| cosm(board, at + COSM_STRIDE * i) != Filter::Off);
        let part = [on[0], on[1], cosm[0], cosm[1], true];
        let value = |on: bool, addr: u32| if on { Some(float(board, addr)).filter(|x| x.is_finite()).unwrap_or(0.0) } else { 0.0 };
        Some(Voice {
            slot: slot as u8,
            key: board.ram_value(at + 0x24, 1).unwrap_or(0) as u8,
            lfos: std::array::from_fn(|i| value(part[i], at + 0x1e70 + 0x98 * i as u32).clamp(-1.0, 1.0)),
            envelopes: std::array::from_fn(|i| {
                let owner = [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4][i];
                value(part[owner], at + 0x183c + 0x70 * i as u32).clamp(0.0, 1.0)
            }),
        })
    })
}

/// The slot of the voice at a physical address, if one can be there.
fn slot_of(at: u32) -> Option<u32> {
    let offset = at.checked_sub(VOICES)?;
    (offset % VOICE_BYTES == 0 && offset / VOICE_BYTES < MAX_VOICES).then_some(offset / VOICE_BYTES)
}

/// What oscillator renders at `osc`, a voice's address plus the oscillator's offset.
fn wave(board: &Board, osc: u32) -> Wave {
    // The three kinds of oscillator have a word each for their renderer.
    let code = [0x984, 0x988, 0x98c].map(|o| word(board, osc + o));
    match code {
        [0x8950_cd90, ..] => Wave::Pcm,
        [0x8950_97d0, ..] => Wave::ExtIn,
        [_, 0x8950_81f0 | 0x8950_8540, _] => Wave::La,
        [_, 0x8950_60e0, _] => Wave::HqSquare,
        [_, 0x8950_7520, _] => Wave::Supersaw,
        [_, 0x8950_7900, _] => Wave::Feedback,
        [_, _, 0x8950_7b60] => Wave::CrossMod,
        [_, 0x8950_94c0 | 0x8950_9030, _] => Wave::Folded,
        [_, 0x8950_4000..0x8950_a000, _] => Wave::Analog,
        _ => Wave::Off,
    }
}

/// How much larger an oscillator's gain is than its target. The LA waves have it for 32 samples together.
fn level_scale(wave: Wave) -> f32 {
    if wave == Wave::La { 32.0 } else { 1.0 }
}

/// What a COSM does, as far as modulation is concerned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Filter {
    Off,
    /// Cutoff in one word, resonance in the other.
    Tvf,
    /// The same, with a resonance that goes further.
    Dynamic,
    /// Two filters, a cutoff each.
    Dual,
    Other,
}

fn cosm(board: &Board, at: u32) -> Filter {
    match word(board, at + 0x14d0) {
        0x8950_2890 => Filter::Tvf,
        0x8950_2920 => Filter::Dynamic,
        0x894f_d090 => Filter::Dual,
        // "Through".
        0x894f_b280 => Filter::Off,
        0x894f_0000..0x8951_0000 => Filter::Other,
        _ => Filter::Off,
    }
}

impl VoiceMod {
    /// Starts the offsets of the next `frames` frames from frame `from` of the machine's clock on. Nothing is routed until
    /// [`VoiceMod::route`] and [`VoiceMod::route_matrix`] say so.
    pub fn begin(&mut self, from: u64, frames: usize) {
        for lane in &mut self.lanes {
            if lane.routed {
                // Keep the end of the last block, as the first step averages over it.
                let end = lane.values.len();
                lane.values.copy_within(end - STEP..end, 0);
                lane.values.truncate(STEP);
            } else {
                lane.values.clear();
            }
            lane.routed = false;
        }
        (self.from, self.frames) = (from, frames);
        self.matrix = [None; MATRIX];
        self.masks = [0; GROUPS.len()];
    }

    /// Offsets a parameter, with one value for each frame.
    pub fn route(&mut self, dest: Fast, offsets: &[f32]) {
        let lane = &mut self.lanes[dest.index()];
        let first = offsets.first().copied().unwrap_or(0.0);
        lane.values.resize(STEP, first);
        lane.values.extend_from_slice(offsets);
        lane.values.resize(STEP + self.frames.max(1), offsets.last().copied().unwrap_or(0.0));
        lane.routed = true;
    }

    /// Offsets a matrix destination by its menu number. 1 is as far as the matrix goes.
    pub fn route_matrix(&mut self, menu: usize, offset: f32) {
        let Some(&dest) = MENU.get(menu).filter(|d| **d > 0) else { return };
        let dest = usize::from(dest);
        self.matrix[menu] = Some(offset);
        if let Some(group) = GROUPS.iter().rposition(|first| *first <= dest) {
            self.masks[group] |= 1 << (dest - GROUPS[group]);
        }
    }

    /// Whether a matrix destination is routed, so that the OS has to be made to compute it again.
    #[must_use]
    pub fn needs_matrix(&self) -> bool {
        self.matrix.iter().any(Option::is_some)
    }

    /// Records an oscillator, or stops.
    pub fn record(&mut self, osc: usize, on: bool) {
        if std::mem::replace(&mut self.recording[osc], on) != on {
            self.osc[osc].clear();
        }
    }

    /// The audio of all voices of an oscillator at `out.len()` frames from frame `from` on, [`OSC_DELAY`] late.
    /// They are kept for 4096 frames.
    pub fn read_osc(&self, osc: usize, from: u64, out: &mut [f32]) {
        self.osc[osc].read(from, out);
    }

    /// Puts back what a voice's renderer still has on loan, so that the memory is the OS's own. Call it before
    /// the machine is encoded.
    pub fn settle(&mut self, board: &mut Board) {
        while let Some(Loan { addr, old, new }) = self.loans.pop() {
            if word(board, addr) == new {
                board.poke(addr, old);
            }
        }
    }

    /// Looks at the next instruction.
    #[inline]
    pub(crate) fn observe(&mut self, cpu: &mut Cpu, board: &mut Board, steps: u64, cycles: u64) {
        // All stops are in this range, and nearly no other instruction that a unit starts with.
        if (0x894e_6f6c..=0x894f_7860).contains(&cpu.pc) && self.seen != steps && pc::ALL.contains(&cpu.pc) {
            self.seen = steps;
            self.stop(cpu, board, cycles);
        }
    }

    fn stop(&mut self, cpu: &mut Cpu, board: &mut Board, cycles: u64) {
        // Another OS, such as a V-Card's, has other code here.
        if !pc::CODE.iter().any(|(at, code)| *at == cpu.pc && is_code(board, *at, *code)) {
            return;
        }
        match cpu.pc {
            pc::VOICE => {
                self.settle(board);
                let at = cpu.r[4] & 0x1FFF_FFFF;
                self.voice = slot_of(at);
                if let Some(slot) = self.voice
                    && (self.amps != 0 || self.lanes.iter().any(|l| l.routed))
                {
                    self.lend(board, at, slot, frame_at(cycles));
                }
            }
            pc::VOICE_DONE => {
                self.settle(board);
                self.voice = None;
            }
            pc::OSC_DONE => {
                let buffer = cpu.r[14] & 0x1FFF_FFFF;
                let osc = match buffer {
                    0x09d2_c810 => 0,
                    0x09d2_c910 => 1,
                    _ => return,
                };
                if let Some(slot) = self.voice.filter(|_| self.recording[osc])
                    && let Some(samples) = board.ram_slice(buffer, STEP * 8)
                {
                    self.osc[osc].add(frame_at(cycles), slot, samples);
                }
            }
            pc::RECORD_NEW | pc::RECORD | pc::RECORD_MFX => {
                let register = match cpu.pc {
                    pc::RECORD_NEW => 0,
                    pc::RECORD => 13,
                    _ => 11,
                };
                let record = cpu.r[register] & 0x1FFF_FFFF;
                self.fresh = true;
                for (group, mask) in self.masks.iter().enumerate().filter(|(_, m)| **m != 0) {
                    let at = record + 0x0c + 2 * (group + usize::from(group >= 7)) as u32;
                    if let Some(old) = board.ram_value(at, 2) {
                        board.poke_half(at, old as u16 | mask);
                    }
                }
            }
            pc::CHANGED => {
                if std::mem::take(&mut self.fresh) && self.needs_matrix() {
                    cpu.r[9] = 1;
                }
            }
            sum => {
                let dest = match sum {
                    pc::SUM_CHORUS => 76,
                    pc::SUM_REVERB => 77,
                    pc::SUM_PAN => 78,
                    _ => cpu.r[14],
                };
                let menu = MENU.iter().position(|d| u32::from(*d) == dest);
                if let Some(offset) = menu.and_then(|m| self.matrix[m]) {
                    let limit = match board.ram_value(LIMITS + 2 * dest, 2) {
                        Some(limit @ 1..=12_000) => limit as f32,
                        // The controls of the multi-effect and the pan have no limit; a full slot adds this.
                        _ => 127.0,
                    };
                    cpu.r[7] = cpu.r[7].wrapping_add_signed((offset * limit).round() as i32);
                }
            }
        }
    }

    /// The offset for the step that starts at `frame`, if there is one: the mean of the [`STEP`] frames before
    /// it, which keeps what is too fast for the steps from turning up as another tone.
    fn offset(&self, dest: Fast, frame: u64) -> Option<f32> {
        let lane = &self.lanes[dest.index()];
        if !lane.routed {
            return None;
        }
        let at = (frame.saturating_sub(self.from) as usize).min(lane.values.len() - STEP);
        Some(lane.values[at..at + STEP].iter().sum::<f32>() / STEP as f32).filter(|x| x.is_finite() && *x != 0.0)
    }

    /// Changes the targets of the voice at `at` until [`VoiceMod::settle`].
    fn lend(&mut self, board: &mut Board, at: u32, slot: u32, frame: u64) {
        for i in 0..2u8 {
            let osc = at + OSC_STRIDE * u32::from(i);
            let wave = wave(board, osc);
            if wave != Wave::Off {
                self.lend_osc(board, osc, wave, i, frame);
            }
            let cosm_at = at + COSM_STRIDE * u32::from(i);
            let filter = cosm(board, cosm_at);
            let has_cutoff = matches!(filter, Filter::Tvf | Filter::Dynamic | Filter::Dual);
            if let Some(octaves) = self.offset(Fast::Cutoff(i), frame).filter(|_| has_cutoff) {
                let open = |x: f32| (x * octaves.exp2()).clamp(0.0005, 1.284);
                self.change(board, cosm_at + 0x1488, open);
                if filter == Filter::Dual {
                    self.change(board, cosm_at + 0x1484, open);
                }
            }
            // −1 at 0, and this at 127.
            let top = if filter == Filter::Dynamic { 0.25 } else { -0.0155 };
            if let Some(more) = self.offset(Fast::Resonance(i), frame).filter(|_| matches!(filter, Filter::Tvf | Filter::Dynamic)) {
                self.change(board, cosm_at + 0x1484, |x| (x + (top + 1.0) * more).clamp(-1.0, top));
            }
        }
        let amp = self.offset(Fast::Amp, frame);
        let bit = 1 << (slot & 63);
        if amp.is_some() || self.amps & bit != 0 {
            // The level ramps by a step that the OS computes only when it moves the level itself. With the
            // largest step it arrives within this call, also on its way back when the route ends.
            for o in [0x16a8, 0x16ac] {
                self.change(board, at + o, |_| 1.0);
            }
            if let Some(more) = amp {
                for o in [0x16b0, 0x16b4] {
                    self.change(board, at + o, |x| (x * (1.0 + more)).clamp(0.0, 4.0));
                }
            }
        }
        self.amps = if amp.is_some() { self.amps | bit } else { self.amps & !bit };
        // Sends are the square of the panel's value.
        let send = |x: f32, more: f32| (x.max(0.0).sqrt() + 0.25 * more).clamp(0.0, 0.25).powi(2);
        let [mfx, pan] = [Fast::Mfx, Fast::Pan].map(|d| self.offset(d, frame));
        if mfx.is_some() || pan.is_some() {
            let [l, r] = [0x1678, 0x167c].map(|o| float(board, at + o).max(0.0));
            let level = send(l.hypot(r) / std::f32::consts::SQRT_2, mfx.unwrap_or(0.0)) * std::f32::consts::SQRT_2;
            let level = if mfx.is_some() { level } else { l.hypot(r) };
            let half = std::f32::consts::FRAC_PI_2;
            let centred = if l + r > 0.0 { r.atan2(l) } else { half / 2.0 };
            let angle = pan.map_or(centred, |p| (centred + p * half).clamp(0.0, half));
            self.glide(board, [at + 0x1678, at + 0x16c8], glide::SEND, 1.0, |_| level * angle.cos());
            self.glide(board, [at + 0x167c, at + 0x16cc], glide::SEND, 1.0, |_| level * angle.sin());
        }
        for (dest, target, now) in [(Fast::Chorus, 0x1684, 0x16d4), (Fast::Reverb, 0x1680, 0x16d0)] {
            if let Some(more) = self.offset(dest, frame) {
                self.glide(board, [at + target, at + now], glide::SEND, 1.0, |x| send(x, more));
            }
        }
    }

    fn lend_osc(&mut self, board: &mut Board, osc: u32, wave: Wave, i: u8, frame: u64) {
        if let Some(octaves) = self.offset(Fast::Pitch(i), frame) {
            let ratio = octaves.exp2();
            if wave == Wave::La {
                self.change(board, osc + 0x214, |x| (x * ratio).clamp(-0.45, 0.45));
                self.glide(board, [osc + 0x244, osc + 0x248], glide::LA, 499.89, |x| x / ratio);
            } else {
                // The ratio to the sample's or table's own pitch.
                self.change(board, osc + 0x164, |x| (x * ratio).clamp(0.0, 64.0));
            }
        }
        let shape = [osc + 0x1e8, osc + 0x1ec];
        let special = [osc + 0x26c, osc + 0x270];
        if let Some(more) = self.offset(Fast::Width(i), frame) {
            match wave {
                Wave::Pcm => self.change(board, osc + 0x170, |x| (x + 6.35 * more).clamp(-3.2, 3.2)),
                Wave::Analog => self.glide(board, shape, glide::SHAPE, 1.0, |x| (x + more).clamp(0.02, 0.98)),
                Wave::HqSquare => self.glide(board, shape, glide::FAST_SHAPE, 1.0, |x| (x + more).clamp(0.02, 0.98)),
                Wave::Folded => self.glide(board, shape, glide::SHAPE, 1.0, |x| (x + 0.5 * more).clamp(0.01, 0.49)),
                Wave::La => self.glide(board, shape, glide::LA, 512.0, |x| (x + 0.00195 * more).clamp(0.000_04, 0.0019)),
                Wave::Supersaw => {
                    self.glide(board, special, glide::FAST_SHAPE, 1.0, |x| (x + 0.0081 * more).clamp(0.0, 0.0075));
                }
                Wave::Feedback => self.glide(board, special, glide::FAST_SHAPE, 1.0, |x| (x + 0.5 * more).clamp(0.0, 0.5)),
                Wave::CrossMod => self.glide(board, special, glide::FAST_SHAPE, 1.0, |x| (x + more).clamp(0.0, 1.0)),
                Wave::ExtIn | Wave::Off => {}
            }
        }
        let fat = [osc + 0x1e0, osc + 0x1e4];
        if let Some(more) = self.offset(Fast::Fat(i), frame) {
            match wave {
                Wave::Pcm => self.change(board, osc + 0x244, |x| (x * (2.0 * more).exp2()).clamp(0.5, 2.0)),
                Wave::Analog | Wave::Folded => self.glide(board, fat, glide::SHAPE, 1.0, |x| (x - 0.498 * more).clamp(0.002, 0.5)),
                Wave::CrossMod => self.glide(board, fat, glide::FAST_SHAPE, 1.0, |x| (x - 0.498 * more).clamp(0.002, 0.5)),
                Wave::La => self.glide(board, fat, glide::LA, 512.0, |x| (x - 0.000_973 * more).clamp(0.000_004, 0.000_977)),
                Wave::HqSquare | Wave::Supersaw | Wave::Feedback | Wave::ExtIn | Wave::Off => {}
            }
        }
        if let Some(more) = self.offset(Fast::Level(i), frame) {
            let per_step = if wave == Wave::Pcm { glide::PCM_LEVEL } else { glide::LEVEL };
            self.glide(board, [osc + 0x174, osc + 0x178], per_step, level_scale(wave), |x| x * (1.0 + more).clamp(0.0, 4.0));
        }
    }

    /// Changes a target so that the value that glides to it, `share` of the way per step, gets to `to(target)`
    /// in one step. The value is `scale` times as large as its target.
    fn glide(&mut self, board: &mut Board, [target, value]: [u32; 2], share: f32, scale: f32, to: impl FnOnce(f32) -> f32) {
        let now = float(board, value) / scale;
        if now.is_finite() {
            self.change(board, target, |x| now + (to(x) - now) / share);
        }
    }

    fn change(&mut self, board: &mut Board, addr: u32, to: impl FnOnce(f32) -> f32) {
        let old = word(board, addr);
        let x = f32::from_bits(old);
        let new = to(x).to_bits();
        if x.is_finite() && f32::from_bits(new).is_finite() && new != old {
            board.poke(addr, new);
            self.loans.push(Loan { addr, old, new });
        }
    }
}
