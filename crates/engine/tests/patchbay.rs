//! The engine with a patchbay, on Roland's own OS.
//!
//! Skipped unless `VSYNTH_XT_ZIP` names the OS package and `VSYNTH_XT_CACHE` a cache directory. Run with
//! `--release`.
#![allow(clippy::cast_precision_loss, reason = "short signals")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vxt_engine::patchbay::{Fast, Heard, Listen, Offsets, PatchSlot, Patchbay};
use vxt_engine::synth_state as ss;
use vxt_engine::{AudioPort, Config, Engine, Status};

const RATE: f64 = 44_100.0;

const NOTHING: u8 = 0;
/// A 300 Hz tone on the level of OSC 1.
const TREMOLO: u8 = 1;
/// OSC 1 down through the OS's matrix: 9.75 semitones, by the OS's curve.
const DOWN: u8 = 2;
/// A 1 kHz tone into the external input.
const TONE_IN: u8 = 3;

#[derive(Default)]
struct Log {
    out: Vec<f32>,
    osc: Vec<f32>,
    /// Frames that did not follow the block before.
    jumps: Vec<(u64, u64)>,
    keys: Vec<u8>,
    midi: Vec<(u64, [u8; 3])>,
    next: u64,
}

struct Bay {
    what: Arc<AtomicU8>,
    log: Arc<Mutex<Log>>,
}

impl Patchbay for Bay {
    fn exchange(&mut self, heard: &mut Heard, offsets: &mut Offsets) {
        let heard: &Heard = heard;
        offsets.listen = Listen { osc: [true, false], voices: true };
        let tone = |hz: f64| move |i: usize| (std::f64::consts::TAU * hz * (heard.frame + i as u64) as f64 / RATE).sin() as f32;
        match self.what.load(Ordering::Relaxed) {
            TREMOLO => offsets.fast(Fast::Level(0)).iter_mut().enumerate().for_each(|(i, x)| *x = 0.5 * tone(300.0)(i)),
            DOWN => offsets.matrix(1, -0.5),
            TONE_IN => offsets.ext_in().iter_mut().enumerate().for_each(|(i, x)| *x = 0.3 * tone(1000.0)(i)),
            _ => {}
        }
        let mut log = self.log.lock().unwrap();
        if heard.frame != log.next {
            let jump = (log.next, heard.frame);
            log.jumps.push(jump);
        }
        log.next = heard.frame + heard.frames as u64;
        assert_eq!([heard.out[0].len(), heard.osc[0].len()], [heard.frames; 2]);
        log.out.extend(&heard.out[0]);
        log.osc.extend(&heard.osc[0]);
        for voice in &heard.voices {
            if !log.keys.contains(&voice.key) {
                log.keys.push(voice.key);
            }
        }
        log.midi.extend(heard.midi.iter().map(|(at, bytes)| (heard.frame + *at as u64, *bytes)));
    }
}

/// `seconds` of sound, as fast as the engine makes it.
fn collect(audio: &mut AudioPort, seconds: f64) -> Vec<f64> {
    let frames = (seconds * RATE) as usize;
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_mins(1);
    while out.len() < frames {
        let mut block = [[0.0; 2]; 256];
        let n = audio.pop_frames(&mut block);
        out.extend(block[..n].iter().map(|f| f64::from(f[0])));
        if n < block.len() {
            assert!(Instant::now() < deadline, "the engine plays");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    out
}

fn power(x: &[f64], hz: f64) -> f64 {
    let n = x.len() as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, x) in x.iter().enumerate() {
        let window = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n).cos();
        let (sin, cos) = (std::f64::consts::TAU * hz * i as f64 / RATE).sin_cos();
        re += x * window * cos;
        im += x * window * sin;
    }
    re.hypot(im) / n
}

