//! Tests of the block JIT against the interpreter on synthetic code.
//!
//! Each program runs twice from the same start state: once with `Cpu::step` only, once through
//! the JIT dispatch (lookup, run, and interpreter steps where no block applies). The final CPU
//! state, cycle and step counts, and RAM must be identical.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sh4::{Bus, Cpu, RamRegion, cpu::sr};

use crate::code_cache::{CodeCache, MacKey, code_key};
use crate::{Backend, Chain, Jit, JitHost, Key, MAX_BLOCK_STEPS, MAX_STEP_CYCLES, Resume, Start};

/// Physical RAM of the test bus (addresses are masked with `0x00FF_FFFF`).
const RAM: usize = 16 << 20;

/// A flat RAM bus with the same code-page protocol as the board: a page bitmap, cleared by the
/// first write to a marked page, which is then reported as dirty.
pub(crate) struct TestBus {
    pub(crate) mem: Vec<u8>,
    code_bits: Vec<u64>,
    dirty: Vec<u32>,
    /// The address of every write, when set.
    log: Option<Vec<u32>>,
}

impl TestBus {
    pub(crate) fn new() -> Self {
        Self { mem: vec![0; RAM], code_bits: vec![0; (1 << 16) / 64], dirty: Vec::new(), log: None }
    }

    fn idx(addr: u32) -> usize {
        (addr & 0x00FF_FFFF) as usize
    }

    fn load(&mut self, phys: u32, code: &[u16]) {
        for (i, op) in code.iter().enumerate() {
            let a = Self::idx(phys) + 2 * i;
            self.mem[a..a + 2].copy_from_slice(&op.to_le_bytes());
        }
    }

    fn note_write(&mut self, addr: u32) {
        if let Some(log) = &mut self.log {
            log.push(addr);
        }
        let page = (addr & 0x1FFF_FFFF) >> 12;
        if let Some(word) = self.code_bits.get_mut((page >> 6) as usize) {
            let bit = 1u64 << (page & 63);
            if *word & bit != 0 {
                *word &= !bit;
                self.dirty.push(page << 12);
            }
        }
    }
}

impl Bus for TestBus {
    fn read8(&mut self, addr: u32) -> u8 {
        self.mem[Self::idx(addr)]
    }
    fn read16(&mut self, addr: u32) -> u16 {
        let a = Self::idx(addr);
        u16::from_le_bytes([self.mem[a], self.mem[a + 1]])
    }
    fn read32(&mut self, addr: u32) -> u32 {
        let a = Self::idx(addr);
        u32::from_le_bytes(self.mem[a..a + 4].try_into().unwrap())
    }
    fn write8(&mut self, addr: u32, v: u8) {
        self.mem[Self::idx(addr)] = v;
        self.note_write(addr);
    }
    fn write16(&mut self, addr: u32, v: u16) {
        let a = Self::idx(addr);
        self.mem[a..a + 2].copy_from_slice(&v.to_le_bytes());
        self.note_write(addr);
    }
    fn write32(&mut self, addr: u32, v: u32) {
        let a = Self::idx(addr);
        self.mem[a..a + 4].copy_from_slice(&v.to_le_bytes());
        self.note_write(addr);
    }
    fn pending_interrupt(&mut self) -> Option<(u8, u32)> {
        None
    }
    fn is_plain_memory(&self, phys: u32, write: bool) -> bool {
        let _ = write;
        phys < RAM as u32
    }
    fn mark_code_page(&mut self, phys: u32) {
        let page = (phys & 0x1FFF_FFFF) >> 12;
        if let Some(word) = self.code_bits.get_mut((page >> 6) as usize) {
            *word |= 1u64 << (page & 63);
        }
    }
    fn ram_regions(&mut self) -> [RamRegion; 2] {
        [RamRegion { phys_base: 0, len: RAM as u32, ptr: self.mem.as_mut_ptr() }, RamRegion::EMPTY]
    }
    fn code_page_bits(&mut self) -> &[u64] {
        &self.code_bits
    }
    fn code_pages_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }
    fn take_dirty_code_pages(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.dirty)
    }
}

/// The host of a block run on the test bus. Device advancement is recorded, not simulated.
pub(crate) struct TestHost {
    pub(crate) bus: TestBus,
    pub(crate) advances: Vec<(u64, u64)>,
}

impl JitHost for TestHost {
    type Bus = TestBus;
    fn bus(&mut self) -> &mut TestBus {
        &mut self.bus
    }
    fn set_position(&mut self, _pc: u32, _step: u64) {}
    fn advance(&mut self, from: u64, to: u64) {
        self.advances.push((from, to));
    }
}

/// Totals of a run: cycles and steps.
#[derive(Debug, PartialEq, Eq)]
struct Totals {
    cycles: u64,
    steps: u64,
}

/// Run `steps` interpreter steps.
fn run_interpreter(cpu: &mut Cpu, bus: &mut TestBus, steps: u64) -> Totals {
    let mut cycles = 0;
    for _ in 0..steps {
        cycles += u64::from(cpu.step(bus));
    }
    Totals { cycles, steps }
}

/// Run `steps` steps the way the machine dispatches them: a block when one fits the budget,
/// otherwise one interpreter step.
fn run_jit(cpu: &mut Cpu, host: &mut TestHost, jit: &mut Jit, steps: u64) -> Totals {
    let mut total = Totals { cycles: 0, steps: 0 };
    while total.steps < steps {
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let block = jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(cpu));
        match block {
            Some(id) if u64::from(jit.info(id).steps) <= remaining => {
                let chain = Chain { cycle_limit: u64::MAX, step_limit: remaining };
                let out = jit.run(id, cpu, host, Start { cycles: total.cycles, steps: total.steps }, chain);
                total.steps += out.steps;
                total.cycles += out.cycles;
            }
            _ => {
                total.cycles += u64::from(cpu.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    total
}

/// `run_jit` with the compile worker: every `wait_every`th dispatch waits for the pending compiles, so
/// both interpreted and installed code run. With 1, which blocks are requested does not depend on how
/// fast the worker answers.
fn run_jit_async(cpu: &mut Cpu, host: &mut TestHost, jit: &mut Jit, steps: u64, wait_every: u64) -> Totals {
    let mut total = Totals { cycles: 0, steps: 0 };
    let mut dispatch = 0u64;
    while total.steps < steps {
        dispatch += 1;
        if dispatch.is_multiple_of(wait_every) {
            jit.wait_pending(&mut host.bus);
        }
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let block = jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(cpu));
        match block {
            Some(id) if u64::from(jit.info(id).steps) <= remaining => {
                let chain = Chain { cycle_limit: u64::MAX, step_limit: remaining };
                let out = jit.run(id, cpu, host, Start { cycles: total.cycles, steps: total.steps }, chain);
                total.steps += out.steps;
                total.cycles += out.cycles;
            }
            _ => {
                total.cycles += u64::from(cpu.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    total
}

/// Like `run_jit`, with a moving event cap: a block runs only while its first step ends before
/// the cap (the machine's rule; every later step checks the cap itself), which is set a few cycles
/// ahead of the run and moves on after every dispatch, so the cap stops blocks at every possible
/// point of a program.
fn run_jit_windowed(cpu: &mut Cpu, host: &mut TestHost, jit: &mut Jit, steps: u64, rng: &mut Rng) -> Totals {
    let mut total = Totals { cycles: 0, steps: 0 };
    while total.steps < steps {
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let cap = total.cycles + 1 + rng.below(40);
        let block = jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(cpu));
        match block {
            Some(id) if u64::from(jit.info(id).steps) <= remaining && total.cycles + MAX_STEP_CYCLES < cap => {
                let chain = Chain { cycle_limit: cap - total.cycles, step_limit: remaining };
                let out = jit.run(id, cpu, host, Start { cycles: total.cycles, steps: total.steps }, chain);
                total.steps += out.steps;
                total.cycles += out.cycles;
                assert!(total.cycles < cap, "a compiled run reached the cap: {} >= {cap}", total.cycles);
            }
            _ => {
                total.cycles += u64::from(cpu.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    total
}

/// Two identical starts, one run by the interpreter and one by the JIT; compares everything.
fn compare(program: &[(u32, Vec<u16>)], setup: impl Fn(&mut Cpu, &mut TestBus), steps: u64) -> (Cpu, Jit) {
    compare_with(program, setup, steps, None)
}

/// As [`compare`]; with `window`, the JIT run dispatches under a moving event cap seeded by it.
fn compare_with(
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
    window: Option<u64>,
) -> (Cpu, Jit) {
    compare_mode(None, program, setup, steps, window, false)
}

/// As [`compare`], on `backend` whatever `SH4_JIT_BACKEND` says.
fn compare_on(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
) -> (Cpu, Jit) {
    compare_mode(Some(backend), program, setup, steps, None, false)
}

/// As [`compare`], with the compile worker (`asynchronous`): blocks are interpreted while their
/// compile is pending, and the run alternates between waiting for the worker and not.
fn compare_async(program: &[(u32, Vec<u16>)], setup: impl Fn(&mut Cpu, &mut TestBus), steps: u64) -> (Cpu, Jit) {
    compare_mode(None, program, setup, steps, None, true)
}

/// The start state of the differential tests: `program` loaded, PC at 0x10000, privileged mode,
/// then `setup`.
pub(crate) fn start_state(program: &[(u32, Vec<u16>)], setup: &impl Fn(&mut Cpu, &mut TestBus)) -> (Cpu, TestBus) {
    let mut bus = TestBus::new();
    for (addr, code) in program {
        bus.load(*addr, code);
    }
    let mut cpu = Cpu::new();
    cpu.pc = 0x0001_0000;
    cpu.set_sr(sr::MD);
    setup(&mut cpu, &mut bus);
    (cpu, bus)
}

fn compare_mode(
    backend: Option<Backend>,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
    window: Option<u64>,
    asynchronous: bool,
) -> (Cpu, Jit) {
    let (mut cpu_i, mut bus_i) = start_state(program, &setup);
    let totals_i = run_interpreter(&mut cpu_i, &mut bus_i, steps);

    let (mut cpu_j, bus_j) = start_state(program, &setup);
    let mut host = TestHost { bus: bus_j, advances: Vec::new() };
    let mut jit = match backend {
        Some(backend) => Jit::with_backend(backend),
        None => Jit::new(),
    }
    .expect("JIT");
    if asynchronous {
        jit.set_async(true).expect("compile worker");
    } else {
        jit.set_region_hot(TEST_REGION_HOT);
    }
    let totals_j = match window {
        Some(seed) => run_jit_windowed(&mut cpu_j, &mut host, &mut jit, steps, &mut Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1)),
        None if asynchronous => run_jit_async(&mut cpu_j, &mut host, &mut jit, steps, 2),
        None => run_jit(&mut cpu_j, &mut host, &mut jit, steps),
    };

    assert_eq!(totals_i, totals_j, "cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "RAM differs");
    assert!(jit.stats.compiled > 0, "no block was compiled");
    if jit.backend() == Backend::Hand {
        assert_hand_compiled_everything(&jit);
    }
    (cpu_j, jit)
}

/// The hand backend compiled every block and region it was asked for: a block it fails to compile
/// is interpreted, so a differential test would compare the interpreter with itself.
fn assert_hand_compiled_everything(jit: &Jit) {
    let s = &jit.stats;
    assert_eq!((s.compile_failures, s.region_failures), (0, 0), "hand blocks or regions not compiled");
}

const NOP: u16 = 0x0009;

/// Chain attempts before a block becomes a region in the differential tests. One makes every
/// block that is entered twice a region, so the region code runs in most programs.
const TEST_REGION_HOT: u64 = 1;

/// Both backends, each without and with regions: the runs of the tests that check how far
/// compiled code continues a run (native loops, region edges and chains).
fn backends_and_region_hot() -> impl Iterator<Item = (Backend, u64)> {
    [Backend::Cranelift, Backend::Hand].into_iter().flat_map(|b| [(b, 0), (b, TEST_REGION_HOT)])
}

/// The program of `alu_loop_matches_interpreter`.
pub(crate) fn alu_loop_program() -> Vec<u16> {
    vec![
        0xE000, // mov #0,r0
        0xE164, // mov #100,r1
        0x301C, // add r1,r0          loop:
        0x71FF, // add #-1,r1
        0xE200, // mov #0,r2
        0x3120, // cmp/eq r2,r1
        0x8BFA, // bf loop            (target 0x10004)
        0xAFFE, // bra self
        NOP,
    ]
}

#[test]
fn alu_loop_matches_interpreter() {
    // r0 = sum of 100 down to 1; then a self loop.
    let code = alu_loop_program();
    let (cpu, jit) = compare(&[(0x1_0000, code)], |_, _| {}, 5_000);
    assert_eq!(cpu.r[0], 5050);
    assert!(jit.stats.block_steps > 0, "blocks ran");
}

/// The program of `delayed_branch_and_subroutine_match_interpreter`.
pub(crate) fn delayed_branch_program() -> Vec<u16> {
    vec![
        0xE000, // mov #0,r0           0x10000
        0xB004, // bsr sub             0x10002 -> 0x1000C (pc+4+8)
        0x7001, // add #1,r0           slot of bsr: 0x10004
        0x7002, // add #2,r0           0x10006 (executed after rts)
        0xAFFA, // bra 0x10000 (loop)  0x10008 -> 0x10000 with slot below
        NOP,    // slot                0x1000A
        0x7003, // sub routine: add #3,r0   0x1000C
        0x000B, // rts                0x1000E
        NOP,    // slot of rts        0x10010
    ]
}

#[test]
fn delayed_branch_and_subroutine_match_interpreter() {
    // bsr to a routine that adds 3 to r0 in its slot, then returns through rts; repeated.
    let code = delayed_branch_program();
    let (cpu, _) = compare(&[(0x1_0000, code)], |_, _| {}, 3_000);
    assert!(cpu.r[0] > 0);
}

#[test]
fn zero_halfword_matches_interpreter() {
    // 0x0000 runs as a no-op, in straight-line code and in a delay slot.
    let code = vec![
        0xE005, // mov #5,r0          0x10000
        0x0000, //                    0x10002
        0x7001, // add #1,r0          0x10004
        0xA001, // bra 0x1000C        0x10006
        0x0000, // slot               0x10008
        0xE202, // mov #2,r2          0x1000A (skipped)
        0xE301, // mov #1,r3          0x1000C
        0xAFFE, // bra self           0x1000E
        NOP,
    ];
    let (cpu, _) = compare(&[(0x1_0000, code)], |_, _| {}, 200);
    assert_eq!(cpu.r[0], 6);
    assert_eq!(cpu.r[2], 0);
    assert_eq!(cpu.r[3], 1);
}

#[test]
fn exception_in_delay_slot_matches_interpreter() {
    // bra with an illegal instruction in its slot: SlotIllegal, handler at VBR + 0x100.
    let code = vec![
        0xE001, // mov #1,r0          0x10000
        0xA002, // bra 0x10008        0x10002
        0x0001, // illegal, in slot   0x10004
        NOP,    // 0x10006
        0xE202, // mov #2,r2          0x10008 (never reached)
        0xAFFE, // bra self           0x1000A
        NOP,
    ];
    let handler = vec![
        0xE107, // mov #7,r1          handler at 0x100 (VBR = 0)
        0xAFFE, // bra self
        NOP,
    ];
    let (cpu, _) = compare(&[(0x1_0000, code), (0x100, handler)], |_, _| {}, 200);
    assert_eq!(cpu.r[1], 7, "handler ran");
    assert_eq!(cpu.r[2], 0, "slot exception skipped the branch target");
}

#[test]
fn store_into_own_code_page_matches_interpreter() {
    // The store rewrites the NOP at 0x10010 into `add #5,r0`, which then runs. The block that
    // contains the store is on a code page, so the JIT must leave it and drop the page's blocks.
    let code = vec![
        0x2451, // mov.w r5,@r4         0x10000 (r4 = 0x10010, r5 = 0x7005)
        0x7601, // add #1,r6            0x10002
        0x4710, // dt r7                0x10004
        0x8BFB, // bf 0x10000           0x10006
        0xA002, // bra 0x10010          0x10008
        NOP,    // slot                 0x1000A
        NOP,
        NOP,
        NOP,    // 0x10010 (patched)
        0xAFFE, // bra self             0x10012
        NOP,
    ];
    let (cpu, jit) = compare(
        &[(0x1_0000, code)],
        |cpu, _| {
            cpu.r[4] = 0x0001_0010;
            cpu.r[5] = 0x7005;
            cpu.r[7] = 2;
        },
        400,
    );
    assert_eq!(cpu.r[0], 5, "patched instruction executed");
    assert!(jit.stats.invalidated > 0, "the code page was invalidated");
}

#[test]
fn discovery_ends_blocks_at_branches_and_pages() {
    let mut bus = TestBus::new();
    bus.load(0x1_0000, &[0xE000, 0x7001, 0xAFFE, NOP, 0x7001]);
    let key = Key::of(sr::MD, 0x0004_0001);
    let steps = crate::discover(&mut bus, 0x1_0000, key);
    assert_eq!(steps.len(), 3, "block ends after the delayed branch");
    assert!(steps[2].delayed);
    // A delayed branch whose slot would start the next page is left to the interpreter.
    bus.load(0x1_0FFE, &[0xAFFE]);
    assert!(crate::discover(&mut bus, 0x1_0FFE, key).is_empty());
    // Odd PCs and PCs outside plain memory have no block.
    assert!(crate::discover(&mut bus, 0x1_0001, key).is_empty());
    assert!(crate::discover(&mut bus, 0x0800_0000, key).is_empty());
}

/// Small deterministic generator for the random programs (xorshift64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A random instruction that is not a branch: mostly the families the inline emitter handles, and
/// some it does not (so the helper path runs in the same blocks).
fn random_plain(rng: &mut Rng) -> u16 {
    let n = rng.below(16) as u16;
    let m = rng.below(16) as u16;
    let imm = rng.below(256) as u16;
    let d = rng.below(16) as u16;
    match rng.below(80) {
        0 => 0x6003 | n << 8 | m << 4,
        1 => 0xE000 | n << 8 | imm,
        2 => 0x7000 | n << 8 | imm,
        3 => 0x300C | n << 8 | m << 4,
        4 => 0x3008 | n << 8 | m << 4,
        5 => 0x2009 | n << 8 | m << 4,
        6 => 0x200B | n << 8 | m << 4,
        7 => 0x200A | n << 8 | m << 4,
        8 => 0x6007 | n << 8 | m << 4,
        9 => 0x2008 | n << 8 | m << 4,
        10 => 0x3000 | n << 8 | m << 4,
        11 => 0x3006 | n << 8 | m << 4,
        12 => 0x3003 | n << 8 | m << 4,
        13 => 0x3007 | n << 8 | m << 4,
        14 => 0x4011 | n << 8,
        15 => 0x4015 | n << 8,
        16 => 0x8800 | imm,
        17 => 0x4000 | n << 8,
        18 => 0x4001 | n << 8,
        19 => 0x4021 | n << 8,
        20 => 0x4008 | n << 8,
        21 => 0x4018 | n << 8,
        22 => 0x4009 | n << 8,
        23 => 0x4019 | n << 8,
        24 => 0x0009,
        25 => 0x2002 | n << 8 | m << 4,
        26 => 0x6002 | n << 8 | m << 4,
        27 => 0x2006 | n << 8 | m << 4,
        28 => 0x6006 | n << 8 | m << 4,
        29 => 0xD000 | n << 8 | d,
        30 => 0x4026 | n << 8,
        31 => 0x4022 | n << 8,
        // Helper path: 16-bit move, rotate, T-bit, DT, MOVT.
        32 => 0x6001 | n << 8 | m << 4,
        33 => 0x2001 | n << 8 | m << 4,
        34 => 0x4004 | n << 8,
        35 => 0x0008,
        36 => 0x0018,
        37 => 0x4010 | n << 8,
        38 => 0x0029 | n << 8,
        39 => 0x2007 | n << 8 | m << 4,
        40 => 0x2000 | n << 8 | m << 4,
        43 => 0xF000 | n << 8 | m << 4,
        44 => 0xF001 | n << 8 | m << 4,
        45 => 0xF002 | n << 8 | m << 4,
        46 => 0xF003 | n << 8 | m << 4,
        47 => 0xF004 | n << 8 | m << 4,
        48 => 0xF005 | n << 8 | m << 4,
        49 => 0xF00C | n << 8 | m << 4,
        50 => 0xF008 | n << 8 | m << 4,
        51 => 0xF009 | n << 8 | m << 4,
        52 => 0xF00A | n << 8 | m << 4,
        53 => 0xF00B | n << 8 | m << 4,
        54 => 0xF006 | n << 8 | m << 4,
        55 => 0xF007 | n << 8 | m << 4,
        56 => 0xF00E | n << 8 | m << 4,
        57 => 0xF05D | n << 8,
        58 => 0xF04D | n << 8,
        59 => 0xF08D | n << 8,
        60 => 0xF09D | n << 8,
        61 => 0xF01D | m << 8,
        62 => 0xF00D | n << 8,
        63 => 0xF02D | n << 8,
        64 => 0xF03D | m << 8,
        65 => 0x405A | n << 8,
        66 => 0x005A | n << 8,
        67 => 0x5000 | n << 8 | m << 4 | d,
        68 => 0x1000 | n << 8 | m << 4 | d,
        69 => if rng.below(2) == 0 { 0xFBFD } else { 0xF3FD },
        // Inline register ops: extensions, swaps, XTRCT, and the R0 logic immediates.
        70 => 0x600E | n << 8 | m << 4,
        71 => 0x600F | n << 8 | m << 4,
        72 => 0x600C | n << 8 | m << 4,
        73 => 0x600D | n << 8 | m << 4,
        74 => 0x6008 | n << 8 | m << 4,
        75 => 0x6009 | n << 8 | m << 4,
        76 => 0x200D | n << 8 | m << 4,
        77 => 0xC900 | imm,
        78 => 0xCB00 | imm,
        79 => 0xCA00 | imm,
        _ => 0x6000 | n << 8 | m << 4,
    }
}

/// A random branch, with its delay slot where it has one.
fn random_branch(rng: &mut Rng) -> Vec<u16> {
    let d8 = rng.below(256) as u16;
    let n = rng.below(16) as u16;
    let (op, slot) = match rng.below(9) {
        0 => (0x8900 | d8, false),
        1 => (0x8B00 | d8, false),
        2 => (0x8D00 | d8, true),
        3 => (0x8F00 | d8, true),
        4 => (0xA000 | rng.below(4096) as u16, true),
        5 => (0xB000 | rng.below(4096) as u16, true),
        6 => (0x402B | n << 8, true),
        7 => (0x400B | n << 8, true),
        _ => (0x000B, true),
    };
    let mut words = vec![op];
    if slot {
        words.push(random_plain(rng));
    }
    words
}

/// FPU register bits for a random program: normal, denormal, zero, infinite, NaN and arbitrary.
#[allow(clippy::cast_precision_loss, reason = "small test values")]
fn random_fr(rng: &mut Rng) -> u32 {
    match rng.below(8) {
        0 => (rng.below(64) as u32) << 23 | (rng.next() as u32 & 0x807F_FFFF),
        1 => rng.next() as u32 & 0x007F_FFFF,
        2 => rng.next() as u32 & 0x8000_0000,
        3 => 0x7F80_0000 | (rng.next() as u32 & 0x8000_0000),
        4 => 0x7FC0_0000 | (rng.next() as u32 & 0x803F_FFFF),
        5 => (1.0f32 + rng.below(1000) as f32 / 7.0).to_bits(),
        _ => rng.next() as u32,
    }
}

/// Registers for a random program: a mix of RAM pointers (aligned and not), code addresses (so
/// stores hit compiled pages), small values, and arbitrary bits.
fn random_regs(rng: &mut Rng) -> [u32; 16] {
    let mut regs = [0u32; 16];
    for r in &mut regs {
        *r = match rng.below(10) {
            0..=3 => 0x0020_0000 + rng.below(0x4000) as u32 * 4,
            4 => 0x0020_0001 + rng.below(0x4000) as u32 * 4,
            5 => 0x0001_0000 + rng.below(96) as u32 * 4,
            6 => rng.next() as u32,
            _ => rng.below(64) as u32,
        };
    }
    regs
}

#[test]
fn random_programs_match_interpreter() {
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut code = Vec::new();
        while code.len() < 96 {
            if rng.below(8) == 0 {
                code.extend(random_branch(&mut rng));
            } else {
                code.push(random_plain(&mut rng));
            }
        }
        // Loop back to the start: BRA with a NOP slot.
        let branch_pc = 0x0001_0000 + 2 * code.len() as i32;
        let disp = (0x0001_0000 - branch_pc - 4) / 2;
        code.push(0xA000 | (disp as u16 & 0xFFF));
        code.push(0x0009);
        let regs = random_regs(&mut rng);
        // FPSCR: FR, SZ and DN vary (PR stays single); FD is set in one program in eight.
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(8) == 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        compare(
            &[(0x0001_0000, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                if fd {
                    cpu.set_sr(sr::MD | sr::FD);
                }
            },
            4000,
        );
    }
}

/// The random differential programs of `random_programs_match_interpreter`, run through the worker.
#[test]
fn async_random_programs_match_interpreter() {
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut code = Vec::new();
        while code.len() < 96 {
            if rng.below(8) == 0 {
                code.extend(random_branch(&mut rng));
            } else {
                code.push(random_plain(&mut rng));
            }
        }
        let branch_pc = 0x0001_0000 + 2 * code.len() as i32;
        let disp = (0x0001_0000 - branch_pc - 4) / 2;
        code.push(0xA000 | (disp as u16 & 0xFFF));
        code.push(0x0009);
        let regs = random_regs(&mut rng);
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(8) == 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        compare_async(
            &[(0x0001_0000, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                if fd {
                    cpu.set_sr(sr::MD | sr::FD);
                }
            },
            4000,
        );
    }
}

/// A block whose code is stored into while its compile is queued: the cancelled request never
/// installs, and the block that is installed later runs the new bytes.
#[test]
fn async_store_while_pending_cancels_and_never_installs_stale_code() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP, NOP, NOP, 0x000B, NOP]);
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    let mut cpu = Cpu::new();
    cpu.pc = 0x0001_0000;
    cpu.set_sr(sr::MD);
    let key = Key::of_cpu(&cpu);
    assert!(jit.lookup(&mut host.bus, cpu.pc, key).is_none(), "first lookup only queues");
    assert_eq!(jit.pending_count(), 1);
    // A store into the block's page (not a NOP any more: a MOV #1,R0 style opcode).
    host.bus.write16(0x0001_0004, 0x6003);
    let dirty = host.bus.take_dirty_code_pages();
    assert_eq!(dirty, vec![0x0001_0000]);
    jit.invalidate_pages(&dirty);
    assert_eq!(jit.pending_count(), 0, "the store cancels the request");
    assert_eq!(jit.stats.async_cancelled, 1);
    // The worker's answer for the cancelled request still arrives; it is consumed and dropped.
    jit.wait_pending(&mut host.bus);
    assert_eq!(jit.stats.async_installs, 0, "the cancelled result is not installed");
    assert_eq!(jit.stats.async_stale, 0);
    // The next lookup queues the block again, and that compile sees the new bytes.
    assert!(jit.lookup(&mut host.bus, cpu.pc, key).is_none());
    jit.wait_pending(&mut host.bus);
    assert_eq!(jit.stats.async_installs, 1);
    let id = jit.lookup(&mut host.bus, cpu.pc, key).expect("installed");
    assert_eq!(jit.info(id).steps, 4);
}

/// Bytes changed without a write notice (a host bypassing the protocol) are caught at install:
/// the result is dropped and the block is compiled again.
#[test]
fn async_result_for_changed_bytes_is_dropped_at_install() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP, NOP, 0x000B, NOP]);
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    let mut cpu = Cpu::new();
    cpu.pc = 0x0001_0000;
    cpu.set_sr(sr::MD);
    let key = Key::of_cpu(&cpu);
    assert!(jit.lookup(&mut host.bus, cpu.pc, key).is_none());
    // Change the second word behind the protocol's back.
    host.bus.load(0x0001_0002, &[0x6003]);
    jit.wait_pending(&mut host.bus);
    assert_eq!(jit.stats.async_stale, 1);
    assert_eq!(jit.stats.async_installs, 0);
    assert_eq!(jit.pending_count(), 0);
}

/// Dropping the cache with requests queued joins the worker without compiling them all.
#[test]
fn async_drop_with_queued_requests_joins_the_worker() {
    let mut bus = TestBus::new();
    for i in 0..200u32 {
        bus.load(0x0001_0000 + 0x100 * i, &[NOP, 0x000B, NOP]);
    }
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    let mut cpu = Cpu::new();
    cpu.set_sr(sr::MD);
    for i in 0..200u32 {
        cpu.pc = 0x0001_0000 + 0x100 * i;
        assert!(jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu)).is_none());
    }
    // Each lookup also installs what the worker has finished, so a fast worker may have answered
    // a few requests already: those are installed, the rest still pending.
    assert_eq!(jit.stats.async_requests, 200);
    assert_eq!(jit.pending_count() as u64 + jit.stats.async_installs, 200);
    drop(jit);
}

/// Stepping on through the middle of a live block (what the host does after an event boundary
/// stops a run) does not compile the rest of that block again, but entries that come from compiled
/// runs still count in full.
#[test]
fn lookups_inside_a_live_block_after_interpreted_steps_do_not_compile_a_tail() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP, NOP, NOP, NOP, NOP, 0x000B, NOP]);
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_hot_after(2);
    let mut cpu = Cpu::new();
    cpu.set_sr(sr::MD);
    let key = Key::of_cpu(&cpu);
    assert!(jit.lookup(&mut host.bus, 0x0001_0000, key).is_none(), "first lookup is cold");
    let head = jit.lookup(&mut host.bus, 0x0001_0000, key).expect("second lookup compiles");
    for _ in 0..200 {
        for pc in [0x0001_0004, 0x0001_0006, 0x0001_0008] {
            assert!(jit.lookup(&mut host.bus, pc, key).is_none());
        }
    }
    assert_eq!(jit.stats.compiled, 1, "no tail from interpreted continuation");
    for round in 0..2 {
        cpu.pc = 0x0001_0000;
        let chain = Chain { cycle_limit: u64::MAX, step_limit: 100 };
        jit.run(head, &mut cpu, &mut host, Start { cycles: 0, steps: 0 }, chain);
        let tail = jit.lookup(&mut host.bus, 0x0001_0004, key);
        assert_eq!(tail.is_some(), round == 1, "entries after compiled runs count in full");
    }
    assert_eq!(jit.stats.compiled, 2);
}

