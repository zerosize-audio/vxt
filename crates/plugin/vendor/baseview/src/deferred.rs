//! Patched in by vxt-plugin (see crates/plugin/README.md, issue #2): borrow the window handler, or
//! queue the event when the handler is already borrowed.
//!
//! The window handler sits in a `RefCell`. Native callbacks can re-enter the window while the handler
//! is borrowed, for example when a sheet opened inside `on_frame` makes the window resign key status
//! (macOS), or when a modal loop inside `on_frame` dispatches messages to the window (Windows). A plain
//! `borrow_mut` then panics, and a panic inside an `extern "C"` callback aborts the host. These helpers
//! queue such an event instead, and deliver it, in order, before the current borrow ends.

use std::cell::RefCell;
use std::collections::VecDeque;

/// Deliver `event` to the handler now if it is free, otherwise queue it.
///
/// Returns `Some` with `deliver`'s result if the event was delivered now, `None` if it was queued.
/// Events queued earlier are delivered first, and events queued while this borrow is held are
/// delivered before it ends.
pub(crate) fn dispatch<H: ?Sized, E, R>(
    handler: &RefCell<H>, queue: &RefCell<VecDeque<E>>, event: E,
    mut deliver: impl FnMut(&mut H, E) -> R,
) -> Option<R> {
    let mut handler = match handler.try_borrow_mut() {
        Ok(handler) => handler,
        Err(_) => {
            queue.borrow_mut().push_back(event);
            return None;
        }
    };
    drain(&mut *handler, queue, &mut deliver);
    let result = deliver(&mut *handler, event);
    drain(&mut *handler, queue, &mut deliver);
    Some(result)
}

/// Run `f` (the frame callback) with the handler if it is free, then deliver the queued events.
///
/// Returns `None`, without running `f`, if the handler is already borrowed: that frame is skipped.
pub(crate) fn with_handler<H: ?Sized, E, R, D>(
    handler: &RefCell<H>, queue: &RefCell<VecDeque<E>>, f: impl FnOnce(&mut H) -> R, mut deliver: D,
) -> Option<R>
where
    D: FnMut(&mut H, E),
{
    let mut handler = handler.try_borrow_mut().ok()?;
    drain(&mut *handler, queue, &mut deliver);
    let result = f(&mut *handler);
    drain(&mut *handler, queue, &mut deliver);
    Some(result)
}

/// Deliver the queued events in order, including any queued while delivering. The queue is not
/// borrowed while an event is delivered.
fn drain<H: ?Sized, E, R>(
    handler: &mut H, queue: &RefCell<VecDeque<E>>, deliver: &mut impl FnMut(&mut H, E) -> R,
) {
    loop {
        let next = queue.borrow_mut().pop_front();
        match next {
            Some(event) => {
                deliver(handler, event);
            }
            None => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handler that records the events it gets, and on its first `on_frame` (or on event 0)
    /// re-enters the window with `reenter`, as a native callback would.
    #[derive(Default)]
    struct Recorder {
        seen: Vec<u32>,
    }

    struct Window {
        handler: RefCell<Recorder>,
        queue: RefCell<VecDeque<u32>>,
    }

    impl Window {
        fn new() -> Self {
            Window { handler: RefCell::default(), queue: RefCell::default() }
        }

        /// What a native event callback does.
        fn event(&self, event: u32) -> Option<u32> {
            dispatch(&self.handler, &self.queue, event, |handler, event| {
                handler.seen.push(event);
                // Event 100 re-enters with 101 while the handler is busy with it.
                if event == 100 {
                    assert_eq!(self.event(101), None);
                }
                event * 2
            })
        }

        /// What the frame timer does; the frame re-enters with `during`.
        fn frame(&self, during: &[u32]) -> Option<()> {
            with_handler(
                &self.handler,
                &self.queue,
                |_| {
                    for &event in during {
                        // Delivered later, so the status says "not handled".
                        assert_eq!(self.event(event), None);
                    }
                },
                |handler, event| handler.seen.push(event),
            )
        }
    }

    #[test]
    fn event_while_free_is_delivered_now() {
        let window = Window::new();
        assert_eq!(window.event(7), Some(14));
        assert_eq!(window.handler.borrow().seen, [7]);
    }

    #[test]
    fn events_during_frame_are_queued_and_delivered_in_order() {
        let window = Window::new();
        assert_eq!(window.frame(&[1, 2, 3]), Some(()));
        assert_eq!(window.handler.borrow().seen, [1, 2, 3]);
        assert!(window.queue.borrow().is_empty());
    }

    #[test]
    fn event_during_event_is_delivered_after_it() {
        let window = Window::new();
        assert_eq!(window.event(100), Some(200));
        assert_eq!(window.handler.borrow().seen, [100, 101]);
    }

    #[test]
    fn frame_while_busy_is_skipped() {
        let window = Window::new();
        let borrow = window.handler.borrow_mut();
        assert_eq!(window.frame(&[1]), None);
        drop(borrow);
        assert!(window.queue.borrow().is_empty());
    }

    #[test]
    fn queued_events_go_before_a_later_event() {
        let window = Window::new();
        {
            let _busy = window.handler.borrow_mut();
            assert_eq!(window.event(1), None);
            assert_eq!(window.event(2), None);
        }
        // The borrow ended outside `dispatch` (as a foreign borrow would), so 1 and 2 still wait.
        assert_eq!(window.event(3), Some(6));
        assert_eq!(window.handler.borrow().seen, [1, 2, 3]);
    }
}
