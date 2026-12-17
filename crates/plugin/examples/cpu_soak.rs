//! CPU soak runner for the V-Synth XT emulator engine.
//!
//! Boots the OS package (or loads its cached boot snapshot), then pulls audio the way a host does
//! and measures four cases of `seconds` each: `idle` (pulling, no notes), `playing` (a chord every
//! second), `editor open` (the same, with the framebuffer and HD rendering published and read) and
//! `host stopped` (no pulls). Per case it reports the process CPU, the engine worker's busy share,
//! the underrun and produced frames, and the threads that use at least 5 % of a core.
//!
//! Usage: `cargo run --release --features profiling --example cpu_soak -- <package.zip> <cache-dir>
//! [seconds-per-case] [warm-up-seconds]`
//!
//! The warm-up (default 0) pulls audio and plays the chord sequence before the first case, so the
//! JIT's compiles for idle and play code are over before anything is measured.
//!
//! Prints a block per case to stdout. When `GITHUB_STEP_SUMMARY` is set, also appends a Markdown
//! section to that file.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "CPU and frame counters are turned into percentages for a report"
)]

use std::error::Error;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use vxt_engine::{AudioPort, Config, Engine, EngineHandle, ProfileCounters, Status};
use vxt_plugin::threads::{ProcessCpu, ThreadSampler, process_cpu};

/// Sample rate of the engine and of the host, in frames per second.
const RATE: u64 = 44_100;
/// Frames per host pull.
const BLOCK: usize = 512;
const SETTLE: Duration = Duration::from_secs(3);
const BOOT_TIMEOUT: Duration = Duration::from_mins(15);
/// Roots of the chords played in `Mode::Play`, cycled in order.
const ROOTS: [u8; 4] = [48, 53, 55, 60];

/// What the host thread does, set by the runner through an `AtomicU8`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Pull frames and send nothing.
    Pull,
    /// Pull frames and play the chord sequence.
    Play,
    /// Do not pull: a host with its transport stopped.
    Stop,
    /// Release the notes and return.
    Exit,
}

impl Mode {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Pull,
            1 => Self::Play,
            2 => Self::Stop,
            _ => Self::Exit,
        }
    }
}

/// The chord the host plays: on for one second, off for one, the root cycling.
#[derive(Default)]
struct Chord {
    sounding: Option<[u8; 4]>,
    chords: usize,
    /// Note-offs the queue refused, in order. Retried on every pull.
    owed: Vec<u8>,
}

impl Chord {
    /// Switches the chord on or off for the host frame `frame`.
    fn tick(&mut self, port: &mut AudioPort, frame: u64) {
        let on = (frame / RATE).is_multiple_of(2);
        if on && self.sounding.is_none() {
            let root = ROOTS[self.chords % ROOTS.len()];
            self.chords += 1;
            let notes = [root, root + 4, root + 7, root + 11];
            for note in notes {
                port.send_midi(0, &[0x90, note, 100]);
            }
            self.sounding = Some(notes);
        } else if !on {
            self.end_chord();
        }
    }

    fn end_chord(&mut self) {
        if let Some(notes) = self.sounding.take() {
            self.owed.extend(notes);
        }
    }

    /// Sends the owed note-offs, stopping at the first one the queue refuses.
    fn flush(&mut self, port: &mut AudioPort) {
        while let Some(&note) = self.owed.first() {
            if !port.send_midi(0, &[0x80, note, 0]) {
                break;
            }
            self.owed.remove(0);
        }
    }

    /// Ends the chord and sends every owed note-off, waiting up to a second for a full queue.
    fn silence(&mut self, port: &mut AudioPort) {
        self.end_chord();
        let until = Instant::now() + Duration::from_secs(1);
        self.flush(port);
        while !self.owed.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
            self.flush(port);
        }
    }
}

