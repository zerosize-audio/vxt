//! Modulation of the voices from outside ([`machine::voice_mod`]) against Roland's own OS, in exact timing.
//!
//! Skipped unless `VSYNTH_XT_ZIP` names the OS package and `VSYNTH_XT_CACHE` a cache directory that the engine
//! has booted it into. Run with `--release`.
#![allow(clippy::cast_precision_loss, reason = "short signals")]

use std::path::PathBuf;

use machine::dsp::{CPU_HZ, SAMPLE_RATE};
use machine::voice_mod::{self, FAST, Fast, MATRIX, OSC_DELAY};
use machine::{Machine, hd_gfx};
use vxt_engine::synth_state::{self as ss, MatrixField, SynthState};
use vxt_engine::{Options, cache, setup};

/// Frames per chunk, about what the engine runs at a time.
const CHUNK: usize = 37;

fn machine() -> Option<Machine> {
    let (Some(zip), Some(dir)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
        eprintln!("skipped: VSYNTH_XT_ZIP or VSYNTH_XT_CACHE is unset");
        return None;
    };
    let hash = cache::hash_file(&PathBuf::from(zip)).expect("the package");
    let snapshot = cache::snapshot_path(&PathBuf::from(dir), &hash);
    let mut m = cache::load_snapshot(&snapshot, &hash).expect("a booted machine in the cache");
    m.idle_skip = true;
    m.set_block_timing(false);
    jit(&mut m);
    m.board.dsp_enabled = true;
    m.board.irl_sources.clear();
    setup::enable_audio(&mut m, Options::default().audio_period);
    run(&mut m, 0.1);
    Some(m)
}

fn jit(m: &mut Machine) {
    m.enable_jit().expect("the JIT starts");
    m.jit.as_deref_mut().expect("just enabled").set_hot_after(8);
}

fn copy(m: &Machine) -> Machine {
    let mut copy = m.fork().expect("a copy");
    jit(&mut copy);
    copy.board.dsp.set_capture_limit(usize::MAX);
    copy
}

fn run(m: &mut Machine, seconds: f64) -> Vec<[i32; 2]> {
    let end = m.cycles + (seconds * CPU_HZ as f64) as u64;
    while m.cycles < end {
        m.run_cycles(end);
    }
    m.board.dsp.take_capture()
}

fn send(m: &mut Machine, bytes: &[u8]) {
    m.board.soc.serial_rx_push(1, bytes);
}

fn set(m: &mut Machine, bytes: &[u8]) {
    send(m, bytes);
    run(m, 0.004);
}

fn patch(m: &Machine, number: u16) -> Machine {
    let mut m = copy(m);
    send(&mut m, &ss::midi_select_patch(number));
    run(&mut m, 0.9);
    m
}

/// A square and a saw, a TVF in each COSM, and no matrix slots.
fn plain(m: &Machine) -> Machine {
    let mut m = patch(m, 0);
    for slot in 0..8 {
        for (field, value) in [(MatrixField::Source, 0), (MatrixField::Dest1, 0), (MatrixField::Dest2, 0)] {
            set(&mut m, &ss::dt1_u7(ss::addr_patch_common(ss::matrix_pid(slot, field)), value));
        }
    }
    // OSC 1: analog square. OSC 2: analog saw.
    for (at, value) in [(0x11, 1), (0x12, 0), (0x1e, 1), (0x45, 1), (0x46, 0), (0x52, 0), (0x00, 0), (0x01, 0), (0x0e, 60), (0x0f, 60)] {
        set(&mut m, &ss::dt1_u7(ss::addr_zone(0, at), value));
    }
    for second in [false, true] {
        set(&mut m, &ss::dt1_u7(ss::addr_cosm(0, second, 0), 1));
        set(&mut m, &ss::dt1_u7(ss::addr_cosm(0, second, 1), 10));
        set(&mut m, &ss::dt1_nib4_biased(ss::addr_cosm(0, second, 2 + 4 * 4), 80));
        set(&mut m, &ss::dt1_nib4_biased(ss::addr_cosm(0, second, 2 + 4), 40));
    }
    m
}

