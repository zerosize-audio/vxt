//! The CLAP wrapper with an editor whose window goes away by itself, and a host that destroys the editor as soon as
//! it is told, as REAPER does. Also a host that loads a project on a thread that only stands in for the main one.

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::ffi::{CStr, c_char, c_void};
use std::fmt;
use std::ptr;
use std::sync::Arc;

use clap_sys::ext::gui::{
    CLAP_EXT_GUI, CLAP_WINDOW_API_COCOA, CLAP_WINDOW_API_WIN32, CLAP_WINDOW_API_X11, clap_host_gui, clap_plugin_gui,
    clap_window, clap_window_handle,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::CLAP_VERSION;
use nice_plug::context::gui::GuiContext;
use nice_plug::editor::dpi::NativeSize;
use nice_plug::editor::{Editor, EditorHandle, HostCallbacks, HostMethods, ParentWindowHandle, SpawnedEditor};
use nice_plug::prelude::*;
use nice_plug::wrapper::clap::Wrapper;

use crate::kind::{Instrument, Kind as _};

thread_local! {
    static PLUGIN: Cell<*const clap_plugin> = const { Cell::new(ptr::null()) };
    /// How often the host was told that the window is gone.
    static TOLD: Cell<u32> = const { Cell::new(0) };
    static HANDLES: Cell<u32> = const { Cell::new(0) };
    /// How often the editor heard of a loaded state on this thread.
    static LOADED: Cell<u32> = const { Cell::new(0) };
}

#[derive(Debug)]
struct NoWindow;

impl fmt::Display for NoWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("there is no window")
    }
}

impl Error for NoWindow {}

struct LostWindow;

struct Handle;

impl Drop for Handle {
    fn drop(&mut self) {
        HANDLES.set(HANDLES.get() - 1);
    }
}

impl Editor for LostWindow {
    type Handle = Handle;

    fn spawn(
        &self,
        _: Option<ParentWindowHandle>,
        _: bool,
        _: Option<f64>,
        _: GuiContext,
        host: Option<HostMethods>,
    ) -> Result<SpawnedEditor<Handle>, Box<dyn Error>> {
        HANDLES.set(HANDLES.get() + 1);
        Ok(SpawnedEditor { handle: Handle, window: RefCell::new(host.ok_or(NoWindow)?.callbacks) })
    }

    fn size(&self) -> NativeSize<u32> {
        NativeSize::new(100, 100)
    }
}

/// Its window is lost while it gets a parent, and again while it is resized.
impl EditorHandle for Handle {
    type Window = RefCell<Box<dyn HostCallbacks>>;
    type Error = NoWindow;

    fn run_until_closed(_: Self::Window) -> Result<(), NoWindow> {
        Ok(())
    }
    fn set_parent(&self, _: ParentWindowHandle, window: &Self::Window) -> Result<(), NoWindow> {
        window.borrow_mut().destroyed();
        Err(NoWindow)
    }
    fn show(&self, _: &Self::Window) -> Result<(), NoWindow> {
        Ok(())
    }
    fn hide(&self, _: &Self::Window) -> Result<(), NoWindow> {
        Ok(())
    }
    fn set_size(&self, _: NativeSize<u32>, window: &Self::Window) -> Result<(), NoWindow> {
        window.borrow_mut().destroyed();
        assert_eq!(HANDLES.get(), 1, "the editor lives until its own call ends");
        Err(NoWindow)
    }
    fn host_main_thread_callback(&self, _: &Self::Window) {}
    fn param_value_changed(&self, _: &str, _: f32) {}
    fn param_modulation_changed(&self, _: &str, _: f32) {}
    fn state_changed(&self) {
        LOADED.set(LOADED.get() + 1);
    }
}

#[derive(Default)]
struct Probe {
    params: Arc<ProbeParams>,
}

#[derive(Params, Default)]
struct ProbeParams {}

