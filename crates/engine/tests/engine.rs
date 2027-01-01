//! Engine integration tests.
//!
//! The XT test needs the user's own package, which is not in the repository. Set `VSYNTH_XT_ZIP` to
//! the ZIP path to run it; without it, the test prints a skip note and passes. The failure-path
//! test needs no package.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use vxt_engine::{AudioPort, Config, Engine, PanelInput, Status, Switch};

/// Frames per second the engine delivers.
const RATE: usize = 44_100;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vxt-engine-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Pull `frames` frames, sleeping when the ring is short, up to `timeout`.
fn collect(audio: &mut AudioPort, frames: usize, timeout: Duration) -> Vec<[f32; 2]> {
    let mut out = Vec::with_capacity(frames);
    let deadline = Instant::now() + timeout;
    let mut block = vec![[0.0f32; 2]; 512];
    while out.len() < frames && Instant::now() < deadline {
        let want = (frames - out.len()).min(block.len());
        let n = audio.pop_frames(&mut block[..want]);
        out.extend_from_slice(&block[..n]);
        if n < want {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    out
}

/// Pull audio at the real-time rate for `wall`, as a host does, so emulated time and wall time
/// advance together (inputs sent meanwhile land at the matching emulated moment).
fn play_paced(audio: &mut AudioPort, wall: Duration) {
    let start = Instant::now();
    let mut block = [[0.0f32; 2]; 512];
    let mut pulled = 0u64;
    while start.elapsed() < wall {
        let _ = audio.pop_frames(&mut block);
        pulled += block.len() as u64;
        let due = Duration::from_secs_f64(pulled as f64 / f64::from(RATE as u32));
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
    }
}

#[allow(clippy::cast_precision_loss, reason = "frame counts stay far below 2^52")]
fn rms(frames: &[[f32; 2]]) -> f64 {
    if frames.is_empty() {
        return 0.0;
    }
    let sum: f64 = frames.iter().flat_map(|f| f.iter()).map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / (2.0 * frames.len() as f64)).sqrt()
}

#[test]
fn missing_package_reports_failure_without_audio() {
    let mut engine = Engine::start(Config::new("/nonexistent/VSYNTH.zip", scratch_dir("missing"))).expect("spawn");
    let status = engine.wait_ready(Duration::from_secs(30));
    assert!(matches!(status, Status::Failed(_)), "expected Failed, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    assert!(!audio.is_ready());
    let mut block = [[1.0f32; 2]; 64];
    assert_eq!(audio.pop_frames(&mut block), 0);
    assert!(block.iter().all(|f| *f == [0.0, 0.0]), "a failed engine must not produce sound");
}

#[test]
fn xt_package_boots_caches_and_plays() {
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = scratch_dir("xt");

    // First start: no snapshot yet, so the package is booted and the snapshot written.
    let t0 = Instant::now();
    let mut engine = Engine::start(Config::new(&zip, &cache)).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    let boot = t0.elapsed();
    let Status::Ready { from_cache, .. } = status else { panic!("not ready: {status:?}") };
    assert!(!from_cache, "a fresh cache directory must boot");
    eprintln!("first start (boot to play screen): {:.2} s", boot.as_secs_f64());

    let mut audio = engine.take_audio().expect("audio port");
    // Note on before the pre-roll ends: the engine holds it until the audio side starts.
    assert!(audio.send_midi(audio.consumed(), &[0x90, 60, 100]));
    let gate = Instant::now();
    while !audio.is_ready() {
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("audio gate open after {:.2} s", gate.elapsed().as_secs_f64());
    let t_play = Instant::now();
    // The first seconds include the JIT compiling the note's code path (about 2 s), so the check uses the last four.
    let held = collect(&mut audio, 8 * RATE, Duration::from_mins(4));
    assert_eq!(held.len(), 8 * RATE, "engine delivered too little audio");
    assert!(t_play.elapsed() < Duration::from_mins(2));
    let s = engine.stats();
    eprintln!("stats: produced {} underrun_frames {} cycles {} skipped {} dropped_midi {}", s.produced_frames, s.underrun_frames, s.cycles, s.skipped_cycles, s.dropped_midi);
    let last_two = &held[held.len() - 4 * RATE..];
    let peak = last_two.iter().flat_map(|f| f.iter()).fold(0.0f32, |p, &s| p.max(s.abs()));
    assert!(peak.is_finite() && peak > 0.001, "held note should be audible, peak {peak}");
    assert!(last_two.iter().any(|f| f[0] != 0.0) && last_two.iter().any(|f| f[1] != 0.0), "stereo output");
    let held_rms = rms(&held[held.len() - RATE / 2..]);
    eprintln!("held note: peak {peak:.4}, rms of last 0.5 s {held_rms:.4}");

    // Note off, then the tail must decay.
    assert!(audio.send_midi(audio.consumed(), &[0x80, 60, 0x40]));
    let tail = collect(&mut audio, 4 * RATE, Duration::from_mins(2));
    assert_eq!(tail.len(), 4 * RATE);
    let early = rms(&tail[..RATE / 4]);
    let late = rms(&tail[tail.len() - RATE / 4..]);
    eprintln!("after note off: rms {early:.4} in the first 0.25 s, {late:.5} in the last 0.25 s");
    // The patch releases slowly; a sounding note that stopped being held falls well below its level.
    assert!(late < early * 0.8, "the note should decay: early {early:.4}, late {late:.5}");
    drop(audio);
    drop(engine);

    // Second start: the snapshot is loaded and must be much faster than booting.
    let t1 = Instant::now();
    let engine = Engine::start(Config::new(&zip, &cache)).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    let load = t1.elapsed();
    let Status::Ready { from_cache, .. } = status else { panic!("not ready on reload: {status:?}") };
    assert!(from_cache, "second start must load the cached snapshot");
    eprintln!("second start (snapshot load): {:.2} s", load.as_secs_f64());
    assert!(load < boot, "loading the snapshot ({load:?}) should beat booting ({boot:?})");
    let _ = std::fs::remove_dir_all(&cache);
}

/// Start the XT package named by `VSYNTH_XT_ZIP`, wait until it is ready and let it play for a
/// second. `None` when the variable is not set. The synth state is published while the engine runs,
/// so the tests read the patch and the parameters from it.
fn start_xt(name: &str) -> Option<(vxt_engine::EngineHandle, AudioPort)> {
    let zip = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from)?;
    let cache = std::env::var_os("VSYNTH_TOUCH_CACHE").map_or_else(|| scratch_dir(name), PathBuf::from);
    let mut engine = Engine::start(Config::new(&zip, &cache)).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    assert!(matches!(status, Status::Ready { .. }), "not ready: {status:?}");
    engine.set_state_publishing(true);
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_mins(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "the audio side never became ready");
    play_paced(&mut audio, Duration::from_secs(1));
    Some((engine, audio))
}

/// The latest published synth state. Publishing is on, so this is at most one interval old.
fn latest(engine: &vxt_engine::EngineHandle) -> vxt_engine::SynthState {
    engine.synth_state(0).expect("synth state while publishing")
}

/// Taps through the panel switches. ENTER opens the PATCH List
/// and EXIT closes it; INC and DEC step the patch number, which the synth state reports. INC must
/// still step the patch after the list was opened and closed.
#[test]
fn xt_switches_step_the_patch_number_after_the_patch_list_closes() {
    let Some((engine, mut audio)) = start_xt("switch") else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let start = latest(&engine).patch_num;

    assert!(engine.send_panel_input(PanelInput::Tap { switch: Switch::Enter }));
    play_paced(&mut audio, Duration::from_secs(1));
    assert!(engine.send_panel_input(PanelInput::Tap { switch: Switch::Exit }));
    play_paced(&mut audio, Duration::from_secs(1));

    assert!(engine.send_panel_input(PanelInput::Tap { switch: Switch::Inc }));
    play_paced(&mut audio, Duration::from_secs(1));
    let stepped = latest(&engine).patch_num;

    assert!(engine.send_panel_input(PanelInput::Tap { switch: Switch::Dec }));
    play_paced(&mut audio, Duration::from_secs(1));
    let back = latest(&engine).patch_num;

    eprintln!("patch number: start {start}, after INC {stepped}, after DEC {back}");
    assert_eq!(stepped, start + 1, "INC did not step the patch number after the PATCH List was opened and closed");
    assert_eq!(back, start, "DEC did not return the patch number");
}

/// The value dial sends encoder packets: three detents up step the patch number by three, and three
/// detents down return it.
#[test]
fn xt_value_dial_steps_the_patch_number_with_encoder_packets() {
    let Some((engine, mut audio)) = start_xt("dial") else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let start = latest(&engine).patch_num;

    assert!(engine.send_panel_input(PanelInput::Dial { steps: 3 }));
    play_paced(&mut audio, Duration::from_secs(1));
    let up = latest(&engine).patch_num;

    assert!(engine.send_panel_input(PanelInput::Dial { steps: -3 }));
    play_paced(&mut audio, Duration::from_secs(1));
    let back = latest(&engine).patch_num;

    eprintln!("patch number: start {start}, three up {up}, three down {back}");
    assert_eq!(up, start + 3, "three detents up did not step the patch number");
    assert_eq!(back, start, "three detents down did not return the patch number");
}

/// An edit knob changes a parameter on the page: on the OSC1 Pitch page, knob 1 (LCD number 1) turns
/// the Pitch value shown under the first knob, which is the OSC1 pitch of zone 0. The page is opened
/// by touching the OSC1 tab, then the Pitch tab, as the screen does; the knob changes nothing if
/// either tap misses its target, so this test also covers the two taps.
#[test]
fn xt_edit_knob_changes_the_pitch_value_on_the_pitch_page() {
    let Some((engine, mut audio)) = start_xt("knob") else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let tap_pixel = |engine: &vxt_engine::EngineHandle, audio: &mut AudioPort, x: u16, y: u16| {
        assert!(engine.send_panel_input(PanelInput::Touch { x, y, down: true }));
        play_paced(audio, Duration::from_millis(300));
        assert!(engine.send_panel_input(PanelInput::Touch { x, y, down: false }));
        play_paced(audio, Duration::from_millis(1500));
    };
    // OSC1 tab, then the Pitch tab on the OSC1 page (LCD pixels).
    tap_pixel(&engine, &mut audio, 50, 226);
    tap_pixel(&engine, &mut audio, 20, 55);
    let before = latest(&engine).zones[0].osc1.pitch;

    // Knob 1 to its top end (value 127 shows +63 on the Pitch knob).
    assert!(engine.send_panel_input(PanelInput::Knob { knob: 0, value: 127 }));
    play_paced(&mut audio, Duration::from_secs(1));
    let turned = latest(&engine).zones[0].osc1.pitch;

    eprintln!("OSC1 pitch of zone 0: before {before}, knob 1 at 127 {turned}");
    assert_ne!(before, turned, "knob 1 did not change the OSC1 pitch");
}

/// Dragging a point of the ENVELOPE graph changes the envelope, as on the hardware (the sliders
/// only select on a touch). On the PATCH Edit TVA page the sustain point sits at (279, 157); a drag
/// down in 3 px steps every 30 ms, as the editor sends them, changes the Sustain of zone 0.
#[test]
fn xt_envelope_drag_changes_the_sustain_value() {
    let Some((engine, mut audio)) = start_xt("envdrag") else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let touch = |engine: &vxt_engine::EngineHandle, x: u16, y: u16, down: bool| {
        assert!(engine.send_panel_input(PanelInput::Touch { x, y, down }));
    };
    // TVA tab on the bottom row.
    touch(&engine, 225, 226, true);
    play_paced(&mut audio, Duration::from_millis(300));
    touch(&engine, 225, 226, false);
    play_paced(&mut audio, Duration::from_millis(1500));
    let before = latest(&engine).zones[0].tva_env.sustain;

    touch(&engine, 279, 157, true);
    play_paced(&mut audio, Duration::from_millis(60));
    for y in (160..=181).step_by(3) {
        touch(&engine, 279, y, true);
        play_paced(&mut audio, Duration::from_millis(30));
    }
    touch(&engine, 279, 181, false);
    play_paced(&mut audio, Duration::from_secs(1));
    let after = latest(&engine).zones[0].tva_env.sustain;

    eprintln!("TVA sustain of zone 0: before {before}, after the drag {after}");
    assert_ne!(before, after, "the envelope drag did not change Sustain");
}

#[test]
fn xt_native_synth_state_sysex_and_patch_browser() {
    use vxt_engine::synth_state::{addr_cosm, addr_env, dt1_nib2, dt1_nib4_biased, midi_select_patch};

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("native"), PathBuf::from);
    let mut engine = Engine::start(Config::new(zip, cache)).expect("spawn");
    let status = engine.wait_ready(Duration::from_secs(120));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");

    // 1. Catalog loads all 512 patches from NAND and factory PCM waves from xt_ram.
    let catalog = engine.synth_catalog().expect("synth catalog");
    assert_eq!(catalog.patches.len(), 512, "expected 512 patches in NAND catalog");
    for patch in &catalog.patches {
        assert!(!patch.name.trim().is_empty(), "patch names must be non-empty");
        assert_eq!(patch.name, patch.name.trim(), "patch names must be trimmed");
    }
    assert_ne!(catalog.patches[0].name, catalog.patches[131].name, "patch 1 and patch 132 should differ");
    eprintln!("boot patch name: {:?}, patch 132 name: {:?}", catalog.patches[0].name, catalog.patches[131].name);
    assert!(catalog.waves.len() >= 200, "expected >= 200 PCM waves, got {}", catalog.waves.len());

    // 2. Initial SynthState is available immediately at boot (even before audio starts).
    engine.set_state_publishing(true);
    let boot_state = engine.synth_state(0).expect("initial synth state");
    assert_eq!(boot_state.patch_num, 0);
    assert_eq!(boot_state.patch_name, catalog.patches[0].name, "boot patch name should match catalog entry 0");
    assert!(
        (50..=3000).contains(&boot_state.tempo_x10),
        "tempo_x10 out of plausible range: {}",
        boot_state.tempo_x10
    );
    assert_eq!(boot_state.zones[0].osc1.wave_num, 117);
    assert_eq!(boot_state.zones[0].cosm2.params[4], 33);

    // 3. Live SysEx DT1 parameter writes update SynthState cleanly while audio runs.
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    // Drain the 1-second preroll so the worker actively runs chunks in real time.
    play_paced(&mut audio, Duration::from_millis(1100));

    assert!(engine.send_midi_raw(dt1_nib4_biased(addr_cosm(0, true, 0x12), 110)));
    assert!(engine.send_midi_raw(dt1_nib2(addr_env(0, 0x9C), 42)));
    play_paced(&mut audio, Duration::from_millis(500));

    let after_edit = engine.synth_state(boot_state.generation).expect("updated synth state after DT1");
    assert_eq!(after_edit.zones[0].cosm2.params[4], 110, "COSM2 Cutoff should update via DT1");
    assert_eq!(after_edit.zones[0].tva_env.attack, 42, "TVA Attack should update via DT1");

    // 4. MIDI Bank Select + PC switches to patch 132 (bank LSB 1, PC 3).
    assert!(engine.send_midi_raw(midi_select_patch(131)));
    play_paced(&mut audio, Duration::from_millis(800));

    let after_patch = engine.synth_state(after_edit.generation).expect("updated synth state after PC");
    assert_eq!(after_patch.patch_num, 131);
    assert_eq!(after_patch.patch_name, catalog.patches[131].name, "patch 132 name should match catalog entry 131");
    assert_ne!(after_patch.patch_name, boot_state.patch_name, "patch change should alter the patch name");
}

/// A burst of host `SysEx` writes (sixteen zones, three parameters each) is sent at twice cable speed:
/// none is lost, and every written field reads back with its value.
#[test]
fn xt_vsynth_applies_a_burst_of_writes_back_to_back() {
    use vxt_engine::synth_state::{addr_zone, dt1_u7};

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("burst"), PathBuf::from);
    let mut engine = Engine::start(Config::new(zip, cache)).expect("spawn");
    engine.set_state_publishing(true);
    let status = engine.wait_ready(Duration::from_secs(120));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    play_paced(&mut audio, Duration::from_millis(1100));

    // Wait for the first synth state, then write: OSC1 level, OSC2 level and TVA pan of each zone.
    let wait = Instant::now();
    let boot = loop {
        if let Some(state) = engine.synth_state(0) {
            break state;
        }
        assert!(wait.elapsed() < Duration::from_secs(60), "no synth state after boot");
        play_paced(&mut audio, Duration::from_millis(100));
    };

    // Synthetic values only: derived from the zone number, distinct per field.
    let mut writes = Vec::new();
    for z in 0u8..16 {
        let v = 40 + z * 5;
        writes.push(dt1_u7(addr_zone(z, 0x1B), v));
        writes.push(dt1_u7(addr_zone(z, 0x1B + 0x34), v + 1));
        writes.push(dt1_u7(addr_zone(z, 0x0A), 20 + z * 5));
    }
    assert!(writes.len() >= 48, "expected at least 48 messages, got {}", writes.len());

    let started = Instant::now();
    for msg in &writes {
        assert!(engine.send_midi_raw(msg.clone()), "worker stopped");
    }
    // Counted from the send, so the burst shows at once, before the worker has taken any of it.
    assert!(engine.sysex_queued() > 0, "the burst is not counted right after sending");
    let deadline = Instant::now() + Duration::from_secs(120);
    let drained = loop {
        if engine.sysex_queued() == 0 {
            break started.elapsed();
        }
        assert!(Instant::now() < deadline, "the outbox never drained (queued {})", engine.sysex_queued());
        play_paced(&mut audio, Duration::from_millis(20));
    };
    play_paced(&mut audio, Duration::from_millis(500));
    eprintln!("burst of {} writes drained in {:.2?}; values checked 500 ms later", writes.len(), drained);

    let state = engine.synth_state(boot.generation).expect("updated synth state after the burst");
    for z in 0u8..16 {
        let zone = &state.zones[usize::from(z)];
        let v = 40 + z * 5;
        assert_eq!(zone.osc1.level, v, "zone {z} OSC1 level");
        assert_eq!(zone.osc2.level, v + 1, "zone {z} OSC2 level");
        assert_eq!(zone.tva_pan, 20 + z * 5, "zone {z} TVA pan");
    }
}

