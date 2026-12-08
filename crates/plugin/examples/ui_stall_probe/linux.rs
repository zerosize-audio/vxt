//! Linux (X11): the host window the editor is embedded in, the OpenGL check, what is left of the
//! plugin while the probe takes it down, and a crash reporter.
//!
//! - **Host window**: a plain top-level X11 window on the probe's own Xlib connection (Xlib and GLX
//!   are loaded at run time through `x11-dl`), its events drained by the main thread's loop. The
//!   editor's own window is baseview's, on baseview's connection and thread.
//! - **OpenGL check**: an OpenGL 3.2 core context through GLX (what baseview asks for) on a small
//!   window of its own, and the renderer's name, before the editor is opened: baseview panics
//!   inside the plugin, which aborts the host, when it cannot get one.
//! - **The editor's thread**: baseview opens the editor on a thread of its own without a name, and
//!   an unnamed thread keeps the name of the thread that started it (Linux copies `comm` on clone;
//!   Rust's std names a thread only when given a name). So the main thread is named
//!   [`EDITOR_OPEN_NAME`] while the plugin's `set_parent` / `attached` runs, and the threads it
//!   starts then carry that name for good. The census also lists every thread that appeared during
//!   the open (a diff of `/proc/self/task`), which catches the ones that name themselves (Mesa's).
//! - **Census** at each named checkpoint of the way down: every thread of the process
//!   (`/proc/self/task/*/comm` and its state), the plugin's marked `[plugin ...]` (named `vxt-*`,
//!   `sh4-jit-*` or `bg-worker` (nih-plug), or the editor's thread above), and whether the plugin's
//!   `.so` is still mapped (`/proc/self/maps`).
//! - **Crash reporter**: a `SIGSEGV` / `SIGBUS` / `SIGILL` handler (`sigaction`, `SA_SIGINFO`) that
//!   writes one line with plain `write` calls (async-signal-safe, no allocation, no lock): the
//!   signal, the fault address and the instruction address and whether each lies in the plugin's
//!   mapping as it was recorded at load, the thread, the last checkpoint and whether the library was
//!   unloaded; then it restores the default action and raises the signal again, so the process
//!   still dies of it.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_int, c_ulong, c_void};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use x11_dl::glx::{self, Glx};
use x11_dl::xlib::{self, Xlib};

/// The main thread's name while the plugin opens its editor: threads it starts then inherit it.
pub const EDITOR_OPEN_NAME: &str = "probe-edit-open";

// ---------------------------------------------------------------------------------------------
// The host window

struct Host {
    xlib: Xlib,
    display: *mut xlib::Display,
    window: c_ulong,
}

