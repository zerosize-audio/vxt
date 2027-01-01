//! The editor: the host window, wired to the engine.
//!
//! The screen is drawn in `crate::panels::hd`: the native synth UI of the V-Synth (or the VC-1 /
//! VC-2 editor) once the engine's state has arrived, and until then a loading view. This module
//! holds the state the screen reads and writes, and the helpers it shares: the screen itself, the
//! readouts, and SETUP, which is a page of the screen.
//!
//! Until the engine is ready and its editor has its state, the screen shows a loading view instead.
//! SETUP opens the package, sounds, display and engine numbers.

use std::any::Any;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use nih_plug::prelude::{Editor, GuiContext, ParamSetter, ParentWindowHandle};
use nih_plug_egui::egui::{self, Align2, Color32, Pos2, Rect, RichText, Sense, Shape, Vec2};
use crate::buffer::Buffer;
use vxt_engine::controllers::Controller;
use vxt_engine::p00::{self, P00Error, FILE_LEN};
use vxt_engine::{CardMode, PanelInput, Stats, Status, SynthCatalog, ENGINE_RATE};

use crate::config;
use crate::controller::{self, ControllerEdit};
use crate::gain::{self, Gain, GainEdit};
use crate::hub::{Hub, Snapshot};
use crate::native_ui::bg3d::{Bg3d, BgParams, BgView};
use crate::native_ui::card::CardUiState;
use crate::native_ui::{self, kit, theme, NativeAction, NativeUiState};
use zerosize_ui::metrics::{SPACE_2, SPACE_3, SPACE_4, SPACE_6};
use zerosize_ui::{settings_row, Icon, Mark, Readout, Segment, Type};
use crate::settings::Change;
use crate::skin::{self, Readouts};
use crate::VxtParams;

mod sounds;

/// The analog channels of the front-panel model (`machine::panel::ANALOG_CHANNELS`).
const ADC_CHANNELS: usize = 32;
/// The channel the system OS waits for at boot (`machine::panel::BOOT_CHANNEL`). Kept at its
/// power-on value.
const ADC_BOOT_CHANNEL: usize = 0x0B;
/// Power-on value of every other analog channel (`machine::panel`'s reset value).
const ADC_RESET: u16 = 0x200;
/// Largest 10-bit analog value.
const ADC_MAX: u16 = 0x3FF;

const BG: Color32 = Color32::from_rgb(0x17, 0x19, 0x1d);
const PANEL: Color32 = Color32::from_rgb(0x22, 0x25, 0x2b);

/// The package file dialog's future. `Send` so the editor state can cross threads.
type PickFuture = Pin<Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>>;
/// The several-file dialog's future (LOAD PROJECT lets the user pick a whole project at once).
type PickManyFuture = Pin<Box<dyn Future<Output = Option<Vec<rfd::FileHandle>>> + Send>>;

/// Editor state. Kept by the plugin's editor for as long as the plugin lives, so the controls
/// keep their values between openings.
pub struct State {
    pub(crate) hub: Arc<Hub>,
    pub(crate) params: Arc<VxtParams>,
    /// Active V-Card OS (`V-Synth 2.0`, `VC-1 D-50`, or `VC-2 Vocal Designer`), saved in plugin state.
    pub(crate) card: CardMode,
    /// Whether SETUP, the screen's page, is open.
    pub(crate) setup_open: bool,
    /// Native interactive studio synth UI state (on V-Synth 2.0).
    pub(crate) native_ui: NativeUiState,
    /// The VC-1 / VC-2 native editors' state (the card image and their pages).
    pub(crate) card_ui: CardUiState,
    /// The 3D background behind the native editors (see [`bg3d_frame`]).
    pub(crate) bg3d: Bg3d,
    /// Static 512-patch + PCM waveform catalog from the running engine.
    pub(crate) catalog: Option<Arc<SynthCatalog>>,
    /// Analog channel values the sliders show.
    pub(crate) adc: [u16; ADC_CHANNELS],
    /// Engine generation the panel state was last sent to.
    pub(crate) adc_generation: u64,
    /// Stats at the last rate sample, and the rates derived from the two.
    pub(crate) last_stats: Option<(Instant, Stats)>,
    pub(crate) speed: Option<f64>,
    pub(crate) cpu_load: Option<f64>,
    /// The JIT compile backlog's tracker, and the percent it shows while one is on screen.
    pub(crate) backlog: crate::compile_backlog::Backlog,
    pub(crate) compiling: Option<f32>,
    /// The package file dialog while it is open. Polled once per frame, never blocked on.
    pub(crate) pending_pick: Arc<Mutex<Option<PickFuture>>>,
    /// The SOUNDS tab's samples, presets, projects, PC card and reset.
    sounds: sounds::Sounds,
    /// A window scale the user settled on with the grip and asked the host for, kept for new
    /// instances once the window has it (see [`keep_settled_scale`]).
    pub(crate) settled_scale: Option<f32>,
    /// Level knob gestures made this frame, applied through the host in [`update`].
    pub(crate) gain_edits: Vec<GainEdit>,
    /// Controller gestures made this frame (the MATRIX strip), applied through the host in [`update`].
    pub(crate) controller_edits: Vec<ControllerEdit>,
    /// The output copy's read position for the HD ANALYZER page, and the buffer its reads append to.
    /// The buffer is allocated once, at the size of the copy.
    pub(crate) analyzer_cursor: u64,
    pub(crate) analyzer_scratch: Vec<[f32; 2]>,
    /// The card whose ANALYZER page the previous frame drained, or `None` when that frame drew none.
    /// A frame that drains after one that did not (or for another card) first skips the frames the
    /// copy holds, so the analysis starts from the newest.
    analyzer_drained: Option<CardMode>,
}

impl State {
    /// State for an editor of `hub`'s engine, with the panel at its power-on values.
    #[must_use]
    pub fn new(hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        let mut adc = [ADC_RESET; ADC_CHANNELS];
        adc[ADC_BOOT_CHANNEL] = 0;
        let card = saved_card(&params, &hub);
        hub.forget_analog_sent();
        let bg3d = Bg3d::new(params.bg3d.load(Ordering::Relaxed));
        Self {
            hub,
            params,
            bg3d,
            card,
            setup_open: false,
            native_ui: NativeUiState::default(),
            card_ui: CardUiState::default(),
            catalog: None,
            adc,
            adc_generation: 0,
            last_stats: None,
            speed: None,
            cpu_load: None,
            backlog: crate::compile_backlog::Backlog::default(),
            compiling: None,
            pending_pick: Arc::new(Mutex::new(None)),
            sounds: sounds::Sounds::default(),
            settled_scale: None,
            gain_edits: Vec::new(),
            controller_edits: Vec::new(),
            analyzer_cursor: 0,
            analyzer_scratch: Vec::with_capacity(crate::analyzer::tap::CAPACITY),
            analyzer_drained: None,
        }
    }

}

/// The V-Card the plugin state saves, or the engine's card when there is none (or it is unknown).
fn saved_card(params: &VxtParams, hub: &Hub) -> CardMode {
    params
        .card
        .lock()
        .ok()
        .and_then(|name| CardMode::from_name(&name))
        .unwrap_or_else(|| hub.card())
}

/// Window construction, run each time the editor opens. Takes the saved card, sets the theme and the
/// fonts, and resets the panels.
pub fn build(ctx: &egui::Context, state: &mut State) {
    // The host may have loaded a saved state since the editor was made (the editor is made with
    // the plugin, before the host restores a project): take the saved card again.
    state.card = saved_card(&state.params, &state.hub);
    // The UI kit's skin sets the widgets' colours and egui's own visuals (text fields, selection);
    // the panels keep their own grounds.
    native_ui::theme::SKIN.install(ctx);
    ctx.global_style_mut(|style| {
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = PANEL;
    });
    ctx.set_fonts(skin::fonts());
    state.native_ui.reset();
    state.card_ui.reset();
    // The state outlives the window, so the analysis last drawn may be old: the first frame drawn
    // here restarts it rather than showing the holds of the last session.
    state.analyzer_drained = None;
    // The window's context is new: the old background scene's objects went with the old one.
    state.bg3d.forget_gl();
    state.catalog = None;
}

/// Per-frame update: the host's repaint loop calls this with the window's root `Ui`.
pub fn update(ui: &mut egui::Ui, setter: &ParamSetter, state: &mut State) {
    draw(ui, state);
    gain::apply(setter, &state.params, &mut state.gain_edits);
    controller::apply(setter, &state.params, &mut state.controller_edits);
}

