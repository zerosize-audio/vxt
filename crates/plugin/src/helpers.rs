//! The helper threads a plugin instance starts, and the guarantee that none of them outlives it.
//!
//! A host may unload the plugin's library as soon as the last instance is destroyed. A thread
//! still running then (or one that wakes from a sleep later) runs unmapped code and takes the host
//! down. So every helper thread is started through a [`Helpers`] registry, and
//! [`Helpers::close_and_join`] (called from `Hub::stop`, when the plugin is dropped) wakes the
//! sleeping ones and joins them all. Once closed, the registry starts no more threads: the caller
//! gets its closure back and does the work inline, or not at all.
//!
//! Sleeping helpers wait on the registry's [`Signal`] instead of `thread::sleep`, so a stop wakes
//! them at once rather than after their tick.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A stop flag that sleeping helpers wait on.
#[derive(Default)]
pub(crate) struct Signal {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl Signal {
    /// Sleep for `d`, or until the signal is raised. Returns `true` when the whole time passed and
    /// the caller should carry on, `false` when it was asked to stop.
    pub(crate) fn sleep(&self, d: Duration) -> bool {
        let stopped = lock(&self.stopped);
        let (stopped, _) = self
            .wake
            .wait_timeout_while(stopped, d, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        !*stopped
    }

    /// Ask every sleeper to stop, now.
    fn raise(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
    }
}

#[derive(Default)]
struct Threads {
    closed: bool,
    handles: Vec<JoinHandle<()>>,
}

/// The helper threads of one plugin instance. See the module docs.
#[derive(Default)]
pub(crate) struct Helpers {
    signal: Arc<Signal>,
    threads: Mutex<Threads>,
    /// Helper threads that have not finished their last instruction yet (tests only).
    #[cfg(test)]
    live: Arc<std::sync::atomic::AtomicUsize>,
}

/// A helper thread was not started; its closure comes back to the caller.
pub(crate) struct Refused<F>(pub F);

impl Helpers {
    /// The stop signal, for a helper that sleeps.
    pub(crate) fn signal(&self) -> Arc<Signal> {
        Arc::clone(&self.signal)
    }

    /// Start `f` on a thread called `name`, to be joined by [`Helpers::close_and_join`]. Refused
    /// (with `f` handed back) once the registry is closed; a thread that cannot be created runs
    /// nothing, and `f` is dropped here.
    pub(crate) fn spawn<F>(&self, name: &str, f: F) -> Result<(), Refused<F>>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut threads = lock(&self.threads);
        if threads.closed {
            return Err(Refused(f));
        }
        // Finished helpers (old parks and flushes) are joined here, so the list stays short.
        let (done, running): (Vec<_>, Vec<_>) = threads.handles.drain(..).partition(JoinHandle::is_finished);
        threads.handles = running;
        for handle in done {
            let _ = handle.join();
        }
        #[cfg(test)]
        let f = {
            struct Leave(Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for Leave {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let leave = Leave(Arc::clone(&self.live));
            self.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            move || {
                let _leave = leave;
                f();
            }
        };
        match std::thread::Builder::new().name(name.into()).spawn(f) {
            Ok(handle) => threads.handles.push(handle),
            Err(e) => log::warn!("VXT Emulator: the {name} thread did not start: {e}"),
        }
        Ok(())
    }

    /// Wake the sleeping helpers now, without closing the registry or waiting for anything.
    pub(crate) fn raise(&self) {
        self.signal.raise();
    }

    /// Wake the sleeping helpers, refuse new ones, and join every helper started so far. A helper in
    /// the middle of real work (a refresh, an engine stop) is waited for.
    pub(crate) fn close_and_join(&self) {
        self.signal.raise();
        let handles = {
            let mut threads = lock(&self.threads);
            threads.closed = true;
            std::mem::take(&mut threads.handles)
        };
        let me = std::thread::current().id();
        for handle in handles {
            // A helper never closes its own registry; joining itself would fail, so it is skipped.
            if handle.thread().id() != me {
                let _ = handle.join();
            }
        }
    }

    /// Helper threads that have not finished yet.
    #[cfg(test)]
    pub(crate) fn live(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.live)
    }
}

impl Drop for Helpers {
    /// A registry dropped without a stop (a hub in a test) still leaves no thread behind.
    fn drop(&mut self) {
        self.close_and_join();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use super::*;

    /// A sleeper wakes at once when the registry closes, and a closed registry starts nothing.
    #[test]
    fn close_wakes_sleepers_and_refuses_new_threads() {
        let helpers = Helpers::default();
        let signal = helpers.signal();
        assert!(helpers.spawn("vxt-test-sleeper", move || while signal.sleep(Duration::from_mins(1)) {}).is_ok());
        let live = helpers.live();
        assert_eq!(live.load(Ordering::SeqCst), 1);
        let started = Instant::now();
        helpers.close_and_join();
        assert!(started.elapsed() < Duration::from_millis(500), "the sleeper was not woken");
        assert_eq!(live.load(Ordering::SeqCst), 0, "the sleeper is still running");
        assert!(helpers.spawn("vxt-test-late", || {}).is_err(), "a closed registry started a thread");
    }

    /// A helper doing real work is waited for, not abandoned.
    #[test]
    fn close_waits_for_work_in_progress() {
        let helpers = Helpers::default();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&done);
        assert!(helpers
            .spawn("vxt-test-work", move || {
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, Ordering::SeqCst);
            })
            .is_ok());
        helpers.close_and_join();
        assert!(done.load(Ordering::SeqCst), "close returned before the work finished");
        assert_eq!(helpers.live().load(Ordering::SeqCst), 0);
    }
}
