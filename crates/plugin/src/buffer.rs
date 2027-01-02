//! The BUFFER setting: how many frames the engine keeps queued ahead of the host, which is the
//! plugin's latency. A lower setting sounds sooner and leaves the worker less time for a slow
//! chunk; the engine grows its own margin after an underrun (see `vxt_engine`) and the setting is
//! the floor of that.

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use nice_plug::params::persist::PersistentField;
use nice_plug::prelude::*;
use vxt_engine::{HostResampler, CONVERTER_CHUNK, ENGINE_RATE};

use crate::hub::Hub;
use crate::kind::Kind;
use crate::Vxt;
#[cfg(test)]
use crate::VxtEmulator;

/// Frames the converter pulls from the engine at a time (see `vxt_engine::HostResampler`), and a
/// margin for the worker's chunk: what one host block needs beyond itself (see `floor_frames`).
const PULL_FRAMES: usize = CONVERTER_CHUNK;
const CHUNK_MARGIN: usize = 64;
/// Engine frames the fill keeps beyond what one callback takes: what the Lowest choice leaves at
/// 128-frame blocks at 44.1 kHz (1024 - 256), so a large host block gets as long to ride out a late
/// engine thread as a small one.
const STALL_MARGIN: usize = 768;
/// Host block assumed before the first one arrives. The host's `max_buffer_size` is only an upper
/// bound (often 4096 or 8192 while the real blocks are 128), so the floor follows the blocks seen.
pub const FIRST_BLOCK_GUESS: usize = 512;

/// A latency choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Buffer {
    /// 4096 engine frames, 93 ms.
    Normal,
    /// 2048 frames, 46 ms.
    Low,
    /// 1024 frames, 23 ms.
    Lowest,
}

impl Buffer {
    pub const ALL: [Self; 3] = [Self::Normal, Self::Low, Self::Lowest];

    /// The built-in choice: what a new instance uses when the global settings name none (see
    /// `settings`). A project saved before the setting existed keeps the instance's choice, the
    /// global one.
    pub const DEFAULT: Self = Self::Lowest;

    /// Engine frames (44.1 kHz) kept queued.
    #[must_use]
    pub const fn frames(self) -> usize {
        match self {
            Self::Normal => 4096,
            Self::Low => 2048,
            Self::Lowest => 1024,
        }
    }

    /// The name saved in the plugin state.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Low => "low",
            Self::Lowest => "lowest",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|b| b.name().eq_ignore_ascii_case(name.trim()))
    }

    const fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Self {
        Self::ALL
            .get(usize::from(code))
            .copied()
            .unwrap_or(Self::DEFAULT)
    }
}

impl Default for Buffer {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The engine frames one callback takes for a host block of `max_block` frames at `host_rate`: the
/// block, the converter's pull and a chunk of margin. Below it the audio side would empty the ring
/// within one callback. The fill floor adds a stall margin on top (see `fill_floor`).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "a block is a few thousand frames"
)]
pub fn floor_frames(max_block: usize, host_rate: f64) -> usize {
    let block = (max_block as f64 * ENGINE_RATE / host_rate).ceil() as usize;
    block + PULL_FRAMES + CHUNK_MARGIN
}

/// The least fill, in engine frames, for a host block of `max_block` frames at `host_rate`: at
/// least what the guessed block takes (`FIRST_BLOCK_GUESS`, so tiny first blocks do not leave too
/// little), and what the real block takes plus `STALL_MARGIN` for a late engine thread.
#[must_use]
pub fn fill_floor(max_block: usize, host_rate: f64) -> usize {
    floor_frames(max_block.max(FIRST_BLOCK_GUESS), host_rate)
        .max(floor_frames(max_block, host_rate) + STALL_MARGIN)
}

/// The setting the hub and the engine are running with. Atomics only, so the audio thread reads it.
pub struct Setting {
    code: AtomicU8,
    floor: AtomicUsize,
}

