//! SH-4 block JIT: block discovery, a block cache with code-page invalidation, and Cranelift code
//! generation. See `docs/jit.md` for the design and the exactness rules.
//!
//! The JIT never decides on its own when to run: the host (the `machine` crate) asks for a block
//! at the current PC, checks interrupts and the cycle budget, and calls [`Jit::run`]. The block
//! runs the same [`sh4::Cpu::step_at`] steps as the interpreter; the host supplies device
//! advancement through [`JitHost`].

mod codegen;
mod discover;
mod footprint;
mod inline;
mod region;
mod regcache;
mod runtime;
mod worker;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::HashMap;

use cranelift_jit::JITModule;

type BlockFn = runtime::BlockFn;
use cranelift_module::FuncId;
use sh4::{Bus, Cpu, RamRegion};
use worker::{Built, Job, Worker};

pub use discover::{MAX_BLOCK_STEPS, StepInfo, discover};
pub use region::{MAX_REGION_STEPS, MAX_REGION_UNITS, Region};
pub use runtime::{BlockCtx, Chain, Link};

/// The most cycles one step takes: a delayed branch with its slot. In exact timing (the default,
/// see [`Jit::set_block_timing`]) a run may be entered (and a block chained, looped or joined over
/// a region edge) when its first step fits, that is while `cycles + MAX_STEP_CYCLES <
/// cycle_limit`; every later step checks the cycle limit itself. In block timing a unit may be
/// entered while `cycles < cycle_limit`, and runs to its end.
pub const MAX_STEP_CYCLES: u64 = 2;

/// What the JIT needs from its host to run a block exactly like the interpreter.
pub trait JitHost {
    /// The system bus the CPU talks to.
    type Bus: Bus;
    /// The bus.
    fn bus(&mut self) -> &mut Self::Bus;
    /// Record the PC and machine step the next device work is attributed to (the interpreter sets
    /// these before every step, so devices observe the same values).
    fn set_position(&mut self, pc: u32, step: u64);
    /// Advance every device from absolute cycle `from` to `to` (`from <= to`).
    fn advance(&mut self, from: u64, to: u64);
}

/// Where a block starts: the machine's clock and step count when the block is entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start {
    /// Machine cycles at entry (devices are assumed advanced to this cycle).
    pub cycles: u64,
    /// Machine steps at entry.
    pub steps: u64,
}

/// What a block run did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    /// Steps executed.
    pub steps: u64,
    /// Cycles of those steps.
    pub cycles: u64,
    /// Absolute cycle up to which devices were advanced during the run. The host advances the rest.
    pub synced: u64,
    /// PC of the last step executed.
    pub last_pc: u32,
    /// Exit reasons seen during the run (`runtime::EXIT_*` bits).
    pub exit: u8,
    /// Compiled block functions entered during the run (a chained or looped pass counts once).
    pub entries: u64,
}

/// Key bits a block's code depends on: PR, SZ, FR and DN from FPSCR, and FD, RB, MD from SR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key(u8);

impl Key {
    /// The key for an SR and FPSCR value.
    #[must_use]
    pub fn of(sr: u32, fpscr: u32) -> Self {
        let fp = (fpscr >> 19) & 0b111;
        let s = ((sr >> 15) & 1) | (((sr >> 29) & 1) << 1) | (((sr >> 30) & 1) << 2);
        let dn = u32::from(fpscr & sh4::cpu::fpscr::DN != 0) << 6;
        Self((fp | (s << 3) | dn) as u8)
    }

    /// The raw key bits.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Key from its raw bits, as [`Key::bits`] gives them.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// The key of the CPU's current state.
    #[must_use]
    pub fn of_cpu(cpu: &Cpu) -> Self {
        Self::of(cpu.sr, cpu.fpscr)
    }

    /// Whether SR.FD is set in this key.
    #[must_use]
    pub const fn fpu_disabled(self) -> bool {
        self.0 & 0b1000 != 0
    }
}

/// Handle of a compiled block, valid until the block is invalidated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockId(u32);

/// Static facts about a compiled block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    /// Steps in the block.
    pub steps: u32,
}

/// Counters for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Blocks compiled.
    pub compiled: u64,
    /// Blocks whose code generation failed (they are interpreted).
    pub compile_failures: u64,
    /// Full cache flushes (the cache is bounded).
    pub flushes: u64,
    /// Blocks discarded by code-page or flash writes.
    pub invalidated: u64,
    /// Block runs.
    pub runs: u64,
    /// Steps executed inside blocks.
    pub block_steps: u64,
    /// Steps the host ran with the interpreter because no block could run exactly.
    pub fallback_steps: u64,
    /// Block runs that ended early because a step touched a device (MMIO or non-plain memory).
    pub exit_mmio: u64,
    /// Block runs that ended early because a store hit a compiled code page.
    pub exit_code_page: u64,
    /// Block runs that ended early because a step raised an exception.
    pub exit_exception: u64,
    /// Block runs that ran to their last step (a branch or the length limit).
    pub exit_complete: u64,
    /// Compiled block functions entered, including chained entries inside a run.
    pub block_entries: u64,
    /// Nanoseconds spent generating and finalizing code.
    pub compile_nanos: u64,
    /// Regions formed (compiled functions of more than one block).
    pub regions_formed: u64,
    /// Units (blocks) in the regions formed.
    pub region_units: u64,
    /// Regions that could not be compiled (they are not tried again; the entry block runs).
    pub region_failures: u64,
    /// Compile requests handed to the worker (async mode).
    pub async_requests: u64,
    /// Results installed from the worker.
    pub async_installs: u64,
    /// Requests dropped before their result was installed: a page they lie on was written, or the
    /// cache was flushed or cleared.
    pub async_cancelled: u64,
    /// Results dropped at install because the guest code they were made from had changed.
    pub async_stale: u64,
    /// Lookups answered "interpret" because the block's compile was still pending.
    pub pending_lookups: u64,
}