/// A burst that changes types as well as values, sent at twice cable speed, as a roll or an
/// UNDO sends it: the OSC, COSM, MOD and structure types of six zones and the MFX, chorus and reverb
/// types first, then the values of every zone. Every written field reads back with its value.
/// Synthetic indices only.
#[test]
fn xt_vsynth_applies_type_changes_and_values_back_to_back() {
    use vxt_engine::synth_state::{CHORUS_TYPES, COSM_TYPES, MFX_TYPES, MOD_TYPES, REVERB_TYPES, STRUCTURES, addr_cosm, addr_zone, dt1_u7};

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("types-burst"), PathBuf::from);
    let mut engine = Engine::start(Config::new(zip, cache)).expect("spawn");
    engine.set_state_publishing(true);
    let status = engine.wait_ready(Duration::from_secs(120));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    play_paced(&mut audio, Duration::from_millis(1100));
    let wait = Instant::now();
    let boot = loop {
        if let Some(state) = engine.synth_state(0) {
            break state;
        }
        assert!(wait.elapsed() < Duration::from_secs(60), "no synth state after boot");
        play_paced(&mut audio, Duration::from_millis(100));
    };

    // The type index for a list of `len` entries: a small value that the list has.
    let pick = |len: usize, i: usize| u8::try_from(i % len).expect("a type index fits in a byte");
    const TYPED_ZONES: u8 = 6;
    let mut writes = Vec::new();
    for z in 0..TYPED_ZONES {
        writes.push(dt1_u7(addr_zone(z, 0x12), z % 2));
        writes.push(dt1_u7(addr_zone(z, 0x12 + 0x34), 1 - z % 2));
        writes.push(dt1_u7(addr_cosm(z, false, 0x01), pick(COSM_TYPES.len(), usize::from(z) + 1)));
        writes.push(dt1_u7(addr_zone(z, 0x02), pick(MOD_TYPES.len(), usize::from(z))));
        writes.push(dt1_u7(addr_zone(z, 0x00), pick(STRUCTURES.len(), usize::from(z))));
    }
    writes.push(dt1_u7([0x10, 0x00, 0x02, 0x00], pick(MFX_TYPES.len(), 3)));
    writes.push(dt1_u7([0x10, 0x00, 0x04, 0x00], pick(CHORUS_TYPES.len(), 2)));
    writes.push(dt1_u7([0x10, 0x00, 0x06, 0x00], pick(REVERB_TYPES.len(), 1)));
    for z in 0u8..16 {
        let v = 40 + z * 5;
        writes.push(dt1_u7(addr_zone(z, 0x1B), v));
        writes.push(dt1_u7(addr_zone(z, 0x1B + 0x34), v + 1));
        writes.push(dt1_u7(addr_zone(z, 0x0A), 20 + z * 5));
    }

    let started = Instant::now();
    for msg in &writes {
        assert!(engine.send_midi_raw(msg.clone()), "worker stopped");
    }
    assert!(engine.sysex_queued() > 0, "the burst is not counted right after sending");
    let deadline = Instant::now() + Duration::from_secs(120);
    let drained = loop {
        if engine.sysex_queued() == 0 {
            break started.elapsed();
        }
        assert!(Instant::now() < deadline, "the outbox never drained (queued {})", engine.sysex_queued());
        play_paced(&mut audio, Duration::from_millis(20));
    };
    play_paced(&mut audio, Duration::from_millis(500));
    eprintln!("burst of {} writes with type changes drained in {:.2?}", writes.len(), drained);

    let state = engine.synth_state(boot.generation).expect("updated synth state after the burst");
    for z in 0..TYPED_ZONES {
        let zone = &state.zones[usize::from(z)];
        assert_eq!(zone.osc1.osc_type, z % 2, "zone {z} OSC1 type");
        assert_eq!(zone.osc2.osc_type, 1 - z % 2, "zone {z} OSC2 type");
        assert_eq!(zone.cosm1.cosm_type, pick(COSM_TYPES.len(), usize::from(z) + 1), "zone {z} COSM1 type");
        assert_eq!(zone.mod_type, pick(MOD_TYPES.len(), usize::from(z)), "zone {z} MOD type");
        assert_eq!(zone.structure, pick(STRUCTURES.len(), usize::from(z)), "zone {z} structure");
    }
    assert_eq!(state.mfx_type, pick(MFX_TYPES.len(), 3), "MFX type");
    assert_eq!(state.cho_type, pick(CHORUS_TYPES.len(), 2), "chorus type");
    assert_eq!(state.rev_type, pick(REVERB_TYPES.len(), 1), "reverb type");
    for z in 0u8..16 {
        let zone = &state.zones[usize::from(z)];
        let v = 40 + z * 5;
        assert_eq!(zone.osc1.level, v, "zone {z} OSC1 level");
        assert_eq!(zone.osc2.level, v + 1, "zone {z} OSC2 level");
        assert_eq!(zone.tva_pan, 20 + z * 5, "zone {z} TVA pan");
    }
}

