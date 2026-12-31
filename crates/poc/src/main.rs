//! Boot the user's own V-Synth OS package and report what the firmware does.
//!
//! ```text
//! poc <VSYNTHv200.zip | folder> [--steps N] [--trace-from N] [--trace-count N] [--quiet-io]
//!     [--screenshot FILE.png] [--fb BASE,STRIDE,W,H] [--break-pc HEX]...
//!     [--dump ADDR:LEN]... [--dump-deref ADDR:COUNT:LEN]...
//!     [--watch ADDR]... [--watch-from STEP] [--watch-limit N]
//!     [--cycles N] [--idle-skip] [--idle-profile]
//!     [--irl LEVEL:PERIOD_CYCLES]... [--dma-latency CYCLES] [--audio-raw FILE.raw]
//!     [--serial-at CYCLE:CH:HEXBYTES]...  (CH 1 SCI, 2 SCIF, 3 UART receive)
//!     [--disasm ADDR:COUNT]...
//!     [--window [--skip CYCLES] [--audio-period CYCLES] [--no-idle-skip]]
//!     [--live-bench SECONDS [--skip CYCLES] [--audio-period CYCLES] [--no-idle-skip] [--live-chord]]
//!     [--esp-log FILE.txt] [--esp-image FILE.txt] [--esp-log-limit N]
//!     [--jit | --jit-async] [--jit-verify BLOCKS]
//! ```

mod dsp_probe;
mod live;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufWriter;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use machine::board::IrlSource;
use machine::panel::Panel;
use machine::Machine;
use vxt_engine::setup::{machine_model, nand_image};
use vxt_engine::Framebuffer;

/// Audio bytes kept when `--audio-raw` is given.
const AUDIO_CAPTURE_LIMIT: usize = 64 << 20;
/// Bytes of captured audio shown in the report.
const AUDIO_SHOW: usize = 64;
/// Audio interrupt period in machine steps when `--audio-period` is not given.
const DEFAULT_AUDIO_PERIOD: u64 = 300_000;

#[allow(clippy::struct_excessive_bools, reason = "independent command-line switches")]
struct Args {
    package: String,
    steps: u64,
    /// `--steps` was given explicitly.
    steps_given: bool,
    /// Stop after this many cycles (relative to the loaded state).
    cycles: Option<u64>,
    /// Enable exact idle-loop skipping in batch runs.
    idle_skip: bool,
    /// Disable idle-loop skipping in live runs.
    no_idle_skip: bool,
    /// Print the idle-loop profile after a batch run (no skipping).
    idle_profile: bool,
    /// Live benchmark: hold a three-note chord instead of one note.
    live_chord: bool,
    trace_from: Option<u64>,
    trace_count: u64,
    quiet_io: bool,
    screenshot: Option<String>,
    fb: Framebuffer,
    window: bool,
    /// PC addresses at which to print a one-time register/memory report.
    break_pc: Vec<u32>,
    /// PC addresses at which to print a compact register line on every hit (up to the limit).
    trace_pc: Vec<u32>,
    /// Maximum number of `--trace-pc` lines.
    trace_pc_limit: u64,
    /// Diagnostic: record the bus accesses of `--record-loop-iters` iterations of the loop whose
    /// head is this PC, then exit the batch run.
    record_loop: Option<u32>,
    record_loop_iters: u64,
    /// Write the ESP host-port transaction log here after a batch run (enables ESP logging).
    esp_log: Option<String>,
    /// Diagnostic: drive candidate DSP input offsets with the slot streams of this capture.
    dsp_probe: Option<String>,
    /// Do not clock the DSP (pre-DSP audio path, timing baseline).
    no_dsp: bool,
    /// Write the DSP's stereo output (int32 LE, L then R, 44.1 kHz) to this file.
    dsp_audio_raw: Option<String>,
    /// Write all eight DSP output taps per frame (int32 LE, slot order `0xa0..=0xa7`) to this file.
    dsp_taps_raw: Option<String>,
    /// The engine running the ESP: the native C++ engine (default) or the Rust interpreter.
    dsp_engine: machine::dsp::DspEngine,
    /// Write the ESP host-port memory image here after a batch run (enables ESP logging).
    esp_image: Option<String>,
    /// Maximum number of ESP log entries kept in memory (default `2_000_000`).
    esp_log_limit: Option<usize>,
    /// Write a machine snapshot here after a batch run.
    save_state: Option<String>,
    /// Start from this snapshot instead of power-on.
    load_state: Option<String>,
    /// Memory ranges `(address, length)` to hex-dump after the batch report.
    dumps: Vec<(u32, usize)>,
    /// Raw memory written to files: `ADDR:LEN:PATH` (`--dump-bin`).
    dump_bins: Vec<(u32, usize, String)>,
    /// Pointer tables `(address, word count, bytes per target)` to dereference after the batch report.
    deref_dumps: Vec<(u32, u32, usize)>,
    /// Instructions to disassemble from RAM after the batch report: `(address, count)` (`--disasm`).
    disasm: Vec<(u32, usize)>,
    /// Virtual addresses of RAM words to watch for changes during the batch run.
    watch: Vec<u32>,
    /// First machine step at which watches are sampled.
    watch_from: u64,
    /// Maximum number of `watch` lines printed to stderr.
    watch_limit: u64,
    /// External interrupt sources `(level, period in cycles)`.
    irl: Vec<(u8, u64)>,
    /// CPU cycles between a job-mode DMA copy and its TE/DMTE flag. DREQ-paced channels (the XT
    /// ch0/ch1 with the DSP clock on) complete unit by unit at the DSP frames and ignore it.
    dma_latency: Option<u64>,
    /// File that receives the captured audio DMA bytes at the end of the run.
    audio_raw: Option<String>,
    /// Serial bytes to inject, sorted by `cycle`.
    serial_at: Vec<SerialInject>,
    /// Absolute cycle at which the batch run starts a cost window (diagnostics, `--cost-window`).
    cost_window: Option<u64>,
    /// Pen events through `Machine::set_touch`, sorted by cycle (`--touch-at`).
    touch_at: Vec<TouchInject>,
    /// Front-panel switch taps through `Machine::tap_switch`, sorted by cycle (`--tap-at`).
    tap_at: Vec<SwitchTapInject>,
    /// Machine steps to run headless before the live window or benchmark starts.
    skip: u64,
    /// Audio interrupt period for live mode, in machine steps.
    audio_period: u64,
    /// Live-mode benchmark length in seconds (no window or sound device).
    live_bench: Option<f64>,
    /// Run compiled blocks where they are exact (batch, live bench and live window).
    jit: bool,
    /// Compile on the JIT's worker thread (implies `--jit`).
    jit_async: bool,
    /// Lockstep check: run this many JIT blocks, comparing each against an interpreter copy.
    jit_verify: Option<u64>,
}

/// Bytes pushed into a serial receive queue at a given batch step.
struct SerialInject {
    /// CPU cycle at which the bytes are pushed.
    cycle: u64,
    /// Serial channel: 1 = SCI, 2 = SCIF.
    channel: u8,
    bytes: Vec<u8>,
}

const USAGE: &str = "usage: poc <VSYNTHv200.zip | folder> [--steps N] [--trace-from N] [--trace-count N] [--quiet-io] \
     [--screenshot FILE.png] [--fb BASE,STRIDE,W,H] [--window] [--break-pc HEX]... \
     [--dump ADDR:LEN]... [--dump-deref ADDR:COUNT:LEN]... [--watch ADDR]... [--watch-from STEP] [--watch-limit N] \
     [--cycles N] [--idle-skip] [--idle-profile] [--irl LEVEL:PERIOD_CYCLES]... [--dma-latency CYCLES] [--audio-raw FILE.raw] \
     [--serial-at CYCLE:CH:HEXBYTES]... \
     [--window [--skip CYCLES] [--audio-period CYCLES] [--no-idle-skip]] \
     [--live-bench SECONDS [--skip CYCLES] [--audio-period CYCLES] [--no-idle-skip] [--live-chord]] \
     [--esp-log FILE] [--esp-image FILE] [--esp-log-limit N] [--dsp-engine native|interp] [--jit | --jit-async] [--jit-verify BLOCKS]";

/// Parse a decimal or `0x`-prefixed hex number, ignoring `_` separators.
fn parse_num(v: &str) -> Result<u64> {
    let v = v.replace('_', "");
    Ok(if let Some(hex) = v.strip_prefix("0x") { u64::from_str_radix(hex, 16)? } else { v.parse()? })
}

