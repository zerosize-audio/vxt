# VXT Emulator (plugin)

An instrument plugin (CLAP and VST3, an Audio Unit on macOS, plus a standalone for testing) that runs **your own** V-Synth XT
OS package in the emulator engine (`crates/engine`, crate `vxt-engine`) and plays its sound through
the host. No Roland firmware, data or artwork is included in this repository or in the bundles.

This folder is its own Cargo workspace (see "Why a separate workspace" below).

## Requirements

- macOS, Windows or Linux (CI builds all three; day-to-day testing happens on macOS on Apple silicon)
- Rust 1.97 or newer
- Your V-Synth XT OS package, the ZIP file (for example `VSYNTHXTv202.zip`), which you have legally obtained

## Build

From this folder (`crates/plugin`):

```sh
cargo build --release                  # library, standalone binary
cargo test                             # unit tests (no package needed)
cargo xtask bundle vxt-plugin --release
cargo xtask bundle-universal vxt-plugin --release   # macOS: arm64 + x86_64 in one bundle
```

The bundles are written to `target/bundled/`:

- `target/bundled/VXT Emulator.vst3`
- `target/bundled/VXT Emulator.clap`
- `target/bundled/VXT Emulator.component` (macOS only: the Audio Unit)

## Install

Copy the bundles to the plugin folders (not done by the build):

```sh
cp -R "target/bundled/VXT Emulator.vst3" ~/Library/Audio/Plug-Ins/VST3/
cp -R "target/bundled/VXT Emulator.clap" ~/Library/Audio/Plug-Ins/CLAP/
cp -R "target/bundled/VXT Emulator.component" ~/Library/Audio/Plug-Ins/Components/   # macOS
```

Rescan plugins in your DAW afterwards.

## Tell the plugin where your package is

The package path is looked up in this order:

1. The plugin's persisted state (`package-path`). The editor's "Choose package..." button sets it and
   restarts the engine on the new package. It also writes the path to `config.txt` (see 3), so new
   plugin instances find the package without asking again. A project that already saved a path keeps it.
2. The environment variable `VXT_PACKAGE`, for example `export VXT_PACKAGE=/path/to/VSYNTHXTv202.zip`.
   Note that a DAW started from the Dock does not inherit shell variables; use the config file for that.
3. The config file `config.txt` in the application support folder, containing one line:

   ```text
   package = /path/to/VSYNTHXTv202.zip
   ```

   The folder is `~/Library/Application Support/VXT Emulator/` on macOS, `%APPDATA%\VXT Emulator\` on
   Windows and `$XDG_DATA_HOME/VXT Emulator/` (default `~/.local/share/VXT Emulator/`) on Linux. Other
   lines and comments in the file are kept. A path containing `#` or leading/trailing spaces can't be
   stored there, so it stays in the instance only.

Boot snapshots are cached in `~/Library/Application Support/VXT Emulator/cache/<plugin version>/`, so a
new version starts with a fresh cache and deletes the caches of other versions (never its own). The file name is the SHA-256 of the ZIP and the snapshot format
version, so a different package gets its own snapshot.
Nothing from the package is written anywhere else.

## Standalone (no DAW)

```sh
VXT_PACKAGE=/path/to/VSYNTHXTv202.zip target/release/vxt-standalone
target/release/vxt-standalone --help    # audio and MIDI backend options
```

The standalone needs an audio device. The `--backend dummy` option runs without one, which is
useful to check start-up and logging only.

## Behaviour

- The engine starts when the host initialises the plugin. The first start boots the package to the
  play screen (about 46 to 51 s on the development machine) and writes the snapshot; later starts
  load it (about 0.3 s).
- The plugin is silent until the engine has queued about one second of audio.
- Latency reported to the host: the SETUP → BUFFER fill (4096, 2048 or 1024 frames at 44.1 kHz, so
  about 93, 46 or 23 ms) plus the resampler's delay. The fill never goes below the largest block the
  host has sent plus 320 frames. A change is reported from `process` with `set_latency_samples`. VST3
  and CLAP hosts pick it up; the Audio Unit doesn't, because nih-plug asks for a restart while
  processing and clap-wrapper's AUv2 wrapper ignores restart requests, so an AU host keeps the old
  value until the plugin is reloaded.
