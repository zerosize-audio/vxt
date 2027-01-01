//! Saved-state tests: a state delta resumes exactly, and the engine saves and restores through it.
//!
//! Needs the user's V-Synth XT OS package, which is not in the repository. Set `VSYNTH_XT_ZIP` to
//! its path to run; without it the test prints a skip note and passes. `VSYNTH_XT_CACHE` may name
//! the boot-snapshot cache to use (default: a folder under the system temp directory, kept between
//! runs so only the first run boots, which takes about a minute).
//!
//! One test function runs the stages in order, because they share the cache and the snapshot file.
//! The tests of states saved around the OS's Disk screens are ignored (they run flows, and take a
//! minute or two): run them with `cargo test --release -p vxt-engine --test state -- --ignored
//! --nocapture --test-threads=1`.

#![allow(clippy::cast_precision_loss, reason = "sizes and timings are only printed")]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use machine::Machine;
use machine::dsp::DspEngine;
use machine::panel::Switch;
use vxt_engine::disk::{AudioFile, DiskTarget};
use vxt_engine::flow::{FlowReply, FlowRequest, FlowRunner};
use vxt_engine::screen::ScreenText;
use vxt_engine::synth_state;
use vxt_engine::{AudioPort, CardMode, Config, Engine, EngineHandle, Framebuffer, LoadMute, RestoreReport, StateError, Status};

/// CPU cycles per second of emulated time.
const CPU_HZ: u64 = machine::dsp::CPU_HZ;

/// One scripted input, applied the moment the machine reaches its cycle.
#[derive(Clone, Copy)]
enum Event {
    /// A MIDI message on the port the engine feeds (serial port 1).
    Midi([u8; 3], usize),
    /// Set analog channel `ch` to `value`, reported to the host on SCIF channel 2 as the panel does.
    Analog(u8, u16),
    /// Press and release a front-panel switch.
    Tap(Switch),
}

/// The engine's machine preparation, for a machine built in this test: idle skipping, the JIT
/// compiling on this thread (so results do not depend on timing), the native DSP and the audio
/// interrupt.
fn prepare(m: &mut Machine) {
    m.idle_skip = true;
    m.idle_profile = false;
    m.enable_jit().expect("JIT");
    m.set_jit_async(false).expect("JIT sync");
    m.board.dsp_enabled = true;
    m.board.dsp.set_engine(DspEngine::Native);
    m.board.irl_sources.clear();
    vxt_engine::setup::enable_audio(m, vxt_engine::setup::AUDIO_PERIOD_CYCLES);
    m.board.audio_capture.clear();
}

/// The engine's preparation of a machine rebuilt from a saved state (see `state::resume`): no audio
/// setup, which the saved state already holds.
fn resume(m: &mut Machine) {
    m.idle_skip = true;
    m.idle_profile = false;
    m.enable_jit().expect("JIT");
    m.set_jit_async(false).expect("JIT sync");
    m.board.dsp_enabled = true;
    m.board.dsp.set_engine(DspEngine::Native);
    m.board.dsp.set_capture_limit(usize::MAX);
}

fn apply(m: &mut Machine, event: Event) {
    match event {
        Event::Midi(bytes, len) => m.board.soc.serial_rx_push(1, &bytes[..len]),
        Event::Analog(ch, value) => {
            let report = m.board.panel.set_analog(ch, value);
            if !report.is_empty() {
                m.board.soc.serial_rx_push(2, &report);
            }
        }
        Event::Tap(switch) => m.tap_switch(switch),
    }
}

/// Run `m` to cycle `until`, applying each scheduled event at its cycle and collecting the DSP's
/// stereo output. The same loop shape as the engine's worker.
fn play(m: &mut Machine, until: u64, events: &mut VecDeque<(u64, Event)>, out: &mut Vec<[i32; 2]>) {
    while m.cycles < until {
        let next = events.front().map_or(until, |(at, _)| (*at).min(until));
        let before = m.cycles;
        if next > m.cycles {
            m.run_cycles(next);
        }
        let mut applied = false;
        while events.front().is_some_and(|(at, _)| *at <= m.cycles) {
            let (_, event) = events.pop_front().expect("an event is due");
            apply(m, event);
            applied = true;
        }
        assert!(m.cycles > before || applied, "the machine stopped advancing");
        out.extend(m.board.dsp.take_capture());
    }
}

