//! MIDI realtime clock for the emulated XT, generated from the host transport.
//!
//! The XT can slave its arpeggio and tempo-synced LFOs and delays to MIDI clock. This turns the
//! host's tempo and play position into the bytes such a master sends: 24 clock ticks per beat at
//! their exact positions inside the audio block, Start or Song Position Pointer + Continue when
//! playback begins, Stop when it ends, and a Stop/Start again when the host jumps (loop wrap,
//! relocate).
//!
//! Allocation-free: a block's messages go into a fixed [`Block`].

/// Clock ticks per beat (quarter note).
const PPQN: f64 = 24.0;
/// Song Position Pointer counts sixteenth notes: 4 per beat.
const SIXTEENTHS_PER_BEAT: f64 = 4.0;
/// A host position further than this from where the previous block ended is a jump. One tick is
/// well above float noise in the host's position and well below any real relocate.
const JUMP_TOLERANCE_BEATS: f64 = 1.0 / PPQN;
/// Positions closer to the start of the song than this are the start (Start, not a pointer).
const SONG_START_BEATS: f64 = 1.0 / (2.0 * PPQN);
/// Rounding slack when turning a tick position into a tick index.
const EPSILON: f64 = 1e-6;

const CLOCK: u8 = 0xF8;
const START: u8 = 0xFA;
const CONTINUE: u8 = 0xFB;
const STOP: u8 = 0xFC;
const SONG_POSITION: u8 = 0xF2;

/// Most messages one block can hold. A 999 BPM host at a 16384-frame block makes about 150 ticks,
/// so this has room to spare; anything beyond it is dropped.
pub const CAPACITY: usize = 256;

/// What the host says about its transport for one block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transport {
    /// Tempo in beats per minute, if the host reports one.
    pub tempo: Option<f64>,
    pub playing: bool,
    /// Position of the block's first frame, in beats, if the host reports one.
    pub pos_beats: Option<f64>,
}

/// One MIDI message and the frame of the block it applies at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub offset: u32,
    pub bytes: [u8; 3],
    pub len: u8,
}

/// The messages of one block, in offset order.
pub struct Block {
    msgs: [Msg; CAPACITY],
    len: usize,
}

impl Default for Block {
    fn default() -> Self {
        Self { msgs: [Msg::default(); CAPACITY], len: 0 }
    }
}

impl Block {
    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[must_use]
    pub fn as_slice(&self) -> &[Msg] {
        &self.msgs[..self.len]
    }

    fn push(&mut self, offset: u32, bytes: [u8; 3], len: u8) {
        if let Some(slot) = self.msgs.get_mut(self.len) {
            *slot = Msg { offset, bytes, len };
            self.len += 1;
        }
    }
}

/// Turns transport state into clock bytes, block by block.
#[derive(Debug)]
pub struct ClockGen {
    /// Keep sending ticks at the host tempo while the transport is stopped.
    free_run: bool,
    /// Start (or Continue) was sent and no Stop since.
    running: bool,
    /// Beat position the host should report at the start of the next block.
    expected: f64,
    /// Index of the next tick to send, counted in ticks from the start of the song.
    next_tick: i64,
    /// Frames until the next free-running tick, measured from the start of the next block.
    free_gap: f64,
}

impl ClockGen {
    #[must_use]
    pub const fn new(free_run: bool) -> Self {
        Self { free_run, running: false, expected: 0.0, next_tick: 0, free_gap: 0.0 }
    }

    /// Whether Start or Continue is in effect, so a receiver is playing along.
    #[must_use]
    #[cfg(test)]
    pub const fn running(&self) -> bool {
        self.running
    }

    /// Forget the transport. The next playing block starts afresh. Call when the host's transport
    /// cannot be trusted any more (the plugin was deactivated).
    pub const fn reset(&mut self) {
        self.running = false;
        self.free_gap = 0.0;
    }

