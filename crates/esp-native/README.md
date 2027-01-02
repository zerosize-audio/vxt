# esp-native

Native ESP engine for the V-Synth/XT emulator: gearmulator's C++ `esp::Dispatcher`
(interpreter plus asmjit kernels) behind a C ABI shim and a safe Rust wrapper.

Licence: GPL-3.0-only (see `LICENSE`). asmjit (Zlib) is vendored under `upstream/asmjit`
with its own licence file.

## Origin

| Part | Upstream | Commit / version |
|---|---|---|
| ESP sources (`upstream/esp`, `upstream/custom_chips`) | https://github.com/dsp56300/gearmulator, `source/ronaldo/custom_chips/esp` and `source/ronaldo/custom_chips/jitHost.h`, `jitCompileWorker.h` | `39caafa2c8ff1681d312a2991a919d8f35aa91ab` |
| asmjit (`upstream/asmjit/src/asmjit`, `LICENSE.md`) | https://github.com/asmjit/asmjit | `3577608cab0bc509f856ebf6e41b2f9d9f71acc4` (2023-04-27) |
| `shim/`, `src/`, `examples/`, `build.rs` | this repository | - |

The vendored ESP files are the blobs of the commit above (git blob SHA-1 checked against the GitHub tree)
with the changes below; the others are byte-identical.

- **Second tier** (this repository, not upstream): `upstream/esp/esp_specialize.h` is new, and `esp.h`,
  `esp_base.h` and `esp_jit_backend.h` are changed to use it. A program that has run for a while is compiled a
  second time with its coefficients as constants, and `SecondTier::runSteady` runs many frames of it in
  one loop while the host leaves the chip alone. x86-64 only; other hosts run the first tier. It gives the
  same bits as the first tier (`tests/second_tier.rs`).
