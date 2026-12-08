//! The editor: the host window for the plugin's two skins, wired to the engine.
//!
//! The skin is chosen in SETUP and saved with the plugin state:
//! - the HD screen, drawn in `crate::panels::hd`, which fills the whole window;
//! - the hardware-copy panel, drawn in `crate::panels::xt` over its own faceplate
//!   (`skin::xt_chassis`), with the original 320 x 240 LCD in its screen.
//!
//! This module holds the state both skins read and write, and the helpers they share: the screen
//! (loading view, native synth UI or firmware LCD, with pen touch), the switch, dial and knob
//! input, the readouts, and the SETUP and BANK popovers.
//!
//! The LCD shows the framebuffer the engine publishes while the editor is open and takes touch. Until
//! the engine is ready and its first picture has arrived, the LCD shows a loading screen instead.
//! Switches send presses (press on mouse down, release on mouse up). The LCD skin's VALUE wheel sends
//! dial detents; its edit knobs send their values. The HD face has no value wheel: its editor drives
//! every value from its own on-screen UI. SETUP opens the package, backlight and engine numbers.

use std::any::Any;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use nih_plug::prelude::{Editor, GuiContext, ParamSetter, ParentWindowHandle};
use nih_plug_egui::egui::{
    self, Align2, Color32, ColorImage, Pos2, Rect, RichText, Sense, TextureHandle, TextureOptions, Vec2,
};
use crate::buffer::Buffer;
use vxt_engine::controllers::Controller;
use vxt_engine::p00::{self, P00Error, PatchFile, PatchLoadResult, FILE_LEN};
use vxt_engine::{syx, CardMode, PanelInput, Stats, Status, Switch, SynthCatalog, ENGINE_RATE};

use crate::config;
use crate::controller::{self, ControllerEdit};
use crate::gain::{self, Gain, GainEdit};
use crate::hub::{Hub, Snapshot};
use crate::native_ui::card::CardUiState;
use crate::native_ui::{self, kit, theme, NativeAction, NativeUiState};
use crate::skin::layout::{self, Area, Backlight, SkinMode};
use crate::skin::{self, Readouts};
use crate::VxtParams;

/// LCD size in pixels, as the engine's default framebuffer.
pub const LCD_WIDTH: usize = 320;
pub const LCD_HEIGHT: usize = 240;
/// The last LCD column and row, as the float bounds the pen position is clamped to.
pub(crate) const LCD_MAX_X: f32 = 319.0;
pub(crate) const LCD_MAX_Y: f32 = 239.0;

/// The analog channels of the front-panel model (`machine::panel::ANALOG_CHANNELS`).
const ADC_CHANNELS: usize = 32;
/// The channel the system OS waits for at boot (`machine::panel::BOOT_CHANNEL`). Kept at its
/// power-on value.
const ADC_BOOT_CHANNEL: usize = 0x0B;
/// Power-on value of every other analog channel (`machine::panel`'s reset value).
const ADC_RESET: u16 = 0x200;
/// Largest 10-bit analog value.
const ADC_MAX: u16 = 0x3FF;

/// The edit knobs the engine takes, numbered 0..8 (the panel's encoders 1 to 8).
pub(crate) const KNOB_COUNT: usize = 8;
/// Largest knob value (7 bits).
pub(crate) const KNOB_MAX: u8 = 127;
/// Value a knob starts at. Nothing is sent until a knob is turned.
const KNOB_START: u8 = 64;
/// Pixels of drag (or points of scroll) per knob step.
const KNOB_STEP: f32 = 2.0;
/// Pixels of drag, or points of scroll, per value step of the dial.
pub(crate) const DIAL_STEP: f32 = 8.0;
/// Most dial steps one frame may send, so a fast fling cannot queue seconds of taps.
const DIAL_STEPS_PER_FRAME: f32 = 16.0;

/// The switches of the BANK popover's NUM keys, 1 to 10.
pub(crate) const NUM_SWITCHES: [Switch; 10] = [
    Switch::Num1,
    Switch::Num2,
    Switch::Num3,
    Switch::Num4,
    Switch::Num5,
    Switch::Num6,
    Switch::Num7,
    Switch::Num8,
    Switch::Num9,
    Switch::Num10,
];

const BG: Color32 = Color32::from_rgb(0x17, 0x19, 0x1d);
const PANEL: Color32 = Color32::from_rgb(0x22, 0x25, 0x2b);

/// The package file dialog's future. `Send` so the editor state can cross threads.
type PickFuture = Pin<Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>>;
/// The several-file dialog's future (LOAD .P00 lets the user pick a whole project at once).
type PickManyFuture = Pin<Box<dyn Future<Output = Option<Vec<rfd::FileHandle>>> + Send>>;

/// How long the synth catalog is re-read after a V-Synth `.syx` load, so the firmware's re-read
/// (about a second after the last message) reaches the editor.
const CATALOG_REFRESH: Duration = Duration::from_secs(5);

/// How long a `.p00` load waits for the engine. The engine answers in about 1 ms, but can take about
/// 2 s right after it starts while it warms up, so this is generous.
const P00_TIMEOUT: Duration = Duration::from_secs(15);

/// A LOAD .SYX in progress, or the note its last run left: the message count, the messages sent so
/// far, and the outcome the PATCHES row shows.
#[derive(Default)]
struct SyxLoad {
    total: u64,
    sent: u64,
    loading: bool,
    cancelled: bool,
    /// The note under the PATCHES row, and whether it is an error.
    message: Option<(String, bool)>,
    /// Until this time the synth catalog is taken from the engine whenever it changes.
    catalog_refresh_until: Option<Instant>,
}

/// A LOAD .P00 in progress: the patch numbers sent, the files skipped, and when it was sent.
struct P00Load {
    /// The lowest and highest patch numbers sent, 1-based as the patch list shows them.
    lo: u16,
    hi: u16,
    /// Files that were not loaded, and the first one's note (`"{file name}: {error}"`).
    skipped: usize,
    first_skip: String,
    /// `.wav` files in the project's `Wave` folder, when the picked files are in a project.
    samples: usize,
    since: Instant,
}

/// Editor state. Kept by the plugin's editor for as long as the plugin lives, so the controls
/// keep their values between openings.
pub struct State {
    pub(crate) hub: Arc<Hub>,
    pub(crate) params: Arc<VxtParams>,
    /// The backlight colour, saved in the plugin state.
    pub(crate) backlight: Backlight,
    /// Visual skin mode (`Hd` native studio synth UI or `Lcd` original 320×240 LCD), saved in plugin state.
    pub(crate) skin: SkinMode,
    /// Active V-Card OS (`V-Synth 2.0`, `VC-1 D-50`, or `VC-2 Vocal Designer`), saved in plugin state.
    pub(crate) card: CardMode,
    /// Whether the SETUP and BANK popovers are open.
    pub(crate) setup_open: bool,
    pub(crate) bank_open: bool,
    /// The original 320×240 LCD texture of the current window. Recreated by [`build`].
    pub(crate) lcd: Option<TextureHandle>,
    /// The framebuffer last uploaded to `lcd`.
    pub(crate) lcd_shown: Vec<u32>,
    /// Native interactive studio synth UI state (used in `SkinMode::Hd` on V-Synth 2.0).
    pub(crate) native_ui: NativeUiState,
    /// The VC-1 / VC-2 native editors' state (the card image and their pages).
    pub(crate) card_ui: CardUiState,
    /// Static 512-patch + PCM waveform catalog from the running engine.
    pub(crate) catalog: Option<Arc<SynthCatalog>>,
    /// Analog channel values the sliders show.
    pub(crate) adc: [u16; ADC_CHANNELS],
    /// Engine generation the panel state was last sent to.
    pub(crate) adc_generation: u64,
    /// The pen on the LCD: whether a press started there, and the pixel last sent.
    pub(crate) pen_active: bool,
    pub(crate) pen: Option<(u16, u16)>,
    /// The switch whose button is held down, if any.
    pub(crate) held_switch: Option<Switch>,
    /// Dial drag or scroll not yet turned into steps, and the dial's net steps (for the dimple).
    pub(crate) dial_drag: f32,
    pub(crate) dial_turn: i32,
    /// The edit knobs' values (0..=127, shown on the encoder pointers), and each knob's drag or
    /// scroll not yet turned into steps.
    pub(crate) knobs: [u8; KNOB_COUNT],
    pub(crate) knob_drag: [f32; KNOB_COUNT],
    /// Stats at the last rate sample, and the rates derived from the two.
    pub(crate) last_stats: Option<(Instant, Stats)>,
    pub(crate) speed: Option<f64>,
    pub(crate) cpu_load: Option<f64>,
    /// The package file dialog while it is open. Polled once per frame, never blocked on.
    pub(crate) pending_pick: Arc<Mutex<Option<PickFuture>>>,
    /// The `.syx` file dialog while it is open. Polled once per frame, like the package dialog.
    pending_syx_pick: Arc<Mutex<Option<PickFuture>>>,
    /// The LOAD .SYX state shown in the PATCHES row.
    syx: SyxLoad,
    /// The `.p00` file dialog while it is open. Polled once per frame, like the `.syx` dialog.
    pending_p00_pick: Arc<Mutex<Option<PickManyFuture>>>,
    /// The `.p00` load waiting for the engine's answer, if any.
    p00_load: Option<P00Load>,
    /// Level knob gestures made this frame, applied through the host in [`update`].
    pub(crate) gain_edits: Vec<GainEdit>,
    /// Controller gestures made this frame (the MATRIX strip), applied through the host in [`update`].
    pub(crate) controller_edits: Vec<ControllerEdit>,
}

impl State {
    /// State for an editor of `hub`'s engine, with the panel at its power-on values.
    #[must_use]
    pub fn new(hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        let mut adc = [ADC_RESET; ADC_CHANNELS];
        adc[ADC_BOOT_CHANNEL] = 0;
        let Saved { backlight, skin, card } = Saved::read(&params, &hub);
        hub.set_hd_wanted(skin == SkinMode::Hd);
        Self {
            hub,
            params,
            backlight,
            skin,
            card,
            setup_open: false,
            bank_open: false,
            lcd: None,
            lcd_shown: Vec::new(),
            native_ui: NativeUiState::default(),
            card_ui: CardUiState::default(),
            catalog: None,
            adc,
            adc_generation: 0,
            pen_active: false,
            pen: None,
            held_switch: None,
            dial_drag: 0.0,
            dial_turn: 0,
            knobs: [KNOB_START; KNOB_COUNT],
            knob_drag: [0.0; KNOB_COUNT],
            last_stats: None,
            speed: None,
            cpu_load: None,
            pending_pick: Arc::new(Mutex::new(None)),
            pending_syx_pick: Arc::new(Mutex::new(None)),
            syx: SyxLoad::default(),
            pending_p00_pick: Arc::new(Mutex::new(None)),
            p00_load: None,
            gain_edits: Vec::new(),
            controller_edits: Vec::new(),
        }
    }

