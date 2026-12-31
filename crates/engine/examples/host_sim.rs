//! A host simulator for the engine: drives it the way the plugin's `process()` does.
//!
//! ```text
//! cargo run --release -p vxt-engine --example host_sim -- <package.zip> <cache-dir> <seconds> <rate> <block> <scenario> <out.wav> [--load N] [--no-qos] [--fill N] [--no-warm] [--jit-sync]
//! ```
//!
//! * Callbacks are paced like a sound card: callback `k` runs at `start + frames/rate` on a
//!   user-interactive thread (unless `--no-qos`), with `block` host frames each.
//! * Output goes through [`HostResampler::render`] when the host rate is not 44.1 kHz, else through
//!   [`AudioPort::pop_frames`], exactly as the plugin does; before the engine is ready the block is
//!   silence and nothing is popped.
//! * MIDI comes from a fixed script (scenario `single`, `chord`, `chord-program`, `none`), delivered
//!   with the same timing rule as the plugin (engine frame of the event, relative to `consumed()`).
//! * `--load N` runs N busy threads to mimic a loaded DAW.
//! * Scenario `seqpc` plays 16th notes like `seq16` (bank 0) and changes program every 5 s, cycling
//!   0..15, as a host sequencer would.
//! * `--refresher` runs the plugin's state refresher beside the audio: 2 s after each program
//!   change it asks the engine for its state (`StateRequester::request_timed`) and prints the
//!   timing, the process's page faults and the peak-RSS growth around that request.
//!
//! Every second it prints the engine underrun frames, the ring fill, the worker speed (emulated
//! cycles per wall second relative to the 240 MHz clock), the worker's busy share of the time and
//! discontinuity statistics of the output. The whole output is written as a 32-bit float WAV.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap, reason = "simulator arithmetic")]
#![allow(clippy::too_many_lines, clippy::similar_names, clippy::collapsible_if, reason = "a measurement script reads top to bottom")]

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vxt_engine::{AudioPort, Config, Engine, HostResampler, Status, ENGINE_RATE};

/// CPU clock of the emulated board, in cycles per second.
const CPU_HZ: f64 = 240_000_000.0;
/// A sample step larger than this between neighbouring frames counts as a discontinuity.
const JUMP: f32 = 0.2;
/// Runs of exactly silent frames at least this long count as a dropout.
const DROPOUT_FRAMES: usize = 16;

struct Args {
    package: String,
    cache: String,
    secs: f64,
    rate: f64,
    block: usize,
    scenario: String,
    out: String,
    load: usize,
    qos: bool,
    fill: Option<usize>,
    warm: bool,
    jit_sync: bool,
    no_idle_skip: bool,
    refresher: bool,
}

fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let pos: Vec<&String> = raw.iter().take_while(|a| !a.starts_with("--")).collect();
    if pos.len() < 7 {
        eprintln!("usage: host_sim <package.zip> <cache-dir> <seconds> <rate> <block> <scenario> <out.wav> [--load N] [--no-qos] [--fill N] [--no-warm] [--jit-sync]");
        std::process::exit(2);
    }
    let mut args = Args {
        package: pos[0].clone(),
        cache: pos[1].clone(),
        secs: pos[2].parse().expect("seconds"),
        rate: pos[3].parse().expect("rate"),
        block: pos[4].parse().expect("block"),
        scenario: pos[5].clone(),
        out: pos[6].clone(),
        load: 0,
        qos: true,
        fill: None,
        warm: true,
        jit_sync: false,
        no_idle_skip: false,
        refresher: false,
    };
    let mut i = pos.len();
    while i < raw.len() {
        match raw[i].as_str() {
            "--load" => {
                i += 1;
                args.load = raw[i].parse().expect("--load N");
            }
            "--no-qos" => args.qos = false,
            "--no-warm" => args.warm = false,
            "--jit-sync" => args.jit_sync = true,
            "--no-idle-skip" => args.no_idle_skip = true,
            "--refresher" => args.refresher = true,
            "--fill" => {
                i += 1;
                args.fill = Some(raw[i].parse().expect("--fill N"));
            }
            other => panic!("unknown flag {other}"),
        }
        i += 1;
    }
    args
}