#[test]
fn a_patchbay_hears_the_synth_and_moves_it() {
    let (Some(zip), Some(cache)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
        eprintln!("skipped: VSYNTH_XT_ZIP or VSYNTH_XT_CACHE is unset");
        return;
    };
    let (what, log) = (Arc::new(AtomicU8::new(NOTHING)), Arc::new(Mutex::new(Log::default())));
    let slot = PatchSlot::new(Bay { what: what.clone(), log: log.clone() });
    let config = Config { patchbay: Some(slot.clone()), ..Config::new(PathBuf::from(zip), PathBuf::from(cache)) };
    let mut engine = Engine::start(config).expect("the engine starts");
    assert!(matches!(engine.wait_ready(Duration::from_mins(5)), Status::Ready { .. }), "the engine is ready");
    let mut audio = engine.take_audio().expect("the audio port");
    while !audio.is_ready() {
        std::thread::sleep(Duration::from_millis(5));
    }
    // OSC 1 alone, as a sine at its full level, straight to the amplifier.
    let zone = |at, value| ss::dt1_u7(ss::addr_zone(0, at), value);
    let depth = |at| ss::dt1_biased(ss::addr_zone(0, at), 0, 64);
    let edits = [
        zone(0x00, 0),
        zone(0x01, 0),
        zone(0x11, 1),
        zone(0x12, 0),
        zone(0x1e, 3),
        zone(0x45, 0),
        depth(0x16),
        depth(0x17),
        zone(0x0e, 0),
        zone(0x0f, 0),
        ss::dt1_u7(ss::addr_cosm(0, false, 0), 0),
        ss::dt1_u7(ss::addr_cosm(0, true, 0), 0),
        ss::dt1_u7([0x10, 0x00, 0x00, 0x1d], 0),
    ];
    for edit in edits {
        assert!(engine.send_midi_raw(edit));
    }
    collect(&mut audio, 1.0);
    let key = 72;
    let at = audio.consumed() + 8192;
    assert!(audio.send_midi(at, &[0x90, key, 100]));
    collect(&mut audio, 1.0);
    let hz = 440.0 * f64::exp2(3.0 / 12.0);
    let mut listen = |mode: u8| {
        what.store(mode, Ordering::Relaxed);
        // What is in the ring is older.
        collect(&mut audio, 0.4);
        collect(&mut audio, 0.5)
    };
    let side = |x: &[f64]| 20.0 * ((power(x, hz + 300.0) + power(x, hz - 300.0)) / power(x, hz)).log10();
    let down = |x: &[f64]| 20.0 * (power(x, hz * f64::exp2(-9.75 / 12.0)) / power(x, hz)).log10();
    let still = listen(NOTHING);
    eprintln!("still: side {:.1} dB, down {:.1} dB", side(&still), down(&still));
    let tremolo = listen(TREMOLO);
    eprintln!("tremolo: side {:.1} dB", side(&tremolo));
    assert!(side(&still) < -30.0 && side(&tremolo) > -20.0);
    let lower = listen(DOWN);
    eprintln!("down: {:.1} dB", down(&lower));
    assert!(down(&still) < -30.0 && down(&lower) > 30.0);
    let back = listen(NOTHING);
    eprintln!("back: side {:.1} dB, down {:.1} dB", side(&back), down(&back));
    assert!(side(&back) < -30.0 && down(&back) < -30.0, "nothing stays");
    {
        let log = log.lock().unwrap();
        assert!(log.keys == [key], "{:?}", log.keys);
        assert!(log.midi.len() == 1 && log.midi[0].1 == [0x90, key, 100] && log.midi[0].0.abs_diff(at) <= 1, "{:?} at {at}", log.midi);
        assert!(log.jumps.len() <= 1, "blocks follow each other: {:?}", log.jumps);
        let end = |x: &[f32]| x[x.len() - 11_025..].iter().map(|x| f64::from(*x)).collect::<Vec<_>>();
        for (what, x) in [("output", end(&log.out)), ("OSC 1", end(&log.osc))] {
            let (tone, off) = (power(&x, hz), power(&x, hz * 1.3));
            eprintln!("{what}: {tone:.4}, elsewhere {off:.6}");
            assert!(tone > 0.001 && off < tone / 100.0, "{what} is heard");
        }
    }
    // The external input as OSC 1's sound.
    assert!(engine.send_midi_raw(zone(0x12, 2)));
    // A voice keeps its oscillator's type, so this needs a new note.
    assert!(engine.send_midi_raw(vec![0x80, key, 64, 0x90, key, 100]));
    let audio_in = listen(NOTHING);
    let toned = listen(TONE_IN);
    eprintln!("external input: {:.5} without, {:.5} with", power(&audio_in, 1000.0), power(&toned, 1000.0));
    assert!(power(&toned, 1000.0) > 100.0 * power(&audio_in, 1000.0).max(1e-6));
    drop(engine);
    // The next engine finds the patchbay again.
    assert_eq!(format!("{}", Arc::strong_count(&log)), "2", "the patchbay is back in its slot");
    drop(slot);
    assert_eq!(Arc::strong_count(&log), 1);
}
