//! XMOD: modulation between all synths that run on this computer.
//!
//! [`Patched`] tells the others what there is to connect. [`Cables`] carries the signals between them and the engine's
//! worker. [`Seat`] is the synth's place in the studio: it is saved with the project and has the page.
//!
//! Nothing here writes to a patch: see `vxt_engine::patchbay`.

mod ports;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use nice_plug::params::persist::PersistentField;
use nice_plug::prelude::{Transport, nice_log};
use egui::{Align, Layout, Rect, Ui, UiBuilder, vec2};
use vxt_engine::ENGINE_RATE;
use vxt_engine::patchbay::{Fast, Heard, Listen, Offsets, PatchSlot, Patchbay, max_frames};
use zerosize_ui::metrics::{BUTTON_H, SPACE_3, SPACE_10};
use zerosize_xmod::{Clock, DestInfo, Engine, Format, ModBlock, Modulate, Note, Panel, Ports, Share, SourceInfo, Studio, SynthInfo, Wait};
use zerosize_xmod_ui::Xmod;

pub use ports::{Dest, Source};

const INFO: SynthInfo = SynthInfo { name: "VXT", version: env!("CARGO_PKG_VERSION") };

/// One block of the synth, as the SDK sees it: what the engine plays, and what others do to it.
///
/// The OS cannot render when it is told to. So the SDK's `render` renders nothing: it takes from the last block and
/// leaves offsets for the next one.
#[derive(Default)]
pub struct Patched {
    heard: Heard,
    offsets: Offsets,
}

impl Modulate for Patched {
    type Source = Source;
    type Dest = Dest;

    fn source(source: Source) -> Share<SourceInfo> {
        ports::source(source)
    }

    fn dest(dest: Dest) -> Share<DestInfo> {
        ports::dest(dest)
    }

    fn inventory(&self) -> Vec<String> {
        ports::inventory()
    }

    fn render(&mut self, block: &mut ModBlock<'_, Self>, out: [&mut [f32]; 2]) {
        plug(block, &mut self.offsets);
        tap(block, &self.heard);
        for (out, heard) in out.into_iter().zip(&self.heard.out) {
            out.copy_from_slice(heard);
        }
    }
}

/// Puts the offsets of all routes where the engine takes them, and asks for what the others want to hear.
fn plug<M: Modulate<Source = Source, Dest = Dest>>(block: &ModBlock<'_, M>, to: &mut Offsets) {
    for dest in Dest::ALL {
        let Some(offsets) = block.audio(*dest, None) else { continue };
        let fast = match dest {
            Dest::Osc1Pitch => Fast::Pitch(0),
            Dest::Osc2Pitch => Fast::Pitch(1),
            Dest::Osc1TimePw => Fast::Width(0),
            Dest::Osc2TimePw => Fast::Width(1),
            Dest::Osc1FmtFat => Fast::Fat(0),
            Dest::Osc2FmtFat => Fast::Fat(1),
            Dest::Osc1Lvl => Fast::Level(0),
            Dest::Osc2Lvl => Fast::Level(1),
            Dest::Cosm1Cutoff => Fast::Cutoff(0),
            Dest::Cosm2Cutoff => Fast::Cutoff(1),
            Dest::Cosm1Resonance => Fast::Resonance(0),
            Dest::Cosm2Resonance => Fast::Resonance(1),
            Dest::TvaLvl => Fast::Amp,
            Dest::TvaPan => Fast::Pan,
            Dest::MfxSend => Fast::Mfx,
            Dest::ChoSend => Fast::Chorus,
            Dest::RevSend => Fast::Reverb,
            Dest::ExtIn => {
                to.ext_in().copy_from_slice(offsets);
                continue;
            }
            _ => {
                if let (Some(menu), Some(offset)) = (dest.menu(), offsets.last()) {
                    to.matrix(menu, *offset);
                }
                continue;
            }
        };
        // The SDK counts in semitones, the engine in octaves.
        let unit = if matches!(fast, Fast::Pitch(_)) { 1.0 / 12.0 } else { 1.0 };
        for (to, offset) in to.fast(fast).iter_mut().zip(offsets) {
            *to = offset * unit;
        }
    }
    let osc = [Source::Osc1, Source::Osc2].map(|osc| block.wanted(osc));
    let voices = Source::ALL.iter().any(|source| !matches!(source, Source::Osc1 | Source::Osc2) && block.wanted(*source));
    to.listen = Listen { osc, voices };
}

