//! `NoteEvent` to raw MIDI bytes, for the engine's MIDI input (SCI channel 1), and the relay that
//! carries those bytes from the audio thread to the engine without losing any of them.

use std::collections::VecDeque;

use nice_plug::midi::{Channel, Key, NoteEvent, VoiceID};
use vxt_engine::AudioPort;

/// Messages the relay can hold while the engine is not taking them. A block's worth is a few
/// dozen; this is minutes of a dense controller stream, so reaching it means the engine is stuck.
pub const RELAY_CAPACITY: usize = 16_384;
/// Note keys: 16 channels of 128 notes.
const KEYS: usize = 16 * 128;

/// One message waiting for the engine: the bytes and when it applies, as engine frames after the
/// start of the block it was received in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Queued {
    offset: u64,
    bytes: [u8; 3],
    len: u8,
}

/// Audio-thread MIDI relay. Every message the host sends is queued here, in order, and handed to
/// the engine's port in that order. A message the engine refuses (its queue is full) stays queued
/// for the next block, so nothing is lost while the port is busy or briefly absent.
///
/// Notes are tracked per channel: a key is "held" when the last message accepted for it was a
/// note-on. When the queue overflows, or the port changes (the engine was restarted), the relay
/// queues a note-off for every held key, so no note can latch.
///
/// Allocation-free after `new`: the queue is pre-sized, the tracker is a fixed array.
pub struct Relay {
    queue: VecDeque<Queued>,
    /// Per channel, one bit per note: held.
    held: [u128; 16],
    /// Cursor of a pass that queues note-offs for held keys, if one is running.
    resync: Option<usize>,
    /// Engine frame of the last message handed to the port; later messages never go before it.
    last_at: u64,
    overflows: u64,
}

impl Default for Relay {
    fn default() -> Self {
        Self::new()
    }
}

impl Relay {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(RELAY_CAPACITY),
            held: [0; 16],
            resync: None,
            last_at: 0,
            overflows: 0,
        }
    }

    /// Queue a message `offset` engine frames after the start of the current block.
    pub fn push(&mut self, offset: u64, bytes: [u8; 3], len: usize) {
        let len = u8::try_from(len.min(3)).unwrap_or(3);
        if self.queue.len() >= RELAY_CAPACITY {
            // Not queued. A note-off lost here stays in `held`, and the resync below sends it.
            self.overflows += 1;
            self.resync = Some(0);
            return;
        }
        self.queue.push_back(Queued { offset, bytes, len });
        self.track(bytes, len);
    }

    /// Release every note: controller 123 (All Notes Off) on each channel, then forget the held
    /// keys so the resync does not repeat their note-offs.
    pub fn all_notes_off(&mut self) {
        for channel in 0..16u8 {
            self.push(0, [0xB0 | channel, 123, 0], 3);
        }
        self.held = [0; 16];
    }

    /// The port changed (the engine was replaced). Nothing queued before is lost; the held notes
    /// are released on the new engine.
    pub fn new_port(&mut self) {
        self.last_at = 0;
        self.resync = Some(0);
    }

    /// Hand queued messages to `port` in order, until it refuses one. Call once per block, before
    /// rendering, with the port the block will read from.
    ///
    /// `lead` is the extra distance, in engine frames, between the port's playback position and the
    /// audio the host is hearing. It is `HostResampler::stamp_lead` when the host rate is not
    /// 44.1 kHz, and 0 otherwise. Take it before the block's render, as the render moves it.
    pub fn flush(&mut self, port: &mut AudioPort, lead: u64) {
        // The machine runs `target_fill` frames ahead of what the host hears, so a message stamped
        // this far past the playback position meets its audio, whatever its offset in the block.
        let now = port.consumed() + port.target_fill() as u64 + lead;
        loop {
            self.fill_resync();
            let Some(&m) = self.queue.front() else { break };
            let at = (now + m.offset).max(self.last_at);
            if !port.send_midi(at, &m.bytes[..usize::from(m.len)]) {
                break;
            }
            self.last_at = at;
            self.queue.pop_front();
        }
    }

    /// Whether a queued message is a note-on with a velocity above zero (a note-on at velocity zero
    /// is a note-off). The engine then drops a state capture's pre-buffer, so the note is heard on
    /// time (see `AudioPort::skip_boost`).
    #[must_use]
    pub fn has_note_on(&self) -> bool {
        self.queue.iter().any(|m| m.len == 3 && m.bytes[0] & 0xF0 == 0x90 && m.bytes[2] > 0)
    }

    /// Messages not yet accepted by the engine.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code, reason = "read by the tests; the editor does not show it yet"))]
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Messages that did not fit the queue since start. Each one was resent as a note-off where it
    /// mattered (see `push`).
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code, reason = "read by the tests; the editor does not show it yet"))]
    pub const fn overflows(&self) -> u64 {
        self.overflows
    }

    fn track(&mut self, bytes: [u8; 3], len: u8) {
        if len != 3 {
            return;
        }
        let status = bytes[0] & 0xF0;
        let channel = usize::from(bytes[0] & 0x0F);
        let bit = 1u128 << (bytes[1] & 0x7F);
        let off = status == 0x80 || (status == 0x90 && bytes[2] == 0);
        if status == 0x90 && !off {
            self.held[channel] |= bit;
        } else if off {
            self.held[channel] &= !bit;
        }
    }

    /// Queue note-offs for held keys, as far as the queue has room, and continue on the next call
    /// when it does not.
    fn fill_resync(&mut self) {
        let Some(mut cursor) = self.resync else { return };
        while cursor < KEYS && self.queue.len() < RELAY_CAPACITY {
            let channel = cursor / 128;
            let note = cursor % 128;
            let bit = 1u128 << note;
            if self.held[channel] & bit != 0 {
                self.held[channel] &= !bit;
                let status = 0x80 | u8::try_from(channel).unwrap_or(0);
                let note = u8::try_from(note).unwrap_or(0);
                self.queue.push_back(Queued { offset: 0, bytes: [status, note, 0], len: 3 });
            }
            cursor += 1;
        }
        self.resync = (cursor < KEYS).then_some(cursor);
    }
}

