//! The record feed: the notes and controllers the host plays, copied from the audio thread for the
//! editor while the ARP page records.
//!
//! One producer (the audio thread, through [`RecordFeed::push`] and [`RecordFeed::block`]) and one
//! consumer (the editor, through [`RecordFeed::drain`]) share a fixed ring of atomics. Neither side
//! locks or allocates. When the editor falls behind, the newest event is dropped and counted.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// A ring of this many entries; the editor drains it every frame.
const RING: usize = 256;

/// The beat bits that mean "no host position". A NaN is never a real beat.
const NO_BEAT: u64 = f64::NAN.to_bits();

/// One message the audio thread copied: its DAW beat (if the host gave one), whether the host was
/// playing at the block it arrived in, and its three bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FeedEvent {
    pub beat: Option<f64>,
    pub playing: bool,
    pub bytes: [u8; 3],
}

#[derive(Default)]
struct Entry {
    /// The beat as `f64` bits, or [`NO_BEAT`].
    beat: AtomicU64,
    /// The three bytes in the low bytes (little endian), and the playing flag in the fourth.
    packed: AtomicU64,
}

pub(crate) struct RecordFeed {
    entries: [Entry; RING],
    /// The next entry to write. Written only by the audio thread.
    head: AtomicUsize,
    /// The next entry to read. Written only by the editor.
    tail: AtomicUsize,
    /// Events dropped because the ring was full, since the editor last reset the count.
    dropped: AtomicU64,
    armed: AtomicBool,
    /// Whether the host was playing at the last block, as the audio thread last said.
    playing: AtomicBool,
    /// The host position at the start of the last block, as `f64` bits, or [`NO_BEAT`].
    beat: AtomicU64,
}

