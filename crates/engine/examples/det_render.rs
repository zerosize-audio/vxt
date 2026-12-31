//! Render a scripted MIDI session offline and hash the audio, to compare two builds bit for bit.
//!
//! ```text
//! cargo run --release -p vxt-engine --example det_render -- <package.zip> <cache-dir> <seconds> [--no-jit] [--jit-sync] [--block-timing] [--hot N] [--pace] [--warm] [--voice-mod] [--wav out.wav]
//! ```
//!
//! Loads the cached play snapshot (the engine must have booted this package once), then runs the
//! machine with the same setup as the engine worker, unpaced. The MIDI script is fixed in emulated
//! cycles (a program change every 12 s through several patches, among them 40 and 360, with 16th
//! notes, chords, pitch bend and mod wheel), so the output depends only on the emulation. Every
//! 10 s of emulated time it prints the running SHA-256 of all samples so far; the last line is the
//! hash to compare. `--pace` sleeps so that emulated time follows the wall clock (as in a host), and
//! `--warm` queues the cached warm list of the engine first, so the compile load looks like a live
//! session; neither changes the output. With the async JIT the compile timing differs from run to run, which is the
//! point: the hash must not change. `--block-timing` runs in the timing mode the plugin uses, whose hash differs
//! from exact timing's; use it to compare speeds.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "script arithmetic")]

use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

use machine::dsp::CPU_HZ;
use sha2::{Digest, Sha256};
use vxt_engine::{cache, setup, Options};

/// Patches (1..=384) the session visits, 12 s each.
const PATCHES: [usize; 14] = [1, 40, 360, 100, 200, 300, 2, 40, 360, 17, 250, 384, 129, 257];
/// Seconds on each patch.
const PATCH_SECS: f64 = 12.0;

fn secs(t: f64) -> u64 {
    (t * CPU_HZ as f64) as u64
}

/// `(emulated seconds, bytes)`, sorted by time.
fn script(total: f64) -> Vec<(f64, Vec<u8>)> {
    let mut ev: Vec<(f64, Vec<u8>)> = Vec::new();
    const PATTERN: [u8; 8] = [0x30, 0x3c, 0x37, 0x3f, 0x3c, 0x43, 0x37, 0x3e];
    let mut k = 0usize;
    while (k as f64) * PATCH_SECS < total {
        let n = PATCHES[k % PATCHES.len()];
        let t0 = (k as f64) * PATCH_SECS + if k == 0 { 1.0 } else { 0.0 };
        ev.push((t0, vec![0xb0, 0x00, 87]));
        ev.push((t0, vec![0xb0, 0x20, ((n - 1) / 128) as u8]));
        ev.push((t0, vec![0xc0, ((n - 1) % 128) as u8]));
        // A held chord from 1 s after the change to 7 s, and 16th notes over the whole patch.
        for (i, c) in [0x3c_u8, 0x40, 0x43].iter().enumerate() {
            ev.push((t0 + 1.0 + 0.01 * i as f64, vec![0x90, *c, 90 + 10 * i as u8]));
            ev.push((t0 + 7.0, vec![0x80, *c, 64]));
        }
        let mut t = t0 + 0.5;
        let mut i = 0usize;
        while t + 0.2 < t0 + PATCH_SECS - 0.3 {
            let note = PATTERN[(i + k) % PATTERN.len()];
            let vel = 60 + ((i * 37 + k * 11) % 67) as u8;
            ev.push((t, vec![0x90, note, vel]));
            ev.push((t + 0.1, vec![0x80, note, 64]));
            if i % 4 == 0 {
                ev.push((t + 0.02, vec![0xb0, 1, ((i * 13 + k * 5) % 128) as u8]));
                ev.push((t + 0.05, vec![0xe0, 0, 0x40 + (i % 8) as u8]));
            }
            t += 0.125;
            i += 1;
        }
        k += 1;
    }
    ev.retain(|e| e.0 < total);
    ev.sort_by(|a, b| a.0.total_cmp(&b.0));
    ev
}

