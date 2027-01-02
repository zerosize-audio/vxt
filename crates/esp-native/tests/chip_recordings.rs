// SPDX-License-Identifier: GPL-3.0-only
//! The engines against a real chip: gearmulator's recordings of what an ESP2 answered to some
//! 21,600 small programs and host writes, replayed as its own test replays them.
//!
//! `recordings/fetch.sh` gets the recordings, which are not in this repository. `VXT_CHIP_CASES`
//! names the file it makes:
//!
//! ```text
//! crates/esp-native/tests/recordings/fetch.sh /tmp/recordings
//! VXT_CHIP_CASES=/tmp/recordings/cases.txt cargo test --release -p esp-native --test chip_recordings -- --ignored --nocapture
//! ```
//!
//! The V-Synth XT has an ESP4, for which there are no recordings.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use esp_dsp::{Esp, Esp0, Esp17, FRAME_CLOCKS, freeze_position};
use esp_native::{Compile, Engine, NativeEsp};

/// Recordings at the commit `fetch.sh` names.
const CASES: usize = 21_628;
/// Recordings upstream's interpreter is known not to match, flagged in its tables: programs that use
/// delay memory data a clock or so too early.
const KNOWN: usize = 42;
/// Frames the rig ran before it read the answer.
const RECORDED_FRAMES: u32 = 260;
/// The same point of the 256-frame memory ring, late enough for both stages of compiled code.
const COMPILED_FRAMES: u32 = RECORDED_FRAMES + 5 * 256;
const WORD: u32 = 0x00ff_ffff;

/// What the rig fed the receive slots.
fn rig_input(slot: u8) -> i32 {
    if slot < 0x60 { 0x11_1110 } else { 0xff_ffc0 }
}

fn pairs(v: &[u32]) -> impl Iterator<Item = (u32, u32)> + '_ {
    v.chunks_exact(2).map(|p| (p[0], p[1]))
}

/// The calls a recorded program needs, on any engine.
trait Chip {
    fn host(&mut self, address: u32, value: u8);
    fn word(&mut self, index: u16, value: u32);
    fn frame(&mut self);
    fn answer(&self) -> u32;
    /// The interrupt edges of the last frame: cycle, pins before, pins after.
    fn edges(&mut self) -> Vec<(u32, u8, u8)>;

    fn load(&mut self, configuration: &[u32], program: &[u32]) {
        for (address, &c) in (0x2000..).zip(configuration) {
            self.host(address, c as u8);
        }
        for (index, word) in pairs(program) {
            self.word(index as u16, word);
        }
    }

    fn run(&mut self, frames: u32) -> u32 {
        for _ in 0..frames {
            self.frame();
        }
        self.answer()
    }
}

impl<const LG2: u32> Chip for Esp<LG2> {
    fn host(&mut self, address: u32, value: u8) {
        self.host_write(address, value);
    }
    fn word(&mut self, index: u16, value: u32) {
        self.write_pmem32(index, value);
    }
    fn frame(&mut self) {
        self.run_program(FRAME_CLOCKS);
        self.sync();
    }
    fn answer(&self) -> u32 {
        self.read_host_reg() & WORD
    }
    fn edges(&mut self) -> Vec<(u32, u8, u8)> {
        self.drain_dint_edges().map(|e| (u32::from(e.cycle), e.before, e.after)).collect()
    }
}

impl Chip for NativeEsp {
    fn host(&mut self, address: u32, value: u8) {
        self.host_write(address, value);
    }
    fn word(&mut self, index: u16, value: u32) {
        self.write_pmem32(index, value);
    }
    fn frame(&mut self) {
        self.run_program(FRAME_CLOCKS);
        self.sync();
    }
    fn answer(&self) -> u32 {
        self.read_host_reg() & WORD
    }
    fn edges(&mut self) -> Vec<(u32, u8, u8)> {
        self.drain_dint_edges().into_iter().map(|e| (e.cycle, e.before, e.after)).collect()
    }
}

fn native(lg2_eram: u32, engine: Engine) -> NativeEsp {
    NativeEsp::new(lg2_eram, engine, Compile::Synchronous).expect("a supported delay memory size")
}

