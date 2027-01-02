# Changelog

Each release's notes. The section of a version also goes into its GitHub release.

## Unreleased

### New

- SETUP → DISPLAY → 3D OPACITY makes the 3D model behind the editor fainter or stronger. It starts at the look it had.

### Changed

- The HOME page's E1–E8 knobs are disabled while their OSC or COSM is off.

### Fixed

- Audio Unit and CLAP: a project that the DAW loads on another thread while the editor is open no longer crashes the DAW.
- A patch that does not play the selected zone opens on zone 1, and no longer looks switched off.
- Windows: the DAW's keyboard shortcuts work while the editor is open.
- Windows: the CLAP no longer crashes the DAW on a computer without OpenGL.

## 0.3.2

### New

- The HD editor has an XMOD page that connects VXT to other instances of VXT and to every other synth with XMOD on the same computer, also in another DAW.
- VXT sends its oscillators, LFOs, envelopes and output to other synths, and C1, C2, Pad X and Pad Y are sources too.
- VXT takes modulation at every destination of the synth's own matrix; pitch, pulse width and time, formant and fat, level, pan, the effect sends and the TVFs' cutoff and resonance follow at audio rate.
- EXT IN takes another synth's audio for an oscillator that is set to ExtIn.
- While a route moves VXT, it reports a host buffer and 4 ms more latency, so that notes and modulation are on time when the song plays. Without such a route nothing changes.
- XMOD routes are saved with the DAW project and never change the patch. Modulation of the voices needs OS 2.02.
- The FILTER page has knobs for cutoff and resonance.
- The HD editor's header and navigation stand on bands of a slightly different colour.
- The FILTER page's COSM LFO has knobs for rate and delay, and a key sync switch.
- A click on an analog wave, chorus, reverb or COSM type opens a list to choose from.
- The PCM wave list is in groups, and a click on a group's word goes to it.
- D-50: PCM waves show their names, and a click opens a list of all 128.
- D-50: the WG page draws the PCM wave.
- D-50: the WG, TVF and TVA pages show both partials of a tone side by side, each with a switch that turns it on and off.
- MAP in the status line shows all 16 zones on one keyboard; a click selects a zone, and a click on a wave's name opens the list of waves.
- The PATCHES page saves the patch you are editing into any slot under a name, for the V-Synth and the D-50, and a V-Synth patch into any category.
- The PATCHES page can show one category at a time.

### Changed

- Patch changes are smoother, most of all the first time a patch loads.
- D-50: dragging the PCM wave number is slower.
- A click on a PCM wave opens its list at once, and its number no longer takes typing.
- The editor uses the current Zerosize UI kit on egui 0.37, so its text is drawn differently and the resize grip takes the editor's colour.

### Removed

- The LCD skin and the LCD key are gone; projects that used them open in the HD editor.
- The SKIN and BACKLIGHT settings are gone with them.
- An OS other than V-Synth XT 2.02 still plays, but has no editor.

### Fixed

- The corner that resizes the editor is as easy to take hold of in a very small window.
- D-50 and VC-2: a value edited right after a patch change no longer jumps back.
- Picking a COSM type such as the TB filter or a sideband filter no longer silences the sound.
- The FILTER page's knobs and names match each COSM type's own parameters.
- An export faster than real time has no gaps.
- An export started while a project loads waits for the synth.
- Linux: the editor takes the keyboard when a text field opens.
- Windows: typing a value, a name or a search works in the DAW, and its shortcuts work again when the field closes.
- Windows: on a computer without an OpenGL 3.2 graphics driver, the editor's window says so and the DAW no longer crashes.
- Linux: a plain click is no longer taken for an Alt-click.

## 0.3.1

### Fixed

- The HD editor's HOME page shows the patch categories by the names the V-Synth XT OS uses.

## 0.3.0

### Changed

- The emulator uses less CPU under heavy load, most of all on x86-64.
- On x86-64, the effects' code is compiled for the patch's current effect settings.

## 0.2.6

### New

- The HD editor has an ARP page that edits the patch's arpeggio: motif, grid, octave range, end point, velocity, duration and shuffle, and a pattern of 16 lines by 32 steps.
- Paint steps with a velocity or tie brush, double-click a step to type its value, and Alt-click it to return to the loaded patch's value.
- REAL REC records the notes and controllers you play into the pattern while the DAW plays, and STEP REC enters them one step at a time.
- The ARP page marks the arpeggio's current step while the DAW plays with DAW SYNC on.

### Changed

- SETUP opens from the page bar of every HD editor.
- The plugins' vendor name is "Zerosize Audio" in every format, and the plugin IDs are unchanged, so existing projects keep loading them.
- The emulator's x86-64 code runs faster.
- On Windows, the editor draws only when something on screen has changed.

### Fixed

- On Windows, the open editor no longer keeps a CPU core busy waiting for the display's refresh or with NVIDIA's OpenGL driver.
- On Windows, the editor no longer draws while its window is hidden or minimised.
- The HD editor shows a newly picked patch even when the DAW never reports the mouse button's release.

## 0.2.5

### New

- Each V-Card keeps its own edited patches, edit buffer and selection across card switches and when the DAW project reopens.
- The instrument takes a stereo sidechain input and mixes it with its main input, so the VC-2's vocoder can process your audio.
- A second plugin, VXT Emulator FX, is an audio effect that takes MIDI and starts on the VC-2, so the vocoder can sit on an audio track.
- Every HD editor has an ANALYZER page with a spectrum, 1/3-octave bands, level meters, a scope and stereo correlation.
- In the HD skin, double-click a value to type it, and Alt-click it to return to the loaded patch's value.
- docs/performance.md gives measured CPU use for up to 40 instances at once, and scripts/soak-instances.sh repeats the measurement on your machine.

