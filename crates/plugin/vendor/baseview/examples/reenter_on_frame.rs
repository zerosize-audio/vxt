//! Added by vxt-plugin (see crates/plugin/README.md, issue #2). macOS only.
//!
//! Opens a window and, from inside `on_frame`, makes it lose key status: another window is made key,
//! then `NSWindowDidResignKeyNotification` is posted for this window (that also covers a session
//! where the app cannot become active). Both run `handle_notification` while the handler is borrowed
//! by the frame. Before the fix that panicked in an `extern "C"` callback and aborted the process;
//! now the focus events are queued and delivered after the frame. Exits 0 when they arrived.
//!
//! Run from a logged-in session: `cargo run --release --example reenter_on_frame`. A debug build stops
//! earlier, in upstream code: `become_first_responder` sends `isKeyWindow` to a nil window, and
//! Rust's debug null-pointer check panics inside `msg_send!`.

// objc 0.2's `msg_send!` expands to a `cfg(feature = "cargo-clippy")` check.
#![allow(unexpected_cfgs)]

#[cfg(target_os = "macos")]
mod mac {
    use baseview::{
        Event, EventStatus, Size, Window, WindowEvent, WindowHandler, WindowOpenOptions,
        WindowScalePolicy,
    };
    use cocoa::appkit::{NSApp, NSBackingStoreBuffered, NSWindow, NSWindowStyleMask};
    use cocoa::base::{id, nil, BOOL, NO, YES};
    use cocoa::foundation::{NSPoint, NSRect, NSSize};
    use objc::{class, msg_send, sel, sel_impl};
    use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSWindowDidResignKeyNotification: id;
    }

    /// The frame that re-enters the view, after the window has had time to become key.
    const REENTER_FRAME: u32 = 40;
    /// The frame that checks the result and exits.
    const REPORT_FRAME: u32 = REENTER_FRAME + 20;

    #[derive(Default)]
    struct Handler {
        frame: u32,
        /// Focus events delivered after `REENTER_FRAME` started.
        focus_events_after: Vec<&'static str>,
    }

    impl WindowHandler for Handler {
        fn on_frame(&mut self, window: &mut Window) {
            self.frame += 1;
            let RawWindowHandle::AppKit(handle) = window.raw_window_handle() else {
                return;
            };
            let ns_window = handle.ns_window as id;
            unsafe {
                if self.frame == 1 {
                    let () = msg_send![NSApp(), activateIgnoringOtherApps: YES];
                } else if self.frame == REENTER_FRAME {
                    let was_key: BOOL = msg_send![ns_window, isKeyWindow];

                    // The real path: another window takes key status inside the frame.
                    let rect = NSRect::new(NSPoint::new(40.0, 40.0), NSSize::new(200.0, 100.0));
                    let other = NSWindow::alloc(nil).initWithContentRect_styleMask_backing_defer_(
                        rect,
                        NSWindowStyleMask::NSTitledWindowMask,
                        NSBackingStoreBuffered,
                        NO,
                    );
                    other.makeKeyAndOrderFront_(nil);
                    let still_key: BOOL = msg_send![ns_window, isKeyWindow];
                    println!(
                        "inside on_frame: window was key: {}, still key after another window was made key: {}",
                        was_key == YES,
                        still_key == YES
                    );

                    // The same notification, posted directly, in case the app could not become
                    // active (then no window is key and nothing resigns).
                    let center: id = msg_send![class!(NSNotificationCenter), defaultCenter];
                    let () = msg_send![center, postNotificationName: NSWindowDidResignKeyNotification object: ns_window];
                    println!("inside on_frame: posted NSWindowDidResignKeyNotification, no abort");
                } else if self.frame == REPORT_FRAME {
                    println!("focus events delivered after the frame: {:?}", self.focus_events_after);
                    let code = if self.focus_events_after.is_empty() { 1 } else { 0 };
                    println!("{}", if code == 0 { "OK" } else { "FAIL: no focus event" });
                    std::process::exit(code);
                }
            }
        }

        fn on_event(&mut self, _window: &mut Window, event: Event) -> EventStatus {
            if self.frame >= REENTER_FRAME {
                match event {
                    Event::Window(WindowEvent::Focused) => self.focus_events_after.push("Focused"),
                    Event::Window(WindowEvent::Unfocused) => {
                        self.focus_events_after.push("Unfocused")
                    }
                    _ => {}
                }
            }
            EventStatus::Captured
        }
    }

    pub fn main() {
        let options = WindowOpenOptions {
            title: "reenter_on_frame".into(),
            size: Size::new(320.0, 200.0),
            scale: WindowScalePolicy::SystemScaleFactor,
            #[cfg(feature = "opengl")]
            gl_config: None,
        };
        Window::open_blocking(options, |_| Handler::default());
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    mac::main();
    #[cfg(not(target_os = "macos"))]
    println!("reenter_on_frame runs on macOS only");
}
