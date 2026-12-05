//! Scheduling class of the engine's threads.
//!
//! On macOS a normal-priority thread can be moved to the efficiency cores or starved by a busy
//! DAW, and then the worker falls behind the 44.1 kHz clock. `pthread_set_qos_class_self_np` puts
//! the calling thread in the user-interactive class, the class that Core Audio's own threads use.
//!
//! On Windows the classes map to thread priorities (highest, above normal, below normal). The two
//! higher ones also opt the thread out of power throttling (`EcoQoS`), so it stays on performance
//! cores at full clock. On Linux only the utility class applies, as nice 10, since raising
//! priority needs privileges.

/// `QOS_CLASS_USER_INTERACTIVE` from `<sys/qos.h>`.
pub const USER_INTERACTIVE: u32 = 0x21;
/// `QOS_CLASS_USER_INITIATED` from `<sys/qos.h>`: below the host's audio threads, above utility.
pub const USER_INITIATED: u32 = 0x19;
/// `QOS_CLASS_UTILITY` from `<sys/qos.h>`. Long-running work the host does not wait on. Unlike
/// `QOS_CLASS_BACKGROUND` it is not I/O-throttled, so a state delta still finishes inside the
/// save's timeout.
pub const UTILITY: u32 = 0x11;

/// Put the calling thread in the highest scheduling class the platform offers: user-interactive
/// `QoS` on macOS, highest thread priority on Windows, no change on Linux. Returns `false` if the
/// platform has no such class or the system refused it. Never blocks and does not allocate.
#[must_use]
pub fn set_user_interactive() -> bool {
    set_class(USER_INTERACTIVE)
}

/// Put the calling thread in the user-initiated `QoS` class (above-normal priority on Windows):
/// high enough to stay on performance cores, low enough that the host's audio threads always win.
/// Returns `false` if the platform has no such class or the system refused it.
#[must_use]
pub fn set_user_initiated() -> bool {
    set_class(USER_INITIATED)
}

/// Put the calling thread in the utility class: `QoS` utility on macOS, below-normal priority on
/// Windows, nice 10 on Linux, so it never competes with the audio threads. Returns `false` if the
/// platform has no such class or the system refused it.
#[must_use]
pub fn set_utility() -> bool {
    set_class(UTILITY)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "documented OS scheduling calls")]
fn set_class(class: u32) -> bool {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: the call takes a plain QoS class constant and a priority offset (0). It only changes
    // the scheduling class of the calling thread and reads no memory of ours.
    unsafe { pthread_set_qos_class_self_np(class, 0) == 0 }
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "documented OS scheduling calls")]
fn set_class(class: u32) -> bool {
    /// `THREAD_PRIORITY_BELOW_NORMAL`.
    const BELOW_NORMAL: i32 = -1;
    /// `THREAD_PRIORITY_ABOVE_NORMAL`.
    const ABOVE_NORMAL: i32 = 1;
    /// `THREAD_PRIORITY_HIGHEST`.
    const HIGHEST: i32 = 2;
    /// The `ThreadPowerThrottling` value of `THREAD_INFORMATION_CLASS`.
    const THREAD_POWER_THROTTLING: i32 = 3;
    /// `THREAD_POWER_THROTTLING_CURRENT_VERSION`.
    const POWER_THROTTLING_VERSION: u32 = 1;
    /// `THREAD_POWER_THROTTLING_EXECUTION_SPEED`.
    const EXECUTION_SPEED: u32 = 1;

    #[repr(C)]
    struct ThreadPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
        fn SetThreadInformation(
            thread: *mut core::ffi::c_void,
            class: i32,
            info: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    let priority = match class {
        USER_INTERACTIVE => HIGHEST,
        USER_INITIATED => ABOVE_NORMAL,
        UTILITY => BELOW_NORMAL,
        _ => return false,
    };
    if class != UTILITY {
        // Opt this thread out of EcoQoS so Windows keeps it on performance cores at full clock.
        // The result is ignored: a refusal only leaves the thread throttle-eligible.
        let state = ThreadPowerThrottlingState {
            version: POWER_THROTTLING_VERSION,
            control_mask: EXECUTION_SPEED,
            state_mask: 0,
        };
        // SAFETY: GetCurrentThread returns the pseudo-handle of the calling thread, which is always
        // valid for it. The info pointer refers to the live local `state`, and `size` is exactly
        // its size. The call reads that struct and changes only this thread's power throttling.
        let _ = unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                THREAD_POWER_THROTTLING,
                core::ptr::from_ref(&state).cast::<core::ffi::c_void>(),
                core::mem::size_of::<ThreadPowerThrottlingState>() as u32,
            )
        };
    }
    // SAFETY: GetCurrentThread returns the calling thread's pseudo-handle, and the priority is one
    // of the documented THREAD_PRIORITY_* values. The call only changes this thread's priority.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) != 0 }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "documented OS scheduling calls")]
fn set_class(class: u32) -> bool {
    /// `PRIO_PROCESS` from `<sys/resource.h>`. With `who = 0` it names the calling thread on Linux.
    const PRIO_PROCESS: i32 = 0;
    /// Nice value of the utility class: below normal, still above the host's audio threads.
    const UTILITY_NICE: i32 = 10;

    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }

    // Raising priority (a negative nice value) needs privileges, so only the lower class applies.
    if class == UTILITY {
        // SAFETY: the call takes plain integer arguments and reads no memory of ours. `who = 0`
        // targets the calling thread, and it only changes that thread's nice value.
        unsafe { setpriority(PRIO_PROCESS, 0, UTILITY_NICE) == 0 }
    } else {
        false
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn set_class(_class: u32) -> bool {
    false
}