/// In async mode with `hot_after <= 1`, stepping through the interior of a block that finishes
/// installing before the CPU reaches its end must not cascade into compiling overlapping tail
/// blocks while `stats.runs == 0` (in either exact or block timing).
#[test]
fn async_stepping_through_installed_block_does_not_cascade_compile_tails() {
    for block_timing in [false, true] {
        let mut bus = TestBus::new();
        bus.load(0x0001_0000, &[NOP; 32]);
        let mut jit = Jit::new().expect("JIT");
        jit.set_block_timing(block_timing);
        jit.set_async(true).expect("compile worker");
        let mut cpu = Cpu::new();
        cpu.set_sr(sr::MD);
        let key = Key::of_cpu(&cpu);
        assert!(jit.lookup(&mut bus, 0x0001_0000, key).is_none());
        jit.wait_pending(&mut bus);
        assert_eq!(jit.stats.compiled, 1);
        for step in 1..32u32 {
            assert!(jit.lookup(&mut bus, 0x0001_0000 + step * 2, key).is_none());
            jit.wait_pending(&mut bus);
        }
        assert_eq!(
            jit.stats.compiled, 1,
            "block_timing={block_timing}: stepping through an installed block's interior must not cascade-compile tails"
        );
    }
}

/// Warm-up precompilation must queue known branch-target entries even while an earlier block
/// covering their PC is still in flight on the compile worker.
#[test]
fn async_precompile_entry_queues_branch_targets_inside_pending_blocks() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP; 16]);
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    let mut cpu = Cpu::new();
    cpu.set_sr(sr::MD);
    let key = Key::of_cpu(&cpu);
    assert!(jit.precompile_entry(&mut bus, 0x0001_0000, key));
    // 0x0001_0008 lies inside the block just queued at 0x0001_0000; precompile_entry must still queue it.
    assert!(jit.precompile_entry(&mut bus, 0x0001_0008, key));
    jit.wait_pending(&mut bus);
    assert_eq!(jit.stats.compiled, 2);
    assert!(jit.lookup(&mut bus, 0x0001_0000, key).is_some());
    assert!(jit.lookup(&mut bus, 0x0001_0008, key).is_some());
}

#[test]
fn delayed_slot_fpscr_change_does_not_chain_under_old_key() {
    // fadd; bra back to it with `lds r0,fpscr` in the slot. r0 sets PR, which the next
    // iteration's fadd must see: a chained block compiled for PR = 0 would be wrong.
    let code = vec![0xF010, 0xAFFD, 0x406A];
    let program = vec![(0x0001_0000, code)];
    compare(&program, |cpu, _| {
        cpu.r[0] = 1 << 19;
        cpu.fr[0][0] = 1.5f32.to_bits();
        cpu.fr[0][1] = 2.25f32.to_bits();
    }, 200);
}

#[test]
fn delayed_slot_sr_change_does_not_chain_under_old_key() {
    // fadd; bra back to it with `ldc r0,sr` in the slot. r0 sets FD, so the next fadd must raise
    // the FPU-disabled exception instead of running inline.
    let code = vec![0xF010, 0xAFFD, 0x400E];
    let program = vec![(0x0001_0000, code)];
    compare(&program, |cpu, _| cpu.r[0] = sr::MD | sr::FD, 200);
}

#[test]
fn ldc_sr_as_the_last_step_compiles_its_fast_and_slow_paths() {
    // `add #1,r1; ldc r0,sr` in privileged mode: the ldc is a non-delayed last step, so it takes
    // the inline SR fast path. r0 = MD keeps the mode (fast path); r0 = MD | RB flips the bank
    // (slow tail). The ordinary add keeps the block non-empty when the slow tail is emitted.
    let code = looped(&[0x7101, 0x400E]);
    let program = vec![(0x0001_0000, code)];
    let (_, jit) = compare(&program, |cpu, _| cpu.r[0] = sr::MD, 200);
    assert!(jit.stats.compiled > 0);
    let (_, jit) = compare(&program, |cpu, _| cpu.r[0] = sr::MD | sr::RB, 200);
    assert!(jit.stats.compiled > 0);
}

/// FR values that make FPU results depend on the bank and on SZ.
fn set_fpu_regs(cpu: &mut Cpu, _bus: &mut TestBus) {
    cpu.r[0] = 3;
    for bank in 0..2u8 {
        for i in 0..16u8 {
            cpu.fr[usize::from(bank)][usize::from(i)] = (1.0f32 + f32::from(i) * 0.37 + f32::from(bank)).to_bits();
        }
    }
}

#[test]
fn frchg_and_fschg_inside_a_loop_match_interpreter() {
    // Two FRCHG and two FSCHG per pass: the block key comes back to its entry key, so the loop
    // is native. The FMOV between the FSCHG is a pair move (SZ = 1), inline.
    let code = vec![
        0xF010, // fadd fr1,fr0
        0xFBFD, // frchg
        0xF012, // fmul fr1,fr0
        0xF3FD, // fschg
        0xF21C, // fmov xd0,dr2 (SZ = 1: pair move, inline)
        0xF3FD, // fschg
        0xFBFD, // frchg
        0xF12E, // fmac fr0,fr1,fr2
        0xAFF7, // bra 0x10000
        0x0009, // nop (slot)
    ];
    let program = vec![(0x0001_0000, code)];
    let (cpu, jit) = compare(&program, set_fpu_regs, 3000);
    assert!(cpu.retired > 0);
    assert!(jit.stats.compiled > 0);
}

#[test]
fn odd_frchg_loop_matches_interpreter() {
    // One FRCHG per pass: the key at the back-edge differs from the entry key, so the block must
    // chain (or return) under its exit key, and the next block runs in the other bank.
    let code = vec![
        0xF010, // fadd fr1,fr0
        0xFBFD, // frchg
        0xF012, // fmul fr1,fr0
        0xAFF9, // bra 0x10000
        0x0009, // nop (slot)
    ];
    let program = vec![(0x0001_0000, code)];
    compare(&program, set_fpu_regs, 3000);
}

#[test]
fn frchg_in_delay_slot_matches_interpreter() {
    // FRCHG as the slot of a backward branch is a helper step that changes the key; the block
    // must not chain or loop after it.
    let code = vec![
        0xF010, // fadd fr1,fr0
        0xF012, // fmul fr1,fr0
        0xAFFB, // bra 0x10000
        0xFBFD, // frchg (slot)
    ];
    let program = vec![(0x0001_0000, code)];
    compare(&program, set_fpu_regs, 3000);
}

/// An instruction word of the family `base` with register fields `n` and `m`.
fn nm(base: u16, n: u16, m: u16) -> u16 {
    base | n << 8 | m << 4
}

/// MOV.B Rm,@Rn (helper step).
const MOVB_ST: u16 = 0x2000;
/// MOV.B @Rm,Rn (helper step).
const MOVB_LD: u16 = 0x6000;
/// MOV.L Rm,@Rn (inline when the address is RAM).
const MOVL_ST: u16 = 0x2002;
/// ADD Rm,Rn.
const ADD_RM: u16 = 0x300C;
/// FADD FRm,FRn.
const FADD: u16 = 0xF000;
/// FSUB FRm,FRn.
const FSUB: u16 = 0xF001;
/// FMUL FRm,FRn.
const FMUL: u16 = 0xF002;
/// FMAC FR0,FRm,FRn.
const FMAC: u16 = 0xF00E;
/// FMOV FRm,FRn (single precision with SZ = 0).
const FMOV_RR: u16 = 0xF00C;

#[test]
fn helper_steps_in_the_middle_see_and_leave_registers_exact() {
    // Inline writes to r1, r2 and r4 (dirty) feed helper byte accesses; the helper's results (r2
    // from memory, the byte at r4) are read by later inline code. The loop runs the sequence again.
    let code = vec![
        0xE105,                 // mov #5,r1
        nm(ADD_RM, 3, 1),       // add r1,r3
        nm(MOVB_ST, 4, 1),      // mov.b r1,@r4          helper: reads r1 and r4
        nm(MOVB_LD, 2, 4),      // mov.b @r4,r2          helper: writes r2
        nm(ADD_RM, 3, 2),       // add r2,r3             inline: reads the helper's r2
        nm(MOVL_ST, 4, 3),      // mov.l r3,@r4          inline store
        nm(MOVB_LD, 5, 4),      // mov.b @r4,r5          helper
        nm(ADD_RM, 6, 5),       // add r5,r6
        0x7404,                 // add #4,r4
        0x4015,                 // cmp/pl r0
        0x8B02,                 // bf 0x1000C (skip the branch when r0 <= 0)
        0x0009,                 // nop
        0xAFF4,                 // bra 0x10000 (target: pc + 4 - 24 = 0x10000)
        0x0009,                 // nop
        0x0009,                 // nop
        0x0009,                 // nop
    ];
    let (cpu, _) = compare(
        &[(0x1_0000, code)],
        |cpu, _| {
            cpu.r[4] = 0x0020_0010;
            cpu.r[0] = 1;
        },
        2_000,
    );
    assert_eq!(cpu.r[1], 5);
}

#[test]
fn exception_on_slow_path_sees_flushed_registers() {
    // Inline code writes r8..r11 (dirty) and then a misaligned MOV.L store raises an address error
    // on the helper's slow path. The handler at VBR + 0x100 copies r8 to r9 and loops.
    let code = vec![
        0xE811, // mov #17,r8
        0xE922, // mov #34,r9
        nm(ADD_RM, 10, 8), // add r8,r10
        nm(ADD_RM, 11, 9), // add r9,r11
        nm(MOVL_ST, 4, 9), // mov.l r9,@r4 with r4 odd: address error
        0xE999, // not reached
        0xAFFE, // not reached
        NOP,
    ];
    // The handler runs with SR.RB set, so R0–R7 are the other bank; R8 and R9 are shared.
    let handler = vec![
        0x6983, // mov r8,r9
        0xAFFE, // bra self
        NOP,
    ];
    let (cpu, _) = compare(
        &[(0x1_0000, code), (0x100, handler)],
        |cpu, _| {
            cpu.r[4] = 0x0020_0001;
        },
        200,
    );
    assert_eq!(cpu.r[9], 17, "handler saw r8 written by inline code");
    assert_eq!(cpu.r[10], 17);
    assert_eq!(cpu.r[11], 34);
}

#[test]
fn many_registers_and_both_fr_banks_in_a_loop_match_interpreter() {
    // A loop touching R0–R15, T, PR (bsr/rts), FPUL, and FR0–FR15 of both banks: FRCHG and FSCHG
    // inside the loop, helper byte accesses, and a native loop back-edge with budget exits.
    let code = vec![
        nm(FADD, 0, 1),        // fadd fr1,fr0           bank per key
        0xFBFD,                // frchg
        nm(FMUL, 2, 3),        // fmul fr3,fr2           other bank
        nm(FMAC, 5, 7),       // fmac fr0,fr7,fr5
        nm(FSUB, 9, 8),        // fsub fr8,fr9
        nm(FMOV_RR, 10, 11),   // fmov fr11,fr10
        0xF3FD,                // fschg (SZ = 1, so the FMOV family moves pairs)
        0xF3FD,                // fschg back
        nm(FADD, 12, 15),      // fadd fr15,fr12
        0xFBFD,                // frchg back
        0x4115,                // cmp/pl r1
        nm(MOVB_LD, 13, 14),   // mov.b @r14,r13         helper
        nm(ADD_RM, 12, 13),    // add r13,r12
        nm(MOVL_ST, 14, 12),   // mov.l r12,@r14         inline store
        0x4D00,                // shll r13 (inline shift)
        0x0229,                // movt r2 (inline T read)
        nm(ADD_RM, 1, 2),      // add r2,r1
        0x7F01,                // add #1,r15
        0x8D02,                // bt/s 0x10026 (taken when T=1; slot below)
        0x0009,                // nop (slot)
        0x4015,                // cmp/pl r0
        0x8B01,                // bf 0x1002A
        0xAFEA,                // bra 0x10000 (loop)
        0x0009,                // nop (slot)
        0xF01D,                // flds fr0,fpul
        0xF00D | 0x0300,       // fsts fpul,fr3
        0x0009,
    ];
    let program = vec![(0x0001_0000, code)];
    let (cpu, jit) = compare(
        &program,
        |cpu, _| {
            for (i, r) in cpu.r.iter_mut().enumerate() {
                *r = 0x0020_0000 + 4 * i as u32;
            }
            cpu.r[0] = 3;
            cpu.r[1] = 1;
            cpu.r[14] = 0x0020_0040;
            cpu.pr = 0x0001_0010;
            cpu.fpul = 0x3F80_0000;
            set_fpu_regs(cpu, &mut TestBus::new());
        },
        6_000,
    );
    assert!(cpu.retired > 0);
    assert!(jit.stats.block_steps > 0);
}

/// One random word from the extended mix: the plain generator plus the families that touch
/// the registers the register cache holds (T, PR, FPUL, both FR banks, FRCHG/FSCHG), and helper
/// byte and word forms.
fn random_wide(rng: &mut Rng) -> u16 {
    let n = rng.below(16) as u16;
    let m = rng.below(16) as u16;
    match rng.below(24) {
        0 => 0xFBFD,                                   // frchg
        1 => 0xF3FD,                                   // fschg
        2 => 0x405A | n << 8,                          // lds rn,fpul
        3 => 0x005A | n << 8,                          // sts fpul,rn
        4 => 0x402A | n << 8,                          // lds rn,pr
        5 => 0x002A | n << 8,                          // sts pr,rn
        6 => 0xF01D | m << 8,                          // flds frm,fpul
        7 => 0xF00D | n << 8,                          // fsts fpul,frn
        8 => nm(FADD, n, m),
        9 => nm(FSUB, n, m),
        10 => nm(FMUL, n, m),
        11 if n == m => 0xF0ED | (n & 15) << 8,                // fipr fvm,fvn
        11 => nm(FMAC, n, m),
        12 => nm(FMOV_RR, n, m),
        13 => nm(MOVB_ST, n, m),
        14 => nm(MOVB_LD, n, m),
        15 => nm(0x2001, n, m),                        // mov.w rm,@rn
        16 => nm(0x6001, n, m),                        // mov.w @rm,rn
        17 => nm(0x3008, n, m),                        // sub rm,rn
        18 => nm(0x3000, n, m),                        // cmp/eq rm,rn (T)
        19 => nm(0x6008, n, m),                        // swap.b
        _ => random_plain(rng),
    }
}

#[test]
fn wide_random_programs_match_interpreter() {
    // 1200 seeds: longer blocks than the first random test, more registers per block, and loops
    // with budget exits (4000 steps against blocks that loop).
    for seed in 1..=1200u64 {
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let mut code = Vec::new();
        while code.len() < 80 {
            if rng.below(10) == 0 {
                code.extend(random_branch(&mut rng));
            } else {
                code.push(random_wide(&mut rng));
            }
        }
        let branch_pc = 0x0001_0000 + 2 * code.len() as i32;
        let disp = (0x0001_0000 - branch_pc - 4) / 2;
        code.push(0xA000 | (disp as u16 & 0xFFF));
        code.push(0x0009);
        let regs = random_regs(&mut rng);
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(10) == 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        let pr = rng.next() as u32;
        let sr_t = rng.below(2) as u32;
        compare(
            &[(0x0001_0000, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                cpu.pr = pr;
                cpu.set_sr(sr::MD | sr_t | if fd { sr::FD } else { 0 });
            },
            4000,
        );
    }
}



/// One instruction of the families the inline emitter runs in phase 5: byte, word, R0 and GBR
/// memory forms, the system-register `.L` moves, FPUL and FPSCR, SHAD/SHLD, STC SR, MOVA and the
/// PC-relative word load. Privileged forms are in it too: they raise in user mode.
fn random_mem_family(rng: &mut Rng) -> u16 {
    let n = rng.below(16) as u16;
    let m = rng.below(16) as u16;
    let imm = rng.below(256) as u16;
    let d = rng.below(16) as u16;
    match rng.below(52) {
        0 => 0x6000 | n << 8 | m << 4,           // mov.b @Rm,Rn
        1 => 0x6001 | n << 8 | m << 4,           // mov.w @Rm,Rn
        2 => 0x2000 | n << 8 | m << 4,           // mov.b Rm,@Rn
        3 => 0x2001 | n << 8 | m << 4,           // mov.w Rm,@Rn
        4 => 0x2004 | n << 8 | m << 4,           // mov.b Rm,@-Rn
        5 => 0x2005 | n << 8 | m << 4,           // mov.w Rm,@-Rn
        6 => 0x6004 | n << 8 | m << 4,           // mov.b @Rm+,Rn
        7 => 0x6005 | n << 8 | m << 4,           // mov.w @Rm+,Rn
        8 => 0x8400 | m << 4 | d,                // mov.b @(d,Rm),R0
        9 => 0x8500 | m << 4 | d,                // mov.w @(d,Rm),R0
        10 => 0x8000 | n << 4 | d,               // mov.b R0,@(d,Rn)
        11 => 0x8100 | n << 4 | d,               // mov.w R0,@(d,Rn)
        12 => 0x000C | n << 8 | m << 4,          // mov.b @(R0,Rm),Rn
        13 => 0x000D | n << 8 | m << 4,          // mov.w @(R0,Rm),Rn
        14 => 0x000E | n << 8 | m << 4,          // mov.l @(R0,Rm),Rn
        15 => 0x0004 | n << 8 | m << 4,          // mov.b Rm,@(R0,Rn)
        16 => 0x0005 | n << 8 | m << 4,          // mov.w Rm,@(R0,Rn)
        17 => 0x0006 | n << 8 | m << 4,          // mov.l Rm,@(R0,Rn)
        18 => 0xC000 | imm,                      // mov.b R0,@(d,GBR)
        19 => 0xC100 | imm,                      // mov.w R0,@(d,GBR)
        20 => 0xC200 | imm,                      // mov.l R0,@(d,GBR)
        21 => 0xC400 | imm,                      // mov.b @(d,GBR),R0
        22 => 0xC500 | imm,                      // mov.w @(d,GBR),R0
        23 => 0xC600 | imm,                      // mov.l @(d,GBR),R0
        24 => 0x9000 | n << 8 | imm,             // mov.w @(d,PC),Rn
        25 => 0xC700 | imm,                      // mova @(d,PC),R0
        26 => 0x400C | n << 8 | m << 4,          // shad Rm,Rn
        27 => 0x400D | n << 8 | m << 4,          // shld Rm,Rn
        28 => 0x0002 | n << 8,                   // stc SR,Rn
        29 => 0x4056 | n << 8,                   // lds.l @Rm+,FPUL
        30 => 0x4052 | n << 8,                   // sts.l FPUL,@-Rn
        31 => 0x4066 | n << 8,                   // lds.l @Rm+,FPSCR
        32 => 0x4062 | n << 8,                   // sts.l FPSCR,@-Rn
        33 => 0x406A | n << 8,                   // lds Rm,FPSCR
        34 => 0x006A | n << 8,                   // sts FPSCR,Rn
        35 => 0x4017 | n << 8,                   // ldc.l @Rm+,GBR
        36 => 0x4013 | n << 8,                   // stc.l GBR,@-Rn
        37 => 0x4006 | n << 8,                   // lds.l @Rm+,MACH
        38 => 0x4016 | n << 8,                   // lds.l @Rm+,MACL
        39 => 0x4002 | n << 8,                   // sts.l MACH,@-Rn
        40 => 0x4012 | n << 8,                   // sts.l MACL,@-Rn
        41 => 0x4037 | n << 8,                   // ldc.l @Rm+,SSR (privileged)
        42 => 0x4047 | n << 8,                   // ldc.l @Rm+,SPC (privileged)
        43 => 0x4027 | n << 8,                   // ldc.l @Rm+,VBR (privileged)
        44 => 0x40F6 | n << 8,                   // ldc.l @Rm+,DBR (privileged)
        45 => 0x4033 | n << 8,                   // stc.l SSR,@-Rn (privileged)
        46 => 0x4043 | n << 8,                   // stc.l SPC,@-Rn (privileged)
        47 => 0x4023 | n << 8,                   // stc.l VBR,@-Rn (privileged)
        48 => 0x40F2 | n << 8,                   // stc.l DBR,@-Rn (privileged)
        49 => 0x4032 | n << 8,                   // stc.l SGR,@-Rn (privileged)
        50 => n << 8 | m << 4 | 0x000C,          // mov.b @(R0,Rm),Rn (R0 base, plain)
        _ => 0x6003 | n << 8 | m << 4,           // mov Rm,Rn
    }
}

/// A random program of the memory families, with plain instructions and branches around them.
fn random_mem_program(rng: &mut Rng) -> Vec<u16> {
    let mut code = Vec::new();
    while code.len() < 80 {
        match rng.below(10) {
            0 => code.extend(random_branch(rng)),
            1..=2 => code.push(random_plain(rng)),
            _ => code.push(random_mem_family(rng)),
        }
    }
    let branch_pc = 0x0001_0000 + 2 * code.len() as i32;
    let disp = (0x0001_0000 - branch_pc - 4) / 2;
    code.push(0xA000 | (disp as u16 & 0xFFF));
    code.push(0x0009);
    code
}

#[test]
fn memory_families_match_interpreter() {
    // Byte, word and longword forms, GBR and R0 forms, system-register moves, FPUL and FPSCR,
    // shifts, MOVA and STC SR, with user and privileged mode and FD set in some programs.
    for seed in 1..=800u64 {
        let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) | 1);
        let code = random_mem_program(&mut rng);
        let regs = random_regs(&mut rng);
        let gbr = 0x0020_0000 + rng.below(0x4000) as u32 * 4;
        let other: [u32; 6] = std::array::from_fn(|_| random_regs(&mut rng)[rng.below(16) as usize]);
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(8) == 0;
        let md = rng.below(3) != 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        compare(
            &[(0x0001_0000, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.gbr = gbr;
                cpu.ssr = other[0];
                cpu.spc = other[1];
                cpu.vbr = other[2];
                cpu.dbr = other[3];
                cpu.sgr = other[4];
                cpu.mach = other[5];
                cpu.macl = other[0] ^ other[1];
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                cpu.set_sr(if md { sr::MD } else { 0 } | if fd { sr::FD } else { 0 });
            },
            4000,
        );
    }
}

#[test]
fn shift_counts_match_interpreter() {
    // SHAD and SHLD by every count from +40 to -41 (zero, ±1, ±31, ±32, ±33 among them), on a
    // value with the top bit set, so that the sign fill and the zero fill both show.
    let code = vec![
        0x412C, // shad r2,r1           0x10000
        0x432D, // shld r2,r3           0x10002
        0x72FF, // add #-1,r2           0x10004
        0x6023, // mov r2,r0            0x10006
        0x7029, // add #41,r0           0x10008
        0x8800, // cmp/eq #0,r0         0x1000A
        0x8BF8, // bf 0x10000           0x1000C
        0x0009, // nop                  0x1000E
        0xAFFE, // bra self             0x10010
        NOP,
    ];
    let (cpu, _) = compare(
        &[(0x1_0000, code)],
        |cpu, _| {
            cpu.r[1] = 0x8000_0001;
            cpu.r[2] = 40;
            cpu.r[3] = 0xDEAD_BEEF;
        },
        2_000,
    );
    assert_eq!(cpu.r[0], 0);
}

#[test]
fn byte_and_word_loads_sign_extend_match_interpreter() {
    // A byte and a word with the top bit set, loaded through every addressing form (the memory
    // is RAM, so the inline path runs).
    let code = vec![
        0x6540, // mov.b @r4,r5          r5 = 0xFFFF_FF80
        0x6641, // mov.w @r4,r6          r6 = 0xFFFF_8000
        0x6744, // mov.b @r4+,r7         r7 = 0xFFFF_FF80 (r4 += 1)
        0x8552, // mov.w @(4,r5),r0      r5 is the byte's value, so this is a misaligned access
        0xAFFE, // bra self
        NOP,
    ];
    let (cpu, _) = compare(
        &[(0x1_0000, code)],
        |cpu, bus| {
            cpu.r[4] = 0x0020_0000;
            bus.load(0x0020_0000, &[0x0080, 0x8000, 0x0080, 0x0080]);
        },
        200,
    );
    assert_eq!(cpu.r[7], 0xFFFF_FF80);
}

#[test]
fn misaligned_word_store_in_a_block_raises_with_flushed_registers() {
    // Byte and word moves in one block, then a misaligned MOV.W store: the exception sees r8..r11
    // as the inline code left them, and the handler copies r8.
    let code = vec![
        0xE811,        // mov #17,r8
        0xE922,        // mov #34,r9
        nm(ADD_RM, 10, 8), // add r8,r10
        0x2091,        // mov.w r9,@r0 (r0 is the address below)  -- helper or inline
        nm(0x2001, 4, 9), // mov.w r9,@r4 with r4 odd: address error
        0xE999,        // not reached
        0xAFFE,        // not reached
        NOP,
    ];
    let handler = vec![0x6983, 0xAFFE, NOP]; // mov r8,r9 at VBR + 0x100
    let (cpu, _) = compare(
        &[(0x1_0000, code), (0x100, handler)],
        |cpu, _| {
            cpu.r[0] = 0x0020_0000;
            cpu.r[4] = 0x0020_0001;
        },
        200,
    );
    assert_eq!(cpu.r[9], 17, "handler saw r8 written by inline code");
}

#[test]
fn byte_store_into_own_code_page_matches_interpreter() {
    // The byte store rewrites the low byte of the word at 0x10010 (0x7000 becomes add #5,r0). The
    // block holding the store is on a code page, so the JIT must leave it and drop the page's blocks.
    let code = vec![
        0x2450, // mov.b r5,@r4          0x10000 (r4 = 0x10010, r5 = 0x05)
        0x7601, // add #1,r6             0x10002
        0x4710, // dt r7                 0x10004
        0x8BFB, // bf 0x10000            0x10006
        0xA002, // bra 0x10010           0x10008
        NOP,    // slot                  0x1000A
        NOP,
        NOP,
        0x7000, // add #0,r0 (patched)   0x10010
        0xAFFE, // bra self              0x10012
        NOP,
    ];
    let (cpu, jit) = compare(
        &[(0x1_0000, code)],
        |cpu, _| {
            cpu.r[4] = 0x0001_0010;
            cpu.r[5] = 0x05;
            cpu.r[7] = 2;
        },
        400,
    );
    assert_eq!(cpu.r[0], 5, "patched instruction executed");
    assert!(jit.stats.invalidated > 0, "the code page was invalidated");
}

#[test]
fn byte_pair_store_across_a_page_into_code_matches_interpreter() {
    // Two byte stores off r4 share one range check. The first byte is on a page without code, the
    // second is the low byte of the first instruction of a compiled function on the next page
    // (add #1,r5 becomes add #5,r5). The check must look at the second byte's page too.
    let function = vec![
        0x7501, // add #1,r5 (patched)   0x11000
        0x000B, // rts                   0x11002
        NOP,
    ];
    for disp in [1u16, 2] {
        let code = vec![
            0x480B,        // jsr @r8               0x20000
            NOP,           // slot                  0x20002
            0x2410,        // mov.b r1,@r4          0x20004
            0x8040 | disp, // mov.b r0,@(disp,r4)   0x20006
            0x4710,        // dt r7                 0x20008
            0x8BF9,        // bf 0x20000            0x2000A
            0xAFFE,        // bra self              0x2000C
            NOP,
        ];
        let (cpu, jit) = compare(
            &[(0x2_0000, code), (0x1_1000, function.clone())],
            |cpu, _| {
                cpu.pc = 0x0002_0000;
                cpu.r[8] = 0x0001_1000;
                cpu.r[4] = 0x0001_1000 - u32::from(disp);
                cpu.r[0] = 0x05;
                cpu.r[1] = 0x09;
                cpu.r[7] = 4;
            },
            200,
        );
        assert_eq!(cpu.r[5], 1 + 3 * 5, "patched instruction executed");
        assert!(jit.stats.invalidated > 0, "the code page was invalidated");
    }
}