/// Parse a bare hexadecimal address such as `88033654` (an optional `0x` prefix is allowed).
fn parse_hex_addr(v: &str) -> Result<u32> {
    let digits = v.strip_prefix("0x").unwrap_or(v).replace('_', "");
    u32::from_str_radix(&digits, 16).with_context(|| format!("bad hex address {v}"))
}

fn next_value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    it.next().with_context(|| format!("{flag} needs a value"))
}

/// Parse `BASE,STRIDE,W,H` (each hex or decimal).
fn parse_fb(v: &str) -> Result<Framebuffer> {
    let parts: Vec<&str> = v.split(',').collect();
    let [base, stride, width, height] = parts.as_slice() else {
        bail!("--fb takes BASE,STRIDE,W,H");
    };
    let fb = Framebuffer {
        base: parse_num(base)? as usize,
        stride: parse_num(stride)? as usize,
        width: parse_num(width)? as usize,
        height: parse_num(height)? as usize,
    };
    if fb.width == 0 || fb.height == 0 {
        bail!("--fb width and height must be non-zero");
    }
    Ok(fb)
}

/// Parse `LEVEL:PERIOD_STEPS` for `--irl`; the level must be 1..=15.
fn parse_irl(v: &str) -> Result<(u8, u64)> {
    let Some((level, period)) = v.split_once(':') else {
        bail!("--irl takes LEVEL:PERIOD_STEPS");
    };
    let level = parse_num(level)?;
    if !(1..=15).contains(&level) {
        bail!("--irl level {level} is outside 1..=15");
    }
    Ok((level as u8, parse_num(period)?))
}

/// Parse `ADDR:LEN` for `--dump` (hex address, decimal or hex length).
fn parse_dump(v: &str) -> Result<(u32, usize)> {
    let Some((addr, len)) = v.split_once(':') else {
        bail!("--dump takes ADDR:LEN");
    };
    Ok((parse_hex_addr(addr)?, parse_num(len)? as usize))
}

/// Parse an even-length string of hex digits into bytes (`903c64` gives three bytes).
fn parse_hex_bytes(v: &str) -> Result<Vec<u8>> {
    if v.is_empty() || !v.len().is_multiple_of(2) {
        bail!("hex bytes must be a non-empty, even number of hex digits: {v}");
    }
    (0..v.len())
        .step_by(2)
        .map(|i| {
            let pair = v.get(i..i + 2).with_context(|| format!("bad hex bytes {v}"))?;
            u8::from_str_radix(pair, 16).with_context(|| format!("bad hex bytes {v}"))
        })
        .collect()
}

/// A pen event at a given cycle: the pen goes down at LCD pixel `(x, y)` or lifts.
struct TouchInject {
    cycle: u64,
    x: f64,
    y: f64,
    down: bool,
}

/// A front-panel switch event at a given cycle: a tap (press, then release after the panel's tap
/// time) or, with `down`/`up`, a press or release that stays as it is.
struct SwitchTapInject {
    cycle: u64,
    switch: machine::panel::Switch,
    state: Option<bool>,
}

/// Parse `CYCLE:NAME[:down|up]` for `--tap-at`, where NAME is a firmware switch name such as `MODE`,
/// `INC` or `BANK_DWN` (see `Switch::name`, case-insensitive). Without a state the switch is tapped.
fn parse_tap_at(v: &str) -> Result<SwitchTapInject> {
    let parts: Vec<&str> = v.split(':').collect();
    let (cycle, name, state) = match parts.as_slice() {
        [c, n] => (*c, *n, None),
        [c, n, "down"] => (*c, *n, Some(true)),
        [c, n, "up"] => (*c, *n, Some(false)),
        _ => bail!("--tap-at takes CYCLE:NAME or CYCLE:NAME:down|up"),
    };
    let switch = machine::panel::Switch::ALL
        .into_iter()
        .find(|s| s.name().eq_ignore_ascii_case(name))
        .with_context(|| format!("--tap-at: unknown switch {name}"))?;
    Ok(SwitchTapInject { cycle: parse_num(cycle)?, switch, state })
}

/// Parse `CYCLE:X:Y:down|up` for `--touch-at` (X and Y are LCD pixels, `0..320` by `0..240`).
fn parse_touch_at(v: &str) -> Result<TouchInject> {
    let parts: Vec<&str> = v.split(':').collect();
    let [cycle, x, y, state] = parts.as_slice() else {
        bail!("--touch-at takes CYCLE:X:Y:down|up");
    };
    let down = match *state {
        "down" => true,
        "up" => false,
        other => bail!("--touch-at state must be down or up, not {other}"),
    };
    Ok(TouchInject { cycle: parse_num(cycle)?, x: x.parse()?, y: y.parse()?, down })
}

/// Parse `STEP:CH:HEXBYTES` for `--serial-at`; the channel is 1 (SCI), 2 (SCIF) or 3 (UART).
fn parse_serial_at(v: &str) -> Result<SerialInject> {
    let parts: Vec<&str> = v.split(':').collect();
    let [step, channel, bytes] = parts.as_slice() else {
        bail!("--serial-at takes STEP:CH:HEXBYTES");
    };
    let channel = parse_num(channel)?;
    if !(1..=3).contains(&channel) {
        bail!("--serial-at channel {channel} must be 1 (SCI), 2 (SCIF) or 3 (UART)");
    }
    Ok(SerialInject { cycle: parse_num(step)?, channel: channel as u8, bytes: parse_hex_bytes(bytes)? })
}

/// Print `count` SH-4 instructions starting at `addr` (RAM only), one per line.
fn print_disasm(m: &mut Machine, addr: u32, count: usize) {
    eprintln!("disasm {addr:08x} {count}:");
    if !range_is_ram(addr, count * 2, true) {
        eprintln!("(skipped: not RAM)");
        return;
    }
    let bytes = read_bytes(m, addr, count * 2);
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        let pc = addr.wrapping_add(2 * i as u32);
        let op = u16::from_le_bytes([pair[0], pair[1]]);
        eprintln!("  {pc:08x}: {op:04x}  {}", sh4::disassemble(op, pc));
    }
}

/// Parse `ADDR:COUNT:LEN` for `--dump-deref` (hex address, decimal or hex count and length).
fn parse_dump_deref(v: &str) -> Result<(u32, u32, usize)> {
    let parts: Vec<&str> = v.split(':').collect();
    let [addr, count, len] = parts.as_slice() else {
        bail!("--dump-deref takes ADDR:COUNT:LEN");
    };
    Ok((parse_hex_addr(addr)?, parse_num(count)? as u32, parse_num(len)? as usize))
}

