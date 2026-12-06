# SH-4 JIT design

Goal: run the XT firmware at ≥ 3× real time in the live window. One audio block (32 frames at
44.1 kHz) is 174 150 cycles at 240 MHz, so 3× needs ≥ 720 M emulated cycles/s on top of DMA,
video and the ESP DSP. The interpreter does about 45 M at the play screen. Target for the JIT:
≥ 1 G cycles/s at play. Status and numbers are at the end of this file.

The JIT must be **exact**: for the same inputs, a run with the JIT produces the same CPU state,
the same `steps`, `cycles` and `retired` counters, the same device state and the same output
(screenshot, audio capture, ESP log) as the interpreter. All checks compare the two modes inside
one binary (`--jit` against no `--jit`), never against stored hashes, so device-model changes
made elsewhere do not break the comparison. That is the guarantee of **exact timing**, the default
of `Jit` and `Machine`. The engine runs **block timing** instead, which keeps every instruction
exact but lets device events land up to one compiled unit late (see *Timing modes*).

## Crate layout

* `crates/jit` (package `sh4-jit`): block discovery, block cache, Cranelift code generation,
  dispatcher helpers. Depends on `sh4` and the Cranelift crates. This is the only crate allowed
  to use `unsafe`; every `unsafe` block carries a `// SAFETY:` comment.
  * `discover.rs`: which steps a block holds (and where a block continues past a branch).
  * `inline.rs`: inline code per instruction (`plan`, `Vars`, the effects), and the helper calls.
  * `footprint.rs`: per-opcode footprint of a helper step (which cacheable registers it reads and
    writes), and its test.
  * `regcache.rs`: the register cache (`RegCache`), the per-function invariants (`Consts`).
  * `codegen.rs`: block functions, side exits, chaining, native loops, the two-pass emission.
  * `runtime.rs`: the step thunk, the wrapping bus with the exit rule, the chain trampoline.
  * `worker.rs`: the compile threads of the asynchronous mode (see *Asynchronous compilation*).
  * `lib.rs`: the cache (`Jit`), keys, statistics, the profile report.
  * `tests.rs`: differential tests against the interpreter (fixed programs, directed family tests
    and random programs).
* `sh4` stays safe. It provides `Cpu::step_at` and `sh4::cpu::jit_layout` (field offsets).
* `machine` stays safe. It owns the dispatcher (`run_unit`, `exec_block`, `next_block`) and the
  host hooks.

## Execution model

Guest code is cut into **blocks**: straight-line runs of *steps* starting at a PC. A step is
what `Cpu::step` executes: one instruction, or a delayed branch together with its slot. A block
ends after:

* a delayed branch (BT/S, BF/S, RTS, JMP, JSR, BRAF, BSRF, RTE), or BRA and BSR whose target is
  not on the block's page or is already in the block (see *Superblocks*),
* any step that writes SR (LDC/LDC.L to SR), FPSCR (LDS/LDS.L FPSCR), executes SLEEP, TRAPA, an
  illegal or FPU-disabled instruction, or
* `MAX_BLOCK_STEPS` (64) steps, or the end of a 4 KiB page (no block crosses a page).

A delayed branch's slot that changes SR or FPSCR, or changes the key (FRCHG/FSCHG), also ends the
block (and such a slot runs on the helper).

FRCHG and FSCHG do not end a block (see *Key* below). In a FD block they do end it, because they
raise the FPU-disabled exception.

Blocks are compiled only from RAM (both banks) and NOR flash. Any other PC is interpreted.

### Superblocks

A block continues through a conditional branch and through a static branch, so that most blocks
are longer than the branch-to-branch runs of the code:

* **BT and BF** (not delayed): the fall-through is the next step of the same block. The taken
  side is a **side exit**: the step's PC and run state are set for the target, the registers are
  flushed, and the block leaves, chaining to the target under the block's key when the budgets
  allow (`codegen::side_branch`). The not-taken path finishes the step and jumps to the block where
  the next step starts (its own head block, so that a native loop back to that step does not run
  this step's bookkeeping again).
* **BRA and BSR** (delayed, static target): the block continues at the target when the target is
  on the same page, is not already in the block (a loop back is the native-loop rule, which needs
  the branch as the last step), and the slot does not end the block.
* BT/S and BF/S stay block enders: their not-taken successor is the slot as its own step.

A block's path can run through all of its steps, so its step count (`BlockInfo::steps`, used by
the step budget checks) is all of them. Its cycles are not checked as a whole: in exact timing each
step checks its own (see *Exit rule*); in block timing none does (see *Timing modes*).

### Key

A block is keyed by `(pc, key)`, where the key packs the FPSCR and SR bits the code depends on:

| bit | meaning | how the code uses it |
|---|---|---|
| 0 | FPSCR.PR | FPU ops inline only when clear |
| 1 | FPSCR.SZ | FMOV transfer size: one FR register when clear, a register pair (DRn, or XDn for an odd number) and an 8-byte access when set |
| 2 | FPSCR.FR | which FR bank the code addresses |
| 3 | SR.FD | FPU instructions raise an exception (helper); FPSCR/FPUL forms helper |
| 4 | SR.RB | not used by inline code (the key keeps it) |
| 5 | SR.MD | privileged forms inline only when set; footprint of privileged ops |
| 6 | FPSCR.DN | denormal flush on FPU inputs and results (compile-time, no run-time check) |

Inside a block the key changes only at FRCHG (bit 2 toggles) and FSCHG (bit 1 toggles). Each
step is compiled under the key the block has reached at that step, and the block's last key is
the key its chained successor is looked up with. The block's entry key does not change.

### Exit rule (what keeps it exact)

This section describes exact timing. Block timing keeps the exits below and the step budget, and
replaces the cycle rule in item 2 (see *Timing modes*).

The interpreter checks for interrupts before every step and advances devices after every step.
The JIT checks interrupts only before a block, and advances devices only at the end of a run (and
at mid-run syncs). That is exact because nothing a step can observe changes inside a run:

1. no interrupt is acceptable now (`SR.BL = 1`, or `pending_interrupt()` is `None` or not above
   IMASK) and the CPU is not sleeping (checked by the dispatcher before a run);