/// Entries in the direct-mapped front cache.
const DIRECT_SLOTS: usize = 4096;
/// Live blocks before the cache is flushed.
const MAX_LIVE: usize = 1 << 16;
/// What a lookup counts toward `hot_after * ENTRY_WEIGHT` when it enters code by a branch, a chain
/// or a return (a compiled run has finished since the previous lookup). A lookup at a PC inside a
/// live block that follows interpreted steps counts 1 instead. That is the host interpreting on
/// from the middle of a block that an event boundary or a step limit stopped: the next steps are
/// looked up one by one, at a different place each time, and each PC reached that way used to be
/// compiled as its own block, a copy of the rest of a block that already exists. Measured: those
/// tails were two thirds of all compiles, every instruction was compiled 6 to 7 times, and they
/// run only after such a stop. Interpreting the rest of the block costs a few steps per stop; a tail
/// that the stops land on thousands of times still gets compiled.
const ENTRY_WEIGHT: u32 = 1024;
/// Marks an empty direct-cache slot.
const EMPTY: u32 = u32::MAX;
/// Chain attempts into a block before it is turned into a region (0 turns regions off, the default:
/// region compilation does not pay yet, see docs/jit.md). Set `SH4_JIT_REGION_HOT` to change it.
const REGION_HOT: u64 = 0;

struct Entry {
    pc: u32,
    key: Key,
    /// Steps and worst cycles of the entry unit: what the dispatcher checks before a run.
    info: BlockInfo,
    /// The 4 KiB physical pages the function's units lie on. The function is discarded when any
    /// of them is written.
    pages: Vec<u32>,
    func: BlockFn,
    /// The steps (for the profile report): a region's are those of all its units.
    steps: Vec<StepInfo>,
    /// The function is a region (see `Jit::regions`).
    region: bool,
    /// Region formation was tried from this block and failed, so it is not tried again.
    no_region: bool,
    /// Profile counters of a region (see `codegen::SITE_*`); empty unless profiling.
    counters: Box<[Cell<u64>]>,
    /// The kind of each counter.
    kinds: Vec<u8>,
    /// Runs of this block, and runs that left early.
    runs: u64,
    early: u64,
}

#[derive(Clone, Copy)]
struct Direct {
    pc: u32,
    key: Key,
    id: u32,
}

/// The block and region cache and its compiler.
///
/// A block is one unit; a region is a compiled function of several units (see `region.rs`). The
/// lookup for `(pc, key)` prefers the region when there is one.
#[allow(clippy::struct_excessive_bools, reason = "independent switches of the cache: profiling, loop stops, the run flag, the timing mode")]
pub struct Jit {
    module: JITModule,
    helper: FuncId,
    entries: Vec<Option<Entry>>,
    free: Vec<u32>,
    /// Compiled blocks, by entry.
    index: HashMap<(u32, Key), u32>,
    /// Compiled regions, by entry.
    regions: HashMap<(u32, Key), u32>,
    direct: Vec<Direct>,
    /// Direct-linked successors, read and counted by compiled code (same slots as `direct`).
    links: Vec<Link>,
    /// The RAM map of the bus the last run used, rebuilt only when the bus's RAM banks change.
    ram: Option<RamMap>,
    by_page: HashMap<u32, Vec<u32>>,
    live: usize,
    seq: u64,
    /// Chain attempts before a block becomes a region (0: no regions).
    region_hot: u64,
    /// Regions count their units and edges (set by `SH4_JIT_PROFILE`).
    profile: bool,
    /// Loop-stop + hook-stop bitmap read by compiled code (see [`runtime::BlockCtx::stops`]).
    stops: Box<[u8]>,
    /// Persistent portion of `stops` (`loop_stops` + `extra_stops`), used to clear `temp_stops` in O(1).
    base_stops: Box<[u8]>,
    /// Whether the loop heads of compiled blocks are in `stops` (see [`Jit::set_loop_stops`]).
    loop_stops: bool,
    /// Fixed host hook PCs that always break blocks/regions and return to the host dispatcher.
    extra_stops: Vec<u32>,
    /// Up to two transient return-PC stops (set/cleared in O(1) without flushing).
    temp_stops: [Option<u32>; 2],
    /// Executions a block needs before it is compiled; below that the host interprets its steps.
    /// 1 compiles on first use (the default).
    hot_after: u32,
    /// Lookups of entries not compiled yet, while `hot_after` is above 1.
    cold: HashMap<(u32, Key), u32>,
    /// The compile worker, when compilation runs off the calling thread (see [`Jit::set_async`]).
    worker: Option<Worker>,
    /// Requests in flight, by entry (async mode).
    pending: HashMap<(u32, Key), Pending>,
    /// Entries whose compile failed. They are interpreted until the cache is flushed.
    failed: std::collections::HashSet<(u32, Key)>,
    /// The id the next request gets. Ids are never reused, so a late result cannot match a later request.
    next_req: u64,
    /// Jobs sent to the worker whose results have not been received yet (cancelled ones included).
    in_flight: usize,
    /// Step PCs of the pending requests, with the number of requests that cover each. An entry
    /// reached inside a pending block is interpreted, not requested: the interpreter runs the
    /// block's steps, and only the block's successors are looked up (as a chain would).
    covered: HashMap<u32, u32>,
    /// Step PCs of the live blocks other than each block's entry, with the number of blocks that
    /// hold each. A lookup at one of these PCs right after interpreted steps is a block being
    /// interpreted from the middle (see [`ENTRY_WEIGHT`]).
    interior: HashMap<u32, u32>,
    /// A compiled run has finished since the last lookup (see [`ENTRY_WEIGHT`]).
    ran: bool,
    /// Compile threads for async mode (`SH4_JIT_WORKERS`, default 2).
    workers: usize,
    /// The timing mode of the generated code: block timing when set, exact otherwise (see
    /// [`Jit::set_block_timing`]).
    block_timing: bool,
    /// Counters.
    pub stats: Stats,
}