/// The emulated display's pixels, read from the display chip through the default window.
fn display_pixels(m: &Machine) -> Vec<u32> {
    let fb = Framebuffer::default();
    let mut buf = vec![0u32; fb.pixels()];
    m.board.video.render(&mut buf, fb.width, fb.height, fb.base, fb.stride);
    buf
}

/// Schedule `events` at offsets from `origin` (in cycles).
fn schedule(origin: u64, list: &[(u64, Event)]) -> VecDeque<(u64, Event)> {
    list.iter().map(|(offset, event)| (origin + offset, *event)).collect()
}

/// Boot the package through the engine into `cache` if the snapshot is not there yet.
fn ensure_snapshot(zip: &Path, cache: &Path) -> PathBuf {
    let hash = vxt_engine::cache::hash_file(zip).expect("hash package");
    let snap = vxt_engine::cache::snapshot_path(cache, &hash);
    if vxt_engine::cache::load_snapshot(&snap, &hash).is_err() {
        let started = Instant::now();
        let engine = Engine::start(Config::new(zip, cache)).expect("spawn engine");
        let status = engine.wait_ready(Duration::from_hours(1));
        assert!(matches!(status, Status::Ready { .. }), "boot failed: {status:?}");
        eprintln!("boot to the play screen: {:.1} s", started.elapsed().as_secs_f64());
        drop(engine);
    }
    assert!(snap.is_file(), "no boot snapshot at {}", snap.display());
    snap
}

/// Pull audio at the real-time rate for `wall`, as a host does.
fn play_paced(audio: &mut AudioPort, wall: Duration) {
    let start = Instant::now();
    let mut block = [[0.0f32; 2]; 512];
    let mut pulled = 0u64;
    while start.elapsed() < wall {
        let _ = audio.pop_frames(&mut block);
        pulled += block.len() as u64;
        let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
    }
}

