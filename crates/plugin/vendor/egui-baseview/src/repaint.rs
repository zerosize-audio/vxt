//! Local patch (see README.md): when egui wants its next frame.
//!
//! Every frame asks anew, so a timer of its own for each request would add up to a frame at every
//! refresh of the display, and on macOS a request for the next frame at once is lost when it is made
//! while one is drawn. Here the earliest request of the last frame counts, and the window's timer
//! looks for it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub(crate) struct NextFrame(Arc<Mutex<Option<Instant>>>);

impl NextFrame {
    /// A frame is wanted `delay` after `now`, or earlier.
    pub(crate) fn ask(&self, now: Instant, delay: Duration) {
        // "Never" is too far away to add.
        if let Some(at) = now.checked_add(delay) {
            let mut next = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            *next = Some(next.map_or(at, |next| next.min(at)));
        }
    }

    /// A frame begins, and asks anew for the one after it.
    pub(crate) fn begin(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether the frame is due within `slack` from `now`.
    pub(crate) fn is_due(&self, now: Instant, slack: Duration) -> bool {
        let next = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        next.is_some_and(|at| at <= now + slack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_micros(15_625);

    /// The frames of two seconds in which each asks for the next after `delay`, and others come every
    /// `extra` because the mouse moves.
    fn frames(delay: Duration, extra: Option<u32>) -> u32 {
        let (next, start) = (NextFrame::default(), Instant::now());
        next.ask(start, Duration::ZERO);
        (0..128)
            .filter(|tick| {
                let now = start + TICK * *tick;
                let moved = extra.is_some_and(|n| tick % n == 0);
                let drawn = moved || next.is_due(now, TICK / 2);
                if drawn {
                    next.begin();
                    next.ask(now, delay);
                    next.ask(now, Duration::MAX);
                }
                drawn
            })
            .count() as u32
    }

    #[test]
    fn an_idle_animation_keeps_its_pace() {
        assert_eq!(frames(Duration::from_millis(33), None), 64);
        assert_eq!(frames(Duration::from_millis(16), None), 128);
    }

    #[test]
    fn frames_for_the_mouse_do_not_add_up() {
        // One in three ticks is drawn for the mouse, and one or none between them for the animation.
        assert!(frames(Duration::from_millis(33), Some(3)) <= 86);
    }

    #[test]
    fn the_earliest_request_counts() {
        let (next, now) = (NextFrame::default(), Instant::now());
        assert!(!next.is_due(now, TICK));
        next.ask(now, Duration::from_secs(5));
        next.ask(now, Duration::from_millis(100));
        next.ask(now, Duration::from_secs(1));
        assert!(!next.is_due(now, TICK));
        assert!(next.is_due(now + Duration::from_millis(100), Duration::ZERO));
        next.begin();
        assert!(!next.is_due(now + Duration::from_secs(9), TICK));
    }
}