thread_local! {
    /// The host window, on the main thread.
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// Create the host's top-level window, `w` x `h`, mapped (waits up to 2 s for the server to say so).
pub fn create_host_window(w: u32, h: u32) -> Result<c_ulong, String> {
    let xlib = Xlib::open().map_err(|e| format!("libX11: {e}"))?;
    // SAFETY: Xlib calls on this thread's own connection, with valid arguments.
    unsafe {
        let display = (xlib.XOpenDisplay)(ptr::null());
        if display.is_null() {
            return Err(format!("XOpenDisplay failed (DISPLAY={:?})", std::env::var_os("DISPLAY")));
        }
        let screen = (xlib.XDefaultScreen)(display);
        let black = (xlib.XBlackPixel)(display, screen);
        let window = (xlib.XCreateSimpleWindow)(display, (xlib.XRootWindow)(display, screen), 0, 0, w, h, 0, black, black);
        if window == 0 {
            (xlib.XCloseDisplay)(display);
            return Err("XCreateSimpleWindow failed".into());
        }
        (xlib.XSelectInput)(display, window, xlib::StructureNotifyMask | xlib::ExposureMask);
        (xlib.XStoreName)(display, window, c"VXT UI stall probe".as_ptr());
        (xlib.XMapWindow)(display, window);
        (xlib.XFlush)(display);
        let until = Instant::now() + Duration::from_secs(2);
        let mut mapped = false;
        while !mapped && Instant::now() < until {
            while (xlib.XPending)(display) > 0 {
                let mut event: xlib::XEvent = std::mem::zeroed();
                (xlib.XNextEvent)(display, &raw mut event);
                mapped |= event.get_type() == xlib::MapNotify;
            }
            if !mapped {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        println!("probe: X11 host window 0x{window:X} {w} x {h}, {}", if mapped { "mapped" } else { "not mapped after 2 s" });
        HOST.with(|host| *host.borrow_mut() = Some(Host { xlib, display, window }));
        Ok(window)
    }
}

/// The host window's id (0 when there is none), what the plugin is given as its parent.
pub fn host_window() -> c_ulong {
    HOST.with(|host| host.borrow().as_ref().map_or(0, |h| h.window))
}

/// Resize the host window to the editor's size.
pub fn set_host_size(w: u32, h: u32) {
    HOST.with(|host| {
        if let Some(host) = host.borrow().as_ref() {
            // SAFETY: the host's own window and connection.
            unsafe {
                (host.xlib.XResizeWindow)(host.display, host.window, w.max(1), h.max(1));
                (host.xlib.XFlush)(host.display);
            }
        }
    });
}

/// Take the host window's waiting events off the queue (a host's UI thread handles them). Returns
/// how many there were.
pub fn pump_x_events() -> u32 {
    HOST.with(|host| {
        let Ok(host) = host.try_borrow() else { return 0 };
        let Some(host) = host.as_ref() else { return 0 };
        let mut n = 0;
        // SAFETY: the host's own connection, on its thread.
        unsafe {
            while (host.xlib.XPending)(host.display) > 0 {
                let mut event: xlib::XEvent = std::mem::zeroed();
                (host.xlib.XNextEvent)(host.display, &raw mut event);
                n += 1;
            }
        }
        n
    })
}

/// Destroy the host window (the X server destroys the editor's window under it too, if it is still
/// there) and close the connection.
pub fn destroy_host() {
    if let Some(host) = HOST.with(|host| host.borrow_mut().take()) {
        // SAFETY: the host's own window and connection, closed once.
        unsafe {
            (host.xlib.XDestroyWindow)(host.display, host.window);
            (host.xlib.XSync)(host.display, 0);
            (host.xlib.XCloseDisplay)(host.display);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The OpenGL check

/// The last X error the check's handler saw (code + 0x100, 0 for none).
static X_ERROR: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn on_x_error(_display: *mut xlib::Display, event: *mut xlib::XErrorEvent) -> c_int {
    // SAFETY: Xlib passes a valid error event for the call.
    let code = unsafe { (*event).error_code };
    X_ERROR.store(0x100 | u32::from(code), Ordering::Relaxed);
    0
}

/// Whether an OpenGL 3.2 core context (what baseview asks for) can be made here, and the
/// renderer's name.
pub fn gl_check() -> Result<String, String> {
    let xlib = Xlib::open().map_err(|e| format!("libX11: {e}"))?;
    let glx = Glx::open().map_err(|e| format!("libGL: {e}"))?;
    // SAFETY: Xlib and GLX calls on a connection of this function's own, closed before return.
    unsafe {
        let display = (xlib.XOpenDisplay)(ptr::null());
        if display.is_null() {
            return Err(format!("XOpenDisplay failed (DISPLAY={:?})", std::env::var_os("DISPLAY")));
        }
        let result = gl_check_on(&xlib, &glx, display);
        (xlib.XCloseDisplay)(display);
        result
    }
}

/// The check on `display`: a framebuffer config, a window with its visual, a 3.2 core context
/// made current on it, the strings; everything made here is released before return.
unsafe fn gl_check_on(xlib: &Xlib, glx: &Glx, display: *mut xlib::Display) -> Result<String, String> {
    type CreateContextAttribs =
        unsafe extern "C" fn(*mut xlib::Display, glx::GLXFBConfig, glx::GLXContext, xlib::Bool, *const c_int) -> glx::GLXContext;
    type GetString = unsafe extern "C" fn(u32) -> *const u8;
    // SAFETY: as the caller says.
    unsafe {
        let screen = (xlib.XDefaultScreen)(display);
        let attribs = [
            glx::GLX_X_RENDERABLE,
            1,
            glx::GLX_DRAWABLE_TYPE,
            glx::GLX_WINDOW_BIT,
            glx::GLX_RENDER_TYPE,
            glx::GLX_RGBA_BIT,
            glx::GLX_DOUBLEBUFFER,
            1,
            glx::GLX_RED_SIZE,
            8,
            glx::GLX_GREEN_SIZE,
            8,
            glx::GLX_BLUE_SIZE,
            8,
            0,
        ];
        let mut count = 0;
        let configs = (glx.glXChooseFBConfig)(display, screen, attribs.as_ptr(), &raw mut count);
        if configs.is_null() || count == 0 {
            return Err("no GLX framebuffer config (RGB 8-8-8, double-buffered, for a window)".into());
        }
        let config = *configs;
        (xlib.XFree)(configs.cast());
        let info = (glx.glXGetVisualFromFBConfig)(display, config);
        if info.is_null() {
            return Err("glXGetVisualFromFBConfig gave no visual".into());
        }
        let root = (xlib.XRootWindow)(display, screen);
        let colormap = (xlib.XCreateColormap)(display, root, (*info).visual, xlib::AllocNone);
        let mut attributes: xlib::XSetWindowAttributes = std::mem::zeroed();
        attributes.colormap = colormap;
        let window = (xlib.XCreateWindow)(
            display,
            root,
            0,
            0,
            64,
            64,
            0,
            (*info).depth,
            xlib::InputOutput.cast_unsigned(),
            (*info).visual,
            xlib::CWColormap | xlib::CWBorderPixel,
            &raw mut attributes,
        );
        (xlib.XFree)(info.cast());
        let result = match (glx.glXGetProcAddress)(c"glXCreateContextAttribsARB".as_ptr().cast()) {
            None => Err("no glXCreateContextAttribsARB".to_owned()),
            Some(f) => {
                let create: CreateContextAttribs = std::mem::transmute(f);
                // GLX_CONTEXT_MAJOR/MINOR_VERSION_ARB 3.2, GLX_CONTEXT_PROFILE_MASK_ARB core.
                let attribs = [0x2091, 3, 0x2092, 2, 0x9126, 1, 0];
                X_ERROR.store(0, Ordering::Relaxed);
                let previous = (xlib.XSetErrorHandler)(Some(on_x_error));
                let context = create(display, config, ptr::null_mut(), 1, attribs.as_ptr());
                (xlib.XSync)(display, 0);
                (xlib.XSetErrorHandler)(previous);
                let error = X_ERROR.load(Ordering::Relaxed);
                if context.is_null() || error != 0 {
                    if !context.is_null() {
                        (glx.glXDestroyContext)(display, context);
                    }
                    Err(format!("no OpenGL 3.2 core context (X error {})", error & 0xFF))
                } else {
                    let result = if (glx.glXMakeCurrent)(display, window, context) == 0 {
                        Err("glXMakeCurrent failed".to_owned())
                    } else {
                        let get = (glx.glXGetProcAddress)(c"glGetString".as_ptr().cast());
                        let text = |name: u32| {
                            let Some(get) = get else { return String::from("?") };
                            let get: GetString = std::mem::transmute(get);
                            let s = get(name);
                            if s.is_null() { String::from("?") } else { CStr::from_ptr(s.cast()).to_string_lossy().into_owned() }
                        };
                        let renderer = format!("{} / {} / {}", text(0x1F00), text(0x1F01), text(0x1F02));
                        (glx.glXMakeCurrent)(display, 0, ptr::null_mut());
                        Ok(renderer)
                    };
                    (glx.glXDestroyContext)(display, context);
                    result
                }
            }
        };
        (xlib.XDestroyWindow)(display, window);
        (xlib.XFreeColormap)(display, colormap);
        (xlib.XSync)(display, 0);
        result
    }
}

// ---------------------------------------------------------------------------------------------
// Threads

/// One thread of the process.
struct Task {
    tid: u32,
    name: String,
    /// The state letter from `/proc/self/task/<tid>/stat` (R, S, D, Z...).
    state: char,
}

fn tasks() -> Vec<Task> {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return Vec::new() };
    let mut tasks: Vec<Task> = dir
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok()))
        .map(|tid: u32| {
            let base = format!("/proc/self/task/{tid}");
            let name = std::fs::read_to_string(format!("{base}/comm")).map(|s| s.trim_end().to_owned()).unwrap_or_default();
            // `pid (comm) S ...`: the state follows the last `)`.
            let state = std::fs::read_to_string(format!("{base}/stat"))
                .ok()
                .and_then(|s| s.rfind(')').and_then(|i| s[i + 1..].trim_start().chars().next()))
                .unwrap_or('?');
            Task { tid, name, state }
        })
        .collect();
    tasks.sort_by_key(|t| t.tid);
    tasks
}

/// The threads that appeared while the editor opened.
static EDITOR_OPEN_THREADS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
/// Before the open: the threads then, and the main thread's own name.
static BEFORE_OPEN: Mutex<Option<(BTreeSet<u32>, String)>> = Mutex::new(None);

fn set_thread_name(name: &str) {
    if let Ok(name) = CString::new(name) {
        // SAFETY: names the calling thread; the kernel copies at most 15 bytes and the NUL.
        unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
    }
}

fn own_thread_name() -> String {
    // SAFETY: plain call.
    let tid = unsafe { libc::gettid() };
    std::fs::read_to_string(format!("/proc/self/task/{tid}/comm")).map(|s| s.trim_end().to_owned()).unwrap_or_default()
}

/// Call on the main thread right before the plugin opens its editor (`set_parent`, `attached`).
pub fn editor_opening() {
    let before = tasks().into_iter().map(|t| t.tid).collect();
    let name = own_thread_name();
    if let Ok(mut b) = BEFORE_OPEN.lock() {
        *b = Some((before, name));
    }
    set_thread_name(EDITOR_OPEN_NAME);
}

/// Call on the main thread right after the plugin opened its editor: the main thread's name back,
/// and the threads that appeared, printed.
pub fn editor_opened() {
    let Some((before, name)) = BEFORE_OPEN.lock().ok().and_then(|mut b| b.take()) else { return };
    set_thread_name(&name);
    let new: Vec<Task> = tasks().into_iter().filter(|t| !before.contains(&t.tid)).collect();
    if let Ok(mut set) = EDITOR_OPEN_THREADS.lock() {
        set.extend(new.iter().map(|t| t.tid));
    }
    let list = new.iter().map(|t| format!("{} {:?}", t.tid, t.name)).collect::<Vec<_>>().join(", ");
    println!(
        "probe: threads started while the editor opened: {} ({}); the one named {EDITOR_OPEN_NAME:?} is the editor's window thread (baseview)",
        new.len(),
        if list.is_empty() { "none" } else { &list }
    );
}

/// What a thread is, for the census: `plugin` (the plugin's), `editor` (the editor's window
/// thread), `editor-open` (appeared while the editor opened, not the plugin's: Mesa's), `probe`,
/// `main`, or nothing.
fn role(t: &Task, editor_open: &BTreeSet<u32>) -> &'static str {
    let name = t.name.as_str();
    if t.tid == std::process::id() {
        "main"
    } else if name == EDITOR_OPEN_NAME {
        "editor"
    } else if name.starts_with("vxt-") || name.starts_with("sh4-jit-") || name == "bg-worker" {
        "plugin"
    } else if editor_open.contains(&t.tid) {
        "editor-open"
    } else if name.starts_with("probe-") {
        "probe"
    } else {
        ""
    }
}

// ---------------------------------------------------------------------------------------------
// The plugin's mapping

/// The plugin's `.so` as loaded (canonical path), and the range of its mappings then.
static PLUGIN_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static PLUGIN_START: AtomicUsize = AtomicUsize::new(0);
static PLUGIN_END: AtomicUsize = AtomicUsize::new(0);

/// The mappings of `path` in `/proc/self/maps`: (start, end).
fn mappings_of(path: &Path) -> Vec<(usize, usize)> {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return Vec::new() };
    let mut found = Vec::new();
    for line in maps.lines() {
        // `start-end perms offset dev inode   path`: the path is what follows the fifth field.
        let mut rest = line;
        for _ in 0..5 {
            rest = rest.trim_start();
            rest = &rest[rest.find(' ').unwrap_or(rest.len())..];
        }
        let mapped = rest.trim_start();
        let mapped = mapped.strip_suffix(" (deleted)").unwrap_or(mapped);
        if Path::new(mapped) != path {
            continue;
        }
        let range = line.split(' ').next().and_then(|r| r.split_once('-'));
        if let Some((a, b)) = range
            && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
        {
            found.push((a, b));
        }
    }
    found
}

/// Record the plugin's mapping right after it is loaded, and print it.
pub fn note_plugin_image(binary: &Path) {
    let path = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let maps = mappings_of(&path);
    let start = maps.iter().map(|m| m.0).min().unwrap_or(0);
    let end = maps.iter().map(|m| m.1).max().unwrap_or(0);
    PLUGIN_START.store(start, Ordering::Release);
    PLUGIN_END.store(end, Ordering::Release);
    println!("probe: plugin image {} at 0x{start:X}..0x{end:X} ({} mappings)", path.display(), maps.len());
    if let Ok(mut p) = PLUGIN_PATH.lock() {
        *p = Some(path);
    }
}

/// Whether the plugin's `.so` is mapped now, in words.
fn plugin_image_state() -> String {
    let Some(path) = PLUGIN_PATH.lock().ok().and_then(|p| p.clone()) else { return "not loaded yet".into() };
    match mappings_of(&path).len() {
        0 => "unmapped".into(),
        n => format!("still mapped ({n} mappings)"),
    }
}

/// After `dlclose`: whether the loader still has the library (`dlopen` with `RTLD_NOLOAD` finds
/// it), and whether it is still mapped. glibc keeps an object loaded while it has references, or
/// thread-local destructors still to run on threads that are alive.
pub fn after_unload(binary: &Path) {
    UNLOADED.store(true, Ordering::Release);
    let path = PLUGIN_PATH.lock().ok().and_then(|p| p.clone()).unwrap_or_else(|| binary.to_path_buf());
    let loaded = CString::new(path.as_os_str().as_encoded_bytes()).is_ok_and(|c| {
        // SAFETY: a NUL-terminated path; RTLD_NOLOAD loads nothing, and a handle it gives back is
        // closed again at once (it took one more reference).
        unsafe {
            let handle = libc::dlopen(c.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_LAZY);
            if !handle.is_null() {
                libc::dlclose(handle);
            }
            !handle.is_null()
        }
    });
    println!(
        "probe: after dlclose the loader {} the library; its image is {}",
        if loaded { "still has" } else { "no longer has" },
        plugin_image_state()
    );
}

// ---------------------------------------------------------------------------------------------
// Census

/// Print every thread of the process, then a summary line for `checkpoint`.
pub fn census(checkpoint: &str) {
    set_checkpoint(checkpoint);
    let editor_open = EDITOR_OPEN_THREADS.lock().map(|s| s.clone()).unwrap_or_default();
    let all = tasks();
    let mut plugin = Vec::new();
    let mut with_editor = 0;
    for t in &all {
        let role = role(t, &editor_open);
        let mark = match role {
            "plugin" => " [plugin]".to_owned(),
            "editor" => " [plugin: the editor's window thread]".to_owned(),
            "editor-open" => " [started while the editor opened]".to_owned(),
            "" => String::new(),
            other => format!(" ({other})"),
        };
        println!("probe: census thread {} name={:?} state={}{mark}", t.tid, t.name, t.state);
        match role {
            "plugin" => plugin.push(format!("{} {}", t.name, t.tid)),
            "editor" => plugin.push(format!("editor window thread {}", t.tid)),
            "editor-open" => with_editor += 1,
            _ => {}
        }
    }
    let editor_alive = all.iter().any(|t| role(t, &editor_open) == "editor");
    println!(
        "probe: census {checkpoint}: {} threads; the plugin's alive: {} ({}); the editor's window thread {}; other threads started with the editor alive: {with_editor}; plugin image {}; faults so far: {}",
        all.len(),
        plugin.len(),
        if plugin.is_empty() { "none".to_owned() } else { plugin.join(", ") },
        if editor_alive { "ALIVE" } else { "gone" },
        plugin_image_state(),
        FAULTS.load(Ordering::Relaxed),
    );
}

// ---------------------------------------------------------------------------------------------
// Crash reporter

/// The checkpoint names, so the handler can print the last one without a lock.
const CHECKPOINTS: [&str; 8] =
    ["run", "after-editor-close", "after-plugin-destroy", "after-pump", "after-unload", "after-host-destroy", "exit", "(other)"];
static LAST_CHECKPOINT: AtomicUsize = AtomicUsize::new(0);
static UNLOADED: AtomicBool = AtomicBool::new(false);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
/// Faults seen, and whether a report is being written.
static FAULTS: AtomicU32 = AtomicU32::new(0);
static REPORTING: AtomicBool = AtomicBool::new(false);
/// At most this many fault lines.
const MAX_REPORTS: u32 = 5;

fn set_checkpoint(name: &str) {
    let i = CHECKPOINTS.iter().position(|&c| c == name).unwrap_or(CHECKPOINTS.len() - 1);
    LAST_CHECKPOINT.store(i, Ordering::Release);
}

/// Install the handler for `SIGSEGV`, `SIGBUS` and `SIGILL`. Call on the main thread, first.
pub fn install_crash_reporter() {
    // SAFETY: plain calls; the handler is a static function that lives as long as the process.
    unsafe {
        MAIN_TID.store(u32::try_from(libc::gettid()).unwrap_or(0), Ordering::Relaxed);
        let mut ok = true;
        for signal in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL] {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&raw mut action.sa_mask);
            ok &= libc::sigaction(signal, &raw const action, ptr::null_mut()) == 0;
        }
        println!(
            "probe: crash reporter {} (SIGSEGV, SIGBUS, SIGILL; main thread {})",
            if ok { "installed" } else { "NOT fully installed (sigaction failed)" },
            MAIN_TID.load(Ordering::Relaxed)
        );
    }
}