/// The host thread: pulls `BLOCK` frames every `BLOCK / RATE` seconds on a deadline clock.
fn host(port: &mut AudioPort, mode: &AtomicU8) {
    let period = Duration::from_secs_f64(BLOCK as f64 / RATE as f64);
    let mut buf = [[0.0_f32; 2]; BLOCK];
    let mut chord = Chord::default();
    let mut frame = 0_u64;
    let mut next = Instant::now();
    let mut last = Mode::Pull;
    loop {
        let current = Mode::from_u8(mode.load(Ordering::Relaxed));
        if current != last {
            if last == Mode::Play {
                chord.silence(port);
            }
            last = current;
        }
        match current {
            Mode::Exit => {
                chord.silence(port);
                return;
            }
            Mode::Stop => {
                std::thread::sleep(Duration::from_millis(5));
                next = Instant::now();
                continue;
            }
            Mode::Play => {
                chord.flush(port);
                chord.tick(port, frame);
            }
            Mode::Pull => chord.flush(port),
        }
        port.pop_frames(&mut buf);
        frame += BLOCK as u64;
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > Duration::from_millis(100) {
            next = now;
        }
    }
}

struct Case {
    name: &'static str,
    mode: Mode,
    editor: bool,
}

const CASES: [Case; 4] = [
    Case { name: "idle", mode: Mode::Pull, editor: false },
    Case { name: "playing", mode: Mode::Play, editor: false },
    Case { name: "editor open", mode: Mode::Play, editor: true },
    Case { name: "host stopped", mode: Mode::Stop, editor: false },
];

/// Engine counters and process CPU at one moment.
#[derive(Clone, Copy)]
struct Reading {
    at: Instant,
    cpu: Option<ProcessCpu>,
    busy_nanos: u64,
    underruns: u64,
    produced: u64,
    counters: ProfileCounters,
}

fn read(engine: &EngineHandle) -> Reading {
    let stats = engine.stats();
    Reading {
        at: Instant::now(),
        cpu: process_cpu(),
        busy_nanos: stats.worker_busy_nanos,
        underruns: stats.underrun_frames,
        produced: stats.produced_frames,
        counters: engine.profile_counters(),
    }
}

/// Waits for `dur`. With the editor open, reads the framebuffers about every 16 ms, as an editor
/// would, so the engine has a consumer.
fn hold(engine: &EngineHandle, editor: bool, hd_gen: &mut u64, dur: Duration) {
    let until = Instant::now() + dur;
    loop {
        if editor {
            let _ = engine.framebuffer();
            if let Some(frame) = engine.hd_framebuffer(*hd_gen) {
                *hd_gen = frame.generation;
            }
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(16)));
    }
}

struct Outcome {
    name: &'static str,
    cpu_pct: Option<f64>,
    worker_pct: f64,
    underruns: u64,
    produced: u64,
    expected: u64,
    threads: Vec<(String, f64)>,
    counters_start: ProfileCounters,
    counters_end: ProfileCounters,
}

fn run_case(
    engine: &EngineHandle,
    mode: &AtomicU8,
    sampler: &mut ThreadSampler,
    case: &Case,
    window: Duration,
) -> Outcome {
    mode.store(case.mode as u8, Ordering::Relaxed);
    if case.editor {
        engine.set_framebuffer_enabled(true);
        engine.set_hd_enabled(true);
    }
    let mut hd_gen = 0;
    hold(engine, case.editor, &mut hd_gen, SETTLE);

    // The first call only takes the per-thread baseline; the second, at the end, reports the window.
    sampler.sample(Duration::ZERO);
    let start = read(engine);
    hold(engine, case.editor, &mut hd_gen, window);
    let end = read(engine);
    let threads = sampler.sample(end.at - start.at);

    if case.editor {
        engine.set_framebuffer_enabled(false);
        engine.set_hd_enabled(false);
    }

    let wall_ns = (end.at - start.at).as_nanos() as f64;
    let cpu_pct = match (start.cpu, end.cpu) {
        (Some(a), Some(b)) => Some(b.cpu_ns.saturating_sub(a.cpu_ns) as f64 / wall_ns * 100.0),
        _ => None,
    };
    Outcome {
        name: case.name,
        cpu_pct,
        worker_pct: end.busy_nanos.saturating_sub(start.busy_nanos) as f64 / wall_ns * 100.0,
        underruns: end.underruns.saturating_sub(start.underruns),
        produced: end.produced.saturating_sub(start.produced),
        expected: (RATE as f64 * window.as_secs_f64()) as u64,
        threads,
        counters_start: start.counters,
        counters_end: end.counters,
    }
}

