//! The editor as the host sees it: the one of nice-plug-egui, made anew for each window.
//!
//! That one counts egui's zoom as part of the display's scale. On macOS, where hosts are told logical sizes, it
//! therefore names the size of the design and not that of the window. Here the host gets the size of the real
//! window.

use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nice_plug::context::gui::GuiContext;
use nice_plug::editor::dpi::{LogicalSize, NativeSize, Size};
use nice_plug::editor::{
    Editor, EditorHandle, HostMethods, Modifiers, ParentWindowHandle, ResizeHint, SizeConstraints, SpawnedEditor,
    VirtualKeyCode,
};
use nice_plug_egui::baseview::{HandlerError, Window, WindowSize};
use nice_plug_egui::{
    create_egui_editor, EguiEditorHandle, EguiEditorState, EguiNiceSettings, Frame, KeyboardBridge, NiceEguiApp,
    RepaintNotifier,
};

use crate::editor::{self, State};
use crate::hub::Hub;
use crate::window_scale::{MAX_SCALE, MIN_SCALE};
use crate::{VxtParams, EDITOR_SIZE};

/// The host may resize the window within the range of the resize grip.
const HINT: ResizeHint = ResizeHint {
    preserve_aspect_ratio: true,
    aspect_ratio_width: EDITOR_SIZE.0,
    aspect_ratio_height: EDITOR_SIZE.1,
    size_constraints: SizeConstraints::Logical { min_size: Some(at_scale(MIN_SCALE)), max_size: Some(at_scale(MAX_SCALE)) },
    ..ResizeHint::RESIZABLE
};

#[allow(clippy::cast_precision_loss, reason = "the design is a thousand points")]
const fn at_scale(scale: f32) -> LogicalSize<f32> {
    LogicalSize { width: EDITOR_SIZE.0 as f32 * scale, height: EDITOR_SIZE.1 as f32 * scale }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The window that is open, or was last.
struct Last {
    size: NativeSize<u32>,
    display: f64,
}

impl Last {
    /// In the pixels that hosts on this system count in.
    fn of(size: WindowSize) -> Self {
        Self { size: NativeSize::from_logical_or_physical(size.logical, size.physical), display: size.scale_factor }
    }
}

/// The plugin's editor. The engine publishes its synth state only while a window is open.
pub struct HostWindow {
    /// Kept between windows, so the controls keep their values.
    state: Arc<Mutex<State>>,
    hub: Arc<Hub>,
    params: Arc<VxtParams>,
    repaint: RepaintNotifier,
    last: Arc<Mutex<Option<Last>>>,
}

impl HostWindow {
    #[must_use]
    pub fn new(hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::new(Arc::clone(&hub), Arc::clone(&params)))),
            hub,
            params,
            repaint: RepaintNotifier::default(),
            last: Arc::default(),
        }
    }

    /// The scale of the display the last window was on. One not known yet counts as 1.
    fn display(&self) -> f64 {
        lock(&self.last).as_ref().map_or(1.0, |last| last.display)
    }
}

impl Editor for HostWindow {
    type Handle = WindowHandle;

    fn spawn(
        &self,
        parent: Option<ParentWindowHandle>,
        wait_for_parent: bool,
        fallback_scale_factor: Option<f64>,
        gui: GuiContext,
        host: Option<HostMethods>,
    ) -> Result<SpawnedEditor<Self::Handle>, Box<dyn Error>> {
        crate::pin_persisted_editor_size(&self.params);
        let wanted = self.params.editor_state.size();
        let size = LogicalSize::new(wanted.0, wanted.1);
        // The size that the host was told. Where it counts in pixels of a display whose scale is not known
        // yet, the first frame asks for the right one.
        let size: Size = if cfg!(target_os = "macos") { size.into() } else { size.to_physical::<u32>(self.display()).into() };
        let mut settings = EguiNiceSettings::default().with_tile("VXT Emulator").with_resize_hint(HINT);
        // egui does its own gamma. Asking for an sRGB framebuffer changes nothing on screen, and the window
        // does not open where the driver has none.
        settings.graphics.gl_config.srgb = false;
        let keys = Arc::new(KeyboardBridge::new());
        let page = Page {
            state: Arc::clone(&self.state),
            params: Arc::clone(&self.params),
            gui: None,
            ctx: None,
            keys: Arc::clone(&keys),
            repaint: self.repaint.clone(),
            last: Arc::clone(&self.last),
            wanted: Some(wanted),
        };
        let editor = create_egui_editor(EguiEditorState::from_size(size, 1.0), self.repaint.clone(), settings, page)
            .ok_or("there is no editor")?;
        #[cfg(windows)]
        let notice = parent.clone();
        let spawned = editor.spawn(parent, wait_for_parent, fallback_scale_factor, gui, host);
        #[cfg(windows)]
        if let (Err(_), Some(notice)) = (&spawned, notice.as_ref().and_then(crate::no_opengl::show)) {
            let handle = WindowHandle::new(None, keys, self);
            handle.say(notice);
            return Ok(SpawnedEditor { handle, window: None });
        }
        let SpawnedEditor { handle, window } = spawned?;
        *lock(&self.last) = Some(Last::of(window.size()));
        self.params.editor_state.set_open(true);
        self.hub.set_editor_open(true);
        Ok(SpawnedEditor { handle: WindowHandle::new(Some(handle), keys, self), window: Some(window) })
    }

