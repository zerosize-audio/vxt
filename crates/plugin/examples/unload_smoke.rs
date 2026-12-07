//! Unload smoke host: loads the built CLAP plugin, runs one instance through a host's whole
//! lifecycle, unloads the library and then waits. A plugin thread still running after the unload
//! (or one that wakes up later) runs unmapped code there, and the process crashes instead of
//! exiting 0. Issue #3: a DAW that unloads the plugin when its last instance is removed crashed.
//!
//! Build the bundle first (`cargo xtask bundle vxt-plugin --release`), then run from `crates/plugin`:
//!
//! ```text
//! cargo run --release --example unload_smoke [-- "<path to VXT Emulator.clap>"]
//! VXT_PACKAGE=/nonexistent/x.zip cargo run --release --example unload_smoke
//! ```
//!
//! Without a path it uses `bundled/VXT Emulator.clap` under `CARGO_TARGET_DIR` (or `target`). On
//! macOS the binary inside the bundle is loaded. With `VXT_PACKAGE` set to a missing file the
//! engine thread starts and fails to load, which exercises its lifetime too.
//!
//! On Windows `FreeLibrary` unmaps the DLL, so a leftover thread crashes this process. Whether
//! macOS and Linux unmap it is printed after the unload (`still mapped: yes/no`); where they do
//! not, this is only a smoke test of the lifecycle.

#![allow(unsafe_code, clippy::print_stdout, clippy::print_stderr)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr;
use std::time::{Duration, Instant};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON, clap_event_header, clap_event_note,
    clap_input_events, clap_output_events,
};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
use clap_sys::version::CLAP_VERSION;

const SAMPLE_RATE: f64 = 48_000.0;
const BLOCK: u32 = 256;
/// About 2.7 s of audio at 48 kHz, the first second of it before the note.
const BLOCKS: u32 = 500;
const NOTE_ON_BLOCK: u32 = 100;
const NOTE_OFF_BLOCK: u32 = 400;
/// Longer than the plugin's park grace (5 s) plus a refresher tick and the perf logger's interval.
const WAIT_AFTER_UNLOAD: Duration = Duration::from_secs(7);

/// The bundle's binary: the file itself on Windows and Linux, `Contents/MacOS/<name>` on macOS.
fn binary_of(bundle: &Path) -> PathBuf {
    if cfg!(target_os = "macos") && bundle.is_dir() {
        let name = bundle.file_stem().unwrap_or_default();
        bundle.join("Contents/MacOS").join(name)
    } else {
        bundle.to_path_buf()
    }
}

fn default_bundle() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from);
    target.join("bundled").join("VXT Emulator.clap")
}

// The host side: no extensions, requests ignored.
unsafe extern "C" fn host_get_extension(_host: *const clap_host, _id: *const c_char) -> *const c_void {
    ptr::null()
}
unsafe extern "C" fn host_request(_host: *const clap_host) {}

/// The block's input events: at most one note.
struct Events {
    note: Option<clap_event_note>,
}

