//! The copy buffer between the audio thread and the HD ANALYZER page. The audio thread copies the
//! plugin's final output (after the output gain) while the editor holds a lease; the editor reads
//! the copy at its own pace.
//!
//! The audio thread never locks, waits or allocates. With no lease held, [`Tap::write`] loads the
//! lease end and the frames-written count (both Relaxed) and returns: two loads and a compare, with
//! no store. The editor renews the lease each time it reads, so the copy stops once the editor
//! stops asking.
//!
//! A run starts again (a restart marker) when the lease is renewed after it ran out, when the rate
//! changes, and when the lease end cuts the audio, whether a block is truncated there or dropped
//! whole. A reader behind the marker gets an overrun and no frame from before it, and so
//! does a reader that has read right up to the marker, because the gap comes after its last frame.
//! So a stall or a rate change is never played back as live audio. The editor calls
//! [`Tap::renew_lease`] before every read.
//!
//! A frame lives in the slot of its index modulo [`CAPACITY`]. The writer stores a chunk of at most
//! [`PUBLISH_CHUNK`] frames and then publishes the frames-written count. A reader drops the frames
//! the writer may be overwriting while it copies (see [`Tap::read_since`]).

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Frames kept: 2^19, about 10.9 s at 48 kHz.
pub(crate) const CAPACITY: usize = 1 << 19;

/// Frames the writer stores between two publishes of the count. A reader must allow for it: the
/// writer can be storing up to this many frames past the published count at any moment.
const PUBLISH_CHUNK: usize = 256;

/// The copy of the output, with its lease and the sample rate. Shared by the audio thread (the
/// writer) and the editor (the reader).
pub(crate) struct Tap {
    /// Samples as f32 bits, two per frame (left, right), `CAPACITY` frames.
    samples: Box<[AtomicU32]>,
    /// Frames written so far. Only the audio thread stores it.
    written: AtomicU64,
    /// Frames written at which the lease runs out. Zero until the first lease.
    lease_end: AtomicU64,
    /// The host sample rate, as f32 bits. Zero until the plugin is initialised.
    rate: AtomicU32,
    /// Frames written when the current run began: the last lapse of the lease or rate change. Only
    /// ever moves forward ([`AtomicU64::fetch_max`]).
    restart: AtomicU64,
}

/// What a read found. The frames it appended are intact in both cases; `Overrun` means some frames
/// since the cursor were lost, because the reader fell more than [`CAPACITY`] behind or the writer
/// overwrote them during the copy.
pub(crate) enum Read {
    Fresh { rate: f32 },
    Overrun { rate: f32 },
}

impl Tap {
    pub(crate) fn new() -> Self {
        Self {
            samples: (0..2 * CAPACITY).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            lease_end: AtomicU64::new(0),
            rate: AtomicU32::new(0),
            restart: AtomicU64::new(0),
        }
    }

    /// Sets the sample rate and starts a new run at the frames written now. `initialize` calls it
    /// on the main thread (CLAP activate, VST3 setActive) and sometimes on the audio thread (a state
    /// restore while the plugin processes). The restart is stored before the rate's Release store,
    /// so a reader that acquires the new rate also sees the new run.
    pub(crate) fn set_rate(&self, hz: f32) {
        self.restart.fetch_max(self.written.load(Ordering::Acquire), Ordering::Relaxed);
        self.rate.store(hz.to_bits(), Ordering::Release);
    }