/// [`plain`], with every envelope and effect in use, so that every destination matters.
fn busy(m: &Machine) -> Machine {
    let mut m = plain(m);
    // Levels with room above them, and depth for the envelopes of pitch, pulse width and fat.
    for osc in [0x00, 0x34] {
        set(&mut m, &ss::dt1_u7(ss::addr_zone(0, 0x1b + osc), 90));
        for env in [0x17, 0x23, 0x27] {
            set(&mut m, &ss::dt1_biased(ss::addr_zone(0, env + osc), 30, 64));
        }
    }
    for env in 0..13 {
        for (at, value) in [(0, 10), (2, 40), (5, 45)] {
            set(&mut m, &ss::dt1_nib2(ss::addr_env(0, 13 * env + at), value));
        }
        set(&mut m, &ss::dt1_u7(ss::addr_env(0, 13 * env + 4), 60));
    }
    set(&mut m, &ss::dt1_u7(ss::addr_zone(0, 0x07), 100));
    // The three effects, a tape echo first, and what the zone sends to them.
    for (unit, kind, switch) in [(0x02, 10, 0x1d), (0x04, 1, 0x1e), (0x06, 1, 0x1f)] {
        set(&mut m, &ss::dt1_u7([0x10, 0x00, unit, 0x00], kind));
        set(&mut m, &ss::dt1_u7([0x10, 0x00, unit, 0x01], 127));
        set(&mut m, &ss::dt1_u7([0x10, 0x00, 0x00, switch], 1));
    }
    for send in [0x0d, 0x0e, 0x0f] {
        set(&mut m, &ss::dt1_u7(ss::addr_zone(0, send), 80));
    }
    for second in [false, true] {
        for env in [3, 7] {
            set(&mut m, &ss::dt1_nib4_biased(ss::addr_cosm(0, second, 2 + 4 * env), 30));
        }
    }
    m
}

fn note(m: &mut Machine, key: u8, on: bool) {
    send(m, &[if on { 0x90 } else { 0x80 }, key, 100]);
}

/// Plays `frames` frames in chunks. `offset(frame)` goes to `dest`.
fn play(m: &mut Machine, dest: Option<Fast>, frames: usize, offset: impl Fn(usize) -> f32) -> Vec<[i32; 2]> {
    let mut out = Vec::new();
    let start = m.cycles;
    for at in (0..frames).step_by(CHUNK) {
        let now = m.cycles;
        let v = m.voice_mod_mut().expect("on");
        v.begin(voice_mod::frame_at(now), CHUNK);
        if let Some(dest) = dest {
            v.route(dest, &std::array::from_fn::<_, CHUNK, _>(|i| offset(at + i)));
        }
        let end = start + ((at + CHUNK) as u64 * CPU_HZ).div_ceil(SAMPLE_RATE);
        while m.cycles < end {
            m.run_cycles(end);
        }
        out.append(&mut m.board.dsp.take_capture());
    }
    out
}

fn difference(a: &[[i32; 2]], b: &[[i32; 2]]) -> f64 {
    let square = |x: f64| x * x;
    let (mut wrong, mut all) = (0.0, 0.0);
    for (a, b) in a.iter().flatten().zip(b.iter().flatten()) {
        wrong += square(f64::from(*a) - f64::from(*b));
        all += square(f64::from(*a));
    }
    (wrong / f64::max(all, 1.0)).sqrt()
}

