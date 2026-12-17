//! Probe: the DSP's cost while programs change, paced to real time as the engine runs.
//!
//! ```text
//! cargo run --release -p vxt-engine --example dsp_switch -- <package.zip> <cache-dir>
//! ```
//!
//! Loads the boot snapshot, sets the machine up as the engine does (JIT compiling on its threads,
//! block timing, idle skipping, native DSP), then runs phases of chords: one program held, programs
//! changed every half second, and one program held again. Each phase prints the host CPU time per
//! emulated second and the DSP's frames per emulated second run by its kernel and by its
//! interpreter, with compiles, adopted and failed kernels, and the kernel gate's last decision.
//! `DSP_SYNC=1` compiles the DSP's microcode on the audio thread, as 0.2.0 did; otherwise on a
//! background thread, as 0.2.2 does. `PACE=0` runs flat out instead of at real time.
#![allow(clippy::cast_precision_loss, reason = "probe arithmetic")]

use std::path::Path;
use std::time::{Duration, Instant};

use machine::Machine;
use machine::dsp::{CPU_HZ, DspEngine};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(package), Some(cache)) = (args.first(), args.get(1)) else {
        eprintln!("usage: dsp_switch <package.zip> <cache-dir>");
        std::process::exit(2);
    };
    let sync = std::env::var_os("DSP_SYNC").is_some();
    let pace = std::env::var("PACE").map_or(true, |v| v != "0");

    let hash = vxt_engine::cache::hash_file(Path::new(package)).expect("hash package");
    let snap = vxt_engine::cache::snapshot_path(Path::new(cache), &hash);
    let mut m = vxt_engine::cache::load_snapshot(&snap, &hash).unwrap_or_else(|e| panic!("no boot snapshot at {}: {e}", snap.display()));
    m.idle_profile = false;
    m.idle_skip = true;
    m.enable_jit().expect("JIT");
    m.set_jit_async(true).expect("JIT threads");
    m.set_block_timing(true);
    m.board.dsp_enabled = true;
    m.board.dsp.set_native_background_compile(!sync);
    m.board.dsp.set_engine(DspEngine::Native);
    m.board.irl_sources.clear();
    vxt_engine::setup::enable_audio(&mut m, vxt_engine::setup::AUDIO_PERIOD_CYCLES);
    println!("dsp compile: {}, pace: {}", if sync { "synchronous (0.2.0)" } else { "background (0.2.2)" }, if pace { "real time" } else { "flat out" });

    let mut p = Pacer::new(pace, &m);
    phase(&mut m, &mut p, "warm-up, program 1", 6, &[0]);
    phase(&mut m, &mut p, "program 1 held", 6, &[0]);
    let all: Vec<u8> = (0..16).collect();
    phase(&mut m, &mut p, "programs 1-16, one per 0.5 s", 8, &all);
    phase(&mut m, &mut p, "program 6 held", 6, &[5]);
    phase(&mut m, &mut p, "programs 1-16 again", 8, &all);
    phase(&mut m, &mut p, "program 11 held", 6, &[10]);
}

/// Keeps emulated time from running ahead of the wall clock, and counts the time spent working.
struct Pacer {
    on: bool,
    wall0: Instant,
    cycles0: u64,
    busy: Duration,
}

impl Pacer {
    fn new(on: bool, m: &Machine) -> Self {
        Self { on, wall0: Instant::now(), cycles0: m.cycles, busy: Duration::ZERO }
    }

    /// Run to `end` in slices of 1/100 s, sleeping after each slice that got ahead of real time.
    fn run_to(&mut self, m: &mut Machine, end: u64) {
        while m.cycles < end {
            let t = Instant::now();
            m.run_cycles((m.cycles + CPU_HZ / 100).min(end));
            drop(m.board.dsp.take_capture());
            self.busy += t.elapsed();
            if self.on {
                let due = self.wall0 + Duration::from_secs_f64((m.cycles - self.cycles0) as f64 / CPU_HZ as f64);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        }
    }
}

/// `secs` emulated seconds of chords, a program change before each chord from `programs` in turn
/// (none when it holds one program after the first chord), then the phase's report.
fn phase(m: &mut Machine, p: &mut Pacer, name: &str, secs: u64, programs: &[u8]) {
    let busy0 = p.busy;
    let wall0 = Instant::now();
    let cost0 = m.board.dsp.cost();
    let frames0 = cost0.frames;
    let s0 = cost0.native.unwrap_or_default();
    let end = m.cycles + CPU_HZ * secs;
    let half = CPU_HZ / 2;
    let mut k = 0;
    while m.cycles < end {
        if programs.len() > 1 || k == 0 {
            m.board.soc.serial_rx_push(1, &[0xC0, programs[k % programs.len()]]);
        }
        let root = [48u8, 53, 55, 60][k % 4];
        k += 1;
        m.board.soc.serial_rx_push(1, &[0x90, root, 100, root + 4, 100, root + 7, 100]);
        p.run_to(m, (m.cycles + half * 2 / 3).min(end));
        m.board.soc.serial_rx_push(1, &[0x80, root, 0, root + 4, 0, root + 7, 0]);
        p.run_to(m, (m.cycles + half / 3).min(end));
    }
    let cost = m.board.dsp.cost();
    let s = cost.native.unwrap_or_default();
    let per = |a: u64, b: u64| (a - b) / secs;
    let busy = (p.busy - busy0).as_secs_f64();
    println!(
        "{name:32} cpu {:5.1} % of a core, {:6.1} ms per emulated s; dsp frames/s {} (kernel {}, interpreter {}); compiles {}, adopted {}, failed {}",
        100.0 * busy / wall0.elapsed().as_secs_f64(),
        busy * 1e3 / secs as f64,
        per(cost.frames, frames0),
        per(s.native, s0.native),
        per(s.interpreted, s0.interpreted),
        s.compiles - s0.compiles,
        s.adopted - s0.adopted,
        s.failed - s0.failed,
    );
    if let Some(gate) = cost.gate {
        println!("{:32} gate: {gate}", "");
    }
}