    /// The LCD as the texture data the editor uploads: `0x00RRGGBB` pixels to opaque colours. A
    /// short framebuffer is padded with black.
    #[must_use]
    pub fn lcd_image(framebuffer: &[u32]) -> ColorImage {
        let pixels = (0..LCD_WIDTH * LCD_HEIGHT)
            .map(|i| {
                let [_, r, g, b] = framebuffer.get(i).copied().unwrap_or(0).to_be_bytes();
                Color32::from_rgb(r, g, b)
            })
            .collect();
        ColorImage { size: [LCD_WIDTH, LCD_HEIGHT], pixels }
    }
}

/// The settings the plugin state carries for the editor: backlight, skin and card.
struct Saved {
    backlight: Backlight,
    skin: SkinMode,
    card: CardMode,
}

impl Saved {
    /// Read them from `params`, with the defaults (and the engine's card) for missing ones.
    fn read(params: &VxtParams, hub: &Hub) -> Self {
        let backlight = params
            .backlight
            .lock()
            .ok()
            .and_then(|name| Backlight::from_name(&name))
            .unwrap_or_default();
        let skin = params
            .skin
            .lock()
            .ok()
            .and_then(|name| SkinMode::from_name(&name))
            .unwrap_or_default();
        let card = params
            .card
            .lock()
            .ok()
            .and_then(|name| CardMode::from_name(&name))
            .unwrap_or_else(|| hub.card());
        Self { backlight, skin, card }
    }
}

/// Window construction, run each time the editor opens. Takes the saved settings, sets the theme
/// and the fonts and creates the LCD texture.
pub fn build(ctx: &egui::Context, state: &mut State) {
    // The host may have loaded a saved state since the editor was made (the editor is made with
    // the plugin, before the host restores a project), and the window was sized for that state's
    // skin: take the saved settings again, so the skin drawn is the one the window is sized for.
    let Saved { backlight, skin, card } = Saved::read(&state.params, &state.hub);
    state.backlight = backlight;
    state.skin = skin;
    state.card = card;
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = PANEL;
    ctx.set_visuals(visuals);
    ctx.set_fonts(skin::fonts());
    crate::window_scale::configure(ctx);
    let black = ColorImage::new([LCD_WIDTH, LCD_HEIGHT], Color32::BLACK);
    state.lcd = Some(ctx.load_texture("vxt-lcd", black, TextureOptions::NEAREST));
    state.lcd_shown.clear();
    state.native_ui.reset();
    state.card_ui.reset();
    state.catalog = None;
    state.hub.set_hd_wanted(state.skin == SkinMode::Hd);
}

/// Per-frame update: the host's repaint loop calls this with the window's context.
pub fn update(ctx: &egui::Context, setter: &ParamSetter, state: &mut State) {
    crate::update::start();
    if crate::update::status() == crate::update::Status::Checking {
        // Show the answer as soon as the check thread has it, without waiting for input.
        ctx.request_repaint_after(Duration::from_secs(1));
    }
    draw(ctx, state);
    gain::apply(setter, &state.params, &mut state.gain_edits);
    controller::apply(setter, &state.params, &mut state.controller_edits);
}

/// Draw one frame. Public so a test can run it without a window.
pub fn draw(ctx: &egui::Context, state: &mut State) {
    resend_panel_state(state);
    poll_choose_package(ctx, state);
    poll_syx_pick(ctx, state);
    poll_syx_load(ctx, state);
    poll_p00_pick(ctx, state);
    poll_p00_load(ctx, state);
    refresh_lcd(ctx, state);
    sample_rates(state);
    let snap = state.hub.snapshot();
    crate::window_scale::apply_zoom(ctx, &state.params.editor_state, state.skin);

    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(BG)).show(ctx, |ui| {
        // The panel at its design size, centred: the whole window unless the host left the window
        // another shape (a refused resize), when the spare space stays background.
        let area = crate::window_scale::panel_rect(ui.max_rect(), crate::editor_size(state.skin));
        let mut panel_ui = ui.new_child(egui::UiBuilder::new().max_rect(area));
        panel_ui.set_clip_rect(area);
        panel(&mut panel_ui, state, &snap);
        crate::window_scale::resize_grip(ui, &state.params.editor_state, state.skin);
    });
    setup_window(ctx, state, &snap);
    bank_window(ctx, state);
}

/// Send the panel state to the engine when the engine has been replaced. A new engine boots with
/// the panel at power-on values, so the sliders' values are sent again.
fn resend_panel_state(state: &mut State) {
    let generation = state.hub.generation();
    if generation == state.adc_generation {
        return;
    }
    state.adc_generation = generation;
    // The new engine's picture is not the old one: the loading screen shows until it arrives.
    state.lcd_shown.clear();
    state.native_ui.reset();
    state.card_ui.reset();
    state.catalog = None;
    for (ch, &value) in state.adc.iter().enumerate() {
        if ch != ADC_BOOT_CHANNEL {
            send_analog(&state.hub, ch, value);
        }
    }
}

/// Send one analog channel to the panel model. Channels are 0..32, so the conversion always fits.
fn send_analog(hub: &Hub, ch: usize, value: u16) {
    if let Ok(ch) = u8::try_from(ch) {
        hub.panel_input(PanelInput::Analog { ch, value });
    }
}

/// Sync live native synth state + 512-patch catalog, and upload the original 320×240 VRAM LCD
/// texture whenever the LCD skin or a V-Card (VC-1 / VC-2) is active.
fn refresh_lcd(ctx: &egui::Context, state: &mut State) {
    adopt_hub_card(state);
    if state.catalog.is_none() {
        state.catalog = state.hub.synth_catalog();
    }
    let incoming = state.hub.synth_state(state.native_ui.engine_generation);
    let pointer_down = ctx.input(|i| i.pointer.any_down());
    state.native_ui.sync_from_engine(incoming, pointer_down);
    state.native_ui.audio_muted = state.hub.mute_acknowledged();
    state.native_ui.sysex_queued = state.hub.sysex_queued();
    if state.card != CardMode::VSynth {
        let image = state.hub.card_image(state.card_ui.engine_generation).filter(|image| image.card() == state.card);
        state.card_ui.sync_from_engine(image, pointer_down);
        if let Some(names) = state.hub.card_patch_names(state.card_ui.names_generation).filter(|n| n.card() == state.card) {
            state.card_ui.names_generation = names.generation;
            state.card_ui.names = Some(names);
        }
    }
    state.card_ui.audio_muted = state.hub.mute_acknowledged();
    state.card_ui.sysex_queued = state.hub.sysex_queued();

    if !shows_native_ui(state) {
        let Some(framebuffer) = state.hub.framebuffer() else {
            return;
        };
        if framebuffer == state.lcd_shown {
            return;
        }
        let image = State::lcd_image(&framebuffer);
        match state.lcd.as_mut() {
            Some(texture) => texture.set(image, TextureOptions::NEAREST),
            None => state.lcd = Some(ctx.load_texture("vxt-lcd", image, TextureOptions::NEAREST)),
        }
        state.lcd_shown = framebuffer;
    }
}

/// Adopt the hub's V-Card when it changed under the editor, as when a project with another card is
/// loaded. The V-Card selector sets the hub first, so for it this finds nothing to do.
fn adopt_hub_card(state: &mut State) {
    let card = state.hub.card();
    if card == state.card {
        return;
    }
    state.card = card;
    state.native_ui.reset();
    state.card_ui.reset();
    state.lcd_shown.clear();
}

/// Speed and CPU load, sampled from the engine's counters about twice a second.
#[allow(clippy::cast_precision_loss, reason = "counters stay far below 2^52 in a session")]
fn sample_rates(state: &mut State) {
    let Some(now_stats) = state.hub.snapshot().stats else {
        state.last_stats = None;
        state.speed = None;
        state.cpu_load = None;
        return;
    };
    let now = Instant::now();
    match state.last_stats {
        Some((at, prev)) => {
            let wall = now.duration_since(at).as_secs_f64();
            if wall >= 0.5 {
                let frames = now_stats.produced_frames.saturating_sub(prev.produced_frames);
                let busy = now_stats.worker_busy_nanos.saturating_sub(prev.worker_busy_nanos);
                state.speed = Some(frames as f64 / ENGINE_RATE / wall);
                state.cpu_load = Some(busy as f64 / 1e9 / wall);
                state.last_stats = Some((now, now_stats));
            }
        }
        None => state.last_stats = Some((now, now_stats)),
    }
}

/// Width of the SETUP popover's content, and of the BANK popover's five key columns.
const POPOVER_WIDTH: f32 = 420.0;
/// Where the SETUP popover's top edge sits below the top of the window, and the space its frame
/// margins, header and rule take above the body.
const SETUP_TOP: f32 = 48.0;
const SETUP_CHROME: f32 = 36.0 + 22.0 + 24.0;
const BANK_WIDTH: f32 = 5.0 * 56.0 + 4.0 * 8.0;
/// The label column of a SETUP row, the gap after it, and the control column that is left.
const LABEL_WIDTH: f32 = 96.0;
const ROW_GAP: f32 = 14.0;
const CONTROL_WIDTH: f32 = POPOVER_WIDTH - LABEL_WIDTH - ROW_GAP;
/// Status dot colours: ready, busy and error. With no package the dot is muted.
const DOT_READY: Color32 = Color32::from_rgb(0x5A, 0xA4, 0x2F);
const DOT_BUSY: Color32 = Color32::from_rgb(0xE0, 0x9A, 0x2A);
const DOT_ERROR: Color32 = Color32::from_rgb(0xE0, 0x36, 0x2A);

/// The status text and dot colour for a snapshot (shown in the SETUP popover).
fn status_pill(snap: &Snapshot) -> (String, Color32) {
    if let Some(error) = &snap.error {
        return (format!("Error: {error}"), DOT_ERROR);
    }
    match &snap.status {
        None if snap.package.is_none() => ("No package".into(), theme::INK_MUTED),
        None | Some(Status::Starting) => ("Starting".into(), DOT_BUSY),
        Some(Status::LoadingSnapshot) => ("Loading snapshot".into(), DOT_BUSY),
        Some(Status::Booting { percent }) => (format!("Booting {percent:.0}%"), DOT_BUSY),
        Some(Status::Ready { .. }) => ("Ready".into(), DOT_READY),
        Some(Status::Failed(message)) => (format!("Error: {message}"), DOT_ERROR),
    }
}

/// The status row: a dot in the state's colour, then the status text. Text too long for the row is
/// cut short, and the full text shows on hover.
fn status_line(ui: &mut egui::Ui, text: &str, dot: Color32) {
    let font = theme::font_ui(ui.painter(), 12.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 16.0), Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(Pos2::new(rect.left() + 3.0, rect.center().y), 3.0, dot);
    let shown = kit::ellipsize(painter, &font, text, rect.width() - 14.0);
    painter.text(Pos2::new(rect.left() + 14.0, rect.center().y), Align2::LEFT_CENTER, &shown, font, theme::INK);
    if shown != text {
        response.on_hover_text(text);
    }
}

