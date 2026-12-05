//! Exact skipping of idle loops.
//!
//! A loop is idle when one iteration, from its head `H` back to `H`, leaves the machine exactly
//! as it found it and reads nothing that can change before the next device event. Then every
//! following iteration repeats the same instructions with the same results, so the machine may
//! advance over whole iterations at once: clock, step and retired counts, and the devices, move
//! by the iteration's cycles, steps and instructions times the count. Nothing else is observable,
//! so a skipped run and an executed run are indistinguishable.
//!
//! Detection has two stages.
//!
//! 1. A candidate: the CPU reaches a head with the same register state as at its previous visit
//!    (the interpreter sees every backward branch; the JIT dispatcher sees every block entry).
//!    Candidates are cheap to find, so most are not idle; a rejected head backs off exponentially,
//!    and the back-off restarts when a proof succeeds ([`Detector::accepted_at`]).
//! 2. Proof: the candidate iteration is executed once for real, through a recording bus
//!    ([`Recorder`]). It is accepted only when all of these hold ([`check`] and the machine):
//!    - (a) the architectural CPU state at the end equals the state at the start
//!      ([`sh4::Cpu::same_architectural_state`]); the retired counter is not part of it;
//!    - (b) no store reached a device or the CCN registers: every store is to RAM, and the CPU
//!      issued no P4 store at all (`Cpu::store_ops` unchanged);
//!    - (c) the net effect on RAM is nothing: every byte the iteration stored holds its value from
//!      before the iteration (an intermediate store may change a byte, as a stack slot reused at
//!      two depths does, if the final value is the same);
//!    - (d) every load is from RAM, from flash, or from a register whose value cannot change
//!      between events ([`crate::Board::read_is_stable`]; no `SoC` register is classified stable
//!      yet, so a load from one rejects the loop);
//!    - (e) no interrupt was accepted during the iteration, and none is pending and unmasked at its
//!      end (the CPU takes it before the next instruction, so the next iteration would differ;
//!      the machine checks this with `Machine::interrupt_would_be_taken`).
//!
//! The iteration is a function of the start state: registers, the RAM it reads, and the device
//! reads, which are the same at every repetition by (c) and (d). Devices change only at events
//! (timer underflow, IRL raise, DMA completion, serial injection, panel reply), which the caller's
//! event cap bounds, so the skip stops strictly before the first one. Within that window the only
//! device effect is the clock, which the machine advances as a whole (`Machine::jump`).
//!
//! DREQ-paced DMA frames are the one kind of event that may fall inside a proven loop without
//! ending the skip. A frame moves one unit per paced channel, and the unit touches no CPU-visible
//! state except memory. So a frame is *quiet* for the loop when no channel reaches TE in it, the
//! destination of its ch0 unit is neither read nor written by the iteration, and the source of its
//! ch1 unit is not written by it (see [`Footprint`] and `Board::quiet_horizon`). The skip then runs
//! through quiet frames, which the machine advances as it advances any clock span, and stops
//! before the first other one.
//!
//! Proof reuse. The same loop is proven again and again, with the same result. An accepted proof
//! is therefore kept as a [`CachedProof`] (per head): the start state, the iteration's PCs, cycle
//! ends and counts, its [`Footprint`], and a copy of every RAM byte in the footprint. The next time
//! the machine reaches the head, the proof applies when the CPU state equals the stored start state
//! (`same_architectural_state`), every stored byte still equals the RAM, and no interrupt would be
//! taken. This is exact because an accepted iteration is a function of the CPU state and of the
//! bytes it reads, fetches and stores, and by (c) its stores leave every byte as it found it. Both
//! are compared. A proof whose footprint has any byte outside RAM (flash, say) is never kept. The
//! skip itself is
//! unchanged: the same event cap and the same count of whole iterations before it, so no event
//! falls inside the window. A proof that does not apply, or leaves no whole iteration before the
//! next event, falls back to executing and proving the iteration.

use std::collections::BTreeMap;

use sh4::Cpu;

use crate::board::{Board, Region};

/// Number of loop-head records kept; the head address selects the record.
const SLOTS: usize = 64;