    /// The open window's size. A host also asks before `spawn`, so the saved size is pinned here too.
    fn size(&self) -> NativeSize<u32> {
        if self.params.editor_state.is_open()
            && let Some(last) = &*lock(&self.last)
        {
            return last.size;
        }
        crate::pin_persisted_editor_size(&self.params);
        let (width, height) = self.params.editor_state.size();
        NativeSize::from_size(LogicalSize::new(width, height).into(), self.display())
    }

    fn resize_hint(&self) -> ResizeHint {
        HINT
    }

    unsafe fn assume_standalone_in_process(&self) {
        // SAFETY: the same promise, passed on.
        unsafe { nice_plug_egui::baseview::assume_standalone_in_process() };
    }
}

/// The open window. Dropping it turns the synth state's publishing off.
pub struct WindowHandle {
    /// `None` where there is only the notice.
    inner: Option<EguiEditorHandle>,
    keys: Arc<KeyboardBridge>,
    hub: Arc<Hub>,
    params: Arc<VxtParams>,
    /// What the host's window says when the editor's could not open. To the host the editor is open then, as it
    /// would take a window down that failed, or fill it with controls of its own.
    #[cfg(windows)]
    notice: Mutex<Option<crate::no_opengl::Notice>>,
}

impl WindowHandle {
    fn new(inner: Option<EguiEditorHandle>, keys: Arc<KeyboardBridge>, editor: &HostWindow) -> Self {
        Self {
            inner,
            keys,
            hub: Arc::clone(&editor.hub),
            params: Arc::clone(&editor.params),
            #[cfg(windows)]
            notice: Mutex::default(),
        }
    }

    /// Nothing is drawn, so the engine has no synth state to publish.
    #[cfg(windows)]
    fn say(&self, notice: crate::no_opengl::Notice) {
        *lock(&self.notice) = Some(notice);
        self.params.editor_state.set_open(false);
        self.hub.set_editor_open(false);
    }

    /// The editor and its window, unless there is only the notice.
    fn open<'a>(&'a self, window: &'a Option<Window>) -> Option<(&'a EguiEditorHandle, &'a Window)> {
        #[cfg(windows)]
        if lock(&self.notice).is_some() {
            return None;
        }
        self.inner.as_ref().zip(window.as_ref())
    }
}

impl EditorHandle for WindowHandle {
    type Window = Option<Window>;
    type Error = nice_plug_egui::baseview::Error;

    fn run_until_closed(window: Self::Window) -> Result<(), Self::Error> {
        window.map_or(Ok(()), EguiEditorHandle::run_until_closed)
    }

    fn set_parent(&self, parent: ParentWindowHandle, window: &Self::Window) -> Result<(), Self::Error> {
        let Some((editor, window)) = self.open(window) else { return Ok(()) };
        #[cfg(windows)]
        let notice = parent.clone();
        let opened = editor.set_parent(parent, window);
        #[cfg(windows)]
        if let (Err(_), Some(notice)) = (&opened, crate::no_opengl::show(&notice)) {
            self.say(notice);
            return Ok(());
        }
        opened
    }

    fn show(&self, window: &Self::Window) -> Result<(), Self::Error> {
        self.open(window).map_or(Ok(()), |(editor, window)| editor.show(window))
    }

    fn hide(&self, window: &Self::Window) -> Result<(), Self::Error> {
        self.open(window).map_or(Ok(()), |(editor, window)| editor.hide(window))
    }

    fn set_size(&self, new_size: NativeSize<u32>, window: &Self::Window) -> Result<(), Self::Error> {
        self.open(window).map_or(Ok(()), |(editor, window)| editor.set_size(new_size, window))
    }

    fn host_main_thread_callback(&self, window: &Self::Window) {
        if let Some((editor, window)) = self.open(window) {
            editor.host_main_thread_callback(window);
        }
    }

    fn adjust_size(&self, new_size: NativeSize<u32>, window: &Self::Window) -> Option<NativeSize<u32>> {
        self.open(window).and_then(|(editor, window)| editor.adjust_size(new_size, window))
    }

    fn set_fallback_scale_factor(&self, scale_factor: f64, window: &Self::Window) -> Result<(), Self::Error> {
        self.open(window).map_or(Ok(()), |(editor, window)| editor.set_fallback_scale_factor(scale_factor, window))
    }

    fn on_virtual_key_from_host(&self, key_code: VirtualKeyCode, is_down: bool, modifiers: Modifiers) -> bool {
        self.inner.as_ref().is_some_and(|editor| editor.on_virtual_key_from_host(key_code, is_down, modifiers))
    }