/// A timed MIDI event, in seconds from the moment the engine reports ready.
struct Event {
    at: f64,
    bytes: [u8; 3],
    len: usize,
}

fn script(scenario: &str, secs: f64) -> Vec<Event> {
    let mut ev = Vec::new();
    let mut push = |at: f64, bytes: &[u8]| {
        let mut b = [0u8; 3];
        b[..bytes.len()].copy_from_slice(bytes);
        ev.push(Event { at, bytes: b, len: bytes.len() });
    };
    let chord: &[u8] = &[0x3c, 0x40, 0x43];
    let single: &[u8] = &[0x3c];
    // `patch:N` selects factory patch N (1..=384) on channel 1 at 1 s: bank select CC0=87, CC32=(N-1)/128,
    // then program change (N-1)%128. Then the chord is held as in `chord`.
    // `seq16:N` selects patch N like `patch:N`, then plays 16th notes at 120 BPM (8 per second,
    // 100 ms gate) over a repeating pattern instead of the held chord.
    let seq16 = scenario.strip_prefix("seq16:").map(|n| n.parse::<usize>().expect("patch number"));
    let seqpc = scenario == "seqpc";
    if seqpc {
        push(1.0, &[0xb0, 0x00, 87]);
        push(1.0, &[0xb0, 0x20, 0]);
        push(1.0, &[0xc0, 0]);
        let mut k = 1u64;
        while 1.0 + 5.0 * k as f64 + 0.5 < secs {
            push(1.0 + 5.0 * k as f64, &[0xc0, (k % 16) as u8]);
            k += 1;
        }
    }
    let patch = scenario.strip_prefix("patch:").map(|n| n.parse::<usize>().expect("patch number")).or(seq16);
    if let Some(n) = patch {
        assert!((1..=384).contains(&n), "patch number 1..=384");
        // HOST_SIM_PATCH_AT=<seconds> moves the patch change (for example into a playing sequence).
        let at: f64 = std::env::var("HOST_SIM_PATCH_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
        push(at, &[0xb0, 0x00, 87]);
        push(at, &[0xb0, 0x20, ((n - 1) / 128) as u8]);
        push(at, &[0xc0, ((n - 1) % 128) as u8]);
    }
    if seq16.is_some() || seqpc {
        const PATTERN: [u8; 8] = [0x30, 0x3c, 0x37, 0x3f, 0x3c, 0x43, 0x37, 0x3e];
        let mut t = 3.0;
        let mut i = 0usize;
        if seqpc {
            t = 1.5;
        }
        // HOST_SIM_RANDOM=<notes per second>: random pitches over two octaves from C3 instead of the
        // pattern, gated for half the step, like a generative sequencer feeding the plugin.
        let random: Option<f64> = std::env::var("HOST_SIM_RANDOM").ok().map(|v| v.parse().expect("HOST_SIM_RANDOM rate"));
        let step = random.map_or(0.125, |rate| 1.0 / rate);
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        while t + 0.2 < secs {
            let n = if random.is_some() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                48 + (seed % 25) as u8
            } else {
                PATTERN[i % PATTERN.len()]
            };
            let gate = if random.is_some() { step / 2.0 } else { 0.1 };
            push(t, &[0x90, n, 100]);
            push(t + gate, &[0x80, n, 64]);
            t += step;
            i += 1;
        }
        // HOST_SIM_EXTRA=bend|cc1|cc7|at: 10 such messages per second from 3 s, with a changing value.
        if let Ok(kind) = std::env::var("HOST_SIM_EXTRA") {
            let mut t = 3.05;
            let mut v = 0u8;
            while t + 0.1 < secs {
                let msg: [u8; 3] = match kind.as_str() {
                    "bend" => [0xe0, 0, 0x40 + (v % 8)],
                    "cc1" => [0xb0, 1, v % 128],
                    "cc7" => [0xb0, 7, 100 + v % 20],
                    "at" => [0xd0, v % 128, 0],
                    other => panic!("HOST_SIM_EXTRA {other}"),
                };
                if kind == "at" { push(t, &msg[..2]); } else { push(t, &msg); }
                v = v.wrapping_add(3);
                t += 0.1;
            }
        }
        // HOST_SIM_CLOCK=<bpm>: MIDI clock (24 ticks per beat) from 1 s, as the plugin sends with
        // DAW sync on.
        if let Ok(bpm) = std::env::var("HOST_SIM_CLOCK") {
            let gap = 60.0 / bpm.parse::<f64>().expect("HOST_SIM_CLOCK bpm") / 24.0;
            let mut t = 1.0;
            while t < secs {
                push(t, &[0xf8]);
                t += gap;
            }
        }
        ev.sort_by(|a, b| a.at.total_cmp(&b.at));
        return ev;
    }
    let notes: Option<&[u8]> = match scenario {
        "none" => None,
        "single" => Some(single),
        "chord" | "chord-program" => Some(chord),
        _ if patch.is_some() => Some(chord),
        other => panic!("unknown scenario {other}"),
    };
    if let Some(notes) = notes {
        let mut t = if patch.is_some() { 3.0 } else { 1.0 };
        while t + 3.0 < secs {
            for &n in notes {
                push(t, &[0x90, n, 100]);
            }
            for &n in notes {
                push(t + 3.0, &[0x80, n, 64]);
            }
            t += 4.0;
        }
    }
    if scenario == "chord-program" {
        let mut t = 5.0;
        let mut p = 0u8;
        while t < secs - 1.0 {
            push(t, &[0xc0, p]);
            p = (p + 1) % 16;
            t += 10.0;
        }
    }
    ev.sort_by(|a, b| a.at.total_cmp(&b.at));
    ev
}

