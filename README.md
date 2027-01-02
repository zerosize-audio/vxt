# VXT Emulator

![The editor's HOME page](docs/media/hd-home.png)

A Roland V-Synth XT as a VST3 and CLAP plugin, and an Audio Unit on macOS. It emulates the hardware (the SH-4 CPU and the ESP effects chips) closely enough that Roland's own OS boots inside it and makes the sound. The plugin ships none of Roland's code: you give it the OS update ZIP from Roland's website, and it runs that.

The VC-1 (D-50) and VC-2 (vocoder) cards that come with the XT OS work too.

The [user guide](https://zerosize-audio.github.io/vxt/) explains every page, with drawings you can play with.

## Download

There are two ways to install: with the Zerosize Audio manager, or by hand from a release zip.

### With the Zerosize Audio manager

[Zerosize Audio](https://github.com/zerosize-audio/manager) is an app that installs and updates the zerosize-audio plugins, this one included. It runs on macOS (Apple silicon and Intel), Windows and Linux.

1. Download the manager's zip for your system from its [latest release](https://github.com/zerosize-audio/manager/releases/latest) and unpack it.
2. Start it. On macOS, move `Zerosize Audio.app` to Applications first. The app isn't notarized, so if macOS won't open it, click **Open Anyway** in System Settings > Privacy & Security. On Windows, if SmartScreen appears, click **More info** > **Run anyway**.
3. Find **VXT Emulator** in the list and click install.

The manager puts the plugins in your user plugin folders and installs new versions when you click update. To install for all users, change **INSTALL FOR** in its SETTINGS. You still need Roland's OS ZIP, see [Get the OS](#get-the-os).

### By hand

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

The first start, and the first start after each update, boots the OS from scratch, which takes about a minute. After that a snapshot is cached and the plugin is up in under a second. The very first note of a session can take a couple of seconds while the emulator warms up.

## The editor

The editor is new, made for this plugin: oscillators, COSM filters, amp, effects, a patch browser, and a RANDOM button that rolls a new patch from the current one. MAP in the header shows all 16 zones on one keyboard. Input and output level knobs (−12 to +12 dB) sit in the header and are host parameters you can automate.

Double-click a knob or number to type a value, and Alt-click it to reset it. Click a wave, an effect type or a COSM type to choose from a list.

Behind the editors a dim 3D model of the XT turns to frame each page. SETUP → DISPLAY → 3D BACKGROUND turns it off, and then the plugin creates no 3D context at all. 3D OPACITY under it makes the model fainter or stronger.

![The OSC page](docs/media/hd-osc.png)

The VC-1 (D-50) and VC-2 (Vocal Designer) cards have editors of their own, with RANDOM too. The D-50's WG, TVF and TVA pages show both partials of a tone side by side, each with a switch that turns it on and off.

![The D-50's WG page, with both partials of the upper tone](docs/media/d50-wg.png)

![The Vocal Designer's HOME page](docs/media/vc2-home.png)

## Audio input

VC-2 patches and the V-Synth's ExtIn need audio coming in.

The instrument, VXT Emulator, has a stereo sidechain input.

The second plugin, VXT Emulator FX, starts on the VC-2. In most hosts it goes on the audio track whose sound it processes, and you play it from a MIDI track.

The FX replaces the track's own sound, so use a send to keep the dry signal.

Where to find the setting in each host:

- **Ableton Live:** the instrument's sidechain is set in the device's routing. For the FX, route a MIDI track's output to the FX device.
- **Logic Pro:** the instrument's sidechain is the Side Chain menu in the plug-in header. The FX is under AU MIDI-controlled Effects in a software instrument track's instrument slot; pick the audio track in its Side Chain menu.
- **Bitwig:** the instrument's sidechain is in the device's inspector. The FX's notes come from a Note Receiver on the FX's track, set in the device's note input.
- **Cubase:** activate the instrument's side-chain bus. Route MIDI to the FX.
- **Reaper:** route a track to channels 3/4 of the instrument's track. Send MIDI to the FX track.

## XMOD

The XMOD page connects VXT to every other synth with [XMOD](https://github.com/zerosize-audio/mod) that runs on the same computer, also in another DAW, and to other instances of VXT. The page shows them all, with everything that each one sends and takes.

Press **+ ROUTE** to connect a source to a destination. What arrives is added to the patch's own value and never written to the patch.

- **VXT sends** both oscillators, five LFOs, 13 envelopes and its output. LFOs and envelopes are those of the voice that was played last.
- **VXT takes** modulation at every destination of the synth's own matrix. Pitch, pulse width and time, formant and fat, level, amp, pan, the three effect sends and the cutoff and resonance of the TVFs follow at audio rate. The others, such as envelope times and LFO rates, move about 90 times per second.
- **EXT IN** takes audio, for an oscillator that is set to ExtIn.

Routes are saved with the project. C1, C2, Pad X and Pad Y are sources for all synths. Modulation of the voices needs OS 2.02; with another version, VXT still sends its output and takes EXT IN.

While a route moves VXT, it adds a little latency, a host buffer and 4 ms, and reports it to your DAW, so notes and modulation are both on time when the song plays. Played live, it answers that much later. Without such a route nothing changes. Routes in a loop, such as two synths that move each other, stay about a buffer late, and the page shows it. Logic Pro and GarageBand may need the plugin reloaded after the first route is added or the last one removed.

## Samples, presets and projects

SETUP → SOUNDS loads your own samples, saves and loads presets and projects, and handles the PC card:

- **LOAD SAMPLES…** imports WAV or AIFF files through the synth's own Disk screens, into the project it has open. They are saved with your DAW project; **SAVE TO DISK** also writes them to the synth's disk.
- **SAVE PRESET…** writes the current patch and the samples it plays to a `Name.prj` folder. **LOAD PRESET…** loads one into the patch number next to the button, with its samples.
- **SAVE PROJECT…** and **LOAD PROJECT…** do the same for all 512 patches and the samples. Loading a project replaces what the synth holds.
- **NEW CARD…** makes a card image file (128 MB to 2 GB, 256 MB by default) that the synth sees in its PC card slot; **CHOOSE…** and **EJECT** swap it. The DAW project only remembers where that file is, so keep it with the project.
- **RESET TO FACTORY…** puts the instance back to the package's own patches and disk. The card file stays as it is.

**SAVE PATCH** on the PATCHES page writes the sound you are editing into any slot under a name, for the V-Synth and the D-50. Saved patches are kept in the DAW project.

The internal disk has 18.7 MB free on a fresh instance, the same figure the synth's Disk screen shows. Sample memory is 22.9 MB whatever the disk: 272.7 s of mono audio at 44.1 kHz, about half that in stereo. A load that doesn't fit stops with a message and changes nothing.

## Good to know

- Latency is set under SETUP → BUFFER: about 23 ms on LOWEST (the default), 46 ms on LOW and 93 ms on NORMAL, plus the resampler. LOWEST rises with large host buffers (about 31 ms at 512 frames) so a late emulation thread has the same margin as at small buffers. A slow or busy machine may need LOW or NORMAL; after a dropout the plugin adds a little margin by itself.
- In Logic Pro and GarageBand, reload the plugin after changing BUFFER. The Audio Unit can't tell Logic about the new latency while it runs, so Logic keeps compensating for the old one until then.
- The emulator has to run faster than real time, so an older machine may struggle.
- Forty instances playing at once take about 4 of the 14 cores of an Apple M4 Max, with no dropouts. [docs/performance.md](docs/performance.md) has the measurements and how to repeat them.
- macOS on Apple silicon is where this gets played and tested day to day. The Windows and Linux builds come straight from CI and have had much less use, so bug reports are welcome.
- The plugin makes no network requests. The Zerosize Audio manager handles updates.
- The MATRIX page shows and edits the patch's eight matrix controls, and RANDOM rolls them too. The XT rack has no C1/C2 knobs, Time Trip pad or D Beam, so the plugin adds five host parameters (C1, C2, Pad X, Pad Y, Beam) and sends them as CC20–CC24 on MIDI channel 1. A keyboard sending those CCs drives the same matrix sources (the host parameters don't follow it), and while the plugin runs it replaces the XT's own knob, pad and beam CC settings.
- The ARP page edits the patch's arpeggio: the motif, rates and grid, and a 16-line, 32-step pattern with a brush.

## Building

You need Rust 1.97 or newer. The plugin is its own Cargo workspace:

```sh
cd crates/plugin
cargo test --lib
cargo xtask bundle vxt-plugin --release    # target/bundled/VXT Emulator.{vst3,clap}, plus .component on macOS
```

On Linux you also need the usual X11, OpenGL, ALSA and JACK headers; the release workflow (`.github/workflows/release.yml`) lists them. [crates/plugin/README.md](crates/plugin/README.md) covers the plugin's internals, [docs/jit.md](docs/jit.md) the CPU JIT, and [docs/performance.md](docs/performance.md) how its CPU use is measured.

Releases happen by themselves. Bump `version` in `crates/plugin/Cargo.toml` and push to `main`: CI builds all three systems, runs Apple's `auval` on the Audio Unit, tags `v<version>` and publishes the release. A push that doesn't change the version only runs the builds.

## License and credits

The plugin is GPL-3.0, because the effects engine comes from [gearmulator](https://github.com/dsp56300/gearmulator)'s ESP code. The other crates are MIT or Apache-2.0. Plugin framework: [nice-plug](https://codeberg.org/BillyDM/nice-plug).

This is an independent project, not affiliated with or endorsed by Roland. V-Synth is a trademark of Roland Corporation. Please get the OS from Roland and don't redistribute it with this plugin.