    /// The messages for a block of `frames` frames at `rate` Hz, appended to `out`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "offsets are clamped into the block")]
    pub fn block(&mut self, t: Transport, frames: u32, rate: f64, out: &mut Block) {
        let Some(tempo) = t.tempo.filter(|b| b.is_finite() && *b > 0.0) else {
            // No tempo: nothing to follow. Tell a running receiver to stop.
            self.stop(out, 0);
            return;
        };
        if frames == 0 || !(rate.is_finite() && rate > 0.0) {
            return;
        }
        let ticks_per_frame = tempo / 60.0 * PPQN / rate;
        let last = frames - 1;
        let offset_of =
            |ticks_from_start: f64| (ticks_from_start / ticks_per_frame).round().clamp(0.0, f64::from(last)) as u32;

        if !t.playing {
            self.stop(out, 0);
            if self.free_run {
                let gap = 1.0 / ticks_per_frame;
                while self.free_gap < f64::from(frames) {
                    out.push(self.free_gap as u32, [CLOCK, 0, 0], 1);
                    self.free_gap += gap;
                }
                self.free_gap -= f64::from(frames);
            }
            return;
        }

        let mut start_beats = t.pos_beats.unwrap_or(if self.running { self.expected } else { 0.0 });
        if self.running && (start_beats - self.expected).abs() > JUMP_TOLERANCE_BEATS {
            self.stop(out, 0);
        }
        if !self.running {
            if start_beats < -SONG_START_BEATS {
                // A count-in: nothing starts until the song position reaches zero.
                let crossing = -start_beats * PPQN;
                if crossing >= f64::from(frames) * ticks_per_frame {
                    self.expected = start_beats + f64::from(frames) * ticks_per_frame / PPQN;
                    return;
                }
                let at = offset_of(crossing);
                out.push(at, [START, 0, 0], 1);
                self.next_tick = 0;
                self.running = true;
                self.free_gap = 0.0;
                let ticks = -crossing;
                self.emit_ticks(out, ticks, ticks_per_frame, frames, offset_of);
                self.expected = (ticks + f64::from(frames) * ticks_per_frame) / PPQN;
                return;
            }
            start_beats = start_beats.max(0.0);
            self.begin(start_beats, out);
        }
        let start_ticks = start_beats * PPQN;
        self.emit_ticks(out, start_ticks, ticks_per_frame, frames, offset_of);
        self.expected = (start_ticks + f64::from(frames) * ticks_per_frame) / PPQN;
    }

    /// Start, or a pointer and Continue, for playback that begins at `start_beats` now.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positions are far below 2^14 sixteenths"
    )]
    fn begin(&mut self, start_beats: f64, out: &mut Block) {
        if start_beats < SONG_START_BEATS {
            out.push(0, [START, 0, 0], 1);
            self.next_tick = 0;
        } else {
            // The pointer counts whole sixteenths, rounded down; the ticks stay on the host's grid.
            let sixteenths = ((start_beats * SIXTEENTHS_PER_BEAT + EPSILON).floor() as u32).min(0x3FFF);
            out.push(0, [SONG_POSITION, (sixteenths & 0x7F) as u8, (sixteenths >> 7) as u8], 3);
            out.push(0, [CONTINUE, 0, 0], 1);
            self.next_tick = (start_beats * PPQN - EPSILON).ceil() as i64;
        }
        self.running = true;
        self.free_gap = 0.0;
    }

    /// Stop a running receiver at `offset`.
    fn stop(&mut self, out: &mut Block, offset: u32) {
        if self.running {
            out.push(offset, [STOP, 0, 0], 1);
            self.running = false;
            self.free_gap = 0.0;
        }
    }

    /// Every tick from `next_tick` that falls before the block's end. A tick that lies before the
    /// block (the host moved on without it) goes out at the block's first frame.
    #[allow(clippy::cast_precision_loss, reason = "tick indices are far below 2^52")]
    fn emit_ticks(
        &mut self,
        out: &mut Block,
        start_ticks: f64,
        ticks_per_frame: f64,
        frames: u32,
        offset_of: impl Fn(f64) -> u32,
    ) {
        let end_ticks = start_ticks + f64::from(frames) * ticks_per_frame;
        while (self.next_tick as f64) < end_ticks - EPSILON {
            out.push(offset_of(self.next_tick as f64 - start_ticks), [CLOCK, 0, 0], 1);
            self.next_tick += 1;
        }
    }
}