unsafe extern "C" fn events_size(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` points at the `Events` that outlives the process call.
    let events = unsafe { &*((*list).ctx as *const Events) };
    u32::from(events.note.is_some())
}

unsafe extern "C" fn events_get(list: *const clap_input_events, index: u32) -> *const clap_event_header {
    // SAFETY: as in `events_size`.
    let events = unsafe { &*((*list).ctx as *const Events) };
    match (&events.note, index) {
        (Some(note), 0) => ptr::from_ref(&note.header),
        _ => ptr::null(),
    }
}

unsafe extern "C" fn events_push(_list: *const clap_output_events, _event: *const clap_event_header) -> bool {
    true
}

fn note(type_: u16, velocity: f64) -> clap_event_note {
    clap_event_note {
        header: clap_event_header {
            size: u32::try_from(std::mem::size_of::<clap_event_note>()).unwrap_or(0),
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_,
            flags: 0,
        },
        note_id: -1,
        port_index: 0,
        channel: 0,
        key: 60,
        velocity,
    }
}

/// Whether the library at `path` is still mapped after its last handle was closed.
#[cfg(unix)]
fn still_mapped(path: &Path) -> Option<bool> {
    let c = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: RTLD_NOLOAD only looks the library up; it maps nothing. A handle found is closed again.
    let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    if handle.is_null() {
        Some(false)
    } else {
        // SAFETY: `handle` came from dlopen just above.
        unsafe { libc::dlclose(handle) };
        Some(true)
    }
}

#[cfg(windows)]
fn still_mapped(path: &Path) -> Option<bool> {
    use std::os::windows::ffi::OsStrExt as _;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated wide string; GetModuleHandleW does not change reference counts.
    Some(!unsafe { GetModuleHandleW(wide.as_ptr()) }.is_null())
}

#[cfg(not(any(unix, windows)))]
fn still_mapped(_path: &Path) -> Option<bool> {
    None
}

#[allow(clippy::too_many_lines, reason = "one host lifecycle, step by step, reads best in one place")]
fn run(bundle: &Path) -> Result<(), String> {
    let binary = binary_of(bundle);
    let package = std::env::var("VXT_PACKAGE").unwrap_or_else(|_| "(none)".into());
    println!("unload_smoke: {} (VXT_PACKAGE={package})", binary.display());
    let started = Instant::now();

    // SAFETY: loading the plugin runs its initialisers, which is what a host does too.
    let library = unsafe { libloading::Library::new(&binary) }.map_err(|e| format!("load: {e}"))?;
    let entry: *const clap_plugin_entry = {
        // SAFETY: `clap_entry` is the CLAP entry point, a static `clap_plugin_entry`.
        let symbol = unsafe { library.get::<*const clap_plugin_entry>(b"clap_entry\0") }
            .map_err(|e| format!("clap_entry: {e}"))?;
        *symbol
    };
    // SAFETY: from here on the calls follow the CLAP lifecycle, each on this one thread, with
    // pointers that stay valid for the call.
    unsafe {
        let entry = &*entry;
        let path = CString::new(binary.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        if !(entry.init.ok_or("no init")?)(path.as_ptr()) {
            return Err("clap_entry.init failed".into());
        }
        let factory =
            (entry.get_factory.ok_or("no get_factory")?)(CLAP_PLUGIN_FACTORY_ID.as_ptr()).cast::<clap_plugin_factory>();
        if factory.is_null() {
            return Err("no plugin factory".into());
        }
        let count = ((*factory).get_plugin_count.ok_or("no get_plugin_count")?)(factory);
        if count == 0 {
            return Err("the factory has no plugin".into());
        }
        let descriptor = ((*factory).get_plugin_descriptor.ok_or("no get_plugin_descriptor")?)(factory, 0);
        let id = CStr::from_ptr((*descriptor).id);
        println!("unload_smoke: creating {}", id.to_string_lossy());

        let host = clap_host {
            clap_version: CLAP_VERSION,
            host_data: ptr::null_mut(),
            name: c"unload_smoke".as_ptr(),
            vendor: c"vxt".as_ptr(),
            url: c"".as_ptr(),
            version: c"1".as_ptr(),
            get_extension: Some(host_get_extension),
            request_restart: Some(host_request),
            request_process: Some(host_request),
            request_callback: Some(host_request),
        };
        let plugin = ((*factory).create_plugin.ok_or("no create_plugin")?)(factory, &raw const host, id.as_ptr());
        if plugin.is_null() {
            return Err("create_plugin returned null".into());
        }
        let p: &clap_plugin = &*plugin;
        if !(p.init.ok_or("no plugin init")?)(plugin) {
            return Err("plugin init failed".into());
        }
        if !(p.activate.ok_or("no activate")?)(plugin, SAMPLE_RATE, 1, BLOCK) {
            return Err("activate failed".into());
        }
        if !(p.start_processing.ok_or("no start_processing")?)(plugin) {
            return Err("start_processing failed".into());
        }

        let frames = BLOCK as usize;
        let (mut in_l, mut in_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let (mut out_l, mut out_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let mut in_ptrs = [in_l.as_mut_ptr(), in_r.as_mut_ptr()];
        let mut out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
        let input = clap_audio_buffer {
            data32: in_ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let mut output = clap_audio_buffer {
            data32: out_ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        // Written here and read by the plugin through `ctx`, so it is only touched through this pointer.
        let events: *mut Events = Box::into_raw(Box::new(Events { note: None }));
        let in_events = clap_input_events {
            ctx: events.cast(),
            size: Some(events_size),
            get: Some(events_get),
        };
        let out_events = clap_output_events { ctx: ptr::null_mut(), try_push: Some(events_push) };
        let process = p.process.ok_or("no process")?;
        let mut peak = 0.0f32;
        for block in 0..BLOCKS {
            (*events).note = match block {
                NOTE_ON_BLOCK => Some(note(CLAP_EVENT_NOTE_ON, 0.8)),
                NOTE_OFF_BLOCK => Some(note(CLAP_EVENT_NOTE_OFF, 0.0)),
                _ => None,
            };
            let call = clap_process {
                steady_time: i64::from(block * BLOCK),
                frames_count: BLOCK,
                transport: ptr::null(),
                audio_inputs: &raw const input,
                audio_outputs: &raw mut output,
                audio_inputs_count: 1,
                audio_outputs_count: 1,
                in_events: &raw const in_events,
                out_events: &raw const out_events,
            };
            if process(plugin, &raw const call) == CLAP_PROCESS_ERROR {
                return Err(format!("process failed at block {block}"));
            }
            peak = out_l.iter().chain(&out_r).fold(peak, |m, s| m.max(s.abs()));
            // Real time, roughly, so the engine has a chance to start (or fail) meanwhile.
            std::thread::sleep(Duration::from_secs_f64(f64::from(BLOCK) / SAMPLE_RATE));
        }
        println!("unload_smoke: processed {BLOCKS} blocks of {BLOCK} frames, output peak {peak:.4}");
        drop(Box::from_raw(events));

        (p.stop_processing.ok_or("no stop_processing")?)(plugin);
        (p.deactivate.ok_or("no deactivate")?)(plugin);
        let destroy_started = Instant::now();
        (p.destroy.ok_or("no destroy")?)(plugin);
        println!("unload_smoke: destroy took {:?}", destroy_started.elapsed());
        (entry.deinit.ok_or("no deinit")?)();
    }
    library.close().map_err(|e| format!("unload: {e}"))?;
    let mapped = match still_mapped(&binary) {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    };
    println!("unload_smoke: library closed after {:?}; still mapped: {mapped}", started.elapsed());
    println!("unload_smoke: waiting {WAIT_AFTER_UNLOAD:?} for any thread left behind");
    std::thread::sleep(WAIT_AFTER_UNLOAD);
    println!("unload_smoke: ok");
    Ok(())
}

fn main() -> ExitCode {
    let bundle = std::env::args_os().nth(1).map_or_else(default_bundle, PathBuf::from);
    match run(&bundle) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("unload_smoke: {e}");
            ExitCode::FAILURE
        }
    }
}