/// A line built on the stack, for the signal handler: no allocation, cut at its capacity.
struct Line {
    bytes: [u8; 512],
    len: usize,
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let n = s.len().min(self.bytes.len() - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// ` [plugin +0x...]` when `address` lies in the plugin's mapping as recorded at load.
fn write_plugin_offset(line: &mut Line, address: usize) {
    let (start, end) = (PLUGIN_START.load(Ordering::Acquire), PLUGIN_END.load(Ordering::Acquire));
    if start != 0 && (start..end).contains(&address) {
        let _ = write!(line, " [plugin +0x{:X}]", address - start);
    } else {
        let _ = write!(line, " [not the plugin's]");
    }
}

fn signal_name(signal: c_int) -> &'static str {
    match signal {
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGBUS => "SIGBUS",
        libc::SIGILL => "SIGILL",
        _ => "signal",
    }
}

/// The faulting instruction's address, from the signal's context.
unsafe fn instruction_address(context: *mut c_void) -> Option<usize> {
    if context.is_null() {
        return None;
    }
    let context = context.cast::<libc::ucontext_t>();
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the kernel's context for this signal; `REG_RIP` indexes its registers.
    return usize::try_from(unsafe { (*context).uc_mcontext.gregs[libc::REG_RIP.cast_unsigned() as usize] }.cast_unsigned()).ok();
    #[cfg(target_arch = "aarch64")]
    // SAFETY: as above.
    return usize::try_from(unsafe { (*context).uc_mcontext.pc }).ok();
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = context;
        None
    }
}

