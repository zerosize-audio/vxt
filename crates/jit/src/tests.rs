//! Tests of the block JIT against the interpreter on synthetic code.
//!
//! Each program runs twice from the same start state: once with `Cpu::step` only, once through
//! the JIT dispatch (lookup, run, and interpreter steps where no block applies). The final CPU
//! state, cycle and step counts, and RAM must be identical.

use sh4::{Bus, Cpu, RamRegion, cpu::sr};

use crate::{Chain, Jit, JitHost, Key, MAX_BLOCK_STEPS, MAX_STEP_CYCLES, Start};

/// Physical RAM of the test bus (addresses are masked with `0x00FF_FFFF`).
const RAM: usize = 16 << 20;

/// A flat RAM bus with the same code-page protocol as the board: a page bitmap, cleared by the
/// first write to a marked page, which is then reported as dirty.
struct TestBus {
    mem: Vec<u8>,
    code_bits: Vec<u64>,
    dirty: Vec<u32>,
}

impl TestBus {
    fn new() -> Self {
        Self { mem: vec![0; RAM], code_bits: vec![0; (1 << 16) / 64], dirty: Vec::new() }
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
struct TestHost {
    bus: TestBus,
    advances: Vec<(u64, u64)>,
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

/// `run_jit` with the compile worker: every other dispatch waits for the pending compiles, so both
/// interpreted and installed code run.
fn run_jit_async(cpu: &mut Cpu, host: &mut TestHost, jit: &mut Jit, steps: u64) -> Totals {
    let mut total = Totals { cycles: 0, steps: 0 };
    let mut dispatch = 0u64;
    while total.steps < steps {
        dispatch += 1;
        if dispatch.is_multiple_of(2) {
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
    compare_mode(program, setup, steps, window, false)
}

/// As [`compare`], with the compile worker (`asynchronous`): blocks are interpreted while their
/// compile is pending, and the run alternates between waiting for the worker and not.
fn compare_async(program: &[(u32, Vec<u16>)], setup: impl Fn(&mut Cpu, &mut TestBus), steps: u64) -> (Cpu, Jit) {
    compare_mode(program, setup, steps, None, true)
}

/// The start state of the differential tests: `program` loaded, PC at 0x10000, privileged mode,
/// then `setup`.
fn start_state(program: &[(u32, Vec<u16>)], setup: &impl Fn(&mut Cpu, &mut TestBus)) -> (Cpu, TestBus) {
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
    let mut jit = Jit::new().expect("cranelift host");
    if asynchronous {
        jit.set_async(true).expect("compile worker");
    } else {
        jit.set_region_hot(TEST_REGION_HOT);
    }
    let totals_j = match window {
        Some(seed) => run_jit_windowed(&mut cpu_j, &mut host, &mut jit, steps, &mut Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1)),
        None if asynchronous => run_jit_async(&mut cpu_j, &mut host, &mut jit, steps),
        None => run_jit(&mut cpu_j, &mut host, &mut jit, steps),
    };

    assert_eq!(totals_i, totals_j, "cycles and steps differ");
    assert_eq!(format!("{cpu_i:?}"), format!("{cpu_j:?}"), "CPU state differs");
    assert!(bus_i.mem == host.bus.mem, "RAM differs");
    assert!(jit.stats.compiled > 0, "no block was compiled");
    (cpu_j, jit)
}

const NOP: u16 = 0x0009;

/// Chain attempts before a block becomes a region in the differential tests. One makes every
/// block that is entered twice a region, so the region code runs in most programs.
const TEST_REGION_HOT: u64 = 1;

#[test]
fn alu_loop_matches_interpreter() {
    // r0 = sum of 100 down to 1; then a self loop.
    let code = vec![
        0xE000, // mov #0,r0
        0xE164, // mov #100,r1
        0x301C, // add r1,r0          loop:
        0x71FF, // add #-1,r1
        0xE200, // mov #0,r2
        0x3120, // cmp/eq r2,r1
        0x8BFA, // bf loop            (target 0x10004)
        0xAFFE, // bra self
        NOP,
    ];
    let (cpu, jit) = compare(&[(0x1_0000, code)], |_, _| {}, 5_000);
    assert_eq!(cpu.r[0], 5050);
    assert!(jit.stats.block_steps > 0, "blocks ran");
}

#[test]
fn delayed_branch_and_subroutine_match_interpreter() {
    // bsr to a routine that adds 3 to r0 in its slot, then returns through rts; repeated.
    let code = vec![
        0xE000, // mov #0,r0           0x10000
        0xB004, // bsr sub             0x10002 -> 0x1000C (pc+4+8)
        0x7001, // add #1,r0           slot of bsr: 0x10004
        0x7002, // add #2,r0           0x10006 (executed after rts)
        0xAFFA, // bra 0x10000 (loop)  0x10008 -> 0x10000 with slot below
        NOP,    // slot                0x1000A
        0x7003, // sub routine: add #3,r0   0x1000C
        0x000B, // rts                0x1000E
        NOP,    // slot of rts        0x10010
    ];
    let (cpu, _) = compare(&[(0x1_0000, code)], |_, _| {}, 3_000);
    assert!(cpu.r[0] > 0);
}

#[test]
fn exception_in_delay_slot_matches_interpreter() {
    // bra with an illegal instruction in its slot: SlotIllegal, handler at VBR + 0x100.
    let code = vec![
        0xE001, // mov #1,r0          0x10000
        0xA002, // bra 0x10008        0x10002
        0x0000, // illegal, in slot   0x10004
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
    let mut jit = Jit::new().expect("cranelift host");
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
    let mut jit = Jit::new().expect("cranelift host");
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
    let mut jit = Jit::new().expect("cranelift host");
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
    let mut jit = Jit::new().expect("cranelift host");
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
    for seed in 1..=400u64 {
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
    use crate::runtime::{RAM_MAP_LEN, ram_map};
    use sh4::RamRegion;
    // A 64 MiB bank at 0x0C000000 covers four whole chunks: the P0–P3 mirrors of chunks 12..=15.
    let mut block = vec![0u8; 1 << 20];
    let big = RamRegion { phys_base: 0x0C00_0000, len: 64 << 20, ptr: block.as_mut_ptr() };
    let map = ram_map(&[big, RamRegion::EMPTY]);
    assert_eq!(map.len(), RAM_MAP_LEN);
    for (t, entry) in map.iter().enumerate().take(0xE0) {
        let chunk = t & 0x1F;
        let mapped = (12..16).contains(&chunk);
        assert_eq!(!entry.is_null(), mapped, "entry {t:#x}");
    }
    assert!(map[0xE0..].iter().all(|p| p.is_null()), "P4 is never RAM here");
    // An 8 MiB bank at 0x08000000 covers no whole chunk: every entry is null.
    let small = RamRegion { phys_base: 0x0800_0000, len: 8 << 20, ptr: block.as_mut_ptr() };
    assert!(ram_map(&[small, RamRegion::EMPTY]).iter().all(|p| p.is_null()));
    // The host pointer of a chunk is the bank's pointer at that chunk's offset.
    let at = 0x0E00_0000u32;
    let host = ram_map(&[big, RamRegion::EMPTY])[(at >> 24) as usize];
    assert_eq!(host, block.as_mut_ptr().wrapping_add(2 << 24));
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
    let mut jit = Jit::new().expect("cranelift host");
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
            let first = compare_capped(&[(0x1_0000, code.clone())], setup, cap, 100, region_hot, Some(&[0x1_0000]));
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
/// cap (see `compare_capped` for the loop head).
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
        for region_hot in [0, TEST_REGION_HOT] {
            for cap in 1..=first_cycles + 3 * pass_cycles + 2 {
                let entries = [0x1_0000, head];
                let first = compare_capped(&[(0x1_0000, code.clone())], |_, _| {}, cap, 200, region_hot, Some(&entries));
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
/// and the runs only must match and stay before the cap.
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
        for region_hot in [0, TEST_REGION_HOT] {
            let exact = (region_hot > 0).then_some(&entries[..]);
            for cap in 1..=60 {
                let first = compare_capped(&[(0x1_0000, code.clone())], setup, cap, 200, region_hot, exact);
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
    let mut jit = Jit::new().expect("cranelift host");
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
        let run = compare_block_timed(&[(CFG_BASE, code)], setup, 3000, TEST_REGION_HOT, None, seed);
        regions += run.jit.stats.regions_formed;
        past += run.past;
    }
    assert!(regions > 150, "regions formed: {regions}");
    assert!(past > 150, "windows that ran past their cap: {past}");
}

/// A straight unit of 20 ALU steps and an RTS to its own start, with block timing under every
/// first cap up to its worst case + 2: the first run is entered at cycle 0 whatever the cap, and
/// runs whole units (it ends at a unit end, at or after the cap), where exact timing stops at the
/// last step before the cap (see `block_stops_exactly_at_the_cycle_limit`).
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
    for region_hot in [0, TEST_REGION_HOT] {
        for cap in 1..=24 {
            let run = compare_block_timed(&[(0x1_0000, code.clone())], setup, 100, region_hot, Some(cap), cap);
            let out = run.first.expect("entered at cycle 0: compiled");
            assert_eq!(out.steps % 21, 0, "cap {cap}: the run ends at a unit end ({} steps)", out.steps);
            assert!(out.cycles >= cap, "cap {cap}: the run stopped at {} before the cap", out.cycles);
            assert!(out.cycles < cap + 22, "cap {cap}: the run went on for {} cycles", out.cycles);
        }
    }
}

/// Native loops with block timing: a BRA back to a step after the start and a BRA back to the
/// start. The back-edge is taken while the clock is before the cap, so the first run ends at the
/// end of a pass, at or after the cap, inside one function entry when there are no regions.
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
        for region_hot in [0, TEST_REGION_HOT] {
            for cap in 1..=30 {
                let run = compare_block_timed(&[(0x1_0000, code.clone())], |_, _| {}, 200, region_hot, Some(cap), cap);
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
                let run = compare_block_timed(&[(0x1_0000, code.clone())], setup, 200, region_hot, Some(cap), cap);
                assert!(run.first.expect("compiled").steps > 0);
                regions += run.jit.stats.regions_formed;
            }
        }
    }
    assert!(regions > 0, "no region was formed");
}

/// Changing the timing mode flushes the cache: code generated for one mode never runs in the other.
#[test]
fn changing_the_timing_mode_flushes_the_cache() {
    let mut bus = TestBus::new();
    bus.load(0x0001_0000, &[NOP, NOP, RTS, NOP]);
    let mut jit = Jit::new().expect("cranelift host");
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
