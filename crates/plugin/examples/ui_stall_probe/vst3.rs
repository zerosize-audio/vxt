//! The UI stall probe's VST3 host (Maschine 2 loads the VST3 build): the module and its factory, the
//! component and its controller, the audio thread's `process`, the state calls, the restart a strict
//! host does for `restartComponent`, and (Windows, Linux) the editor's `IPlugView` in the host window.
//! On Linux the host's `IPlugFrame` is also its `Steinberg::Linux::IRunLoop`: nih-plug's wrapper
//! registers a socket there and posts its GUI-thread tasks through it while the editor is open, and
//! the main thread's loop services it (see [`run_loop`]).
//!
//! The interfaces come from `vst3-sys`, the bindings nih-plug's VST3 wrapper implements, at the same
//! commit: the vtables, IIDs and structs the probe calls are the ones the plugin was built against.
//! The host's own objects (`IHostApplication`, `IComponentHandler`, `IPlugFrame`, `IBStream`, the
//! event lists and parameter changes) are made with its `VST3` attribute macro, one interface each,
//! so an object's address is its interface pointer.
//!
//! Everything format-independent (the window and message loop, the clock, pings, input, the lines
//! and the result) is the CLAP mode's, in the parent module.

#![allow(clippy::unnecessary_box_returns, reason = "the VST3 attribute macro's `allocate` returns a Box")]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use vst3_sys as vst3_com;
use vst3_sys::base::{
    IBStream, IPluginBase, IPluginFactory, IPluginFactory3, PClassInfo, kIBSeekCur, kIBSeekEnd, kIBSeekSet, kInvalidArgument,
    kNoInterface, kResultOk, tresult,
};
use vst3_sys::gui::{IPlugFrame, IPlugView, ViewRect};
use vst3_sys::interfaces::IUnknown;
use vst3_sys::utils::{SharedVstPtr, StaticVstPtr};
use vst3_sys::vst::{
    AudioBusBuffers, BusDirections, Event, EventData, EventTypes, IAudioProcessor, IComponent, IComponentHandler, IConnectionPoint,
    IEditController, IEventList, IHostApplication, IParamValueQueue, IParameterChanges, MediaTypes, NoteOffEvent, NoteOnEvent,
    ParamID, ParamValue, ParameterInfo, ProcessContext, ProcessData, ProcessModes, ProcessSetup, RestartFlags, SymbolicSampleSizes,
    kStereo,
};
use vst3_sys::{ComInterface, IID, RawVstPtr, VST3, VstPtr};

use super::{
    AudioClock, Blocks, Note, Options, Plugin, Probe, Queue, SHARED, checkpoint, drive, ms, nanos, on_main_thread, peak, request_restart,
    sample_rate,
};
#[cfg(any(windows, target_os = "linux"))]
use super::{now_ns, secs};
#[cfg(target_os = "linux")]
use vst3_sys::gui::linux::{FileDescriptor, IEventHandler, IRunLoop, ITimerHandler, TimerInterval};

/// `ProcessContext` state flags (the bindings do not have them): tempo, time signature and the
/// continuous time are valid; the transport is stopped.
const CONTEXT_STATE: u32 = (1 << 10) | (1 << 13) | (1 << 17);
/// nih-plug names the parameters it adds for MIDI CCs like this.
const MIDI_CC_PARAM: &str = "MIDI Ch. ";

// ---------------------------------------------------------------------------------------------
// Interface pointers

/// One reference to a host object made here; released (and freed with the last reference) on drop.
struct Own<T: IUnknown>(NonNull<T>);

impl<T: IUnknown> Own<T> {
    /// Take the reference `allocate` gives.
    fn new(object: Box<T>) -> Self {
        Self(NonNull::from(Box::leak(object)))
    }

    /// The object as its one interface: its first field is that interface's vtable pointer.
    fn iface(&self) -> *mut c_void {
        self.0.as_ptr().cast()
    }
}

impl<T: IUnknown> Deref for Own<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: we hold a reference, so the object is alive.
        unsafe { self.0.as_ref() }
    }
}

impl<T: IUnknown> Drop for Own<T> {
    fn drop(&mut self) {
        // SAFETY: gives back the reference this holds.
        unsafe { self.0.as_ref().release() };
    }
}

/// An interface pointer as the bindings' `SharedVstPtr` argument type, which has no constructor
/// (nih-plug transmutes too): both are one pointer.
unsafe fn shared<I: ComInterface + ?Sized>(p: *mut c_void) -> SharedVstPtr<I> {
    // SAFETY: `SharedVstPtr` is a transparent wrapper around the interface pointer.
    unsafe { std::mem::transmute_copy(&p) }
}

/// An interface pointer as the bindings' `StaticVstPtr` field type (no constructor either).
unsafe fn static_ptr<I: ComInterface + ?Sized>(p: *mut c_void) -> StaticVstPtr<I> {
    // SAFETY: `StaticVstPtr` is a transparent wrapper around the interface pointer.
    unsafe { std::mem::transmute_copy(&p) }
}

/// A lifecycle or state call into the plugin from the main thread: a `restartComponent` made
/// inside it counts as nested (a host that restarts right there would re-enter the plugin).
fn call<R>(f: impl FnOnce() -> R) -> R {
    SHARED.in_plugin_call.store(true, Ordering::Release);
    let r = f();
    SHARED.in_plugin_call.store(false, Ordering::Release);
    r
}

fn utf16_name(chars: &[i16]) -> String {
    let units: Vec<u16> = chars.iter().map(|c| c.cast_unsigned()).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&units)
}

fn c_name(chars: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().map(|c| c.cast_unsigned()).take_while(|&c| c != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------------------------
// The host's objects

#[VST3(implements(IHostApplication))]
struct HostApplication {}

impl IHostApplication for HostApplication {
    unsafe fn get_name(&self, name: *mut u16) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        // A String128.
        for (i, c) in "ui_stall_probe".encode_utf16().chain(Some(0)).enumerate() {
            // SAFETY: the caller's buffer holds 128 characters.
            unsafe { *name.add(i) = c };
        }
        kResultOk
    }

    /// No `IMessage` / `IAttributeList` here: nih-plug does not ask for them.
    unsafe fn create_instance(&self, _cid: *const IID, _iid: *const IID, obj: *mut *mut c_void) -> tresult {
        if !obj.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { *obj = ptr::null_mut() };
        }
        kNoInterface
    }
}

