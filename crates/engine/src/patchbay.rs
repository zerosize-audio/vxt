//! Signals between this synth and others, at the rate of the worker's chunks.
//!
//! The worker gives a [`Patchbay`] what the synth plays, and takes from it what others do to the synth, before
//! each chunk of about 37 frames. So an offset arrives with the next 32 frames that the OS renders, and what
//! is heard of the oscillators and of the output is [`machine::voice_mod::OSC_DELAY`] frames old.
//!
//! Nothing here gets into a saved state, a patch or a parameter page: see [`machine::voice_mod`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use machine::Machine;
use machine::dsp::{CPU_HZ, SAMPLE_RATE};
use machine::voice_mod::{self, FAST, MATRIX, OSC_DELAY, frame_at};
pub use machine::voice_mod::{Fast, Voice};

/// What connects the synth to others. It is called on the worker, so it must not wait.
pub trait Patchbay: Send {
    /// Takes the block that comes next: `heard` is what the synth plays, `offsets` starts empty. `heard` can be taken
    /// away for the time of the call, as [`std::mem::swap`] does.
    fn exchange(&mut self, heard: &mut Heard, offsets: &mut Offsets);
}

/// What the synth plays.
#[derive(Clone, Default, Debug)]
pub struct Heard {
    /// The block's first frame, on the timeline of [`crate::AudioPort::send_midi`].
    pub frame: u64,
    /// How many frames the block has: at most [`max_frames`].
    pub frames: usize,
    /// The output, one block's worth.
    pub out: [Vec<f32>; 2],
    /// Both oscillators, all voices together. Silent unless [`Listen::osc`] was set in the block before.
    pub osc: [Vec<f32>; 2],
    /// The voices that sound, newest first. Empty unless [`Listen::voices`] was set in the block before.
    pub voices: Vec<Voice>,
    /// The channel messages that the synth gets in this block, with their frame in it.
    pub midi: Vec<(usize, [u8; 3])>,
}

/// What to put in the next [`Heard`].
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Listen {
    pub osc: [bool; 2],
    pub voices: bool,
}

/// What others do to the synth in one block.
#[derive(Clone, Debug)]
pub struct Offsets {
    frames: usize,
    fast: [Lane; FAST],
    matrix: [Option<f32>; MATRIX],
    ext_in: Lane,
    midi: Vec<(usize, [u8; 3])>,
    pub listen: Listen,
}

#[derive(Clone, Default, Debug)]
struct Lane {
    on: bool,
    values: Vec<f32>,
}

impl Lane {
    fn open(&mut self, frames: usize) -> &mut [f32] {
        if !self.on {
            self.on = true;
            self.values.clear();
            self.values.resize(frames, 0.0);
        }
        &mut self.values
    }
}

impl Default for Offsets {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Offsets {
    fn new(frames: usize) -> Self {
        let lane = Lane { on: false, values: Vec::with_capacity(frames) };
        Self {
            frames: 0,
            fast: std::array::from_fn(|_| lane.clone()),
            matrix: [None; MATRIX],
            ext_in: lane,
            midi: Vec::with_capacity(256),
            listen: Listen::default(),
        }
    }

    /// Starts a block of `frames` frames with nothing routed.
    pub fn clear(&mut self, frames: usize) {
        self.frames = frames;
        for lane in self.fast.iter_mut().chain([&mut self.ext_in]) {
            lane.on = false;
        }
        self.matrix = [None; MATRIX];
        self.midi.clear();
        self.listen = Listen::default();
    }

    /// Plays a channel message on the synth, `frame` frames into the block. The synth gets it like those of the host,
    /// but it is not in [`Heard::midi`]: the patchbay knows of it already.
    pub fn play(&mut self, frame: usize, message: [u8; 3]) {
        self.midi.push((frame, message));
    }

    /// What was given to [`Offsets::play`].
    #[must_use]
    pub fn messages(&self) -> &[(usize, [u8; 3])] {
        &self.midi
    }

    /// One value for each frame, in the unit that [`Fast`] gives. 0 where nothing is written.
    pub fn fast(&mut self, dest: Fast) -> &mut [f32] {
        self.fast[dest.index()].open(self.frames)
    }

    /// Audio that is added to the external input, −1 to 1.
    pub fn ext_in(&mut self) -> &mut [f32] {
        self.ext_in.open(self.frames)
    }

    /// Adds to a destination of the OS's matrix, by its number in the menu. 1 is what one slot can do at most;
    /// what is in between follows the OS's own curve. The OS takes it about 90 times a second.
    pub fn matrix(&mut self, menu: usize, offset: f32) {
        if let Some(sum) = self.matrix.get_mut(menu) {
            *sum = Some(sum.unwrap_or(0.0) + offset);
        }
    }