fn parse_args() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mut args = Args {
        package: String::new(),
        steps: 50_000_000,
        steps_given: false,
        cycles: None,
        idle_skip: false,
        no_idle_skip: false,
        idle_profile: false,
        live_chord: false,
        trace_from: None,
        trace_count: 200,
        quiet_io: false,
        screenshot: None,
        fb: Framebuffer::default(),
        window: false,
        break_pc: Vec::new(),
        trace_pc: Vec::new(),
        trace_pc_limit: 400,
        record_loop: None,
        record_loop_iters: 3,
        esp_log: None,
        dsp_probe: None,
        no_dsp: false,
        dsp_audio_raw: None,
        dsp_taps_raw: None,
        dsp_engine: machine::dsp::DspEngine::Native,
        esp_image: None,
        esp_log_limit: None,
        save_state: None,
        load_state: None,
        dumps: Vec::new(),
        dump_bins: Vec::new(),
        deref_dumps: Vec::new(),
        disasm: Vec::new(),
        watch: Vec::new(),
        watch_from: 0,
        watch_limit: 300,
        irl: Vec::new(),
        dma_latency: None,
        audio_raw: None,
        serial_at: Vec::new(),
        cost_window: None,
        touch_at: Vec::new(),
        tap_at: Vec::new(),
        skip: 0,
        audio_period: DEFAULT_AUDIO_PERIOD,
        live_bench: None,
        jit: false,
        jit_async: false,
        jit_verify: None,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--steps" => {
                args.steps = parse_num(&next_value(&mut it, "--steps")?)?;
                args.steps_given = true;
            }
            "--cycles" => args.cycles = Some(parse_num(&next_value(&mut it, "--cycles")?)?),
            "--idle-skip" => args.idle_skip = true,
            "--no-idle-skip" => args.no_idle_skip = true,
            "--idle-profile" => args.idle_profile = true,
            "--live-chord" => args.live_chord = true,
            "--jit" => args.jit = true,
            "--jit-async" => {
                args.jit = true;
                args.jit_async = true;
            }
            "--jit-verify" => args.jit_verify = Some(parse_num(&next_value(&mut it, "--jit-verify")?)?),
            "--trace-from" => args.trace_from = Some(parse_num(&next_value(&mut it, "--trace-from")?)?),
            "--trace-count" => args.trace_count = parse_num(&next_value(&mut it, "--trace-count")?)?,
            "--quiet-io" => args.quiet_io = true,
            "--screenshot" => args.screenshot = Some(next_value(&mut it, "--screenshot")?),
            "--fb" => args.fb = parse_fb(&next_value(&mut it, "--fb")?)?,
            "--window" => args.window = true,
            "--break-pc" => args.break_pc.push(parse_hex_addr(&next_value(&mut it, "--break-pc")?)?),
            "--esp-log" => args.esp_log = Some(next_value(&mut it, "--esp-log")?),
            "--dsp-probe" => args.dsp_probe = Some(next_value(&mut it, "--dsp-probe")?),
            "--no-dsp" => args.no_dsp = true,
            "--dsp-audio-raw" => args.dsp_audio_raw = Some(next_value(&mut it, "--dsp-audio-raw")?),
            "--dsp-taps-raw" => args.dsp_taps_raw = Some(next_value(&mut it, "--dsp-taps-raw")?),
            "--dsp-engine" => {
                args.dsp_engine = match next_value(&mut it, "--dsp-engine")?.as_str() {
                    "native" => machine::dsp::DspEngine::Native,
                    "interp" => machine::dsp::DspEngine::Interpreter,
                    other => bail!("--dsp-engine takes native or interp, not {other}"),
                };
            }
            "--esp-image" => args.esp_image = Some(next_value(&mut it, "--esp-image")?),
            "--esp-log-limit" => {
                args.esp_log_limit = Some(usize::try_from(parse_num(&next_value(&mut it, "--esp-log-limit")?)?)?);
            }
            "--save-state" => args.save_state = Some(next_value(&mut it, "--save-state")?),
            "--load-state" => args.load_state = Some(next_value(&mut it, "--load-state")?),
            "--trace-pc" =>args.trace_pc.push(parse_hex_addr(&next_value(&mut it, "--trace-pc")?)?),
            "--record-loop" => args.record_loop = Some(parse_hex_addr(&next_value(&mut it, "--record-loop")?)?),
            "--record-loop-iters" => args.record_loop_iters = next_value(&mut it, "--record-loop-iters")?.parse()?,
            "--trace-pc-limit" => args.trace_pc_limit = next_value(&mut it, "--trace-pc-limit")?.replace('_', "").parse()?,
            "--dump" => args.dumps.push(parse_dump(&next_value(&mut it, "--dump")?)?),
            "--dump-bin" => {
                let v = next_value(&mut it, "--dump-bin")?;
                let parts: Vec<&str> = v.splitn(3, ':').collect();
                let [addr, len, path] = parts.as_slice() else {
                    bail!("--dump-bin takes ADDR:LEN:PATH");
                };
                args.dump_bins.push((parse_hex_addr(addr)?, parse_num(len)? as usize, (*path).to_string()));
            }
            "--dump-deref" => args.deref_dumps.push(parse_dump_deref(&next_value(&mut it, "--dump-deref")?)?),
            "--disasm" => args.disasm.push(parse_dump(&next_value(&mut it, "--disasm")?)?),
            "--watch" => args.watch.push(parse_hex_addr(&next_value(&mut it, "--watch")?)?),
            "--watch-from" => args.watch_from = parse_num(&next_value(&mut it, "--watch-from")?)?,
            "--watch-limit" => args.watch_limit = parse_num(&next_value(&mut it, "--watch-limit")?)?,
            "--irl" => args.irl.push(parse_irl(&next_value(&mut it, "--irl")?)?),
            "--dma-latency" => args.dma_latency = Some(parse_num(&next_value(&mut it, "--dma-latency")?)?),
            "--audio-raw" => args.audio_raw = Some(next_value(&mut it, "--audio-raw")?),
            "--serial-at" => args.serial_at.push(parse_serial_at(&next_value(&mut it, "--serial-at")?)?),
            "--cost-window" => args.cost_window = Some(parse_num(&next_value(&mut it, "--cost-window")?)?),
            "--touch-at" => args.touch_at.push(parse_touch_at(&next_value(&mut it, "--touch-at")?)?),
            "--tap-at" => args.tap_at.push(parse_tap_at(&next_value(&mut it, "--tap-at")?)?),
            "--skip" => args.skip = parse_num(&next_value(&mut it, "--skip")?)?,
            "--audio-period" => args.audio_period = parse_num(&next_value(&mut it, "--audio-period")?)?,
            "--live-bench" => {
                let secs: f64 = next_value(&mut it, "--live-bench")?.parse()?;
                if !(secs.is_finite() && secs > 0.0) {
                    bail!("--live-bench takes a positive number of seconds");
                }
                args.live_bench = Some(secs);
            }
            _ if a.starts_with("--") => bail!("unknown flag {a}"),
            _ => args.package = a,
        }
    }
    if args.package.is_empty() {
        bail!("{USAGE}");
    }
    // Stable sort: injections at the same step keep their command-line order.
    args.serial_at.sort_by_key(|s| s.cycle);
    args.touch_at.sort_by_key(|t| t.cycle);
    args.tap_at.sort_by_key(|t| t.cycle);
    Ok(args)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let pkg = vsynth_pkg::load(&args.package).with_context(|| format!("loading {}", args.package))?;
    let xt = matches!(pkg.model, vsynth_pkg::Model::VSynthXt);
    eprintln!(
        "package: {} {} (OS {}), flash {} KiB, disk {} bytes",
        pkg.model.name(),
        pkg.known_build.unwrap_or("unknown build"),
        pkg.os_version.as_deref().unwrap_or("?"),
        pkg.flash.len() / 1024,
        pkg.disk.len()
    );
    let nand = nand_image(&pkg)?;
    match nand.cis_block {
        Some(block) => eprintln!("nand: CIS at block {block}"),
        None => eprintln!("nand: no CIS block found"),
    }
    eprintln!(
        "nand: {} raw bytes (SSFDC, {} zones){}",
        nand.raw.len(),
        nand.geometry.zones,
        if xt { " - attached to the XT bus" } else { " - not attached (V-Synth NAND interface unknown)" }
    );
    let nand_raw = xt.then_some(nand.raw);

    if let Some(&bad) = args.watch.iter().find(|&&a| !is_ram(a & 0x1FFF_FFFF, xt)) {
        bail!("--watch {bad:08x} is not in RAM, flash or XT area 2");
    }

    let mut m = Machine::new(pkg.flash, machine_model(pkg.model), nand_raw);
    m.board.log_new_io = !args.quiet_io;
    for &(level, period) in &args.irl {
        m.board.irl_sources.push(IrlSource::new(level, period));
    }
    m.board.soc.dmac.latency_cycles = args.dma_latency.unwrap_or(0);
    // The DMA engine is opt-in: without any of the new flags the DMAC registers stay plain storage,
    // so the boot behaves as it did before the DMAC was modelled.
    m.board.soc.dmac.enabled = args.dma_latency.is_some() || args.audio_raw.is_some() || !args.irl.is_empty();
    if args.audio_raw.is_some() {
        m.board.audio_capture_limit = AUDIO_CAPTURE_LIMIT;
    }
    if let Some(path) = &args.load_state {
        let flags_irl = std::mem::take(&mut m.board.irl_sources);
        let (latency, enabled, limit) =
            (m.board.soc.dmac.latency_cycles, m.board.soc.dmac.enabled, m.board.audio_capture_limit);
        m = Machine::load_state(std::path::Path::new(path)).with_context(|| format!("loading state {path}"))?;
        m.board.log_new_io = !args.quiet_io;
        // Command-line audio/IRL settings win over the snapshot's; live mode installs its own IRL.
        if args.window || args.live_bench.is_some() {
            m.board.irl_sources.clear();
        } else if !flags_irl.is_empty() {
            // Keep the snapshot's own sources when they match the flags: a fresh source would lose a
            // pending request and so change the run.
            let same = flags_irl.iter().all(|f| {
                m.board.irl_sources.iter().any(|s| s.level == f.level && s.period_steps == f.period_steps)
            });
            if !same {
                m.board.irl_sources = flags_irl;
            }
        }
        if enabled {
            m.board.soc.dmac.enabled = true;
            m.board.soc.dmac.latency_cycles = latency;
        }
        m.board.audio_capture_limit = m.board.audio_capture_limit.max(limit);
        m.board.audio_capture.clear();
        eprintln!("state: loaded {path} at step {}", m.steps);
    }

    configure_idle(&mut m, &args);
    let esp_on = args.esp_log.is_some() || args.esp_image.is_some();
    if esp_on && (args.window || args.live_bench.is_some()) {
        bail!("--esp-log and --esp-image apply to batch runs only");
    }
    m.board.esp.log_enabled |= esp_on;
    if let Some(limit) = args.esp_log_limit {
        m.board.esp.log_limit = limit;
    }
    if args.jit || args.jit_async || args.jit_verify.is_some() {
        if args.idle_profile {
            bail!("--jit cannot be combined with --idle-profile (profiling counts every step)");
        }
        m.enable_jit().map_err(|e| anyhow::anyhow!("enabling the JIT: {e}"))?;
        if args.jit_async {
            m.set_jit_async(true).map_err(|e| anyhow::anyhow!("the JIT compile thread: {e}"))?;
        }
    }
    if let Some(blocks) = args.jit_verify {
        if args.window || args.live_bench.is_some() {
            bail!("--jit-verify runs in batch mode only");
        }
        return run_verify(&mut m, &args, blocks);
    }

    m.board.dsp_enabled = !args.no_dsp;
    m.board.dsp.set_engine(args.dsp_engine);
    if args.dsp_audio_raw.is_some() {
        m.board.dsp.set_capture_limit(usize::MAX);
    }
    if args.dsp_taps_raw.is_some() {
        m.board.dsp.set_taps_limit(usize::MAX);
    }

    if args.window || args.live_bench.is_some() {
        let opts = live::Options {
            model: pkg.model.name(),
            os: pkg.os_version.as_deref().unwrap_or("?").to_owned(),
            fb: args.fb,
            skip: args.skip,
            audio_period: args.audio_period,
            bench_secs: args.live_bench,
            bench_chord: args.live_chord,
        };
        return live::run(m, opts);
    }

    if let Some(path) = &args.dsp_probe {
        return dsp_probe::run_probe(&m.board.dsp, path);
    }
    let hot = run_batch(&mut m, &args);
    finish_batch(&mut m, &args, &hot, xt)
}