impl Setting {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            code: AtomicU8::new(Buffer::DEFAULT.code()),
            floor: AtomicUsize::new(0),
        }
    }

    #[must_use]
    pub fn buffer(&self) -> Buffer {
        Buffer::from_code(self.code.load(Ordering::Relaxed))
    }

    pub fn set_buffer(&self, buffer: Buffer) {
        self.code.store(buffer.code(), Ordering::Relaxed);
    }

    /// Record the host's block size, as [`fill_floor`] gives it.
    pub fn set_floor(&self, frames: usize) {
        self.floor.store(frames, Ordering::Relaxed);
    }

    /// The least fill the host is kept at (see [`set_floor`](Self::set_floor)).
    pub fn floor(&self) -> usize {
        self.floor.load(Ordering::Relaxed)
    }

    /// Engine frames to keep queued: the choice, but not below the floor.
    #[must_use]
    pub fn fill_frames(&self) -> usize {
        self.buffer()
            .frames()
            .max(self.floor.load(Ordering::Relaxed))
    }
}

impl Default for Setting {
    fn default() -> Self {
        Self::new()
    }
}

/// The persisted `buffer` field: the choice's name (`normal`, `low` or `lowest`). Setting it, as the
/// host does when it loads a project, tells the hub, so the engine starts with it. A new instance
/// starts with the global choice (see `settings`), and a project without the key, like one
/// without a `daw-sync` key, keeps it.
pub struct BufferField {
    text: Mutex<String>,
    hub: Arc<Hub>,
}

impl BufferField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self {
            text: Mutex::new(String::new()),
            hub,
        }
    }

    /// The choice in force: the saved one, or the default when none is saved.
    #[must_use]
    pub fn get(&self) -> Buffer {
        self.hub.buffer()
    }

    /// The editor's choice: saved with the project and applied by the next block.
    pub fn choose(&self, buffer: Buffer) {
        buffer.name().clone_into(&mut self.lock());
        self.hub.set_buffer(buffer);
    }

    fn lock(&self) -> MutexGuard<'_, String> {
        self.text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl PersistentField<'_, String> for BufferField {
    fn set(&self, text: String) {
        self.hub
            .set_buffer(Buffer::from_name(&text).unwrap_or_default());
        *self.lock() = text;
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // A project saved before the setting existed has no text; it saves the name it runs with.
        let text = self.lock();
        if text.is_empty() {
            f(&self.hub.buffer().name().to_owned())
        } else {
            f(&text)
        }
    }
}

/// Latency the plugin reports for a fill of `fill` engine frames: the fill at the host rate plus,
/// when the host rate is not 44.1 kHz, the converter's delay and the lead of the MIDI stamps over
/// what the host hears: the most the converter can hold between two host blocks, for any pattern
/// of block sizes (see `HostResampler::lead_frames`). Notes are heard this long after the host
/// sends them.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "a latency is a few thousand frames"
)]
pub fn latency_samples(fill: usize, host_rate: f64, resampler: Option<&HostResampler>) -> u32 {
    let fill_host = (fill as f64 * host_rate / ENGINE_RATE).round() as usize;
    let delay = resampler.map_or(0, |r| r.delay_frames() + r.lead_frames());
    (fill_host + delay) as u32
}

/// Shown in the editor and sent to the host.
#[allow(
    clippy::cast_possible_truncation,
    reason = "milliseconds of latency fit f32"
)]
fn latency_ms(samples: u32, host_rate: f64) -> f32 {
    (f64::from(samples) * 1000.0 / host_rate) as f32
}

/// The pull `initialize` tells an engine whose pull is `running` (see `VxtEmulator::host_pull`): none
/// for one that has a pull already, which keeps it until the first block (`apply_buffer` sets the
/// block's pull before that block takes anything). Raising it here would end a capture under way
/// with `Behind` and lengthen the pause expected of the next, for no slowness of the machine;
/// keeping it is safe, since nobody pulls before that block and a capture's floor is at least the
/// fill target anyway. Only an engine with none yet (zero: no capture) is told `pull`.
pub(crate) fn pull_at_initialize(running: usize, pull: usize) -> Option<usize> {
    (running == 0).then_some(pull)
}

impl<K: Kind> Vxt<K> {
    /// Report `fill`, and what the synth waits for others (see [`crate::late`]), as the latency: to the editor now, and to the host through `set`.
    pub(crate) fn report_latency(&mut self, fill: usize, set: impl FnOnce(u32)) {
        let wait = self.late.frames();
        let samples = latency_samples(fill, self.sample_rate, self.resampler.as_ref()) + wait;
        self.hub
            .set_latency_ms(latency_ms(samples, self.sample_rate));
        set(samples);
        self.reported_fill = fill;
        self.reported_wait = wait;
    }