    fn on_key_from_host(&self, key: u16, key_code: i16, modifiers: i16, is_down: bool) -> bool {
        crate::host_keys::forward_key(&self.keys, key, key_code, modifiers, is_down)
    }

    fn state_changed(&self) {
        if let Some(editor) = &self.inner {
            editor.state_changed();
        }
    }

    fn param_value_changed(&self, id: &str, normalized_value: f32) {
        if let Some(editor) = &self.inner {
            editor.param_value_changed(id, normalized_value);
        }
    }

    fn param_modulation_changed(&self, id: &str, modulation_offset: f32) {
        if let Some(editor) = &self.inner {
            editor.param_modulation_changed(id, modulation_offset);
        }
    }
}

impl Drop for WindowHandle {
    fn drop(&mut self) {
        self.params.editor_state.set_open(false);
        self.hub.set_editor_open(false);
        // A closed window records nothing; the drops count starts again with the next window.
        self.hub.record.set_armed(false);
        self.hub.record.reset_dropped();
        // Closing the panel is a natural point to save: take the state now, off this thread.
        self.hub.save_soon();
    }
}

/// The editor in one window.
struct Page {
    state: Arc<Mutex<State>>,
    params: Arc<VxtParams>,
    gui: Option<GuiContext>,
    ctx: Option<egui::Context>,
    keys: Arc<KeyboardBridge>,
    repaint: RepaintNotifier,
    last: Arc<Mutex<Option<Last>>>,
    /// The size the window should open at, until its first frame.
    wanted: Option<(u32, u32)>,
}

impl NiceEguiApp for Page {
    fn build(&mut self, ctx: egui::Context, gui: GuiContext, frame: &mut Frame) -> Result<(), HandlerError> {
        frame.set_keyboard_bridge(Arc::clone(&self.keys));
        editor::build(&ctx, &mut lock(&self.state));
        self.gui = Some(gui);
        self.ctx = Some(ctx);
        Ok(())
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a window's size in points")]
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame) {
        let Some(gui) = &self.gui else { return };
        let real = frame.baseview_window().size().logical;
        let real = (real.width.round() as u32, real.height.round() as u32);
        let editor_state = &self.params.editor_state;
        if let Some(wanted) = self.wanted.take().filter(|wanted| *wanted != real) {
            editor_state.set_requested_size(wanted);
        }
        editor_state.set_size(real);
        editor::update(ui, &gui.param_setter(), &mut lock(&self.state));
        // After the zoom, which also asks for a size: the last request of a frame counts.
        if let Some(size) = editor_state.take_requested_size() {
            zerosize_ui::window::request_size(ui.ctx(), size);
        }
        // The synth changes what the editor shows at any time.
        self.repaint.request_repaint();
    }

    fn resized(&mut self, size: WindowSize) {
        // The scale here has egui's zoom in it.
        let zoom = self.ctx.as_ref().map_or(1.0, |ctx| f64::from(ctx.zoom_factor()));
        *lock(&self.last) = Some(Last::of(WindowSize::from_physical(size.physical, size.scale_factor / zoom)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The editor of an instance whose saved size is `size`.
    fn editor_with_size(size: (u32, u32)) -> HostWindow {
        let plugin = crate::VxtEmulator::with_settings(crate::settings::Global::default());
        plugin.params.editor_state.set_size(size);
        HostWindow::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params))
    }

    fn native((width, height): (u32, u32)) -> NativeSize<u32> {
        NativeSize::from_size(LogicalSize::new(width, height).into(), 1.0)
    }

    #[test]
    fn a_host_asking_for_the_size_before_spawn_gets_the_pinned_size() {
        // A project saved by an older build (1040 x 606) opens at the default size.
        assert_eq!(editor_with_size((1040, 606)).size(), native(crate::default_editor_size()));
        // A saved size that is the design's shape at a scale in range is kept.
        let kept = crate::window_scale::scaled_size(EDITOR_SIZE, 0.75);
        assert_eq!(editor_with_size(kept).size(), native(kept));
    }

    /// While the window is open the host is told its real size, whatever its shape.
    #[test]
    fn the_open_windows_size_is_left_alone() {
        let editor = editor_with_size((800, 600));
        *lock(&editor.last) = Some(Last { size: native((900, 600)), display: 1.0 });
        editor.params.editor_state.set_open(true);
        assert_eq!(editor.size(), native((900, 600)));
        editor.params.editor_state.set_open(false);
        assert_eq!(editor.size(), native((800, 600)));
    }

    #[test]
    fn the_host_may_resize_within_the_grips_range() {
        let adjusted = |size| HINT.adjust_size(native(size), native((800, 600)), 1.0);
        assert_eq!(adjusted((100, 75)), native(crate::window_scale::scaled_size(EDITOR_SIZE, MIN_SCALE)));
        assert_eq!(adjusted((4000, 3000)), native(crate::window_scale::scaled_size(EDITOR_SIZE, MAX_SCALE)));
        assert_eq!(adjusted((1024, 768)), native((1024, 768)));
    }
}