/// The signal handler: one line, then the default action again.
extern "C" fn on_signal(signal: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let n = FAULTS.fetch_add(1, Ordering::AcqRel);
    if n < MAX_REPORTS && !REPORTING.swap(true, Ordering::Acquire) {
        let mut line = Line { bytes: [0; 512], len: 0 };
        // SAFETY: the kernel's siginfo and context for this signal; `gettid`, `open`, `read`,
        // `close` and `write` are async-signal-safe.
        unsafe {
            let code = info.as_ref().map_or(0, |i| i.si_code);
            let address = info.as_ref().map_or(0, |i| i.si_addr() as usize);
            let _ = write!(line, "probe: CRASH {} (code {code}) address 0x{address:X}", signal_name(signal));
            write_plugin_offset(&mut line, address);
            if let Some(pc) = instruction_address(context) {
                let _ = write!(line, "; instruction at 0x{pc:X}");
                write_plugin_offset(&mut line, pc);
            }
            let tid = u32::try_from(libc::gettid()).unwrap_or(0);
            let _ = write!(line, "; thread {tid}");
            let mut name = [0u8; 32];
            let fd = libc::open(c"/proc/thread-self/comm".as_ptr(), libc::O_RDONLY);
            if fd >= 0 {
                let got = libc::read(fd, name.as_mut_ptr().cast(), name.len());
                libc::close(fd);
                if let Ok(got) = usize::try_from(got)
                    && let Ok(s) = std::str::from_utf8(&name[..got])
                {
                    let _ = write!(line, " {:?}", s.trim_end());
                }
            }
            if tid == MAIN_TID.load(Ordering::Relaxed) {
                let _ = write!(line, " (the main thread)");
            }
            let checkpoint = CHECKPOINTS.get(LAST_CHECKPOINT.load(Ordering::Acquire)).copied().unwrap_or("?");
            let _ = write!(
                line,
                "; last checkpoint {checkpoint}; library {}; plugin image recorded at 0x{:X}..0x{:X}",
                if UNLOADED.load(Ordering::Acquire) { "dlclose'd" } else { "loaded" },
                PLUGIN_START.load(Ordering::Acquire),
                PLUGIN_END.load(Ordering::Acquire)
            );
            line.len = line.len.min(line.bytes.len() - 1);
            line.bytes[line.len] = b'\n';
            line.len += 1;
            libc::write(1, line.bytes.as_ptr().cast(), line.len);
        }
        REPORTING.store(false, Ordering::Release);
    }
    // SAFETY: the default action back, then the signal again: it is blocked while this handler
    // runs, so it is delivered when the handler returns (a fault would also recur on return).
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(signal, &raw const action, ptr::null_mut());
        libc::raise(signal);
    }
}
