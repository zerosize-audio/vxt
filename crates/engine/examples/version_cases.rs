//! Wider cases for comparing two versions of the emulator: each version builds this example, runs the
//! same case, and the printed hashes are compared.
//!
//! ```text
//! version_cases <package.zip> <cache-dir> boot <vc1|vc2>
//! version_cases <package.zip> <cache-dir> <exact|block> types <first> <count>
//! version_cases <package.zip> <cache-dir> <exact|block> live|switch|card-vc1|card-vc2 <seed> <count>
//! version_cases <package.zip> <cache-dir> exact save|resume <first> <count> <dir>
//! version_cases <package.zip> <cache-dir> block memory <minutes>
//! ```
//!
//! `types` goes through the effect types with random parameters, `live` turns effect, filter and
//! controller values at random while notes play, `switch` changes patches quickly under held notes,
//! `card-*` plays and edits a V-Card's patches. `save` stores the machine in the middle of a sound and
//! `resume` continues from such files, so a file of one version can be continued by the other.
//! `memory` prints the process's memory during a long run of random edits and patch changes.
//! `block` is the timing the plugin uses, `exact` stops where the interpreter would.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use machine::Machine;
use machine::dsp::{CPU_HZ, DspEngine};
use vxt_engine::card_sysex::{self, Model};
use vxt_engine::synth_state::{
    CHORUS_TYPES, MFX_TYPES, REVERB_TYPES, addr_cosm, addr_zone, dt1_nib4_biased, dt1_u7, midi_select_patch,
};
use vxt_engine::{CardMode, Config, Engine, Status, cache, setup};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(n)) as u32
    }
    fn byte(&mut self, n: u32) -> u8 {
        self.below(n) as u8
    }
}

struct Player {
    m: Machine,
    audio: DefaultHasher,
    peak: i32,
}

impl Player {
    fn new(mut m: Machine, exact: bool) -> Self {
        m.idle_profile = false;
        m.idle_skip = true;
        m.set_block_timing(!exact);
        m.enable_jit().expect("JIT");
        m.set_jit_async(false).expect("JIT on this thread");
        m.board.dsp_enabled = true;
        m.board.dsp.set_native_background_compile(true);
        m.board.dsp.set_engine(DspEngine::Native);
        m.board.irl_sources.clear();
        setup::enable_audio(&mut m, setup::AUDIO_PERIOD_CYCLES);
        m.board.dsp.set_capture_limit(usize::MAX);
        Self { m, audio: DefaultHasher::new(), peak: 0 }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.m.board.soc.serial_rx_push(1, bytes);
    }

    fn blocks(&mut self, count: u32) {
        for _ in 0..count {
            let end = self.m.cycles + 128 * CPU_HZ / 44_100;
            self.m.run_cycles(end);
            for frame in self.m.board.dsp.take_capture() {
                self.peak = self.peak.max(frame[0].abs());
                frame.hash(&mut self.audio);
            }
        }
    }

    /// Print the hashes of the audio since the last report and of the whole state.
    fn report(&mut self, case: impl std::fmt::Display) {
        let audio = std::mem::replace(&mut self.audio, DefaultHasher::new()).finish();
        let mut state = DefaultHasher::new();
        self.m.state_bytes().hash(&mut state);
        println!("{case} {audio:016x} {:016x} {}", state.finish(), u8::from(self.peak > 0));
        self.peak = 0;
    }

    fn chord(&mut self, on: bool, keys: &[u8]) {
        for &key in keys {
            self.send(&[if on { 0x90 } else { 0x80 }, key, if on { 100 } else { 0 }]);
        }
    }

    /// Set one effect's type (when given), switch, level and parameters to random values.
    fn effect(&mut self, which: u8, kind: Option<u8>, rng: &mut Rng) {
        let (block, params, first) = [(2, 16, 4), (4, 8, 3), (6, 8, 2)][usize::from(which)];
        self.send(&dt1_u7([0x10, 0, 0, 0x1D + which], 1));
        if let Some(kind) = kind {
            self.send(&dt1_u7([0x10, 0, block, 0], kind));
        }
        for level in 1..first {
            self.send(&dt1_u7([0x10, 0, block, level], 60 + rng.byte(68)));
        }
        for i in 0..params {
            if rng.below(2) == 0 {
                self.send(&dt1_nib4_biased([0x10, 0, block, first + i * 4], rng.below(128) as i32));
            }
        }
        self.blocks(20);
    }