2. every step of a run ends strictly before the next device event (`Machine::event_cap`, which
   includes `stop_at`), and the run's step count fits the caller's step limit. A run is a chain of
   blocks and native loop passes. Each entry (the dispatcher's, a chain, a region edge, a loop
   pass) checks that its first step fits, `cycles + MAX_STEP_CYCLES < cycle_limit` (2 cycles, a
   delayed branch with its slot), and that all its steps fit the step limit. Every later step of
   the unit checks the cycle limit itself before it runs: when `cycles + its cycles >=
   cycle_limit`, the run leaves there, with the CPU exactly as after the previous step. So a run
   stops at the last step that ends before the event, and the dispatcher interprets only the step
   that crosses it (or, after an entry check, a one-cycle step that would end one cycle before it).

A run **exits after the current step** when that step:

* touched anything other than plain RAM or flash array reads (MMIO, P4, NAND, video, ESP,
  flash command writes): before the access the host brings devices up to the exact cycle of that
  step (`cycles at run start + cycles of earlier steps`), sets `board.pc` and `board.step`, then
  performs the access;
* wrote a RAM page that holds compiled code (self-modifying code or code loading);
* raised an exception or slept.

A delayed branch whose slot changes SR, FPSCR (LDS/LDC) or sleeps is a helper step and is never
chained or looped over (`may_chain_after` looks at the slot too). Before this rule existed, such a
slot let the successor run under the old key; `delayed_slot_*_does_not_chain_under_old_key` tests it.

After a run the dispatcher adds the run's steps and cycles to the machine counters and advances
devices for the part not yet advanced. If anything forced a mid-run sync, the cached event cap and
interrupt state are recomputed before the next run.

Device advances are lazy (`crates/machine/src/lazy.rs`): an advance that ends before the devices'
next due cycle (the first cycle at which advancing would do more than move counters: a timer or
serial event, a DMA countdown or queued job, a UART event, an IRL raise, a DSP frame, a panel poll
with work) only records how far the devices lag, and the event cap and the pending interrupt come
from caches. Every device access (the same set the exit rule syncs for) first brings the devices
to its cycle and invalidates the caches, as do full advances, interrupt acknowledges and the start
and end of each run call. The results are the eager ones bit for bit; debug builds (and the
`lazy-check` feature) compare every cached value and every flush with an eagerly advanced shadow.

Otherwise the dispatcher falls back to `Machine::step()` (the interpreter) for one step. That
path takes interrupts, handles sleep, and covers short budgets and uncompiled PCs.

### Chaining, side exits and native loops

When a block finishes its last step without exiting, it can continue in one of two ways, decided
at compile time from the last step (the cycle tests below are those of exact timing; block timing
tests `cycles < cycle_limit` instead, see *Timing modes*):

* **Native loop.** When the last step is a branch with a static target (BT/BF/BT.S/BF.S, BRA,
  BSR) and the target is the start of an earlier step of the same block, with the same key at
  that step, the block jumps back to that step's code when the CPU's PC is the target and the
  budget allows another pass (`cycles + MAX_STEP_CYCLES < cycle_limit`, `steps + pass steps <=
  step_limit`, the same rule as chaining). A pass re-runs the steps from the target to the end;
  the back-edge enters that step's own cycle check, so every step of the pass still checks the
  limit.
* **Chain.** Otherwise the block looks up the link for the CPU's PC under its exit key in the
  direct-mapped table (`Link`), and returns that block's entry when it is linked and the same
  budgets allow it. The trampoline in `runtime::execute` calls it.

Both paths use the same budget rule, and every step after a unit's first checks its own cycles, so
no step runs where the interpreter would stop. A mid-block conditional (see *Superblocks*) is a side
exit with the chain rule above; its not-taken path reaches the next step's cycle check.

### Timing modes

The cycle rule is chosen per `Jit` (`Jit::set_block_timing`) and per `Machine`
(`Machine::set_block_timing`, forwarded to the JIT and applied to a JIT enabled later). It is
compiled into the code (`codegen::entry_margin`), so changing it flushes the cache; the compile
workers get the mode with each job (`worker::Job::block_timing`), and a result of the old mode is
dropped by its request id like any cancelled request.

* **Exact timing** (the default of `Jit` and `Machine`, and what every test and oracle compares
  with the interpreter): a unit is entered (by the dispatcher, a chain, a region edge or a native
  loop back-edge) only while its first step fits, `cycles + MAX_STEP_CYCLES < cycle_limit`, and every
  later step checks `cycles + its cycles < cycle_limit` before it runs (`codegen::emit_step_fits`).
  The dispatcher interprets the unit when the block's first step would reach the next event
  (`Fallback::EventCap`). A run stops exactly where the interpreter's devices would act, so the
  results are the interpreter's bit for bit.
* **Block timing** (`Options::jit_block_timing`, the engine's default; the dsp56300 JIT works the
  same way): a unit is entered while the run has not reached its limit, `cycles < cycle_limit`, and
  runs to its end (or to an exit it has anyway: a device access, a code-page write, an exception, a
  taken side exit). No step checks the cycle limit. The dispatcher runs a compiled block whenever
  it may run one at all (CPU awake, no acceptable interrupt, the steps fit) and the clock is before
  the next event `cap`, with `cap` as the run's limit; only at `now >= cap` does it interpret
  (`Fallback::EventCap`, rare). The step budget is unchanged (whole-unit step counts at every entry).

What block timing guarantees: every step computes exactly what the interpreter computes from the
state it sees, and the counters (`steps`, `cycles`, `retired`) count exactly the steps that ran. A
run ends at most one unit (64 steps, 128 cycles) past its limit. A step that touches a device first
brings the devices to its own cycle (`Wrap::sync`), handling the events it has passed, and ends the
run; otherwise the events whose time has passed are handled by the device advance at the end of the
run (`exec_block`). Interrupts they raise are taken at the next dispatcher unit, as always.

What it trades: an event (a timer underflow, an IRL raise, a DMA completion, a DREQ-paced DSP frame,
a panel reply, the caller's `stop_at`) is handled up to one unit late, so code that reads RAM a
DMA frame writes may see it one unit later, and an interrupt is taken up to one unit later, than on
the interpreter. `Machine::run_cycles(target)` may end up to one unit after `target`; its callers
loop `while cycles < end`, so they tolerate it, and MIDI queued for a cycle is delivered at the
first stop at or after it. The output is therefore no longer the interpreter's bit for bit (the
firmware oracle checks that it stays within 1 dB of the exact run, window by window, and that two
block-timing runs are identical). With the synchronous compiler the result is deterministic. With
the compile workers it depends on when a block's code is installed (an interpreted unit stops at
its single step, a compiled one at its unit's end), so it is not reproducible from run to run.

