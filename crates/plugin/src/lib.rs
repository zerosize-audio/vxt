//! VXT Emulator: an instrument that runs the user's own V-Synth XT OS package in the emulator
//! engine (`vxt-engine`) and plays its sound through the host.
//!
//! No Roland firmware, data or artwork is part of this crate. The package is read from a path the
//! user supplies (see [`config`]), and boot snapshots are cached only in the user's application
//! support folder. The plugin makes no network requests.
//!
//! The audio callback never blocks or allocates: it queues MIDI for the engine, pulls frames from
//! the engine's ring and converts them to the host rate. Boot, snapshot load and resampler
//! construction happen in `initialize` or on the editor's thread.

mod analyzer;
mod buffer;
mod clock;
mod compile_backlog;
mod config;
pub mod editor;
mod controller;
mod gain;
mod helpers;
mod hub;
mod input;
mod kind;
mod late;
mod midi;
mod mute;
pub mod panels;
pub mod native_ui;
/// The audio-callback timing log (`perf.log`): profiling builds only.
#[cfg(feature = "profiling")]
mod perf;
mod preset;
mod record_feed;
mod settings;
mod skin;
mod state;
/// CPU use of the process and its threads, for the perf log. Public only for the `cpu_soak` example.
/// Profiling builds only.
#[cfg(feature = "profiling")]
pub mod threads;
mod work_copy;
pub mod xmod;
mod card_work;
#[cfg(test)]
mod clap_bus_tests;
#[cfg(test)]
mod clap_gui_tests;
pub mod window_scale;
mod editor_state;
mod host_keys;
mod host_window;
#[cfg(windows)]
mod no_opengl;
#[cfg(all(test, windows))]
mod windows_window_tests;

use std::marker::PhantomData;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use nice_plug::prelude::*;
use crate::editor_state::EditorState;
use vxt_engine::controllers::Controller;
use vxt_engine::{AudioPort, CardMode, HostResampler, InputResampler, ENGINE_RATE};

use crate::hub::Hub;
use crate::kind::{Effect, Instrument, Kind};
use crate::mute::OutputMute;

/// The editor's design size in logical points: the screen, which is the whole window, at 100 %.
/// The window is a multiple of it chosen with the resize grip, and opens at
/// [`window_scale::default_scale`] (see [`default_editor_size`]).
pub const EDITOR_SIZE: (u32, u32) = (1280, 960);

/// The editor's design size in logical points (see [`EDITOR_SIZE`]).
#[must_use]
pub const fn editor_size() -> (u32, u32) {
    EDITOR_SIZE
}

/// The window size the editor opens at before the grip has chosen one: its design size at the
/// default scale.
#[must_use]
pub fn default_editor_size() -> (u32, u32) {
    window_scale::scaled_size(editor_size(), window_scale::default_scale())
}

/// Keep the editor's saved size when it is the design's shape at a scale in range, and set it to
/// the design at `fallback_scale` otherwise: a size of another shape (an older build's) must not
/// reach the host or the window. Never blocks, and runs off the audio thread.
pub fn pin_editor_size(state: &Arc<EditorState>, fallback_scale: f32) {
    let design = editor_size();
    let scale = window_scale::scale_of(state.size(), design).unwrap_or(fallback_scale);
    let (width, height) = window_scale::scaled_size(design, scale);
    if state.size() == (width, height) {
        return;
    }
    state.set_size((width, height));
}

/// [`pin_editor_size`] for `params`, with the global scale this instance started from (see
/// `settings`) when the saved size is not the design's.
pub fn pin_persisted_editor_size(params: &VxtParams) {
    pin_editor_size(&params.editor_state, params.settings.start().scale);
}

/// Whether clock ticks keep going at the host tempo while the transport is stopped. With the XT on
/// MIDI clock its arpeggio does not run without ticks (measured on the firmware), so a player using
/// it live with the transport stopped needs them; they also keep tempo-synced effects on the host
/// tempo.
const FREE_RUN_CLOCK: bool = true;

/// Longest an offline render waits for a load to end before it goes on without waiting (see
/// `Vxt::wait_for_load`).
const LOAD_WAIT: std::time::Duration = std::time::Duration::from_mins(5);

/// Engine frames an offline render lets pass after a load it waited for (1.5 s of the synth's time): the
/// OS is still busy for a moment then, and would play the song's first patch change and note late.
const LOAD_SETTLE: usize = 66_150;

/// Longest an offline render waits for `LOAD_SETTLE` to pass, so a synth that has stopped cannot hang the host.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The plugin, as the instrument ([`VxtEmulator`]) or the audio effect ([`VxtEmulatorFx`]), which
/// differ only in what `K` says (see [`kind`]). The engine runs in a [`Hub`] shared with the
/// editor; it is started in `initialize` and stopped when the plugin is dropped.
#[allow(clippy::struct_excessive_bools, reason = "independent flags, each set on its own path; a state enum would not read better")]
pub struct Vxt<K: Kind> {
    kind: PhantomData<K>,
    params: Arc<VxtParams>,
    hub: Arc<Hub>,
    /// The live engine port. Owned by the audio thread; replaced through the hub's handoff.
    audio: Option<AudioPort>,
    /// Set once an offline render has waited for a load as long as `LOAD_WAIT`, so later blocks do
    /// not wait for it again. Cleared as soon as nothing loads.
    load_wait_over: bool,
    /// Carries the host's MIDI to `audio` in order, without losing any of it.
    relay: midi::Relay,
    /// The last controller values sent to the engine, so each is sent only when it changes.
    controller_sender: controller::Sender,
    /// MIDI clock from the host transport, while DAW SYNC is on.
    clock: clock::ClockGen,
    clock_block: clock::Block,
    /// Whether DAW SYNC is on, as of the last block that could read the setting.
    daw_sync: bool,
    resampler: Option<HostResampler>,
    in_resampler: Option<InputResampler>,
    scratch: Vec<[f32; 2]>,
    in_scratch: Vec<[f32; 2]>,
    /// Whether the host's layout has a main input; without one the buffer holds no input to read.
    has_main_input: bool,
    /// The engine output's running DC level, for the refresher's sound check (see `state`).
    output_level: state::OutputLevel,
    sample_rate: f64,
    /// The fill (engine frames) last reported to the host as latency.
    reported_fill: usize,
    /// The wait last reported to the host, as part of the latency.
    reported_wait: u32,
    /// What waits while an XMOD route moves the synth.
    late: late::Late,
    /// The largest block the host has sent to this instance (clamped to the current maximum block);
    /// the BUFFER floor follows it. Kept across `initialize` (see `start_floor`).
    largest_block: usize,
    /// The largest block the host said at `initialize` it may send.
    max_block: usize,
    /// A block has come since `initialize` (see `host_pull`).
    block_since_init: bool,
    /// Mutes the output with click-free ramps while the editor writes a random patch or anything
    /// loads (see `mute` and `Hub::mute_wanted`).
    mute: OutputMute,
    /// Audio-callback timing, logged to `perf.log` (see `perf`). Profiling builds only.
    #[cfg(feature = "profiling")]
    perf: Arc<perf::Perf>,
}