#[test]
#[allow(clippy::too_many_lines, reason = "the stages run in order and share their state")]
fn saved_state_resumes_exactly_and_the_engine_restores_it() {
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE")
        .map_or_else(|| std::env::temp_dir().join("vxt-state-test-cache"), PathBuf::from);
    let snap = ensure_snapshot(&zip, &cache);
    let package = vxt_engine::cache::hash_file(&zip).expect("hash package");

    // Stage 1: the same machine, run twice from the same base, must agree exactly after a save.
    let base = vxt_engine::cache::snapshot_payload(&snap, &package).expect("base payload");
    let mut original = vxt_engine::cache::load_snapshot(&snap, &package).expect("load boot snapshot");
    prepare(&mut original);
    let origin = original.cycles;
    let mut audio_original = Vec::new();

    let at_boot = original.state_delta(&base, &package);
    eprintln!("delta at the boot snapshot itself: {} bytes", at_boot.len());

    // Phase 1: a program change, then a few panel edits and a switch, then one second of play.
    let mut phase1 = schedule(
        origin,
        &[
            (0, Event::Midi([0xC0, 5, 0], 2)),
            (CPU_HZ / 5, Event::Analog(3, 700)),
            (CPU_HZ / 4, Event::Analog(7, 120)),
            (CPU_HZ / 3, Event::Tap(Switch::Num3)),
        ],
    );
    play(&mut original, origin + CPU_HZ, &mut phase1, &mut audio_original);

    let t_save = Instant::now();
    let payload = original.payload();
    let payload_time = t_save.elapsed();
    let t_delta = Instant::now();
    let saved = original.state_delta(&base, &package);
    let delta_time = t_delta.elapsed();
    eprintln!(
        "state: payload {:.1} MiB in {:.0} ms; delta {} bytes ({:.1} KiB) in {:.0} ms",
        payload.len() as f64 / 1_048_576.0,
        payload_time.as_secs_f64() * 1000.0,
        saved.len(),
        saved.len() as f64 / 1024.0,
        delta_time.as_secs_f64() * 1000.0,
    );
    let t_restore = Instant::now();
    let mut restored = Machine::from_delta(&base, &saved, &package).expect("apply delta");
    resume(&mut restored);
    eprintln!("restore (decode + prepare): {:.0} ms", t_restore.elapsed().as_secs_f64() * 1000.0);
    assert!(restored.payload() == payload, "the rebuilt state encodes differently from the saved one");

    // Phase 2: the same future input to both, compared sample for sample and on the display.
    let future = |at: u64| {
        vec![
            (at, Event::Midi([0x90, 60, 100], 3)),
            (at + CPU_HZ / 3, Event::Tap(Switch::Num5)),
            (at + CPU_HZ / 2, Event::Midi([0x80, 60, 0], 3)),
        ]
    };
    let now = original.cycles;
    let mut events_a = schedule(now, &future(0));
    let mut events_b = schedule(now, &future(0));
    let mut audio_a = Vec::new();
    let mut audio_b = Vec::new();
    play(&mut original, now + CPU_HZ, &mut events_a, &mut audio_a);
    play(&mut restored, now + CPU_HZ, &mut events_b, &mut audio_b);
    assert!(audio_a.len() > 40_000, "a second of audio, got {} frames", audio_a.len());
    assert!(audio_a == audio_b, "the next second of audio differs after the restore");
    assert!(display_pixels(&original) == display_pixels(&restored), "the display differs after the restore");
    assert!(original.payload() == restored.payload(), "the states differ after the second second");
    let nonzero = audio_a.iter().filter(|f| f[0] != 0 || f[1] != 0).count();
    eprintln!("resumed identically: {} frames compared, {} non-silent", audio_a.len(), nonzero);

    // Stage 2: the engine saves a delta while it plays, and a fresh engine restores it.
    let mut engine = Engine::start(Config::new(&zip, &cache)).expect("spawn engine");
    assert!(matches!(engine.wait_ready(Duration::from_hours(1)), Status::Ready { from_cache: true, .. }));
    let mut audio_port = engine.take_audio().expect("audio port");
    assert!(
        matches!(engine.restore_report(), RestoreReport::NotRequested),
        "no delta was given, so none was used"
    );
    audio_port.send_midi(audio_port.consumed(), &[0xC0, 5]);
    play_paced(&mut audio_port, Duration::from_millis(1500));
    let before_stats = engine.stats();
    eprintln!("fresh engine before the save: {} underrun frames in {} produced", before_stats.underrun_frames, before_stats.produced_frames);
    let t_request = Instant::now();
    let engine_delta = engine.request_state(Duration::from_secs(5)).expect("request state");
    eprintln!(
        "engine request_state: {} bytes ({:.1} KiB) in {:.0} ms, worker paused for the encoding",
        engine_delta.len(),
        engine_delta.len() as f64 / 1024.0,
        t_request.elapsed().as_secs_f64() * 1000.0
    );
    drop(audio_port);
    drop(engine);

    let mut tampered = engine_delta.clone();
    tampered[machine::delta::TAG_OFFSET] ^= 0x01; // first character of the package tag
    let mut config = Config::new(&zip, &cache);
    config.restore = Some(tampered);
    let other = Engine::start(config).expect("spawn engine");
    assert!(matches!(other.wait_ready(Duration::from_hours(1)), Status::Ready { .. }));
    match other.restore_report() {
        RestoreReport::Fresh(reason) => eprintln!("a saved state for another package is refused: {reason}"),
        report => panic!("a saved state for another package was used: {report:?}"),
    }
    drop(other);

    let mut config = Config::new(&zip, &cache);
    config.restore = Some(engine_delta.clone());
    let t_start = Instant::now();
    let restored_engine = Engine::start(config).expect("spawn engine");
    let status = restored_engine.wait_ready(Duration::from_hours(1));
    assert!(matches!(status, Status::Ready { from_cache: true, .. }), "restored engine: {status:?}");
    eprintln!("restored engine ready in {:.2} s", t_start.elapsed().as_secs_f64());
    assert_eq!(restored_engine.restore_report(), RestoreReport::Restored);
    drop(restored_engine);

    // An older build's plain snapshot of the same boot, in its own file name, in place of the sealed one:
    // the engine seals those exact bytes (adopts them) and the saved state still restores exactly.
    let original = vxt_engine::cache::load_snapshot(&snap, &package).expect("load boot snapshot");
    let original_bytes = original.snapshot_bytes().expect("snapshot bytes");
    let plain = vxt_engine::cache::plain_snapshot_path_for(&cache, &package, CardMode::VSynth);
    std::fs::remove_file(&snap).expect("remove the sealed snapshot");
    original.save_state(&plain).expect("write a plain snapshot");
    let mut config = Config::new(&zip, &cache);
    config.restore = Some(engine_delta.clone());
    let mut restored_engine = Engine::start(config).expect("spawn engine");
    assert!(matches!(restored_engine.wait_ready(Duration::from_hours(1)), Status::Ready { .. }));
    assert_eq!(restored_engine.restore_report(), RestoreReport::Restored, "a plain snapshot does not drop the saved state");
    assert!(!plain.exists(), "the plain snapshot is adopted: its file is gone");
    let adopted = vxt_engine::cache::load_snapshot(&snap, &package).expect("the adopted snapshot opens");
    assert_eq!(adopted.snapshot_bytes().expect("snapshot bytes"), original_bytes, "the sealed file holds the plain file's machine");
    let mut port = restored_engine.take_audio().expect("audio port");
    play_paced(&mut port, Duration::from_secs(1));
    let final_stats = restored_engine.stats();
    eprintln!(
        "restored engine: {} frames produced, {} underrun frames",
        final_stats.produced_frames, final_stats.underrun_frames
    );
    assert!(final_stats.produced_frames > 0, "the restored engine produces audio");
}