/// Encode the events the emulator understands. Returns the bytes and their length (1 to 3).
/// Events with no MIDI equivalent for the emulator (voice-only modulation, `SysEx`) return `None`.
#[must_use]
#[allow(clippy::cast_possible_truncation, reason = "each byte is masked to 7 bits first")]
pub fn encode<S>(event: &NoteEvent<S>) -> Option<([u8; 3], usize)> {
    let (status, a, b, len) = match *event {
        NoteEvent::NoteOn { channel: Channel::Number(channel), key: Key::Number(note), velocity, .. } => {
            (0x90 | channel, note, to_7bit(velocity), 3)
        }
        NoteEvent::NoteOff { channel: Channel::Number(channel), key: Key::Number(note), velocity, .. } => {
            (0x80 | channel, note, to_7bit(velocity), 3)
        }
        NoteEvent::PolyPressure { channel: Channel::Number(channel), key: Key::Number(note), pressure, .. } => {
            (0xA0 | channel, note, to_7bit(pressure), 3)
        }
        NoteEvent::MidiCC { channel, cc, value, .. } => (0xB0 | channel, cc, to_7bit(value), 3),
        NoteEvent::MidiProgramChange { channel, program, .. } => (0xC0 | channel, program & 0x7F, 0, 2),
        NoteEvent::MidiChannelPressure { channel, pressure, .. } => (0xD0 | channel, to_7bit(pressure), 0, 2),
        NoteEvent::MidiPitchBend { channel, value, .. } => {
            let bend = pitch_bend_14bit(value);
            (0xE0 | channel, (bend & 0x7F) as u8, (bend >> 7) as u8, 3)
        }
        _ => return None,
    };
    Some(([status, a, b], len))
}

/// A CLAP choke's channel and note, for the held-note count (`state`): it has no MIDI of its own
/// ([`encode`] returns `None` for it), and the notes it ends are no longer held. 255 stands
/// for any channel or any key. A choke of one voice only (a note id, with any channel
/// and any key) is none: which note that voice plays is not known here, and it must not end every
/// held note.
#[must_use]
pub fn choke<S>(event: &NoteEvent<S>) -> Option<(u8, u8)> {
    let NoteEvent::Choke { voice_id, channel, key, .. } = *event else { return None };
    let (channel, note) = (channel.number().unwrap_or(255), key.number().unwrap_or(255));
    let one_voice = matches!(voice_id, VoiceID::ID(_)) && (channel, note) == (255, 255);
    (!one_voice).then_some((channel, note))
}

/// Normalised `0..=1` to a MIDI 7-bit value.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=127 first")]
fn to_7bit(v: f32) -> u8 {
    (v * 127.0).round().clamp(0.0, 127.0) as u8
}