/// One multi-byte DT1 per zone, each writing the eight leading zone-block fields at once: structure,
/// MOD switch, type, original level, attack, release, TVA switch and TVA level. Sent at
/// twice cable speed, every field of every zone reads back with its value. Synthetic values only.
#[test]
fn xt_vsynth_applies_multi_byte_block_writes() {
    use vxt_engine::synth_state::{MOD_TYPES, addr_zone, sysex_dt1};

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("multi-byte"), PathBuf::from);
    let mut engine = Engine::start(Config::new(zip, cache)).expect("spawn");
    engine.set_state_publishing(true);
    let status = engine.wait_ready(Duration::from_secs(120));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    play_paced(&mut audio, Duration::from_millis(1100));
    let wait = Instant::now();
    let boot = loop {
        if let Some(state) = engine.synth_state(0) {
            break state;
        }
        assert!(wait.elapsed() < Duration::from_secs(60), "no synth state after boot");
        play_paced(&mut audio, Duration::from_millis(100));
    };

    // Block offsets 0x00..=0x07 of zone `z`, in order. Each value is in range and differs per field.
    let mod_types = u8::try_from(MOD_TYPES.len()).expect("a few MOD types");
    let block = |z: u8| -> [u8; 8] {
        [z % 3, z % 2, z % mod_types, 20 + z * 4, 30 + z * 5, 50 + z * 3, 1, 60 + z * 4]
    };
    let writes: Vec<Vec<u8>> = (0u8..16).map(|z| sysex_dt1(addr_zone(z, 0x00), &block(z))).collect();

    let started = Instant::now();
    for msg in &writes {
        assert!(engine.send_midi_raw(msg.clone()), "worker stopped");
    }
    assert!(engine.sysex_queued() > 0, "the burst is not counted right after sending");
    let deadline = Instant::now() + Duration::from_secs(120);
    let drained = loop {
        if engine.sysex_queued() == 0 {
            break started.elapsed();
        }
        assert!(Instant::now() < deadline, "the outbox never drained (queued {})", engine.sysex_queued());
        play_paced(&mut audio, Duration::from_millis(20));
    };
    play_paced(&mut audio, Duration::from_millis(500));
    eprintln!("{} multi-byte block writes drained in {:.2?}", writes.len(), drained);

    let state = engine.synth_state(boot.generation).expect("updated synth state after the burst");
    for z in 0u8..16 {
        let zone = &state.zones[usize::from(z)];
        let v = block(z);
        assert_eq!(zone.structure, v[0], "zone {z} structure");
        assert_eq!(zone.mod_sw, v[1] != 0, "zone {z} MOD switch");
        assert_eq!(zone.mod_type, v[2], "zone {z} MOD type");
        assert_eq!(zone.mod_orig_lvl, v[3], "zone {z} MOD original level");
        assert_eq!(zone.mod_atk, v[4], "zone {z} MOD attack");
        assert_eq!(zone.mod_rel, v[5], "zone {z} MOD release");
        assert_eq!(zone.tva_sw, v[6] != 0, "zone {z} TVA switch");
        assert_eq!(zone.tva_level, v[7], "zone {z} TVA level");
    }
}