    /// One random change a player could make.
    fn edit(&mut self, rng: &mut Rng) {
        let value = rng.below(128) as i32;
        let which = rng.byte(3);
        let (block, params, first) = [(2, 16, 4), (4, 8, 3), (6, 8, 2)][usize::from(which)];
        let message = match rng.below(12) {
            0..=4 => dt1_nib4_biased([0x10, 0, block, first + rng.byte(params) * 4], value),
            5 => dt1_u7([0x10, 0, block, 0], rng.byte([MFX_TYPES.len(), CHORUS_TYPES.len(), REVERB_TYPES.len()][usize::from(which)] as u32)),
            6 => dt1_u7([0x10, 0, block, 1], value as u8),
            7 => dt1_u7([0x10, 0, 0, 0x1D + which], rng.byte(2)),
            8 => dt1_nib4_biased(addr_cosm(0, rng.below(2) == 0, 2 + rng.byte(6) * 4), value),
            9 => dt1_u7(addr_zone(0, 0x07), value as u8),
            10 => vec![0xE0, rng.byte(128), rng.byte(128)],
            _ => vec![0xB0, [1, 7, 10, 11, 64, 74][rng.below(6) as usize], value as u8],
        };
        self.send(&message);
    }

    fn reset(&mut self) {
        self.send(&[0xB0, 64, 0, 0xB0, 1, 0, 0xB0, 7, 100, 0xB0, 10, 64, 0xB0, 11, 127, 0xE0, 0, 64, 0xB0, 123, 0]);
    }
}

fn types(p: &mut Player, first: u32, count: u32) {
    for case in first..first + count {
        let mut rng = Rng(0x7159_0000 + u64::from(case));
        p.reset();
        p.send(&midi_select_patch(rng.below(512) as u16));
        p.blocks(120);
        p.effect(0, Some((case % MFX_TYPES.len() as u32) as u8), &mut rng);
        p.effect(1, Some((case % CHORUS_TYPES.len() as u32) as u8), &mut rng);
        p.effect(2, Some((case % REVERB_TYPES.len() as u32) as u8), &mut rng);
        p.chord(true, &[48, 60, 67]);
        p.blocks(120);
        p.chord(false, &[48, 60, 67]);
        p.blocks(60);
        p.report(case);
    }
}

fn live(p: &mut Player, seed: u32, count: u32) {
    let mut rng = Rng(0x11FE_0000 + u64::from(seed));
    for case in 0..count {
        p.reset();
        p.send(&midi_select_patch(rng.below(512) as u16));
        p.blocks(100);
        let keys = [36 + rng.byte(24), 60 + rng.byte(12), 72 + rng.byte(12)];
        p.chord(true, &keys);
        for _ in 0..30 {
            p.edit(&mut rng);
            p.blocks(1 + rng.below(9));
        }
        p.chord(false, &keys);
        p.blocks(40);
        p.report(case);
    }
}

fn switch(p: &mut Player, seed: u32, count: u32) {
    let mut rng = Rng(0x5317_0000 + u64::from(seed));
    for case in 0..count {
        for _ in 0..8 {
            let keys = [40 + rng.byte(20), 60 + rng.byte(20)];
            p.send(&midi_select_patch(rng.below(512) as u16));
            p.blocks(rng.below(60));
            p.chord(true, &keys);
            p.blocks(1 + rng.below(50));
            // Half the time the next patch arrives with the notes still down.
            if rng.below(2) == 0 {
                p.chord(false, &keys);
            }
        }
        p.reset();
        p.report(case);
    }
}

fn card(p: &mut Player, model: Model, seed: u32, count: u32) {
    let mut rng = Rng(0xCA2D_0000 + u64::from(seed));
    for case in 0..count {
        p.reset();
        p.send(&[0xC0, rng.byte(64)]);
        p.blocks(150);
        let keys = [48 + rng.byte(12), 60 + rng.byte(12)];
        p.chord(true, &keys);
        for _ in 0..12 {
            let at = rng.below(model.image_len() as u32) as usize;
            p.send(&card_sysex::dt1(model, model.address_of(at), &[rng.byte(51)]));
            p.send(&[0xB0, 1, rng.byte(128)]);
            p.blocks(10 + rng.below(10));
        }
        p.chord(false, &keys);
        p.blocks(60);
        p.report(case);
    }
}