fn fmt_cpu(pct: Option<f64>) -> String {
    pct.map_or_else(|| "n/a".into(), |p| format!("{p:.1} %"))
}

fn fmt_threads(threads: &[(String, f64)]) -> String {
    if threads.is_empty() {
        return "none at or above 5 %".into();
    }
    threads.iter().map(|(name, pct)| format!("{name} {pct:.0}%")).collect::<Vec<_>>().join(", ")
}

fn print_outcome(o: &Outcome) {
    println!("{}", o.name);
    println!(
        "  process cpu {}  worker busy {:.1} %  underrun frames {}  produced {} / {}",
        fmt_cpu(o.cpu_pct),
        o.worker_pct,
        o.underruns,
        o.produced,
        o.expected
    );
    println!("  threads: {}", fmt_threads(&o.threads));
    print_counters(&o.counters_start, &o.counters_end);
}

/// Prints the dispatch, JIT and idle counters over the window, per emulated second (240_000_000
/// cycles); raw counts when no cycles ran.
fn print_counters(a: &ProfileCounters, b: &ProfileCounters) {
    let d = |x: u64, y: u64| y.saturating_sub(x);
    let cycles = d(a.cycles, b.cycles);
    let scale = if cycles == 0 { 1.0 } else { 240_000_000.0 / cycles as f64 };
    let n = |x: u64, y: u64| (d(x, y) as f64 * scale).round() as u64;
    let ratio = |num: u64, den: u64| if den == 0 { 0.0 } else { num as f64 / den as f64 };
    let (da, db) = (&a.dispatch, &b.dispatch);
    println!(
        "  dispatch per emulated s: units {}  compiled {} (steps/unit {:.1})  interpreted {} [sleep {} irq {} no-block {} steps-cap {} event-cap {}]  observe {} (steps {})",
        n(da.units, db.units),
        n(da.compiled_units, db.compiled_units),
        ratio(d(da.compiled_steps, db.compiled_steps), d(da.compiled_units, db.compiled_units)),
        n(da.interp_sleep, db.interp_sleep)
            + n(da.interp_irq, db.interp_irq)
            + n(da.interp_no_block, db.interp_no_block)
            + n(da.interp_steps_cap, db.interp_steps_cap)
            + n(da.interp_event_cap, db.interp_event_cap),
        n(da.interp_sleep, db.interp_sleep),
        n(da.interp_irq, db.interp_irq),
        n(da.interp_no_block, db.interp_no_block),
        n(da.interp_steps_cap, db.interp_steps_cap),
        n(da.interp_event_cap, db.interp_event_cap),
        n(da.observe_calls, db.observe_calls),
        n(da.observe_steps, db.observe_steps),
    );
    let (ja, jb) = (&a.jit, &b.jit);
    println!(
        "  jit per emulated s: runs {}  entries {} (steps/entry {:.1})  block steps {}  fallback steps {}  exit mmio {}  exit code-page {}  exit exc {}  pending lookups {}  compiled +{}  installs +{}  regions +{}  compile ms {:.1}",
        n(ja.runs, jb.runs),
        n(ja.block_entries, jb.block_entries),
        ratio(d(ja.block_steps, jb.block_steps), d(ja.block_entries, jb.block_entries)),
        n(ja.block_steps, jb.block_steps),
        n(ja.fallback_steps, jb.fallback_steps),
        n(ja.exit_mmio, jb.exit_mmio),
        n(ja.exit_code_page, jb.exit_code_page),
        n(ja.exit_exception, jb.exit_exception),
        n(ja.pending_lookups, jb.pending_lookups),
        n(ja.compiled, jb.compiled),
        n(ja.async_installs, jb.async_installs),
        n(ja.regions_formed, jb.regions_formed),
        n(ja.compile_nanos, jb.compile_nanos) as f64 / 1e6,
    );
    let (ia, ib) = (&a.idle, &b.idle);
    println!(
        "  idle per emulated s: observed {}  accepted {}  cached {}  skipped iterations {}  quiet frames {}  skipped cycles {:.1} %  steps {}",
        n(ia.observed, ib.observed),
        n(ia.accepted, ib.accepted),
        n(ia.cached, ib.cached),
        n(ia.skipped_iterations, ib.skipped_iterations),
        n(ia.quiet_frames, ib.quiet_frames),
        ratio(d(a.skipped_cycles, b.skipped_cycles), cycles) * 100.0,
        n(a.steps, b.steps),
    );
}