/// With nothing routed, neither the sound nor one byte of the machine is different, with both oscillators
/// recorded too, and together with the HD editor's hooks.
#[test]
fn unrouted_nothing_changes() {
    let Some(m) = machine() else { return };
    assert!(voice_mod::is_supported(&m.board), "OS 2.02");
    drop(m);
    // A machine cannot be shared by threads, so each makes its own.
    std::thread::scope(|s| {
        for number in [0, 39, 199, 359] {
            s.spawn(move || {
                let base = patch(&machine().expect("as above"), number);
                let play = |hook: bool| {
                    let mut m = copy(&base);
                    m.set_voice_mod(hook);
                    m.set_hd_recording(hook);
                    if let Some(v) = m.voice_mod_mut() {
                        v.record(0, true);
                        v.record(1, true);
                    }
                    let mut out = Vec::new();
                    for key in [48, 55, 64] {
                        note(&mut m, key, true);
                        out.append(&mut run(&mut m, 0.2));
                    }
                    note(&mut m, 48, false);
                    send(&mut m, &[0xb0, 1, 90]);
                    out.append(&mut run(&mut m, 0.3));
                    (out, m.state_bytes())
                };
                let (without, with) = (play(false), play(true));
                assert!(without.0.iter().any(|f| f[0] != 0), "patch {number} sounds");
                assert!(without.0 == with.0, "patch {number}: the sound");
                assert!(without.1 == with.1, "patch {number}: the machine");
            });
        }
    });
}

/// Each fast destination moves the sound, and leaves neither the patch nor the voice's memory changed.
#[test]
fn every_fast_destination_works_and_leaves_no_trace() {
    if machine().is_none() {
        return;
    }
    std::thread::scope(|s| {
        for part in Fast::ALL.chunks(FAST.div_ceil(4)) {
            s.spawn(move || {
                let mut base = busy(&machine().expect("as above"));
                note(&mut base, 60, true);
                run(&mut base, 0.2);
                let zones = SynthState::read_from_machine(&base).map(|s| s.zones);
                let start = |dest: Option<Fast>, depth: f32| {
                    let mut m = copy(&base);
                    m.set_voice_mod(true);
                    let out = play(&mut m, dest, 4410, |_| depth);
                    m.settle_voice_mod();
                    (out, m)
                };
                let (plain, _) = start(None, 0.0);
                for dest in part {
                    let depth = match dest {
                        Fast::Cutoff(_) => -2.0,
                        // At 0 in this patch.
                        Fast::Fat(_) => 0.4,
                        _ => -0.6,
                    };
                    let (moved, mut m) = start(Some(*dest), depth);
                    let changed = difference(&plain, &moved);
                    eprintln!("{dest:?}: {changed:.4}");
                    assert!(changed > 0.005, "{dest:?} does something: {changed}");
                    assert!(SynthState::read_from_machine(&m).map(|s| s.zones) == zones, "{dest:?}: the patch");
                    assert!(start(Some(*dest), 0.0).0 == plain, "{dest:?}: an offset of 0 is no offset");
                    let rest = play(&mut m, None, 2205, |_| 0.0);
                    assert!(rest.iter().any(|f| f[0].unsigned_abs() > 1 << 16), "{dest:?}: the voice plays on");
                }
            });
        }
    });
}

/// The Dynamic TVF is another module, which goes further.
#[test]
fn the_dynamic_filter_follows_too() {
    let Some(m) = machine() else { return };
    let mut base = plain(&m);
    let dynamic = ss::COSM_TYPES.iter().position(|name| *name == "Dynamic TVF").expect("the filter is in the list");
    set(&mut base, &ss::dt1_u7(ss::addr_cosm(0, false, 1), u8::try_from(dynamic).expect("a small number")));
    note(&mut base, 60, true);
    run(&mut base, 0.2);
    let start = |dest, depth: f32| {
        let mut m = copy(&base);
        m.set_voice_mod(true);
        play(&mut m, dest, 4410, |_| depth)
    };
    let plain = start(None, 0.0);
    for (dest, depth) in [(Fast::Cutoff(0), -2.0), (Fast::Resonance(0), 1.0), (Fast::Resonance(0), -1.0)] {
        let changed = difference(&plain, &start(Some(dest), depth));
        eprintln!("{dest:?} {depth}: {changed:.4}");
        assert!(changed > 0.005, "{dest:?} does something: {changed}");
        assert!(start(Some(dest), 0.0) == plain, "{dest:?}: an offset of 0 is no offset");
    }
}

