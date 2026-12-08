//! UI stall probe (GitHub issue #4: "GUI becomes unresponsive", Maschine 2 on Windows 10).
//!
//! A small but strict CLAP host. It loads the built bundle, activates one instance, runs `process`
//! on its own audio thread paced in real time, opens the plugin's editor inside a plain top-level
//! Win32 window (CLAP gui extension, `set_parent`, `show`) and pumps that window's message loop on
//! the main thread, the way a DAW's UI thread does. While it runs it measures:
//!
//! - **UI thread responsiveness**: a clock thread posts a ping to the main thread every 50 ms; how
//!   late each ping is handled is how long the UI thread could not answer. The clock thread also
//!   reports a stall while it is still going on, so a main thread that never comes back is seen.
//! - **Every plugin call made on the main thread**: `state.save` every 2 s (an autosaving host),
//!   `on_main_thread` for each `request_callback`, the gui calls, and the deactivate/activate of a
//!   restart. Also the longest message the plugin's own window handled (its frame) and how many
//!   frames it drew per second.
//! - **Engine status as the host can see it**: the `machine-state` field of the saved state stays
//!   empty until the engine is ready and its first delta is taken (`state=booting|ready`), and the
//!   output peak shows when notes (one every 10 s) start to sound (`audio`).
//! - **Whether input reaches the plugin** (Windows, with the GUI): every 5 s a mouse drag on the
//!   editor's OUT level ring (it is drawn both over the loading screen and in the editor) must
//!   change the `Output` parameter, seen as the plugin's parameter events and its value. After each
//!   drag the probe checks who holds the mouse capture, and clicks a band of the host window below
//!   the editor (a "host control") with real input to see whether the host still gets its clicks.
//!   Every 5 s the host also sets the `C1` parameter itself and checks that the value arrives.
//!
//! It handles the host callbacks the plugin makes as a strict host does: `request_restart`
//! deactivates and activates the plugin again on the main thread, `request_callback` calls
//! `on_main_thread`, `request_resize` resizes the window and calls `set_size`; each is counted.
//!
//! It also hosts the **VST3** build (what Maschine 2 loads), chosen by a `.vst3` bundle or
//! `--format vst3`: the same window, message loop, clock, measurements, input and lines, with the
//! VST3 lifecycle and host interfaces instead of CLAP's (see `ui_stall_probe/vst3.rs`). There a
//! `restartComponent` with `kLatencyChanged` or `kIoChanged` is the restart request, done as a strict
//! host does on its main thread, and `--set-state-every` loads the last saved state while processing.
//!
//! One line is printed per second and a summary at the end. The exit code is 1 if the main thread
//! stalled longer than `--stall-ms` (default 500) at any point, else 0.
//!
//! ```text
//! cargo build --release --example ui_stall_probe
//! cargo xtask bundle vxt-plugin --release
//! VXT_PACKAGE=/path/VSYNTHXTv202.zip target/release/examples/ui_stall_probe [BUNDLE] [options]
//!   BUNDLE             the .clap or .vst3 bundle (default: target/bundled/VXT Emulator.clap, or
//!                      .vst3 with --format vst3)
//!   --format F         clap or vst3 (default: from the bundle's extension)
//!   --set-state-every S  VST3: every S seconds load the last saved state (component `setState`)
//!                      on the main thread while processing, and time it
//!   --seconds N        run time (default 60)
//!   --block B          512 (default), 1024, or vary (sizes from 64 up to --max-block)
//!   --max-block N      the host's maximum block (default: the block, or 1024 for vary)
//!   --rate N           the host's sample rate (default 48000)
//!   --stall-ms N       a main-thread stall above this fails the run (default 500)
//!   --no-gui           do not open the editor (always so off Windows and Linux)
//!   --no-input         no synthetic mouse input
//!   --capture-steal    on the second drag, take the mouse capture away mid-drag (as a host that
//!                      reacts to the click would) and send the button-up to the host window
//!   --old-placement    leave the host window where Windows puts it and send the host-band click
//!                      even when another window is under it (the first CI runs did this)
//!   --phases           do not load the plugin: boot the engine directly with the plugin's cache
//!                      folder and print its status changes with times (time to Ready)
//!   --teardown MODE    the way down after the plugin is destroyed: unload-first (default: unload
//!                      the library, then destroy the host window), pump (dispatch the main
//!                      thread's messages first), host-first (destroy the host window, dispatch,
//!                      then unload)
//!   --teardown-pump-ms N  how long pump and host-first dispatch messages (default 200)
//! ```
//!
//! The way down prints `probe: checkpoint <name>` at each step (`after-editor-close`,
//! `after-plugin-destroy`, `after-pump`, `after-unload`, `after-host-destroy`, `exit`), so the log
//! shows the last step reached. On Windows each checkpoint also lists the process's windows and
//! threads with the module their procedure or start address is in, and a vectored exception handler
//! reports the first faults with their address and thread, and whether the address lies in the
//! plugin's image as it was mapped (see `ui_stall_probe/diag.rs`). On Linux each checkpoint lists
//! the process's threads by name, the plugin's and the editor's window thread marked, and whether
//! the plugin's `.so` is still mapped, and a signal handler reports `SIGSEGV`/`SIGBUS`/`SIGILL` the
//! same way (see `ui_stall_probe/linux.rs`).
//!
//! **Linux (X11)**: the editor is opened in a plain top-level X11 window of the probe's (CLAP
//! `set_parent` with `CLAP_WINDOW_API_X11`, VST3 `attached` with `X11EmbedWindowID`), and the main
//! thread's loop drains that window's events. For VST3 the host's `IPlugFrame` is also the
//! `Steinberg::Linux::IRunLoop` nih-plug's wrapper asks for: the probe services the file descriptors
//! and timers the plugin registers from the same loop. There is no synthetic input on Linux.
//!
//! The package is the plugin's own lookup: `VXT_PACKAGE`, else the `package` line of `config.txt`
//! in the application support folder (no project state is loaded here); with `VXT_PACKAGE` unset
//! the probe prints the line the plugin will find. The cache is the plugin's:
//! `%APPDATA%\VXT Emulator\cache` on Windows, `$HOME/Library/Application Support/VXT
//! Emulator/cache` on macOS, `$XDG_DATA_HOME/VXT Emulator/cache` (or `$HOME/.local/share/...`) on
//! Linux, so pointing `APPDATA`, `HOME` or `XDG_DATA_HOME` at an empty folder gives a cold first
//! boot. The editor is opened on Windows and Linux (baseview needs a native parent window and an
//! OpenGL 3.2 context, which the probe checks for before it opens the editor).

#![allow(unsafe_code, clippy::print_stdout, clippy::print_stderr)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

#[path = "ui_stall_probe/vst3.rs"]
mod vst3;
#[cfg(windows)]
#[path = "ui_stall_probe/diag.rs"]
mod diag;
#[cfg(target_os = "linux")]
#[path = "ui_stall_probe/linux.rs"]
mod lin;

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON, CLAP_EVENT_PARAM_GESTURE_BEGIN,
    CLAP_EVENT_PARAM_VALUE, clap_event_header, clap_event_note, clap_event_param_value, clap_input_events,
    clap_output_events,
};
use clap_sys::ext::gui::{clap_host_gui, clap_plugin_gui};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency};
use clap_sys::ext::params::{
    CLAP_EXT_PARAMS, clap_host_params, clap_param_clear_flags, clap_param_info, clap_param_rescan_flags,
    clap_plugin_params,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state, clap_plugin_state};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
use clap_sys::stream::clap_ostream;
use clap_sys::version::CLAP_VERSION;

/// The host's sample rate, 48 kHz unless `--rate` says otherwise. Set once, before activation.
static SAMPLE_RATE: OnceLock<f64> = OnceLock::new();

fn sample_rate() -> f64 {
    *SAMPLE_RATE.get_or_init(|| 48_000.0)
}
/// How often the clock thread pings the main thread.
const PING_EVERY: Duration = Duration::from_millis(50);
/// A ping handled later than this counts as late in the per-second line.
const LATE: Duration = Duration::from_millis(100);
/// How often the host saves the plugin's state, as an autosaving host or one that keeps undo does.
const SAVE_EVERY: Duration = Duration::from_secs(2);
/// How often a synthetic drag is made on the editor, and the host sets a parameter.
const INPUT_EVERY: Duration = Duration::from_secs(5);
/// Time between the steps of a drag: about two editor frames.
const INPUT_STEP: Duration = Duration::from_millis(40);
/// A note every 10 s, held 0.5 s, shows when the engine starts to sound. Notes defer the plugin's
/// state refresh by 5 s, which leaves it 4.5 s in every 10.
const NOTE_EVERY_SECS: f64 = 10.0;
const NOTE_SECS: f64 = 0.5;
#[cfg_attr(not(windows), allow(dead_code))]
/// The OUT level ring's cell centre in the HD editor's design points (640 x 480): the status
/// line's (or the floating keys') top-right group, see `native_ui::system_keys`.
const OUT_RING: (f32, f32) = (509.0, 12.0);
#[cfg_attr(not(windows), allow(dead_code))]
/// Height of the host's own band under the editor, where the probe clicks as a user would click a
/// host control.
const HOST_BAND: i32 = 48;

// ---------------------------------------------------------------------------------------------
// Options

#[derive(Clone, Copy, Debug)]
enum Blocks {
    Fixed(u32),
    Vary,
}

impl Blocks {
    /// The size of block `i`. `Vary` cycles through small and large sizes up to `max`.
    fn size(self, i: u64, max: u32) -> u32 {
        const VARY: [u32; 10] = [128, 512, 64, 1024, 256, 997, u32::MAX, 333, 2048, 480];
        match self {
            Self::Fixed(n) => n.min(max),
            Self::Vary => VARY[usize::try_from(i % 10).unwrap_or(0)].min(max),
        }
    }
}

/// The plugin format hosted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Clap,
    Vst3,
}

impl Format {
    const fn name(self) -> &'static str {
        match self {
            Self::Clap => "clap",
            Self::Vst3 => "vst3",
        }
    }
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct Options {
    bundle: PathBuf,
    format: Format,
    /// VST3: load the last saved state this often, while processing.
    set_state_every: Option<Duration>,
    seconds: u64,
    blocks: Blocks,
    max_block: u32,
    stall: Duration,
    gui: bool,
    input: bool,
    capture_steal: bool,
    /// The placement and click of the first CI runs: the host window where Windows puts it, and
    /// the host-band click sent even when another window is under that point.
    old_placement: bool,
    phases: bool,
    /// The order of the way down after the plugin is destroyed (see [`Teardown`]).
    teardown: Teardown,
    /// How long the `pump` and `host-first` teardowns dispatch the main thread's messages.
    teardown_pump: Duration,
}

/// The order of the way down once the plugin is shut down (`--teardown`). The editor is closed and
/// the plugin destroyed the same way in every mode; the modes differ in when the main thread's
/// messages are dispatched, the library unloaded and the host window destroyed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Teardown {
    /// Unload the library (VST3: `ExitDll` first), then destroy the host window, no message
    /// dispatched in between (what 709efd0 did).
    UnloadFirst,
    /// Dispatch the main thread's messages for `--teardown-pump-ms`, then unload, then destroy the
    /// host window.
    Pump,
    /// Remove the hooks and destroy the host window, dispatch messages, then unload (b607c0e's order).
    HostFirst,
}

impl Teardown {
    const fn name(self) -> &'static str {
        match self {
            Self::UnloadFirst => "unload-first",
            Self::Pump => "pump",
            Self::HostFirst => "host-first",
        }
    }
}

fn default_bundle(format: Format) -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from);
    target.join("bundled").join(format!("VXT Emulator.{}", format.name()))
}

fn parse_options() -> Result<Options, String> {
    let mut o = Options {
        bundle: PathBuf::new(),
        format: Format::Clap,
        set_state_every: None,
        seconds: 60,
        blocks: Blocks::Fixed(512),
        max_block: 0,
        stall: Duration::from_millis(500),
        gui: cfg!(any(windows, target_os = "linux")),
        input: true,
        capture_steal: false,
        old_placement: false,
        phases: false,
        teardown: Teardown::UnloadFirst,
        teardown_pump: Duration::from_millis(200),
    };
    let mut args = std::env::args_os().skip(1);
    let number = |v: Option<std::ffi::OsString>, what: &str| -> Result<u64, String> {
        v.and_then(|v| v.to_str().and_then(|s| s.parse().ok())).ok_or_else(|| format!("{what} needs a number"))
    };
    let mut bundle = None;
    let mut format = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--format") => {
                format = Some(match args.next().as_ref().and_then(|v| v.to_str()) {
                    Some("clap") => Format::Clap,
                    Some("vst3") => Format::Vst3,
                    _ => return Err("--format needs clap or vst3".into()),
                });
            }
            Some("--set-state-every") => {
                let every = number(args.next(), "--set-state-every")?;
                if every == 0 {
                    return Err("--set-state-every needs at least 1 second".into());
                }
                o.set_state_every = Some(Duration::from_secs(every));
            }
            Some("--seconds") => o.seconds = number(args.next(), "--seconds")?,
            Some("--block") => {
                o.blocks = match args.next().as_ref().and_then(|v| v.to_str()) {
                    Some("vary") => Blocks::Vary,
                    Some(n) => Blocks::Fixed(n.parse().map_err(|_| "--block needs 512, 1024 or vary")?),
                    None => return Err("--block needs a value".into()),
                };
            }
            Some("--max-block") => o.max_block = u32::try_from(number(args.next(), "--max-block")?).map_err(|e| e.to_string())?,
            Some("--rate") => {
                let rate = number(args.next(), "--rate")?;
                SAMPLE_RATE.set(f64::from(u32::try_from(rate).map_err(|e| e.to_string())?)).map_err(|_| "--rate given twice")?;
            }
            Some("--stall-ms") => o.stall = Duration::from_millis(number(args.next(), "--stall-ms")?),
            Some("--no-gui") => o.gui = false,
            Some("--no-input") => o.input = false,
            Some("--capture-steal") => o.capture_steal = true,
            Some("--old-placement") => o.old_placement = true,
            Some("--phases") => o.phases = true,
            Some("--teardown") => {
                o.teardown = match args.next().as_ref().and_then(|v| v.to_str()) {
                    Some("unload-first") => Teardown::UnloadFirst,
                    Some("pump") => Teardown::Pump,
                    Some("host-first") => Teardown::HostFirst,
                    _ => return Err("--teardown needs unload-first, pump or host-first".into()),
                };
            }
            Some("--teardown-pump-ms") => o.teardown_pump = Duration::from_millis(number(args.next(), "--teardown-pump-ms")?),
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => bundle = Some(PathBuf::from(arg)),
        }
    }
    let by_extension = bundle.as_ref().map(|b| if b.extension().is_some_and(|e| e.eq_ignore_ascii_case("vst3")) { Format::Vst3 } else { Format::Clap });
    o.format = match (format, by_extension) {
        (Some(f), Some(b)) if f != b => return Err(format!("--format {} does not match the bundle {}", f.name(), bundle.unwrap_or_default().display())),
        (Some(f), _) | (None, Some(f)) => f,
        (None, None) => Format::Clap,
    };
    o.bundle = bundle.unwrap_or_else(|| default_bundle(o.format));
    if o.set_state_every.is_some() && o.format != Format::Vst3 {
        return Err("--set-state-every is for the VST3 mode".into());
    }
    if o.max_block == 0 {
        o.max_block = match o.blocks {
            Blocks::Fixed(n) => n,
            Blocks::Vary => 1024,
        };
    }
    if !cfg!(any(windows, target_os = "linux")) {
        o.gui = false;
    }
    Ok(o)
}