/// Longest iteration (in steps) that is observed. Longer loops are left to execute normally.
pub const MAX_ITERATION_STEPS: u64 = 4096;

/// Candidate visits skipped after a rejection, doubling per rejection up to `2^MAX_BACKOFF`.
const MAX_BACKOFF: u32 = 12;

/// The CPU state that a loop iteration can read or change, apart from memory. The cheap
/// candidate test compares these; the observation compares the full architectural state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Regs {
    r: [u32; 16],
    bank: [u32; 8],
    /// SR, GBR, VBR, SSR, SPC, SGR, DBR, MACH, MACL, PR, PC, FPSCR, FPUL.
    misc: [u32; 13],
    fr: [[u32; 16]; 2],
}

impl Regs {
    fn of(c: &Cpu) -> Self {
        Self {
            r: c.r,
            bank: c.r_bank,
            misc: [
                c.sr, c.gbr, c.vbr, c.ssr, c.spc, c.sgr, c.dbr, c.mach, c.macl, c.pr, c.pc, c.fpscr, c.fpul,
            ],
            fr: c.fr,
        }
    }
}

/// The last visit of one loop head.
#[derive(Clone, Copy, Debug, Default)]
struct Visit {
    valid: bool,
    pc: u32,
    regs: Regs,
    /// Rejections so far at this head (sets the back-off).
    rejects: u32,
    /// Candidate visits still to ignore after a rejection.
    quiet: u32,
    stores: u64,
    devices: u64,
    cycles: u64,
    retired: u64,
    /// Identical pure iterations seen after this visit (profiling).
    repeats: u32,
}

/// Profile of one loop head (`--idle-profile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopStat {
    /// Identical iterations with no memory change and no device access.
    pub iterations: u64,
    /// Instructions executed in those iterations.
    pub instructions: u64,
    /// Instructions executed in every iteration whose register state repeated the previous visit,
    /// whatever its memory effects.
    pub repeat_instructions: u64,
    /// Repeats of the register state whose iteration changed memory (a store that changed a value).
    pub repeat_with_memory_write: u64,
    /// Repeats of the register state whose iteration accessed a device.
    pub repeat_with_device: u64,
    /// Visits whose register state changed since the previous visit.
    pub changed: u64,
    /// Address of the last backward branch that closed one of the iterations.
    pub back_edge: u32,
}

/// Counts of the skipper, for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Candidate iterations executed for proof.
    pub observed: u64,
    /// Proofs that succeeded.
    pub accepted: u64,
    /// Proofs that failed, by reason.
    pub rejected: [u64; 5],
    /// Whole iterations skipped.
    pub skipped_iterations: u64,
    /// Skips that reused a proof instead of executing one.
    pub cached: u64,
    /// DSP frames run inside skips (quiet frames that did not end a skip).
    pub quiet_frames: u64,
}

/// Why an observed iteration was not accepted. Indexes [`Stats::rejected`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The architectural state at the end differs from the start, or the iteration did not
    /// return to its head within [`MAX_ITERATION_STEPS`] steps.
    State = 0,
    /// A store reached a device, or the CPU issued a P4 store (`CCN`, store queue, `SoC`).
    Store = 1,
    /// A load reads a device register that is not stable between events.
    Load = 2,
    /// A RAM byte the iteration stored holds a different value afterwards.
    Net = 3,
    /// An interrupt was accepted during the iteration, or is pending and unmasked when it ends.
    Acknowledge = 4,
}

/// Loop-head bookkeeping. Transient: never serialised.
#[derive(Debug)]
pub struct Detector {
    slots: Vec<Visit>,
    /// The last accepted proof per head slot (kept across [`Detector::reset`]).
    cached: Vec<Option<CachedProof>>,
    /// Per-head profile, filled only while profiling.
    pub profile: BTreeMap<u32, LoopStat>,
    /// Skipper counts.
    pub stats: Stats,
}

impl Default for Detector {
    fn default() -> Self {
        Self {
            slots: vec![Visit::default(); SLOTS],
            cached: vec![None; SLOTS],
            profile: BTreeMap::new(),
            stats: Stats::default(),
        }
    }
}

impl Detector {
    /// Forget every visit; called whenever the machine skips or an event may change the picture.
    pub fn reset(&mut self) {
        for s in &mut self.slots {
            s.valid = false;
        }
    }