/// Gives the others what the synth plays. LFOs and envelopes are those of the newest voice.
fn tap<M: Modulate<Source = Source, Dest = Dest>>(block: &mut ModBlock<'_, M>, heard: &Heard) {
    for (source, samples) in [Source::Osc1, Source::Osc2].into_iter().zip(&heard.osc) {
        if block.wanted(source) {
            // The voices are already one signal, so there is no voice to name.
            block.tap(source, None, 0, samples);
        }
    }
    let Some(voice) = heard.voices.first() else { return };
    let lfos = [Source::Osc1Lfo, Source::Osc2Lfo, Source::Cosm1Lfo, Source::Cosm2Lfo, Source::TvaLfo];
    let envelopes = [
        Source::Osc1PitchEnv,
        Source::Osc1TimeEnv,
        Source::Osc1FormantEnv,
        Source::Osc1LevelEnv,
        Source::Osc2PitchEnv,
        Source::Osc2TimeEnv,
        Source::Osc2FormantEnv,
        Source::Osc2LevelEnv,
        Source::Cosm1Env1,
        Source::Cosm1Env2,
        Source::Cosm2Env1,
        Source::Cosm2Env2,
        Source::TvaEnv,
    ];
    for (source, value) in lfos.into_iter().zip(voice.lfos).chain(envelopes.into_iter().zip(voice.envelopes)) {
        block.hold(source, None, value);
    }
}

/// Where the song is at one moment of the engine's input, and the macros.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Moment {
    /// The engine frame, as `AudioPort::send_midi` counts them.
    frame: u64,
    /// Song position in host frames.
    song: f64,
    playing: bool,
    tempo: f64,
    macros: [f32; 4],
    /// The host bounces: then it waits for everybody.
    offline: bool,
}

impl Default for Moment {
    fn default() -> Self {
        Self { frame: 0, song: 0.0, playing: false, tempo: 120.0, macros: [0.0; 4], offline: false }
    }
}

impl Moment {
    /// `frame` is what the engine renders for the start of this buffer. It plays what the host sent `wait` host
    /// frames ago.
    #[allow(clippy::cast_precision_loss, reason = "a song is far below 2^52 frames")]
    #[must_use]
    pub fn new(frame: u64, transport: &Transport, wait: u32, macros: [f32; 4], offline: bool) -> Self {
        let song = transport.pos_samples().filter(|_| transport.playing);
        Self {
            frame,
            song: song.map_or(0.0, |song| song as f64 - f64::from(wait)),
            playing: song.is_some(),
            tempo: transport.tempo.unwrap_or(120.0),
            macros,
            offline,
        }
    }

    /// The clock at engine frame `frame`, which may be before the moment.
    #[allow(clippy::cast_precision_loss, reason = "frame counts are far below 2^52")]
    fn clock(&self, frame: u64, host_rate: f64) -> Clock {
        let passed = (frame as f64 - self.frame as f64) * host_rate / ENGINE_RATE;
        Clock { song: self.song + if self.playing { passed } else { 0.0 }, playing: self.playing, tempo: self.tempo }
    }
}

/// What the worker needs to take part. It comes from the thread that prepares the plugin.
enum Wiring {
    Join(Box<Engine<Patched>>),
    Format(Format),
}

/// Connects the engine's worker with the studio, once the synth has its place there. It lives in the engine's
/// [`PatchSlot`], so that it goes on with the next engine when the card or the package changes.
pub struct Cables {
    seat: Arc<Inner>,
    engine: Option<Box<Engine<Patched>>>,
    format: Option<Format>,
    moment: Moment,
    synth: Patched,
    notes: Vec<Note>,
    /// What others have played and the plugin does not know yet.
    untold: Vec<[u8; 3]>,
    out: [Vec<f32>; 2],
}

/// The value behind `mutex`, unless another thread has it now.
fn glance<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl Cables {
    fn new(seat: Arc<Inner>) -> Self {
        Self {
            seat,
            engine: None,
            format: None,
            moment: Moment::default(),
            synth: Patched::default(),
            notes: Vec::with_capacity(512),
            untold: Vec::with_capacity(TOLD),
            out: [Vec::new(), Vec::new()],
        }
    }

    /// Takes over what the plugin has set up since.
    fn follow(&mut self) {
        if let Some(mut wiring) = glance(&self.seat.wiring) {
            for wiring in wiring.drain(..) {
                match wiring {
                    Wiring::Join(engine) => self.engine = Some(engine),
                    Wiring::Format(format) => self.format = Some(format),
                }
                if let (Some(engine), Some(format)) = (&mut self.engine, self.format) {
                    engine.prepare(format);
                }
            }
        }
        if let Some(moment) = glance(&self.seat.moment) {
            self.moment = *moment;
        }
    }
}

