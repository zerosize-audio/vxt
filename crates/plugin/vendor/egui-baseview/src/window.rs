use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use baseview::{
    Event, EventStatus, PhySize, Window, WindowHandle, WindowHandler, WindowOpenOptions,
    WindowScalePolicy,
};
use copypasta::ClipboardProvider;
use egui::{pos2, vec2, FullOutput, Pos2, Rect, Rgba, ViewportCommand};
use keyboard_types::Modifiers;
use raw_window_handle::HasRawWindowHandle;

use crate::{renderer::Renderer, GraphicsConfig};

/// Whether a frame that looks like the one on screen is left undrawn. vxt-plugin. Windows only, where
/// `Window::is_visible` tells when the window's picture may be missing.
const SKIP_UNCHANGED: bool = cfg!(target_os = "windows");

/// An unchanged frame is still drawn this long after the last one, in case the system lost the
/// window's picture (a display change, a restarted graphics driver).
const REDRAW_AFTER: Duration = Duration::from_secs(1);

/// The frame on screen: all that decides what the renderer draws, besides texture changes.
/// vxt-plugin.
struct Drawn {
    shapes: Vec<egui::epaint::ClippedShape>,
    physical_size: PhySize,
    pixels_per_point: f32,
    bg_color: Rgba,
    at: Instant,
}

impl Drawn {
    /// Whether drawing `new` at `now` would give the picture already on screen. A paint callback is
    /// the same only if it is the same `Arc`, so a new one always draws.
    fn covers(&self, new: &FullOutput, physical_size: PhySize, bg_color: Rgba, now: Instant) -> bool {
        new.textures_delta.is_empty()
            && now.saturating_duration_since(self.at) < REDRAW_AFTER
            && self.physical_size == physical_size
            && self.pixels_per_point == new.pixels_per_point
            && self.bg_color == bg_color
            && self.shapes == new.shapes
    }
}

/// Add the texture changes of a newer frame to those `held` back from frames that were not drawn.
/// A whole image replaces what was held for its texture, and a freed texture's images are dropped
/// (`TexturesDelta::append` does both), so that a window hidden for hours holds at most one whole
/// image per texture. vxt-plugin.
fn hold_textures(held: &mut egui::TexturesDelta, newer: egui::TexturesDelta) {
    held.append(newer);
}

/// Shared bridge allowing host plugin wrappers (e.g. VST3 `IPlugView::onKeyDown`) to query
/// whether egui currently wants keyboard input and inject translated keyboard events when a host
/// intercepts keys before the native view receives them.
#[derive(Default)]
pub struct KeyboardBridge {
    wants_keyboard: AtomicBool,
    events: Mutex<Vec<egui::Event>>,
    last_push: Mutex<Option<Instant>>,
    last_native: Mutex<Option<Instant>>,
}

impl KeyboardBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn wants_keyboard(&self) -> bool {
        self.wants_keyboard.load(Ordering::Acquire)
    }

    pub(crate) fn set_wants_keyboard(&self, wants: bool) {
        self.wants_keyboard.store(wants, Ordering::Release);
    }

    pub fn push_events(&self, mut new_events: Vec<egui::Event>) {
        if new_events.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.events.lock() {
            guard.append(&mut new_events);
        }
        if let Ok(mut ts) = self.last_push.lock() {
            *ts = Some(Instant::now());
        }
    }

    pub(crate) fn pushed_within(&self, window: Duration) -> bool {
        self.last_push
            .lock()
            .ok()
            .and_then(|ts| *ts)
            .is_some_and(|t| t.elapsed() < window)
    }

    /// Records that the window's own key path handled a key, so a bridged copy of the same key is
    /// dropped when it arrives within the same event tick.
    pub(crate) fn mark_native_key(&self) {
        if let Ok(mut ts) = self.last_native.lock() {
            *ts = Some(Instant::now());
        }
    }

    /// Whether the window's own key path handled a key within `window`.
    pub fn native_key_within(&self, window: Duration) -> bool {
        self.last_native
            .lock()
            .ok()
            .and_then(|ts| *ts)
            .is_some_and(|t| t.elapsed() < window)
    }

    /// Drops queued text and paste events, so a character typed while a field was active cannot
    /// land in a field that gets focus later.
    pub(crate) fn discard_text(&self) {
        if let Ok(mut guard) = self.events.lock() {
            guard.retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)));
        }
    }

    pub(crate) fn drain(&self, out: &mut Vec<egui::Event>) -> bool {
        if let Ok(mut guard) = self.events.lock() {
            if guard.is_empty() {
                return false;
            }
            out.append(&mut guard);
            true
        } else {
            false
        }
    }
}

pub struct Queue<'a> {
    bg_color: &'a mut Rgba,
    close_requested: &'a mut bool,
    physical_size: &'a mut PhySize,
}

impl<'a> Queue<'a> {
    pub(crate) fn new(
        bg_color: &'a mut Rgba,
        close_requested: &'a mut bool,
        physical_size: &'a mut PhySize,
    ) -> Self {
        Self {
            bg_color,
            //renderer,
            //repaint_requested,
            close_requested,
            physical_size,
        }
    }

    /// Set the background color.
    pub fn bg_color(&mut self, bg_color: Rgba) {
        *self.bg_color = bg_color;
    }

    /// Set size of the window.
    pub fn resize(&mut self, physical_size: PhySize) {
        *self.physical_size = physical_size;
    }

