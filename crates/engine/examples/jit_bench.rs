//! Time the emulator running flat out while chords play, for comparing JIT builds.
//!
//! ```text
//! cargo run --release -p vxt-engine --example jit_bench -- <package.zip> <cache-dir> [reps] [seconds]
//! ```
//!
//! Loads the boot snapshot from the cache (boot once with the plugin or `bench` to make it), turns
//! on the JIT (compiling on this thread), block timing and idle skipping as the engine does, and
//! plays a chord pattern: half a second on, half a second off, the root cycling. With the
//! environment variable `JIT_BENCH_EXACT` set, compiled code runs with exact timing instead (it
//! stops exactly where the interpreter would; see `Machine::set_block_timing`). The first line
//! printed names the timing mode. A warm-up of `seconds` emulated seconds compiles the code; then
//! `reps` (default 5) timed rounds of `seconds` (default 4) each run as fast as the host allows.
//! Prints each round and the fastest, in host milliseconds per emulated second. The fastest round
//! is the least disturbed by other processes.
#![allow(clippy::cast_precision_loss, reason = "bench arithmetic")]

use std::path::Path;
use std::time::Instant;

use machine::Machine;
use machine::dsp::{CPU_HZ, DspEngine};

/// Roots of the chords, cycled in order.
const ROOTS: [u8; 4] = [48, 53, 55, 60];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(package), Some(cache)) = (args.first(), args.get(1)) else {
        eprintln!("usage: jit_bench <package.zip> <cache-dir> [reps] [seconds]");
        std::process::exit(2);
    };
    let reps: usize = args.get(2).map_or(5, |s| s.parse().expect("reps"));
    let secs: u64 = args.get(3).map_or(4, |s| s.parse().expect("seconds"));

    let hash = vxt_engine::cache::hash_file(Path::new(package)).expect("hash package");
    let snap = vxt_engine::cache::snapshot_path(Path::new(cache), &hash);
    let mut m = Machine::load_state(&snap).unwrap_or_else(|e| panic!("no boot snapshot at {}: {e}", snap.display()));
    m.idle_profile = false;
    m.idle_skip = true;
    let exact = std::env::var_os("JIT_BENCH_EXACT").is_some();
    println!("timing: {}", if exact { "exact (JIT_BENCH_EXACT)" } else { "block (as the engine)" });
    m.set_block_timing(!exact);
    m.enable_jit().expect("JIT");
    m.set_jit_async(false).expect("JIT on this thread");
    m.board.dsp_enabled = true;
    m.board.dsp.set_engine(DspEngine::Native);
    m.board.irl_sources.clear();
    vxt_engine::setup::enable_audio(&mut m, vxt_engine::setup::AUDIO_PERIOD_CYCLES);

    let mut chord = 0;
    let t = Instant::now();
    play(&mut m, secs, &mut chord);
    println!("warm-up: {secs} s emulated in {:.0} ms", t.elapsed().as_secs_f64() * 1e3);

    #[cfg(feature = "profiling")]
    let (units0, lazy0) = (m.dispatch_stats().units, m.dispatch_stats().lazy);
    let mut best = f64::MAX;
    for rep in 1..=reps {
        let before = m.jit_stats().unwrap_or_default();
        let t = Instant::now();
        play(&mut m, secs, &mut chord);
        let ms = t.elapsed().as_secs_f64() * 1e3 / secs as f64;
        let after = m.jit_stats().unwrap_or_default();
        best = best.min(ms);
        println!(
            "round {rep}: {ms:.1} ms per emulated s  (block steps {}, fallback steps {}, compiled +{})",
            (after.block_steps - before.block_steps) / secs,
            (after.fallback_steps - before.fallback_steps) / secs,
            after.compiled - before.compiled,
        );
    }
    println!("fastest: {best:.1} ms per emulated s");
    #[cfg(feature = "profiling")]
    {
        // Per emulated second of the timed rounds.
        let timed = secs * reps as u64;
        let stats = m.dispatch_stats();
        let (d, l) = (stats, stats.lazy);
        let per = |a: u64, b: u64| (a - b) / timed;
        println!(
            "per emulated s: units {}; device advances: lagged {}, lagged after a due recompute {}, full {}; lag flushes {}; \
             pending interrupt cached {} computed {}; event cap cached {} computed {}",
            per(d.units, units0),
            per(l.lagged, lazy0.lagged),
            per(l.lagged_after_due, lazy0.lagged_after_due),
            per(l.full, lazy0.full),
            per(l.flushes, lazy0.flushes),
            per(l.pending_hits, lazy0.pending_hits),
            per(l.pending_misses, lazy0.pending_misses),
            per(l.cap_hits, lazy0.cap_hits),
            per(l.cap_misses, lazy0.cap_misses),
        );
    }
}

/// Play the chord pattern for `secs` emulated seconds, in slices of 1/50 s.
fn play(m: &mut Machine, secs: u64, chord: &mut usize) {
    let end = m.cycles + CPU_HZ * secs;
    let half = CPU_HZ / 2;
    while m.cycles < end {
        let root = ROOTS[*chord % ROOTS.len()];
        *chord += 1;
        let notes = [root, root + 4, root + 7];
        m.board.soc.serial_rx_push(1, &[0x90, notes[0], 100, notes[1], 100, notes[2], 100]);
        run_to(m, (m.cycles + half).min(end));
        m.board.soc.serial_rx_push(1, &[0x80, notes[0], 0, notes[1], 0, notes[2], 0]);
        run_to(m, (m.cycles + half).min(end));
    }
}

/// Run until `end` cycles, dropping the audio the DSP captures.
fn run_to(m: &mut Machine, end: u64) {
    while m.cycles < end {
        m.run_cycles((m.cycles + CPU_HZ / 50).min(end));
        drop(m.board.dsp.take_capture());
    }
}