// ---------------------------------------------------------------------------------------------
// States and the OS's Disk screens
// ---------------------------------------------------------------------------------------------

/// Below this RMS a held note counts as silent (the OS on a Disk screen gives about 3e-6).
const SILENT: f64 = 1e-4;

/// The package and the cache, or `None` (with a skip note) without `VSYNTH_XT_ZIP`.
fn firmware() -> Option<(PathBuf, PathBuf, PathBuf, String)> {
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP to the V-Synth XT OS package to run this test");
        return None;
    };
    let cache = std::env::var_os("VSYNTH_XT_CACHE")
        .map_or_else(|| std::env::temp_dir().join("vxt-state-test-cache"), PathBuf::from);
    let snap = ensure_snapshot(&zip, &cache);
    let package = vxt_engine::cache::hash_file(&zip).expect("hash package");
    Some((zip, cache, snap, package))
}

/// A running engine with its audio port and its own load mute.
struct Live {
    engine: EngineHandle,
    port: AudioPort,
    mute: LoadMute,
}

fn start_live(mut config: Config) -> Live {
    let mute = LoadMute::new();
    config.load_mute = mute.clone();
    let mut engine = Engine::start(config).expect("spawn engine");
    let status = engine.wait_ready(Duration::from_hours(1));
    assert!(matches!(status, Status::Ready { .. }), "engine: {status:?}");
    let port = engine.take_audio().expect("audio port");
    Live { engine, port, mute }
}

/// Pull audio at the real-time rate for `wall` (as a host does) and return it.
fn pull(live: &mut Live, wall: Duration) -> Vec<[f32; 2]> {
    let start = Instant::now();
    let mut block = [[0.0f32; 2]; 512];
    let mut out = Vec::new();
    let mut pulled = 0u64;
    while start.elapsed() < wall {
        let _ = live.port.pop_frames(&mut block);
        out.extend_from_slice(&block);
        pulled += block.len() as u64;
        let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
    }
    out
}

fn rms_f32(frames: &[[f32; 2]]) -> f64 {
    let sum: f64 = frames.iter().map(|f| f64::from(f[0]).powi(2)).sum();
    (sum / frames.len().max(1) as f64).sqrt()
}

fn rms_i32(frames: &[[i32; 2]]) -> f64 {
    let sum: f64 = frames.iter().map(|f| (f64::from(f[0]) / 2_147_483_648.0).powi(2)).sum();
    (sum / frames.len().max(1) as f64).sqrt()
}

/// Pull audio until the engine plays: its port has prerolled and the load mute is released.
fn settle(live: &mut Live) {
    let start = Instant::now();
    while !live.port.is_ready() || live.mute.is_held() {
        assert!(start.elapsed() < Duration::from_mins(2), "the engine never got ready to play");
        let _ = pull(live, Duration::from_millis(100));
    }
}