    /// Close the window.
    pub fn close_window(&mut self) {
        *self.close_requested = true;
    }
}

struct OpenSettings {
    scale_policy: WindowScalePolicy,
    logical_width: f64,
    logical_height: f64,
    title: String,
}

impl OpenSettings {
    fn new(settings: &WindowOpenOptions) -> Self {
        // WindowScalePolicy does not implement copy/clone.
        let scale_policy = match &settings.scale {
            WindowScalePolicy::SystemScaleFactor => WindowScalePolicy::SystemScaleFactor,
            WindowScalePolicy::ScaleFactor(scale) => WindowScalePolicy::ScaleFactor(*scale),
        };

        Self {
            scale_policy,
            logical_width: settings.size.width,
            logical_height: settings.size.height,
            title: settings.title.clone(),
        }
    }
}

/// Handles an egui-baseview application
pub struct EguiWindow<State, U>
where
    State: 'static + Send,
    U: FnMut(&mut egui::Ui, &mut Queue, &mut State),
    U: 'static + Send,
{
    user_state: Option<State>,
    user_update: U,

    egui_ctx: egui::Context,
    viewport_id: egui::ViewportId,
    start_time: Instant,
    egui_input: egui::RawInput,
    /// The pointer in the window's logical points, before any zoom, so that it is handed to egui
    /// in the zoom it is at when an event is made. Kept when the cursor leaves: a button released
    /// outside the window is reported there.
    pointer_pos_logical: Option<Pos2>,
    /// The modifier keys as last given to egui.
    modifiers: egui::Modifiers,
    current_cursor_icon: baseview::MouseCursor,

    renderer: Renderer,

    clipboard_ctx: Option<copypasta::ClipboardContext>,

    physical_size: PhySize,
    scale_policy: WindowScalePolicy,
    pixels_per_point: f32,
    points_per_pixel: f32,
    bg_color: Rgba,
    close_requested: bool,
    repaint_after: Option<Instant>,
    /// Texture changes of the frames not drawn since the last drawn one (see `hold_textures`).
    held_textures: egui::TexturesDelta,
    /// The frame on screen, or `None` when the next one must be drawn whatever it shows.
    drawn: Option<Drawn>,
    keyboard_bridge: Option<Arc<KeyboardBridge>>,
    had_keyboard_input: bool,
}