/// Counts the plugin's edits and restart requests; a latency or IO change is restarted later on
/// the main thread (see `Probe::restart`).
#[VST3(implements(IComponentHandler))]
struct ComponentHandler {}

impl IComponentHandler for ComponentHandler {
    unsafe fn begin_edit(&self, _id: ParamID) -> tresult {
        SHARED.vst3_begin_edits.fetch_add(1, Ordering::Relaxed);
        SHARED.out_gestures.fetch_add(1, Ordering::Relaxed);
        kResultOk
    }

    unsafe fn perform_edit(&self, id: ParamID, _value_normalized: ParamValue) -> tresult {
        SHARED.vst3_perform_edits.fetch_add(1, Ordering::Relaxed);
        SHARED.out_param_events.fetch_add(1, Ordering::Relaxed);
        if id == SHARED.watched_param.load(Ordering::Relaxed) {
            SHARED.watched_events.fetch_add(1, Ordering::Relaxed);
        }
        kResultOk
    }

    unsafe fn end_edit(&self, _id: ParamID) -> tresult {
        SHARED.vst3_end_edits.fetch_add(1, Ordering::Relaxed);
        kResultOk
    }

    unsafe fn restart_component(&self, flags: i32) -> tresult {
        const LATENCY: i32 = RestartFlags::kLatencyChanged as i32;
        const IO: i32 = RestartFlags::kIoChanged as i32;
        const PARAM_VALUES: i32 = RestartFlags::kParamValuesChanged as i32;
        SHARED.vst3_restart_calls.fetch_add(1, Ordering::Relaxed);
        if !on_main_thread() {
            SHARED.vst3_restart_off_main.fetch_add(1, Ordering::Relaxed);
        }
        if SHARED.in_plugin_call.load(Ordering::Acquire) {
            SHARED.vst3_restart_nested.fetch_add(1, Ordering::Relaxed);
        }
        if flags & LATENCY != 0 {
            SHARED.latency_changed.fetch_add(1, Ordering::Relaxed);
        }
        if flags & IO != 0 {
            SHARED.vst3_restart_io.fetch_add(1, Ordering::Relaxed);
        }
        if flags & PARAM_VALUES != 0 {
            SHARED.vst3_restart_param_values.fetch_add(1, Ordering::Relaxed);
        }
        if flags & !(LATENCY | IO | PARAM_VALUES) != 0 {
            SHARED.vst3_restart_other.fetch_add(1, Ordering::Relaxed);
        }
        if flags & (LATENCY | IO) != 0 {
            request_restart();
        }
        kResultOk
    }
}

/// The editor's frame: `resizeView` resizes the host window and tells the view its new size. On
/// Linux it is also the host's run loop (nih-plug asks the frame for `IRunLoop`).
#[cfg(not(target_os = "linux"))]
#[VST3(implements(IPlugFrame))]
struct PlugFrame {}

#[cfg(target_os = "linux")]
#[VST3(implements(IPlugFrame, IRunLoop))]
struct PlugFrame {}

impl IPlugFrame for PlugFrame {
    unsafe fn resize_view(&self, view: SharedVstPtr<dyn IPlugView>, new_size: *mut ViewRect) -> tresult {
        SHARED.resize_requests.fetch_add(1, Ordering::Relaxed);
        if new_size.is_null() {
            return kInvalidArgument;
        }
        #[cfg(windows)]
        {
            // SAFETY: the plugin's rectangle, valid for the call.
            let r = unsafe { *new_size };
            let host = SHARED.host_hwnd.load(Ordering::Acquire);
            if host != 0 {
                super::win::set_client_size(host as super::win::HWND, r.right - r.left, r.bottom - r.top + super::HOST_BAND);
            }
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the plugin's rectangle, valid for the call.
            let r = unsafe { *new_size };
            super::lin::set_host_size(u32::try_from(r.right - r.left).unwrap_or(1), u32::try_from(r.bottom - r.top).unwrap_or(1));
        }
        if let Some(view) = view.upgrade() {
            // SAFETY: the view the plugin passed, with its rectangle.
            unsafe { view.on_size(new_size) };
        }
        kResultOk
    }
}

#[cfg(target_os = "linux")]
impl IRunLoop for PlugFrame {
    unsafe fn register_event_handler(&self, handler: SharedVstPtr<dyn IEventHandler>, fd: FileDescriptor) -> tresult {
        run_loop::register_handler(handler, fd)
    }

    unsafe fn unregister_event_handler(&self, handler: SharedVstPtr<dyn IEventHandler>) -> tresult {
        run_loop::unregister_handler(handler)
    }

    unsafe fn register_timer(&self, timer: SharedVstPtr<dyn ITimerHandler>, ms: TimerInterval) -> tresult {
        run_loop::register_timer(timer, ms)
    }

    unsafe fn unregister_timer(&self, timer: SharedVstPtr<dyn ITimerHandler>) -> tresult {
        run_loop::unregister_timer(timer)
    }
}

/// The host's run loop on Linux (`Steinberg::Linux::IRunLoop`), the least a host must do: the
/// plugin registers file descriptors with an event handler and timers with an interval, and the
/// main thread's loop calls `onFDIsSet` for a descriptor that is readable and `onTimer` for a timer
/// that is due ([`service`]). The handlers are not reference-counted here: the plugin unregisters
/// each before it goes (nih-plug does, when the frame is unset).
#[cfg(target_os = "linux")]
pub mod run_loop {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use vst3_sys::base::{kInvalidArgument, kResultOk, tresult};
    use vst3_sys::gui::linux::{FileDescriptor, IEventHandler, ITimerHandler, TimerInterval};
    use vst3_sys::utils::SharedVstPtr;
    use vst3_sys::{ComInterface, RawVstPtr};

    type HandlerPtr = *mut *mut <dyn IEventHandler as ComInterface>::VTable;
    type TimerPtr = *mut *mut <dyn ITimerHandler as ComInterface>::VTable;

    /// Registered handlers (interface pointer as an integer, descriptor) and timers (pointer,
    /// interval, next time due).
    static HANDLERS: Mutex<Vec<(usize, FileDescriptor)>> = Mutex::new(Vec::new());
    static TIMERS: Mutex<Vec<(usize, Duration, Instant)>> = Mutex::new(Vec::new());
    static REGISTERED: AtomicU64 = AtomicU64::new(0);
    static UNREGISTERED: AtomicU64 = AtomicU64::new(0);
    static FD_CALLS: AtomicU64 = AtomicU64::new(0);
    static TIMERS_REGISTERED: AtomicU64 = AtomicU64::new(0);
    static TIMER_CALLS: AtomicU64 = AtomicU64::new(0);