/// Persisted state: the package path (set from the editor or a state file) and the editor size.
/// The package is looked up in this order: the persisted path, the `VXT_PACKAGE` variable, then
/// the config file.
#[derive(Params)]
pub struct VxtParams {
    /// The level before the engine's input (EXT IN, the VC-2's vocoder input).
    #[id = "input"]
    pub input_gain: FloatParam,
    /// The level of the plugin's output.
    #[id = "output"]
    pub output_gain: FloatParam,
    /// The C1 and C2 performance knobs, sent to the engine as CCs (see `controller`).
    #[id = "c1"]
    pub c1: IntParam,
    #[id = "c2"]
    pub c2: IntParam,
    /// The Time Trip pad's X and Y, and the D Beam controller.
    #[id = "pad_x"]
    pub pad_x: IntParam,
    #[id = "pad_y"]
    pub pad_y: IntParam,
    #[id = "beam"]
    pub beam: IntParam,
    #[persist = "package-path"]
    pub package_path: Mutex<String>,
    /// Latency: `normal` (default), `low` or `lowest`. See `buffer`.
    #[persist = "buffer"]
    pub buffer: buffer::BufferField,
    /// Follow the host's tempo and transport with MIDI clock: `on` (default, also when empty) or `off`.
    #[persist = "daw-sync"]
    pub daw_sync: Mutex<String>,
    /// The instance's 3D background switch, from the global settings at start, not saved in projects.
    pub bg3d: AtomicBool,
    /// The 3D background's opacity, kept as the switch is.
    pub bg3d_opacity: AtomicF32,
    /// Active V-Card OS: `vsynth` (default, V-Synth 2.0), `vc1` (D-50), or `vc2` (Vocal Designer).
    #[persist = "card"]
    pub card: state::CardField,
    /// The PC card image file in the card slot (empty for none). See [`state::PcCardField`].
    #[persist = "card-file"]
    pub pc_card: state::PcCardField,
    /// The editor's size. Saved under a new key: the old `editor-state` key holds sizes from earlier
    /// builds (760 x 700, 760 x 600) and is no longer read. The size is pinned to the editor's
    /// design shape whatever is loaded (see [`pin_editor_size`] and [`editor_size`]).
    #[persist = "editor-state-v2"]
    pub editor_state: Arc<EditorState>,
    /// The emulator's state as a delta against the cached boot snapshot (base64). See `state`.
    #[persist = "machine-state"]
    pub machine_state: state::MachineState,
    /// The selected patch, its edit buffer and the changed user slots, read after each change even
    /// while the synth plays (base64; empty for none). See `preset`.
    #[persist = "preset"]
    pub preset: preset::PresetField,
    /// The user's patches and imported sample files, independent of the emulator version (base64;
    /// empty for none). See `work_copy`.
    #[persist = "work-copy"]
    pub work_copy: work_copy::WorkCopyField,
    /// One saved record per V-Card (VC-1, VC-2), as `name=base64` lines. See `card_work`.
    #[persist = "card-work"]
    pub card_work: card_work::CardWorkField,
    /// The synth's id, name and routes in XMOD.
    #[persist = "xmod"]
    pub xmod: xmod::Seat,
    /// The global settings this instance started from, and where the user's changes to them go.
    /// Not part of the plugin state.
    pub settings: settings::Global,
}