/// Power of `x` at one frequency.
fn power(x: &[f64], hz: f64) -> f64 {
    let n = x.len() as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, x) in x.iter().enumerate() {
        let t = i as f64;
        let window = 0.5 - 0.5 * (std::f64::consts::TAU * t / n).cos();
        let (sin, cos) = (std::f64::consts::TAU * hz * t / SAMPLE_RATE as f64).sin_cos();
        re += x * window * cos;
        im += x * window * sin;
    }
    re.hypot(im) / n
}

/// The amplifier follows a 300 Hz tone, far above what the OS's own matrix can do.
#[test]
fn offsets_follow_at_audio_rate() {
    let Some(m) = machine() else { return };
    let mut m = plain(&m);
    // OSC 1 alone, as a sine.
    set(&mut m, &ss::dt1_u7(ss::addr_zone(0, 0x1e), 3));
    set(&mut m, &ss::dt1_u7(ss::addr_zone(0, 0x45), 0));
    m.set_voice_mod(true);
    note(&mut m, 84, true);
    run(&mut m, 0.3);
    let tone = 440.0 * f64::exp2(15.0 / 12.0);
    let [still, moved] = [0.0, 0.5].map(|depth| {
        let mut m = copy(&m);
        m.set_voice_mod(true);
        let wave = |i: usize| depth * (std::f64::consts::TAU * 300.0 * i as f64 / SAMPLE_RATE as f64).sin() as f32;
        let out: Vec<f64> = play(&mut m, Some(Fast::Level(0)), 13230, wave).iter().map(|f| f64::from(f[0])).collect();
        let out = &out[2205..];
        20.0 * ((power(out, tone + 300.0) + power(out, tone - 300.0)) / power(out, tone)).log10()
    });
    eprintln!("side tones: {still:.1} dB without, {moved:.1} dB with");
    assert!(still < -45.0 && moved > -25.0, "{still} {moved}");
}