    pub fn register_handler(handler: SharedVstPtr<dyn IEventHandler>, fd: FileDescriptor) -> tresult {
        let mut handler = handler;
        if handler.is_null() || fd < 0 {
            return kInvalidArgument;
        }
        let Ok(mut handlers) = HANDLERS.lock() else { return kInvalidArgument };
        handlers.push((handler.as_ptr() as usize, fd));
        REGISTERED.fetch_add(1, Ordering::Relaxed);
        println!("probe: run loop: the plugin registered an event handler for fd {fd}");
        kResultOk
    }

    pub fn unregister_handler(handler: SharedVstPtr<dyn IEventHandler>) -> tresult {
        let mut handler = handler;
        let key = handler.as_ptr() as usize;
        let Ok(mut handlers) = HANDLERS.lock() else { return kInvalidArgument };
        let before = handlers.len();
        handlers.retain(|&(h, _)| h != key);
        if handlers.len() == before {
            return kInvalidArgument;
        }
        UNREGISTERED.fetch_add(1, Ordering::Relaxed);
        println!("probe: run loop: the plugin unregistered its event handler");
        kResultOk
    }

    pub fn register_timer(timer: SharedVstPtr<dyn ITimerHandler>, ms: TimerInterval) -> tresult {
        let mut timer = timer;
        if timer.is_null() {
            return kInvalidArgument;
        }
        let every = Duration::from_millis(ms.max(1));
        let Ok(mut timers) = TIMERS.lock() else { return kInvalidArgument };
        timers.push((timer.as_ptr() as usize, every, Instant::now() + every));
        TIMERS_REGISTERED.fetch_add(1, Ordering::Relaxed);
        println!("probe: run loop: the plugin registered a timer every {ms} ms");
        kResultOk
    }

    pub fn unregister_timer(timer: SharedVstPtr<dyn ITimerHandler>) -> tresult {
        let mut timer = timer;
        let key = timer.as_ptr() as usize;
        let Ok(mut timers) = TIMERS.lock() else { return kInvalidArgument };
        let before = timers.len();
        timers.retain(|&(t, _, _)| t != key);
        if timers.len() == before { kInvalidArgument } else { kResultOk }
    }

    /// Call the handlers whose descriptor is readable and the timers that are due, without waiting.
    /// On the main thread. A handler or timer unregistered by an earlier call is skipped.
    pub fn service() {
        let handlers = HANDLERS.lock().map(|h| h.clone()).unwrap_or_default();
        if !handlers.is_empty() {
            let mut fds: Vec<libc::pollfd> = handlers.iter().map(|&(_, fd)| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
            let count = libc::nfds_t::try_from(fds.len()).unwrap_or(0);
            // SAFETY: an array of `count` pollfd structs; no wait.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), count, 0) };
            if ready > 0 {
                for (&(handler, fd), polled) in handlers.iter().zip(&fds) {
                    let still = HANDLERS.lock().is_ok_and(|h| h.iter().any(|&(p, f)| p == handler && f == fd));
                    if polled.revents & libc::POLLIN == 0 || !still {
                        continue;
                    }
                    // SAFETY: a handler the plugin registered and has not unregistered.
                    if let Some(handler) = unsafe { RawVstPtr::<dyn IEventHandler>::new(handler as HandlerPtr) } {
                        FD_CALLS.fetch_add(1, Ordering::Relaxed);
                        // SAFETY: on the host's UI thread, as the plugin expects.
                        unsafe { handler.on_fd_is_set(fd) };
                    }
                }
            }
        }
        let now = Instant::now();
        let due: Vec<usize> = TIMERS
            .lock()
            .map(|mut timers| {
                timers
                    .iter_mut()
                    .filter(|t| t.2 <= now)
                    .map(|t| {
                        t.2 = now + t.1;
                        t.0
                    })
                    .collect()
            })
            .unwrap_or_default();
        for timer in due {
            let still = TIMERS.lock().is_ok_and(|t| t.iter().any(|&(p, _, _)| p == timer));
            // SAFETY: a timer the plugin registered and has not unregistered.
            if still && let Some(timer) = unsafe { RawVstPtr::<dyn ITimerHandler>::new(timer as TimerPtr) } {
                TIMER_CALLS.fetch_add(1, Ordering::Relaxed);
                // SAFETY: on the host's UI thread.
                unsafe { timer.on_timer() };
            }
        }
    }

    /// The run loop's counts, for the lines.
    pub fn line() -> String {
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        format!(
            "run loop (IRunLoop): event handlers registered {} unregistered {} still registered {}, onFDIsSet calls {}, timers registered {} still registered {}, onTimer calls {}",
            n(&REGISTERED),
            n(&UNREGISTERED),
            HANDLERS.lock().map_or(0, |h| h.len()),
            n(&FD_CALLS),
            n(&TIMERS_REGISTERED),
            TIMERS.lock().map_or(0, |t| t.len()),
            n(&TIMER_CALLS),
        )
    }
}

/// The run loop's counts (Linux), for the summary and the teardown pump.
#[cfg(target_os = "linux")]
pub fn run_loop_line() -> String {
    run_loop::line()
}

/// A memory `IBStream`, as hosts give `getState` and `setState`.
#[VST3(implements(IBStream))]
struct MemoryStream {
    data: RefCell<Vec<u8>>,
    pos: Cell<usize>,
}

impl MemoryStream {
    fn with(data: Vec<u8>) -> Own<Self> {
        Own::new(Self::allocate(RefCell::new(data), Cell::new(0)))
    }
}

impl IBStream for MemoryStream {
    unsafe fn read(&self, buffer: *mut c_void, num_bytes: i32, num_bytes_read: *mut i32) -> tresult {
        let data = self.data.borrow();
        let pos = self.pos.get().min(data.len());
        let n = usize::try_from(num_bytes).unwrap_or(0).min(data.len() - pos);
        if n > 0 {
            if buffer.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: the caller's buffer holds `num_bytes` bytes.
            unsafe { ptr::copy_nonoverlapping(data[pos..].as_ptr(), buffer.cast::<u8>(), n) };
        }
        self.pos.set(pos + n);
        if !num_bytes_read.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { *num_bytes_read = i32::try_from(n).unwrap_or(0) };
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *const c_void, num_bytes: i32, num_bytes_written: *mut i32) -> tresult {
        let n = usize::try_from(num_bytes).unwrap_or(0);
        if n > 0 {
            if buffer.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: the caller's buffer holds `num_bytes` bytes.
            let src = unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), n) };
            let mut data = self.data.borrow_mut();
            let pos = self.pos.get();
            if data.len() < pos + n {
                data.resize(pos + n, 0);
            }
            data[pos..pos + n].copy_from_slice(src);
            self.pos.set(pos + n);
        }
        if !num_bytes_written.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { *num_bytes_written = num_bytes.max(0) };
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: i64, mode: i32, result: *mut i64) -> tresult {
        let len = i64::try_from(self.data.borrow().len()).unwrap_or(i64::MAX);
        let here = i64::try_from(self.pos.get()).unwrap_or(i64::MAX);
        let base = if mode == kIBSeekSet {
            0
        } else if mode == kIBSeekCur {
            here
        } else if mode == kIBSeekEnd {
            len
        } else {
            return kInvalidArgument;
        };
        let to = base.saturating_add(pos).clamp(0, len);
        self.pos.set(usize::try_from(to).unwrap_or(0));
        if !result.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { *result = to };
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut i64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the caller's out pointer.
        unsafe { *pos = i64::try_from(self.pos.get()).unwrap_or(i64::MAX) };
        kResultOk
    }
}