/// Save the snapshot, print the batch reports and write the requested outputs.
fn finish_batch(m: &mut Machine, args: &Args, hot: &HashMap<u32, u64>, xt: bool) -> Result<()> {
    if let Some(path) = &args.save_state {
        m.save_state(std::path::Path::new(path)).with_context(|| format!("saving state {path}"))?;
        eprintln!("state: saved {path} at step {}", m.steps);
    }
    print_report(m, hot);
    print_dma_irl_report(m);
    print_idle(m, args);
    if args.esp_log.is_some() || args.esp_image.is_some() {
        write_esp_outputs(&m.board.esp, args)?;
    }
    if let Some(path) = &args.dsp_audio_raw {
        let mut bytes = Vec::with_capacity(m.board.dsp.capture().len() * 8);
        for [l, r] in m.board.dsp.capture() {
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        std::fs::write(path, &bytes).with_context(|| format!("writing {path}"))?;
        eprintln!(
            "dsp audio raw: {path} ({} frames, {} input underrun frames, {} dropped output frames)",
            m.board.dsp.capture().len(),
            m.board.dsp.underruns(),
            m.board.dsp.dropped_frames()
        );
    }
    if let Some(path) = &args.dsp_taps_raw {
        let mut bytes = Vec::with_capacity(m.board.dsp.taps().len() * 32);
        for frame in m.board.dsp.taps() {
            for w in frame {
                bytes.extend_from_slice(&w.to_le_bytes());
            }
        }
        std::fs::write(path, &bytes).with_context(|| format!("writing {path}"))?;
        eprintln!("dsp taps raw: {path} ({} frames, 8 taps 0xa0..0xa7)", m.board.dsp.taps().len());
    }
    if let Some(path) = &args.audio_raw {
        std::fs::write(path, &m.board.audio_capture).with_context(|| format!("writing {path}"))?;
        eprintln!("audio raw: {path} ({} bytes)", m.board.audio_capture.len());
    }
    print_dumps(m, args, xt);
    if let Some(path) = &args.screenshot {
        save_screenshot(m, path, args.fb)?;
    }
    Ok(())
}

/// Choose idle-loop skipping: on by default in live mode (`--no-idle-skip` turns it off), opt-in
/// for batch runs (`--idle-skip`). Profiling counts loop iterations and never skips.
fn configure_idle(m: &mut Machine, args: &Args) {
    let live_mode = args.window || args.live_bench.is_some();
    m.idle_profile = args.idle_profile;
    m.idle_skip = if live_mode { !args.no_idle_skip } else { args.idle_skip } && !args.idle_profile;
}

/// `part` as a percentage of `whole`, for reports.
#[allow(clippy::cast_precision_loss, reason = "instruction counts stay far below 2^52")]
fn percent(part: u64, whole: u64) -> f64 {
    part as f64 * 100.0 / whole as f64
}

/// Print the clock summary and, when profiling, the idle-loop profile.
fn print_idle(m: &mut Machine, args: &Args) {
    eprintln!(
        "clock: {} cycles, {} steps executed, {} instructions retired, {} cycles skipped by idle-loop skipping",
        m.cycles, m.steps, m.cpu.retired, m.skipped_cycles
    );
    if let Some(j) = m.jit_stats() {
        eprintln!("jit-stats: {j:?}");
    }
    let dsp = m.board.dsp.cost();
    eprintln!("dsp-cost: {} frames, {:.3} s wall in DSP frames", dsp.frames, dsp.run_time.as_secs_f64());
    if let Some(s) = dsp.native {
        eprintln!(
            "dsp-native: {} kernel frames, {} interpreter frames, {} compiles, {} kernels adopted, {} failed",
            s.native, s.interpreted, s.compiles, s.adopted, s.failed
        );
    }
    if let Some(g) = dsp.gate {
        eprintln!("dsp-gate: {}", g.replace('\n', " | "));
    }
    if m.idle_skip {
        let s = m.idle.stats;
        eprintln!(
            "idle-skip: {} iterations observed, {} accepted, rejected [state {}, store {}, load {}, net {}, ack {}], {} iterations skipped, {} DSP frames run inside skips",
            s.observed, s.accepted, s.rejected[0], s.rejected[1], s.rejected[2], s.rejected[3], s.rejected[4], s.skipped_iterations, s.quiet_frames
        );
    }
    if args.idle_profile {
        print_loop_profile(m);
    }
}

/// Print the idle-loop profile: the share of instructions in iterations that repeat the CPU state
/// (with and without memory writes or device accesses), then the ten loop heads with the most
/// repeated instructions and their disassembly.
fn print_loop_profile(m: &mut Machine) {
    let total = m.cpu.retired.max(1);
    let mut rows: Vec<(u32, machine::idle::LoopStat)> = m.idle.profile.iter().map(|(&pc, &s)| (pc, s)).collect();
    let pure: u64 = rows.iter().map(|r| r.1.instructions).sum();
    let repeated: u64 = rows.iter().map(|r| r.1.repeat_instructions).sum();
    eprintln!(
        "\nidle-loop profile over {total} retired instructions ({} loop heads):\n  store-free, device-free, identical-state iterations (exact skip candidates): {:.2}%\n  identical-state iterations of any kind: {:.2}%",
        rows.len(),
        percent(pure, total),
        percent(repeated, total)
    );
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.repeat_instructions));
    for (head, stat) in rows.iter().take(10) {
        eprintln!(
            "\nhead {head:08x}: {:.2}% identical-state ({:.2}% pure), back edge {:08x}; visits: {} with a memory write, {} with a device access, {} changed",
            percent(stat.repeat_instructions, total),
            percent(stat.instructions, total),
            stat.back_edge,
            stat.repeat_with_memory_write,
            stat.repeat_with_device,
            stat.changed
        );
        let end = stat.back_edge.wrapping_add(2);
        let mut at = *head;
        let mut shown = 0;
        while at >= *head && at <= end && shown < 16 {
            let op = sh4::Bus::read16(&mut m.board, at & 0x1FFF_FFFF);
            eprintln!("    {at:08x}: {op:04x}  {}", sh4::disassemble(op, at));
            at = at.wrapping_add(2);
            shown += 1;
        }
    }
}