#[test]
fn bt_s_with_memory_slot_matches_interpreter() {
    // BT/S whose slot loads a word: taken with an aligned address (the slot runs inline), not taken
    // (the slot is the next step), and taken with a misaligned address (the slot raises an address
    // error, which the helper gives for the whole step).
    let code = vec![
        0x3100, // cmp/eq r0,r1         0x10000
        0x8D01, // bt/s 0x10008         0x10002
        0x6541, // mov.w @r4,r5 (slot)  0x10004
        0x7601, // add #1,r6            0x10006
        0x7702, // add #2,r7            0x10008
        0xAFFE, // bra self             0x1000A
        NOP,
    ];
    let handler = vec![0xE107, 0xAFFE, NOP]; // mov #7,r1 at VBR + 0x100
    for (r0, r4) in [(3u32, 0x0020_0000u32), (4, 0x0020_0000), (3, 0x0020_0001)] {
        let (cpu, _) = compare(
            &[(0x1_0000, code.clone()), (0x100, handler.clone())],
            |cpu, bus| {
                cpu.r[0] = r0;
                cpu.r[1] = 3;
                cpu.r[4] = r4;
                bus.load(0x0020_0000, &[0x1234, 0x5678]);
            },
            200,
        );
        assert!(cpu.retired > 0);
    }
}

#[test]
fn lds_fpscr_in_a_loop_changes_the_key_for_the_next_block() {
    // LDS.L FPSCR sets PR: the next pass's FADD must run in double precision, so the block the
    // loop would chain into under the old key must not be used.
    let code = vec![
        0xF010, // fadd fr1,fr0          0x10000
        0x4466, // lds.l @r4+,fpscr     0x10002 (memory holds PR set, then 0)
        0xAFFA, // bra 0x10000           0x10004
        0x0009, // nop (slot)            0x10006
    ];
    let program = vec![(0x0001_0000, code)];
    compare(
        &program,
        |cpu, bus| {
            cpu.r[4] = 0x0020_0000;
            cpu.fr[0][0] = 1.5f32.to_bits();
            cpu.fr[0][1] = 2.25f32.to_bits();
            cpu.set_sr(sr::MD);
            bus.load(0x0020_0000, &[0x0000, 0x0008, 0x0000, 0x0000, 0x0000, 0x0000, 0x0000, 0x0000]);
        },
        400,
    );
}

/// Base address of the random structured programs.
const CFG_BASE: u32 = 0x0001_0000;

/// A random structured program on one page at [`CFG_BASE`]: 4 to 16 blocks of 1 to 4 plain
/// instructions, each ending in a branch to another block (BT, BF, BT/S, BF/S, BRA), a call (BSR,
/// returning to the next block), a return (RTS), a register jump (JMP or JSR, to a random register),
/// or a fall-through. The last block loops back to the first. Targets are chosen at random, so
/// unit edges, side exits, calls and returns with matching and mismatching PR all run, and the
/// program never ends by itself: the step limit does.
fn random_cfg(rng: &mut Rng) -> Vec<u16> {
    let blocks = 4 + rng.below(13) as usize;
    let bodies: Vec<Vec<u16>> = (0..blocks).map(|_| (0..=rng.below(4)).map(|_| random_plain(rng)).collect()).collect();
    let kinds: Vec<u8> = (0..blocks).map(|i| if i + 1 == blocks { 4 } else { rng.below(9) as u8 }).collect();
    // Words of each block's terminator, by kind.
    let term_words = |kind: u8| match kind {
        0 | 1 => 1,
        2..=7 => 2,
        _ => 0,
    };
    let mut starts = Vec::with_capacity(blocks);
    let mut at = 0usize;
    for i in 0..blocks {
        starts.push(at);
        at += bodies[i].len() + term_words(kinds[i]);
    }
    let addr = |i: usize| CFG_BASE + 2 * starts[i] as u32;
    let mut code = Vec::with_capacity(at);
    for i in 0..blocks {
        code.extend_from_slice(&bodies[i]);
        let pc = addr(i) + 2 * bodies[i].len() as u32;
        let target = if i + 1 == blocks { 0 } else { rng.below(blocks as u64) as usize };
        // disp8 (BT, BF, BT/S, BF/S) and disp12 (BRA, BSR) in words from pc + 4; the program is
        // short enough that every block is in reach of every other.
        let disp8 = |to: u32| (((to.wrapping_sub(pc + 4)) as i32 / 2) & 0xFF) as u16;
        let disp12 = |to: u32| (((to.wrapping_sub(pc + 4)) as i32 / 2) & 0xFFF) as u16;
        match kinds[i] {
            0 => code.push(0x8900 | disp8(addr(target))),
            1 => code.push(0x8B00 | disp8(addr(target))),
            2 => code.extend([0x8D00 | disp8(addr(target)), random_plain(rng)]),
            3 => code.extend([0x8F00 | disp8(addr(target)), random_plain(rng)]),
            4 => code.extend([0xA000 | disp12(addr(target)), if rng.below(2) == 0 { NOP } else { random_plain(rng) }]),
            5 => code.extend([0xB000 | disp12(addr(target)), random_plain(rng)]),
            6 => code.extend([0x000B, random_plain(rng)]),
            7 => code.extend([if rng.below(2) == 0 { 0x400B } else { 0x402B } | (rng.below(16) as u16) << 8, random_plain(rng)]),
            _ => {}
        }
    }
    code
}

/// Structured random programs on the chained, linked and region paths, with the interpreter as
/// the reference. Regions are formed on the first chain attempt (see [`TEST_REGION_HOT`]).
#[test]
fn random_cfg_programs_match_interpreter() {
    let mut regions = 0;
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let code = random_cfg(&mut rng);
        let regs = random_regs(&mut rng);
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(8) == 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        let (_, jit) = compare(
            &[(CFG_BASE, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                if fd {
                    cpu.set_sr(sr::MD | sr::FD);
                }
            },
            3000,
        );
        regions += jit.stats.regions_formed;
    }
    assert!(regions > 300, "regions formed: {regions}");
}

/// The same structured programs with mode switches in them: FRCHG and FSCHG in bodies and in every
/// kind of delay slot, and loads of FPSCR and SR from registers that hold plausible values, so runs
/// continue under changed keys and leave where a loaded value does not match.
#[test]
fn random_mode_switches_match_interpreter() {
    let mut regions = 0;
    for seed in 1..=150u64 {
        let mut rng = Rng(seed.wrapping_mul(0xD6E8_FEB8_6659_FD93) | 1);
        let mut code = random_cfg(&mut rng);
        for at in 0..code.len() {
            // Leave the branches (and what they reach) in place: a replaced word is a plain one or a slot.
            let op = sh4::decode::decode(code[at]);
            if op.is_branch() || rng.below(5) != 0 {
                continue;
            }
            let slot = at > 0 && sh4::decode::decode(code[at - 1]).is_branch();
            code[at] = match rng.below(if slot { 4 } else { 7 }) {
                0 | 1 => 0xFBFD,
                2 | 3 => 0xF3FD,
                4 | 5 => 0x406A | (12 + rng.below(2) as u16) << 8,
                _ => 0x400E | (14 + rng.below(2) as u16) << 8,
            };
        }
        let mut regs = random_regs(&mut rng);
        let fpscr = 0x0004_0001u32;
        regs[12] = fpscr;
        regs[13] = fpscr ^ [0, 1 << 21, 1 << 20, 1 << 18][rng.below(4) as usize];
        regs[14] = sr::MD;
        regs[15] = sr::MD | [0, sr::BL, 0xF0, 1][rng.below(4) as usize];
        let mut fr = [[0u32; 16]; 2];
        for r in fr.iter_mut().flatten() {
            *r = random_fr(&mut rng);
        }
        let setup = |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r = regs;
            cpu.fpscr = fpscr;
            cpu.fr = fr;
        };
        let (_, jit) = compare(&[(CFG_BASE, code.clone())], setup, 3000);
        regions += jit.stats.regions_formed;
        for window in 0..4 {
            compare_with(&[(CFG_BASE, code.clone())], setup, 600, Some(seed * 1000 + window));
        }
        for steps in 1..=12 {
            compare(&[(CFG_BASE, code.clone())], setup, steps);
        }
    }
    assert!(regions > 80, "regions formed: {regions}");
}

/// A host that lets runs go on after device accesses and at their cycle limit ([`JitHost::resume`]),
/// with a random next event each time, and refuses now and then.
struct ResumingHost {
    bus: TestBus,
    rng: Rng,
    /// Cycle the devices are at.
    synced: u64,
    resumed: u64,
}

impl JitHost for ResumingHost {
    type Bus = TestBus;
    fn bus(&mut self) -> &mut TestBus {
        &mut self.bus
    }
    fn set_position(&mut self, _pc: u32, _step: u64) {}
    fn advance(&mut self, from: u64, to: u64) {
        assert!(from == self.synced && to >= from, "devices at {}, advanced from {from} to {to}", self.synced);
        self.synced = to;
    }
    fn resumes(&self) -> bool {
        true
    }
    fn resume(&mut self, cpu: &Cpu, now: u64) -> Option<Resume> {
        assert_eq!(self.synced, now, "resumed with the devices behind");
        if cpu.is_sleeping() || self.bus.code_pages_dirty() || self.rng.below(8) == 0 {
            return None;
        }
        self.resumed += 1;
        Some(Resume { limit: now + 1 + self.rng.below(300), irq: 0 })
    }
}

/// Runs that go on in place, over the structured random programs: every run must end with the
/// interpreter's state after the same number of steps and cycles, within its step limit.
#[test]
fn resumed_runs_match_interpreter() {
    let mut resumed = 0;
    for seed in 1..=100u64 {
        let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) | 1);
        let mut code = random_cfg(&mut rng);
        if seed % 3 == 0 {
            // Mode switches between plain operations: a run may go on under another key.
            for at in 1..code.len() {
                let plain = |op: u16| !sh4::decode::decode(op).is_branch();
                if plain(code[at]) && plain(code[at - 1]) && rng.below(6) == 0 {
                    code[at] = [0xFBFD, 0xF3FD][rng.below(2) as usize];
                }
            }
        }
        let regs = random_regs(&mut rng);
        let mut fr = [[0u32; 16]; 2];
        for r in fr.iter_mut().flatten() {
            *r = random_fr(&mut rng);
        }
        let setup = |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r = regs;
            cpu.fpscr = 0x0004_0001;
            cpu.fr = fr;
        };
        let program = [(CFG_BASE, code)];
        let (mut cpu_i, mut bus_i) = start_state(&program, &setup);
        let (mut cpu, bus) = start_state(&program, &setup);
        let mut host = ResumingHost { bus, rng, synced: 0, resumed: 0 };
        let mut jit = Jit::with_backend(Backend::Hand).expect("JIT");
        jit.set_block_timing(true);
        jit.set_region_hot(if seed % 2 == 0 { TEST_REGION_HOT } else { 0 });
        let (mut total, mut interp) = (Totals { cycles: 0, steps: 0 }, Totals { cycles: 0, steps: 0 });
        while total.steps < 4000 {
            let dirty = host.bus.take_dirty_code_pages();
            if !dirty.is_empty() {
                jit.invalidate_pages(&dirty);
            }
            let step_limit = (1 + host.rng.below(1500)).min(4000 - total.steps);
            match jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu)) {
                Some(id) if u64::from(jit.info(id).steps) <= step_limit => {
                    let chain = Chain { cycle_limit: 1 + host.rng.below(300), step_limit };
                    let out = jit.run(id, &mut cpu, &mut host, Start { cycles: total.cycles, steps: total.steps }, chain);
                    assert!(out.steps <= step_limit, "seed {seed}: {} steps of {step_limit}", out.steps);
                    total.steps += out.steps;
                    total.cycles += out.cycles;
                }
                _ => {
                    total.cycles += u64::from(cpu.step(&mut host.bus));
                    total.steps += 1;
                }
            }
            // The rest of the run's cycles, as the dispatcher would.
            host.synced = total.cycles;
            while interp.steps < total.steps {
                interp.cycles += u64::from(cpu_i.step(&mut bus_i));
                interp.steps += 1;
            }
            let at = format!("seed {seed}, step {}", total.steps);
            assert_eq!(interp, total, "{at}: cycles and steps differ");
            assert_eq!(format!("{cpu_i:?}"), format!("{cpu:?}"), "{at}: CPU state differs");
            assert!(bus_i.mem == host.bus.mem, "{at}: RAM differs");
        }
        resumed += host.resumed;
    }
    assert!(resumed > 2000, "{resumed} runs went on");
}

/// Budgets at every point: the same structured programs with step limits from 1 to 200 (every
/// run stops at a different step, so the step budget of each region edge is hit), and with a moving
/// cycle cap (every run stops at a different cycle, so the cycle budget of each edge is hit).
#[test]
fn random_cfg_budgets_match_interpreter_at_every_point() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) | 1);
        let code = random_cfg(&mut rng);
        let regs = random_regs(&mut rng);
        let setup = |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r = regs;
        };
        for steps in 1..=160 {
            compare(&[(CFG_BASE, code.clone())], setup, steps);
        }
        for window in 0..30 {
            compare_with(&[(CFG_BASE, code.clone())], setup, 600, Some(seed * 1000 + window));
        }
    }
}

/// A region spanning two code pages: a block on page 0x10000 branches (BRA) to page 0x11000, which
/// stores a new opcode over the first block. The store hits a unit of the region, so the region
/// is discarded and the new code runs. The compare checks it against the interpreter.
#[test]
fn region_across_two_pages_is_dropped_when_one_page_is_written() {
    // BRA disp12 counts words from the branch's PC + 4.
    let bra = |from: u32, to: u32| 0xA000 | ((to.wrapping_sub(from + 4) as i32 / 2) & 0xFFF) as u16;
    let page_a = vec![
        0x7001, // add #1,r0           0x10F00: overwritten with add #5,r0
        bra(0x0001_0F02, 0x0001_1000), // bra 0x11000
        NOP,
    ];
    let page_b = vec![
        0x7102,                        // add #2,r1          0x11000
        0x2341,                        // mov.w r4,@r3       stores r4 (add #5,r0) over 0x10F00
        bra(0x0001_1004, 0x0001_0F00), // bra 0x10F00
        NOP,
    ];
    let (_, jit) = compare(
        &[(0x0001_0F00, page_a), (0x0001_1000, page_b)],
        |cpu, _| {
            cpu.pc = 0x0001_0F00;
            cpu.r[3] = 0x0001_0F00;
            cpu.r[4] = 0x7005;
        },
        800,
    );
    assert!(jit.stats.invalidated > 0, "the page write invalidated nothing");
    assert!(jit.stats.regions_formed > 0, "no region was formed");
}

#[test]
fn phase5_families_are_planned_inline() {
    // The opcodes phase 5 moved from the helper to inline code, in user and privileged mode, and
    // with the FPU disabled. Every one of them must be planned inline (or, where the FPU is
    // disabled, must stay on the helper, which raises).
    use crate::inline::plan;
    use sh4::decode::{Op, decode};
    let mut helper_ops: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let normal = Key::of(sr::MD, 0x0004_0001);
    let user = Key::of(0, 0x0004_0001);
    let disabled = Key::of(sr::MD | sr::FD, 0x0004_0001);
    for raw in 0..=u16::MAX {
        let op = decode(raw);
        let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
        if plan(step, normal).is_none() {
            helper_ops.insert(format!("{op:?}"));
        }
    }
    let must_inline = [
        Op::MovBLoad, Op::MovWLoad, Op::MovBLoadDisp, Op::MovWLoadDisp, Op::MovBLoadR0, Op::MovWLoadR0,
        Op::MovBLoadGbr, Op::MovWLoadGbr, Op::MovWPc, Op::MovBStore, Op::MovWStore, Op::MovBStoreDisp,
        Op::MovWStoreDisp, Op::MovBStoreR0, Op::MovWStoreR0, Op::MovBStoreGbr, Op::MovWStoreGbr,
        Op::MovBPush, Op::MovWPush, Op::MovBPop, Op::MovWPop, Op::MovLLoadR0, Op::MovLStoreR0,
        Op::MovLLoadGbr, Op::MovLStoreGbr, Op::Mova, Op::Shad, Op::Shld, Op::StsFpscr, Op::LdsFpscr,
        Op::LdsLFpul, Op::StsLFpul, Op::LdsLFpscr, Op::StsLFpscr, Op::LdsLMach, Op::LdsLMacl,
        Op::StsLMach, Op::StsLMacl, Op::LdcLGbr, Op::StcLGbr, Op::StcSr,
    ];
    for op in must_inline {
        let inline_somewhere = (0..=u16::MAX).any(|raw| {
            decode(raw) == op
                && plan(crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 }, normal).is_some()
        });
        assert!(inline_somewhere, "{op:?} is not planned inline in a privileged block");
    }
    // Privileged forms: inline only in privileged mode.
    let priv_ops = [Op::LdcLSsr, Op::StcLSpc, Op::LdcLDbr, Op::StcLSgr, Op::StcSr];
    for op in priv_ops {
        let raw = (0..=u16::MAX).find(|&raw| decode(raw) == op).expect("encoding exists");
        let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
        assert!(plan(step, normal).is_some(), "{op:?} in privileged mode");
        assert!(plan(step, user).is_none(), "{op:?} in user mode must raise on the helper");
    }
    // FPU system forms raise with the FPU disabled, so they stay on the helper there.
    let fpu_sys = (0..=u16::MAX).find(|&raw| decode(raw) == Op::LdsLFpscr).expect("encoding exists");
    let step = crate::discover::StepInfo { pc: 0x1_0000, raw: fpu_sys, delayed: false, slot: 0 };
    assert!(plan(step, disabled).is_none(), "FPSCR forms with the FPU disabled raise on the helper");
    // Still on the helper: RTE and LDC SR.
    for op in [Op::Rte, Op::LdcSr] {
        assert!(helper_ops.contains(&format!("{op:?}")), "{op:?} expected on the helper");
    }
    // FDIV is inline in single precision. The FMOV family is inline with SZ = 0 and SZ = 1 (FR bank
    // 0 or 1), and stays on the helper in double precision and with the FPU disabled.
    let fdiv = crate::discover::StepInfo { pc: 0x1_0000, raw: 0xF123, delayed: false, slot: 0 };
    assert!(plan(fdiv, normal).is_some(), "FDIV in single precision");
    let pr = Key::of(sr::MD, 0x0004_0001 | sh4::cpu::fpscr::PR);
    assert!(plan(fdiv, pr).is_none(), "FDIV in double precision stays on the helper");
    let fmov_ops = [0xF12C, 0xF128, 0xF126, 0xF129, 0xF21A, 0xF217, 0xF21B];
    for fpscr in [0x0004_0001, 0x0014_0001, 0x0034_0001, 0x0024_0001] {
        let key = Key::of(sr::MD, fpscr);
        for raw in fmov_ops {
            let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
            assert!(plan(step, key).is_some(), "{raw:04x} with FPSCR {fpscr:08x} is inline");
            let fd = Key::of(sr::MD | sr::FD, fpscr);
            assert!(plan(step, fd).is_none(), "{raw:04x} with the FPU disabled raises on the helper");
            let pr = Key::of(sr::MD, fpscr | sh4::cpu::fpscr::PR);
            assert!(plan(step, pr).is_none(), "{raw:04x} in double precision stays on the helper");
        }
    }
}

/// A program of `ops` that loops back to its start: the last two words are a BRA to the start and
/// its delay slot, so the block runs as a native loop until the step budget ends the run.
fn looped(ops: &[u16]) -> Vec<u16> {
    const START: u32 = 0x0001_0000;
    let mut code = ops.to_vec();
    let bra_pc = START + 2 * ops.len() as u32;
    let disp = (i64::from(START) - (i64::from(bra_pc) + 4)) / 2;
    code.push(0xA000 | (disp as u16 & 0x0FFF));
    code.push(NOP);
    code
}

/// A single-precision operand of every class the flush and the arithmetic treat differently:
/// signed zeros, denormals (the largest and the smallest), infinities, quiet and signalling NaNs
/// with payloads, the smallest and largest normals, and ordinary values.
#[allow(clippy::cast_precision_loss, reason = "small test values")]
fn special_f32(rng: &mut Rng) -> u32 {
    let sign = (rng.below(2) as u32) << 31;
    let bits = match rng.below(12) {
        0 => 0,
        1 => (rng.next() as u32 & 0x007F_FFFF).max(1),
        2 => 0x007F_FFFF,
        3 => 1,
        4 => 0x7F80_0000,
        5 => 0x7F80_0001 | (rng.next() as u32 & 0x003F_FFFF),
        6 => 0x7FC0_0000 | (rng.next() as u32 & 0x003F_FFFF),
        7 => 0x0080_0000,
        8 => 0x7F7F_FFFF,
        9 => (rng.below(64) as u32) << 23 | (rng.next() as u32 & 0x007F_FFFF),
        10 => random_fr(rng) & 0x7FFF_FFFF,
        _ => (1.0f32 + rng.below(1000) as f32 / 7.0).to_bits(),
    };
    sign | bits
}

/// One single-precision FPU, FMOV or FR-transfer instruction (FDIV included), with register fields
/// chosen so that address registers are R1–R7 (the test sets them to RAM addresses). FSCHG makes
/// the FMOV family switch between 4-byte and 8-byte (pair) transfers inside a program.
fn random_fpu_op(rng: &mut Rng) -> u16 {
    let n = rng.below(16) as u16;
    let m = rng.below(16) as u16;
    let addr = 1 + rng.below(7) as u16;
    match rng.below(24) {
        0 => 0xF000 | n << 8 | m << 4,
        1 => 0xF001 | n << 8 | m << 4,
        2 => 0xF002 | n << 8 | m << 4,
        3 => 0xF00E | n << 8 | m << 4,
        4 | 5 => 0xF00C | n << 8 | m << 4,
        6 => 0xF05D | n << 8,
        7 => 0xF04D | n << 8,
        8 => 0xF08D | n << 8,
        9 => 0xF09D | n << 8,
        10 => 0xF02D | n << 8,
        11 => 0xF00D | n << 8,
        12 => 0xF01D | m << 8,
        13 => 0xF03D | m << 8,
        14 => 0xF004 | n << 8 | m << 4,
        15 => if rng.below(2) == 0 { 0xF005 | n << 8 | m << 4 } else { 0xF003 | n << 8 | m << 4 },
        16 => 0xF008 | n << 8 | addr << 4,
        17 => 0xF00A | addr << 8 | m << 4,
        18 => 0xF009 | n << 8 | addr << 4,
        19 => 0xF00B | addr << 8 | m << 4,
        20 => 0xF006 | n << 8 | m << 4,
        21 => 0xF007 | addr << 8 | m << 4,
        22 => 0xFBFD,
        _ => 0xF3FD,
    }
}

#[test]
fn fpu_dn_families_match_interpreter() {
    // Single-precision arithmetic, compares, conversions and moves, with FPSCR.DN set and clear,
    // on operands of every class in `special_f32`, in a loop that keeps the values flowing.
    for seed in 1..=150u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let len = 8 + rng.below(24) as usize;
        let ops: Vec<u16> = (0..len).map(|_| random_fpu_op(&mut rng)).collect();
        let code = looped(&ops);
        let dn = rng.below(4) != 0;
        let fpscr = ((rng.below(2) as u32) << 21) | ((rng.below(2) as u32) << 20) | (u32::from(dn) << 18);
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = special_f32(&mut rng);
            }
        }
        let fpul = special_f32(&mut rng);
        let mem: Vec<u8> = (0..0x1000).map(|_| rng.next() as u8).collect();
        let regs = random_regs(&mut rng);
        let md = rng.below(3) != 0;
        compare(
            &[(0x0001_0000, code)],
            |cpu, bus| {
                cpu.r = regs;
                for (i, b) in mem.iter().enumerate() {
                    bus.mem[0x0020_0000 + i] = *b;
                }
                for (i, r) in cpu.r.iter_mut().enumerate().take(8).skip(1) {
                    *r = 0x0020_0000 + (i as u32) * 0x100;
                }
                cpu.r[0] = 0x40;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                cpu.set_sr(if md { sr::MD } else { 0 });
            },
            3000,
        );
    }
}

/// FR bits for the pair tests: every word distinct, with NaN payloads, denormals, signed zeros and
/// infinities among them, so that a wrong word, bank or order shows in the final state.
#[allow(clippy::cast_precision_loss, reason = "small test values")]
fn pair_test_fr(cpu: &mut Cpu) {
    const SPECIAL: [u32; 8] =
        [0x7F80_0001, 0xFFC1_2345, 0x0000_0001, 0x807F_FFFF, 0x8000_0000, 0x7F80_0000, 0x0080_0000, 0x7FA0_0F0F];
    for bank in 0..2 {
        for i in 0..16 {
            let k = bank * 16 + i;
            cpu.fr[bank][i] = if k % 3 == 0 {
                SPECIAL[k / 3 % SPECIAL.len()]
            } else {
                (1.0f32 + k as f32 * 0.25).to_bits() ^ (k as u32)
            };
        }
    }
}

/// Where the FMOV pair test points its address registers.
#[derive(Clone, Copy, Debug)]
enum PairAddrs {
    /// 8-byte aligned RAM: inline.
    Aligned8,
    /// 4-byte but not 8-byte aligned RAM (R0 makes the indexed forms 8-aligned): those accesses go
    /// to the helper, which is exact.
    Aligned4,
    /// A chunk that is not RAM in the test bus's map (the bus mirrors it, the JIT does not).
    NonRam,
    /// Stores into the page that holds the program's own code.
    CodePage,
}

#[test]
fn fmov_pair_forms_match_interpreter() {
    // Every FMOV form with SZ = 1: FMOV DRm/XDm,DRn/XDn, the loads @Rm, @(R0,Rm) and @Rm+, and the
    // stores @Rn, @(R0,Rn) and @-Rn, with even (DR) and odd (XD) register numbers, under both FR
    // banks, at 8-aligned and 4-aligned RAM, non-RAM, and the code page. FADD and FDIV between them
    // change the values each pass, so the moved words are read back through the register cache.
    use crate::inline::plan;
    let regs: [(u16, u16); 8] = [(2, 4), (3, 5), (2, 5), (3, 4), (14, 15), (15, 14), (0, 0), (1, 1)];
    let kinds = [PairAddrs::Aligned8, PairAddrs::Aligned4, PairAddrs::NonRam, PairAddrs::CodePage];
    for bank in 0..2u32 {
        let fpscr = 0x0004_0001 | sh4::cpu::fpscr::SZ | (bank * sh4::cpu::fpscr::FR);
        for (n, m) in regs {
            let ops = [
                0xF008 | n << 8 | 4 << 4,  // fmov @r4,dn
                0xF00A | 5 << 8 | m << 4,  // fmov dm,@r5
                0xF006 | m << 8 | 4 << 4,  // fmov @(r0,r4),dm
                0xF007 | 5 << 8 | n << 4,  // fmov dn,@(r0,r5)
                nm(FADD, 9, 8),            // fadd fr8,fr9
                0xF003 | 8 << 8 | 13 << 4, // fdiv fr13,fr8
                0xF00C | n << 8 | m << 4,  // fmov dm,dn
                0xF009 | m << 8 | 6 << 4,  // fmov @r6+,dm
                0xF00B | 6 << 8 | n << 4,  // fmov dn,@-r6
                0xF00C | 9 << 8 | n << 4,  // fmov dn,xd8 (or dr8)
                0xF00B | 7 << 8 | 9 << 4,  // fmov xd8,@-r7
                0xF009 | 11 << 8 | 7 << 4, // fmov @r7+,xd10
            ];
            let key = Key::of(sr::MD, fpscr);
            for raw in ops {
                let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
                assert!(plan(step, key).is_some(), "{raw:04x} is planned inline with SZ = 1");
            }
            let code = looped(&ops);
            for kind in kinds {
                let (r0, bases) = match kind {
                    PairAddrs::Aligned8 => (0x40, [0x0020_0000, 0x0020_0100, 0x0020_0208, 0x0020_0310]),
                    PairAddrs::Aligned4 => (0x44, [0x0020_0004, 0x0020_0104, 0x0020_020C, 0x0020_0314]),
                    PairAddrs::NonRam => (0x40, [0x0100_0000, 0x0100_0100, 0x0100_0208, 0x0100_0310]),
                    PairAddrs::CodePage => (0x40, [0x0020_0000, 0x0001_0800, 0x0001_0908, 0x0001_0A10]),
                };
                let setup = |cpu: &mut Cpu, bus: &mut TestBus| {
                    cpu.fpscr = fpscr;
                    pair_test_fr(cpu);
                    cpu.r[0] = r0;
                    cpu.r[4..8].copy_from_slice(&bases);
                    for (i, b) in bus.mem[0x0020_0000..0x0020_0400].iter_mut().enumerate() {
                        *b = (i as u8).wrapping_mul(37) ^ 0x5A;
                    }
                    for (i, b) in bus.mem[0x0001_0800..0x0001_0C00].iter_mut().enumerate() {
                        *b = (i as u8).wrapping_mul(11) ^ 0xC3;
                    }
                };
                // One pass (the block's own steps and the branch), then many passes.
                for steps in [ops.len() as u64 + 1, 500] {
                    compare(&[(0x0001_0000, code.clone())], setup, steps);
                }
            }
        }
    }
}

/// Words FMOV must move unchanged: signalling and quiet NaNs with payloads of both signs, signed
/// zeros, denormals and infinities.
const FMOV_BITS: [u32; 12] = [
    0x7F80_0001,
    0xFF80_0001,
    0x7FBF_FFFF,
    0x7FC1_2345,
    0xFFC0_0001,
    0xFFFF_FFFF,
    0x8000_0000,
    0x0000_0000,
    0x0000_0001,
    0x807F_FFFF,
    0x7F80_0000,
    0xFF80_0000,
];