/// A block's events: the host's notes in, the plugin's events out.
#[VST3(implements(IEventList))]
struct EventList {
    events: RefCell<Vec<Event>>,
}

impl IEventList for EventList {
    unsafe fn get_event_count(&self) -> i32 {
        i32::try_from(self.events.borrow().len()).unwrap_or(0)
    }

    unsafe fn get_event(&self, index: i32, e: *mut Event) -> tresult {
        match (usize::try_from(index).ok().and_then(|i| self.events.borrow().get(i).copied()), e.is_null()) {
            (Some(event), false) => {
                // SAFETY: the caller's out pointer.
                unsafe { *e = event };
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn add_event(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the plugin's event, valid for the call.
        self.events.borrow_mut().push(unsafe { *e });
        kResultOk
    }
}

/// One parameter's changes in a block.
#[VST3(implements(IParamValueQueue))]
struct ParamQueue {
    id: Cell<ParamID>,
    points: RefCell<Vec<(i32, f64)>>,
}

impl IParamValueQueue for ParamQueue {
    unsafe fn get_parameter_id(&self) -> u32 {
        self.id.get()
    }

    unsafe fn get_point_count(&self) -> i32 {
        i32::try_from(self.points.borrow().len()).unwrap_or(0)
    }

    unsafe fn get_point(&self, index: i32, sample_offset: *mut i32, value: *mut f64) -> tresult {
        let point = usize::try_from(index).ok().and_then(|i| self.points.borrow().get(i).copied());
        match point {
            Some((offset, v)) if !sample_offset.is_null() && !value.is_null() => {
                // SAFETY: the caller's out pointers.
                unsafe {
                    *sample_offset = offset;
                    *value = v;
                }
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn add_point(&self, sample_offset: i32, value: f64, index: *mut i32) -> tresult {
        let mut points = self.points.borrow_mut();
        points.push((sample_offset, value));
        if !index.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { *index = i32::try_from(points.len() - 1).unwrap_or(0) };
        }
        kResultOk
    }
}

/// A block's parameter changes, in or out: a fixed set of queues, reused every block.
#[VST3(implements(IParameterChanges))]
struct ParamChanges {
    queues: Vec<Own<ParamQueue>>,
    used: Cell<usize>,
}

impl ParamChanges {
    fn with_queues(n: usize) -> Own<Self> {
        let queues = (0..n).map(|_| Own::new(ParamQueue::allocate(Cell::new(0), RefCell::new(Vec::with_capacity(8))))).collect();
        Own::new(Self::allocate(queues, Cell::new(0)))
    }

    fn clear(&self) {
        for q in &self.queues[..self.used.get()] {
            q.points.borrow_mut().clear();
        }
        self.used.set(0);
    }

    /// The queue for `id`, a new one if this block has none yet.
    fn queue(&self, id: ParamID) -> Option<(usize, &ParamQueue)> {
        let used = self.used.get();
        if let Some(i) = self.queues[..used].iter().position(|q| q.id.get() == id) {
            return Some((i, &self.queues[i]));
        }
        let q = self.queues.get(used)?;
        q.id.set(id);
        q.points.borrow_mut().clear();
        self.used.set(used + 1);
        Some((used, q))
    }

    /// Book the points the plugin wrote as its parameter output.
    fn count_output(&self) {
        for q in &self.queues[..self.used.get()] {
            let points = u64::try_from(q.points.borrow().len()).unwrap_or(0);
            SHARED.out_param_events.fetch_add(points, Ordering::Relaxed);
            if q.id.get() == SHARED.watched_param.load(Ordering::Relaxed) {
                SHARED.watched_events.fetch_add(points, Ordering::Relaxed);
            }
        }
    }
}

impl IParameterChanges for ParamChanges {
    unsafe fn get_parameter_count(&self) -> i32 {
        i32::try_from(self.used.get()).unwrap_or(0)
    }

    unsafe fn get_parameter_data(&self, index: i32) -> StaticVstPtr<dyn IParamValueQueue> {
        let q = usize::try_from(index).ok().filter(|&i| i < self.used.get()).map_or(ptr::null_mut(), |i| self.queues[i].iface());
        // SAFETY: one of our queues, or null.
        unsafe { static_ptr(q) }
    }

    unsafe fn add_parameter_data(&self, id: *const u32, index: *mut i32) -> StaticVstPtr<dyn IParamValueQueue> {
        // SAFETY: the caller's id.
        let found = if id.is_null() { None } else { self.queue(unsafe { *id }) };
        let q = found.map_or(ptr::null_mut(), |(i, q)| {
            if !index.is_null() {
                // SAFETY: the caller's out pointer.
                unsafe { *index = i32::try_from(i).unwrap_or(0) };
            }
            ptr::from_ref(q).cast_mut().cast()
        });
        // SAFETY: one of our queues, or null.
        unsafe { static_ptr(q) }
    }
}

// ---------------------------------------------------------------------------------------------
// The instance

/// One `setState`: the component's call, the controller's `setComponentState` after it, both in
/// ns, whether the component took it, and the state's size.
pub struct SetStateTiming {
    pub component: u64,
    pub controller: u64,
    pub ok: bool,
    pub bytes: usize,
}

/// The plugin as the host holds it.
pub struct Instance {
    component: VstPtr<dyn IComponent>,
    processor: VstPtr<dyn IAudioProcessor>,
    controller: VstPtr<dyn IEditController>,
    /// The two connection points when the controller is its own object (not so with nih-plug).
    connected: Option<(VstPtr<dyn IConnectionPoint>, VstPtr<dyn IConnectionPoint>)>,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    view: Option<VstPtr<dyn IPlugView>>,
    host: Own<HostApplication>,
    handler: Own<ComponentHandler>,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    frame: Own<PlugFrame>,
    /// The last state `getState` gave, for `setState`.
    last_state: Option<Vec<u8>>,
}

impl Instance {
    pub fn param_value(&self, id: ParamID) -> f64 {
        // SAFETY: controller calls on the main thread.
        unsafe { self.controller.normalized_param_to_plain(id, self.controller.get_param_normalized(id)) }
    }

    pub fn normalized(&self, id: ParamID, plain: f64) -> f64 {
        // SAFETY: a controller call on the main thread.
        unsafe { self.controller.plain_param_to_normalized(id, plain) }
    }

    /// The component's state, as an autosaving host takes it (kept for `setState`).
    pub fn get_state(&mut self) -> Option<Vec<u8>> {
        let stream = MemoryStream::with(Vec::new());
        // SAFETY: on the main thread, with a stream that lives for the call.
        let result = call(|| unsafe { self.component.get_state(shared(stream.iface())) });
        if result != kResultOk {
            return None;
        }
        let data = stream.data.borrow().clone();
        self.last_state = Some(data.clone());
        Some(data)
    }

    /// Load the last saved state: component `setState`, then the controller's `setComponentState`
    /// with the same bytes, as a host loading a preset or undoing does. `None` before any save.
    pub fn set_state(&self) -> Option<SetStateTiming> {
        let state = self.last_state.as_ref()?;
        let stream = MemoryStream::with(state.clone());
        let t0 = Instant::now();
        // SAFETY: on the main thread, with a stream that lives for the call.
        let ok = call(|| unsafe { self.component.set_state(shared(stream.iface())) }) == kResultOk;
        let component = nanos(t0.elapsed());
        let stream = MemoryStream::with(state.clone());
        let t0 = Instant::now();
        // SAFETY: as above.
        call(|| unsafe { self.controller.set_component_state(shared(stream.iface())) });
        let controller = nanos(t0.elapsed());
        Some(SetStateTiming { component, controller, ok, bytes: state.len() })
    }

    /// The restart a strict host does on its main thread for a latency or IO change, with the audio
    /// thread's processing stopped: `setProcessing(false)`, `setActive(false)`, `setActive(true)`,
    /// `setProcessing(true)`.
    pub fn restart(&self) {
        // SAFETY: lifecycle calls on the main thread, with no `process` running.
        unsafe {
            call(|| self.processor.set_processing(0));
            call(|| self.component.set_active(0));
            if call(|| self.component.set_active(1)) != kResultOk {
                println!("probe: setActive(true) after a restart failed");
            }
            if call(|| self.processor.set_processing(1)) != kResultOk {
                println!("probe: setProcessing(true) after a restart failed");
            }
        }
    }
}

/// The processor, sent to the audio thread (VST3 allows `process` there).
#[derive(Clone, Copy)]
struct ProcessorPtr(*mut c_void);
// SAFETY: the audio thread only calls `process`; the main thread keeps the object alive until it
// has joined that thread.
unsafe impl Send for ProcessorPtr {}

#[allow(clippy::cast_possible_wrap, reason = "frame counts of a run of minutes")]
fn audio_thread(processor: ProcessorPtr, blocks: Blocks, max_block: u32, has_input: bool) {
    let _ = SHARED.audio_thread.set(std::thread::current().id());
    // SAFETY: the processor interface pointer, alive until this thread is joined.
    let Some(processor) = (unsafe { RawVstPtr::<dyn IAudioProcessor>::new(processor.0.cast()) }) else { return };
    let frames = max_block as usize;
    let (mut in_l, mut in_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let (mut out_l, mut out_r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    let mut in_ptrs: [*mut c_void; 2] = [in_l.as_mut_ptr().cast(), in_r.as_mut_ptr().cast()];
    let mut out_ptrs: [*mut c_void; 2] = [out_l.as_mut_ptr().cast(), out_r.as_mut_ptr().cast()];
    let mut input = AudioBusBuffers { num_channels: 2, silence_flags: 0, buffers: in_ptrs.as_mut_ptr() };
    let mut output = AudioBusBuffers { num_channels: 2, silence_flags: 0, buffers: out_ptrs.as_mut_ptr() };
    let in_events = Own::new(EventList::allocate(RefCell::new(Vec::with_capacity(16))));
    let out_events = Own::new(EventList::allocate(RefCell::new(Vec::with_capacity(256))));
    let in_params = ParamChanges::with_queues(16);
    let out_params = ParamChanges::with_queues(64);
    let mut context = ProcessContext {
        state: CONTEXT_STATE,
        sample_rate: sample_rate(),
        tempo: 120.0,
        time_sig_num: 4,
        time_sig_den: 4,
        ..ProcessContext::default()
    };
    let mut clock = AudioClock::new(blocks, max_block);
    while !SHARED.stop_audio.load(Ordering::Acquire) {
        // The main thread restarts (setProcessing/setActive) while this one waits.
        if SHARED.pause.load(Ordering::Acquire) {
            SHARED.paused.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(1));
            clock.resume();
            continue;
        }
        SHARED.paused.store(false, Ordering::Release);
        let (n, note) = clock.next_block();
        {
            let mut events = in_events.events.borrow_mut();
            events.clear();
            if let Some(note) = note {
                events.push(note_event(note));
            }
        }
        in_params.clear();
        if let Ok(mut queued) = SHARED.host_params.try_lock() {
            for (id, value) in queued.drain(..) {
                if let Some((_, q)) = in_params.queue(id) {
                    q.points.borrow_mut().push((0, value));
                }
            }
        }
        out_events.events.borrow_mut().clear();
        out_params.clear();
        context.continuous_time_samples = i64::try_from(clock.frames_done).unwrap_or(i64::MAX);
        // SAFETY: our objects, alive for the call.
        let mut data = unsafe {
            ProcessData {
                process_mode: ProcessModes::kRealtime as i32,
                symbolic_sample_size: SymbolicSampleSizes::kSample32 as i32,
                num_samples: n as i32,
                num_inputs: i32::from(has_input),
                num_outputs: 1,
                inputs: if has_input { &raw mut input } else { ptr::null_mut() },
                outputs: &raw mut output,
                input_param_changes: static_ptr(in_params.iface()),
                output_param_changes: static_ptr(out_params.iface()),
                input_events: static_ptr(in_events.iface()),
                output_events: static_ptr(out_events.iface()),
                context: &raw mut context,
            }
        };
        let t0 = Instant::now();
        // SAFETY: on the audio thread, processing, with buffers of at least `n` frames.
        let status = unsafe { processor.process(&raw mut data) };
        let took = t0.elapsed();
        if status != kResultOk {
            eprintln!("probe: process returned {status} at block {}", clock.index);
        }
        out_params.count_output();
        clock.finish_block(n, took, peak(&out_l, &out_r, n));
    }
}

fn note_event(note: Note) -> Event {
    let event = match note {
        Note::On => EventData { note_on: NoteOnEvent { channel: 0, pitch: 60, tuning: 0.0, velocity: 0.8, length: 0, note_id: -1 } },
        Note::Off => EventData { note_off: NoteOffEvent { channel: 0, pitch: 60, velocity: 0.0, note_id: -1, tuning: 0.0 } },
    };
    let type_ = match note {
        Note::On => EventTypes::kNoteOnEvent,
        Note::Off => EventTypes::kNoteOffEvent,
    };
    Event { bus_index: 0, sample_offset: 0, ppq_position: 0.0, flags: 0, type_: type_ as u16, event }
}

// ---------------------------------------------------------------------------------------------
// The module

/// The module's entry and exit functions, per platform (nih-plug exports them; they set up its logger).
fn module_entry(library: &libloading::Library) -> Result<(), String> {
    // SAFETY: the VST3 module entry points, with their signatures.
    unsafe {
        #[cfg(windows)]
        if let Ok(init) = library.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0")
            && !init()
        {
            return Err("InitDll returned false".into());
        }
        #[cfg(target_os = "macos")]
        {
            let entry = library.get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"bundleEntry\0").map_err(|e| format!("bundleEntry: {e}"))?;
            if !entry(ptr::null_mut()) {
                return Err("bundleEntry returned false".into());
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let entry = library.get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"ModuleEntry\0").map_err(|e| format!("ModuleEntry: {e}"))?;
            if !entry(ptr::null_mut()) {
                return Err("ModuleEntry returned false".into());
            }
        }
    }
    Ok(())
}

/// The module's exit function (`ExitDll` on Windows), called by the shared unload step.
pub fn module_exit(library: &libloading::Library) {
    #[cfg(windows)]
    const EXIT: &[u8] = b"ExitDll\0";
    #[cfg(target_os = "macos")]
    const EXIT: &[u8] = b"bundleExit\0";
    #[cfg(all(unix, not(target_os = "macos")))]
    const EXIT: &[u8] = b"ModuleExit\0";
    // SAFETY: the module's exit function, after every object of the module is gone.
    unsafe {
        #[cfg(windows)]
        let exit = library.get::<unsafe extern "system" fn() -> bool>(EXIT);
        #[cfg(not(windows))]
        let exit = library.get::<unsafe extern "C" fn() -> bool>(EXIT);
        if let Ok(exit) = exit
            && !exit()
        {
            println!("probe: the module's exit function returned false");
        }
    }
}

/// Pump the main run loop once without waiting (macOS), where nih-plug's VST3 wrapper posts its
/// main-thread tasks.
#[cfg(target_os = "macos")]
pub fn pump_main_run_loop() {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source_handled: u8) -> i32;
    }
    // SAFETY: on the main thread, the default mode, no wait.
    unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, 0) };
}

/// Service the main thread's side of the host on Linux: the VST3 run loop's descriptors and timers,
/// and the X11 host window's events.
#[cfg(target_os = "linux")]
pub fn pump_main_run_loop() {
    run_loop::service();
    super::lin::pump_x_events();
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn pump_main_run_loop() {}

/// The audio-module class's id and name, from the factory.
fn find_class(factory: &VstPtr<dyn IPluginFactory>) -> Result<(IID, String), String> {
    // SAFETY: factory calls with structs it fills.
    unsafe {
        for i in 0..factory.count_classes() {
            let mut info: PClassInfo = std::mem::zeroed();
            if factory.get_class_info(i, &raw mut info) != kResultOk {
                continue;
            }
            let category = c_name(&info.category);
            let name = c_name(&info.name);
            println!("probe: class {i}: {category:?} {name:?}");
            if category == "Audio Module Class" {
                return Ok((info.cid, name));
            }
        }
    }
    Err("no \"Audio Module Class\" in the factory".into())
}

/// The plugin's parameters by name (nih-plug's MIDI CC parameters counted, not listed).
fn find_params(controller: &VstPtr<dyn IEditController>) -> (Option<ParamID>, Option<ParamID>) {
    let (mut output, mut c1, mut midi) = (None, None, 0);
    // SAFETY: controller calls on the main thread, with a struct it fills.
    unsafe {
        for i in 0..controller.get_parameter_count() {
            let mut info: ParameterInfo = std::mem::zeroed();
            if controller.get_parameter_info(i, &raw mut info) != kResultOk {
                continue;
            }
            let name = utf16_name(&info.title);
            if name.starts_with(MIDI_CC_PARAM) {
                midi += 1;
                continue;
            }
            match name.as_str() {
                "Output" => output = Some(info.id),
                "C1" => c1 = Some(info.id),
                _ => {}
            }
            let plain = |v| controller.normalized_param_to_plain(info.id, v);
            println!("probe: param {i} id={} {name:?} {}..{}", info.id, plain(0.0), plain(1.0));
        }
    }
    println!("probe: and {midi} parameters for MIDI CCs");
    (output, c1)
}

/// Bus counts: (audio in, audio out, event in).
fn bus_counts(component: &VstPtr<dyn IComponent>) -> (i32, i32, i32) {
    let (audio, event) = (MediaTypes::kAudio as i32, MediaTypes::kEvent as i32);
    let (input, output) = (BusDirections::kInput as i32, BusDirections::kOutput as i32);
    // SAFETY: plain component calls on the main thread.
    unsafe { (component.get_bus_count(audio, input), component.get_bus_count(audio, output), component.get_bus_count(event, input)) }
}

/// The VST3 lifecycle, as Maschine-like hosts do it: module entry, factory, component (initialized
/// with the host application), processor and controller, component handler, bus arrangements,
/// `setupProcessing`, `setActive(true)`, `setProcessing(true)`, the run, then the way down to the
/// last reference released (the module's exit function and the unload are the caller's, in the
/// teardown mode's order).
#[allow(clippy::too_many_lines, reason = "one host lifecycle, step by step, reads best in one place")]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(unused_variables, reason = "the editor is Windows and Linux only"))]
pub fn run(library: &libloading::Library, options: Options, gui_ok: bool, queue: &Queue) -> Result<bool, String> {
    module_entry(library)?;
    let factory = {
        // SAFETY: `GetPluginFactory` is the VST3 factory entry point; it returns an owned reference.
        unsafe {
            let get = library
                .get::<unsafe extern "system" fn() -> *mut c_void>(b"GetPluginFactory\0")
                .map_err(|e| format!("GetPluginFactory: {e}"))?;
            VstPtr::<dyn IPluginFactory>::owned(get().cast()).ok_or("GetPluginFactory returned null")?
        }
    };
    let host = Own::new(HostApplication::allocate());
    let handler = Own::new(ComponentHandler::allocate());
    let frame = Own::new(PlugFrame::allocate());
    // SAFETY: from here on the calls follow the VST3 lifecycle on the main thread (process on the
    // audio thread), with pointers that stay valid for each call.
    let stalled = unsafe {
        if let Some(factory3) = factory.cast::<dyn IPluginFactory3>() {
            factory3.set_host_context(host.iface());
        }
        let (cid, name) = find_class(&factory)?;
        let mut obj = ptr::null_mut();
        let iid = <dyn IComponent as ComInterface>::IID;
        if factory.create_instance(&raw const cid, &raw const iid, &raw mut obj) != kResultOk {
            return Err(format!("createInstance({name:?}, IComponent) failed"));
        }
        let component = VstPtr::<dyn IComponent>::owned(obj.cast()).ok_or("createInstance gave no component")?;
        if call(|| component.initialize(host.iface())) != kResultOk {
            return Err("IComponent::initialize failed".into());
        }
        let processor = component.cast::<dyn IAudioProcessor>().ok_or("the component is no IAudioProcessor")?;
        // nih-plug: the component is its own edit controller. Otherwise make the controller class
        // and connect the two, as hosts do.
        let (controller, connected) = if let Some(controller) = component.cast::<dyn IEditController>() {
            println!("probe: the component is its own edit controller");
            (controller, None)
        } else {
            let mut controller_cid: IID = std::mem::zeroed();
            if component.get_controller_class_id(&raw mut controller_cid) != kResultOk {
                return Err("no edit controller (neither the component nor a controller class)".into());
            }
            let mut obj = ptr::null_mut();
            let iid = <dyn IEditController as ComInterface>::IID;
            if factory.create_instance(&raw const controller_cid, &raw const iid, &raw mut obj) != kResultOk {
                return Err("createInstance(controller) failed".into());
            }
            let controller = VstPtr::<dyn IEditController>::owned(obj.cast()).ok_or("createInstance gave no controller")?;
            if call(|| controller.initialize(host.iface())) != kResultOk {
                return Err("IEditController::initialize failed".into());
            }
            let connected = component.cast::<dyn IConnectionPoint>().zip(controller.cast::<dyn IConnectionPoint>());
            if let Some((a, b)) = &connected {
                a.connect(shared(b.as_ptr().cast()));
                b.connect(shared(a.as_ptr().cast()));
            }
            println!("probe: separate edit controller, connected: {}", connected.is_some());
            (controller, connected)
        };
        controller.set_component_handler(shared(handler.iface()));

        let (audio_in, audio_out, event_in) = bus_counts(&component);
        println!("probe: busses: audio in {audio_in}, audio out {audio_out}, event in {event_in}");
        let has_input = audio_in > 0;
        let mut ins = [kStereo];
        let mut outs = [kStereo];
        let result = processor.set_bus_arrangements(ins.as_mut_ptr(), i32::from(has_input), outs.as_mut_ptr(), 1);
        println!("probe: setBusArrangements({} stereo out) = {result}", if has_input { "stereo in," } else { "no in," });
        let (audio, event) = (MediaTypes::kAudio as i32, MediaTypes::kEvent as i32);
        let (input, output) = (BusDirections::kInput as i32, BusDirections::kOutput as i32);
        component.activate_bus(audio, output, 0, 1);
        if has_input {
            component.activate_bus(audio, input, 0, 1);
        }
        if event_in > 0 {
            component.activate_bus(event, input, 0, 1);
        }
        let setup = ProcessSetup {
            process_mode: ProcessModes::kRealtime as i32,
            symbolic_sample_size: SymbolicSampleSizes::kSample32 as i32,
            max_samples_per_block: i32::try_from(options.max_block).unwrap_or(i32::MAX),
            sample_rate: sample_rate(),
        };
        if call(|| processor.setup_processing(&raw const setup)) != kResultOk {
            return Err("setupProcessing failed".into());
        }
        let (output_id, c1_id) = find_params(&controller);
        if let Some(id) = output_id {
            SHARED.watched_param.store(id, Ordering::Relaxed);
        }
        let t0 = Instant::now();
        if call(|| component.set_active(1)) != kResultOk {
            return Err("setActive(true) failed".into());
        }
        println!("probe: setActive(true) took {:.1} ms", ms(nanos(t0.elapsed())));
        if call(|| processor.set_processing(1)) != kResultOk {
            println!("probe: setProcessing(true) failed");
        }

        let audio = {
            let ptr = ProcessorPtr(processor.as_ptr().cast());
            let (blocks, max_block) = (options.blocks, options.max_block);
            std::thread::Builder::new()
                .name("probe-audio".into())
                .spawn(move || audio_thread(ptr, blocks, max_block, has_input))
                .map_err(|e| e.to_string())?
        };

        let instance = Instance {
            component,
            processor,
            controller,
            connected,
            view: None,
            host,
            handler,
            frame,
            last_state: None,
        };
        let mut probe = Probe::new(Plugin::Vst3(Box::new(instance)), output_id, c1_id, options, queue);

        #[cfg(windows)]
        let editor_open = gui_ok && open_editor(&mut probe, *queue);
        #[cfg(target_os = "linux")]
        let editor_open = gui_ok && open_editor_x11(&mut probe);
        #[cfg(not(any(windows, target_os = "linux")))]
        let editor_open = false;
        probe = drive(probe, queue, editor_open)?;
        let stalled = probe.summary();

        #[cfg(any(windows, target_os = "linux"))]
        close_editor(&mut probe);
        checkpoint("after-editor-close");
        SHARED.stop_audio.store(true, Ordering::Release);
        let _ = audio.join();
        let Plugin::Vst3(instance) = probe.plugin else { unreachable!("a VST3 run holds a VST3 instance") };
        let t0 = Instant::now();
        shut_down(*instance);
        println!("probe: setProcessing(false), setActive(false), terminate and release took {:.1} ms", ms(nanos(t0.elapsed())));
        stalled
    };
    drop(factory);
    Ok(stalled)
}

/// The way down: `setProcessing(false)`, `setActive(false)`, the handler unset, the controller
/// disconnected and terminated (if it is its own object), `terminate`, every reference released.
fn shut_down(instance: Instance) {
    let Instance { component, processor, controller, connected, view, host, handler, frame, last_state: _ } = instance;
    drop(view);
    // SAFETY: lifecycle calls on the main thread, after the audio thread has stopped.
    unsafe {
        call(|| processor.set_processing(0));
        call(|| component.set_active(0));
        controller.set_component_handler(shared(ptr::null_mut()));
        if let Some((a, b)) = &connected {
            a.disconnect(shared(b.as_ptr().cast()));
            b.disconnect(shared(a.as_ptr().cast()));
            controller.terminate();
        }
        drop(connected);
        component.terminate();
    }
    drop(controller);
    drop(processor);
    drop(component);
    drop(handler);
    drop(frame);
    drop(host);
}

/// Open the editor as a VST3 host does: `createView("editor")`, `isPlatformTypeSupported("HWND")`,
/// `setFrame`, `getSize`, the host window sized to it, `attached(hwnd, "HWND")`, each timed.
#[cfg(windows)]
fn open_editor(probe: &mut Probe, host: super::win::HWND) -> bool {
    use super::win;
    let Plugin::Vst3(v) = &probe.plugin else { return false };
    let (controller, frame) = (v.controller.clone(), v.frame.iface());
    // SAFETY: the IPlugView calls on the main thread, in their order, with valid arguments.
    unsafe {
        let view = probe.gui_call("createView", || controller.create_view(c"editor".as_ptr()));
        let Some(view) = VstPtr::<dyn IPlugView>::owned(view.cast()) else {
            println!("probe: createView(\"editor\") gave no view");
            return false;
        };
        if probe.gui_call("isPlatformTypeSupported", || view.is_platform_type_supported(c"HWND".as_ptr())) != kResultOk {
            println!("probe: the view does not support HWND");
            return false;
        }
        probe.gui_call("setFrame", || view.set_frame(frame));
        let mut rect = ViewRect::default();
        probe.gui_call("getSize", || view.get_size(&raw mut rect));
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        println!("probe: editor size {w} x {h}");
        win::set_client_size(host, w, h + super::HOST_BAND);
        let attached = probe.gui_call("attached", || view.attached(host.cast(), c"HWND".as_ptr())) == kResultOk;
        probe.editor = win::first_child(host);
        println!("probe: editor attached={attached} hwnd={:?}", probe.editor);
        if let Plugin::Vst3(v) = &mut probe.plugin {
            v.view = Some(view);
        }
        super::editor_opened(probe, host);
        attached
    }
}

/// Open the editor as a VST3 host on Linux does: `createView("editor")`,
/// `isPlatformTypeSupported("X11EmbedWindowID")`, `setFrame` (the frame is also the run loop),
/// `getSize`, the host window sized to it, `attached(window, "X11EmbedWindowID")`, each timed, the
/// threads the open starts named (see `lin::editor_opening`).
#[cfg(target_os = "linux")]
fn open_editor_x11(probe: &mut Probe) -> bool {
    use super::lin;
    const PLATFORM: &std::ffi::CStr = c"X11EmbedWindowID";
    let Plugin::Vst3(v) = &probe.plugin else { return false };
    let (controller, frame) = (v.controller.clone(), v.frame.iface());
    // SAFETY: the IPlugView calls on the main thread, in their order, with valid arguments.
    unsafe {
        let view = probe.gui_call("createView", || controller.create_view(c"editor".as_ptr()));
        let Some(view) = VstPtr::<dyn IPlugView>::owned(view.cast()) else {
            println!("probe: createView(\"editor\") gave no view");
            return false;
        };
        if probe.gui_call("isPlatformTypeSupported", || view.is_platform_type_supported(PLATFORM.as_ptr())) != kResultOk {
            println!("probe: the view does not support X11EmbedWindowID");
            return false;
        }
        probe.gui_call("setFrame", || view.set_frame(frame));
        let mut rect = ViewRect::default();
        probe.gui_call("getSize", || view.get_size(&raw mut rect));
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        println!("probe: editor size {w} x {h}");
        lin::set_host_size(u32::try_from(w).unwrap_or(1), u32::try_from(h).unwrap_or(1));
        let window = lin::host_window();
        lin::editor_opening();
        // The window id is passed as the pointer's value.
        let parent = ptr::without_provenance_mut::<c_void>(usize::try_from(window).unwrap_or(0));
        let attached = probe.gui_call("attached", || view.attached(parent, PLATFORM.as_ptr())) == kResultOk;
        lin::editor_opened();
        println!("probe: editor attached={attached} in X11 window 0x{window:X}");
        if let Plugin::Vst3(v) = &mut probe.plugin {
            v.view = Some(view);
        }
        attached
    }
}

/// `removed()`, the frame unset (on Linux nih-plug unregisters from the run loop then), the view
/// released.
#[cfg(any(windows, target_os = "linux"))]
fn close_editor(probe: &mut Probe) {
    let view = match &mut probe.plugin {
        Plugin::Vst3(v) => v.view.take(),
        Plugin::Clap(_) => None,
    };
    if let Some(view) = view {
        // SAFETY: the IPlugView calls on the main thread, with the view attached.
        unsafe {
            probe.gui_call("removed", || view.removed());
            view.set_frame(ptr::null_mut());
        }
        let t0 = Instant::now();
        drop(view);
        println!("probe: the view's release took {:.1} ms (at t={:.1}s)", ms(nanos(t0.elapsed())), secs(now_ns()));
    }
}
