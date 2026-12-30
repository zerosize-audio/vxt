//! Compare two versions of the emulator on one machine: each version builds this example and runs it.
//!
//! ```text
//! version_bench <package.zip> <cache-dir> hash <first-patch> <count>
//! version_bench <package.zip> <cache-dir> change
//! version_bench <package.zip> <cache-dir> steady
//! ```
//!
//! All modes load the boot snapshot from the cache. `hash` plays a chord on each patch twice and prints
//! one hash of the audio and one of the machine's state per visit. `change` runs 128-frame blocks at the
//! pace of real time while patches change, and prints how long the blocks after a change take. `steady`
//! runs flat out with a six-note chord held and prints the time per block.
#![allow(clippy::cast_precision_loss, reason = "bench arithmetic")]

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::time::{Duration, Instant};

use machine::Machine;
use machine::dsp::{CPU_HZ, DspEngine};
use vxt_engine::synth_state::midi_select_patch;

const BLOCK: u64 = 128;
const PERIOD: Duration = Duration::from_nanos(BLOCK * 1_000_000_000 / 44_100);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [package, cache, mode, rest @ ..] = args.as_slice() else {
        eprintln!("usage: version_bench <package.zip> <cache-dir> <hash <first> <count>|change|steady>");
        std::process::exit(2);
    };
    let exact = mode == "hash";
    let hash = vxt_engine::cache::hash_file(Path::new(package)).expect("hash package");
    let snap = vxt_engine::cache::snapshot_path(Path::new(cache), &hash);
    let mut m = vxt_engine::cache::load_snapshot(&snap, &hash).expect("boot snapshot");
    m.idle_profile = false;
    m.idle_skip = true;
    m.set_block_timing(!exact);
    m.enable_jit().expect("JIT");
    m.set_jit_async(!exact).expect("JIT threads");
    m.board.dsp_enabled = true;
    m.board.dsp.set_native_background_compile(true);
    m.board.dsp.set_engine(DspEngine::Native);
    m.board.irl_sources.clear();
    vxt_engine::setup::enable_audio(&mut m, vxt_engine::setup::AUDIO_PERIOD_CYCLES);
    match mode.as_str() {
        "hash" => hashes(&mut m, rest[0].parse().expect("first"), rest[1].parse().expect("count")),
        "change" => change(&mut m),
        "steady" => steady(&mut m),
        _ => panic!("unknown mode {mode}"),
    }
}

fn block(m: &mut Machine) {
    let end = m.cycles + BLOCK * CPU_HZ / 44_100;
    m.run_cycles(end);
}

fn blocks(m: &mut Machine, count: usize) {
    for _ in 0..count {
        block(m);
        m.board.dsp.clear_capture();
    }
}

fn notes(m: &mut Machine, status: u8, keys: &[u8]) {
    for &key in keys {
        m.board.soc.serial_rx_push(1, &[status, key, if status == 0x90 { 100 } else { 0 }]);
    }
}

fn hashes(m: &mut Machine, first: u16, count: u16) {
    m.board.dsp.set_capture_limit(usize::MAX);
    for patch in first..first + count {
        for visit in 0..2 {
            m.board.soc.serial_rx_push(1, &midi_select_patch(patch));
            let mut audio = DefaultHasher::new();
            let mut peak = 0;
            for i in 0..300 {
                match i {
                    130 => notes(m, 0x90, &[48, 60, 67]),
                    230 => notes(m, 0x80, &[48, 60, 67]),
                    _ => {}
                }
                block(m);
                for frame in m.board.dsp.take_capture() {
                    peak = peak.max(frame[0].abs());
                    frame.hash(&mut audio);
                }
            }
            let mut state = DefaultHasher::new();
            m.state_bytes().hash(&mut state);
            println!("{patch} {visit} {:016x} {:016x} {}", audio.finish(), state.finish(), u8::from(peak > 0));
        }
    }
}

fn change(m: &mut Machine) {
    const PATCHES: u16 = 60;
    const WATCHED: u32 = 110;
    blocks(m, 700);
    for visit in 1..=2 {
        let (mut worst, mut late, mut spent) = (Vec::new(), 0, Duration::ZERO);
        for k in 0..PATCHES {
            m.board.soc.serial_rx_push(1, &midi_select_patch(k * 8 + 3));
            let start = Instant::now();
            let mut longest = Duration::ZERO;
            for i in 0..WATCHED {
                if i == 40 {
                    notes(m, 0x90, &[48, 60, 67]);
                }
                let due = start + PERIOD * i;
                while let Some(wait) = due.checked_duration_since(Instant::now()).filter(|w| !w.is_zero()) {
                    if wait > Duration::from_millis(1) { std::thread::sleep(Duration::from_micros(500)) } else { std::hint::spin_loop() }
                }
                let t = Instant::now();
                blocks(m, 1);
                let took = t.elapsed();
                longest = longest.max(took);
                late += u32::from(took > PERIOD);
                spent += took;
            }
            notes(m, 0x80, &[48, 60, 67]);
            worst.push(longest.as_secs_f64() * 1e3);
        }
        worst.sort_by(f64::total_cmp);
        println!(
            "change visit {visit}: worst block per patch, median {:.2} ms, p90 {:.2} ms, max {:.2} ms; late {late} of {}; mean block {:.3} ms",
            worst[worst.len() / 2],
            worst[worst.len() * 9 / 10],
            worst[worst.len() - 1],
            u32::from(PATCHES) * WATCHED,
            spent.as_secs_f64() * 1e3 / f64::from(u32::from(PATCHES) * WATCHED),
        );
    }
}

fn steady(m: &mut Machine) {
    const CHORD: [u8; 6] = [48, 55, 60, 64, 67, 72];
    let mut times = Vec::new();
    for k in 0..16 {
        m.board.soc.serial_rx_push(1, &midi_select_patch(k * 31 + 7));
        blocks(m, 500);
        for (status, count) in [(0x90, 400), (0x80, 200), (0x90, 100)] {
            notes(m, status, &CHORD);
            blocks(m, count);
        }
        for _ in 0..900 {
            let t = Instant::now();
            blocks(m, 1);
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        notes(m, 0x80, &CHORD);
        blocks(m, 60);
    }
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(f64::total_cmp);
    println!(
        "steady: mean block {mean:.3} ms, median {:.3} ms, p99 {:.3} ms ({:.1} % of real time)",
        times[times.len() / 2],
        times[times.len() * 99 / 100],
        mean / (PERIOD.as_secs_f64() * 1e3) * 100.0,
    );
}