pub(crate) fn area_rect(origin: Pos2, area: Area) -> Rect {
    Rect::from_min_size(origin + Vec2::new(area.x, area.y), Vec2::new(area.w, area.h))
}

/// An interaction over `area` of the panel, with an id made from `salt`.
pub(crate) fn hit(ui: &mut egui::Ui, origin: Pos2, area: Area, salt: impl std::hash::Hash) -> egui::Response {
    let id = ui.id().with(salt);
    ui.interact(area_rect(origin, area), id, Sense::click_and_drag())
}

/// The whole panel for the current skin. Each skin owns its layout, painting and input in
/// `crate::panels`; they share the screen, switch, dial and knob helpers in this module.
fn panel(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    match state.skin {
        SkinMode::Hd => crate::panels::hd::panel(ui, state, snap),
        SkinMode::Lcd => crate::panels::xt::panel(ui, state, snap),
    }
}

/// Whether `rect` shows a native HD editor this frame: the HD skin, and live state in for the card
/// that runs (the V-Synth editor, or the VC-1 / VC-2 editor once the card's image is complete).
pub(crate) fn shows_native_ui(state: &State) -> bool {
    state.skin == SkinMode::Hd
        && match state.card {
            CardMode::VSynth => state.native_ui.has_state,
            card => state.card_ui.has_state && state.card_ui.model().map(vxt_engine::card_sysex::Model::card) == Some(card),
        }
}

/// The screen inside `rect`, for any skin: the loading view until the engine's first picture is
/// in, then the native HD synth UI ([`shows_native_ui`]) or the firmware's 320×240 LCD scaled to
/// `rect` with pen touch and scroll-to-dial. Dispatches the native UI's actions.
pub(crate) fn screen_area(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, rect: Rect) {
    let use_native_hd = shows_native_ui(state);
    let has_picture = use_native_hd || !state.lcd_shown.is_empty();
    let loading = skin::loading_of(snap, has_picture);

    // The pen goes to the firmware only while its LCD is visible.
    if !use_native_hd && loading.is_none() {
        let lcd = ui.interact(rect, ui.id().with("lcd"), Sense::click_and_drag());
        update_pen(ui, state, &lcd, rect);
    }

    if use_native_hd {
        let engine = engine_info(state, snap);
        state.native_ui.engine = engine.clone();
        state.card_ui.engine = engine;
    }

    let mut native_actions = Vec::new();
    match &loading {
        Some(view) => skin::draw_loading(ui.painter(), rect, view, state.backlight),
        None if use_native_hd && state.card == CardMode::VSynth => {
            native_actions = native_ui::draw(ui, rect, &mut state.native_ui, state.catalog.as_deref());
        }
        None if use_native_hd => native_actions = native_ui::card::draw(ui, rect, &mut state.card_ui),
        None => draw_lcd(ui.painter(), state, rect),
    }

    dispatch(state, native_actions);
}

/// Carry out the native editors' actions: MIDI to the engine, the LCD skin, the setup window and
/// all notes off.
pub(crate) fn dispatch(state: &mut State, actions: Vec<NativeAction>) {
    for action in actions {
        match action {
            NativeAction::MidiRaw(bytes) => {
                state.hub.send_midi_raw(bytes);
            }
            NativeAction::SwitchToLcd => set_skin_mode(state, SkinMode::Lcd),
            NativeAction::ToggleSetup => state.setup_open = !state.setup_open,
            NativeAction::Panic => state.hub.request_all_notes_off(),
            NativeAction::HoldMute => state.hub.extend_mute(Duration::from_millis(500)),
            NativeAction::RestartMuteCap => state.hub.restart_mute_cap(),
            NativeAction::ReleaseMute => state.hub.release_mute(),
            NativeAction::Gain(edit) => state.gain_edits.push(edit),
            NativeAction::Controller(edit) => state.controller_edits.push(edit),
        }
    }
}

/// The engine's light and readouts for the screen's SETUP key.
pub(crate) fn engine_info(state: &State, snap: &Snapshot) -> native_ui::EngineInfo {
    let (led, word) = skin::state_of(snap);
    let r = readouts(state, snap, word);
    let light = match led {
        skin::Led::Idle => native_ui::EngineLight::Idle,
        skin::Led::Busy => native_ui::EngineLight::Busy,
        skin::Led::Ready => native_ui::EngineLight::Ready,
        skin::Led::Warn => native_ui::EngineLight::Warn,
    };
    native_ui::EngineInfo {
        light,
        summary: format!("{}  ·  speed {}  ·  drop-outs {}  ·  latency {}", r.state, r.speed, r.dropouts, r.latency),
        levels: [gain::level(&state.params, Gain::Input), gain::level(&state.params, Gain::Output)],
        controllers: Controller::ALL.map(|c| u8::try_from(controller::param(&state.params, c).value().clamp(0, 127)).unwrap_or(0)),
        update: match crate::update::status() {
            crate::update::Status::Available(release) => Some(release.tag),
            _ => None,
        },
    }
}

pub(crate) fn set_skin_mode(state: &mut State, mode: SkinMode) {
    if state.skin == mode {
        return;
    }
    // The new skin keeps the zoom the window has against the old skin's default, so a window at
    // its default opens the other skin at that skin's default (the two defaults differ).
    let scale = crate::window_scale::current_scale(&state.params.editor_state, state.skin)
        / crate::window_scale::default_scale(state.skin)
        * crate::window_scale::default_scale(mode);
    state.skin = mode;
    if let Ok(mut saved) = state.params.skin.lock() {
        mode.name().clone_into(&mut saved);
    }
    state.hub.set_hd_wanted(mode == SkinMode::Hd);
    if mode == SkinMode::Lcd {
        state.lcd_shown.clear();
    }
    state.params.editor_state.set_requested_size(crate::window_scale::scaled_size(crate::editor_size(mode), scale));
}

/// The status strip's readouts for a snapshot.
pub(crate) fn readouts(state: &State, snap: &Snapshot, word: &'static str) -> Readouts {
    let ready = matches!(snap.status, Some(Status::Ready { .. }));
    let speed = match state.speed.filter(|_| ready) {
        Some(s) => format!("{s:.1}\u{00D7}"),
        None => "\u{2013}".into(),
    };
    let dropouts = snap.stats.map_or(0, |s| s.underrun_calls);
    Readouts {
        state: word,
        speed,
        dropouts: dropouts.to_string(),
        latency: format!("{:.1} ms", state.hub.latency_ms()),
    }
}

/// The original 320×240 VRAM LCD texture on the screen area (used in `SkinMode::Lcd` and when a
/// V-Card such as VC-1 D-50 or VC-2 Vocal Designer is booted).
pub(crate) fn draw_lcd(painter: &egui::Painter, state: &State, rect: Rect) {
    if let Some(texture) = state.lcd.as_ref() {
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        if state.skin == SkinMode::Lcd {
            skin::draw_lcd_glass_overlay(painter, rect);
        }
    }
}

/// The LCD pixel under a screen offset `offset` (logical points) on a screen `extent` points long
/// showing `pixels` LCD pixels, clamped to the LCD.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..size before the cast")]
fn lcd_pixel(offset: f32, extent: f32, pixels: usize, max: f32) -> u16 {
    #[allow(clippy::cast_precision_loss, reason = "the LCD is 320 x 240")]
    let per_point = pixels as f32 / extent.max(1.0);
    (offset * per_point).floor().clamp(0.0, max) as u16
}

/// Send the pen to the engine: down at the pixel under the pointer while the press started on the
/// LCD, moved as the pointer moves, and lifted on release. Also forwards mouse-wheel scrolling
/// while hovering the LCD to the VALUE dial so any selected onscreen knob or slider can be adjusted
/// directly under the cursor. Only changes are sent.
#[allow(
    clippy::cast_possible_truncation,
    reason = "dial steps are clamped to +-DIAL_STEPS_PER_FRAME before the cast"
)]
pub(crate) fn update_pen(ui: &egui::Ui, state: &mut State, response: &egui::Response, lcd_rect: Rect) {
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        if scroll.y != 0.0 {
            state.dial_drag += scroll.y;
            let steps = (state.dial_drag / DIAL_STEP).trunc().clamp(-DIAL_STEPS_PER_FRAME, DIAL_STEPS_PER_FRAME);
            if steps != 0.0 {
                state.dial_drag -= steps * DIAL_STEP;
                state.hub.panel_input(PanelInput::Dial { steps: steps as i8 });
                state.dial_turn += steps as i32;
            }
        }
    }
    let (held, pointer) = ui.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
    if !held {
        if state.pen_active {
            state.pen_active = false;
            state.pen = None;
            state.hub.panel_input(PanelInput::Touch { x: 0, y: 0, down: false });
        }
        return;
    }
    if !state.pen_active && !response.is_pointer_button_down_on() {
        return;
    }
    let Some(pos) = pointer else {
        return;
    };
    state.pen_active = true;
    let x = lcd_pixel(pos.x - lcd_rect.left(), lcd_rect.width(), LCD_WIDTH, LCD_MAX_X);
    let y = lcd_pixel(pos.y - lcd_rect.top(), lcd_rect.height(), LCD_HEIGHT, LCD_MAX_Y);
    if state.pen != Some((x, y)) {
        state.pen = Some((x, y));
        state.hub.panel_input(PanelInput::Touch { x, y, down: true });
    }
}

/// Press or release a switch on the engine. Only one switch is held at a time: pressing another
/// releases the first. Repeat keys keep repeating while held.
pub(crate) fn sync_switch(state: &mut State, switch: Switch, down: bool) {
    if down {
        if state.held_switch != Some(switch) {
            if let Some(previous) = state.held_switch.take() {
                state.hub.panel_input(PanelInput::Switch { switch: previous, down: false });
            }
            state.held_switch = Some(switch);
            state.hub.panel_input(PanelInput::Switch { switch, down: true });
        }
    } else if state.held_switch == Some(switch) {
        state.held_switch = None;
        state.hub.panel_input(PanelInput::Switch { switch, down: false });
    }
}

/// The dimple's angle: one wheel step is [`layout::DEGREES_PER_STEP`].
#[allow(clippy::cast_precision_loss, reason = "the turn is a few detents; far below 2^24")]
pub(crate) fn dimple_degrees(turn: i32) -> f32 {
    turn as f32 * layout::DEGREES_PER_STEP
}

/// The value dial. Dragging right or up, or scrolling up, turns it one detent per [`DIAL_STEP`] pixels
/// or points; dragging left or down, or scrolling down, turns it the other way. Each detent is one
/// encoder packet, so the patch number moves by one per detent.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "the step count is clamped to +-DIAL_STEPS_PER_FRAME before the cast; the turn is small")]
pub(crate) fn turn_dial(ui: &mut egui::Ui, state: &mut State, response: &egui::Response) {
    if response.dragged() {
        let d = response.drag_delta();
        state.dial_drag += d.x - d.y;
    }
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        state.dial_drag += scroll.y;
    }
    if response.drag_stopped() {
        state.dial_drag = 0.0;
    }
    let steps = (state.dial_drag / DIAL_STEP).trunc().clamp(-DIAL_STEPS_PER_FRAME, DIAL_STEPS_PER_FRAME);
    if steps != 0.0 {
        state.dial_drag -= steps * DIAL_STEP;
        state.hub.panel_input(PanelInput::Dial { steps: steps as i8 });
        state.dial_turn += steps as i32;
    }
}