/// Every FMOV form (FMOV FRm,FRn; the loads @Rm, @Rm+ and @(R0,Rm); the stores @Rn, @-Rn and
/// @(R0,Rn)), single (SZ = 0) and paired (SZ = 1, DR and XD), in both FR banks, with FPSCR.DN set
/// and clear, on registers of every home (FR12 to FR15 live in `Cpu` on x86-64): a loop of moves
/// alone, whose registers and memory start out holding [`FMOV_BITS`], matches the interpreter bit
/// for bit. No FP operation may touch the words: a quieted NaN, a flushed denormal or a cleared
/// sign shows in the CPU state or in RAM.
#[test]
fn fmov_forms_move_nan_payloads_zeros_and_denormals_bit_for_bit() {
    use sh4::cpu::fpscr;
    let regs: [(u16, u16); 9] = [(2, 4), (3, 5), (12, 1), (1, 13), (14, 15), (15, 14), (0, 0), (6, 9), (13, 12)];
    let mut ops = Vec::new();
    for (n, m) in regs {
        ops.extend([
            0xF008 | n << 8 | 4 << 4, // fmov @r4,frn
            0xF00A | 5 << 8 | m << 4, // fmov frm,@r5
            0xF006 | m << 8 | 4 << 4, // fmov @(r0,r4),frm
            0xF007 | 5 << 8 | n << 4, // fmov frn,@(r0,r5)
            0xF00C | n << 8 | m << 4, // fmov frm,frn
            0xF009 | m << 8 | 6 << 4, // fmov @r6+,frm
            0xF00B | 6 << 8 | n << 4, // fmov frn,@-r6
            0xF00C | m << 8 | n << 4, // fmov frn,frm
        ]);
    }
    let code = looped(&ops);
    for sz in [0, fpscr::SZ] {
        for dn in [0, fpscr::DN] {
            for bank in [0, fpscr::FR] {
                let fpscr = 1 | sz | dn | bank;
                let key = Key::of(sr::MD, fpscr);
                for &raw in &ops {
                    let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
                    let plan = crate::hand::lower::hand_plan(step, key);
                    assert!(
                        matches!(plan, Some(crate::inline::Plan::Simple(_))),
                        "{raw:04x} is not inline on the hand backend with FPSCR {fpscr:#x}"
                    );
                }
                let setup = |cpu: &mut Cpu, bus: &mut TestBus| {
                    cpu.fpscr = fpscr;
                    for b in 0..2 {
                        for i in 0..16 {
                            cpu.fr[b][i] = FMOV_BITS[(b * 16 + i * 5) % FMOV_BITS.len()];
                        }
                    }
                    cpu.r[0] = 0x10;
                    cpu.r[4] = 0x0020_0000;
                    cpu.r[5] = 0x0020_0008;
                    cpu.r[6] = 0x0020_0100;
                    for (i, w) in bus.mem[0x0020_0000..0x0020_0200].as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        *w = FMOV_BITS[(i * 7) % FMOV_BITS.len()].to_le_bytes();
                    }
                };
                for steps in [ops.len() as u64 + 1, 1000] {
                    compare(&[(0x0001_0000, code.clone())], setup, steps);
                }
            }
        }
    }
}

/// FABS and FNEG on every FR register of both banks, with FPSCR.DN set and clear, clear or flip
/// bit 31 and keep every other bit of [`FMOV_BITS`] (NaN payloads, denormals, zeros) as the
/// interpreter does.
#[test]
fn fabs_and_fneg_change_only_the_sign_bit() {
    use sh4::cpu::fpscr;
    let mut ops = Vec::new();
    for n in 0..16u16 {
        ops.extend([0xF04D | n << 8, 0xF05D | ((n + 5) % 16) << 8, 0xF04D | ((n + 3) % 16) << 8]);
    }
    let code = looped(&ops);
    for dn in [0, fpscr::DN] {
        for bank in [0, fpscr::FR] {
            let fpscr = 1 | dn | bank;
            let key = Key::of(sr::MD, fpscr);
            for &raw in &ops {
                let step = crate::discover::StepInfo { pc: 0x1_0000, raw, delayed: false, slot: 0 };
                let plan = crate::hand::lower::hand_plan(step, key);
                assert!(
                    matches!(plan, Some(crate::inline::Plan::Simple(_))),
                    "{raw:04x} is not inline on the hand backend with FPSCR {fpscr:#x}"
                );
            }
            let setup = |cpu: &mut Cpu, _: &mut TestBus| {
                cpu.fpscr = fpscr;
                for b in 0..2 {
                    for i in 0..16 {
                        cpu.fr[b][i] = FMOV_BITS[(b * 16 + i * 5) % FMOV_BITS.len()];
                    }
                }
            };
            for steps in [ops.len() as u64 + 1, 200] {
                compare(&[(0x0001_0000, code.clone())], setup, steps);
            }
        }
    }
}

#[test]
fn fmov_pair_moves_inside_delay_slots_match_interpreter() {
    // The SZ = 1 FMOV forms as the delay slot of BRA and of a taken and a not-taken BT/S.
    let fpscr = 0x0004_0001 | sh4::cpu::fpscr::SZ;
    for (slot, bank) in [(0xF35Cu16, 0u32), (0xF358, 1), (0xF53B, 0), (0xF369, 1), (0xF35A, 0)] {
        let code = vec![
            0x4015,                    // cmp/pl r0 (T = 1 while r0 > 0)
            0x8D01,                    // bt/s +2 (slot below)
            slot,                      // the FMOV under test
            0x7001,                    // add #1,r0 (fall-through only)
            nm(FADD, 2, 3),            // fadd fr3,fr2
            0x70FF,                    // add #-1,r0
            0xAFF8,                    // bra 0x10000
            slot,                      // the FMOV again, as the BRA slot
        ];
        compare(
            &[(0x0001_0000, code)],
            |cpu, bus| {
                cpu.fpscr = fpscr | (bank * sh4::cpu::fpscr::FR);
                pair_test_fr(cpu);
                cpu.r[0] = 3;
                cpu.r[3] = 0x0020_0000;
                cpu.r[5] = 0x0020_0100;
                cpu.r[6] = 0x0020_0208;
                for (i, b) in bus.mem[0x0020_0000..0x0020_0400].iter_mut().enumerate() {
                    *b = (i as u8).wrapping_mul(29) ^ 0x3C;
                }
            },
            400,
        );
    }
}

#[test]
fn fdiv_matches_interpreter() {
    // FDIV on ordinary values, division by (signed) zero, 0/0, infinities, NaN payloads, and
    // denormal operands and results, with FPSCR.DN set and clear, in both FR banks.
    const VALUES: [u32; 16] = [
        0x3FC0_0000, // 1.5
        0x0000_0000, // +0
        0x8000_0000, // -0
        0x0000_0000, // +0 (0/0)
        0x0000_0001, // smallest denormal
        0x4040_0000, // 3.0
        0x3F80_0000, // 1.0
        0x807F_FFFF, // largest negative denormal
        0x7F80_0000, // +inf
        0xFF80_0000, // -inf
        0x7F80_0001, // signalling NaN
        0xFFC1_2345, // quiet NaN with payload
        0x7F7F_FFFF, // largest normal
        0x0080_0000, // smallest normal
        0x4000_0000, // 2.0
        0x3F00_0000, // 0.5
    ];
    let ops = [
        0xF013u16, // fdiv fr1,fr0    1.5 / +0
        0xF023,    // fdiv fr2,fr0    / -0
        0xF333,    // fdiv fr3,fr3    0 / 0
        0xF453,    // fdiv fr5,fr4    denormal / 3
        0xF643,    // fdiv fr4,fr6    1 / denormal
        0xF7D3,    // fdiv fr13,fr7   denormal / smallest normal
        0xFDE3,    // fdiv fr14,fr13  smallest normal / 2 (denormal result)
        0xF893,    // fdiv fr9,fr8    inf / -inf
        0xFCA3,    // fdiv fr10,fr12  max / sNaN
        0xFBF3,    // fdiv fr15,fr11  qNaN / 0.5
        0xFEF3,    // fdiv fr15,fr14  2 / 0.5
        0xF263,    // fdiv fr6,fr2    -0 / 1
        0xF9E3,    // fdiv fr14,fr9
        0xF5C3,    // fdiv fr12,fr5   3 / max (denormal-ish small)
    ];
    let code = looped(&ops);
    for dn in [false, true] {
        for bank in 0..2u32 {
            let fpscr = 1 | (u32::from(dn) * sh4::cpu::fpscr::DN) | (bank * sh4::cpu::fpscr::FR);
            let setup = |cpu: &mut Cpu, _: &mut TestBus| {
                cpu.fpscr = fpscr;
                cpu.fr[bank as usize] = VALUES;
                cpu.fr[1 - bank as usize] = VALUES.map(|v| v ^ 0x8000_0000);
            };
            for steps in [ops.len() as u64 + 1, 300] {
                compare(&[(0x0001_0000, code.clone())], setup, steps);
            }
        }
    }
}

/// Addresses at the edges of the RAM chunks, of the P0–P3 mirrors and of P4, with the misaligned
/// neighbours of each.
const EDGE_ADDRS: [u32; 26] = [
    0x00FF_FFF8,
    0x00FF_FFFC,
    0x00FF_FFFF,
    0x0100_0000,
    0x0100_0002,
    0x0000_0000,
    0x0000_0003,
    0x0000_0001,
    0x20FF_FFFC,
    0x2100_0000,
    0x40FF_FFFE,
    0x6000_0000,
    0x80FF_FFFC,
    0x8100_0001,
    0xA0FF_FFFC,
    0xA100_0000,
    0xC0FF_FFFC,
    0xC100_0003,
    0xDFFF_FFFC,
    0xDFFF_FFFF,
    0xE000_0000,
    0xE000_0004,
    0xFFFF_FFFC,
    0x0800_0000,
    0x0C00_0000,
    0x0FFF_FFFC,
];

#[test]
fn memory_bank_edges_match_interpreter() {
    // Byte, word and longword loads and stores, plain and R0-indexed, and FMOV (single, and pairs
    // with SZ = 1 for even seeds), at the addresses of `EDGE_ADDRS` and the offsets around them (the address check of inline code, its mirrors,
    // P4 and misaligned accesses). Memory around the edges holds random bytes.
    for seed in 1..=600u64 {
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let len = 8 + rng.below(16) as usize;
        let ops: Vec<u16> = (0..len)
            .map(|_| {
                let base = 1 + rng.below(7) as u16;
                let data = 8 + rng.below(8) as u16;
                match rng.below(14) {
                    0 => 0x6002 | data << 8 | base << 4,
                    1 => 0x6001 | data << 8 | base << 4,
                    2 => 0x6000 | data << 8 | base << 4,
                    3 => 0x2002 | base << 8 | data << 4,
                    4 => 0x2001 | base << 8 | data << 4,
                    5 => 0x2000 | base << 8 | data << 4,
                    6 => 0x0006 | base << 8 | data << 4,
                    7 => 0x0005 | base << 8 | data << 4,
                    8 => 0x0004 | base << 8 | data << 4,
                    9 => 0x000E | data << 8 | base << 4,
                    10 => 0x000D | data << 8 | base << 4,
                    11 => 0x000C | data << 8 | base << 4,
                    12 => 0xF008 | (rng.below(16) as u16) << 8 | base << 4,
                    _ => 0xF00A | base << 8 | (rng.below(16) as u16) << 4,
                }
            })
            .collect();
        let code = looped(&ops);
        let bytes: Vec<u8> = (0..0x2000).map(|_| rng.next() as u8).collect();
        let edges: [u32; 7] = std::array::from_fn(|_| {
            let edge = EDGE_ADDRS[rng.below(EDGE_ADDRS.len() as u64) as usize];
            edge.wrapping_add(4 * rng.below(3) as u32).wrapping_sub(4 * rng.below(2) as u32)
        });
        let r0 = [0u32, 1, 2, 3, 4, 0xFFFF_FFFC, 0x0000_0100][rng.below(7) as usize];
        let regs = random_regs(&mut rng);
        compare(
            &[(0x0001_0000, code)],
            |cpu, bus| {
                cpu.r = regs;
                cpu.r[0] = r0;
                for (i, e) in edges.iter().enumerate() {
                    cpu.r[i + 1] = *e;
                }
                // Random bytes at the end of the first chunk (where the edge addresses are) and at
                // the start of RAM.
                for (i, b) in bytes.iter().enumerate() {
                    let at = if i < 0x1000 { 0x00FF_F000 + i as u32 } else { i as u32 - 0x1000 };
                    bus.mem[at as usize] = *b;
                }
                cpu.set_sr(sr::MD);
                // Even seeds run the FMOV forms as 8-byte pair transfers (SZ = 1), at the same edges:
                // 0x00FF_FFF8 fits the chunk, 0x00FF_FFFC crosses into the next one.
                if seed % 2 == 0 {
                    cpu.fpscr |= sh4::cpu::fpscr::SZ;
                }
            },
            2000,
        );
    }
}

#[test]
fn ram_map_covers_whole_chunks_only() {
    use crate::runtime::{RAM_MAP_INVALID, RAM_MAP_LEN, ram_map};
    use sh4::RamRegion;
    // A 64 MiB bank at 0x0C000000 covers four whole chunks: the P0–P3 mirrors of chunks 12..=15.
    let mut block = vec![0u8; 1 << 20];
    let big = RamRegion { phys_base: 0x0C00_0000, len: 64 << 20, ptr: block.as_mut_ptr() };
    let map = ram_map(&[big, RamRegion::EMPTY]);
    assert_eq!(map.len(), RAM_MAP_LEN);
    for (t, &entry) in map.iter().enumerate().take(0xE0) {
        let chunk = t & 0x1F;
        let mapped = (12..16).contains(&chunk);
        assert_eq!(entry != RAM_MAP_INVALID, mapped, "entry {t:#x}");
    }
    assert!(map[0xE0..].iter().all(|&p| p == RAM_MAP_INVALID), "P4 is never RAM here");
    // An 8 MiB bank at 0x08000000 covers no whole chunk: every entry is invalid.
    let small = RamRegion { phys_base: 0x0800_0000, len: 8 << 20, ptr: block.as_mut_ptr() };
    assert!(ram_map(&[small, RamRegion::EMPTY]).iter().all(|&p| p == RAM_MAP_INVALID));
    // Adding `at` to the delta yields the bank's pointer at that chunk's offset.
    let at = 0x0E00_0000u32;
    let delta = ram_map(&[big, RamRegion::EMPTY])[(at >> 24) as usize];
    assert_eq!(delta.wrapping_add(u64::from(at)) as *mut u8, block.as_mut_ptr().wrapping_add(2 << 24));
}

/// Run `program` for `steps` steps from its start, once on the interpreter and once through the
/// test dispatcher under a fixed event cap `cap` (cycles from the start), and compare everything.
/// The dispatcher enters compiled code only while a step of `MAX_STEP_CYCLES` would end before the
/// cap (the machine's rule), so after the cap every step is interpreted. Every compiled run must
/// end strictly before the cap. `region_hot` is the region threshold (0: blocks only).
///
/// With `entries`, the first run must also stop exactly: it runs every step that ends strictly
/// before the cap, except that a run may stop one step early when that step takes one cycle,
/// ends at `cap - 1` and starts at one of `entries` (a unit start, a native loop's head or a chain
/// target): there the run is entered again, and an entry requires `MAX_STEP_CYCLES` to fit. Inside
/// a unit every step checks its own cycles, so nothing else stops early. Returns the outcome of
/// the first dispatch when it ran compiled code.
fn compare_capped(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    cap: u64,
    steps: u64,
    region_hot: u64,
    entries: Option<&[u32]>,
) -> Option<crate::RunOutcome> {
    let (mut cpu_i, mut bus_i) = start_state(program, &setup);
    // The PC of each step and the cycle at its end.
    let mut pcs = Vec::new();
    let mut ends = Vec::new();
    let mut cycles = 0;
    for _ in 0..steps {
        pcs.push(cpu_i.pc);
        cycles += u64::from(cpu_i.step(&mut bus_i));
        ends.push(cycles);
    }
    let totals_i = Totals { cycles, steps };

    let (mut cpu_j, bus_j) = start_state(program, &setup);
    let mut host = TestHost { bus: bus_j, advances: Vec::new() };
    let mut jit = Jit::with_backend(backend).expect("JIT");
    jit.set_region_hot(region_hot);
    let mut total = Totals { cycles: 0, steps: 0 };
    let mut first = None;
    while total.steps < steps {
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let block = jit.lookup(&mut host.bus, cpu_j.pc, Key::of_cpu(&cpu_j));
        match block {
            Some(id) if u64::from(jit.info(id).steps) <= remaining && total.cycles + MAX_STEP_CYCLES < cap => {
                let chain = Chain { cycle_limit: cap - total.cycles, step_limit: remaining };
                let out = jit.run(id, &mut cpu_j, &mut host, Start { cycles: total.cycles, steps: total.steps }, chain);
                if total.steps == 0 {
                    first = Some(out);
                }
                total.steps += out.steps;
                total.cycles += out.cycles;
                assert!(total.cycles < cap, "cap {cap}: a compiled run ended at cycle {}", total.cycles);
                assert_eq!(total.cycles, ends[total.steps as usize - 1], "cap {cap}: cycles of the compiled steps");
            }
            _ => {
                total.cycles += u64::from(cpu_j.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    assert_eq!(totals_i, total, "cap {cap}: cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "cap {cap}: CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "cap {cap}: RAM differs");
    if let (Some(out), Some(entries)) = (first, entries) {
        let fit = ends.iter().take_while(|&&end| end < cap).count();
        let ran = out.steps as usize;
        let entry_short = ran + 1 == fit
            && ends[ran] == cap - 1
            && (ran == 0 || ends[ran - 1] == cap - 2)
            && entries.contains(&pcs[ran]);
        assert!(
            ran == fit || entry_short,
            "cap {cap}: the first run ran {ran} steps; {fit} end before the cap (next PC {:#x})",
            pcs[ran]
        );
    }
    first
}

/// RTS.
const RTS: u16 = 0x000B;

/// A straight block of 20 ALU steps and an RTS (to its own start), run under every cycle cap from
/// 1 to its worst case + 2: the first run stops exactly at the last step that ends before the cap
/// (inside the block, neither none nor all of its steps), and the CPU matches the interpreter.
#[test]
fn block_stops_exactly_at_the_cycle_limit() {
    let mut code = Vec::new();
    for i in 0..20u16 {
        code.push(match i % 4 {
            0 => 0x7001 | (i % 8) << 8,          // add #1,rn
            1 => nm(ADD_RM, i % 8, (i + 3) % 8), // add rm,rn
            2 => nm(0x200A, (i + 1) % 8, i % 8), // xor rm,rn
            _ => 0x4000 | (i % 8) << 8,          // shll rn
        });
    }
    code.extend([RTS, NOP]);
    let block_steps = 21u64;
    let worst = 22u64;
    let setup = |cpu: &mut Cpu, _: &mut TestBus| {
        cpu.pr = 0x0001_0000;
        cpu.r = [3, 5, 7, 11, 13, 17, 19, 23, 0, 0, 0, 0, 0, 0, 0, 0];
    };
    for region_hot in [0, TEST_REGION_HOT] {
        for cap in 1..=worst + 2 {
            let first =
                compare_capped(Backend::from_env(), &[(0x1_0000, code.clone())], setup, cap, 400, region_hot, Some(&[0x1_0000]));
            if cap <= MAX_STEP_CYCLES {
                assert!(first.is_none(), "cap {cap}: the first step does not fit, so it is interpreted");
                continue;
            }
            let out = first.expect("the first step fits: compiled");
            if cap <= worst {
                // The 20 ALU steps take one cycle each, the RTS two (it ends at 22).
                assert_eq!(out.steps, (cap - 1).min(20), "cap {cap} inside the block");
                assert!(out.steps > 0 && out.steps < block_steps);
            } else {
                assert_eq!(out.steps, block_steps, "cap {cap}: the whole block fits");
            }
        }
    }
}

/// Native loops under every cycle cap up to three passes: a BRA back to a step after the start
/// (the back-edge reaches the per-step check of that step), and a BRA back to the start (the loop
/// test itself checks the first step). The first run stops at the last step that ends before the
/// cap (see `compare_capped` for the loop head), on both backends.
#[test]
fn native_loop_stops_exactly_at_the_cycle_limit() {
    let to_step = vec![
        0xE000,           // mov #0,r0         0x10000
        0xE100,           // mov #0,r1         0x10002
        0x7001,           // add #1,r0         0x10004 loop
        nm(ADD_RM, 1, 0), // add r0,r1
        nm(0x200A, 1, 0), // xor r0,r1
        0x7103,           // add #3,r1
        0xAFFA,           // bra 0x10004       0x1000C
        NOP,
    ];
    let to_start = looped(&[0x7001, nm(ADD_RM, 1, 0), 0x4100, nm(0x200A, 2, 1)]);
    for (code, head, first_cycles, pass_cycles) in [(to_step, 0x1_0004, 2u64, 6u64), (to_start, 0x1_0000, 0, 6)] {
        for (backend, region_hot) in backends_and_region_hot() {
            for cap in 1..=first_cycles + 3 * pass_cycles + 2 {
                let entries = [0x1_0000, head];
                let first =
                    compare_capped(backend, &[(0x1_0000, code.clone())], |_, _| {}, cap, 200, region_hot, Some(&entries));
                if cap <= MAX_STEP_CYCLES {
                    assert!(first.is_none(), "cap {cap}: interpreted");
                    continue;
                }
                assert!(first.expect("compiled").steps > 0);
            }
        }
    }
}

/// A mid-block BT side exit (with a helper step before it), taken on some passes and not on
/// others, under every cycle cap up to about two rounds of the program. With regions the side
/// exit is a region edge and the first run stops at the last step that ends before the cap (see
/// `compare_capped` for the unit starts); without, a side exit may leave for an uncompiled target,
/// and the runs only must match and stay before the cap. Both backends.
#[test]
fn side_exit_stops_exactly_at_the_cycle_limit() {
    let mut code = vec![
        0x7001,             // add #1,r0         0x10000
        nm(MOVB_ST, 4, 0),  // mov.b r0,@r4      helper step
        0x8803,             // cmp/eq #3,r0
        0x890B,             // bt 0x10020        0x10006 (mid-block side exit)
        nm(ADD_RM, 1, 0),   // add r0,r1
        nm(0x200A, 1, 0),   // xor r0,r1
        0x7102,             // add #2,r1
        0xAFF7,             // bra 0x10000       0x1000E
        NOP,
    ];
    code.resize(16, NOP);
    code.extend([
        0x7205, // add #5,r2           0x10020
        0xE000, // mov #0,r0
        0xAFEC, // bra 0x10000         0x10024
        NOP,
    ]);
    let entries = [0x1_0000, 0x1_0020];
    for r0 in [0, 2] {
        let setup = move |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r[0] = r0;
            cpu.r[4] = 0x0020_0000;
        };
        for (backend, region_hot) in backends_and_region_hot() {
            let exact = (region_hot > 0).then_some(&entries[..]);
            for cap in 1..=60 {
                let first = compare_capped(backend, &[(0x1_0000, code.clone())], setup, cap, 200, region_hot, exact);
                if cap <= MAX_STEP_CYCLES {
                    assert!(first.is_none(), "r0 {r0}, cap {cap}: interpreted");
                    continue;
                }
                assert!(first.expect("compiled").steps > 0);
            }
        }
    }
}

#[test]
fn compiled_code_uses_the_expected_call_conv() {
    // Windows x86_64 compiles blocks and the step helper as System V (the Rust side declares
    // `extern "sysv64"` there); every other target keeps the ISA default.
    use cranelift_module::Module;
    let (module, _) = crate::codegen::new_module().expect("module");
    let conv = crate::codegen::jit_call_conv(&module);
    if cfg!(all(windows, target_arch = "x86_64")) {
        assert_eq!(conv, cranelift_codegen::isa::CallConv::SystemV);
    } else {
        assert_eq!(conv, module.isa().default_call_conv());
    }
}

/// The dispatcher's entry rule for a compiled run at `cycles` under the event cap `cap` (cycles
/// from the start). Exact timing (the machine's default) enters only while the run's first step
/// ends before the cap; block timing enters while the clock is before the cap, and the run's last
/// unit may end past it.
fn enters(block_timing: bool, cycles: u64, cap: u64) -> bool {
    if block_timing { cycles < cap } else { cycles + MAX_STEP_CYCLES < cap }
}

/// What a block-timing comparison saw.
struct BlockTimed {
    /// Windows run (stops compared with the interpreter).
    windows: u64,
    /// Windows whose last compiled unit ran steps that started at or after the cap.
    past: u64,
    /// The first dispatch's outcome, when it ran compiled code.
    first: Option<crate::RunOutcome>,
    /// The cache, for its counters.
    jit: Jit,
}

/// Run `program` for `steps` steps through the test dispatcher with block timing, under a cap that
/// moves on after every stop: each window dispatches (compiled runs entered by the block-timing
/// rule, see [`enters`], interpreter steps otherwise) until the clock reaches its cap, and notes
/// the steps it ran. The interpreter then runs exactly as many steps from the same start, and the
/// cycles, the CPU state and RAM must be identical: compiled code computes exactly, only the stop
/// moves. No window may run past its cap by more than one unit: the steps that start at or after
/// the cap are the rest of one unit (fewer than `MAX_BLOCK_STEPS`), so the run ends less than
/// `2 * MAX_BLOCK_STEPS` cycles after the cap. The first window's cap is `first_cap` when given;
/// the others are 1 to 300 cycles ahead of the clock, drawn from `seed`. `region_hot` is the
/// region threshold (0: blocks only).
fn compare_block_timed(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
    region_hot: u64,
    first_cap: Option<u64>,
    seed: u64,
) -> BlockTimed {
    let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let (mut cpu_i, mut bus_i) = start_state(program, &setup);
    let mut interp = Totals { cycles: 0, steps: 0 };
    let (mut cpu_j, bus_j) = start_state(program, &setup);
    let mut host = TestHost { bus: bus_j, advances: Vec::new() };
    let mut jit = Jit::with_backend(backend).expect("JIT");
    jit.set_block_timing(true);
    jit.set_region_hot(region_hot);
    let mut total = Totals { cycles: 0, steps: 0 };
    let (mut windows, mut past) = (0u64, 0u64);
    let mut first = None;
    while total.steps < steps {
        let cap = match first_cap {
            Some(cap) if windows == 0 => cap,
            _ => total.cycles + 1 + rng.below(300),
        };
        windows += 1;
        while total.cycles < cap && total.steps < steps {
            let dirty = host.bus.take_dirty_code_pages();
            if !dirty.is_empty() {
                jit.invalidate_pages(&dirty);
            }
            let remaining = steps - total.steps;
            let block = jit.lookup(&mut host.bus, cpu_j.pc, Key::of_cpu(&cpu_j));
            match block {
                Some(id) if u64::from(jit.info(id).steps) <= remaining && enters(true, total.cycles, cap) => {
                    let chain = Chain { cycle_limit: cap - total.cycles, step_limit: remaining };
                    let out = jit.run(id, &mut cpu_j, &mut host, Start { cycles: total.cycles, steps: total.steps }, chain);
                    if total.steps == 0 {
                        first = Some(out);
                    }
                    total.steps += out.steps;
                    total.cycles += out.cycles;
                }
                _ => {
                    total.cycles += u64::from(cpu_j.step(&mut host.bus));
                    total.steps += 1;
                }
            }
        }
        // The interpreter runs exactly the steps the window ran, and counts those that started at
        // or after the cap (only the last compiled unit of the window can run such steps).
        let mut late = 0u64;
        while interp.steps < total.steps {
            if interp.cycles >= cap {
                late += 1;
            }
            interp.cycles += u64::from(cpu_i.step(&mut bus_i));
            interp.steps += 1;
        }
        let at = format!("seed {seed}, window {windows}, cap {cap}");
        assert_eq!(interp, total, "{at}: cycles and steps differ");
        assert!(late < MAX_BLOCK_STEPS as u64, "{at}: {late} steps started at or after the cap");
        assert!(total.cycles < cap + 2 * MAX_BLOCK_STEPS as u64, "{at}: the run ended at cycle {}", total.cycles);
        assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "{at}: CPU state differs");
        assert!(bus_i.mem == host.bus.mem, "{at}: RAM differs");
        if late > 0 {
            past += 1;
        }
    }
    BlockTimed { windows, past, first, jit }
}

/// The random loop programs of `random_programs_match_interpreter`, with block timing: at every
/// stop the CPU and RAM equal the interpreter's after the same number of steps (device exits,
/// exceptions and code-page writes included). Half of them form regions on the first chain
/// attempt, half run blocks only.
#[test]
fn block_timing_random_programs_match_interpreter_at_every_stop() {
    let (mut windows, mut past) = (0, 0);
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut code = Vec::new();
        while code.len() < 96 {
            if rng.below(8) == 0 {
                code.extend(random_branch(&mut rng));
            } else {
                code.push(random_plain(&mut rng));
            }
        }
        let branch_pc = 0x0001_0000 + 2 * code.len() as i32;
        let disp = (0x0001_0000 - branch_pc - 4) / 2;
        code.push(0xA000 | (disp as u16 & 0xFFF));
        code.push(0x0009);
        let regs = random_regs(&mut rng);
        let mut fpscr = 0x0004_0001u32;
        fpscr |= (rng.below(2) as u32) << 21 | (rng.below(2) as u32) << 20 | (rng.below(2) as u32) << 18;
        let fd = rng.below(8) == 0;
        let mut fr = [[0u32; 16]; 2];
        for bank in &mut fr {
            for r in bank.iter_mut() {
                *r = random_fr(&mut rng);
            }
        }
        let fpul = random_fr(&mut rng);
        let region_hot = if seed % 2 == 0 { TEST_REGION_HOT } else { 0 };
        let run = compare_block_timed(
            Backend::from_env(),
            &[(0x0001_0000, code)],
            |cpu, _| {
                cpu.r = regs;
                cpu.fpscr = fpscr;
                cpu.fr = fr;
                cpu.fpul = fpul;
                if fd {
                    cpu.set_sr(sr::MD | sr::FD);
                }
            },
            4000,
            region_hot,
            None,
            seed,
        );
        assert!(run.jit.stats.compiled > 0, "seed {seed}: no block was compiled");
        windows += run.windows;
        past += run.past;
    }
    // These programs leave their code soon (random branch targets, exceptions, accesses outside
    // RAM), so most runs end early; the structured programs below run past the cap far more.
    assert!(windows > 1000 && past > 0, "{past} of {windows} windows ran past their cap");
}

/// The structured random programs (chains, side exits, calls and returns) with regions forced on,
/// so region edges are taken under the block-timing rule; compared at every stop.
#[test]
fn block_timing_random_cfg_programs_with_regions_match_interpreter_at_every_stop() {
    let (mut regions, mut past) = (0, 0);
    for seed in 1..=150u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let code = random_cfg(&mut rng);
        let regs = random_regs(&mut rng);
        let setup = |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r = regs;
        };
        let run = compare_block_timed(Backend::from_env(), &[(CFG_BASE, code)], setup, 3000, TEST_REGION_HOT, None, seed);
        regions += run.jit.stats.regions_formed;
        past += run.past;
    }
    assert!(regions > 150, "regions formed: {regions}");
    assert!(past > 150, "windows that ran past their cap: {past}");
}