/// The plugin's application support folder (see `config::app_support_dir`), for the cache path.
fn app_support_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/VXT Emulator"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("VXT Emulator"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("VXT Emulator"))
    }
}

// ---------------------------------------------------------------------------------------------
// State shared by the threads and the host callbacks

/// A message for the main thread, as a host posts work to its UI thread.
#[derive(Clone, Copy, Debug)]
enum Msg {
    /// Posted at this time (ns since the epoch).
    Ping(u64),
    Tick,
    Save,
    Callback,
    Restart,
    Resize(u32, u32),
    /// Step `n` of drag number `attempt`.
    Input { attempt: u32, step: u32 },
    HostParam,
    /// VST3: load the last saved state (`--set-state-every`).
    SetState,
    Quit,
}

struct Shared {
    epoch: OnceLock<Instant>,
    main_thread: OnceLock<ThreadId>,
    audio_thread: OnceLock<ThreadId>,
    restart_requests: AtomicU64,
    callback_requests: AtomicU64,
    latency_changed: AtomicU64,
    flush_requests: AtomicU64,
    rescans: AtomicU64,
    resize_requests: AtomicU64,
    gui_closed: AtomicU64,
    marked_dirty: AtomicU64,
    /// VST3 `restartComponent` calls: all, by flag, those made while the main thread was inside a
    /// lifecycle or state call into the plugin (nested), and those made off the main thread.
    vst3_restart_calls: AtomicU64,
    vst3_restart_io: AtomicU64,
    vst3_restart_param_values: AtomicU64,
    vst3_restart_other: AtomicU64,
    vst3_restart_nested: AtomicU64,
    vst3_restart_off_main: AtomicU64,
    /// VST3 `IComponentHandler` edits from the plugin.
    vst3_begin_edits: AtomicU64,
    vst3_perform_edits: AtomicU64,
    vst3_end_edits: AtomicU64,
    /// The main thread is inside a VST3 lifecycle or state call into the plugin.
    in_plugin_call: AtomicBool,
    callback_pending: AtomicBool,
    restart_pending: AtomicBool,
    /// Main -> audio: stop processing (for a restart). Audio -> main: it has stopped.
    pause: AtomicBool,
    paused: AtomicBool,
    stop_audio: AtomicBool,
    blocks: AtomicU64,
    /// Longest `process` call and blocks over their real-time budget, since the last tick.
    process_max_ns: AtomicU64,
    process_over: AtomicU64,
    /// Output peak since the last tick, as `f32` bits (positive floats order like their bits).
    peak_bits: AtomicU32,
    /// Parameter events the plugin sent (gestures from its editor), and the parameter watched.
    out_param_events: AtomicU64,
    out_gestures: AtomicU64,
    watched_param: AtomicU32,
    watched_events: AtomicU64,
    /// Parameter changes the host queued for the next block.
    host_params: Mutex<Vec<(clap_id, f64)>>,
    /// When the main thread last handled a ping (ns since the epoch).
    last_ping_ns: AtomicU64,
    quit_acked: AtomicBool,
    /// The host window (Windows) the messages are posted to, as an integer.
    #[cfg(windows)]
    host_hwnd: std::sync::atomic::AtomicIsize,
    /// `PostMessageW` calls to the host window that failed, and the last error code (Windows).
    #[cfg(windows)]
    post_failures: AtomicU64,
    #[cfg(windows)]
    post_last_error: AtomicU32,
    #[cfg(not(windows))]
    queue: Mutex<Option<std::sync::mpsc::Sender<Msg>>>,
}

impl Shared {
    const fn new() -> Self {
        Self {
            epoch: OnceLock::new(),
            main_thread: OnceLock::new(),
            audio_thread: OnceLock::new(),
            restart_requests: AtomicU64::new(0),
            callback_requests: AtomicU64::new(0),
            latency_changed: AtomicU64::new(0),
            flush_requests: AtomicU64::new(0),
            rescans: AtomicU64::new(0),
            resize_requests: AtomicU64::new(0),
            gui_closed: AtomicU64::new(0),
            marked_dirty: AtomicU64::new(0),
            vst3_restart_calls: AtomicU64::new(0),
            vst3_restart_io: AtomicU64::new(0),
            vst3_restart_param_values: AtomicU64::new(0),
            vst3_restart_other: AtomicU64::new(0),
            vst3_restart_nested: AtomicU64::new(0),
            vst3_restart_off_main: AtomicU64::new(0),
            vst3_begin_edits: AtomicU64::new(0),
            vst3_perform_edits: AtomicU64::new(0),
            vst3_end_edits: AtomicU64::new(0),
            in_plugin_call: AtomicBool::new(false),
            callback_pending: AtomicBool::new(false),
            restart_pending: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            stop_audio: AtomicBool::new(false),
            blocks: AtomicU64::new(0),
            process_max_ns: AtomicU64::new(0),
            process_over: AtomicU64::new(0),
            peak_bits: AtomicU32::new(0),
            out_param_events: AtomicU64::new(0),
            out_gestures: AtomicU64::new(0),
            watched_param: AtomicU32::new(u32::MAX),
            watched_events: AtomicU64::new(0),
            host_params: Mutex::new(Vec::new()),
            last_ping_ns: AtomicU64::new(0),
            quit_acked: AtomicBool::new(false),
            #[cfg(windows)]
            host_hwnd: std::sync::atomic::AtomicIsize::new(0),
            #[cfg(windows)]
            post_failures: AtomicU64::new(0),
            #[cfg(windows)]
            post_last_error: AtomicU32::new(0),
            #[cfg(not(windows))]
            queue: Mutex::new(None),
        }
    }
}

static SHARED: Shared = Shared::new();

fn epoch() -> Instant {
    *SHARED.epoch.get_or_init(Instant::now)
}

