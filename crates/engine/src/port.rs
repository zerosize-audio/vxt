//! The audio side of the engine: pops stereo frames from the ring and pushes timed MIDI.
//!
//! Everything here is wait-free and allocation-free, so it can run on a real-time audio thread. The
//! one exception is offline rendering (see [`AudioPort::set_offline`]): the host does not run in real
//! time there, so `pop_frames` waits for the worker instead of leaving gaps.

use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::shared::Shared;

/// Least boosted audio worth skipping, in engine frames (2 ms at 44.1 kHz). Less extra latency than
/// that is not worth a crossfade.
const SKIP_MIN: usize = 88;

/// Length of the crossfade that replaces skipped audio, in engine frames (10 ms at 44.1 kHz).
const XFADE: usize = 441;

/// Peak level under which skipped audio counts as silence, about -54 dBFS. A skip drops only audio
/// this quiet, unless the transport plays or external input is in use (`loud_ok`): then louder excess
/// of at least [`XFADE`] frames is dropped too, with the crossfade, since a note would wait for it.
/// Otherwise louder audio (a release tail, a delay, an arpeggio, external input) is not dropped,
/// because the jump would be heard.
const SKIP_SILENT: f32 = 0.002;

/// The weights of the crossfade at frame `pos` of `len`: (incoming, outgoing). Each is taken at the
/// middle of its frame, so the first frame is almost all outgoing and the last almost all incoming.
/// Equal power: the squares of the two sum to one.
#[allow(clippy::cast_precision_loss, reason = "a crossfade is a few hundred frames")]
fn crossfade_weights(pos: usize, len: usize) -> (f32, f32) {
    let t = (pos as f32 + 0.5) / len as f32;
    let (gin, gout) = (t * FRAC_PI_2).sin_cos();
    (gin, gout)
}

/// Length of the fade at the start and at the end of a gap in the frames, in engine frames (5 ms).
const FADE_FRAMES: f32 = 220.5;

/// Longest wait for the next frame in offline rendering, before the render goes on with a gap. It
/// bounds the wait, so a stopped engine cannot hang the host.
const OFFLINE_STALL: Duration = Duration::from_secs(10);

/// How long offline rendering sleeps between checks of the ring while it waits for the worker.
const OFFLINE_POLL: Duration = Duration::from_micros(200);

/// Gain envelope on what the port hands out. Frames from the ring pass at the gain, which rises to
/// one. While the ring is empty, the last frame is held and faded to zero, so a gap is a short dip
/// with no step in it. The gain moves the same way in both directions, so a gap that ends mid-fade
/// continues smoothly.
#[derive(Clone, Copy, Debug)]
struct Fade {
    gain: f32,
    hold: [f32; 2],
}

impl Fade {
    const STEP: f32 = 1.0 / FADE_FRAMES;

    fn live(&mut self, frame: [f32; 2]) -> [f32; 2] {
        self.gain = (self.gain + Self::STEP).min(1.0);
        self.hold = frame;
        [frame[0] * self.gain, frame[1] * self.gain]
    }

    fn gap(&mut self) -> [f32; 2] {
        self.gain = (self.gain - Self::STEP).max(0.0);
        [self.hold[0] * self.gain, self.hold[1] * self.gain]
    }
}

/// One MIDI message queued for the worker, stamped with its position on the engine's 44.1 kHz
/// frame timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimedMidi {
    /// Frame index on the engine timeline at which the message should take effect.
    pub frame: u64,
    /// Number of valid bytes in `bytes` (1 to 3).
    pub len: u8,
    /// The message, for example `[0x90, 60, 100]` for note-on.
    pub bytes: [u8; 3],
}

/// Audio-thread end of an engine: the output frame consumer, external audio input producer, and
/// MIDI producer.
///
/// Frame positions are counted from the first frame the port delivers. Once the port has handed
/// out `n` frames, the next frame is number `n`.
pub struct AudioPort {
    frames: rtrb::Consumer<[f32; 2]>,
    in_frames: rtrb::Producer<[f32; 2]>,
    midi: rtrb::Producer<TimedMidi>,
    shared: Arc<Shared>,
    consumed: u64,
    fade: Fade,
    /// The frames a skip took from the front of the ring, which fade out over the crossfade.
    xfade: [[f32; 2]; XFADE],
    /// Frames of `xfade` in use: zero when no crossfade has run.
    xfade_len: usize,
    /// Frames of the crossfade already mixed. The crossfade runs while this is below `xfade_len`.
    xfade_pos: usize,
    /// Engine frames skipped in all (see `skip_boost`).
    skipped: u64,
    /// Offline rendering: `pop_frames` waits for the worker instead of leaving gaps.
    offline: bool,
    /// Offline only: the last wait ran out, so later calls return the gap at once until frames come.
    stalled: bool,
}