Measured (`jit_bench`, 5 rounds of 4 s with chords, same binary, the two modes alternated twice):
block timing 301.9 and 313.8 ms per emulated second (fastest round), exact timing 482.0 and
450.0. Interpreted fallback steps fall from about 40 400 to 7 200 per emulated second, and the
timed rounds compile 279 to 898 new entries each in exact timing (entries at the places where an
event stopped a run), 6 to 16 in block timing. The firmware oracle's chord (2.5 s, 110 250
frames) is bit-identical to the exact run up to frame 109 200; 965 frames after it differ, by
0.00006 dB at most per 0.1 s window.

Unchanged by the mode: idle-loop observation and skipping (`observe_and_skip`, `try_cached`,
`skip_proven`, `jump_proven`, `skip_sleep`) run on the interpreter and stop exactly before the next
event, and treat an event cap already passed (`stop_at` behind the clock) as no room; loop stops,
HD-graphics hook stops (`extra_stops`, `observe_hd_gfx`) and the PC sampler (`HOT_PERIOD`) are step
or PC boundaries, which block timing does not move.

### Cycle and step accounting

Exactly as `Cpu::step`: 1 cycle for a non-branch step or an exception at a non-slot instruction,
2 for a delayed branch with its slot (also when the slot faults). `retired` counts instructions as
`exec_one` does. Every step adds its own values; a loop pass therefore adds exactly the steps it
runs.

### Run state in variables

While a block runs, the run totals (`cycles`, `steps`, `last_pc` in the context) and the CPU's
`retired`, `pc`, `cur_pc` and `in_slot` live in Cranelift variables (`inline::Vars`). Memory is
written back (`Vars::store`) before every helper call and before a chain or the return, and read
back (`Vars::load`) after a helper call and at block entry. So memory is always exact at the
points where something else can look at it.

### Calling convention

Compiled blocks and the step helper (`jit_step`) use the System V convention on Windows x86_64
(`codegen::jit_call_conv`; `BlockFn` and `jit_step` are `extern "sysv64"` there), the host default
elsewhere. The Windows x64 convention makes XMM6-XMM15, RSI and RDI callee-saved, and blocks keep
guest FR registers in XMM registers, so each block saved and restored them: compiling the JIT's FPU
test blocks for `x86_64-pc-windows-msvc` gave 7.8 XMM saves per function (plus RSI/RDI) against 0.7
for `x86_64-unknown-linux-gnu`. With System V the Windows code is byte-for-byte the Linux size.
Blocks are entered about 11 million times per emulated second.

### Register cache

Guest registers are cached in Cranelift variables too (`regcache::RegCache`): R0–R15, T (SR bit
0, as a 0/1 value), PR, FPUL, and FR0–FR15 of both physical banks (the key says which bank the
code addresses). Other SR bits, FPSCR, GBR, MACH and MACL stay in memory; inline code reads
FPSCR only through the toggle of FRCHG/FSCHG.

Per compiled function:

* **Entry block.** The invariants are loaded once (`Consts`): the CPU pointer, the two RAM banks'
  base, length and host pointer, and the code-page bitmap. They come from the run's `BlockCtx`,
  which `runtime::execute` fills once per run, so the values hold for the whole call. Then every
  held register is defined from the CPU.
* **Inline code** reads and writes the variables only (`RegCache::get` / `set`). A register that
  is not held goes to memory, so the cache never changes what is computed.
* **Before a helper call, an exit or a chain** `RegCache::flush` stores the dirty registers (the
  ones the inline code writes) to the CPU; T is merged into SR. The run state is stored too.
* **Helper calls** use the footprint of the step (`footprint.rs`). Before the call, only the dirty
  registers the step may read or write are stored (`flush_regs`). After it, only the held registers
  the step may write are read back (`reload_regs`). Reloading every held register after a narrow
  flush loses dirty values that were not stored, so the reload is narrowed with the flush.
* **Footprints.** `Footprint::of_step` gives the read and write masks of a helper step, by opcode,
  from the instruction word. A step that can raise an exception (a word or longword access that may
  be misaligned, a privileged instruction in user mode, an FPU instruction with SR.FD set, an
  illegal slot, TRAPA, ILLEGAL) has the full footprint: the exception path swaps R0–R7 with their
  bank copies and reads R15, so every register must be stored and read back. Double-precision FR
  operands use every FR register; FMOV FRm,FRn with SZ = 1 uses the two words of each pair (the
  other bank for an odd register number), and the FMOV memory forms, with either SZ, can raise
  an address error and so have the full footprint. Writes are conservative: a
  register the step may write is also flushed before the call, because a conditional write must
  keep the cached value when it does not happen.
* **Native loop back-edges** keep the variables live through the SSA phis: no flush unless the
  budget check exits.
* **Every exit** (the helper's exit flag, the budget exits, the end of the block, a side exit with no
  chain) flushes first, so the CPU is exact when `execute` returns.

Held and dirty sets come from two emissions of the block. The first holds nothing and records
every register the inline code reads and writes (`Touch`). The second holds exactly those (dirty:
the written ones). The code generator checks that the two emissions recorded the same accesses,
or the block is not compiled. So the sets never have to be written by hand, and a missed register
cannot be dropped silently. Helper steps do not touch the cache in the first emission, so their
footprints do not change the held sets.

The IR verifier runs in tests and debug builds only (`enable_verifier`).

#### FR registers and the DN flush (phase 7)

FR registers are f32 variables, so single-precision arithmetic runs in FP registers. Bits move
between the register files only where a view needs them: `RegCache::get` (the integer view, used by
FPUL and the integer forms) bitcasts, and memory is accessed as f32 (`ldr s`/`str s`), so FMOV is a
copy from one f32 variable to another. A move never changes bits. The arithmetic is the same ARM64
instruction the interpreter's `f32` operation compiles to, operand order included, so NaN payloads
match (`exec_fpu` does not canonicalise NaNs, and Cranelift's NaN canonicalisation is off).

The DN flush of an operand or a result (`inline::flush_f32`) is: a denormal (0 < |x| < 2^-126)
becomes `x * +0.0`, its signed zero; no other value changes (a zero is its own signed zero, a NaN
is unordered with the comparison, an infinity is not below the smallest normal). It is applied only
when the key has DN set, which is a compile-time fact.

Each FR register also has a compile-time fact, `RegCache::is_unflushed`: its value is unaffected by
the flush (its exponent is not zero, or it is a zero). The fact is set by a flushed result, FLDI0,
FLDI1, FABS, FNEG and FMOV of a fact-carrying register; cleared by FMOV loads, FSTS, and every helper
step for the registers its footprint writes. Where two paths join (the slow path of a memory access,
the memory-slot path of BT/S and BF/S), a fact holds after the join only if both paths keep it. An
operand whose fact holds is used without the flush. Facts are reset at a unit head (a region edge
enters it) and at a native loop's head (the loop is entered from its end as well as from the step
before it). A fixed point over the pass to keep facts across the loop head was tried and gave
nothing for the play loop, because the loop is entered with the operands from memory.