/// A compile request in flight: its id, the physical pages the block lies on, and its step PCs.
struct Pending {
    id: u64,
    pages: Vec<u32>,
    pcs: Vec<u32>,
}

/// The RAM map (see [`runtime::ram_map`]) and the banks it was built from. Compiled code reads the
/// map through a pointer, so it lives on the heap, at an address that does not change.
struct RamMap {
    regions: [RamRegion; 2],
    map: Box<[*mut u8; runtime::RAM_MAP_LEN]>,
}

impl Jit {
    /// A JIT with an empty cache.
    ///
    /// # Errors
    /// Fails if Cranelift cannot target this host.
    pub fn new() -> Result<Self, String> {
        let (module, helper) = codegen::new_module()?;
        let region_hot = match std::env::var("SH4_JIT_REGION_HOT") {
            Ok(v) => v.trim().parse().unwrap_or(REGION_HOT),
            Err(_) => REGION_HOT,
        };
        Ok(Self {
            module,
            helper,
            entries: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            regions: HashMap::new(),
            direct: vec![Direct { pc: 0, key: Key(0), id: EMPTY }; DIRECT_SLOTS],
            links: vec![Link::default(); DIRECT_SLOTS],
            ram: None,
            by_page: HashMap::new(),
            live: 0,
            seq: 0,
            region_hot,
            profile: std::env::var_os("SH4_JIT_PROFILE").is_some(),
            stops: vec![0; runtime::STOP_BYTES].into_boxed_slice(),
            base_stops: vec![0; runtime::STOP_BYTES].into_boxed_slice(),
            loop_stops: false,
            extra_stops: Vec::new(),
            temp_stops: [None, None],
            hot_after: 1,
            cold: HashMap::new(),
            worker: None,
            pending: HashMap::new(),
            failed: std::collections::HashSet::new(),
            next_req: 0,
            in_flight: 0,
            covered: HashMap::new(),
            interior: HashMap::new(),
            ran: false,
            workers: std::env::var("SH4_JIT_WORKERS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2),
            block_timing: false,
            stats: Stats::default(),
        })
    }

    /// Compile an entry only after `n` lookups of it (tiered: the host interprets until then). With
    /// `n` at 1, every entry compiles on first use. Interpreted and compiled steps give the same
    /// results, so this only moves the compile time of code that runs rarely out of the way.
    pub fn set_hot_after(&mut self, n: u32) {
        self.hot_after = n.max(1);
        self.cold.clear();
    }

    /// Whether the loop heads of compiled code are stops (see [`Jit::set_loop_stops`]).
    #[must_use]
    pub fn loop_stops(&self) -> bool {
        self.loop_stops
    }

    /// Make the loop heads of compiled code stops: a chain or a native loop that reaches one leaves
    /// the run, so that the host's dispatcher sees the head at every iteration (the host can then
    /// find and skip idle loops, see `machine::idle`). Heads are the static branch targets at or
    /// before their branch, in the blocks compiled now and those compiled later. Turning it off
    /// clears the stops. Stops never change what a run computes, only where it returns.
    pub fn set_loop_stops(&mut self, on: bool) {
        if on == self.loop_stops {
            return;
        }
        self.loop_stops = on;
        self.rebuild_stops();
    }

    /// Set fixed host hook PCs that must always leave compiled code and return to the dispatcher
    /// (e.g. HD graphics draw-call entry points). Flushes compiled code only when adding new PCs
    /// so no previously compiled block/region can jump past them.
    pub fn set_extra_stops(&mut self, pcs: &[u32]) {
        if self.extra_stops == pcs {
            return;
        }
        let had = !self.extra_stops.is_empty();
        self.extra_stops.clear();
        self.extra_stops.extend_from_slice(pcs);
        if !pcs.is_empty() || had {
            if !pcs.is_empty() && (self.live > 0 || !self.pending.is_empty()) {
                self.flush();
            }
            self.rebuild_stops();
        }
    }

    /// Set up to two transient stop PCs (such as active function return addresses) in O(1) time
    /// without flushing or recompiling.
    pub fn set_temp_stops(&mut self, a: Option<u32>, b: Option<u32>) {
        if self.temp_stops == [a, b] {
            return;
        }
        for old in self.temp_stops.into_iter().flatten() {
            let byte = stop_byte(old);
            self.stops[byte] = self.base_stops[byte];
        }
        self.temp_stops = [a, b];
        for pc in self.temp_stops.into_iter().flatten() {
            set_stop(&mut self.stops, pc);
        }
    }

    fn rebuild_stops(&mut self) {
        self.base_stops.fill(0);
        if self.loop_stops {
            for entry in self.entries.iter().flatten() {
                for pc in codegen::loop_heads(&entry.steps) {
                    set_stop(&mut self.base_stops, pc);
                }
            }
        }
        for &pc in &self.extra_stops {
            set_stop(&mut self.base_stops, pc);
        }
        self.stops.copy_from_slice(&self.base_stops);
        for pc in self.temp_stops.into_iter().flatten() {
            set_stop(&mut self.stops, pc);
        }
    }

    /// Compile on a worker thread (`on`) or on the calling thread (off, the default).
    ///
    /// With the worker, the first lookup of an entry queues its compile and returns `None`, so the
    /// host interprets that entry until a later lookup finds the installed code. The worker runs the
    /// same generator on the same region, so the code is the code the synchronous path makes; only
    /// when it appears changes. Regions are not formed in this mode. Changing the mode clears the
    /// cache.
    ///
    /// # Errors
    /// Fails if the worker thread cannot start or Cranelift cannot target this host.
    pub fn set_async(&mut self, on: bool) -> Result<(), String> {
        if on == self.worker.is_some() {
            return Ok(());
        }
        self.clear();
        self.in_flight = 0;
        self.worker = if on { Some(Worker::spawn(self.workers)?) } else { None };
        Ok(())
    }

    /// Generate code for block timing (`on`) or exact timing (off, the default).
    ///
    /// Exact timing stops a run at the last step that ends before its cycle limit, as the
    /// interpreter would: every step after a unit's first checks the limit, and a unit is entered
    /// only while its first step fits (`cycles + MAX_STEP_CYCLES < cycle_limit`). Block timing
    /// enters a unit while the run has not reached the limit (`cycles < cycle_limit`) and runs it
    /// to its end, so a run may end up to one unit past the limit. What the steps compute is the
    /// same in both modes; only where a run stops differs. The step budget is the same in both.
    ///
    /// The mode is compiled into the code, so changing it flushes the cache (and cancels the
    /// pending compiles, whose results are then dropped).
    pub fn set_block_timing(&mut self, on: bool) {
        if on == self.block_timing {
            return;
        }
        self.block_timing = on;
        if self.live > 0 || !self.pending.is_empty() {
            self.flush();
        }
    }

    /// Whether the generated code uses block timing (see [`Jit::set_block_timing`]).
    #[must_use]
    pub fn block_timing(&self) -> bool {
        self.block_timing
    }

    /// Send new compile requests to the first `n` compile threads (at least one). The others stay
    /// idle and keep the code they made. `set_async` starting the worker again uses all threads.
    /// No effect without the worker.
    pub fn set_compile_threads(&mut self, n: usize) {
        if let Some(worker) = self.worker.as_mut() {
            worker.set_active(n);
        }
    }

    /// Whether compilation runs on the worker thread.
    #[must_use]
    pub fn is_async(&self) -> bool {
        self.worker.is_some()
    }

    /// Compile requests queued or in flight (async mode).
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Set the chain attempts before a block becomes a region (0 turns regions off). Blocks
    /// compiled earlier keep their chain counting; the threshold they were compiled with applies.
    pub fn set_region_hot(&mut self, hot: u64) {
        self.region_hot = hot;
    }

    /// Entry points (PC and key) of every compiled block, for warming another cache with the same
    /// code. Regions are not listed; they form from the blocks that run hot.
    #[must_use]
    pub fn block_keys(&self) -> Vec<(u32, Key)> {
        self.index.keys().copied().collect()
    }

    /// Static facts about a live block.
    ///
    /// # Panics
    /// If `id` has been invalidated since it was returned by [`Jit::lookup`].
    #[must_use]
    pub fn info(&self, id: BlockId) -> BlockInfo {
        self.entries[id.0 as usize].as_ref().expect("block id is live").info
    }

    /// The compiled code starting at `pc` under `key`: the region there when one exists, else the
    /// block, compiling the block if needed. Every lookup counts as a chain attempt into the
    /// block; a block that reaches the region threshold is turned into a region here. `None` when
    /// no block can start there (PC not in RAM or flash, odd, or the first step cannot be included).
    ///
    /// # Panics
    /// Never, unless the cache's own bookkeeping is broken (an indexed entry is not live).
    pub fn lookup<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) -> Option<BlockId> {
        let from_run = std::mem::take(&mut self.ran);
        if self.worker.is_some() {
            self.install_ready(bus);
        }
        let slot = direct_slot(pc, key);
        let d = self.direct[slot];
        let mut id = if d.id != EMPTY && d.pc == pc && d.key == key {
            d.id
        } else if let Some(id) = self.regions.get(&(pc, key)).or_else(|| self.index.get(&(pc, key))).copied() {
            id
        } else if self.worker.is_some() {
            self.request_async(bus, pc, key, from_run);
            return None;
        } else {
            if !self.tier_up(pc, key, from_run) {
                return None;
            }
            self.compile(bus, pc, key)?
        };
        let link = self.links[slot];
        let hits = if link.pc == pc && link.key == u32::from(key.0) { link.hits + 1 } else { 1 };
        let entry = self.entries[id as usize].as_ref().expect("live entry");
        if self.region_hot > 0 && self.worker.is_none() && hits >= self.region_hot && !entry.region && !entry.no_region {
            match self.form_region(bus, pc, key) {
                Some(region) => id = region,
                None => self.entries[id as usize].as_mut().expect("live entry").no_region = true,
            }
        }
        let entry = self.entries[id as usize].as_ref().expect("live entry");
        self.direct[slot] = Direct { pc, key, id };
        self.links[slot] = Link {
            pc,
            key: u32::from(key.0),
            func: entry.func as usize,
            steps: u64::from(entry.info.steps),
            hits,
        };
        Some(BlockId(id))
    }