/// Edit knob `knob` (0..8, the panel's knob `knob + 1`). Dragging up or right, or scrolling up, turns
/// it up; the value is 0..=127 and a packet is sent only when it changes.
#[allow(clippy::cast_possible_truncation, reason = "the knob index is below KNOB_COUNT, which fits in u8")]
pub(crate) fn turn_knob(ui: &mut egui::Ui, state: &mut State, knob: usize, response: &egui::Response) {
    if response.dragged() {
        let d = response.drag_delta();
        state.knob_drag[knob] += d.x - d.y;
    }
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        state.knob_drag[knob] += scroll.y;
    }
    if response.drag_stopped() {
        state.knob_drag[knob] = 0.0;
    }
    let steps = (state.knob_drag[knob] / KNOB_STEP).trunc().clamp(-64.0, 64.0);
    if steps != 0.0 {
        state.knob_drag[knob] -= steps * KNOB_STEP;
        let value = knob_after(state.knobs[knob], steps as i32);
        if value != state.knobs[knob] {
            state.knobs[knob] = value;
            state.hub.panel_input(PanelInput::Knob { knob: knob as u8, value });
        }
    }
}

/// The knob value `steps` steps from `value`, kept to the 7-bit range.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=KNOB_MAX before the cast")]
fn knob_after(value: u8, steps: i32) -> u8 {
    (i32::from(value) + steps).clamp(0, i32::from(KNOB_MAX)) as u8
}

/// The frame of the SETUP and BANK popovers: an elevated panel with a hairline edge and a shadow.
fn popover_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::ELEVATED)
        .stroke(egui::Stroke::new(1.0_f32, theme::HAIRLINE_HI))
        .corner_radius(6)
        .inner_margin(18)
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(160) })
}

/// The popovers' look, set on their own Ui so the rest of the editor keeps its style.
fn popover_style(ui: &mut egui::Ui) {
    let body = theme::font_ui(ui.painter(), 12.0);
    let button = theme::font_ui(ui.painter(), 11.0);
    let small = theme::font_ui(ui.painter(), 10.0);
    let style = ui.style_mut();
    style.text_styles.insert(egui::TextStyle::Body, body);
    style.text_styles.insert(egui::TextStyle::Button, button);
    style.text_styles.insert(egui::TextStyle::Small, small);
    let visuals = &mut style.visuals;
    visuals.extreme_bg_color = theme::VOID;
    visuals.selection.bg_fill = theme::ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, theme::INK);
    visuals.text_cursor.stroke = egui::Stroke::new(1.5_f32, theme::ACCENT);
    visuals.slider_trailing_fill = true;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    let rest = &mut visuals.widgets.inactive;
    rest.bg_fill = theme::TRACK;
    rest.weak_bg_fill = theme::TRACK;
    rest.bg_stroke = egui::Stroke::new(1.0_f32, theme::HAIRLINE_HI);
    rest.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    rest.corner_radius = egui::CornerRadius::same(4);
    let hot = &mut visuals.widgets.hovered;
    hot.bg_fill = theme::HOVER;
    hot.weak_bg_fill = theme::HOVER;
    hot.bg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    hot.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    hot.corner_radius = egui::CornerRadius::same(4);
    let pressed = &mut visuals.widgets.active;
    pressed.bg_fill = theme::HOVER;
    pressed.weak_bg_fill = theme::HOVER;
    pressed.bg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    pressed.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    pressed.corner_radius = egui::CornerRadius::same(4);
}

/// A popover header: the title in spaced caps at the left and a close cross at the right. Returns
/// `true` when the cross is clicked.
fn popover_header(ui: &mut egui::Ui, title: &str) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    let close = Rect::from_center_size(Pos2::new(rect.right() - 8.0, rect.center().y), Vec2::splat(20.0));
    let response = ui.interact(close, ui.id().with(("popover_close", title)), Sense::click());
    let painter = ui.painter();
    let _ = kit::spaced_label(painter, Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, title, 11.0, 1.5, theme::INK);
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    let c = close.center();
    let r = 4.5;
    painter.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], egui::Stroke::new(1.2_f32, color));
    painter.line_segment([c + Vec2::new(r, -r), c + Vec2::new(-r, r)], egui::Stroke::new(1.2_f32, color));
    response.clicked()
}

/// A 1 px hairline across the popover, with 12 pt above and below.
fn rule(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::HAIRLINE);
    ui.add_space(12.0);
}

/// A SETUP row: the section name in spaced caps in the label column, the controls to its right.
fn row(ui: &mut egui::Ui, name: &str, controls: impl FnOnce(&mut egui::Ui)) {
    let top = ui.cursor().top();
    let left = ui.cursor().left();
    ui.horizontal_top(|ui| {
        ui.add_space(LABEL_WIDTH + ROW_GAP - ui.spacing().item_spacing.x);
        ui.vertical(|ui| {
            ui.set_width(CONTROL_WIDTH);
            controls(ui);
        });
    });
    let _ = kit::spaced_label(ui.painter(), Pos2::new(left, top + 5.0), Align2::LEFT_TOP, name, 9.0, 1.2, theme::INK_MUTED);
}

/// Width of an outline button for `label`: its spaced caps caption and the padding round it.
#[allow(clippy::cast_precision_loss, reason = "a caption is a few dozen characters at most")]
fn outline_width(painter: &egui::Painter, label: &str) -> f32 {
    let font = skin::geist_mono(painter, 9.0);
    kit::text_width(painter, &font, label) + label.chars().count().saturating_sub(1) as f32 + 24.0
}

/// An outline capsule button with a spaced caps caption. Returns `true` when clicked.
fn outline_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    let size = Vec2::new(outline_width(ui.painter(), label), 20.0);
    let (rect, response) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let hot = enabled && response.hovered();
    let painter = ui.painter();
    let stroke = if hot { theme::INK_SEC } else { theme::HAIRLINE_HI };
    painter.rect_stroke(rect, egui::CornerRadius::same(10), egui::Stroke::new(1.0_f32, stroke), egui::StrokeKind::Inside);
    let color = if !enabled {
        theme::INK_MUTED
    } else if hot {
        theme::INK
    } else {
        theme::INK_SEC
    };
    let _ = kit::spaced_label(painter, rect.center(), Align2::CENTER_CENTER, label, 9.0, 1.0, color);
    enabled && response.clicked()
}

/// A segment selector in the control column. Returns the index of an option newly picked.
fn segment_row(ui: &mut egui::Ui, id_salt: &str, labels: &[String], selected: usize) -> Option<usize> {
    let options: Vec<&str> = labels.iter().map(String::as_str).collect();
    let size = if kit::segment_width(ui.painter(), &options, 10.0) <= CONTROL_WIDTH { 10.0 } else { 9.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(CONTROL_WIDTH, 20.0), Sense::hover());
    kit::segment(ui, id_salt, rect.left_center(), &options, selected, size)
}

/// One engine readout: a spaced caption above the value. The hover text, if any, shows on the value.
fn readout(ui: &mut egui::Ui, caption: &str, value: &str, hover: Option<String>) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
    let painter = ui.painter();
    let _ = kit::spaced_label(painter, rect.left_top(), Align2::LEFT_TOP, caption, 8.0, 1.2, theme::INK_MUTED);
    painter.text(rect.left_top() + Vec2::new(0.0, 13.0), Align2::LEFT_TOP, value, skin::geist_mono(painter, 13.0), theme::INK);
    if let Some(hover) = hover {
        response.on_hover_text(hover);
    }
}

/// The SETUP popover: the package, the V-Card, skin and backlight, the engine's numbers and the
/// analog channels.
fn setup_window(ctx: &egui::Context, state: &mut State, snap: &Snapshot) {
    let mut open = state.setup_open;
    egui::Window::new("Setup")
        .title_bar(false)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .frame(popover_frame())
        .constrain_to(ctx.screen_rect())
        .default_height(ctx.screen_rect().height() - SETUP_TOP)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, SETUP_TOP))
        .show(ctx, |ui| {
            popover_style(ui);
            ui.set_width(POPOVER_WIDTH);
            setup_contents(ui, state, snap);
        });
    state.setup_open = state.setup_open && open;
}

/// The PACKAGE row: the file name and CHOOSE.
fn package_section(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    row(ui, "PACKAGE", |ui| {
        ui.allocate_ui_with_layout(Vec2::new(CONTROL_WIDTH, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            let picking = lock_pick(state).is_some();
            let label = if picking { "CHOOSING\u{2026}" } else { "CHOOSE\u{2026}" };
            let name = snap.package.as_deref().and_then(Path::file_name).map_or_else(
                || "No package chosen".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let font = theme::font_ui(ui.painter(), 12.0);
            let room = CONTROL_WIDTH - outline_width(ui.painter(), label) - 10.0;
            let shown = kit::ellipsize(ui.painter(), &font, &name, room);
            let width = kit::text_width(ui.painter(), &font, &shown);
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
            ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, &shown, font, theme::INK);
            if let Some(path) = &snap.package {
                response.on_hover_text(path.display().to_string());
            }
            ui.add_space(10.0);
            if outline_button(ui, label, !picking) {
                start_choose_package(state);
            }
        });
    });
}

/// The ENGINE row: speed, CPU load, dropouts and latency.
fn engine_section(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let ready = matches!(snap.status, Some(Status::Ready { .. }));
    let speed = match state.speed.filter(|_| ready) {
        Some(s) => format!("{s:.2}\u{00D7}"),
        None => "\u{2013}".into(),
    };
    let load = match state.cpu_load.filter(|_| ready) {
        Some(l) => format!("{:.0}%", l * 100.0),
        None => "\u{2013}".into(),
    };
    let (dropouts, frames) = snap.stats.map_or((0, 0), |s| (s.underrun_calls, s.underrun_frames));
    let latency = format!("{:.1} ms", state.hub.latency_ms());
    row(ui, "ENGINE", |ui| {
        ui.columns(4, |cols| {
            readout(&mut cols[0], "SPEED", &speed, None);
            readout(&mut cols[1], "CPU", &load, None);
            readout(&mut cols[2], "DROPOUTS", &dropouts.to_string(), Some(format!("{frames} frames")));
            readout(&mut cols[3], "LATENCY", &latency, None);
        });
    });
}