/// A straight unit of 20 ALU steps and an RTS to its own start, with block timing under every
/// first cap up to its worst case + 2: the first run is entered at cycle 0 whatever the cap, and
/// runs whole units (it ends at a unit end, at or after the cap), where exact timing stops at the
/// last step before the cap (see `block_stops_exactly_at_the_cycle_limit`). Both backends.
#[test]
fn block_timing_runs_whole_units_past_the_cap() {
    let mut code = Vec::new();
    for i in 0..20u16 {
        code.push(match i % 4 {
            0 => 0x7001 | (i % 8) << 8,
            1 => nm(ADD_RM, i % 8, (i + 3) % 8),
            2 => nm(0x200A, (i + 1) % 8, i % 8),
            _ => 0x4000 | (i % 8) << 8,
        });
    }
    code.extend([RTS, NOP]);
    let setup = |cpu: &mut Cpu, _: &mut TestBus| {
        cpu.pr = 0x0001_0000;
        cpu.r = [3, 5, 7, 11, 13, 17, 19, 23, 0, 0, 0, 0, 0, 0, 0, 0];
    };
    for (backend, region_hot) in backends_and_region_hot() {
        for cap in 1..=24 {
            let run = compare_block_timed(backend, &[(0x1_0000, code.clone())], setup, 400, region_hot, Some(cap), cap);
            let out = run.first.expect("entered at cycle 0: compiled");
            assert_eq!(out.steps % 21, 0, "cap {cap}: the run ends at a unit end ({} steps)", out.steps);
            assert!(out.cycles >= cap, "cap {cap}: the run stopped at {} before the cap", out.cycles);
            assert!(out.cycles < cap + 22, "cap {cap}: the run went on for {} cycles", out.cycles);
        }
    }
}

/// Native loops with block timing: a BRA back to a step after the start and a BRA back to the
/// start. The back-edge is taken while the clock is before the cap, so the first run ends at the
/// end of a pass, at or after the cap, inside one function entry when there are no regions. Both
/// backends.
#[test]
fn block_timing_native_loops_end_at_a_pass_end() {
    let to_step = vec![
        0xE000,           // mov #0,r0         0x10000
        0xE100,           // mov #0,r1         0x10002
        0x7001,           // add #1,r0         0x10004 loop
        nm(ADD_RM, 1, 0), // add r0,r1
        nm(0x200A, 1, 0), // xor r0,r1
        0x7103,           // add #3,r1
        0xAFFA,           // bra 0x10004       0x1000C
        NOP,
    ];
    let to_start = looped(&[0x7001, nm(ADD_RM, 1, 0), 0x4100, nm(0x200A, 2, 1)]);
    // (code, steps before the loop, steps per pass)
    for (code, before, pass) in [(to_step, 2u64, 5u64), (to_start, 0, 5)] {
        for (backend, region_hot) in backends_and_region_hot() {
            for cap in 1..=30 {
                let run =
                    compare_block_timed(backend, &[(0x1_0000, code.clone())], |_, _| {}, 200, region_hot, Some(cap), cap);
                let out = run.first.expect("entered at cycle 0: compiled");
                assert!(out.steps > before && (out.steps - before) % pass == 0, "cap {cap}: {} steps", out.steps);
                assert!(out.cycles >= cap, "cap {cap}: the run stopped at {} before the cap", out.cycles);
                if region_hot == 0 {
                    assert_eq!(out.entries, 1, "cap {cap}: the passes are native loop passes");
                }
            }
        }
    }
}

/// The mid-block BT side exit of `side_exit_stops_exactly_at_the_cycle_limit` with block timing,
/// with and without regions (the side exit is then a region edge), under every first cap.
#[test]
fn block_timing_side_exits_match_interpreter_at_every_stop() {
    let mut code = vec![
        0x7001,            // add #1,r0         0x10000
        nm(MOVB_ST, 4, 0), // mov.b r0,@r4      helper step
        0x8803,            // cmp/eq #3,r0
        0x890B,            // bt 0x10020        0x10006 (mid-block side exit)
        nm(ADD_RM, 1, 0),  // add r0,r1
        nm(0x200A, 1, 0),  // xor r0,r1
        0x7102,            // add #2,r1
        0xAFF7,            // bra 0x10000       0x1000E
        NOP,
    ];
    code.resize(16, NOP);
    code.extend([
        0x7205, // add #5,r2           0x10020
        0xE000, // mov #0,r0
        0xAFEC, // bra 0x10000         0x10024
        NOP,
    ]);
    let mut regions = 0;
    for r0 in [0, 2] {
        let setup = move |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r[0] = r0;
            cpu.r[4] = 0x0020_0000;
        };
        for region_hot in [0, TEST_REGION_HOT] {
            for cap in 1..=60 {
                let run = compare_block_timed(
                    Backend::from_env(),
                    &[(0x1_0000, code.clone())],
                    setup,
                    200,
                    region_hot,
                    Some(cap),
                    cap,
                );
                assert!(run.first.expect("compiled").steps > 0);
                regions += run.jit.stats.regions_formed;
            }
        }
    }
    assert!(regions > 0, "no region was formed");
}

/// Every instruction that sets T, then each one that may come between it and a conditional branch
/// that takes T from the host's flags, then every such branch, which goes both ways: the instructions
/// in between must leave the flags alone, or T must be saved first.
#[test]
fn a_branch_sees_t_across_the_instructions_before_it() {
    let sets: [(&str, u16); 16] = [
        ("tst r4,r4", 0x2448),
        ("tst #1,r0", 0xC801),
        ("cmp/eq r3,r4", 0x3430),
        ("cmp/hs r3,r4", 0x3432),
        ("cmp/hi r3,r4", 0x3436),
        ("cmp/ge r3,r4", 0x3433),
        ("cmp/gt r3,r4", 0x3437),
        ("cmp/eq #3,r0", 0x8803),
        ("cmp/pz r7", 0x4711),
        ("cmp/pl r7", 0x4715),
        ("dt r4", 0x4410),
        ("shll r7", 0x4700),
        ("shal r7", 0x4720),
        ("shlr r7", 0x4701),
        ("shar r7", 0x4721),
        ("fcmp/gt fr2,fr1", 0xF125),
    ];
    let mut between = vec![
        NOP,
        0x6983, // mov r8,r9
        0xE905, // mov #5,r9
        0xC701, // mova @(4,pc),r0
        0x7901, // add #1,r9
        0x7F01, // add #1,r15
        0x698C, // extu.b r8,r9
        0x698D, // extu.w r8,r9
        0x698E, // exts.b r8,r9
        0x698F, // exts.w r8,r9
        0xF4ED, // fipr fv0,fv4
    ];
    // FP operands with a home in a host register and without one.
    for (n, m) in [(3, 4), (4, 15), (14, 3), (14, 15)] {
        between.extend([FADD, FSUB, FMUL, 0xF003, FMAC, FMOV_RR].map(|op| nm(op, n, m)));
        between.extend([0xF04D, 0xF05D, 0xF08D, 0xF09D].map(|op| op | n << 8)); // fneg, fabs, fldi0, fldi1
    }
    for (set, raw) in sets {
        for &op in &between {
            for branch in [0x8900u16, 0x8B00, 0x8D00, 0x8F00] {
                let code = vec![
                    0x7A01, // add #1,r10       0x10000
                    0x60A3, // mov r10,r0
                    0xC903, // and #3,r0
                    0x6403, // mov r0,r4
                    0x4104, // rotl r1
                    0x6713, // mov r1,r7
                    0xF14D, // fneg fr1
                    raw,
                    op,
                    branch | 3, // to 0x1001C
                    0x7B01,     // add #1,r11   (the slot of BT/S and BF/S)
                    0x7501,     // add #1,r5
                    0xAFF2,     // bra 0x10000
                    NOP,
                    0x7601, // add #1,r6        0x1001C
                    0xAFEF, // bra 0x10000
                    NOP,
                ];
                for nan in [false, true] {
                    let setup = |cpu: &mut Cpu, _: &mut TestBus| {
                        cpu.r[1] = 0x96A5_C3F1;
                        cpu.r[3] = 2;
                        cpu.r[8] = 0x1234_89AB;
                        cpu.fpscr = 0x0004_0001;
                        cpu.fr[0] = std::array::from_fn(|i| (i as f32 * 0.5 - 2.25).to_bits());
                        if nan {
                            cpu.fr[0][15] = 0x7FBF_FFFF;
                        }
                    };
                    let program = [(0x1_0000, code.clone())];
                    let (mut cpu, mut bus) = start_state(&program, &setup);
                    for _ in 0..200 {
                        cpu.step(&mut bus);
                    }
                    assert!(cpu.r[5] > 0 && cpu.r[6] > 0, "{set}, {op:#06x}, {branch:#06x}: one way only");
                    for region_hot in [0, TEST_REGION_HOT] {
                        let seed = u64::from(raw) << 32 | u64::from(op) << 16 | u64::from(branch);
                        let what = std::panic::catch_unwind(|| {
                            compare_block_timed(Backend::Hand, &program, setup, 200, region_hot, None, seed);
                        });
                        assert!(what.is_ok(), "{set}, then {op:#06x}, then the branch {branch:#06x}");
                    }
                }
            }
        }
    }
}

/// A test host that records every board position a run sets (`JitHost::set_position`): the
/// device sync of a helper step that touches a device sets the previous step's PC (`ctx.last_pc`),
/// then its own.
struct PositionHost {
    bus: TestBus,
    positions: Vec<(u32, u64)>,
}

impl JitHost for PositionHost {
    type Bus = TestBus;
    fn bus(&mut self) -> &mut TestBus {
        &mut self.bus
    }
    fn set_position(&mut self, pc: u32, step: u64) {
        self.positions.push((pc, step));
    }
    fn advance(&mut self, _from: u64, _to: u64) {}
}

/// Run `program` for `steps` steps on `backend` with regions formed on the first chain attempt,
/// in exact timing under an event cap 1 to 60 cycles ahead of the clock (a compiled run must end
/// before it), or in block timing (`block_timing`) entered by the block-timing rule under such a
/// cap, and compare it with the interpreter: cycles, steps, CPU and RAM, and every board position a
/// compiled run set must be the PC of the step it names, as the interpreter ran it. Returns the
/// JIT and the number of positions set.
fn compare_positions(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
    block_timing: bool,
    seed: u64,
) -> (Jit, usize) {
    let (mut cpu_i, mut bus_i) = start_state(program, &setup);
    let mut pcs = Vec::new();
    let mut cycles_i = 0;
    for _ in 0..steps {
        pcs.push(cpu_i.pc);
        cycles_i += u64::from(cpu_i.step(&mut bus_i));
    }

    let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let (mut cpu, bus) = start_state(program, &setup);
    let mut host = PositionHost { bus, positions: Vec::new() };
    let mut jit = Jit::with_backend(backend).expect("JIT");
    jit.set_block_timing(block_timing);
    jit.set_region_hot(TEST_REGION_HOT);
    let mut total = Totals { cycles: 0, steps: 0 };
    while total.steps < steps {
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let cap = total.cycles + 1 + rng.below(60);
        match jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu)) {
            Some(id) if u64::from(jit.info(id).steps) <= remaining && enters(block_timing, total.cycles, cap) => {
                let chain = Chain { cycle_limit: cap - total.cycles, step_limit: remaining };
                let out = jit.run(id, &mut cpu, &mut host, Start { cycles: total.cycles, steps: total.steps }, chain);
                total.steps += out.steps;
                total.cycles += out.cycles;
                if !block_timing {
                    assert!(total.cycles < cap, "seed {seed}: a compiled run reached the cap");
                }
            }
            _ => {
                total.cycles += u64::from(cpu.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    let what = format!("{backend:?}, block timing {block_timing}, seed {seed}");
    assert_eq!(Totals { cycles: cycles_i, steps }, total, "{what}: cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu:?}"), "{what}: CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "{what}: RAM differs");
    for &(pc, step) in &host.positions {
        assert_eq!(pc, pcs[step as usize], "{what}: the board position of step {step}");
    }
    if backend == Backend::Hand {
        assert_hand_compiled_everything(&jit);
    }
    (jit, host.positions.len())
}

/// A region edge into a unit whose first step is a load that sometimes misses RAM (outside the
/// bus's RAM, where the helper syncs the devices): the head runs the step on the helper, whose
/// device sync reads the previous step's PC (`ctx.last_pc`) before the step, and the helper needs
/// `cpu.pc`, which the edge does not store. Every board position, the CPU and RAM match the
/// interpreter, in exact and in block timing, on both backends. The edge comes from a BRA (its
/// slot the last step) and from a BT.
#[test]
fn a_unit_head_entered_by_an_edge_runs_a_missing_first_step_on_the_helper_exactly() {
    let program = vec![
        // A 0x10000: r4 toggles between RAM and past it every pass.
        0x7101, // add #1,r1
        0x247A, // xor r7,r4
        0x2188, // tst r8,r1: T every other two passes
        0x8902, // bt B (0x1000E)
        0xA001, // bra B (0x1000E)
        0x7301, // add #1,r3 (slot)
        0x0009, // nop
        // B 0x1000E: the load misses when r4 is past RAM.
        0x6542, // mov.l @r4,r5
        0x7601, // add #1,r6
        0xAFF5, // bra A (0x10000)
        0x0009, // nop
    ];
    let setup = |cpu: &mut Cpu, bus: &mut TestBus| {
        cpu.r[1] = 0;
        cpu.r[8] = 2;
        cpu.r[4] = 0x0020_0100;
        cpu.r[7] = 0x0100_0000;
        bus.load(0x0020_0100, &[0x1234, 0x5678]);
    };
    let mut hand_positions = 0;
    for backend in [Backend::Cranelift, Backend::Hand] {
        for block_timing in [false, true] {
            for seed in 1..=20 {
                let (jit, positions) =
                    compare_positions(backend, &[(0x0001_0000, program.clone())], setup, 600, block_timing, seed);
                assert!(jit.stats.regions_formed > 0, "{backend:?}: no region formed");
                if backend == Backend::Hand {
                    hand_positions += positions;
                }
            }
        }
    }
    assert!(hand_positions > 100, "the helper synced the devices {hand_positions} times");
}

/// Changing the timing mode flushes the cache: code generated for one mode never runs in the other.
#[test]
fn changing_the_timing_mode_flushes_the_cache() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP, NOP, RTS, NOP]);
    let mut jit = Jit::new().expect("JIT");
    assert!(!jit.block_timing(), "exact timing is the default");
    let key = Key::of(sr::MD, 0x0004_0001);
    assert!(jit.lookup(&mut bus, 0x0001_0000, key).is_some());
    jit.set_block_timing(false);
    assert_eq!(jit.stats.flushes, 0, "the same mode keeps the cache");
    jit.set_block_timing(true);
    assert!(jit.block_timing());
    assert_eq!(jit.stats.flushes, 1, "a new mode flushes the cache");
    assert!(jit.block_keys().is_empty());
    assert!(jit.lookup(&mut bus, 0x0001_0000, key).is_some());
    assert_eq!(jit.stats.compiled, 2, "the block is compiled again for the new mode");
}

/// A cache file under the temp directory, unique to one test. The file and its lock are removed when
/// it is dropped.
struct CacheFile(PathBuf);

impl CacheFile {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("sh4-jit-tests-{}-{name}-{n}.bin", process::id()));
        let _ = fs::remove_file(&path);
        Self(path)
    }

    /// The cache at this file, for the code of `backend` in the given timing mode.
    fn open(&self, backend: Backend, block_timing: bool) -> CodeCache {
        CodeCache::open(&self.0, code_key(backend, block_timing).expect("code key"), backend, block_timing, MacKey([7; 32]))
    }

    fn len(&self) -> u64 {
        fs::metadata(&self.0).map_or(0, |m| m.len())
    }
}

impl Drop for CacheFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let mut lock = self.0.as_os_str().to_owned();
        lock.push(".lock");
        let _ = fs::remove_file(lock);
    }
}

/// Run `steps` steps of `program` from its start state through the async JIT with `file` attached,
/// tiered by `hot_after`, then wait for the compiles in flight. With `profile`, the JIT profiles.
/// The cache is dropped with the returned JIT.
fn run_cached(
    program: &[(u32, Vec<u16>)],
    steps: u64,
    file: &CacheFile,
    hot_after: u32,
    profile: bool,
) -> (Cpu, TestBus, Totals, Jit) {
    run_cached_on(Backend::from_env(), program, steps, file, hot_after, profile)
}

/// [`run_cached`] with the JIT on `backend`, and the cache opened under that backend's key.
fn run_cached_on(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    steps: u64,
    file: &CacheFile,
    hot_after: u32,
    profile: bool,
) -> (Cpu, TestBus, Totals, Jit) {
    let (mut cpu, bus) = start_state(program, &|_, _: &mut TestBus| {});
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::with_backend(backend).expect("JIT");
    jit.set_async(true).expect("compile worker");
    jit.set_hot_after(hot_after);
    jit.profile = profile;
    jit.attach_code_cache(file.open(backend, false));
    // Every dispatch waits, so two runs of one program request the same blocks, however busy the
    // machine: a run that requested a block the other never compiled would compile it.
    let totals = run_jit_async(&mut cpu, &mut host, &mut jit, steps, 1);
    jit.wait_pending(&mut host.bus);
    (cpu, host.bus, totals, jit)
}

/// The interpreter's CPU, RAM and totals after `steps` steps of `program` from its start state.
fn interpret(program: &[(u32, Vec<u16>)], steps: u64) -> (Cpu, TestBus, Totals) {
    let (mut cpu, mut bus) = start_state(program, &|_, _: &mut TestBus| {});
    let totals = run_interpreter(&mut cpu, &mut bus, steps);
    (cpu, bus, totals)
}

#[test]
fn cached_code_matches_the_interpreter() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("match");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    assert!(first.stats.cache_saved > 0, "the first run saved its blocks");
    let requested = first.stats.async_requests;
    drop(first);
    let (cpu, bus, totals, second) = run_cached(&program, STEPS, &file, 1, false);
    assert_eq!(second.stats.async_requests, requested, "the runs requested different blocks");
    let (cpu_i, bus_i, totals_i) = interpret(&program, STEPS);
    assert_eq!(totals, totals_i, "cycles and steps differ");
    assert_eq!(format!("{cpu:?}"), format!("{cpu_i:?}"), "CPU state differs");
    assert!(bus.mem == bus_i.mem, "RAM differs");
    assert!(second.stats.cache_installs > 0, "blocks were installed from the cache");
    assert_eq!(second.stats.cache_rejects, 0);
    assert_eq!(second.stats.async_installs, second.stats.cache_installs, "nothing was compiled again");
}

#[test]
fn changed_guest_code_compiles_instead() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("changed");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    drop(first);
    // The loop body's `add r1,r0` (0x301C) becomes `sub r1,r0` (0x3018): the same layout, other steps.
    let mut changed = alu_loop_program();
    assert_eq!(changed[2], 0x301C);
    changed[2] = 0x3018;
    let program = [(0x1_0000, changed)];
    let (cpu, bus, totals, second) = run_cached(&program, STEPS, &file, 1, false);
    let (cpu_i, bus_i, totals_i) = interpret(&program, STEPS);
    assert_eq!(totals, totals_i, "cycles and steps differ");
    assert_eq!(format!("{cpu:?}"), format!("{cpu_i:?}"), "CPU state differs");
    assert!(bus.mem == bus_i.mem, "RAM differs");
    assert!(second.stats.cache_rejects > 0, "the entries of the changed blocks were rejected");
}

#[test]
fn a_cache_hit_ignores_tiering() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("tiering");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    let saved = first.stats.cache_saved;
    assert!(saved > 0, "the first run saved its blocks");
    drop(first);
    let (_, _, _, second) = run_cached(&program, STEPS, &file, 50, false);
    assert_eq!(second.stats.cache_installs, saved);
}

#[test]
fn profiling_never_uses_the_cache() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("profiling");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    assert!(first.stats.cache_saved > 0, "the first run saved its blocks");
    drop(first);
    let len = file.len();
    let (_, _, _, profiled) = run_cached(&program, STEPS, &file, 1, true);
    assert!(profiled.stats.async_installs > 0, "the profiled run compiled its blocks");
    assert_eq!(profiled.stats.cache_installs, 0);
    assert_eq!(profiled.stats.cache_saved, 0);
    drop(profiled);
    assert_eq!(file.len(), len, "the profiled run wrote nothing to the cache");
}

#[test]
fn wait_installs_returns_when_saved_blocks_are_in() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("wait");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    let keys = first.block_keys();
    assert!(!keys.is_empty(), "the first run compiled blocks");
    drop(first);
    let (_, bus) = start_state(&program, &|_, _: &mut TestBus| {});
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    jit.attach_code_cache(file.open(jit.backend(), false));
    for (pc, key) in keys {
        let _ = jit.lookup(&mut host.bus, pc, key);
    }
    assert!(jit.wait_installs(&mut host.bus, Duration::from_secs(2), &AtomicBool::new(false)));
    assert_eq!(jit.warm_installs_in_flight(), 0);
    assert!(jit.stats.cache_installs > 0, "blocks were installed from the cache");
    assert_eq!(jit.stats.cache_installs, jit.stats.async_installs);
}

#[test]
fn drain_for_installs_compiled_blocks() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("drain");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached(&program, STEPS, &file, 1, false);
    let keys = first.block_keys();
    assert!(!keys.is_empty(), "the first run compiled blocks");
    drop(first);
    let (_, bus) = start_state(&program, &|_, _: &mut TestBus| {});
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    jit.set_hot_after(1);
    for (pc, key) in keys {
        let _ = jit.lookup(&mut host.bus, pc, key);
    }
    let start = Instant::now();
    while jit.drain_for(&mut host.bus, Duration::from_millis(100)) > 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "the compiles did not finish");
    }
    assert_eq!(jit.pending_jobs(), 0);
    assert!(jit.stats.async_installs > 0, "blocks were compiled and installed");
}

#[test]
fn drain_for_returns_at_once_when_idle() {
    let (_, bus) = start_state(&[(0x1_0000, alu_loop_program())], &|_, _: &mut TestBus| {});
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    let t = Instant::now();
    assert_eq!(jit.drain_for(&mut host.bus, Duration::from_secs(1)), 0);
    assert!(t.elapsed() < Duration::from_millis(100));
}

/// Dropping the JIT with compiles queued, each one to be saved, returns: the worker stops and drops its
/// queued jobs (and the sink clones they hold) before the cache waits for its writer.
#[test]
fn dropping_the_jit_with_queued_saves_returns() {
    let file = CacheFile::new("drop");
    let mut bus = TestBus::new();
    for i in 0..200u32 {
        bus.load(0x0001_0000 + 0x100 * i, &[NOP, 0x000B, NOP]);
    }
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::new().expect("JIT");
    jit.set_async(true).expect("compile worker");
    jit.attach_code_cache(file.open(jit.backend(), false));
    let mut cpu = Cpu::new();
    cpu.set_sr(sr::MD);
    for i in 0..200u32 {
        cpu.pc = 0x0001_0000 + 0x100 * i;
        assert!(jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu)).is_none());
    }
    drop(jit);
}

#[test]
fn code_key_differs_by_backend() {
    assert_ne!(code_key(Backend::Hand, false).unwrap(), code_key(Backend::Cranelift, false).unwrap());
    assert_ne!(code_key(Backend::Hand, false).unwrap(), code_key(Backend::Hand, true).unwrap());
}

#[test]
fn backend_parse_selects() {
    assert_eq!(Backend::parse(Some("hand")), Backend::Hand);
    assert_eq!(Backend::parse(Some("cranelift")), Backend::Cranelift);
    assert_eq!(Backend::parse(Some("nonsense")), Backend::parse(None));
    assert_eq!(Backend::parse(Some(" Cranelift\n")), Backend::Cranelift);
    assert_eq!(Backend::parse(Some("HAND ")), Backend::Hand);
    let default = if crate::hand::SUPPORTED { Backend::Hand } else { Backend::Cranelift };
    assert_eq!(Backend::parse(None), default);
}

/// When the hand-written backend cannot be set up (the host gives no executable memory, say), a JIT
/// made without a backend setting, or with one that names no backend, runs on Cranelift instead and
/// reports it, so the code cache is keyed for Cranelift. A setting that names the hand-written
/// backend fails instead.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn the_default_falls_back_to_cranelift_when_the_hand_backend_cannot_start() {
    crate::hand::SETUP_FAILS.set(true);
    let made = [None, Some("nonsense"), Some("cranelift"), Some("hand")].map(|s| (s, Jit::from_setting(s)));
    crate::hand::SETUP_FAILS.set(false);
    for (setting, made) in made {
        if setting == Some("hand") {
            assert!(made.is_err(), "an explicit hand backend must not fall back");
            continue;
        }
        let mut jit = made.unwrap_or_else(|e| panic!("{setting:?}: no fallback: {e}"));
        assert_eq!(jit.backend(), Backend::Cranelift, "{setting:?}");
        let program = [(0x1_0000, alu_loop_program())];
        let (mut cpu_i, mut bus_i) = start_state(&program, &|_: &mut Cpu, _: &mut TestBus| {});
        let totals_i = run_interpreter(&mut cpu_i, &mut bus_i, 5_000);
        let (mut cpu_j, bus_j) = start_state(&program, &|_: &mut Cpu, _: &mut TestBus| {});
        let mut host = TestHost { bus: bus_j, advances: Vec::new() };
        let totals_j = run_jit(&mut cpu_j, &mut host, &mut jit, 5_000);
        assert_eq!(totals_i, totals_j, "{setting:?}: cycles and steps differ");
        assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "{setting:?}: CPU state differs");
        assert!(jit.stats.compiled > 0, "{setting:?}: no block was compiled");
    }
}

/// A cache written by the Cranelift backend is not read by the hand-written one: under its own key
/// the hand backend finds no entry at the same path, compiles everything and matches the interpreter.
#[test]
fn hand_ignores_a_cranelift_cache() {
    const STEPS: u64 = 3_000;
    let file = CacheFile::new("backend");
    let program = [(0x1_0000, alu_loop_program())];
    let (_, _, _, first) = run_cached_on(Backend::Cranelift, &program, STEPS, &file, 1, false);
    assert!(first.stats.cache_saved > 0, "the Cranelift run saved its blocks");
    drop(first);
    assert!(!file.open(Backend::Cranelift, false).is_empty(), "the Cranelift entries are in the file");
    let (cpu, bus, totals, hand) = run_cached_on(Backend::Hand, &program, STEPS, &file, 1, false);
    assert_eq!(hand.code_cache().expect("cache attached").len(), 0, "the hand backend loads no entry");
    assert_eq!(hand.stats.cache_installs, 0);
    assert!(hand.stats.async_installs > 0, "the hand backend compiled its blocks");
    let (cpu_i, bus_i, totals_i) = interpret(&program, STEPS);
    assert_eq!(totals, totals_i, "cycles and steps differ");
    assert_eq!(format!("{cpu:?}"), format!("{cpu_i:?}"), "CPU state differs");
    assert!(bus.mem == bus_i.mem, "RAM differs");
}