/// Cap logging at warnings for the whole process. The JIT's code generator (Cranelift) logs
/// every compiled function at info level, millions of lines per minute, which a host captures
/// and which stalls the engine thread.
///
/// A release build logs nothing at all, and no environment variable turns it on: the level is off,
/// and nice-plug's logger is not set up (see `Plugin::setup_logger`).
fn quiet_logging() {
    if !cfg!(any(debug_assertions, feature = "profiling")) {
        log::set_max_level(log::LevelFilter::Off);
    } else if std::env::var_os("VXT_LOG_INFO").is_none() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

/// A new instance starts from the global settings (see `settings`); a project the host restores
/// then overrides them with its own.
impl<K: Kind> Default for Vxt<K> {
    fn default() -> Self {
        Self::with_settings(settings::Global::load(settings::global_dir()))
    }
}

impl<K: Kind> Vxt<K> {
    /// A new instance whose persisted settings start from `global`'s.
    #[allow(clippy::cast_possible_truncation, reason = "the engine rate, 44.1 kHz, is exact in f32")]
    fn with_settings(global: settings::Global) -> Self {
        quiet_logging();
        let start = *global.start();
        let hub = Arc::new(Hub::new());
        hub.prefer_card(K::START_CARD);
        let plugin = Self {
            params: Arc::new(VxtParams {
                input_gain: gain::input_param(),
                output_gain: gain::output_param(),
                c1: controller::int_param(Controller::C1),
                c2: controller::int_param(Controller::C2),
                pad_x: controller::int_param(Controller::PadX),
                pad_y: controller::int_param(Controller::PadY),
                beam: controller::int_param(Controller::Beam),
                package_path: Mutex::new(String::new()),
                buffer: {
                    let field = buffer::BufferField::new(Arc::clone(&hub));
                    field.choose(start.buffer);
                    field
                },
                daw_sync: Mutex::new((if start.daw_sync { "on" } else { "off" }).to_owned()),
                bg3d: AtomicBool::new(start.bg3d),
                bg3d_opacity: AtomicF32::new(start.bg3d_opacity),
                card: state::CardField::new(Arc::clone(&hub)),
                pc_card: state::PcCardField::new(Arc::clone(&hub)),
                editor_state: {
                    let (width, height) = window_scale::scaled_size(editor_size(), start.scale);
                    EditorState::from_size(width, height)
                },
                machine_state: state::MachineState::new(Arc::clone(&hub)),
                preset: preset::PresetField::new(Arc::clone(&hub)),
                work_copy: work_copy::WorkCopyField::new(Arc::clone(&hub)),
                card_work: card_work::CardWorkField::new(Arc::clone(&hub)),
                xmod: hub.xmod.clone(),
                settings: global,
            }),
            kind: PhantomData,
            hub,
            audio: None,
            load_wait_over: false,
            relay: midi::Relay::new(),
            controller_sender: controller::Sender::default(),
            clock: clock::ClockGen::new(FREE_RUN_CLOCK),
            clock_block: clock::Block::default(),
            daw_sync: start.daw_sync,
            #[cfg(feature = "profiling")]
            perf: Arc::new(perf::Perf::default()),
            resampler: None,
            in_resampler: None,
            scratch: Vec::new(),
            in_scratch: Vec::new(),
            // As before `initialize`: the host's first layout has a main input.
            has_main_input: true,
            // At the host's rate from `initialize` on.
            output_level: state::OutputLevel::new(48_000.0),
            sample_rate: ENGINE_RATE,
            reported_fill: 0,
            reported_wait: 0,
            late: late::Late::default(),
            largest_block: 0,
            max_block: 0,
            block_since_init: false,
            mute: OutputMute::new(ENGINE_RATE as f32),
        };
        // Written to the field's text directly: `set` would also reset the hub's load turn. A saved
        // project's `card` replaces it, and a project saved from the effect then stores its card.
        if K::START_CARD != CardMode::VSynth {
            if let Ok(mut text) = plugin.params.card.lock() {
                K::START_CARD.name().clone_into(&mut text);
            }
        }
        plugin
    }

    /// A new engine port is switched in here, between blocks. This never waits: if the hub is
    /// busy the old port stays, and the MIDI after it still reaches it. A new port releases the
    /// notes that were held on the old one (see `Relay::new_port`), and the new engine holds none.
    fn take_new_port(&mut self) {
        if self.hub.exchange_audio(&mut self.audio) {
            self.relay.new_port();
            self.hub.saved.note_stopped();
            if let Some(r) = self.resampler.as_mut() {
                r.new_port();
            }
        }
    }

    /// Waits for a load to end before an offline render goes on. A load (the engine starting, a
    /// project loading) leaves the audio silent for a while, so an export started during it would
    /// print that silence. Each pass takes a new port and drops what it queues: the audio before the
    /// load still plays out, so the ring has to keep draining. Then the synth settles for
    /// `LOAD_SETTLE`. Gives up after `limit`, and then does not wait again until nothing loads.
    fn wait_for_load_within(&mut self, limit: std::time::Duration) {
        if !self.hub.loading() {
            self.load_wait_over = false;
            return;
        }
        if self.load_wait_over {
            return;
        }
        let hub = Arc::clone(&self.hub);
        let ended = wait_while(|| hub.loading(), limit, || {
            self.drop_queued();
        });
        self.load_wait_over = !ended;
        if ended {
            self.settle_within(SETTLE_WAIT);
        }
    }

    /// Lets `LOAD_SETTLE` of the synth's audio pass unheard, for `limit` at most.
    fn settle_within(&mut self, limit: std::time::Duration) {
        let passed = std::cell::Cell::new(0);
        wait_while(|| passed.get() < LOAD_SETTLE, limit, || {
            // Without a port the load has failed: there is no synth to settle.
            passed.set(self.drop_queued().map_or(LOAD_SETTLE, |frames| passed.get() + frames));
        });
    }

    /// Takes a new port and drops the audio queued in it. `None` without a port.
    fn drop_queued(&mut self) -> Option<usize> {
        self.take_new_port();
        self.audio.as_mut().map(AudioPort::discard_queued)
    }

    /// [`Vxt::wait_for_load_within`] with the `LOAD_WAIT` limit.
    fn wait_for_load(&mut self) {
        self.wait_for_load_within(LOAD_WAIT);
    }

    /// Work out this block's clock bytes from the host transport, and tell the engine whether the
    /// XT should take its tempo from them. With DAW SYNC off, or a host that reports no tempo, the
    /// XT keeps its own clock and a running receiver is stopped. Also tells the refresher that a
    /// block of `samples` came at `at` (the processed audio its playing windows count) and whether
    /// the host plays: a playing transport holds no capture back, but a capture then does not raise
    /// the engine's pre-buffer (see `SavedState::boost_hold`), and the work copy's read-back waits
    /// for it.
    #[allow(clippy::cast_possible_truncation, reason = "a block is far below 2^32 frames")]
    fn prepare_clock(&mut self, transport: &Transport, samples: usize, at: std::time::Instant) {
        self.hub.saved.note_block(transport.playing, samples, self.sample_rate, at);
        if let Ok(setting) = self.params.daw_sync.try_lock() {
            self.daw_sync = setting.as_str() != "off";
        }
        let tempo = if self.daw_sync { transport.tempo } else { None };
        let transport = clock::Transport { tempo, playing: transport.playing, pos_beats: transport.pos_beats() };
        self.clock_block.clear();
        self.clock.block(transport, samples as u32, self.sample_rate, &mut self.clock_block);
        if let Some(a) = self.audio.as_ref() {
            a.set_external_clock(tempo.is_some());
        }
    }

    /// Lock once, off the audio thread, each mutex that the audio thread tries: on macOS a mutex
    /// allocates on its first use, which must not happen in a block.
    fn warm_locks(&mut self) {
        if let Ok(setting) = self.params.daw_sync.lock() {
            self.daw_sync = setting.as_str() != "off";
        }
        self.hub.warm_handoff();
        self.params.xmod.warm();
    }

    /// Take the clock messages from index `from` on that are due at or before block frame `until`.
    /// Returns the index of the first one left.
    fn relay_clock(&mut self, from: usize, until: u32) -> usize {
        let due = self.clock_block.as_slice();
        let mut i = from;
        while let Some(m) = due.get(i).filter(|m| m.offset <= until) {
            self.late.push(m.offset, m.bytes, usize::from(m.len), &mut self.relay);
            i += 1;
        }
        i
    }

    /// The V-Card to start on: the `card` field's when it names one, else the kind's. An empty field
    /// is checked first because `CardMode::from_name` reads empty text as the V-Synth.
    fn start_card(&self) -> CardMode {
        self.params
            .card
            .lock()
            .ok()
            .filter(|name| !name.trim().is_empty())
            .and_then(|name| CardMode::from_name(&name))
            .unwrap_or(K::START_CARD)
    }

    /// The package path from the persisted state, or the environment or config file.
    fn start_engine(&self) {
        let card = self.start_card();
        let persisted = self.params.package_path.lock().map(|p| p.clone()).unwrap_or_default();
        match config::resolve_package(&persisted) {
            Some(package) => self.hub.ensure_package_and_card(&package, card),
            None => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nice_log!("VXT Emulator: no package configured (set {} or config.txt)", config::PACKAGE_ENV);
                }
            }
        }
    }
}