    /// How much a lookup at `pc` counts toward compiling an entry there (see [`ENTRY_WEIGHT`]).
    /// `from_run`: a compiled run finished since the previous lookup.
    fn entry_weight(&self, pc: u32, from_run: bool) -> u32 {
        if !from_run && self.interior.contains_key(&pc) { 1 } else { ENTRY_WEIGHT }
    }

    /// Count a lookup of an entry that is not compiled. True once it has run `hot_after` times (a
    /// lookup in the middle of an interpreted block counts for much less, see [`ENTRY_WEIGHT`]), so
    /// it should be compiled now; false while the host should interpret it.
    fn tier_up(&mut self, pc: u32, key: Key, from_run: bool) -> bool {
        if self.hot_after <= 1 {
            return true;
        }
        let weight = self.entry_weight(pc, from_run);
        let seen = self.cold.entry((pc, key)).or_insert(0);
        *seen = seen.saturating_add(weight);
        if *seen < self.hot_after.saturating_mul(ENTRY_WEIGHT) {
            return false;
        }
        self.cold.remove(&(pc, key));
        true
    }

    /// Queue the compile of `(pc, key)` on the worker. Marks its pages as code pages at once, so a
    /// write to them is seen and cancels the request.
    fn request_async<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key, from_run: bool) {
        if self.pending.contains_key(&(pc, key)) || self.covered.contains_key(&pc) {
            self.stats.pending_lookups += 1;
            return;
        }
        if self.failed.contains(&(pc, key)) || !self.tier_up(pc, key, from_run) {
            return;
        }
        let steps = discover::discover_with_stops(bus, pc, key, &self.extra_stops);
        if steps.is_empty() {
            return;
        }
        if self.live >= MAX_LIVE {
            self.flush();
        }
        let region = Region::single(pc, key, steps);
        let pages = region_pages(&region);
        for &page in &pages {
            bus.mark_code_page(page << 12);
        }
        let id = self.next_req;
        self.next_req += 1;
        let pcs: Vec<u32> = region.units[0].steps.iter().map(|s| s.pc).collect();
        for &covered in &pcs {
            *self.covered.entry(covered).or_default() += 1;
        }
        self.pending.insert((pc, key), Pending { id, pages, pcs });
        self.stats.async_requests += 1;
        if let Some(worker) = self.worker.as_mut() {
            worker.submit(Job { id, region, profile: self.profile, block_timing: self.block_timing });
            self.in_flight += 1;
        }
    }

    /// Install every finished request that is still wanted. A result is installed only when its
    /// request is still pending under the same id (no page it lies on was written, and the cache
    /// was not flushed since), and when the guest code it was made from still reads the same.
    fn install_ready<B: Bus>(&mut self, bus: &mut B) {
        while let Some(done) = self.worker.as_ref().and_then(Worker::try_recv) {
            self.accept(bus, done);
        }
    }

    /// Wait until the worker has answered every job sent to it, and handle each answer (install it,
    /// or drop it when it was cancelled, as in [`Jit::lookup`]). With the synchronous mode this does
    /// nothing. Warm-up and tests use it; the emulation thread never needs to.
    pub fn wait_pending<B: Bus>(&mut self, bus: &mut B) {
        while self.in_flight > 0 {
            let Some(done) = self.worker.as_ref().and_then(Worker::recv_blocking) else { break };
            self.accept(bus, done);
        }
    }

    /// Handle one finished request: install it, or drop it when it was cancelled or superseded.
    fn accept<B: Bus>(&mut self, bus: &mut B, done: worker::Done) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let head = &done.region.units[0];
        let key = (head.pc, head.key);
        if self.pending.get(&key).is_none_or(|p| p.id != done.id) {
            // Cancelled (a page was written, or the cache was cleared) or superseded: drop it.
            return;
        }
        if let Some(p) = self.pending.remove(&key) {
            self.uncover(&p);
        }
        match done.result {
            Err(e) => {
                eprintln!("jit: block {:08x} not compiled: {e}", key.0);
                self.stats.compile_failures += 1;
                self.failed.insert(key);
            }
            Ok(built) => {
                if !steps_match(bus, &done.region) {
                    self.stats.async_stale += 1;
                    return;
                }
                self.stats.async_installs += 1;
                self.stats.compile_nanos += built.nanos;
                self.install(bus, &done.region, false, built);
            }
        }
    }

    /// Discard every block on the RAM pages whose physical base addresses are `dirty`.
    pub fn invalidate_pages(&mut self, dirty: &[u32]) {
        for &base in dirty {
            let page = base >> 12;
            while let Some(&id) = self.by_page.get(&page).and_then(|ids| ids.last()) {
                self.remove(id);
                self.stats.invalidated += 1;
            }
            if !self.pending.is_empty() {
                let cancelled: Vec<(u32, Key)> =
                    self.pending.iter().filter(|(_, p)| p.pages.contains(&page)).map(|(k, _)| *k).collect();
                for key in cancelled {
                    if let Some(p) = self.pending.remove(&key) {
                        self.uncover(&p);
                        self.stats.async_cancelled += 1;
                    }
                }
            }
        }
    }

    /// Discard every block. Used after flash contents change: the JIT does not track which
    /// memory is flash, and flash writes are rare, so the whole cache goes.
    pub fn invalidate_all(&mut self) {
        for id in 0..self.entries.len() {
            if self.entries[id].is_some() {
                self.remove(id as u32);
                self.stats.invalidated += 1;
            }
        }
        self.stats.async_cancelled += self.pending.len() as u64;
        self.pending.clear();
        self.covered.clear();
    }

    /// Run block `id` on `cpu`, advancing devices through `host` as the steps require.
    ///
    /// # Panics
    /// If `id` has been invalidated since it was returned by [`Jit::lookup`].
    pub fn run<H: JitHost>(&mut self, id: BlockId, cpu: &mut Cpu, host: &mut H, start: Start, chain: Chain) -> RunOutcome {
        let func = self.entries[id.0 as usize].as_ref().expect("block id is live").func;
        // The RAM map follows the banks the bus has now; it is rebuilt only when they change (the
        // banks keep their size and host memory for the life of the bus, so this is a compare).
        let regions = host.bus().ram_regions();
        if self.ram.as_ref().is_none_or(|r| r.regions != regions) {
            self.ram = Some(RamMap { regions, map: Box::new(runtime::ram_map(&regions)) });
        }
        let map: *const [*mut u8; runtime::RAM_MAP_LEN] = &raw const *self.ram.as_ref().expect("built above").map;
        let stops = self.stops.as_ptr();
        let outcome = runtime::execute(func, cpu, host, start, chain, &mut self.links, map, stops);
        self.stats.runs += 1;
        self.stats.block_steps += outcome.steps;
        self.stats.block_entries += outcome.entries;
        if outcome.exit & runtime::EXIT_MMIO != 0 {
            self.stats.exit_mmio += 1;
        }
        if outcome.exit & runtime::EXIT_CODE != 0 {
            self.stats.exit_code_page += 1;
        }
        if outcome.exit & runtime::EXIT_EXC != 0 {
            self.stats.exit_exception += 1;
        }
        self.ran = true;
        let entry = self.entries[id.0 as usize].as_mut().expect("block id is live");
        entry.runs += 1;
        if outcome.exit == 0 {
            self.stats.exit_complete += 1;
        } else {
            entry.early += 1;
        }
        outcome
    }

    /// Compile the block at `pc` under `key` (a region of one unit).
    fn compile<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) -> Option<u32> {
        let steps = discover::discover_with_stops(bus, pc, key, &self.extra_stops);
        if steps.is_empty() {
            return None;
        }
        if self.live >= MAX_LIVE {
            self.flush();
        }
        let region = Region::single(pc, key, steps);
        self.define(bus, &region, false)
    }

    /// Form the region whose entry is `(pc, key)`. `None` when it cannot be formed or compiled.
    fn form_region<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) -> Option<u32> {
        if self.live >= MAX_LIVE {
            return None;
        }
        let region = Region::form_with_stops(bus, pc, key, &self.extra_stops)?;
        let id = self.define(bus, &region, true);
        if id.is_none() {
            self.stats.region_failures += 1;
        }
        id
    }

    /// Compile `region` on this thread, then install it (the synchronous path). `None` when the code
    /// cannot be made.
    fn define<B: Bus>(&mut self, bus: &mut B, region: &Region, is_region: bool) -> Option<u32> {
        let pc = region.units[0].pc;
        let name = format!("sh4_{}_{}", if is_region { "region" } else { "block" }, self.seq);
        self.seq += 1;
        let hot = (self.region_hot > 0).then_some(self.region_hot);
        let built = match worker::build(&mut self.module, self.helper, &name, region, hot, self.profile, self.block_timing) {
            Ok(built) => built,
            Err(e) => {
                eprintln!("jit: block {pc:08x} not compiled: {e}");
                self.stats.compile_failures += 1;
                return None;
            }
        };
        self.stats.compile_nanos += built.nanos;
        Some(self.install(bus, region, is_region, built))
    }

    /// Enter finished code under the entry of `region` and the pages of its units, mark those pages
    /// as code pages, and make the entry visible to lookups. Returns its id.
    fn install<B: Bus>(&mut self, bus: &mut B, region: &Region, is_region: bool, built: Built) -> u32 {
        let head = &region.units[0];
        let (pc, key) = (head.pc, head.key);
        // SAFETY: `built.func` is the entry of a function that `worker::build` defined and finalized
        // in a module that outlives the entry. That module is the cache's own (replaced only by
        // `flush`, which removes the entries first) or the worker's (replaced only by a flush, and
        // dropped after the cache is, see `Jit::set_async`). The function was given the signature
        // `fn(*mut BlockCtx) -> usize` by `codegen::compile_region`, which is `BlockFn`.
        let func: BlockFn = unsafe { std::mem::transmute::<*const u8, BlockFn>(built.func as *const u8) };
        let pages = region_pages(region);
        for &page in &pages {
            bus.mark_code_page(page << 12);
        }
        let info = BlockInfo { steps: head.steps.len() as u32 };
        let steps: Vec<StepInfo> = region.units.iter().flat_map(|u| u.steps.iter().copied()).collect();
        for st in steps.iter().skip(1) {
            *self.interior.entry(st.pc).or_default() += 1;
        }
        if self.loop_stops {
            for pc in codegen::loop_heads(&steps) {
                set_stop(&mut self.base_stops, pc);
                set_stop(&mut self.stops, pc);
            }
        }
        let entry = Entry {
            pc,
            key,
            info,
            pages: pages.clone(),
            func,
            steps,
            region: is_region,
            no_region: false,
            counters: built.counters,
            kinds: built.kinds,
            runs: 0,
            early: 0,
        };
        let id = if let Some(id) = self.free.pop() {
            self.entries[id as usize] = Some(entry);
            id
        } else {
            self.entries.push(Some(entry));
            (self.entries.len() - 1) as u32
        };
        if is_region {
            self.regions.insert((pc, key), id);
            self.stats.regions_formed += 1;
            self.stats.region_units += region.units.len() as u64;
        } else {
            self.index.insert((pc, key), id);
            self.stats.compiled += 1;
        }
        for page in pages {
            self.by_page.entry(page).or_default().push(id);
        }
        self.live += 1;
        id
    }

    fn remove(&mut self, id: u32) {
        let Some(entry) = self.entries[id as usize].take() else {
            return;
        };
        let key = (entry.pc, entry.key);
        for st in entry.steps.iter().skip(1) {
            if let Some(n) = self.interior.get_mut(&st.pc) {
                *n -= 1;
                if *n == 0 {
                    self.interior.remove(&st.pc);
                }
            }
        }
        let map = if entry.region { &mut self.regions } else { &mut self.index };
        if map.get(&key) == Some(&id) {
            map.remove(&key);
        }
        let slot = direct_slot(entry.pc, entry.key);
        if self.direct[slot].id == id {
            self.direct[slot].id = EMPTY;
        }
        if self.links[slot].func == entry.func as usize {
            self.links[slot] = Link { hits: self.links[slot].hits, ..Link::default() };
        }
        for page in &entry.pages {
            if let Some(ids) = self.by_page.get_mut(page) {
                ids.retain(|&x| x != id);
                if ids.is_empty() {
                    self.by_page.remove(page);
                }
            }
        }
        self.free.push(id);
        self.live -= 1;
    }

    /// Forget the coverage of a request that is no longer pending.
    fn uncover(&mut self, p: &Pending) {
        for pc in &p.pcs {
            if let Some(n) = self.covered.get_mut(pc) {
                *n -= 1;
                if *n == 0 {
                    self.covered.remove(pc);
                }
            }
        }
    }

    /// Drop every block, region and request (the code stays in its module until a flush).
    fn clear(&mut self) {
        self.entries.clear();
        self.free.clear();
        self.index.clear();
        self.regions.clear();
        self.by_page.clear();
        self.pending.clear();
        self.covered.clear();
        self.interior.clear();
        self.failed.clear();
        self.direct.fill(Direct { pc: 0, key: Key(0), id: EMPTY });
        self.links.fill(Link::default());
        self.live = 0;
    }

    /// Drop every block and start a new module, which releases the generated code.
    fn flush(&mut self) {
        self.clear();
        self.stats.flushes += 1;
        if let Some(worker) = &self.worker {
            worker.reset();
            return;
        }
        match codegen::new_module() {
            Ok((module, helper)) => {
                self.module = module;
                self.helper = helper;
            }
            Err(e) => eprintln!("jit: cannot restart code generation: {e}"),
        }
    }
}