/// Lockstep check of the JIT. The machine runs one unit of work at a time (a compiled block or one
/// interpreter step); an interpreter copy of the machine, forked at the start, runs the same number
/// of steps. After every unit the CPU state, step count and cycle count must agree, and every
/// 4096 units the full machine state must agree. Stops after `blocks` block runs or the step or
/// cycle limit. Serial injections (`--serial-at`) are not applied in this mode.
fn run_verify(m: &mut Machine, args: &Args, blocks: u64) -> Result<()> {
    /// Units between full-state comparisons.
    const CHECKPOINT_UNITS: u64 = 4096;
    if !args.serial_at.is_empty() {
        bail!("--jit-verify does not apply --serial-at injections");
    }
    let mut reference = m.fork().map_err(|e| anyhow::anyhow!("forking the interpreter copy: {e}"))?;
    // The reference steps one instruction at a time, without skipping: the JIT copy (which may
    // skip) must match plain stepping step for step.
    reference.idle_skip = false;
    // Logging is not machine state: both copies log nothing, so the comparison sees only state.
    m.board.log_new_io = false;
    reference.board.log_new_io = false;
    let cycle_limit = args.cycles.map_or(u64::MAX, |c| m.cycles.saturating_add(c));
    let step_limit = if args.cycles.is_some() && !args.steps_given { u64::MAX } else { args.steps };
    m.stop_at = cycle_limit;
    reference.stop_at = cycle_limit;
    let start_steps = m.steps;
    m.step_limit = start_steps.saturating_add(step_limit);
    reference.step_limit = m.step_limit;
    let start = Instant::now();
    let mut units = 0u64;
    let mut checkpoints = 0u64;
    loop {
        let runs = m.jit_stats().map_or(0, |s| s.runs);
        let done = m.steps - start_steps;
        if runs >= blocks || done >= step_limit || m.cycles >= cycle_limit {
            break;
        }
        let pc = m.cpu.pc;
        let executed = m.run_unit(step_limit - done);
        for _ in 0..executed {
            reference.step();
        }
        units += 1;
        let same = format!("{:?}", m.cpu) == format!("{:?}", reference.cpu)
            && m.steps == reference.steps
            && m.cycles == reference.cycles;
        if !same {
            verify_mismatch(m, &reference, pc, executed);
            bail!("JIT divergence in unit {units} (block start {pc:08x})");
        }
        if units.is_multiple_of(CHECKPOINT_UNITS) {
            checkpoints += 1;
            if m.state_bytes() != reference.state_bytes() {
                verify_mismatch(m, &reference, pc, executed);
                for ((name, a), (_, b)) in m.state_parts().iter().zip(reference.state_parts()) {
                    if *a != b {
                        eprintln!("  differs: {name} ({} vs {} bytes)", a.len(), b.len());
                    }
                }
                bail!("JIT divergence in machine state after unit {units} (block start {pc:08x})");
            }
        }
    }
    if m.state_bytes() != reference.state_bytes() {
        bail!("JIT divergence in machine state at the end of the run");
    }
    let stats = m.jit_stats().unwrap_or_default();
    eprintln!(
        "verify: identical over {units} units ({} block runs, {} interpreter steps), {} steps, {} cycles, {checkpoints} full-state checkpoints, {:.2}s",
        stats.runs,
        stats.fallback_steps,
        m.steps - start_steps,
        m.cycles,
        start.elapsed().as_secs_f64()
    );
    eprintln!(
        "jit: {} blocks compiled ({} failed), {} invalidated, {} flushes",
        stats.compiled, stats.compile_failures, stats.invalidated, stats.flushes
    );
    Ok(())
}

/// Print the first disagreement: the unit's start PC, what the unit contains, and both CPU states.
fn verify_mismatch(m: &mut Machine, reference: &Machine, pc: u32, executed: u64) {
    eprintln!("verify: MISMATCH: unit at {pc:08x} executed {executed} steps");
    eprintln!("  jit:         pc={:08x} steps={} cycles={}", m.cpu.pc, m.steps, m.cycles);
    eprintln!("  interpreter: pc={:08x} steps={} cycles={}", reference.cpu.pc, reference.steps, reference.cycles);
    let (a, b) = (format!("{:?}", m.cpu), format!("{:?}", reference.cpu));
    if a != b {
        eprintln!("  jit cpu:         {a}");
        eprintln!("  interpreter cpu: {b}");
    }
    let mut at = pc;
    for _ in 0..16 {
        let op = sh4::Bus::read16(&mut m.board, at & 0x1FFF_FFFF);
        eprintln!("    {at:08x}: {op:04x}  {}", sh4::disassemble(op, at));
        at = at.wrapping_add(2);
    }
}

/// Steps between progress lines of a batch run.
const PROGRESS_STEPS: u64 = 10_000_000;

/// Run `args.steps` machine steps headless, sampling hot PCs and optionally tracing. The machine
/// samples the PCs itself (see `Machine::hot`), so the sample is the same with idle skipping on.
fn run_batch(m: &mut Machine, args: &Args) -> HashMap<u32, u64> {
    if let Some(head) = args.record_loop {
        record_loop(m, head, args.record_loop_iters);
        return HashMap::new();
    }
    // Addresses still armed; each is removed when it fires so it reports on the first hit only.
    let mut armed: HashSet<u32> = args.break_pc.iter().copied().collect();
    let mut trace_pc_hits = 0u64;
    // Last value seen at each `--watch` address, and how many changes have been seen so far.
    let watching = !args.watch.is_empty();
    let mut watch_last: Vec<Option<u32>> = vec![None; args.watch.len()];
    let mut watch_changes = 0u64;
    // Serial injections are sorted by cycle; `next_serial` is the first one not yet pushed.
    let serial = &args.serial_at;
    let mut next_serial = 0usize;
    let touches = &args.touch_at;
    let mut next_touch = 0usize;
    let taps = &args.tap_at;
    let mut next_tap = 0usize;
    // Idle-loop skipping is exact but jumps over instructions, so per-instruction debugging
    // (break, trace, watch) turns it off.
    let debugging = !armed.is_empty()
        || !args.trace_pc.is_empty()
        || args.trace_from.is_some()
        || watching;
    if debugging {
        m.idle_skip = false;
    }
    m.hot = Some(HashMap::new());
    let start = Instant::now();
    let start_steps = m.steps;
    let cycle_limit = args.cycles.map_or(u64::MAX, |c| m.cycles.saturating_add(c));
    let step_limit = if args.cycles.is_some() && !args.steps_given { u64::MAX } else { args.steps };
    let final_limit = start_steps.saturating_add(step_limit);
    // Progress lines fall on exact multiples of 10M steps; the machine stops on each one, so
    // skipping never passes it and the line shows the same state with or without skipping.
    let mut next_progress = start_steps.saturating_add(PROGRESS_STEPS);
    // With the JIT and no per-step debugging, whole units (blocks) run between the points where the
    // loop does its per-step work: serial injections and the limits.
    let fast = m.jit_stats().is_some() && !debugging;
    // `--cost-window`: the mark is taken when the run reaches the cycle, and the window's costs are
    // the difference to the end of the run. The run stops on the mark like on an injection.
    let mut window_start: Option<CostMark> = None;
    while m.steps < final_limit && m.cycles < cycle_limit {
        if window_start.is_none() && args.cost_window.is_some_and(|c| m.cycles >= c) {
            m.board.dsp.time_program = true;
            window_start = Some(CostMark::take(m));
        }
        m.step_limit = final_limit.min(next_progress);
        deliver_serial(m, serial, &mut next_serial);
        deliver_touch(m, touches, &mut next_touch);
        deliver_tap(m, taps, &mut next_tap);
        // Skipping may not pass the next serial, pen or switch injection or the cycle limit.
        let next_serial_cycle = serial.get(next_serial).map_or(u64::MAX, |s| s.cycle);
        let next_touch_cycle = touches.get(next_touch).map_or(u64::MAX, |t| t.cycle);
        let next_tap_cycle = taps.get(next_tap).map_or(u64::MAX, |t| t.cycle);
        let next_window_cycle = args.cost_window.filter(|&c| window_start.is_none() && c > m.cycles).unwrap_or(u64::MAX);
        m.stop_at = next_serial_cycle
            .min(next_touch_cycle)
            .min(next_tap_cycle)
            .min(next_window_cycle)
            .min(cycle_limit);
        if fast {
            m.run_unit(m.step_limit - m.steps);
        } else {
            let step = m.steps;
            if watching && step >= args.watch_from && step.is_multiple_of(256) {
                watch_words(m, args, &mut watch_last, &mut watch_changes);
            }
            if let Some(from) = args.trace_from
                && step >= from
                && step < from + args.trace_count
            {
                let pc = m.cpu.pc;
                let op = sh4::Bus::read16(&mut m.board, pc & 0x1FFF_FFFF);
                eprintln!(
                    "{step:>10} {pc:08x}: {op:04x}  {:<40} r0={:08x} r1={:08x} r2={:08x} r4={:08x} r15={:08x} sr={:08x}",
                    sh4::disassemble(op, pc),
                    m.cpu.r[0],
                    m.cpu.r[1],
                    m.cpu.r[2],
                    m.cpu.r[4],
                    m.cpu.r[15],
                    m.cpu.sr
                );
            }
            if !armed.is_empty() && armed.remove(&m.cpu.pc) {
                break_report(m, step);
            }
            if !args.trace_pc.is_empty() && trace_pc_hits < args.trace_pc_limit && args.trace_pc.contains(&m.cpu.pc) {
                trace_pc_hits += 1;
                let c = &m.cpu;
                eprintln!(
                    "tpc {:08x} step={step} sr={:08x} fpscr={:08x} r4={:08x} r5={:08x} r15={:08x} pr={:08x} ssr={:08x} spc={:08x}",
                    c.pc, c.sr, c.fpscr, c.r[4], c.r[5], c.r[15], c.pr, c.ssr, c.spc
                );
            }
            m.step();
        }
        if m.steps == next_progress {
            eprintln!("... {} steps, pc={:08x}", m.steps - start_steps, m.cpu.pc);
            next_progress = next_progress.saturating_add(PROGRESS_STEPS);
        }
    }
    let secs = start.elapsed().as_secs_f64();
    eprintln!(
        "\nran {} steps in {secs:.2}s ({:.1} MIPS); final pc={:08x} sr={:08x} sleeping={}",
        m.steps,
        m.steps as f64 / secs / 1e6,
        m.cpu.pc,
        m.cpu.sr,
        m.cpu.is_sleeping()
    );
    for item in &serial[next_serial..] {
        eprintln!("serial-in not fired (cycle {} ch {} beyond the run)", item.cycle, item.channel);
    }
    if let Some(w) = window_start {
        print_cost_window(m, &w);
    }
    m.hot.take().unwrap_or_default()
}

