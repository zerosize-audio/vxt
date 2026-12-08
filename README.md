# VXT Emulator

![The HD editor's HOME page](docs/media/hd-home.png)

A Roland V-Synth XT as a VST3 and CLAP plugin, and an Audio Unit on macOS. It emulates the hardware (the SH-4 CPU and the ESP effects chips) closely enough that Roland's own OS boots inside it and makes the sound. The plugin ships none of Roland's code: you give it the OS update ZIP from Roland's website, and it runs that.

The VC-1 (D-50) and VC-2 (vocoder) cards that come with the XT OS work too.

## Download

Grab the zip for your system from [Releases](../../releases):

| System | File | Put the plugins in |
| --- | --- | --- |
| macOS, Apple silicon or Intel | `VXT-Emulator-…-macOS.zip` | `~/Library/Audio/Plug-Ins/VST3`, `~/Library/Audio/Plug-Ins/CLAP` and `~/Library/Audio/Plug-Ins/Components` |
| Windows, 64-bit | `VXT-Emulator-…-Windows.zip` | `C:\Program Files\Common Files\VST3` and `C:\Program Files\Common Files\CLAP` |
| Linux, x86-64 | `VXT-Emulator-…-Linux.zip` | `~/.vst3` and `~/.clap` |

The macOS zip also has an Audio Unit (`VXT Emulator.component`) for Logic Pro and GarageBand.

The macOS build isn't notarized. If your DAW refuses to load it, clear the download flag once:

```sh
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/"VXT Emulator.vst3" ~/Library/Audio/Plug-Ins/CLAP/"VXT Emulator.clap" ~/Library/Audio/Plug-Ins/Components/"VXT Emulator.component"
```

## Get the OS

1. Open Roland's [V-Synth XT updates page](https://www.roland.com/global/support/by_product/v-synth_xt/updates_drivers/).
2. Download **V-Synth XT System Update Version 2.02 (PC)**. You get `VSYNTHXTv202.zip`. Take the PC one even on a Mac: the Mac download is a StuffIt archive, and the plugin reads the ZIP.
3. In the plugin, open SETUP (the gear icon), click **CHOOSE…** next to PACKAGE and pick the ZIP. Don't unzip it. The choice is remembered for new plugin instances too.

The first start boots the OS from scratch, which takes about a minute. After that a snapshot is cached and the plugin is up in under a second. The very first note of a session can take a couple of seconds while the emulator warms up.

## Two faces

The default HD skin is a new editor for the synth: oscillators, COSM filters, amp, effects, a patch browser, and a RANDOM button that rolls a new patch from the current one. The VC-1 (D-50) and VC-2 (Vocal Designer) cards get editors of their own, with RANDOM too. Input and output level knobs (−12 to +12 dB) sit in both skins and are host parameters you can automate.

![The OSC page](docs/media/hd-osc.png)

The LCD skin is the front panel, with the synth's own screen, for when you'd rather work the way the hardware does.

![The LCD skin](docs/media/lcd-panel.png)

## Good to know

- Latency is set under SETUP → BUFFER: about 93 ms on NORMAL, 46 ms on LOW and 23 ms on LOWEST, plus the resampler. The lower settings can drop out on a busy machine; after a dropout the plugin adds a little margin by itself.
- In Logic Pro and GarageBand, reload the plugin after changing BUFFER. The Audio Unit can't tell Logic about the new latency while it runs, so Logic keeps compensating for the old one until then.
- The emulator has to run faster than real time, so an older machine may struggle.
- macOS on Apple silicon is where this gets played and tested day to day. The Windows and Linux builds come straight from CI and have had much less use, so bug reports are welcome.
- Once a day the plugin asks GitHub for the latest release, and a dot on the SETUP gear tells you when a newer one is out. That request is the only network traffic and sends nothing about you. Turn it off under SETUP → UPDATES.
- The HD editor's MATRIX page shows and edits the patch's eight matrix controls, and RANDOM rolls them too. The XT rack has no C1/C2 knobs, Time Trip pad or D Beam, so the plugin adds five host parameters (C1, C2, Pad X, Pad Y, Beam) and sends them as CC20–CC24 on MIDI channel 1. A keyboard sending those CCs drives the same matrix sources (the host parameters don't follow it), and while the plugin runs it replaces the XT's own knob, pad and beam CC settings.

## Building

You need Rust 1.97 or newer. The plugin is its own Cargo workspace:

```sh
cd crates/plugin
cargo test --lib
cargo xtask bundle vxt-plugin --release    # target/bundled/VXT Emulator.{vst3,clap}, plus .component on macOS
```

On Linux you also need the usual X11, OpenGL, ALSA and JACK headers; the release workflow (`.github/workflows/release.yml`) lists them. [crates/plugin/README.md](crates/plugin/README.md) covers the plugin's internals, and [docs/jit.md](docs/jit.md) the CPU JIT.

Releases happen by themselves. Bump `version` in `crates/plugin/Cargo.toml` and push to `main`: CI builds all three systems, runs Apple's `auval` on the Audio Unit, tags `v<version>` and publishes the release. A push that doesn't change the version only runs the builds.

## License and credits

The plugin is GPL-3.0, because the effects engine comes from [gearmulator](https://github.com/dsp56300/gearmulator)'s ESP code. The other crates are MIT or Apache-2.0. Plugin framework: [nih-plug](https://github.com/robbert-vdh/nih-plug).

This is an independent project, not affiliated with or endorsed by Roland. V-Synth is a trademark of Roland Corporation. Please get the OS from Roland and don't redistribute it with this plugin.