fn save(p: &mut Player, first: u32, count: u32, dir: &Path) {
    for case in first..first + count {
        let mut rng = Rng(0x5A7E_0000 + u64::from(case));
        p.reset();
        p.send(&midi_select_patch(rng.below(512) as u16));
        p.blocks(rng.below(160));
        p.chord(true, &[48, 60, 67]);
        for _ in 0..rng.below(12) {
            p.edit(&mut rng);
            p.blocks(1 + rng.below(9));
        }
        p.m.save_state(&dir.join(format!("{case}.state"))).expect("save");
        p.report(case);
    }
}

fn resume(first: u32, count: u32, dir: &Path) {
    for case in first..first + count {
        let m = Machine::load_state(&dir.join(format!("{case}.state"))).expect("load");
        let mut p = Player::new(m, true);
        let mut rng = Rng(0x5E5A_0000 + u64::from(case));
        for _ in 0..20 {
            p.edit(&mut rng);
            p.blocks(1 + rng.below(9));
        }
        p.chord(false, &[48, 60, 67]);
        p.blocks(60);
        p.report(case);
    }
}

/// The process's resident memory in MB, as the system reports it.
fn resident() -> f64 {
    let pid = std::process::id().to_string();
    let query = format!("(Get-Process -Id {pid}).PrivateMemorySize64 / 1KB");
    let output = if cfg!(windows) {
        std::process::Command::new("powershell").args(["-NoProfile", "-Command", &query]).output()
    } else {
        std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output()
    };
    String::from_utf8_lossy(&output.expect("memory query").stdout).trim().parse::<f64>().unwrap_or(f64::NAN) / 1024.0
}

fn memory(p: &mut Player, minutes: u32) {
    p.m.set_jit_async(true).expect("JIT threads");
    let mut rng = Rng(0x3E30_0000);
    println!("memory at the start {:.0} MB", resident());
    for minute in 1..=minutes {
        for _ in 0..80 {
            p.send(&midi_select_patch(rng.below(512) as u16));
            p.blocks(60);
            p.chord(true, &[48, 60]);
            for _ in 0..12 {
                p.edit(&mut rng);
                p.blocks(14);
            }
            p.chord(false, &[48, 60]);
            p.blocks(30);
            p.reset();
        }
        println!("memory after {minute} min of playing {:.0} MB", resident());
    }
}

fn boot(package: &str, cache_dir: &str, card: &str) {
    let config = Config { card: CardMode::from_name(card).expect("card"), ..Config::new(package, cache_dir) };
    let engine = Engine::start(config).expect("engine");
    let status = engine.wait_ready(Duration::from_mins(20));
    assert!(matches!(status, Status::Ready { .. }), "{card} did not boot: {status:?}");
    println!("booted {card}");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let [package, cache_dir, rest @ ..] = args.as_slice() else { panic!("see the usage in the source") };
    if let ["boot", card] = rest {
        return boot(package, cache_dir, card);
    }
    let number = |i: usize| -> u32 { rest[i].parse().expect("number") };
    let (exact, case) = (rest[0] == "exact", rest[1]);
    if case == "resume" {
        return resume(number(2), number(3), &PathBuf::from(rest[4]));
    }
    let mode = match case {
        "card-vc1" => CardMode::Vc1,
        "card-vc2" => CardMode::Vc2,
        _ => CardMode::VSynth,
    };
    let hash = cache::hash_file(Path::new(package)).expect("hash package");
    let snapshot = cache::snapshot_path_for(Path::new(cache_dir), &hash, mode);
    let mut p = Player::new(cache::load_snapshot(&snapshot, &hash).expect("boot snapshot"), exact);
    match case {
        "types" => types(&mut p, number(2), number(3)),
        "live" => live(&mut p, number(2), number(3)),
        "switch" => switch(&mut p, number(2), number(3)),
        "card-vc1" => card(&mut p, Model::Vc1, number(2), number(3)),
        "card-vc2" => card(&mut p, Model::Vc2, number(2), number(3)),
        "save" => save(&mut p, number(2), number(3), Path::new(rest[4])),
        "memory" => memory(&mut p, number(2)),
        _ => panic!("unknown case {case}"),
    }
}
