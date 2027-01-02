# baseview for the Zerosize plugins

This is [baseview](https://github.com/RustAudio/baseview) 0.4.2 from crates.io, with four changes. Search for
"Patched for the Zerosize kit" to find them. The licences are baseview's own.

- `src/platform/x11/window_thread.rs`: closing a window on Linux always waits for its thread. Upstream first
  asks the thread to show the window. When the thread has just stopped, that fails, and upstream then returns
  without waiting, so the editor's code runs on after the host was told that it's closed.
- `src/platform/macos/window.rs`: a window on macOS that was opened without a parent and then gets one (as CLAP
  hosts and the Audio Unit do) lets its first, own window go. Upstream kept it, closed but in the app's list of
  windows. A file dialog that found no main window opened on it, and so brought up an empty window.
- `src/platform/macos/frame_timer.rs`, used in `view.rs`: before macOS 14 a timer asks for the frames. Upstream
  calls `-[NSView displayLinkWithTarget:selector:]` on every system. Older ones don't have it and raise an
  Objective-C exception, which ends the host as soon as the editor opens.
- `src/platform/win/hook.rs`, used in `window.rs`: on Windows a key that the editor ignores goes to the host, as
  `EventStatus::Ignored` promises. Upstream kept every key of a window with the focus, so the DAW's shortcuts
  stopped. The hook asks the editor first, and the message is not counted again when the host dispatches it.

`Cargo.toml` leaves out upstream's examples and tests.

A plugin with baseview 0.4 uses it with:

```toml
[patch.crates-io]
baseview = { git = "https://github.com/zerosize-audio/ui.git", branch = "main" }
```

Remove it once a release of baseview has all four.
