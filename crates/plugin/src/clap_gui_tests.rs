//! The CLAP wrapper with an editor whose window goes away by itself, and a host that destroys the editor as soon as
//! it is told, as REAPER does.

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
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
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

unsafe extern "C" fn host_get_extension(_: *const clap_host, id: *const c_char) -> *const c_void {
    // SAFETY: the wrapper passes the name of an extension.
    if unsafe { CStr::from_ptr(id) } == CLAP_EXT_GUI { (&raw const HOST_GUI).cast() } else { ptr::null() }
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

#[test]
fn a_host_may_destroy_the_editor_as_soon_as_its_window_is_gone() {
    let host = clap_host {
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
    };
    let api = if cfg!(windows) {
        CLAP_WINDOW_API_WIN32
    } else if cfg!(target_os = "macos") {
        CLAP_WINDOW_API_COCOA
    } else {
        CLAP_WINDOW_API_X11
    };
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
