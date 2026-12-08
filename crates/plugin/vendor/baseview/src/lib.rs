#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod win;
#[cfg(target_os = "linux")]
mod x11;

// Patched in by vxt-plugin (see crates/plugin/README.md): queues events that re-enter a busy handler.
// The X11 backend owns its handler outright and is never re-entered, so it does not need it.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
mod deferred;

// Patched in by vxt-plugin (issue #4): the buttons behind the Windows mouse capture.
#[cfg(any(target_os = "windows", test))]
mod capture;

// Patched in by vxt-plugin: whether the Windows `WindowHandle::close` destroys the window at once.
#[cfg(any(target_os = "windows", test))]
mod close;

// Patched in by vxt-plugin: the X11 `WindowHandle::close` waits for the window's thread.
#[cfg(any(target_os = "linux", test))]
mod window_thread;

mod clipboard;
mod event;
mod keyboard;
mod mouse_cursor;
mod window;
mod window_info;
mod window_open_options;

#[cfg(feature = "opengl")]
pub mod gl;

pub use clipboard::*;
pub use event::*;
pub use mouse_cursor::MouseCursor;
pub use window::*;
pub use window_info::*;
pub use window_open_options::*;