/// The engine's cached warm list (`warm.rs`): magic, count, then PC and key bits per entry.
fn warm_keys(cache_dir: &Path, hash: &str) -> Vec<(u32, sh4_jit::Key)> {
    let path = cache_dir.join(format!("{hash}-v{}-jit-hot64.keys", machine::SNAPSHOT_VERSION));
    let bytes = std::fs::read(path).expect("warm list in the cache");
    bytes[12..]
        .chunks_exact(5)
        .map(|c| (u32::from_le_bytes([c[0], c[1], c[2], c[3]]), sh4_jit::Key::from_bits(c[4])))
        .collect()
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.len() < 3 {
        eprintln!("usage: det_render <package.zip> <cache-dir> <seconds> [--no-jit] [--jit-sync] [--block-timing] [--hot N] [--pace] [--warm] [--voice-mod] [--wav out.wav]");
        std::process::exit(2);
    }
    let (package, cache_dir, total): (&str, &str, f64) = (&raw[0], &raw[1], raw[2].parse().expect("seconds"));
    let mut opts = Options::default();
    let mut wav: Option<String> = None;
    let (mut pace, mut warm, mut block, mut voice_mod) = (false, false, false, false);
    let mut i = 3;
    while i < raw.len() {
        match raw[i].as_str() {
            "--no-jit" => opts.jit = false,
            "--jit-sync" => opts.jit_async = false,
            "--hot" => {
                i += 1;
                opts.jit_hot_after = raw[i].parse().expect("--hot N");
            }
            "--pace" => pace = true,
            "--block-timing" => block = true,
            "--warm" => warm = true,
            "--voice-mod" => voice_mod = true,
            "--wav" => {
                i += 1;
                wav = Some(raw[i].clone());
            }
            other => panic!("unknown flag {other}"),
        }
        i += 1;
    }
    let hash = cache::hash_file(Path::new(package)).expect("hash package");
    let snap = cache::snapshot_path(Path::new(cache_dir), &hash);
    let mut m = cache::load_snapshot(&snap, &hash).expect("load the cached snapshot (boot the package once first)");
    // The same setup as the engine worker's `prepare`.
    m.idle_skip = opts.idle_skip;
    m.idle_profile = false;
    m.set_block_timing(block);
    m.set_voice_mod(voice_mod);
    if opts.jit {
        m.enable_jit().expect("jit");
        m.set_jit_async(opts.jit_async).expect("async jit");
        if let Some(jit) = m.jit.as_deref_mut() {
            jit.set_hot_after(opts.jit_hot_after);
        }
    }
    m.board.dsp_enabled = true;
    m.board.dsp.set_engine(opts.dsp_engine);
    m.board.irl_sources.clear();
    setup::enable_audio(&mut m, opts.audio_period);
    m.board.audio_capture.clear();
    if warm && opts.jit {
        // What the engine does at start: queue the cached entry points, then tier the JIT.
        let keys = warm_keys(Path::new(cache_dir), &hash);
        let machine::Machine { board, jit, .. } = &mut m;
        if let Some(jit) = jit.as_deref_mut() {
            jit.set_hot_after(1);
            for &(pc, key) in &keys {
                let _ = jit.lookup(board, pc, key);
            }
            jit.set_hot_after(opts.jit_hot_after);
        }
        eprintln!("warm list: {} entry points queued", keys.len());
    }

    let events = script(total);
    let origin = m.cycles;
    let end = origin + secs(total);
    let mut next = 0usize;
    let mut sha = Sha256::new();
    let mut frames = 0u64;
    let mut wav_data: Vec<[i32; 2]> = Vec::new();
    let mut next_report = 10.0;
    let t0 = Instant::now();
    let mut busy = std::time::Duration::ZERO;
    while m.cycles < end {
        while let Some((at, bytes)) = events.get(next) {
            if origin + secs(*at) > m.cycles {
                break;
            }
            m.board.soc.serial_rx_push(1, bytes);
            next += 1;
        }
        let event_at = events.get(next).map_or(end, |(at, _)| origin + secs(*at));
        let target = event_at.min(m.cycles + opts.chunk_cycles).min(end).max(m.cycles + 1);
        let b0 = Instant::now();
        m.run_cycles(target);
        busy += b0.elapsed();
        for [l, r] in m.board.dsp.take_capture() {
            sha.update(l.to_le_bytes());
            sha.update(r.to_le_bytes());
            frames += 1;
            if wav.is_some() {
                wav_data.push([l, r]);
            }
        }
        let emu = (m.cycles - origin) as f64 / CPU_HZ as f64;
        if pace {
            let due = std::time::Duration::from_secs_f64(emu);
            if let Some(wait) = due.checked_sub(t0.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        if emu >= next_report {
            next_report += 10.0;
            let h = sha.clone().finalize();
            let j = m.jit_stats().unwrap_or_default();
            println!(
                "t={emu:6.1}s frames={frames} sha={:x} wall={:.1}s compiled={} flushes={} invalidated={}",
                h.iter().take(8).fold(0u64, |a, b| (a << 8) | u64::from(*b)),
                t0.elapsed().as_secs_f64(),
                j.compiled,
                j.flushes,
                j.invalidated
            );
        }
    }
    let digest = sha.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let j = m.jit_stats().unwrap_or_default();
    println!("FINAL frames={frames} cycles={} steps={} sha256={hex}", m.cycles - origin, m.steps);
    println!("jit {j:?}");
    println!("idle {:?}", m.idle.stats);
    println!("wall {:.1} s for {total} s emulated", t0.elapsed().as_secs_f64());
    // The emulation thread's busy share and speed factor (emulated time per busy time), and the
    // compile threads' time inside the code generator, as a share of a core over the run.
    println!(
        "emu busy {:.1} s ({:.1} %), speed factor {:.2}; compile {:.1} s ({:.1} % of a core), {:.0} blocks/min",
        busy.as_secs_f64(),
        100.0 * busy.as_secs_f64() / t0.elapsed().as_secs_f64(),
        total / busy.as_secs_f64(),
        j.compile_nanos as f64 / 1e9,
        100.0 * j.compile_nanos as f64 / 1e9 / t0.elapsed().as_secs_f64(),
        j.compiled as f64 * 60.0 / t0.elapsed().as_secs_f64()
    );
    if let Some(path) = wav {
        let mut f = std::io::BufWriter::new(std::fs::File::create(path).expect("wav"));
        for [l, r] in wav_data {
            f.write_all(&l.to_le_bytes()).expect("write");
            f.write_all(&r.to_le_bytes()).expect("write");
        }
    }
}