### RAM map

The RAM map has 256 entries, one per 16 MiB of the 32-bit address space (`addr >> 24`). Each
entry is the host pointer of the chunk when a RAM bank covers the whole chunk; the P0–P3 mirrors of
a chunk (the physical address is `addr & 0x1FFF_FFFF`) share it. P4 and chunks that are not whole
RAM are null. An inline access loads its entry, and a null entry, a misaligned address or a store to
a code page takes the helper, which is exact for every address. `runtime::ram_map` builds the map;
`Jit::run` keeps it in the cache (`Jit::ram`) and rebuilds it only when `Bus::ram_regions` differs from
the banks it was built from (phase 8). The run context holds a pointer to the map, and a compiled
function reads it through `Consts::ram_map`, loaded once in the entry block. A bank that does not
cover a whole chunk (for example an 8 MiB bank at 0x08000000) leaves its accesses on the helper.

### Invalidation

`Board` owns the RAM, so it tracks code pages: a bitmap of 4 KiB physical pages that hold compiled
code and a list of dirty pages. Every RAM write path checks the bit; on a hit it clears the bit
and records the page. The JIT drains the list after every run and discards all blocks on those
pages. Any flash write discards all flash blocks.

## Asynchronous compilation

Code generation (about 0.9 ms per block) can run on a worker thread, so the emulation thread never
generates code. `Jit::set_async(true)` starts it (`crates/jit/src/worker.rs`); the engine uses it
by default (`Options::jit_async`, `host_sim --jit-sync` turns it off), `poc --jit-async` selects it
and `poc --jit` keeps the synchronous path.

* **Who does what.** The emulation thread discovers the block (`discover`, which reads guest
  memory), marks its pages as code pages, and sends a `Region` (plain data: steps and keys) to the
  worker. The worker owns the only Cranelift module; it runs the same `codegen::compile_region` and
  finalizer as the synchronous path (`worker::build`), and returns the function's address with its
  counters and the region. Code is never called on the worker, and the module never leaves it, so
  nothing in the module has to be `Send`.
* **While a request is pending**, lookups of its entry return `None`. The dispatcher then
  interprets the block's first step (`Machine::run_unit`'s fallback). Interpreted and compiled code
  give the same results, so the block runs in the interpreter until its code is installed.
* **Install.** Each lookup first installs the finished requests (`Jit::accept`). A result is
  installed only when its request is still pending under the same id: ids are never reused, so a
  result for a cancelled or superseded request is dropped. It is also checked against the guest
  memory it was discovered from (`steps_match`: plain memory, the same opcodes and delay slots); a
  mismatch is counted as `async_stale` and dropped. The installed entry is wired exactly as a
  synchronous compile is (index, direct cache, link table, code pages, loop stops).
* **Invalidation.** Requests cover pages, and a page is marked as a code page when its request is
  queued, so a store into it is seen. The machine drains dirty pages before every lookup
  (`run_unit`), and `invalidate_pages` cancels the pending requests on those pages;
  `invalidate_all` (flash writes) cancels all of them; a flush (cache full) clears the requests and
  resets the worker's module, and its results are dropped by id. So a result that could be stale is
  never installed.
* **Shutdown.** Dropping the `Jit` sets a cancel flag, drops the channel, and joins the thread after
  the job in progress; queued jobs are not compiled. A panic in code generation fails that request
  only (`catch_unwind`); the block stays interpreted.
* **Threads.** `SH4_JIT_WORKERS` compile threads (default 2), each with its own module; requests
  are dealt to them in turn. A reset (flush) starts a new module on every thread. The engine narrows
  to one thread once the warm-up queue has drained (`Jit::set_compile_threads`); the idle threads
  keep their code.
* **Covered PCs.** While a request is pending, the PCs of its steps are *covered*: a lookup at one
  of them is answered "interpret" without a new request. Without this, every interpreted step
  requested a block at its own PC, which is 2–3× the compiles the synchronous path makes.
