//! SH-4 block JIT: block discovery, a block cache with code-page invalidation, and code generation
//! with Cranelift or the hand-written backend (see [`Backend`]). See `docs/jit.md` for the design
//! and the exactness rules.
//!
//! The JIT never decides on its own when to run: the host (the `machine` crate) asks for a block
//! at the current PC, checks interrupts and the cycle budget, and calls [`Jit::run`]. The block
//! runs the same [`sh4::Cpu::step_at`] steps as the interpreter; the host supplies device
//! advancement through [`JitHost`].

pub mod code_cache;
mod codegen;
mod discover;
mod footprint;
mod hand;
mod inline;
mod region;
mod regcache;
mod runtime;
mod saved;
mod worker;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cranelift_jit::JITModule;

type BlockFn = runtime::BlockFn;
use code_cache::CodeCache;
use cranelift_module::FuncId;
use hand::HandState;
use sh4::{Bus, Cpu, RamRegion};
use worker::{Built, Job, Source, Target, Worker};

pub use discover::{MAX_BLOCK_STEPS, StepInfo, discover};
pub use region::{MAX_REGION_STEPS, MAX_REGION_UNITS, Region};
pub use runtime::{BlockCtx, Chain, HwDnGuard, HwDnPause, Link};
pub use saved::{RelocKind, SavedCode, SavedReloc};

/// The most cycles one step takes: a delayed branch with its slot. In exact timing (the default,
/// see [`Jit::set_block_timing`]) a run may be entered (and a block chained, looped or joined over
/// a region edge) when its first step fits, that is while `cycles + MAX_STEP_CYCLES <
/// cycle_limit`; every later step checks the cycle limit itself. In block timing a unit may be
/// entered while `cycles < cycle_limit`, and runs to its end.
pub const MAX_STEP_CYCLES: u64 = 2;

/// The code generator of a [`Jit`]: the hand-written backend (`dynasm`; arm64 and x86-64 on macOS,
/// Linux and Windows only), or Cranelift. Both run every step exactly as the interpreter does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Cranelift.
    Cranelift,
    /// The hand-written backend (the default where it can run).
    Hand,
}

impl Backend {
    /// The backend used when none is selected: the hand-written backend where it can target the
    /// host (arm64 and x86-64 on macOS, Linux and Windows), Cranelift elsewhere.
    const DEFAULT: Backend = if hand::SUPPORTED { Backend::Hand } else { Backend::Cranelift };

    /// The backend a setting names: `"hand"` or `"cranelift"`, ignoring case and surrounding
    /// whitespace; anything else (or none) gives the default, the hand-written backend where it can
    /// run.
    #[must_use]
    pub fn parse(v: Option<&str>) -> Backend {
        Backend::named(v).unwrap_or(Backend::DEFAULT)
    }

    /// The backend a setting names (see [`Backend::parse`]), or `None` when it names none.
    fn named(v: Option<&str>) -> Option<Backend> {
        let v = v?.trim();
        if v.eq_ignore_ascii_case("hand") {
            Some(Backend::Hand)
        } else if v.eq_ignore_ascii_case("cranelift") {
            Some(Backend::Cranelift)
        } else {
            None
        }
    }

    /// The backend `SH4_JIT_BACKEND` selects (see [`Backend::parse`]).
    #[must_use]
    pub fn from_env() -> Backend {
        Backend::parse(std::env::var("SH4_JIT_BACKEND").ok().as_deref())
    }
}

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
    /// Whether a run may go on after a device access or at its cycle limit, once the devices are up
    /// to date ([`JitHost::resume`]); otherwise it ends there. For block timing only.
    fn resumes(&self) -> bool {
        false
    }
    /// The devices are at `now`, the end of the last step of the run. The run's new budget when the
    /// dispatcher would enter compiled code at once: the CPU is awake, takes no interrupt, no code was
    /// written, and `now` is before the next event.
    fn resume(&mut self, cpu: &Cpu, now: u64) -> Option<Resume> {
        let _ = (cpu, now);
        None
    }
    /// A number that changes whenever the next device event or the pending interrupt may have: a run
    /// goes on after a device access that leaves it. `None`: such a run always ends or resumes.
    fn event_state(&self) -> Option<u64> {
        None
    }
}

/// The budget of a run that goes on (see [`JitHost::resume`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    /// Absolute cycle of the next device event.
    pub limit: u64,
    /// The pending interrupt (see [`runtime::BlockCtx::irq`]).
    pub irq: u32,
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
    /// The hand-written backend counts its in-code chains only in code compiled with profile
    /// counters; otherwise its runs count one entry each.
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
    /// Results installed from the code cache (a subset of `async_installs`).
    pub cache_installs: u64,
    /// Cache entries not used: one existed for the block's `(pc, key)`, but its steps differed or it
    /// was malformed.
    pub cache_rejects: u64,
    /// Compiled blocks handed to the code cache's writer.
    pub cache_saved: u64,
    /// Compiled blocks not handed to the code cache's writer because its backlog had no room for them.
    pub cache_dropped: u64,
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
/// Default chain-attempt threshold before a hot block is promoted to a multi-unit region.
/// Set `SH4_JIT_REGION_HOT` to override (`0` disables region formation).
const REGION_HOT: u64 = 2048;