    /// The sum of what was given to [`Offsets::matrix`], if anything was.
    #[must_use]
    pub fn matrix_offset(&self, menu: usize) -> Option<f32> {
        self.matrix.get(menu).copied().flatten()
    }
}

/// Where the plugin leaves its [`Patchbay`] for the engine. It outlives an engine that is started again.
#[derive(Clone)]
pub struct PatchSlot(Arc<Mutex<Option<Box<dyn Patchbay>>>>);

impl PatchSlot {
    #[must_use]
    pub fn new(bay: impl Patchbay + 'static) -> Self {
        Self(Arc::new(Mutex::new(Some(Box::new(bay)))))
    }

    /// The patchbay, unless an engine still has it.
    fn take(&self) -> Option<Box<dyn Patchbay>> {
        self.lock().take()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Box<dyn Patchbay>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Two configurations have the same patchbay when they share it.
impl PartialEq for PatchSlot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for PatchSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PatchSlot")
    }
}

/// The most frames of a block, for the worker's chunks of `chunk_cycles`.
#[must_use]
pub const fn max_frames(chunk_cycles: u64) -> usize {
    (chunk_cycles * SAMPLE_RATE / CPU_HZ) as usize + SLACK as usize
}

/// How far a block may start from where the last one ended: a chunk can run a little over its end.
const SLACK: u64 = 8;
/// How often the OS is made to compute its matrix while something is routed to it.
const MATRIX_EVERY: u64 = CPU_HZ / 90;
/// The OS computes the matrix when any channel message comes. It does nothing else with the pressure of a
/// single key, and has no source for it.
const NUDGE: [u8; 2] = [0xA0, 0];

/// The worker's side: gives the patchbay its blocks and the machine its offsets.
///
/// ```text
/// before(m, end, ..)   the patchbay gets a block, the machine its offsets
/// played()             what the patchbay plays: the machine gets it with the host's MIDI
/// m.run_cycles(end)
/// play(..)             for each frame that the machine made
/// ```
pub struct Patch {
    /// `None` while the engine before this one, which stops on another thread, still has it.
    bay: Option<Box<dyn Patchbay>>,
    slot: PatchSlot,
    heard: Heard,
    offsets: Offsets,
    out: VecDeque<[f32; 2]>,
    listened: Listen,
    /// The machine's frame at which the next block starts.
    until: u64,
    nudge_at: u64,
    /// The matrix has offsets of ours.
    matrix: bool,
    count: u8,
}

impl Patch {
    /// Connects the machine with the patchbay in `slot`, and lets its voices be modulated.
    #[must_use]
    pub fn new(slot: &PatchSlot, m: &mut Machine, chunk_cycles: u64) -> Self {
        m.set_voice_mod(true);
        let frames = max_frames(chunk_cycles);
        let buffer = || Vec::with_capacity(frames);
        Self {
            bay: slot.take(),
            slot: slot.clone(),
            heard: Heard {
                frame: 0,
                frames: 0,
                out: [buffer(), buffer()],
                osc: [buffer(), buffer()],
                voices: Vec::with_capacity(64),
                midi: Vec::with_capacity(256),
            },
            offsets: Offsets::new(frames),
            out: VecDeque::with_capacity(4096),
            listened: Listen::default(),
            until: 0,
            nudge_at: 0,
            matrix: false,
            count: 0,
        }
    }

    /// Before the machine runs from its present cycle to `end`. `origin` is the cycle of the timeline's frame
    /// 0, and `midi` what the machine will get, by cycle.
    pub fn before(&mut self, m: &mut Machine, end: u64, origin: u64, midi: impl Iterator<Item = (u64, [u8; 3])>) {
        let now = frame_at(m.cycles);
        if now.abs_diff(self.until) > SLACK {
            // The first block, or the first after a rest.
            self.until = now;
            self.out.clear();
            self.out.resize(OSC_DELAY as usize, [0.0; 2]);
        }
        let from = self.until;
        self.until = frame_at(end).max(from + 1);
        let frames = (self.until - from) as usize;
        self.hear(m, from, frames);
        self.heard.frame = from.saturating_sub(frame_at(origin));
        self.heard.midi.clear();
        let room = self.heard.midi.capacity();
        self.heard.midi.extend(midi.take_while(|(cycle, _)| *cycle < end).take(room).map(|(cycle, bytes)| {
            (frame_at(cycle).saturating_sub(from).min(frames as u64 - 1) as usize, bytes)
        }));
        self.offsets.clear(frames);
        self.bay = self.bay.take().or_else(|| self.slot.take());
        if let Some(bay) = &mut self.bay {
            bay.exchange(&mut self.heard, &mut self.offsets);
        }
        self.offset(m, from, frames);
    }