/// Hold middle C for 2 s on the engine and return the RMS while it is held.
fn engine_note(live: &mut Live) -> f64 {
    let at = live.port.consumed();
    assert!(live.port.send_midi(at, &[0x90, 60, 100]));
    let held = pull(live, Duration::from_secs(2));
    let at = live.port.consumed();
    assert!(live.port.send_midi(at, &[0x80, 60, 0]));
    let _ = pull(live, Duration::from_millis(300));
    rms_f32(&held)
}

/// Run `m` for `cycles`, its audio dropped.
fn run_for(m: &mut Machine, cycles: u64) {
    let until = m.cycles + cycles;
    play(m, until, &mut VecDeque::new(), &mut Vec::new());
}

/// Hold middle C for 2 s on a machine and return the RMS of its last second.
fn machine_note(m: &mut Machine) -> f64 {
    let mut out = Vec::new();
    m.board.soc.serial_rx_push(1, &[0x90, 60, 100]);
    play(m, m.cycles + 2 * CPU_HZ, &mut VecDeque::new(), &mut out);
    m.board.soc.serial_rx_push(1, &[0x80, 60, 0]);
    rms_i32(&out[out.len().saturating_sub(44_100)..])
}

/// One second of a 440 Hz sine as a mono 16-bit WAV.
fn sine_wav() -> Vec<u8> {
    let rate = 44_100u32;
    let samples: Vec<i32> = (0..rate)
        .map(|i| {
            let v = (2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / f64::from(rate)).sin() * 0.5;
            #[allow(clippy::cast_possible_truncation, reason = "a sample in range")]
            let s = (v * 2_147_483_647.0) as i32;
            s & !0xFF
        })
        .collect();
    vxt_engine::wavefile::encode_wav(&vxt_engine::wavefile::Audio { rate, channels: 1, bits: 16, samples })
}

/// While a flow drives the OS through its Disk screens the engine gives no state (it answers busy
/// at once); once the flow has ended it does, and that state restores audible with the imported
/// sample in sample RAM and in the edit buffer.
#[test]
#[ignore = "runs a flow on the user's OS package; see the module docs"]
fn no_state_is_taken_during_a_flow_and_the_one_after_it_restores_audible() {
    let Some((zip, cache, snap, package)) = firmware() else { return };
    let mut live = start_live(Config::new(&zip, &cache));
    let _ = pull(&mut live, Duration::from_secs(1));
    let files = vec![AudioFile { name: "Saved.wav".into(), bytes: sine_wav() }];
    assert!(live.engine.run_flow(FlowRequest::ImportSamples(files)));

    let started = Instant::now();
    let mut busy_answers = 0;
    let result = loop {
        let _ = pull(&mut live, Duration::from_millis(250));
        if let Some(result) = live.engine.take_flow_result() {
            break result;
        }
        assert!(started.elapsed() < Duration::from_mins(3), "the import did not end");
        let asked = Instant::now();
        match live.engine.request_state(Duration::from_secs(5)) {
            Err(StateError::Busy) => {
                assert!(asked.elapsed() < Duration::from_secs(1), "a busy answer took {:?}", asked.elapsed());
                busy_answers += 1;
            }
            // Before the worker has taken the flow from its queue the OS is still on PATCH PLAY, and
            // after the flow's end it is there again; in between no state may be given.
            Ok(_) => assert!(
                busy_answers == 0 || !live.engine.flow_busy(),
                "a state was given while the flow ran ({busy_answers} busy answers before, {:?} in)",
                started.elapsed()
            ),
            Err(e) => panic!("state request during the flow: {e}"),
        }
    };
    let Ok(FlowReply::Imported(waves)) = result else { panic!("import: {result:?}") };
    let number = waves[0].number;
    eprintln!("import of wave {number} answered busy to {busy_answers} state requests while it ran");
    assert!(busy_answers >= 5, "only {busy_answers} requests were asked while the flow ran");

    // Zone 0 OSC 1 of the edit buffer plays the imported wave, as the editor's wave picker sets it.
    assert!(live.engine.send_midi_raw(synth_state::dt1_u7(synth_state::addr_zone(0, 0x12), 1)));
    let _ = pull(&mut live, Duration::from_millis(200));
    assert!(live.engine.send_midi_raw(synth_state::dt1_nib4_u16(synth_state::addr_zone(0, 0x28), number)));
    let _ = pull(&mut live, Duration::from_millis(500));
    let before = engine_note(&mut live);
    let saved = live.engine.request_state(Duration::from_secs(10)).expect("a state once the flow has ended");
    drop(live);

    let base = vxt_engine::cache::snapshot_payload(&snap, &package).expect("base payload");
    let m = Machine::from_delta(&base, &saved, &package).expect("decode the saved state");
    assert!(
        synth_state::user_samples(&m.board.sdram).iter().any(|w| w.number == number),
        "the imported wave {number} is in the saved sample RAM"
    );

    let mut config = Config::new(&zip, &cache);
    config.restore = Some(saved);
    let mut live = start_live(config);
    assert_eq!(live.engine.restore_report(), RestoreReport::Restored);
    settle(&mut live);
    assert!(!live.engine.flow_busy(), "a state saved on PATCH PLAY is left as it is");
    let state = live.engine.synth_state(0).expect("the V-Synth OS runs");
    assert_eq!(state.zones[0].osc1.wave_num, number, "the edit buffer still plays the imported wave");
    let level = engine_note(&mut live);
    eprintln!("note on the imported wave: rms {before:.6} before the save, {level:.6} after the restore");
    assert!(level > SILENT, "the restored state is silent (rms {level:.6})");
}