/// The machine's cost counters at one point of a run (`--cost-window`).
struct CostMark {
    at: Instant,
    cycles: u64,
    steps: u64,
    skipped: u64,
    jit: machine::JitStats,
    dsp: machine::dsp::DspCost,
}

impl CostMark {
    fn take(m: &Machine) -> Self {
        Self {
            at: Instant::now(),
            cycles: m.cycles,
            steps: m.steps,
            skipped: m.skipped_cycles,
            jit: m.jit_stats().unwrap_or_default(),
            dsp: m.board.dsp.cost(),
        }
    }
}

/// Print what the run spent between `w` and now: wall time, JIT compile, DSP program passes, the
/// kernel and interpreter frames, idle skipping, and the rest (SH-4 code, devices and the loop).
#[allow(clippy::cast_precision_loss, reason = "cost counters stay far below 2^52")]
fn print_cost_window(m: &Machine, w: &CostMark) {
    const HZ: f64 = 240e6;
    let wall = w.at.elapsed().as_secs_f64();
    let cycles = m.cycles - w.cycles;
    let emulated = cycles as f64 / HZ;
    let jit = m.jit_stats().unwrap_or_default();
    let compile = (jit.compile_nanos - w.jit.compile_nanos) as f64 / 1e9;
    let dsp = m.board.dsp.cost();
    let dsp_secs = (dsp.run_time - w.dsp.run_time).as_secs_f64();
    let (kern, interp) = match (dsp.native, w.dsp.native) {
        (Some(a), Some(b)) => (a.native - b.native, a.interpreted - b.interpreted),
        _ => (0, 0),
    };
    eprintln!(
        "cost-window: cycles {}..{} ({:.3} s emulated), wall {wall:.3} s = {:.1}% of a core at real time",
        w.cycles,
        m.cycles,
        emulated,
        wall / emulated * 100.0
    );
    eprintln!(
        "  cost-window jit: compile {compile:.3} s ({} blocks), SH-4 block steps {}, interpreter fallback steps {}, {} block runs",
        jit.compiled - w.jit.compiled,
        jit.block_steps - w.jit.block_steps,
        jit.fallback_steps - w.jit.fallback_steps,
        jit.runs - w.jit.runs
    );
    eprintln!(
        "  cost-window idle-skip: {:.1}% of the window's cycles ({} steps executed)",
        (m.skipped_cycles - w.skipped) as f64 / cycles.max(1) as f64 * 100.0,
        m.steps - w.steps
    );
    eprintln!(
        "  cost-window dsp: {dsp_secs:.3} s in DSP program passes ({} frames), kernel {kern} / interpreter {interp} frames",
        dsp.frames - w.dsp.frames
    );
    eprintln!("  cost-window rest (SH-4 code, devices, loop): {:.3} s", wall - compile - dsp_secs);
}

/// Diagnostic: step to `head` and print the bus accesses of `iters` whole iterations of the loop
/// it heads (each access with its PC, region, direction and value; stores into RAM with the
/// value they overwrite), then the cycle, step and retired counts per iteration.
fn record_loop(m: &mut Machine, head: u32, iters: u64) {
    m.idle_skip = false;
    let mut guard = 0u64;
    while m.cpu.pc != head {
        m.step();
        guard += 1;
        if guard > 100_000_000 {
            eprintln!("record-loop: head {head:08x} not reached");
            return;
        }
    }
    for it in 0..iters {
        let (c0, s0, r0) = (m.cycles, m.steps, m.cpu.retired);
        let regs0 = m.cpu.clone();
        let mut obs = machine::idle::Observation::default();
        loop {
            m.step_recorded(&mut obs);
            if m.cpu.pc == head {
                break;
            }
        }
        let log = &obs.log;
        eprintln!(
            "iteration {it}: cycles={} steps={} retired={} accesses={} same_arch_state={}",
            m.cycles - c0,
            m.steps - s0,
            m.cpu.retired - r0,
            log.len(),
            regs0.same_architectural_state(&m.cpu)
        );
        for a in log {
            let old = a.old.map_or(String::new(), |o| format!(" old={o:08x}"));
            eprintln!(
                "  {:08x}: {} {:?} {:08x} size={} value={:08x}{old}",
                a.pc,
                if a.write { "W" } else { "R" },
                a.region,
                a.addr,
                a.size,
                a.value
            );
        }
    }
}

/// Apply every pen event that is due at the current cycle through `Machine::set_touch`.
/// Tap every front-panel switch that is due at the current cycle (`Machine::tap_switch`).
fn deliver_tap(m: &mut Machine, taps: &[SwitchTapInject], next: &mut usize) {
    while *next < taps.len() && m.cycles >= taps[*next].cycle {
        let t = &taps[*next];
        match t.state {
            None => m.tap_switch(t.switch),
            Some(down) => m.set_switch(t.switch, down),
        }
        eprintln!("tap-in cycle={} switch={} state={:?}", m.cycles, t.switch.name(), t.state);
        *next += 1;
    }
}

fn deliver_touch(m: &mut Machine, touches: &[TouchInject], next: &mut usize) {
    while *next < touches.len() && m.cycles >= touches[*next].cycle {
        let t = &touches[*next];
        m.set_touch(t.x, t.y, t.down);
        eprintln!("touch-in cycle={} x={} y={} down={}", m.cycles, t.x, t.y, t.down);
        *next += 1;
    }
}

/// Push every serial injection that is due at the current cycle into the receive queues.
fn deliver_serial(m: &mut Machine, serial: &[SerialInject], next: &mut usize) {
    // One comparison per step in the common case: only the next pending entry is checked.
    while *next < serial.len() && m.cycles >= serial[*next].cycle {
        let item = &serial[*next];
        if item.channel == 3 {
            m.board.uart.rx_push(&item.bytes);
        } else {
            m.board.soc.serial_rx_push(item.channel, &item.bytes);
        }
        eprintln!("serial-in cycle={} ch={} bytes={}", m.cycles, item.channel, hex_compact(&item.bytes));
        *next += 1;
    }
}

