//! Windows: what is left of the plugin while the probe takes it down, and what faults after the
//! library is unloaded.
//!
//! - **Crash reporter**: a vectored exception handler, installed first thing in `main`, prints the
//!   first faults (codes from `0xC0000000` up: access violation, illegal instruction, stack
//!   overflow...) once per code and address, at most [`MAX_REPORTS`] lines during the run and as
//!   many again from `after-editor-close` on: the code, the faulting address and its module, the
//!   address read, written or executed, the thread and whether it is the main thread, and whether
//!   each address lies in the plugin's image as it was mapped ([`note_plugin_image`] keeps its
//!   range). The handler only reads and prints (straight to the
//!   stdout handle, no lock and no allocation) and always lets the search go on, so it changes
//!   nothing: a fault is still handled, or still kills the process, as without it. Software
//!   exceptions (C++ throws and Rust panics `0xE06D7363`, CLR `0xE0434352`, thread naming
//!   `0x406D1388`) and codes below `0xC0000000` are only counted, and the counts are printed with
//!   each census.
//! - **Census** at each named checkpoint of the way down: every window of the process (top-level,
//!   their children, message-only windows and theirs) with its class, thread, parent, window
//!   procedure and the module that procedure is in, and every thread with its start address, that
//!   address's module and its description (the Rust thread name). Windows and threads whose
//!   procedure or start address lies in the plugin's image are marked `[plugin +0x...]`, which still
//!   works once the image is unmapped.
//! - **Pump**: the `pump` and `host-first` teardowns dispatch the main thread's messages for a while
//!   and say how many went to which window class.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::io::Write as _;
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, EXCEPTION_RECORD,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::System::ProcessStatus::{GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetThreadDescription, OpenThread, THREAD_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, EnumWindows, FindWindowExW, GA_PARENT, GWLP_WNDPROC, GetAncestor, GetWindowLongPtrA,
    GetWindowLongPtrW, GetWindowThreadProcessId, HWND_MESSAGE, IsWindowUnicode, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW,
    TranslateMessage, WM_QUIT,
};

use super::win::{class_name, last_error};

/// At most this many faults are printed (each code and address once).
const MAX_REPORTS: usize = 5;
/// The thread-naming exception (`SetThreadName` the old way); a software exception, counted only.
const THREAD_NAME_EXCEPTION: u32 = 0x406D_1388;
/// The customer bit of an exception code: set in software exceptions (C++ throw and Rust panic
/// `0xE06D7363`, CLR `0xE0434352`), clear in the system's faults.
const CUSTOMER_BIT: u32 = 0x2000_0000;
/// `ThreadQuerySetWin32StartAddress`, the `NtQueryInformationThread` class for a thread's start
/// address as `CreateThread` was given it.
const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;

/// The main thread (the one that called [`install_crash_reporter`]).
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
/// The plugin's image as it was mapped when loaded: base and size (0 until loaded).
static PLUGIN_BASE: AtomicUsize = AtomicUsize::new(0);
static PLUGIN_SIZE: AtomicUsize = AtomicUsize::new(0);

/// The faults printed so far, by code and address.
static REPORTED: [(AtomicU32, AtomicUsize); MAX_REPORTS] = [const { (AtomicU32::new(0), AtomicUsize::new(0)) }; MAX_REPORTS];
static REPORTED_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Faults past [`MAX_REPORTS`], not printed.
static SUPPRESSED: AtomicU32 = AtomicU32::new(0);
/// Software exceptions (customer bit, thread naming) seen, and the first one's code.
static SOFTWARE: AtomicU32 = AtomicU32::new(0);
static FIRST_SOFTWARE: AtomicU32 = AtomicU32::new(0);
/// Other exceptions below `0xC0000000` (breakpoints, debug prints, guard pages...), counted only.
static LOW: AtomicU32 = AtomicU32::new(0);
/// A report is being written (a fault inside the report itself is not reported again).
static REPORTING: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------------------------
// Crash reporter

/// Install the vectored exception handler, first in the chain. Call on the main thread, first.
pub fn install_crash_reporter() {
    // SAFETY: plain calls; the handler is a static function that lives as long as the process.
    let (tid, handle) = unsafe { (GetCurrentThreadId(), AddVectoredExceptionHandler(1, Some(on_exception))) };
    MAIN_THREAD.store(tid, Ordering::Relaxed);
    if handle.is_null() {
        println!("probe: crash reporter: AddVectoredExceptionHandler failed");
    } else {
        println!("probe: crash reporter installed (main thread {tid})");
    }
}