/// A machine as the engine prepares a restored one, from `delta` on `base`.
fn restored_machine(base: &[u8], delta: &[u8], package: &str) -> Machine {
    let mut m = Machine::from_delta(base, delta, package).expect("apply delta");
    resume(&mut m);
    for channel in 0..16u8 {
        m.board.soc.serial_rx_push(1, &[0xB0 | channel, 123, 0]);
    }
    m
}

/// Run `request` on `m` as the worker does, until `at(screen)` says so; return the state then
/// (captured at the machine, as older builds let the engine save during a flow).
fn capture_during(m: &mut Machine, request: FlowRequest, base: &[u8], package: &str, at: impl Fn(&ScreenText) -> bool) -> Vec<u8> {
    let mut flows = FlowRunner::new();
    flows.submit(DiskTarget::internal(), request);
    let start = m.cycles;
    loop {
        assert!(flows.poll(m).is_none(), "the flow ended before the point to save at");
        if at(flows.screen()) {
            return m.state_delta(base, package);
        }
        assert!(m.cycles - start < 120 * CPU_HZ, "the flow never reached the point to save at");
        let next = m.cycles + 240_000;
        m.run_cycles(next);
        let _ = m.board.dsp.take_capture();
    }
}

/// A state saved on one of the OS's DISK screens (idle on the Import Files browser, and in the
/// middle of Load Project) restores silent on its own; the engine finds it there after the
/// restore, takes the OS back to PATCH PLAY under the load mute, gives no state until it is there,
/// and the note plays. The patch and its edit buffer are the ones saved.
#[test]
#[ignore = "runs flows on the user's OS package; see the module docs"]
fn a_state_saved_on_a_disk_screen_comes_back_to_patch_play() {
    let Some((zip, cache, snap, package)) = firmware() else { return };
    let base = vxt_engine::cache::snapshot_payload(&snap, &package).expect("base payload");
    let fresh = || {
        let mut m = vxt_engine::cache::load_snapshot(&snap, &package).expect("load boot snapshot");
        prepare(&mut m);
        run_for(&mut m, CPU_HZ / 2);
        m
    };
    let mut cases = Vec::new();
    // Idle on DISK Import Files, the file browser open.
    let mut m = fresh();
    let files = vec![AudioFile { name: "OnDisk.wav".into(), bytes: sine_wav() }];
    let on_browser = capture_during(&mut m, FlowRequest::ImportSamples(files), &base, &package, |s| {
        s.title() == Some("DISK Import Files") && s.dialog_title().is_none() && s.counter().is_some()
    });
    cases.push(("Import Files browser", on_browser));
    // In the middle of Load Project: the OS reads the patches, drawing each file's name.
    let mut m = fresh();
    let loading = capture_during(&mut m, FlowRequest::LoadProject { files: Vec::new(), discard_unsaved: true }, &base, &package, |s| {
        s.items().iter().any(|t| std::path::Path::new(t.text.trim_end()).extension().is_some_and(|e| e.eq_ignore_ascii_case("p00")))
    });
    cases.push(("Load Project processing", loading));

    for (label, saved) in cases {
        let mut m = restored_machine(&base, &saved, &package);
        run_for(&mut m, CPU_HZ);
        let unhealed = machine_note(&mut m);
        eprintln!("[{label}] the saved state on its own: note rms {unhealed:.6}");
        assert!(unhealed < SILENT, "[{label}] the case does not reproduce the silence");
        let saved_os = synth_state::SynthState::read_from_machine(&Machine::from_delta(&base, &saved, &package).expect("decode"))
            .map(|s| s.patch_num);
        let saved_edit = synth_state::edit_buffer(&Machine::from_delta(&base, &saved, &package).expect("decode").board.xt_ram);

        let mut config = Config::new(&zip, &cache);
        config.restore = Some(saved);
        let started = Instant::now();
        let mut live = start_live(config);
        assert_eq!(live.engine.restore_report(), RestoreReport::Restored);
        let mut busy_answers = 0;
        // The look at where the OS is runs beside the worker's start; the way back follows it.
        while !live.engine.flow_busy() {
            let _ = live.engine.request_state(Duration::from_secs(5)).expect_err("no state before the look has ended");
            let _ = pull(&mut live, Duration::from_millis(100));
            assert!(started.elapsed() < Duration::from_mins(1), "[{label}] the way back to PATCH PLAY never started");
        }
        while live.engine.flow_busy() {
            assert!(live.mute.is_held(), "[{label}] the load mute holds while the OS leaves the DISK screen");
            match live.engine.request_state(Duration::from_secs(5)) {
                Err(StateError::Busy) => busy_answers += 1,
                Ok(_) => assert!(!live.engine.flow_busy(), "[{label}] a state was given on the DISK screen"),
                Err(e) => panic!("[{label}] state request: {e}"),
            }
            let _ = pull(&mut live, Duration::from_millis(250));
            assert!(started.elapsed() < Duration::from_mins(3), "[{label}] the OS did not leave the DISK screen");
        }
        settle(&mut live);
        let level = engine_note(&mut live);
        let after = live.engine.request_state(Duration::from_secs(10)).expect("a state once on PATCH PLAY");
        let m = Machine::from_delta(&base, &after, &package).expect("decode");
        let os = synth_state::SynthState::read_from_machine(&m).map(|s| s.patch_num);
        let edit = synth_state::edit_buffer(&m.board.xt_ram);
        eprintln!(
            "[{label}] restored and back on PATCH PLAY after {:.1} s ({busy_answers} state requests answered busy): note rms {level:.6}; \
             patch {saved_os:?} -> {os:?}; edit buffer kept {}",
            started.elapsed().as_secs_f64(),
            saved_edit == edit
        );
        assert!(level > SILENT, "[{label}] still silent after the restore (rms {level:.6})");
        assert_eq!(os, saved_os, "[{label}] the patch is the one saved");
        if label == "Import Files browser" {
            assert_eq!(edit, saved_edit, "[{label}] the edit buffer is the one saved");
        }
        // The state taken now restores audible on its own (PATCH PLAY: nothing to leave).
        let mut m = restored_machine(&base, &after, &package);
        run_for(&mut m, CPU_HZ);
        let again = machine_note(&mut m);
        assert!(again > SILENT, "[{label}] the state taken after the way back is silent (rms {again:.6})");
    }
}