/// Lower-case hex without separators, e.g. `903c64`.
fn hex_compact(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Sample each `--watch` longword and print a line to stderr when it changed since the last sample.
/// The first sample only sets the baseline. Reads go through the bus on RAM/flash addresses, so
/// they do not touch the I/O statistics.
fn watch_words(m: &mut Machine, args: &Args, last: &mut [Option<u32>], changes: &mut u64) {
    for (&addr, seen) in args.watch.iter().zip(last.iter_mut()) {
        let value = sh4::Bus::read32(&mut m.board, addr & 0x1FFF_FFFF);
        let old = seen.replace(value);
        if let Some(old) = old
            && old != value
        {
            *changes += 1;
            if *changes <= args.watch_limit {
                eprintln!(
                    "watch {addr:08x} step={} pc={:08x} sr={:08x} old={old:08x} new={value:08x}",
                    m.steps, m.cpu.pc, m.cpu.sr
                );
            }
        }
    }
}

/// Print a one-time report for the breakpoint the CPU is about to execute: registers, the code
/// around it, and 32 bytes at each of r4..r6 (physical, via the bus).
fn break_report(m: &mut Machine, step: u64) {
    let pc = m.cpu.pc;
    let r = m.cpu.r;
    eprintln!("break {pc:08x} at step {step} cycle {}:", m.cycles);
    for row in 0..4 {
        let k = row * 4;
        eprintln!("  r{k:<2}..r{:<2}: {:08x} {:08x} {:08x} {:08x}", k + 3, r[k], r[k + 1], r[k + 2], r[k + 3]);
    }
    eprintln!(
        "  pr={:08x} sr={:08x} gbr={:08x} vbr={:08x} macl={:08x} mach={:08x} fpul={:08x}",
        m.cpu.pr, m.cpu.sr, m.cpu.gbr, m.cpu.vbr, m.cpu.macl, m.cpu.mach, m.cpu.fpul
    );
    eprintln!(
        "  spc={:08x} ssr={:08x} sgr={:08x} expevt={:03x} intevt={:03x} tea={:08x} tra={:08x}",
        m.cpu.spc, m.cpu.ssr, m.cpu.sgr, m.cpu.ccn.expevt, m.cpu.ccn.intevt, m.cpu.ccn.tea, m.cpu.ccn.tra
    );
    let soc_regs = [("icr", 0xFFD0_0000u32, 2u8), ("ipra", 0xFFD0_0004, 2), ("iprd", 0xFFD0_0010, 2), ("scscr1", 0xFFE0_0008, 1), ("scscr2", 0xFFE8_0008, 2), ("iprb", 0xFFD0_0008, 2), ("iprc", 0xFFD0_000C, 2)];
    let soc_line: Vec<String> =
        soc_regs.iter().map(|&(name, addr, size)| format!("{name}={:04x}", m.board.soc.read(addr, size))).collect();
    eprintln!("  soc: {}", soc_line.join(" "));
    eprintln!("  code: 16 instructions from {:08x}", pc.wrapping_sub(0x10));
    for i in 0..16u32 {
        let a = pc.wrapping_sub(0x10).wrapping_add(2 * i);
        let op = sh4::Bus::read16(&mut m.board, a & 0x1FFF_FFFF);
        eprintln!("    {a:08x}: {op:04x}  {}", sh4::disassemble(op, a));
    }
    for (name, reg) in [("r4", r[4]), ("r5", r[5]), ("r6", r[6])] {
        let a = reg & 0x1FFF_FFFF;
        let bytes: Vec<u8> = (0..32u32).map(|k| sh4::Bus::read8(&mut m.board, a.wrapping_add(k))).collect();
        eprintln!("  mem@{name} ({a:08x}): {}", hex(&bytes));
    }
}

/// Print the end-of-run report: hot PCs, unmodelled I/O, serial output, video state.
fn print_report(m: &mut Machine, hot: &HashMap<u32, u64>) {
    let mut hot: Vec<_> = hot.iter().map(|(&pc, &n)| (pc, n)).collect();
    // Ties by PC: the map iterates in hash order, which differs between runs.
    hot.sort_by_key(|&(pc, n)| (std::cmp::Reverse(n), pc));
    eprintln!("\nhot PCs (sampled):");
    // `POC_HOT_ALL=N` lists the N hottest PCs instead of 12 (diagnostic).
    let shown = std::env::var("POC_HOT_ALL").ok().and_then(|s| s.parse().ok()).unwrap_or(12);
    for (pc, n) in hot.iter().take(shown) {
        let op = sh4::Bus::read16(&mut m.board, pc & 0x1FFF_FFFF);
        eprintln!("  {pc:08x} x{n:<6} {}", sh4::disassemble(op, *pc));
    }

    eprintln!("\nunmodelled I/O ({} addresses):", m.board.io_log.len());
    for (addr, s) in &m.board.io_log {
        eprintln!(
            "  {addr:08x}  R{:<8} W{:<8} last_w={:#010x} first_pc={:08x}",
            s.reads, s.writes, s.last_write, s.first_pc
        );
    }
    if !m.board.soc.unknown.is_empty() {
        eprintln!("\nunknown on-chip registers:");
        for (addr, n) in &m.board.soc.unknown {
            eprintln!("  {addr:08x} x{n}");
        }
    }
    dump_serial("SCI (channel 1)", &m.board.soc.sci_out);
    dump_serial("SCIF (channel 2)", &m.board.soc.scif_out);
    print_uart(&m.board.uart);
    print_panel(&m.board.panel);
    print_nand(&m.board);

    eprintln!("\ninterrupts accepted:");
    for (intevt, n) in &m.board.irq_counts {
        eprintln!("  INTEVT {intevt:#05x} x{n}");
    }
    eprintln!("SCI RX interrupts (INTEVT 0x500): {}", m.board.irq_counts.get(&0x500).copied().unwrap_or(0));

    let video = &m.board.video;
    let vram_nonzero = video.vram().iter().filter(|&&b| b != 0).count();
    eprintln!("\nvideo regs: {}", hex(video.regs()));
    eprintln!("video writes: {}", video.writes);
    eprintln!("video vram non-zero: {vram_nonzero} of {} bytes", video.vram().len());
    eprintln!("video palette 0..=8 (r g b):");
    for (i, [r, g, b]) in video.palette()[..=8].iter().enumerate() {
        eprintln!("  [{i:3}] {r:02x} {g:02x} {b:02x}");
    }
}

/// Print the external-interrupt, DMA and audio-capture state. Each part is printed only when the
/// feature was used, so runs without the new flags keep their report unchanged.
fn print_dma_irl_report(m: &Machine) {
    if !m.board.irl_sources.is_empty() {
        eprintln!("\nirl sources:");
        for s in &m.board.irl_sources {
            eprintln!(
                "  level {:2} (INTEVT {:#05x}) period {:>10}: raised {}, acked {}, missed {}, pending {}",
                s.level,
                s.intevt(),
                s.period_steps,
                s.raised,
                s.acked,
                s.missed,
                s.pending
            );
        }
    }
    let dmac = &m.board.soc.dmac;
    if dmac.used() {
        eprintln!(
            "\ndma: DMAOR {:08x}, job completion latency {} steps (DREQ-paced channels: started = units, completed = blocks)",
            dmac.dmaor, dmac.latency_cycles
        );
        for (ch, (c, s)) in dmac.channels.iter().zip(&dmac.stats).enumerate() {
            if s.started == 0 {
                continue;
            }
            eprintln!(
                "  ch{ch}: started {}, completed {}, bytes {}; last SAR={:08x} DAR={:08x} DMATCR={:06x} CHCR={:08x}",
                s.started, s.completed, s.bytes, s.last.sar, s.last.dar, s.last.tcr, s.last.chcr
            );
            eprintln!("       now SAR={:08x} DAR={:08x} DMATCR={:06x} CHCR={:08x}", c.sar, c.dar, c.tcr, c.chcr);
        }
    }
    let (frames, edges, irq0, dint) = m.board.dsp.stats();
    eprintln!("dsp: frames {frames}, DINT edges {edges}, IRQ0 falls {irq0}, DINT level {dint:#x}");
    eprintln!(
        "dsp audio: input underrun frames {}, dropped output frames {}, stale words discarded {}",
        m.board.dsp.underruns(),
        m.board.dsp.dropped_frames(),
        m.board.dsp.discarded_words()
    );
    let (eram_or, eram_max) = m.board.dsp.eram_addr_stats();
    eprintln!("dsp eram: address bits used {eram_or:#x}, max address {eram_max:#x} (this run only)");
    if m.board.audio_capture_limit > 0 {
        let cap = &m.board.audio_capture;
        eprintln!("\naudio dma transfers to area 1 (jobs, or DREQ units): {}", m.board.audio_dma_jobs);
        eprintln!("audio captured: {} bytes", cap.len());
        eprintln!("  first {} bytes: {}", cap.len().min(AUDIO_SHOW), hex(&cap[..cap.len().min(AUDIO_SHOW)]));
    }
}

/// Print the internal NAND chip's bus activity: command totals, the last eight commands, data
/// cycles and whether the array was modified.
/// Print the ESP host-port counters and write the requested log and image files.
fn write_esp_outputs(esp: &machine::esp::Esp, args: &Args) -> Result<()> {
    eprintln!("\nesp host port:");
    for (cmd, c) in &esp.counts {
        eprintln!(
            "  cmd {cmd:02x}: writes {} reads {} distinct slots written {}",
            c.writes,
            c.reads,
            esp.distinct_slots(*cmd)
        );
    }
    eprintln!("  register writes {}, area-1 audio bytes {}", esp.reg_writes, esp.audio_bytes);
    if let Some(path) = &args.esp_log {
        esp.write_log(std::path::Path::new(path)).with_context(|| format!("writing {path}"))?;
        eprintln!("esp log: {path} ({} entries, {} dropped)", esp.log.len(), esp.log_dropped);
    }
    if let Some(path) = &args.esp_image {
        esp.write_image(std::path::Path::new(path)).with_context(|| format!("writing {path}"))?;
        eprintln!("esp image: {path} ({} slots)", esp.image.len());
    }
    Ok(())
}

fn print_nand(board: &machine::Board) {
    let Some(nand) = &board.nand else {
        eprintln!("\nnand: not attached");
        return;
    };
    let stats = &board.nand_stats;
    let last: Vec<String> = stats
        .last_commands
        .iter()
        .rev()
        .take(8)
        .rev()
        .map(|c| format!("{c:02x}"))
        .collect();
    eprintln!(
        "\nnand: commands {}, last 8 commands [{}], reads {}, writes {}, dirty {}",
        stats.total_commands(),
        last.join(" "),
        stats.reads,
        stats.writes,
        nand.dirty()
    );
    let latches: Vec<String> = stats.latch_history.iter().map(|v| format!("{v:02x}")).collect();
    eprintln!("nand latch writes (last {}): [{}]", latches.len(), latches.join(" "));
    eprintln!("nand command histogram:");
    for (cmd, n) in &stats.commands {
        eprintln!("  {cmd:02x} x{n}");
    }
}

/// Print the front-panel model's host traffic: packet totals, counts per status byte, and the
/// first packets verbatim.
fn print_panel(panel: &Panel) {
    eprintln!("\npanel: {} host packets", panel.host_packets);
    for (status, n) in &panel.by_status {
        eprintln!("  status {status:02x} -> {n}");
    }
    eprintln!("  first {} host packets:", panel.first_packets.len());
    for packet in &panel.first_packets {
        eprintln!("    {}", hex(packet));
    }
}

/// Whether a physical address is backed by RAM or flash (the XT also maps a second block at `0x0800_0000`).
fn is_ram(phys: u32, xt: bool) -> bool {
    (0x0000_0000..0x0400_0000).contains(&phys)
        || (xt && (0x0800_0000..0x0C00_0000).contains(&phys))
        || (0x0C00_0000..0x1000_0000).contains(&phys)
}

/// Whether all `len` bytes starting at virtual `addr` are RAM or flash.
fn range_is_ram(addr: u32, len: usize, xt: bool) -> bool {
    (0..len).all(|k| is_ram(addr.wrapping_add(k as u32) & 0x1FFF_FFFF, xt))
}

/// Read one byte per address through the bus; the caller has checked the range is RAM.
fn read_bytes(m: &mut Machine, addr: u32, len: usize) -> Vec<u8> {
    (0..len).map(|k| sh4::Bus::read8(&mut m.board, addr.wrapping_add(k as u32) & 0x1FFF_FFFF)).collect()
}

/// Read a little-endian u32 through the bus; the caller has checked the range is RAM.
fn read_u32(m: &mut Machine, addr: u32) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|k| {
        sh4::Bus::read8(&mut m.board, addr.wrapping_add(k as u32) & 0x1FFF_FFFF)
    }))
}