/// How one engine did on one case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Match,
    /// A mismatch upstream knows of.
    Known,
    Wrong,
}

fn verdict(same: bool, known: bool) -> Verdict {
    match (same, known) {
        (true, _) => Verdict::Match,
        (false, true) => Verdict::Known,
        (false, false) => Verdict::Wrong,
    }
}

type Verdicts = Vec<(&'static str, Verdict)>;

const RUST: &str = "Rust interpreter";
const CPP: &str = "C++ interpreter";
const FIRST: &str = "compiled code";
const SECOND: &str = "second stage";

/// A program, its settings and the answer: answer, mask, known, 8 settings, program.
fn program(v: &[u32]) -> Verdicts {
    let (expected, mask, known, settings, program) = (v[0] & v[1], v[1], v[2] != 0, &v[3..11], &v[11..]);
    let mut rust = Esp17::new();
    rust.set_receive_input(rig_input);
    rust.load(settings, program);
    let mut cpp = native(17, Engine::Interpreter);
    cpp.set_receive_input(rig_input);
    cpp.load(settings, program);
    let mut out = vec![
        (RUST, verdict(rust.run(RECORDED_FRAMES) & mask == expected, known)),
        (CPP, verdict(cpp.run(RECORDED_FRAMES) & mask == expected, known)),
    ];

    // Compiled code runs without a receive input only, as on the V-Synth's board, so the interpreter
    // without one stands between it and the recording.
    let mut slow = Esp17::new();
    slow.load(settings, program);
    let mut fast = native(17, Engine::Native);
    fast.load(settings, program);
    let same = slow.run(COMPILED_FRAMES) == fast.run(COMPILED_FRAMES);
    let ran = fast.statistics();
    if ran.specialized > 0 {
        out.push((SECOND, verdict(same, false)));
    } else if ran.native > 0 {
        out.push((FIRST, verdict(same, false)));
    } else {
        // The gate left this program to the interpreter.
        out.push((CPP, verdict(same, false)));
    }
    out
}

/// Host writes and the program words they leave: known, selected word (or all ones), count, words, writes.
fn host(v: &[u32]) -> Verdicts {
    let (words, writes) = v[3..].split_at(2 * v[2] as usize);
    let mut chip = Esp17::new();
    for (address, value) in pairs(writes) {
        chip.host_write(address, value as u8);
    }
    let read = |address: u32| u32::from_le_bytes([0, 1, 2, 3].map(|b| chip.read_pram((address + b) as usize)));
    let same = pairs(words).all(|(address, word)| read(address) == word) && (v[1] == u32::MAX || chip.read_host_reg() == v[1]);
    vec![(RUST, verdict(same, v[0] != 0))]
}

/// The interrupt pins: answer, kind, 8 settings, program.
fn interrupts(v: &[u32]) -> Verdicts {
    fn same(chip: &mut impl Chip, v: &[u32]) -> bool {
        let (mut edges, mut pulses, mut fell, mut widths) = (0, 0, 0u32, true);
        chip.load(&v[2..10], &v[10..]);
        for _ in 0..64 {
            chip.frame();
            for (cycle, before, after) in chip.edges() {
                edges += u32::from((before ^ after) & 1);
                if before & !after & 2 != 0 {
                    fell = cycle;
                }
                if after & !before & 2 != 0 {
                    pulses += 1;
                    widths &= cycle.wrapping_sub(fell) == 512;
                }
            }
        }
        let counts = if v[1] == 1 { pulses >= 6 && edges >= 6 } else { pulses == 0 && (v[1] != 0 || edges == 0) };
        chip.answer() == v[0] && widths && counts
    }
    vec![
        (RUST, verdict(same(&mut Esp0::new(), v), false)),
        (CPP, verdict(same(&mut native(0, Engine::Interpreter), v), false)),
    ]
}

/// The age of a memory slot when the rotation stops: position before, difference, witness, program.
fn memory_entry(v: &[u32]) -> Verdicts {
    let mut chip = Esp17::new();
    chip.set_receive_input(rig_input);
    for _ in 0..((v[0] + 299).wrapping_neg() & 255) {
        chip.sync();
    }
    chip.load(&[], &v[3..]);
    chip.run(299);
    chip.run_program(500);
    let tag = chip.read_gram(0xe1);
    chip.host_write(0x2001, 0x60);
    chip.run_program(FRAME_CLOCKS - 500);
    chip.sync();
    chip.run_program(500);
    let now = chip.read_gram(0xe0);
    let difference = if v[2] != 0 { now } else { tag - now };
    vec![(RUST, verdict(difference as u32 & WORD == v[1], false))]
}

/// Where the rotation stops: position before, after, settings 2001, 2003 and 2005, mask.
fn rotation_entry(v: &[u32]) -> Verdicts {
    let (before, after, mask) = (v[0], v[1], v[5]);
    let mut chip = Esp17::new();
    let frames = before.wrapping_neg() & 0x7_ffff;
    for _ in 0..frames & 255 {
        chip.sync();
    }
    for _ in frames & 255..frames {
        chip.runtime_mut().eram.tick_sample();
    }
    for slot in 0..=255u8 {
        chip.write_iram(0, 0x1000 + i32::from(slot), slot);
        chip.write_iram(1, 0x2000 + i32::from(slot), slot);
        chip.write_gram(0x3000 + i32::from(slot), slot);
    }
    chip.write_pmem32(0x420, 0x10 << 23);
    chip.host_write(0x2003, v[3] as u8);
    chip.host_write(0x2005, v[4] as u8);
    chip.host_write(0x2001, v[2] as u8);
    let moved = after.wrapping_sub(before) as u8;
    let mut same = freeze_position(before, mask) == after;
    same &= (0..=255u8).all(|slot| {
        let value = i32::from(slot.wrapping_add(moved));
        chip.read_iram(0, slot) == 0x1000 + value && chip.read_iram(1, slot) == 0x2000 + value && chip.read_gram(slot) == 0x3000 + value
    });
    chip.run_program(48);
    same &= chip.runtime().eram.pos & mask == after;
    chip.host_write(0x2001, v[2] as u8);
    chip.sync();
    chip.run_program(48);
    same &= chip.runtime().eram.pos & mask == after;
    vec![(RUST, verdict(same, false))]
}

/// Program changes while the rotation is stopped: setting 2001, words per change, 6 answers, two
/// changes, program.
fn rotation(v: &[u32]) -> Verdicts {
    let (stop, count, answers) = (v[0] as u8, 2 * v[1] as usize, &v[2..8]);
    let (changes, program) = v[8..].split_at(2 * count);
    let mut chip = Esp17::new();
    chip.load(&[0xaa, 0, 0x90, 0x57, 0xc7, 0, 0, 0], program);
    // The delay memory address moves by one slot a frame, or stands still.
    let phase = |chip: &mut Esp17, answer: u32, frames: u32, stopped: bool| {
        let step = if stopped { 0 } else { 0x7_ffff };
        let mut same = true;
        let mut previous = None;
        for _ in 0..frames {
            chip.frame();
            let address = chip.runtime().eram.effective_addr;
            same &= previous.is_none_or(|p| address.wrapping_sub(p) & 0x7_ffff == step);
            previous = Some(address);
        }
        same & (chip.answer() == answer)
    };
    let mut same = phase(&mut chip, answers[0], 300, false);
    chip.host_write(0x2001, stop);
    same &= phase(&mut chip, answers[1], 32, true);
    for (change, answers) in changes.chunks_exact(count).zip(answers[2..].chunks_exact(2)) {
        chip.host_write(0x2001, stop);
        chip.host_write(0x2003, 0x54);
        for (index, word) in pairs(change) {
            for (address, byte) in (index * 4..).zip(word.to_le_bytes()) {
                chip.host_write(address, byte);
            }
        }
        chip.host_write(0x2003, 0x57);
        same &= phase(&mut chip, answers[0], 32, true);
        chip.host_write(0x2001, 0);
        same &= phase(&mut chip, answers[1], 300, false);
    }
    vec![(RUST, verdict(same, false))]
}

/// Host writes and observations in turn: program length, program, then kind, address and value.
fn sequence(v: &[u32]) -> Verdicts {
    let (program, actions) = v[1..].split_at(2 * v[0] as usize);
    let mut chip = Esp17::new();
    chip.load(&[0xaa, 0, 0x90, 0x57, 0xc7, 0, 0, 0], program);
    let mut written = None;
    let mut same = true;
    for action in actions.chunks_exact(3) {
        let (kind, address, value) = (action[0], action[1], action[2]);
        match kind {
            0 => chip.host_write(address, value as u8),
            1 | 5 => {
                let word = if kind == 1 { value } else { 0 };
                for (address, byte) in (address..).zip(word.to_le_bytes()) {
                    chip.host_write(address, byte);
                }
            }
            _ => {
                // The rig looked 12 ms or more later. The write latch is sampled one clock before a
                // write reaches the memory.
                for _ in 0..600 {
                    for _ in 0..FRAME_CLOCKS {
                        let eram = &chip.runtime().eram;
                        let commits = eram.active_current && eram.cycle == eram.cycle_commit && eram.mode_current & 0x18 == 0x10;
                        let latch = eram.write_latch as u32 & WORD;
                        chip.run_program(1);
                        if commits {
                            written = Some(latch);
                        }
                    }
                    chip.sync();
                }
                let seen = match kind {
                    2 => chip.answer(),
                    3 => u32::from(chip.read_dint()),
                    _ => written.map_or(0x100_0000, |w| w >> address << address),
                };
                same &= seen == value;
            }
        }
    }
    vec![(RUST, verdict(same, false))]
}

#[test]
#[ignore = "needs the recordings: see the top of this file"]
fn engines_match_the_recorded_chip() {
    let path = std::env::var_os("VXT_CHIP_CASES").expect("VXT_CHIP_CASES names the file recordings/fetch.sh makes");
    let text = std::fs::read_to_string(path).expect("read the recordings");
    let cases: Vec<&str> = text.lines().collect();
    assert_eq!(cases.len(), CASES, "recordings in the file");

    let next = AtomicUsize::new(0);
    // Per engine: matches, known mismatches, wrong.
    let totals: Mutex<BTreeMap<&str, [usize; 3]>> = Mutex::default();
    let wrong: Mutex<Vec<String>> = Mutex::default();
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                while let Some(line) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut fields = line.split(' ');
                    let [kind, set, name] = [(); 3].map(|()| fields.next().expect("kind, set and name"));
                    let v: Vec<u32> = fields.map(|f| f.parse().expect("a number")).collect();
                    let verdicts = match kind {
                        "C" => program(&v),
                        "H" => host(&v),
                        "I" => interrupts(&v),
                        "M" => memory_entry(&v),
                        "E" => rotation_entry(&v),
                        "R" => rotation(&v),
                        "S" => sequence(&v),
                        _ => panic!("unknown kind of case {kind}"),
                    };
                    for (engine, verdict) in verdicts {
                        totals.lock().unwrap().entry(engine).or_default()[verdict as usize] += 1;
                        if verdict == Verdict::Wrong {
                            wrong.lock().unwrap().push(format!("{engine}: {set} {name}"));
                        }
                    }
                }
            });
        }
    });

    let (totals, wrong) = (totals.into_inner().unwrap(), wrong.into_inner().unwrap());
    for (engine, [matches, known, wrong]) in &totals {
        println!("{engine:17} {matches:6} match, {known:3} known differences, {wrong:3} wrong");
    }
    assert!(wrong.is_empty(), "{} answers differ from the chip's, among them: {:#?}", wrong.len(), &wrong[..wrong.len().min(20)]);

    // A case an engine skips would pass unseen.
    let count = |engine| totals.get(engine).copied().unwrap_or_default();
    assert_eq!(count(RUST).iter().sum::<usize>(), CASES);
    assert!(count(RUST)[1] <= KNOWN && count(CPP)[1] <= KNOWN, "more known differences than upstream has");
    assert!(count(FIRST)[0] + count(SECOND)[0] >= 16_500, "the compiled code ran too few cases");
    if cfg!(target_arch = "x86_64") {
        assert!(count(SECOND)[0] >= 580, "the second stage ran too few cases");
    }
}