/// Joins every thread the instance started (see `helpers` and `Hub::stop`) before it returns: the
/// host may unload the library right after, and a thread left running would then crash it.
impl<K: Kind> Drop for Vxt<K> {
    fn drop(&mut self) {
        self.hub.stop();
    }
}

impl<K: Kind> Vxt<K> {
    /// One `process()` call for perf.log: its phases are `[exchange, midi]` (from `t0`), the rest of
    /// it is the render. Profiling builds only.
    #[cfg(feature = "profiling")]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "block budget in ns")]
    fn record_call(&self, t0: std::time::Instant, samples: usize, [t_exchange, t_midi]: [std::time::Duration; 2], events: u64) {
        let total = t0.elapsed();
        let budget_ns = (f64::from(u32::try_from(samples).unwrap_or(u32::MAX)) / self.sample_rate * 1e9) as u64;
        self.perf.record(&perf::Sample {
            start_ns: perf::ns_of(t0),
            block: samples as u64,
            budget_ns,
            total_ns: total.as_nanos() as u64,
            exchange_ns: t_exchange.as_nanos() as u64,
            midi_ns: t_midi.saturating_sub(t_exchange).as_nanos() as u64,
            render_ns: total.saturating_sub(t_midi).as_nanos() as u64,
            events,
        });
    }
}

impl<K: Kind> Plugin for Vxt<K> {
    const NAME: &'static str = K::NAME;
    const VENDOR: &'static str = "Zerosize Audio";
    const URL: &'static str = "";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = K::AUDIO_IO_LAYOUTS;

    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;