    fn slot(&mut self, pc: u32) -> &mut Visit {
        &mut self.slots[(pc as usize >> 1) % SLOTS]
    }

    /// Take the cached proof of head `pc` out of its slot, if there is one for exactly that head.
    /// Give it back with [`Detector::keep`].
    pub fn take_cached(&mut self, pc: u32) -> Option<CachedProof> {
        let i = (pc as usize >> 1) % SLOTS;
        if self.cached[i].as_ref().is_some_and(|c| c.head == pc) { self.cached[i].take() } else { None }
    }

    /// Store `proof` in the slot of its head, replacing what was there.
    pub fn keep(&mut self, proof: CachedProof) {
        let i = (proof.head as usize >> 1) % SLOTS;
        self.cached[i] = Some(proof);
    }

    /// Record a visit of the head `cpu.pc` and say whether it is a candidate: the register state
    /// equals the state at the previous visit of the same head, and the head is not backing off.
    pub fn candidate(&mut self, cpu: &Cpu) -> bool {
        let pc = cpu.pc;
        let regs = Regs::of(cpu);
        let slot = self.slot(pc);
        let same = slot.valid && slot.pc == pc && slot.regs == regs;
        slot.valid = true;
        slot.pc = pc;
        slot.regs = regs;
        if !same {
            return false;
        }
        if slot.quiet > 0 {
            slot.quiet -= 1;
            return false;
        }
        true
    }

    /// The candidate at head `pc` was observed and not accepted: ignore the next few candidates
    /// of this head, more for each rejection.
    pub fn rejected_at(&mut self, pc: u32, why: Reject) {
        let _ = why;
        let slot = self.slot(pc);
        slot.rejects = (slot.rejects + 1).min(MAX_BACKOFF);
        slot.quiet = (1u32 << slot.rejects) - 1;
    }

    /// The candidate at head `pc` was proven idle: the back-off starts afresh, so that a rejection
    /// caused by an event (an interrupt in the observed iteration) does not silence the head for
    /// good.
    pub fn accepted_at(&mut self, pc: u32) {
        let slot = self.slot(pc);
        slot.rejects = 0;
        slot.quiet = 0;
    }

    /// Record a visit of loop head `cpu.pc`, reached by a backward branch from `from`, for the
    /// profile only. `stores` and `devices` count the CPU stores and the device accesses so far,
    /// `cycles` and `retired` the clock and instruction counts. With `profiling`, every identical
    /// pure iteration is counted in [`Detector::profile`].
    pub fn observe_profile(
        &mut self,
        cpu: &Cpu,
        (stores, devices): (u64, u64),
        cycles: u64,
        retired: u64,
        from: u32,
    ) {
        let pc = cpu.pc;
        let regs = Regs::of(cpu);
        let slot = *self.slot(pc);
        let same_state = slot.valid && slot.pc == pc && slot.regs == regs;
        if !(same_state && slot.stores == stores && slot.devices == devices) {
            let stat = self.profile.entry(pc).or_default();
            if same_state {
                stat.repeat_instructions += retired - slot.retired;
                stat.back_edge = from;
                if slot.stores == stores {
                    stat.repeat_with_device += 1;
                } else {
                    stat.repeat_with_memory_write += 1;
                }
            } else {
                stat.changed += 1;
            }
            *self.slot(pc) = Visit { valid: true, pc, regs, stores, devices, cycles, retired, ..Visit::default() };
            return;
        }
        let iter_instr = retired - slot.retired;
        let target = self.slot(pc);
        target.repeats = target.repeats.saturating_add(1);
        target.cycles = cycles;
        target.retired = retired;
        let stat = self.profile.entry(pc).or_default();
        stat.iterations += 1;
        stat.instructions += iter_instr;
        stat.repeat_instructions += iter_instr;
        stat.back_edge = from;
    }
}