/// The UPDATES row: the daily check's setting, and what the last check found. A newer release
/// shows its tag and a DOWNLOAD button that opens the release page in the browser.
fn update_section(ui: &mut egui::Ui) {
    let status = crate::update::status();
    let current = env!("CARGO_PKG_VERSION");
    row(ui, "UPDATES", |ui| {
        let selected = usize::from(status == crate::update::Status::Off);
        if let Some(i) = segment_row(ui, "updates", &["DAILY".into(), "OFF".into()], selected) {
            crate::update::set_enabled(i == 0);
        }
        ui.add_space(4.0);
        match &status {
            crate::update::Status::Available(release) => {
                ui.horizontal(|ui| {
                    let text = format!("{} is out (you have v{current})", release.tag);
                    ui.label(RichText::new(text).font(theme::font_ui(ui.painter(), 12.0)).color(theme::ACCENT));
                    ui.add_space(8.0);
                    if outline_button(ui, "DOWNLOAD", true) {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(release.url.clone()));
                    }
                });
            }
            other => {
                let (text, colour) = match other {
                    crate::update::Status::Idle => ("Not checked yet".to_owned(), theme::INK_SEC),
                    crate::update::Status::Off => ("Off".to_owned(), theme::INK_SEC),
                    crate::update::Status::Checking => ("Checking\u{2026}".to_owned(), theme::INK_SEC),
                    crate::update::Status::UpToDate => (format!("Up to date (v{current})"), theme::INK_SEC),
                    crate::update::Status::Failed | crate::update::Status::Available(_) => {
                        ("Couldn't reach GitHub".to_owned(), theme::INK)
                    }
                };
                ui.label(RichText::new(text).font(theme::font_ui(ui.painter(), 12.0)).color(colour));
            }
        }
    });
}

fn setup_contents(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    if popover_header(ui, "SETUP") {
        state.setup_open = false;
    }
    rule(ui);
    // The body fills the window below its header and scrolls when it is taller (the analog
    // channels open): the window's top edge sits at `SETUP_TOP`, and the frame, header and rule take
    // `SETUP_CHROME` more.
    let body_max = (ui.ctx().screen_rect().height() - SETUP_TOP - SETUP_CHROME).max(120.0);
    egui::ScrollArea::vertical().id_salt("setup_scroll").max_height(body_max).show(ui, |ui| {
        ui.set_width(POPOVER_WIDTH);
        let (text, dot) = status_pill(snap);
        status_line(ui, &text, dot);
        if let Some(note) = state.hub.restore_note() {
            ui.add_space(6.0);
            ui.label(RichText::new(note).font(theme::font_ui(ui.painter(), 11.0)).color(theme::INK_SEC));
        } else if let n @ 1.. = state.hub.saved.unused_kept() {
            let note = format!(
                "{n} earlier saved state{} the engine could not use {} kept in the project file.",
                if n == 1 { "" } else { "s" },
                if n == 1 { "is" } else { "are" }
            );
            ui.add_space(6.0);
            ui.label(RichText::new(note).font(theme::font_ui(ui.painter(), 11.0)).color(theme::INK_SEC));
        }
        rule(ui);

        package_section(ui, state, snap);
        rule(ui);

        row(ui, "V-CARD", |ui| {
            let before = state.card;
            let labels: Vec<String> = CardMode::ALL.iter().map(|card| card.label().to_uppercase()).collect();
            let selected = CardMode::ALL.iter().position(|&card| card == state.card).unwrap_or(0);
            if let Some(i) = segment_row(ui, "card", &labels, selected) {
                state.card = CardMode::ALL[i];
            }
            if state.card != before {
                if let Ok(mut saved) = state.params.card.lock() {
                    state.card.name().clone_into(&mut saved);
                }
                state.native_ui.reset();
                state.card_ui.reset();
                state.lcd_shown.clear();
                state.hub.set_card(state.card);
            }
        });
        ui.add_space(10.0);

        patches_row(ui, state);
        ui.add_space(10.0);

        row(ui, "SKIN", |ui| {
            let labels: Vec<String> = SkinMode::ALL.iter().map(|mode| mode.label().to_uppercase()).collect();
            let selected = SkinMode::ALL.iter().position(|&mode| mode == state.skin).unwrap_or(0);
            if let Some(i) = segment_row(ui, "skin", &labels, selected) {
                set_skin_mode(state, SkinMode::ALL[i]);
            }
        });
        ui.add_space(10.0);

        row(ui, "BACKLIGHT", |ui| {
            const COLOURS: [Backlight; 3] = [Backlight::Red, Backlight::Amber, Backlight::Green];
            let before = state.backlight;
            let labels: Vec<String> = COLOURS.iter().map(|colour| colour.name().to_uppercase()).collect();
            let selected = COLOURS.iter().position(|&colour| colour == state.backlight).unwrap_or(0);
            if let Some(i) = segment_row(ui, "backlight", &labels, selected) {
                state.backlight = COLOURS[i];
            }
            if state.backlight != before
                && let Ok(mut saved) = state.params.backlight.lock()
            {
                state.backlight.name().clone_into(&mut saved);
            }
        });
        ui.add_space(10.0);

        row(ui, "DAW SYNC", |ui| {
            let on = daw_sync_on(&state.params);
            let labels = ["ON".to_owned(), "OFF".to_owned()];
            if let Some(i) = segment_row(ui, "daw_sync", &labels, usize::from(!on))
                && let Ok(mut saved) = state.params.daw_sync.lock()
            {
                (if i == 0 { "on" } else { "off" }).clone_into(&mut saved);
            }
        });
        ui.add_space(10.0);

        update_section(ui);
        rule(ui);

        row(ui, "BUFFER", |ui| {
            let labels: Vec<String> = Buffer::ALL.iter().map(|b| b.name().to_uppercase()).collect();
            let selected = Buffer::ALL.iter().position(|&b| b == state.params.buffer.get()).unwrap_or(0);
            if let Some(i) = segment_row(ui, "buffer", &labels, selected) {
                state.params.buffer.choose(Buffer::ALL[i]);
            }
        });
        ui.add_space(10.0);

        engine_section(ui, state, snap);
        rule(ui);
        adc_section(ui, state);
    });
}

/// Whether DAW SYNC is on: the saved setting, on unless it says `off`.
fn daw_sync_on(params: &VxtParams) -> bool {
    params.daw_sync.lock().map_or(true, |name| name.as_str() != "off")
}

/// The BANK popover: BANK down and up, and NUM 1 to 10 (the palette keys).
fn bank_window(ctx: &egui::Context, state: &mut State) {
    let mut open = state.bank_open;
    egui::Window::new("Bank")
        .title_bar(false)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .frame(popover_frame())
        .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-20.0, -20.0))
        .show(ctx, |ui| {
            popover_style(ui);
            ui.set_width(BANK_WIDTH);
            if popover_header(ui, "BANK") {
                state.bank_open = false;
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                popover_switch(ui, state, "BANK \u{25BC}", Switch::BankDown, "BANK down: bank down by 10 patches.");
                popover_switch(ui, state, "BANK \u{25B2}", Switch::BankUp, "BANK up: bank up by 10 patches.");
            });
            ui.add_space(8.0);
            let caption = RichText::new("NUM 1 TO 10 (PALETTE PAGE)").font(theme::font_ui(ui.painter(), 10.0)).color(theme::INK_SEC);
            ui.label(caption);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (i, switch) in NUM_SWITCHES.into_iter().enumerate() {
                    let label = if i == 9 { "0".to_owned() } else { (i + 1).to_string() };
                    popover_switch(ui, state, &label, switch, "Loads the patch shown on this tile of the PALETTE page.");
                }
            });
        });
    state.bank_open = state.bank_open && open;
}

/// A popover key that sends a switch while it is held.
fn popover_switch(ui: &mut egui::Ui, state: &mut State, label: &str, switch: Switch, hint: &str) {
    let response = ui.add(egui::Button::new(label).min_size(Vec2::new(56.0, 30.0)));
    sync_switch(state, switch, response.is_pointer_button_down_on());
    response.on_hover_text(hint);
}

/// The open flag of the analog channels. It lives in the egui context, so it is kept between frames
/// and the preview can open the section.
const ADC_OPEN_ID: &str = "setup_adc_open";

/// The analog channels, collapsed by default. A heading row opens and closes them; each slider sends
/// its value to the panel model.
fn adc_section(ui: &mut egui::Ui, state: &mut State) {
    let open_id = egui::Id::new(ADC_OPEN_ID);
    let was_open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(POPOVER_WIDTH, 22.0), Sense::click());
    let open = was_open != response.clicked();
    ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
    if open && !was_open {
        // Opening the section brings it into view in the scrolling body.
        ui.scroll_to_rect(rect, Some(egui::Align::TOP));
    }

    let painter = ui.painter().clone();
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    let _ = kit::spaced_label(
        &painter,
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        "ANALOG CHANNELS (RAW 10-BIT ADC)",
        9.0,
        1.2,
        color,
    );
    let dir = i8::from(!open);
    kit::draw_chevron(&painter, Pos2::new(rect.right() - 8.0, rect.center().y), 6.0, dir, color);
    if !open {
        return;
    }

    ui.add_space(8.0);
    let note = "Values the panel model reports to the system OS. The function of each channel is not mapped yet.";
    ui.label(RichText::new(note).font(theme::font_ui(ui.painter(), 10.0)).color(theme::INK_SEC));
    ui.add_space(8.0);
    egui::Grid::new("adc-grid").num_columns(4).spacing([10.0, 6.0]).show(ui, |ui| {
        for ch in 0..ADC_CHANNELS {
            let boot = ch == ADC_BOOT_CHANNEL;
            let caption = format!("ch {ch:02} {:>4}", state.adc[ch]);
            let caption = RichText::new(caption).font(skin::geist_mono(ui.painter(), 9.0)).color(theme::INK_SEC);
            let slider = egui::Slider::new(&mut state.adc[ch], 0..=ADC_MAX).text(caption).show_value(false);
            let response = ui.scope(|ui| {
                // The handle's radius is a fraction of the slider's height, and the height is at least
                // the Body text row, so the Body style shrinks too. Nothing else in this scope uses Body.
                let body = theme::font_ui(ui.painter(), 8.0);
                ui.spacing_mut().slider_width = 32.0;
                ui.spacing_mut().slider_rail_height = 3.0;
                ui.spacing_mut().interact_size.y = 12.0;
                let style = ui.style_mut();
                style.text_styles.insert(egui::TextStyle::Body, body);
                let visuals = &mut style.visuals;
                visuals.handle_shape = egui::style::HandleShape::Circle;
                // The rail and an idle handle share the inactive fill, so both take the ink colour.
                let ink = if boot { theme::INK_MUTED } else { theme::INK };
                for w in [&mut visuals.widgets.inactive, &mut visuals.widgets.hovered, &mut visuals.widgets.active] {
                    w.bg_fill = ink;
                    w.fg_stroke = egui::Stroke::NONE;
                }
                ui.add_enabled(!boot, slider)
            });
            let response = response.inner;
            let response = if boot {
                response.on_disabled_hover_text("Boot channel: the system OS waits for it, so it stays at 0.")
            } else {
                response
            };
            if response.changed() {
                send_analog(&state.hub, ch, state.adc[ch]);
            }
            if ch % 4 == 3 {
                ui.end_row();
            }
        }
    });
}