impl Plugin for Probe {
    const NAME: &'static str = "window probe";
    const VENDOR: &'static str = "vxt tests";
    const URL: &'static str = "";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = "0";
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = Instrument::AUDIO_IO_LAYOUTS;
    type SysExMessage = ();
    type BackgroundTask = ();
    type Editor = LostWindow;

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn editor(&mut self, _: AsyncExecutor<Self>) -> Option<LostWindow> {
        Some(LostWindow)
    }

    fn process(&mut self, _: &mut Buffer, _: &mut AuxiliaryBuffers, _: &mut impl ProcessContext<Self>) -> ProcessStatus {
        ProcessStatus::Normal
    }
}

impl ClapPlugin for Probe {
    const CLAP_ID: &'static str = "dev.vxt.tests.window-probe";
    const CLAP_DESCRIPTION: Option<&'static str> = None;
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::Instrument];
}

static HOST_GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(host_request),
    request_resize: Some(host_resize),
    request_show: Some(host_show),
    request_hide: Some(host_show),
    closed: Some(host_closed),
};

/// Every thread that asks is the main one.
static HOST_THREAD_CHECK: clap_host_thread_check =
    clap_host_thread_check { is_main_thread: Some(host_show), is_audio_thread: Some(host_show) };

unsafe extern "C" fn host_get_extension(_: *const clap_host, id: *const c_char) -> *const c_void {
    // SAFETY: the wrapper passes the name of an extension.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_GUI {
        (&raw const HOST_GUI).cast()
    } else if id == CLAP_EXT_THREAD_CHECK {
        (&raw const HOST_THREAD_CHECK).cast()
    } else {
        ptr::null()
    }
}
unsafe extern "C" fn host_request(_: *const clap_host) {}
unsafe extern "C" fn host_resize(_: *const clap_host, _: u32, _: u32) -> bool {
    true
}
unsafe extern "C" fn host_show(_: *const clap_host) -> bool {
    true
}
unsafe extern "C" fn host_closed(_: *const clap_host, _: bool) {
    TOLD.set(TOLD.get() + 1);
    let plugin = PLUGIN.get();
    // SAFETY: the test keeps the plugin alive.
    unsafe { gui(plugin).destroy.unwrap()(plugin) };
}

unsafe fn gui<'a>(plugin: *const clap_plugin) -> &'a clap_plugin_gui {
    // SAFETY: the plugin is alive, and the extension lives as long.
    unsafe { &*(*plugin).get_extension.unwrap()(plugin, CLAP_EXT_GUI.as_ptr()).cast::<clap_plugin_gui>() }
}

fn host() -> clap_host {
    clap_host {
        clap_version: CLAP_VERSION,
        host_data: ptr::null_mut(),
        name: c"window test".as_ptr(),
        vendor: c"vxt".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(host_get_extension),
        request_restart: Some(host_request),
        request_process: Some(host_request),
        request_callback: Some(host_request),
    }
}

fn api() -> &'static CStr {
    if cfg!(windows) {
        CLAP_WINDOW_API_WIN32
    } else if cfg!(target_os = "macos") {
        CLAP_WINDOW_API_COCOA
    } else {
        CLAP_WINDOW_API_X11
    }
}