/// Per-second statistics of the output and the engine.
#[derive(Default)]
struct Second {
    frames: u64,
    peak: f32,
    jumps: u64,
    max_jump: f32,
    dropouts: u64,
    dropout_frames: u64,
}

fn analyse(block: &[[f32; 2]], prev: &mut Option<[f32; 2]>, run: &mut usize, s: &mut Second) {
    for f in block {
        for &x in f {
            s.peak = s.peak.max(x.abs());
        }
        if let Some(p) = *prev {
            for c in 0..2 {
                let d = (f[c] - p[c]).abs();
                s.max_jump = s.max_jump.max(d);
                if d > JUMP {
                    s.jumps += 1;
                }
            }
        }
        *prev = Some(*f);
        if *f == [0.0, 0.0] {
            *run += 1;
        } else {
            if *run >= DROPOUT_FRAMES {
                s.dropouts += 1;
                s.dropout_frames += *run as u64;
            }
            *run = 0;
        }
        s.frames += 1;
    }
}

fn write_wav(path: &str, rate: u32, frames: &[[f32; 2]]) -> std::io::Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    let data_len = (frames.len() * 8) as u32;
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_len).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // IEEE float
    w.write_all(&2u16.to_le_bytes())?;
    w.write_all(&rate.to_le_bytes())?;
    w.write_all(&(rate * 8).to_le_bytes())?;
    w.write_all(&8u16.to_le_bytes())?;
    w.write_all(&32u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_len.to_le_bytes())?;
    for f in frames {
        w.write_all(&f[0].to_le_bytes())?;
        w.write_all(&f[1].to_le_bytes())?;
    }
    w.flush()
}