/// A fresh cache boots the V-Synth base, switches to VC-1 and caches the card snapshot only after
/// the card OS has replaced V-Synth. Ready means the switch succeeded; a missed tap would fail here.
/// Every Temporary Patch block of the synth state's `SysEx` image goes back to the V-Synth as `DT1`
/// messages built from the image's own bytes: one message per run of known bytes, each at most 128
/// bytes. Once they drain and 500 ms have played, the state reads back identical, so the image is a
/// faithful copy of what the firmware holds.
#[test]
fn xt_vsynth_sysex_image_writes_back_unchanged() {
    use vxt_engine::synth_state::sysex_dt1;

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("sysex-image"), PathBuf::from);
    let mut engine = Engine::start(Config::new(zip, cache)).expect("spawn");
    engine.set_state_publishing(true);
    let status = engine.wait_ready(Duration::from_mins(2));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    play_paced(&mut audio, Duration::from_millis(1100));
    let wait = Instant::now();
    let boot = loop {
        if let Some(state) = engine.synth_state(0) {
            break state;
        }
        assert!(wait.elapsed() < Duration::from_mins(1), "no synth state after boot");
        play_paced(&mut audio, Duration::from_millis(100));
    };

    // The Temporary Patch blocks: zone blocks, envelopes, LFOs and COSM blocks of 16 zones, then the
    // patch blocks. Each address is `10 00` followed by the block's third byte.
    let thirds: Vec<u8> = [0x00, 0x02, 0x04, 0x06]
        .into_iter()
        .chain((0u8..16).flat_map(|z| [0x10 + z, 0x20 + 2 * z, 0x21 + 2 * z, 0x40 + z, 0x50 + z, 0x60 + z]))
        .collect();
    let mut messages = Vec::new();
    let mut data_bytes = 0usize;
    for third in thirds {
        let prefix = [0x10, 0x00, third];
        let Some(block) = boot.sysex.block(prefix) else { continue };
        let mut offset = 0;
        while offset < block.len() {
            if block[offset].is_none() {
                offset += 1;
                continue;
            }
            let run = block[offset..].iter().take_while(|b| b.is_some()).count().min(128);
            let data: Vec<u8> = block[offset..offset + run].iter().copied().flatten().collect();
            let addr = [prefix[0], prefix[1], prefix[2], u8::try_from(offset).expect("offset fits a 7-bit address")];
            data_bytes += data.len();
            messages.push(sysex_dt1(addr, &data));
            offset += run;
        }
    }
    assert!(!messages.is_empty(), "the image holds no known bytes");
    eprintln!("writing back {} messages, {} data bytes", messages.len(), data_bytes);

    let started = Instant::now();
    for msg in &messages {
        assert!(engine.send_midi_raw(msg.clone()), "worker stopped");
    }
    let deadline = Instant::now() + Duration::from_mins(2);
    let drained = loop {
        if engine.sysex_queued() == 0 {
            break started.elapsed();
        }
        assert!(Instant::now() < deadline, "the outbox never drained (queued {})", engine.sysex_queued());
        play_paced(&mut audio, Duration::from_millis(20));
    };
    play_paced(&mut audio, Duration::from_millis(500));
    eprintln!("write-back drained in {drained:.2?}");

    let after = engine.synth_state(0).expect("synth state after the write-back");
    assert_eq!(*after.sysex, *boot.sysex, "the SysEx image changed after the write-back");
    assert!(after.same_params(&boot), "the synth parameters changed after the write-back");
}

