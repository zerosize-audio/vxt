//! Patched in by vxt-plugin (see crates/plugin/README.md): how the X11 `WindowHandle::close` ends the
//! thread a parented window runs on.
//!
//! The X11 backend runs each parented window on a thread of its own, and `close` only set a flag
//! that the thread read at its next wake-up; nothing waited for the thread. The thread owns the
//! window's handler, and so everything the handler holds (for a plugin editor, through the GUI
//! context, the plugin instance and its threads), and it runs the library's own code: all of that
//! outlived the host's `gui.destroy` or `IPlugView::removed()`. The plugin's `Drop` could then run
//! at any later time on that thread, after the host had destroyed the plugin and maybe unloaded the
//! library. `close` now waits until the thread has returned, with the handler and the window freed.
//! It never waits on the window's own thread (the handler can close its own window), where it only
//! sets the flag as before. And it waits at most [`CLOSE_TIMEOUT`]: a window thread blocked on
//! something the closing thread holds (a host callback that waits for the host's main thread, say)
//! would otherwise hang the host for good; past the timeout the thread is left to finish on its
//! own, as it always was. Platform-independent so it is tested on every platform; the X11 calls stay
//! in `x11/`.

use std::convert::Infallible;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How long `close` waits for the window thread. A window thread that answers its wake-up finishes
/// within a frame or two; this is only reached when it is stuck, and then it bounds the host's wait.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What `WindowHandle::close` does with the window's thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Close {
    /// Ask it to close and wait until it has returned: the window, its handler and everything the
    /// handler holds are freed before `close` returns.
    Join,
    /// Only ask: the thread closes the window when the handler call that `close` came from returns.
    Flag,
    /// `close` already ran for this window.
    Nothing,
}

/// `open`: `close` has not run yet for this window. `on_window_thread`: `close` runs on the
/// window's own thread, inside one of its handler's calls, where waiting for the thread to return
/// would wait for itself.
pub(crate) fn how_to_close(open: bool, on_window_thread: bool) -> Close {
    if !open {
        Close::Nothing
    } else if on_window_thread {
        Close::Flag
    } else {
        Close::Join
    }
}

/// How [`WindowThread::join_within`] left the thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// It returned, and everything it owned was dropped, before `join_within` returned.
    Joined,
    /// It did not return in time and was left running, detached.
    Detached,
}

/// A window's thread, which `close` can wait for with a timeout (`JoinHandle::join` cannot).
pub(crate) struct WindowThread {
    thread: JoinHandle<()>,
    /// Nothing is ever sent: the thread drops the sender when its body has returned, which
    /// disconnects this receiver and ends a wait in `recv_timeout`.
    finished: Receiver<Infallible>,
}

impl WindowThread {
    pub(crate) fn spawn<F>(body: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        let (running, finished) = mpsc::channel::<Infallible>();
        let thread = thread::spawn(move || {
            // Dropped after `body` has returned and dropped all it owned, and also when it panics.
            let _running = running;
            body();
        });
        Self { thread, finished }
    }

    /// Whether this is the thread calling it.
    pub(crate) fn is_current(&self) -> bool {
        self.thread.thread().id() == thread::current().id()
    }

    /// Waits up to `timeout` for the thread's body to return, then joins the thread; past the
    /// timeout the thread is detached. A body that panicked has returned too. Never call it on the
    /// thread itself (see [`how_to_close`]): it would wait the whole timeout for itself.
    pub(crate) fn join_within(self, timeout: Duration) -> Ended {
        match self.finished.recv_timeout(timeout) {
            Ok(never) => match never {},
            Err(RecvTimeoutError::Disconnected) => {
                // Only the thread's exit is left (its thread-local destructors), so this is short.
                let _ = self.thread.join();
                Ended::Joined
            }
            // Dropping the `JoinHandle` detaches the thread.
            Err(RecvTimeoutError::Timeout) => Ended::Detached,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn a_closed_window_is_left_alone() {
        assert_eq!(how_to_close(false, false), Close::Nothing);
        assert_eq!(how_to_close(false, true), Close::Nothing);
    }

    /// The host's `gui.destroy` or `IPlugView::removed()`, from its own thread.
    #[test]
    fn a_close_from_another_thread_waits_for_the_window_thread() {
        assert_eq!(how_to_close(true, false), Close::Join);
    }

    /// The handler closes its own window, or drops the last reference to what owns the handle.
    #[test]
    fn a_close_on_the_window_thread_only_sets_the_flag() {
        assert_eq!(how_to_close(true, true), Close::Flag);
    }

    #[test]
    fn a_finished_thread_is_joined_with_all_it_owned_dropped() {
        let owned = Arc::new(());
        let held = Arc::clone(&owned);
        let (go, wait) = mpsc::channel::<()>();
        let thread = WindowThread::spawn(move || {
            let _held = held;
            let _ = wait.recv();
        });
        go.send(()).unwrap();
        assert_eq!(thread.join_within(Duration::from_secs(10)), Ended::Joined);
        assert_eq!(Arc::strong_count(&owned), 1, "the thread's state is freed before the return");
    }

    #[test]
    fn a_thread_already_finished_is_joined_at_once() {
        let thread = WindowThread::spawn(|| {});
        let start = Instant::now();
        assert_eq!(thread.join_within(CLOSE_TIMEOUT), Ended::Joined);
        assert!(start.elapsed() < CLOSE_TIMEOUT);
    }

    /// A stuck window thread costs the host the timeout, not a hang; it still finishes later.
    #[test]
    fn a_thread_that_does_not_finish_in_time_is_left_running() {
        let owned = Arc::new(());
        let held = Arc::clone(&owned);
        let (go, wait) = mpsc::channel::<()>();
        let (done, finished) = mpsc::channel::<()>();
        let thread = WindowThread::spawn(move || {
            let _ = wait.recv();
            drop(held);
            let _ = done.send(());
        });
        let timeout = Duration::from_millis(50);
        let start = Instant::now();
        assert_eq!(thread.join_within(timeout), Ended::Detached);
        assert!(start.elapsed() >= timeout);
        assert_eq!(Arc::strong_count(&owned), 2, "the detached thread still holds its state");
        go.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(10)).expect("the detached thread finishes");
        assert_eq!(Arc::strong_count(&owned), 1);
    }

    /// The window thread unwraps the event loop's result: a panic there ends the wait too.
    #[test]
    fn a_thread_that_panicked_counts_as_finished() {
        let thread = WindowThread::spawn(|| panic!("window thread failed (expected by this test)"));
        assert_eq!(thread.join_within(Duration::from_secs(10)), Ended::Joined);
    }

    #[test]
    fn the_window_thread_knows_itself() {
        let (handle_tx, handle_rx) = mpsc::channel::<WindowThread>();
        let (answer_tx, answer_rx) = mpsc::channel::<bool>();
        let thread = WindowThread::spawn(move || {
            let me = handle_rx.recv().unwrap();
            answer_tx.send(me.is_current()).unwrap();
        });
        assert!(!thread.is_current());
        handle_tx.send(thread).unwrap();
        assert!(answer_rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }
}