/// Draw one frame. Public so a test can run it without a window.
pub fn draw(ui: &mut egui::Ui, state: &mut State) {
    let ctx = &ui.ctx().clone();
    keep_settled_scale(state);
    resend_panel_state(state);
    poll_choose_package(ctx, state);
    sounds::poll(ctx, state);
    sync_from_engine(ctx, state);
    sample_rates(state);
    let snap = state.hub.snapshot();
    crate::window_scale::apply_zoom(ctx, &state.params.editor_state);

    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(BG)).show(ui, |ui| {
        // The panel at its design size, centred: the whole window unless the host left the window
        // another shape (a refused resize), when the spare space stays background.
        let area = crate::window_scale::panel_rect(ui.max_rect(), crate::editor_size());
        let mut panel_ui = ui.new_child(egui::UiBuilder::new().max_rect(area));
        panel_ui.set_clip_rect(area);
        panel(&mut panel_ui, state, &snap);
        if let Some(scale) = crate::window_scale::resize_grip(ui, &state.params.editor_state) {
            state.settled_scale = Some(scale);
        }
    });
}

/// Send the panel state to the engine when the engine has been replaced. A new engine boots with
/// the panel at power-on values, so the sliders' values are sent again.
fn resend_panel_state(state: &mut State) {
    let generation = state.hub.generation();
    if generation == state.adc_generation {
        return;
    }
    state.adc_generation = generation;
    // The new engine's state is not the old one: the loading view shows until it arrives.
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

/// Sync the engine's state into the editor, each frame: the live V-Synth state and the 512-patch
/// catalog, the card's image and names, the host's notes for the ARP recording, and the mute and
/// SysEx flags.
fn sync_from_engine(ctx: &egui::Context, state: &mut State) {
    adopt_hub_card(state);
    // Every frame: the hub call takes the slot lock and the catalog mutex only to clone an `Arc`.
    // The engine publishes a new catalog after a flow or a disk operation.
    if let Some(catalog) = state.hub.synth_catalog()
        && !state.catalog.as_ref().is_some_and(|held| Arc::ptr_eq(held, &catalog))
    {
        state.catalog = Some(catalog);
    }
    let incoming = state.hub.synth_state(state.native_ui.engine_generation);
    let pointer_down = ctx.input(|i| i.pointer.any_down());
    state.native_ui.sync_from_engine(incoming, pointer_down);
    // The answer to a save from the PATCHES page, for the screen that is of the loaded card.
    if let Some(result) = state.hub.take_patch_save() {
        if state.card == CardMode::VSynth {
            state.native_ui.patch_save_result(result, Instant::now());
        } else {
            native_ui::card::patch_save_result(&mut state.card_ui, result, Instant::now());
        }
    }
    state.native_ui.audio_muted = state.hub.mute_acknowledged();
    state.native_ui.sysex_queued = state.hub.sysex_queued();
    // The notes and controllers the host played since the last frame, for the ARP page's recording.
    state.hub.record.drain(&mut state.native_ui.rec_in.events);
    state.native_ui.rec_in.playing = state.hub.record.playing();
    state.native_ui.rec_in.beat = state.hub.record.beat();
    state.native_ui.rec_in.synced = daw_sync_on(&state.params);
    state.native_ui.rec_in.dropped = state.hub.record.dropped();
    if state.card != CardMode::VSynth {
        state.card_ui.catalog.clone_from(&state.catalog);
        let image = state.hub.card_image(state.card_ui.engine_generation).filter(|image| image.card() == state.card);
        state.card_ui.sync_from_engine(image, pointer_down);
        state.card_ui.follow_program(state.hub.card_program());
        if let Some(names) = state.hub.card_patch_names(state.card_ui.names_generation).filter(|n| n.card() == state.card) {
            state.card_ui.names_generation = names.generation;
            state.card_ui.names = Some(names);
        }
    }
    state.card_ui.audio_muted = state.hub.mute_acknowledged();
    state.card_ui.sysex_queued = state.hub.sysex_queued();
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
}

/// Speed and CPU load, sampled from the engine's counters about twice a second.
#[allow(clippy::cast_precision_loss, reason = "counters stay far below 2^52 in a session")]
fn sample_rates(state: &mut State) {
    let snap = state.hub.snapshot();
    // Only a running engine shows the backlog: while it boots, the loading screen already says
    // what it is compiling.
    if let (Some(Status::Ready { .. }), Some(counts)) = (&snap.status, snap.stats) {
        state.compiling = state.backlog.step(counts.jit_pending, counts.jit_compiled, Instant::now());
    } else {
        state.backlog.reset();
        state.compiling = None;
    }
    let Some(now_stats) = snap.stats else {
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

/// The label column of a settings row.
const LABEL_WIDTH: f32 = 200.0;
/// Status dot colours: ready, busy and error. With no package the dot is muted.
const DOT_READY: Color32 = Color32::from_rgb(0x5A, 0xA4, 0x2F);
const DOT_BUSY: Color32 = Color32::from_rgb(0xE0, 0x9A, 0x2A);
const DOT_ERROR: Color32 = Color32::from_rgb(0xE0, 0x36, 0x2A);

/// The status text and dot colour for a snapshot (shown in SETUP).
fn status_pill(snap: &Snapshot, compiling: Option<f32>) -> (String, Color32) {
    if let Some(error) = &snap.error {
        return (format!("Error: {error}"), DOT_ERROR);
    }
    match &snap.status {
        None if snap.package.is_none() => ("No package".into(), theme::INK_MUTED),
        None | Some(Status::Starting) => ("Starting".into(), DOT_BUSY),
        Some(Status::LoadingSnapshot) => ("Loading snapshot".into(), DOT_BUSY),
        Some(Status::Booting { percent }) => (format!("Booting {percent:.0}%"), DOT_BUSY),
        Some(Status::Compiling { percent }) => (format!("Compiling {percent:.0}%"), DOT_BUSY),
        Some(Status::Ready { .. }) => match compiling {
            Some(percent) => (format!("Compiling {percent:.0}%"), DOT_BUSY),
            None => ("Ready".into(), DOT_READY),
        },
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

/// The whole panel: the screen (see [`crate::panels::hd`]).
fn panel(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    crate::panels::hd::panel(ui, state, snap);
}

/// Whether the native HD editor shows this frame: the live state for the card that runs (the
/// V-Synth editor, or the VC-1 / VC-2 editor once the card's image is complete).
pub(crate) fn shows_native_ui(state: &State) -> bool {
    match state.card {
        CardMode::VSynth => state.native_ui.has_state,
        card => state.card_ui.has_state && state.card_ui.model().map(vxt_engine::card_sysex::Model::card) == Some(card),
    }
}

/// The screen inside `rect`: the native HD synth UI ([`shows_native_ui`]) once the engine's state is
/// in, and the loading view until then. Dispatches the native UI's actions.
pub(crate) fn screen_area(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, rect: Rect) {
    let use_native_hd = shows_native_ui(state);
    let engine_has_state = state.hub.has_synth_state();
    let loading = skin::loading_of(snap, state.card, use_native_hd, engine_has_state);

    // The HD ANALYZER page reads the output on each frame it is drawn live. Any other frame reads
    // nothing, and the copy stops once the last lease runs out.
    if analyzer_drains(state, loading.is_none()) {
        drain_analyzer(ui.ctx(), state);
    } else {
        state.analyzer_drained = None;
    }

    if use_native_hd {
        let engine = engine_info(state, snap);
        state.native_ui.engine = engine.clone();
        state.card_ui.engine = engine;
    }

    // While SETUP is open no picker opens on the screen around it.
    state.native_ui.overlays_locked = state.setup_open;
    let mut native_actions = Vec::new();
    // Where SETUP's page goes, when it is the screen's page, and whether it carries its own title
    // (no editor's navigation line names it).
    let mut setup_body = None;
    let mut setup_titled = false;
    // Where the XMOD page goes, when it is the screen's page.
    let mut xmod_body = None;
    match &loading {
        None if state.card == CardMode::VSynth => {
            let painted_3d = bg3d_frame(ui, state, rect);
            let (actions, body) = native_ui::draw(ui, rect, &mut state.native_ui, state.catalog.as_deref(), !painted_3d, state.setup_open);
            native_actions = actions;
            setup_body = state.setup_open.then_some(body);
            xmod_body = on_xmod(state).then_some(body);
        }
        None => {
            let painted_3d = bg3d_frame(ui, state, rect);
            let (actions, body) = native_ui::card::draw(ui, rect, &mut state.card_ui, !painted_3d, state.setup_open);
            native_actions = actions;
            setup_body = state.setup_open.then_some(body);
            xmod_body = on_xmod(state).then_some(body);
        }
        _ if state.setup_open => {
            // Over the loading view: an opaque page under the floating keys.
            free_bg3d(ui, state, rect);
            ui.painter().rect_filled(rect, egui::CornerRadius::ZERO, theme::VOID);
            setup_body = Some(crate::panels::hd::page_body(rect));
            setup_titled = true;
        }
        Some(view) => {
            free_bg3d(ui, state, rect);
            skin::draw_loading(ui.painter(), rect, view);
        }
    }
    // The feed is armed only while the HD ARP page records (and that page was drawn this frame).
    state.hub.record.set_armed(use_native_hd && state.native_ui.rec_armed());
    // The editor's actions belong to the screen it drew this frame: they go out before the page can
    // change the card.
    dispatch(state, native_actions);
    if let Some(body) = xmod_body {
        state.params.xmod.show(ui, body);
    }
    if let Some(body) = setup_body {
        setup_page(ui, state, snap, body, setup_titled);
    }
}

/// Whether the shown HD editor is on its XMOD page.
fn on_xmod(state: &State) -> bool {
    let page = match state.card {
        CardMode::VSynth => return !state.setup_open && state.native_ui.page == native_ui::Page::Xmod,
        CardMode::Vc1 => state.card_ui.vc1.page,
        CardMode::Vc2 => state.card_ui.vc2.page,
    };
    !state.setup_open && page == native_ui::card::XMOD_PAGE
}

/// SETUP's sections as the HD screen's page: a scrolling column in `body`, the width of the page.
/// `titled` puts SETUP's header and close key above them, for a page no navigation line
/// names (over the loading view).
fn setup_page(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, body: Rect, titled: bool) {
    let mut page = ui.new_child(egui::UiBuilder::new().max_rect(body));
    page.set_clip_rect(body);
    egui::ScrollArea::vertical()
        .id_salt("setup_page")
        .auto_shrink([false, false])
        .max_height(body.height())
        .show(&mut page, |ui| {
            ui.set_width(body.width());
            if titled {
                if page_header(ui, "SETUP") {
                    set_setup_open(state, false);
                }
                divider(ui);
            }
            setup_sections(ui, state, snap);
        });
}

/// Draws the 3D background over `rect` behind a native HD editor, when it is on, and returns
/// whether it painted (the editor then skips its opaque backdrop). Off, it frees the GL resources
/// it still holds. The switch is read from the parameters each frame, since another window may
/// have changed it.
fn bg3d_frame(ui: &egui::Ui, state: &mut State, rect: Rect) -> bool {
    state.bg3d.set_enabled(state.params.bg3d.load(Ordering::Relaxed));
    if !state.bg3d.is_visible() {
        free_bg3d(ui, state, rect);
        return false;
    }
    state.bg3d.set_view(bg_view(state));
    state.bg3d.set_params(BgParams {
        cutoff: native_ui::page_filter::bg_cutoff(&state.native_ui),
        ..BgParams::default()
    });
    let width = rect.width().max(1.0);
    let height = rect.height().max(1.0);
    match ui.ctx().input(|input| input.pointer.hover_pos()) {
        Some(p) => state.bg3d.set_pointer((p.x - rect.left()) / width * 2.0 - 1.0, (p.y - rect.top()) / height * 2.0 - 1.0),
        None => state.bg3d.set_pointer(0.0, 0.0),
    }
    ui.painter().add(Shape::Callback(state.bg3d.realtime_callback(rect)));
    ui.ctx().request_repaint_after(Duration::from_millis(33));
    true
}

/// Frees the 3D background's GL resources over `rect`, if it still holds any: a screen that does
/// not show it, or the background being switched off.
fn free_bg3d(ui: &egui::Ui, state: &State, rect: Rect) {
    if state.bg3d.has_gl_resources() {
        ui.painter().add(Shape::Callback(state.bg3d.release_callback(rect)));
    }
}

/// How far the output copy is leased ahead on each read, in seconds. The copy stops if the page reads
/// nothing for this long.
const ANALYZER_LEASE_S: f32 = 0.5;

/// Whether the native HD editor draws its ANALYZER page live this frame, so the output is read: the
/// editor is shown over a picture (`native_hd`), SETUP is closed, and the shown editor's page is
/// ANALYZER and live.
pub(crate) fn analyzer_drains(state: &State, native_hd: bool) -> bool {
    let (on_analyzer, live) = if state.card == CardMode::VSynth {
        (state.native_ui.page == native_ui::Page::Analyzer, state.native_ui.analyzer_page.live)
    } else {
        let page = if state.card == CardMode::Vc1 { state.card_ui.vc1.page } else { state.card_ui.vc2.page };
        (page == native_ui::card::ANALYZER_PAGE, state.card_ui.analyzer_page.live)
    };
    native_hd && !state.setup_open && on_analyzer && live
}

/// Renews the output copy's lease, then feeds the shown editor's analyzer with the frames since the
/// last read and advances it by the frame's time. The first frame after one that drained nothing (or
/// that drained another card) reads the copy once more and discards those frames, so the analysis
/// starts from the newest frame.
fn drain_analyzer(ctx: &egui::Context, state: &mut State) {
    let card = state.card;
    let analyzer = if card == CardMode::VSynth { &mut state.native_ui.analyzer } else { &mut state.card_ui.analyzer };
    let tap = &state.hub.analyzer;
    if state.analyzer_drained != Some(card) {
        tap.renew_lease(ANALYZER_LEASE_S);
        state.analyzer_scratch.clear();
        let _ = tap.read_since(&mut state.analyzer_cursor, &mut state.analyzer_scratch);
        // Going live starts the analysis afresh, not from the audio the page last saw.
        analyzer.restart();
    }
    tap.renew_lease(ANALYZER_LEASE_S);
    state.analyzer_scratch.clear();
    let read = tap.read_since(&mut state.analyzer_cursor, &mut state.analyzer_scratch);
    analyzer.feed(&state.analyzer_scratch, read);
    analyzer.advance(ctx.input(|i| i.stable_dt));
    state.analyzer_drained = Some(card);
    ctx.request_repaint_after(std::time::Duration::from_millis(33));
}

/// The page the 3D background frames: SETUP, the card editor's page, or the V-Synth editor's page.
fn bg_view(state: &State) -> BgView {
    if state.setup_open {
        return BgView::Setup;
    }
    if state.card != CardMode::VSynth {
        return BgView::Card;
    }
    match state.native_ui.page {
        native_ui::Page::Home | native_ui::Page::Analyzer => BgView::Home,
        native_ui::Page::Patches => BgView::Patches,
        native_ui::Page::Osc => BgView::Osc,
        native_ui::Page::Filter => BgView::Filter,
        native_ui::Page::Amp => BgView::Amp,
        native_ui::Page::Fx => BgView::Fx,
        native_ui::Page::Matrix | native_ui::Page::Xmod | native_ui::Page::Arp => BgView::Matrix,
    }
}

/// Carry out the native editors' actions: MIDI to the engine, SETUP and all notes off.
pub(crate) fn dispatch(state: &mut State, actions: Vec<NativeAction>) {
    for action in actions {
        match action {
            NativeAction::MidiRaw(bytes) => {
                state.hub.send_midi_raw(bytes);
            }
            NativeAction::SavePatch(save) => {
                state.hub.save_patch(save);
            }
            NativeAction::ToggleSetup => toggle_setup(state),
            NativeAction::SetSetup(open) => set_setup_open(state, open),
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
    let (led, word) = skin::state_of(snap, state.compiling);
    let r = readouts(state, snap, word);
    let light = match led {
        skin::Led::Idle => native_ui::EngineLight::Idle,
        skin::Led::Busy => native_ui::EngineLight::Busy,
        skin::Led::Ready => native_ui::EngineLight::Ready,
        skin::Led::Warn => native_ui::EngineLight::Warn,
    };
    native_ui::EngineInfo {
        light,
        summary: format!(
            "{}  ·  speed {}  ·  drop-outs {}  ·  latency {}{}",
            r.state,
            r.speed,
            r.dropouts,
            r.latency,
            if r.latency_note.is_some() { " (raised after drop-outs)" } else { "" }
        ),
        levels: [gain::level(&state.params, Gain::Input), gain::level(&state.params, Gain::Output)],
        controllers: Controller::ALL.map(|c| u8::try_from(controller::param(&state.params, c).value().clamp(0, 127)).unwrap_or(0)),
        compiling: state.compiling,
    }
}

fn keep_settled_scale(state: &mut State) {
    if let Some(scale) = state.settled_scale.take()
        && state.params.editor_state.size() == crate::window_scale::scaled_size(crate::editor_size(), scale)
    {
        state.params.settings.remember(Change::Scale(scale));
    }
}

/// The status strip's readouts for a snapshot.
pub(crate) fn readouts(state: &State, snap: &Snapshot, word: &'static str) -> Readouts {
    let ready = matches!(snap.status, Some(Status::Ready { .. }));
    let speed = match state.speed.filter(|_| ready) {
        Some(s) => format!("{s:.1}\u{00D7}"),
        None => "\u{2013}".into(),
    };
    let dropouts = snap.stats.map_or(0, |s| s.underrun_calls);
    let (latency, latency_note) = latency_readout(state.hub.latency_ms(), snap.stats.as_ref());
    Readouts { state: word, speed, dropouts: dropouts.to_string(), latency, latency_note }
}

/// The LATENCY readout for the latency reported to the host (`reported_ms`, the BUFFER setting's)
/// and the engine's counters: the latency the audio has now, and while that is more than the
/// reported one, a note on why. After drop-outs the engine keeps extra frames queued for a while,
/// and for a moment around saving the state it queues some ahead for the pause; the host is not
/// told (a latency change makes hosts restart the plugin), so they are shown here.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "a fill is a few thousand frames")]
fn latency_readout(reported_ms: f32, stats: Option<&Stats>) -> (String, Option<String>) {
    use std::fmt::Write as _;
    let extra = stats.map_or(0, |s| s.fill_live.saturating_sub(s.fill_setting));
    if extra == 0 {
        return (format!("{reported_ms:.1} ms"), None);
    }
    let ms = |frames: usize| (frames as f64 * 1000.0 / ENGINE_RATE) as f32;
    let saving = stats.map_or(0, |s| s.fill_boost).min(extra);
    let dropouts = extra - saving;
    let mut note = format!("{reported_ms:.1} ms reported to the host");
    if dropouts > 0 {
        let _ = write!(
            note,
            ", plus {:.1} ms the engine keeps queued after drop-outs. It returns to the BUFFER setting \
             once they stop: within seconds after a single drop-out, more slowly while they keep coming",
            ms(dropouts)
        );
    }
    if saving > 0 {
        let _ = write!(
            note,
            ", plus {:.1} ms queued ahead while the state is saved, so the host plays on through the \
             pause. It is gone within a second",
            ms(saving)
        );
    }
    note.push('.');
    (format!("{:.1} ms", reported_ms + ms(extra)), Some(note))
}

/// The HD page's own header, for the page no navigation line names: SETUP in tracked caps and the
/// close cross, as the kit's popover header. Returns `true` when the cross is clicked.
fn page_header(ui: &mut egui::Ui, title: &str) -> bool {
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
    let hit = Rect::from_center_size(Pos2::new(row.right() - 16.0, row.center().y), Vec2::splat(40.0));
    let response = ui.interact(hit, ui.scope_id().with("page-close"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
    let painter = ui.painter();
    zerosize_ui::paint_tracked(painter, row.left_center(), Align2::LEFT_CENTER, title, Type::CAPTION.sized(14.0), theme::INK);
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    Icon::Close.paint(painter, hit.center(), color);
    response.clicked()
}

/// A divider between settings sections: the kit's hairline, 12 pt above and below.
fn divider(ui: &mut egui::Ui) {
    ui.add_space(SPACE_3);
    zerosize_ui::rule(ui);
    ui.add_space(SPACE_3);
}

/// A section's heading: the kit's section caption, with room above and below.
fn section_heading(ui: &mut egui::Ui, title: &str) {
    ui.add_space(SPACE_4);
    ui.add(zerosize_ui::Label::section(title));
    ui.add_space(SPACE_3);
}

/// A line of prose in `colour`: the kit's body face, wrapped to the room it has.
fn prose(ui: &mut egui::Ui, text: &str, colour: Color32) {
    let font = zerosize_ui::text::resolve_in(ui.ctx(), Type::BODY.font());
    ui.add(egui::Label::new(RichText::new(text).font(font).color(colour)));
}

/// A segment selector in a settings row, the chosen option in accent. Returns the option newly
/// picked.
fn segment(ui: &mut egui::Ui, labels: &[String], selected: usize) -> Option<usize> {
    let mut picked = selected;
    let response = ui.add(Segment::new(&mut picked, labels).mark(Mark::Accent));
    response.changed().then_some(picked)
}

/// Open or close SETUP. Opening it closes every other overlay (the screen's pickers), and
/// none opens while it is open (see `NativeUiState::overlays_locked`). Closing it closes the SOUNDS
/// tab's menus, which live inside it. Pending file dialogs are left alone.
pub(crate) fn set_setup_open(state: &mut State, open: bool) {
    if open {
        state.native_ui.close_overlays();
    } else {
        state.sounds.close_menus();
    }
    state.setup_open = open;
}

/// The SETUP key: open SETUP if it is closed, close it if it is open.
pub(crate) fn toggle_setup(state: &mut State) {
    set_setup_open(state, !state.setup_open);
}

/// The PACKAGE row: the file name and CHOOSE.
fn package_section(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    settings_row(ui, "PACKAGE", LABEL_WIDTH, |ui| {
        let picking = lock_pick(state).is_some();
        let label = if picking { "CHOOSING\u{2026}" } else { "CHOOSE\u{2026}" };
        let name = snap.package.as_deref().and_then(Path::file_name).map_or_else(
            || "No package chosen".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let font = zerosize_ui::text::resolve_in(ui.ctx(), Type::BODY.font());
        let button_w = zerosize_ui::tracked_width(ui.painter(), Type::BUTTON, label) + 36.0;
        let room = ui.available_width() - button_w - SPACE_4;
        let shown = kit::ellipsize(ui.painter(), &font, &name, room);
        let width = kit::text_width(ui.painter(), &font, &shown);
        ui.horizontal(|ui| {
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, zerosize_ui::metrics::BUTTON_H), Sense::hover());
            ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, &shown, font, theme::INK);
            if let Some(path) = &snap.package {
                response.on_hover_text(path.display().to_string());
            }
            ui.add_space(SPACE_4);
            if ui.add_enabled(!picking, zerosize_ui::Button::new(label)).clicked() {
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
    let (latency, latency_note) = latency_readout(state.hub.latency_ms(), snap.stats.as_ref());
    settings_row(ui, "ENGINE", LABEL_WIDTH, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = SPACE_6;
            ui.add(Readout::new("SPEED", &speed));
            ui.add(Readout::new("CPU", &load));
            ui.add(Readout::new("DROPOUTS", &dropouts.to_string())).on_hover_text(format!("{frames} frames"));
            let shown = ui.add(Readout::new("LATENCY", &latency));
            if let Some(note) = latency_note {
                shown.on_hover_text(note);
            }
        });
    });
}

/// The SETUP settings as one list: the status line, then GENERAL, SOUNDS, DISPLAY and ENGINE, each
/// under its heading, with a divider between sections.
pub(crate) fn setup_sections(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let (text, dot) = status_pill(snap, state.compiling);
    status_line(ui, &text, dot);
    if let Some(restored) = state.hub.restore_note() {
        ui.add_space(SPACE_2);
        prose(ui, &restored, theme::INK_SEC);
    }
    divider(ui);

    section_heading(ui, "GENERAL");
    general_tab(ui, state, snap);
    divider(ui);

    section_heading(ui, "SOUNDS");
    sounds_tab(ui, state, snap);
    divider(ui);

    section_heading(ui, "DISPLAY");
    display_tab(ui, state);
    divider(ui);

    section_heading(ui, "ENGINE");
    engine_tab(ui, state, snap);
}

/// GENERAL: the package, the V-Card, DAW sync.
fn general_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    package_section(ui, state, snap);
    divider(ui);

    settings_row(ui, "V-CARD", LABEL_WIDTH, |ui| {
        let labels: Vec<String> = CardMode::ALL.iter().map(|card| card.label().to_uppercase()).collect();
        let selected = CardMode::ALL.iter().position(|&card| card == state.card).unwrap_or(0);
        if let Some(i) = segment(ui, &labels, selected) {
            choose_card(state, CardMode::ALL[i]);
        }
    });
    ui.add_space(SPACE_3);

    settings_row(ui, "DAW SYNC", LABEL_WIDTH, |ui| {
        let on = daw_sync_on(&state.params);
        let labels = ["ON".to_owned(), "OFF".to_owned()];
        if let Some(i) = segment(ui, &labels, usize::from(!on)) {
            choose_daw_sync(&state.params, i == 0);
        }
    });
}

/// DISPLAY: the 3D background.
fn display_tab(ui: &mut egui::Ui, state: &mut State) {
    settings_row(ui, "3D BACKGROUND", LABEL_WIDTH, |ui| {
        let labels = ["OFF".to_owned(), "ON".to_owned()];
        let on = state.params.bg3d.load(Ordering::Relaxed);
        if let Some(i) = segment(ui, &labels, usize::from(on)) {
            choose_bg3d(state, i == 1);
        }
    });
    ui.add_space(SPACE_3);
}

/// ENGINE: the buffer, the engine's numbers and the analog channels.
fn engine_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    settings_row(ui, "BUFFER", LABEL_WIDTH, |ui| {
        let labels: Vec<String> = Buffer::ALL.iter().map(|b| b.name().to_uppercase()).collect();
        let selected = Buffer::ALL.iter().position(|&b| b == state.params.buffer.get()).unwrap_or(0);
        if let Some(i) = segment(ui, &labels, selected) {
            choose_buffer(&state.params, Buffer::ALL[i]);
        }
    });
    ui.add_space(SPACE_3);

    engine_section(ui, state, snap);
    divider(ui);
    adc_section(ui, state);
}

/// SOUNDS: the samples, presets, projects, PC card, memory and reset.
fn sounds_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    sounds::rows(ui, state, snap);
}

/// The user's V-CARD: the editor of that card shows at once, and its name is saved with the project.
fn choose_card(state: &mut State, card: CardMode) {
    if state.card == card {
        return;
    }
    state.card = card;
    if let Ok(mut saved) = state.params.card.lock() {
        state.card.name().clone_into(&mut saved);
    }
    state.native_ui.reset();
    state.card_ui.reset();
    state.hub.set_card(state.card);
}

/// The user's 3D BACKGROUND: shown at once, kept for the instance and for new instances. Not saved
/// with the project.
fn choose_bg3d(state: &mut State, on: bool) {
    state.params.bg3d.store(on, Ordering::Relaxed);
    state.bg3d.set_enabled(on);
    state.params.settings.remember(Change::Bg3d(on));
}

/// The user's BUFFER: saved with the project, applied by the next block and kept for new instances.
fn choose_buffer(params: &VxtParams, buffer: Buffer) {
    params.buffer.choose(buffer);
    params.settings.remember(Change::Buffer(buffer));
}

/// The user's DAW SYNC: saved with the project and kept for new instances.
fn choose_daw_sync(params: &VxtParams, on: bool) {
    if let Ok(mut saved) = params.daw_sync.lock() {
        (if on { "on" } else { "off" }).clone_into(&mut saved);
    }
    params.settings.remember(Change::DawSync(on));
}

/// Whether DAW SYNC is on: the saved setting, on unless it says `off`.
fn daw_sync_on(params: &VxtParams) -> bool {
    params.daw_sync.lock().map_or(true, |name| name.as_str() != "off")
}

/// The open flag of the analog channels. It lives in the egui context, so it is kept between frames
/// and the preview can open the section.
const ADC_OPEN_ID: &str = "setup_adc_open";

/// The analog channels, collapsed by default. A heading row opens and closes them; each slider sends
/// its value to the panel model.
fn adc_section(ui: &mut egui::Ui, state: &mut State) {
    let open_id = egui::Id::unique(ADC_OPEN_ID);
    let was_open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
    let open = was_open != response.clicked();
    ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
    if open && !was_open {
        // Opening the section brings it into view in the scrolling body.
        ui.scroll_to_rect(rect, Some(egui::Align::TOP));
    }

    let painter = ui.painter().clone();
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    zerosize_ui::paint_tracked(
        &painter,
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        "ANALOG CHANNELS (RAW 10-BIT ADC)",
        Type::CAPTION,
        color,
    );
    let dir = i8::from(!open);
    kit::draw_chevron(&painter, Pos2::new(rect.right() - 12.0, rect.center().y), dir, color);
    if !open {
        return;
    }

    ui.add_space(SPACE_2);
    prose(ui, "Values the panel model reports to the system OS. The function of each channel is not mapped yet.", theme::INK_SEC);
    ui.add_space(SPACE_2);
    let caption_font = zerosize_ui::text::resolve_in(ui.ctx(), Type::SUBLABEL.font());
    egui::Grid::new("adc-grid").num_columns(4).spacing([24.0, 12.0]).show(ui, |ui| {
        for ch in 0..ADC_CHANNELS {
            let boot = ch == ADC_BOOT_CHANNEL;
            let caption = format!("ch {ch:02} {:>4}", state.adc[ch]);
            let caption = RichText::new(caption).font(caption_font.clone()).color(theme::INK_SEC);
            let slider = egui::Slider::new(&mut state.adc[ch], 0..=ADC_MAX).text(caption).show_value(false);
            let response = ui.scope(|ui| {
                // The handle's radius is a fraction of the slider's height, and the height is at least
                // the Body text row, so the Body style shrinks too. Nothing else in this scope uses Body.
                let body = zerosize_ui::text::resolve_in(ui.ctx(), Type::CAPTION.font());
                ui.spacing_mut().slider_width = 64.0;
                ui.spacing_mut().slider_rail_height = 4.0;
                ui.spacing_mut().interact_size.y = 18.0;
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
            zerosize_dialog::AsyncFileDialog::new()
                .set_title("Choose your V-Synth XT OS package")
                .add_filter("V-Synth OS package (ZIP)", &["zip"])
                .pick_file(),
        )
    });
}

/// Open a file dialog and put its future in `slot`, to be polled once per frame. `zerosize-dialog` opens
/// it from the main queue on macOS, after the frame: opening it inside baseview's draw callback
/// re-enters the view, which aborts the host.
fn open_dialog<T>(slot: &Arc<Mutex<Option<T>>>, make: impl FnOnce() -> T) {
    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(make());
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
            Ok(false) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nih_plug::nih_log!("package path can't be stored in config.txt, kept in this instance only");
                }
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nih_plug::nih_log!("could not save the package path to config.txt: {e}");
                }
            }
        }
    }
    state.hub.set_package(path);
}

/// Read one `.p00` file's body whatever its name (for a load into a slot the user picks), with the
/// errors of [`read_p00`].
fn read_p00_body(path: &Path) -> Result<Vec<u8>, String> {
    let (name, bytes) = read_p00_bytes(path)?;
    p00::parse_body(&bytes).map_err(|error| format!("{name}: {error}"))
}

/// A `.p00` file's name and bytes; a file larger than a patch is refused without being read whole.
fn read_p00_bytes(path: &Path) -> Result<(String, Vec<u8>), String> {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let oversized = std::fs::metadata(path).is_ok_and(|meta| meta.len() > 2 * FILE_LEN as u64);
    if oversized {
        return Err(format!("{name}: {}", P00Error::WrongSize));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{name}: {error}"))?;
    Ok((name, bytes))
}

/// Wraps the egui editor so the engine publishes its synth state only while a window is open, and
/// pins the window to the design's size.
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
        crate::pin_persisted_editor_size(&self.params);
        let window = self.inner.spawn(parent, context);
        self.hub.set_editor_open(true);
        Box::new(OpenWindow { _window: window, hub: Arc::clone(&self.hub) })
    }

    /// The panel's size in logical points: the requested size while the host
    /// is being asked to resize, the pinned size otherwise. A host asks for it before `spawn`, so
    /// the persisted size is pinned here too (as `spawn` does), unless the window is open: then
    /// the size is the open window's, and is left alone.
    fn size(&self) -> (u32, u32) {
        if !self.params.editor_state.is_open() {
            crate::pin_persisted_editor_size(&self.params);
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

/// The open window. Dropping it turns the synth state's publishing off.
struct OpenWindow {
    _window: Box<dyn Any + Send>,
    hub: Arc<Hub>,
}

impl Drop for OpenWindow {
    fn drop(&mut self) {
        self.hub.set_editor_open(false);
        // A closed window records nothing; the drops count starts again with the next window.
        self.hub.record.set_armed(false);
        self.hub.record.reset_dropped();
        // Closing the panel is a natural point to save: take the state now, off this thread.
        self.hub.save_soon();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latency_readout_shows_what_the_engine_added_after_drop_outs() {
        assert_eq!(latency_readout(23.5, None), ("23.5 ms".to_string(), None));
        let at_setting = Stats { fill_setting: 1024, fill_live: 1024, ..Stats::default() };
        assert_eq!(latency_readout(23.5, Some(&at_setting)), ("23.5 ms".to_string(), None));
        // 441 frames more than the setting are 10 ms at 44.1 kHz.
        let raised = Stats { fill_setting: 1024, fill_live: 1465, ..Stats::default() };
        let (text, note) = latency_readout(23.5, Some(&raised));
        assert_eq!(text, "33.5 ms");
        let note = note.expect("explained");
        assert!(note.contains("23.5 ms reported") && note.contains("10.0 ms"), "{note}");
        assert!(note.contains("drop-outs") && !note.contains("saved"), "{note}");
        // Queued ahead for a capture's pause: said so, not blamed on drop-outs.
        let saving = Stats { fill_setting: 1024, fill_live: 1465, fill_boost: 441, ..Stats::default() };
        let (text, note) = latency_readout(23.5, Some(&saving));
        assert_eq!(text, "33.5 ms");
        let note = note.expect("explained");
        assert!(note.contains("10.0 ms queued ahead while the state is saved") && !note.contains("drop-outs"), "{note}");
    }

    #[test]
    fn the_analyzer_drains_only_while_shown_and_live() {
        use crate::native_ui::card::ANALYZER_PAGE;
        use crate::native_ui::Page;
        let mut st = state();
        assert!(!analyzer_drains(&st, true), "the V-Synth editor opens on HOME");
        st.native_ui.page = Page::Analyzer;
        assert!(analyzer_drains(&st, true), "ANALYZER is shown and live");
        assert!(!analyzer_drains(&st, false), "no native picture: nothing is drawn");
        st.setup_open = true;
        assert!(!analyzer_drains(&st, true), "SETUP covers the page");
        st.setup_open = false;
        st.native_ui.analyzer_page.live = false;
        assert!(!analyzer_drains(&st, true), "a frozen page reads nothing");
        st.native_ui.analyzer_page.live = true;
        st.card = CardMode::Vc2;
        assert!(!analyzer_drains(&st, true), "VC-2 is shown on its HOME page, not ANALYZER");
        st.card_ui.vc2.page = ANALYZER_PAGE;
        assert!(analyzer_drains(&st, true), "VC-2's ANALYZER page is shown and live");
        st.card_ui.analyzer_page.live = false;
        assert!(!analyzer_drains(&st, true), "a frozen card page reads nothing");
    }

    /// `n` frames of a 1 kHz tone at `amp`, from frame `*at` on, which advances past them.
    #[allow(clippy::cast_precision_loss, reason = "test frame counts stay far below 2^24, where f32 is exact")]
    fn tone_frames(at: &mut usize, n: usize, amp: f32) -> Vec<[f32; 2]> {
        let rate = 48_000.0_f32;
        let frames = (0..n)
            .map(|i| {
                let t = (*at + i) as f32 / rate;
                let s = amp * (std::f32::consts::TAU * 1000.0 * t).sin();
                [s, s]
            })
            .collect();
        *at += n;
        frames
    }

    /// One editor frame with no audio thread: drains the output copy into the shown analyzer.
    fn drain_frame(st: &mut State) {
        let ctx = nih_plug_egui::egui::Context::default();
        let raw = nih_plug_egui::egui::RawInput { predicted_dt: 1.0 / 60.0, ..Default::default() };
        ctx.run_ui(raw, |_| drain_analyzer(&ctx, st)).drop_without_applying_deltas();
    }

    /// Going live restarts the analysis from the newest audio. The frames the copy held while the page
    /// was away are not fed, the holds and peaks of the earlier live session fall to the floor, frames
    /// written after entry reach the analyzer, and once a frame drains nothing the copy stops at the
    /// lease's end.
    #[test]
    fn going_live_restarts_the_analysis_from_the_newest_audio() {
        let mut st = state();
        st.hub.analyzer.set_rate(48_000.0);
        let mut at = 0;
        // A live session: two seconds of a loud tone, one 1/60 s block per frame.
        for _ in 0..120 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        assert!(st.native_ui.analyzer.view().hold.iter().any(|&db| db > -20.0), "the live session held the tone");

        // Away from the page no frame drains. The lease still covers the next 0.5 s the copy takes.
        st.analyzer_drained = None;
        for _ in 0..30 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
        }

        // Back on the page: the frames written meanwhile do not reach the analyzer.
        drain_frame(&mut st);
        let view = st.native_ui.analyzer.view();
        assert!(view.hold.iter().all(|&db| db < -60.0), "the holds fell to the floor on entry");
        assert!(view.curve.iter().all(|&db| db < -60.0), "the spectrum fell to the floor on entry");
        assert!(view.meters.iter().all(|m| m.peak_db < -100.0), "the meter peaks fell to the floor on entry");

        // Frames written after entry reach the analyzer.
        for _ in 0..30 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        let rms = st.native_ui.analyzer.view().meters[0].rms_db;
        assert!(rms > -20.0, "frames after entry reach the analyzer: {rms} dB");

        // Away again: the last drain renewed the lease 0.5 s ahead, so the copy takes exactly that
        // much and stops at the lease end. The block that follows the end is dropped whole, and its
        // mark sits at the end, so the reader gets an overrun and no frame from before the cut.
        st.analyzer_drained = None;
        let start = st.analyzer_cursor;
        let mut cursor = start;
        let mut out = Vec::new();
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        assert!(matches!(
            st.hub.analyzer.read_since(&mut cursor, &mut out),
            crate::analyzer::tap::Read::Overrun { .. }
        ));
        assert!(out.is_empty(), "no frame from before the lease's end");
        assert_eq!(cursor, start + 24_000, "the copy took exactly 0.5 s");
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        st.hub.analyzer.read_since(&mut cursor, &mut out);
        assert!(out.is_empty(), "a write past the lease copies nothing");
        assert_eq!(cursor, start + 24_000, "the cursor does not move past the lease's end");
    }

    /// Reopening the editor starts the analysis afresh: the window's build clears the drain flag, so
    /// the first frame after it restarts the analysis instead of showing the holds of the last session.
    #[test]
    fn reopening_the_editor_does_not_show_the_old_analysis() {
        let ctx = nih_plug_egui::egui::Context::default();
        let mut st = state();
        st.hub.analyzer.set_rate(48_000.0);
        let mut at = 0;
        for _ in 0..120 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        assert!(st.native_ui.analyzer.view().hold.iter().any(|&db| db > -20.0), "the session held the tone");

        // The editor window closes and reopens: its build runs, and no frame drains meanwhile.
        build(&ctx, &mut st);
        drain_frame(&mut st);
        let view = st.native_ui.analyzer.view();
        assert!(view.hold.iter().all(|&db| db < -60.0), "the holds of the old session fell to the floor on reopening");
        assert!(view.curve.iter().all(|&db| db < -60.0), "the spectrum of the old session fell to the floor on reopening");
    }

    pub(super) fn state() -> State {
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
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
        };
        State::new(hub, Arc::new(params))
    }

    /// SETUP opening closes the screen's wave picker; closing and opening it again brings it back
    /// only when the picker is opened again.
    #[test]
    fn opening_setup_closes_the_other_overlays() {
        let mut s = state();
        s.native_ui.picker = Some(native_ui::ActivePicker::PcmWave { osc2: false });
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        assert!(s.setup_open);
        assert_eq!(s.native_ui.picker, None, "the sample selector closed");
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        assert!(!s.setup_open);
        assert_eq!(s.native_ui.picker, None);

        s.native_ui.picker = Some(native_ui::ActivePicker::MatrixDest { slot: 2, second: true });
        toggle_setup(&mut s);
        assert!(s.setup_open && s.native_ui.picker.is_none(), "the SETUP key closes the picker too");
    }

    /// While SETUP is open the screen is drawn with its overlays locked, so no picker opens (see
    /// `native_ui::tests::no_picker_opens_while_setup_is_open`).
    #[test]
    fn while_setup_is_open_no_overlay_opens() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut s = state();
        let snap = s.hub.snapshot();
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let frame = |s: &mut State| {
            let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| screen_area(ui, s, &snap, screen));
            }).drop_without_applying_deltas();
        };
        toggle_setup(&mut s);
        frame(&mut s);
        assert!(s.native_ui.overlays_locked, "the screen is told SETUP is open");
        s.native_ui.open_picker(native_ui::ActivePicker::PcmWave { osc2: true });
        assert_eq!(s.native_ui.picker, None);

        toggle_setup(&mut s);
        frame(&mut s);
        assert!(!s.native_ui.overlays_locked);
        s.native_ui.open_picker(native_ui::ActivePicker::PcmWave { osc2: true });
        assert_eq!(s.native_ui.picker, Some(native_ui::ActivePicker::PcmWave { osc2: true }), "SETUP closed: pickers open again");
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

    /// A monitor over an editor whose persisted size is `size`.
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
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(size.0, size.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
        });
        let inner = ReportsState(Arc::clone(&params.editor_state));
        Monitor::new(Box::new(inner), hub, params)
    }

    #[test]
    fn a_host_asking_for_the_size_before_spawn_gets_the_pinned_size() {
        // A project saved by an older build (1040 x 606) opens at the default size.
        let monitor = monitor_with_size((1040, 606));
        assert_eq!(monitor.size(), crate::default_editor_size());
        // A saved size that is the design's shape at a scale in range is kept.
        let kept = crate::window_scale::scaled_size(crate::EDITOR_SIZE, 0.75);
        assert_eq!(monitor_with_size(kept).size(), kept);
    }

    /// An editor that opens again starts its panel at the power-on values and resends them to the
    /// engine: each channel's first value is its position, not a move, so the resend logs no edit.
    #[test]
    fn a_reopened_editor_resend_is_not_an_edit() {
        let first = state();
        let hub = Arc::clone(&first.hub);
        let params = Arc::clone(&first.params);
        hub.panel_input(vxt_engine::PanelInput::Analog { ch: 3, value: ADC_RESET });
        hub.panel_input(vxt_engine::PanelInput::Analog { ch: 3, value: 600 });
        let mut second = State::new(Arc::clone(&hub), params);
        // The resend runs for a new engine generation.
        second.adc_generation = hub.generation().wrapping_add(1);
        let before = hub.saved.patch_inputs();
        resend_panel_state(&mut second);
        assert_eq!(hub.saved.patch_inputs(), before, "the resend of a reopened editor is not an edit");
    }

    #[test]
    fn power_on_panel_values_match_the_model() {
        let s = state();
        assert_eq!(s.adc[ADC_BOOT_CHANNEL], 0);
        assert!(s.adc.iter().enumerate().all(|(ch, &v)| ch == ADC_BOOT_CHANNEL || v == ADC_RESET));
    }

    /// The text under `shape`, in paint order.
    fn walk_text(shape: &Shape, out: &mut String) {
        match shape {
            Shape::Text(text) => out.push_str(text.galley.text()),
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk_text(shape, out)),
            _ => {}
        }
    }

    /// The text SETUP's sections paint, in order, from a headless frame.
    fn setup_text(s: &mut State) -> String {
        let snap = Snapshot { package: None, status: None, error: None, stats: None };
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| setup_sections(ui, s, &snap));
        });
        output.textures_delta.clear();
        let mut text = String::new();
        output.shapes.iter().for_each(|clipped| walk_text(&clipped.shape, &mut text));
        text
    }

    /// The text of one headless frame over the 1280 × 960 canvas, drawn by `paint`. Two passes run, as
    /// the window does: a window is sized on its first pass and shows on the second.
    fn frame_text(s: &mut State, mut paint: impl FnMut(&mut egui::Ui, &mut State, &Snapshot)) -> String {
        let snap = s.hub.snapshot();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
            ..egui::RawInput::default()
        };
        let mut frame = |ui: &mut egui::Ui| paint(ui, s, &snap);
        ctx.run_ui(raw.clone(), &mut frame).drop_without_applying_deltas();
        let mut output = ctx.run_ui(raw, &mut frame);
        output.textures_delta.clear();
        let mut text = String::new();
        output.shapes.iter().for_each(|clipped| walk_text(&clipped.shape, &mut text));
        text
    }

    /// The window as the editor draws it: the screen, and SETUP's window over it.
    fn paint_screen(ui: &mut egui::Ui, s: &mut State, snap: &Snapshot) {
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            let screen = ui.max_rect();
            screen_area(ui, s, snap, screen);
        });
    }

    /// Opening SETUP by its own action, and a click on a page while it is open, which closes it and
    /// selects the page.
    #[test]
    fn setup_opens_and_closes_by_its_action_and_a_page_click_closes_it() {
        let mut s = state();
        dispatch(&mut s, vec![NativeAction::SetSetup(true)]);
        assert!(s.setup_open);
        dispatch(&mut s, vec![NativeAction::SetSetup(false)]);
        assert!(!s.setup_open);

        dispatch(&mut s, vec![NativeAction::SetSetup(true)]);
        let (page, action) = native_ui::nav_click(2, 9, true);
        assert_eq!(page, Some(2), "the page clicked is selected");
        dispatch(&mut s, action.into_iter().collect());
        assert!(!s.setup_open, "the page click closed SETUP");
    }

    /// SETUP is a page of the screen, over the native editor or the loading view.
    #[test]
    fn setup_is_a_page_of_the_screen() {
        let mut s = state();
        s.setup_open = true;
        let window = frame_text(&mut s, |ui, s, snap| paint_screen(ui, s, snap));
        assert!(window.contains("GENERAL") && window.contains("ENGINE"), "the sections are the page");
        assert!(setup_text(&mut s).contains("PACKAGE"), "the page lists the package row");
    }

    /// Over the loading view (no package yet) the gear opens SETUP's page, which then shows PACKAGE.
    #[test]
    fn over_the_loading_view_the_gear_shows_the_setup_page() {
        let mut s = state();
        let before = frame_text(&mut s, paint_screen);
        assert!(!before.contains("GENERAL"), "no SETUP page before the gear");
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        let after = frame_text(&mut s, paint_screen);
        assert!(after.contains("PACKAGE"), "the page shows the package row");
    }

    /// Choosing another V-CARD while the page is open keeps SETUP open.
    #[test]
    fn choosing_another_card_keeps_setup_open() {
        let mut s = state();
        s.setup_open = true;
        choose_card(&mut s, CardMode::Vc1);
        assert_eq!(s.card, CardMode::Vc1);
        assert!(s.setup_open);
    }

    #[test]
    fn setup_sections_show_the_four_headings_in_order() {
        let mut s = state();
        let text = setup_text(&mut s);
        let at: Vec<usize> = ["GENERAL", "SOUNDS", "DISPLAY", "ENGINE"]
            .into_iter()
            .map(|heading| text.find(heading).unwrap_or_else(|| panic!("{heading} is not painted")))
            .collect();
        assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "headings out of order: {at:?}");
        for row in ["PACKAGE", "3D BACKGROUND", "BUFFER"] {
            assert_eq!(text.matches(row).count(), 1, "{row} is painted once");
        }
    }

    /// The text the DISPLAY tab paints, in order, from a headless frame.
    fn display_text(s: &mut State) -> String {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| display_tab(ui, s));
        });
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    /// The DISPLAY tab offers the 3D BACKGROUND row.
    #[test]
    fn the_display_tab_offers_the_3d_background() {
        let mut s = state();
        let text = display_text(&mut s);
        assert!(text.contains("3D BACKGROUND"), "the row is offered");
        assert!(!text.contains("SKIN"), "no skin row: {text}");
    }

    /// Choosing OFF or ON in DISPLAY switches the 3D background live, and the parameter the
    /// windows read follows it.
    #[test]
    fn choosing_the_3d_background_switches_it_live() {
        let mut s = state();
        assert!(s.params.bg3d.load(Ordering::Relaxed), "on by default");
        assert!(s.bg3d.is_visible() && s.bg3d.needs_repaint());

        choose_bg3d(&mut s, false);
        assert!(!s.params.bg3d.load(Ordering::Relaxed));
        assert!(!s.bg3d.is_visible() && !s.bg3d.needs_repaint());

        choose_bg3d(&mut s, true);
        assert!(s.params.bg3d.load(Ordering::Relaxed));
        assert!(s.bg3d.is_visible() && s.bg3d.needs_repaint());
    }

    /// The background frames the SETUP page, the card editor's page or the V-Synth editor's page.
    #[test]
    fn the_3d_background_follows_the_page_on_screen() {
        let mut s = state();
        assert_eq!(bg_view(&s), BgView::Home);
        s.native_ui.page = native_ui::Page::Filter;
        assert_eq!(bg_view(&s), BgView::Filter);
        s.setup_open = true;
        assert_eq!(bg_view(&s), BgView::Setup);
        s.setup_open = false;
        s.card = CardMode::Vc1;
        assert_eq!(bg_view(&s), BgView::Card);
    }

    /// The V-Card is restored from the saved setting, and the default is the engine's card.
    #[test]
    fn the_card_is_restored_from_the_saved_setting() {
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
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card,
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            xmod: crate::xmod::Seat::default(),
            settings: crate::settings::Global::default(),
        };
        let s = State::new(hub, Arc::new(params));
        assert_eq!(s.card, CardMode::Vc1);
        assert_eq!(state().card, CardMode::VSynth);
    }

    /// A setting the user changes in SETUP is kept for new instances, key by key.
    #[test]
    fn a_user_change_writes_the_global_settings() {
        use crate::settings::{Global, Settings};
        let dir = crate::settings::tests::TempDir::new("user-change");
        let plugin = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        let s = State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let other = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));

        choose_daw_sync(&s.params, false);
        assert!(!daw_sync_on(&s.params));
        choose_buffer(&s.params, Buffer::Lowest);
        s.params.settings.remember(Change::Scale(1.25));

        let saved = Settings::load(Some(&dir.0));
        assert!(!saved.daw_sync);
        assert_eq!(saved.buffer, Buffer::Lowest);
        assert!((saved.scale - 1.25).abs() < 1e-3);

        // The next instance starts from them; one already open keeps its own.
        let next = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        assert_eq!(next.params.buffer.get(), Buffer::Lowest);
        assert_eq!(next.params.editor_state.size(), crate::window_scale::scaled_size(crate::editor_size(), 1.25));
        assert_eq!(other.params.buffer.get(), Buffer::DEFAULT);
        assert!(daw_sync_on(&other.params));
    }

    /// A resize keeps the scale the window reaches for new instances, once the host has made the
    /// window that size, and nothing when the host refuses it.
    #[test]
    fn a_resize_keeps_the_scale_the_window_reaches() {
        use crate::settings::{Global, Settings};
        use crate::window_scale::scaled_size;
        use nih_plug::params::persist::PersistentField;
        let dir = crate::settings::tests::TempDir::new("grip-scale");
        let plugin = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        let mut s = State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let host_accepts = |s: &State, size: (u32, u32)| {
            let state = Arc::into_inner(nih_plug_egui::EguiState::from_size(size.0, size.1)).expect("unshared");
            <Arc<nih_plug_egui::EguiState> as PersistentField<'_, _>>::set(&s.params.editor_state, state);
        };

        host_accepts(&s, scaled_size(crate::EDITOR_SIZE, 0.75));
        s.settled_scale = Some(0.75);
        keep_settled_scale(&mut s);
        assert!((Settings::load(Some(&dir.0)).scale - 0.75).abs() < 1e-3);
        let next = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        assert_eq!(next.params.editor_state.size(), scaled_size(crate::EDITOR_SIZE, 0.75), "a new instance opens at that size");

        // The host refuses the resize: the scale the grip settled on is not kept.
        s.settled_scale = Some(1.0);
        host_accepts(&s, scaled_size(crate::EDITOR_SIZE, 0.5));
        keep_settled_scale(&mut s);
        assert!((Settings::load(Some(&dir.0)).scale - 0.75).abs() < 1e-3, "the file keeps 0.75");
        assert!(s.settled_scale.is_none());
    }

    /// The editor is made with the plugin, before the host restores a project: opening the window
    /// takes the restored card, so the editor drawn is the one the project was saved with.
    #[test]
    fn opening_the_window_takes_the_settings_the_host_restored() {
        let mut s = state();
        assert_eq!(s.card, CardMode::VSynth);
        "vc1".clone_into(&mut s.params.card.lock().expect("not poisoned"));
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| build(&ctx, &mut s)).drop_without_applying_deltas();
        assert_eq!(s.card, CardMode::Vc1);
    }

    /// One headless frame runs with no engine: the loading view shows, and no native editor does.
    #[test]
    fn one_headless_frame_runs_and_shows_the_loading_view() {
        let ctx = egui::Context::default();
        let mut s = state();
        let mut built = false;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            if !built {
                build(&ctx, &mut s);
                built = true;
            }
            draw(ui, &mut s);
        }).drop_without_applying_deltas();
        assert!(!shows_native_ui(&s));
    }

    #[test]
    fn pill_text_for_a_missing_package_and_errors() {
        let none = Snapshot { package: None, status: None, error: None, stats: None };
        assert_eq!(status_pill(&none, None).0, "No package");
        let failed = Snapshot {
            package: None,
            status: Some(Status::Failed("bad zip".into())),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&failed, None).0, "Error: bad zip");
        let booting = Snapshot {
            package: None,
            status: Some(Status::Booting { percent: 42.4 }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&booting, None).0, "Booting 42%");
        let compiling = Snapshot {
            package: None,
            status: Some(Status::Compiling { percent: 63.4 }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&compiling, None).0, "Compiling 63%");
    }

    #[test]
    fn pill_shows_the_backlog_percent_once_the_engine_is_ready() {
        let ready = Snapshot {
            package: None,
            status: Some(Status::Ready { from_cache: true, elapsed: std::time::Duration::ZERO }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&ready, None), ("Ready".into(), DOT_READY));
        assert_eq!(status_pill(&ready, Some(42.0)), ("Compiling 42%".into(), DOT_BUSY));
    }

    /// A `.p00`-shaped file of `len` bytes with the header fields `p00::parse` checks.
    pub(super) fn p00_bytes(len: usize) -> Vec<u8> {
        let mut bytes = vec![0x5A; len];
        bytes[2..6].copy_from_slice(b"SVD0");
        bytes[16..24].copy_from_slice(b"PATaKATE");
        bytes[28..32].copy_from_slice(&[0x00, 0x00, 0x14, 0xFA]);
        bytes
    }

    /// Render the SETUP page at 1x to `$NATIVE_UI_OUT`: over the V-Synth editor, over the VC-2
    /// editor and over the loading view (no package), each without the 3D background.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "preview sizes are small")]
    fn render_setup_page_previews() {
        use crate::native_ui::tests::{Atlas, render_screen, write_png};
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no preview written");
            return;
        };
        let dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&dir).expect("create preview directory");
        let snap = Snapshot { package: None, status: None, error: None, stats: None };
        let render = |name: &str, paint: &mut dyn FnMut(&mut egui::Ui, Rect)| {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            let rgba = render_screen(&ctx, &mut Atlas::default(), paint);
            write_png(&dir.join(name), 1280, 960, &rgba);
        };

        let mut s = state();
        let (synth, catalog) = crate::native_ui::tests::sample_state();
        s.native_ui = synth;
        s.setup_open = true;
        render("setup_vsynth.png", &mut |ui, screen| {
            let (_, body) = crate::native_ui::draw(ui, screen, &mut s.native_ui, Some(&catalog), true, true);
            setup_page(ui, &mut s, &snap, body, false);
        });

        let mut s = state();
        s.card_ui = crate::native_ui::card::sample_state(vxt_engine::card_sysex::Model::Vc2, |i| (i % 100) as u8);
        s.setup_open = true;
        render("setup_vc2.png", &mut |ui, screen| {
            let (_, body) = crate::native_ui::card::draw(ui, screen, &mut s.card_ui, true, true);
            setup_page(ui, &mut s, &snap, body, false);
        });

        let mut s = state();
        s.setup_open = true;
        render("setup_loading.png", &mut |ui, _| crate::panels::hd::panel(ui, &mut s, &snap));

        // The whole list at once, in a screen tall enough not to scroll.
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let full = Vec2::new(crate::EDITOR_SIZE.0 as f32, 1600.0);
        let (rgba, w, h) = crate::native_ui::tests::render_view(&ctx, &mut Atlas::default(), full, 1.0, &mut |ui, screen| {
            ui.painter().rect_filled(screen, 0.0, theme::VOID);
            setup_page(ui, &mut s, &snap, screen.shrink(40.0), false);
        });
        write_png(&dir.join("setup_full.png"), w as u32, h as u32, &rgba);
    }

}