impl<State, U> EguiWindow<State, U>
where
    State: 'static + Send,
    U: FnMut(&mut egui::Ui, &mut Queue, &mut State),
    U: 'static + Send,
{
    /// egui's zoom factor: the user code's scale of the whole UI over the display's own.
    fn zoom(&self) -> f32 {
        self.egui_ctx.zoom_factor()
    }

    fn new<B>(
        window: &mut baseview::Window<'_>,
        open_settings: OpenSettings,
        graphics_config: GraphicsConfig,
        keyboard_bridge: Option<Arc<KeyboardBridge>>,
        mut build: B,
        update: U,
        mut state: State,
    ) -> EguiWindow<State, U>
    where
        B: FnMut(&egui::Context, &mut Queue, &mut State),
        B: 'static + Send,
    {
        let renderer = Renderer::new(window, graphics_config).unwrap_or_else(|err| {
            // TODO: better error log and not panicking, but that's gonna require baseview changes
            log::error!("oops! the gpu backend couldn't initialize! \n {err}");
            panic!("gpu backend failed to initialize: \n {err}")
        });
        let egui_ctx = egui::Context::default();
        // Assume scale for now until there is an event with a new one.
        let pixels_per_point = match open_settings.scale_policy {
            WindowScalePolicy::ScaleFactor(scale) => scale,
            WindowScalePolicy::SystemScaleFactor => 1.0,
        } as f32;
        let points_per_pixel = pixels_per_point.recip();

        let screen_rect = Rect::from_min_size(
            Pos2::new(0f32, 0f32),
            vec2(
                open_settings.logical_width as f32,
                open_settings.logical_height as f32,
            ),
        );

        let viewport_info = egui::ViewportInfo {
            parent: None,
            title: Some(open_settings.title),
            native_pixels_per_point: Some(pixels_per_point),
            focused: Some(true),
            inner_rect: Some(screen_rect),
            ..Default::default()
        };
        let viewport_id = egui::ViewportId::default();

        let mut egui_input = egui::RawInput {
            max_texture_side: Some(renderer.max_texture_side()),
            screen_rect: Some(screen_rect),
            ..Default::default()
        };
        let _ = egui_input.viewports.insert(viewport_id, viewport_info);

        let mut physical_size = PhySize {
            width: (open_settings.logical_width * pixels_per_point as f64).round() as u32,
            height: (open_settings.logical_height * pixels_per_point as f64).round() as u32,
        };

        let mut bg_color = Rgba::BLACK;
        let mut close_requested = false;
        let mut queue = Queue::new(&mut bg_color, &mut close_requested, &mut physical_size);
        (build)(&egui_ctx, &mut queue, &mut state);

        let clipboard_ctx = match copypasta::ClipboardContext::new() {
            Ok(clipboard_ctx) => Some(clipboard_ctx),
            Err(e) => {
                log::error!("Failed to initialize clipboard: {}", e);
                None
            }
        };

        let start_time = Instant::now();

        Self {
            user_state: Some(state),
            user_update: update,

            egui_ctx,
            viewport_id,
            start_time,
            egui_input,
            pointer_pos_logical: None,
            modifiers: egui::Modifiers::default(),
            current_cursor_icon: baseview::MouseCursor::Default,

            renderer,

            clipboard_ctx,

            physical_size,
            pixels_per_point,
            points_per_pixel,
            scale_policy: open_settings.scale_policy,
            bg_color,
            close_requested,
            repaint_after: Some(start_time),
            held_textures: egui::TexturesDelta::default(),
            drawn: None,
            keyboard_bridge,
            had_keyboard_input: false,
        }
    }

    /// Open a new child window.
    ///
    /// * `parent` - The parent window.
    /// * `settings` - The settings of the window.
    /// * `state` - The initial state of your application.
    /// * `build` - Called once before the first frame. Allows you to do setup code and to
    /// call `ctx.set_fonts()`. Optional.
    /// * `update` - Called before each frame. Here you should update the state of your
    /// application and build the UI.
    pub fn open_parented<P, B>(
        parent: &P,
        settings: WindowOpenOptions,
        graphics_config: GraphicsConfig,
        state: State,
        build: B,
        update: U,
    ) -> WindowHandle
    where
        P: HasRawWindowHandle,
        B: FnMut(&egui::Context, &mut Queue, &mut State),
        B: 'static + Send,
    {
        Self::open_parented_with_bridge(
            parent,
            settings,
            graphics_config,
            None,
            state,
            build,
            update,
        )
    }

    /// Open a new child window with an optional [`KeyboardBridge`] for host-forwarded key events.
    pub fn open_parented_with_bridge<P, B>(
        parent: &P,
        #[allow(unused_mut)] mut settings: WindowOpenOptions,
        graphics_config: GraphicsConfig,
        keyboard_bridge: Option<Arc<KeyboardBridge>>,
        state: State,
        build: B,
        update: U,
    ) -> WindowHandle
    where
        P: HasRawWindowHandle,
        B: FnMut(&egui::Context, &mut Queue, &mut State),
        B: 'static + Send,
    {
        #[cfg(feature = "opengl")]
        if settings.gl_config.is_none() {
            settings.gl_config = Some(Default::default());
        }

        let open_settings = OpenSettings::new(&settings);

        Window::open_parented(
            parent,
            settings,
            move |window: &mut baseview::Window<'_>| -> EguiWindow<State, U> {
                EguiWindow::new(
                    window,
                    open_settings,
                    graphics_config,
                    keyboard_bridge,
                    build,
                    update,
                    state,
                )
            },
        )
    }

    /// Open a new window that blocks the current thread until the window is destroyed.
    ///
    /// * `settings` - The settings of the window.
    /// * `state` - The initial state of your application.
    /// * `build` - Called once before the first frame. Allows you to do setup code and to
    /// call `ctx.set_fonts()`. Optional.
    /// * `update` - Called before each frame. Here you should update the state of your
    /// application and build the UI.
    pub fn open_blocking<B>(
        #[allow(unused_mut)] mut settings: WindowOpenOptions,
        graphics_config: GraphicsConfig,
        state: State,
        build: B,
        update: U,
    ) where
        B: FnMut(&egui::Context, &mut Queue, &mut State),
        B: 'static + Send,
    {
        #[cfg(feature = "opengl")]
        if settings.gl_config.is_none() {
            settings.gl_config = Some(Default::default());
        }

        let open_settings = OpenSettings::new(&settings);

        Window::open_blocking(
            settings,
            move |window: &mut baseview::Window<'_>| -> EguiWindow<State, U> {
                EguiWindow::new(window, open_settings, graphics_config, None, build, update, state)
            },
        )
    }

    /// The pointer in egui points at the current zoom, or `None` before it has been in the window.
    fn pointer_in_points(&self) -> Option<Pos2> {
        Some(self.pointer_pos_logical? / self.zoom())
    }

    /// Update the pressed key modifiers when a mouse event has sent a new set of modifiers.
    fn update_modifiers(&mut self, modifiers: &Modifiers) {
        self.set_modifiers(crate::translate::egui_modifiers(*modifiers));
    }

    /// egui keeps the modifier state itself, and learns of a change from an event.
    fn set_modifiers(&mut self, modifiers: egui::Modifiers) {
        if self.modifiers != modifiers {
            self.modifiers = modifiers;
            self.egui_input
                .events
                .push(egui::Event::ModifiersChanged(modifiers));
        }
    }
}