    /// `initialize`: set the BUFFER floor for a host whose blocks are at most `max_block` frames.
    ///
    /// A new instance starts from a typical block, not the host's upper bound, and the floor rises in
    /// `process` if a larger block arrives (see `apply_buffer`). A restart keeps the largest block
    /// already seen (clamped to the new `max_block`): the latency change that raised the floor makes a
    /// CLAP host restart the plugin, and starting again from the guess would report the low latency,
    /// then the high one on the next big block, and restart again, in a loop (issue #4). Before any
    /// block, the floor is the guess's `floor_frames` with no stall margin; once a block is seen, it
    /// is `fill_floor` of the largest block, the value `note_block` sets, so a restart reports
    /// nothing new.
    pub(crate) fn start_floor(&mut self, max_block: usize) {
        self.max_block = max_block;
        self.block_since_init = false;
        self.largest_block = self.largest_block.min(max_block);
        let floor = if self.largest_block == 0 {
            floor_frames(max_block.min(FIRST_BLOCK_GUESS), self.sample_rate)
        } else {
            fill_floor(self.largest_block, self.sample_rate)
        };
        self.hub.set_fill_floor(floor);
    }

    /// The most engine frames one callback takes from the ring, for a state capture to keep queued
    /// (the engine's floor is this or its fill target, whichever is more): `floor_frames` of the
    /// largest block the host has sent, at least `FIRST_BLOCK_GUESS` (as the fill floor, so tiny
    /// first blocks do not leave a capture too little for a normal one). Before the first block
    /// since `initialize`, the guess (the declared maximum if smaller), as for the fill floor: the
    /// declared maximum would buy nothing (nobody pulls before that block, which sets its own
    /// pull before it takes anything, and the floor is at least the fill target anyway) and would
    /// hold back every capture of a host declaring far more than it sends. Zero before
    /// `initialize`: no capture.
    pub(crate) fn host_pull(&self) -> usize {
        if self.block_since_init {
            floor_frames(self.largest_block.max(FIRST_BLOCK_GUESS), self.sample_rate)
        } else if self.max_block == 0 {
            0
        } else {
            floor_frames(self.max_block.min(FIRST_BLOCK_GUESS), self.sample_rate)
        }
    }

    /// Raise the BUFFER floor when `block` is larger than any block seen before.
    fn note_block(&mut self, block: usize) {
        self.block_since_init = true;
        if block > self.largest_block {
            self.largest_block = block;
            self.hub.set_fill_floor(fill_floor(block, self.sample_rate));
        }
    }