* **Entries inside live blocks.** A lookup at a PC that is a step of a live block (not its entry),
  made right after interpreted steps (no compiled run finished since the previous lookup), counts
  1 toward `hot_after * ENTRY_WEIGHT` (1024); every other lookup counts `ENTRY_WEIGHT`, so `hot_after`
  of them compile an entry as before. This is the host interpreting on from the middle of a block
  that a step limit stopped (or, before compiled code stopped exactly at the cycle limit, an event
  boundary: `next_block` returned "interpret" when the block's worst case would reach the next
  device event): each following step is looked up
  in turn, and each PC reached that way used to be compiled as a block of its own, a copy of the
  rest of a block that was already compiled. The interpreter finishes the block's remaining steps
  (a few steps per stop, 64 at most); a tail that stops land on thousands of times is still compiled.
  Exactness does not depend on it: it only changes when an entry is compiled. It is not applied
  when `hot_after` is 1 (the warm-up, and the engine's default `Options::jit_hot_after`).
* **Regions** are not formed in this mode (`region_hot` has no effect while the worker is on).
  Region formation runs on the calling thread, and the point of this mode is to keep compiles off it.
* **Warm-up.** `engine::warm::precompile` calls `lookup` for every entry point of the warm list.
  With the worker that only queues the compiles, so warm-up returns at once and the blocks are
  installed as the workers finish them, while audio plays. (The alternative, waiting for the queue
  to drain before the engine reports ready, is 2 s instead of 0.3 s and was not better for dropouts
  under load; see *Measurements*.)
  The learned list (`{hash}-v{SNAPSHOT_VERSION}-jit-learned.keys` in the cache directory) holds the
  entry points the live JIT compiled in earlier sessions, such as program changes in the user's own
  sounds, which the scripted session does not reach. The worker saves it every 60 s while playing
  (when the JIT has compiled since the last save) and when the engine stops, merged with the previous
  file and capped at 32,768 entries. The next start precompiles it after the scripted list.
* `Jit::wait_pending` blocks until every job sent to the workers has been answered and handled.
  Tests and tools use it; the emulation thread does not.

Exactness: the code is the same code (one generator, one region, one `build`), and the interpreter
is the reference while a block is pending, so the run is the same run. The oracles and the tests
check this: `async_random_programs_match_interpreter` (200 random programs, the dispatcher
alternates between waiting for installs and interpreting), the store-while-pending and
changed-bytes tests, and the play and boot oracles (byte-identical between no JIT, `--jit`, and
`--jit-async`, three runs of the async mode).

### Measurements (async compilation)

`host_sim`, 60 s at 48 kHz / 256 frames, the chord-program scenario, warm cache, release build on
this machine (shared with other work, so the numbers carry noise). Underrun frames are the engine's
own count; `dropouts` counts runs of exact digital silence and is not an underrun (the two runs
seen in the async mode follow a note decaying to zero).

| mode | engine ready | underrun frames (60 s) | underrun frames, first 3 s after first note | underrun frames, `--load 4` |
|---|---|---|---|---|
| synchronous (`--jit-sync`) | 16.3 s | 68 782 (2.65 %) | 0 | 69 021 (2.66 %) |
| async, warm-up queued (default) | 0.30 s | 0 (two runs) | 0 | 0, 0, 0 (three runs) |
| async, warm-up waits for the workers | 2.2 s | 0 (one run) | 0 | 216 and 27 197 (two runs) |
| async, one worker, no covered PCs (earlier build) | 0.3 s | 90 217 (3.5 %) | 62 348 | not run |

Synchronous underruns come in bursts where the program changes compile new code on the emulation
thread: at 10, 14, 30, 32 and 50 to 55 s, 68 782 frames in all, while the sync run compiled 8 370
blocks (349 in the first 10 s). The async runs have no such second in any run.

Load-to-ready is the cache's entry-point file plus the handover: 0.3 s with the cache. Without the
cache the first start takes 48.5 s (boot, and the unpaced session on the fork that finds the entry
points); the synchronous mode was not timed without the cache. The earlier build (one worker, no
covered PCs) is the row with the cold-start underruns; the two changes that fixed them, the second
worker and the covered PCs, went in together, so their separate effect is not measured.

### Recompilation (measured)

`det_render --pace --warm` (`crates/engine/examples/det_render.rs`) renders a fixed MIDI script (a
patch change every 12 s through 14 patches, among them 40 and 360, 16th notes, a chord, pitch bend
and mod wheel) offline and prints a running SHA-256 of the audio; `--pace` keeps emulated time on the
wall clock and `--warm` queues the engine's warm list, so the compile load looks like a live session.
Where the compiles of a 300 s run came from (counted when a block was requested, with temporary
counters in the JIT, since removed):

| cause | blocks | share |
|---|---|---|
| entry never seen, PC never part of a block | 9 961 | 30.1 % |
| entry in the middle of a live block (22 028 of 23 102 right after interpreted steps) | 23 102 | 69.9 % |
| same entry compiled again after a code-page write, flush or flash write | 0 | 0 % |
| same PC compiled under a second key | 0 | 0 % |

No store or DMA hit a code page in the run (14 patches, program changes and notes), the cache never
reached `MAX_LIVE` (33 063 live blocks), and every PC had one key. Each instruction was compiled 7.4
times on average (536 k steps compiled over 72 k distinct step PCs). With the tails counted as above
the same 300 s run compiles 14 970 blocks instead of 33 030 (6 606 to 2 994 a minute), the compile
threads' share of a core falls from 10.6 % to 4.4 % (the first 150 s: 18.5 % to 7.7 %), and the audio
hash is the same. The emulation thread's speed factor (emulated time per busy time) is unchanged
within the spread between runs (1.95 before and 1.89 after over 300 s; three runs of the old build
over 150 s gave 1.78, 1.83 and 1.96), and the interpreter runs 3 % more steps (128.3 M to 131.8 M).

Engine JIT counters per run are in `crates/engine` (`Status`); the compile workers' share of CPU was
not measured separately.

Play oracle (`poc`, 1 G cycles from a 15 G-cycle play snapshot, serial injections as in the brief):
no JIT, `--jit`, and three runs of `--jit-async` give the same audio. Boot oracle: the same screen.
`--jit-verify` over 300 000 units with `--jit-async` is identical. The play snapshot that the
brief names no longer loads (the snapshot format changed), so the play oracle here starts from a
fresh snapshot taken at 15 G cycles with `--jit`.

## Host interface

`sh4::Bus` gains defaulted methods (the interpreter ignores them): `is_plain_memory`,
`ram_regions`, `code_page_bits`, `code_pages_dirty`, `mark_code_page`, `take_dirty_code_pages`.

The JIT is generic over a host trait implemented by `machine`:

```rust
pub trait JitHost {
    type Bus: sh4::Bus;
    fn bus(&mut self) -> &mut Self::Bus;
    /// Record the PC and machine step the next device work is attributed to.
    fn set_position(&mut self, pc: u32, step: u64);
    /// Advance every device from absolute cycle `from` to `to`.
    fn advance(&mut self, from: u64, to: u64);
}
```

## Inline code and helpers

`inline::plan` decides per step: inline code, or one call to the step helper (`Cpu::step_at`
through a monomorphic thunk). Inline code covers:

* the integer core: moves, ALU, compares, shifts (including SHAD/SHLD with the exact SH-4 count
  rules: the low five bits of Rm, a negative count shifts right, and 32 fills with the sign or
  with zero), EXTS/EXTU, SWAP, XTRCT, AND/OR/XOR with R0 immediates, DT, MOVA;
* memory: longword stack and displacement forms; byte and word loads (sign-extended) and stores
  in the `@Rm`, `@Rm+`, `@-Rn`, `@(d,Rm)`, `@(R0,Rm)`, `@(d,GBR)` and `@(d,PC)` forms; the R0 and
  GBR longword forms. An access is inline only when it is in a RAM bank (the byte and word forms
  have no alignment check; longword and word need alignment, and the 8-byte FMOV forms 8-byte
  alignment), and a store only when its page holds
  no compiled code. The bank is found with one load from `BlockCtx::ram_map` (see *RAM map* below).
  Otherwise the step runs on the helper from the start, as it would have without inlining;
* system moves: LDC.L/STC.L to GBR, LDS.L/STS.L to MACH and MACL; STC SR and the `.L` moves of SSR,
  SPC, VBR, DBR and SGR, in privileged mode only (in user mode they raise, so they stay on the
  helper);
* FPUL and FPSCR when SR.FD is clear: LDS/STS FPUL and FPSCR, LDS.L/STS.L FPUL and FPSCR (the
  FPSCR writes end the block, as they do on the helper);
* the branches with their slots: BT, BF (inline in the middle of a block as side exits), BT/S and
  BF/S (with a memory slot too: a slot access that is not plain RAM runs the whole step on the
  helper, which takes the same branch), BRA, BSR, JMP, JSR, RTS (register slots and memory slots);
* single-precision FPU arithmetic (FDIV included), compares, moves and conversions (FR bank from
  the key, DN from the key), FRCHG/FSCHG (toggle FPSCR in memory), and the FMOV family with SZ = 0
  and SZ = 1. With SZ = 1 FMOV moves the raw bits of a register pair (DRn, or XDn in the other bank
  for an odd number), and a memory form is one 8-byte access as two longwords (high word first),
  inline only at an 8-byte aligned address: both longwords then lie in one RAM chunk and one code
  page. A 4-byte aligned address that is not 8-byte aligned runs on the helper, which is exact.

Helper steps (per block-run profile, `SH4_JIT_PROFILE=1`) are 1.6% of block steps at play after
phase 5 (15.8% before). What is left on the helper: LDC/LDC.L to SR and RTE (the bank swap),
the double-precision forms, FSQRT, FIPR, FTRV and FCNVSD/FCNVDS, and the rarely used integer forms (rotate-through-carry,
DIV0/DIV1, the multiply-accumulate forms, TST #imm,R0, SHLL16 and friends).

## Idle-loop skipping

`crates/machine/src/idle.rs` and `Machine::observe_and_skip` skip polling loops exactly. A loop
head reached with the same registers as at its previous visit is a candidate. The iteration from
it is executed once through a recording bus and accepted only when it is state-idempotent: the
architectural state is unchanged, no store reaches a device, the net RAM effect is nothing, every
load is from RAM or flash, and no interrupt is acknowledged or due. The accepted iteration is then
repeated as a whole up to the next event (`Machine::skip_proven`): the clock, the step and retired
counts and the devices advance by whole iterations.

The events that end a skip are the timer under- and overflows, IRL raises, job-mode DMA completion,
the panel poll, the caller's stop point and step limit. DREQ-paced DMA frames (XT audio, `dmac.rs`,
`dsp.rs`, `Board::run_audio_frames`) end a skip only when they are not quiet for the loop. A frame is
quiet when no paced channel reaches TE in it, the ch0 unit (into SDRAM) touches no byte that the
iteration reads (including its instruction fetches) or writes, and the ch1 unit (from SDRAM) touches
no byte that the iteration writes. Both units must be RAM. The footprint of the iteration
(`idle::Footprint`: coalesced physical ranges of its loads, fetches and stores) is taken when the
proof succeeds. `Board::quiet_horizon` predicts the next units from a copy of the DMAC registers,
frame by frame, and returns the first frame that is not quiet, or the frame that ends a budget of
1024 frames. The skip stops before that cycle. The frames inside a skip run in `Machine::jump_proven`,
each at the step the stepped run would run it in (so the board's step and PC are the stepped ones),
and everything else advances as in stepping. A quiet frame needs no re-observation of the loop, so
a long audio run stays in the skip. Stopping early is always exact; only the speed depends on it.

In exact timing the JIT's blocks still end at each frame boundary while a paced channel is armed
(`event_cap`), because a block advances the devices only at its end. In block timing a block may
run past the boundary; the frame then runs, late, in the device advance at the end of the run.
`skip_sleep` also still stops at each frame. Both are the remaining per-frame limits.

Verification (play run from `play-dsp3.snap`, 2 G cycles, `--irl 13:174150 --dma-latency 174150`
and the two serial injections): skip on and off, JIT on and off, and the interpreter DSP engine give
byte-identical audio (`--audio-raw`, `--dsp-audio-raw`), ESP log and stdout. The boot oracle
(`--steps 6000000000 --quiet-io --screenshot`) gives an identical screenshot and stdout over the
same four combinations. The underrun and dropped-frame counts are 31 and 31 at start-up, as before.
Unit tests cover the footprint, `quiet_horizon` (a unit landing in the read or write set, the TE
frame, the budget, the horizon) and the paced runs against stepping, including interrupts at TE.

Speed (`--live-bench 30 --audio-period 174150 --jit` from `play-dsp3.snap`, two runs each, emulated
cycles over wall time; the skipped share is of the cycles): the single note went from 2.29x (73%
skipped) to 4.14x and 4.18x (82%); the `--live-chord` run from 1.90x and 1.92x (54%) to 2.68x and
2.68x (61%). The chord gains less; the cause is not measured yet (live mode prints no skip counters).

## Profile

With `SH4_JIT_PROFILE=1` the JIT prints on drop: block runs, block entries (with the steps per
entry), the compile time, the opcode mix, the helper-step share with its opcode breakdown, the
hottest blocks and their disassembly. Native loop passes are not counted as runs, so the per-block
counts under-count loops (the step mix is not affected).

`SH4_JIT_DISASM=<hex pc>` prints, for every compiled function that holds that guest PC, the Cranelift
IR and the ARM64 host code (`codegen::compile_region`, on stderr). The functions are separated by
their `jit disasm: IR` and `jit disasm: host code` lines, so the host instructions of one function
can be counted from the section between them. It changes nothing else, and it is off by default.

## Status

Done (phases 1–5): block cache and invalidation; chaining; inline integer core; inline
single-precision FPU; FRCHG/FSCHG inside blocks; native loops; run state in variables; DN in the
key; a fix for delayed-branch slots that change SR or FPSCR (found by the new tests); the register
cache (guest registers in variables, flushed and reloaded at helper calls by footprint, flushed at
exits, reloaded after helper calls); the per-function invariants loaded once in the entry block.

Phase 5: a per-opcode helper footprint (`footprint.rs`) with a randomized test; inline families
for the byte and word memory forms, the R0 and GBR forms, the system `.L` moves, FPUL/FPSCR,
SHAD/SHLD, MOVA, STC SR, and BT/S and BF/S with memory slots; superblocks (BT/BF side exits and
BRA/BSR continuation); the block-entry and compile-time counters in the profile.

Not done (what remains, from the profile after phase 5): the block boundary is the cost. At play a
block runs 3.7 steps on average and is entered 432 M times in 2 G cycles (the taken branches of
the code are still block entries). Each entry loads the held registers, the run state and the
invariants, and each exit stores them; the chain looks up the next link. The generated code is
also register-pressure bound: `single_pass` register allocation runs at 11.9 s against 8.2 s for
`backtracking` on the play oracle, so the spills are a large part of the code. Compiling a block
costs about 0.55 ms (about 1.8 to 2.5 s in a 2 G-cycle run, 7–8% of a 30 s bench); `opt_level = none`
saves 13% of it but runs slower (389 against 417 M cycles/s). Cross-block register allocation (one
function for a trace of blocks, with the register cache kept across taken branches) is what would
close the gap to 720 M cycles/s; a tail-call chain would remove the trampoline round trip.

## Phase 7: generated-code quality

The hot single-precision filter loop at guest 0x894f57b8..0x894f5814 (DN=1) is the target. Its
compiled function (the one whose section holds that PC, from `SH4_JIT_DISASM`) has these host
counts on the play snapshot:

| build | host instructions | loads + stores | sp-relative accesses |
|---|---|---|---|
| phase 6 (before) | 5 509 | 3 142 | 1 254 |
| flush form and RAM map (A and C) | 4 321 | 2 902 | 1 005 |
| FR registers as f32 variables, first cut (FR moves through GP registers) | 5 735 | | |
| same, FR loads and stores typed as f32 | 3 364 | 2 000 | 109 |
| plus the two-branch memory check (final) | 3 306 | 1 967 | 70 |

The register facts save 49 of the 3 306 instructions in this loop (3 355 without them): the loop is
entered with its operands in memory, so the facts only save the flushes after the first use.

Speed, `--live-bench 30 --audio-period 174150 --jit`, two runs each, on a machine with other agents
loading it (±10%):

| snapshot | before, M cycles/s | after, M cycles/s |
|---|---|---|
| play | 460.8, 430.2 | 511.7, 504.6 |
| play-dsp3 | 428.1, 422.6 | 457.8, 489.7 |

Checks on the final sources: `cargo test --workspace` passes; `cargo clippy -p sh4-jit --all-targets`
has no findings in `crates/jit`; `--jit-verify 1000000 --steps 4000000000` is identical over 1 068 388
units from boot and 1 505 533 units from the play snapshot; the boot oracle (6e9 steps: PNG and stdout)
and the play oracle (2e9 cycles: audio capture, ESP log and stdout, apart from the timing line and the
file names) are byte-identical with and without `--jit`.

Not done, or tried without gain: Cranelift rematerialises the flush's constants at each use
(`movz`, `fmov`, 3 instructions per flush), so hoisting them into the entry block changes nothing;
the held registers are still loaded at every entry and stored at every exit, and the block
boundary costs what it cost in phase 6.

## Phase 8: per-run overhead, chaining experiments

Measured on the release `poc`, `--live-bench 30 --audio-period 174150 --jit` from `play-dsp3.snap`
unless noted. The machine has other agents loading it, so the live-bench figures move by a few
per cent between runs; the fixed-work runs (`--cycles 2000000000`, wall time) are the better
comparison.

**Item 1, kept: the RAM map and the unmodelled-I/O log.**

* The RAM map is built once per cache and rebuilt only when the bus's RAM banks change (see *RAM
  map*). The run context holds a pointer to it, so a run no longer stores a 2 KiB array.
* `Board::io_read` and `io_write` do not record accesses that a device model serves (the ESP host
  port and the DSP audio windows) in `io_log`. The poc report's "unmodelled I/O" list therefore
  no longer shows those addresses, and `--log-new-io` no longer prints them. Both sides of an
  exactness check run the same logic, so the comparison is unaffected.

| build | fixed work, s (3 pairs) | live bench, M cycles/s (2 pairs) |
|---|---|---|
| before phase 8 | 7.57 mean | 489.9, 473.9 |
| item 1 | 7.46 mean | 483.8, 471.2 |

The gain is within noise (about 1.5%). The sample profile shows what was removed: `Board::note` 3.3%,
`runtime::ram_map` 1.4% and `_platform_memset` 0.9% are gone, and `Jit::run` (6.1%) became
`runtime::execute` (4.5%). Generated code rose from 79% to 85.5% of the samples, so the removed work
was largely absorbed by the rest of the profile.

Exactness for item 1: `cargo test --workspace` (release) passes; `--jit-verify 1000000 --steps
4000000000` is identical over 1 068 388 units from boot and 1 505 533 units from the play snapshot;
the boot oracle (6e9 steps, PNG and stdout) and the play oracle (2e9 cycles, audio capture, ESP log
and stdout) are byte-identical with and without `--jit`, except the timing line.

**Item 2a, rejected: tail-call chaining.** Every block was compiled with the `tail` convention, a
one-function entry stub with the default convention called the first block, and a chain exit made a
`return_call_indirect` to the next block instead of returning its entry to the trampoline. Cranelift
lowers the tail call on aarch64 (`cranelift-codegen` 0.138, `isa/aarch64/abi.rs`): the block frame is
the same as before, and the tail jump restores the callee-saved registers first. The chain was slower:

| build | fixed work, s |
|---|---|
| item 1 | 7.21, 7.28, 7.17 |
| tail-call chain | 9.18, 8.43, 8.45 |
| tail-call chain, entry counter removed | 8.32, 7.68 |

The trampoline disappeared from the profile (`execute` was 0%), but generated code grew from 85%
to 92% of the samples. Removing the per-chain entry counter did not recover the time. The cause was
not found; the reverted tree is byte-identical to the item-1 binary.

**Item 2c, not measured.** Lazy loading of the held registers needs path-sensitive flush sets: a
write-only register must not be stored at a side exit or a loop back-edge before it is written on
that path. An upper-bound experiment (skip `RegCache::load_held` in the entry block) was not
usable: the register state is then wrong and the run takes a much slower path, so its time says
nothing about the gain. Not implemented.

**Item 2b, not measured.** Smaller frames. Each block saves x19–x28 and x29/x30 in its prologue,
since its helper calls keep the invariants (`Consts`) in callee-saved registers. Not implemented.

**Item 2d, not measured in this phase.** Regions (phase 6) are still off by default.

**Profile after item 1** (`sample`, 10 s, same method as the phase 7 numbers): generated code 85.5%;
`runtime::execute` 4.5%; `Board::read` 1.1%; `Cpu::exec_one` 0.9%; `Wrap::read16` 0.7%; the rest
each below 0.5%. What is left is the block boundary (the held-register loads and stores, the
prologue and epilogue, and the trampoline return) inside generated code.

## Acceptance (every phase)

* `cargo test --workspace`, `cargo clippy` for the jit crate with no new warnings.
* Boot oracle: `poc <zip> --steps 6000000000 --quiet-io --screenshot X.png`, with and without
  `--jit`: identical stdout report and identical PNG bytes.
* Play oracle: from the play snapshot, `--cycles 2000000000 --irl 13:174150 --dma-latency
  174150 --audio-raw … --esp-log …`, with and without `--jit`: identical audio capture, ESP log
  and the stderr report (except timing lines and JIT counters).
* `--jit-verify N`: lockstep check of every unit and of the full machine state every 4096 units,
  from boot and from the play snapshot. The run is bounded by `--steps` (default 50 M), so for N
  units pass a larger `--steps`.
* Speed: `--live-bench 30 --audio-period 174150` from the play snapshot, with and without `--jit`.

Unit tests: `cargo test -p sh4-jit` runs the phase 7 differential tests (`fpu_dn_families_match_interpreter`,
single-precision FPU with DN set and clear on denormal, zero, NaN, infinity and sign operands, with
FMOV and FR transfers, in loops; `memory_bank_edges_match_interpreter`, memory forms at every RAM
chunk edge, mirror, P4 address and misaligned neighbour, with SZ = 1 for half the seeds;
`fmov_pair_forms_match_interpreter` and `fmov_pair_moves_inside_delay_slots_match_interpreter`,
every SZ = 1 FMOV form with DR and XD registers in both banks at 8-aligned, 4-aligned, non-RAM and
code-page addresses; `fdiv_matches_interpreter`, FDIV on zeros, NaNs, infinities and denormals with
DN set and clear; `ram_map_covers_whole_chunks_only`), the footprint test (every instruction word on random
states), the directed family tests (shift counts, sign extension, misaligned access raising with
flushed registers, byte stores into code pages, BT/S with a memory slot, LDS.L FPSCR in a loop),
the randomized family programs (800 seeds, user and privileged, FD on and off), and the planner test
that asserts which opcodes run inline.

## Phase 4 measurements

Register cache (phase 4), as recorded: play 335–349 → 347–371 M cycles/s; boot 6e9 steps
121.7 s interpreter against 43.6 s JIT; play oracle 45.2 s against 7.3 s.

## Phase 5 measurements

All numbers are from the release `poc` on this machine, with other agents loading it (load average
4–10), so the live-bench figures vary by about ±10% between runs. Each run is 30 s of
`--live-bench 30 --audio-period 174150` from the snapshot.

| build | play, M cycles/s | DSP snapshot (`play-dsp3`), M cycles/s |
|---|---|---|
| phase 4 (before phase 5) | 344, 354 | 196 |
| phase 5, footprints and inline families | 329, 333 | – |
| phase 5, superblocks (final build) | 446, 382, 417, 429, 443 | 210 (216 on the superblock build) |

Helper share of block steps at play: 15.8% → 1.6%. Block entries at play (2 G cycles, oracle run):
490 M (3.3 steps each) before superblocks, 432 M (3.7 steps each) after. Blocks compiled: 4 316 in
1.78 s before superblocks, 4 489 in 2.46 s after.

Footprints and the inline families did not move the play number on their own: the helper steps
they remove were a small share of the time, and the block boundaries and the generated code
dominate (see *Not done*). Superblocks, which reduce the boundaries, are the change that moved it.

Oracles and checks, final build (`poc_final`), all byte-identical with and without `--jit`:

* Boot oracle, 6e9 steps: interpreter 124.8 s, JIT 43.6 s; PNG, stdout identical.
* Play oracle, 2e9 cycles: interpreter 43.9 s, JIT 8.1 s; audio, ESP log and stdout identical; the
  stderr report differs only in the timing line.
* `--jit-verify 1000000` (with `--steps 4000000000`): identical over 1 068 388 units from boot and
  1 505 533 units from play, 1 000 000 block runs each.
* `cargo test --workspace` passes; `cargo clippy -p sh4-jit --all-targets` has no findings in `crates/jit`.

The DSP-snapshot profile (`play-dsp3`, final build): 1.26 G block entries at 4.1 steps each, 6 346
blocks compiled in 4.96 s over the 30 s run, helper steps 2.24% (LDC SR 1.13%, RTE 0.67%).

## Phase 6: regions (built, off by default)

Built: `region.rs` forms a region from a hot block by breadth-first search over static successors
(side exits of BT/BF, both sides of BT/S and BF/S, BRA/BSR targets, fall-through, and the return
point of every BSR, JSR and BSRF). A region is one Cranelift function of up to 64 units and 1024
steps; each unit is a block keyed by (pc, key). Inside the function a unit's successor is a jump to
that unit's head when the CPU's PC matches and the successor fits both budgets (the chain rule:
its first step fits the cycle limit in exact timing, or the clock is before it in block timing; all
its steps fit the step limit). Otherwise the unit leaves as before (flush, store, chain). An RTS compares its target
against the return points of the region. The hot trigger counts chain attempts in the link slot
(`Link::hits`); the attempt that reaches the threshold leaves for the dispatcher, which forms the
region. A page written by a store or DMA discards every region that has a unit on it. Blocks are
one-unit regions, so one emitter serves both.

Exactness: `cargo test -p sh4-jit` passes with regions forced on (threshold 1): the random
multi-block programs (`random_cfg_programs_match_interpreter`, 300 seeds, over 18 000 region edges
taken), budgets at every step limit from 1 to 160 and under a moving cycle cap
(`random_cfg_budgets_match_interpreter_at_every_point`), and a region across two code pages that is
dropped when one page is written (`region_across_two_pages_is_dropped_when_one_page_is_written`).
With regions on, the release `poc` gives byte-identical play (audio capture, ESP log, stdout) and
boot (screenshot, stdout) against the interpreter, and `--jit-verify 1000000` is identical from boot
(1 069 144 units) and from the play snapshot (1 559 180 units).

Speed: not a gain yet, so regions are off by default (`SH4_JIT_REGION_HOT` sets the threshold, 0 is
off). Boot, 3e9 steps, release: no regions 26.3 s; regions at threshold 256 about 69 s with 1 413
regions (33 067 units), of which about 63 s of the run is compile time (about 28 ms per region) and the
code runs in about 5 s in both cases; threshold 4096 is 34.2 s. Regions are not the time saver yet
because compiling a 23-unit function costs far more than the chain trampolines it removes.

Not done: indirect targets (JMP, JSR, BRAF, BSRF with a register) have no inline cache yet (only the
RTS return-point guards); profile counters of region edges and guards are in place (`SH4_JIT_PROFILE`)
but the per-guard hit rates are only summed; the compile cost of a region (identical units are
compiled again for every region that contains them) is the blocker and needs a shared unit cache or
smaller regions before the threshold is worth tuning.