struct Entry {
    pc: u32,
    key: Key,
    /// Steps and worst cycles of the entry unit: what the dispatcher checks before a run.
    info: BlockInfo,
    /// The 4 KiB physical pages the function's units lie on. The function is discarded when any
    /// of them is written.
    pages: Vec<u32>,
    /// The code's address: a [`BlockFn`] (Cranelift), or the fragment of the entry's unit head
    /// (hand-written), which runs through the entry stub. It is what the link table holds.
    func: usize,
    /// The steps (for the profile report): a region's are those of all its units.
    steps: Vec<StepInfo>,
    /// The function is a region (see `Jit::regions`).
    region: bool,
    /// Region formation was tried from this block and failed, so it is not tried again.
    no_region: bool,
    /// Alias entry IDs registered for non-primary entry units of this multi-entry region.
    aliases: Vec<u32>,
    /// When `Some(primary)`, this entry is an alias pointing into primary region `primary`.
    alias_of: Option<u32>,
    /// Profile counters of a region (see `codegen::SITE_*`); empty unless profiling.
    #[cfg_attr(
        not(any(debug_assertions, feature = "profiling")),
        allow(dead_code, reason = "read by the profile dump only")
    )]
    counters: Box<[Cell<u64>]>,
    /// The kind of each counter.
    #[cfg_attr(
        not(any(debug_assertions, feature = "profiling")),
        allow(dead_code, reason = "read by the profile dump only")
    )]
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
    /// The code generator (see [`Jit::with_backend`]).
    backend: Backend,
    /// The Cranelift module of the synchronous path and its helper (Cranelift only).
    cranelift: Option<(JITModule, FuncId)>,
    /// The entry stub and the arena of the synchronous path (hand-written backend only).
    hand: Option<HandState>,
    entries: Vec<Option<Entry>>,
    free: Vec<u32>,
    /// Compiled blocks, by entry.
    index: HashMap<(u32, Key), u32>,
    /// Compiled regions, by entry.
    regions: HashMap<(u32, Key), u32>,
    direct: Vec<Direct>,
    /// Direct-linked successors, read by compiled code (same slots as `direct`, 16 bytes each).
    links: Vec<Link>,
    /// Chain-attempt counters parallel to `links`, touched only when `region_hot > 0`.
    link_hits: Vec<u64>,
    /// The links chains may take at once (see [`runtime::jump_slot`]), kept by [`Jit::arm`] and
    /// [`Jit::stop_at`].
    jumps: Vec<Link>,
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
    /// Loop heads observed changing state repeatedly (active compute loops), suppressed from
    /// `loop_stops` so native loops run uninterrupted without exiting to the dispatcher.
    suppressed_stops: std::collections::HashSet<u32>,
    /// The loop heads behind the bits of `base_stops`, by bit (PCs can share one).
    stop_heads: HashMap<usize, Vec<u32>>,
    /// How many times each loop head is in the compiled blocks.
    head_uses: HashMap<u32, u32>,
    /// Loop heads whose last block went. They stay stops until the next suppression.
    gone_heads: Vec<u32>,
    /// Loop heads proven idle at least once; always kept in `stops` while `loop_stops` is on.
    proven_idle_stops: std::collections::HashSet<u32>,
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
    /// The code cache (see [`Jit::attach_code_cache`]). Declared after `worker`, and must stay there:
    /// the worker's queued jobs hold clones of the cache's sink, and dropping the cache waits for its
    /// writer, which waits for those clones. Dropping the worker first stops it and drops its jobs.
    code_cache: Option<CodeCache>,
    /// Requests in flight, by entry (async mode).
    pending: HashMap<(u32, Key), Pending>,
    /// Async hot-region promotion requests in flight (kept separate from `pending` so the existing
    /// single block keeps running seamlessly while the worker compiles the multi-unit region).
    pending_regions: HashMap<(u32, Key), Pending>,
    /// Entries whose compile failed. They are interpreted until the cache is flushed.
    failed: std::collections::HashSet<(u32, Key)>,
    /// The id the next request gets. Ids are never reused, so a late result cannot match a later request.
    next_req: u64,
    /// Jobs sent to the worker whose results have not been received yet (cancelled ones included).
    in_flight: usize,
    /// Of `in_flight`, the jobs that define saved code from the cache.
    cache_in_flight: usize,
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
    /// True while the caller holds an active [`HwDnGuard`] for this thread (see
    /// [`Jit::set_hw_dn_scoped`]), avoiding per-run `msr fpcr` / `ldmxcsr` overhead.
    hw_dn_scoped: bool,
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
    map: Box<[u64; runtime::RAM_MAP_LEN]>,
    write_map: Box<[u64; runtime::WRITE_MAP_LEN]>,
    /// The first part of RAM the code checks (see [`runtime::Window`]).
    window: runtime::WindowMap,
}

impl RamMap {
    /// Mark the 4 KiB physical page `page` as holding compiled code: stores into it take the full
    /// check from now on.
    fn mark_code_page(&mut self, page: u32) {
        runtime::mark_write_map_code_page(&mut self.write_map, page);
        self.window.mark_code_page(&self.regions, page);
    }
}

impl Jit {
    /// Maximum speculative multi-block region promotions allowed in flight concurrently in async
    /// mode, so a burst of hot blocks never floods the compile worker ahead of missing single blocks.
    const MAX_PENDING_REGIONS: usize = 4;

    /// A JIT with an empty cache, on the backend `SH4_JIT_BACKEND` selects (see
    /// [`Backend::from_env`]). When the variable names no backend and the default, the hand-written
    /// backend, cannot be set up (the host gives no executable memory, say), the JIT runs on
    /// Cranelift instead; [`Jit::backend`] says which one is in use.
    ///
    /// # Errors
    /// Fails if the backend cannot target this host: the one the variable names, or both.
    pub fn new() -> Result<Self, String> {
        Self::from_setting(std::env::var("SH4_JIT_BACKEND").ok().as_deref())
    }

