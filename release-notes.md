# v0.1.10 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.10

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- The chosen OS package is remembered for new plugin instances (in config.txt in the application support folder). A project's own path still wins.
- No crash when a host closes the editor and unloads the plugin: Windows frees the plugin when the editor closes, and Linux waits for the editor's window thread.
- Windows: the editor no longer keeps the mouse after another window takes it mid-drag, which left the host window unresponsive (#4).
- No latency restart loop in hosts that restart the plugin on a latency change with large blocks (#4).

---

# v0.1.9 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.9

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- No crash when a host removes the plugin: every helper thread is now joined before the instance goes away, so hosts that unload the library right away (such as Maschine 2 on Windows) no longer crash (#3).
- No host abort when a window event arrives during a frame: such events are queued and delivered afterwards. This fixes Logic Pro crashing on CHOOSE... in SETUP (#2).
- The update check can be cancelled on Windows too, so closing the last instance no longer waits up to 10 s.

---

# v0.1.8 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.8

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- LOAD .SYX in SETUP sends any SysEx file to the synth, in D-50 or V-Synth mode.
- LOAD .P00 (V-Synth mode) loads one or more V-Synth patch files without a reboot. The patch list now shows the real names of loaded patches and of patches restored from a DAW project.
- AU: the editor's resize grip works.
- Lower CPU use: the JIT runs compiled code in larger units and handles more FPU instructions inline, idle-loop proofs are reused more often, devices advance lazily between events, and release builds use full LTO.
- DAW SYNC: MIDI is stamped on the host's playback position, so MIDI clock is evenly spaced at any host rate. This stops tempo-synced delays from wobbling and removes the CPU spikes they caused.
- File dialogs open outside the editor's draw callback, which crashed some hosts.
- The perf log shows CPU readings on Windows too.

---

# v0.1.7 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.7

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- Fewer CPU spikes on program changes: the engine remembers the blocks the JIT compiled while playing and compiles them ahead of time at the next start. Blocks compile after 32 runs instead of 8, and once the warm-up is done compiling uses one thread, which spreads out the remaining bursts.
- The Windows thread priority change from 0.1.6 is reverted: it did not reduce underruns in testing.

---

# v0.1.6 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.6

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- Lighter resampling: whole-number host rate pairs use an FFT resampler at about a tenth of the CPU of the previous sinc, with images below -160 dB and flat response to 20.5 kHz. Fractional rates keep the sinc resampler.
- Faster engine: frame and cycle conversions use 64-bit arithmetic (about 6% faster, identical audio), and idle-loop proofs are reused when a loop comes back to the same state.
- Windows: the emulator thread runs at a higher priority and is opted out of EcoQoS power throttling.

---

# v0.1.5 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.5

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- The mouse wheel scrolls the picker lists again: MATRIX sources and destinations, PCM waves and MFX types.

---

# v0.1.4 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.4

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- Audio Unit: the macOS release ships an AU next to VST3 and CLAP, checked with auval in CI.
- BUFFER setting in SETUP (NORMAL, LOW, LOWEST) changes the latency at runtime. Its floor follows the block sizes the host actually sends, and MIDI is placed block-accurately.
- DAW SYNC: sends MIDI clock from the host transport and sets the XT's clock source to MIDI.
- The LCD skin opens at two thirds of its old width.
- Lighter JIT: it no longer compiles copies of blocks it already has, which cuts compile work by more than half with identical audio.
- The package path field and USE PATH are gone from SETUP. CHOOSE... picks the OS package.

---

# v0.1.3 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.3

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- MATRIX page in the HD editor: shows and edits the patch's eight matrix controls. RANDOM rolls them too.
- Five new host parameters, C1, C2, Pad X, Pad Y and Beam. They reach the XT OS as CC20-CC24 on MIDI channel 1, with a controllers strip and an X-Y pad on the MATRIX page.
- The controller assignments are set up again whenever the V-Synth OS comes back, and the controller values are resent after every new assignment.

---

# v0.1.2 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.2

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- Daily update check: once a day the plugin asks GitHub for the latest release. If there is a newer one, a dot lights on the SETUP gear and SETUP shows a DOWNLOAD button that opens the release page. Nothing is downloaded or installed. Turn it off with SETUP > UPDATES.

---

# v0.1.1 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.1

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

- RANDOM, AMOUNT and UNDO on the VC-1 and VC-2 HOME pages.
- Input and output level knobs (-12 to +12 dB) as host parameters: INPUT and VOLUME on the LCD skin, IN/OUT rings in the HD status lines.
- Faster V-Synth RANDOM: its writes are grouped into block messages and SysEx goes out faster.
- The resize grip keeps working when you drag it outward.

---

# v0.1.0 — https://github.com/zerosize-audio/vxt/releases/edit/v0.1.0

VXT Emulator runs your own V-Synth XT OS package (VSYNTHXTv202.zip) from Roland's support page. That package is not included here.
Setup and details: https://github.com/zerosize-audio/vxt#readme

## What's new

First release.
- Roland V-Synth XT emulation as a VST3 and CLAP plugin for macOS (universal), Windows and Linux. It boots Roland's own OS from the update ZIP you choose in SETUP; the VC-1 (D-50) and VC-2 (vocoder) cards work too.
- The HD editor: oscillators, COSM filters, amp, effects and a patch browser. The LCD skin shows the front panel with the synth's own screen.
- RANDOM on HOME rolls a new patch from the current one, with an AMOUNT slider and one-level UNDO. The output is muted with click-free ramps while the changes are sent.
- The first start boots the OS in about a minute. Later starts use a cached snapshot and take under a second.

---