- `upstream/esp/esp_base.h` and `upstream/esp/esp_interpreter.h` each carry one added friend declaration (`StateImage`, for the
chip state image; marked `esp-native: state image access`), and `esp_interpreter.h` carries a second
(`ScheduleProbe`, for the kernel gate's lockstep probe; marked `esp-native: schedule probe`).

Notices are unmodified.

asmjit: the gearmulator commit's gitlink points to `32b5f78700e68684066feb99d583d6fb2a4e3b22`
(2025-09-08). The ESP sources do not compile against that revision (they use the asmjit API
of `3577608`: `a64::GpX`, `Assembler::newLabel`, `CodeHolder::setErrorHandler`, `codeSize`), so
`3577608` is vendored. Worth confirming with upstream which asmjit revision they build with.

## Verification status

- Against a real chip: `tests/chip_recordings.rs` replays gearmulator's recordings of an ESP2 (21,628 cases) on
  the Rust interpreter, the C++ interpreter and both stages of compiled code. All match but the 42 that upstream
  lists as known differences, where a program uses delay memory data a clock or so too early. The `chip-tests`
  workflow runs it on macOS, Windows and Linux. The V-Synth XT has an ESP4, for which there are no recordings.

Numbers under "Final run of this change" and the branch bullets were produced by this change. Other numbers
come from the previous change: the probe rule they test is unchanged for branch-free programs, but those runs
predate the branch rule and were not repeated. Commands are in the test files and in the build and run section.

- Final run of this change (`ESP_REAL_PROGRAM` set to a scratch scenario): `cargo test --release -p esp-native`
  passes (9 integration tests, unit and doc tests); `cargo test --release -p esp-dsp`: 5, 6 and 1 tests pass;
  `cargo test --release -p machine`: 189 pass, 1 ignored. The numbers below are from that run.
- Data-dependent branches (`BranchRule`, "Data-dependent branches"):
  - `forward_branch_corpus_has_no_divergence` (new): 1800 programs in three families of 600, 96 frames each,
    conditional branches on (about six forward branches per core on average, at least three words apart, targets
    3 to 26 words ahead).
    Family 0 shares no state, family 1 is the phased producer/consumer program with branches, family 2 is
    the perturbed one. The rule accepts 600, 395 and 5 of them; 797 programs run 25,492 kernel frames. Zero
    divergence. Negative control, `ESP_NATIVE_GATE=off`: 560 of the 1800 diverge, and the test fails as it
    should.
  - `cross_core_corpus_has_no_divergence` (negative control, `ESP_NATIVE_GATE=off`): 849 of the 2400 programs
    diverge (the test fails).
- Patch 277 (`host_sim`, `seq16:277`, 10 s, the same build):
  - Gate: `branches: static order rule holds (core 0 branches 0, core 1 branches 3, 0 shared resources ordered)`.
  - Before (`ESP_NATIVE_GATE=lockstep`, the old gate's decision for this program): busy 100% from t = 4 s on,
    0 native frames, 435,965 interpreted.
  - After: busy 60% to 62% at steady state (t = 4 s to 10 s), 442,832 of about 445,600 engine frames on
    kernels. Underruns: 0 in one 10 s run and 21 calls (0.8% of host frames) in a second run of the same
    build, on a machine that was also running other work.
  - Regression, the branch-free `seq16:285`, `seq16:208` and `seq16:1` take the probe rule (unchanged path):
    442,568, 442,900 and 446,989 native frames, busy 62%, 54% and 51%.
- Patch 277 bit-exactness: the DSP program of `seq16:277` is loaded by the firmware through 32,625 host-bus
  writes that start at frame 48,442 (about one second in); the chip state at start comes from the snapshot
  import, which the replay does not reproduce. The trace of those host-bus operations, in the replay grammar,
  is 72,000 frames (the load, then 23,558 frames on the loaded program; the first 48,442 frames run the reset
  chip's empty program). `replay_native` ran 71,377 frames on kernels; `replay_rust` and `replay_native` outputs
  are byte-identical (302,065,035 bytes, one dump per frame). The gate in the replay reports the same
  `branches: static order rule holds` decision. The scenario and dumps are in the scratch area, not the
  repository.
- `cargo test -p esp-native --release` (all integration tests, with `ESP_REAL_PROGRAM` set to a captured
  program):
  - `native_interpreter_matches_rust_frame_by_frame`, `native_kernel_matches_rust_on_random_program`,
    `image_moves_between_engines`: pass.
  - `gram_cross_core_hazard_runs_on_the_interpreter` (the 3-word reproducer): pass. The rule rejects it:
    GRAM ring index 68 (slot 0x44 at `iramPos` 0) is read by core 1 at clock 728 (key 5828); the lockstep
    value is core 0's write, which core-major order never shows core 1.
  - `kernel_matches_rust_on_cross_core_free_programs`: pass.
  - `random_corpus_has_no_divergence`: 2000 pseudo-random programs, 96 frames each, zero divergence.
    1438 programs run kernel frames, 44,585 kernel frames in total.
  - `real_program_perturbations_have_no_divergence`: 200 perturbed copies of the captured program
    (`ESP_REAL_PROGRAM`, the scratch scenario `real_after_23e9_0_0_gram`), zero divergence, 5581 kernel frames.
  - `cross_core_corpus_has_no_divergence` (new): 2400 programs in three families, 96 frames each,
    compared with the interpreter at frames 0, 8, ..., 88 and 95. Families: 600 random cross-core words
    (the existing generator with coefficient writes, control-6, varOffset, mailbox and branches forced in);
    1200 phased programs in which core 1 produces early and core 0 consumes late, core 1 reads core 0's
    late products early, and private GRAM slots make stalls; 600 phased programs with consumers moved
    into the producer window. The rule accepts 2, 758 and 258 of them. 842 programs run 26,038 kernel
    frames. Zero divergence. Negative control, `ESP_NATIVE_GATE=off` (kernels with no gate): 849 of the
    2400 programs diverge, so the corpus discriminates.
- `cargo test -p esp-native` (debug profile, `ESP_REAL_PROGRAM` set): all 8 integration tests, the unit test
  and the doctest pass. `cargo clippy -p esp-native --all-targets`: no warnings in the changed files.
- Replay corpus (`gm-esp-diff/scenarios`, 2576 scenarios), `replay_native` against `replay_rust`:
  2576 identical, 65,803 frames compared, zero mismatches. The 579 probes in it: zero PC mismatches.
- Captured V-Synth programs, 40,000 frames each, `replay_native` against `replay_rust` (byte for byte):
  - ERAM 19, compression off (`real_19_x40`): identical; 39,935 frames on the kernel, 64 settle frames
    and one probe frame on the interpreter.
  - ERAM 0 (`real_0_x40`): identical; 39,935 kernel frames.
  - ERAM 19, second capture (`long40k_real_after_23e9_19_0_gram`): identical; 39,935 kernel frames.
  Only compression-off captures are in this workspace; the compression-on case is untested on real code.
- The captured program has no branch words, and its probe shows 1512 executions (756 clocks, both
  cores, so no GRAM arbitration stalls), 25 coefficient publications and 183 shared accesses; the rule
  holds.
- Frame invariance (two scenario variants of the captured program, not in the repository): changing the
  coefficient byte and shift bits of 837 words that are neither MUL30 nor opcode 34 leaves the probe report and the output
  unchanged (byte-identical to `replay_rust`). Changing the register index of one control-6 word after
  frame 100 triggers exactly one re-probe (one frame fewer on the kernel, 230 instead of 231) and the
  output stays byte-identical.
- Machine level (`poc` from the saved state, 1e9 cycles after the snapshot, with the IRL and serial
  events of the reference run): `--dsp-engine native` and `interp`, each plain and with `--jit --idle-skip`.
  The four DSP captures and the four audio captures are byte-identical (`cmp`). The DSP output hash is the
  same in all four.
- Speed (`poc --live-bench 30 --audio-period 174150 --jit`, same session): single note 2.2x real time (the
  lockstep path, `ESP_NATIVE_GATE=lockstep`, the old gate's decision for this program: 1.07x); chord 1.78x
  (lockstep 0.98x). The earlier figures (1.52x and 1.30x) were measured under other machine load and are
  not reproduced here.
- Rust port DINT edges: unchanged (the port records without a cap; upstream keeps eight).
- Kernel compile is synchronous in the replay (`Compile::Synchronous`). The background-worker path is
  not exercised by these checks.
- x86-64: `-fsyntax-only` clean for `esp.cpp` and the shim with `--target=x86_64-apple-macos13`.
  Not built or run.

## Kernel gate

A kernel runs a whole frame as core 1 then core 0 (`emit()` in `upstream/esp/esp_jit_emitter.h`, and
`Interpreter::runSequential`, the same schedule). The lockstep `runProgram` runs the two cores
clock by clock. Those two schedules agree on every value a read sees only when the rule below holds.
The gate (`KernelGate` in `shim/esp_native.cpp`) enables kernels for a program only when the rule holds
for a lockstep frame of that program (the probe). A program with data-dependent branches is decided by the
static rule of "Data-dependent branches" instead, for every path.

### Per-clock schedule (from the upstream sources)

`Interpreter::stepClock`, for frame cycle t (clock with the DSP clock running):

1. Coefficient publication: for each core c in order 0, 1, if its next instruction has
   `coefWriteMask & (1 << c)` (and t < 756), `mulcoeffs[coefIndex] = pipelineSat24()` of that core's
   accumulator. Publication repeats every clock an instruction waits in a GRAM stall.
2. ERAM controller clock (core 1's domain; it reads `varOffset` and its own state, never GRAM or the
   coefficients).
3. Core 0 executes its next instruction, or stalls if both cores' next instructions request GRAM
   (`requestsGram`) at t. Core 1 never stalls.
4. Core 1 executes its next instruction.

Next instructions use the pending branch redirect (`pc == pcjumpat` gives `pcjumpto`). A core's PC
advances by one per execution. A stall leaves the PC unchanged and ages a pending jump. A branch
(control sub 0..3) at address p sets `pcjumpat = p + 3`, so the instruction at p + 3 is replaced by the
jump to the target. Sub 3 is always taken. Sub 0..2 are taken unconditionally when `conditionalBranches`
(2003 bit 4) is off, and depend on the accumulator when it is on. Predicates (CMP) and skip fields only
mask multiplicands. ERAM never stalls a core. So the whole schedule (which clock each instruction runs at
and each access's clock) is a function of the decoded program, of `conditionalBranches`, and of the start
state. Apart from the branch decisions it does not depend on data.

### Shared resources and the visibility order

An access has the key `8t + phase`: publication by core c has phase c, execution by core c has phase 3 + c.
A read sees a write exactly when the write's key is smaller. So in lockstep:

- a publication at t is visible to both cores' reads at t;
- a GRAM write by core 0 at t is visible to core 1 at t, and to core 0 from t + 1;
- a GRAM write by core 1 at t is visible to core 0 from t + 1;
- `varOffset` (control 7, core 1 only) written at t is visible to core 0 from t + 1.

The shared resources are:

- GRAM: slot `iramPos + mem`, written by GramStoreReplace and GramStoreAdd, read by GramRead. Both cores
  have the same `iramPos` in an eligible frame, so the slot is the same for both.
- The eight coefficient registers (`mulcoeffs`): written by publication (a core writes the registers its
  word names, with `coefIndex` from the word's operand; registers 0..2 come from core 1, 3..5 from core 0,
  6 and 7 from both). Read by MUL30 with index j (`coefficientValue`: index 6 reads `varOffset`, index 7
  reads register 5) and by control-6 when the same core's previous instruction was MUL30.
- `varOffset`: written by control-7 (core 1 only), read by coefficient reads of index 6 and by the ERAM
  controller. The controller is core 1's domain and never writes it, so its reads need no check.
- The mailbox: written by control-10 (either core), read only by the host between frames.

Not shared: IRAM (per core), accumulators, predicates, the ERAM memory and latches, `readLatch` and
`writeLatch` (core 1's domain). The DINT and IRQ latches (control 4 and 5) are per core and are read only
in `sync()`, after the frame; no in-frame reader exists, so they impose no constraint. The previous gate
flagged them, and that conservatism is removed.

### The rule

Let S be the lockstep access list ordered by key, and C the core-major order (all of core 1's accesses in
program order, then core 0's). For a read r of resource R by core c:

- L(r) = the last write to R with a smaller key than r, from either core (lockstep).
- M(r) = for c = 1, the last write to R by core 1 before r in core 1's order, or none. For c = 0, the last
  write to R by core 0 before r, else core 1's last write to R in the frame, else none (core-major).

**Rule.** The gate accepts a program when its probe frame satisfies, for every read r, L(r) and M(r) are the same write instance (or
both none), and, for every resource R written in the frame, the last write to R in lockstep is the same
instance as core-major's final value: core 0's last write to R if it has one, else core 1's last write.
The kernel is enabled only if, in addition, no branch word can depend on data (below).

**Why the rule is exact.** Induct over the lockstep order of events. Core-local state (PC, accumulators,
IRAM, predicates) depends only on the core's own earlier events and on the values of its reads. If every
shared read returns the same write instance in both schedules, its value is the same, and by induction
each write, which is an earlier lockstep event, was computed identically in both schedules. So every
read and write has the same value in both. The final-state condition then makes the frame-end state
equal. Core 0's stalls use core 1's requests at the same clock, which the kernel records; core 1's PC
trajectory is the same in both, so the kernel's arbitration matches. The rule compares instances, not
values, so it can reject programs whose values happen to coincide; it never accepts a program whose
values differ.

### Probe and frame invariance

`ScheduleProbe::frame` runs one real lockstep frame (`stepClock` per clock, as `runProgram` does without
the fast-forward) from an eligible state (`Base::batchedFrameReady`: both cores at PC 0 with no pending
jump, equal IRAM positions, clock and both cores running, no receive input, no IRAM inhibit). It records
each access with its key, and checks each clock that a core's PC moved if and only if the prediction
(execution, not a stall) says so. Across the 579 probes of the replay corpus there are zero mismatches (375
probes hold the rule, 204 do not). Because the frame is a real frame,
its state effect is the lockstep effect; the probe is not a model that replaces the interpreter.

The decision is cached on the inputs of the schedule:

- `structureGeneration` (any change of a word's structure: opcode, operand, control form, branch
  target, GRAM slot, MUL30 word including its coefficient byte, coefficient-write register);
- the clock count;
- `conditionalBranches` (a host write that does not bump the generation);
- the register index (coefficient byte bits 5..7) of every control-6 word of both cores. Its coefficient
  byte is live data (`structureOf` excludes it), so the gate compares the indices exactly each frame, about
  300 comparisons.

The coefficient byte and shift bits of an ordinary word do not enter the key: they cannot change which
resource an access touches or when it happens, and the frame-invariance check above confirms it. A MUL30
word is structural as a whole (`structureOf`), so a change to its coefficient byte bumps the generation.

### Data-dependent branches

A control sub 0..2 word with `conditionalBranches` on (2003 bit 4; reset sets it) is taken or not by its
accumulator, so the frame's path depends on the data, and one probe frame does not cover the others. For
such a program the gate uses `BranchRule` (shim), which decides for every path. It accepts when:

1. Shape. Every branch jumps forward (target >= pc + 3) and no other branch word lies on pc+1 or pc+2. A taken
   branch at p executes p, p+1, p+2 and then its target at slot p+3. A GRAM stall right after the branch can
   land the redirect one PC earlier, at p+2 (`stallGram` ages a pending jump while the core waits at p+1). So
   the PCs a core executes strictly increase, and the PCs it skips are the ones jumped over.
2. Clock bounds. Core 1 never stalls: the clock at which it executes pc is the number of PCs it executed before
   pc, which is at most pc. Core 0 can stall, which only delays it: its clock at pc is at least pc - F0(pc),
   where F0(pc) is the most PCs skipped below pc on any path. F0 is a forward pass over the edges x -> x+1 and,
   for a branch at p, x -> target with x = p+1 or x = p+2 (skipping target - x - 1 PCs).
3. Separation. For each shared resource R that some core writes in the frame and both cores access (on any path):
   every core 1 access of R comes at a clock before every core 0 access of R, that is
   max{pc of core 1 accesses to R} < min{pc - F0(pc) of core 0 accesses to R}. Accesses are over-approximated per
   reachable PC: GRAM operations (slot `ringIndex(mem)`), coefficient publications (`coefWriteMask`), MUL30 (the
   coefficient index: 6 is varOffset, 7 is register 5), control 6 where a MUL30 can immediately precede it,
   control 7 on core 1 (varOffset write) and control 10 (mailbox write).

Why this is sound. A resource no core writes in the frame cannot change, so its order is irrelevant. Otherwise,
by 3 every core 1 access comes before every core 0 access in lockstep order, and core-major order runs core 1
first. So core 1 never sees a core 0 write in either order. Core 0 sees, in lockstep, its own last earlier write
or else core 1's last write, and core-major gives it the same (core 1's accesses are all earlier, in the same
order). Each core's writes are in program order in both schedules. By induction over the lockstep order every
read sees the same value, and the last writer of each resource is the same (core 0's last write, else core 1's),
so the frame-end state is equal. Bounds 1 and 2 hold on every path, so the argument does not depend on which
path runs. Stalls of core 0 change only its clock, not any value. The rule is cached on the same inputs as the
probe (structure, clock count, the conditional flag, control-6 register indices).

What it does not cover. A program where core 0 accesses a shared resource that core 1 accesses from a later PC
(or in any order where the separation fails) is rejected even if the path it takes happens to agree. Such a
frame stays on the interpreter. A program with no shared resource passes trivially. Branches with the flag off
are unconditional, the path is fixed, and the probe rule applies.

Kernel compile limit. The kernel compiler builds a control-flow graph over the frame's states
(`esp_core_program.h`, `maxNodes` = 8192). Each data-dependent branch multiplies the states, so a program with
many of them exceeds the limit: the compile throws `CompileLimit` (caught in `compile()`, counted as `failed`)
and the frame stays on the interpreter, whatever the rule says. Measured on one program each: 1 and 2 branches
per core compiled, 13 and 17 did not.

Patch 277 (the captured program, see "Verification status"): core 0 has no branch word, core 1 has three
(pc 506, 592, 603; targets 513, 599, 612). No GRAM slot, coefficient register or varOffset is touched by both
cores (core 0 uses registers 3..5, core 1 registers 0..2 and varOffset). So the separation has nothing to order,
and the rule holds with no shared resource ordered.

### Diagnostics

- `ESP_NATIVE_GATE=off`: kernels without the gate (used to show what the gate prevents).
- `ESP_NATIVE_GATE=lockstep`: the lockstep interpreter always (the old gate's decision for this program),
  for timing comparisons.
- `esp_native_gate_report` / `NativeEsp::gate_report`: the probe's counts and the rule's outcome for the
  last decision. `replay_native` prints it. Report strings: `probe: ... rule holds` or `probe: ... rule fails`
  (branch-free programs); `branches: static order rule holds (core 0 branches N, core 1 branches M, K shared
  resources ordered)`; `branches: rule fails: <resource>: core 1 access at pc P is not before core 0 access with
  clock bound L`; `branches: rule fails: core C branch at pc P is not a forward jump` (or `... overlap`);
  `not ready: ...`.

## Layout

- `shim/esp_native.{h,cpp}`: C ABI over `esp::Dispatcher<N>`. The dump function is the
  reference harness's `dumpState` field for field, so its text is comparable with the Rust
  interpreter's dump. `export_image` / `import_image` (`esp_native_export_image`,
  `esp_native_import_image`) carry the complete chip state in the layout of `esp-dsp`'s
  `image.rs` (version 1); the `StateImage` template in the shim reads and writes it.
- `shim/esp_native.cpp`, `KernelGate` and `ScheduleProbe`: the kernel gate (see "Kernel gate" below).
- `build.rs`: builds `upstream/esp/esp.cpp`, the shim and all asmjit `.cpp` files with `cc`
  (C++17, `ASMJIT_STATIC`), one static library.
- `src/lib.rs`: `NativeEsp`, the safe wrapper. Board-facing methods match `esp_dsp::Esp`
  (`host_write`, `host_read`, `write_pmem`, `write_pmem32`, `write_gram`, `read_gram`,
  `run_program`, `sync`, `read_dint`, `dint_edges`, `drain_dint_edges`, `set_receive_input`,
  ...). `run_frame(clocks)` is `run_program` + `sync`.
- `examples/replay_native.rs`, `examples/replay_rust.rs`: scenario replay with the grammar
  of the C++ reference harness. The native one drives `NativeEsp`, the Rust one `esp_dsp::Esp`.
  `examples/common/mod.rs` holds the shared op loop.
- `examples/bench_native.rs`: throughput through the wrapper.

## Build and run

```sh
cargo build --release -p esp-native --examples
target/release/examples/replay_native <scenario> > native.txt
target/release/examples/replay_rust   <scenario> > rust.txt
cmp native.txt rust.txt
target/release/examples/bench_native <scenario> native 40000
```

Scenarios are the `scenarios/` corpus of the scratch differential harness
(`gm-esp-diff`); `run_diff.py` in that directory runs the pair over the corpus.

## Notes

- `NativeEsp` is `Send` and not `Sync`. The `Send` impl is a manual claim (raw pointer): the
  chip owns its state and the compile worker is joined on drop. The background-compile mode
  behind it is not exercised by any check here.
- Host writes are accepted between frames only, as on the board (`doc/esp/README.md` upstream).
- Upstream headers carry three `esp-native` edits: a `StateImage` friend (`esp_base.h`, `esp_interpreter.h`)
  and a `ScheduleProbe` friend (`esp_interpreter.h`), each marked `esp-native:`. Nothing else changed.