#[test]
fn xt_vc1_card_boots_and_caches_its_snapshot() {
    use vxt_engine::CardMode;

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = scratch_dir("vc1-boot");
    std::fs::create_dir_all(&cache).expect("cache dir");
    let config = Config { card: CardMode::Vc1, ..Config::new(zip, cache.clone()) };
    let mut engine = Engine::start(config).expect("spawn");
    let status = engine.wait_ready(Duration::from_secs(600));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");

    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");
    play_paced(&mut audio, Duration::from_secs(1));
    assert!(!engine.has_synth_state(), "VC-1 is running, so V-Synth synth state must not be published");

    let cached: Vec<String> = std::fs::read_dir(&cache)
        .expect("read cache dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(
        cached.iter().any(|n| n.contains("-vc1-v") && n.ends_with(".snap")),
        "no VC-1 snapshot cached in {}: {cached:?}",
        cache.display()
    );
}

/// Pull audio at the real-time rate until the card image satisfies `ready` and is newer than `after`
/// (the generation the caller last saw). Returns `None` on timeout.
fn wait_card_image(
    engine: &vxt_engine::EngineHandle,
    audio: &mut AudioPort,
    after: u64,
    timeout: Duration,
    ready: impl Fn(&vxt_engine::CardImage) -> bool,
) -> Option<vxt_engine::CardImage> {
    let deadline = Instant::now() + timeout;
    loop {
        play_paced(audio, Duration::from_millis(250));
        if let Some(image) = engine.card_image(after)
            && ready(&image)
        {
            return Some(image);
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// Boot the VC-1 card, read its temporary area by SysEx, check the Upper Common tone name, then write
/// one byte with a DT1, request a dump and check the byte reads back.
#[test]
fn xt_vc1_card_image_reads_tone_name_and_reads_back_a_write() {
    use vxt_engine::card_sysex::{self, Model};
    use vxt_engine::CardMode;

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("vc1-image"), PathBuf::from);
    let config = Config { card: CardMode::Vc1, ..Config::new(zip, cache) };
    let mut engine = Engine::start(config).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_mins(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");

    // The start-up dump (seven RQ1s, paced) fills the temporary area a few hundred ms of play later.
    let image = wait_card_image(&engine, &mut audio, 0, Duration::from_mins(2), |img| img.is_complete())
        .expect("the VC-1 temporary area never arrived");
    let name = card_sysex::d50_name(image.bytes_at(128, 10).expect("Upper Common name bytes"));
    eprintln!("VC-1 Upper Common tone name: {name:?}");
    let waves = engine.synth_catalog().expect("catalog").vc1_waves.len();
    assert_eq!(waves, 128, "the card's PCM waves have names");
    assert!(name.chars().any(|c| c.is_ascii_alphabetic()), "tone name has no letters: {name:?}");

    // Upper Common byte 0 (the first tone name character): write a different code, then read it back.
    let model = Model::Vc1;
    let before = image.byte(128).expect("Upper Common byte 0");
    let written = if before == 0x1A { 0x01 } else { 0x1A };
    assert!(engine.send_midi_raw(card_sysex::dt1(model, model.address_of(128), &[written])));
    play_paced(&mut audio, Duration::from_secs(1));
    assert!(engine.request_card_dump(), "a VC-1 dump request must be accepted");
    let after = wait_card_image(&engine, &mut audio, image.generation, Duration::from_mins(1), |img| {
        img.byte(128) == Some(written)
    })
    .expect("the written byte did not read back in a new dump");
    eprintln!("VC-1 Upper Common byte 0: {before:#04x} -> written {written:#04x}, read back {:#04x}", after.byte(128).unwrap_or(0));
    assert_eq!(after.byte(128), Some(written));
}

/// Boot the VC-2 card, read its temporary area by SysEx (device 10H), check the patch name, then write
/// the Vocoder Formant Type (`05 0C`) with a DT1, request a dump and check the value reads back.
#[test]
fn xt_vc2_card_image_reads_patch_name_and_reads_back_a_write() {
    use vxt_engine::card_sysex::{self, Model};
    use vxt_engine::CardMode;

    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir("vc2-image"), PathBuf::from);
    let config = Config { card: CardMode::Vc2, ..Config::new(zip, cache) };
    let mut engine = Engine::start(config).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_mins(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");

    let image = wait_card_image(&engine, &mut audio, 0, Duration::from_mins(2), |img| img.is_complete())
        .expect("the VC-2 temporary area never arrived");
    let name = card_sysex::vc2_name(
        image
            .bytes_at(card_sysex::VC2_NAME_OFFSET, card_sysex::VC2_NAME_LEN)
            .expect("Common name bytes"),
    );
    eprintln!("VC-2 patch name: {name:?}");
    assert!(name.chars().any(|c| c.is_ascii_alphabetic()), "patch name has no letters: {name:?}");

    // Vocoder block (`05 00`) offset 12 is Formant Type (`05 0C`).
    let model = Model::Vc2;
    let formant = model.address_of(640 + 12);
    let before = image.byte(640 + 12).expect("Formant Type byte");
    let written = if before == 0x01 { 0x00 } else { 0x01 };
    assert!(engine.send_midi_raw(card_sysex::dt1(model, formant, &[written])));
    play_paced(&mut audio, Duration::from_secs(1));
    assert!(engine.request_card_dump(), "a VC-2 dump request must be accepted");
    let after = wait_card_image(&engine, &mut audio, image.generation, Duration::from_mins(1), |img| {
        img.byte(640 + 12) == Some(written)
    })
    .expect("the written Formant Type did not read back in a new dump");
    eprintln!("VC-2 Formant Type: {before:#04x} -> written {written:#04x}, read back {:#04x}", after.byte(640 + 12).unwrap_or(0xFF));
    assert_eq!(after.byte(640 + 12), Some(written));
}

/// Boot a card, wait for the start-up name requests, and check every stored patch name arrives.
fn card_reads_its_patch_names(card: vxt_engine::CardMode, name: &str, pull_audio: bool) {
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| scratch_dir(name), PathBuf::from);
    let config = Config { card, ..Config::new(zip, cache) };
    let mut engine = Engine::start(config).expect("spawn");
    let status = engine.wait_ready(Duration::from_mins(15));
    assert!(matches!(status, Status::Ready { .. }), "expected Ready, got {status:?}");
    let mut audio = engine.take_audio().expect("audio port");
    let gate = Instant::now();
    while !audio.is_ready() && gate.elapsed() < Duration::from_mins(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(audio.is_ready(), "audio port never became ready");

    // 7 dump requests and 64 name requests, about 35 ms apart, take about 2.5 s of play.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = None;
    while Instant::now() < deadline {
        if pull_audio {
            play_paced(&mut audio, Duration::from_millis(500));
        } else {
            std::thread::sleep(Duration::from_millis(500));
        }
        if let Some(names) = engine.card_patch_names(0) {
            let complete = names.is_complete();
            last = Some(names);
            if complete {
                break;
            }
        }
    }
    let names = last.expect("no patch name arrived at all");
    let got: Vec<_> = (0..names.len()).filter_map(|p| names.name(p).map(|n| format!("{p}:{n}"))).collect();
    eprintln!("{name}: {} of {} names: {got:?}", got.len(), names.len());
    assert!(names.is_complete(), "only {} of {} names arrived", got.len(), names.len());
}

#[test]
fn xt_vc1_card_reads_its_patch_names() {
    card_reads_its_patch_names(vxt_engine::CardMode::Vc1, "vc1-names", true);
}

#[test]
fn xt_vc2_card_reads_its_patch_names() {
    card_reads_its_patch_names(vxt_engine::CardMode::Vc2, "vc2-names", true);
}

/// A host that never pulls audio (a stopped engine, a suspended plugin): the names still arrive.
#[test]
fn xt_vc1_card_reads_its_patch_names_without_audio() {
    card_reads_its_patch_names(vxt_engine::CardMode::Vc1, "vc1-names-idle", false);
}

/// A host that pulls audio faster than the machine makes it (a slow computer, many instances, a
/// test that drains the port flat out) gets underruns, but its panel and MIDI messages are still
/// taken, and so the disk and flows still advance: the worker serves its queues between bursts of
/// production however far behind it is. Before, it served them only once the ring reached its
/// fill again, so a starved engine took none for as long as the underruns lasted.
#[test]
fn a_starved_engine_still_takes_panel_messages() {
    let Some((engine, mut audio)) = start_xt("starved") else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Drain the port as fast as it gives frames: no machine keeps up.
        scope.spawn(|| {
            let mut block = vec![[0.0f32; 2]; 4096];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = audio.pop_frames(&mut block);
            }
        });
        std::thread::sleep(Duration::from_millis(500));
        // Channel 1 volume: harmless, and counted in `sysex_queued` until it is on the wire.
        assert!(engine.send_midi_raw(vec![0xB0, 0x07, 100]));
        let sent = Instant::now();
        while engine.sysex_queued() > 0 && sent.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let waited = sent.elapsed();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(engine.sysex_queued(), 0, "the message was never taken while the engine was starved");
        assert!(waited < Duration::from_secs(1), "the message waited {waited:?}");
    });
}