fn now_ns() -> u64 {
    u64::try_from(epoch().elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[allow(clippy::cast_precision_loss, reason = "seconds of a run, for printing")]
fn secs(ns: u64) -> f64 {
    ns as f64 / 1e9
}

#[allow(clippy::cast_precision_loss, reason = "milliseconds, for printing")]
fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Post `msg` to the main thread's queue. `false` if there is no queue (yet).
#[cfg(windows)]
fn post(msg: Msg) -> bool {
    let hwnd = SHARED.host_hwnd.load(Ordering::Acquire);
    if hwnd == 0 {
        return false;
    }
    let raw = Box::into_raw(Box::new(msg));
    // SAFETY: a window of this process; the box is reclaimed by the window procedure, or here if
    // the post fails.
    let posted = unsafe { win::PostMessageW(hwnd as win::HWND, win::WM_PROBE, 0, raw as isize) } != 0;
    if !posted {
        // For example ERROR_NOT_ENOUGH_QUOTA (1816): the queue holds 10,000 messages at most.
        SHARED.post_last_error.store(win::last_error(), Ordering::Relaxed);
        SHARED.post_failures.fetch_add(1, Ordering::Relaxed);
        // SAFETY: not posted, so still ours.
        drop(unsafe { Box::from_raw(raw) });
    }
    posted
}

#[cfg(not(windows))]
fn post(msg: Msg) -> bool {
    SHARED.queue.lock().ok().and_then(|q| q.as_ref().map(|tx| tx.send(msg).is_ok())).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------
// Host callbacks

unsafe extern "C" fn host_get_extension(_host: *const clap_host, id: *const c_char) -> *const c_void {
    // SAFETY: the plugin passes a NUL-terminated id.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_PARAMS {
        ptr::from_ref(&HOST_PARAMS).cast()
    } else if id == CLAP_EXT_LATENCY {
        ptr::from_ref(&HOST_LATENCY).cast()
    } else if id == clap_sys::ext::gui::CLAP_EXT_GUI {
        ptr::from_ref(&HOST_GUI).cast()
    } else if id == CLAP_EXT_THREAD_CHECK {
        ptr::from_ref(&HOST_THREAD_CHECK).cast()
    } else if id == CLAP_EXT_STATE {
        ptr::from_ref(&HOST_STATE).cast()
    } else {
        ptr::null()
    }
}

/// The plugin asks for a restart (CLAP `request_restart`, VST3 `restartComponent` with a latency or
/// IO change): counted, and done later on the main thread, once for any number of requests.
fn request_restart() {
    SHARED.restart_requests.fetch_add(1, Ordering::Relaxed);
    if !SHARED.restart_pending.swap(true, Ordering::AcqRel) && !post(Msg::Restart) {
        SHARED.restart_pending.store(false, Ordering::Release);
    }
}

fn on_main_thread() -> bool {
    SHARED.main_thread.get() == Some(&std::thread::current().id())
}

unsafe extern "C" fn host_request_restart(_host: *const clap_host) {
    request_restart();
}

unsafe extern "C" fn host_request_process(_host: *const clap_host) {}

unsafe extern "C" fn host_request_callback(_host: *const clap_host) {
    SHARED.callback_requests.fetch_add(1, Ordering::Relaxed);
    if !SHARED.callback_pending.swap(true, Ordering::AcqRel) && !post(Msg::Callback) {
        SHARED.callback_pending.store(false, Ordering::Release);
    }
}

unsafe extern "C" fn host_params_rescan(_host: *const clap_host, _flags: clap_param_rescan_flags) {
    SHARED.rescans.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn host_params_clear(_host: *const clap_host, _id: clap_id, _flags: clap_param_clear_flags) {}

/// The audio thread always runs, so the plugin's output parameter events go out with the next block.
unsafe extern "C" fn host_params_request_flush(_host: *const clap_host) {
    SHARED.flush_requests.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn host_latency_changed(_host: *const clap_host) {
    SHARED.latency_changed.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn host_gui_resize_hints_changed(_host: *const clap_host) {}

unsafe extern "C" fn host_gui_request_resize(_host: *const clap_host, width: u32, height: u32) -> bool {
    SHARED.resize_requests.fetch_add(1, Ordering::Relaxed);
    // Done later on the main thread, as a host that defers its window changes does.
    post(Msg::Resize(width, height))
}

unsafe extern "C" fn host_gui_request_show(_host: *const clap_host) -> bool {
    true
}

unsafe extern "C" fn host_gui_request_hide(_host: *const clap_host) -> bool {
    true
}

unsafe extern "C" fn host_gui_closed(_host: *const clap_host, _was_destroyed: bool) {
    SHARED.gui_closed.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn host_is_main_thread(_host: *const clap_host) -> bool {
    on_main_thread()
}

unsafe extern "C" fn host_is_audio_thread(_host: *const clap_host) -> bool {
    SHARED.audio_thread.get() == Some(&std::thread::current().id())
}

unsafe extern "C" fn host_state_mark_dirty(_host: *const clap_host) {
    SHARED.marked_dirty.fetch_add(1, Ordering::Relaxed);
}

static HOST_PARAMS: clap_host_params = clap_host_params {
    rescan: Some(host_params_rescan),
    clear: Some(host_params_clear),
    request_flush: Some(host_params_request_flush),
};
static HOST_LATENCY: clap_host_latency = clap_host_latency { changed: Some(host_latency_changed) };
static HOST_GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(host_gui_resize_hints_changed),
    request_resize: Some(host_gui_request_resize),
    request_show: Some(host_gui_request_show),
    request_hide: Some(host_gui_request_hide),
    closed: Some(host_gui_closed),
};
static HOST_THREAD_CHECK: clap_host_thread_check =
    clap_host_thread_check { is_main_thread: Some(host_is_main_thread), is_audio_thread: Some(host_is_audio_thread) };
static HOST_STATE: clap_host_state = clap_host_state { mark_dirty: Some(host_state_mark_dirty) };

// ---------------------------------------------------------------------------------------------
// The audio thread

/// The plugin pointer, sent to the audio thread. CLAP allows `process` there.
#[derive(Clone, Copy)]
struct PluginPtr(*const clap_plugin);
// SAFETY: the CLAP threading rules are kept: the audio thread only calls the audio-thread functions.
unsafe impl Send for PluginPtr {}

/// One input event of a block.
enum InEvent {
    Note(clap_event_note),
    Param(clap_event_param_value),
}

impl InEvent {
    fn header(&self) -> *const clap_event_header {
        match self {
            Self::Note(n) => ptr::from_ref(&n.header),
            Self::Param(p) => ptr::from_ref(&p.header),
        }
    }
}

unsafe extern "C" fn in_events_size(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` points at the block's event vector, alive for the process call.
    let events = unsafe { &*((*list).ctx as *const Vec<InEvent>) };
    u32::try_from(events.len()).unwrap_or(0)
}

unsafe extern "C" fn in_events_get(list: *const clap_input_events, index: u32) -> *const clap_event_header {
    // SAFETY: as in `in_events_size`.
    let events = unsafe { &*((*list).ctx as *const Vec<InEvent>) };
    events.get(index as usize).map_or(ptr::null(), InEvent::header)
}

unsafe extern "C" fn out_events_push(_list: *const clap_output_events, event: *const clap_event_header) -> bool {
    // SAFETY: the plugin passes a valid event for the duration of the call.
    let header = unsafe { &*event };
    if header.space_id != CLAP_CORE_EVENT_SPACE_ID {
        return true;
    }
    match header.type_ {
        CLAP_EVENT_PARAM_VALUE => {
            // SAFETY: a parameter value event, as its type says; the header is its first field and the
            // plugin allocates the whole event, so it has the event's alignment.
            #[allow(clippy::cast_ptr_alignment)]
            let value = unsafe { &*event.cast::<clap_event_param_value>() };
            SHARED.out_param_events.fetch_add(1, Ordering::Relaxed);
            if value.param_id == SHARED.watched_param.load(Ordering::Relaxed) {
                SHARED.watched_events.fetch_add(1, Ordering::Relaxed);
            }
        }
        CLAP_EVENT_PARAM_GESTURE_BEGIN => {
            SHARED.out_gestures.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
    true
}

fn event_header<T>(type_: u16) -> clap_event_header {
    clap_event_header {
        size: u32::try_from(std::mem::size_of::<T>()).unwrap_or(0),
        time: 0,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_,
        flags: 0,
    }
}

fn note(type_: u16, velocity: f64) -> InEvent {
    InEvent::Note(clap_event_note {
        header: event_header::<clap_event_note>(type_),
        note_id: -1,
        port_index: 0,
        channel: 0,
        key: 60,
        velocity,
    })
}

fn param_event(param_id: clap_id, value: f64) -> InEvent {
    InEvent::Param(clap_event_param_value {
        header: event_header::<clap_event_param_value>(CLAP_EVENT_PARAM_VALUE),
        param_id,
        cookie: ptr::null_mut(),
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value,
    })
}

/// A note that starts or ends in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    On,
    Off,
}

/// The audio side both formats share: the block sizes, the note schedule, real-time pacing and the
/// per-block numbers the main thread reads.
struct AudioClock {
    blocks: Blocks,
    max_block: u32,
    /// Blocks started, the current one included.
    index: u64,
    frames_done: u64,
    note_every: u64,
    note_len: u64,
    note_held: bool,
    deadline: Instant,
}

impl AudioClock {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "note times of a run of minutes, in frames")]
    fn new(blocks: Blocks, max_block: u32) -> Self {
        Self {
            blocks,
            max_block,
            index: 0,
            frames_done: 0,
            note_every: (NOTE_EVERY_SECS * sample_rate()) as u64,
            note_len: (NOTE_SECS * sample_rate()) as u64,
            note_held: false,
            deadline: Instant::now(),
        }
    }

    /// The next block's size, and the note that starts or ends in it: a note from 1 s on, every 10 s.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the sample rate in frames")]
    fn next_block(&mut self) -> (u32, Option<Note>) {
        let n = self.blocks.size(self.index, self.max_block).max(1);
        self.index += 1;
        let second = sample_rate() as u64;
        let phase = (self.frames_done + self.note_every - second) % self.note_every;
        let note = if !self.note_held && self.frames_done >= second && phase < u64::from(n) {
            self.note_held = true;
            Some(Note::On)
        } else if self.note_held && phase >= self.note_len && phase < self.note_len + u64::from(n) {
            self.note_held = false;
            Some(Note::Off)
        } else {
            None
        };
        (n, note)
    }

    /// The pause is over: pace from now.
    fn resume(&mut self) {
        self.deadline = Instant::now();
    }

    /// Book one `process` call of `n` frames that took `took` and peaked at `peak`, then sleep
    /// until the block's real-time end.
    fn finish_block(&mut self, n: u32, took: Duration, peak: f32) {
        let budget = Duration::from_secs_f64(f64::from(n) / sample_rate());
        SHARED.process_max_ns.fetch_max(nanos(took), Ordering::Relaxed);
        if took > budget {
            SHARED.process_over.fetch_add(1, Ordering::Relaxed);
        }
        SHARED.peak_bits.fetch_max(peak.to_bits(), Ordering::Relaxed);
        SHARED.blocks.fetch_add(1, Ordering::Relaxed);
        self.frames_done += u64::from(n);
        self.deadline += budget;
        let now = Instant::now();
        if self.deadline > now {
            std::thread::sleep(self.deadline - now);
        } else if now - self.deadline > Duration::from_millis(200) {
            self.deadline = now;
        }
    }
}

/// The peak of the first `n` frames of a stereo output.
fn peak(left: &[f32], right: &[f32], n: u32) -> f32 {
    let n = usize::try_from(n).unwrap_or(usize::MAX).min(left.len()).min(right.len());
    left[..n].iter().chain(&right[..n]).fold(0.0f32, |m, s| m.max(s.abs()))
}

fn audio_thread(plugin: PluginPtr, blocks: Blocks, max_block: u32) {
    let _ = SHARED.audio_thread.set(std::thread::current().id());
    let plugin = plugin.0;
    // SAFETY: the plugin outlives this thread (the main thread joins it before destroying it).
    let p = unsafe { &*plugin };
    let (Some(process), Some(start_processing), Some(stop_processing)) = (p.process, p.start_processing, p.stop_processing)
    else {
        eprintln!("probe: the plugin has no process functions");
        return;
    };
    let frames = max_block as usize;
    let (mut in_l, mut in_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let (mut out_l, mut out_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let mut in_ptrs = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
    let mut out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
    let input = clap_audio_buffer { data32: in_ptrs.as_mut_ptr(), data64: ptr::null_mut(), channel_count: 2, latency: 0, constant_mask: 0 };
    let mut output =
        clap_audio_buffer { data32: out_ptrs.as_mut_ptr(), data64: ptr::null_mut(), channel_count: 2, latency: 0, constant_mask: 0 };
    let mut events: Vec<InEvent> = Vec::with_capacity(16);
    let out_events = clap_output_events { ctx: ptr::null_mut(), try_push: Some(out_events_push) };
    let mut clock = AudioClock::new(blocks, max_block);
    let mut processing = false;
    while !SHARED.stop_audio.load(Ordering::Acquire) {
        if SHARED.pause.load(Ordering::Acquire) {
            if processing {
                // SAFETY: on the audio thread, while processing.
                unsafe { stop_processing(plugin) };
                processing = false;
            }
            SHARED.paused.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(1));
            clock.resume();
            continue;
        }
        SHARED.paused.store(false, Ordering::Release);
        if !processing {
            // SAFETY: on the audio thread, the plugin is active.
            if !unsafe { start_processing(plugin) } {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            processing = true;
        }
        let (n, note_now) = clock.next_block();
        events.clear();
        match note_now {
            Some(Note::On) => events.push(note(CLAP_EVENT_NOTE_ON, 0.8)),
            Some(Note::Off) => events.push(note(CLAP_EVENT_NOTE_OFF, 0.0)),
            None => {}
        }
        if let Ok(mut queued) = SHARED.host_params.try_lock() {
            events.extend(queued.drain(..).map(|(id, value)| param_event(id, value)));
        }
        let in_events =
            clap_input_events { ctx: ptr::from_mut(&mut events).cast(), size: Some(in_events_size), get: Some(in_events_get) };
        let call = clap_process {
            steady_time: i64::try_from(clock.frames_done).unwrap_or(i64::MAX),
            frames_count: n,
            transport: ptr::null(),
            audio_inputs: &raw const input,
            audio_outputs: &raw mut output,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: &raw const in_events,
            out_events: &raw const out_events,
        };
        let t0 = Instant::now();
        // SAFETY: on the audio thread, processing, with buffers of at least `n` frames.
        let status = unsafe { process(plugin, &raw const call) };
        let took = t0.elapsed();
        if status == CLAP_PROCESS_ERROR {
            eprintln!("probe: process returned an error at block {}", clock.index);
        }
        clock.finish_block(n, took, peak(&out_l, &out_r, n));
    }
    if processing {
        // SAFETY: on the audio thread, while processing.
        unsafe { stop_processing(plugin) };
    }
}

// ---------------------------------------------------------------------------------------------
// The clock thread: pings, ticks, saves and input, posted to the main thread

#[allow(clippy::cast_possible_truncation, reason = "a stall of a run of minutes, in ms")]
fn clock_thread(seconds: u64, stall: Duration, input: bool, set_state_every: Option<Duration>) {
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut next_ping = start;
    let mut next_tick = start + Duration::from_secs(1);
    let mut next_save = start + SAVE_EVERY;
    let mut next_set_state = set_state_every.map(|every| start + every);
    let mut next_input = start + Duration::from_secs(3);
    let mut next_param = start + Duration::from_millis(5500);
    let mut drag: Option<(u32, u32, Instant)> = None;
    let mut attempt = 0;
    let mut stall_reported_at = 0u64;
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if now >= next_ping {
            post(Msg::Ping(now_ns()));
            next_ping += PING_EVERY;
            if now > next_ping + PING_EVERY {
                next_ping = now + PING_EVERY;
            }
        }
        if now >= next_tick {
            post(Msg::Tick);
            next_tick += Duration::from_secs(1);
        }
        if now >= next_save {
            post(Msg::Save);
            next_save += SAVE_EVERY;
        }
        if now >= next_param {
            post(Msg::HostParam);
            next_param += INPUT_EVERY;
        }
        if let (Some(at), Some(every)) = (next_set_state.as_mut(), set_state_every)
            && now >= *at
        {
            post(Msg::SetState);
            *at += every;
        }
        if input && drag.is_none() && now >= next_input {
            attempt += 1;
            drag = Some((attempt, 0, now));
            next_input += INPUT_EVERY;
        }
        if let Some((a, step, at)) = drag
            && now >= at
        {
            post(Msg::Input { attempt: a, step });
            drag = (step < DRAG_STEPS).then(|| (a, step + 1, now + if step + 1 == DRAG_STEPS { Duration::from_millis(250) } else { INPUT_STEP }));
        }
        // The main thread has not handled a ping for longer than the stall limit: say so now, in
        // case it never comes back.
        let silent = now_ns().saturating_sub(SHARED.last_ping_ns.load(Ordering::Relaxed));
        if silent > nanos(stall) && silent > stall_reported_at + 5_000_000_000 {
            eprintln!("probe: t={:.1}s the main thread has not answered for {:.0} ms", secs(now_ns()), ms(silent));
            stall_reported_at = silent;
        } else if silent <= nanos(stall) {
            stall_reported_at = 0;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    post(Msg::Quit);
    let deadline = Instant::now() + Duration::from_mins(1);
    while !SHARED.quit_acked.load(Ordering::Acquire) {
        if Instant::now() > deadline {
            let silent = now_ns().saturating_sub(SHARED.last_ping_ns.load(Ordering::Relaxed));
            println!("probe: RESULT stall=yes the main thread did not come back ({:.0} ms without an answer)", ms(silent));
            std::process::exit(3);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Steps of a drag: move over the ring, press, three moves, release, then the checks.
const DRAG_STEPS: u32 = 6;

// ---------------------------------------------------------------------------------------------
// The main thread's view of the run

#[derive(Default)]
struct Second {
    ping_late_max: u64,
    pings_late: u32,
    plugin_msg_max: u64,
    host_msg_max: u64,
    frames: u32,
    frame_max: u64,
    save_max: u64,
    saves: u32,
    callback_max: u64,
    callbacks: u32,
    set_state_max: u64,
    set_states: u32,
}

#[derive(Default)]
struct Totals {
    ping_late_max: u64,
    ping_late_max_at: u64,
    pings_over_stall: u64,
    pings: u64,
    plugin_msg_max: u64,
    host_msg_max: u64,
    frame_max: u64,
    frames: u64,
    save_max: u64,
    saves: u64,
    callback_max: u64,
    callbacks: u64,
    restarts: u64,
    restart_max: u64,
    /// The deactivate and activate calls alone, without the wait for the audio thread.
    restart_calls_max: u64,
    gui_call_max: u64,
    gui_call_max_what: &'static str,
    /// The longest `process` call and the blocks over their real-time budget, over the run.
    process_max: u64,
    process_over: u64,
    /// VST3 `setState` (component) calls, their time, the controller's `setComponentState` after
    /// each, and the longest ping delay from just before a `setState` to 1 s after it.
    set_states: u64,
    set_state_failed: u64,
    set_state_total: u64,
    set_state_max: u64,
    set_component_state_max: u64,
    set_state_ping_max: u64,
    /// The last `setState`: start and end (ns since the epoch).
    set_state_window: (u64, u64),
}

/// A drag in progress, checked at the next tick that is at least 1 s later.
#[cfg_attr(not(windows), allow(dead_code))]
struct PendingDrag {
    attempt: u32,
    started: u64,
    events_before: u64,
    value_before: f64,
    /// -1 drags up (louder), 1 down: away from the nearer end of the range, so a drag that
    /// arrives always changes the value.
    dir: i32,
    /// What was under the ring's screen point when the drag started (`editor` when testable).
    #[cfg(windows)]
    ring_under: String,
    /// The editor's mouse messages and the frames before the drag, and after its button-up.
    #[cfg(windows)]
    seen_before: win::Seen,
    #[cfg(windows)]
    seen_after: Option<win::Seen>,
    #[cfg(windows)]
    frames_before: u64,
    #[cfg(windows)]
    frames_after: u64,
}

#[derive(Default)]
struct InputStats {
    drags: u32,
    reached: u32,
    missed: u32,
    /// Drags that could not be judged: the real cursor was not over the editor (another window in
    /// front, or off screen), so Windows told the editor the mouse had left and egui dropped the
    /// press. A runner artifact, not a plugin one.
    blocked: u32,
    host_clicks_blocked: u32,
    capture_kept: u32,
    host_clicks_sent: u32,
    host_clicks_missed: u32,
    last: String,
    pending: Option<PendingDrag>,
}

#[derive(Default)]
struct HostParamStats {
    sent: u32,
    arrived: u32,
    lost: u32,
    pending: Option<(f64, u64)>,
}

/// A CLAP instance and the extensions the probe uses.
#[derive(Clone, Copy)]
struct ClapPlugin {
    plugin: *const clap_plugin,
    params: Option<&'static clap_plugin_params>,
    state: Option<&'static clap_plugin_state>,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    gui: Option<&'static clap_plugin_gui>,
}

/// The hosted instance, in its format.
enum Plugin {
    Clap(ClapPlugin),
    Vst3(Box<vst3::Instance>),
}

struct Probe {
    plugin: Plugin,
    /// Parameter ids (CLAP ids, or VST3 `ParamID`s, both `u32`).
    output_id: Option<clap_id>,
    c1_id: Option<clap_id>,
    options: Options,
    second: Second,
    totals: Totals,
    state_len: usize,
    state_ready_at: Option<u64>,
    audio_at: Option<u64>,
    input: InputStats,
    host_param: HostParamStats,
    #[cfg(windows)]
    host: win::HWND,
    #[cfg(windows)]
    editor: win::HWND,
}

/// A `clap_ostream` that collects the bytes written.
unsafe extern "C" fn ostream_write(stream: *const clap_ostream, buffer: *const c_void, size: u64) -> i64 {
    // SAFETY: `ctx` is the `Vec<u8>` given to `save`; `buffer` holds `size` bytes.
    unsafe {
        let out = &mut *((*stream).ctx.cast::<Vec<u8>>());
        let Ok(len) = usize::try_from(size) else { return -1 };
        out.extend_from_slice(std::slice::from_raw_parts(buffer.cast::<u8>(), len));
        i64::try_from(size).unwrap_or(-1)
    }
}

/// The length of the `machine-state` field's text in a saved state (JSON), if it is there.
/// nih-plug stores each persisted field as its own JSON text, so the base64 string arrives quoted
/// inside the outer string: `"machine-state":"\"<base64>\""`. Base64 has no `\` or `"`.
fn machine_state_len(json: &[u8]) -> Option<usize> {
    const KEY: &[u8] = b"\"machine-state\":\"";
    let mut start = json.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
    if json[start..].starts_with(b"\\\"") {
        start += 2;
    }
    json[start..].iter().position(|&b| b == b'"' || b == b'\\')
}

impl Probe {
    /// Time `f`, a plugin call on the main thread, and keep the longest gui call.
    fn gui_call<R>(&mut self, what: &'static str, f: impl FnOnce() -> R) -> R {
        let t0 = Instant::now();
        let r = f();
        let took = nanos(t0.elapsed());
        if took > self.totals.gui_call_max {
            self.totals.gui_call_max = took;
            self.totals.gui_call_max_what = what;
        }
        if took > nanos(self.options.stall) {
            println!("probe: t={:.1}s gui {what} took {:.0} ms", secs(now_ns()), ms(took));
        }
        r
    }

    /// A parameter's plain value (VST3: the controller's normalized value, made plain).
    fn param_value(&self, id: Option<clap_id>) -> Option<f64> {
        let id = id?;
        match &self.plugin {
            Plugin::Clap(c) => {
                let get = c.params?.get_value?;
                let mut v = 0.0;
                // SAFETY: on the main thread, a parameter id the plugin listed.
                unsafe { get(c.plugin, id, &raw mut v) }.then_some(v)
            }
            Plugin::Vst3(v) => Some(v.param_value(id)),
        }
    }

    /// Handle one message. Returns `false` for `Quit`.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Ping(at) => {
                let now = now_ns();
                let late = now.saturating_sub(at);
                self.totals.pings += 1;
                self.second.ping_late_max = self.second.ping_late_max.max(late);
                if late > nanos(LATE) {
                    self.second.pings_late += 1;
                }
                if late > nanos(self.options.stall) {
                    self.totals.pings_over_stall += 1;
                }
                if late > self.totals.ping_late_max {
                    self.totals.ping_late_max = late;
                    self.totals.ping_late_max_at = at;
                }
                // Posted from just before the last `setState` to 1 s after it.
                let (start, end) = self.totals.set_state_window;
                if self.totals.set_states > 0 && at + nanos(PING_EVERY) >= start && at <= end + 1_000_000_000 {
                    self.totals.set_state_ping_max = self.totals.set_state_ping_max.max(late);
                }
                SHARED.last_ping_ns.store(now, Ordering::Relaxed);
            }
            Msg::Tick => self.tick(),
            Msg::Save => self.save(),
            Msg::SetState => self.set_state(),
            Msg::Callback => {
                SHARED.callback_pending.store(false, Ordering::Release);
                let Plugin::Clap(c) = &self.plugin else { return true };
                let plugin = c.plugin;
                // SAFETY: the plugin is alive while the probe runs.
                if let Some(on_main_thread) = unsafe { (*plugin).on_main_thread } {
                    let t0 = Instant::now();
                    // SAFETY: on the main thread, as the plugin asked.
                    unsafe { on_main_thread(plugin) };
                    let took = nanos(t0.elapsed());
                    self.second.callback_max = self.second.callback_max.max(took);
                    self.second.callbacks += 1;
                    self.totals.callback_max = self.totals.callback_max.max(took);
                    self.totals.callbacks += 1;
                }
            }
            Msg::Restart => self.restart(),
            Msg::Resize(w, h) => self.resize(w, h),
            Msg::Input { attempt, step } => self.input_step(attempt, step),
            Msg::HostParam => self.host_param(),
            Msg::Quit => return false,
        }
        true
    }

    fn save(&mut self) {
        let t0 = Instant::now();
        let (what, saved) = match &mut self.plugin {
            Plugin::Clap(c) => {
                let Some(save) = c.state.and_then(|s| s.save) else { return };
                let mut out: Vec<u8> = Vec::new();
                let stream = clap_ostream { ctx: ptr::from_mut(&mut out).cast(), write: Some(ostream_write) };
                // SAFETY: on the main thread; the stream lives for the call.
                let ok = unsafe { save(c.plugin, &raw const stream) };
                ("state.save", ok.then_some(out))
            }
            Plugin::Vst3(v) => ("getState", v.get_state()),
        };
        let took = nanos(t0.elapsed());
        self.second.save_max = self.second.save_max.max(took);
        self.second.saves += 1;
        self.totals.save_max = self.totals.save_max.max(took);
        self.totals.saves += 1;
        let Some(out) = saved else {
            println!("probe: t={:.1}s {what} failed", secs(now_ns()));
            return;
        };
        let len = machine_state_len(&out).unwrap_or(0);
        if len > 0 && self.state_ready_at.is_none() {
            self.state_ready_at = Some(now_ns());
            println!(
                "probe: t={:.1}s READY (the saved state holds the engine's first delta, {len} bytes of text; state {} bytes)",
                secs(now_ns()),
                out.len()
            );
        }
        self.state_len = len;
    }

    /// A strict host's restart: stop the audio thread's processing, deactivate, activate again.
    fn restart(&mut self) {
        SHARED.restart_pending.store(false, Ordering::Release);
        let t0 = Instant::now();
        SHARED.pause.store(true, Ordering::Release);
        let wait_until = Instant::now() + Duration::from_secs(2);
        while !SHARED.paused.load(Ordering::Acquire) && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(1));
        }
        if !SHARED.paused.load(Ordering::Acquire) {
            println!("probe: t={:.1}s restart: the audio thread did not stop within 2 s", secs(now_ns()));
        }
        let calls = Instant::now();
        match &self.plugin {
            // SAFETY: on the main thread, with processing stopped.
            Plugin::Clap(c) => unsafe {
                let p = &*c.plugin;
                if let Some(deactivate) = p.deactivate {
                    deactivate(c.plugin);
                }
                if let Some(activate) = p.activate
                    && !activate(c.plugin, sample_rate(), 1, self.options.max_block)
                {
                    println!("probe: activate after a restart failed");
                }
            },
            // setProcessing(false), setActive(false), setActive(true), setProcessing(true).
            Plugin::Vst3(v) => v.restart(),
        }
        let calls = nanos(calls.elapsed());
        SHARED.pause.store(false, Ordering::Release);
        let took = nanos(t0.elapsed());
        self.totals.restart_calls_max = self.totals.restart_calls_max.max(calls);
        self.totals.restarts += 1;
        self.totals.restart_max = self.totals.restart_max.max(took);
    }

    /// CLAP `request_resize`, deferred to here (a VST3 `resizeView` is answered in the call).
    #[cfg(windows)]
    fn resize(&mut self, w: u32, h: u32) {
        let Plugin::Clap(c) = &self.plugin else { return };
        let (plugin, gui) = (c.plugin, c.gui);
        win::set_client_size(self.host, i32::try_from(w).unwrap_or(0), i32::try_from(h).unwrap_or(0) + HOST_BAND);
        if let Some(set_size) = gui.and_then(|g| g.set_size) {
            // SAFETY: on the main thread, with the editor open.
            self.gui_call("set_size", || unsafe { set_size(plugin, w, h) });
        }
    }

    /// CLAP `request_resize` (Linux): the X11 host window, then `set_size`.
    #[cfg(target_os = "linux")]
    fn resize(&mut self, w: u32, h: u32) {
        let Plugin::Clap(c) = &self.plugin else { return };
        let (plugin, gui) = (c.plugin, c.gui);
        lin::set_host_size(w, h);
        if let Some(set_size) = gui.and_then(|g| g.set_size) {
            // SAFETY: on the main thread, with the editor open.
            self.gui_call("set_size", || unsafe { set_size(plugin, w, h) });
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    #[allow(clippy::unused_self)]
    fn resize(&mut self, _w: u32, _h: u32) {}

    fn host_param(&mut self) {
        let Some(id) = self.c1_id else { return };
        // Check the last one first.
        if let Some((value, _)) = self.host_param.pending.take() {
            match self.param_value(Some(id)) {
                Some(v) if (v - value).abs() < 0.5 => self.host_param.arrived += 1,
                _ => self.host_param.lost += 1,
            }
        }
        let value = if self.host_param.sent.is_multiple_of(2) { 100.0 } else { 20.0 };
        // CLAP takes the plain value; a VST3 parameter change is normalized.
        let sent = match &self.plugin {
            Plugin::Clap(_) => value,
            Plugin::Vst3(v) => v.normalized(id, value),
        };
        if let Ok(mut q) = SHARED.host_params.lock() {
            q.push((id, sent));
        }
        self.host_param.sent += 1;
        self.host_param.pending = Some((value, now_ns()));
    }

    /// VST3 `--set-state-every`: load the last saved state on the main thread while processing.
    fn set_state(&mut self) {
        let Plugin::Vst3(v) = &self.plugin else { return };
        let start = now_ns();
        let Some(timing) = v.set_state() else {
            println!("probe: t={:.1}s setState skipped: no state saved yet", secs(start));
            return;
        };
        let end = now_ns();
        let t = &mut self.totals;
        t.set_states += 1;
        t.set_state_window = (start, end);
        t.set_state_total += timing.component;
        t.set_state_max = t.set_state_max.max(timing.component);
        t.set_component_state_max = t.set_component_state_max.max(timing.controller);
        if !timing.ok {
            t.set_state_failed += 1;
        }
        self.second.set_state_max = self.second.set_state_max.max(timing.component);
        self.second.set_states += 1;
        println!(
            "probe: t={:.1}s setState {} took {:.1} ms (state {} bytes), setComponentState {:.1} ms",
            secs(start),
            if timing.ok { "ok" } else { "FAILED" },
            ms(timing.component),
            timing.bytes,
            ms(timing.controller)
        );
    }

    #[cfg(not(windows))]
    #[allow(clippy::unused_self)]
    fn input_step(&mut self, _attempt: u32, _step: u32) {}

    /// One step of a drag on the OUT ring: 0 hover, 1 press, 2-4 move, 5 release, 6 checks.
    #[cfg(windows)]
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, clippy::too_many_lines, reason = "window pixels")]
    fn input_step(&mut self, attempt: u32, step: u32) {
        if self.editor.is_null() {
            return;
        }
        let (w, h) = win::client_size(self.editor);
        let x = (OUT_RING.0 / vxt_plugin::EDITOR_SIZE.0 as f32 * w as f32).round() as i32;
        let y0 = (OUT_RING.1 / vxt_plugin::EDITOR_SIZE.1 as f32 * h as f32).round() as i32;
        let steal = self.options.capture_steal && attempt == 2;
        let dir = self.input.pending.as_ref().map_or(-1, |p| p.dir);
        match step {
            0 => {
                let value_before = self.param_value(self.output_id).unwrap_or(f64::NAN);
                // Away from the nearer end, so the value always has room to move (the ring's
                // drag is about 0.1 per 24 px).
                let dir = if value_before > 0.5 { 1 } else { -1 };
                let ring = win::screen_point(self.editor, x, y0);
                let ring_under = win::describe(win::window_at(ring));
                self.input.pending = Some(PendingDrag {
                    attempt,
                    started: now_ns(),
                    events_before: SHARED.watched_events.load(Ordering::Relaxed),
                    value_before,
                    dir,
                    ring_under,
                    seen_before: win::seen(),
                    seen_after: None,
                    frames_before: self.frames_now(),
                    frames_after: 0,
                });
                self.input.drags += 1;
                win::cursor_to(self.editor, x, y0);
                win::post_mouse(self.editor, win::WM_MOUSEMOVE, 0, x, y0);
            }
            1 => win::post_mouse(self.editor, win::WM_LBUTTONDOWN, win::MK_LBUTTON, x, y0),
            2..=4 => {
                if steal && step == 2 {
                    // A host that takes the mouse while the editor's button is down (as one that
                    // reacts to the click's WM_PARENTNOTIFY might): the editor never sees the
                    // button-up, Windows routes it to the new capture owner.
                    win::steal_capture(self.host);
                    println!("probe: t={:.1}s capture taken from the editor mid-drag (--capture-steal)", secs(now_ns()));
                }
                let y = y0 + dir * 8 * i32::try_from(step - 1).unwrap_or(0);
                win::post_mouse(self.editor, win::WM_MOUSEMOVE, win::MK_LBUTTON, x, y);
            }
            5 => {
                let y = y0 + dir * 24;
                if steal {
                    win::post_mouse(self.host, win::WM_LBUTTONUP, 0, x, y);
                    win::release_capture();
                } else {
                    win::post_mouse(self.editor, win::WM_LBUTTONUP, 0, x, y);
                }
            }
            _ => {
                let frames = self.frames_now();
                if let Some(p) = self.input.pending.as_mut() {
                    p.seen_after = Some(win::seen());
                    p.frames_after = frames;
                }
                let holder = win::capture();
                let held_by_editor = !holder.is_null() && holder == self.editor;
                if held_by_editor {
                    self.input.capture_kept += 1;
                    println!(
                        "probe: t={:.1}s the editor still holds the mouse capture after the button-up (drag {attempt})",
                        secs(now_ns())
                    );
                }
                println!("probe: t={:.1}s drag {attempt} after the button-up: {}", secs(now_ns()), win::state_line(self.editor, x, y0));
                // A click on the host's own band, with real input: does the host get it?
                match win::click_host_band(self.host, self.options.old_placement) {
                    win::Click::NotSent(why) => println!("probe: t={:.1}s host-band click {attempt} not sent: {why}", secs(now_ns())),
                    win::Click::Blocked(under) => {
                        self.input.host_clicks_blocked += 1;
                        println!("probe: t={:.1}s host-band click {attempt} not sent: {under} is under the band's point", secs(now_ns()));
                    }
                    win::Click::Sent { got, under, seen } => {
                        self.input.host_clicks_sent += 1;
                        if !got {
                            self.input.host_clicks_missed += 1;
                        }
                        println!(
                            "probe: t={:.1}s host-band click {attempt} {} (under the point: {under}; host got down {} up {}, editor got down {} up {} leave {}); then {}",
                            secs(now_ns()),
                            if got { "reached the host" } else { "did not reach the host" },
                            seen.host_down,
                            seen.host_up,
                            seen.ed_down,
                            seen.ed_up,
                            seen.ed_leave,
                            win::state_line(self.editor, x, y0)
                        );
                    }
                }
            }
        }
    }

    /// Editor frames so far, the current second included.
    #[cfg(windows)]
    fn frames_now(&self) -> u64 {
        self.totals.frames + u64::from(self.second.frames)
    }

    fn check_drag(&mut self) {
        let Some(pending) = self.input.pending.as_ref() else { return };
        let now = now_ns();
        if now.saturating_sub(pending.started) < 1_000_000_000 {
            return;
        }
        let events = SHARED.watched_events.load(Ordering::Relaxed) - pending.events_before;
        let value = self.param_value(self.output_id).unwrap_or(f64::NAN);
        let changed = (value - pending.value_before).abs() > 1e-6;
        let attempt = pending.attempt;
        #[cfg(windows)]
        let (detail, blocked) = {
            let after = pending.seen_after.unwrap_or_else(win::seen);
            let d = after.since(pending.seen_before);
            let frames = pending.frames_after.saturating_sub(pending.frames_before);
            // The editor was told the mouse left (the real cursor is not over it) or the ring's
            // point is not the editor's: egui then has no pointer and drops the press.
            let blocked = d.ed_leave > 0 || pending.ring_under != "editor";
            (
                format!(
                    "Output {:.2} -> {value:.2}, dir {}; under the ring: {}; editor got move {} down {} up {} leave {} capture-lost {} cancel-mode {}; editor frames during the drag {frames}",
                    pending.value_before,
                    if pending.dir < 0 { "up" } else { "down" },
                    pending.ring_under,
                    d.ed_move,
                    d.ed_down,
                    d.ed_up,
                    d.ed_leave,
                    d.ed_capture_lost,
                    d.cancel_mode,
                ),
                blocked,
            )
        };
        #[cfg(not(windows))]
        let (detail, blocked) = (format!("Output {:.2} -> {value:.2}", pending.value_before), false);
        if events > 0 || changed {
            self.input.reached += 1;
            self.input.last = format!("ok#{attempt}");
            println!("probe: t={:.1}s drag {attempt} reached the plugin ({events} Output events; {detail})", secs(now));
        } else if blocked {
            self.input.blocked += 1;
            self.input.last = format!("blocked#{attempt}");
            println!("probe: t={:.1}s drag {attempt} not judged: the editor had no pointer ({detail})", secs(now));
        } else {
            self.input.missed += 1;
            self.input.last = format!("MISSED#{attempt}");
            println!("probe: t={:.1}s drag {attempt} on the OUT ring changed nothing ({detail})", secs(now));
        }
        self.input.pending = None;
    }

    fn tick(&mut self) {
        self.check_drag();
        let now = now_ns();
        let peak = f32::from_bits(SHARED.peak_bits.swap(0, Ordering::Relaxed));
        if peak > 1e-4 && self.audio_at.is_none() {
            self.audio_at = Some(now);
            println!("probe: t={:.1}s AUDIO (the note sounds, peak {peak:.3})", secs(now));
        }
        let process_max = SHARED.process_max_ns.swap(0, Ordering::Relaxed);
        let over = SHARED.process_over.swap(0, Ordering::Relaxed);
        self.totals.process_max = self.totals.process_max.max(process_max);
        self.totals.process_over += over;
        let s = std::mem::take(&mut self.second);
        self.totals.plugin_msg_max = self.totals.plugin_msg_max.max(s.plugin_msg_max);
        self.totals.host_msg_max = self.totals.host_msg_max.max(s.host_msg_max);
        self.totals.frame_max = self.totals.frame_max.max(s.frame_max);
        self.totals.frames += u64::from(s.frames);
        let engine = if self.state_ready_at.is_some() { "ready" } else { "booting" };
        let state_kb = self.state_len / 1024;
        let set_state =
            if self.options.set_state_every.is_some() { format!(" set={:.1}ms x{}", ms(s.set_state_max), s.set_states) } else { String::new() };
        println!(
            "t={:>5.1}s state={engine}({state_kb}KB) audio={} peak={peak:.3} | ui: ping_late_max={:.0}ms late={} plugin_msg_max={:.1}ms host_msg_max={:.1}ms frames={} frame_max={:.1}ms | save={:.1}ms x{} cb={:.1}ms x{}{set_state} | audio: blocks={} process_max={:.2}ms over={} | host: restarts={} latency={} resize={} flush={} | input: {} param={}/{} capture_kept={} host_click_missed={}",
            secs(now),
            if self.audio_at.is_some() { "yes" } else { "no" },
            ms(s.ping_late_max),
            s.pings_late,
            ms(s.plugin_msg_max),
            ms(s.host_msg_max),
            s.frames,
            ms(s.frame_max),
            ms(s.save_max),
            s.saves,
            ms(s.callback_max),
            s.callbacks,
            SHARED.blocks.load(Ordering::Relaxed),
            ms(process_max),
            over,
            SHARED.restart_requests.load(Ordering::Relaxed),
            SHARED.latency_changed.load(Ordering::Relaxed),
            SHARED.resize_requests.load(Ordering::Relaxed),
            SHARED.flush_requests.load(Ordering::Relaxed),
            if self.input.last.is_empty() { "-" } else { &self.input.last },
            self.host_param.arrived,
            self.host_param.sent,
            self.input.capture_kept,
            self.input.host_clicks_missed,
        );
    }

    /// The time the dispatch of one message took, for the per-second maxima.
    #[cfg(windows)]
    fn note_dispatch(&mut self, hwnd: win::HWND, message: u32, took: u64) {
        if hwnd.is_null() || hwnd == self.host {
            self.second.host_msg_max = self.second.host_msg_max.max(took);
        } else {
            self.second.plugin_msg_max = self.second.plugin_msg_max.max(took);
            if message == win::WM_TIMER {
                self.second.frames += 1;
                self.second.frame_max = self.second.frame_max.max(took);
            }
        }
        if took > nanos(self.options.stall) {
            let whose = if hwnd == self.host { "host" } else { "editor" };
            println!("probe: t={:.1}s one {whose} message (0x{message:04x}) kept the main thread {:.0} ms", secs(now_ns()), ms(took));
        }
    }

    fn summary(&self) -> bool {
        let t = &self.totals;
        let stalled = t.ping_late_max > nanos(self.options.stall)
            || t.host_msg_max > nanos(self.options.stall)
            || t.plugin_msg_max > nanos(self.options.stall);
        println!("probe: ---- summary ----");
        #[cfg(windows)]
        {
            let failures = SHARED.post_failures.load(Ordering::Relaxed);
            if failures > 0 {
                println!(
                    "probe: PostMessageW to the host window failed {failures} times (last GetLastError {})",
                    SHARED.post_last_error.load(Ordering::Relaxed)
                );
            }
        }
        println!(
            "probe: main thread: longest ping delay {:.0} ms (at t={:.1}s), pings over {} ms: {} of {}; longest editor message {:.1} ms, longest host message {:.1} ms",
            ms(t.ping_late_max),
            secs(t.ping_late_max_at),
            self.options.stall.as_millis(),
            t.pings_over_stall,
            t.pings,
            ms(t.plugin_msg_max),
            ms(t.host_msg_max)
        );
        println!(
            "probe: editor frames: {} (longest {:.1} ms); {} x{} (longest {:.1} ms); on_main_thread x{} (longest {:.1} ms); longest gui call {:.1} ms ({})",
            t.frames,
            ms(t.frame_max),
            if matches!(self.plugin, Plugin::Vst3(_)) { "getState" } else { "state.save" },
            t.saves,
            ms(t.save_max),
            t.callbacks,
            ms(t.callback_max),
            ms(t.gui_call_max),
            if t.gui_call_max_what.is_empty() { "-" } else { t.gui_call_max_what }
        );
        println!(
            "probe: audio: blocks {}, longest process call {:.1} ms, blocks over their real-time budget {}",
            SHARED.blocks.load(Ordering::Relaxed),
            ms(t.process_max),
            t.process_over
        );
        if matches!(self.plugin, Plugin::Vst3(_)) {
            self.summary_vst3();
        } else {
            self.summary_clap();
        }
        println!(
            "probe: input: drags {} reached {} missed {} not judged {}; editor kept the capture after {} drags; host band clicks sent {} missed {} not sent {}; host-set parameter arrived {} of {} (lost {}); plugin parameter events {} (gestures {})",
            self.input.drags,
            self.input.reached,
            self.input.missed,
            self.input.blocked,
            self.input.capture_kept,
            self.input.host_clicks_sent,
            self.input.host_clicks_missed,
            self.input.host_clicks_blocked,
            self.host_param.arrived,
            self.host_param.sent,
            self.host_param.lost,
            SHARED.out_param_events.load(Ordering::Relaxed),
            SHARED.out_gestures.load(Ordering::Relaxed),
        );
        let at = |t: Option<u64>| t.map_or_else(|| "never".to_owned(), |t| format!("{:.1}s", secs(t)));
        let set_state = if self.options.set_state_every.is_some() {
            format!(
                " set_state=x{} set_state_failed={} set_state_max={:.0}ms set_state_mean={:.0}ms set_state_ping_max={:.0}ms",
                t.set_states,
                t.set_state_failed,
                ms(t.set_state_max),
                ms(t.set_state_total.checked_div(t.set_states).unwrap_or(0)),
                ms(t.set_state_ping_max)
            )
        } else {
            String::new()
        };
        println!(
            "probe: RESULT stall={} ready(state)={} audio={} input_missed={} input_not_judged={} capture_kept={} host_click_missed={} host_click_not_sent={} format={} restarts={} teardown={}{set_state}",
            if stalled { "yes" } else { "no" },
            at(self.state_ready_at),
            at(self.audio_at),
            self.input.missed,
            self.input.blocked,
            self.input.capture_kept,
            self.input.host_clicks_missed,
            self.input.host_clicks_blocked,
            self.options.format.name(),
            t.restarts,
            self.options.teardown.name(),
        );
        stalled
    }

    /// The CLAP host callbacks, for the summary.
    fn summary_clap(&self) {
        let t = &self.totals;
        println!(
            "probe: host callbacks: request_restart x{} (restarts done {}, longest {:.1} ms with the wait for the audio thread to stop, deactivate+activate alone {:.1} ms), latency.changed x{}, request_callback x{}, request_resize x{}, request_flush x{}, rescan x{}, mark_dirty x{}, gui closed x{}",
            SHARED.restart_requests.load(Ordering::Relaxed),
            t.restarts,
            ms(t.restart_max),
            ms(t.restart_calls_max),
            SHARED.latency_changed.load(Ordering::Relaxed),
            SHARED.callback_requests.load(Ordering::Relaxed),
            SHARED.resize_requests.load(Ordering::Relaxed),
            SHARED.flush_requests.load(Ordering::Relaxed),
            SHARED.rescans.load(Ordering::Relaxed),
            SHARED.marked_dirty.load(Ordering::Relaxed),
            SHARED.gui_closed.load(Ordering::Relaxed),
        );
    }

    /// The VST3 host callbacks and the `setState` calls, for the summary.
    fn summary_vst3(&self) {
        let t = &self.totals;
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        println!(
            "probe: host callbacks: restartComponent x{} (latency x{}, io x{}, param values x{}, other x{}; made inside a host call into the plugin x{}, off the main thread x{}), restarts done {} (longest {:.1} ms with the wait for the audio thread to stop, setProcessing/setActive alone {:.1} ms), beginEdit x{} performEdit x{} endEdit x{}, resizeView x{}",
            n(&SHARED.vst3_restart_calls),
            n(&SHARED.latency_changed),
            n(&SHARED.vst3_restart_io),
            n(&SHARED.vst3_restart_param_values),
            n(&SHARED.vst3_restart_other),
            n(&SHARED.vst3_restart_nested),
            n(&SHARED.vst3_restart_off_main),
            t.restarts,
            ms(t.restart_max),
            ms(t.restart_calls_max),
            n(&SHARED.vst3_begin_edits),
            n(&SHARED.vst3_perform_edits),
            n(&SHARED.vst3_end_edits),
            n(&SHARED.resize_requests),
        );
        #[cfg(target_os = "linux")]
        println!("probe: {}", vst3::run_loop_line());
        if self.options.set_state_every.is_some() {
            println!(
                "probe: setState x{} (failed {}): longest {:.1} ms, mean {:.1} ms; setComponentState longest {:.1} ms; longest ping delay from just before a setState to 1 s after it {:.0} ms",
                t.set_states,
                t.set_state_failed,
                ms(t.set_state_max),
                ms(t.set_state_total.checked_div(t.set_states).unwrap_or(0)),
                ms(t.set_component_state_max),
                ms(t.set_state_ping_max)
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Windows: the host window, the message loop, synthetic input, the OpenGL check

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ptr;
    use std::time::Instant;

    pub use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, GetDC, ReleaseDC};
    use windows_sys::Win32::Graphics::OpenGL::{
        ChoosePixelFormat, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA,
        PIXELFORMATDESCRIPTOR, SetPixelFormat, glGetString, wglCreateContext, wglDeleteContext, wglGetProcAddress,
        wglMakeCurrent,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetCapture, GetFocus, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, ReleaseCapture, SendInput,
        SetCapture,
    };
    pub use windows_sys::Win32::UI::WindowsAndMessaging::{
        PostMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_TIMER,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CWPSTRUCT, CallNextHookEx, GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
        GetWindowRect, GetWindowThreadProcessId, HHOOK, HWND_TOP, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SWP_NOSIZE,
        SetWindowsHookExW, SystemParametersInfoW, UnhookWindowsHookEx, WH_CALLWNDPROC, WH_GETMESSAGE, WM_CANCELMODE,
        WM_CAPTURECHANGED, WindowFromPoint,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CS_OWNDC, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GW_CHILD, GetClientRect, GetMessageW, GetWindow, MSG, PeekMessageW, PM_REMOVE, PostQuitMessage, RegisterClassW,
        SWP_NOMOVE, SWP_NOZORDER, SW_SHOW, SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, TranslateMessage,
        WM_APP, WM_PARENTNOTIFY, WNDCLASSW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
    };

    use super::{Msg, Probe, nanos};

    /// The probe's own message: `lParam` is a boxed [`Msg`].
    pub const WM_PROBE: u32 = WM_APP + 1;
    pub const MK_LBUTTON: usize = 0x0001;
    const STYLE: u32 = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;

    thread_local! {
        /// The probe, for the window procedure. Borrowed only while one message is handled.
        pub static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
        /// Left clicks the host window itself received (on its band).
        static HOST_CLICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static PARENT_NOTIFIES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// The calling thread's last Win32 error code.
    pub fn last_error() -> u32 {
        // SAFETY: plain call.
        unsafe { GetLastError() }
    }

    /// `what` failed, with the error code Windows gives for it.
    fn failed(what: &str) -> String {
        format!("{what} failed (GetLastError {})", last_error())
    }

    const CLASS: &str = "vxt-ui-stall-probe";
    /// In the Controls headers of windows-sys, not in `WindowsAndMessaging`.
    const WM_MOUSELEAVE: u32 = 0x02A3;

    /// Mouse messages this thread retrieved for the editor (its window and any child of the host
    /// that is not the host) and for the host, seen by the message hooks. Posted messages and
    /// real input alike: what the window procedures were given, without changing the plugin.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Seen {
        pub ed_move: u32,
        pub ed_down: u32,
        pub ed_up: u32,
        /// `WM_MOUSELEAVE`: Windows found the real cursor outside the editor (baseview asks for it
        /// with `TrackMouseEvent`); egui-baseview then drops the pointer and ignores presses.
        pub ed_leave: u32,
        /// `WM_CAPTURECHANGED` sent to the editor: it lost the mouse capture.
        pub ed_capture_lost: u32,
        /// `WM_CANCELMODE` sent to any window of this thread.
        pub cancel_mode: u32,
        pub host_down: u32,
        pub host_up: u32,
    }

    impl Seen {
        /// The messages since `before`.
        #[must_use]
        pub fn since(self, before: Self) -> Self {
            Self {
                ed_move: self.ed_move.wrapping_sub(before.ed_move),
                ed_down: self.ed_down.wrapping_sub(before.ed_down),
                ed_up: self.ed_up.wrapping_sub(before.ed_up),
                ed_leave: self.ed_leave.wrapping_sub(before.ed_leave),
                ed_capture_lost: self.ed_capture_lost.wrapping_sub(before.ed_capture_lost),
                cancel_mode: self.cancel_mode.wrapping_sub(before.cancel_mode),
                host_down: self.host_down.wrapping_sub(before.host_down),
                host_up: self.host_up.wrapping_sub(before.host_up),
            }
        }
    }

    thread_local! {
        static SEEN: std::cell::Cell<Seen> = std::cell::Cell::new(Seen::default());
        /// The host window and the editor window the hooks and `describe` know by name.
        static WATCH: std::cell::Cell<(HWND, HWND)> = const { std::cell::Cell::new((ptr::null_mut(), ptr::null_mut())) };
        static HOOKS: std::cell::Cell<(HHOOK, HHOOK)> = const { std::cell::Cell::new((ptr::null_mut(), ptr::null_mut())) };
    }

    pub fn seen() -> Seen {
        SEEN.with(std::cell::Cell::get)
    }

    /// Name `host` and `editor` for the hooks and for `describe`.
    pub fn watch(host: HWND, editor: HWND) {
        WATCH.with(|w| w.set((host, editor)));
    }

    /// Whether `hwnd` is the editor: a window under the host other than the host itself.
    fn is_editor(hwnd: HWND) -> bool {
        let (host, editor) = WATCH.with(std::cell::Cell::get);
        if hwnd.is_null() || host.is_null() || hwnd == host {
            return false;
        }
        // SAFETY: plain call; a stale handle just gives no ancestor.
        hwnd == editor || unsafe { GetAncestor(hwnd, GA_ROOT) } == host
    }

    fn note_message(hwnd: HWND, message: u32) {
        let host = WATCH.with(|w| w.get().0);
        let editor = is_editor(hwnd);
        let mut s = SEEN.with(std::cell::Cell::get);
        match message {
            WM_MOUSEMOVE if editor => s.ed_move += 1,
            WM_LBUTTONDOWN if editor => s.ed_down += 1,
            WM_LBUTTONUP if editor => s.ed_up += 1,
            WM_MOUSELEAVE if editor => s.ed_leave += 1,
            WM_LBUTTONDOWN if hwnd == host => s.host_down += 1,
            WM_LBUTTONUP if hwnd == host => s.host_up += 1,
            _ => return,
        }
        SEEN.with(|c| c.set(s));
    }

    /// `WH_GETMESSAGE`: every message this thread takes off its queue (posted and real input),
    /// whoever's loop takes it.
    unsafe extern "system" fn get_message_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && wparam == PM_REMOVE as usize {
            // SAFETY: for WH_GETMESSAGE, lParam points at the MSG.
            let msg = unsafe { &*(lparam as *const MSG) };
            note_message(msg.hwnd, msg.message);
        }
        // SAFETY: passes the hook on, as required.
        unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
    }

    /// `WH_CALLWNDPROC`: messages sent to this thread's windows (capture changes, cancel mode).
    unsafe extern "system" fn call_wnd_proc_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            // SAFETY: for WH_CALLWNDPROC, lParam points at the CWPSTRUCT.
            let cwp = unsafe { &*(lparam as *const CWPSTRUCT) };
            let mut s = SEEN.with(std::cell::Cell::get);
            match cwp.message {
                WM_CAPTURECHANGED if is_editor(cwp.hwnd) => s.ed_capture_lost += 1,
                WM_CANCELMODE => s.cancel_mode += 1,
                _ => {}
            }
            SEEN.with(|c| c.set(s));
        }
        // SAFETY: passes the hook on, as required.
        unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
    }

    /// Hook this thread's messages (the host's UI thread, which is also the editor's).
    pub fn install_hooks(host: HWND) -> Result<(), String> {
        // SAFETY: thread hooks on this thread with procedures in this module.
        unsafe {
            let thread = GetWindowThreadProcessId(host, ptr::null_mut());
            let get = SetWindowsHookExW(WH_GETMESSAGE, Some(get_message_hook), ptr::null_mut(), thread);
            if get.is_null() {
                return Err(failed("SetWindowsHookExW(WH_GETMESSAGE)"));
            }
            let call = SetWindowsHookExW(WH_CALLWNDPROC, Some(call_wnd_proc_hook), ptr::null_mut(), thread);
            if call.is_null() {
                let e = failed("SetWindowsHookExW(WH_CALLWNDPROC)");
                UnhookWindowsHookEx(get);
                return Err(e);
            }
            HOOKS.with(|h| h.set((get, call)));
        }
        Ok(())
    }

    pub fn remove_hooks() {
        let (get, call) = HOOKS.with(|h| h.replace((ptr::null_mut(), ptr::null_mut())));
        // SAFETY: hooks this thread installed, or null.
        unsafe {
            if !get.is_null() {
                UnhookWindowsHookEx(get);
            }
            if !call.is_null() {
                UnhookWindowsHookEx(call);
            }
        }
    }

    pub fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 128];
        // SAFETY: a buffer of the length given.
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), 128) };
        String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0)])
    }

    /// `host`, `editor`, `none`, or the class and process of another window.
    pub fn describe(hwnd: HWND) -> String {
        if hwnd.is_null() {
            return "none".into();
        }
        let (host, editor) = WATCH.with(std::cell::Cell::get);
        if hwnd == host {
            return "host".into();
        }
        if hwnd == editor {
            return "editor".into();
        }
        if is_editor(hwnd) {
            return format!("editor-child[{}]", class_name(hwnd));
        }
        let mut pid = 0u32;
        // SAFETY: a window handle and a u32 to fill.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        let whose = if pid == std::process::id() { "ours" } else { "other" };
        format!("{whose}[{} pid {pid}]", class_name(hwnd))
    }

    /// The screen point of client point (`x`, `y`) of `hwnd`.
    pub fn screen_point(hwnd: HWND, x: i32, y: i32) -> POINT {
        let mut p = POINT { x, y };
        // SAFETY: a valid window and point.
        unsafe { ClientToScreen(hwnd, &raw mut p) };
        p
    }

    pub fn window_at(p: POINT) -> HWND {
        // SAFETY: plain call.
        unsafe { WindowFromPoint(p) }
    }

    /// Capture, foreground, focus, the real cursor and what is under the ring's point, in one
    /// line, read on the main thread.
    pub fn state_line(editor: HWND, ring_x: i32, ring_y: i32) -> String {
        let mut cursor = POINT { x: 0, y: 0 };
        // SAFETY: plain calls on this thread.
        let (capture, foreground, focus) = unsafe {
            GetCursorPos(&raw mut cursor);
            (GetCapture(), GetForegroundWindow(), GetFocus())
        };
        let ring = screen_point(editor, ring_x, ring_y);
        format!(
            "capture={} foreground={} focus={} cursor=({},{}) under-cursor={} ring=({},{}) under-ring={}",
            describe(capture),
            describe(foreground),
            describe(focus),
            cursor.x,
            cursor.y,
            describe(window_at(cursor)),
            ring.x,
            ring.y,
            describe(window_at(ring)),
        )
    }

    fn rect_of(hwnd: HWND) -> RECT {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: a window and a RECT to fill.
        unsafe { GetWindowRect(hwnd, &raw mut r) };
        r
    }

    fn work_area() -> RECT {
        let mut wa = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: SPI_GETWORKAREA fills a RECT.
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut wa).cast(), 0) };
        wa
    }

    /// Put the host window at the work area's top-left corner, on top, so its band and the editor
    /// are on screen and not under the taskbar.
    pub fn place(host: HWND) {
        let wa = work_area();
        // SAFETY: a window of this thread.
        unsafe {
            if SetWindowPos(host, HWND_TOP, wa.left, wa.top, 0, 0, SWP_NOSIZE) == 0 {
                println!("probe: {}", failed("SetWindowPos (place)"));
            }
            if SetForegroundWindow(host) == 0 {
                println!("probe: SetForegroundWindow refused (the window is not in front)");
            }
        }
    }

    /// Screen, work area and the windows' rectangles, for the log.
    pub fn layout_line(host: HWND, editor: HWND) -> String {
        // SAFETY: plain calls.
        let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let wa = work_area();
        let h = rect_of(host);
        let c = screen_point(host, 0, 0);
        let (cw, ch) = client_size(host);
        let e = rect_of(editor);
        let r = |r: RECT| format!("({},{})-({},{})", r.left, r.top, r.right, r.bottom);
        format!(
            "screen {sw}x{sh}, work area {}, host window {}, host client at ({},{}) {cw}x{ch}, editor {}",
            r(wa),
            r(h),
            c.x,
            c.y,
            r(e)
        )
    }

    /// Register the probe's window class, once per process: the OpenGL check's window and the host
    /// window share it, and a second `RegisterClassW` fails with `ERROR_CLASS_ALREADY_EXISTS`.
    fn register_class() -> Result<(), String> {
        static REGISTERED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        REGISTERED
            .get_or_init(|| {
                let class = wide(CLASS);
                // SAFETY: a valid class description; the name is copied by `RegisterClassW`.
                unsafe {
                    let wc = WNDCLASSW {
                        style: CS_OWNDC,
                        lpfnWndProc: Some(wnd_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: GetModuleHandleW(ptr::null()),
                        hIcon: ptr::null_mut(),
                        hCursor: ptr::null_mut(),
                        hbrBackground: ptr::null_mut(),
                        lpszMenuName: ptr::null(),
                        lpszClassName: class.as_ptr(),
                    };
                    if RegisterClassW(&raw const wc) == 0 {
                        let code = last_error();
                        if code != ERROR_CLASS_ALREADY_EXISTS {
                            return Err(format!("RegisterClassW failed (GetLastError {code})"));
                        }
                    }
                }
                Ok(())
            })
            .clone()
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_PROBE => {
                // SAFETY: posted by `post` with a boxed `Msg`.
                let message = unsafe { Box::from_raw(lparam as *mut Msg) };
                let keep_going = PROBE.with(|p| {
                    if let Ok(mut probe) = p.try_borrow_mut() {
                        probe.as_mut().is_none_or(|probe| probe.handle(*message))
                    } else {
                        // A plugin call inside a handler ran a message loop: handle it later.
                        super::post(*message);
                        true
                    }
                });
                if !keep_going {
                    // SAFETY: plain call on this thread.
                    unsafe { PostQuitMessage(0) };
                }
                0
            }
            WM_LBUTTONDOWN => {
                HOST_CLICKS.with(|c| c.set(c.get() + 1));
                0
            }
            WM_PARENTNOTIFY => {
                PARENT_NOTIFIES.with(|c| c.set(c.get() + 1));
                // SAFETY: default handling.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Create the host's top-level window, shown, with a client area of `w` x `h`.
    pub fn create_host_window(w: i32, h: i32) -> Result<HWND, String> {
        register_class()?;
        let class = wide(CLASS);
        let title = wide("VXT UI stall probe");
        // SAFETY: plain Win32 calls with valid, NUL-terminated strings.
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let mut rect = RECT { left: 0, top: 0, right: w, bottom: h };
            if AdjustWindowRectEx(&raw mut rect, STYLE, 0, 0) == 0 {
                return Err(failed("AdjustWindowRectEx"));
            }
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if hwnd.is_null() {
                return Err(failed("CreateWindowExW"));
            }
            ShowWindow(hwnd, SW_SHOW);
            // Refused when another process owns the foreground (a service session, for one): the
            // probe goes on, but real input (`SendInput`) may then go elsewhere.
            if SetForegroundWindow(hwnd) == 0 {
                println!("probe: SetForegroundWindow refused (the window is not in front)");
            }
            Ok(hwnd)
        }
    }

    pub fn set_client_size(hwnd: HWND, w: i32, h: i32) {
        let mut rect = RECT { left: 0, top: 0, right: w, bottom: h };
        // SAFETY: a window of this thread.
        unsafe {
            AdjustWindowRectEx(&raw mut rect, STYLE, 0, 0);
            if SetWindowPos(hwnd, ptr::null_mut(), 0, 0, rect.right - rect.left, rect.bottom - rect.top, SWP_NOMOVE | SWP_NOZORDER) == 0 {
                println!("probe: {}", failed("SetWindowPos"));
            }
        }
    }

    pub fn client_size(hwnd: HWND) -> (i32, i32) {
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: a valid window and a RECT to fill.
        unsafe { GetClientRect(hwnd, &raw mut rect) };
        (rect.right - rect.left, rect.bottom - rect.top)
    }

    /// The editor's window: the host window's first child.
    pub fn first_child(hwnd: HWND) -> HWND {
        // SAFETY: a valid window.
        unsafe { GetWindow(hwnd, GW_CHILD) }
    }

    /// `MAKELPARAM(x, y)` for client coordinates (the high word sign-extends, as Windows reads it).
    fn make_lparam(x: i32, y: i32) -> LPARAM {
        let x = x.clamp(-32768, 32767) & 0xFFFF;
        let y = y.clamp(-32768, 32767);
        (y << 16 | x) as LPARAM
    }

    pub fn post_mouse(hwnd: HWND, msg: u32, buttons: usize, x: i32, y: i32) {
        // SAFETY: a window of this process.
        if unsafe { PostMessageW(hwnd, msg, buttons, make_lparam(x, y)) } == 0 {
            println!("probe: {}", failed("PostMessageW (mouse)"));
        }
    }

    /// Put the real cursor over (`x`, `y`) of `hwnd`, so Windows does not report it leaving the
    /// window the posted moves are for.
    pub fn cursor_to(hwnd: HWND, x: i32, y: i32) {
        let mut p = POINT { x, y };
        // SAFETY: a valid window and point.
        unsafe {
            ClientToScreen(hwnd, &raw mut p);
            SetCursorPos(p.x, p.y);
        }
    }

    pub fn capture() -> HWND {
        // SAFETY: plain call.
        unsafe { GetCapture() }
    }

    pub fn steal_capture(host: HWND) {
        // SAFETY: a window of this thread.
        unsafe { SetCapture(host) };
    }

    pub fn release_capture() {
        // SAFETY: plain call.
        unsafe { ReleaseCapture() };
    }

    /// The host-band click's outcome.
    pub enum Click {
        /// No real input could be sent (`SendInput` refused).
        NotSent(String),
        /// Another window is under the band's point (named), so the click was not sent: it
        /// would have clicked that window instead.
        Blocked(String),
        Sent { got: bool, under: String, seen: Seen },
    }

    /// Click the middle of the host's band below the editor with real input (`SendInput`), pump the
    /// queue for a moment, and say whether the host window got the click. With `anyway`, the click
    /// is sent even when another window is under the point (as the first CI runs did).
    pub fn click_host_band(host: HWND, anyway: bool) -> Click {
        let (w, h) = client_size(host);
        let p = screen_point(host, w / 2, h - super::HOST_BAND / 2);
        let target = window_at(p);
        let under = describe(target);
        if target != host && !anyway {
            return Click::Blocked(under);
        }
        let before_clicks = HOST_CLICKS.with(std::cell::Cell::get);
        let before = seen();
        let button = |flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
        };
        let inputs = [button(MOUSEEVENTF_LEFTDOWN), button(MOUSEEVENTF_LEFTUP)];
        // SAFETY: a valid point and input array.
        let sent = unsafe {
            SetCursorPos(p.x, p.y);
            SendInput(2, inputs.as_ptr(), i32::try_from(std::mem::size_of::<INPUT>()).unwrap_or(0))
        };
        if sent != 2 {
            return Click::NotSent(format!("SendInput sent {sent} of 2 (GetLastError {})", last_error()));
        }
        // Let the input arrive: pump this thread's queue for up to 200 ms, until the button-up.
        let until = Instant::now() + std::time::Duration::from_millis(200);
        while Instant::now() < until && seen().since(before).host_up == 0 && seen().since(before).ed_up == 0 {
            pump_once();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let got = HOST_CLICKS.with(std::cell::Cell::get) != before_clicks;
        Click::Sent { got, under, seen: seen().since(before) }
    }

    /// Dispatch the messages waiting now, without blocking (used inside a handler, so the probe is
    /// borrowed: its own messages are re-posted by the window procedure).
    fn pump_once() {
        // SAFETY: an ordinary message pump on this thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&raw mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_PROBE {
                    // Leave the probe's own messages for the main loop.
                    PostMessageW(msg.hwnd, msg.message, msg.wParam, msg.lParam);
                    break;
                }
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
    }

    pub fn parent_notifies() -> u32 {
        PARENT_NOTIFIES.with(std::cell::Cell::get)
    }

    /// Run the message loop until `PostQuitMessage`, timing every dispatch.
    pub fn run_loop() {
        // SAFETY: an ordinary message loop on this thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            loop {
                let r = GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0);
                if r == -1 {
                    println!("probe: {}", failed("GetMessageW"));
                    break;
                }
                if r == 0 {
                    break;
                }
                let t0 = Instant::now();
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
                let took = nanos(t0.elapsed());
                PROBE.with(|p| {
                    if let Ok(mut probe) = p.try_borrow_mut()
                        && let Some(probe) = probe.as_mut()
                    {
                        probe.note_dispatch(msg.hwnd, msg.message, took);
                    }
                });
            }
        }
    }

    pub fn destroy(hwnd: HWND) {
        // SAFETY: a window of this thread.
        if unsafe { DestroyWindow(hwnd) } == 0 {
            println!("probe: {}", failed("DestroyWindow"));
        }
    }

    /// Whether an OpenGL 3.2 core context (what baseview asks for) can be made here, and the
    /// renderer's name. baseview panics inside the plugin, which aborts the host, when it cannot.
    pub fn gl_check() -> Result<String, String> {
        type CreateContextAttribs = unsafe extern "system" fn(
            hdc: windows_sys::Win32::Graphics::Gdi::HDC,
            share: windows_sys::Win32::Graphics::OpenGL::HGLRC,
            attribs: *const i32,
        ) -> windows_sys::Win32::Graphics::OpenGL::HGLRC;
        let hwnd = create_host_window(64, 64)?;
        // SAFETY: a fresh window of this thread; every object made here is released before return.
        let result = unsafe {
            let hdc = GetDC(hwnd);
            if hdc.is_null() {
                let e = failed("GetDC");
                destroy(hwnd);
                return Err(e);
            }
            let pfd = PIXELFORMATDESCRIPTOR {
                nSize: u16::try_from(std::mem::size_of::<PIXELFORMATDESCRIPTOR>()).unwrap_or(0),
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                cAlphaBits: 8,
                cDepthBits: 24,
                cStencilBits: 8,
                iLayerType: PFD_MAIN_PLANE.cast_unsigned(),
                ..std::mem::zeroed()
            };
            let format = ChoosePixelFormat(hdc, &raw const pfd);
            let result = if format == 0 {
                Err(failed("ChoosePixelFormat"))
            } else if SetPixelFormat(hdc, format, &raw const pfd) == 0 {
                Err(failed("SetPixelFormat"))
            } else {
                let legacy = wglCreateContext(hdc);
                if legacy.is_null() {
                    Err(failed("wglCreateContext"))
                } else if wglMakeCurrent(hdc, legacy) == 0 {
                    let e = failed("wglMakeCurrent");
                    wglDeleteContext(legacy);
                    Err(e)
                } else {
                    let text = |name: u32| {
                        let s = glGetString(name);
                        if s.is_null() { String::from("?") } else { std::ffi::CStr::from_ptr(s.cast()).to_string_lossy().into_owned() }
                    };
                    let renderer = format!("{} / {} / {}", text(0x1F00), text(0x1F01), text(0x1F02));
                    let create = wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr().cast());
                    let result = match create {
                        None => Err(format!("no wglCreateContextAttribsARB (legacy renderer {renderer})")),
                        Some(f) => {
                            let f: CreateContextAttribs = std::mem::transmute(f);
                            // WGL_CONTEXT_MAJOR/MINOR_VERSION_ARB 3.2, WGL_CONTEXT_PROFILE_MASK_ARB core.
                            let attribs = [0x2091, 3, 0x2092, 2, 0x9126, 1, 0];
                            let core = f(hdc, ptr::null_mut(), attribs.as_ptr());
                            if core.is_null() {
                                Err(format!("no OpenGL 3.2 core context (renderer {renderer}, GetLastError {})", last_error()))
                            } else {
                                wglDeleteContext(core);
                                Ok(renderer)
                            }
                        }
                    };
                    wglMakeCurrent(ptr::null_mut(), ptr::null_mut());
                    wglDeleteContext(legacy);
                    result
                }
            };
            ReleaseDC(hwnd, hdc);
            result
        };
        destroy(hwnd);
        result
    }
}

