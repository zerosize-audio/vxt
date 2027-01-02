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
  and CLAP hosts pick it up; the Audio Unit doesn't, because nice-plug asks for a restart while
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

## Plugin framework and editor window

The plugin is built on [nice-plug](https://codeberg.org/BillyDM/nice-plug). The editor's window comes from the
`baseview` in the [Zerosize Audio UI kit](https://github.com/zerosize-audio/ui), which `[patch.crates-io]` puts in place
of the published one, so the window and the controls are of the same commit (see `Cargo.lock`).

Three crates are patched with copies in `vendor/`. Each one's `README.md` ends with a "Local patch" section that lists
the changes:

- `vendor/egui-baseview`: draws egui in the window. Typing, drawing only what changed, and OpenGL next to a host that
  draws with it too.
- `vendor/nice-plug`: processing modes for exports, CLAP input buses, VST3 keys.
- `vendor/nice-plug-core`: the types for these.

In `src/`, `host_window.rs` opens and sizes the window, `editor_state.rs` keeps its size in the project, `host_keys.rs`
translates keys from VST3 hosts, and `no_opengl.rs` explains an empty window on Windows without a graphics driver.

CI builds with `-D warnings`, which also counts for patched crates.

## Why a separate workspace

nice-plug's `standalone` feature pulls in `midir` 0.9, which links `alsa` 0.7. The `poc` frontend in
the main emu workspace uses `cpal` 0.18, which links `alsa` 0.9. Cargo refuses to resolve two packages
that link the same native library, so the two cannot share one workspace. This folder has its own
`Cargo.lock` and `target/`.

The bundler in `nice_plug_xtask` finds the workspace root by walking up to the outermost `Cargo.toml`,
which here would be the emu workspace. `xtask/` therefore calls `nice_plug_xtask::build` and `bundle`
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