/// Keep the plugin image's range (`module` is the loaded library's `HMODULE`) and print it.
pub fn note_plugin_image(module: isize) {
    let mut info = MODULEINFO { lpBaseOfDll: ptr::null_mut(), SizeOfImage: 0, EntryPoint: ptr::null_mut() };
    let size = u32::try_from(std::mem::size_of::<MODULEINFO>()).unwrap_or(0);
    // SAFETY: this process's handle, a module it has loaded, and a struct of the size given.
    if unsafe { GetModuleInformation(GetCurrentProcess(), module as HMODULE, &raw mut info, size) } == 0 {
        println!("probe: GetModuleInformation failed (GetLastError {}): faults and windows are not matched to the plugin", last_error());
        return;
    }
    let base = info.lpBaseOfDll as usize;
    let len = info.SizeOfImage as usize;
    PLUGIN_SIZE.store(len, Ordering::Release);
    PLUGIN_BASE.store(base, Ordering::Release);
    let mut name = String::new();
    write_module(base, &mut name);
    println!("probe: plugin image {name} at 0x{base:X}..0x{:X} ({len} bytes)", base + len);
}

/// The offset of `address` in the plugin's image as it was mapped, if it lies in it.
fn plugin_offset(address: usize) -> Option<usize> {
    let base = PLUGIN_BASE.load(Ordering::Acquire);
    let len = PLUGIN_SIZE.load(Ordering::Acquire);
    (base != 0 && address >= base && address - base < len).then(|| address - base)
}

/// Whether the plugin's image is mapped now, as a word for the lines.
fn plugin_image_state() -> &'static str {
    let base = PLUGIN_BASE.load(Ordering::Acquire);
    if base == 0 {
        return "not loaded yet";
    }
    let mut module: HMODULE = ptr::null_mut();
    // SAFETY: an address and a handle to fill; the module's reference count is not changed.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            base as *const u16,
            &raw mut module,
        )
    } != 0;
    match found {
        true if module as usize == base => "mapped",
        true => "replaced by another module",
        false => "unmapped",
    }
}

/// Write the file name of the module that contains `address`, or `(no module)`. No allocation.
fn write_module(address: usize, out: &mut impl std::fmt::Write) {
    let mut module: HMODULE = ptr::null_mut();
    // SAFETY: an address and a handle to fill; the module's reference count is not changed.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &raw mut module,
        )
    } != 0;
    if !found || address == 0 {
        let _ = out.write_str("(no module)");
        return;
    }
    let mut path = [0u16; 260];
    // SAFETY: a module of this process and a buffer of the length given.
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), 260) } as usize;
    let path = &path[..n.min(260)];
    let start = path.iter().rposition(|&c| c == u16::from(b'\\') || c == u16::from(b'/')).map_or(0, |i| i + 1);
    for c in char::decode_utf16(path[start..].iter().copied()) {
        let _ = out.write_char(c.unwrap_or('?'));
    }
}

/// A line built on the stack, for the exception handler: no allocation, cut at its capacity.
struct Line {
    bytes: [u8; 1024],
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

/// Write `bytes` to the process's stdout handle directly: no lock (the faulting thread may hold
/// Rust's) and no buffer. The probe prints whole lines, so its own buffer is empty between them.
fn write_raw(bytes: &[u8]) {
    let handle = std::io::stdout().as_raw_handle();
    if handle.is_null() {
        return;
    }
    // SAFETY: the process's stdout handle, borrowed: `ManuallyDrop` never closes it.
    let mut out = ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(handle) });
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

fn code_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "access violation",
        0xC000_0006 => "in-page error",
        0xC000_001D => "illegal instruction",
        0xC000_0025 => "noncontinuable exception",
        0xC000_0026 => "invalid disposition",
        0xC000_008C => "array bounds exceeded",
        0xC000_0094 => "integer divide by zero",
        0xC000_0096 => "privileged instruction",
        0xC000_00FD => "stack overflow",
        0xC000_0374 => "heap corruption",
        0xC000_0409 => "stack buffer overrun / fail fast",
        0xC000_0420 => "assertion failure",
        _ => "fault",
    }
}