/// The physical 4 KiB pages the units of `region` lie on.
fn region_pages(region: &Region) -> Vec<u32> {
    let mut pages: Vec<u32> = Vec::new();
    for unit in &region.units {
        let page = (unit.pc & 0x1FFF_FFFF) >> 12;
        if !pages.contains(&page) {
            pages.push(page);
        }
    }
    pages
}

/// Whether the guest code of every step of `region` still reads as it did when the region was
/// discovered: plain memory, the same opcodes and delay slots.
fn steps_match<B: Bus>(bus: &mut B, region: &Region) -> bool {
    region.units.iter().all(|u| {
        u.steps.iter().all(|s| {
            let phys = s.pc & 0x1FFF_FFFF;
            bus.is_plain_memory(phys, false)
                && bus.read16(phys) == s.raw
                && (!s.delayed || bus.read16(s.pc.wrapping_add(2) & 0x1FFF_FFFF) == s.slot)
        })
    })
}

impl Drop for Jit {
    /// With `SH4_JIT_PROFILE` set in the environment, print the hottest blocks and the opcode mix
    /// of the block runs when the cache is dropped (diagnostics only).
    #[allow(clippy::cast_precision_loss, reason = "diagnostic percentages")]
    fn drop(&mut self) {
        if std::env::var_os("SH4_JIT_PROFILE").is_none() {
            return;
        }
        let mut live: Vec<&Entry> = self.entries.iter().flatten().filter(|e| e.runs > 0).collect();
        let total: u64 = live.iter().map(|e| e.runs * e.steps.len() as u64).sum();
        eprintln!(
            "jit profile: {} block runs, {} block steps, {} live blocks run, exits: complete {} mmio {} code {} exception {}",
            self.stats.runs,
            self.stats.block_steps,
            live.len(),
            self.stats.exit_complete,
            self.stats.exit_mmio,
            self.stats.exit_code_page,
            self.stats.exit_exception
        );
        let mut mix: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for e in &live {
            for st in &e.steps {
                *mix.entry(format!("{:?}", sh4::decode::decode(st.raw))).or_default() += e.runs;
            }
        }
        let mut ranked: Vec<_> = mix.into_iter().collect();
        ranked.sort_by_key(|x| std::cmp::Reverse(x.1));
        let top: Vec<String> =
            ranked.iter().take(24).map(|(name, count)| format!("{name} {:.1}%", 100.0 * *count as f64 / total.max(1) as f64)).collect();
        eprintln!("jit profile: step mix: {}", top.join(", "));
        eprintln!(
            "jit profile: {} block entries ({:.1} steps per entry), {} blocks compiled in {:.0} ms",
            self.stats.block_entries,
            self.stats.block_steps as f64 / self.stats.block_entries.max(1) as f64,
            self.stats.compiled,
            self.stats.compile_nanos as f64 / 1e6
        );
        let (mut unit_entries, mut edges, mut exits) = (0u64, 0u64, 0u64);
        let mut region_steps = 0u64;
        for e in self.entries.iter().flatten().filter(|e| e.region) {
            region_steps += e.runs;
            for (c, kind) in e.counters.iter().zip(&e.kinds) {
                match *kind {
                    codegen::SITE_UNIT => unit_entries += c.get(),
                    codegen::SITE_EDGE => edges += c.get(),
                    _ => exits += c.get(),
                }
            }
        }
        eprintln!(
            "jit profile: regions formed {} ({} units), failed {}, live region runs {}; unit entries {}, region edges taken {}, chain exits from regions {}",
            self.stats.regions_formed,
            self.stats.region_units,
            self.stats.region_failures,
            region_steps,
            unit_entries,
            edges,
            exits
        );
        // Steps the inline emitter does not handle (one helper call each), by opcode.
        let mut helper: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for e in &live {
            for st in &e.steps {
                if inline::plan(*st, e.key).is_none() {
                    *helper.entry(format!("{:?}", sh4::decode::decode(st.raw))).or_default() += e.runs;
                }
            }
        }
        let helper_total: u64 = helper.values().sum();
        let mut helper_ranked: Vec<_> = helper.into_iter().collect();
        helper_ranked.sort_by_key(|x| std::cmp::Reverse(x.1));
        let helper_top: Vec<String> = helper_ranked
            .iter()
            .take(24)
            .map(|(name, count)| format!("{name} {:.2}%", 100.0 * *count as f64 / total.max(1) as f64))
            .collect();
        eprintln!("jit profile: helper steps {:.2}% of block steps: {}", 100.0 * helper_total as f64 / total.max(1) as f64, helper_top.join(", "));
        live.sort_by_key(|e| std::cmp::Reverse(e.runs * e.steps.len() as u64));
        for e in live.iter().take(12) {
            eprintln!(
                "jit profile: block {:08x} key {:02x}: {} steps, {} runs ({} early), {:.1}% of steps",
                e.pc,
                e.key.0,
                e.steps.len(),
                e.runs,
                e.early,
                100.0 * (e.runs * e.steps.len() as u64) as f64 / total.max(1) as f64
            );
            for st in &e.steps {
                eprintln!("    {:08x}: {:04x}  {}", st.pc, st.raw, sh4::disassemble(st.raw, st.pc));
            }
        }
    }
}

/// Front-cache slot for a block key.
fn direct_slot(pc: u32, key: Key) -> usize {
    ((pc >> 1) ^ (pc >> 13) ^ u32::from(key.0)) as usize & (DIRECT_SLOTS - 1)
}

/// Byte offset of `pc` in the stop bitmap.
fn stop_byte(pc: u32) -> usize {
    let bit = (pc >> 1) as usize & (runtime::STOP_BITS - 1);
    bit >> 3
}

/// Mark `pc` in the loop-stop bitmap (see [`runtime::BlockCtx::stops`]).
fn set_stop(stops: &mut [u8], pc: u32) {
    let bit = (pc >> 1) as usize & (runtime::STOP_BITS - 1);
    stops[bit >> 3] |= 1 << (bit & 7);
}