/// One bus access made by an interpreter step, as the recording bus saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    /// PC of the instruction that made the access.
    pub pc: u32,
    /// Address as the CPU passed it to the bus (physical, or P4).
    pub addr: u32,
    /// Width in bytes: 1, 2 or 4.
    pub size: u8,
    /// True for a store.
    pub write: bool,
    /// The value read or stored.
    pub value: u32,
    /// For a store into RAM: the value held there before the store. `None` otherwise.
    pub old: Option<u32>,
    /// Bus region of the address.
    pub region: Region,
}

/// What an observed iteration did, gathered by the [`Recorder`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    /// Every bus access, in order.
    pub log: Vec<Access>,
    /// For each RAM byte the iteration stored: its value before the first store to it.
    pub undo: BTreeMap<u32, u8>,
    /// Interrupts accepted during the iteration.
    pub acks: u32,
}

/// A bus that forwards every access to the board and records it in an [`Observation`]. The board
/// sees exactly the accesses an unrecorded step would make.
pub struct Recorder<'a> {
    /// The board the accesses go to.
    pub board: &'a mut Board,
    /// Where the accesses are recorded.
    pub obs: &'a mut Observation,
}

impl Recorder<'_> {
    fn read(&mut self, addr: u32, size: u8, value: u32) {
        let region = self.board.region(addr);
        self.obs.log.push(Access { pc: self.board.pc, addr, size, write: false, value, old: None, region });
    }

    fn write(&mut self, addr: u32, size: u8, value: u32) {
        let region = self.board.region(addr);
        let old = if matches!(region, Region::Sdram | Region::XtRam) { self.board.ram_value(addr, size) } else { None };
        if old.is_some() {
            for i in 0..u32::from(size) {
                if let Some(byte) = self.board.ram_value(addr + i, 1) {
                    self.obs.undo.entry(addr + i).or_insert(byte as u8);
                }
            }
        }
        self.obs.log.push(Access { pc: self.board.pc, addr, size, write: true, value, old, region });
    }
}

impl sh4::Bus for Recorder<'_> {
    fn read8(&mut self, addr: u32) -> u8 {
        let v = sh4::Bus::read8(self.board, addr);
        self.read(addr, 1, u32::from(v));
        v
    }
    fn read16(&mut self, addr: u32) -> u16 {
        let v = sh4::Bus::read16(self.board, addr);
        self.read(addr, 2, u32::from(v));
        v
    }
    fn read32(&mut self, addr: u32) -> u32 {
        let v = sh4::Bus::read32(self.board, addr);
        self.read(addr, 4, v);
        v
    }
    fn write8(&mut self, addr: u32, value: u8) {
        self.write(addr, 1, u32::from(value));
        sh4::Bus::write8(self.board, addr, value);
    }
    fn write16(&mut self, addr: u32, value: u16) {
        self.write(addr, 2, u32::from(value));
        sh4::Bus::write16(self.board, addr, value);
    }
    fn write32(&mut self, addr: u32, value: u32) {
        self.write(addr, 4, value);
        sh4::Bus::write32(self.board, addr, value);
    }
    fn pending_interrupt(&mut self) -> Option<(u8, u32)> {
        sh4::Bus::pending_interrupt(self.board)
    }
    fn acknowledge_interrupt(&mut self, intevt: u32) {
        self.obs.acks += 1;
        sh4::Bus::acknowledge_interrupt(self.board, intevt);
    }
}

/// The address ranges one observed iteration touched, physical and half-open, sorted and
/// coalesced. `reads` holds the loads and the instruction fetches, `writes` the stores.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Footprint {
    reads: Vec<(u32, u32)>,
    writes: Vec<(u32, u32)>,
}

impl Footprint {
    /// The footprint of an observed iteration that fetched its instructions from `pcs`.
    #[must_use]
    pub fn of(obs: &Observation, pcs: &[u32]) -> Self {
        let mut reads = Vec::with_capacity(obs.log.len() + pcs.len());
        let mut writes = Vec::new();
        for a in &obs.log {
            let lo = crate::board::phys(a.addr);
            let range = (lo, lo.wrapping_add(u32::from(a.size)));
            if a.write {
                writes.push(range);
            } else {
                reads.push(range);
            }
        }
        // A 16-bit instruction fetch: a DMA write into the loop's own code changes the loop.
        reads.extend(pcs.iter().map(|&pc| {
            let lo = crate::board::phys(pc);
            (lo, lo.wrapping_add(2))
        }));
        Self { reads: coalesce(reads), writes: coalesce(writes) }
    }

