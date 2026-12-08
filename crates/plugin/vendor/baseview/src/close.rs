//! Patched in by vxt-plugin (see crates/plugin/README.md): how `WindowHandle::close` closes a Windows
//! window.
//!
//! The Windows backend only posted the window a message to destroy itself, and the window's state,
//! which owns the handler and so everything the handler holds (for a plugin editor, through the GUI
//! context, the plugin instance and its threads), was freed when the host next dispatched messages.
//! A host that destroys the plugin and unloads its library without dispatching messages in between
//! left all of that running in unmapped code, and the process crashed. Destroying the window at once
//! frees it all before the host's call returns. That is safe only on the window's own thread and
//! when none of this window's procedure is on the stack: destroying it there frees the state under
//! the running procedure. The post stays for those cases. Platform-independent so it is tested on
//! every platform; the Win32 calls stay in `win/window.rs`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// What `WindowHandle::close` does with the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Close {
    /// Destroy it now: its state and handler are freed before `close` returns.
    Destroy,
    /// Post it the close message: it is destroyed when its thread next dispatches messages.
    Post,
    /// It is already gone.
    Nothing,
}

/// `open`: the window still exists. `own_thread`: `close` runs on the thread that owns the window.
/// `in_procedure`: a call of this window's procedure is on that thread's stack.
pub(crate) fn how_to_close(open: bool, own_thread: bool, in_procedure: bool) -> Close {
    if !open {
        Close::Nothing
    } else if own_thread && !in_procedure {
        Close::Destroy
    } else {
        Close::Post
    }
}

/// How many calls of one window's procedure are on its thread's stack. Shared by the window's state
/// and its handle; an `Arc` because the handle may be dropped on another thread. Only the window's
/// own thread changes it, and `close` reads it only on that thread.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProcDepth(Arc<AtomicUsize>);

impl ProcDepth {
    /// A call of the window procedure begins; it ends when the returned guard is dropped. The guard
    /// holds its own reference, so it stays valid when the call frees the window's state.
    pub(crate) fn enter(&self) -> InProcedure {
        self.0.fetch_add(1, Ordering::Relaxed);
        InProcedure(self.clone())
    }

    pub(crate) fn is_inside(&self) -> bool {
        self.0.load(Ordering::Relaxed) != 0
    }
}

/// One call of the window procedure; see [`ProcDepth::enter`].
pub(crate) struct InProcedure(ProcDepth);

impl Drop for InProcedure {
    fn drop(&mut self) {
        (self.0).0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_already_gone_is_left_alone() {
        for own_thread in [false, true] {
            for in_procedure in [false, true] {
                assert_eq!(how_to_close(false, own_thread, in_procedure), Close::Nothing);
            }
        }
    }

    /// The host's `gui.destroy` or `IPlugView::removed()` on its UI thread, from its own code.
    #[test]
    fn a_close_on_the_windows_thread_from_outside_destroys_it_now() {
        assert_eq!(how_to_close(true, true, false), Close::Destroy);
    }

    /// The handler closes its own window, or the host closes it from inside a message the window
    /// is handling: destroying it now would free the state under that call.
    #[test]
    fn a_close_from_inside_the_procedure_is_posted() {
        assert_eq!(how_to_close(true, true, true), Close::Post);
    }

    #[test]
    fn a_close_from_another_thread_is_posted() {
        assert_eq!(how_to_close(true, false, false), Close::Post);
        assert_eq!(how_to_close(true, false, true), Close::Post);
    }

    #[test]
    fn nested_calls_count_until_the_outermost_returns() {
        let depth = ProcDepth::default();
        assert!(!depth.is_inside());
        let outer = depth.enter();
        let inner = depth.enter();
        drop(inner);
        assert!(depth.is_inside(), "the outer call is still running");
        drop(outer);
        assert!(!depth.is_inside());
    }

    /// The call that destroys the window frees the state's reference before the call returns; the
    /// guard still has its own, and the handle sees the count go back to 0.
    #[test]
    fn the_guard_outlives_the_state_it_came_from() {
        let state = ProcDepth::default();
        let handle = state.clone();
        let call = state.enter();
        drop(state);
        assert!(handle.is_inside());
        drop(call);
        assert!(!handle.is_inside());
    }

    #[test]
    fn the_handle_can_be_dropped_on_another_thread() {
        let state = ProcDepth::default();
        let handle = state.clone();
        let call = state.enter();
        std::thread::spawn(move || drop(handle)).join().unwrap();
        drop(call);
        assert!(!state.is_inside());
    }
}