impl<State, U> WindowHandler for EguiWindow<State, U>
where
    State: 'static + Send,
    U: FnMut(&mut egui::Ui, &mut Queue, &mut State),
    U: 'static + Send,
{
    fn on_frame(&mut self, window: &mut Window) {
        let Some(state) = &mut self.user_state else {
            return;
        };

        self.egui_input.time = Some(self.start_time.elapsed().as_secs_f64());
        // Drain any host-forwarded keyboard events (e.g. VST3 IPlugView::onKeyDown). A bridged
        // Command+V also becomes a paste, read from the clipboard as the native key path reads it.
        if let Some(bridge) = &self.keyboard_bridge {
            if !bridge.wants_keyboard() {
                bridge.discard_text();
            }
            let mut bridged = Vec::new();
            if bridge.drain(&mut bridged) {
                self.repaint_after = Some(Instant::now());
                let clipboard_ctx = &mut self.clipboard_ctx;
                let paste =
                    bridged_paste(&bridged, || clipboard_ctx.as_mut()?.get_contents().ok());
                self.egui_input.events.append(&mut bridged);
                self.egui_input.events.extend(paste);
            }
        }

        // The screen in points follows egui's zoom factor, as egui-winit's does: the user code
        // zooms the whole UI with it. egui runs a discarded pass again itself; the kit's
        // `window::apply_zoom` gives the repeat the window as it is then.
        self.egui_input.screen_rect = Some(calculate_screen_rect(
            self.physical_size,
            self.points_per_pixel / self.egui_ctx.zoom_factor(),
        ));
        // `egui_ctx` and the fields the pass changes alone: `state` borrows `user_state`.
        let user_update = &mut self.user_update;
        let mut queue = Queue::new(
            &mut self.bg_color,
            &mut self.close_requested,
            &mut self.physical_size,
        );
        let mut full_output = self.egui_ctx.run_ui(self.egui_input.take(), |ui| {
            user_update(ui, &mut queue, state);
        });

        if self.close_requested {
            window.close();
        }

        let Some(viewport_output) = full_output.viewport_output.get(&self.viewport_id) else {
            // The main window was closed by egui.
            full_output.textures_delta.clear();
            window.close();
            return;
        };

        let mut inner_size = None;
        for command in viewport_output.commands.iter() {
            match command {
                ViewportCommand::Close => {
                    window.close();
                }
                ViewportCommand::InnerSize(size) => inner_size = Some(*size),
                _ => {}
            }
        }
        // As egui counts them, the size is in zoomed points, and the window takes logical ones.
        // Only the last request of the frame counts: an earlier pass may have asked at the old zoom.
        if let Some(size) = inner_size {
            window.resize(window_size_for(size, self.egui_ctx.zoom_factor()));
        }

        let now = Instant::now();
        let due = if let Some(t) = self.repaint_after {
            now >= t || viewport_output.repaint_delay.is_zero()
        } else {
            viewport_output.repaint_delay.is_zero()
        };
        // Texture changes are handed out once. A frame that has some is painted even if nothing
        // asked for a repaint, or they would be lost (and egui panics on that in debug builds). A
        // window that cannot be seen holds them instead, below.
        let do_repaint_now = due || !full_output.textures_delta.is_empty();

        if do_repaint_now && !window.is_visible() {
            // vxt-plugin: nobody can see the frame, so it is not drawn. Presenting it costs CPU
            // time, with some OpenGL drivers most of a core. The passes above still ran, since the
            // user code does more than draw. The first tick after the window is back draws.
            hold_textures(&mut self.held_textures, std::mem::take(&mut full_output.textures_delta));
            self.drawn = None;
            self.repaint_after = Some(now);
        } else if do_repaint_now
            && self.drawn.as_ref().is_some_and(|drawn| {
                drawn.covers(&full_output, self.physical_size, self.bg_color, now)
            })
        {
            // vxt-plugin: the picture on screen is already this one. Checked again at the next tick.
            self.repaint_after = Some(now);
        } else if do_repaint_now {
            if !self.held_textures.is_empty() {
                let newer = std::mem::take(&mut full_output.textures_delta);
                hold_textures(&mut self.held_textures, newer);
                full_output.textures_delta = std::mem::take(&mut self.held_textures);
            }
            self.drawn = SKIP_UNCHANGED.then(|| Drawn {
                shapes: full_output.shapes.clone(),
                physical_size: self.physical_size,
                pixels_per_point: full_output.pixels_per_point,
                bg_color: self.bg_color,
                at: now,
            });
            // The pixels per point of the last pass: the one its shapes were laid out at.
            self.renderer.render(
                #[cfg(feature = "opengl")]
                window,
                self.bg_color,
                self.physical_size,
                full_output.pixels_per_point,
                &mut self.egui_ctx,
                &mut full_output,
            );

            self.repaint_after = None;
        } else if let Some(repaint_after) = now.checked_add(viewport_output.repaint_delay) {
            // Schedule to repaint after the requested time has elapsed.
            self.repaint_after = Some(repaint_after);
        }

        for command in full_output.platform_output.commands {
            match command {
                egui::OutputCommand::CopyText(text) => {
                    if let Some(clipboard_ctx) = &mut self.clipboard_ctx {
                        if let Err(err) = clipboard_ctx.set_contents(text) {
                            log::error!("Copy/Cut error: {}", err);
                        }
                    }
                }
                egui::OutputCommand::CopyImage(_) => {
                    log::warn!("Copying images is not supported in egui_baseview.");
                }
                // Only for platforms with a primary selection to fill.
                egui::OutputCommand::TextSelectionSettled(_) => {}
                egui::OutputCommand::OpenUrl(open_url) => {
                    if let Err(err) = open::that_detached(&open_url.url) {
                        log::error!("Open error: {}", err);
                    }
                }
            }
        }

        let cursor_icon =
            crate::translate::translate_cursor_icon(full_output.platform_output.cursor_icon);
        if self.current_cursor_icon != cursor_icon {
            self.current_cursor_icon = cursor_icon;

            // TODO: Set mouse cursor for MacOS once baseview supports it.
            #[cfg(not(target_os = "macos"))]
            window.set_mouse_cursor(cursor_icon);
        }

        let wants_kb =
            self.egui_ctx.egui_wants_keyboard_input() || full_output.platform_output.ime.is_some();
        if let Some(bridge) = &self.keyboard_bridge {
            bridge.set_wants_keyboard(wants_kb);
            if !wants_kb {
                bridge.discard_text();
            }
        }

        // On macOS, baseview's mouseDown does not call makeFirstResponder, so clicking back into
        // an embedded plugin view inside a DAW (e.g. REAPER's FX chain) leaves the host view as
        // firstResponder and drops all keystrokes. Claim firstResponder whenever a text field
        // becomes active. On Linux an embedded window gets no keys until it takes the input
        // focus, so it does the same. On Windows too, and there the focus goes back to the host
        // when the field closes, so that its shortcuts work again.
        let newly_wanted = wants_kb && !self.had_keyboard_input;
        #[cfg(target_os = "windows")]
        if newly_wanted {
            window.begin_typing();
        } else if !wants_kb && self.had_keyboard_input {
            window.end_typing();
        }
        self.had_keyboard_input = wants_kb;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if newly_wanted {
                window.focus();
                if let Some(vp) = self.egui_input.viewports.get_mut(&self.viewport_id) {
                    vp.focused = Some(true);
                }
            }
        }
    }

    fn on_event(&mut self, window: &mut Window, event: Event) -> EventStatus {
        #[cfg(target_os = "linux")]
        let _ = &window;
        match &event {
            baseview::Event::Mouse(event) => match event {
                baseview::MouseEvent::CursorMoved {
                    position,
                    modifiers,
                } => {
                    self.update_modifiers(modifiers);

                    self.pointer_pos_logical = Some(pos2(position.x as f32, position.y as f32));
                    if let Some(pos) = self.pointer_in_points() {
                        self.egui_input.events.push(egui::Event::PointerMoved(pos));
                    }
                }
                baseview::MouseEvent::ButtonPressed { button, modifiers } => {
                    self.update_modifiers(modifiers);

                    // Ensure our embedded NSView reclaims firstResponder on click in macOS DAWs
                    // (e.g. REAPER FX chain), so text fields receive keyDown and show their caret.
                    #[cfg(target_os = "macos")]
                    {
                        if !window.has_focus() {
                            window.focus();
                            if let Some(vp) = self.egui_input.viewports.get_mut(&self.viewport_id) {
                                vp.focused = Some(true);
                            }
                            self.egui_input.events.push(egui::Event::WindowFocused(true));
                        }
                    }
                    // Back in the editor with the field still open, after the user went to another window.
                    #[cfg(target_os = "windows")]
                    if self.had_keyboard_input && !window.has_focus() {
                        window.begin_typing();
                    }

                    if let Some(pos) = self.pointer_in_points() {
                        if let Some(button) = crate::translate::translate_mouse_button(*button) {
                            self.egui_input.events.push(egui::Event::PointerButton {
                                pos,
                                button,
                                pressed: true,
                                modifiers: self.modifiers,
                            });
                        }
                    }
                }
                baseview::MouseEvent::ButtonReleased { button, modifiers } => {
                    self.update_modifiers(modifiers);

                    if let Some(pos) = self.pointer_in_points() {
                        if let Some(button) = crate::translate::translate_mouse_button(*button) {
                            self.egui_input.events.push(egui::Event::PointerButton {
                                pos,
                                button,
                                pressed: false,
                                modifiers: self.modifiers,
                            });
                        }
                    }
                }
                baseview::MouseEvent::WheelScrolled {
                    delta: scroll_delta,
                    modifiers,
                } => {
                    self.update_modifiers(modifiers);

                    #[allow(unused_mut)]
                    let (unit, mut delta) = match scroll_delta {
                        baseview::ScrollDelta::Lines { x, y } => {
                            (egui::MouseWheelUnit::Line, egui::vec2(*x, *y))
                        }

                        baseview::ScrollDelta::Pixels { x, y } => (
                            egui::MouseWheelUnit::Point,
                            egui::vec2(*x, *y) * self.points_per_pixel / self.zoom(),
                        ),
                    };

                    if cfg!(target_os = "macos") {
                        // This is still buggy in winit despite
                        // https://github.com/rust-windowing/winit/issues/1695 being closed
                        //
                        // TODO: See if this is an issue in baseview as well.
                        delta.x *= -1.0;
                    }

                    self.egui_input.events.push(egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers: self.modifiers,
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                    });
                }
                // Always reported: the kit's `window::apply_zoom` holds it back during a drag.
                baseview::MouseEvent::CursorLeft => {
                    self.egui_input.events.push(egui::Event::PointerGone);
                }
                _ => {}
            },
            baseview::Event::Keyboard(event) => {
                use keyboard_types::Code;

                let pressed = event.state == keyboard_types::KeyState::Down;

                let mut m = self.modifiers;
                match event.code {
                    Code::ShiftLeft | Code::ShiftRight => m.shift = pressed,
                    Code::ControlLeft | Code::ControlRight => {
                        m.ctrl = pressed;

                        #[cfg(not(target_os = "macos"))]
                        {
                            m.command = pressed;
                        }
                    }
                    Code::AltLeft | Code::AltRight => m.alt = pressed,
                    Code::MetaLeft | Code::MetaRight => {
                        #[cfg(target_os = "macos")]
                        {
                            m.mac_cmd = pressed;
                            m.command = pressed;
                        }
                        // prevent `rustfmt` from breaking this
                    }
                    _ => (),
                }
                self.set_modifiers(m);

                let wants = self.egui_ctx.egui_wants_keyboard_input();
                // A bridged copy of this key already reached the host and egui within the same event
                // tick. The window's own events for it are dropped, and the event is captured so the
                // host does not act on the key a second time.
                if self
                    .keyboard_bridge
                    .as_ref()
                    .is_some_and(|b| b.pushed_within(Duration::from_millis(8)))
                {
                    return EventStatus::Captured;
                }
                if let Some(bridge) = &self.keyboard_bridge {
                    if marks_native_key(pressed, &event.key) {
                        bridge.mark_native_key();
                    }
                }

                if let Some(key) = crate::translate::translate_virtual_key(&event.key) {
                    self.egui_input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: event.repeat,
                        modifiers: self.modifiers,
                    });
                }

                if pressed {
                    // VirtualKeyCode::Paste etc in winit are broken/untrustworthy,
                    // so we detect these things manually:
                    //
                    // TODO: See if this is an issue in baseview as well.
                    if is_cut_command(self.modifiers, event.code) {
                        self.egui_input.events.push(egui::Event::Cut);
                    } else if is_copy_command(self.modifiers, event.code) {
                        self.egui_input.events.push(egui::Event::Copy);
                    } else if is_paste_command(self.modifiers, event.code) {
                        if wants {
                            if let Some(clipboard_ctx) = &mut self.clipboard_ctx {
                                match clipboard_ctx.get_contents() {
                                    Ok(contents) => {
                                        self.egui_input.events.push(egui::Event::Text(contents))
                                    }
                                    Err(err) => {
                                        log::error!("Paste error: {}", err);
                                    }
                                }
                            }
                        }
                    } else if let keyboard_types::Key::Character(written) = &event.key {
                        let modifiers = self.modifiers;
                        if pushes_text(wants, modifiers.ctrl, modifiers.command) {
                            self.egui_input
                                .events
                                .push(egui::Event::Text(written.clone()));
                        }
                    }
                }

                self.repaint_after = Some(Instant::now());
                // Nothing is typed into a field that is not active, so the key is not text. Egui
                // still sees it, and the host gets it too unless egui took it.
                return key_event_status(wants);
            }
            baseview::Event::Window(event) => match event {
                baseview::WindowEvent::Resized(window_info) => {
                    self.pixels_per_point = match self.scale_policy {
                        WindowScalePolicy::ScaleFactor(scale) => scale,
                        WindowScalePolicy::SystemScaleFactor => window_info.scale(),
                    } as f32;
                    self.points_per_pixel = self.pixels_per_point.recip();

                    self.physical_size = window_info.physical_size();

                    let screen_rect = calculate_screen_rect(
                        self.physical_size,
                        self.points_per_pixel / self.zoom(),
                    );

                    self.egui_input.screen_rect = Some(screen_rect);

                    let viewport_info = self
                        .egui_input
                        .viewports
                        .get_mut(&self.viewport_id)
                        .unwrap();
                    viewport_info.native_pixels_per_point = Some(self.pixels_per_point);
                    viewport_info.inner_rect = Some(screen_rect);

                    // Schedule to repaint on the next frame.
                    self.repaint_after = Some(Instant::now());
                }
                baseview::WindowEvent::Focused => {
                    self.egui_input
                        .events
                        .push(egui::Event::WindowFocused(true));
                    self.egui_input
                        .viewports
                        .get_mut(&self.viewport_id)
                        .unwrap()
                        .focused = Some(true);
                }
                baseview::WindowEvent::Unfocused => {
                    // egui drops its modifiers when focus is lost; so does this copy, so that a
                    // key still held on the way back is reported again.
                    self.modifiers = egui::Modifiers::default();
                    self.egui_input
                        .events
                        .push(egui::Event::WindowFocused(false));
                    self.egui_input
                        .viewports
                        .get_mut(&self.viewport_id)
                        .unwrap()
                        .focused = Some(false);
                }
                baseview::WindowEvent::WillClose => {
                    // Delete GL objects while the window's context still exists (see renderer.rs).
                    self.renderer.destroy(window);
                }
            },
        }

        EventStatus::Captured
    }
}

