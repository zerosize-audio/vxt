//! Local patch (see README.md): what the window asks of the app while the app is busy.
//!
//! A host that is told of a parameter change inside a frame may dispatch the window's messages before
//! it returns, and so does a modal loop opened there. The app is borrowed at that time, so a second
//! borrow would panic, and a panic in a native callback ends the host.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

/// Calls that wait, in order, until the app is free.
pub(crate) struct Reentry<T> {
    busy: Cell<bool>,
    waiting: RefCell<VecDeque<T>>,
}

/// Frees the app when dropped, also by a panic.
struct Busy<'a>(&'a Cell<bool>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl<T> Reentry<T> {
    pub(crate) fn new() -> Self {
        Self {
            busy: Cell::new(false),
            waiting: RefCell::new(VecDeque::new()),
        }
    }

    /// Runs `f` if the app is free, then `deliver` for each call that came in the meantime.
    /// Returns `None`, without running `f`, if the app is busy.
    pub(crate) fn run<R>(&self, f: impl FnOnce() -> R, deliver: impl Fn(T)) -> Option<R> {
        if self.busy.get() {
            return None;
        }
        let result = self.hold(f);
        loop {
            // Not in the condition: the queue must be free while a call is delivered.
            let Some(call) = self.waiting.borrow_mut().pop_front() else {
                break Some(result);
            };
            self.hold(|| deliver(call));
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.busy.get()
    }

    /// Keeps `call` for when the app is free.
    pub(crate) fn wait(&self, call: T) {
        self.waiting.borrow_mut().push_back(call);
    }

    fn hold<R>(&self, f: impl FnOnce() -> R) -> R {
        self.busy.set(true);
        let _busy = Busy(&self.busy);
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window whose app records the events it gets. Event 100 dispatches 101 while it runs.
    struct Window {
        reentry: Reentry<u32>,
        seen: RefCell<Vec<u32>>,
    }

    impl Window {
        fn new() -> Self {
            Self {
                reentry: Reentry::new(),
                seen: RefCell::default(),
            }
        }

        fn handle(&self, event: u32) -> u32 {
            // Held as the app is, so that a second borrow would panic.
            let mut seen = self.seen.borrow_mut();
            seen.push(event);
            if event == 100 {
                assert_eq!(self.event(101), None);
            }
            event * 2
        }

        fn event(&self, event: u32) -> Option<u32> {
            if self.reentry.is_busy() {
                self.reentry.wait(event);
                return None;
            }
            self.reentry.run(
                || self.handle(event),
                |event| {
                    self.handle(event);
                },
            )
        }

        /// A frame during which the host dispatches `during`.
        fn frame(&self, during: &[u32]) -> Option<()> {
            self.reentry.run(
                || {
                    let _app = self.seen.borrow_mut();
                    for &event in during {
                        assert_eq!(self.event(event), None);
                    }
                    assert_eq!(self.frame(&[]), None, "a frame in a frame is skipped");
                },
                |event| {
                    self.handle(event);
                },
            )
        }
    }

    #[test]
    fn an_event_comes_at_once_when_the_app_is_free() {
        let window = Window::new();
        assert_eq!(window.event(7), Some(14));
        assert_eq!(*window.seen.borrow(), [7]);
    }

    #[test]
    fn events_in_a_frame_come_after_it_in_order() {
        let window = Window::new();
        assert_eq!(window.frame(&[1, 2, 100, 3]), Some(()));
        assert_eq!(*window.seen.borrow(), [1, 2, 100, 3, 101]);
        assert_eq!(window.event(4), Some(8));
    }

    #[test]
    fn an_event_in_an_event_comes_after_it() {
        let window = Window::new();
        assert_eq!(window.event(100), Some(200));
        assert_eq!(*window.seen.borrow(), [100, 101]);
    }

    #[test]
    fn a_panic_frees_the_app() {
        let window = Window::new();
        let frame = std::panic::AssertUnwindSafe(|| window.reentry.run(|| panic!("app"), |_| ()));
        assert!(std::panic::catch_unwind(frame).is_err());
        assert_eq!(window.event(1), Some(2));
    }
}