/// The vectored exception handler: count or report, then let the search go on.
unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes valid exception pointers for the duration of the call.
    let Some(record) = (unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) }) else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    let code = record.ExceptionCode.cast_unsigned();
    if code == THREAD_NAME_EXCEPTION || code & CUSTOMER_BIT != 0 {
        SOFTWARE.fetch_add(1, Ordering::Relaxed);
        let _ = FIRST_SOFTWARE.compare_exchange(0, code, Ordering::Relaxed, Ordering::Relaxed);
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if code < 0xC000_0000 {
        LOW.fetch_add(1, Ordering::Relaxed);
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let address = record.ExceptionAddress as usize;
    let seen = REPORTED_COUNT.load(Ordering::Acquire).min(MAX_REPORTS);
    if REPORTED[..seen].iter().any(|(c, a)| c.load(Ordering::Relaxed) == code && a.load(Ordering::Relaxed) == address) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let slot = REPORTED_COUNT.fetch_add(1, Ordering::AcqRel);
    if slot >= MAX_REPORTS {
        SUPPRESSED.fetch_add(1, Ordering::Relaxed);
        return EXCEPTION_CONTINUE_SEARCH;
    }
    REPORTED[slot].0.store(code, Ordering::Relaxed);
    REPORTED[slot].1.store(address, Ordering::Relaxed);
    if REPORTING.swap(true, Ordering::Acquire) {
        // A fault while a report is written (in it, or on another thread at the same moment).
        return EXCEPTION_CONTINUE_SEARCH;
    }
    report(record, code, address);
    REPORTING.store(false, Ordering::Release);
    EXCEPTION_CONTINUE_SEARCH
}

/// One fault, in one line: `probe: CRASH ...`.
fn report(record: &EXCEPTION_RECORD, code: u32, address: usize) {
    let mut line = Line { bytes: [0; 1024], len: 0 };
    // SAFETY: plain call.
    let tid = unsafe { GetCurrentThreadId() };
    let main = if tid == MAIN_THREAD.load(Ordering::Relaxed) { "the main thread" } else { "not the main thread" };
    let _ = write!(line, "probe: CRASH first-chance exception 0x{code:08X} ({}) at 0x{address:X} in ", code_name(code));
    write_module(address, &mut line);
    if let Some(offset) = plugin_offset(address) {
        let _ = write!(line, " [plugin +0x{offset:X}]");
    }
    let _ = write!(line, "; thread {tid} ({main})");
    if (code == 0xC000_0005 || code == 0xC000_0006) && record.NumberParameters >= 2 {
        let what = match record.ExceptionInformation[0] {
            0 => "read of",
            1 => "write to",
            8 => "execute of",
            _ => "access to",
        };
        let target = record.ExceptionInformation[1];
        let _ = write!(line, "; {what} 0x{target:X}");
        if let Some(offset) = plugin_offset(target) {
            let _ = write!(line, " [plugin +0x{offset:X}]");
        }
        if code == 0xC000_0006 && record.NumberParameters >= 3 {
            let _ = write!(line, " (status 0x{:X})", record.ExceptionInformation[2]);
        }
    }
    let _ = write!(line, "; plugin image {}", plugin_image_state());
    // Room for the newline is kept even when the line was cut.
    line.len = line.len.min(line.bytes.len() - 1);
    line.bytes[line.len] = b'\n';
    line.len += 1;
    write_raw(&line.bytes[..line.len]);
}

// ---------------------------------------------------------------------------------------------
// Census

/// Print every window and thread of the process, then a summary line for `checkpoint`.
pub fn census(checkpoint: &str) {
    let pid = std::process::id();
    let windows = process_windows(pid);
    let mut plugin_windows = 0;
    for &(hwnd, kind) in &windows {
        let (line, in_plugin) = window_line(hwnd, kind);
        plugin_windows += usize::from(in_plugin);
        println!("probe: census window {line}");
    }
    let threads = process_threads(pid);
    let mut plugin_threads = 0;
    for &tid in &threads {
        let (line, in_plugin) = thread_line(tid);
        plugin_threads += usize::from(in_plugin);
        println!("probe: census thread {line}");
    }
    let first_software = FIRST_SOFTWARE.load(Ordering::Relaxed);
    println!(
        "probe: census {checkpoint}: {} windows ({plugin_windows} with a procedure in the plugin's image), {} threads ({plugin_threads} started in the plugin's image); plugin image {}; exceptions so far: {} faults reported, {} more not shown, {} software exceptions ignored{}, {} others below 0xC0000000 ignored",
        windows.len(),
        threads.len(),
        plugin_image_state(),
        REPORTED_COUNT.load(Ordering::Relaxed).min(MAX_REPORTS),
        SUPPRESSED.load(Ordering::Relaxed),
        SOFTWARE.load(Ordering::Relaxed),
        if first_software == 0 { String::new() } else { format!(" (first 0x{first_software:08X})") },
        LOW.load(Ordering::Relaxed),
    );
    if checkpoint == "after-editor-close" {
        // The way down starts here: it gets its own [`MAX_REPORTS`] lines, whatever faults the run
        // (a driver probing memory, say) used up.
        REPORTED_COUNT.store(0, Ordering::Release);
        SUPPRESSED.store(0, Ordering::Relaxed);
        println!("probe: crash reporter: fault lines from here on are the way down's (up to {MAX_REPORTS} more)");
    }
}

/// `EnumWindows` / `EnumChildWindows` callback: collect into the `Vec<HWND>` in `list`.
unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> windows_sys::core::BOOL {
    // SAFETY: `list` is the `Vec` given to the enumeration, alive and unshared while it runs.
    unsafe { (*(list as *mut Vec<HWND>)).push(hwnd) };
    1
}

fn owner_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: a window handle (a stale one gives 0) and a u32 to fill.
    unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    pid
}