/// Adds what a channel message says about keys.
fn note(notes: &mut Vec<Note>, frame: usize, [status, key, velocity]: [u8; 3]) {
    let (channel, key) = (status & 0x0F, key & 0x7F);
    let frame = u32::try_from(frame).unwrap_or(0);
    match (status & 0xF0, velocity) {
        (0x90, 1..) => notes.push(Note::On { frame, key, channel, velocity: f32::from(velocity) / 127.0 }),
        (0x80 | 0x90, _) => notes.push(Note::Off { frame, key, channel }),
        // All sound off and all notes off.
        (0xB0, _) if matches!(key, 120 | 123) => notes.extend((0..128).map(|key| Note::Off { frame, key, channel })),
        _ => {}
    }
}

/// Adds a note that another synth plays. Notes stay in order of time.
fn insert(notes: &mut Vec<Note>, note: Note) {
    let at = notes.partition_point(|other| other.frame() <= note.frame());
    notes.insert(at, note);
}

/// A note as the host would send it.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 1..=127")]
fn message(note: Note) -> [u8; 3] {
    match note {
        Note::On { key, channel, velocity, .. } => {
            [0x90 | channel & 0x0F, key & 0x7F, (velocity * 127.0).round().clamp(1.0, 127.0) as u8]
        }
        Note::Off { key, channel, .. } => [0x80 | channel & 0x0F, key & 0x7F, 0],
    }
}

impl Patchbay for Cables {
    fn exchange(&mut self, heard: &mut Heard, offsets: &mut Offsets) {
        self.follow();
        let (Some(engine), Some(format)) = (&mut self.engine, self.format) else { return };
        self.notes.clear();
        for (frame, message) in &heard.midi {
            note(&mut self.notes, *frame, *message);
        }
        let clock = self.moment.clock(heard.frame, format.host_rate);
        engine.set_offline(self.moment.offline);
        engine.notes(clock, heard.frames, |note| {
            let bytes = message(note);
            offsets.play(note.frame() as usize, bytes);
            insert(&mut self.notes, note);
            if self.untold.len() < TOLD {
                self.untold.push(bytes);
            }
        });
        if !self.untold.is_empty()
            && let Some(mut played) = glance(&self.seat.played)
        {
            let room = TOLD - played.len();
            let told = room.min(self.untold.len());
            played.extend(self.untold.drain(..told));
        }
        for out in &mut self.out {
            out.resize(heard.frames, 0.0);
        }
        let [left, right] = &mut self.out;
        // The synth has both for the time of this call.
        std::mem::swap(&mut self.synth.heard, heard);
        std::mem::swap(&mut self.synth.offsets, offsets);
        engine.render(&mut self.synth, clock, &self.notes, self.moment.macros, [left, right]);
        std::mem::swap(&mut self.synth.heard, heard);
        std::mem::swap(&mut self.synth.offsets, offsets);
    }
}

/// The synth's place in the studio. It has none until the host prepares the plugin, so that a host that only looks for
/// plugins starts nothing.
#[derive(Clone, Default)]
pub struct Seat(Arc<Inner>);

struct Inner {
    /// For the worker.
    wiring: Mutex<Vec<Wiring>>,
    /// The notes that others have played, from the worker to the audio thread. Both only glance at it.
    played: Mutex<Vec<[u8; 3]>>,
    /// The newest one, from the audio thread to the worker. Both only glance at it.
    moment: Mutex<Moment>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The page, with the panel behind it.
    joined: Option<(Panel, Xmod)>,
    /// What the project says, until the synth takes its place.
    loaded: Option<String>,
}

/// Room for the notes that the plugin has not heard of yet.
const TOLD: usize = 1024;

impl Default for Inner {
    fn default() -> Self {
        Self {
            wiring: Mutex::default(),
            played: Mutex::new(Vec::with_capacity(TOLD)),
            moment: Mutex::default(),
            state: Mutex::default(),
        }
    }
}