    type SysExMessage = ();
    type BackgroundTask = ();
    type Editor = host_window::HostWindow;

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    /// Release builds log nothing. The others log warnings, as [`quiet_logging`] has it.
    fn setup_logger() -> Option<bool> {
        (!cfg!(any(debug_assertions, feature = "profiling"))).then_some(false)
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Self::Editor> {
        Some(host_window::HostWindow::new(Arc::clone(&self.hub), Arc::clone(&self.params)))
    }

    /// The host moved the transport without playing it (or restarted processing): the next playing
    /// block starts the clock afresh instead of reading its position as a jump.
    fn reset(&mut self) {
        self.clock.reset();
        self.hub.saved.note_stopped();
    }

    /// The host has stopped processing: take the state now, off the audio thread, so the save that
    /// follows finds the newest one. The engine is kept only for the grace period (see `Hub::park`).
    fn deactivate(&mut self) {
        // Parked first: a parked plugin plays nothing, so the capture may run whatever the last
        // block played (see `Hub::save_soon`).
        self.hub.saved.note_stopped();
        self.hub.park();
        self.hub.save_soon();
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "frame counts and latencies are a few thousand frames"
    )]
    fn activate(
        &mut self,
        audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        context: &mut impl ActivateContext<Self>,
    ) -> bool {
        self.has_main_input = audio_io_layout.main_input_channels.is_some();
        self.sample_rate = f64::from(buffer_config.sample_rate);
        self.mute.set_sample_rate(buffer_config.sample_rate);
        self.hub.analyzer.set_rate(buffer_config.sample_rate);
        let max_block = buffer_config.max_buffer_size as usize;
        self.scratch = vec![[0.0; 2]; max_block];
        self.in_scratch = vec![[0.0; 2]; max_block];
        self.output_level = state::OutputLevel::new(buffer_config.sample_rate);
        self.resampler = if (self.sample_rate - ENGINE_RATE).abs() < 0.5 {
            None
        } else {
            match HostResampler::new(self.sample_rate, max_block) {
                Ok(r) => Some(r),
                Err(e) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        nice_error!("VXT Emulator: cannot build the sample-rate converter: {e}");
                    }
                    return false;
                }
            }
        };
        self.in_resampler = if (self.sample_rate - ENGINE_RATE).abs() < 0.5 {
            None
        } else {
            match InputResampler::new(self.sample_rate, max_block) {
                Ok(r) => Some(r),
                Err(e) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        nice_error!("VXT Emulator: cannot build the input sample-rate converter: {e}");
                    }
                    return false;
                }
            }
        };
        self.start_floor(max_block);
        // The pull until the first block (see `host_pull`), for engines started from now on; a
        // running engine keeps the one it has (see `buffer::pull_at_initialize`).
        let pull = self.host_pull();
        self.hub.set_host_pull(pull);
        if let Some(port) = self.audio.as_ref()
            && let Some(pull) = buffer::pull_at_initialize(port.host_pull(), pull)
        {
            port.set_host_pull(pull);
        }
        let format = xmod::Seat::format(self.sample_rate, max_block);
        self.late.wait = self.params.xmod.prepare(zerosize_xmod_link::studio, format);
        self.late.follow();
        self.warm_locks();
        self.start_engine();
        self.hub.start_refresher();
        #[cfg(feature = "profiling")]
        self.perf.start_logger(&self.hub.helpers);
        // Latency: the frames the engine keeps queued ahead of the audio side, plus the converter.
        self.report_latency(self.hub.fill_frames(), |samples| context.set_latency_samples(samples));
        true
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a host event time is a non-negative sample offset"
    )]
    #[allow(clippy::too_many_lines, reason = "the host's block callback runs its steps in one order; splitting it would hide that order")]
    fn process(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        // An offline render waits for a load to end first, and then for each frame it needs.
        let offline = context.process_mode() == ProcessMode::Offline;
        if offline {
            self.wait_for_load();
        }
        let t0 = std::time::Instant::now();
        self.take_new_port();
        if let Some(audio) = self.audio.as_mut() {
            audio.set_offline(offline);
        }

        self.late.follow();
        self.apply_buffer(buffer.samples(), context);
        #[cfg(feature = "profiling")]
        let t_exchange = t0.elapsed();
        // PANIC from the editor releases every note before this block's events are queued.
        if self.hub.take_all_notes_off() {
            self.late.release_all(&mut self.relay);
            self.relay.all_notes_off();
            self.hub.saved.clear_held();
        }

        // MIDI: every event is queued in order, stamped with its offset in engine frames from the
        // start of this block. Nothing is dropped here: the relay keeps what the engine refuses.
        let to_engine = ENGINE_RATE / self.sample_rate;
        self.prepare_clock(context.transport(), buffer.samples(), t0);
        // The host position and tempo at the start of the block, for the record feed's beats.
        let (playing, pos_beats, tempo) = {
            let transport = context.transport();
            (transport.playing, transport.pos_beats(), transport.tempo)
        };
        self.hub.record.block(playing, pos_beats);
        // The pre-buffer stays back while the transport plays or external input is in use (see
        // `SavedState::boost_hold`): the engine then raises none for a capture, even one already waiting.
        let held = self.hub.saved.boost_hold().is_some();
        if let Some(a) = self.audio.as_ref() {
            a.set_boost_held(held);
        }
        let mut clock_sent = 0;
        #[cfg(feature = "profiling")]
        let mut events = 0u64;
        while let Some(event) = context.next_event() {
            #[cfg(feature = "profiling")]
            {
                events += 1;
            }
            // Clock bytes due at or before this event go first, so the two stay in time order. They
            // are not state changes: nothing is logged for them.
            clock_sent = self.relay_clock(clock_sent, event.timing());
            if let Some((bytes, len)) = midi::encode(&event) {
                self.late.push(event.timing(), bytes, len, &mut self.relay);
                if self.hub.record.armed() {
                    let beat = crate::record_feed::event_beat(pos_beats, tempo, event.timing(), self.sample_rate);
                    self.hub.record.push(beat, bytes);
                }
                // A program change, a bank select, a controller or `SysEx` is logged as a change to
                // capture; notes only say the synth plays. Atomics only; captures run elsewhere.
                self.hub.saved.note_midi(&bytes[..len]);
            } else if let Some((channel, note)) = midi::choke(&event) {
                // A choke ends the note as a note-off does, for the held-note count.
                self.hub.saved.note_choke(channel, note);
            }
        }
        self.relay_clock(clock_sent, u32::MAX);
        // The controller values follow the host's automation, as CCs after this block's MIDI. Only the
        // V-Synth OS has them assigned (`controllers_assigned`), so a card OS gets none, and a V-Synth OS
        // that starts again gets all five values once its assignments are back.
        let assigned = self.audio.as_ref().is_some_and(AudioPort::controllers_assigned);
        let values = Controller::ALL.map(|c| u8::try_from(controller::param(&self.params, c).value()).unwrap_or(0));
        for bytes in self.controller_sender.follow(assigned, values) {
            self.late.push(0, bytes, 3, &mut self.relay);
        }
        self.late.release(buffer.samples(), to_engine, &mut self.relay);
        if let Some(a) = self.audio.as_mut() {
            // A note while a state capture's pre-buffer is queued, or a held pre-buffer (see above): the
            // engine drops the pre-buffer now, so the note is stamped at the normal fill and heard on time.
            if wants_skip(self.relay.has_note_on(), held) {
                a.skip_boost(held);
            }
            // Taken before the flush and the render of this block; it advances the resampler's
            // stamp state, so it runs once per block. Skipped frames were never heard, so they are
            // left out: passing `consumed()` would add each skip to the lead for good.
            let lead = self.resampler.as_mut().map_or(0, |r| r.stamp_lead(a.consumed() - a.skipped()));
            self.relay.flush(a, lead);
            // XMOD lines the synths up by the song: this block's position belongs to the frame of its first event.
            let frame = a.consumed() + a.target_fill() as u64 + lead;
            let macros = [Controller::C1, Controller::C2, Controller::PadX, Controller::PadY];
            let macros = macros.map(|c| controller::param(&self.params, c).modulated_normalized_value());
            let macros = self.late.macros(macros);
            let moment = xmod::Moment::new(frame, context.transport(), self.late.frames(), macros, offline);
            self.params.xmod.send(moment);
        }

        #[cfg(feature = "profiling")]
        let t_midi = t0.elapsed();
        // External stereo audio input: the host's main input plus the sidechain, captured BEFORE
        // `buffer` is overwritten with output, so V-Synth `ExtIn` and `VC-2 Vocal Designer` receive
        // real-time DAW audio. Without a main input the buffer holds only the output to be written,
        // so it is not read as input.
        let samples = buffer.samples();
        let n = samples.min(self.scratch.len());
        let ready = self.audio.as_ref().is_some_and(AudioPort::is_ready);
        let main = self.has_main_input.then(|| buffer.as_slice_immutable());
        let side = aux.inputs.first().map(Buffer::as_slice_immutable);
        // The smoother advances every block, so the level stays in step with the host's automation
        // while the engine is not taking input.
        let peak = input::fill_input(&mut self.in_scratch[..n], main, side, || {
            gain::to_gain(self.params.input_gain.smoothed.next())
        });
        if peak.is_some() {
            for frame in &mut self.in_scratch[..n] {
                *frame = self.late.input.next(*frame, self.late.frames());
            }
        }
        self.late.advance(samples);
        if let (true, Some(peak), Some(a)) = (ready, peak, self.audio.as_mut()) {
            // The loudest level fed, for a capture's pre-buffer: input in use holds it back (see
            // `SavedState::boost_hold`). A NaN counts as in use.
            self.hub.saved.note_input(peak);
            match self.in_resampler.as_mut() {
                Some(r) => r.push(a, &self.in_scratch[..n]),
                None => {
                    a.push_input_frames(&self.in_scratch[..n]);
                }
            }
        }
        // Audio output: silence until the engine reports ready.
        match (ready, self.audio.as_mut()) {
            (true, Some(a)) => {
                let out = &mut self.scratch[..n];
                match self.resampler.as_mut() {
                    Some(r) => r.render(a, out),
                    None => {
                        a.pop_frames(out);
                    }
                }
            }
            _ => self.scratch[..n].fill([0.0; 2]),
        }
        // The engine's own output level, before the mute and the gain, for the refresher: no
        // state is captured while the synth sounds, a tail included.
        self.hub.saved.note_output(self.output_level.swing(&self.scratch[..n]));
        // The mute ramps the output (never skipping the pop above, so the engine keeps draining):
        // while anything loads, and while the editor writes a random patch. The editor waits for the
        // acknowledgement before it rewrites the patch. With neither, the gain is exactly one.
        let fully_muted = self.mute.apply(&mut self.scratch[..n], self.hub.mute_wanted());
        self.hub.set_mute_acknowledged(fully_muted);
        for frame in &mut self.scratch[..n] {
            let g = gain::to_gain(self.params.output_gain.smoothed.next());
            frame[0] *= g;
            frame[1] *= g;
        }
        self.hub.analyzer.write(&self.scratch[..n]);

        let channels = buffer.as_slice();
        if let [left, right] = channels {
            for (i, frame) in self.scratch[..n].iter().enumerate() {
                left[i] = frame[0];
                right[i] = frame[1];
            }
            for i in n..samples {
                left[i] = 0.0;
                right[i] = 0.0;
            }
        }
        #[cfg(feature = "profiling")]
        {
            self.record_call(t0, samples, [t_exchange, t_midi], events);
        }
        ProcessStatus::KeepAlive
    }
}