- MIDI is stamped one fill past the playback position, so a message keeps its offset within the host
  buffer and sounds exactly the reported latency later.
- The first note played in each process takes about 2 s to sound, while the emulated CPU JIT-compiles
  the code path that the note uses. This happens once per process. The JIT cache is not saved.
- XMOD (`src/xmod.rs`): the synth takes its place in the studio when the host first initialises it. The engine's
  worker exchanges signals with the other synths once per chunk (`vxt_engine::patchbay`), and the audio thread only
  tells it where the song is. `src/xmod/ports.rs` lists every parameter of the synth: a new field in `synth_state`
  doesn't compile until it is listed there. `src/xmod/ids.txt` holds the names that projects store.
- MIDI in: note on/off, poly and channel pressure, CC, pitch bend and program change, on channel 1 to 16.
- MIDI is never dropped on the plugin side. `process()` queues every message in `midi::Relay`, a
  pre-sized FIFO on the audio thread, and hands it to the engine port in order. When the engine refuses
  a message (its queue is full, or no engine is running yet) the message waits for the next block.
  The relay tracks which notes are held per channel. When the engine is replaced, or the relay
  overflows (16384 messages, which only happens if the engine is stuck), it sends a note-off for every
  held note, so a note cannot latch. The audio thread never waits for the lifecycle or the GUI thread:
  a new engine port is handed over through `Hub::exchange_audio` (a `try_lock`), and the port the
  audio thread gives up is dropped on the lifecycle thread. The engine's MIDI queue holds 8192 messages.
- The binary exports two plugins: `VXT Emulator`, an instrument with a stereo sidechain input, and `VXT Emulator FX`, an effect with a stereo main input that takes MIDI and starts on the VC-2 card.
- Audio out: stereo. The host sample rate is converted from 44.1 kHz with `rubato` (256-tap windowed sinc, about 4.4 ms of delay at any rate).

## Vendored baseview and egui-baseview (macOS OpenGL fix, re-entrant events)

The editor's window comes from `baseview` and its egui backend `egui-baseview`. On macOS their OpenGL
code made its own context current and then cleared the current context (`clearCurrentContext`) after
each frame, and dropped the window's GL objects in whatever context was current at the time. VCV Rack
draws its interface with OpenGL on the same thread, so after the editor was closed VCV's text and menus
disappeared.

This folder patches both crates with `[patch]` entries that point at copies in `vendor/`:

- `vendor/baseview` is `RustAudio/baseview` at `9a0b42c09d712777b2edb4c5e0cb6baf21e988f0`, the revision
  `Cargo.lock` uses for `egui-baseview` and `nih_plug_egui`. `Cargo.lock` also lists the revision
  `579130ecb4f9f315ae52190af42f0ea46aeaa4a2` for nih-plug's standalone wrapper; the `[patch]` replaces
  that one too, so `cargo tree -i baseview` shows a single package, the vendored copy.
- `vendor/egui-baseview` is `BillyDM/egui-baseview` at `ec70c3fe6b2f070dcacbc22924431edbe24bd1c0`.

Both copies come from the cargo git checkouts at the revisions in `Cargo.lock`, with `.git` and `.github`
removed. Their licence files are kept (`vendor/baseview/LICENSE-APACHE`, `vendor/baseview/LICENSE-MIT`,
`vendor/egui-baseview/LICENSE`). I searched upstream for an existing fix and found none.

Changes (search for "Patched in by vxt-plugin" or "vxt-plugin" in `vendor/`):

- `vendor/baseview/src/gl/macos.rs`: `GlContext::make_current` saves the CGL context that is current
  (`CGLGetCurrentContext`) before making its own current. `make_not_current` restores that saved context
  (`CGLSetCurrentContext`) instead of clearing the current context. `Drop` restores the saved context
  first if its own context is still current, so a released context never stays current.