impl<State, U> Drop for EguiWindow<State, U>
where
    State: 'static + Send,
    U: FnMut(&mut egui::Ui, &mut Queue, &mut State),
    U: 'static + Send,
{
    fn drop(&mut self) {
        // Texture changes of frames never drawn die with the window; egui asserts that they are
        // dropped on purpose.
        self.held_textures.clear();
    }
}

/// Whether a native key event should mark the bridge. Only a press of a key egui gets (a character,
/// or a key `translate_virtual_key` maps) counts. Modifier-only events and key releases do not, so a
/// Shift press cannot make the bridge drop a letter the host forwards a moment later.
fn marks_native_key(pressed: bool, key: &keyboard_types::Key) -> bool {
    pressed
        && (matches!(key, keyboard_types::Key::Character(_))
            || crate::translate::translate_virtual_key(key).is_some())
}

/// Whether a key from the window's own path adds its text: only when egui wants the keyboard and
/// neither Control nor Command is held.
fn pushes_text(egui_wants_keyboard: bool, ctrl: bool, command: bool) -> bool {
    egui_wants_keyboard && !ctrl && !command
}

/// The status a key event returns to the host: `Captured` when egui wants the keyboard, so the
/// host does not also act on the key, and `Ignored` otherwise, so Space reaches the host's
/// transport and the host's shortcuts still work while no text field is being typed into.
fn key_event_status(egui_wants_keyboard: bool) -> EventStatus {
    if egui_wants_keyboard {
        EventStatus::Captured
    } else {
        EventStatus::Ignored
    }
}

