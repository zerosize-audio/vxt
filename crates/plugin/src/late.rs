//! While an XMOD route moves the synth, everything from the host is played a little later, and the plugin reports that as
//! latency: what the other synths send then arrives on time. Without such a route nothing here changes anything.

use zerosize_xmod::{LateInput, LateValue, Later, Wait};

use crate::midi::Relay;

/// Room for what comes in during the longest wait.
const MESSAGES: usize = 8192;

/// What the host sent and the synth does not play yet.
pub struct Late {
    /// What the studio asks for. It is another one each time the host prepares the plugin.
    pub wait: Wait,
    /// The same for the whole block.
    frames: u32,
    /// The host's frame at which the block starts.
    now: u64,
    messages: Later<([u8; 3], usize)>,
    pub input: LateInput,
    macros: LateValue<[f32; 4]>,
}

impl Default for Late {
    fn default() -> Self {
        Self {
            wait: Wait::default(),
            frames: 0,
            now: 0,
            messages: Later::new(MESSAGES),
            input: LateInput::new(),
            macros: LateValue::new(),
        }
    }
}

impl Late {
    /// Host frames that the synth waits in this block.
    #[must_use]
    pub const fn frames(&self) -> u32 {
        self.frames
    }

    /// Takes over what the studio asks for. Call it before anything else in a block.
    pub fn follow(&mut self) {
        self.frames = self.wait.frames();
    }

    /// Takes a message that the host sent `timing` frames into the block.
    pub fn push(&mut self, timing: u32, bytes: [u8; 3], len: usize, relay: &mut Relay) {
        let due = self.now + u64::from(self.frames) + u64::from(timing);
        // Without room the message is only early.
        if let Err((bytes, len)) = self.messages.push(due, (bytes, len)) {
            relay.push(0, bytes, len);
        }
    }

    /// Hands over what is due in this block of `frames` frames.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "an offset in a block is a small non-negative number"
    )]
    pub fn release(&mut self, frames: usize, to_engine: f64, relay: &mut Relay) {
        while let Some((due, (bytes, len))) = self.messages.pop_before(self.now + frames as u64) {
            let offset = due.saturating_sub(self.now) as f64 * to_engine;
            relay.push(offset as u64, bytes, len);
        }
    }

    /// Hands over everything at once.
    pub fn release_all(&mut self, relay: &mut Relay) {
        while let Some((_, (bytes, len))) = self.messages.pop_before(u64::MAX) {
            relay.push(0, bytes, len);
        }
    }

    /// The macros for the start of this block.
    pub fn macros(&mut self, macros: [f32; 4]) -> [f32; 4] {
        self.macros.next(self.now, macros, self.frames)
    }

    /// The block of `frames` frames is over.
    pub const fn advance(&mut self, frames: usize) {
        self.now += frames as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::AudioPort;
    use zerosize_xmod::{Address, Panel, Studio};

    use crate::xmod::Seat;

    /// Sends a note 100 frames into each of ten blocks of 512, and returns the frames for which the engine gets them.
    fn notes(late: &mut Late, to_engine: f64) -> Vec<u64> {
        let (mut port, mut tap) = AudioPort::with_midi_tap(256);
        let (mut relay, mut got) = (Relay::new(), vec![]);
        for block in 0..10u32 {
            late.follow();
            late.push(100, [0x90, 60, 100], 3, &mut relay);
            late.release(512, to_engine, &mut relay);
            // The port does not move here, so the block's own start is added by hand.
            relay.flush(&mut port, u64::from(block) * 512);
            while let Some((frame, ..)) = tap.pop() {
                got.push(frame - port.target_fill() as u64);
            }
            late.advance(512);
        }
        got
    }

    #[test]
    fn notes_wait_only_while_a_route_moves_the_synth() {
        let studio = Studio::loopback();
        let seats = [Seat::default(), Seat::default()];
        let [sends, receives] =
            seats.each_ref().map(|seat| seat.prepare(|| studio.clone(), Seat::format(48_000.0, 512)));
        let [from, to] = seats.each_ref().map(|seat| seat.panel().unwrap());
        let mut late = Late { wait: receives.clone(), ..Late::default() };
        let plain: Vec<_> = (0..10).map(|block| block * 512 + 100).collect();
        assert_eq!(notes(&mut late, 1.0), plain);

        let port = |panel: &Panel, port: &str| Address { instance: panel.id(), port: port.to_owned() };
        to.connect(port(&from, "xmod.audio"), port(&to, "tva.lvl"), 1.0).unwrap();
        from.tick();
        to.tick();
        late.follow();
        assert_eq!(late.frames(), 704);
        assert_eq!(sends.frames(), 0, "it only sends");
        let mut late = Late { wait: receives.clone(), ..Late::default() };
        assert_eq!(notes(&mut late, 1.0), plain[..9].iter().map(|at| at + 704).filter(|at| *at < 5120).collect::<Vec<_>>());
    }

    #[test]
    fn a_panic_leaves_nothing_behind() {
        let (mut late, mut relay) = (Late::default(), Relay::new());
        late.frames = 1_000;
        late.push(0, [0x90, 60, 100], 3, &mut relay);
        assert_eq!(relay.pending(), 0);
        late.release_all(&mut relay);
        relay.all_notes_off();
        assert_eq!(relay.pending(), 17);
        assert!(late.messages.is_empty());
    }
}