/// A cache file saved by a build with the register map's previous version (arm64 fragments that
/// returned through x30) is not loaded: under this build's key the hand backend finds no entry,
/// compiles everything and matches the interpreter.
#[test]
fn a_hand_cache_of_the_previous_regmap_version_is_not_loaded() {
    use crate::code_cache::hand_code_key;
    use crate::hand::regmap::REGMAP_VERSION;
    const STEPS: u64 = 3_000;
    // 2: arm64 fragments return through the entry stub's return slot.
    const _: () = assert!(REGMAP_VERSION >= 2, "the return convention changed in version 2");
    let old = hand_code_key(REGMAP_VERSION - 1, false);
    assert_eq!(hand_code_key(REGMAP_VERSION, false), code_key(Backend::Hand, false).unwrap());
    assert_ne!(old, code_key(Backend::Hand, false).unwrap());
    let file = CacheFile::new("regmap");
    let program = [(0x1_0000, alu_loop_program())];
    {
        let (mut cpu, bus) = start_state(&program, &|_, _: &mut TestBus| {});
        let mut host = TestHost { bus, advances: Vec::new() };
        let mut jit = Jit::with_backend(Backend::Hand).expect("JIT");
        jit.set_async(true).expect("compile worker");
        jit.set_hot_after(1);
        jit.attach_code_cache(CodeCache::open(&file.0, old, Backend::Hand, false, MacKey([7; 32])));
        run_jit_async(&mut cpu, &mut host, &mut jit, STEPS, 1);
        jit.wait_pending(&mut host.bus);
        assert!(jit.stats.cache_saved > 0, "the run under the old key saved its blocks");
    }
    let reopened = CodeCache::open(&file.0, old, Backend::Hand, false, MacKey([7; 32]));
    assert!(!reopened.is_empty(), "the old version's entries are in the file");
    drop(reopened);
    let (cpu, bus, totals, hand) = run_cached_on(Backend::Hand, &program, STEPS, &file, 1, false);
    assert_eq!(hand.code_cache().expect("cache attached").len(), 0, "an entry of the old version was loaded");
    assert_eq!(hand.stats.cache_installs, 0);
    assert!(hand.stats.async_installs > 0, "the hand backend compiled its blocks");
    let (cpu_i, bus_i, totals_i) = interpret(&program, STEPS);
    assert_eq!(totals, totals_i, "cycles and steps differ");
    assert_eq!(format!("{cpu:?}"), format!("{cpu_i:?}"), "CPU state differs");
    assert!(bus.mem == bus_i.mem, "RAM differs");
}

/// A cache opened for `cache_backend` does not attach to a JIT on `other`, even under the key of
/// `other`'s code (only the backend the cache records differs), and attaches to a JIT on
/// `cache_backend`.
fn check_attaches_only_to(cache_backend: Backend, other: Backend) {
    let file = CacheFile::new("attach");
    for (jit_on, attaches) in [(other, false), (cache_backend, true)] {
        let mut jit = Jit::with_backend(jit_on).expect("JIT");
        jit.set_async(true).expect("compile worker");
        let key = code_key(jit_on, false).expect("code key");
        jit.attach_code_cache(CodeCache::open(&file.0, key, cache_backend, false, MacKey([7; 32])));
        assert_eq!(jit.has_code_cache(), attaches, "a {cache_backend:?} cache on a {jit_on:?} JIT");
    }
}

/// Cranelift code (relocations to the helper) never reaches the hand backend through a cache.
#[test]
fn a_cranelift_cache_never_attaches_to_a_hand_jit() {
    check_attaches_only_to(Backend::Cranelift, Backend::Hand);
}

/// Hand-written code never reaches the Cranelift backend through a cache.
#[test]
fn a_hand_cache_never_attaches_to_a_cranelift_jit() {
    check_attaches_only_to(Backend::Hand, Backend::Cranelift);
}

/// The hand backend with the compile worker, flushed again and again while compiles are queued, on
/// a program that also stores into its own code page every few hundred steps: the flushes drop
/// arenas whose code may still be referenced by results in flight, which must never be installed.
#[test]
fn flush_with_jobs_in_flight_keeps_running() {
    const STEPS: u64 = 2_000_000;
    const CHUNK: u64 = 20_000;
    let program = [(
        0x1_0000,
        vec![
            0x7001,           // add #1,r0          loop:
            0x7101,           // add #1,r1
            nm(ADD_RM, 1, 2), // add r2,r1
            0xC83F,           // tst #63,r0
            0x8B00,           // bf skip            (target 0x1000C)
            0x2412,           // mov.l r1,@r4       (r4 is in this code page)
            0xAFF8,           // bra loop           skip:
            NOP,
        ],
    )];
    let setup = |cpu: &mut Cpu, _: &mut TestBus| {
        cpu.r[2] = 3;
        cpu.r[4] = 0x0001_0800;
    };
    let (mut cpu_i, mut bus_i) = start_state(&program, &setup);
    let totals_i = run_interpreter(&mut cpu_i, &mut bus_i, STEPS);

    let (mut cpu, bus) = start_state(&program, &setup);
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::with_backend(Backend::Hand).expect("hand backend");
    jit.set_async(true).expect("compile worker");
    let mut total = Totals { cycles: 0, steps: 0 };
    let mut flushed_in_flight = 0;
    while total.steps < STEPS {
        let t = run_jit_async(&mut cpu, &mut host, &mut jit, CHUNK.min(STEPS - total.steps), 7);
        total.cycles += t.cycles;
        total.steps += t.steps;
        if jit.pending_jobs() > 0 {
            flushed_in_flight += 1;
        }
        jit.flush();
    }
    assert_eq!(totals_i, total, "cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu:?}"), "CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "RAM differs");
    assert!(jit.stats.invalidated > 0, "the stores invalidated blocks");
    assert!(jit.stats.async_installs > 0, "blocks were installed");
    assert!(flushed_in_flight > 0, "no flush happened while jobs were in flight");
}

/// Every compiled run of a dispatch, with the CPU after it.
type Runs = Vec<(crate::RunOutcome, String)>;

/// Run `program` for `steps` steps through the test dispatcher on `backend` (exact timing), and
/// record every compiled run's outcome and the CPU after it. With `window`, each dispatch has an
/// event cap 1 to 40 cycles ahead drawn from that seed (see `run_jit_windowed`); without, there is
/// no cap. `region_hot` is the region threshold (0: blocks only), `profile` compiles the profile
/// counters, and `loop_stops` makes the loop heads of compiled code stops. The final CPU, RAM and
/// totals must equal the interpreter's.
#[allow(clippy::too_many_arguments, reason = "the program, the budgets and the JIT's settings")]
fn dispatch_runs(
    backend: Backend,
    program: &[(u32, Vec<u16>)],
    setup: impl Fn(&mut Cpu, &mut TestBus),
    steps: u64,
    window: Option<u64>,
    region_hot: u64,
    profile: bool,
    loop_stops: bool,
) -> (Runs, Jit) {
    let (mut cpu_i, mut bus_i) = start_state(program, &setup);
    let totals_i = run_interpreter(&mut cpu_i, &mut bus_i, steps);

    let (mut cpu, bus) = start_state(program, &setup);
    let mut host = TestHost { bus, advances: Vec::new() };
    let mut jit = Jit::with_backend(backend).expect("JIT");
    jit.set_region_hot(region_hot);
    jit.profile = profile;
    jit.set_loop_stops(loop_stops);
    let mut rng = window.map(|seed| Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1));
    let mut runs = Vec::new();
    let mut total = Totals { cycles: 0, steps: 0 };
    while total.steps < steps {
        let dirty = host.bus.take_dirty_code_pages();
        if !dirty.is_empty() {
            jit.invalidate_pages(&dirty);
        }
        let remaining = steps - total.steps;
        let cap = rng.as_mut().map_or(u64::MAX, |r| total.cycles + 1 + r.below(40));
        let block = jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu));
        match block {
            Some(id)
                if u64::from(jit.info(id).steps) <= remaining
                    && (cap == u64::MAX || total.cycles + MAX_STEP_CYCLES < cap) =>
            {
                let limit = if cap == u64::MAX { u64::MAX } else { cap - total.cycles };
                let chain = Chain { cycle_limit: limit, step_limit: remaining };
                let out = jit.run(id, &mut cpu, &mut host, Start { cycles: total.cycles, steps: total.steps }, chain);
                total.steps += out.steps;
                total.cycles += out.cycles;
                assert!(total.cycles < cap, "{backend:?}: a compiled run reached the cap: {} >= {cap}", total.cycles);
                runs.push((out, format!("{cpu:?}")));
            }
            _ => {
                total.cycles += u64::from(cpu.step(&mut host.bus));
                total.steps += 1;
            }
        }
    }
    assert_eq!(totals_i, total, "{backend:?}: cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu:?}"), "{backend:?}: CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "{backend:?}: RAM differs");
    (runs, jit)
}

/// Assert that two backends' runs are the same, run by run: every outcome field (with `entries`
/// only when both counted chains, that is with profile counters) and the CPU after it.
fn assert_same_runs(what: &str, hand: &Runs, cranelift: &Runs, entries: bool) {
    for (i, (h, c)) in hand.iter().zip(cranelift).enumerate() {
        let (mut ho, mut co) = (h.0, c.0);
        if !entries {
            (ho.entries, co.entries) = (0, 0);
        }
        assert_eq!(ho, co, "{what}: run {i}: outcomes differ");
        assert_eq!(h.1, c.1, "{what}: run {i}: CPU after the run differs");
    }
    assert_eq!(hand.len(), cranelift.len(), "{what}: number of runs");
}

/// Three blocks on three pages that call each other in a loop: a BRA to the next page (a chain to
/// a constant PC), a JMP through a register (a chain to a PC read at run time) and an RTS back to
/// the first. With profile counters, a run counts every chain it takes in its code, so a run that
/// covers several blocks has more than one entry; the results equal the interpreter's.
#[test]
fn hand_chains_without_returning_to_the_dispatcher() {
    let program = [
        (0x1_0F00, vec![0x7001, 0xA07D, NOP]), // add #1,r0; bra 0x11000
        (0x1_1000, vec![0x7102, 0x482B, NOP]), // add #2,r1; jmp @r8
        (0x1_2000, vec![0x7203, RTS, NOP]),    // add #3,r2; rts (to 0x10F00)
    ];
    let setup = |cpu: &mut Cpu, _: &mut TestBus| {
        cpu.pc = 0x1_0F00;
        cpu.r[8] = 0x1_2000;
        cpu.pr = 0x1_0F00;
    };
    let (runs, jit) = dispatch_runs(Backend::Hand, &program, setup, 3000, None, 0, true, false);
    assert!(jit.stats.compiled >= 3, "the three blocks were compiled");
    let most = runs.iter().map(|(out, _)| out.entries).max().unwrap_or(0);
    assert!(most > 1, "no run chained in its code (most entries in a run: {most})");
    assert_eq!(jit.stats.block_entries, runs.iter().map(|(out, _)| out.entries).sum::<u64>());
}

/// Loop heads registered as stops (`Jit::set_loop_stops`, as the machine does for idle skipping):
/// a chain into a loop head and a native loop back to one leave the run, so the dispatcher sees
/// the head. The runs, and the CPU after each, equal the Cranelift backend's on the same program.
#[test]
fn hand_stop_bit_leaves_the_chain() {
    // Two blocks on two pages: L (0x10F00) branches forward to M (0x11000), M back to L, which
    // makes L a loop head of M. The chain L to M runs in the code; the chain M to L stops.
    let chained = vec![
        (0x1_0F00, vec![0x7001, 0xA07D, NOP]), // add #1,r0; bra 0x11000
        (0x1_1000, vec![0x7102, 0xAF7D, NOP]), // add #2,r1; bra 0x10F00
    ];
    // A native loop back to the block's second step (0x10002): its first run stops there after one
    // pass. The block the dispatcher then compiles at 0x10002 loops back to its own head, where the
    // region edge to unit 0, which has no stop test in either backend, keeps the loop running.
    let native = vec![(0x1_0000, vec![0x7001, 0x7101, 0xAFFD, NOP])]; // add; loop: add; bra loop
    for (name, program, pc) in [("chained", chained, 0x1_0F00), ("native", native, 0x1_0000)] {
        let setup = move |cpu: &mut Cpu, _: &mut TestBus| cpu.pc = pc;
        for region_hot in [0, TEST_REGION_HOT] {
            let what = format!("{name}, region_hot {region_hot}");
            let (hand, _) = dispatch_runs(Backend::Hand, &program, setup, 2000, None, region_hot, true, true);
            let (cranelift, _) = dispatch_runs(Backend::Cranelift, &program, setup, 2000, None, region_hot, true, true);
            assert_same_runs(&what, &hand, &cranelift, true);
            if region_hot > 0 {
                // A region has a unit at the loop head and an edge to it: no stop test (as above).
                continue;
            }
            if name == "native" {
                assert_eq!((hand[0].0.steps, hand[0].0.last_pc), (3, 0x1_0004), "{what}: the loop back did not stop");
            } else {
                // Every run ends at the stop, and the chain L to M runs in the code.
                let longest = hand.iter().map(|(out, _)| out.steps).max().unwrap_or(0);
                assert_eq!(longest, 4, "{what}: a run went past the stop");
                assert!(
                    hand.iter().any(|(out, _)| out.entries == 2),
                    "{what}: the chain L to M did not run in the code"
                );
            }
        }
    }
}

/// A block with a loop of its own: `add #1,r0`, then the loop head at `base + 2` (`add #1,r1`) and
/// `bra` back to it with a nop in its delay slot.
fn loop_block(base: u32) -> (u32, Vec<u16>) {
    (base, vec![0x7001, 0x7101, 0xAFFD, NOP])
}

/// The stop state of a `Jit` that `suppress_loop_stop` and `rebuild_stops` change, copied. The heads
/// are compared sorted: the order of the heads behind one bit is not part of the state.
struct StopState {
    base_stops: Box<[u8]>,
    stops: Box<[u8]>,
    jumps: Vec<crate::runtime::Link>,
    stop_heads: std::collections::HashMap<usize, Vec<u32>>,
}

impl StopState {
    fn of(jit: &Jit) -> Self {
        Self {
            base_stops: jit.base_stops.clone(),
            stops: jit.stops.clone(),
            jumps: jit.jumps.clone(),
            stop_heads: jit.stop_heads.clone(),
        }
    }

    fn sorted_heads(&self) -> Vec<(usize, Vec<u32>)> {
        let mut heads: Vec<_> = self
            .stop_heads
            .iter()
            .map(|(&bit, pcs)| {
                let mut pcs = pcs.clone();
                pcs.sort_unstable();
                (bit, pcs)
            })
            .collect();
        heads.sort();
        heads
    }

    fn put(self, jit: &mut Jit) {
        jit.base_stops = self.base_stops;
        jit.stops = self.stops;
        jit.jumps = self.jumps;
        jit.stop_heads = self.stop_heads;
    }
}

/// Whether the stop bit of `pc` is set in `bits`.
fn stop_bit_set(bits: &[u8], pc: u32) -> bool {
    let bit = crate::stop_bit(pc);
    bits[bit >> 3] >> (bit & 7) & 1 == 1
}

/// The state `jit` has now must be what `rebuild_stops` gives from its blocks. The state is put
/// back after the comparison, so the next suppression starts from the incremental state.
fn assert_rebuild_agrees(jit: &mut Jit, what: &str) {
    let kept = StopState::of(jit);
    jit.rebuild_stops();
    let rebuilt = StopState::of(jit);
    assert!(kept.base_stops == rebuilt.base_stops, "{what}: base_stops differ from a rebuild");
    assert!(kept.stops == rebuilt.stops, "{what}: stops differ from a rebuild");
    assert_eq!(format!("{:?}", kept.jumps), format!("{:?}", rebuilt.jumps), "{what}: jumps differ from a rebuild");
    assert_eq!(kept.sorted_heads(), rebuilt.sorted_heads(), "{what}: loop heads differ from a rebuild");
    kept.put(jit);
}

/// Suppressing loop heads one at a time, with loop stops on, leaves the stops that a full rebuild
/// gives after each one. Heads 0x10002 and 0x210002 differ by `STOP_BITS * 2` bytes, so they share
/// one stop bit: it stays set until both are suppressed.
#[test]
fn suppressed_loop_heads_match_a_full_rebuild_one_at_a_time() {
    let bases = [0x1_0000, 0x2_0000, 0x21_0000, 0x3_0000];
    let program: Vec<_> = bases.iter().map(|&base| loop_block(base)).collect();
    let heads = [0x1_0002, 0x21_0002, 0x2_0002, 0x3_0002];
    assert_eq!(crate::stop_bit(heads[0]), crate::stop_bit(heads[1]), "the two heads share a stop bit");
    for backend in [Backend::Hand, Backend::Cranelift] {
        let (mut cpu, mut bus) = start_state(&program, &|_, _| {});
        let mut jit = Jit::with_backend(backend).expect("JIT");
        jit.set_loop_stops(true);
        for &base in &bases {
            cpu.pc = base;
            assert!(jit.lookup(&mut bus, base, Key::of_cpu(&cpu)).is_some(), "{backend:?}: block at {base:#x}");
        }
        for &pc in &heads {
            assert!(stop_bit_set(&jit.stops, pc), "{backend:?}: head {pc:#x} is not a stop before suppression");
        }
        for (i, &pc) in heads.iter().enumerate() {
            jit.suppress_loop_stop(pc);
            // The bit stays while a later head that shares it is still a head.
            let shared_left = heads[i + 1..].iter().any(|&h| crate::stop_bit(h) == crate::stop_bit(pc));
            let what = format!("{backend:?}, after suppressing {pc:#x}");
            assert_eq!(stop_bit_set(&jit.base_stops, pc), shared_left, "{what}: base_stops bit");
            assert_eq!(stop_bit_set(&jit.stops, pc), shared_left, "{what}: stops bit");
            assert_rebuild_agrees(&mut jit, &what);
        }
    }
}

/// A head that is also an extra stop, or a proven idle head, keeps its stop bit when it is
/// suppressed; a plain head loses its bit. Each state equals a full rebuild's.
#[test]
fn a_head_held_by_extra_or_proven_idle_stops_keeps_its_bit() {
    let (extra, idle, plain) = (0x1_0002, 0x2_0002, 0x3_0002);
    let program = [loop_block(0x1_0000), loop_block(0x2_0000), loop_block(0x3_0000)];
    for backend in [Backend::Hand, Backend::Cranelift] {
        let (mut cpu, mut bus) = start_state(&program, &|_, _| {});
        let mut jit = Jit::with_backend(backend).expect("JIT");
        jit.set_loop_stops(true);
        jit.set_extra_stops(&[extra]);
        jit.add_idle_stop(idle);
        for base in [0x1_0000, 0x2_0000, 0x3_0000] {
            cpu.pc = base;
            assert!(jit.lookup(&mut bus, base, Key::of_cpu(&cpu)).is_some(), "{backend:?}: block at {base:#x}");
        }
        for pc in [extra, idle, plain] {
            assert!(stop_bit_set(&jit.base_stops, pc), "{backend:?}: head {pc:#x} is not a stop");
        }
        for (pc, kept) in [(extra, true), (idle, true), (plain, false)] {
            jit.suppress_loop_stop(pc);
            let what = format!("{backend:?}, after suppressing {pc:#x}");
            assert_eq!(stop_bit_set(&jit.base_stops, pc), kept, "{what}: base_stops bit");
            assert_eq!(stop_bit_set(&jit.stops, pc), kept, "{what}: stops bit");
            assert_rebuild_agrees(&mut jit, &what);
        }
    }
}

/// The loop heads of code that is gone leave the stops with the next suppression, as a full rebuild
/// drops them: of a removed block, but not while another block has the head, and of a cleared cache.
#[test]
fn heads_of_removed_blocks_leave_with_the_next_suppression() {
    let bases = [0x1_0000, 0x2_0000, 0x3_0000, 0x4_0000];
    let program: Vec<_> = bases.iter().map(|&base| loop_block(base)).collect();
    for backend in [Backend::Hand, Backend::Cranelift] {
        let (mut cpu, mut bus) = start_state(&program, &|_, _| {});
        let mut jit = Jit::with_backend(backend).expect("JIT");
        jit.set_loop_stops(true);
        // The last entry is the head of the first block, so two blocks have the head 0x10002.
        let mut ids = Vec::new();
        for pc in bases.into_iter().chain([0x1_0002]) {
            cpu.pc = pc;
            ids.push(jit.lookup(&mut bus, pc, Key::of_cpu(&cpu)).expect("block").0);
        }
        jit.remove(ids[0]);
        jit.remove(ids[1]);
        jit.suppress_loop_stop(0x3_0002);
        assert!(stop_bit_set(&jit.stops, 0x1_0002), "{backend:?}: another block has this head");
        assert!(!stop_bit_set(&jit.stops, 0x2_0002), "{backend:?}: the block of this head is gone");
        assert_rebuild_agrees(&mut jit, &format!("{backend:?}, after removing blocks"));

        // A head whose block came back before the suppression stays.
        jit.remove(ids[3]);
        cpu.pc = bases[3];
        assert!(jit.lookup(&mut bus, bases[3], Key::of_cpu(&cpu)).is_some());
        jit.suppress_loop_stop(0x5_0002);
        assert!(stop_bit_set(&jit.stops, 0x4_0002), "{backend:?}: this block came back");
        assert_rebuild_agrees(&mut jit, &format!("{backend:?}, after a block came back"));

        jit.clear();
        jit.suppress_loop_stop(0x6_0002);
        assert!(!stop_bit_set(&jit.stops, 0x4_0002), "{backend:?}: the cache is empty");
        assert_rebuild_agrees(&mut jit, &format!("{backend:?}, after a clear"));
    }
}

/// Two links can share a slot of the jump table, which then holds the last one armed. A suppression
/// fills the table in the order of the links, as a full rebuild does, whichever was armed last.
#[test]
fn a_suppression_settles_shared_jump_slots() {
    let (first, second) = (0x1_0000, 0x21_0000);
    assert_eq!(crate::runtime::jump_slot(first), crate::runtime::jump_slot(second), "the two share a slot");
    let program = [loop_block(first), loop_block(second), loop_block(0x3_0000)];
    for backend in [Backend::Hand, Backend::Cranelift] {
        for order in [[first, second], [second, first]] {
            let (mut cpu, mut bus) = start_state(&program, &|_, _| {});
            let mut jit = Jit::with_backend(backend).expect("JIT");
            jit.set_region_hot(0);
            jit.set_loop_stops(true);
            for pc in order.into_iter().chain([0x3_0000]) {
                cpu.pc = pc;
                assert!(jit.lookup(&mut bus, pc, Key::of_cpu(&cpu)).is_some(), "{backend:?}: block at {pc:#x}");
            }
            assert_ne!(jit.jumps[crate::runtime::jump_slot(first)].func, 0, "{backend:?}: the slot is in use");
            jit.suppress_loop_stop(0x3_0002);
            assert_rebuild_agrees(&mut jit, &format!("{backend:?}, compiled in the order {order:x?}"));
        }
    }
}

/// The structured random programs with exact timing on both backends, under no cap, under moving
/// event caps and under step limits from 1 up: side exits, native loops, region edges, chains,
/// calls and returns. Every run's outcome and the CPU after it are the same on both backends, and
/// both equal the interpreter at the end.
#[test]
fn hand_side_exit_and_loop_match_cranelift_run_by_run() {
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let code = random_cfg(&mut rng);
        let regs = random_regs(&mut rng);
        let setup = |cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r = regs;
        };
        let program = [(CFG_BASE, code)];
        for region_hot in [0, TEST_REGION_HOT] {
            let mut cases: Vec<(u64, Option<u64>)> = vec![(1500, None)];
            cases.extend((0..4).map(|w| (600, Some(seed * 100 + w))));
            cases.extend((1..=40).step_by(3).map(|steps| (steps, None)));
            for (steps, window) in cases {
                let what = format!("seed {seed}, region_hot {region_hot}, steps {steps}, window {window:?}");
                let profile = steps % 2 == 0;
                let (hand, _) =
                    dispatch_runs(Backend::Hand, &program, setup, steps, window, region_hot, profile, false);
                let (cranelift, _) =
                    dispatch_runs(Backend::Cranelift, &program, setup, steps, window, region_hot, profile, false);
                assert_same_runs(&what, &hand, &cranelift, profile);
            }
        }
    }
}

/// The hand-written backend's inline set is exactly inline.rs's: in every mode (every key), every
/// instruction `inline::supported` admits is one the hand backend emits inline, and every
/// instruction the hand backend emits inline is one `inline::plan` runs inline (NOP, the branches,
/// FRCHG and FSCHG are `plan`'s own). Then the plans themselves: every step `plan` runs inline,
/// alone or as any delayed branch with any instruction in its slot, the hand backend runs inline
/// with the same plan, and no other. This is the parity check of the backends' inline sets. The one
/// difference is a delay slot that is FRCHG or FSCHG, which the hand backend runs inline because it
/// continues under the key after the slot (`may_continue_after`).
#[test]
fn hand_lowers_every_op_plan_inlines() {
    use std::collections::BTreeSet;

    use sh4::decode::{Group, Op, decode};

    use crate::hand::lower::hand_plan;
    use crate::inline::{Mode, Plan, plan, supported};

    // Each instruction once, with one of its words.
    let ops: Vec<(Op, u16)> = {
        let mut seen: Vec<(Op, u16)> = Vec::new();
        for raw in 0..=u16::MAX {
            let op = decode(raw);
            if !seen.iter().any(|&(o, _)| o == op) {
                seen.push((op, raw));
            }
        }
        // Only the x86-64 emitter has FIPR: on aarch64 the helper runs it.
        seen.retain(|&(op, _)| op != Op::Fipr || cfg!(target_arch = "x86_64"));
        seen
    };
    let same = |a: Option<Plan>, b: Option<Plan>| format!("{a:?}") == format!("{b:?}");
    let mut missing = BTreeSet::new();
    let mut extra = BTreeSet::new();
    let mut differ = BTreeSet::new();
    let (mut checked, mut fpu, mut slots, mut fpscr_ops) = (0, 0, 0, 0);
    for bits in 0..128u8 {
        let key = Key::from_bits(bits);
        let mode = Mode::of(key);
        for &(op, raw) in &ops {
            let lowered = crate::hand::lowered(op, mode);
            if supported(op, mode) {
                checked += 1;
                if op.group() == Group::Fpu {
                    fpu += 1;
                }
                if !lowered {
                    missing.insert(format!("{op:?} in key {bits:#04x}"));
                }
            }
            let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: false, slot: 0 };
            let planned = matches!(plan(step, key), Some(Plan::Simple(_)));
            if lowered && !op.is_branch() && !planned {
                extra.insert(format!("{op:?} in key {bits:#04x}"));
            }
            if matches!(op, Op::Frchg | Op::Fschg) && planned {
                fpscr_ops += 1;
            }
            if !same(plan(step, key), hand_plan(step, key)) {
                differ.insert(format!("{op:?} in key {bits:#04x}"));
            }
            if op.is_branch() && !matches!(op, Op::Bt | Op::Bf) {
                for &(s, slot) in &ops {
                    let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: true, slot };
                    slots += 1;
                    let expected = if matches!(s, Op::Frchg | Op::Fschg)
                        && !key.fpu_disabled()
                        && crate::codegen::may_continue_after(step)
                    {
                        Some(Plan::Branch { op, slot: Some(s) })
                    } else {
                        plan(step, key)
                    };
                    if !same(expected, hand_plan(step, key)) {
                        differ.insert(format!("{op:?} with {s:?} in its slot in key {bits:#04x}"));
                    }
                }
            }
        }
    }
    assert!(checked > 0 && fpu > 0 && slots > 0 && fpscr_ops == 2 * 64);
    assert!(missing.is_empty(), "ops inline.rs runs inline but the hand backend does not: {missing:?}");
    assert!(extra.is_empty(), "ops the hand backend lowers but inline.rs does not run inline: {extra:?}");
    assert!(differ.is_empty(), "steps whose plan differs between inline.rs and the hand backend: {differ:?}");
}

/// Register values the integer differential test favours: the boundaries of the signed and
/// unsigned ranges, of bytes and halfwords, and the shift counts around 0, 31 and 32 (both signs).
const INT_EDGES: [u32; 20] = [
    0,
    1,
    2,
    31,
    32,
    0x7F,
    0x80,
    0xFF,
    0x7FFF,
    0x8000,
    0xFFFF,
    0x7FFF_FFFF,
    0x8000_0000,
    0x8000_0001,
    0xFFFF_FFFF,
    0xFFFF_FFFE,
    0xFFFF_FFE1,
    0xFFFF_FFE0,
    0xFFFF_8000,
    0xFFFF_FF80,
];

fn int_value(rng: &mut Rng) -> u32 {
    if rng.below(2) == 0 { INT_EDGES[rng.below(INT_EDGES.len() as u64) as usize] } else { rng.next() as u32 }
}