/// Every matrix destination reaches the OS as a slot of its own matrix would.
#[test]
fn matrix_destinations_act_like_a_slot() {
    if machine().is_none() {
        return;
    }
    let moved = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for part in 0..4 {
            let moved = &moved;
            s.spawn(move || {
                let base = busy(&machine().expect("as above"));
                let render = |menu: usize, slot: bool, depth: f32| {
                    let mut m = copy(&base);
                    m.set_voice_mod(true);
                    if slot {
                        let field = |f| ss::addr_patch_common(ss::matrix_pid(0, f));
                        for (f, v) in [(MatrixField::Source, 1), (MatrixField::Dest1, menu as u8), (MatrixField::Sens1, 65 + (62.0 * depth) as u8)] {
                            set(&mut m, &ss::dt1_u7(field(f), v));
                        }
                    } else {
                        // As many messages as with a slot, so that all else happens at the same time.
                        for _ in 0..3 {
                            run(&mut m, 0.004);
                        }
                    }
                    let mut out = Vec::new();
                    for i in 0..60 {
                        let now = m.cycles;
                        let v = m.voice_mod_mut().expect("on");
                        v.begin(voice_mod::frame_at(now), 441);
                        if !slot && menu > 0 {
                            v.route_matrix(menu, depth);
                        }
                        if i == 1 {
                            note(&mut m, 60, true);
                        }
                        if i == 30 {
                            note(&mut m, 60, false);
                        }
                        send(&mut m, &[0xb0, 1, 127 - (i & 1)]);
                        out.append(&mut run(&mut m, 0.01));
                    }
                    out
                };
                for menu in (1..MATRIX).filter(|d| d % 4 == part) {
                    // Any route moves the free-running oscillators, so compare with one that adds nothing.
                    let [hook, slot] = [false, true].map(|slot| difference(&render(menu, slot, 0.0), &render(menu, slot, 1.0)));
                    eprintln!("{menu}: hook {hook:.3}, slot {slot:.3}");
                    assert!(f64::max(hook, slot) < 1e-3 || (0.5..2.0).contains(&(hook / slot)), "{menu}: hook {hook}, slot {slot}");
                    moved.fetch_add(usize::from(hook > 1e-6), std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    assert!(moved.into_inner() > 70, "nearly all of them matter in this patch");
}

/// Both oscillators are recorded without gaps, each at its own pitch, and the voice list is right.
#[test]
fn oscillators_and_voices_are_read() {
    let Some(m) = machine() else { return };
    let mut m = plain(&m);
    // OSC 2 seven semitones up.
    set(&mut m, &ss::dt1_biased(ss::addr_zone(0, 0x18 + 0x34), 7, 64));
    m.set_voice_mod(true);
    for osc in 0..2 {
        m.voice_mod_mut().expect("on").record(osc, true);
    }
    note(&mut m, 60, true);
    run(&mut m, 0.3);
    let voices: Vec<_> = voice_mod::voices(&m.board).collect();
    assert_eq!(voices.iter().map(|v| v.key).collect::<Vec<_>>(), [60]);
    assert!(voices[0].envelopes.iter().chain(&voices[0].lfos).any(|x| *x != 0.0), "{voices:?}");
    let mut heard = [Vec::new(), Vec::new()];
    for osc in &mut heard {
        osc.clear();
    }
    for _ in 0..300 {
        let now = m.cycles;
        let end = now + (CHUNK as u64 * CPU_HZ).div_ceil(SAMPLE_RATE);
        let mut chunk = [0.0; CHUNK + 1];
        // The frames that this chunk covers, exactly.
        let frame = |c: u64| c * SAMPLE_RATE / CPU_HZ;
        while m.cycles < end {
            m.run_cycles(end);
        }
        let frames = (frame(m.cycles) - frame(now)) as usize;
        for (osc, heard) in heard.iter_mut().enumerate() {
            m.voice_mod_mut().expect("on").read_osc(osc, frame(now), &mut chunk[..frames]);
            heard.extend(chunk[..frames].iter().map(|x| f64::from(*x)));
        }
    }
    for (osc, heard) in heard.iter().enumerate() {
        let x = &heard[OSC_DELAY as usize..];
        let hz = 440.0 * f64::exp2((60.0 - 69.0 + 7.0 * osc as f64) / 12.0);
        let period = SAMPLE_RATE as f64 / hz;
        // It repeats after eight periods, which a gap or a doubled step would break.
        let lag = (8.0 * period).round() as usize;
        let sum = |f: &dyn Fn(usize) -> f64| (lag..x.len()).map(f).sum::<f64>();
        let same = sum(&|i| x[i] * x[i - lag]) / (sum(&|i| x[i] * x[i]) * sum(&|i| x[i - lag] * x[i - lag])).sqrt();
        eprintln!("OSC {}: {same:.3} at {hz:.1} Hz", osc + 1);
        assert!(same > 0.9, "OSC {}: {same}", osc + 1);
    }
}

/// An offset that is on loan when the state is saved is not in it.
#[test]
fn a_saved_state_has_no_offsets() {
    let Some(m) = machine() else { return };
    let mut m = plain(&m);
    m.set_voice_mod(true);
    note(&mut m, 60, true);
    run(&mut m, 0.2);
    let level = |m: &Machine| m.board.ram_value(0x09fb_1500 + 0x174, 4);
    let old = level(&m);
    let now = m.cycles;
    let v = m.voice_mod_mut().expect("on");
    v.begin(voice_mod::frame_at(now), 441);
    v.route(Fast::Level(0), &[-0.5; 441]);
    // Stop inside the renderer.
    let mut steps = 0;
    while level(&m) == old {
        m.run_cycles(m.cycles + 1);
        steps += 1;
        assert!(steps < 2_000_000, "the renderer runs");
    }
    m.settle_voice_mod();
    assert_eq!(level(&m), old);
    assert_eq!(hd_gfx::pc::ALL.iter().filter(|p| voice_mod::pc::ALL.contains(p)).count(), 0, "no shared stop");
}