    /// A footprint from explicit ranges (`[lo, hi)`, any order, overlaps allowed).
    #[must_use]
    pub fn new(reads: &[(u32, u32)], writes: &[(u32, u32)]) -> Self {
        Self { reads: coalesce(reads.to_vec()), writes: coalesce(writes.to_vec()) }
    }

    /// Every range the iteration touched (loads, fetches and stores), sorted and coalesced.
    #[must_use]
    pub fn ranges(&self) -> Vec<(u32, u32)> {
        coalesce(self.reads.iter().chain(&self.writes).copied().collect())
    }

    /// Whether `[lo, hi)` overlaps a load, an instruction fetch or a store of the iteration.
    #[must_use]
    pub fn touches(&self, lo: u32, hi: u32) -> bool {
        overlaps(&self.reads, lo, hi) || overlaps(&self.writes, lo, hi)
    }

    /// Whether `[lo, hi)` overlaps a store of the iteration.
    #[must_use]
    pub fn stores_into(&self, lo: u32, hi: u32) -> bool {
        overlaps(&self.writes, lo, hi)
    }
}

/// Most RAM bytes a [`CachedProof`] keeps; a larger footprint is not cached.
const MAX_CACHED_BYTES: u32 = 4096;

/// An accepted proof, kept to skip the same loop again without executing it (see the module docs).
#[derive(Clone, Debug)]
pub struct CachedProof {
    head: u32,
    start: Cpu,
    /// PC of each step of the iteration.
    pub pcs: Vec<u32>,
    /// Cycle at the end of each step, from the start of the iteration.
    pub ends: Vec<u64>,
    /// Steps per iteration.
    pub n: u64,
    /// Cycles per iteration.
    pub len: u64,
    /// Instructions retired per iteration.
    pub instructions: u64,
    /// What the iteration touched.
    pub fp: Footprint,
    /// RAM bytes of the footprint at the start of the iteration, range by range.
    bytes: Vec<(u32, Vec<u8>)>,
}

impl CachedProof {
    /// Keep the proof of an iteration that ran from `start` (its head is `start.pc`) and is
    /// accepted, with the RAM as it is now (the same as at the start of the iteration, by (c)).
    /// `None` when a byte of the footprint is not RAM, or the footprint is too large.
    #[must_use]
    pub fn build(
        start: Cpu,
        pcs: Vec<u32>,
        ends: Vec<u64>,
        (n, len, instructions): (u64, u64, u64),
        fp: Footprint,
        board: &Board,
    ) -> Option<Self> {
        let mut total = 0u32;
        let mut bytes = Vec::new();
        for (lo, hi) in fp.ranges() {
            if hi <= lo {
                return None;
            }
            total += hi - lo;
            if total > MAX_CACHED_BYTES {
                return None;
            }
            let copy = (lo..hi).map(|a| board.ram_value(a, 1).map(|v| v as u8)).collect::<Option<Vec<u8>>>()?;
            bytes.push((lo, copy));
        }
        Some(Self { head: start.pc, start, pcs, ends, n, len, instructions, fp, bytes })
    }

    /// Whether the iteration would repeat from the machine now: the CPU state equals the start
    /// state and every kept byte equals the RAM. (The interrupt check is the machine's.)
    #[must_use]
    pub fn applies(&self, cpu: &Cpu, board: &Board) -> bool {
        cpu.pc == self.head
            && cpu.same_architectural_state(&self.start)
            && self.bytes.iter().all(|(lo, copy)| {
                copy.iter().zip(*lo..).all(|(&b, a)| board.ram_value(a, 1) == Some(u32::from(b)))
            })
    }
}