// ---------------------------------------------------------------------------------------------
// The engine-direct boot timing (`--phases`)

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a percentage")]
fn phases(seconds: u64) -> Result<(), String> {
    use vxt_engine::{Config, Engine, Status};
    let package = std::env::var_os("VXT_PACKAGE").ok_or("--phases needs VXT_PACKAGE")?;
    let cache = app_support_dir().ok_or("no application support folder")?.join("cache");
    let cold = !cache.is_dir() || std::fs::read_dir(&cache).map_or(true, |mut d| d.next().is_none());
    println!("phases: package {} cache {} ({})", PathBuf::from(&package).display(), cache.display(), if cold { "empty: cold" } else { "has files" });
    let started = Instant::now();
    let engine = Engine::start(Config::new(PathBuf::from(&package), &cache)).map_err(|e| e.to_string())?;
    let mut last = String::new();
    let mut last_tenth = -1i32;
    let deadline = started + Duration::from_secs(seconds);
    loop {
        let status = engine.status();
        let t = started.elapsed().as_secs_f64();
        let line = match &status {
            Status::Booting { percent } => {
                let tenth = (*percent / 10.0) as i32;
                if tenth == last_tenth {
                    String::new()
                } else {
                    last_tenth = tenth;
                    format!("Booting {percent:.0}%")
                }
            }
            other => format!("{other:?}"),
        };
        if !line.is_empty() && line != last {
            println!("phases: t={t:>6.1}s {line}");
            last = line;
        }
        match status {
            Status::Ready { from_cache, elapsed } => {
                println!("phases: READY after {:.1}s (engine's own count {:.1}s, from cache: {from_cache})", t, elapsed.as_secs_f64());
                break;
            }
            Status::Failed(e) => return Err(format!("the engine failed after {t:.1}s: {e}")),
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(format!("not ready after {seconds} s"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let stop = Instant::now();
    drop(engine);
    println!("phases: engine stopped in {:.1}s", stop.elapsed().as_secs_f64());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The run

/// The bundle's binary. CLAP: the file itself on Windows and Linux, `Contents/MacOS/<name>` on
/// macOS. VST3: `Contents/x86_64-win/<name>.vst3` on Windows, `Contents/MacOS/<name>` on macOS,
/// `Contents/x86_64-linux/<name>.so` on Linux.
fn binary_of(bundle: &Path, format: Format) -> PathBuf {
    if !bundle.is_dir() {
        return bundle.to_path_buf();
    }
    let name = bundle.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let contents = bundle.join("Contents");
    match format {
        _ if cfg!(target_os = "macos") => contents.join("MacOS").join(name),
        Format::Vst3 if cfg!(windows) => contents.join("x86_64-win").join(format!("{name}.vst3")),
        Format::Vst3 => contents.join("x86_64-linux").join(format!("{name}.so")),
        Format::Clap => bundle.to_path_buf(),
    }
}

/// The plugin's parameters by name, printed once.
fn find_params(plugin: *const clap_plugin, params: &clap_plugin_params) -> (Option<clap_id>, Option<clap_id>) {
    let (Some(count), Some(get_info)) = (params.count, params.get_info) else { return (None, None) };
    let mut output = None;
    let mut c1 = None;
    // SAFETY: on the main thread; `info` is filled by the plugin.
    unsafe {
        for i in 0..count(plugin) {
            let mut info: clap_param_info = std::mem::zeroed();
            if !get_info(plugin, i, &raw mut info) {
                continue;
            }
            let name = CStr::from_ptr(info.name.as_ptr()).to_string_lossy().into_owned();
            match name.as_str() {
                "Output" => output = Some(info.id),
                "C1" => c1 = Some(info.id),
                _ => {}
            }
            println!("probe: param {i} id={} {name:?} {}..{}", info.id, info.min_value, info.max_value);
        }
    }
    (output, c1)
}

/// The plugin extension `id`, as a static reference (the plugin keeps it alive while it exists;
/// the probe stops using it before destroying the plugin).
unsafe fn extension<T>(plugin: *const clap_plugin, id: &CStr) -> Option<&'static T> {
    // SAFETY: per the CLAP API.
    unsafe {
        let get = (*plugin).get_extension?;
        let ext = get(plugin, id.as_ptr()).cast::<T>();
        ext.as_ref()
    }
}

/// Open the editor inside the host window: `create`, `set_scale`, `get_size`, `set_parent`, `show`,
/// each timed. Returns whether it is parented.
#[cfg(windows)]
fn open_editor(probe: &mut Probe, g: &clap_plugin_gui, plugin: *const clap_plugin, host: win::HWND) -> bool {
    use clap_sys::ext::gui::{CLAP_WINDOW_API_WIN32, clap_window, clap_window_handle};
    let api = CLAP_WINDOW_API_WIN32.as_ptr();
    // SAFETY: the CLAP gui calls on the main thread, in their order, with valid arguments.
    unsafe {
        if !(g.is_api_supported.is_some_and(|f| f(plugin, api, false))
            && probe.gui_call("create", || g.create.is_some_and(|f| f(plugin, api, false))))
        {
            println!("probe: the plugin refused a win32 editor");
            return false;
        }
        if let Some(f) = g.set_scale {
            probe.gui_call("set_scale", || f(plugin, 1.0));
        }
        let (mut w, mut h) = (0u32, 0u32);
        if let Some(f) = g.get_size {
            probe.gui_call("get_size", || f(plugin, &raw mut w, &raw mut h));
        }
        println!("probe: editor size {w} x {h}");
        win::set_client_size(host, i32::try_from(w).unwrap_or(800), i32::try_from(h).unwrap_or(600) + HOST_BAND);
        let window = clap_window { api, specific: clap_window_handle { win32: host.cast() } };
        let parented = probe.gui_call("set_parent", || g.set_parent.is_some_and(|f| f(plugin, &raw const window)));
        let shown = probe.gui_call("show", || g.show.is_some_and(|f| f(plugin)));
        probe.editor = win::first_child(host);
        // nih-plug's CLAP `gui.show` always returns false (the editor is shown by `set_parent`).
        println!("probe: editor parented={parented} show returned {shown} hwnd={:?}", probe.editor);
        editor_opened(probe, host);
        parented
    }
}

/// The editor's window is in the host window: name both for the hooks, hook the thread's messages
/// and place the host window.
#[cfg(windows)]
fn editor_opened(probe: &Probe, host: win::HWND) {
    win::watch(host, probe.editor);
    if let Err(e) = win::install_hooks(host) {
        println!("probe: no message hooks, the editor's mouse messages are not counted: {e}");
    }
    if !probe.options.old_placement {
        win::place(host);
    }
    println!("probe: layout: {}", win::layout_line(host, probe.editor));
}

/// Open the editor inside the X11 host window: `create`, `set_scale`, `get_size`, `set_parent`,
/// `show`, each timed, the threads the open starts named (see `lin::editor_opening`). Returns
/// whether it is parented.
#[cfg(target_os = "linux")]
fn open_editor(probe: &mut Probe, g: &clap_plugin_gui, plugin: *const clap_plugin) -> bool {
    use clap_sys::ext::gui::{CLAP_WINDOW_API_X11, clap_window, clap_window_handle};
    let api = CLAP_WINDOW_API_X11.as_ptr();
    // SAFETY: the CLAP gui calls on the main thread, in their order, with valid arguments.
    unsafe {
        if !(g.is_api_supported.is_some_and(|f| f(plugin, api, false))
            && probe.gui_call("create", || g.create.is_some_and(|f| f(plugin, api, false))))
        {
            println!("probe: the plugin refused an x11 editor");
            return false;
        }
        if let Some(f) = g.set_scale {
            probe.gui_call("set_scale", || f(plugin, 1.0));
        }
        let (mut w, mut h) = (0u32, 0u32);
        if let Some(f) = g.get_size {
            probe.gui_call("get_size", || f(plugin, &raw mut w, &raw mut h));
        }
        println!("probe: editor size {w} x {h}");
        lin::set_host_size(w, h);
        let window = clap_window { api, specific: clap_window_handle { x11: lin::host_window() } };
        lin::editor_opening();
        let parented = probe.gui_call("set_parent", || g.set_parent.is_some_and(|f| f(plugin, &raw const window)));
        let shown = probe.gui_call("show", || g.show.is_some_and(|f| f(plugin)));
        lin::editor_opened();
        // nih-plug's CLAP `gui.show` always returns false (the editor is shown by `set_parent`).
        println!("probe: editor parented={parented} show returned {shown} in X11 window 0x{:X}", lin::host_window());
        parented
    }
}

/// The main thread's queue: the host window's (Windows), else a channel.
#[cfg(windows)]
type Queue = win::HWND;
#[cfg(not(windows))]
type Queue = std::sync::mpsc::Receiver<Msg>;

/// Start the clock thread and run the main thread's loop until the clock says quit: the part of a
/// run every format shares. Returns the probe for the summary.
#[cfg_attr(windows, allow(clippy::trivially_copy_pass_by_ref, reason = "the queue is a window handle here, a channel elsewhere"))]
fn drive(probe: Probe, queue: &Queue, editor_open: bool) -> Result<Probe, String> {
    if !editor_open {
        println!("probe: running without the editor");
    }
    let input = probe.options.input && editor_open;
    let (seconds, stall, set_state_every) = (probe.options.seconds, probe.options.stall, probe.options.set_state_every);
    SHARED.last_ping_ns.store(now_ns(), Ordering::Relaxed);
    let clock = std::thread::Builder::new()
        .name("probe-clock".into())
        .spawn(move || clock_thread(seconds, stall, input, set_state_every))
        .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    let probe = {
        let _ = queue;
        win::PROBE.with(|p| *p.borrow_mut() = Some(probe));
        win::run_loop();
        let probe = win::PROBE.with(|p| p.borrow_mut().take()).ok_or("the probe went missing")?;
        println!("probe: WM_PARENTNOTIFY to the host: {}", win::parent_notifies());
        probe
    };
    #[cfg(not(windows))]
    let probe = {
        let mut probe = probe;
        // nih-plug's VST3 wrapper posts its main-thread tasks (restartComponent among them) to the
        // main run loop on macOS: pump it, as a host's UI thread does. On Linux the loop services
        // the X11 host window's events and the VST3 run loop's file descriptors and timers.
        let pump = cfg!(target_os = "linux") || (cfg!(target_os = "macos") && matches!(probe.plugin, Plugin::Vst3(_)));
        let wait = if pump { Duration::from_millis(5) } else { Duration::from_millis(100) };
        loop {
            if pump {
                let t0 = Instant::now();
                vst3::pump_main_run_loop();
                let took = nanos(t0.elapsed());
                probe.second.plugin_msg_max = probe.second.plugin_msg_max.max(took);
                if took > nanos(LATE) {
                    println!("probe: t={:.1}s the main run loop's tasks kept the main thread {:.0} ms", secs(now_ns()), ms(took));
                }
            }
            match queue.recv_timeout(wait) {
                Ok(msg) => {
                    let t0 = Instant::now();
                    let go_on = probe.handle(msg);
                    let took = nanos(t0.elapsed());
                    probe.second.host_msg_max = probe.second.host_msg_max.max(took);
                    if took > nanos(LATE) {
                        println!("probe: t={:.1}s {msg:?} kept the main thread {:.0} ms", secs(now_ns()), ms(took));
                    }
                    if !go_on {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        probe
    };
    SHARED.quit_acked.store(true, Ordering::Release);
    let _ = clock.join();
    Ok(probe)
}

fn run(options: Options) -> Result<bool, String> {
    let binary = binary_of(&options.bundle, options.format);
    let package = std::env::var("VXT_PACKAGE").unwrap_or_else(|_| "(none)".into());
    let cache = app_support_dir().map_or_else(|| "(none)".into(), |d| d.join("cache").display().to_string());
    println!("probe: {} VXT_PACKAGE={package} cache={cache}", binary.display());
    if std::env::var_os("VXT_PACKAGE").is_none_or(|v| v.is_empty()) {
        println!("probe: {}", config_line());
    }
    println!("probe: {options:?} rate={}", sample_rate());
    let _ = SHARED.main_thread.set(std::thread::current().id());
    epoch();

    #[cfg(windows)]
    let gui_ok = if options.gui {
        match win::gl_check() {
            Ok(renderer) => {
                println!("probe: OpenGL 3.2 core available: {renderer}");
                true
            }
            Err(e) => {
                println!("probe: the editor is not opened: {e}");
                false
            }
        }
    } else {
        false
    };
    // The OpenGL check, then the host window the editor goes in (it needs the X display too).
    #[cfg(target_os = "linux")]
    let gui_ok = options.gui
        && match lin::gl_check().and_then(|renderer| lin::create_host_window(800, 600).map(|_| renderer)) {
            Ok(renderer) => {
                println!("probe: OpenGL 3.2 core available: {renderer}");
                true
            }
            Err(e) => {
                println!("probe: the editor is not opened: {e}");
                false
            }
        };
    #[cfg(not(any(windows, target_os = "linux")))]
    let gui_ok = false;

    // The main thread's queue exists before the plugin is created, so its first requests land.
    #[cfg(windows)]
    let queue: Queue = {
        let hwnd = win::create_host_window(800, 600 + HOST_BAND)?;
        SHARED.host_hwnd.store(hwnd as isize, Ordering::Release);
        hwnd
    };
    #[cfg(not(windows))]
    let queue: Queue = {
        let (tx, rx) = std::sync::mpsc::channel();
        *SHARED.queue.lock().map_err(|e| e.to_string())? = Some(tx);
        rx
    };

    // The library stays loaded (and, for VST3, `ExitDll` uncalled) until the teardown mode says so.
    // SAFETY: loading the plugin runs its initialisers, which is what a host does too.
    let library = match unsafe { libloading::Library::new(&binary) } {
        Ok(library) => library,
        Err(e) => {
            destroy_host(&queue);
            return Err(format!("load: {e}"));
        }
    };
    #[cfg(windows)]
    let library = {
        // The image's range, for the census and the crash reporter after the unload.
        let raw = libloading::os::windows::Library::from(library).into_raw();
        diag::note_plugin_image(raw);
        // SAFETY: the handle just taken from the library, given back to it unchanged.
        libloading::Library::from(unsafe { libloading::os::windows::Library::from_raw(raw) })
    };
    // The mapping's range, for the census and the crash reporter after the unload.
    #[cfg(target_os = "linux")]
    lin::note_plugin_image(&binary);

    let (format, teardown, pump) = (options.format, options.teardown, options.teardown_pump);
    let stalled = match format {
        Format::Clap => run_clap(&library, &binary, options, gui_ok, &queue),
        Format::Vst3 => vst3::run(&library, options, gui_ok, &queue),
    };
    if let Err(e) = &stalled {
        println!("probe: the run failed: {e}");
    }
    checkpoint("after-plugin-destroy");
    tear_down(teardown, pump, library, format, &binary, &queue);
    stalled
}

/// What the plugin finds in `config.txt` when `VXT_PACKAGE` is unset: its first uncommented
/// `package` line, read the way the plugin reads it (`config::read_config_package`).
fn config_line() -> String {
    let Some(file) = app_support_dir().map(|d| d.join("config.txt")) else { return "no application support folder".into() };
    let Ok(text) = std::fs::read_to_string(&file) else {
        return format!("VXT_PACKAGE unset and no {}: no package for the plugin", file.display());
    };
    let package = text.lines().find_map(|line| {
        let (key, value) = line.split('#').next()?.trim().split_once('=')?;
        (key.trim() == "package" && !value.trim().is_empty()).then(|| value.trim().to_owned())
    });
    match package {
        Some(p) => format!("VXT_PACKAGE unset: the plugin's package comes from {}: package = {p}", file.display()),
        None => format!("VXT_PACKAGE unset and no package line in {}", file.display()),
    }
}

/// A named step of the way down: the line first (so the log shows the last step reached), then, on
/// Windows, the census of the process's windows and threads; flushed.
fn checkpoint(name: &str) {
    println!("probe: checkpoint {name}");
    #[cfg(windows)]
    diag::census(name);
    #[cfg(target_os = "linux")]
    lin::census(name);
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

/// The rest of the way down once the plugin is destroyed, in the order `mode` gives.
#[cfg_attr(windows, allow(clippy::trivially_copy_pass_by_ref, reason = "the queue is a window handle here, a channel elsewhere"))]
fn tear_down(mode: Teardown, pump: Duration, library: libloading::Library, format: Format, binary: &Path, queue: &Queue) {
    println!("probe: teardown {}", mode.name());
    match mode {
        Teardown::UnloadFirst => {
            unload(library, format, binary);
            checkpoint("after-unload");
            destroy_host(queue);
            checkpoint("after-host-destroy");
        }
        Teardown::Pump => {
            pump_messages(pump);
            checkpoint("after-pump");
            unload(library, format, binary);
            checkpoint("after-unload");
            destroy_host(queue);
            checkpoint("after-host-destroy");
        }
        Teardown::HostFirst => {
            destroy_host(queue);
            checkpoint("after-host-destroy");
            pump_messages(pump);
            checkpoint("after-pump");
            unload(library, format, binary);
            checkpoint("after-unload");
        }
    }
}

/// Unload the plugin: the module's exit function for VST3 (`ExitDll` on Windows), then the library.
/// The one unload step both formats share.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables, reason = "the loader is asked about the library on Linux only"))]
fn unload(library: libloading::Library, format: Format, binary: &Path) {
    if format == Format::Vst3 {
        println!("probe: teardown step: the module's exit function");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        vst3::module_exit(&library);
    }
    println!("probe: teardown step: unload the library");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    if let Err(e) = library.close() {
        println!("probe: the unload failed: {e}");
    }
    #[cfg(target_os = "linux")]
    lin::after_unload(binary);
}

/// Remove the message hooks and destroy the host window (Windows; there is none elsewhere).
#[cfg_attr(windows, allow(clippy::trivially_copy_pass_by_ref, reason = "the queue is a window handle here, a channel elsewhere"))]
fn destroy_host(queue: &Queue) {
    #[cfg(windows)]
    {
        println!("probe: teardown step: remove the hooks, destroy the host window");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        SHARED.host_hwnd.store(0, Ordering::Release);
        win::remove_hooks();
        win::destroy(*queue);
    }
    #[cfg(target_os = "linux")]
    {
        let _ = queue;
        println!("probe: teardown step: destroy the X11 host window");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        lin::destroy_host();
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = queue;
        println!("probe: teardown step: no host window to destroy here");
    }
}

/// Dispatch the main thread's messages for `time`, as a host's UI thread does between closing a
/// plugin and unloading it (macOS: the main run loop, where nih-plug's VST3 wrapper posts its tasks).
fn pump_messages(time: Duration) {
    println!("probe: teardown step: dispatch messages for {} ms", time.as_millis());
    let _ = std::io::Write::flush(&mut std::io::stdout());
    #[cfg(windows)]
    println!("probe: teardown pump: {}", diag::pump(time));
    #[cfg(not(windows))]
    {
        let until = Instant::now() + time;
        let mut turns = 0u32;
        while Instant::now() < until {
            vst3::pump_main_run_loop();
            turns += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        #[cfg(target_os = "linux")]
        println!(
            "probe: teardown pump: serviced the X11 host window's events and the VST3 run loop {turns} times in {} ms; {}",
            time.as_millis(),
            vst3::run_loop_line()
        );
        #[cfg(not(target_os = "linux"))]
        println!("probe: teardown pump: ran the main run loop {turns} times in {} ms", time.as_millis());
    }
}

/// The CLAP lifecycle: entry, factory, plugin, activate, the run, then the way down to `deinit`
/// (the library is unloaded by [`tear_down`]).
#[cfg_attr(
    not(any(windows, target_os = "linux")),
    allow(unused_variables, reason = "the editor and the host window are Windows and Linux only")
)]
fn run_clap(library: &libloading::Library, binary: &Path, options: Options, gui_ok: bool, queue: &Queue) -> Result<bool, String> {
    let entry: *const clap_plugin_entry = {
        // SAFETY: `clap_entry` is the CLAP entry point, a static `clap_plugin_entry`.
        let symbol = unsafe { library.get::<*const clap_plugin_entry>(b"clap_entry\0") }.map_err(|e| format!("clap_entry: {e}"))?;
        *symbol
    };
    let host = clap_host {
        clap_version: CLAP_VERSION,
        host_data: ptr::null_mut(),
        name: c"ui_stall_probe".as_ptr(),
        vendor: c"vxt".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(host_get_extension),
        request_restart: Some(host_request_restart),
        request_process: Some(host_request_process),
        request_callback: Some(host_request_callback),
    };
    // SAFETY: from here on the calls follow the CLAP lifecycle on the main thread (process on the
    // audio thread), with pointers that stay valid for each call.
    let stalled = unsafe {
        let entry = &*entry;
        let path = CString::new(binary.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        if !(entry.init.ok_or("no init")?)(path.as_ptr()) {
            return Err("clap_entry.init failed".into());
        }
        let factory = (entry.get_factory.ok_or("no get_factory")?)(CLAP_PLUGIN_FACTORY_ID.as_ptr()).cast::<clap_plugin_factory>();
        if factory.is_null() {
            return Err("no plugin factory".into());
        }
        let descriptor = ((*factory).get_plugin_descriptor.ok_or("no get_plugin_descriptor")?)(factory, 0);
        let id = CStr::from_ptr((*descriptor).id);
        let plugin = ((*factory).create_plugin.ok_or("no create_plugin")?)(factory, &raw const host, id.as_ptr());
        if plugin.is_null() {
            return Err("create_plugin returned null".into());
        }
        let p: &clap_plugin = &*plugin;
        if !(p.init.ok_or("no plugin init")?)(plugin) {
            return Err("plugin init failed".into());
        }
        let params = extension::<clap_plugin_params>(plugin, CLAP_EXT_PARAMS);
        let state = extension::<clap_plugin_state>(plugin, CLAP_EXT_STATE);
        let gui = extension::<clap_plugin_gui>(plugin, clap_sys::ext::gui::CLAP_EXT_GUI);
        let (output_id, c1_id) = params.map_or((None, None), |pa| find_params(plugin, pa));
        if let Some(id) = output_id {
            SHARED.watched_param.store(id, Ordering::Relaxed);
        }
        let t0 = Instant::now();
        if !(p.activate.ok_or("no activate")?)(plugin, sample_rate(), 1, options.max_block) {
            return Err("activate failed".into());
        }
        println!("probe: activate took {:.1} ms", ms(nanos(t0.elapsed())));

        let audio = {
            let ptr = PluginPtr(plugin);
            let (blocks, max_block) = (options.blocks, options.max_block);
            std::thread::Builder::new()
                .name("probe-audio".into())
                .spawn(move || audio_thread(ptr, blocks, max_block))
                .map_err(|e| e.to_string())?
        };

        let mut probe = Probe::new(Plugin::Clap(ClapPlugin { plugin, params, state, gui }), output_id, c1_id, options, queue);

        // The editor, inside the host window.
        #[cfg(windows)]
        let editor_open = gui_ok && gui.is_some_and(|g| open_editor(&mut probe, g, plugin, *queue));
        #[cfg(target_os = "linux")]
        let editor_open = gui_ok && gui.is_some_and(|g| open_editor(&mut probe, g, plugin));
        #[cfg(not(any(windows, target_os = "linux")))]
        let editor_open = gui_ok;
        probe = drive(probe, queue, editor_open)?;
        let stalled = probe.summary();

        if editor_open && let Some(g) = gui {
            if let Some(f) = g.hide {
                probe.gui_call("hide", || f(plugin));
            }
            if let Some(f) = g.destroy {
                probe.gui_call("destroy", || f(plugin));
            }
        }
        checkpoint("after-editor-close");
        SHARED.stop_audio.store(true, Ordering::Release);
        let _ = audio.join();
        (p.deactivate.ok_or("no deactivate")?)(plugin);
        let t0 = Instant::now();
        (p.destroy.ok_or("no destroy")?)(plugin);
        println!("probe: destroy took {:.1} ms", ms(nanos(t0.elapsed())));
        (entry.deinit.ok_or("no deinit")?)();
        stalled
    };
    Ok(stalled)
}

impl Probe {
    /// A probe for `plugin`, before its run.
    #[cfg_attr(not(windows), allow(unused_variables, reason = "the host window is Windows only"))]
    fn new(plugin: Plugin, output_id: Option<clap_id>, c1_id: Option<clap_id>, options: Options, queue: &Queue) -> Self {
        Self {
            plugin,
            output_id,
            c1_id,
            options,
            second: Second::default(),
            totals: Totals::default(),
            state_len: 0,
            state_ready_at: None,
            audio_at: None,
            input: InputStats::default(),
            host_param: HostParamStats::default(),
            #[cfg(windows)]
            host: *queue,
            #[cfg(windows)]
            editor: ptr::null_mut(),
        }
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    diag::install_crash_reporter();
    #[cfg(target_os = "linux")]
    lin::install_crash_reporter();
    let options = match parse_options() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("probe: {e}");
            return ExitCode::from(2);
        }
    };
    if options.phases {
        return match phases(options.seconds) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                println!("phases: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let code = match run(options) {
        Ok(false) => ExitCode::SUCCESS,
        Ok(true) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("probe: {e}");
            ExitCode::from(2)
        }
    };
    checkpoint("exit");
    code
}