fn main() {
    let args = parse_args();
    let mut config = Config::new(&args.package, &args.cache);
    // HOST_SIM_RESTORE=<file> starts from a state the plugin would have saved (see HOST_SIM_SAVE).
    if let Some(path) = std::env::var_os("HOST_SIM_RESTORE") {
        config.restore = Some(std::fs::read(path).expect("HOST_SIM_RESTORE file"));
    }
    if let Some(fill) = args.fill {
        config.options.target_fill_frames = fill;
    }
    config.options.worker_qos = args.qos;
    config.options.warm_jit = args.warm;
    config.options.jit_async = !args.jit_sync;
    config.options.idle_skip = !args.no_idle_skip;
    // HOST_SIM_EXACT=1 runs compiled code in exact timing instead of the engine's block timing.
    if std::env::var_os("HOST_SIM_EXACT").is_some() {
        config.options.jit_block_timing = false;
    }

    let stop_load = Arc::new(AtomicBool::new(false));
    let loaders: Vec<_> = (0..args.load)
        .map(|_| {
            let stop = Arc::clone(&stop_load);
            std::thread::spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..100_000 {
                        x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
                    }
                }
            })
        })
        .collect();

    let t0 = Instant::now();
    let mut engine = Engine::start(config).expect("spawn engine");
    if std::env::var_os("HOST_SIM_STATE").is_some() {
        engine.set_state_publishing(true);
    }
    let status = engine.wait_ready(Duration::from_hours(1));
    match &status {
        Status::Ready { from_cache, elapsed } => eprintln!(
            "engine ready after {:.2} s wall (worker says {:.2} s, from_cache={from_cache})",
            t0.elapsed().as_secs_f64(),
            elapsed.as_secs_f64()
        ),
        other => {
            eprintln!("engine did not start: {other:?}");
            std::process::exit(1);
        }
    }
    let mut audio: AudioPort = engine.take_audio().expect("audio port");
    // With HOST_SIM_CLOCK the synth follows the ticks, as the plugin sets it with DAW sync on.
    audio.set_external_clock(std::env::var("HOST_SIM_EXT").map_or(std::env::var_os("HOST_SIM_CLOCK").is_some(), |v| v == "1"));
    let requester = engine.state_requester();

    let rate_u = args.rate as u32;
    let events = script(&args.scenario, args.secs);
    let block = args.block;
    let rate = args.rate;
    let qos = args.qos;
    let secs = args.secs;

    // Wait for the audio gate before the clock starts, so `t` counts from the first host block.
    while !audio.is_ready() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let ready_at = Instant::now();
    eprintln!(
        "audio gate open; host {rate} Hz, block {block}, qos {}, scenario {}, {} MIDI events",
        if qos { "user-interactive" } else { "default" },
        args.scenario,
        events.len()
    );

    // The plugin's refresher, when asked for: 2 s after every program change, one state request.
    let refresher = args.refresher.then(|| {
        let at: Vec<f64> = events
            .iter()
            .filter(|e| e.bytes[0] & 0xF0 == 0xC0 && e.at > 0.0)
            .map(|e| e.at + 2.0)
            .filter(|&t| t < secs)
            .collect();
        std::thread::Builder::new()
            .name("host-refresher".into())
            .spawn(move || {
                let _utility = vxt_engine::qos::set_utility();
                let mut worst_encode = Duration::ZERO;
                let mut worst_wait = Duration::ZERO;
                let mut total_minflt = 0u64;
                let mut n_ok = 0u32;
                for t in at {
                    let due = ready_at + Duration::from_secs_f64(t);
                    let now = Instant::now();
                    if due > now {
                        std::thread::sleep(due - now);
                    }
                    let u0 = vxt_engine::usage::process_usage().unwrap_or_default();
                    let started = Instant::now();
                    let result = requester.request_timed(Duration::from_millis(1500));
                    let wall = started.elapsed();
                    let u1 = vxt_engine::usage::process_usage().unwrap_or_default();
                    let minflt = u1.minor_faults.saturating_sub(u0.minor_faults);
                    let majflt = u1.major_faults.saturating_sub(u0.major_faults);
                    let rss_grow = u1.peak_rss_bytes.saturating_sub(u0.peak_rss_bytes);
                    total_minflt += minflt;
                    match result {
                        Ok((delta, tm)) => {
                            n_ok += 1;
                            worst_encode = worst_encode.max(tm.encode);
                            worst_wait = worst_wait.max(tm.wait);
                            eprintln!(
                                "refresh t={t:6.1}s ok encode={:7.1}ms wait={:7.1}ms delta={:7.1}ms wall={:7.1}ms payload={:6.1}MB delta={:8.1}KB minflt=+{minflt} majflt=+{majflt} peak_rss=+{:6.1}MB",
                                tm.encode.as_secs_f64() * 1e3,
                                tm.wait.as_secs_f64() * 1e3,
                                tm.delta.as_secs_f64() * 1e3,
                                wall.as_secs_f64() * 1e3,
                                tm.payload_bytes as f64 / 1e6,
                                delta.len() as f64 / 1e3,
                                rss_grow as f64 / 1e6,
                            );
                        }
                        Err(e) => eprintln!("refresh t={t:6.1}s FAILED after {:.1} ms: {e}", wall.as_secs_f64() * 1e3),
                    }
                }
                eprintln!(
                    "refresh summary: {n_ok} ok, worst encode {:.1} ms, worst wait {:.1} ms, minor faults total +{total_minflt}",
                    worst_encode.as_secs_f64() * 1e3,
                    worst_wait.as_secs_f64() * 1e3,
                );
            })
            .expect("refresher thread")
    });

    let audio_thread = std::thread::Builder::new()
        .name("host-audio".into())
        .spawn(move || {
            if qos {
                let _ok = vxt_engine::qos::set_user_interactive();
            }
            let mut resampler = if (rate - ENGINE_RATE).abs() < 0.5 {
                None
            } else {
                Some(HostResampler::new(rate, block).expect("resampler"))
            };
            let mut out_block = vec![[0.0f32; 2]; block];
            let mut recorded: Vec<[f32; 2]> = Vec::with_capacity((secs * rate) as usize + block);
            let mut host_frames: u64 = 0;
            let mut next_ev = 0usize;
            let mut prev: Option<[f32; 2]> = None;
            let mut run = 0usize;
            let mut sec = Second::default();
            let mut sec_no = 0u64;
            let mut last_stats = engine.stats();
            let mut last_wall = Instant::now();
            let mut sec_start_frames = 0u64;
            let mut first_note_at: Option<f64> = None;
            let mut underrun_after_note: u64 = 0;
            let mut worst_block = Duration::ZERO;
            // Lowest ring fill seen right after a callback, per second and over the run.
            let mut min_fill = usize::MAX;
            let mut min_fill_run = usize::MAX;
            let mut last_cb: Option<Instant> = None;
            let mut jitter_max = Duration::ZERO;
            let end_frames = (secs * rate) as u64;
            while host_frames < end_frames {
                let t_host = host_frames as f64 / rate;
                // The callback is due at the start of its block; sleep until then.
                let due = ready_at + Duration::from_secs_f64(t_host);
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
                if let Some(prev_cb) = last_cb {
                    let gap = prev_cb.elapsed();
                    jitter_max = jitter_max.max(gap);
                }
                last_cb = Some(Instant::now());
                // MIDI due in this block, timed like the plugin: engine frame relative to consumed().
                let block_end = t_host + block as f64 / rate;
                // The plugin's lead, taken before this block's render (see `HostResampler::stamp_lead`).
                let lead = resampler.as_mut().map_or(0, |r| r.stamp_lead(audio.consumed() - audio.skipped()));
                while next_ev < events.len() && events[next_ev].at < block_end {
                    let e = &events[next_ev];
                    let offset = ((e.at - t_host).max(0.0) * ENGINE_RATE) as u64;
                    // The plugin's stamp: the machine runs `target_fill` frames ahead of the audio side,
                    // plus the resampler's lead when the host rate is not 44.1 kHz.
                    let at = audio.consumed() + offset + audio.target_fill() as u64 + lead;
                    let _queued = audio.send_midi(at, &e.bytes[..e.len]);
                    if first_note_at.is_none() && e.bytes[0] & 0xF0 == 0x90 {
                        first_note_at = Some(e.at);
                    }
                    next_ev += 1;
                }
                let cb_start = Instant::now();
                match resampler.as_mut() {
                    Some(r) => r.render(&mut audio, &mut out_block),
                    None => {
                        audio.pop_frames(&mut out_block);
                    }
                }
                let spent = cb_start.elapsed();
                if sec_no > 0 {
                    min_fill = min_fill.min(audio.available());
                    min_fill_run = min_fill_run.min(audio.available());
                }
                worst_block = worst_block.max(spent);
                recorded.extend_from_slice(&out_block);
                analyse(&out_block, &mut prev, &mut run, &mut sec);
                host_frames += block as u64;

                // Once per host second: report.
                if host_frames - sec_start_frames >= rate as u64 {
                    sec_start_frames = host_frames;
                    sec_no += 1;
                    let stats = engine.stats();
                    let wall = last_wall.elapsed().as_secs_f64();
                    let cycles = (stats.cycles - last_stats.cycles) as f64;
                    let busy = (stats.worker_busy_nanos - last_stats.worker_busy_nanos) as f64 / 1e9;
                    let uf = stats.underrun_frames - last_stats.underrun_frames;
                    let produced = stats.produced_frames - last_stats.produced_frames;
                    let sec_t = (sec_no - 1) as f64;
                    if let Some(t) = first_note_at {
                        if sec_t >= t - 1e-9 && sec_t < t + 3.0 {
                            underrun_after_note += uf;
                        }
                    }
                    eprintln!(
                        "t={:4.0}s underrun {:6} fill {:6} ({:5.0} ms) speed {:5.2}x busy {:4.0}% interp {:4.1}% skip {:4.1}% jit-compiled +{:4} produced {:6} peak {:.3} jumps {:4} maxjump {:.3} dropouts {:3} ({:5} fr) cb-max {:5.2} ms cb-gap-max {:5.1} ms fill-min {:5} ({:4.0} ms)",
                        sec_no as f64,
                        uf,
                        audio.available(),
                        audio.available() as f64 * 1000.0 / ENGINE_RATE,
                        cycles / wall / CPU_HZ,
                        busy / wall * 100.0,
                        {
                            let bs = stats.jit_block_steps - last_stats.jit_block_steps;
                            let fs = stats.jit_fallback_steps - last_stats.jit_fallback_steps;
                            fs as f64 * 100.0 / (bs + fs).max(1) as f64
                        },
                        (stats.skipped_cycles - last_stats.skipped_cycles) as f64 * 100.0 / cycles.max(1.0),
                        stats.jit_compiled - last_stats.jit_compiled,
                        produced,
                        sec.peak,
                        sec.jumps,
                        sec.max_jump,
                        sec.dropouts,
                        sec.dropout_frames,
                        worst_block.as_secs_f64() * 1e3,
                        jitter_max.as_secs_f64() * 1e3,
                        min_fill,
                        min_fill as f64 * 1000.0 / ENGINE_RATE,
                    );
                    last_stats = stats;
                    last_wall = Instant::now();
                    sec = Second::default();
                    worst_block = Duration::ZERO;
                    min_fill = usize::MAX;
                    jitter_max = Duration::ZERO;
                }
            }
            let final_stats = engine.stats();
            eprintln!(
                "lowest ring fill after a callback: {min_fill_run} frames ({:.1} ms), target {}",
                min_fill_run as f64 * 1000.0 / ENGINE_RATE,
                audio.target_fill()
            );
            (recorded, underrun_after_note, first_note_at, final_stats, engine)
        })
        .expect("audio thread");

    let (recorded, note_underruns, first_note, stats, engine) = audio_thread.join().expect("audio thread");
    if let Some(r) = refresher {
        let _ = r.join();
    }
    stop_load.store(true, Ordering::Relaxed);
    for l in loaders {
        let _ = l.join();
    }
    eprintln!("dsp gate: {}", engine.dsp_gate());
    // HOST_SIM_SAVE=<file> writes the engine's state at the end, as the plugin saves it in a project.
    if let Some(path) = std::env::var_os("HOST_SIM_SAVE") {
        match engine.request_state(Duration::from_secs(20)) {
            Ok(bytes) => std::fs::write(path, bytes).expect("HOST_SIM_SAVE file"),
            Err(e) => eprintln!("state request failed: {e}"),
        }
    }
    drop(engine);
    eprintln!(
        "total: underrun calls {} frames {} ({:.3} % of {} host frames); produced {} engine frames; dropped midi {}, dropped frames {}",
        stats.underrun_calls,
        stats.underrun_frames,
        stats.underrun_frames as f64 * 100.0 / (stats.produced_frames.max(1)) as f64,
        recorded.len(),
        stats.produced_frames,
        stats.dropped_midi,
        stats.dropped_frames
    );
    eprintln!(
        "dsp: interpreted {} native {} compiles {} failed {}",
        stats.dsp_interpreted, stats.dsp_native, stats.dsp_compiles, stats.dsp_failed
    );
    eprintln!("underrun frames within 3 s after the first note: {note_underruns} (first note at {first_note:?} s)");
    if let Err(e) = write_wav(&args.out, rate_u, &recorded) {
        eprintln!("cannot write {}: {e}", args.out);
        std::process::exit(1);
    }
    eprintln!("wrote {} ({} frames, {:.1} s at {} Hz)", args.out, recorded.len(), recorded.len() as f64 / rate, rate_u);
}