    /// Copies `frames` up to the lease end. Called by the audio thread once per block. Every frame
    /// dropped past the lease end is marked before any later frame is published, so a reader that
    /// sees a later frame also sees the mark. With no lease held, the first dropped block marks the
    /// cut, and each later one only loads: no read-modify-write happens after the first.
    pub(crate) fn write(&self, frames: &[[f32; 2]]) {
        let end = self.lease_end.load(Ordering::Relaxed);
        let mut at = self.written.load(Ordering::Relaxed);
        if at >= end {
            if !frames.is_empty() && self.restart.load(Ordering::Relaxed) < at {
                self.restart.fetch_max(at, Ordering::Relaxed);
            }
            return;
        }
        let room = usize::try_from(end - at).unwrap_or(usize::MAX);
        let take = frames.len().min(room);
        for chunk in frames[..take].chunks(PUBLISH_CHUNK) {
            // Orders the previous publish before these stores, for a reader that sees one of them.
            fence(Ordering::Release);
            for (k, frame) in chunk.iter().enumerate() {
                let slot = slot(at + k as u64);
                self.samples[slot].store(frame[0].to_bits(), Ordering::Relaxed);
                self.samples[slot + 1].store(frame[1].to_bits(), Ordering::Relaxed);
            }
            at += chunk.len() as u64;
            self.written.store(at, Ordering::Release);
        }
        // The block crossed the lease end: mark the cut, so a renew that reopens the copy cannot hide
        // the gap. Frames written after it are published later, so a reader that sees them sees this.
        if take < frames.len() {
            self.restart.fetch_max(at, Ordering::Relaxed);
        }
    }

    /// Lets the writer copy `seconds` more of audio, counted from the frames written now. The editor
    /// calls this before every read, on the thread that reads, so its own reads see the new run. A
    /// lease renewed after it ran out starts a new run here.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the frame count is a non-negative product of seconds and rate, rounded down"
    )]
    pub(crate) fn renew_lease(&self, seconds: f32) {
        let rate = f32::from_bits(self.rate.load(Ordering::Acquire));
        let frames = (f64::from(seconds) * f64::from(rate)).max(0.0) as u64;
        let now = self.written.load(Ordering::Acquire);
        if now >= self.lease_end.load(Ordering::Relaxed) {
            self.restart.fetch_max(now, Ordering::Relaxed);
        }
        self.lease_end.store(now + frames, Ordering::Relaxed);
    }

    /// Appends every frame from `cursor` to the newest to `out`, then moves `cursor` to the newest.
    /// Frames from before the current run are skipped, as are frames the writer may have
    /// overwritten during the copy and frames more than [`CAPACITY`] old. Any of these makes the
    /// read an overrun. The editor calls [`Tap::renew_lease`] before each read, so a lapse is always
    /// renewed before the read that follows it.
    pub(crate) fn read_since(&self, cursor: &mut u64, out: &mut Vec<[f32; 2]>) -> Read {
        let newest = self.written.load(Ordering::Acquire);
        let rate = f32::from_bits(self.rate.load(Ordering::Acquire));
        let restart = self.restart.load(Ordering::Relaxed);
        let capacity = CAPACITY as u64;
        // A reader that has read up to the restart (its last frame is the one before the run) spans
        // the gap. A fresh reader at zero does not. This costs an extra overrun for a reader that
        // sat exactly at a restart with no frames since.
        let behind_run = *cursor < restart || (*cursor == restart && *cursor > 0);
        let from = (*cursor).max(restart);
        let lapped = newest.saturating_sub(from) > capacity;
        let first = from.max(newest.saturating_sub(capacity));
        let start = out.len();
        for index in first..newest {
            let slot = slot(index);
            out.push([
                f32::from_bits(self.samples[slot].load(Ordering::Relaxed)),
                f32::from_bits(self.samples[slot + 1].load(Ordering::Relaxed)),
            ]);
        }
        // Orders the copy before the count read below.
        fence(Ordering::Acquire);
        // The writer has stored at most PUBLISH_CHUNK frames past the count it published before
        // this read, so every frame below this index may have been overwritten.
        let published = self.written.load(Ordering::Relaxed);
        let unsafe_below = (published + PUBLISH_CHUNK as u64).saturating_sub(capacity);
        let dropped = usize::try_from(unsafe_below.min(newest).saturating_sub(first)).unwrap_or(usize::MAX);
        out.drain(start..start + dropped);
        *cursor = newest;
        if behind_run || lapped || dropped > 0 {
            Read::Overrun { rate }
        } else {
            Read::Fresh { rate }
        }
    }
}