/// Start the package file dialog. It is asynchronous: the future is polled once per frame by
/// [`poll_choose_package`], so no nested event loop runs inside the egui draw callback (a modal
/// `NSOpenPanel` there re-enters baseview and panics with `RefCell already borrowed`).
fn start_choose_package(state: &mut State) {
    open_dialog(&state.pending_pick, || {
        Box::pin(
            rfd::AsyncFileDialog::new()
                .set_title("Choose your V-Synth XT OS package")
                .add_filter("V-Synth OS package (ZIP)", &["zip"])
                .pick_file(),
        )
    });
}

/// Open a file dialog and put its future in `slot`, to be polled once per frame. `make` builds the
/// future, so it runs where the dialog must be created.
/// On macOS the dialog is opened from the main queue after the current frame: in hosts whose app loop
/// is not a running `NSApplication` (VCV Rack), rfd falls back to a blocking `runModal`, and running it
/// inside baseview's draw callback re-enters the view, which aborts the host.
#[cfg(target_os = "macos")]
fn open_dialog<T: Send + 'static>(slot: &Arc<Mutex<Option<T>>>, make: impl FnOnce() -> T + Send + 'static) {
    let slot = Arc::clone(slot);
    dispatch2::DispatchQueue::main().exec_async(move || {
        let future = make();
        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(future);
    });
}

/// Open a file dialog and put its future in `slot`, to be polled once per frame. See the macOS version.
/// Here the future is made right away, inside the frame, because making it cannot re-enter the window:
/// on Windows rfd builds and shows the dialog on a thread of its own, with no owner window (no
/// `set_parent`), so no modal loop runs on this thread; on Linux the xdg-portal future does nothing until
/// polled and then talks to the portal (or a zenity process) over D-Bus, and the X11 baseview owns its
/// handler outright, so nothing can re-enter it.
#[cfg(not(target_os = "macos"))]
fn open_dialog<T: Send + 'static>(slot: &Arc<Mutex<Option<T>>>, make: impl FnOnce() -> T + Send + 'static) {
    let future = make();
    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(future);
}

/// The pending dialog slot. A poisoned lock still holds a valid slot, so its contents are used.
fn lock_pick(state: &State) -> std::sync::MutexGuard<'_, Option<PickFuture>> {
    state.pending_pick.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Poll the open file dialog without blocking. A finished dialog with a choice applies it.