impl Default for RecordFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordFeed {
    #[cfg(test)]
    pub const CAPACITY: usize = RING;

    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: std::array::from_fn(|_| Entry::default()),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            armed: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            beat: AtomicU64::new(NO_BEAT),
        }
    }

    // Editor side.

    pub fn set_armed(&self, on: bool) {
        self.armed.store(on, Ordering::Relaxed);
    }

    #[must_use]
    pub fn armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }

    /// Appends every queued event to `out`, oldest first.
    pub fn drain(&self, out: &mut Vec<FeedEvent>) {
        let head = self.head.load(Ordering::Acquire);
        let mut tail = self.tail.load(Ordering::Relaxed);
        while tail != head {
            let entry = &self.entries[tail % RING];
            let beat = decode_beat(entry.beat.load(Ordering::Relaxed));
            let [b0, b1, b2, playing, ..] = entry.packed.load(Ordering::Relaxed).to_le_bytes();
            out.push(FeedEvent {
                beat,
                playing: playing != 0,
                bytes: [b0, b1, b2],
            });
            tail = tail.wrapping_add(1);
            self.tail.store(tail, Ordering::Release);
        }
    }

    /// Whether the host was playing at the start of the last block.
    #[must_use]
    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// The host position at the start of the last block.
    #[must_use]
    pub fn beat(&self) -> Option<f64> {
        decode_beat(self.beat.load(Ordering::Relaxed))
    }

    /// Events dropped because the ring was full, since the last [`RecordFeed::reset_dropped`].
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn reset_dropped(&self) {
        self.dropped.store(0, Ordering::Relaxed);
    }

    // Audio side. Neither method locks or allocates.

    /// Records the transport at the start of a block; the pushes that follow carry it.
    pub fn block(&self, playing: bool, beat: Option<f64>) {
        self.playing.store(playing, Ordering::Relaxed);
        self.beat.store(encode_beat(beat), Ordering::Relaxed);
    }

    /// Copies one message if the feed is armed and it is a note-off, note-on or control change.
    /// A full ring drops it and counts it.
    pub fn push(&self, beat: Option<f64>, bytes: [u8; 3]) {
        if !self.armed() || !matches!(bytes[0] & 0xF0, 0x80 | 0x90 | 0xB0) {
            return;
        }
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= RING {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = &self.entries[head % RING];
        entry.beat.store(encode_beat(beat), Ordering::Relaxed);
        let packed = u64::from_le_bytes([
            bytes[0],
            bytes[1],
            bytes[2],
            u8::from(self.playing()),
            0,
            0,
            0,
            0,
        ]);
        entry.packed.store(packed, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }
}

fn encode_beat(beat: Option<f64>) -> u64 {
    beat.map_or(NO_BEAT, f64::to_bits)
}

fn decode_beat(bits: u64) -> Option<f64> {
    let beat = f64::from_bits(bits);
    (!beat.is_nan()).then_some(beat)
}

/// The DAW beat of an event at `offset` samples into a block that starts at `pos` beats, at
/// `tempo` beats per minute. `None` unless the host gives both position and tempo.
#[must_use]
pub(crate) fn event_beat(
    pos: Option<f64>,
    tempo: Option<f64>,
    offset: u32,
    sample_rate: f64,
) -> Option<f64> {
    let (pos, tempo) = (pos?, tempo?);
    Some(pos + f64::from(offset) / sample_rate * tempo / 60.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nice_assert_no_alloc::assert_no_alloc;

    fn drained(feed: &RecordFeed) -> Vec<FeedEvent> {
        let mut out = Vec::new();
        feed.drain(&mut out);
        out
    }

    #[test]
    fn nothing_is_kept_while_disarmed() {
        let feed = RecordFeed::new();
        feed.block(true, Some(1.0));
        feed.push(Some(1.0), [0x90, 60, 100]);
        assert_eq!(drained(&feed), []);
        assert_eq!(feed.dropped(), 0);
    }

    #[test]
    fn notes_and_ccs_come_out_in_order_with_their_beats() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        feed.block(true, Some(4.0));
        feed.push(Some(4.25), [0x90, 60, 100]);
        feed.push(Some(4.5), [0xB0, 7, 64]);
        feed.push(Some(5.0), [0x81, 60, 0]);
        assert_eq!(
            drained(&feed),
            vec![
                FeedEvent {
                    beat: Some(4.25),
                    playing: true,
                    bytes: [0x90, 60, 100]
                },
                FeedEvent {
                    beat: Some(4.5),
                    playing: true,
                    bytes: [0xB0, 7, 64]
                },
                FeedEvent {
                    beat: Some(5.0),
                    playing: true,
                    bytes: [0x81, 60, 0]
                },
            ]
        );
    }

    #[test]
    fn playing_is_the_value_of_the_last_block() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        feed.block(true, None);
        feed.push(None, [0x90, 60, 100]);
        feed.block(false, None);
        feed.push(None, [0x80, 60, 0]);
        let events = drained(&feed);
        assert_eq!(
            events.iter().map(|e| e.playing).collect::<Vec<_>>(),
            [true, false]
        );
        assert!(!feed.playing());
    }

    #[test]
    fn other_messages_are_not_kept() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        feed.block(false, Some(0.0));
        feed.push(Some(0.0), [0xC0, 5, 0]);
        feed.push(Some(0.0), [0xE0, 0, 64]);
        feed.push(Some(0.0), [0xF8, 0, 0]);
        assert_eq!(drained(&feed), []);
        assert_eq!(feed.dropped(), 0);
    }

    #[test]
    fn a_missing_position_reads_as_none() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        feed.block(false, None);
        assert_eq!(feed.beat(), None);
        feed.push(None, [0x90, 60, 100]);
        assert_eq!(drained(&feed)[0].beat, None);
        feed.block(false, Some(2.5));
        assert_eq!(feed.beat(), Some(2.5));
    }

    #[test]
    fn an_overflow_drops_the_newest_and_counts_them() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        feed.block(true, Some(0.0));
        for i in 0..300u32 {
            feed.push(Some(f64::from(i)), [0x90, (i % 128) as u8, 100]);
        }
        assert_eq!(feed.dropped(), 44);
        let events = drained(&feed);
        assert_eq!(events.len(), RecordFeed::CAPACITY);
        for (i, e) in events.iter().enumerate() {
            assert_eq!(e.beat, Some(f64::from(u32::try_from(i).unwrap())));
            assert_eq!(e.bytes[1], u8::try_from(i % 128).unwrap());
        }
        feed.reset_dropped();
        assert_eq!(feed.dropped(), 0);
        feed.push(Some(999.0), [0x80, 1, 0]);
        assert_eq!(drained(&feed)[0].beat, Some(999.0));
    }

    #[test]
    fn pushing_allocates_nothing() {
        let feed = RecordFeed::new();
        feed.set_armed(true);
        assert_no_alloc(|| {
            feed.block(true, Some(1.0));
            for i in 0..1000u32 {
                feed.push(Some(f64::from(i)), [0x90, (i % 128) as u8, 100]);
                if i % 100 == 99 {
                    feed.block(true, Some(f64::from(i)));
                }
            }
        });
        assert_eq!(drained(&feed).len() as u64 + feed.dropped(), 1000);
    }

    #[test]
    fn an_event_beat_adds_its_offset_in_beats() {
        // 120 BPM is two beats a second: 24000 samples at 48 kHz is one beat.
        assert_eq!(
            event_beat(Some(3.0), Some(120.0), 24_000, 48_000.0),
            Some(4.0)
        );
        assert_eq!(event_beat(Some(3.0), Some(120.0), 0, 48_000.0), Some(3.0));
        assert_eq!(event_beat(None, Some(120.0), 0, 48_000.0), None);
        assert_eq!(event_beat(Some(3.0), None, 0, 48_000.0), None);
    }
}