/// A Command+V press that came through the bridge becomes a paste of the clipboard text. The
/// clipboard is read only when such a press is present.
fn bridged_paste(
    events: &[egui::Event],
    clipboard: impl FnOnce() -> Option<String>,
) -> Option<egui::Event> {
    let command_v_pressed = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::V,
                pressed: true,
                modifiers,
                ..
            } if modifiers.command
        )
    });
    if !command_v_pressed {
        return None;
    }
    clipboard().map(egui::Event::Paste)
}

fn is_cut_command(modifiers: egui::Modifiers, keycode: keyboard_types::Code) -> bool {
    (modifiers.command && keycode == keyboard_types::Code::KeyX)
        || (cfg!(target_os = "windows")
            && modifiers.shift
            && keycode == keyboard_types::Code::Delete)
}

fn is_copy_command(modifiers: egui::Modifiers, keycode: keyboard_types::Code) -> bool {
    (modifiers.command && keycode == keyboard_types::Code::KeyC)
        || (cfg!(target_os = "windows")
            && modifiers.ctrl
            && keycode == keyboard_types::Code::Insert)
}

fn is_paste_command(modifiers: egui::Modifiers, keycode: keyboard_types::Code) -> bool {
    (modifiers.command && keycode == keyboard_types::Code::KeyV)
        || (cfg!(target_os = "windows")
            && modifiers.shift
            && keycode == keyboard_types::Code::Insert)
}