impl Seat {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wire(&self, wiring: impl IntoIterator<Item = Wiring>) {
        self.0.wiring.lock().unwrap_or_else(PoisonError::into_inner).extend(wiring);
    }

    /// The cables for the engines of this synth.
    #[must_use]
    pub fn slot(&self) -> PatchSlot {
        PatchSlot::new(Cables::new(Arc::clone(&self.0)))
    }

    /// The format of a plugin that gets at most `host_buffer` frames at `host_rate`.
    #[must_use]
    pub fn format(host_rate: f64, host_buffer: usize) -> Format {
        let engine_buffer = max_frames(vxt_engine::Options::default().chunk_cycles);
        Format { host_rate, engine_rate: ENGINE_RATE, host_buffer: host_buffer.max(1), engine_buffer }
    }

    /// Takes the synth's place in the studio, or goes back to the one that a project remembers. Both may come after the
    /// host has started the plugin, or never.
    ///
    /// Returns how long the plugin has to delay its input, so that its routes arrive on time.
    pub fn prepare(&self, studio: impl FnOnce() -> Studio, format: Format) -> Wait {
        let mut state = self.state();
        let loaded = state.loaded.take();
        let stays =
            state.joined.as_ref().is_some_and(|(panel, _)| loaded.as_ref().is_none_or(|saved| panel.restore(saved)));
        if !stays {
            // The old one leaves first: its id may be the one that the project remembers.
            state.joined = None;
            let (engine, panel) = studio().join::<Patched>(&INFO, loaded.as_deref());
            if let Some(problem) = panel.problem() {
                nice_log!("XMOD: {problem}");
            }
            panel.accept_notes();
            state.joined = Some((panel.clone(), Xmod::new(panel)));
            self.wire([Wiring::Join(Box::new(engine))]);
        }
        self.wire([Wiring::Format(format)]);
        let panel = state.joined.as_ref().map(|(panel, _)| panel);
        panel.map(|panel| panel.wait(&format)).unwrap_or_default()
    }

    /// Lock the block's position and the notes once before the audio thread does (see `Vxt::warm_locks`).
    pub(crate) fn warm(&self) {
        drop(self.0.moment.lock());
        drop(self.0.played.lock());
    }

    /// Passes on the notes that others have played on the synth since the last call (audio thread).
    pub fn played(&self, mut f: impl FnMut([u8; 3])) {
        if let Some(mut played) = glance(&self.0.played) {
            played.drain(..).for_each(&mut f);
        }
    }

    /// Tells the worker where the song is (audio thread).
    pub fn send(&self, moment: Moment) {
        // The next buffer brings another one.
        if let Some(mut to) = glance(&self.0.moment) {
            *to = moment;
        }
    }

    /// The panel, once the synth has its place.
    #[must_use]
    pub fn panel(&self) -> Option<Panel> {
        self.state().joined.as_ref().map(|(panel, _)| panel.clone())
    }

    /// Draws the page in `rect`: its readouts and buttons in a line, the page below.
    pub fn show(&self, ui: &mut Ui, rect: Rect) {
        let row = Rect::from_min_size(rect.min, vec2(rect.width(), BUTTON_H));
        let mut state = self.state();
        let Some((_, page)) = &mut state.joined else {
            zerosize_ui::body(&mut ui.new_child(UiBuilder::new().max_rect(rect)), "XMOD starts when the host starts the synth.");
            return;
        };
        let mut left = ui.new_child(UiBuilder::new().max_rect(row).layout(Layout::left_to_right(Align::Center)));
        left.spacing_mut().item_spacing.x = SPACE_10;
        page.readouts(&mut left);
        let mut right = ui.new_child(UiBuilder::new().max_rect(row).layout(Layout::right_to_left(Align::Center)));
        right.spacing_mut().item_spacing.x = SPACE_3;
        page.tools(&mut right);
        page.show(ui, Rect::from_min_max(row.left_bottom() + vec2(0.0, SPACE_10), rect.max));
    }
}

/// The host saves the synth's id, name and routes with the project.
impl PersistentField<'_, String> for Seat {
    fn set(&self, saved: String) {
        self.state().loaded = Some(saved);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        let state = self.state();
        // A state that the synth has not taken over yet is newer than what the synth has.
        let joined = || state.joined.as_ref().map(|(panel, _)| panel.save());
        f(&state.loaded.clone().or_else(joined).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests;