/// The process's windows: top-level ones and message-only ones (`HWND_MESSAGE`), each followed by
/// all of its descendants.
fn process_windows(pid: u32) -> Vec<(HWND, &'static str)> {
    let mut tops: Vec<HWND> = Vec::new();
    // SAFETY: the callback pushes into `tops`, which outlives the call.
    unsafe { EnumWindows(Some(collect), (&raw mut tops) as LPARAM) };
    let mut message_only = Vec::new();
    let mut after: HWND = ptr::null_mut();
    loop {
        // SAFETY: plain call; the message-only windows of the desktop, one after another.
        after = unsafe { FindWindowExW(HWND_MESSAGE, after, ptr::null(), ptr::null()) };
        if after.is_null() || message_only.len() > 100_000 {
            break;
        }
        message_only.push(after);
    }
    let mut found = Vec::new();
    for (list, kind) in [(tops, "top-level"), (message_only, "message-only")] {
        for top in list.into_iter().filter(|&h| owner_pid(h) == pid) {
            found.push((top, kind));
            let mut children: Vec<HWND> = Vec::new();
            // SAFETY: the callback pushes into `children`, which outlives the call.
            unsafe { EnumChildWindows(top, Some(collect), (&raw mut children) as LPARAM) };
            found.extend(children.into_iter().map(|c| (c, "child")));
        }
    }
    found
}

fn thread_tag(tid: u32) -> &'static str {
    if tid == MAIN_THREAD.load(Ordering::Relaxed) { " (main)" } else { "" }
}

/// One window's line, and whether its procedure lies in the plugin's image.
fn window_line(hwnd: HWND, kind: &str) -> (String, bool) {
    // SAFETY: plain calls on a window of this process (a stale handle gives zeros).
    let (tid, parent, procedure, visible) = unsafe {
        let tid = GetWindowThreadProcessId(hwnd, ptr::null_mut());
        // The procedure as the window's own character set stores it: the other variant would give
        // a conversion handle instead of the address.
        let procedure =
            if IsWindowUnicode(hwnd) != 0 { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) } else { GetWindowLongPtrA(hwnd, GWLP_WNDPROC) };
        (tid, GetAncestor(hwnd, GA_PARENT), procedure.cast_unsigned(), IsWindowVisible(hwnd) != 0)
    };
    let mut line = format!(
        "{hwnd:?} {kind} class={:?} thread {tid}{} parent={parent:?} {} proc=0x{procedure:X} in ",
        class_name(hwnd),
        thread_tag(tid),
        if visible { "visible" } else { "hidden" },
    );
    write_module(procedure, &mut line);
    let offset = plugin_offset(procedure);
    if let Some(offset) = offset {
        let _ = write!(line, " [plugin +0x{offset:X}]");
    }
    (line, offset.is_some())
}

/// The ids of the process's threads.
fn process_threads(pid: u32) -> Vec<u32> {
    let mut threads = Vec::new();
    // SAFETY: a snapshot of the system's threads, walked with a struct of the size it is told, closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            println!("probe: census: CreateToolhelp32Snapshot failed (GetLastError {})", last_error());
            return threads;
        }
        let size = u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap_or(0);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size;
        let mut more = Thread32First(snapshot, &raw mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                threads.push(entry.th32ThreadID);
            }
            entry.dwSize = size;
            more = Thread32Next(snapshot, &raw mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    threads
}

type NtQueryInformationThread = unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;