    /// A JIT with an empty cache, on the backend `setting` selects (see [`Jit::new`]).
    pub(crate) fn from_setting(setting: Option<&str>) -> Result<Self, String> {
        if let Some(backend) = Backend::named(setting) {
            return Self::with_backend(backend);
        }
        match Self::with_backend(Backend::DEFAULT) {
            Err(e) if Backend::DEFAULT != Backend::Cranelift => {
                // Debug and profiling builds only: a release build logs nothing.
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    eprintln!("jit: the {:?} backend cannot start ({e}); using Cranelift", Backend::DEFAULT);
                }
                Self::with_backend(Backend::Cranelift)
            }
            made => made,
        }
    }

    /// A JIT with an empty cache, generating code with `backend`.
    ///
    /// # Errors
    /// Fails if the backend cannot target this host.
    pub fn with_backend(backend: Backend) -> Result<Self, String> {
        let (cranelift, hand) = match backend {
            Backend::Cranelift => (Some(codegen::new_module()?), None),
            Backend::Hand => (None, Some(HandState::new()?)),
        };
        let region_hot = match std::env::var("SH4_JIT_REGION_HOT") {
            Ok(v) => v.trim().parse().unwrap_or(REGION_HOT),
            Err(_) => REGION_HOT,
        };
        Ok(Self {
            backend,
            cranelift,
            hand,
            entries: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            regions: HashMap::new(),
            direct: vec![Direct { pc: 0, key: Key(0), id: EMPTY }; DIRECT_SLOTS],
            links: vec![Link::default(); DIRECT_SLOTS],
            link_hits: vec![0; DIRECT_SLOTS],
            jumps: vec![runtime::NO_JUMP; DIRECT_SLOTS],
            ram: None,
            by_page: HashMap::new(),
            live: 0,
            seq: 0,
            region_hot,
            profile: cfg!(any(debug_assertions, feature = "profiling"))
                && std::env::var_os("SH4_JIT_PROFILE").is_some(),
            stops: vec![0; runtime::STOP_BYTES].into_boxed_slice(),
            base_stops: vec![0; runtime::STOP_BYTES].into_boxed_slice(),
            loop_stops: false,
            suppressed_stops: std::collections::HashSet::new(),
            stop_heads: HashMap::new(),
            head_uses: HashMap::new(),
            gone_heads: Vec::new(),
            proven_idle_stops: std::collections::HashSet::new(),
            extra_stops: Vec::new(),
            temp_stops: [None, None],
            hot_after: 1,
            cold: HashMap::new(),
            worker: None,
            code_cache: None,
            pending: HashMap::new(),
            pending_regions: HashMap::new(),
            failed: std::collections::HashSet::new(),
            next_req: 0,
            in_flight: 0,
            cache_in_flight: 0,
            covered: HashMap::new(),
            interior: HashMap::new(),
            ran: false,
            workers: std::env::var("SH4_JIT_WORKERS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2),
            block_timing: false,
            hw_dn_scoped: false,
            stats: Stats::default(),
        })
    }

    /// The code generator this JIT uses.
    #[must_use]
    pub fn backend(&self) -> Backend {
        self.backend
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
            self.stop_at(pc);
        }
    }

    /// Put the link at `slot` of the link table in the jump table if a chain may take it without a
    /// further test (see [`runtime::jump_slot`]).
    fn arm(&mut self, slot: usize) {
        let link = self.links[slot];
        let bit = (link.pc >> 1) as usize & (runtime::STOP_BITS - 1);
        let Some(Some(entry)) = self.entries.get(self.direct[slot].id as usize) else {
            return;
        };
        let settled = self.region_hot == 0 || entry.region || entry.no_region;
        if settled && link.func != 0 && link.func == entry.func && self.stops[bit >> 3] >> (bit & 7) & 1 == 0 {
            self.jumps[runtime::jump_slot(link.pc)] = link;
        }
    }

    /// Set the stop bit of `pc` for the runs, and drop the jump that would pass it.
    fn stop_at(&mut self, pc: u32) {
        set_stop(&mut self.stops, pc);
        self.jumps[runtime::jump_slot(pc)] = runtime::NO_JUMP;
    }

    /// Suppress `pc` from automatic `loop_stops` (used when the host observes `pc` changing state
    /// repeatedly, i.e. an active compute loop rather than an idle loop). Proven idle heads and
    /// explicit `extra_stops`/`temp_stops` are never cleared.
    pub fn suppress_loop_stop(&mut self, pc: u32) {
        if !self.loop_stops || self.proven_idle_stops.contains(&pc) {
            return;
        }
        if self.suppressed_stops.insert(pc) {
            self.drop_heads(pc);
        }
    }

    /// Take the loop head `pc` and the heads of blocks that are gone out of the stops without looking at
    /// the other blocks. The stops and the jump table are then those of a rebuild: links can share a jump
    /// slot, so all of them are armed again.
    fn drop_heads(&mut self, pc: u32) {
        let mut gone = std::mem::take(&mut self.gone_heads);
        gone.retain(|h| !self.head_uses.contains_key(h));
        gone.push(pc);
        for head in gone {
            self.drop_head(head);
        }
        self.jumps.fill(runtime::NO_JUMP);
        for slot in 0..DIRECT_SLOTS {
            self.arm(slot);
        }
    }

    /// Take the loop head `pc` out of the stops. Its bit stays while another head, a proven idle head
    /// or a fixed stop uses it. Returns whether the runs may now pass the bit.
    fn drop_head(&mut self, pc: u32) -> bool {
        let bit = stop_bit(pc);
        if let Some(heads) = self.stop_heads.get_mut(&bit) {
            heads.retain(|&h| h != pc);
            if !heads.is_empty() {
                return false;
            }
            self.stop_heads.remove(&bit);
        }
        let used = |&p: &u32| stop_bit(p) == bit;
        if self.proven_idle_stops.iter().any(used) || self.extra_stops.iter().any(used) {
            return false;
        }
        let mask = !(1 << (bit & 7));
        self.base_stops[bit >> 3] &= mask;
        if self.temp_stops.iter().flatten().any(used) {
            return false;
        }
        self.stops[bit >> 3] &= mask;
        true
    }

    /// Mark `pc` as a proven idle loop head so it always stays in `stops` while `loop_stops` is on.
    /// Regions that go on through it are dropped: their edges do not test the stops. They form again
    /// without it.
    pub fn add_idle_stop(&mut self, pc: u32) {
        self.suppressed_stops.remove(&pc);
        if self.proven_idle_stops.insert(pc) && self.loop_stops {
            set_stop(&mut self.base_stops, pc);
            self.stop_at(pc);
            let through = |e: &Entry| e.region && e.pc != pc && e.steps.iter().any(|s| s.pc == pc);
            let ids = 0..self.entries.len() as u32;
            let ids: Vec<u32> = ids.filter(|&i| self.entries[i as usize].as_ref().is_some_and(through)).collect();
            for id in ids {
                self.remove(id);
            }
        }
    }

    fn rebuild_stops(&mut self) {
        self.base_stops.fill(0);
        self.stop_heads.clear();
        self.gone_heads.clear();
        if self.loop_stops {
            for entry in self.entries.iter().flatten() {
                for pc in codegen::loop_heads(&entry.steps) {
                    if !self.suppressed_stops.contains(&pc) {
                        set_stop(&mut self.base_stops, pc);
                        add_head(&mut self.stop_heads, pc);
                    }
                }
            }
            for &pc in &self.proven_idle_stops {
                set_stop(&mut self.base_stops, pc);
            }
        }
        for &pc in &self.extra_stops {
            set_stop(&mut self.base_stops, pc);
        }
        self.stops.copy_from_slice(&self.base_stops);
        for pc in self.temp_stops.into_iter().flatten() {
            set_stop(&mut self.stops, pc);
        }
        self.jumps.fill(runtime::NO_JUMP);
        for slot in 0..DIRECT_SLOTS {
            self.arm(slot);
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
    /// Fails if the worker thread cannot start or the backend cannot target this host.
    pub fn set_async(&mut self, on: bool) -> Result<(), String> {
        if on == self.worker.is_some() {
            return Ok(());
        }
        self.clear();
        self.in_flight = 0;
        self.cache_in_flight = 0;
        self.worker = if on { Some(Worker::spawn(self.workers, self.backend)?) } else { None };
        Ok(())
    }

    /// Use `cache` for compiled code. A block the cache holds under its current steps is installed
    /// from it without compiling, and a block compiled on the worker is saved to it. The cache is used
    /// only while the worker runs, the JIT is not profiling, and the cache was opened for the JIT's
    /// backend and timing mode (see [`Jit::backend`] and [`Jit::set_block_timing`]); otherwise it is
    /// left alone. Replacing a cache
    /// waits until the writer of the old one has written its queue.
    pub fn attach_code_cache(&mut self, cache: CodeCache) {
        self.code_cache = Some(cache);
    }

    /// The attached code cache, if any (see [`Jit::attach_code_cache`]).
    #[must_use]
    pub fn code_cache(&self) -> Option<&CodeCache> {
        self.code_cache.as_ref()
    }

    /// The attached cache, when it may be used now (see [`Jit::attach_code_cache`]).
    fn usable_cache(&self) -> Option<&CodeCache> {
        let cache = self.code_cache.as_ref()?;
        (!self.profile
            && self.worker.is_some()
            && cache.backend() == self.backend
            && cache.block_timing() == self.block_timing)
            .then_some(cache)
    }

    /// Whether an attached code cache may be used now (see [`Jit::attach_code_cache`]).
    #[must_use]
    pub fn has_code_cache(&self) -> bool {
        self.usable_cache().is_some()
    }

    /// Compile or install jobs sent to the worker whose results have not been installed yet.
    #[must_use]
    pub fn pending_jobs(&self) -> usize {
        self.in_flight
    }

    /// Requests whose code comes from the cache and whose results have not been received yet.
    #[must_use]
    pub fn warm_installs_in_flight(&self) -> usize {
        self.cache_in_flight
    }

    /// Handle finished requests as [`Jit::wait_pending`] does, until no request that defines saved code
    /// is in flight (`true`), or `timeout` passes or `stop` is set (`false`).
    pub fn wait_installs<B: Bus>(&mut self, bus: &mut B, timeout: Duration, stop: &AtomicBool) -> bool {
        let deadline = Instant::now() + timeout;
        while self.cache_in_flight > 0 {
            let now = Instant::now();
            if stop.load(Ordering::Acquire) || now >= deadline {
                return false;
            }
            let poll = (deadline - now).min(Duration::from_millis(10));
            let received = match self.worker.as_ref() {
                Some(worker) => worker.recv_timeout(poll),
                None => return false,
            };
            if let Some(done) = received {
                self.accept(bus, done);
            }
        }
        true
    }

    /// Handle finished requests as [`Jit::wait_pending`] does, until none is in flight or `budget`
    /// passes, polling the worker in steps of at most 10 ms. Returns [`Jit::pending_jobs`] at the end.
    /// Returns at once when nothing is in flight or without the worker.
    #[must_use]
    pub fn drain_for<B: Bus>(&mut self, bus: &mut B, budget: Duration) -> usize {
        let deadline = Instant::now() + budget;
        while self.in_flight > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let poll = (deadline - now).min(Duration::from_millis(10));
            let received = match self.worker.as_ref() {
                Some(worker) => worker.recv_timeout(poll),
                None => break,
            };
            if let Some(done) = received {
                self.accept(bus, done);
            }
        }
        self.pending_jobs()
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
        if self.live > 0 || !self.pending.is_empty() || !self.pending_regions.is_empty() {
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
        self.pending.len() + self.pending_regions.len()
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
        if self.in_flight > 0 {
            self.install_ready(bus);
        }
        let slot = direct_slot(pc, key);
        let d = self.direct[slot];
        if d.id != EMPTY && d.pc == pc && d.key == key {
            let entry = self.entries[d.id as usize].as_ref().expect("live entry");
            if self.region_hot == 0 || entry.region || entry.no_region {
                self.arm(slot);
                return Some(BlockId(d.id));
            }
        }
        let mut id = if d.id != EMPTY && d.pc == pc && d.key == key {
            d.id
        } else if let Some(id) = self.regions.get(&(pc, key)).or_else(|| self.index.get(&(pc, key))).copied() {
            id
        } else if self.worker.is_some() {
            self.request_async(bus, pc, key, from_run, false);
            return None;
        } else {
            if !self.tier_up(pc, key, from_run) {
                return None;
            }
            self.compile(bus, pc, key)?
        };
        let link = self.links[slot];
        let hits = if link.pc == pc && link.key_bits() == key.0 { self.link_hits[slot] + 1 } else { 1 };
        let entry = self.entries[id as usize].as_ref().expect("live entry");
        if self.region_hot > 0 && hits >= self.region_hot && !entry.region && !entry.no_region {
            if self.worker.is_some() {
                if self.pending_regions.len() < Self::MAX_PENDING_REGIONS {
                    self.entries[id as usize].as_mut().expect("live entry").no_region = true;
                    self.request_async_region(bus, pc, key);
                }
            } else {
                match self.form_region(bus, pc, key) {
                    Some(region) => id = region,
                    None => self.entries[id as usize].as_mut().expect("live entry").no_region = true,
                }
            }
        }
        let entry = self.entries[id as usize].as_ref().expect("live entry");
        self.direct[slot] = Direct { pc, key, id };
        self.links[slot] = Link {
            pc,
            key_steps: Link::pack(key.0, entry.info.steps),
            func: entry.func,
        };
        self.link_hits[slot] = hits;
        self.arm(slot);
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
            // In exact timing, an event-cap stop, interrupt return (`RTE`), or an async block
            // installing while the CPU is still stepping through its body often lands at an
            // interior PC of an already-compiled block; interpret the short tail until the next
            // block head unless that exact interior PC runs hot. In block timing, blocks run to
            // completion so interior PCs reached from compiled code are real branch targets and
            // compile immediately.
            if !self.interior.contains_key(&pc) || (self.block_timing && (from_run || self.worker.is_none())) {
                return true;
            }
            // Before any compiled block has run in synchronous mode, allow direct unit-test
            // lookups of an interior PC; in async mode `stats.runs` stays 0 while stepping through
            // a just-installed block, which otherwise cascades into compiling an overlapping block
            // every few steps.
            if self.stats.runs == 0 && self.worker.is_none() {
                return true;
            }
            let seen = self.cold.entry((pc, key)).or_insert(0);
            *seen = seen.saturating_add(1);
            if *seen < 64 {
                return false;
            }
            self.cold.remove(&(pc, key));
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

    /// Queue (in async mode) or compile (in synchronous mode) a known warm-list entry point `(pc, key)`,
    /// without letting an already-pending block's `covered` step set suppress it. Returns true when a
    /// new async request was queued or a synchronous block was compiled.
    pub fn precompile_entry<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) -> bool {
        if self.in_flight > 0 {
            self.install_ready(bus);
        }
        if self.regions.contains_key(&(pc, key)) || self.index.contains_key(&(pc, key)) {
            return false;
        }
        if self.worker.is_some() {
            let before = self.stats.async_requests;
            self.request_async(bus, pc, key, true, true);
            return self.stats.async_requests > before;
        }
        let before = self.stats.compiled;
        let _ = self.compile(bus, pc, key);
        self.stats.compiled > before
    }

    /// Queue the compile of `(pc, key)` on the worker. Marks its pages as code pages at once, so a
    /// write to them is seen and cancels the request.
    fn request_async<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key, from_run: bool, force_entry: bool) {
        if self.pending.contains_key(&(pc, key)) {
            self.stats.pending_lookups += 1;
            return;
        }
        if self.failed.contains(&(pc, key)) {
            return;
        }
        // A block the cache holds is wanted as it is, so it is not tiered (spec ruling 4).
        let cached = self.usable_cache().is_some_and(|c| c.contains(pc, key));
        // Suppress overlapping tail compiles only when stepping through a pending block in the
        // interpreter; known warm-list entries, cached entries, and real branch targets (`from_run`)
        // must not be dropped because another pending block happens to cover their PC.
        if !force_entry && !cached && !from_run && self.covered.contains_key(&pc) {
            self.stats.pending_lookups += 1;
            return;
        }
        if !force_entry && !cached && !self.tier_up(pc, key, from_run) {
            return;
        }
        let steps = discover::discover_with_stops(bus, pc, key, &self.extra_stops);
        if steps.is_empty() {
            return;
        }
        if self.live >= MAX_LIVE {
            self.flush();
        }
        let region = Region::single(pc, key, steps).on(bus);
        let (source, rejected) = self.source_for(&region);
        let pages = region_pages(&region);
        for &page in &pages {
            bus.mark_code_page(page << 12);
            if let Some(ram) = self.ram.as_mut() {
                ram.mark_code_page(page);
            }
        }
        let id = self.next_req;
        self.next_req += 1;
        let pcs: Vec<u32> = region.units[0].steps.iter().map(|s| s.pc).collect();
        for &covered in &pcs {
            *self.covered.entry(covered).or_default() += 1;
        }
        self.pending.insert((pc, key), Pending { id, pages, pcs });
        self.stats.async_requests += 1;
        if rejected {
            self.stats.cache_rejects += 1;
        }
        let from_cache = matches!(source, Source::Saved(_));
        if let Some(worker) = self.worker.as_mut() {
            worker.submit(Job { id, region, source });
            self.in_flight += 1;
            if from_cache {
                self.cache_in_flight += 1;
            }
        }
    }

    /// Queue background promotion of hot block `(pc, key)` into a multi-entry region on the worker
    /// thread while the existing single block keeps running without stalling.
    fn request_async_region<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) {
        if self.live >= MAX_LIVE
            || self.regions.contains_key(&(pc, key))
            || self.pending_regions.contains_key(&(pc, key))
            || self.pending_regions.values().any(|p| p.pcs.contains(&pc))
        {
            return;
        }
        let Some(region) = self.build_region_plan(bus, pc, key) else {
            return;
        };
        let pages = region_pages(&region);
        for &page in &pages {
            bus.mark_code_page(page << 12);
            if let Some(ram) = self.ram.as_mut() {
                ram.mark_code_page(page);
            }
        }
        let id = self.next_req;
        self.next_req += 1;
        let entry_pcs: Vec<u32> = region.entry_units().into_iter().map(|u| region.units[u].pc).collect();
        self.pending_regions.insert((pc, key), Pending { id, pages, pcs: entry_pcs });
        self.stats.async_requests += 1;
        let hot = (self.region_hot > 0).then_some(self.region_hot);
        let source = Source::Compile { hot, profile: self.profile, block_timing: self.block_timing, save: None };
        if let Some(worker) = self.worker.as_mut() {
            worker.submit(Job { id, region, source });
            self.in_flight += 1;
        }
    }

    /// Where the code of the block of `region` comes from: the cache's saved code when it holds the
    /// block under these steps, else a compile (saved to the cache when the cache is usable). The flag
    /// is set when the cache holds the block under other steps, which is a rejected entry.
    fn source_for(&self, region: &Region) -> (Source, bool) {
        let unit = &region.units[0];
        let hot = (self.region_hot > 0).then_some(self.region_hot);
        let Some(cache) = self.usable_cache() else {
            return (Source::Compile { hot, profile: self.profile, block_timing: self.block_timing, save: None }, false);
        };
        if let Some(entry) = cache.find(unit.pc, unit.key, &unit.steps) {
            return (Source::Saved(entry), false);
        }
        let rejected = cache.contains(unit.pc, unit.key);
        (Source::Compile { hot, profile: self.profile, block_timing: self.block_timing, save: cache.sink() }, rejected)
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
        if done.from_cache {
            self.cache_in_flight = self.cache_in_flight.saturating_sub(1);
        }
        if done.saved {
            self.stats.cache_saved += 1;
        }
        if done.dropped {
            self.stats.cache_dropped += 1;
        }
        let head = &done.region.units[0];
        let key = (head.pc, head.key);
        let is_region = done.region.units.len() > 1;
        if is_region {
            if self.pending_regions.get(&key).is_none_or(|p| p.id != done.id) {
                return;
            }
            self.pending_regions.remove(&key);
            match done.result {
                Err(e) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        eprintln!("jit: async region {:08x} not compiled: {e}", key.0);
                    }
                    self.stats.region_failures += 1;
                }
                Ok(built) => {
                    if !steps_match(bus, &done.region) {
                        self.stats.async_stale += 1;
                        return;
                    }
                    self.stats.async_installs += 1;
                    self.stats.compile_nanos += built.nanos;
                    self.install(bus, &done.region, true, built);
                }
            }
            return;
        }
        if self.pending.get(&key).is_none_or(|p| p.id != done.id) {
            // Cancelled (a page was written, or the cache was cleared) or superseded: drop it.
            return;
        }
        if let Some(p) = self.pending.remove(&key) {
            self.uncover(&p);
        }
        match done.result {
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    eprintln!("jit: block {:08x} not compiled: {e}", key.0);
                }
                self.stats.compile_failures += 1;
                if done.from_cache {
                    self.stats.cache_rejects += 1;
                }
                self.failed.insert(key);
            }
            Ok(built) => {
                if !steps_match(bus, &done.region) {
                    self.stats.async_stale += 1;
                    return;
                }
                self.stats.async_installs += 1;
                if done.from_cache {
                    self.stats.cache_installs += 1;
                }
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
            if !self.pending_regions.is_empty() {
                let cancelled: Vec<(u32, Key)> =
                    self.pending_regions.iter().filter(|(_, p)| p.pages.contains(&page)).map(|(k, _)| *k).collect();
                for key in cancelled {
                    self.pending_regions.remove(&key);
                    self.stats.async_cancelled += 1;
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
        self.stats.async_cancelled += (self.pending.len() + self.pending_regions.len()) as u64;
        self.pending.clear();
        self.pending_regions.clear();
        self.covered.clear();
    }

    /// Tell the JIT whether the caller already holds an active [`HwDnGuard`] (`FPCR.FZ` /
    /// `MXCSR.FTZ|DAZ`) for the enclosing run loop, avoiding per-run FP control register writes.
    pub fn set_hw_dn_scoped(&mut self, active: bool) {
        self.hw_dn_scoped = active;
    }

    /// Whether the caller holds an active [`HwDnGuard`] (see [`Jit::set_hw_dn_scoped`]).
    #[must_use]
    pub const fn hw_dn_scoped(&self) -> bool {
        self.hw_dn_scoped
    }

    /// Run block `id` on `cpu`, advancing devices through `host` as the steps require.
    ///
    /// # Panics
    /// If `id` has been invalidated since it was returned by [`Jit::lookup`].
    pub fn run<H: JitHost>(&mut self, id: BlockId, cpu: &mut Cpu, host: &mut H, start: Start, chain: Chain) -> RunOutcome {
        let code = self.entries[id.0 as usize].as_ref().expect("block id is live").func;
        // Cranelift code is the run's function; a hand-written fragment runs through the entry stub.
        let (func, entry) = match &self.hand {
            Some(hand) => (hand.stubs.entry, code),
            None => (code, 0),
        };
        // SAFETY: `func` is a `BlockFn`: the entry of a function that `worker::build` defined and
        // finalized with that signature (`codegen::compile_region`), or the published entry stub.
        // Its code lives in a module or arena that outlives the entry (see `Jit::install`).
        let func: BlockFn = unsafe { std::mem::transmute::<*const u8, BlockFn>(func as *const u8) };
        // The RAM map follows the banks the bus has now; it is rebuilt only when they change (the
        // banks keep their size and host memory for the life of the bus, so this is a compare).
        let regions = host.bus().ram_regions();
        if self.ram.as_ref().is_none_or(|r| r.regions != regions) {
            let code_bits = host.bus().code_page_bits();
            self.ram = Some(RamMap {
                regions,
                map: Box::new(runtime::ram_map(&regions)),
                write_map: runtime::write_map(&regions, code_bits),
                window: runtime::WindowMap::of(&regions, code_bits),
            });
        }
        let ram = self.ram.as_ref().expect("built above");
        let map: *const [u64; runtime::RAM_MAP_LEN] = &raw const *ram.map;
        let write_map: *const [u64; runtime::WRITE_MAP_LEN] = &raw const *ram.write_map;
        let stops = self.stops.as_ptr();
        let outcome = runtime::execute(
            func,
            cpu,
            host,
            start,
            chain,
            &mut self.links,
            &mut self.link_hits,
            &self.jumps,
            map,
            write_map,
            &ram.window,
            stops,
            self.hw_dn_scoped,
            entry,
            self.region_hot,
        );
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
        let region = Region::single(pc, key, steps).on(bus);
        self.define(bus, &region, false)
    }

    /// Form the region plan whose entry is `(pc, key)`, respecting loop/extra stops.
    fn build_region_plan<B: Bus>(&self, bus: &mut B, pc: u32, key: Key) -> Option<Region> {
        if self.loop_stops && !self.proven_idle_stops.is_empty() {
            let mut stops = self.extra_stops.clone();
            stops.extend(self.proven_idle_stops.iter().copied());
            Region::form_with_stops(bus, pc, key, &stops)
        } else {
            Region::form_with_stops(bus, pc, key, &self.extra_stops)
        }
    }

    /// Form the region whose entry is `(pc, key)`. `None` when it cannot be formed or compiled.
    fn form_region<B: Bus>(&mut self, bus: &mut B, pc: u32, key: Key) -> Option<u32> {
        if self.live >= MAX_LIVE {
            return None;
        }
        let region = self.build_region_plan(bus, pc, key)?;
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
        let target = match (&mut self.cranelift, &mut self.hand) {
            (Some((module, helper)), _) => Target::Cranelift(module, *helper),
            (None, Some(hand)) => Target::Hand(&mut hand.arena),
            (None, None) => unreachable!("a JIT has a code generator"),
        };
        let built = match worker::build(target, &name, region, hot, self.profile, self.block_timing, false) {
            Ok((built, _)) => built,
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    eprintln!("jit: block {pc:08x} not compiled: {e}");
                }
                self.stats.compile_failures += 1;
                return None;
            }
        };
        self.stats.compile_nanos += built.nanos;
        Some(self.install(bus, region, is_region, built))
    }

    /// Enter finished code under the entry of `region` and the pages of its units, mark those pages
    /// as code pages, and make the entry visible to lookups. Returns its id.
    fn install<B: Bus>(&mut self, bus: &mut B, region: &Region, is_region: bool, mut built: Built) -> u32 {
        let head = &region.units[0];
        let (pc, key) = (head.pc, head.key);
        // `built.func` is code that `worker::build` made in a module or arena that outlives the entry.
        // That generator is the cache's own (replaced only by `flush`, which removes the entries
        // first) or a worker's (replaced only by a flush, and dropped after the cache is, see
        // `Jit::set_async`).
        let func = built.func;
        let pages = region_pages(region);
        for &page in &pages {
            bus.mark_code_page(page << 12);
            if let Some(ram) = self.ram.as_mut() {
                ram.mark_code_page(page);
            }
        }
        let info = BlockInfo { steps: head.steps.len() as u32 };
        let steps: Vec<StepInfo> = region.units.iter().flat_map(|u| u.steps.iter().copied()).collect();
        for st in steps.iter().skip(1) {
            *self.interior.entry(st.pc).or_default() += 1;
        }
        for pc in codegen::loop_heads(&steps) {
            *self.head_uses.entry(pc).or_default() += 1;
        }
        if self.loop_stops {
            for pc in codegen::loop_heads(&steps) {
                if !self.suppressed_stops.contains(&pc) {
                    set_stop(&mut self.base_stops, pc);
                    add_head(&mut self.stop_heads, pc);
                    self.stop_at(pc);
                }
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
            aliases: Vec::new(),
            alias_of: None,
            counters: std::mem::take(&mut built.counters),
            kinds: std::mem::take(&mut built.kinds),
            runs: 0,
            early: 0,
        };
        let id = self.alloc_entry(entry);
        if is_region {
            self.regions.insert((pc, key), id);
            let slot = direct_slot(pc, key);
            if self.direct[slot].pc == pc && self.direct[slot].key == key && self.direct[slot].id != EMPTY {
                self.direct[slot].id = id;
                self.links[slot] = Link { pc, key_steps: Link::pack(key.0, info.steps), func };
                self.arm(slot);
            }
            self.stats.regions_formed += 1;
            self.stats.region_units += region.units.len() as u64;
            self.install_region_aliases(id, region, func, &built.heads);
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

    fn alloc_entry(&mut self, entry: Entry) -> u32 {
        if let Some(id) = self.free.pop() {
            self.entries[id as usize] = Some(entry);
            id
        } else {
            self.entries.push(Some(entry));
            (self.entries.len() - 1) as u32
        }
    }

    /// Register the entry units of `region` other than its head as aliases of `primary_id`. An alias
    /// enters at its unit's head: `heads[u]` when the backend gives each unit its own entry
    /// (hand-written), else `func`, which finds the unit from the CPU's PC (Cranelift).
    fn install_region_aliases(&mut self, primary_id: u32, region: &Region, func: usize, heads: &[usize]) {
        let entry_units = region.entry_units();
        let mut aliases = Vec::with_capacity(entry_units.len().saturating_sub(1));
        for &u_idx in entry_units.iter().skip(1) {
            let u = &region.units[u_idx];
            if self.regions.contains_key(&(u.pc, u.key)) {
                continue;
            }
            let alias_info = BlockInfo { steps: u.steps.len() as u32 };
            let func = heads.get(u_idx).copied().unwrap_or(func);
            let alias_id = self.alloc_entry(Entry {
                pc: u.pc,
                key: u.key,
                info: alias_info,
                pages: Vec::new(),
                func,
                steps: Vec::new(),
                region: true,
                no_region: true,
                aliases: Vec::new(),
                alias_of: Some(primary_id),
                counters: Box::new([]),
                kinds: Vec::new(),
                runs: 0,
                early: 0,
            });
            self.regions.insert((u.pc, u.key), alias_id);
            let slot = direct_slot(u.pc, u.key);
            if self.direct[slot].pc == u.pc && self.direct[slot].key == u.key && self.direct[slot].id != EMPTY {
                self.direct[slot].id = alias_id;
                self.links[slot] = Link {
                    pc: u.pc,
                    key_steps: Link::pack(u.key.0, alias_info.steps),
                    func,
                };
                self.arm(slot);
            }
            aliases.push(alias_id);
        }
        if !aliases.is_empty()
            && let Some(primary) = self.entries[primary_id as usize].as_mut()
        {
            primary.aliases = aliases;
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(primary) = self.entries.get(id as usize).and_then(|e| e.as_ref()).and_then(|e| e.alias_of) {
            self.remove(primary);
            return;
        }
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
        for pc in codegen::loop_heads(&entry.steps) {
            if let Some(n) = self.head_uses.get_mut(&pc) {
                *n -= 1;
                if *n == 0 {
                    self.head_uses.remove(&pc);
                    if self.loop_stops {
                        self.gone_heads.push(pc);
                    }
                }
            }
        }
        for alias_id in entry.aliases {
            if let Some(alias) = self.entries[alias_id as usize].take() {
                let akey = (alias.pc, alias.key);
                if self.regions.get(&akey) == Some(&alias_id) {
                    self.regions.remove(&akey);
                }
                let aslot = direct_slot(alias.pc, alias.key);
                if self.direct[aslot].id == alias_id {
                    self.direct[aslot].id = EMPTY;
                }
                if self.links[aslot].func == alias.func {
                    self.links[aslot] = Link::default();
                }
                self.disarm(alias.pc, alias.func);
                self.free.push(alias_id);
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
        if self.links[slot].func == entry.func {
            self.links[slot] = Link::default();
        }
        self.disarm(entry.pc, entry.func);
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

    /// Drop the jump to `func` at `pc`, whose entry goes.
    fn disarm(&mut self, pc: u32, func: usize) {
        let jump = &mut self.jumps[runtime::jump_slot(pc)];
        if jump.func == func {
            *jump = runtime::NO_JUMP;
        }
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
        let heads = self.head_uses.drain().map(|(pc, _)| pc);
        if self.loop_stops {
            self.gone_heads.extend(heads);
        }
        self.entries.clear();
        self.free.clear();
        self.index.clear();
        self.regions.clear();
        self.by_page.clear();
        self.pending.clear();
        self.pending_regions.clear();
        self.covered.clear();
        self.interior.clear();
        self.failed.clear();
        self.direct.fill(Direct { pc: 0, key: Key(0), id: EMPTY });
        self.links.fill(Link::default());
        self.link_hits.fill(0);
        self.jumps.fill(runtime::NO_JUMP);
        self.ram = None;
        self.live = 0;
    }

    /// Drop every block and start a new module or arena, which releases the generated code. The
    /// entries and the link table are cleared first, so no live entry points into the old code.
    /// The hand-written backend's entry stub stays: it lives in an arena of its own.
    fn flush(&mut self) {
        self.clear();
        self.stats.flushes += 1;
        if let Some(worker) = &self.worker {
            worker.reset();
            return;
        }
        if let Some(hand) = self.hand.as_mut() {
            match hand::arena::Arena::new() {
                Ok(arena) => hand.arena = arena,
                Err(e) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        eprintln!("jit: cannot restart code generation: {e}");
                    }
                }
            }
            return;
        }
        match codegen::new_module() {
            Ok(module) => self.cranelift = Some(module),
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    eprintln!("jit: cannot restart code generation: {e}");
                }
            }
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
        }) && u.pool.iter().all(|(&(addr, width), &val)| {
            let phys = addr & 0x1FFF_FFFF;
            if !bus.is_plain_memory(phys, false) {
                return false;
            }
            if width == 4 {
                bus.read32(phys) == val
            } else {
                i32::from(bus.read16(phys).cast_signed()).cast_unsigned() == val
            }
        })
    })
}

/// Debug and profiling builds only: a release build has no block profile to print.
#[cfg(any(debug_assertions, feature = "profiling"))]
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

/// The bit of `pc` in the stop bitmap.
fn stop_bit(pc: u32) -> usize {
    (pc >> 1) as usize & (runtime::STOP_BITS - 1)
}

/// Note that the loop head `pc` uses its stop bit.
fn add_head(heads: &mut HashMap<usize, Vec<u32>>, pc: u32) {
    let at = heads.entry(stop_bit(pc)).or_default();
    if !at.contains(&pc) {
        at.push(pc);
    }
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
