//! Patched for the Zerosize kit: what asks for frames, before macOS 14 too.

use crate::platform::macos::view::BaseviewView;
use crate::wrappers::appkit::View;
use block2::RcBlock;
use objc2::__framework_prelude::Retained;
use objc2::rc::Weak;
use objc2::runtime::NSObjectProtocol;
use objc2::sel;
use objc2_foundation::{NSDate, NSRunLoop, NSRunLoopCommonModes, NSTimer};
use objc2_quartz_core::CADisplayLink;

/// The time between two frames where there is no display link, in seconds.
const INTERVAL: f64 = 1.0 / 60.0;

/// Fires once per frame on the main thread while it is not paused. It starts paused.
pub enum FrameTimer {
    /// In step with the display that the view is on. Views have had it since macOS 14.
    DisplayLink(Retained<CADisplayLink>),
    /// For older systems. There, asking a view for a display link raises an Objective-C exception, which
    /// ends the host when it reaches the plugin's entry point.
    Timer(Retained<NSTimer>),
}

impl FrameTimer {
    pub fn new(view: &View<BaseviewView>) -> Self {
        let timer = if view.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
            Self::DisplayLink(view.setup_display_link())
        } else {
            Self::Timer(create_timer(Weak::new(view)))
        };
        timer.set_paused(true);
        timer
    }

    pub fn set_paused(&self, paused: bool) {
        match self {
            Self::DisplayLink(link) => link.setPaused(paused),
            // A timer has no pause, but it can wait for ever.
            Self::Timer(timer) if paused => timer.setFireDate(&NSDate::distantFuture()),
            Self::Timer(timer) => {
                timer.setFireDate(&NSDate::dateWithTimeIntervalSinceNow(INTERVAL));
            }
        }
    }

    /// Stop for good, and let go of the view.
    pub fn invalidate(&self) {
        match self {
            Self::DisplayLink(link) => link.invalidate(),
            Self::Timer(timer) => timer.invalidate(),
        }
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        // The run loop keeps a timer that is still valid.
        self.invalidate();
    }
}

fn create_timer(view: Weak<View<BaseviewView>>) -> Retained<NSTimer> {
    let block = RcBlock::new(move |_| {
        let Some(view) = view.load() else { return };
        let Some(view) = view.inner_ref() else { return };

        BaseviewView::trigger_frame(view);
    });

    // SAFETY: the block does not need to be sendable: the timer fires on the run loop of this thread, which
    // is the main one. The mode is a constant of the system.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(INTERVAL, true, &block);
        // Also while the user drags something or has a menu open, as the display link.
        NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        timer
    }
}