/// Print `bytes` as a hex dump, 16 per line, each line starting with its virtual address.
fn print_hex_dump(base: u32, bytes: &[u8]) {
    for (line, chunk) in bytes.chunks(16).enumerate() {
        let addr = base.wrapping_add((line * 16) as u32);
        let ascii: String = chunk.iter().map(|&b| if (0x20..0x7F).contains(&b) { char::from(b) } else { '.' }).collect();
        eprintln!("{addr:08x}  {:<47}  |{ascii}|", hex(chunk));
    }
}

/// The first NUL-terminated printable ASCII string of at most 32 characters within `bytes`.
fn first_string(bytes: &[u8]) -> Option<String> {
    let printable = |b: u8| (0x20..0x7F).contains(&b);
    let mut i = 0;
    while i < bytes.len() {
        let mut j = i;
        while j < bytes.len() && printable(bytes[j]) {
            j += 1;
        }
        if j > i && j < bytes.len() && bytes[j] == 0 && j - i <= 32 {
            return Some(bytes[i..j].iter().map(|&b| char::from(b)).collect());
        }
        i = j + 1;
    }
    None
}

/// Print the UART registers' programming and its transmitted bytes (`--serial-at CYCLE:3:HEX`
/// injects received bytes).
fn print_uart(u: &machine::uart16550::Uart16550) {
    eprintln!(
        "UART: divisor {} (DLM:DLL = {:04x}, {} baud), LCR {:02x}, IER {:02x}, MCR {:02x}, FIFO {}, \
         rx {} overruns {}, tx overwrites {}, divisor writes {}",
        u.divisor(),
        u.divisor(),
        u.baud(),
        u.lcr(),
        u.ier(),
        u.mcr(),
        if u.fifo_enabled() { "on" } else { "off" },
        u.stats.rx_bytes,
        u.stats.rx_overruns,
        u.stats.tx_overwrites,
        u.stats.divisor_writes,
    );
    dump_serial("UART (channel 3, transmitted)", &u.tx_log);
}

/// Print the `--dump` and `--dump-deref` memory views. Reads go through the bus for RAM/flash
/// addresses only, after the batch report, so they do not affect the I/O statistics.
fn print_dumps(m: &mut Machine, args: &Args, xt: bool) {
    for (addr, len, path) in &args.dump_bins {
        if range_is_ram(*addr, *len, xt) {
            let bytes = read_bytes(m, *addr, *len);
            if let Err(e) = std::fs::write(path, &bytes) {
                eprintln!("dump-bin {path}: {e}");
            } else {
                eprintln!("dump-bin {addr:08x} {len} -> {path}");
            }
        }
    }
    for &(addr, len) in &args.dumps {
        eprintln!("dump {addr:08x} {len}:");
        if !range_is_ram(addr, len, xt) {
            eprintln!("(skipped: not RAM)");
            continue;
        }
        let bytes = read_bytes(m, addr, len);
        print_hex_dump(addr, &bytes);
    }
    for &(addr, count) in &args.disasm {
        print_disasm(m, addr, count);
    }
    for &(addr, count, len) in &args.deref_dumps {
        eprintln!("dump-deref {addr:08x} {count}:{len}:");
        let table_is_ram = (0..count).all(|i| range_is_ram(addr.wrapping_add(i.wrapping_mul(8)), 4, xt));
        if !table_is_ram {
            eprintln!("(skipped: not RAM)");
            continue;
        }
        for i in 0..count {
            let w = read_u32(m, addr.wrapping_add(i.wrapping_mul(8)));
            if w == 0 {
                continue;
            }
            eprintln!("[{i}] {w:08x}");
            if !range_is_ram(w, len, xt) {
                eprintln!("(skipped: not RAM)");
                continue;
            }
            let bytes = read_bytes(m, w, len);
            print_hex_dump(w, &bytes);
            if let Some(s) = first_string(&bytes) {
                eprintln!("string: \"{s}\"");
            }
        }
    }
}

/// Render the framebuffer and write it as an RGB8 PNG, reporting the file size.
fn save_screenshot(m: &Machine, path: &str, fb: Framebuffer) -> Result<()> {
    let mut pixels = vec![0u32; fb.width * fb.height];
    m.board.video.render(&mut pixels, fb.width, fb.height, fb.base, fb.stride);
    write_png(path, fb.width, fb.height, &pixels)?;
    let len = std::fs::metadata(path).with_context(|| format!("stat {path}"))?.len();
    eprintln!(
        "screenshot: {path} ({len} bytes, {}x{} from VRAM {:#x}, stride {})",
        fb.width, fb.height, fb.base, fb.stride
    );
    Ok(())
}

fn write_png(path: &str, width: usize, height: usize, pixels: &[u32]) -> Result<()> {
    let file = File::create(path).with_context(|| format!("creating {path}"))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    let mut writer = encoder.write_header().context("writing PNG header")?;
    writer.write_image_data(&rgb).context("writing PNG data")?;
    writer.finish().context("finishing PNG")?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

/// Print the byte count and a hex dump (16 bytes per line, with ASCII) of the last 512 bytes. The
/// offsets are absolute, so bytes sent after a snapshot (which carries its own output) are easy to find.
fn dump_serial(name: &str, bytes: &[u8]) {
    eprintln!("\n{name} output: {} bytes", bytes.len());
    if bytes.is_empty() {
        return;
    }
    let start = bytes.len().saturating_sub(512) & !15;
    for (line, chunk) in bytes[start..].chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk.iter().map(|&b| if (0x20..0x7F).contains(&b) { char::from(b) } else { '.' }).collect();
        eprintln!("  {:04x}  {:<47}  |{ascii}|", start + line * 16, hex.join(" "));
    }
}