/// `ntdll!NtQueryInformationThread`, looked up once.
fn nt_query_information_thread() -> Option<NtQueryInformationThread> {
    static FUNCTION: OnceLock<Option<NtQueryInformationThread>> = OnceLock::new();
    *FUNCTION.get_or_init(|| {
        let ntdll: Vec<u16> = "ntdll.dll".encode_utf16().chain(Some(0)).collect();
        // SAFETY: ntdll is always loaded; the function has this signature.
        unsafe {
            let module = GetModuleHandleW(ntdll.as_ptr());
            if module.is_null() {
                return None;
            }
            let f = GetProcAddress(module, c"NtQueryInformationThread".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtQueryInformationThread>(f))
        }
    })
}

/// One thread's line, and whether its start address lies in the plugin's image.
fn thread_line(tid: u32) -> (String, bool) {
    let mut line = format!("{tid}{}", thread_tag(tid));
    // SAFETY: a thread of this process, opened for queries and closed below.
    let thread = unsafe { OpenThread(THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
    if thread.is_null() {
        let _ = write!(line, " (OpenThread failed, GetLastError {})", last_error());
        return (line, false);
    }
    let mut start = 0usize;
    let size = u32::try_from(std::mem::size_of::<usize>()).unwrap_or(0);
    let status = nt_query_information_thread().map_or(-1, |query| {
        // SAFETY: the start-address class fills one pointer-sized value.
        unsafe { query(thread, THREAD_QUERY_SET_WIN32_START_ADDRESS, (&raw mut start).cast(), size, ptr::null_mut()) }
    });
    let mut in_plugin = false;
    if status == 0 {
        let _ = write!(line, " start=0x{start:X} in ");
        write_module(start, &mut line);
        if let Some(offset) = plugin_offset(start) {
            in_plugin = true;
            let _ = write!(line, " [plugin +0x{offset:X}]");
        }
    } else {
        let _ = write!(line, " start=? (NtQueryInformationThread 0x{:08X})", status.cast_unsigned());
    }
    // SAFETY: `text` is the description Windows allocates (freed with `LocalFree`), NUL-terminated.
    unsafe {
        let mut text: windows_sys::core::PWSTR = ptr::null_mut();
        if GetThreadDescription(thread, &raw mut text) >= 0 && !text.is_null() {
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            if !name.is_empty() {
                let _ = write!(line, " name={name:?}");
            }
            LocalFree(text.cast());
        }
        CloseHandle(thread);
    }
    (line, in_plugin)
}

// ---------------------------------------------------------------------------------------------
// Pump

fn message_name(message: u32) -> String {
    match message {
        0x0002 => "WM_DESTROY".into(),
        0x000F => "WM_PAINT".into(),
        0x0018 => "WM_SHOWWINDOW".into(),
        0x0113 => "WM_TIMER".into(),
        0x0118 => "WM_SYSTIMER".into(),
        0x0200 => "WM_MOUSEMOVE".into(),
        0x02A3 => "WM_MOUSELEAVE".into(),
        0x0400..0x8000 => format!("WM_USER+{}", message - 0x0400),
        0x8000..0xC000 => format!("WM_APP+{}", message - 0x8000),
        _ => format!("0x{message:04X}"),
    }
}

/// Dispatch this thread's messages for `time` (`PeekMessageW`, never blocking), and say how many
/// went to which window class and message. A `WM_QUIT` taken off the queue is dropped and noted.
pub fn pump(time: Duration) -> String {
    let until = Instant::now() + time;
    let mut counts: BTreeMap<(String, u32), u32> = BTreeMap::new();
    let mut total = 0u32;
    let mut quits = 0u32;
    while Instant::now() < until {
        // SAFETY: an ordinary message pump on this thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&raw mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    quits += 1;
                    continue;
                }
                // The class before the dispatch: the window may be gone after it.
                let class = if msg.hwnd.is_null() { "(thread message)".to_owned() } else { class_name(msg.hwnd) };
                *counts.entry((class, msg.message)).or_default() += 1;
                total += 1;
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
                if Instant::now() >= until {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let list =
        counts.iter().map(|((class, message), n)| format!("{class:?} {} x{n}", message_name(*message))).collect::<Vec<_>>().join(", ");
    format!(
        "dispatched {total} messages in {} ms{}{}{}",
        time.as_millis(),
        if quits > 0 { format!(" (and {quits} WM_QUIT, dropped)") } else { String::new() },
        if list.is_empty() { "" } else { ": " },
        list
    )
}