impl AudioPort {
    pub(crate) fn new(
        frames: rtrb::Consumer<[f32; 2]>,
        in_frames: rtrb::Producer<[f32; 2]>,
        midi: rtrb::Producer<TimedMidi>,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            frames,
            in_frames,
            midi,
            shared,
            consumed: 0,
            fade: Fade { gain: 1.0, hold: [0.0; 2] },
            xfade: [[0.0; 2]; XFADE],
            xfade_len: 0,
            xfade_pos: 0,
            skipped: 0,
            offline: false,
            stalled: false,
        }
    }

    /// Render offline (`true`) or in real time (`false`). Offline, `pop_frames` waits for the worker
    /// for the frames it is asked for, so an export that runs faster than real time keeps every frame.
    /// Changing it clears any stall. Lock-free.
    pub fn set_offline(&mut self, offline: bool) {
        if self.offline != offline {
            self.offline = offline;
            self.stalled = false;
        }
    }

    /// True once the worker is producing audio. Lock-free, so it is safe on the audio thread.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(std::sync::atomic::Ordering::Acquire)
    }

    /// True once the V-Synth's controller CC assignments have left the worker's `SysEx` outbox: a CC
    /// sent after this reaches the OS after them. Always false on the VC cards. Lock-free.
    #[must_use]
    pub fn controllers_assigned(&self) -> bool {
        self.shared.controllers_assigned.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Choose the XT's clock source: MIDI clock (the caller sends `F8` ticks) when `external`, else
    /// its own. Takes effect on the V-Synth OS only. Lock-free.
    pub fn set_external_clock(&self, external: bool) {
        self.shared.clock_external.store(external, std::sync::atomic::Ordering::Relaxed);
    }

    /// Stereo frames waiting in the ring.
    #[must_use]
    pub fn available(&self) -> usize {
        self.frames.slots()
    }

    /// Engine frames passed so far, delivered or skipped: the engine-timeline position of the next
    /// frame popped from the ring. Less [`skipped`](Self::skipped) it is the frames handed out.
    #[must_use]
    pub const fn consumed(&self) -> u64 {
        self.consumed
    }

    /// Engine frames skipped in all (see [`skip_boost`](Self::skip_boost)). `consumed() - skipped()`
    /// is the frames actually handed out.
    #[must_use]
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Frames the worker keeps queued ahead of this port: the fill it is holding now. A message
    /// stamped `consumed() + target_fill()` takes effect when the audio it belongs to is played.
    /// After a skip the worker has not yet dropped its pre-buffer, so this is the fill without it
    /// until the worker acts on the skip (`boost_skips_done`), and the boosted fill after that.
    #[must_use]
    pub fn target_fill(&self) -> usize {
        // The counters first: the worker publishes the fill before it acknowledges a skip, so a
        // matching count means the fill read after it is the one published with that acknowledgement.
        let skips = self.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire);
        let done = self.shared.boost_skips_done.load(std::sync::atomic::Ordering::Acquire);
        let (live, boost) = self.shared.load_fill();
        if skips == done { live } else { live.saturating_sub(boost) }
    }

    /// The fill last asked for with [`set_target_fill`](Self::set_target_fill), or the engine's
    /// starting one.
    #[must_use]
    pub fn fill_setting(&self) -> usize {
        self.shared.fill_setting.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ask the worker to keep `frames` queued ahead (clamped by the worker to its ring). Applies
    /// within an iteration of the worker, without restarting the machine. Lock-free.
    pub fn set_target_fill(&self, frames: usize) {
        self.shared.fill_setting.store(frames, std::sync::atomic::Ordering::Relaxed);
    }

    /// Tell the worker the most engine frames one host callback takes from the ring (a block,
    /// converted to the engine rate, and what the rate converter pulls ahead). A state capture
    /// keeps that much queued throughout its pause, or the fill target if that is more. Zero says
    /// it is not known: no capture pauses the machine until it is. Lock-free.
    pub fn set_host_pull(&self, frames: usize) {
        self.shared.host_pull.store(frames, std::sync::atomic::Ordering::Relaxed);
    }

    /// The least fill the host is kept at (the plugin's BUFFER floor with its stall margin): an unboosted
    /// capture keeps this much queued, plus the fill's margin, through its pause. Zero says it is not
    /// known, and such a capture keeps only the host's pull. Lock-free.
    pub fn set_fill_floor(&self, frames: usize) {
        self.shared.fill_floor.store(frames, std::sync::atomic::Ordering::Relaxed);
    }

    /// The last [`set_fill_floor`](Self::set_fill_floor), zero before any.
    #[must_use]
    pub fn fill_floor(&self) -> usize {
        self.shared.fill_floor.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The last [`set_host_pull`](Self::set_host_pull), or `Options::host_pull_frames` before any.
    #[must_use]
    pub fn host_pull(&self) -> usize {
        self.shared.host_pull.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hold the pre-buffer back (`true`) or let captures raise it (`false`). While held, the worker
    /// raises no pre-buffer for a state capture, and answers a capture waiting for one `Behind`: the
    /// audio side sets it while the host's transport plays or external input is in use, because a
    /// raised pre-buffer would stamp the notes and input late. Lock-free.
    pub fn set_boost_held(&self, held: bool) {
        self.shared.boost_held.store(held, std::sync::atomic::Ordering::Relaxed);
    }

    /// Drop the audio a state capture queued beyond the unboosted fill, so a note is heard on time.
    ///
    /// A capture raises the fill by a pre-buffer (the boost) before it pauses the machine. A note
    /// sent while that pre-buffer is queued is stamped at the boosted fill, so it would be heard late
    /// by the boost. Every call while a boost is queued acknowledges it (`Shared::boost_skips`), and
    /// the worker then drops the boost, so the notes after it are stamped at the unboosted fill.
    ///
    /// The frames of the excess, those queued beyond the fill less the boost, up to the boost, are
    /// taken off the front of the ring when they are near-silent (every sample under [`SKIP_SILENT`])
    /// and at least [`SKIP_MIN`] long. Louder excess is taken too when `loud_ok` (the transport plays
    /// or external input is in use): then, if it is at least [`XFADE`] frames long, a note would
    /// otherwise wait for the boost to drain. Without `loud_ok` it is left in place: it plays out as
    /// the worker stops filling the boost, and the note is heard late by it. Either way the next frames fade in over the ones before them (an
    /// equal-power crossfade of [`XFADE`] frames), so the audio the host hears has no step. A crossfade
    /// still running is not cut short, but the boost is still acknowledged. With no boost queued this
    /// does nothing.
    ///
    /// The trade-off: a note that comes while loud excess is still playing out is heard late by up to
    /// the boost, and so are the messages after it until the excess ends: they land together when it
    /// does, so a note-off sent close to its note-on can collapse it. Without `loud_ok` a skip never
    /// cuts audible sound to make them on time.
    ///
    /// Returns the engine frames skipped: zero if none was taken. Wait-free and allocation-free.
    pub fn skip_boost(&mut self, loud_ok: bool) -> usize {
        let (live, boost) = self.shared.load_fill();
        if boost == 0 {
            return 0;
        }
        self.shared.boost_skips.fetch_add(1, std::sync::atomic::Ordering::Release);
        if self.xfade_pos < self.xfade_len {
            return 0;
        }
        let unboosted = live.saturating_sub(boost);
        let excess = self.frames.slots().saturating_sub(unboosted).min(boost);
        if excess < SKIP_MIN {
            return 0;
        }
        if !self.near_silent(excess) {
            // Loud excess is taken only with a whole crossfade to hide the join: shorter stays in place.
            if !loud_ok || excess < XFADE {
                #[cfg(feature = "profiling")]
                Shared::add(&self.shared.skips_loud, 1);
                return 0;
            }
            #[cfg(feature = "profiling")]
            Shared::add(&self.shared.skips_forced, 1);
        }
        let fade = excess.min(XFADE);
        // The skipped frames come off in one read: the first `fade` are heard in the crossfade, the rest are
        // dropped. `excess` never exceeds the slots filled (the consumer is the only reader), so the read holds.
        let Ok(chunk) = self.frames.read_chunk(excess) else {
            return 0;
        };
        let (first, second) = chunk.as_slices();
        let mut skipped = first.iter().chain(second.iter()).copied();
        for slot in &mut self.xfade[..fade] {
            *slot = skipped.next().unwrap_or([0.0; 2]);
        }
        chunk.commit_all();
        self.xfade_len = fade;
        self.xfade_pos = 0;
        self.consumed += excess as u64;
        self.skipped += excess as u64;
        Shared::add(&self.shared.skipped_frames, excess as u64);
        #[cfg(feature = "profiling")]
        Shared::add(&self.shared.skips_popped, 1);
        excess
    }

    /// Whether the first `frames` frames of the ring are all under [`SKIP_SILENT`]. Peeks: the
    /// frames stay queued (a `ReadChunk` that is not committed consumes nothing). Allocation-free.
    fn near_silent(&mut self, frames: usize) -> bool {
        let Ok(chunk) = self.frames.read_chunk(frames) else { return false };
        let (first, second) = chunk.as_slices();
        first.iter().chain(second).all(|frame| frame[0].abs() < SKIP_SILENT && frame[1].abs() < SKIP_SILENT)
    }

    /// Fill `out` with the next frames from the engine. Returns how many were real frames. The rest
    /// of `out` is a gap: it is counted as an underrun and filled by the fade (the held last frame,
    /// faded to zero), never with a hard cut to silence.
    ///
    /// While a skip's crossfade runs, each frame from the ring is mixed with the outgoing frame it
    /// replaces (see `skip_boost`). If the ring runs empty first, the crossfade ends there and the
    /// gap is as usual.
    ///
    /// Offline (see [`set_offline`](Self::set_offline)) it waits for the worker first: up to
    /// [`OFFLINE_STALL`] for each next frame, after which it gives up the wait until frames come
    /// again. A producer that has gone ends the wait at once. Then the gap is as above.
    pub fn pop_frames(&mut self, out: &mut [[f32; 2]]) -> usize {
        if self.offline { self.pop_waiting(out, OFFLINE_STALL) } else { self.pop_queued(out) }
    }

    /// Fill `out` from the ring, waiting for the producer while it fills it. Each wait for the next
    /// frame is at most `stall`. A wait that runs out, or a producer that has gone, ends the call: the
    /// rest of `out` is a gap, and `stalled` is set, so later calls do not wait again until frames
    /// arrive. Returns the real frames.
    fn pop_waiting(&mut self, out: &mut [[f32; 2]], stall: Duration) -> usize {
        let (mut at, mut real) = (0, 0);
        let mut waiting_since = Instant::now();
        while at < out.len() {
            // Read the producer's state before the slots: a frame pushed just before it went is then
            // still taken on this pass, not lost to the gap.
            let abandoned = self.frames.is_abandoned();
            let slots = self.frames.slots();
            if slots > 0 {
                let take = slots.min(out.len() - at);
                real += self.pop_queued(&mut out[at..at + take]);
                at += take;
                self.stalled = false;
                waiting_since = Instant::now();
            } else if abandoned || self.stalled || waiting_since.elapsed() >= stall {
                self.stalled = true;
                real += self.pop_queued(&mut out[at..]);
                break;
            } else {
                std::thread::sleep(OFFLINE_POLL);
            }
        }
        real
    }

    /// Drop every frame queued in the ring, for an offline render that waits for a load: the audio
    /// before it still plays out, so the ring has to keep draining. The frames count as skipped (see
    /// `skip_boost`), so MIDI stamping leaves them out, and a crossfade still running ends. Before the
    /// engine is ready nothing is dropped: it becomes ready only once its ring has filled. Returns the
    /// frames dropped.
    pub fn discard_queued(&mut self) -> usize {
        if !self.is_ready() {
            return 0;
        }
        let n = self.frames.slots();
        for _ in 0..n {
            let _ = self.frames.pop();
        }
        self.xfade_pos = self.xfade_len;
        self.consumed += n as u64;
        self.skipped += n as u64;
        Shared::add(&self.shared.skipped_frames, n as u64);
        n
    }

    /// The real-time read: fills `out` from what the ring holds and fades any gap. See
    /// [`pop_frames`](Self::pop_frames).
    fn pop_queued(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.frames.slots());
        for slot in &mut out[..n] {
            let frame = self.frames.pop().unwrap_or([0.0; 2]);
            let frame = if self.xfade_pos < self.xfade_len {
                let outgoing = self.xfade[self.xfade_pos];
                let (gin, gout) = crossfade_weights(self.xfade_pos, self.xfade_len);
                self.xfade_pos += 1;
                [outgoing[0] * gout + frame[0] * gin, outgoing[1] * gout + frame[1] * gin]
            } else {
                frame
            };
            *slot = self.fade.live(frame);
        }
        if n < out.len() {
            // The ring ran dry: the crossfade cannot finish, so it ends and the gap takes over.
            self.xfade_pos = self.xfade_len;
            for slot in &mut out[n..] {
                *slot = self.fade.gap();
            }
            Shared::add(&self.shared.underrun_calls, 1);
            Shared::add(&self.shared.underrun_frames, (out.len() - n) as u64);
        }
        self.consumed += n as u64;
        n
    }

    /// Push stereo external audio input frames (at the engine's 44.1 kHz sample rate) into the
    /// lock-free ring feeding the V-Synth XT's ESP analog audio inputs (`ExtIn` / `VC-2`).
    /// Wait-free and allocation-free; excess frames are dropped silently if the ring is full.
    pub fn push_input_frames(&mut self, input: &[[f32; 2]]) -> usize {
        let mut pushed = 0usize;
        for &frame in input {
            if self.in_frames.push(frame).is_ok() {
                pushed += 1;
            } else {
                break;
            }
        }
        pushed
    }

    /// Queue a MIDI message (1 to 3 bytes) to take effect at engine frame `at_frame`. A frame
    /// that the worker has already produced is applied as soon as possible.
    ///
    /// Returns `false` when the message was not queued: the queue is full (counted in
    /// `dropped_midi` as a refused attempt) or the length is invalid. The message is not kept
    /// here; a caller that must not lose it (a note-off) keeps it and retries in order.
    pub fn send_midi(&mut self, at_frame: u64, bytes: &[u8]) -> bool {
        if bytes.is_empty() || bytes.len() > 3 {
            return false;
        }
        let mut msg = TimedMidi { frame: at_frame, len: bytes.len() as u8, bytes: [0; 3] };
        msg.bytes[..bytes.len()].copy_from_slice(bytes);
        if self.midi.push(msg).is_ok() {
            true
        } else {
            Shared::add(&self.shared.dropped_midi, 1);
            false
        }
    }
}

/// The engine end of a MIDI queue, read by a test in place of the worker. See
/// [`AudioPort::with_midi_tap`].
pub struct MidiTap {
    midi: rtrb::Consumer<TimedMidi>,
}

impl MidiTap {
    /// The next queued message as `(engine frame, bytes, length)`, in the order it was sent.
    pub fn pop(&mut self) -> Option<(u64, [u8; 3], usize)> {
        self.midi.pop().ok().map(|m| (m.frame, m.bytes, usize::from(m.len)))
    }
}

impl AudioPort {
    /// A port whose MIDI queue (`midi_capacity` messages) is read through the returned tap. No
    /// frames are produced. For tests of the MIDI path without a machine.
    #[must_use]
    pub fn with_midi_tap(midi_capacity: usize) -> (Self, MidiTap) {
        let (frame_tx, frame_rx) = rtrb::RingBuffer::new(1);
        drop(frame_tx);
        let (in_tx, _in_rx) = rtrb::RingBuffer::new(1);
        let (midi_tx, midi_rx) = rtrb::RingBuffer::new(midi_capacity);
        let shared = Arc::new(Shared::new(0, 4096));
        shared.ready.store(true, std::sync::atomic::Ordering::Release);
        (Self::new(frame_rx, in_tx, midi_tx, shared), MidiTap { midi: midi_rx })
    }

    /// A port with no engine behind it: the caller pushes frames into the returned producer. For
    /// tests and tools that need the audio side alone.
    #[must_use]
    pub fn detached(capacity: usize) -> (Self, rtrb::Producer<[f32; 2]>) {
        let (frame_tx, frame_rx) = rtrb::RingBuffer::new(capacity);
        let (in_tx, _in_rx) = rtrb::RingBuffer::new(capacity.max(1));
        let (midi_tx, _midi_rx) = rtrb::RingBuffer::new(16);
        let shared = Arc::new(Shared::new(0, 4096));
        shared.ready.store(true, std::sync::atomic::Ordering::Release);
        (Self::new(frame_rx, in_tx, midi_tx, shared), frame_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_is_delivered_in_send_order() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(64);
        for i in 0..32u8 {
            assert!(port.send_midi(u64::from(i / 4), &[0x90, 60 + i, 100]));
        }
        for i in 0..32u8 {
            assert_eq!(tap.pop(), Some((u64::from(i / 4), [0x90, 60 + i, 100], 3)));
        }
        assert_eq!(tap.pop(), None);
    }

    #[test]
    fn full_queue_refuses_and_counts_instead_of_overwriting() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(4);
        for i in 0..4u8 {
            assert!(port.send_midi(0, &[0x80, i, 0]));
        }
        assert!(!port.send_midi(0, &[0x80, 9, 0]), "fifth message must be refused");
        assert_eq!(port.shared.dropped_midi.load(std::sync::atomic::Ordering::Relaxed), 1);
        // The four accepted messages are intact; once the queue has room, the caller can resend.
        assert_eq!(tap.pop(), Some((0, [0x80, 0, 0], 3)));
        assert!(port.send_midi(0, &[0x80, 9, 0]));
    }

    #[test]
    fn the_fill_the_host_asks_for_does_not_move_the_live_fill_until_the_worker_takes_it() {
        let (port, _tap) = AudioPort::with_midi_tap(4);
        assert_eq!((port.fill_setting(), port.target_fill()), (4096, 4096));
        port.set_target_fill(2048);
        assert_eq!(port.fill_setting(), 2048);
        assert_eq!(port.target_fill(), 4096, "the worker publishes the fill it keeps");
    }

    /// Push frames `from..to` into the ring, each with its index as the left channel.
    fn push_indexed(tx: &mut rtrb::Producer<[f32; 2]>, from: usize, to: usize) {
        for i in from..to {
            #[allow(clippy::cast_precision_loss, reason = "test frames are a few thousand")]
            let index = i as f32;
            tx.push([index, 0.0]).expect("room in the ring");
        }
    }

    /// Push `from..to` frames of silence into the ring: the audio a skip may drop.
    fn push_silence(tx: &mut rtrb::Producer<[f32; 2]>, from: usize, to: usize) {
        for _ in from..to {
            tx.push([0.0, 0.0]).expect("room in the ring");
        }
    }

    /// Whether two stereo frames are equal to within rounding.
    fn close(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3
    }

    #[test]
    fn a_skip_drops_the_boost_and_crossfades_into_the_frames_after_it() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 1,100 frames: 400 unboosted, 600 boost, and the crossfade needs ring frames past 1,040.
        // The 600 dropped are silence (see `skip_boost`: a loud excess is not dropped).
        push_silence(&mut tx, 0, 600);
        push_indexed(&mut tx, 600, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 600, "1100 queued, 400 unboosted, excess min(700, 600)");
        assert_eq!((port.consumed(), port.skipped()), (600, 600));
        assert_eq!(port.skip_boost(false), 0, "a crossfade is running");

        let mut out = [[0.0f32; 2]; 500];
        assert_eq!(port.pop_frames(&mut out), 500);
        // Frame 0 mixes the outgoing silence with the first frame after the skip (index 600).
        let (gin, gout) = crossfade_weights(0, XFADE);
        assert!((out[0][0] - (0.0 * gout + 600.0 * gin)).abs() < 1e-3, "frame 0: {}", out[0][0]);
        assert!(gin < 0.01 && gout > 0.99, "the crossfade starts on the outgoing frame");
        // The last crossfade frame: the outgoing frame (silence) and the ring frame 1040, weights summing
        // to unit power.
        let (gin, gout) = crossfade_weights(440, XFADE);
        assert!((out[440][0] - (0.0 * gout + 1040.0 * gin)).abs() < 1e-2, "frame 440: {}", out[440][0]);
        assert!((gin * gin + gout * gout - 1.0).abs() < 1e-5);
        // After it, the ring frames at full gain: index 1041 onwards.
        assert!(close(out[441], [1041.0, 0.0]), "frame 441: {:?}", out[441]);
        assert!(close(out[499], [1099.0, 0.0]), "frame 499: {:?}", out[499]);
    }

    #[test]
    fn target_fill_is_the_unboosted_fill_until_the_worker_acts_on_the_skip() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_silence(&mut tx, 0, 600);
        push_indexed(&mut tx, 600, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.target_fill(), 1000);
        assert_eq!(port.skip_boost(false), 600);
        assert_eq!(port.target_fill(), 400, "the boost is skipped, the worker has not dropped it yet");
        let skips = port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire);
        port.shared.boost_skips_done.store(skips, std::sync::atomic::Ordering::Release);
        assert_eq!(port.target_fill(), 1000, "the worker has acted: the fill it keeps");
    }

    /// `skip_boost` acknowledges a boost with no note the same way whether or not the hold flag is
    /// set: the hold is read by the worker, and the plugin calls the skip for it (see `wants_skip`).
    #[test]
    fn skip_boost_acknowledges_a_boost_with_no_note_held_or_not() {
        for held in [false, true] {
            let (mut port, mut tx) = AudioPort::detached(2048);
            push_silence(&mut tx, 0, 600);
            push_indexed(&mut tx, 600, 1100);
            port.shared.publish_fill(1000, 600);
            port.set_boost_held(held);
            assert_eq!(port.target_fill(), 1000, "not yet acknowledged");
            assert_eq!(port.skip_boost(false), 600, "no note: the boost is still skipped (held {held})");
            assert_eq!(port.target_fill(), 400, "acknowledged: the fill reports unboosted (held {held})");
            assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 1);
        }
    }

    #[test]
    fn no_skip_without_a_boost_or_below_the_least_worth_skipping() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_indexed(&mut tx, 0, 1100);
        port.shared.publish_fill(1000, 0);
        assert_eq!(port.skip_boost(false), 0, "no boost queued");
        assert_eq!((port.consumed(), port.skipped()), (0, 0));

        // 480 queued against 400 unboosted: 80 excess, under SKIP_MIN.
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_indexed(&mut tx, 0, 480);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0, "80 frames is less than the least worth skipping");
        assert_eq!(port.available(), 480, "nothing was taken");
    }

    #[test]
    fn a_crossfade_ends_when_the_ring_runs_dry_and_the_gap_takes_over() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 1,000 queued: the skip takes 600 and leaves 400 for the crossfade, which needs 441.
        push_silence(&mut tx, 0, 600);
        push_indexed(&mut tx, 600, 1000);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 600);
        let mut out = [[0.0f32; 2]; 500];
        assert_eq!(port.pop_frames(&mut out), 400, "the ring held 400 after the skip");
        assert_eq!(port.xfade_pos, port.xfade_len, "the crossfade ended with the ring");
        assert_eq!(port.skip_boost(false), 0, "and no skip is running with it");
    }

    #[test]
    fn a_skip_below_the_least_worth_skipping_still_acknowledges_the_boost() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 480 queued against 400 unboosted: 80 excess, under SKIP_MIN, so nothing is dropped. The
        // boost is still acknowledged, or the notes after it are stamped at the boosted fill.
        push_indexed(&mut tx, 0, 480);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0);
        assert_eq!(port.available(), 480, "nothing was popped");
        assert_eq!((port.consumed(), port.skipped()), (0, 0));
        assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 1, "the boost is acknowledged");
        assert_eq!(port.target_fill(), 400, "the fill without the boost");
    }

    #[test]
    fn a_loud_excess_is_not_dropped_but_the_boost_is_acknowledged() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 1,100 queued: the excess of 600 is program audio (index values), not silence.
        push_indexed(&mut tx, 0, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0, "a loud excess is not skipped");
        assert_eq!(port.available(), 1100, "nothing was popped");
        assert_eq!((port.consumed(), port.skipped()), (0, 0));
        assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 1, "the boost is acknowledged");
        assert_eq!(port.target_fill(), 400, "the excess drains as the worker drops the boost");
    }

    /// Push `count` frames of a constant level into the ring.
    fn push_level(tx: &mut rtrb::Producer<[f32; 2]>, count: usize, level: f32) {
        for _ in 0..count {
            tx.push([level, level]).expect("room in the ring");
        }
    }

    /// With the transport playing (`loud_ok`), loud excess is dropped at once, with the crossfade: the
    /// output moves from the outgoing level to the incoming one without a step.
    #[test]
    fn a_loud_excess_is_skipped_with_a_crossfade_when_loud_ok() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 1,100 queued: the 600 excess is loud program audio at +0.5, the frames after it sit at -0.5.
        push_level(&mut tx, 600, 0.5);
        push_level(&mut tx, 500, -0.5);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(true), 600, "the loud excess is taken while the transport plays");
        assert_eq!((port.consumed(), port.skipped()), (600, 600));
        assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 1, "acknowledged");

        let mut out = [[0.0f32; 2]; 500];
        assert_eq!(port.pop_frames(&mut out), 500);
        let (gin, gout) = crossfade_weights(0, XFADE);
        assert!((out[0][0] - (0.5 * gout - 0.5 * gin)).abs() < 1e-3, "frame 0 is the outgoing level: {}", out[0][0]);
        assert!(out[XFADE - 1][0] < -0.49 && out[XFADE - 1][0] > -0.5, "the crossfade ends at the incoming level");
        let largest_step = out.windows(2).map(|w| (w[1][0] - w[0][0]).abs()).fold(0.0f32, f32::max);
        assert!(largest_step < 0.01, "no step beyond the crossfade's slope: {largest_step}");
        #[cfg(feature = "profiling")]
        assert_eq!(port.shared.skips_forced.load(std::sync::atomic::Ordering::Relaxed), 1, "a forced skip is counted");
    }

    /// Loud excess shorter than the crossfade is left in place even with `loud_ok`: a crossfade that short
    /// would click between uncorrelated program audio.
    #[test]
    fn a_short_loud_excess_is_left_in_place_even_when_loud_ok() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        // 700 queued against 400 unboosted: 300 excess, at least SKIP_MIN and under XFADE.
        push_level(&mut tx, 700, 0.5);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(true), 0, "a loud excess under the crossfade length is not taken");
        assert_eq!(port.available(), 700, "nothing was popped");
        assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 1, "still acknowledged");
    }

    /// Without `loud_ok` (no note while stopped), loud excess stays in place as before.
    #[test]
    fn a_loud_excess_is_left_in_place_without_loud_ok() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_level(&mut tx, 600, 0.5);
        push_level(&mut tx, 500, -0.5);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0, "a loud excess is not skipped without loud_ok");
        assert_eq!(port.available(), 1100, "nothing was popped");
    }

    #[test]
    fn one_loud_frame_in_the_excess_holds_the_skip() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_silence(&mut tx, 0, 300);
        tx.push([SKIP_SILENT * 0.5, -SKIP_SILENT * 0.5]).expect("room");
        push_silence(&mut tx, 301, 600);
        push_indexed(&mut tx, 600, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 600, "every excess frame is under the threshold: the skip is taken");
        assert_eq!(port.available(), 500, "the quiet excess is dropped");

        let (mut port, mut tx) = AudioPort::detached(2048);
        push_silence(&mut tx, 0, 300);
        tx.push([SKIP_SILENT, 0.0]).expect("room");
        push_silence(&mut tx, 301, 600);
        push_indexed(&mut tx, 600, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0, "a frame at the threshold is loud");
        assert_eq!(port.available(), 1100, "nothing was popped");
    }

    #[test]
    fn a_boost_raised_during_a_crossfade_is_acknowledged_without_a_second_skip() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_silence(&mut tx, 0, 600);
        push_indexed(&mut tx, 600, 1100);
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 600);
        // The worker has not yet dropped the boost; a new capture raised it again.
        port.shared.publish_fill(1000, 600);
        assert_eq!(port.skip_boost(false), 0, "a crossfade is running: no second skip");
        assert_eq!(port.shared.boost_skips.load(std::sync::atomic::Ordering::Acquire), 2, "but the note acknowledges the boost");
        assert_eq!(port.available(), 500, "nothing else was popped");
    }

    #[test]
    fn invalid_lengths_are_refused() {
        let (mut port, _tap) = AudioPort::with_midi_tap(4);
        assert!(!port.send_midi(0, &[]));
        assert!(!port.send_midi(0, &[1, 2, 3, 4]));
    }

    /// A producer thread that pushes `count` frames, each with its index as the left channel, a
    /// little apart. It gives up once the port is dropped.
    fn slow_producer(mut tx: rtrb::Producer<[f32; 2]>, count: usize) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for i in 0..count {
                #[allow(clippy::cast_precision_loss, reason = "test frames are a few hundred")]
                let frame = [i as f32, 0.0];
                while tx.push(frame).is_err() {
                    if tx.is_abandoned() {
                        return;
                    }
                    std::thread::sleep(Duration::from_micros(100));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    }

    #[test]
    fn offline_a_block_larger_than_the_ring_waits_and_keeps_every_frame() {
        let (mut port, tx) = AudioPort::detached(16);
        port.set_offline(true);
        let producer = slow_producer(tx, 50);
        let mut out = [[0.0f32; 2]; 50];
        assert_eq!(port.pop_frames(&mut out), 50, "every frame arrived");
        producer.join().expect("producer");
        for (i, frame) in out.iter().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test frames are a few hundred")]
            let index = i as f32;
            assert!(close(*frame, [index, 0.0]), "frame {i} is {frame:?}");
        }
        assert_eq!(port.shared.underrun_calls.load(std::sync::atomic::Ordering::Relaxed), 0, "no underrun");
        assert_eq!(port.consumed(), 50);
    }

    #[test]
    fn real_time_a_short_ring_returns_short_at_once_with_a_gap() {
        let (mut port, mut tx) = AudioPort::detached(16);
        push_indexed(&mut tx, 0, 16);
        let started = Instant::now();
        let mut out = [[0.0f32; 2]; 50];
        assert_eq!(port.pop_frames(&mut out), 16, "only the queued frames");
        assert!(started.elapsed() < Duration::from_millis(500), "it did not wait");
        assert_eq!(port.shared.underrun_calls.load(std::sync::atomic::Ordering::Relaxed), 1, "the gap is an underrun");
        assert_eq!(port.shared.underrun_frames.load(std::sync::atomic::Ordering::Relaxed), 34);
    }

    #[test]
    fn offline_a_producer_that_has_gone_ends_the_wait_with_the_frames_it_pushed() {
        let (mut port, mut tx) = AudioPort::detached(64);
        port.set_offline(true);
        push_indexed(&mut tx, 0, 10);
        drop(tx);
        let started = Instant::now();
        let mut out = [[0.0f32; 2]; 50];
        assert_eq!(port.pop_frames(&mut out), 10, "the frames it pushed are returned");
        assert!(started.elapsed() < Duration::from_secs(1), "it did not wait for the stall");
        assert!(close(out[9], [9.0, 0.0]), "the last pushed frame is in place");
    }

    #[test]
    fn offline_a_silent_producer_stalls_once_then_returns_at_once_until_frames_come() {
        let (mut port, mut tx) = AudioPort::detached(64);
        port.set_offline(true);
        let stall = Duration::from_millis(200);
        let mut out = [[0.0f32; 2]; 8];

        let started = Instant::now();
        assert_eq!(port.pop_waiting(&mut out, stall), 0, "the producer is silent");
        assert!(started.elapsed() >= stall, "it waited for the stall");
        assert!(started.elapsed() < Duration::from_secs(2), "and no longer");

        let started = Instant::now();
        assert_eq!(port.pop_waiting(&mut out, stall), 0);
        assert!(started.elapsed() < stall, "a second call does not wait again");

        push_indexed(&mut tx, 1, 9);
        assert_eq!(port.pop_waiting(&mut out, stall), 8, "the new frames are delivered");
        // The gap frames of the two calls before pulled the fade gain down, so the frames are still
        // rising back to full level.
        assert!((out[7][0] - 8.0).abs() < 0.5, "the last frame is the eighth pushed: {:?}", out[7]);

        let started = Instant::now();
        assert_eq!(port.pop_waiting(&mut out, stall), 0);
        assert!(started.elapsed() >= stall, "after frames came, it waits again");
    }

    #[test]
    fn discard_queued_empties_the_ring_and_counts_the_frames_as_skipped() {
        let (mut port, mut tx) = AudioPort::detached(2048);
        push_indexed(&mut tx, 0, 600);
        let mut out = [[0.0f32; 2]; 100];
        assert_eq!(port.pop_frames(&mut out), 100);
        let handed_out = port.consumed() - port.skipped();

        assert_eq!(port.discard_queued(), 500);
        assert_eq!(port.available(), 0, "the ring is empty");
        assert_eq!(port.consumed() - port.skipped(), handed_out, "the frames handed out are unchanged");
        assert_eq!(port.consumed(), 600);
        assert_eq!(port.skipped(), 500);
        assert_eq!(port.shared.skipped_frames.load(std::sync::atomic::Ordering::Relaxed), 500);
    }

    /// A starting engine reports ready once its ring is full: draining the ring before that would keep
    /// it from ever getting there.
    #[test]
    fn discard_queued_leaves_the_ring_of_an_engine_that_is_not_ready() {
        let (mut port, mut tx) = AudioPort::detached(64);
        port.shared.ready.store(false, std::sync::atomic::Ordering::Release);
        push_indexed(&mut tx, 0, 20);
        assert_eq!(port.discard_queued(), 0);
        assert_eq!(port.available(), 20, "the preroll stays queued");
        port.shared.ready.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(port.discard_queued(), 20);
    }
}