impl<K: Kind> ClapPlugin for Vxt<K> {
    const CLAP_ID: &'static str = K::CLAP_ID;
    const CLAP_DESCRIPTION: Option<&'static str> =
        Some("Runs the user's own V-Synth XT OS package in an emulator. No Roland firmware or data is included.");
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = K::CLAP_FEATURES;
}

impl<K: Kind> Vst3Plugin for Vxt<K> {
    const VST3_CLASS_ID: [u8; 16] = K::VST3_CLASS_ID;
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = K::VST3_SUBCATEGORIES;
}

/// The instrument.
pub type VxtEmulator = Vxt<Instrument>;
/// The audio effect: the same emulator on an audio track, starting on the VC-2.
pub type VxtEmulatorFx = Vxt<Effect>;

nice_export_clap!(VxtEmulator, VxtEmulatorFx);
nice_export_vst3!(VxtEmulator, VxtEmulatorFx);
#[cfg(target_os = "macos")]
clap_wrapper::export_auv2!();

/// Calls `step` once a millisecond while `loading` holds, until it stops or `limit` has passed.
/// Returns `true` if it stopped, `false` if the limit ran out first.
fn wait_while(loading: impl Fn() -> bool, limit: std::time::Duration, mut step: impl FnMut()) -> bool {
    let started = std::time::Instant::now();
    while loading() {
        if started.elapsed() >= limit {
            return false;
        }
        step();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    true
}

/// Whether a block acknowledges the engine's pre-buffer (`AudioPort::skip_boost`): when a note-on
/// came in it, or the pre-buffer is held back (the transport plays or input is in use), so a queued
/// boost is dropped at once and the clock and notes are stamped at the unboosted fill.
fn wants_skip(note_on: bool, held: bool) -> bool {
    note_on || held
}

#[cfg(test)]
mod tests {
    use super::*;
    use nice_plug::params::persist::PersistentField;
    use std::sync::atomic::Ordering;

    /// The locks a block takes are warm by then, so taking them allocates nothing.
    #[test]
    fn the_first_block_takes_its_locks_without_allocating() {
        let mut plugin = VxtEmulator::default();
        plugin.warm_locks();
        let transport = Transport::new(48_000.0);
        let at = std::time::Instant::now();
        let moment = xmod::Moment::new(0, &transport, 512, [0.0; 4], false);
        nice_assert_no_alloc::assert_no_alloc(|| {
            plugin.take_new_port();
            plugin.prepare_clock(&transport, 512, at);
            plugin.params.xmod.send(moment);
        });
    }

    /// A block skips the boost when a note-on came in it or the pre-buffer is held back.
    #[test]
    fn a_noted_or_held_block_skips_the_boost() {
        assert!(wants_skip(true, false), "a note-on");
        assert!(wants_skip(false, true), "the pre-buffer held");
        assert!(wants_skip(true, true));
        assert!(!wants_skip(false, false), "neither");
    }

    /// A size left behind by an older build (760 x 700, or the framed 720 x 606) is replaced by the
    /// default size.
    #[test]
    fn a_stale_persisted_editor_size_is_pinned_to_the_panel_size() {
        let params = VxtEmulator::default().params.clone();
        let stale = Arc::into_inner(EditorState::from_size(760, 700)).expect("unshared");
        <Arc<EditorState> as PersistentField<'_, EditorState>>::set(&params.editor_state, stale);
        assert_eq!(params.editor_state.size(), (760, 700), "the stale size was loaded");

        pin_editor_size(&params.editor_state, window_scale::default_scale());
        assert_eq!(params.editor_state.size(), default_editor_size());

        let framed = Arc::into_inner(EditorState::from_size(720, 606)).expect("unshared");
        <Arc<EditorState> as PersistentField<'_, EditorState>>::set(&params.editor_state, framed);
        pin_editor_size(&params.editor_state, window_scale::default_scale());
        assert_eq!(params.editor_state.size(), default_editor_size());
    }


    /// A size the resize grip chose (the panel at 75 %) is kept.
    #[test]
    fn a_scaled_editor_size_is_kept() {
        let params = VxtEmulator::default().params.clone();
        let scaled = window_scale::scaled_size(EDITOR_SIZE, 0.75);
        let saved = Arc::into_inner(EditorState::from_size(scaled.0, scaled.1)).expect("unshared");
        <Arc<EditorState> as PersistentField<'_, EditorState>>::set(&params.editor_state, saved);
        pin_editor_size(&params.editor_state, window_scale::default_scale());
        assert_eq!(params.editor_state.size(), scaled);
    }

    /// A held note whose note-off never comes, and a playing transport, are forgotten when the host
    /// resets or deactivates the plugin, and when a new engine port comes in: none of them holds
    /// captures back afterwards.
    #[test]
    fn a_stop_forgets_held_notes_and_the_transport() {
        let playing = |plugin: &VxtEmulator| {
            plugin.hub.saved.note_midi(&[0x90, 60, 100]);
            plugin.hub.saved.note_block(true, 512, 48_000.0, std::time::Instant::now());
        };
        // Only the note-on is left, and only processed audio ends it.
        let stopped = |plugin: &VxtEmulator, what: &str| {
            assert_eq!(plugin.hub.saved.held_notes(), 0, "{what}: no note held");
            assert_eq!(plugin.hub.saved.playing_reason(std::time::Instant::now()), Some("note-on"), "{what}: the transport is not playing");
        };
        let mut plugin = VxtEmulator::default();
        playing(&plugin);
        plugin.reset();
        stopped(&plugin, "reset");

        playing(&plugin);
        let (port, _tap) = AudioPort::with_midi_tap(64);
        plugin.hub.offer_audio(port);
        plugin.take_new_port();
        stopped(&plugin, "a new port");

        playing(&plugin);
        plugin.deactivate();
        stopped(&plugin, "deactivate");
    }

    /// Deactivation parks the plugin before it asks for the flush: a parked plugin plays nothing,
    /// so the flush runs even though the last block played.
    #[test]
    fn deactivate_parks_before_it_flushes() {
        let mut plugin = VxtEmulator::default();
        plugin.hub.saved.note_change(crate::state::Change::Edit);
        // A note-on a moment ago: the synth still plays by the note-on's NOTE_QUIET.
        plugin.hub.saved.note_midi(&[0x90, 60, 100]);
        plugin.hub.saved.note_midi(&[0x80, 60, 0]);
        plugin.deactivate();
        assert_eq!(plugin.hub.saved.flushes.load(Ordering::Relaxed), 1, "the flush was asked for");
    }

    /// The host deactivates the plugin and destroys it at once, with every kind of helper thread
    /// pending: the refresher, a park, a flush, a background engine stop and (profiling builds) the
    /// perf logger. When the drop returns none of them is running, and the drop did not wait out a
    /// tick or the grace.
    #[test]
    fn dropping_the_plugin_joins_every_helper_thread() {
        let missing = std::path::Path::new(crate::hub::tests::MISSING);
        let mut plugin = VxtEmulator::default();
        plugin.hub.set_package(missing);
        plugin.hub.start_refresher();
        #[cfg(feature = "profiling")]
        let log = std::env::temp_dir().join(format!("vxt-perf-drop-test-{}.log", std::process::id()));
        #[cfg(feature = "profiling")]
        plugin.perf.start_logger_to(log.clone(), &plugin.hub.helpers);
        plugin.hub.set_package(missing);
        plugin.hub.saved.note_change(crate::state::Change::Other);
        plugin.deactivate();
        let live = plugin.hub.helpers.live();
        let pending = if cfg!(feature = "profiling") { 3 } else { 2 };
        assert!(live.load(Ordering::SeqCst) >= pending, "the helper threads are pending");

        let started = std::time::Instant::now();
        drop(plugin);
        let took = started.elapsed();
        eprintln!("plugin drop: took {took:?}");
        assert_eq!(live.load(Ordering::SeqCst), 0, "a helper thread outlived the plugin");
        assert!(took < crate::hub::tests::STOP_BOUND, "the drop took {took:?}");
        #[cfg(feature = "profiling")]
        let _ = std::fs::remove_file(log);
    }

    /// A fresh instance of each kind starts on its own card, and a saved card wins.
    #[test]
    fn a_fresh_fx_instance_starts_on_the_vc2() {
        let dir = settings::tests::TempDir::new("fx-start");
        let fx = VxtEmulatorFx::with_settings(settings::Global::load(Some(dir.0.clone())));
        assert_eq!(fx.start_card(), CardMode::Vc2);
        assert_eq!(fx.params.card.lock().expect("not poisoned").as_str(), "vc2");
        assert_eq!(fx.hub.card(), CardMode::Vc2);
        let inst = VxtEmulator::with_settings(settings::Global::load(Some(dir.0.clone())));
        assert_eq!(inst.start_card(), CardMode::VSynth);
        assert_eq!(inst.params.card.lock().expect("not poisoned").as_str(), "");
    }

    #[test]
    fn a_saved_card_wins_over_the_fx_start_card() {
        let dir = settings::tests::TempDir::new("fx-saved");
        let fx = VxtEmulatorFx::with_settings(settings::Global::load(Some(dir.0.clone())));
        fx.params.card.set("vsynth".to_owned()); // as a host load does
        assert_eq!(fx.start_card(), CardMode::VSynth);
    }

    const GLOBALS: &str =
        "skin = lcd\nbacklight = amber\nbuffer = low\ndaw-sync = off\n3d-background = off\nscale-hd = 1.5\nscale-lcd = 1.0\n";

    /// A plugin made as a host makes one, with the global settings in `dir`.
    fn plugin_with_globals(dir: &settings::tests::TempDir) -> VxtEmulator {
        VxtEmulator::with_settings(settings::Global::load(Some(dir.0.clone())))
    }

    /// A new instance starts from the global settings, and its window opens at the global scale
    /// which pinning keeps.
    #[test]
    fn a_new_instance_starts_from_the_global_settings() {
        let dir = settings::tests::TempDir::new("new-instance");
        std::fs::write(dir.file(), GLOBALS).expect("written");
        let plugin = plugin_with_globals(&dir);
        let params = &plugin.params;
        assert_eq!(params.buffer.get(), buffer::Buffer::Low);
        assert_eq!(params.daw_sync.lock().expect("not poisoned").as_str(), "off");
        assert!(!plugin.daw_sync);
        assert!(!params.bg3d.load(Ordering::Relaxed), "the 3D background from the globals");
        // The old `scale-hd = 1.5` over the 640 x 480 screen: 0.75 over the canvas.
        let at_global = window_scale::scaled_size(editor_size(), 0.75);
        assert_eq!(params.editor_state.size(), at_global);
        pin_persisted_editor_size(params);
        assert_eq!(params.editor_state.size(), at_global, "pinning keeps the global scale");
        // What the host saves for this instance carries the global values.
        let fields = params.serialize_fields();
        assert_eq!(fields.get("buffer").map(String::as_str), Some("\"low\""));
        assert!(!fields.contains_key("skin") && !fields.contains_key("backlight"), "the removed fields are not saved");
    }

    /// Without a settings file a new instance has the built-in defaults.
    #[test]
    fn without_global_settings_a_new_instance_has_the_defaults() {
        let dir = settings::tests::TempDir::new("no-file");
        let plugin = plugin_with_globals(&dir);
        assert_eq!(plugin.params.buffer.get(), buffer::Buffer::DEFAULT);
        assert_eq!(plugin.params.editor_state.size(), default_editor_size());
        assert!(plugin.daw_sync);
        assert!(plugin.params.bg3d.load(Ordering::Relaxed));
        assert!(!dir.file().exists(), "making an instance writes nothing");
    }

    /// A project the host restores overrides the globals with its own values (a key it lacks
    /// keeps the global one), and neither the restore nor opening the window writes the file.
    #[test]
    fn a_restored_project_overrides_the_globals_and_writes_nothing() {
        let dir = settings::tests::TempDir::new("restore");
        std::fs::write(dir.file(), GLOBALS).expect("written");
        let before = std::fs::read(dir.file()).expect("file");
        // A project saved by an instance with the built-in settings, without a DAW SYNC key.
        let mut project = VxtEmulator::with_settings(settings::Global::default()).params.serialize_fields();
        assert!(project.remove("daw-sync").is_some());

        let plugin = plugin_with_globals(&dir);
        plugin.params.deserialize_fields(&project);
        let params = &plugin.params;
        assert_eq!(params.buffer.get(), buffer::Buffer::DEFAULT);
        assert_eq!(params.daw_sync.lock().expect("not poisoned").as_str(), "off", "the global value");
        pin_persisted_editor_size(params);
        assert_eq!(params.editor_state.size(), default_editor_size(), "the project's size");

        let mut state = editor::State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| editor::build(&ctx, &mut state)).drop_without_applying_deltas();
        ctx.run_ui(egui::RawInput::default(), |ui| editor::draw(ui, &mut state)).drop_without_applying_deltas();
        assert_eq!(std::fs::read(dir.file()).expect("file"), before, "the globals are unchanged");
        assert_eq!(std::fs::read_dir(&dir.0).expect("folder").count(), 1, "nothing else was written");
    }

    /// The editor is laid out on the UI kit's canvas.
    #[test]
    #[allow(clippy::cast_precision_loss, reason = "the canvas is 1280 x 960, exact in f32")]
    fn the_hd_editor_is_the_ui_kits_canvas() {
        let canvas = (zerosize_ui::metrics::CANVAS_W, zerosize_ui::metrics::CANVAS_H);
        assert_eq!((EDITOR_SIZE.0 as f32, EDITOR_SIZE.1 as f32), canvas);
    }

    #[test]
    fn the_default_editor_size_is_the_screen_at_its_default_scale() {
        let params = VxtEmulator::default().params.clone();
        assert_eq!(params.editor_state.size(), (800, 600));
        assert_eq!(default_editor_size(), (800, 600));
    }

    /// A project saved with the removed LCD skin: `skin` and `backlight` are unknown keys now, and
    /// its window is the LCD panel's shape (1040 x 381). It loads without error and opens the editor
    /// at the global size, with the other settings it carries.
    #[test]
    fn an_old_lcd_project_opens_the_editor_at_the_global_size() {
        let dir = settings::tests::TempDir::new("old-lcd-project");
        std::fs::write(dir.file(), "scale-hd = 1.5\n").expect("written");
        let plugin = plugin_with_globals(&dir);
        let mut project = VxtEmulator::with_settings(settings::Global::default()).params.serialize_fields();
        let lcd_panel = Arc::into_inner(EditorState::from_size(1040, 381)).expect("unshared");
        let sized = VxtEmulator::default();
        <Arc<EditorState> as PersistentField<'_, EditorState>>::set(&sized.params.editor_state, lcd_panel);
        project.insert("editor-state-v2".into(), sized.params.serialize_fields()["editor-state-v2"].clone());
        project.insert("skin".into(), "\"lcd\"".into());
        project.insert("backlight".into(), "\"green\"".into());

        plugin.params.deserialize_fields(&project);
        assert_eq!(plugin.params.editor_state.size(), (1040, 381), "the restored size, before pinning");
        pin_persisted_editor_size(&plugin.params);
        assert_eq!(plugin.params.editor_state.size(), window_scale::scaled_size(editor_size(), 0.75), "the global HD scale");
        let mut state = editor::State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| editor::build(&ctx, &mut state)).drop_without_applying_deltas();
        ctx.run_ui(egui::RawInput::default(), |ui| editor::draw(ui, &mut state)).drop_without_applying_deltas();
        assert_eq!(plugin.params.editor_state.size(), window_scale::scaled_size(editor_size(), 0.75));
    }

    /// A project with an HD window keeps its size.
    #[test]
    fn an_hd_project_keeps_its_window_size() {
        let dir = settings::tests::TempDir::new("hd-project");
        let plugin = plugin_with_globals(&dir);
        let kept = window_scale::scaled_size(EDITOR_SIZE, 1.1);
        let mut project = VxtEmulator::with_settings(settings::Global::default()).params.serialize_fields();
        let saved = Arc::into_inner(EditorState::from_size(kept.0, kept.1)).expect("unshared");
        let sized = VxtEmulator::default();
        <Arc<EditorState> as PersistentField<'_, EditorState>>::set(&sized.params.editor_state, saved);
        project.insert("editor-state-v2".into(), sized.params.serialize_fields()["editor-state-v2"].clone());
        plugin.params.deserialize_fields(&project);
        pin_persisted_editor_size(&plugin.params);
        assert_eq!(plugin.params.editor_state.size(), kept);
    }

    /// Without a load, an offline block does not wait.
    #[test]
    fn an_offline_block_does_not_wait_when_nothing_loads() {
        let mut plugin = VxtEmulator::default();
        let started = std::time::Instant::now();
        plugin.wait_for_load();
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "nothing to wait for");
        assert!(!plugin.load_wait_over);
    }

    /// An offline block waits while a load runs, and ends the wait when another thread drops the
    /// hold. The audio queued before the load is drained meanwhile, so the ring keeps moving.
    #[test]
    fn an_offline_block_waits_for_a_load_to_end_and_drains_the_audio_before_it() {
        let mut plugin = VxtEmulator::default();
        let (port, mut tx) = AudioPort::detached(4096);
        for _ in 0..10 {
            tx.push([0.5, 0.5]).expect("room");
        }
        plugin.hub.offer_audio(port);
        let hold = plugin.hub.hold_load_mute();
        let synth = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(hold);
            while !tx.is_abandoned() {
                if tx.push([0.5, 0.5]).is_err() {
                    std::thread::yield_now();
                }
            }
        });

        let started = std::time::Instant::now();
        plugin.wait_for_load_within(std::time::Duration::from_secs(10));
        assert!(started.elapsed() >= std::time::Duration::from_millis(30), "it waited for the load");
        assert!(!plugin.hub.loading(), "the load ended");
        assert!(!plugin.load_wait_over, "it ended with the load, not at the limit");
        assert!(plugin.audio.as_ref().is_some_and(|a| a.skipped() >= LOAD_SETTLE as u64), "the synth settled");
        plugin.audio = None;
        synth.join().expect("synth");
    }

    /// Past its limit the wait gives up, and later blocks do not wait again until nothing loads.
    #[test]
    fn an_offline_wait_gives_up_after_its_limit_and_does_not_wait_again() {
        let mut plugin = VxtEmulator::default();
        let hold = plugin.hub.hold_load_mute();

        let started = std::time::Instant::now();
        plugin.wait_for_load_within(std::time::Duration::from_millis(30));
        assert!(started.elapsed() >= std::time::Duration::from_millis(30), "it waited up to the limit");
        assert!(plugin.load_wait_over, "it gave up");

        let started = std::time::Instant::now();
        plugin.wait_for_load_within(std::time::Duration::from_secs(10));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "no second wait while the load runs");

        drop(hold);
        plugin.wait_for_load_within(std::time::Duration::from_secs(10));
        assert!(!plugin.load_wait_over, "cleared as soon as nothing loads");
    }

    /// A synth that makes no audio after the load, or none at all, does not hold the host for long.
    #[test]
    fn a_stopped_synth_does_not_hold_up_the_settling() {
        let mut plugin = VxtEmulator::default();
        let started = std::time::Instant::now();
        plugin.settle_within(std::time::Duration::from_secs(10));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "no synth: nothing to settle");

        let (port, _tx) = AudioPort::detached(64);
        plugin.hub.offer_audio(port);
        let started = std::time::Instant::now();
        plugin.settle_within(std::time::Duration::from_millis(50));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "it gave up at its limit");
    }
}