/// The window size, in logical points, for an `InnerSize` command's `size` at `zoom`.
fn window_size_for(size: egui::Vec2, zoom: f32) -> baseview::Size {
    let size = size * zoom;
    baseview::Size {
        width: size.x.round().max(1.0) as f64,
        height: size.y.round().max(1.0) as f64,
    }
}

/// Calculate screen rectangle in logical size.
fn calculate_screen_rect(physical_size: PhySize, points_per_pixel: f32) -> Rect {
    let logical_size = (
        physical_size.width as f32 * points_per_pixel,
        physical_size.height as f32 * points_per_pixel,
    );
    Rect::from_min_size(Pos2::new(0f32, 0f32), vec2(logical_size.0, logical_size.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(side: usize) -> egui::ImageData {
        egui::ColorImage::filled([side, side], egui::Color32::BLACK).into()
    }

    fn whole(id: u64, side: usize) -> (egui::TextureId, egui::epaint::ImageDelta) {
        let delta = egui::epaint::ImageDelta::full(image(side), egui::TextureOptions::NEAREST);
        (egui::TextureId::Managed(id), delta)
    }

    fn patch(id: u64) -> (egui::TextureId, egui::epaint::ImageDelta) {
        let options = egui::TextureOptions::NEAREST;
        (egui::TextureId::Managed(id), egui::epaint::ImageDelta::partial([0, 0], image(1), options))
    }

    #[test]
    fn only_a_frame_that_looks_the_same_is_covered() {
        let rect = Rect::from_min_size(pos2(1.0, 2.0), vec2(3.0, 4.0));
        let clipped = |shape: egui::Shape| egui::epaint::ClippedShape::new(rect, shape);
        let filled = |color| clipped(egui::Shape::rect_filled(rect, 0.0, color));
        let callback = || {
            clipped(egui::Shape::Callback(egui::PaintCallback { rect, callback: Arc::new(0u8) }))
        };
        let frame = |shapes: &[egui::epaint::ClippedShape]| FullOutput {
            shapes: shapes.to_vec(),
            pixels_per_point: 1.0,
            ..FullOutput::default()
        };
        let shapes = [filled(egui::Color32::RED), callback()];
        let (size, bg, at) = (PhySize::new(8, 6), Rgba::BLACK, Instant::now());
        let drawn = Drawn {
            shapes: shapes.to_vec(),
            physical_size: size,
            pixels_per_point: 1.0,
            bg_color: bg,
            at,
        };
        assert!(drawn.covers(&frame(&shapes), size, bg, at), "the same frame");
        let recoloured = [filled(egui::Color32::BLUE), shapes[1].clone()];
        assert!(!drawn.covers(&frame(&recoloured), size, bg, at), "another colour");
        assert!(!drawn.covers(&frame(&[shapes[0].clone(), callback()]), size, bg, at), "a new callback");
        assert!(!drawn.covers(&frame(&shapes[..1]), size, bg, at), "a shape less");
        assert!(!drawn.covers(&frame(&shapes), PhySize::new(9, 6), bg, at), "another size");
        assert!(!drawn.covers(&frame(&shapes), size, Rgba::WHITE, at), "another background");
        assert!(!drawn.covers(&frame(&shapes), size, bg, at + REDRAW_AFTER), "drawn long ago");
        let zoomed = FullOutput { pixels_per_point: 2.0, ..frame(&shapes) };
        assert!(!drawn.covers(&zoomed, size, bg, at), "another scale");
        let mut textured = frame(&shapes);
        let (id, delta) = whole(1, 1);
        textured.textures_delta.push(id, delta);
        assert!(!drawn.covers(&textured, size, bg, at), "a new texture image");
        textured.textures_delta.clear();
    }

    fn delta_of(
        set: impl IntoIterator<Item = (egui::TextureId, egui::epaint::ImageDelta)>,
    ) -> egui::TexturesDelta {
        let mut delta = egui::TexturesDelta::default();
        for (id, image) in set {
            delta.push(id, image);
        }
        delta
    }

    #[test]
    fn held_textures_keep_the_newest_image_and_the_patches_after_it() {
        let mut held = egui::TexturesDelta::default();
        for side in 1..=100 {
            hold_textures(&mut held, delta_of([whole(1, side), patch(1), patch(2)]));
        }
        let of = |id| &held.set[&egui::TextureId::Managed(id)];
        let sizes: Vec<_> = of(1).iter().map(|delta| delta.image.size()).collect();
        assert_eq!(sizes, [[100, 100], [1, 1]], "the last whole image, then its patch");
        assert_eq!(of(2).len(), 100, "patches of an image already uploaded all count");
        held.clear();
    }

    #[test]
    fn a_texture_freed_while_held_is_not_uploaded() {
        let mut held = delta_of([whole(1, 4), whole(2, 4)]);
        let freed = egui::TextureId::Managed(1);
        let mut newer = egui::TexturesDelta::default();
        newer.free(freed);
        hold_textures(&mut held, newer);
        let ids: Vec<_> = held.set.keys().copied().collect();
        assert_eq!(ids, [egui::TextureId::Managed(2)], "only the live texture's image is left");
        assert!(held.free.iter().eq([&freed]));
        held.clear();
    }

    #[test]
    fn an_inner_size_in_zoomed_points_is_the_window_in_logical_points() {
        // An 800 x 600 window showing 1280 x 960 points.
        let size = window_size_for(vec2(1280.0, 960.0), 0.625);
        assert_eq!((size.width, size.height), (800.0, 600.0));
    }

    #[test]
    fn a_bridged_key_is_drained_once() {
        let bridge = KeyboardBridge::new();
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        let mut out = Vec::new();
        assert!(bridge.drain(&mut out));
        assert_eq!(out.len(), 1);
        assert!(!bridge.drain(&mut Vec::new()));
    }

    #[test]
    fn wants_keyboard_round_trips() {
        let bridge = KeyboardBridge::new();
        assert!(!bridge.wants_keyboard());
        bridge.set_wants_keyboard(true);
        assert!(bridge.wants_keyboard());
        bridge.set_wants_keyboard(false);
        assert!(!bridge.wants_keyboard());
    }

    #[test]
    fn pushed_within_reports_a_recent_push() {
        let bridge = KeyboardBridge::new();
        assert!(!bridge.pushed_within(Duration::from_secs(1)));
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(bridge.pushed_within(Duration::from_secs(1)));
        assert!(!bridge.pushed_within(Duration::ZERO));
    }

    #[test]
    fn keys_go_to_egui_first_and_to_the_host_only_when_egui_does_not_want_them() {
        assert_eq!(key_event_status(true), EventStatus::Captured);
        assert_eq!(key_event_status(false), EventStatus::Ignored);
    }

    fn command_v(pressed: bool, command: bool) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::V,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers {
                command,
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_bridged_command_v_press_pastes_the_clipboard() {
        let paste = bridged_paste(&[command_v(true, true)], || Some("hi".into()));
        assert_eq!(paste, Some(egui::Event::Paste("hi".into())));
    }

    #[test]
    fn a_v_without_command_or_a_release_does_not_paste() {
        let clipboard = || -> Option<String> { panic!("the clipboard must not be read") };
        assert_eq!(bridged_paste(&[command_v(true, false)], clipboard), None);
        assert_eq!(bridged_paste(&[command_v(false, true)], clipboard), None);
    }

    #[test]
    fn an_empty_clipboard_gives_no_paste() {
        assert_eq!(bridged_paste(&[command_v(true, true)], || None), None);
    }

    #[test]
    fn the_bridge_keeps_a_native_key_time_apart_from_a_push_time() {
        let bridge = KeyboardBridge::new();
        bridge.mark_native_key();
        assert!(bridge.native_key_within(Duration::from_secs(1)));
        assert!(!bridge.pushed_within(Duration::from_secs(1)));

        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(bridge.pushed_within(Duration::from_secs(1)));
        assert!(bridge.native_key_within(Duration::from_secs(1)));
    }

    #[test]
    fn a_push_is_not_a_native_key() {
        let bridge = KeyboardBridge::new();
        bridge.push_events(vec![egui::Event::Text("a".into())]);
        assert!(!bridge.native_key_within(Duration::from_secs(1)));
    }

    #[test]
    fn discarding_text_keeps_the_other_events() {
        let bridge = KeyboardBridge::new();
        let key = egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        bridge.push_events(vec![
            egui::Event::Text("a".into()),
            key.clone(),
            egui::Event::Paste("x".into()),
        ]);
        bridge.discard_text();
        let mut out = Vec::new();
        assert!(bridge.drain(&mut out));
        assert_eq!(out, vec![key]);
    }

    #[test]
    fn text_is_pushed_only_into_a_wanted_field_with_no_command_held() {
        assert!(pushes_text(true, false, false));
        assert!(!pushes_text(false, false, false));
        assert!(!pushes_text(true, true, false));
        assert!(!pushes_text(true, false, true));
    }

    #[test]
    fn only_a_native_key_press_that_egui_gets_marks_the_bridge() {
        let shift = keyboard_types::Key::Shift;
        let a = keyboard_types::Key::Character("a".into());
        assert!(!marks_native_key(true, &shift));
        assert!(marks_native_key(true, &a));
        assert!(!marks_native_key(false, &a));
    }
}