/// Sort and merge overlapping or adjacent `[lo, hi)` ranges.
fn coalesce(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        match out.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Whether `[lo, hi)` overlaps one of the sorted, coalesced `ranges`.
fn overlaps(ranges: &[(u32, u32)], lo: u32, hi: u32) -> bool {
    ranges.iter().any(|&(a, b)| lo < b && a < hi)
}

/// Check conditions (b) to (e) on one observed iteration. The architectural state (a) and the P4
/// store count are checked by the machine, which holds the CPU.
///
/// # Errors
/// The first condition that fails.
pub fn check(obs: &Observation, board: &Board) -> Result<(), Reject> {
    if obs.acks > 0 {
        return Err(Reject::Acknowledge);
    }
    for a in &obs.log {
        if a.write {
            if !matches!(a.region, Region::Sdram | Region::XtRam) {
                return Err(Reject::Store);
            }
        } else if !board.read_is_stable(a.addr, a.size) {
            return Err(Reject::Load);
        }
    }
    for (&addr, &before) in &obs.undo {
        if board.ram_value(addr, 1) != Some(u32::from(before)) {
            return Err(Reject::Net);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(write: bool, region: Region, addr: u32) -> Access {
        Access { pc: 0, addr, size: 4, write, value: 0, old: None, region }
    }

    #[test]
    fn stable_ram_loads_pass_and_no_op_stores_pass() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        let obs = Observation {
            log: vec![access(false, Region::Sdram, 0x0C00_0000), access(true, Region::Sdram, 0x0C00_0010)],
            undo: BTreeMap::new(),
            acks: 0,
        };
        assert_eq!(check(&obs, &board), Ok(()));
    }

    #[test]
    fn store_to_device_is_rejected() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        let obs = Observation { log: vec![access(true, Region::Soc, 0xFFD8_0004)], undo: BTreeMap::new(), acks: 0 };
        assert_eq!(check(&obs, &board), Err(Reject::Store));
    }

    #[test]
    fn unstable_device_load_is_rejected() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        // TMU TCNT0 changes with time: never stable.
        let obs = Observation { log: vec![access(false, Region::Soc, 0xFFD8_000C)], undo: BTreeMap::new(), acks: 0 };
        assert_eq!(check(&obs, &board), Err(Reject::Load));
    }

    #[test]
    fn interrupt_acknowledge_is_rejected() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        let obs = Observation { log: Vec::new(), undo: BTreeMap::new(), acks: 1 };
        assert_eq!(check(&obs, &board), Err(Reject::Acknowledge));
    }

    #[test]
    fn changed_ram_byte_is_rejected() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        // The iteration stored into 0x0C000000, whose value was 0 before and is 0 now; claim the
        // undo value was 1 to see the net check fail.
        let obs = Observation {
            log: vec![access(true, Region::Sdram, 0x0C00_0000)],
            undo: BTreeMap::from([(0x0C00_0000, 1u8)]),
            acks: 0,
        };
        assert_eq!(check(&obs, &board), Err(Reject::Net));
    }

    #[test]
    fn footprint_coalesces_and_answers_overlaps() {
        let fp = Footprint::new(&[(0x100, 0x104), (0x104, 0x108), (0x200, 0x204)], &[(0x300, 0x310)]);
        assert_eq!(fp.reads, vec![(0x100, 0x108), (0x200, 0x204)]);
        assert!(fp.touches(0x107, 0x108), "the end of a read range");
        assert!(!fp.touches(0x108, 0x200), "between the read ranges");
        assert!(fp.touches(0x30F, 0x320), "a store overlaps");
        assert!(!fp.stores_into(0x100, 0x108), "a read is not a store");
        assert!(!fp.touches(0x310, 0x320), "half-open: the byte after the store");
    }

    #[test]
    fn footprint_of_an_iteration_counts_fetches_as_reads() {
        let obs = Observation {
            log: vec![access(false, Region::Sdram, 0x0C00_2000), access(true, Region::Sdram, 0x0C00_2010)],
            undo: BTreeMap::new(),
            acks: 0,
        };
        let fp = Footprint::of(&obs, &[0x0C00_1000, 0x0C00_1002]);
        assert!(fp.touches(0x0C00_1003, 0x0C00_1004), "the instructions are read");
        assert!(fp.stores_into(0x0C00_2010, 0x0C00_2011));
        assert!(!fp.stores_into(0x0C00_2000, 0x0C00_2004), "a load is not a store");
        // Ranges are physical: the P1 alias of the load was normalised when the footprint was taken.
        let aliased = Observation {
            log: vec![access(false, Region::Sdram, 0x8C00_2000)],
            undo: BTreeMap::new(),
            acks: 0,
        };
        assert!(Footprint::of(&aliased, &[]).touches(0x0C00_2000, 0x0C00_2001));
    }

    #[test]
    fn candidate_needs_equal_state_and_backs_off_after_rejection() {
        let mut det = Detector::default();
        let mut cpu = Cpu::new();
        cpu.pc = 0x0C00_1000;
        assert!(!det.candidate(&cpu), "first visit is never a candidate");
        assert!(det.candidate(&cpu), "same state again is a candidate");
        det.rejected_at(cpu.pc, Reject::Net);
        assert!(!det.candidate(&cpu), "one quiet visit after a rejection");
        assert!(det.candidate(&cpu));
        cpu.r[1] = 7;
        assert!(!det.candidate(&cpu), "a changed register is not a candidate");
    }

    #[test]
    fn proven_idle_head_restarts_the_backoff() {
        let mut det = Detector::default();
        let mut cpu = Cpu::new();
        cpu.pc = 0x0C00_1000;
        assert!(!det.candidate(&cpu));
        assert!(det.candidate(&cpu));
        det.rejected_at(cpu.pc, Reject::State);
        det.rejected_at(cpu.pc, Reject::State);
        assert!(!det.candidate(&cpu), "backing off after two rejections");
        det.accepted_at(cpu.pc);
        assert!(det.candidate(&cpu), "a proof restarts the back-off at once");
    }

    fn proof_fixture() -> (Board, Cpu, CachedProof) {
        let mut board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        sh4::Bus::write32(&mut board, 0x0C00_2000, 0x1122_3344);
        let mut cpu = Cpu::new();
        cpu.pc = 0x0C00_1000;
        let obs = Observation { log: vec![access(false, Region::Sdram, 0x0C00_2000)], undo: BTreeMap::new(), acks: 0 };
        let fp = Footprint::of(&obs, &[0x0C00_1000, 0x0C00_1002]);
        let proof = CachedProof::build(cpu.clone(), vec![0x0C00_1000, 0x0C00_1002], vec![1, 2], (2, 2, 2), fp, &board)
            .expect("all bytes are RAM");
        (board, cpu, proof)
    }

    #[test]
    fn cached_proof_applies_to_equal_state_and_bytes() {
        let (board, cpu, proof) = proof_fixture();
        assert!(proof.applies(&cpu, &board));
    }

    #[test]
    fn cached_proof_is_rejected_when_a_byte_differs() {
        let (mut board, cpu, proof) = proof_fixture();
        sh4::Bus::write8(&mut board, 0x0C00_2003, 0x45);
        assert!(!proof.applies(&cpu, &board), "a loaded byte changed");
        let (mut board, cpu, proof) = proof_fixture();
        sh4::Bus::write8(&mut board, 0x0C00_1001, 0x45);
        assert!(!proof.applies(&cpu, &board), "a fetched byte changed");
    }

    #[test]
    fn cached_proof_is_rejected_when_the_cpu_state_differs() {
        let (board, mut cpu, proof) = proof_fixture();
        cpu.r[3] = 1;
        assert!(!proof.applies(&cpu, &board));
    }

    #[test]
    fn footprint_outside_ram_is_not_cached() {
        let board = Board::new(vec![0; 0x20000], crate::Model::VSynthXt, None);
        let mut cpu = Cpu::new();
        cpu.pc = 0x0C00_1000;
        let flash = Footprint::new(&[(0x1000, 0x1004)], &[]);
        assert!(CachedProof::build(cpu, vec![], vec![], (1, 1, 1), flash, &board).is_none());
    }

    #[test]
    fn detector_keeps_a_proof_across_reset_and_checks_the_head() {
        let (_, _, proof) = proof_fixture();
        let mut det = Detector::default();
        det.keep(proof);
        det.reset();
        assert!(det.take_cached(0x0C00_1002).is_none(), "another head");
        let got = det.take_cached(0x0C00_1000).expect("kept");
        assert!(det.take_cached(0x0C00_1000).is_none(), "taken out");
        det.keep(got);
        assert!(det.take_cached(0x0C00_1000).is_some());
    }
}