/// A random integer state: every general, bank and system register, and SR with T, S, Q, M and the
/// interrupt mask random, mostly in privileged mode, sometimes with the other register bank.
fn random_int_state(rng: &mut Rng, pc: u32) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.pc = pc;
    for r in &mut cpu.r {
        *r = int_value(rng);
    }
    for r in &mut cpu.r_bank {
        *r = int_value(rng);
    }
    for r in [
        &mut cpu.gbr,
        &mut cpu.vbr,
        &mut cpu.ssr,
        &mut cpu.spc,
        &mut cpu.sgr,
        &mut cpu.dbr,
        &mut cpu.mach,
        &mut cpu.macl,
        &mut cpu.pr,
        &mut cpu.fpul,
    ] {
        *r = int_value(rng);
    }
    let mut s = (rng.next() as u32) & (sr::T | sr::S | sr::Q | sr::M | sr::IMASK);
    if rng.below(4) != 0 {
        s |= sr::MD;
    }
    if rng.below(4) == 0 {
        s |= sr::RB;
    }
    cpu.sr = s;
    cpu
}

/// Where an instruction sits in the integer differential test: alone in a block (followed by a
/// branch to itself), or in the delay slot of BSR, BT/S, JSR @Rn (with Rn the instruction's own n
/// field, so the slot may change the target register) or RTS. Each is the code at the block's
/// start and the steps the run takes.
fn int_contexts(raw: u16) -> [(Vec<u16>, u64); 5] {
    let jsr = 0x400B | (raw & 0x0F00);
    [
        (vec![raw, 0xAFFE, NOP], 2),
        (vec![0xB000, raw, 0xAFFE, NOP], 1),
        (vec![0x8D00, raw, 0xAFFE, NOP], 1),
        (vec![jsr, raw, 0xAFFE, NOP], 1),
        (vec![RTS, raw, 0xAFFE, NOP], 1),
    ]
}

/// The instruction words the integer differential test runs for each integer instruction without a
/// memory access the hand backend lowers: every word whose n and m fields are equal, and `extra` more picked
/// at random.
fn int_samples(rng: &mut Rng, extra: usize) -> Vec<u16> {
    use sh4::decode::{Group, Op, decode};

    use crate::inline::{is_int_mem, is_priv_mem};

    let mode = crate::inline::Mode::of(Key::of(sr::MD, 0));
    let mut by_op: Vec<(Op, Vec<u16>)> = Vec::new();
    for raw in 0..=u16::MAX {
        let op = decode(raw);
        if op == Op::Nop
            || op.is_branch()
            || is_int_mem(op)
            || is_priv_mem(op)
            || op.group() == Group::Fpu
            || !crate::hand::lowered(op, mode)
        {
            continue;
        }
        match by_op.iter_mut().find(|(o, _)| *o == op) {
            Some((_, raws)) => raws.push(raw),
            None => by_op.push((op, vec![raw])),
        }
    }
    let mut out = Vec::new();
    for (_, raws) in by_op {
        let (same, mut other): (Vec<u16>, Vec<u16>) = raws.into_iter().partition(|r| (r >> 8) & 15 == (r >> 4) & 15);
        out.extend(same);
        for _ in 0..extra.min(other.len()) {
            let i = rng.below(other.len() as u64) as usize;
            out.push(other.swap_remove(i));
        }
    }
    out
}

/// Every integer instruction the hand backend lowers, alone and in each kind of delay slot, on
/// random register, SR (T, S, Q, M, MD, RB) and MAC states with edge values: after each run the whole
/// CPU state, cycles and steps equal the interpreter's. The x86-64 run covers both the pinned and
/// the memory homes of the guest registers.
#[test]
fn hand_integer_ops_match_interpreter_on_random_states() {
    const BASE: u32 = 0x0010_0000;
    const STATES: usize = 16;
    let mut rng = Rng(0x1D7E_57A7_E5EE_D001);
    let raws = int_samples(&mut rng, 32);
    let mut host = TestHost { bus: TestBus::new(), advances: Vec::new() };
    let mut jit = Jit::with_backend(Backend::Hand).expect("hand backend");
    jit.set_region_hot(0);
    let mut places = Vec::new();
    for (i, &raw) in raws.iter().enumerate() {
        for (c, (code, steps)) in int_contexts(raw).into_iter().enumerate() {
            let pc = BASE + 16 * (5 * i + c) as u32;
            host.bus.load(pc, &code);
            places.push((raw, c, pc, steps));
        }
    }
    for &(raw, c, pc, steps) in &places {
        for k in 0..STATES {
            let start = random_int_state(&mut rng, pc);
            let what = format!("{raw:04x} ({:?}) in context {c}, state {k}: {start:?}", sh4::decode::decode(raw));
            let mut cpu_i = start.clone();
            let totals_i = run_interpreter(&mut cpu_i, &mut host.bus, steps);
            let mut cpu_j = start;
            assert!(jit.lookup(&mut host.bus, pc, Key::of_cpu(&cpu_j)).is_some(), "no block for {what}");
            let totals_j = run_jit(&mut cpu_j, &mut host, &mut jit, steps);
            assert_eq!(totals_i, totals_j, "cycles and steps differ for {what}");
            assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "CPU state differs for {what}");
        }
    }
}

/// Data area of the memory differential test, in a 1 MiB chunk without code.
const MEM_DATA: u32 = 0x0020_0000;
/// A page in the chunk of the test code that holds no code: stores there take the code-page check
/// and stay inline.
const MEM_CODED: u32 = 0x0018_0000;
/// A page whose block is compiled before every run: stores there run on the helper.
const MEM_VICTIM: u32 = 0x0019_0000;
/// Where the victim block starts, past every address the test's stores reach in its page.
const MEM_VICTIM_CODE: u32 = MEM_VICTIM + 0xF00;
/// The exception handler (VBR + 0x100 holds a branch to itself).
const MEM_VBR: u32 = 0x0017_0000;

/// A register value for the memory differential test: mostly a base address (aligned or not) in
/// clean RAM, a P1/P2/P3 alias of it, outside the RAM bank (the bus mirrors it there), the code
/// chunk's code-free page, the compiled victim page or the store queue (P4), and otherwise an edge
/// value of the integer test (whose sums with the bases stay clear of the test code).
fn mem_value(rng: &mut Rng) -> u32 {
    let word = |rng: &mut Rng, base: u32| base + 4 * rng.below(0x100) as u32;
    match rng.below(16) {
        0..=3 => word(rng, MEM_DATA),
        4 => word(rng, MEM_DATA) + 1 + rng.below(3) as u32,
        5 => word(rng, MEM_DATA) | [0x8000_0000, 0xA000_0000, 0xC000_0000][rng.below(3) as usize],
        6 => word(rng, MEM_DATA) + 0x0100_0000,
        7 => word(rng, MEM_CODED),
        8 => word(rng, MEM_CODED) + 2 * rng.below(2) as u32 + 1,
        9 => word(rng, MEM_VICTIM),
        10 => word(rng, 0xE000_0000),
        _ => INT_EDGES[rng.below(INT_EDGES.len() as u64) as usize],
    }
}

/// A random state for the memory differential test: as `random_int_state`, with registers and GBR
/// from [`mem_value`] and the exception vector at [`MEM_VBR`].
fn random_mem_state(rng: &mut Rng, pc: u32) -> Cpu {
    let mut cpu = random_int_state(rng, pc);
    for r in &mut cpu.r {
        *r = mem_value(rng);
    }
    cpu.gbr = mem_value(rng);
    cpu.vbr = MEM_VBR;
    cpu
}

/// Where an instruction sits in the memory differential test: the contexts of the integer test, and
/// the slot of BRAF Rn (with Rn the instruction's own n field).
fn mem_contexts(raw: u16) -> [(Vec<u16>, u64); 6] {
    let braf = 0x0023 | (raw & 0x0F00);
    let [alone, bsr, bt_s, jsr, rts] = int_contexts(raw);
    [alone, bsr, bt_s, jsr, rts, (vec![braf, raw, 0xAFFE, NOP], 1)]
}

/// The instruction words the memory differential test runs for each memory instruction the hand
/// backend lowers: up to `same` words whose n and m fields are equal and `extra` others, at random.
fn mem_samples(rng: &mut Rng, same: usize, extra: usize) -> Vec<u16> {
    use sh4::decode::{Op, decode};

    use crate::inline::{is_int_mem, is_priv_mem};

    let mode = crate::inline::Mode::of(Key::of(sr::MD, 0));
    let mut by_op: Vec<(Op, Vec<u16>)> = Vec::new();
    for raw in 0..=u16::MAX {
        let op = decode(raw);
        if !(is_int_mem(op) || is_priv_mem(op)) || !crate::hand::lowered(op, mode) {
            continue;
        }
        match by_op.iter_mut().find(|(o, _)| *o == op) {
            Some((_, raws)) => raws.push(raw),
            None => by_op.push((op, vec![raw])),
        }
    }
    let mut out = Vec::new();
    for (_, raws) in by_op {
        let (mut eq, mut other): (Vec<u16>, Vec<u16>) = raws.into_iter().partition(|r| (r >> 8) & 15 == (r >> 4) & 15);
        for (pool, k) in [(&mut eq, same), (&mut other, extra)] {
            for _ in 0..k.min(pool.len()) {
                let i = rng.below(pool.len() as u64) as usize;
                out.push(pool.swap_remove(i));
            }
        }
    }
    out
}

/// Every memory instruction the hand backend lowers, alone and in each kind of delay slot, on random
/// states whose registers and GBR point into clean RAM, its aliases, outside the RAM bank, a code
/// chunk's free page, a compiled page and the store queue, aligned or not: hits run inline, and
/// misses (outside RAM, misaligned, a store to compiled code, P4) run the whole step on the helper
/// from the state before it. After each run the whole CPU state, cycles and steps equal the
/// interpreter's, as do the bytes the interpreter wrote and the data area; at the end all of RAM.
#[test]
fn hand_memory_ops_match_interpreter_on_random_states() {
    let mut rng = Rng(0x3E30_5EED_0B5E_55ED);
    let raws = mem_samples(&mut rng, 16, 16);
    let jit = mem_differential(&raws, &mut rng, 8, |rng, pc, _| random_mem_state(rng, pc));
    assert!(jit.stats.invalidated > 0, "no store reached compiled code");
}

/// Run each of `raws` in each of [`mem_contexts`] on the hand backend from `states` start states
/// that `state(rng, pc, k)` gives (`k` counts the states of a place), and compare each run with
/// the interpreter's: the whole CPU state, cycles and steps, the bytes the interpreter wrote and the
/// data area; at the end all of RAM. The RAM holds random data at the bases [`mem_value`] uses, the
/// compiled victim page and the exception handler. Returns the JIT.
fn mem_differential(raws: &[u16], rng: &mut Rng, states: usize, state: impl Fn(&mut Rng, u32, usize) -> Cpu) -> Jit {
    const BASE: u32 = 0x0010_0000;
    let mut bus_i = TestBus::new();
    let mut host = TestHost { bus: TestBus::new(), advances: Vec::new() };
    let mut jit = Jit::with_backend(Backend::Hand).expect("hand backend");
    jit.set_region_hot(0);
    let data: Vec<u8> = (0..0x4000).map(|_| rng.next() as u8).collect();
    for bus in [&mut bus_i, &mut host.bus] {
        for base in [MEM_DATA, MEM_CODED, MEM_VICTIM, 0, 0x00FF_C000] {
            let at = TestBus::idx(base);
            bus.mem[at..at + data.len()].copy_from_slice(&data);
        }
        bus.load(MEM_VICTIM_CODE, &[0xAFFE, NOP]);
        bus.load(MEM_VBR + 0x100, &[0xAFFE, NOP]);
    }
    let mut places = Vec::new();
    for (i, &raw) in raws.iter().enumerate() {
        for (c, (code, steps)) in mem_contexts(raw).into_iter().enumerate() {
            let pc = BASE + 16 * (6 * i + c) as u32;
            bus_i.load(pc, &code);
            host.bus.load(pc, &code);
            places.push((raw, c, pc, steps));
        }
    }
    assert!(BASE + 16 * places.len() as u32 <= MEM_VBR, "the test code overlaps its data");
    for &(raw, c, pc, steps) in &places {
        for k in 0..states {
            let start = state(rng, pc, k);
            let what = format!("{raw:04x} ({:?}) in context {c}, state {k}: {start:?}", sh4::decode::decode(raw));
            // The victim page holds compiled code again (a store there invalidated it).
            let victim = jit.lookup(&mut host.bus, MEM_VICTIM_CODE, Key::of_cpu(&start));
            assert!(victim.is_some(), "no victim block");
            bus_i.log = Some(Vec::new());
            let mut cpu_i = start.clone();
            let totals_i = run_interpreter(&mut cpu_i, &mut bus_i, steps);
            let mut cpu_j = start;
            assert!(jit.lookup(&mut host.bus, pc, Key::of_cpu(&cpu_j)).is_some(), "no block for {what}");
            let totals_j = run_jit(&mut cpu_j, &mut host, &mut jit, steps);
            assert_eq!(totals_i, totals_j, "cycles and steps differ for {what}");
            assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "CPU state differs for {what}");
            for a in bus_i.log.take().unwrap_or_default() {
                let at = TestBus::idx(a & !3);
                assert_eq!(bus_i.mem[at..at + 4], host.bus.mem[at..at + 4], "RAM at {a:#x} differs for {what}");
            }
            let at = TestBus::idx(MEM_DATA);
            assert!(bus_i.mem[at..at + 0x1400] == host.bus.mem[at..at + 0x1400], "data area differs for {what}");
        }
    }
    assert!(bus_i.mem == host.bus.mem, "RAM differs at the end");
    assert!(jit.stats.compiled > 0, "no block was compiled");
    assert_hand_compiled_everything(&jit);
    jit
}

/// A memory slot whose access misses (misaligned, outside RAM or a store to compiled code) runs the
/// whole branch step on the helper from its start: `cpu.pc` is still the branch's and PR the old
/// one, though the branch's target and PR are emitted before the slot's access. Each step plan is
/// inline; the hits run inline. It runs on the hand backend whatever `SH4_JIT_BACKEND` says.
#[test]
fn hand_delay_slot_memory_miss_runs_the_whole_step_on_the_helper() {
    use crate::hand::lower::hand_plan;
    use crate::inline::Plan;

    // Each branch goes to 0x10020, with r3 its register operand.
    let branches: [(u16, &str, u32); 5] = [
        (0xB00E, "bsr", 0),
        (0x430B, "jsr @r3", 0x0001_0020),
        (0x0303, "bsrf r3", 0x1C),
        (0x0323, "braf r3", 0x1C),
        (RTS, "rts", 0),
    ];
    let slots: [(u16, &str); 6] = [
        (0x6542, "mov.l @r4,r5"),
        (0x6446, "mov.l @r4+,r4"),
        (0x2452, "mov.l r5,@r4"),
        (0x4426, "lds.l @r4+,pr"),
        (0x4422, "sts.l pr,@-r4"),
        (0x8144, "mov.w r0,@(8,r4)"),
    ];
    // r4: RAM, misaligned, outside the RAM bank, the code page itself (a store there misses).
    let bases = [0x0020_0100u32, 0x0020_0101, 0x0120_0100, 0x0001_0040];
    for (br, bname, r3) in branches {
        for (slot, sname) in slots {
            let step = crate::StepInfo { pc: 0x0001_0000, raw: br, slot, delayed: true };
            let key = Key::of(sr::MD, 0);
            assert!(
                matches!(hand_plan(step, key), Some(Plan::Branch { slot: Some(_), .. })),
                "{bname} with {sname} is not inline"
            );
            for r4 in bases {
                let handler = vec![0xAFFE, NOP];
                let code = vec![br, slot, 0xAFFE, NOP];
                let (cpu, _) = compare_on(
                    Backend::Hand,
                    &[(0x1_0000, code), (0x100, handler), (0x1_0020, vec![0xAFFE, NOP])],
                    |cpu, bus| {
                        cpu.r[0] = 0x1234_5678;
                        cpu.r[3] = r3;
                        cpu.r[4] = r4;
                        cpu.r[5] = 0xCAFE_F00D;
                        cpu.pr = 0x0001_0020;
                        bus.load(0x0020_0100, &[0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666]);
                    },
                    40,
                );
                assert!(cpu.retired > 0, "{bname} with {sname}, r4 = {r4:#x}");
            }
        }
    }
}

/// Literal-pool loads (MOV.L and MOV.W @(disp,PC)) in a loop that becomes a region read the pool's
/// values folded into the code, and a store into the pool's page drops the region, so the next pass
/// reads the new value.
#[test]
fn literal_pool_loads_in_regions_match_interpreter() {
    let code = vec![
        0xD105, // mov.l @(20,pc),r1     0x10000 -> 0x10018
        0x9209, // mov.w @(18,pc),r2     0x10002 -> 0x10018 (low half)
        0x9309, // mov.w @(18,pc),r3     0x10004 -> 0x1001A (high half)
        0x301C, // add r1,r0             0x10006
        0x4710, // dt r7                 0x10008
        0x8BF9, // bf 0x10000            0x1000A
        0x2852, // mov.l r5,@r8          0x1000C (r8 = 0x10018: rewrites the pool)
        0xAFF7, // bra 0x10000           0x1000E
        0xE704, // mov #4,r7 (slot)      0x10010
        NOP,    //                       0x10012
        NOP,    //                       0x10014
        NOP,    //                       0x10016
        0x4321, // pool: 0x8765_4321     0x10018 (little-endian: the low half first)
        0x8765, //                       0x1001A
    ];
    for backend in [Backend::Cranelift, Backend::Hand] {
        let (cpu_i, bus_i, totals_i) = interpret_with(&[(0x1_0000, code.clone())], 400, set_pool_regs);
        let (mut cpu_j, bus_j) = start_state(&[(0x1_0000, code.clone())], &set_pool_regs);
        let mut host = TestHost { bus: bus_j, advances: Vec::new() };
        let mut jit = Jit::with_backend(backend).expect("JIT");
        jit.set_region_hot(TEST_REGION_HOT);
        let totals_j = run_jit(&mut cpu_j, &mut host, &mut jit, 400);
        assert_eq!(totals_i, totals_j, "{backend:?}");
        assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "{backend:?}");
        assert!(bus_i.mem == host.bus.mem, "{backend:?}: RAM differs");
        assert!(jit.stats.regions_formed > 0, "{backend:?}: no region");
    }
}

/// A region folds its literal-pool loads into constants, as `inline.rs`'s `set_pool` does: once the
/// loop runs as a region, a change to the pool word that bypasses the code-page protocol (so the
/// region is not dropped) is not seen, and the loads still give the values read at compile time.
/// The hand backend folds exactly where Cranelift does.
#[test]
fn literal_pool_loads_in_regions_read_the_folded_constant() {
    let code = vec![
        0xD105, // mov.l @(20,pc),r1     0x10000 -> 0x10018
        0x920A, // mov.w @(20,pc),r2     0x10002 -> 0x1001A (the high half: negative)
        0x4710, // dt r7                 0x10004
        0x8BFB, // bf 0x10000            0x10006
        0xAFFE, // bra self              0x10008
        NOP,    // slot                  0x1000A
        NOP,    //                       0x1000C
        NOP,    //                       0x1000E
        NOP,    //                       0x10010
        NOP,    //                       0x10012
        NOP,    //                       0x10014
        NOP,    //                       0x10016
        0x4321, // pool: 0x8765_4321     0x10018 (little-endian: the low half first)
        0x8765, //                       0x1001A
    ];
    for backend in [Backend::Cranelift, Backend::Hand] {
        let (mut cpu, bus) = start_state(&[(0x1_0000, code.clone())], &|cpu: &mut Cpu, _: &mut TestBus| {
            cpu.r[7] = 100_000;
        });
        let mut host = TestHost { bus, advances: Vec::new() };
        let mut jit = Jit::with_backend(backend).expect("JIT");
        jit.set_region_hot(TEST_REGION_HOT);
        run_jit(&mut cpu, &mut host, &mut jit, 400);
        assert_eq!(cpu.pc, 0x1_0000, "{backend:?}: not at the loop head");
        // Behind the JIT's back: no write is noted, so the code page stays clean and the region stays.
        host.bus.mem[0x1_0018..0x1_001C].copy_from_slice(&0x1111_2222u32.to_le_bytes());
        cpu.r[1] = 0;
        cpu.r[2] = 0;
        // A pass of the loop in compiled code only: `run_jit` would interpret a tail shorter than the
        // region's head, which reads the pool from memory.
        let id = jit.lookup(&mut host.bus, cpu.pc, Key::of_cpu(&cpu)).expect("compiled loop");
        assert!(jit.entries[id.0 as usize].as_ref().expect("live entry").region, "{backend:?}: no region");
        let chain = Chain { cycle_limit: u64::MAX, step_limit: 8 + crate::discover::MAX_BLOCK_STEPS as u64 };
        let out = jit.run(id, &mut cpu, &mut host, Start { cycles: 0, steps: 0 }, chain);
        assert!(out.steps >= 4, "{backend:?}: the region ran {} steps, not a pass of the loop", out.steps);
        assert_eq!((cpu.r[1], cpu.r[2]), (0x8765_4321, 0xFFFF_8765), "{backend:?}: the pool loads were not folded");
    }
}

fn set_pool_regs(cpu: &mut Cpu, _bus: &mut TestBus) {
    cpu.r[5] = 0x0102_0304;
    cpu.r[7] = 4;
    cpu.r[8] = 0x0001_0018;
}

/// The interpreter's run of `program` from `start_state` with `setup`.
fn interpret_with(
    program: &[(u32, Vec<u16>)],
    steps: u64,
    setup: impl Fn(&mut Cpu, &mut TestBus),
) -> (Cpu, TestBus, Totals) {
    let (mut cpu, mut bus) = start_state(program, &setup);
    let totals = run_interpreter(&mut cpu, &mut bus, steps);
    (cpu, bus, totals)
}

/// FTRC on the hand backend gives the interpreter's values on both hosts: a NaN (quiet or
/// signalling, either sign) gives `0x8000_0000`, the infinities and every value outside the i32 range
/// saturate, and fractions truncate toward zero, with `FPSCR.DN` set and clear. `FR3` is pinned on
/// both hosts, `FR13` is a memory home on x86-64.
#[test]
fn ftrc_saturates_and_maps_nan_on_both_arches() {
    use sh4::cpu::fpscr;

    use crate::hand::lower::hand_plan;
    use crate::inline::Plan;

    // (FR bits, FPUL after FTRC).
    const CASES: [(u32, u32); 18] = [
        (0x7FC0_0000, 0x8000_0000), // quiet NaN
        (0xFFC1_2345, 0x8000_0000), // negative quiet NaN with a payload
        (0x7F80_0001, 0x8000_0000), // signalling NaN
        (0xFFA0_0F0F, 0x8000_0000), // negative signalling NaN
        (0x7F80_0000, 0x7FFF_FFFF), // +inf
        (0xFF80_0000, 0x8000_0000), // -inf
        (0x4F00_0000, 0x7FFF_FFFF), // 2^31
        (0x4EFF_FFFF, 0x7FFF_FF80), // the largest f32 below 2^31
        (0xCF00_0000, 0x8000_0000), // -2^31, in range
        (0xCF00_0001, 0x8000_0000), // the f32 next below -2^31, out of range
        (0x7F7F_FFFF, 0x7FFF_FFFF), // the largest finite f32
        (0xFF7F_FFFF, 0x8000_0000), // its negative
        (0x3F00_0000, 0),           // 0.5
        (0xBF00_0000, 0),           // -0.5
        (0x3FC0_0000, 1),           // 1.5
        (0xBFC0_0000, 0xFFFF_FFFF), // -1.5
        (0x0000_0001, 0),           // the smallest denormal
        (0x8000_0000, 0),           // -0.0
    ];
    // FTRC FR3,FPUL; STS FPUL,R5; FTRC FR13,FPUL; STS FPUL,R6.
    let code = vec![0xF33D, 0x055A, 0xFD3D, 0x065A, 0xAFFE, NOP];
    for dn in [0, fpscr::DN] {
        for raw in [0xF33D, 0xFD3D] {
            let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: false, slot: 0 };
            assert!(matches!(hand_plan(step, Key::of(sr::MD, dn)), Some(Plan::Simple(_))), "{raw:04x} is not inline");
        }
        for (i, &(x, want_x)) in CASES.iter().enumerate() {
            let (y, want_y) = CASES[(i + 7) % CASES.len()];
            let (cpu, _) = compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, _| {
                    cpu.fpscr = dn;
                    cpu.fr[0][3] = x;
                    cpu.fr[0][13] = y;
                },
                5,
            );
            assert_eq!((cpu.r[5], cpu.r[6]), (want_x, want_y), "FTRC of {x:#010x} and {y:#010x}, DN {dn:#x}");
        }
    }
}

/// FMAC rounds twice, as the interpreter does: the f64 product and sum, then f32. With `FR0` =
/// 2^-12 (1 + 2^-23) and `FRm` = 2^-12 (1 - 2^-23), the exact `FR0 * FRm + FRn` for `FRn` = 1 +
/// 2^-23 lies just below the midpoint 1 + 3 * 2^-24 of two f32 values: the f64 sum rounds onto the
/// midpoint, which rounds to even (1 + 2^-22), while an f32 fused multiply-add (one rounding)
/// gives 1 + 2^-23, so an f32 FMA in the emitted code fails this test. An f64 FMA (one rounding of
/// the sum in f64, then f32) gives the same bits as the unfused sum here and passes it: on arm64
/// `hand::region::tests::emitted_fp_code_has_no_fused_multiply_add` rules every FMA form out by
/// scanning the code. `FR1` and `FR2` are pinned on both hosts, `FR13` and `FR14` are memory homes
/// on x86-64; both banks, DN set and clear.
#[test]
fn fmac_rounds_twice_unlike_an_f32_fused_multiply_add() {
    use sh4::cpu::fpscr;

    use crate::hand::lower::hand_plan;
    use crate::inline::Plan;

    let (a, b, c) = (0x3980_0001u32, 0x397F_FFFEu32, 0x3F80_0001u32);
    let (fa, fb, fc) = (f32::from_bits(a), f32::from_bits(b), f32::from_bits(c));
    let fused = fa.mul_add(fb, fc).to_bits();
    let twice = ((f64::from(fa) * f64::from(fb) + f64::from(fc)) as f32).to_bits();
    assert_eq!((fused, twice), (0x3F80_0001, 0x3F80_0002), "the operands do not tell a fused result apart");
    // FMAC FR0,FR1,FR2; FMAC FR0,FR13,FR14.
    let code = vec![0xF21E, 0xFEDE, 0xAFFE, NOP];
    for bank in 0..2usize {
        for dn in [0, fpscr::DN] {
            let f = dn | (bank as u32) << 21;
            for raw in [0xF21E, 0xFEDE] {
                let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: false, slot: 0 };
                assert!(
                    matches!(hand_plan(step, Key::of(sr::MD, f)), Some(Plan::Simple(_))),
                    "{raw:04x} is not inline"
                );
            }
            let (cpu, _) = compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, _| {
                    cpu.fpscr = f;
                    for (i, r) in cpu.fr[bank ^ 1].iter_mut().enumerate() {
                        *r = 0x7F80_0001 + i as u32;
                    }
                    let fr = &mut cpu.fr[bank];
                    (fr[0], fr[1], fr[2], fr[13], fr[14]) = (a, b, c, b, c);
                },
                3,
            );
            assert_eq!((cpu.fr[bank][2], cpu.fr[bank][14]), (twice, twice), "bank {bank}, DN {dn:#x}");
        }
    }
}

/// Every pair of [`FP_EDGES`] through FADD, FSUB, FMUL, FDIV and FMAC (with accumulators from the same
/// list), DN set and clear: which NaN comes out, its payload, signed zeros and denormals are the
/// interpreter's. On x86-64 the hand-written backend leaves the choice of FADD's and FMUL's NaN to
/// the CPU. `FR1` to `FR11` are pinned on both hosts, `FR12` to `FR15` are memory homes on x86-64.
#[test]
fn fp_arithmetic_matches_interpreter_for_every_pair_of_edge_values() {
    let op = |low: u16, n: u16, m: u16| 0xF000 | n << 8 | m << 4 | low;
    let (add, sub, mul, div, mac) = (0u16, 1u16, 2u16, 3u16, 0xEu16);
    let mut code = vec![op(add, 2, 1), op(sub, 3, 1), op(mul, 4, 1), op(div, 15, 1), op(add, 13, 12)];
    code.extend((5..12).map(|n| op(mac, n, 1)));
    code.extend([op(mac, 14, 12), 0xAFFE, NOP]);
    let steps = code.len() as u64;
    let program = [(0x0001_0000, code)];
    for dn in [0, sh4::cpu::fpscr::DN] {
        for (i, &x) in FP_EDGES.iter().enumerate() {
            for (j, &y) in FP_EDGES.iter().enumerate() {
                let setup = |cpu: &mut Cpu, _: &mut TestBus| {
                    cpu.fpscr = dn;
                    let fr = &mut cpu.fr[0];
                    for n in [0, 2, 3, 4, 13, 15] {
                        fr[n] = x;
                    }
                    (fr[1], fr[12]) = (y, y);
                    for (k, n) in [5, 6, 7, 8, 9, 10, 11, 14].into_iter().enumerate() {
                        fr[n] = FP_EDGES[(i + 5 * j + 4 * k) % FP_EDGES.len()];
                    }
                };
                compare_on(Backend::Hand, &program, setup, steps);
            }
        }
    }
}