/// The work part a state request reads at the same pause as the state: the one slot written since
/// the boot and no other, the edit buffer as the state holds it (edited, so the project is not
/// saved), the selected patch and the samples. While a flow runs the request answers busy at once,
/// like a plain state request.
#[test]
#[ignore = "runs a flow on the user's OS package; see the module docs"]
fn work_part_lists_the_written_slot_and_the_edit() {
    let Some((zip, cache, snap, package)) = firmware() else { return };
    let boot = vxt_engine::cache::load_snapshot(&snap, &package).expect("load boot snapshot");
    let factory_18 = synth_state::user_slot(&boot.board.xt_ram, 18).expect("slot 18");
    assert_ne!(synth_state::user_slot(&boot.board.xt_ram, 17), Some(factory_18), "slots 17 and 18 differ at the boot");
    drop(boot);

    let mut live = start_live(Config::new(&zip, &cache));
    settle(&mut live);
    // Slot 17 gets patch 18's body: a valid patch that differs from 17's. The load selects slot 17.
    let body = vxt_engine::p00::ram_to_file(&factory_18).to_vec();
    assert!(live.engine.load_patches(vec![vxt_engine::p00::PatchFile { slot: 17, body }]));
    let started = Instant::now();
    let loaded = loop {
        let _ = pull(&mut live, Duration::from_millis(100));
        if let Some(result) = live.engine.take_patch_load() {
            break result;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "the patch load did not end");
    };
    assert_eq!(loaded, vxt_engine::p00::PatchLoadResult::Loaded(1));
    let _ = pull(&mut live, Duration::from_millis(500));
    // An edit of the edit buffer (zone 0's TVA level), as the editor sends it.
    assert!(live.engine.send_midi_raw(synth_state::dt1_u7(synth_state::addr_zone(0, 0x07), 50)));
    let _ = pull(&mut live, Duration::from_millis(500));

    let requester = live.engine.state_requester();
    let (saved, timing, part) = requester.request_work(Duration::from_secs(10)).expect("a state and its work part");
    let part = part.expect("the V-Synth OS runs with a known patch layout");
    eprintln!(
        "request_work: encode {:.1} ms, wait {:.1} ms, delta {:.1} ms, work part {:.1} ms; slots {:?}, patch {}, edited {}, saved {}, samples {:?}",
        timing.encode.as_secs_f64() * 1000.0,
        timing.wait.as_secs_f64() * 1000.0,
        timing.delta.as_secs_f64() * 1000.0,
        timing.work.as_secs_f64() * 1000.0,
        part.slots.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        part.current_patch,
        part.edited,
        part.project_saved,
        part.samples
    );
    let base = vxt_engine::cache::snapshot_payload(&snap, &package).expect("base payload");
    let m = Machine::from_delta(&base, &saved, &package).expect("decode the saved state");
    let edit = synth_state::edit_buffer(&m.board.xt_ram).expect("edit buffer");
    assert_eq!(part.slots.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [17], "only the written slot differs from the boot");
    assert!(part.slots[0].1 == factory_18, "the slot holds the written body");
    assert!(part.edit_buffer == edit, "the edit buffer is the one in the state");
    assert!(part.edit_buffer != factory_18, "the edit buffer holds the edit");
    assert!(part.edited && edit[0] == 1, "the edit buffer is marked edited");
    assert_eq!(part.current_patch, 17, "the selected patch");
    assert_eq!(part.current_patch, synth_state::SynthState::read_from_machine(&m).expect("OS state").patch_num);
    assert_eq!(part.samples, synth_state::user_samples(&m.board.sdram), "the samples of the state");
    assert!(!part.project_saved, "an edited patch is not saved");

    // While a flow runs: busy at once, as for a plain state request.
    let files = vec![AudioFile { name: "Work.wav".into(), bytes: sine_wav() }];
    assert!(live.engine.run_flow(FlowRequest::ImportSamples(files)));
    let started = Instant::now();
    let mut busy_answers = 0;
    let result = loop {
        let _ = pull(&mut live, Duration::from_millis(250));
        if let Some(result) = live.engine.take_flow_result() {
            break result;
        }
        assert!(started.elapsed() < Duration::from_mins(3), "the import did not end");
        let asked = Instant::now();
        match requester.request_work(Duration::from_secs(5)) {
            Err(StateError::Busy) => {
                assert!(asked.elapsed() < Duration::from_secs(1), "a busy answer took {:?}", asked.elapsed());
                busy_answers += 1;
            }
            Ok(_) => assert!(busy_answers == 0 || !live.engine.flow_busy(), "a work part was given while the flow ran"),
            Err(e) => panic!("work request during the flow: {e}"),
        }
    };
    let Ok(FlowReply::Imported(waves)) = result else { panic!("import: {result:?}") };
    let number = waves[0].number;
    assert!(busy_answers >= 5, "only {busy_answers} requests were asked while the flow ran");
    let (_, _, part) = requester.request_work(Duration::from_secs(10)).expect("a state once the flow has ended");
    let part = part.expect("the V-Synth OS runs");
    eprintln!("after the import of {number} ({busy_answers} busy answers): samples {:?}", part.samples);
    assert!(part.samples.iter().any(|s| s.number == number && s.edited), "the imported sample, unsaved");
    assert!(!part.project_saved);
}