### Changed

- Each plugin version keeps its own cache folder and deletes other versions' caches, so the first start after an update boots from scratch.
- The plugin no longer checks for updates itself; the Zerosize Audio manager installs and updates it.
- The HD skin and the SETUP popover are drawn with the Zerosize Audio UI kit on a 1280 × 960 canvas, and Escape closes SETUP and BANK.
- The JIT uses its own arm64 and x86-64 code generator in place of Cranelift and uses less CPU on Apple silicon and Windows; set SH4_JIT_BACKEND=cranelift to use Cranelift.

### Fixed

- Patch names read from the synth's memory no longer start with stray spaces.
- The ESP DSP's compiled code gives the same output as its interpreter, bit for bit.
- The JIT drops its compiled code on the next 4 KiB page when two nearby byte or word stores cross into it.

## 0.2.4

### Fixed

- On Windows the JIT's compile threads run at normal priority again, so on a busy computer a start with no compiled code no longer leaves the screen black and the CPU high.

### New

- While the JIT has a backlog of code to compile, the HD skin shows COMPILING with its progress under the top-right keys, and the LCD skin's status light reads COMPILING.
- The D-50 and VC-2 card modes keep their own list of the code they run, so from the next update on they show the compiling screen at start like the V-Synth.

## 0.2.3

### Fixed

- The JIT compiles the SH-4's multiply-accumulate as a multiply and an add, so on x86 CPUs without FMA3 it no longer calls a slow C-runtime routine millions of times a second.

## 0.2.2

### New

- The HD skin draws a dim 3D model of the V-Synth XT behind the editor, framed for each page; turn it off under SETUP → DISPLAY → 3D BACKGROUND, and no 3D context is created.
- SETUP is a page of the HD editors, the last item of their navigation line, with GENERAL, SOUNDS, DISPLAY and ENGINE in one scrolling list.

### Changed

- The SH-4 JIT inlines more instructions, compiles hot loops into larger regions and promotes them in the background, so the emulator needs less CPU.
- The LCD skin's SETUP window shows the same scrolling list instead of tabs.
- SETUP → SOUNDS reads the disk's free space and sample memory only while those rows are on screen.

### Fixed

- On Windows the emulation thread runs at a raised priority and the compile threads below normal, so the emulator keeps up with real time.
- On Windows the emulation thread's idle waits use a high-resolution timer, so it wakes on time instead of on the system's coarse timer tick.
- The DSP compiles a patch's new microcode in the background, so a patch change no longer stalls audio.
- The JIT no longer drops branch targets while warming up or compiles overlapping blocks in a cascade, and it installs cached and single blocks before background regions.
- When the synth plays silence the emulator skips the quiet audio frames, so idle CPU use drops.

## 0.2.0

### New

- Load your own WAV and AIFF samples from SETUP → SOUNDS; they are saved with the DAW project and listed in the oscillator's wave picker.
- SAVE PRESET and LOAD PRESET write and read a patch with its samples as a `.p00` in a `.prj` folder.
- SAVE PROJECT and LOAD PROJECT write and read all 512 patches with the samples as a `.prj` folder.
- A PC card: a card image file on your computer that the synth's own Disk screens use as a CompactFlash card.
- RESET TO FACTORY returns an instance to the OS package's own disk and patches.
- SETUP is split into GENERAL, SOUNDS, DISPLAY and ENGINE tabs.
- New instances start with the window size, skin, backlight, BUFFER and DAW sync you set last.
- The DAW project keeps a copy of your patches and samples and rebuilds them when its saved synth state can't be used after an emulator or OS package change.
- The first start after an install or update shows Compiling and stays silent until the compiled code is ready.

### Changed

- Compiled code is kept in the cache folder, so later starts sound about 2 s sooner without warm-up dropouts.
- The JIT code cache and the boot snapshots work only on the computer and with the firmware that made them.
- BUFFER defaults to LOWEST: about 23 ms, or 31 ms with 512-frame host buffers.
- Converting to host rates other than 44.1 kHz adds 4.4 ms instead of up to 15.7 ms.
- The output is muted while samples, a preset or a project load.
- Opening SETUP closes the other open panels.
- `.p00` files load through LOAD PRESET and LOAD PROJECT; the PATCHES row is gone.
- Release builds no longer write a log or print diagnostics.

### Fixed

- Patches that play user samples no longer stop the synth.
- `.p00` patches load as the synth saved them.
- An instance saved during a sample, preset or project load no longer reopens silent.
- A DAW project saved after a patch change reopens on that patch, and saving never causes a dropout.
- The selected patch and its edits are saved with the project while the synth plays.
- While the host transport runs, the full synth state is saved only at BUFFER Normal with host blocks up to 1,024 frames, and otherwise once the transport stops.
- A note played during a save sounds on time.
- The synth no longer stops answering MIDI when the DAW tempo appears or goes away.
- A project saved while the synth had stopped answering MIDI opens playing again.
- Notes sound at the latency the plugin reports, also after dropouts and at host rates other than 44.1 kHz.
- Loads and the synth's panel keep working while the computer can't keep up with the audio.

### Limits

- The internal disk has 18.7 MB free on a fresh instance.
- A PC card holds 128 MB to 2 GB (256 MB by default).
- Sample memory is 22.9 MB: 272.7 s of mono audio at 44.1 kHz.
- A load that doesn't fit stops with an error on the SOUNDS tab and changes nothing.