/// FIPR of every pair of vectors, their elements from [`FP_EDGES`] in many combinations, DN set and
/// clear, in both banks: which NaN comes out, signed zeros and denormals are the interpreter's.
#[test]
fn fipr_matches_interpreter_for_edge_values() {
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for pair in 0..16u16 {
        // fipr fvm,fvn; bra (itself); nop.
        let program = [(0x0001_0000, vec![0xF0ED | pair << 8, 0xAFFE, NOP])];
        for start in [0, sh4::cpu::fpscr::DN, sh4::cpu::fpscr::FR, sh4::cpu::fpscr::DN | sh4::cpu::fpscr::FR] {
            for case in 0..60 {
                // Mostly plain numbers in the later cases, so that a sum gets far before it meets an edge.
                let fr: [[u32; 16]; 2] = std::array::from_fn(|_| {
                    std::array::from_fn(|_| {
                        let v = next();
                        if case < 20 || v % 8 == 0 {
                            FP_EDGES[(v >> 8) as usize % FP_EDGES.len()]
                        } else {
                            ((v >> 40) as f32 / 1e6 - 8.0).to_bits()
                        }
                    })
                });
                for backend in [Backend::Hand, Backend::Cranelift] {
                    // A Cranelift build takes long: a few cases.
                    if backend == Backend::Hand || pair % 5 == 1 && case % 30 == 0 {
                        compare_on(
                            backend,
                            &program,
                            |cpu, _| {
                                cpu.fpscr = start;
                                cpu.fr = fr;
                            },
                            3,
                        );
                    }
                }
            }
        }
    }
}

/// FR and XF banks full of signalling NaNs, denormals, signed zeros and infinities; an inline FRCHG
/// between inline FADDs of one unit, so the pinned registers go to their bank and the other bank
/// comes in mid-unit (and the x86-64 memory homes move to the other row); then 64-bit FMOVs
/// between DR and XD registers, FRCHG back, and FADD and FMOV in the first bank. The final state
/// equals the interpreter's bit for bit, from either bank, with DN set and clear.
#[test]
fn frchg_swaps_pinned_banks_bit_exact() {
    use sh4::cpu::fpscr;
    use sh4::decode::{Op, decode};

    use crate::hand::lower::hand_plan;

    let code = vec![
        0xF120, // fadd fr2,fr1
        0xFBFD, // frchg
        0xFDE0, // fadd fr14,fr13
        0xF3FD, // fschg
        0xF43C, // fmov xd2,dr4
        0xF96C, // fmov dr6,xd8
        0xFFBC, // fmov xd10,xd14
        0xF3FD, // fschg
        0xFBFD, // frchg
        0xFCD0, // fadd fr13,fr12
        0xF56C, // fmov fr6,fr5
        0xAFFE, // bra (itself)
        NOP,
    ];
    for bank in 0..2u32 {
        for dn in [0, fpscr::DN] {
            let start = dn | bank << 21;
            // Every step, FRCHG and FSCHG too, is inline under the key it runs in.
            let mut f = start;
            for &raw in &code[..11] {
                let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: false, slot: 0 };
                assert!(hand_plan(step, Key::of(sr::MD, f)).is_some(), "{:?} is not inline", decode(raw));
                match decode(raw) {
                    Op::Frchg => f ^= fpscr::FR,
                    Op::Fschg => f ^= fpscr::SZ,
                    _ => {}
                }
            }
            compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, _| {
                    cpu.fpscr = start;
                    pair_test_fr(cpu);
                },
                12,
            );
        }
    }
}

/// LDS Rm,FPSCR and LDS.L @Rm+,FPSCR inline, selecting the other FR bank (with SZ, DN or PR as well,
/// or nothing new): the pinned registers go to the bank they came from before the write, and the
/// next block (under the new key) works in the new bank.
#[test]
fn lds_fpscr_inline_switches_the_pinned_bank() {
    use sh4::cpu::fpscr::{DN, FR, PR, SZ};

    use crate::hand::lower::hand_plan;
    use crate::inline::Plan;

    let code = vec![
        0xF120, // fadd fr2,fr1
        0x436A, // lds r3,fpscr (ends the block)
        0xF540, // fadd fr4,fr5
        0xFCD0, // fadd fr13,fr12
        0x4466, // lds.l @r4+,fpscr (ends the block)
        0xF120, // fadd fr2,fr1
        0x066A, // sts fpscr,r6
        0xAFFE, // bra (itself)
        NOP,
    ];
    for start in [0, FR, DN | FR, SZ] {
        for flip in [FR, FR | SZ, FR | DN, 0, FR | PR] {
            let r3 = start ^ flip | 0xFFC0_0000;
            let loaded = r3 & sh4::cpu::fpscr::VALID;
            let back = (start ^ FR) | 0x8000_0000;
            let lds = crate::StepInfo { pc: 0x0001_0002, raw: 0x436A, delayed: false, slot: 0 };
            assert!(matches!(hand_plan(lds, Key::of(sr::MD, start)), Some(Plan::Simple(_))), "LDS is not inline");
            let lds_l = crate::StepInfo { pc: 0x0001_0008, raw: 0x4466, delayed: false, slot: 0 };
            assert!(matches!(hand_plan(lds_l, Key::of(sr::MD, loaded)), Some(Plan::Simple(_))), "LDS.L is not inline");
            let (cpu, _) = compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, bus| {
                    cpu.fpscr = start;
                    pair_test_fr(cpu);
                    cpu.r[3] = r3;
                    cpu.r[4] = 0x0020_0100;
                    bus.write32(0x0020_0100, back);
                },
                8,
            );
            assert_eq!(cpu.r[6], back & sh4::cpu::fpscr::VALID, "start {start:#x}, flip {flip:#x}");
        }
    }
}

/// FR bit patterns the FPU differential test favours: signed zeros, denormals, the smallest and
/// largest normals, infinities, signalling and quiet NaNs with payloads, small exact values, FTRC's
/// range edges, the FMAC operands that round differently in one step and in two, and values that
/// are inexact in f32.
const FP_EDGES: [u32; 34] = [
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x8000_0001,
    0x007F_FFFF,
    0x807F_FFFF,
    0x0040_0000,
    0x0080_0000,
    0x8080_0000,
    0x7F7F_FFFF,
    0xFF7F_FFFF,
    0x7F80_0000,
    0xFF80_0000,
    0x7F80_0001,
    0xFFA0_0F0F,
    0x7FBF_FFFF,
    0x7FC0_0000,
    0xFFC0_0000,
    0x7FC1_2345,
    0xFFFF_FFFF,
    0x3F80_0000,
    0xBF80_0000,
    0x3F00_0000,
    0xBF00_0000,
    0x3FC0_0000,
    0x4F00_0000,
    0xCF00_0000,
    0x4EFF_FFFF,
    0xCF00_0001,
    0x3980_0001,
    0x397F_FFFE,
    0x3F80_0001,
    0x3DCC_CCCD,
    0x3EAA_AAAB,
];

/// FPUL values FLOAT rounds (above 2^24) or saturates the range of.
const FPUL_EDGES: [u32; 6] = [0x0100_0001, 0x0100_0003, 0xFEFF_FFFF, 0x7FFF_FFC0, 0x7FFF_FFFF, 0x8000_0001];

fn fp_value(rng: &mut Rng) -> u32 {
    if rng.below(2) == 0 { FP_EDGES[rng.below(FP_EDGES.len() as u64) as usize] } else { special_f32(rng) }
}

/// A start state of the FPU differential test: the memory test's registers (so the FMOV family's
/// addresses hit and miss RAM), both FR banks from [`fp_value`], FPUL an FP pattern, an integer edge
/// or a value FLOAT rounds, FPSCR.RM random, and FPSCR.SZ, FR and DN from `k`: states 0 to 7 are the
/// eight combinations, the ones after them random with PR set (state 8) or SR.FD set (state 9),
/// whose FPU steps run on the helper.
fn random_fpu_state(rng: &mut Rng, pc: u32, k: usize) -> Cpu {
    use sh4::cpu::fpscr::{DN, FR, PR, SZ};

    let mut cpu = random_mem_state(rng, pc);
    for bank in &mut cpu.fr {
        for r in bank.iter_mut() {
            *r = fp_value(rng);
        }
    }
    cpu.fpul = match rng.below(3) {
        0 => int_value(rng),
        1 => FPUL_EDGES[rng.below(FPUL_EDGES.len() as u64) as usize],
        _ => fp_value(rng),
    };
    let modes = if k < 8 { k as u32 } else { rng.below(8) as u32 };
    let bit = |b: u32, f: u32| if modes & b != 0 { f } else { 0 };
    cpu.fpscr = bit(1, SZ) | bit(2, FR) | bit(4, DN) | rng.below(2) as u32;
    match k {
        8 => cpu.fpscr |= PR,
        9 => cpu.sr |= sr::FD,
        _ => {}
    }
    cpu
}

/// The instruction words the FPU differential test runs for each FPU instruction the hand backend
/// lowers (the ones it no longer lowers with SR.FD set): up to `same` words whose n and m fields are
/// equal and `extra` others, at random.
fn fpu_samples(rng: &mut Rng, same: usize, extra: usize) -> Vec<u16> {
    use sh4::decode::{Op, decode};

    let mode = crate::inline::Mode::of(Key::of(sr::MD, 0));
    let disabled = crate::inline::Mode::of(Key::of(sr::MD | sr::FD, 0));
    let mut by_op: Vec<(Op, Vec<u16>)> = Vec::new();
    for raw in 0..=u16::MAX {
        let op = decode(raw);
        if !crate::hand::lowered(op, mode) || crate::hand::lowered(op, disabled) {
            continue;
        }
        match by_op.iter_mut().find(|(o, _)| *o == op) {
            Some((_, raws)) => raws.push(raw),
            None => by_op.push((op, vec![raw])),
        }
    }
    let mut out = Vec::new();
    for (_, raws) in by_op {
        let (mut eq, mut other): (Vec<u16>, Vec<u16>) = raws.into_iter().partition(|r| (r >> 8) & 15 == (r >> 4) & 15);
        for (pool, k) in [(&mut eq, same), (&mut other, extra)] {
            for _ in 0..k.min(pool.len()) {
                let i = rng.below(pool.len() as u64) as usize;
                out.push(pool.swap_remove(i));
            }
        }
    }
    out
}

/// Every FPU instruction the hand backend lowers (FRCHG and FSCHG too, which `plan` never inlines
/// in a delay slot), alone and in each kind of delay slot, in each of the FPSCR modes it is inline
/// in (SZ, FR and DN, with RM random, which the interpreter ignores), with PR set (where only
/// LDS/STS FPSCR, LDS.L/STS.L FPSCR and FPUL, FRCHG and FSCHG are inline) and with SR.FD set
/// (none), on FR banks of adversarial bit patterns (signalling and quiet NaNs with payloads, signed
/// zeros, denormals, infinities, values that round differently in f32 and f64) and the memory
/// test's registers: after each run the whole CPU state, cycles, steps and
/// RAM equal the interpreter's. On x86-64 the n and m fields reach both the pinned and the memory
/// homes of FR.
#[test]
fn hand_fpu_ops_match_interpreter_on_adversarial_states() {
    use sh4::cpu::fpscr::{DN, FR, SZ};

    use crate::hand::lower::hand_plan;

    let mut rng = Rng(0xF0F0_5EED_ADD5_0001);
    let raws = fpu_samples(&mut rng, 4, 8);
    let ops: std::collections::BTreeSet<String> =
        raws.iter().map(|&r| format!("{:?}", sh4::decode::decode(r))).collect();
    assert_eq!(ops.len(), 32 + usize::from(cfg!(target_arch = "x86_64")), "FPU instructions sampled: {ops:?}");
    for &raw in &raws {
        for modes in 0..8u32 {
            let f = [SZ, FR, DN].iter().enumerate().fold(0, |f, (i, &b)| if modes & 1 << i != 0 { f | b } else { f });
            let step = crate::StepInfo { pc: 0x0001_0000, raw, delayed: false, slot: 0 };
            assert!(hand_plan(step, Key::of(sr::MD, f)).is_some(), "{raw:04x} is not inline with FPSCR {f:#x}");
        }
    }
    mem_differential(&raws, &mut rng, 10, random_fpu_state);
}

/// The steps of `code` from its start, each with the key it runs under from `fpscr` (FRCHG and
/// FSCHG toggle it, as `codegen::key_after` does), all inline on the hand backend.
fn assert_hand_inline(code: &[u16], fpscr: u32) {
    use sh4::decode::{Op, decode};

    use crate::hand::lower::hand_plan;

    let mut f = fpscr;
    for (i, &raw) in code.iter().enumerate() {
        let step = crate::StepInfo { pc: 0x0001_0000 + 2 * i as u32, raw, delayed: false, slot: 0 };
        assert!(hand_plan(step, Key::of(sr::MD, f)).is_some(), "{:?} is not inline with FPSCR {f:#x}", decode(raw));
        match decode(raw) {
            Op::Frchg => f ^= sh4::cpu::fpscr::FR,
            Op::Fschg => f ^= sh4::cpu::fpscr::SZ,
            _ => {}
        }
    }
}

/// An inline FRCHG and FSCHG in the middle of one unit, followed by FADD and FMUL on FR12..FR15 (the
/// x86-64 memory homes, whose row follows the key FRCHG toggles), and by the FMOV XD forms on
/// XF12..XF15 (register to register, and to and from memory): bit for bit the interpreter's state,
/// from either bank, with DN clear and set.
#[test]
fn inline_frchg_moves_the_high_fr_homes_within_a_unit() {
    use sh4::cpu::fpscr::{DN, FR};

    let code = vec![
        0xFFC0, // fadd fr12,fr15
        0xFBFD, // frchg
        0xFED0, // fadd fr13,fr14
        0xFCF2, // fmul fr15,fr12
        0xF3FD, // fschg
        0xFEDC, // fmov xd12,dr14
        0xFFCC, // fmov dr12,xd14
        0xFDFC, // fmov xd14,xd12
        0xF4DA, // fmov xd12,@r4
        0xFF58, // fmov @r5,xd14
        0xF3FD, // fschg
        0xFBFD, // frchg
        0xFFE0, // fadd fr14,fr15
        0xFDC2, // fmul fr12,fr13
        0xAFFE, // bra (itself)
        NOP,
    ];
    for start in [0, FR, DN, DN | FR] {
        assert_hand_inline(&code[..14], start);
        let (_, jit) = compare_on(
            Backend::Hand,
            &[(0x0001_0000, code.clone())],
            |cpu, bus| {
                cpu.fpscr = start;
                pair_test_fr(cpu);
                cpu.r[4] = 0x0020_0100;
                cpu.r[5] = 0x0020_0200;
                bus.write32(0x0020_0200, 0x7F80_0001);
                bus.write32(0x0020_0204, 0x0000_0003);
            },
            15,
        );
        assert!(jit.stats.compiled > 0);
    }
}

/// A loop that runs as a region with an odd number of inline FRCHGs per pass, so each pass runs in
/// the other bank (the loop head is two units, one per key), working on FR12..FR15 and through the
/// FMOV XD forms on XF12..XF15: bit for bit the interpreter's state, from either bank.
#[test]
fn inline_frchg_in_a_region_loop_matches_interpreter() {
    use sh4::cpu::fpscr::{DN, FR};

    let code = vec![
        0xFBFD, // frchg                0x10000
        0xFDC0, // fadd fr12,fr13       0x10002
        0xF3FD, // fschg                0x10004
        0xFCFC, // fmov xd14,dr12       0x10006
        0xFFDC, // fmov xd12,xd14       0x10008
        0xF3FD, // fschg                0x1000A
        0xFFE2, // fmul fr14,fr15       0x1000C
        0x4110, // dt r1                0x1000E
        0x8BF6, // bf 0x10000           0x10010
        0xAFFE, // bra (itself)         0x10012
        NOP,
    ];
    for start in [0, FR, DN | FR] {
        assert_hand_inline(&code[..8], start);
        assert_hand_inline(&code[..8], start ^ FR);
        let (cpu, jit) = compare_on(
            Backend::Hand,
            &[(0x0001_0000, code.clone())],
            |cpu, _| {
                cpu.fpscr = start;
                pair_test_fr(cpu);
                cpu.r[1] = 41;
            },
            41 * 9 + 2,
        );
        assert_eq!(cpu.r[1], 0);
        assert!(jit.stats.regions_formed > 0, "the loop did not run as a region");
    }
}

/// The length of the hand-written code of one unit of `code` at 0x10000 (privileged mode, FPSCR 0),
/// compiled with the test switch `switch` set to `on`.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn hand_unit_len(code: &[u16], switch: &'static std::thread::LocalKey<std::cell::Cell<bool>>, on: bool) -> usize {
    let key = Key::of(sr::MD, 0);
    let steps: Vec<crate::discover::StepInfo> = code
        .iter()
        .enumerate()
        .map(|(i, &raw)| crate::discover::StepInfo { pc: 0x0001_0000 + 2 * i as u32, raw, delayed: false, slot: 0 })
        .collect();
    let region = crate::region::Region::single(0x0001_0000, key, steps);
    switch.with(|s| s.set(on));
    let code = crate::hand::compile_region(&region, None, false, false);
    switch.with(|s| s.set(false));
    code.expect("the unit compiles").bytes.len()
}

/// Four loads off R15 at known offsets check RAM once for the whole range, as `inline.rs` does: the
/// hand code is shorter with the hoisting than without, and both match the interpreter, with R15 in
/// the middle of RAM and at the last word of the RAM bank, where the hoisted range check misses
/// (the first load is in RAM, the range is not) and the step runs on the helper. Four stores do the
/// same with the write map, also across a MiB into a page of compiled code.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn hand_hoists_ram_checks_like_cranelift() {
    use crate::hand::NO_HOIST;

    let code = vec![
        0x51F0, // mov.l @(0,r15),r1     0x10000
        0x52F1, // mov.l @(4,r15),r2     0x10002
        0x53F2, // mov.l @(8,r15),r3     0x10004
        0x54F3, // mov.l @(12,r15),r4    0x10006
        0x4710, // dt r7                 0x10008
        0x8BF9, // bf 0x10000            0x1000A
        0xAFFE, // bra (itself)          0x1000C
        NOP,
    ];
    let hoisted = hand_unit_len(&code[..6], &NO_HOIST, false);
    let plain = hand_unit_len(&code[..6], &NO_HOIST, true);
    assert!(hoisted < plain, "hoisted {hoisted} bytes, plain {plain}");
    for r15 in [0x0020_0100, 0x00FF_FFFC, 0x00FF_FFF0, 0x00FF_FFF4] {
        for no_hoist in [false, true] {
            NO_HOIST.with(|s| s.set(no_hoist));
            compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, bus| {
                    cpu.r[15] = r15;
                    cpu.r[7] = 20;
                    for i in 0..4u32 {
                        bus.write32(r15.wrapping_add(4 * i) & 0x00FF_FFFF, 0x1111_1111 * (i + 1));
                    }
                },
                200,
            );
            NO_HOIST.with(|s| s.set(false));
        }
    }
    // Four stores off R15, the loop at the start of the second MiB of RAM. From 0x000F_FFF8 the
    // range starts in a write-map chunk without code and ends on the loop's own page: the range check
    // misses, and the last two stores turn the four stores into `add #1,r5` for the next pass.
    let base = 0x0010_0000;
    let stores = vec![
        0x1F10, // mov.l r1,@(0,r15)
        0x1F21, // mov.l r2,@(4,r15)
        0x1F32, // mov.l r3,@(8,r15)
        0x1F43, // mov.l r4,@(12,r15)
        0x4710, // dt r7
        0x8BF9, // bf base
        0xAFFE, // bra (itself)
        NOP,
    ];
    for r15 in [0x0020_0100, 0x002F_FFF8, base - 8] {
        for no_hoist in [false, true] {
            NO_HOIST.with(|s| s.set(no_hoist));
            compare_on(
                Backend::Hand,
                &[(base, stores.clone())],
                |cpu, _| {
                    cpu.pc = base;
                    cpu.r[1] = 0x1111_1111;
                    cpu.r[2] = 0x2222_2222;
                    cpu.r[3] = 0x7501_7501;
                    cpu.r[4] = 0x7501_7501;
                    cpu.r[7] = 20;
                    cpu.r[15] = r15;
                },
                200,
            );
            NO_HOIST.with(|s| s.set(false));
        }
    }
}

/// The code-page part of a hoisted store range, in write chunk 0, which holds compiled code: four
/// stores off R15 on a page without code (the range check passes), on the page of the loop and the
/// function it calls (the check misses and the step runs on the helper), and from a clean page into
/// the function's page (only the last word's page holds code). The stores that reach the function
/// turn its two `add #1,r5` into `add #5,r5`, which the next calls must run. Both backends, the hand
/// one with and without the hoisting.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn hoisted_store_ranges_check_their_code_pages() {
    use crate::hand::NO_HOIST;

    let function = vec![
        0x7501, // add #1,r5             0x11000
        0x7501, // add #1,r5             0x11002
        0x000B, // rts                   0x11004
        NOP,
    ];
    let caller = vec![
        0x480B, // jsr @r8               0x11100
        NOP,    // slot                  0x11102
        0x1F10, // mov.l r1,@(0,r15)     0x11104
        0x1F21, // mov.l r2,@(4,r15)     0x11106
        0x1F32, // mov.l r3,@(8,r15)     0x11108
        0x1F43, // mov.l r4,@(12,r15)    0x1110A
        0x4710, // dt r7                 0x1110C
        0x8BF7, // bf 0x11100            0x1110E
        0xAFFE, // bra self              0x11110
        NOP,
    ];
    // (R15, R5 at the end): six calls, the last five patched when the stores reach the function.
    for (r15, r5) in [(0x0001_8000, 12), (0x0001_1000, 2 + 5 * 10), (0x0001_0FF4, 2 + 5 * 10)] {
        for (backend, no_hoist) in [(Backend::Cranelift, false), (Backend::Hand, false), (Backend::Hand, true)] {
            NO_HOIST.with(|s| s.set(no_hoist));
            let (cpu, _) = compare_on(
                backend,
                &[(0x1_1000, function.clone()), (0x1_1100, caller.clone())],
                |cpu, _| {
                    cpu.pc = 0x0001_1100;
                    cpu.r[1] = 0x7505_7505; // add #5,r5 twice
                    cpu.r[2] = 0x0009_000B; // rts; nop
                    cpu.r[4] = 0x7505_7505;
                    cpu.r[7] = 6;
                    cpu.r[8] = 0x0001_1000;
                    cpu.r[15] = r15;
                },
                200,
            );
            NO_HOIST.with(|s| s.set(false));
            assert_eq!(cpu.r[5], r5, "{backend:?} with R15 = {r15:#x}");
        }
    }
}

/// A base register written between hoisted loads: `mov.l @r15+` moves the base within the checked
/// range and `mov r6,r15` replaces it, so the loads after it need a check of their own (here at the
/// end of RAM, where it misses).
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn hoisted_loads_follow_writes_of_their_base_register() {
    use crate::hand::NO_HOIST;

    let code = vec![
        0x51F0, // mov.l @(0,r15),r1     0x10000
        0x65F6, // mov.l @r15+,r5        0x10002
        0x52F1, // mov.l @(4,r15),r2     0x10004
        0x6F63, // mov r6,r15            0x10006
        0x53F1, // mov.l @(4,r15),r3     0x10008
        0x54F0, // mov.l @(0,r15),r4     0x1000A
        0x4710, // dt r7                 0x1000C
        0x8BF7, // bf 0x10000            0x1000E
        0xAFFE, // bra self              0x10010
        NOP,
    ];
    for r6 in [0x0020_0200, 0x00FF_FFFC, 0x00FF_FFF8] {
        for (backend, no_hoist) in [(Backend::Cranelift, false), (Backend::Hand, false), (Backend::Hand, true)] {
            NO_HOIST.with(|s| s.set(no_hoist));
            compare_on(
                backend,
                &[(0x0001_0000, code.clone())],
                |cpu, bus| {
                    cpu.r[6] = r6;
                    cpu.r[7] = 8;
                    cpu.r[15] = 0x0020_0100;
                    for i in 0..4u32 {
                        bus.write32(0x0020_0100 + 4 * i, 0x1111_1111 * (i + 1));
                        bus.write32(0x0020_0200 + 4 * i, 0x0101_0101 * (i + 5));
                    }
                    bus.write32(0x00FF_FFF8, 0xAAAA_AAAA);
                    bus.write32(0x00FF_FFFC, 0xBBBB_BBBB);
                },
                200,
            );
            NO_HOIST.with(|s| s.set(false));
        }
    }
}

/// Literal-pool constants that feed a load and a store address and a JSR target in a region, as
/// constants the code knows at compile time. In the second run the called function stores a new
/// target into the pool word: the store hits the code page, the region is dropped, and the next
/// calls go to the new function.
#[test]
fn pool_constants_feed_addresses_and_jsr_targets_in_regions() {
    let mut code = vec![
        0xD105, // mov.l @(20,pc),r1     0x10000 -> 0x10018 (0x0020_0000)
        0x6212, // mov.l @r1,r2          0x10002
        0x1121, // mov.l r2,@(4,r1)      0x10004
        0xD305, // mov.l @(20,pc),r3     0x10006 -> 0x1001C (0x0001_0040)
        0x430B, // jsr @r3               0x10008
        NOP,    // slot                  0x1000A
        0x4710, // dt r7                 0x1000C
        0x8BF7, // bf 0x10000            0x1000E
        0xAFFE, // bra self              0x10010
        NOP,    //                       0x10012
        NOP,    //                       0x10014
        NOP,    //                       0x10016
        0x0000, // pool: 0x0020_0000     0x10018
        0x0020, //                       0x1001A
        0x0040, // pool: 0x0001_0040     0x1001C
        0x0001, //                       0x1001E
    ];
    code.resize(0x20, NOP);
    code.extend([
        0x7501, // add #1,r5             0x10040
        0x2A92, // mov.l r9,@r10         0x10042
        0x000B, // rts                   0x10044
        NOP,    //                       0x10046
    ]);
    code.resize(0x30, NOP);
    code.extend([
        0x7507, // add #7,r5             0x10060
        0x000B, // rts                   0x10062
        NOP,    //                       0x10064
    ]);
    // R10: a data word, or the pool word of the JSR target (which then becomes 0x0001_0060).
    for r10 in [0x0020_0100, 0x0001_001C] {
        let setup = |cpu: &mut Cpu, bus: &mut TestBus| {
            cpu.r[7] = 30;
            cpu.r[9] = 0x0001_0060;
            cpu.r[10] = r10;
            bus.write32(0x0020_0000, 0x1234_5678);
        };
        for backend in [Backend::Cranelift, Backend::Hand] {
            let (cpu_i, bus_i, totals_i) = interpret_with(&[(0x1_0000, code.clone())], 600, setup);
            let (mut cpu_j, bus_j) = start_state(&[(0x1_0000, code.clone())], &setup);
            let mut host = TestHost { bus: bus_j, advances: Vec::new() };
            let mut jit = Jit::with_backend(backend).expect("JIT");
            jit.set_region_hot(TEST_REGION_HOT);
            let totals_j = run_jit(&mut cpu_j, &mut host, &mut jit, 600);
            assert_eq!(totals_i, totals_j, "{backend:?}, r10 {r10:#x}");
            assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "{backend:?}, r10 {r10:#x}");
            assert!(bus_i.mem == host.bus.mem, "{backend:?}, r10 {r10:#x}: RAM differs");
            assert!(jit.stats.regions_formed > 0, "{backend:?}, r10 {r10:#x}: no region");
            assert_eq!(cpu_j.r[7], 0, "{backend:?}: the loop did not finish");
        }
    }
}

/// A helper step whose footprint is R1 alone (OCBI @R1) saves and reloads only R1 and the
/// caller-saved pinned registers: the code is shorter than with every pinned register saved, and
/// the run equals the interpreter's for random register contents, T and FR included.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn hand_helper_call_saves_only_the_footprint() {
    use crate::hand::NO_NARROW;

    let code = vec![
        0x0193, // ocbi @r1              0x10000
        0x304C, // add r4,r0             0x10002
        0x3EFC, // add r15,r14           0x10004
        0x0529, // movt r5               0x10006
        0xF12C, // fmov fr2,fr1          0x10008
        0x4710, // dt r7                 0x1000A
        0x8BF8, // bf 0x10000            0x1000C
        0xAFFE, // bra (itself)          0x1000E
        NOP,
    ];
    let narrow = hand_unit_len(&code[..7], &NO_NARROW, false);
    let full = hand_unit_len(&code[..7], &NO_NARROW, true);
    // Where registers move inside a unit (x86-64), a helper step finds them all in `Cpu` anyway.
    if cfg!(target_arch = "aarch64") {
        assert!(narrow < full, "narrowed {narrow} bytes, full saves {full}");
    }
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let regs = random_regs(&mut rng);
        let fr: [[u32; 16]; 2] = std::array::from_fn(|_| std::array::from_fn(|_| random_fr(&mut rng)));
        let t = rng.below(2) as u32;
        let bank = if rng.below(2) == 0 { 0 } else { sh4::cpu::fpscr::FR };
        for no_narrow in [false, true] {
            NO_NARROW.with(|s| s.set(no_narrow));
            compare_on(
                Backend::Hand,
                &[(0x0001_0000, code.clone())],
                |cpu, _| {
                    cpu.r = regs;
                    cpu.r[7] = 1 + (regs[7] & 15);
                    cpu.fr = fr;
                    cpu.fpscr = bank;
                    cpu.set_sr(sr::MD | t);
                },
                150,
            );
            NO_NARROW.with(|s| s.set(false));
        }
    }
}