/// While the dialog is open the frame is asked to repaint, so the poll keeps running.
fn poll_choose_package(ctx: &egui::Context, state: &mut State) {
    let mut slot = lock_pick(state);
    let Some(future) = slot.as_mut() else {
        return;
    };
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(picked) => {
            *slot = None;
            drop(slot);
            if let Some(handle) = picked {
                apply_package(state, handle.path());
            }
        }
        Poll::Pending => {
            drop(slot);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Save the package path in the plugin state and restart the engine on it. The path also becomes
/// the default for new instances (`config.txt`), because the state only lives in this project.
fn apply_package(state: &mut State, path: &Path) {
    if let Ok(mut saved) = state.params.package_path.lock() {
        *saved = path.to_string_lossy().into_owned();
    }
    // A tiny write on this thread, no worker, so nothing outlives the plugin's `Drop`. A failure
    // or a path the file can't hold (`#`, edge spaces) is not the user's problem: this instance
    // keeps the path in its state either way.
    if let Some(dir) = config::app_support_dir() {
        match config::save_package(&dir, path) {
            Ok(true) => {}
            Ok(false) => nih_plug::nih_log!("package path can't be stored in config.txt, kept in this instance only"),
            Err(e) => nih_plug::nih_log!("could not save the package path to config.txt: {e}"),
        }
    }
    state.hub.set_package(path);
}

/// The PATCHES row: LOAD .SYX while idle, the progress and CANCEL while a file loads, and the note
/// of the last load under them.
fn patches_row(ui: &mut egui::Ui, state: &mut State) {
    row(ui, "PATCHES", |ui| {
        if state.syx.loading {
            let (sent, total) = (state.syx.sent, state.syx.total);
            ui.allocate_ui_with_layout(Vec2::new(CONTROL_WIDTH, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let font = theme::font_ui(ui.painter(), 12.0);
                ui.label(RichText::new(format!("LOADING {sent} / {total}")).font(font).color(theme::INK));
                ui.add_space(10.0);
                if outline_button(ui, "CANCEL", true) {
                    cancel_syx(state);
                }
            });
        } else {
            ui.horizontal(|ui| {
                let picking = lock_syx_pick(state).is_some();
                let label = if picking { "CHOOSING\u{2026}" } else { "LOAD .SYX" };
                if outline_button(ui, label, !picking) {
                    start_load_syx(state);
                }
                if state.card == CardMode::VSynth {
                    patch_p00_button(ui, state);
                }
            });
        }
        if let Some((text, error)) = &state.syx.message {
            ui.add_space(4.0);
            let colour = if *error { DOT_ERROR } else { theme::INK_SEC };
            ui.label(RichText::new(text.as_str()).font(theme::font_ui(ui.painter(), 11.0)).color(colour));
        }
    });
}

/// Start the `.syx` file dialog. Like the package dialog it is polled by [`poll_syx_pick`].
fn start_load_syx(state: &mut State) {
    open_dialog(&state.pending_syx_pick, || {
        Box::pin(
            rfd::AsyncFileDialog::new()
                .set_title("Load a SysEx patch file")
                .add_filter("SysEx (.syx)", &["syx", "SYX"])
                .pick_file(),
        )
    });
}

/// The LOAD .P00 button, right of LOAD .SYX. It is disabled while its dialog is open or a load waits.
fn patch_p00_button(ui: &mut egui::Ui, state: &mut State) {
    let choosing = lock_p00_pick(state).is_some();
    let label = if choosing { "CHOOSING\u{2026}" } else { "LOAD .P00" };
    if outline_button(ui, label, !choosing && state.p00_load.is_none()) {
        start_load_p00(state);
    }
}

/// Start the `.p00` file dialog. Several files can be picked; [`poll_p00_pick`] loads them.
fn start_load_p00(state: &mut State) {
    open_dialog(&state.pending_p00_pick, || {
        Box::pin(
            rfd::AsyncFileDialog::new()
                .set_title("Load V-Synth patches (select several to load a whole project)")
                .add_filter("V-Synth patch (.p00)", &["p00", "P00"])
                .pick_files(),
        )
    });
}

/// The pending `.p00` dialog slot. A poisoned lock still holds a valid slot, so its contents are used.
fn lock_p00_pick(state: &State) -> std::sync::MutexGuard<'_, Option<PickManyFuture>> {
    state.pending_p00_pick.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Poll the open `.p00` dialog without blocking. The chosen files are read and sent.
fn poll_p00_pick(ctx: &egui::Context, state: &mut State) {
    let mut slot = lock_p00_pick(state);
    let Some(future) = slot.as_mut() else {
        return;
    };
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(picked) => {
            *slot = None;
            drop(slot);
            if let Some(files) = picked.filter(|files| !files.is_empty()) {
                let paths: Vec<&Path> = files.iter().map(rfd::FileHandle::path).collect();
                load_p00(state, &paths);
            }
        }
        Poll::Pending => {
            drop(slot);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Read the chosen `.p00` files and send the valid ones to the engine, each to the patch number in its
/// name (a later file for the same number wins). Files that fail are skipped and named in the note. When
/// none is valid, nothing is sent and the note is the first failure.
fn load_p00(state: &mut State, paths: &[&Path]) {
    let mut valid = BTreeMap::new();
    let mut skipped = 0;
    let mut first_skip = String::new();
    for path in paths {
        match read_p00(path) {
            Ok(patch) => {
                valid.insert(patch.slot, patch);
            }
            Err(text) => {
                if skipped == 0 {
                    first_skip = text;
                }
                skipped += 1;
            }
        }
    }
    let (Some(&lo), Some(&hi)) = (valid.keys().next(), valid.keys().next_back()) else {
        state.syx.message = Some((first_skip, true));
        return;
    };
    let patches: Vec<PatchFile> = valid.into_values().collect();
    // Drop a result left by an earlier load that timed out, so it is not read as this load's.
    let _ = state.hub.take_patch_load();
    if state.hub.load_patches(patches) {
        state.syx.message = None;
        state.p00_load = Some(P00Load {
            lo: lo + 1,
            hi: hi + 1,
            skipped,
            first_skip,
            samples: project_samples(paths.first().copied()),
            since: Instant::now(),
        });
    } else {
        state.syx.message = Some(("The synth is not running.".to_owned(), true));
    }
}

/// Read one `.p00` file and parse it. The error text is `"{file name}: {error}"`. A file larger than a
/// patch is refused without being read whole.
fn read_p00(path: &Path) -> Result<PatchFile, String> {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let oversized = std::fs::metadata(path).is_ok_and(|meta| meta.len() > 2 * FILE_LEN as u64);
    if oversized {
        return Err(format!("{name}: {}", P00Error::WrongSize));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{name}: {error}"))?;
    p00::parse(&name, &bytes).map_err(|error| format!("{name}: {error}"))
}

/// The `.wav` files in the project's `Wave` folder, when `first` sits in a project's `Patch` folder. Zero
/// otherwise. Patches that use these samples play the internal wave instead, so the note says so.
fn project_samples(first: Option<&Path>) -> usize {
    let Some(patch_dir) = first.and_then(Path::parent) else {
        return 0;
    };
    if !patch_dir.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Patch")) {
        return 0;
    }
    let Some(wave_dir) = patch_dir.parent().map(|project| project.join("Wave")) else {
        return 0;
    };
    std::fs::read_dir(wave_dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wav")))
            .count()
    })
}

/// Follow a running `.p00` load: its note once the engine has written the patches, or a timeout note
/// when it does not answer. Repaints every 100 ms while it waits.
fn poll_p00_load(ctx: &egui::Context, state: &mut State) {
    let Some(since) = state.p00_load.as_ref().map(|load| load.since) else {
        return;
    };
    let Some(result) = state.hub.take_patch_load() else {
        if since.elapsed() < P00_TIMEOUT {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else {
            state.p00_load = None;
            state.syx.message = Some(("The synth did not answer.".to_owned(), true));
        }
        return;
    };
    let Some(load) = state.p00_load.take() else {
        return;
    };
    let (text, error) = p00_note(&load, result);
    state.syx.message = Some((text, error));
    if matches!(result, PatchLoadResult::Loaded(_)) {
        state.syx.catalog_refresh_until = Some(Instant::now() + CATALOG_REFRESH);
    }
}

/// The note for a `.p00` load's outcome, and whether it is an error.
fn p00_note(load: &P00Load, result: PatchLoadResult) -> (String, bool) {
    match result {
        PatchLoadResult::Loaded(count) => (loaded_note(load, count), false),
        PatchLoadResult::NotVSynth => ("Switch V-CARD to V-Synth to load .p00 patches.".to_owned(), true),
        PatchLoadResult::UnknownLayout => (
            "This OS keeps its patches where the plugin does not expect them. Nothing was loaded.".to_owned(),
            true,
        ),
    }
}

/// The note after `count` patches were loaded: the numbers, any skipped files, and the project samples.
fn loaded_note(load: &P00Load, count: usize) -> String {
    let (lo, hi) = (load.lo, load.hi);
    let mut parts = vec![if count == 1 {
        format!("Loaded patch {lo:03}.")
    } else if usize::from(hi - lo) + 1 == count {
        format!("Loaded {count} patches into {lo:03}\u{2013}{hi:03}.")
    } else {
        format!("Loaded {count} patches between {lo:03} and {hi:03}.")
    }];
    if load.skipped > 0 {
        parts.push(format!("Skipped {}: {}", load.skipped, load.first_skip));
    }
    if load.samples > 0 {
        parts.push(format!(
            "This project has {} samples of its own; patches that use them play the internal waves with the same numbers.",
            load.samples
        ));
    }
    parts.join(" ")
}

/// The pending `.syx` dialog slot. A poisoned lock still holds a valid slot, so its contents are used.
fn lock_syx_pick(state: &State) -> std::sync::MutexGuard<'_, Option<PickFuture>> {
    state.pending_syx_pick.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Poll the open `.syx` dialog without blocking. A chosen file is read and sent.
fn poll_syx_pick(ctx: &egui::Context, state: &mut State) {
    let mut slot = lock_syx_pick(state);
    let Some(future) = slot.as_mut() else {
        return;
    };
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(picked) => {
            *slot = None;
            drop(slot);
            if let Some(handle) = picked {
                load_syx(state, handle.path());
            }
        }
        Poll::Pending => {
            drop(slot);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Read a chosen `.syx` file and queue its messages to the engine. A file for another card than the
/// one selected is refused with a note, and nothing is sent.
fn load_syx(state: &mut State, path: &Path) {
    let loaded = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| syx::split(&bytes).map_err(|error| error.to_string()));
    let messages = match loaded {
        Ok(messages) => messages,
        Err(error) => {
            state.syx.message = Some((error, true));
            return;
        }
    };
    let target = syx::target(&messages);
    if let Some(card) = target.card()
        && card != state.card
    {
        let text = format!("This file holds {} data. Switch V-CARD to {} to load it.", target.label(), card.label());
        state.syx.message = Some((text, true));
        return;
    }
    let total = u64::try_from(messages.len()).unwrap_or(u64::MAX);
    if state.hub.send_sysex_file(messages) {
        state.syx = SyxLoad { total, loading: true, ..SyxLoad::default() };
    } else {
        state.syx.message = Some(("The synth is not running.".to_owned(), true));
    }
}

/// Stop a load: the engine drops the messages still waiting. The note reports how many were sent.
fn cancel_syx(state: &mut State) {
    let remaining = state.hub.sysex_file_remaining().min(state.syx.total);
    state.syx.sent = state.syx.total - remaining;
    state.syx.cancelled = true;
    state.hub.cancel_sysex_file();
}

/// Follow a running `.syx` load: its progress while it runs (repainting every 100 ms), its note when
/// the last message has started on the wire, and the synth catalog the V-Synth re-reads after it.
fn poll_syx_load(ctx: &egui::Context, state: &mut State) {
    if state.syx.loading {
        let remaining = state.hub.sysex_file_remaining();
        if remaining == 0 {
            let total = state.syx.total;
            state.syx.loading = false;
            state.syx.message = Some(if state.syx.cancelled {
                (format!("Cancelled after {} of {total}.", state.syx.sent), false)
            } else {
                state.syx.sent = total;
                (format!("Sent {total} messages."), false)
            });
            state.syx.cancelled = false;
            if state.card == CardMode::VSynth {
                state.syx.catalog_refresh_until = Some(Instant::now() + CATALOG_REFRESH);
            }
        } else {
            state.syx.sent = state.syx.total - remaining.min(state.syx.total);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
    if let Some(until) = state.syx.catalog_refresh_until {
        if Instant::now() >= until {
            state.syx.catalog_refresh_until = None;
        } else if let Some(catalog) = state.hub.synth_catalog()
            && !state.catalog.as_ref().is_some_and(|held| Arc::ptr_eq(held, &catalog))
        {
            state.catalog = Some(catalog);
        }
    }
}

/// Wraps the egui editor so the engine publishes its framebuffer only while a window is open, and
/// pins the window to the persisted skin's panel size.
pub struct Monitor {
    inner: Box<dyn Editor>,
    hub: Arc<Hub>,
    params: Arc<VxtParams>,
}

impl Monitor {
    #[must_use]
    pub fn new(inner: Box<dyn Editor>, hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        Self { inner, hub, params }
    }
}

impl Editor for Monitor {
    fn spawn(&self, parent: ParentWindowHandle, context: Arc<dyn GuiContext>) -> Box<dyn Any + Send> {
        // The window opens at the size the inner editor reads from its state, so pin that first.
        crate::pin_editor_size(&self.params.editor_state, crate::persisted_skin(&self.params));
        let window = self.inner.spawn(parent, context);
        self.hub.set_framebuffer_wanted(true);
        Box::new(OpenWindow { _window: window, hub: Arc::clone(&self.hub) })
    }

    /// The panel's size for the current skin, in logical points: the requested size while the host
    /// is being asked to resize, the pinned size otherwise. A host asks for it before `spawn`, so
    /// the persisted size is pinned here too (as `spawn` does), unless the window is open: then
    /// the size is the open window's, and is left alone.
    fn size(&self) -> (u32, u32) {
        if !self.params.editor_state.is_open() {
            crate::pin_editor_size(&self.params.editor_state, crate::persisted_skin(&self.params));
        }
        self.inner.size()
    }

    /// On macOS the system scales the window, so the host's scale factor is refused: a stored
    /// factor would make the window open at a multiple of the panel's size. Elsewhere it is passed
    /// on, and the window and the host both use physical pixels as the editor describes.
    fn set_scale_factor(&self, factor: f32) -> bool {
        if cfg!(target_os = "macos") {
            return false;
        }
        self.inner.set_scale_factor(factor)
    }

    fn param_value_changed(&self, id: &str, normalized_value: f32) {
        self.inner.param_value_changed(id, normalized_value);
    }

    fn param_modulation_changed(&self, id: &str, modulation_offset: f32) {
        self.inner.param_modulation_changed(id, modulation_offset);
    }

    fn param_values_changed(&self) {
        self.inner.param_values_changed();
    }
}

/// The open window. Dropping it turns the framebuffer publishing off.
struct OpenWindow {
    _window: Box<dyn Any + Send>,
    hub: Arc<Hub>,
}

impl Drop for OpenWindow {
    fn drop(&mut self) {
        self.hub.set_framebuffer_wanted(false);
        // Closing the panel is a natural point to save: take the state now, off this thread.
        self.hub.save_soon();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        let hub = Arc::new(Hub::new());
        let params = VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            machine_state_kept: crate::state::KeptStates::new(Arc::clone(&hub)),
        };
        State::new(hub, Arc::new(params))
    }

    /// Issue #2: on macOS the dialog must not be created inside the frame (`make` would attach a sheet
    /// or run `runModal` inside baseview's draw callback). `make` goes to the main queue and never runs
    /// during `open_dialog`, so the slot is still empty when it returns.
    #[cfg(target_os = "macos")]
    #[test]
    fn open_dialog_does_not_make_the_dialog_inside_the_frame_on_macos() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, Ordering};

        thread_local! {
            /// True on this thread while `open_dialog` runs.
            static IN_CALL: Cell<bool> = const { Cell::new(false) };
        }
        let made_inside = Arc::new(AtomicBool::new(false));
        let slot: Arc<Mutex<Option<u32>>> = Arc::default();
        let flag = Arc::clone(&made_inside);
        IN_CALL.set(true);
        open_dialog(&slot, move || {
            flag.store(IN_CALL.get(), Ordering::SeqCst);
            1
        });
        IN_CALL.set(false);
        assert!(!made_inside.load(Ordering::SeqCst), "make ran inside open_dialog");
        // The test harness never runs the main queue, so the block is still waiting.
        assert!(slot.lock().unwrap().is_none());
    }

    /// Off macOS, making the dialog cannot re-enter the window (see `open_dialog`), so it is made
    /// right away and the slot is filled when `open_dialog` returns.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn open_dialog_makes_the_dialog_right_away_off_macos() {
        let slot: Arc<Mutex<Option<u32>>> = Arc::default();
        open_dialog(&slot, || 1);
        assert_eq!(*slot.lock().unwrap(), Some(1));
    }

    /// An inner editor that reports its state's size, as `nih_plug_egui` does with no resize pending.
    struct ReportsState(Arc<nih_plug_egui::EguiState>);

    impl Editor for ReportsState {
        fn spawn(&self, _: ParentWindowHandle, _: Arc<dyn GuiContext>) -> Box<dyn std::any::Any + Send> {
            Box::new(())
        }
        fn size(&self) -> (u32, u32) {
            self.0.size()
        }
        fn set_scale_factor(&self, _: f32) -> bool {
            true
        }
        fn param_value_changed(&self, _: &str, _: f32) {}
        fn param_modulation_changed(&self, _: &str, _: f32) {}
        fn param_values_changed(&self) {}
    }

    /// A monitor over an editor whose persisted size is `size`, for an unset (HD) skin.
    fn monitor_with_size(size: (u32, u32)) -> Monitor {
        let hub = Arc::new(Hub::new());
        let params = Arc::new(VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(size.0, size.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            machine_state_kept: crate::state::KeptStates::new(Arc::clone(&hub)),
        });
        let inner = ReportsState(Arc::clone(&params.editor_state));
        Monitor::new(Box::new(inner), hub, params)
    }

    #[test]
    fn a_host_asking_for_the_size_before_spawn_gets_the_pinned_size() {
        // A project saved by an older build (1040 x 606) opens at the HD skin's default size.
        let monitor = monitor_with_size((1040, 606));
        assert_eq!(monitor.size(), crate::default_editor_size(crate::skin::layout::SkinMode::Hd));
        // A saved size that is the skin's panel at a scale in range is kept.
        let kept = crate::window_scale::scaled_size(crate::EDITOR_SIZE, 1.5);
        assert_eq!(monitor_with_size(kept).size(), kept);
    }

    #[test]
    fn knob_values_step_and_stop_at_the_ends_of_the_range() {
        assert_eq!(knob_after(64, 1), 65);
        assert_eq!(knob_after(64, -3), 61);
        assert_eq!(knob_after(126, 5), KNOB_MAX);
        assert_eq!(knob_after(2, -9), 0);
        assert_eq!(knob_after(KNOB_START, 0), KNOB_START);
    }

    #[test]
    fn dimple_turns_twelve_degrees_per_detent() {
        assert!(dimple_degrees(0).abs() < 1e-6);
        assert!((dimple_degrees(1) - 12.0).abs() < 1e-6);
        assert!((dimple_degrees(-2) + 24.0).abs() < 1e-6);
    }

    #[test]
    fn lcd_pixels_are_rgb_from_the_framebuffer_word() {
        let mut fb = vec![0u32; LCD_WIDTH * LCD_HEIGHT];
        fb[0] = 0x00FF_8000;
        fb[LCD_WIDTH * LCD_HEIGHT - 1] = 0x0012_3456;
        let image = State::lcd_image(&fb);
        assert_eq!(image.size, [LCD_WIDTH, LCD_HEIGHT]);
        assert_eq!(image.pixels[0], Color32::from_rgb(255, 128, 0));
        assert_eq!(image.pixels[LCD_WIDTH * LCD_HEIGHT - 1], Color32::from_rgb(0x12, 0x34, 0x56));
    }

    #[test]
    fn short_framebuffer_is_padded_with_black() {
        let image = State::lcd_image(&[0x00FF_FFFF]);
        assert_eq!(image.pixels[0], Color32::WHITE);
        assert_eq!(image.pixels[1], Color32::BLACK);
        assert_eq!(image.pixels.len(), LCD_WIDTH * LCD_HEIGHT);
    }

    #[test]
    fn power_on_panel_values_match_the_model() {
        let s = state();
        assert_eq!(s.adc[ADC_BOOT_CHANNEL], 0);
        assert!(s.adc.iter().enumerate().all(|(ch, &v)| ch == ADC_BOOT_CHANNEL || v == ADC_RESET));
    }

    #[test]
    fn backlight_is_restored_from_the_saved_setting() {
        let hub = Arc::new(Hub::new());
        let card = crate::state::CardField::new(Arc::clone(&hub));
        *card.lock().expect("the card name is not poisoned") = "vc1".into();
        let params = VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new("green".into()),
            skin: std::sync::Mutex::new("lcd".into()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            card,
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            machine_state_kept: crate::state::KeptStates::new(Arc::clone(&hub)),
        };
        let s = State::new(hub, Arc::new(params));
        assert_eq!(s.backlight, Backlight::Green);
        assert_eq!(s.skin, SkinMode::Lcd);
        assert_eq!(s.card, CardMode::Vc1);
        assert_eq!(state().backlight, Backlight::Red);
        assert_eq!(state().skin, SkinMode::Hd);
        assert_eq!(state().card, CardMode::VSynth);
    }

    /// The editor is made with the plugin, before the host restores a project: opening the window
    /// takes the restored skin, backlight and card, so the skin drawn is the one the window was
    /// sized for.
    #[test]
    fn opening_the_window_takes_the_settings_the_host_restored() {
        let mut s = state();
        assert_eq!(s.skin, SkinMode::Hd);
        "lcd".clone_into(&mut s.params.skin.lock().expect("not poisoned"));
        "green".clone_into(&mut s.params.backlight.lock().expect("not poisoned"));
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| build(ctx, &mut s));
        assert_eq!(s.skin, SkinMode::Lcd);
        assert_eq!(s.backlight, Backlight::Green);
    }

    #[test]
    fn one_headless_frame_runs_and_uploads_the_panel() {
        let ctx = egui::Context::default();
        let mut s = state();
        let mut built = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            if !built {
                build(ctx, &mut s);
                built = true;
            }
            draw(ctx, &mut s);
        });
        // No engine runs in this test, so the LCD keeps the black texture that `build` made.
        let lcd = s.lcd.as_ref().expect("build creates the LCD texture");
        assert_eq!(lcd.size(), [LCD_WIDTH, LCD_HEIGHT]);
        assert!(s.lcd_shown.is_empty());
    }

    #[test]
    fn pill_text_for_a_missing_package_and_errors() {
        let none = Snapshot { package: None, status: None, error: None, stats: None, old_state_kept: false };
        assert_eq!(status_pill(&none).0, "No package");
        let failed = Snapshot {
            package: None,
            status: Some(Status::Failed("bad zip".into())),
            error: None,
            stats: None,
            old_state_kept: false,
        };
        assert_eq!(status_pill(&failed).0, "Error: bad zip");
        let booting = Snapshot {
            package: None,
            status: Some(Status::Booting { percent: 42.4 }),
            error: None,
            stats: None,
            old_state_kept: false,
        };
        assert_eq!(status_pill(&booting).0, "Booting 42%");
    }

    /// A `.p00`-shaped file of `len` bytes with the header fields `p00::parse` checks.
    fn p00_bytes(len: usize) -> Vec<u8> {
        let mut bytes = vec![0x5A; len];
        bytes[2..6].copy_from_slice(b"SVD0");
        bytes[16..24].copy_from_slice(b"PATaKATE");
        bytes[28..32].copy_from_slice(&[0x00, 0x00, 0x14, 0xFA]);
        bytes
    }

    /// A pending load for patches `lo` to `hi` (1-based), with no skips and no samples.
    fn pending(lo: u16, hi: u16) -> P00Load {
        P00Load { lo, hi, skipped: 0, first_skip: String::new(), samples: 0, since: Instant::now() }
    }

    #[test]
    fn the_p00_note_names_the_patch_numbers() {
        assert_eq!(loaded_note(&pending(5, 5), 1), "Loaded patch 005.");
        assert_eq!(loaded_note(&pending(5, 7), 3), "Loaded 3 patches into 005\u{2013}007.");
        assert_eq!(loaded_note(&pending(5, 9), 3), "Loaded 3 patches between 005 and 009.");
    }

    #[test]
    fn the_p00_note_says_what_was_skipped_and_the_samples() {
        let load = P00Load {
            skipped: 2,
            first_skip: "Test.p00: The file name does not start with a patch number (001\u{2013}512).".into(),
            samples: 4,
            ..pending(1, 2)
        };
        let note = loaded_note(&load, 2);
        assert!(note.starts_with("Loaded 2 patches into 001\u{2013}002. Skipped 2: Test.p00: "), "{note}");
        assert!(note.ends_with("This project has 4 samples of its own; patches that use them play the internal waves with the same numbers."), "{note}");
    }

    #[test]
    fn the_p00_result_maps_to_its_note() {
        let load = pending(1, 1);
        assert_eq!(p00_note(&load, PatchLoadResult::NotVSynth), ("Switch V-CARD to V-Synth to load .p00 patches.".to_owned(), true));
        assert!(p00_note(&load, PatchLoadResult::UnknownLayout).1);
        assert_eq!(p00_note(&load, PatchLoadResult::Loaded(1)), ("Loaded patch 001.".to_owned(), false));
    }

    #[test]
    fn read_p00_names_the_file_when_it_is_refused() {
        let dir = std::env::temp_dir().join(format!("vxt-p00-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let good = dir.join("007 Test.p00");
        std::fs::write(&good, p00_bytes(FILE_LEN)).expect("write");
        let short = dir.join("008 Short.p00");
        std::fs::write(&short, p00_bytes(FILE_LEN - 1)).expect("write");
        assert_eq!(read_p00(&good).map(|patch| patch.slot), Ok(6));
        assert_eq!(read_p00(&short), Err(format!("008 Short.p00: {}", P00Error::WrongSize)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_samples_counts_the_wave_folder_of_a_patch_folder() {
        let project = std::env::temp_dir().join(format!("vxt-p00-samples-{}", std::process::id()));
        let patch_dir = project.join("Patch");
        let wave_dir = project.join("Wave");
        std::fs::create_dir_all(&patch_dir).expect("patch dir");
        std::fs::create_dir_all(&wave_dir).expect("wave dir");
        std::fs::write(wave_dir.join("kick.WAV"), b"").expect("write");
        std::fs::write(wave_dir.join("snare.wav"), b"").expect("write");
        std::fs::write(wave_dir.join("notes.txt"), b"").expect("write");
        let inside = patch_dir.join("005 Orbit.p00");
        assert_eq!(project_samples(Some(&inside)), 2);
        assert_eq!(project_samples(Some(&project.join("005 Orbit.p00"))), 0, "not in a Patch folder");
        std::fs::remove_dir_all(&project).ok();
    }

    #[test]
    fn a_p00_pick_with_no_valid_file_sends_nothing_and_notes_the_failure() {
        let mut s = state();
        let dir = std::env::temp_dir().join(format!("vxt-p00-invalid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bad = dir.join("Test.p00");
        std::fs::write(&bad, p00_bytes(FILE_LEN)).expect("write");
        load_p00(&mut s, &[bad.as_path()]);
        assert!(s.p00_load.is_none(), "nothing is pending");
        let (text, error) = s.syx.message.clone().expect("a note");
        assert!(error);
        assert_eq!(text, format!("Test.p00: {}", P00Error::NoNumber));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Renders the SETUP window over the HD screen size, closed analog section and open, to
    /// `$NATIVE_UI_OUT/setup.png` and `$NATIVE_UI_OUT/setup_adc.png` for visual inspection.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "preview sizes are small")]
    fn render_setup_preview() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no setup previews written");
            return;
        };
        let out_dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&out_dir).expect("create preview directory");
        let size = Vec2::new(crate::EDITOR_SIZE.0 as f32, crate::EDITOR_SIZE.1 as f32);
        let snap = Snapshot {
            package: Some(std::path::PathBuf::from("/Users/example/Downloads/V-Synth XT OS 1.2.zip")),
            status: Some(Status::Ready { from_cache: true, elapsed: Duration::from_millis(900) }),
            error: None,
            stats: None,
            old_state_kept: false,
        };
        let mut state = state();
        state.setup_open = true;
        state.speed = Some(1.0);
        state.cpu_load = Some(0.42);

        // A release one patch above this build, for the UPDATES row's DOWNLOAD line.
        let [major, minor, patch] = crate::update::current();
        let newer = crate::update::Status::Available(crate::update::Release {
            version: [major, minor, patch + 1],
            tag: format!("v{major}.{minor}.{}", patch + 1),
            url: "https://github.com/zerosize-audio/vxt/releases/latest".into(),
        });

        // The analog channels open on a taller canvas, so the section shows whole (in the plugin's
        // 480 pt window it scrolls).
        for (name, adc_open, canvas, status) in [
            ("setup.png", false, size, crate::update::Status::Idle),
            ("setup_adc.png", true, Vec2::new(size.x, 760.0), crate::update::Status::Idle),
            ("setup_update.png", false, size, newer),
        ] {
            crate::update::set_status_for_preview(status);
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            ctx.data_mut(|d| d.insert_temp(egui::Id::new(ADC_OPEN_ID), adc_open));
            let mut atlas = crate::native_ui::tests::Atlas::default();
            let (rgba, w, h) = crate::native_ui::tests::render_view(&ctx, &mut atlas, canvas, 2.0, &mut |ui, screen| {
                ui.painter().rect_filled(screen, 0.0, theme::VOID);
                setup_window(ui.ctx(), &mut state, &snap);
            });
            crate::native_ui::tests::write_png(&out_dir.join(name), w as u32, h as u32, &rgba);
        }
    }
}