/// Normalised `0..=1` (0.5 is centre) to a 14-bit pitch bend value.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=16383 first")]
fn pitch_bend_14bit(v: f32) -> u16 {
    (v * 16383.0).round().clamp(0.0, 16383.0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a note-on with a velocity above zero counts for a capture to give way to: not a
    /// note-off, a note-on at velocity zero, a controller, or an empty queue.
    #[test]
    fn a_note_on_with_velocity_is_what_yields_to_a_capture() {
        let one = |bytes: [u8; 3], len: usize| {
            let mut relay = Relay::new();
            relay.push(0, bytes, len);
            relay.has_note_on()
        };
        assert!(one([0x93, 60, 1], 3));
        assert!(!one([0x93, 60, 0], 3), "velocity zero is a note-off");
        assert!(!one([0x83, 60, 64], 3), "note-off");
        assert!(!one([0xB0, 7, 100], 3), "controller");
        assert!(!Relay::new().has_note_on(), "empty queue");
    }

    /// A choke ends its note for the held-note count, as a note-off does; nothing else is one. A
    /// wildcard channel or key (255 here) ends the notes on every channel or key.
    #[test]
    fn a_choke_counts_as_a_note_off() {
        let of = |voice_id, channel: u8, note: u8| NoteEvent::<()>::Choke {
            timing: 0,
            voice_id,
            channel: if channel == 255 { Channel::Wildcard } else { Channel::Number(channel) },
            key: if note == 255 { Key::Wildcard } else { Key::Number(note) },
        };
        let event = |channel, note| of(VoiceID::Wildcard, channel, note);
        assert_eq!(choke(&event(2, 60)), Some((2, 60)));
        assert!(encode(&event(2, 60)).is_none(), "no MIDI goes to the engine for it");
        let on: NoteEvent<()> = NoteEvent::NoteOn { timing: 0, voice_id: VoiceID::Wildcard, channel: Channel::Number(2), key: Key::Number(60), velocity: 0.8 };
        assert_eq!(choke(&on), None);
        // One voice by its note id: not every note.
        let voice = |channel, note| of(VoiceID::ID(7), channel, note);
        assert_eq!(choke(&voice(255, 255)), None, "a note id alone ends no held note");
        assert_eq!(choke(&voice(2, 60)), Some((2, 60)), "a voice with its key still ends that key");
        assert_eq!(choke(&voice(255, 60)), Some((255, 60)));
        assert_eq!(choke(&event(255, 255)), Some((255, 255)), "no note id: everything");

        let saved = crate::state::SavedState::default();
        let hold = |notes: &[(u8, u8)]| {
            for &(ch, n) in notes {
                saved.note_midi(&[0x90 | ch, n, 100]);
            }
        };
        hold(&[(2, 60), (2, 64)]);
        saved.note_choke(2, 60);
        assert_eq!(saved.held_notes(), 1, "one note");
        saved.note_choke(2, 255);
        assert_eq!(saved.held_notes(), 0, "any key on the channel");
        hold(&[(1, 60), (5, 60), (5, 61)]);
        saved.note_choke(255, 60);
        assert_eq!(saved.held_notes(), 1, "the key on any channel");
        hold(&[(1, 60), (9, 70)]);
        saved.note_choke(255, 255);
        assert_eq!(saved.held_notes(), 0, "everything");
    }

    #[test]
    fn note_on_is_channel_note_velocity() {
        let e: NoteEvent<()> = NoteEvent::NoteOn { timing: 0, voice_id: VoiceID::Wildcard, channel: Channel::Number(2), key: Key::Number(60), velocity: 1.0 };
        assert_eq!(encode(&e), Some(([0x92, 60, 127], 3)));
    }

    #[test]
    fn pitch_bend_centre_is_8192() {
        let e: NoteEvent<()> = NoteEvent::MidiPitchBend { timing: 0, channel: 0, value: 0.5 };
        let (bytes, len) = encode(&e).expect("pitch bend");
        assert_eq!(len, 3);
        assert_eq!(bytes[0], 0xE0);
        assert_eq!(u16::from(bytes[1]) | (u16::from(bytes[2]) << 7), 8192);
    }

    #[test]
    fn program_change_is_two_bytes() {
        let e: NoteEvent<()> = NoteEvent::MidiProgramChange { timing: 0, channel: 0, program: 5 };
        assert_eq!(encode(&e), Some(([0xC0, 5, 0], 2)));
    }
}

#[cfg(test)]
mod relay_tests {
    #![allow(clippy::cast_possible_truncation, reason = "test indices are small")]

    use nice_assert_no_alloc::assert_no_alloc;

    use super::*;

    #[test]
    fn messages_reach_the_port_in_order_and_survive_a_full_engine_queue() {
        // A port whose queue holds 4 messages: the relay must wait, not drop.
        let (mut port, mut tap) = AudioPort::with_midi_tap(4);
        let mut relay = Relay::new();
        for i in 0..10u8 {
            relay.push(0, [0x90, 60 + i, 100], 3);
        }
        relay.flush(&mut port, 0);
        assert_eq!(relay.pending(), 6, "four accepted, six kept");
        let mut got = Vec::new();
        for _ in 0..3 {
            while let Some((_, b, _)) = tap.pop() {
                got.push(b);
            }
            relay.flush(&mut port, 0);
        }
        while let Some((_, b, _)) = tap.pop() {
            got.push(b);
        }
        let want: Vec<[u8; 3]> = (0..10u8).map(|i| [0x90, 60 + i, 100]).collect();
        assert_eq!(got, want);
        assert_eq!(relay.pending(), 0);
    }

    #[test]
    fn stamps_keep_their_block_offsets_and_sit_a_fill_past_playback() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(64);
        let fill = port.target_fill() as u64;
        let mut relay = Relay::new();
        for (i, offset) in [0u64, 37, 255, 511].into_iter().enumerate() {
            relay.push(offset, [0xB0, 1, i as u8], 3);
        }
        relay.flush(&mut port, 0);
        let mut stamps = Vec::new();
        while let Some((frame, _, _)) = tap.pop() {
            stamps.push(frame);
        }
        // Every message is the same distance past playback plus its own offset.
        assert_eq!(stamps, vec![fill, fill + 37, fill + 255, fill + 511]);
    }

    #[test]
    fn a_lead_moves_every_stamp_on_top_of_the_fill_and_the_offset() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(64);
        let base = port.consumed() + port.target_fill() as u64;
        let mut relay = Relay::new();
        for (i, offset) in [0u64, 37, 255].into_iter().enumerate() {
            relay.push(offset, [0xB0, 1, i as u8], 3);
        }
        relay.flush(&mut port, 100);
        let mut stamps = Vec::new();
        while let Some((frame, _, _)) = tap.pop() {
            stamps.push(frame);
        }
        assert_eq!(stamps, vec![base + 100, base + 137, base + 355]);
    }

    #[test]
    fn a_later_message_never_goes_before_an_earlier_one() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(64);
        let mut relay = Relay::new();
        relay.push(300, [0xB0, 1, 1], 3);
        relay.flush(&mut port, 0);
        // The next block's message at offset 0 would be stamped before the first one's offset
        // allows, since playback has not moved; the relay keeps the order.
        relay.push(0, [0xB0, 1, 2], 3);
        relay.flush(&mut port, 0);
        let first = tap.pop().expect("first").0;
        let second = tap.pop().expect("second").0;
        assert!(second >= first);
    }

    #[test]
    fn held_note_is_released_after_the_queue_overflowed_over_its_note_off() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(RELAY_CAPACITY * 2);
        let mut relay = Relay::new();
        relay.push(0, [0x90, 60, 100], 3);
        for i in 0..(RELAY_CAPACITY - 1) {
            relay.push(0, [0xB0, 1, (i % 128) as u8], 3);
        }
        // The queue is full: this note-off cannot be queued and is counted as an overflow.
        relay.push(0, [0x80, 60, 0], 3);
        assert_eq!(relay.overflows(), 1);
        relay.flush(&mut port, 0);
        let mut last = None;
        while let Some((_, b, _)) = tap.pop() {
            last = Some(b);
        }
        assert_eq!(last, Some([0x80, 60, 0]), "the held note is released");
        assert_eq!(relay.pending(), 0);
    }

    #[test]
    fn port_change_releases_every_held_note_once() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(64);
        let mut relay = Relay::new();
        relay.push(0, [0x91, 10, 90], 3);
        relay.push(0, [0x90, 70, 90], 3);
        relay.push(0, [0x90, 80, 90], 3);
        relay.push(0, [0x80, 80, 0], 3);
        relay.flush(&mut port, 0);
        // A new engine: the old one is gone, so release what is still held on it.
        relay.new_port();
        let (mut port2, mut tap2) = AudioPort::with_midi_tap(64);
        relay.flush(&mut port2, 0);
        let mut sent = Vec::new();
        while let Some((_, b, _)) = tap.pop() {
            sent.push(b);
        }
        while let Some((_, b, _)) = tap2.pop() {
            sent.push(b);
        }
        let offs: Vec<[u8; 3]> = sent.iter().copied().filter(|b| b[0] & 0xF0 == 0x80).collect();
        // Note 80's own note-off first (sent on the old port), then the release of the held keys on
        // the new one: channel 0 before channel 1. Each held key is released exactly once.
        assert_eq!(
            offs,
            vec![[0x80, 80, 0], [0x80, 70, 0], [0x81, 10, 0]],
            "own note-off, then held notes in channel order, once each"
        );
    }

    #[test]
    fn push_and_flush_do_not_allocate() {
        let (mut port, mut tap) = AudioPort::with_midi_tap(256);
        let mut relay = Relay::new();
        assert_no_alloc(|| {
            for i in 0..100u8 {
                relay.push(u64::from(i), [0x90, i & 0x7F, 100], 3);
                relay.push(u64::from(i), [0x80, i & 0x7F, 0], 3);
            }
            relay.flush(&mut port, 0);
            relay.new_port();
            relay.flush(&mut port, 0);
        });
        let mut n = 0;
        while tap.pop().is_some() {
            n += 1;
        }
        assert!(n >= 200);
    }
}