- `vendor/baseview/src/macos/window.rs` and `view.rs`: `WindowInner::close` now emits
  `WindowEvent::WillClose` to the handler before it tears the window down. Before this, only a close
  from the window's close button did. The handler is called only if it is not already borrowed.
- `vendor/baseview/src/deferred.rs` (new), `src/macos/window.rs`, `src/win/window.rs`,
  `src/win/drop_target.rs` (issue #2): a window event that arrives while the handler is borrowed (a
  sheet or modal loop started inside `on_frame` makes the window resign key status or dispatches
  messages to it) is queued and delivered, in order, when that borrow ends, and its status is
  `EventStatus::Ignored`. Before, `borrow_mut` panicked inside the native callback, which aborts the
  host. A frame that arrives while the handler is borrowed is skipped. On Windows the keyboard state
  is no longer borrowed twice when `PeekMessageW` re-enters the window procedure, and a window
  destroyed from inside a handler call leaks its state rather than freeing it under that call. The
  X11 backend owns its handler outright and is never re-entered, so it is unchanged.
  `vendor/baseview/examples/reenter_on_frame.rs` (macOS) makes the window lose key status from inside
  `on_frame` and checks that nothing aborts.
- `vendor/baseview/src/capture.rs` (new), `src/win/window.rs` (issue #4): the Windows window tracks
  which mouse buttons are down instead of counting them, and handles `WM_CAPTURECHANGED`. When the
  capture is taken away mid-drag (another window's `SetCapture`, a menu, Alt-Tab, `WM_CANCELMODE`),
  it forgets those buttons and sends the handler a `ButtonReleased` for each, so the drag ends. Before,
  the counter never returned to 0, every later click took the capture and never released it, and the
  host's window could not be moved or clicked. The state is stored before `ReleaseCapture`, whose
  nested `WM_CAPTURECHANGED` then finds nothing down. macOS and X11 have no such counter.
- `vendor/baseview/src/close.rs` (new), `src/win/window.rs`, `Cargo.toml` (winapi
  `processthreadsapi`): the Windows `WindowHandle::close`, which the editor handle calls when the
  host closes the editor, destroys the window at once instead of posting it a message to destroy
  itself. The window's state owns the handler, and through the GUI context the plugin instance and
  its threads, and was freed only when the host next dispatched messages: a host that destroyed the
  plugin and unloaded the library first left all of that running in unmapped code, and the process
  crashed. The close is still posted when it comes from another thread or while the window's
  procedure is on the stack (counted per window for the whole of `wnd_proc`), where destroying would
  free the state under that call; nothing is done if the window is already gone. A window destroyed
  by a posted close no longer has its freed state read by the rest of that `wnd_proc` call. macOS
  already closes at once; X11 now waits for its window thread (next item).
- `vendor/baseview/src/window_thread.rs` (new), `src/x11/window.rs`, `src/x11/event_loop.rs`: the X11
  `WindowHandle::close` waits until the window's thread has closed the window and returned, instead of
  only setting a flag that the thread read at its next wake-up while nothing waited for it. That thread
  owns the handler, and through the GUI context the plugin instance and its threads, so all of that,
  and the thread running the library's code, outlived the host's destroy: the plugin's `Drop` ran at
  some later time on that thread, possibly after the host had unloaded the library. `close` wakes the
  thread's `poll` through a socket pair polled with the X connection, then waits for it, at most 2 s:
  a thread stuck on something the closing thread holds (a host callback waiting for the host's main
  thread) is left to finish on its own, as before, instead of hanging the host. On the window's own
  thread `close` still only sets the flag. Dropping the handle without `close` now closes the same way;
  before, nothing closed that window.
- `vendor/egui-baseview/src/window.rs`: handles `WillClose` by calling `Renderer::destroy`.
- `vendor/baseview/src/window.rs` and `src/win/window.rs` (`Window::is_visible`),
  `vendor/egui-baseview/src/window.rs`: while the window, or the host window around it, is hidden or
  minimised, frames are not drawn. The UI code still runs, since it also records notes and applies
  edits, and texture changes are held until the next drawn frame. A minimised window cost 60 frames a
  second, a whole core with NVIDIA's OpenGL driver (GTX 1060). Windows only: elsewhere
  `is_visible` is always true.
- `vendor/egui-baseview` and `vendor/nih_plug_egui` re-export `egui_glow`, for the editor's 3D background.
- `vendor/nih_plug_egui/src/editor.rs`: no vsync on Windows. Intel's OpenGL driver busy-waits for the
  vertical blank in `SwapBuffers`, which took about 90 % of a core on the UI thread (HD Graphics 630);
  baseview's 15 ms frame timer paces the frames there. Other systems keep vsync.
- `vendor/egui-baseview/src/window.rs`: on Windows, a frame that looks like the one on screen is not
  drawn. The UI code runs at every tick as before, and its shapes, size and texture changes are compared
  with those last drawn, so a widget needs no repaint request of its own. The picture is drawn at least
  once a second all the same, in case the system lost it. The editor's 3D background moves 30 times a
  second and keeps its paint callback in between, since a new callback always counts as a change.
- `vendor/egui-baseview/src/renderer/opengl/renderer.rs`: on Windows, synchronous debug output is on,
  which keeps NVIDIA's driver from running the GL calls on a thread of its own. That thread spun
  between frames and took a whole core while the editor was open (GTX 1060: 120 to 25 % of a core for
  the standalone, idle). Drivers without debug output are left alone.
- `vendor/egui-baseview/src/renderer/opengl/renderer.rs`: `Renderer::destroy` deletes the painter's GL
  objects while the window's own context is current, then restores the previous one. The painter is
  no longer dropped on whatever context the host has current. If `destroy` never ran, the painter's
  objects are leaked (they are freed with the NSOpenGLContext) rather than deleted in a foreign context.
- `Cargo.toml`: `[patch]` entries, and `vendor/*` excluded from the workspace.
- Warnings, since CI builds with `-D warnings` and a patched crate's lints are not capped:
  `vendor/baseview/Cargo.toml` declares objc's `cfg(feature = "cargo-clippy")`, `src/win/window.rs`
  names its elided lifetimes, `src/win/drop_target.rs` allows the Windows API parameter names, and
  `vendor/nih_plug_egui/src/widgets/param_slider.rs` types a float literal.

The egui 0.37 port and the window sizing:

- `vendor/egui-baseview/src/window.rs`: each frame runs through `Context::run_ui`, which lays a discarded
  pass out again itself. An `InnerSize` command is in egui's zoomed points, and only a frame's last one
  is used. A frame with texture changes is painted even if nothing asked for a repaint. Modifier keys
  reach egui as `ModifiersChanged` events. Resizing and dragging past the window's edge are the UI
  kit's (`zerosize_ui::window`), so nothing here holds the pointer back.
- `vendor/baseview/src/x11/window.rs`, `Cargo.toml`: `has_focus` and `focus` use `zerosize-x11`, and
  `vendor/egui-baseview` takes the keyboard when a text field becomes active on Linux as on macOS.
- `vendor/baseview/src/win/typing.rs` (new), `src/win/window.rs`, `src/window.rs` (`begin_typing`,
  `end_typing`), `vendor/egui-baseview/src/window.rs` (issue #15): on Windows an embedded window never took
  the focus, so no key reached a text field. It takes the focus while a field is open, and a message hook
  gives it its keys before the host's loop can use them. When the field closes, the focus goes back to the
  window that had it. Keys with Alt stay with the host. `src/windows_window_tests.rs` checks it with real windows.
- `vendor/baseview/src/gl/win.rs`, `src/win/window.rs`: without a graphics driver Windows has only OpenGL 1.1.
  Upstream panicked when it opened a window there, which aborted the host. The window now shows a text in
  place of the editor and closes as usual. `src/windows_window_tests.rs` opens such a window.
- `vendor/baseview/src/x11/keyboard.rs`: Alt, Num Lock and Meta are read from the X modifier masks. Upstream
  reads mouse button masks, so on Linux every release of the left button came with Alt held.
- The `wgpu` renderer is not used and not built. Its texture upload follows egui 0.37, but its `wgpu`
  version does not match `egui-wgpu` 0.37.

Not verified in VCV (the user's check): that VCV's interface survives the editor being closed and
reopened. The standalone opens and runs without errors (`--backend dummy`); a window open and close
through the GUI was not automated.

## Why a separate workspace

nih-plug's `standalone` feature pulls in `midir` 0.9, which links `alsa` 0.7. The `poc` frontend in
the main emu workspace uses `cpal` 0.18, which links `alsa` 0.9. Cargo refuses to resolve two packages
that link the same native library, so the two cannot share one workspace. This folder has its own
`Cargo.lock` and `target/`.

The bundler in `nih_plug_xtask` finds the workspace root by walking up to the outermost `Cargo.toml`,
which here would be the emu workspace. `xtask/` therefore calls `nih_plug_xtask::build` and `bundle`
directly from this folder.

## Editor

The editor is one HD screen, laid out on a 1280 x 960 design (`EDITOR_SIZE` in `src/lib.rs`). The
window may be any multiple of that size, kept at its aspect ratio. The grip in the bottom-right corner
sets the window scale, from 0.3 to 1.25; a new window opens at 0.625 (800 x 600). Nothing in the editor
is a bitmap from a file: every surface is drawn at run time.

- `src/panels/hd.rs` draws the screen. It shows the native synth editor once the engine has published
  its state: the V-Synth editor in `src/native_ui`, and the VC-1 and VC-2 editors in `src/native_ui/card`.
  Until then it shows a loading view with the engine's state, the boot or compile percentage, and what to
  do after an error or with no package. On an OS other than 2.02 the view says the editor needs 2.02, and
  that the OS still plays. The SETUP and PANIC keys float over the loading view in the top-right corner.
- SETUP is a page of the screen, not a window. It holds the package, the sounds, the display (the 3D
  background) and the engine's numbers, including the analog channels.
- Fonts: `assets/fonts`, embedded with `include_bytes!` in `src/skin/assets.rs`. Geist and Geist Mono,
  from the Zerosize UI kit, set the native UI's text and numerals. JetBrains Mono Medium sets the loading
  view's state line. Roboto Condensed Regular and Bold set the loading view's title and hints.

## Licences of bundled assets

- JetBrains Mono (`assets/fonts/JetBrainsMono-Medium.ttf`): Copyright 2020 The JetBrains Mono Project
  Authors. SIL Open Font License 1.1, text in `assets/fonts/OFL-JetBrainsMono.txt`.
- Roboto Condensed (`assets/fonts/RobotoCondensed-Regular.ttf`, `RobotoCondensed-Bold.ttf`): Copyright 2011
  Google Inc. SIL Open Font License 1.1, text in `assets/fonts/OFL-RobotoCondensed.txt`.
- Geist and Geist Mono, through the Zerosize Audio UI kit (`zerosize-ui`, MIT or Apache-2.0): Copyright 2024
  The Geist Project Authors. SIL Open Font License 1.1, text in the kit's `assets/fonts/OFL.txt`.
- On macOS the binary also includes Apple's AudioUnitSDK (Apache-2.0) and free-audio's clap-wrapper with fmt and ghc::filesystem (MIT), through the clap-wrapper crate (MIT or Apache-2.0).

## Known limits (phase 1)

- The analog channels are a collapsed slider section under SETUP.
- DAW loading and audio have not been tested in a DAW. The standalone and the bundle layout were checked
  locally; the user should test in their DAW.
- Only macOS arm64 is measured. Windows and Linux are built and unit-tested in CI only.
- Long stalls in the emulated machine (50 to 120 ms, and once about 1 s at start-up) can still cause
  silence; the fill target trades latency for robustness (`Options::target_fill_frames`).