fn markdown(os: &str, arch: &str, cores: impl std::fmt::Display, seconds: u64, outcomes: &[Outcome]) -> String {
    let mut md = String::new();
    let _ = writeln!(md, "## CPU soak: {os} {arch}, {cores} cores, {seconds} s per case\n");
    md.push_str("| case | process CPU | worker busy | underrun frames | produced / expected |\n");
    md.push_str("|---|---:|---:|---:|---:|\n");
    for o in outcomes {
        let _ = writeln!(
            md,
            "| {} | {} | {:.1} % | {} | {} / {} |",
            o.name,
            fmt_cpu(o.cpu_pct),
            o.worker_pct,
            o.underruns,
            o.produced,
            o.expected
        );
    }
    md.push('\n');
    for o in outcomes {
        let _ = writeln!(md, "### {}\n\nthreads: {}\n", o.name, fmt_threads(&o.threads));
    }
    md
}

fn run() -> Result<(), Box<dyn Error>> {
    // As the plugin does (`quiet_logging` in src/lib.rs): Cranelift logs every compiled function at
    // info level, hundreds of megabytes a minute, which would swamp both the output and the numbers.
    if std::env::var_os("VXT_LOG_INFO").is_none() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    let args: Vec<String> = std::env::args().collect();
    if !(3..=5).contains(&args.len()) {
        return Err("usage: cpu_soak <package.zip> <cache-dir> [seconds-per-case] [warm-up-seconds]".into());
    }
    let seconds: u64 = args.get(3).map_or(Ok(60), |s| s.parse())?;
    let warm_up = Duration::from_secs(args.get(4).map_or(Ok(0), |s| s.parse())?);
    let window = Duration::from_secs(seconds);
    let cores = std::thread::available_parallelism()?;
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    println!("os {os} arch {arch} cores {cores}");

    // Probe only: the V-Card mode from VXT_SOAK_CARD (vsynth, vc1 or vc2).
    let mut config = Config::new(&args[1], &args[2]);
    config.card = match std::env::var("VXT_SOAK_CARD").as_deref() {
        Ok("vc1") => vxt_engine::CardMode::Vc1,
        Ok("vc2") => vxt_engine::CardMode::Vc2,
        _ => vxt_engine::CardMode::VSynth,
    };
    println!("card {:?}", config.card);
    let mut engine = Engine::start(config)?;
    match engine.wait_ready(BOOT_TIMEOUT) {
        Status::Ready { from_cache, elapsed } => {
            println!("ready: from_cache {from_cache}, elapsed {elapsed:.1?}");
        }
        other => return Err(format!("engine not ready: {other:?}").into()),
    }

    let Some(mut port) = engine.take_audio() else {
        return Err("the engine has no audio port".into());
    };
    let mode = Arc::new(AtomicU8::new(Mode::Pull as u8));
    let host_mode = Arc::clone(&mode);
    let host_thread = std::thread::Builder::new()
        .name("soak-host".into())
        .spawn(move || host(&mut port, &host_mode))?;

    if !warm_up.is_zero() {
        println!("warm-up: {warm_up:?}");
        mode.store(Mode::Play as u8, Ordering::Relaxed);
        hold(&engine, false, &mut 0, warm_up);
        mode.store(Mode::Pull as u8, Ordering::Relaxed);
    }
    let mut sampler = ThreadSampler::default();
    let mut outcomes = Vec::with_capacity(CASES.len());
    for case in &CASES {
        let outcome = run_case(&engine, &mode, &mut sampler, case, window);
        print_outcome(&outcome);
        outcomes.push(outcome);
    }

    mode.store(Mode::Exit as u8, Ordering::Relaxed);
    host_thread.join().map_err(|_| "the soak-host thread panicked")?;
    drop(engine);

    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY").filter(|p| !p.is_empty()) {
        let md = markdown(os, arch, cores, seconds, &outcomes);
        OpenOptions::new().create(true).append(true).open(path)?.write_all(md.as_bytes())?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cpu_soak: {e}");
            ExitCode::FAILURE
        }
    }
}