    /// What the patchbay plays on the synth in this block, with the frame on the timeline of [`Heard::frame`].
    pub fn played(&mut self) -> impl Iterator<Item = (u64, [u8; 3])> {
        let first = self.heard.frame;
        self.offsets.midi.drain(..).map(move |(frame, message)| (first + frame as u64, message))
    }

    /// The machine's output of the chunk.
    pub fn play(&mut self, frame: [f32; 2]) {
        if self.out.len() < self.out.capacity() {
            self.out.push_back(frame);
        }
    }

    /// The machine runs for something else than audio: nothing of others reaches it.
    pub fn rest(&mut self, m: &mut Machine) {
        if let Some(v) = m.voice_mod_mut() {
            v.begin(0, 0);
        }
        self.matrix = false;
        self.until = 0;
    }

    fn hear(&mut self, m: &mut Machine, from: u64, frames: usize) {
        for side in &mut self.heard.out {
            side.clear();
        }
        for _ in 0..frames {
            let frame = self.out.pop_front().unwrap_or_default();
            for (side, x) in self.heard.out.iter_mut().zip(frame) {
                side.push(x);
            }
        }
        self.heard.voices.clear();
        if self.listened.voices && voice_mod::is_supported(&m.board) {
            self.heard.voices.extend(voice_mod::voices(&m.board));
        }
        for (i, osc) in self.heard.osc.iter_mut().enumerate() {
            osc.clear();
            osc.resize(frames, 0.0);
            if let Some(v) = m.voice_mod_mut().filter(|_| self.listened.osc[i]) {
                v.read_osc(i, from, osc);
            }
        }
        self.heard.frames = frames;
    }

    fn offset(&mut self, m: &mut Machine, from: u64, frames: usize) {
        let Some(v) = m.voice_mod_mut() else { return };
        self.listened = self.offsets.listen;
        for (i, on) in self.listened.osc.into_iter().enumerate() {
            v.record(i, on);
        }
        v.begin(from, frames);
        for (dest, lane) in Fast::ALL.into_iter().zip(&self.offsets.fast).filter(|(_, lane)| lane.on) {
            v.route(dest, &lane.values);
        }
        for (menu, offset) in self.offsets.matrix.iter().enumerate() {
            if let Some(offset) = offset {
                v.route_matrix(menu, *offset);
            }
        }
        let matrix = v.needs_matrix();
        // Once more after the last route is gone, so that its offset is too.
        if (matrix && m.cycles >= self.nudge_at) || (self.matrix && !matrix) {
            self.count = (self.count + 1) & 0x7F;
            m.board.soc.serial_rx_push(1, &[NUDGE[0], NUDGE[1], self.count]);
            self.nudge_at = m.cycles + MATRIX_EVERY;
        }
        self.matrix = matrix;
        if self.offsets.ext_in.on {
            m.board.dsp.mix_ext_audio(self.offsets.ext_in.values.iter().map(|x| crate::worker::from_f32(*x)));
        }
    }
}

/// The next engine finds it where this one did.
impl Drop for Patch {
    fn drop(&mut self) {
        if let Some(bay) = self.bay.take() {
            *self.slot.lock() = Some(bay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays a key 5 frames into its third block.
    struct Keys(u32);

    impl Patchbay for Keys {
        fn exchange(&mut self, _: &mut Heard, offsets: &mut Offsets) {
            self.0 += 1;
            if self.0 == 3 {
                offsets.play(5, [0x90, 60, 100]);
            }
        }
    }

    #[test]
    fn what_a_patchbay_plays_is_for_one_block_and_has_its_frame() {
        let mut m = Machine::new(vec![0; 0x20000], machine::Model::VSynthXt, None);
        let chunk = crate::Options::default().chunk_cycles;
        let mut patch = Patch::new(&PatchSlot::new(Keys(0)), &mut m, chunk);
        let mut played = Vec::new();
        let mut starts = Vec::new();
        for _ in 0..5 {
            let end = m.cycles + chunk;
            patch.before(&mut m, end, 0, std::iter::empty());
            starts.push(patch.heard.frame);
            played.extend(patch.played());
            m.cycles = end;
        }
        assert_eq!(played, [(starts[2] + 5, [0x90, 60, 100])]);
    }
}