#[test]
fn a_host_may_destroy_the_editor_as_soon_as_its_window_is_gone() {
    let (host, api) = (host(), api());
    let parent = clap_window { api: api.as_ptr(), specific: clap_window_handle { ptr: ptr::dangling_mut() } };
    // SAFETY: one instance on one thread, and every pointer alive until `destroy`, which releases the `Arc` that
    // `into_raw` leaked. The probe never looks at the window.
    unsafe {
        let wrapper = Wrapper::<Probe>::new(&raw const host);
        let plugin: *const clap_plugin = (*Arc::into_raw(wrapper)).clap_plugin.as_ptr();
        PLUGIN.set(plugin);
        assert!((*plugin).init.unwrap()(plugin), "init");
        let gui = gui(plugin);

        assert!(gui.create.unwrap()(plugin, api.as_ptr(), false), "the editor is made");
        assert!(!gui.set_parent.unwrap()(plugin, &raw const parent), "it has no window");
        assert_eq!(TOLD.get(), 0, "the host has its answer already");
        assert_eq!(HANDLES.get(), 1);

        gui.set_size.unwrap()(plugin, 200, 200);
        assert_eq!(TOLD.get(), 1, "a window lost later is reported");
        assert_eq!(HANDLES.get(), 0, "and the host destroyed the editor");

        assert!(gui.create.unwrap()(plugin, api.as_ptr(), false), "it can be made again");
        gui.destroy.unwrap()(plugin);
        assert_eq!(HANDLES.get(), 0);
        (*plugin).destroy.unwrap()(plugin);
    }
}

unsafe extern "C" fn write(stream: *const clap_ostream, data: *const c_void, size: u64) -> i64 {
    // SAFETY: `ctx` is the test's vector, and `data` holds `size` bytes.
    unsafe {
        let data = std::slice::from_raw_parts(data.cast::<u8>(), size as usize);
        (*(*stream).ctx.cast::<Vec<u8>>()).extend_from_slice(data);
    }
    size as i64
}

unsafe extern "C" fn read(stream: *const clap_istream, data: *mut c_void, size: u64) -> i64 {
    // SAFETY: `ctx` is the test's slice, and `data` has room for `size` bytes.
    unsafe {
        let from = &mut *(*stream).ctx.cast::<&[u8]>();
        let (now, later) = from.split_at(from.len().min(size as usize));
        ptr::copy_nonoverlapping(now.as_ptr(), data.cast(), now.len());
        *from = later;
        now.len() as i64
    }
}

/// The Audio Unit's wrapper does this when its host loads a project in the background.
#[test]
fn a_host_may_load_a_state_on_a_thread_that_stands_in_for_the_main_one() {
    struct Elsewhere(*const clap_plugin);
    // SAFETY: the test's thread waits while the other one uses the plugin.
    unsafe impl Send for Elsewhere {}
    // SAFETY: as above.
    unsafe impl Sync for Elsewhere {}

    let host = host();
    // SAFETY: as above, but that the state is loaded on another thread while this one waits.
    unsafe {
        let wrapper = Wrapper::<Probe>::new(&raw const host);
        let plugin: *const clap_plugin = (*Arc::into_raw(wrapper)).clap_plugin.as_ptr();
        assert!((*plugin).init.unwrap()(plugin), "init");
        let gui = gui(plugin);
        assert!(gui.create.unwrap()(plugin, api().as_ptr(), false), "the editor is made");

        let state = (*plugin).get_extension.unwrap()(plugin, CLAP_EXT_STATE.as_ptr()).cast::<clap_plugin_state>();
        let mut saved = Vec::<u8>::new();
        let to = clap_ostream { ctx: (&raw mut saved).cast(), write: Some(write) };
        assert!((*state).save.unwrap()(plugin, &raw const to), "save");

        let there = Elsewhere(plugin);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let Elsewhere(plugin) = { &there };
                let state = (**plugin).get_extension.unwrap()(*plugin, CLAP_EXT_STATE.as_ptr());
                let mut left = saved.as_slice();
                let from = clap_istream { ctx: (&raw mut left).cast(), read: Some(read) };
                assert!((*state.cast::<clap_plugin_state>()).load.unwrap()(*plugin, &raw const from), "load");
                assert_eq!(LOADED.get(), 0, "the editor is not called from here");
            });
        });
        assert_eq!(LOADED.get(), 0);
        (*plugin).on_main_thread.unwrap()(plugin);
        assert_eq!(LOADED.get(), 1, "the editor hears of it on its own thread");

        gui.destroy.unwrap()(plugin);
        (*plugin).destroy.unwrap()(plugin);
    }
}