/// The first of frame `index`'s two samples.
fn slot(index: u64) -> usize {
    usize::try_from(index % CAPACITY as u64).unwrap_or(0) * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(debug_assertions)]
    use nice_assert_no_alloc::assert_no_alloc;

    const RATE: f32 = 48_000.0;

    /// Frames whose left sample is their index, so a read can be checked against where it came from.
    #[allow(clippy::cast_precision_loss, reason = "test indices stay far below 2^24")]
    fn numbered(from: usize, n: usize) -> Vec<[f32; 2]> {
        (from..from + n).map(|i| [i as f32, -(i as f32)]).collect()
    }

    #[test]
    fn frames_arrive_once_in_order() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(1.0);
        let mut next = 0;
        for n in [1, 7, 8192, 3] {
            tap.write(&numbered(next, n));
            next += n;
        }
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Fresh { .. }));
        assert_eq!(out, numbered(0, next));
        assert_eq!(cursor, u64::try_from(next).unwrap());

        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Fresh { .. }));
        assert_eq!(out.len(), 0, "a frame is delivered once");
    }

    #[test]
    fn nothing_is_copied_without_a_lease() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.write(&numbered(0, 1000));
        let mut cursor = 0;
        let mut out = Vec::new();
        tap.read_since(&mut cursor, &mut out);
        assert_eq!(out.len(), 0);
        assert_eq!(cursor, 0);
    }

    #[test]
    fn the_lease_runs_out() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 30_000));
        let mut cursor = 0;
        let mut out = Vec::new();
        // The copy stopped at the lease end, and the run ends there too: the read spans the gap.
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(cursor, 24_000);
        assert!(out.is_empty(), "no frame from after the lease end");
    }

    /// A renew that loaded the frames-written count before a block crossed the lease end, and stored
    /// its lease after the cut, reopens the copy with no restart of its own. The cut itself must mark
    /// the gap, so the reader after it gets an overrun and only the frames written past the cut.
    #[test]
    fn a_block_crossing_the_lease_end_marks_the_cut() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        let mut cursor = 0;
        let mut out = Vec::new();
        tap.write(&numbered(0, 23_000));
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Fresh { .. }));
        // The racing renew's load saw 23 000 frames written. The block below crosses the lease end at 24 000.
        tap.write(&numbered(23_000, 3_000));
        tap.lease_end.store(23_000 + 24_000, Ordering::Relaxed);
        tap.write(&numbered(900_000, 500));
        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(900_000, 500));
    }

    #[test]
    fn a_reader_lapped_gets_an_overrun_and_intact_frames() {
        let total = CAPACITY + 1000;
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(20.0);
        tap.write(&numbered(0, total));
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(cursor, u64::try_from(total).unwrap());
        assert_ne!(out.len(), 0);
        assert_eq!(out, numbered(total - out.len(), out.len()));
    }

    /// A whole block dropped past the lease end must mark the cut. The stale renew below reopens the
    /// copy with no restart of its own, as in the race where it loads the count before the lease ends.
    #[test]
    fn a_whole_dropped_block_marks_the_gap() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 24_000));
        tap.write(&numbered(24_000, 480));
        tap.lease_end.store(24_000 + 480, Ordering::Relaxed);
        tap.write(&numbered(900_000, 480));
        let mut cursor = 24_000;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(900_000, 480));
    }

    /// An idle tap marks the cut once. After the first dropped block, the restart stays at the frame
    /// count, and later dropped blocks leave it unchanged.
    #[test]
    fn an_idle_tap_marks_once() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 24_000));
        let block = numbered(24_000, 480);
        for _ in 0..100 {
            tap.write(&block);
        }
        assert_eq!(tap.restart.load(Ordering::Relaxed), 24_000);
        tap.write(&block);
        assert_eq!(tap.restart.load(Ordering::Relaxed), 24_000);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn writing_does_not_allocate() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let block = numbered(0, 512);
        assert_no_alloc(|| tap.write(&block));
        tap.renew_lease(1.0);
        assert_no_alloc(|| tap.write(&block));
        // The dropped path: a lease of 24 000 frames, filled exactly, then a block past its end.
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 24_000));
        assert_no_alloc(|| tap.write(&block));
        // The truncated path: a renew that reopens the copy, then a block that crosses its end.
        tap.renew_lease(0.5);
        let crossing = numbered(24_000, 30_000);
        assert_no_alloc(|| tap.write(&crossing));
    }

    #[test]
    fn a_stall_past_the_lease_reads_no_stale_frames() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let (mut cursor, mut out) = (0u64, Vec::new());
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 1000));
        tap.read_since(&mut cursor, &mut out);
        // The editor stalls: the audio runs on, and the copy stops at the lease end (24 000 frames).
        tap.write(&numbered(1000, 30_000));
        tap.renew_lease(0.5);
        tap.write(&numbered(1_000_000, 500));
        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(1_000_000, 500));
    }

    #[test]
    fn a_new_reader_after_a_lapse_gets_no_old_frames() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 24_000));
        tap.renew_lease(0.5);
        tap.write(&numbered(500_000, 24_000));
        tap.renew_lease(0.5);
        tap.write(&numbered(900_000, 1000));
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(900_000, 1000));
    }

    #[test]
    fn a_rate_change_starts_a_fresh_run() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 1000));
        tap.set_rate(44_100.0);
        tap.renew_lease(0.5);
        tap.write(&numbered(5000, 500));
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(5000, 500));
    }

    #[cfg(debug_assertions)]
    const PROBE_ENV: &str = "VXT_ANALYZER_ALLOC_PROBE";

    /// The guard aborts the process on an allocation rather than panicking, so the probe runs in a
    /// child process of this test binary. The child must abort: a signal, not libtest's exit 101 for
    /// a failed test. The guard is installed only with debug assertions, so this is debug only.
    #[cfg(debug_assertions)]
    #[test]
    fn an_allocation_inside_the_guard_is_fatal() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "analyzer::tap::tests::alloc_probe"])
            .env(PROBE_ENV, "1")
            .output()
            .unwrap();
        assert!(!output.status.success(), "the guard let an allocation through");
        assert_ne!(output.status.code(), Some(101), "the probe failed as a test instead of aborting");
    }

    /// Allocates inside the guard when run by the test above; does nothing otherwise.
    #[cfg(debug_assertions)]
    #[test]
    fn alloc_probe() {
        if std::env::var_os(PROBE_ENV).is_none() {
            return;
        }
        assert_no_alloc(|| std::hint::black_box(vec![1u8; 1000]).len());
    }

    // The reviewer's probes, ported: a reader that has caught up when the lease runs out, or when the
    // rate changes, spans the gap and must get an overrun.
    #[test]
    fn a_caught_up_reader_spans_a_lapse() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let (mut cursor, mut out) = (0u64, Vec::new());
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 1000));
        tap.read_since(&mut cursor, &mut out);
        tap.renew_lease(0.5);
        tap.write(&numbered(1000, 30_000)); // the lease runs out at 25 000
        out.clear();
        tap.read_since(&mut cursor, &mut out);
        tap.renew_lease(0.5);
        tap.write(&numbered(1_000_000, 500));
        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(1_000_000, 500));
    }

    #[test]
    fn a_stall_between_renew_and_read_spans_the_gap() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let (mut cursor, mut out) = (0u64, Vec::new());
        tap.renew_lease(0.5);
        // The editor stalls between its renew and its read; the lease runs out during the stall.
        tap.write(&numbered(0, 30_000));
        tap.read_since(&mut cursor, &mut out);
        assert_eq!(cursor, 24_000);
        tap.renew_lease(0.5);
        tap.write(&numbered(1_000_000, 500));
        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(1_000_000, 500));
    }

    #[test]
    fn a_caught_up_reader_spans_a_rate_change() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let (mut cursor, mut out) = (0u64, Vec::new());
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 1000));
        tap.read_since(&mut cursor, &mut out); // cursor = 1000 = written
        tap.set_rate(44_100.0);
        tap.renew_lease(0.5);
        tap.write(&numbered(5000, 500));
        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(out, numbered(5000, 500));
    }
}