#[cfg(test)]
#[allow(clippy::cast_precision_loss, reason = "test frame counts are far below 2^52")]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;

    fn transport(tempo: f64, playing: bool, pos: f64) -> Transport {
        Transport { tempo: Some(tempo), playing, pos_beats: Some(pos) }
    }

    /// Drives a generator over blocks of the given sizes with a host that keeps ideal time.
    struct Host {
        clk: ClockGen,
        tempo: f64,
        playing: bool,
        pos: f64,
        frame: u64,
        /// Every message so far with its absolute frame.
        log: Vec<(u64, Vec<u8>)>,
    }

    impl Host {
        fn new(free_run: bool, tempo: f64) -> Self {
            Self { clk: ClockGen::new(free_run), tempo, playing: false, pos: 0.0, frame: 0, log: Vec::new() }
        }

        fn run(&mut self, frames: u32) {
            let mut out = Block::default();
            let t = transport(self.tempo, self.playing, self.pos);
            self.clk.block(t, frames, RATE, &mut out);
            for m in out.as_slice() {
                assert!(m.offset < frames, "offset {} outside a block of {frames}", m.offset);
                self.log.push((self.frame + u64::from(m.offset), m.bytes[..usize::from(m.len)].to_vec()));
            }
            self.frame += u64::from(frames);
            if self.playing {
                self.pos += f64::from(frames) * self.tempo / 60.0 / RATE;
            }
        }

        fn run_blocks(&mut self, sizes: &[u32], total: u64) {
            let end = self.frame + total;
            let mut i = 0;
            while self.frame < end {
                let n = u32::try_from((end - self.frame).min(u64::from(sizes[i % sizes.len()]))).expect("block fits");
                self.run(n);
                i += 1;
            }
        }

        fn take(&mut self) -> Vec<(u64, Vec<u8>)> {
            std::mem::take(&mut self.log)
        }
    }

    fn status(log: &[(u64, Vec<u8>)], byte: u8) -> Vec<u64> {
        log.iter().filter(|(_, m)| m[0] == byte).map(|(t, _)| *t).collect()
    }

    fn assert_ticks_on_grid(log: &[(u64, Vec<u8>)], first_tick: i64, tempo: f64) {
        // A tick that falls in the last frame's fraction of a block is placed on that block's last
        // frame, so it may be up to one frame early.
        let spacing = RATE * 60.0 / tempo / PPQN;
        for (n, at) in status(log, CLOCK).into_iter().enumerate() {
            let want = (first_tick as f64 + n as f64) * spacing;
            assert!((at as f64 - want).abs() <= 1.01, "tick {n} at {at}, want {want}");
        }
    }

    #[test]
    fn start_at_zero_sends_start_and_24_ticks_per_half_second_at_120_bpm() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[512], 22_050);
        let log = h.take();
        assert_eq!(log[0], (0, vec![START]));
        assert_eq!(status(&log, CLOCK).len(), 24);
        assert_eq!(status(&log, CLOCK)[0], 0);
        assert_ticks_on_grid(&log, 0, 120.0);
    }

    #[test]
    fn ticks_stay_on_the_grid_across_odd_block_sizes() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[333, 1, 977, 64, 4096, 129], 5 * 22_050);
        let log = h.take();
        // 5 half-seconds, 24 ticks each; the last tick of the span lies exactly at its end.
        assert_eq!(status(&log, CLOCK).len(), 120);
        assert_ticks_on_grid(&log, 0, 120.0);
        assert_eq!(status(&log, START).len(), 1);
        assert!(status(&log, STOP).is_empty());
    }

    #[test]
    fn a_tick_is_never_repeated_or_skipped_at_a_block_boundary() {
        // 48 ticks a second at 120 BPM; blocks of exactly one tick's length (918.75 frames) and 919.
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[919, 918], 40_000);
        let log = h.take();
        let n = status(&log, CLOCK).len();
        assert!((43..=44).contains(&n), "{n} ticks in 40000 frames");
        assert_ticks_on_grid(&log, 0, 120.0);
    }

    #[test]
    fn start_mid_song_sends_a_pointer_rounded_down_then_continue() {
        let mut h = Host::new(false, 100.0);
        h.playing = true;
        h.pos = 8.0 + 0.30;
        h.run(4096);
        let log = h.take();
        // 8.30 beats = 33.2 sixteenths: the pointer says 33, and the ticks stay on the host grid.
        assert_eq!(log[0], (0, vec![SONG_POSITION, 33, 0]));
        assert_eq!(log[1], (0, vec![CONTINUE]));
        assert!(status(&log, START).is_empty());
        let first = status(&log, CLOCK)[0];
        // The first tick is the one at or after 8.30 beats: tick 200 (8.333 beats).
        let spacing = RATE * 60.0 / 100.0 / PPQN;
        let want = (200.0 - 8.30 * PPQN) * spacing;
        assert!((first as f64 - want).abs() <= 0.51, "first tick at {first}, want {want}");
    }

    #[test]
    fn the_pointer_is_fourteen_bits() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.pos = 100.0; // 400 sixteenths = 3 * 128 + 16
        h.run(64);
        assert_eq!(h.take()[0], (0, vec![SONG_POSITION, 16, 3]));
    }

    #[test]
    fn stop_sends_stop_once_and_no_more_ticks() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[256], 5000);
        h.take();
        let stopped_at = h.frame;
        h.playing = false;
        h.run_blocks(&[256], 5000);
        let log = h.take();
        assert_eq!(log, vec![(stopped_at, vec![STOP])]);
    }

    #[test]
    fn a_loop_wrap_stops_and_starts_again_from_the_new_position() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[256], 10_000);
        h.take();
        h.pos = 4.0; // relocate forward to bar 2
        let at = h.frame;
        h.run(256);
        let log = h.take();
        assert_eq!(log[0], (at, vec![STOP]));
        assert_eq!(log[1], (at, vec![SONG_POSITION, 16, 0]));
        assert_eq!(log[2], (at, vec![CONTINUE]));
        // The tick at 4.0 beats (tick 96) is the first one after it.
        assert_eq!(log[3], (at, vec![CLOCK]));
    }

    #[test]
    fn a_wrap_back_to_the_song_start_uses_start() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[256], 10_000);
        h.take();
        h.pos = 0.0;
        let at = h.frame;
        h.run(256);
        let log = h.take();
        assert_eq!(log[0], (at, vec![STOP]));
        assert_eq!(log[1], (at, vec![START]));
        assert_eq!(log[2], (at, vec![CLOCK]));
    }

    #[test]
    fn a_continuous_position_is_not_a_jump() {
        let mut h = Host::new(false, 133.0);
        h.playing = true;
        h.run_blocks(&[441, 77, 1024], 200_000);
        assert!(status(&h.log, STOP).is_empty());
        assert_eq!(status(&h.log, START).len(), 1);
    }

    #[test]
    fn a_tempo_change_moves_the_ticks_to_the_new_spacing() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.run_blocks(&[512], 44_100);
        h.take();
        h.tempo = 60.0;
        let from = h.frame;
        h.run_blocks(&[512], 44_100);
        let log = h.take();
        assert!(status(&log, STOP).is_empty(), "a tempo change is not a jump");
        let ticks = status(&log, CLOCK);
        // One second at 60 BPM is 24 ticks, spaced 1837.5 frames apart.
        assert!((23..=25).contains(&ticks.len()), "{} ticks", ticks.len());
        let gaps: Vec<u64> = ticks.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.iter().skip(1).all(|&g| (1836..=1839).contains(&g)), "{gaps:?}");
        assert!(ticks[0] >= from);
    }

    #[test]
    fn without_a_tempo_nothing_is_sent_and_a_running_receiver_is_stopped() {
        let mut clk = ClockGen::new(true);
        let mut out = Block::default();
        clk.block(Transport { tempo: None, playing: true, pos_beats: Some(0.0) }, 512, RATE, &mut out);
        assert!(out.as_slice().is_empty());
        clk.block(transport(120.0, true, 0.0), 512, RATE, &mut out);
        assert!(clk.running());
        out.clear();
        clk.block(Transport { tempo: None, playing: true, pos_beats: Some(1.0) }, 512, RATE, &mut out);
        assert_eq!(out.as_slice().len(), 1);
        assert_eq!(out.as_slice()[0].bytes[0], STOP);
        assert!(!clk.running());
        out.clear();
        clk.block(Transport { tempo: Some(0.0), playing: false, pos_beats: None }, 512, RATE, &mut out);
        assert!(out.as_slice().is_empty());
    }

    #[test]
    fn free_running_ticks_follow_the_tempo_while_stopped_and_stop_when_it_starts() {
        let mut h = Host::new(true, 120.0);
        h.run_blocks(&[300, 700, 1], 44_100);
        let log = h.take();
        let n = status(&log, CLOCK).len();
        assert!((47..=49).contains(&n), "{n} free ticks in a second");
        assert!(log.iter().all(|(_, m)| m[0] == CLOCK), "no transport bytes while stopped");
        h.playing = true;
        h.run(512);
        let log = h.take();
        assert_eq!(log[0], (44_100, vec![START]));
        h.playing = false;
        h.run(512);
        let log = h.take();
        assert_eq!(log[0].1, vec![STOP]);
        assert!(!status(&log, CLOCK).is_empty(), "free ticks resume after the Stop");
    }

    #[test]
    fn without_free_running_a_stopped_transport_is_silent() {
        let mut h = Host::new(false, 120.0);
        h.run_blocks(&[512], 44_100);
        assert!(h.log.is_empty());
    }

    #[test]
    fn a_count_in_starts_when_the_position_reaches_zero() {
        let mut h = Host::new(false, 120.0);
        h.playing = true;
        h.pos = -1.0; // one beat of count-in: 22050 frames at 120 BPM
        h.run_blocks(&[4096], 22_050 + 4096);
        let log = h.take();
        let start = status(&log, START);
        assert_eq!(start.len(), 1);
        assert!((22_049..=22_051).contains(&start[0]), "start at {}", start[0]);
        assert!(status(&log, CLOCK).iter().all(|&t| t + 1 >= start[0]));
        assert!(!status(&log, CLOCK).is_empty());
    }

    #[test]
    fn a_block_never_overflows_its_capacity() {
        let mut clk = ClockGen::new(false);
        let mut out = Block::default();
        // 999 BPM, a very long block: more ticks than fit. The surplus is dropped, not a panic.
        clk.block(transport(999.0, true, 0.0), 1 << 20, RATE, &mut out);
        assert_eq!(out.as_slice().len(), CAPACITY);
    }

    #[test]
    fn a_block_does_not_allocate() {
        let mut clk = ClockGen::new(true);
        let mut out = Block::default();
        nice_assert_no_alloc::assert_no_alloc(|| {
            clk.block(transport(120.0, true, 3.3), 512, RATE, &mut out);
            out.clear();
            clk.block(transport(120.0, false, 3.3), 512, RATE, &mut out);
        });
    }
}