    /// Audio thread, once per block of `block` frames: raise the floor when the host sends a larger
    /// block than before, and pass a changed BUFFER setting to the engine and the host.
    pub(crate) fn apply_buffer(&mut self, block: usize, context: &mut impl ProcessContext<Self>) {
        self.note_block(block);
        let want = self.hub.fill_frames();
        let pull = self.host_pull();
        // For an engine started later too, with or without a port here.
        self.hub.set_host_pull(pull);
        let least = self.hub.least_fill();
        if let Some(port) = self.audio.as_ref() {
            // The least fill an unboosted capture keeps queued (see `AudioPort::set_fill_floor`).
            if port.fill_floor() != least {
                port.set_fill_floor(least);
            }
            if port.fill_setting() != want {
                port.set_target_fill(want);
            }
            if port.host_pull() != pull {
                port.set_host_pull(pull);
                // A capture that could not get far enough ahead for the old pull (or none, before
                // this first block) may now: asked for again at once.
                self.hub.saved.forget_behind();
            }
        }
        if want != self.reported_fill || self.late.frames() != self.reported_wait {
            self.report_latency(want, |samples| context.set_latency_samples(samples));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_unknown_is_none() {
        for b in Buffer::ALL {
            assert_eq!(Buffer::from_name(b.name()), Some(b));
        }
        assert_eq!(Buffer::from_name(" LOW "), Some(Buffer::Low));
        assert_eq!(Buffer::from_name(""), None);
        assert_eq!(Buffer::default(), Buffer::DEFAULT);
    }

    #[test]
    fn the_floor_covers_a_block_the_pull_a_chunk_and_a_stall() {
        // 512 host frames at 48 kHz are 470.4 engine frames.
        assert_eq!(floor_frames(512, 48_000.0), 471 + 64 + 64);
        assert_eq!(floor_frames(128, 44_100.0), 128 + 64 + 64);
        let setting = Setting::new();
        setting.set_buffer(Buffer::Lowest);
        setting.set_floor(fill_floor(2048, 44_100.0));
        assert_eq!(
            setting.fill_frames(),
            2048 + 128 + 768,
            "a big block lifts the lowest choice"
        );
        setting.set_floor(fill_floor(128, 44_100.0));
        assert_eq!(setting.fill_frames(), 1024);
        assert_eq!(
            fill_floor(128, 44_100.0),
            Buffer::Lowest.frames(),
            "Lowest is exactly the floor at 128-frame blocks"
        );
        assert!(
            fill_floor(128, 48_000.0) <= Buffer::Lowest.frames(),
            "128-frame blocks keep Lowest's latency"
        );
        assert_eq!(fill_floor(512, 48_000.0), 471 + 64 + 64 + 768);
    }

    #[test]
    fn a_project_without_the_field_gets_the_default_and_saves_its_name() {
        let hub = Arc::new(Hub::new());
        let field = BufferField::new(Arc::clone(&hub));
        assert_eq!(field.get(), Buffer::DEFAULT);
        assert_eq!(field.map(|t: &String| t.clone()), Buffer::DEFAULT.name());
        field.set("lowest".into());
        assert_eq!(field.get(), Buffer::Lowest);
        field.set("junk".into());
        assert_eq!(
            field.get(),
            Buffer::DEFAULT,
            "an unknown name falls back to the default"
        );
    }

    /// A host that announces 8192-frame blocks but sends 128 keeps the chosen BUFFER; one that
    /// really sends 8192 lifts it.
    #[test]
    fn the_floor_follows_the_blocks_the_host_sends_not_its_maximum() {
        let mut plugin = VxtEmulator::default();
        plugin.sample_rate = 48_000.0;
        plugin.hub.set_buffer(Buffer::Low);
        plugin
            .hub
            .set_fill_floor(fill_floor(8192_usize.min(FIRST_BLOCK_GUESS), 48_000.0));
        plugin.note_block(128);
        assert_eq!(plugin.hub.fill_frames(), Buffer::Low.frames());
        plugin.note_block(8192);
        assert_eq!(plugin.hub.fill_frames(), fill_floor(8192, 48_000.0));
        plugin.note_block(128);
        assert_eq!(
            plugin.hub.fill_frames(),
            fill_floor(8192, 48_000.0),
            "the floor does not drop back"
        );
    }

    /// Issue #4: a restart (`initialize` again) after a big block keeps the floor that block set, so
    /// the next block of that size changes no latency and causes no further restart.
    #[test]
    fn a_restart_keeps_the_largest_block_seen() {
        let mut plugin = VxtEmulator::default();
        plugin.sample_rate = 44_100.0;
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), Buffer::DEFAULT.frames(), "a new instance starts from the guess");
        plugin.note_block(4096);
        let after_block = plugin.hub.fill_frames();
        assert_eq!(after_block, fill_floor(4096, 44_100.0));
        assert!(after_block > Buffer::DEFAULT.frames(), "the block raises the latency once");
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), after_block, "the restart reports the same fill");
        plugin.note_block(4096);
        assert_eq!(plugin.hub.fill_frames(), after_block);
    }

    /// A host that lowers its maximum block after a restart gets a floor for that maximum.
    #[test]
    fn a_lower_maximum_block_clamps_the_kept_floor() {
        let mut plugin = VxtEmulator::default();
        plugin.sample_rate = 44_100.0;
        plugin.hub.set_buffer(Buffer::Normal);
        plugin.start_floor(8192);
        plugin.note_block(8192);
        assert_eq!(plugin.hub.fill_frames(), fill_floor(8192, 44_100.0));
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), fill_floor(4096, 44_100.0));
        plugin.start_floor(256);
        assert_eq!(plugin.hub.fill_frames(), Buffer::Normal.frames());
        assert_eq!(plugin.largest_block, 256);
    }

    /// The pull a capture keeps queued: nothing before `initialize`; the first guess (the declared
    /// maximum if smaller) until the first block, as for the fill floor; then the largest block
    /// sent, at least `FIRST_BLOCK_GUESS` (tiny first blocks); the guess again after a new
    /// `initialize` until its first block.
    #[test]
    fn a_capture_covers_the_blocks_the_host_sends() {
        let mut plugin = VxtEmulator::default();
        assert_eq!(plugin.host_pull(), 0, "not initialized");
        plugin.sample_rate = 44_100.0;
        plugin.start_floor(8192);
        assert_eq!(plugin.host_pull(), floor_frames(FIRST_BLOCK_GUESS, 44_100.0), "before the first block: the guess");
        plugin.note_block(64);
        assert_eq!(plugin.host_pull(), floor_frames(FIRST_BLOCK_GUESS, 44_100.0), "tiny blocks: the guess");
        plugin.note_block(512);
        assert_eq!(plugin.host_pull(), floor_frames(512, 44_100.0));
        plugin.note_block(128);
        assert_eq!(plugin.host_pull(), floor_frames(512, 44_100.0), "the largest sent");
        plugin.note_block(2048);
        assert_eq!(plugin.host_pull(), floor_frames(2048, 44_100.0), "a larger block raises it");
        plugin.start_floor(256);
        assert_eq!(plugin.host_pull(), floor_frames(256, 44_100.0), "a new initialize: the guess, within its maximum");
        plugin.note_block(128);
        assert_eq!(plugin.host_pull(), floor_frames(FIRST_BLOCK_GUESS, 44_100.0), "blocks again: at least the guess");
    }

    /// `initialize` leaves a known pull of a running engine alone (a capture under way must not see
    /// its floor jump and give way as if the machine were slow); it says the pull only to an engine
    /// that has none yet.
    #[test]
    fn initialize_never_changes_a_running_engines_pull() {
        assert_eq!(pull_at_initialize(832, 448), None, "kept");
        assert_eq!(pull_at_initialize(832, 2048), None, "not raised");
        assert_eq!(pull_at_initialize(0, 832), Some(832), "none yet: said");
    }

    /// A new instance starts from `max_block.min(FIRST_BLOCK_GUESS)`, as before the fix.
    #[test]
    fn a_new_instance_starts_from_the_guess() {
        let mut plugin = VxtEmulator::default();
        plugin.sample_rate = 22_050.0;
        plugin.hub.set_buffer(Buffer::Lowest);
        plugin.start_floor(8192);
        assert_eq!(plugin.hub.fill_frames(), Buffer::Lowest.frames().max(floor_frames(FIRST_BLOCK_GUESS, 22_050.0)));
        let mut small = VxtEmulator::default();
        small.sample_rate = 22_050.0;
        small.hub.set_buffer(Buffer::Lowest);
        small.start_floor(128);
        assert_eq!(small.hub.fill_frames(), Buffer::Lowest.frames().max(floor_frames(128, 22_050.0)));
    }

    /// 128-frame blocks at 48 kHz keep Lowest's 1024 engine frames, before and after a block; a
    /// 512-frame block raises it to its own floor and a restart keeps that.
    #[test]
    fn small_blocks_keep_the_lowest_latency() {
        let mut plugin = VxtEmulator::default();
        plugin.sample_rate = 48_000.0;
        plugin.hub.set_buffer(Buffer::Lowest);
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), 1024, "no block yet: Lowest");
        plugin.note_block(128);
        assert_eq!(plugin.hub.fill_frames(), 1024, "128-frame blocks: Lowest");
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), 1024, "a restart after 128-frame blocks: Lowest");
        plugin.note_block(512);
        assert_eq!(plugin.hub.fill_frames(), fill_floor(512, 48_000.0));
        assert_eq!(plugin.hub.fill_frames(), 1367);
        plugin.start_floor(4096);
        assert_eq!(plugin.hub.fill_frames(), 1367, "a restart keeps the 512-frame floor");
    }

    #[test]
    fn latency_is_the_fill_at_the_host_rate() {
        assert_eq!(latency_samples(2048, 44_100.0, None), 2048);
        assert_eq!(latency_samples(2048, 48_000.0, None), 2229);
        // Through the converter, its delay and the stamps' lead over the host are heard too.
        let r = HostResampler::new(48_000.0, 512).expect("48 kHz");
        assert!(r.lead_frames() > 0);
        assert_eq!(latency_samples(2048, 48_000.0, Some(&r)) as usize, 2229 + r.delay_frames() + r.lead_frames());
    }
}
