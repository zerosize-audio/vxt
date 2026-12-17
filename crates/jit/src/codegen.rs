//! Cranelift code generation for regions. A block is a region of one unit.
//!
//! A compiled function is `fn(*mut BlockCtx) -> usize`. For each step it asks the [`InlineEmitter`]
//! to run the step; the emitter keeps the run's totals in the context (`cycles`, `steps`,
//! `last_pc`) and returns the packed result `(cycles << 1) | exit`. A step that exits ends the run:
//! the function returns zero.
//!
//! A unit that finishes without exiting continues in one of three ways, decided at compile time:
//!
//! * **Native loop.** A static branch back to an earlier step of the same unit, with the same key,
//!   jumps back to that step while the budget allows another pass.
//! * **Region edge.** A static successor that is another unit of the same region (a side exit, the
//!   end of the unit, or a return point for an RTS) is a jump to that unit's head, when the CPU's
//!   PC is that successor, the successor may be entered under the cycle budget of the run (see
//!   below) and all its steps fit the step budget. The registers stay in their variables: nothing
//!   is flushed or stored.
//! * **Chain.** Otherwise the unit flushes and stores its state, looks up the link for the CPU's
//!   PC under its exit key, and returns that block's entry when the budgets allow (the trampoline
//!   in `runtime::execute` calls it). Otherwise it returns zero.
//!
//! Every region edge, native loop pass and chain uses the same budget rule. The cycle part depends
//! on the timing mode the function is compiled for (see docs/jit.md, *Timing modes*):
//!
//! * **Exact.** A unit is entered only while its first step fits, `cycles + MAX_STEP_CYCLES <
//!   cycle_limit`, so a unit is entered only where the interpreter would not stop first. Inside a
//!   unit, every step after the first checks the cycle limit itself and leaves before it runs when
//!   its end would reach the limit, so a run stops exactly at the last step that ends before the
//!   limit.
//! * **Block.** A unit is entered while the run has not reached the limit, `cycles <
//!   cycle_limit`, and then runs to its end (or to an exit it has anyway: a device access, a
//!   code-page write, an exception, a taken side exit). No step checks the cycle limit, so a run
//!   ends at most one unit past it. The step budget is the same in both modes.
//!
//! Steps the inline emitter does not handle are one call to `jit_step` each (see `inline`).

use std::cell::Cell;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, Block, Function, InstBuilder, MemFlagsData, Signature, Value, types};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc};
use sh4::decode::{Op, decode};

use crate::discover::StepInfo;
use crate::inline::{InlineEmitter, MetaState, Mode, PcVal, Plan, Vars, branch_target, plan};
use crate::region::{Region, Unit};
use crate::regcache::{Consts, NREG, Reg, RegCache, Touch, select_held};
use crate::runtime::{BlockCtx, Link, STOP_BITS, jit_step};
use crate::{DIRECT_SLOTS, Key, MAX_STEP_CYCLES};

/// Symbol the compiled code calls for each step.
pub const HELPER_SYMBOL: &str = "sh4_jit_step";

/// Profile counter kinds: a unit entered (one per unit, numbered as the units), a region edge
/// taken, and a unit that left through the chain.
pub const SITE_UNIT: u8 = 0;
/// See [`SITE_UNIT`].
pub const SITE_EDGE: u8 = 1;
/// See [`SITE_UNIT`].
pub const SITE_EXIT: u8 = 2;

/// Create the JIT module for this host and declare the helper in it. Returns the module and the
/// helper's id.
///
/// # Errors
/// Fails if Cranelift does not support this host or rejects the flags.
pub fn new_module() -> Result<(JITModule, FuncId), String> {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").map_err(|e| e.to_string())?;
    flags.set("preserve_frame_pointers", "false").map_err(|e| e.to_string())?;
    flags.set("unwind_info", "false").map_err(|e| e.to_string())?;
    // The IR verifier checks every generated function. It is on in tests and debug builds, and off
    // in release builds, where it only costs compile time.
    let verifier = if cfg!(any(test, debug_assertions)) { "true" } else { "false" };
    flags.set("enable_verifier", verifier).map_err(|e| e.to_string())?;
    #[allow(unused_mut, reason = "measurement switch, x86_64 only")]
    let mut isa_builder = cranelift_native::builder()?;
    // Measurement only (profiling branches): compile as if the CPU had no FMA3.
    #[cfg(target_arch = "x86_64")]
    if std::env::var_os("SH4_JIT_NO_FMA").is_some() {
        use cranelift_codegen::settings::Configurable as _;
        isa_builder.set("has_fma", "false").map_err(|e| e.to_string())?;
    }
    let isa = isa_builder.finish(settings::Flags::new(flags)).map_err(|e| e.to_string())?;
    let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    builder.symbol(HELPER_SYMBOL, (jit_step as *const ()).cast());
    let mut module = JITModule::new(builder);
    let helper_sig = helper_signature(&module);
    let helper = module.declare_function(HELPER_SYMBOL, Linkage::Import, &helper_sig).map_err(|e| e.to_string())?;
    Ok((module, helper))
}

/// Calling convention of compiled blocks and the step helper. On Windows `x86_64` the host default
/// makes `XMM6`-`XMM15`, `RSI` and `RDI` callee-saved, and blocks keep guest FR registers in XMM
/// registers, so every block saved and restored about eight of them (0.7 on Linux). System V
/// avoids that and gives the Linux code size; the Rust side uses `extern "sysv64"` to match.
pub(crate) fn jit_call_conv(module: &JITModule) -> CallConv {
    if cfg!(all(windows, target_arch = "x86_64")) { CallConv::SystemV } else { module.isa().default_call_conv() }
}

/// Signature of the step helper: `(ctx, pc) -> packed`.
pub(crate) fn helper_signature(module: &JITModule) -> Signature {
    let mut sig = module.make_signature();
    sig.call_conv = jit_call_conv(module);
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I32));
    sig.returns.push(AbiParam::new(types::I32));
    sig
}

/// Signature of a compiled function: `(ctx) -> next entry or 0`.
pub(crate) fn block_signature(module: &JITModule) -> Signature {
    let mut sig = module.make_signature();
    sig.call_conv = jit_call_conv(module);
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

/// Whether a block may chain or loop after a step: neither the step nor its delay slot may change
/// SR (the successor would need another interrupt decision), change FPSCR outside the inline
/// FRCHG/FSCHG (the successor would need another key), sleep, trap or be illegal. A slot that
/// changes the key is a helper step, so the key the block ends with is the key of its successor
/// only when the step itself is not such a slot.
pub(crate) fn may_chain_after(step: StepInfo) -> bool {
    let blocks_slot = |op: Op| {
        matches!(op, Op::LdcSr | Op::LdcLSr | Op::LdsFpscr | Op::LdsLFpscr | Op::Sleep | Op::Illegal | Op::Rte | Op::Trapa)
    };
    let blocks_op = |op: Op| {
        matches!(op, Op::LdcLSr | Op::LdsFpscr | Op::LdsLFpscr | Op::Sleep | Op::Illegal | Op::Rte | Op::Trapa)
    };
    let op = decode(step.raw);
    let slot = if step.delayed { decode(step.slot) } else { Op::Nop };
    !(blocks_op(op) || blocks_slot(slot) || matches!(slot, Op::Frchg | Op::Fschg))
}

/// The branch target of a step whose taken successor is a fixed PC: BT/BF/BT/S/BF/S (the taken
/// target) and BRA/BSR. `None` for register-indirect and return branches.
fn static_target(step: StepInfo) -> Option<u32> {
    match decode(step.raw) {
        Op::Bt | Op::Bf | Op::BtS | Op::BfS => Some(branch_target(step.pc, step.raw, false)),
        Op::Bra | Op::Bsr => Some(branch_target(step.pc, step.raw, true)),
        _ => None,
    }
}

/// The loop heads a region's steps branch back to: the static targets of branches at or after
/// them (a backward branch closes a loop). The machine asks the dispatcher to see these PCs (see
/// `Jit::set_loop_stops`).
pub(crate) fn loop_heads(steps: &[StepInfo]) -> impl Iterator<Item = u32> + '_ {
    steps.iter().filter_map(|s| static_target(*s).filter(|&t| t <= s.pc))
}

/// The key a block runs under after `step`: FRCHG and FSCHG toggle FPSCR.FR and FPSCR.SZ (key
/// bits 2 and 1) when the step runs inline, which is every such step outside a FD block.
pub(crate) fn key_after(step: StepInfo, key: Key) -> Key {
    if key.fpu_disabled() {
        return key;
    }
    match decode(step.raw) {
        Op::Frchg => Key(key.bits() ^ 0b100),
        Op::Fschg => Key(key.bits() ^ 0b010),
        _ => key,
    }
}

/// A compiled function, with its profile counters (see [`compile_region`]).
#[cfg(test)]
#[allow(dead_code, reason = "the tests compare the function; the worker reads BlockCode")]
pub struct Compiled {
    /// The function.
    pub func: FuncId,
    /// Profile counters, one per site (empty unless profiling). Written by the compiled code.
    pub counters: Box<[Cell<u64>]>,
    /// The kind of each site (`SITE_*`), in counter order.
    pub kinds: Vec<u8>,
}

/// A region's machine code, generated but not defined: the bytes, the alignment and the
/// relocations `cranelift_jit` would give the function on definition, and the profile counters.
pub struct BlockCode {
    /// The function's id in the module it was declared in.
    pub func: FuncId,
    /// Profile counters, one per site (empty unless profiling). Written by the compiled code.
    pub counters: Box<[Cell<u64>]>,
    /// The kind of each site (`SITE_*`), in counter order.
    pub kinds: Vec<u8>,
    /// The machine code.
    pub bytes: Vec<u8>,
    /// The alignment `buffer.min_alignment` gives the code (`define_function_bytes` applies the ISA's
    /// own minimum on top).
    pub alignment: u64,
    /// The relocations, as `cranelift_jit` builds them on definition.
    pub relocs: Vec<ModuleReloc>,
}

/// Generate the function `name` that runs `region` and chains as described in the module docs,
/// without defining it. The function is declared in `module` as local and never defined there.
///
/// The function is emitted twice. The first emission holds no guest register in a variable, so
/// every access goes to memory and is recorded ([`Touch`]). The second holds exactly the registers
/// the first one touched, and flushes exactly the ones it writes. The two emissions must record
/// the same accesses and the same sites, or the function is not compiled.
///
/// `hot`, when set, makes a chain into a block that reaches that many chain attempts leave for the
/// dispatcher instead, so that the block can be turned into a region there. `profile` adds the
/// counters. `block_timing` selects the timing mode (see the module docs): per-step cycle checks
/// when false, whole units when true.
///
/// # Errors
/// Fails if Cranelift rejects the generated function, or if the two emissions disagree.
pub fn compile_region_code(
    module: &mut JITModule,
    helper: FuncId,
    name: &str,
    region: &Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
) -> Result<BlockCode, String> {
    let sig = block_signature(module);
    let func_id = module.declare_function(name, Linkage::Local, &sig).map_err(|e| e.to_string())?;
    let mut scratch = Function::new();
    scratch.signature = sig.clone();
    let margin = entry_margin(block_timing);
    let (first, counts, kinds) = emit_region(module, helper, &mut scratch, region, hot, margin, 0, 0, 0);
    let counters: Box<[Cell<u64>]> = if profile { (0..kinds.len()).map(|_| Cell::new(0)).collect() } else { Box::new([]) };
    // The counters are a plain array of u64 cells. Their address is compiled in, and the array
    // lives in the function's entry, which owns it.
    let base = if profile { counters.as_ptr().expose_provenance() as u64 } else { 0 };
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let held = select_held(first, &counts);
    let (second, _, kinds2) = emit_region(module, helper, &mut ctx.func, region, hot, margin, base, held, first.wrote & held);
    if second != first || kinds2 != kinds {
        module.clear_context(&mut ctx);
        return Err(format!("register accesses differ between emissions: {first:?} and {second:?}"));
    }
    // Diagnostic: with SH4_JIT_DISASM=<hex pc>, print the IR and host code of the function whose
    // entry unit starts at that PC. Debug and profiling builds only: release builds never read the
    // variable.
    let disasm = cfg!(any(debug_assertions, feature = "profiling"))
        && std::env::var("SH4_JIT_DISASM")
            .ok()
            .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .is_some_and(|pc| region.units.iter().any(|u| u.steps.iter().any(|s| s.pc == pc)));
    if disasm {
        ctx.set_disasm(true);
        #[cfg(any(debug_assertions, feature = "profiling"))]
        eprintln!("jit disasm: IR\n{}", ctx.func.display());
    }
    // The same steps `cranelift_jit::JITModule::define_function` takes, minus the definition.
    ctx.compile(module.isa(), &mut ControlPlane::default()).map_err(|e| format!("{e:?}"))?;
    if disasm
        && let Some(code) = ctx.compiled_code()
        && cfg!(any(debug_assertions, feature = "profiling"))
    {
        eprintln!("jit disasm: host code\n{}", code.vcode.as_deref().unwrap_or("(none)"));
    }
    let code = ctx.compiled_code().ok_or_else(|| "no compiled code".to_string())?;
    let alignment = code.buffer.min_alignment as u64;
    let bytes = code.code_buffer().to_vec();
    let relocs = code.buffer.relocs().iter().map(|r| ModuleReloc::from_mach_reloc(r, &ctx.func, func_id)).collect();
    module.clear_context(&mut ctx);
    Ok(BlockCode { func: func_id, counters, kinds, bytes, alignment, relocs })
}

/// [`compile_region_code`] and then the definition of its bytes: the function is defined, not
/// finalized. The compile path of the worker and the cache goes through [`crate::worker::build`];
/// this is the form the tests use to compare against.
///
/// # Errors
/// Fails as [`compile_region_code`] does, or if the module rejects the definition.
#[cfg(test)]
pub fn compile_region(
    module: &mut JITModule,
    helper: FuncId,
    name: &str,
    region: &Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
) -> Result<Compiled, String> {
    let code = compile_region_code(module, helper, name, region, hot, profile, block_timing)?;
    module.define_function_bytes(code.func, code.alignment, &code.bytes, &code.relocs).map_err(|e| e.to_string())?;
    Ok(Compiled { func: code.func, counters: code.counters, kinds: code.kinds })
}

/// Per-function state of one emission: the region, the unit heads, and the sites.
struct Cx<'a> {
    region: &'a Region,
    /// The head block of each unit.
    heads: Vec<Block>,
    /// True when the function loads `last_pc`/`cur_pc`/`in_slot` at entry (multi-unit regions or a
    /// unit-0 native loop back to step 0).
    needs_entry_meta: bool,
    /// The chain threshold (see [`compile_region`]).
    hot: Option<u64>,
    /// The cycles a unit's entry needs before the cycle limit (see [`entry_margin`]). Zero is
    /// block timing, which also leaves out the per-step cycle checks.
    margin: u64,
    /// Base address of the profile counters, or zero.
    counters: u64,
    /// The kind of each site so far (units first, then edges and exits in emission order).
    kinds: Vec<u8>,
}

impl Cx<'_> {
    /// A new counter site of `kind`; returns its index.
    fn site(&mut self, kind: u8) -> usize {
        self.kinds.push(kind);
        self.kinds.len() - 1
    }
}

/// True when `cx.heads[0]` can be entered from inside the function (multi-unit region, native
/// loop back to step 0, or a side exit / end edge targeting unit 0's entry).
fn head0_has_backedge(region: &Region) -> bool {
    if region.units.len() > 1 {
        return true;
    }
    let u0 = &region.units[0];
    if unit_loop_head(u0) == Some(0) {
        return true;
    }
    let len = u0.steps.len();
    for (i, step) in u0.steps.iter().enumerate() {
        if i + 1 < len
            && matches!(decode(step.raw), Op::Bt | Op::Bf)
            && branch_target(step.pc, step.raw, false) == u0.pc
            && u0.keys[i] == u0.key
        {
            return true;
        }
    }
    region.end_candidates(0).into_iter().any(|pc| region.target(pc, u0.end) == Some(0))
}

/// Step index of a unit's native loop head, if its last step is a chainable static branch back to
/// an earlier step of the same unit under the same key.
fn unit_loop_head(unit: &Unit) -> Option<usize> {
    let steps = &unit.steps;
    let last = *steps.last()?;
    if !may_chain_after(last) {
        return None;
    }
    let target = static_target(last)?;
    let j = steps.iter().position(|s| s.pc == target)?;
    (unit.keys[j] == unit.end).then_some(j)
}

/// Emit the function body into `func`, with the registers in `held` cached in variables and the
/// ones in `dirty` (a subset of `held`) flushed. `margin` is the entry margin of the timing mode
/// (see [`entry_margin`]). Returns the registers the body accessed and the kind of each counter
/// site.
#[allow(clippy::too_many_arguments, reason = "the region, the chain threshold, the timing, the counters and the register sets")]
fn emit_region(
    module: &mut JITModule,
    helper: FuncId,
    func: &mut Function,
    region: &Region,
    hot: Option<u64>,
    margin: u64,
    counters: u64,
    held: u64,
    dirty: u64,
) -> (Touch, [u32; NREG], Vec<u8>) {
    let helper_ref = module.declare_func_in_func(helper, func);
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(func, &mut fb_ctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let ctx_ptr = b.block_params(entry)[0];
    let entry_units = region.entry_units();
    let multi_entry = entry_units.len() > 1;
    let needs_entry_meta = head0_has_backedge(region);
    // The invariants of the function, loaded once here. Everything below uses these values.
    let consts = Consts::load(&mut b, ctx_ptr, margin > 0);
    let vars = Vars::declare(&mut b);
    vars.load_counts(&mut b, ctx_ptr);
    let entry_pc = if needs_entry_meta {
        if multi_entry {
            Some(vars.load_meta(&mut b, ctx_ptr, consts.cpu, None))
        } else {
            let _ = vars.load_meta(&mut b, ctx_ptr, consts.cpu, Some(region.units[0].pc));
            None
        }
    } else {
        None
    };
    let regs = RegCache::new(&mut b, consts, held, dirty);
    regs.load_held(&mut b);

    let heads: Vec<Block> = (0..region.units.len()).map(|_| b.create_block()).collect();
    if let Some(epc) = entry_pc {
        let dispatch = b.create_block();
        let is0 = b.ins().icmp_imm_u(IntCC::Equal, epc, i64::from(region.units[0].pc));
        b.ins().brif(is0, heads[0], &[], dispatch, &[]);
        b.switch_to_block(dispatch);
        b.set_cold_block(dispatch);
        let mut sw = Switch::new();
        for &u in &entry_units[1..] {
            sw.set_entry(u128::from(region.units[u].pc), heads[u]);
        }
        sw.emit(&mut b, epc, heads[0]);
    } else {
        b.ins().jump(heads[0], &[]);
    }
    let mut cx = Cx {
        region,
        heads,
        needs_entry_meta,
        hot,
        margin,
        counters,
        kinds: vec![SITE_UNIT; region.units.len()],
    };
    let mut emitter = InlineEmitter::new(
        vars,
        helper_ref,
        region.units[0].key,
        regs,
        if needs_entry_meta { MetaState::InVars } else { MetaState::Unchanged },
    );
    for u in 0..region.units.len() {
        emit_unit(&mut b, ctx_ptr, &mut emitter, &mut cx, consts, u);
    }

    emitter.finish_cold_exits(&mut b, ctx_ptr);

    b.seal_all_blocks();
    b.finalize(module.target_config());
    (emitter.regs.touch(), emitter.regs.counts(), cx.kinds)
}

/// Emit unit `u`: its steps, then its end (a native loop, region edges, or a chain or exit).
fn emit_unit<'a>(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    em: &mut InlineEmitter<'a>,
    cx: &mut Cx<'a>,
    consts: Consts,
    unit_index: usize,
) {
    let region = cx.region;
    let unit = &region.units[unit_index];
    let steps = &unit.steps;
    let len = steps.len();
    b.switch_to_block(cx.heads[unit_index]);
    bump(b, cx.counters, unit_index);

    em.pending_cycles = 0;
    em.pending_steps = 0;
    em.meta = if cx.needs_entry_meta { MetaState::InVars } else { MetaState::Unchanged };

    let cur = unit.end;
    let last = steps[len - 1];
    let loop_head = unit_loop_head(unit);

    // Register facts (see `RegCache::is_unflushed`) and intra-block address validation caches do
    // not carry into a unit, which region edges enter, nor into a native loop's first step.
    em.regs.forget_all();
    em.reset_addr_cache();
    em.set_pool(&unit.pool);
    let mut loop_blk: Option<Block> = None;
    for (i, step) in steps.iter().enumerate() {
        if loop_head == Some(i) {
            if i == 0 {
                loop_blk = Some(cx.heads[unit_index]);
            } else {
                em.materialize(b, ctx_ptr);
                let blk = b.create_block();
                b.ins().jump(blk, &[]);
                b.switch_to_block(blk);
                loop_blk = Some(blk);
            }
            em.regs.forget_all();
            em.reset_addr_cache();
        }
        if i > 0 && cx.margin > 0 {
            // Exact timing: the step runs only when it ends strictly before the cycle limit;
            // otherwise the run leaves here, exactly as after step `i - 1`. Block timing has no
            // such check: the unit runs to its end.
            emit_step_fits(b, ctx_ptr, em, consts, step_cycles(*step));
        }
        let key = unit.keys[i];
        em.key = key;
        let op = decode(step.raw);
        if i + 1 < len && matches!(op, Op::Bt | Op::Bf) {
            // A conditional branch in the middle of the unit: taken leaves for its target, not
            // taken falls through.
            side_branch(b, ctx_ptr, em, cx, consts, *step, op, key);
        } else if i + 1 == len
            && may_chain_after(*step)
            && let Some(Plan::Branch { op: br_op @ (Op::Bt | Op::Bf | Op::BtS | Op::BfS), slot }) = plan(*step, key)
        {
            // Direct conditional unit end: split taken and not-taken without merging into a
            // variable PC, so both sides get compile-time constant targets for loop-back, region
            // edges, stop checks, and link slot hashing.
            let t_flag = em.regs.get(b, Reg::T);
            let taken_flag = if matches!(br_op, Op::Bt | Op::BtS) { t_flag } else { b.ins().bxor_imm_u(t_flag, 1) };
            let taken = b.create_block();
            let not_taken = b.create_block();
            b.ins().brif(taken_flag, taken, &[], not_taken, &[]);

            let saved = (em.pending_cycles, em.pending_steps, em.meta, em.regs.unflushed_mask());

            b.switch_to_block(taken);
            let target_pc = branch_target(step.pc, step.raw, false);
            if let Some(slot_op) = slot {
                em.emit_branch_slot(b, ctx_ptr, *step, slot_op);
                em.pending_cycles += 2;
                em.pending_steps += 1;
                em.meta = MetaState::Known {
                    next_pc: PcVal::Const(target_pc),
                    cur_pc: step.pc.wrapping_add(2),
                    in_slot: true,
                    last_pc: step.pc,
                };
            } else {
                em.pending_cycles += 1;
                em.pending_steps += 1;
                em.meta = MetaState::Known {
                    next_pc: PcVal::Const(target_pc),
                    cur_pc: step.pc,
                    in_slot: false,
                    last_pc: step.pc,
                };
            }
            finish_unit_exit(b, ctx_ptr, em, cx, consts, unit_index, loop_head, loop_blk, cur);

            b.switch_to_block(not_taken);
            (em.pending_cycles, em.pending_steps, em.meta) = (saved.0, saved.1, saved.2);
            em.regs.set_unflushed_mask(saved.3);
            em.reset_addr_cache();
            em.pending_cycles += 1;
            em.pending_steps += 1;
            em.meta = MetaState::Known {
                next_pc: PcVal::Const(step.pc.wrapping_add(2)),
                cur_pc: step.pc,
                in_slot: false,
                last_pc: step.pc,
            };
            finish_unit_exit(b, ctx_ptr, em, cx, consts, unit_index, loop_head, loop_blk, cur);
            return;
        } else if i + 1 == len && !step.delayed && op == Op::LdcSr && Mode::of(key).md {
            em.emit_ldc_sr_fast(b, ctx_ptr, *step);
        } else {
            em.emit(b, ctx_ptr, &steps[i..], &unit.keys[i..]);
        }
    }

    if !may_chain_after(last) || (decode(last.raw) == Op::LdcSr && !Mode::of(cur).md) {
        em.regs.flush(b);
        let _ = em.store_state(b, ctx_ptr, true);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().return_(&[zero]);
        return;
    }
    finish_unit_exit(b, ctx_ptr, em, cx, consts, unit_index, loop_head, loop_blk, cur);
}

/// Emit the loop-back, region edges, and chain/return exit at the end of a unit path.
#[allow(clippy::too_many_arguments, reason = "unit exit context")]
fn finish_unit_exit(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    em: &mut InlineEmitter,
    cx: &mut Cx,
    consts: Consts,
    unit_index: usize,
    loop_head: Option<usize>,
    loop_blk: Option<Block>,
    cur: Key,
) {
    let region = cx.region;
    let unit = &region.units[unit_index];
    let steps = &unit.steps;
    let len = steps.len();
    let const_pc = match em.meta {
        MetaState::Known { next_pc: PcVal::Const(pc), .. } => Some(pc),
        _ => None,
    };

    if let (Some(j), Some(head_blk)) = (loop_head, loop_blk)
        && (const_pc.is_none() || const_pc == Some(steps[j].pc))
    {
        let pass_steps = (len - j) as u64;
        let no_loop = b.create_block();
        emit_loop_back(b, ctx_ptr, em, consts, cx.margin, steps[j].pc, pass_steps, head_blk, no_loop);
        b.switch_to_block(no_loop);
    }
    // Region edges: when the target PC is a compile-time constant, check only that single unit
    // without a runtime PC comparison; otherwise check each static candidate against `vars.pc`.
    if let Some(target_pc) = const_pc {
        if let Some(target_unit) = region.target(target_pc, cur) {
            let saved = (em.pending_cycles, em.pending_steps, em.meta);
            em.materialize(b, ctx_ptr);
            let site = cx.site(SITE_EDGE);
            let fail = b.create_block();
            emit_edge(b, ctx_ptr, consts, em.vars, cx, target_unit, None, site, fail);
            b.switch_to_block(fail);
            let _ = saved;
        }
    } else {
        let candidates = region.end_candidates(unit_index);
        if !candidates.is_empty() {
            let mut materialized = false;
            for pc in candidates {
                let Some(target_unit) = region.target(pc, cur) else {
                    continue;
                };
                if !materialized {
                    em.materialize(b, ctx_ptr);
                    materialized = true;
                }
                let site = cx.site(SITE_EDGE);
                let fail = b.create_block();
                emit_edge(b, ctx_ptr, consts, em.vars, cx, target_unit, Some(pc), site, fail);
                b.switch_to_block(fail);
            }
        }
    }
    emit_leave(b, ctx_ptr, consts, em, cx, cur);
}

/// The most cycles `step` can take: 2 for a delayed branch with its slot, else 1 (see
/// `Cpu::step`).
fn step_cycles(step: StepInfo) -> u64 {
    if step.delayed { 2 } else { 1 }
}

/// The cycles a unit's entry needs before the cycle limit: `cycles + margin < cycle_limit`.
/// Exact timing checks that the unit's first step fits (`MAX_STEP_CYCLES`); block timing only that
/// the run has not reached the limit (zero).
fn entry_margin(block_timing: bool) -> u64 {
    if block_timing { 0 } else { MAX_STEP_CYCLES }
}

/// Emit the cycle part of an entry test: `cycles + margin < cycle_limit` (see [`entry_margin`]).
fn emit_cycles_fit(b: &mut FunctionBuilder, cycles: Value, margin: u64, cycle_limit: Value) -> Value {
    let end = if margin == 0 { cycles } else { b.ins().iadd_imm_u(cycles, margin as i64) };
    b.ins().icmp(IntCC::UnsignedLessThan, end, cycle_limit)
}

/// Emit the exact-timing cycle check before a step that may take up to `cycles` cycles: when
/// `cycles + the run's cycles >= cycle_limit`, take a cold exit that flushes and returns 0;
/// otherwise continue in a new block, where the builder is left.
fn emit_step_fits(b: &mut FunctionBuilder, ctx_ptr: Value, em: &mut InlineEmitter, k: Consts, cycles: u64) {
    let run = b.use_var(em.vars.cycles);
    let end = b.ins().iadd_imm_u(run, (em.pending_cycles + cycles) as i64);
    let cycle_limit = k.cycle_limit(b, ctx_ptr);
    let over = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, end, cycle_limit);
    em.emit_cap_branch(b, over);
}

/// A conditional branch (BT or BF) in the middle of a unit. Taken, the step's PC and run state are
/// set for the target: a region edge when the target is a unit of the region, otherwise the block
/// leaves and chains to the target under `key`. Not taken, the step falls through with deferred
/// bookkeeping. The builder is left in the not-taken continuation block.
#[allow(clippy::too_many_arguments, reason = "the step's context, one value each")]
fn side_branch(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    em: &mut InlineEmitter,
    cx: &mut Cx,
    k: Consts,
    step: StepInfo,
    op: Op,
    key: Key,
) {
    let t_flag = em.regs.get(b, Reg::T);
    let taken_flag = if op == Op::Bt { t_flag } else { b.ins().bxor_imm_u(t_flag, 1) };
    let taken = b.create_block();
    let cont = b.create_block();
    b.ins().brif(taken_flag, taken, &[], cont, &[]);

    let saved_cyc = em.pending_cycles;
    let saved_stp = em.pending_steps;
    let saved_unflushed = em.regs.unflushed_mask();

    b.switch_to_block(taken);
    let target_pc = branch_target(step.pc, step.raw, false);
    em.pending_cycles = saved_cyc + 1;
    em.pending_steps = saved_stp + 1;
    em.meta = MetaState::Known {
        next_pc: PcVal::Const(target_pc),
        cur_pc: step.pc,
        in_slot: false,
        last_pc: step.pc,
    };
    let region = cx.region;
    if let Some(t) = region.target(target_pc, key) {
        em.materialize(b, ctx_ptr);
        let site = cx.site(SITE_EDGE);
        let fail = b.create_block();
        emit_edge(b, ctx_ptr, k, em.vars, cx, t, None, site, fail);
        b.switch_to_block(fail);
    }
    emit_leave(b, ctx_ptr, k, em, cx, key);

    b.switch_to_block(cont);
    em.regs.set_unflushed_mask(saved_unflushed);
    em.pending_cycles = saved_cyc + 1;
    em.pending_steps = saved_stp + 1;
    em.meta = MetaState::Known {
        next_pc: PcVal::Const(step.pc.wrapping_add(2)),
        cur_pc: step.pc,
        in_slot: false,
        last_pc: step.pc,
    };
}

/// Emit the test of a region edge to unit `t`. When `pc` is given, the CPU's PC must be it. The
/// unit must fit both budgets of the run, the chain rule: the entry cycle test of the timing mode,
/// `cycles + margin < cycle_limit` (see [`entry_margin`]), and all its steps, `steps + unit steps
/// <= step_limit`. Taken, jump to the unit's head; otherwise jump to `fail`.
/// The run state is read from the variables, which are the authority while the function runs.
/// The caller switches to `fail` afterwards.
#[allow(clippy::too_many_arguments, reason = "the edge's target, budget, counter and failure path")]
fn emit_edge(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    k: Consts,
    vars: Vars,
    cx: &mut Cx,
    t: usize,
    pc: Option<u32>,
    site: usize,
    fail: Block,
) {
    let unit = &cx.region.units[t];
    let cycles = b.use_var(vars.cycles);
    let cycle_limit = k.cycle_limit(b, ctx_ptr);
    let in_cycles = emit_cycles_fit(b, cycles, cx.margin, cycle_limit);
    let steps = b.use_var(vars.steps);
    let end_steps = b.ins().iadd_imm_u(steps, unit.steps.len() as i64);
    let step_limit = Consts::step_limit(b, ctx_ptr);
    let in_steps = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end_steps, step_limit);
    let mut ok = b.ins().band(in_cycles, in_steps);
    if let Some(pc) = pc {
        let at = b.use_var(vars.pc);
        let at_pc = b.ins().icmp_imm_u(IntCC::Equal, at, i64::from(pc));
        ok = b.ins().band(ok, at_pc);
    }
    let head = cx.heads[t];
    if cx.counters == 0 {
        b.ins().brif(ok, head, &[], fail, &[]);
    } else {
        let go = b.create_block();
        b.ins().brif(ok, go, &[], fail, &[]);
        b.switch_to_block(go);
        bump(b, cx.counters, site);
        b.ins().jump(head, &[]);
    }
}

/// Emit the leave path of a unit that cannot continue in the region: flush the registers, store
/// the run state, and chain to the block for the CPU's PC under `key` (or return zero). The
/// builder is left in a block that returns zero.
fn emit_leave(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    k: Consts,
    em: &InlineEmitter,
    cx: &mut Cx,
    key: Key,
) {
    em.regs.flush(b);
    let (cycles, steps, const_pc, pc_val) = em.store_state(b, ctx_ptr, false);
    let site = cx.site(SITE_EXIT);
    bump(b, cx.counters, site);
    let no_chain = b.create_block();
    emit_chain(b, ctx_ptr, k, key, cycles, steps, const_pc, pc_val, no_chain, cx.hot, cx.margin);
    b.switch_to_block(no_chain);
    em.store_tail_meta(b);
    let zero = b.ins().iconst(types::I64, 0);
    b.ins().return_(&[zero]);
}

/// Add one to profile counter `site`, when profiling (`counters` is its base address).
fn bump(b: &mut FunctionBuilder, counters: u64, site: usize) {
    if counters == 0 {
        return;
    }
    let trusted = MemFlagsData::trusted();
    let at = b.ins().iconst(types::I64, (counters + 8 * site as u64) as i64);
    let v = b.ins().load(types::I64, trusted, at, 0);
    let v = b.ins().iadd_imm_u(v, 1);
    b.ins().store(trusted, v, at, 0);
}

/// Jump to `stop` when the loop-stop bit of `pc` is set, else to `go` (see [`BlockCtx::stops`]).
/// Bit `(pc >> 1) & (STOP_BITS - 1)`, stored in byte `bit >> 3`. When `const_pc` is known, the
/// byte offset and bit mask are folded at compile time.
fn emit_stop_test(b: &mut FunctionBuilder, ctx_ptr: Value, const_pc: Option<u32>, pc: Value, stop: Block, go: Block) {
    let trusted = MemFlagsData::trusted();
    let bits = b.ins().load(types::I64, trusted, ctx_ptr, std::mem::offset_of!(BlockCtx, stops) as i32);
    let hit = if let Some(c) = const_pc {
        let idx = (c >> 1) & (STOP_BITS as u32 - 1);
        let byte = (idx >> 3) as i32;
        let mask = 1i64 << (idx & 7);
        let word = b.ins().load(types::I8, trusted, bits, byte);
        let word = b.ins().uextend(types::I32, word);
        b.ins().band_imm_u(word, mask)
    } else {
        let idx = b.ins().ushr_imm_u(pc, 1);
        let idx = b.ins().band_imm_u(idx, (STOP_BITS - 1) as i64);
        let byte = b.ins().ushr_imm_u(idx, 3);
        let byte = b.ins().uextend(types::I64, byte);
        let at = b.ins().iadd(bits, byte);
        let word = b.ins().load(types::I8, trusted, at, 0);
        let word = b.ins().uextend(types::I32, word);
        let shift = b.ins().band_imm_u(idx, 7);
        let set = b.ins().ushr(word, shift);
        b.ins().band_imm_u(set, 1)
    };
    b.ins().brif(hit, stop, &[], go, &[]);
}

/// Emit the chaining epilogue: look up the link for the CPU's PC under `key` and return its entry
/// when the run's budgets allow it; otherwise jump to `no_chain`. Uses the live `cycles`, `steps`,
/// `pc` and `Consts` values directly without reloading them from memory.
#[allow(clippy::too_many_arguments, reason = "the chain's live state, key, budgets and target")]
fn emit_chain(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    k: Consts,
    key: Key,
    cycles: Value,
    steps: Value,
    const_pc: Option<u32>,
    pc: Value,
    no_chain: Block,
    hot: Option<u64>,
    margin: u64,
) {
    let trusted = MemFlagsData::trusted();
    let ctx_off = |field: usize| field as i32;
    let go = b.create_block();
    emit_stop_test(b, ctx_ptr, const_pc, pc, no_chain, go);
    b.switch_to_block(go);
    let key_v = b.ins().iconst(types::I32, i64::from(key.bits()));
    let links = b.ins().load(types::I64, trusted, ctx_ptr, ctx_off(std::mem::offset_of!(BlockCtx, links)));
    let (slot_idx, link) = if let Some(c) = const_pc {
        let slot = (((c >> 1) ^ (c >> 13) ^ u32::from(key.bits())) as usize) & (DIRECT_SLOTS - 1);
        let offset = (slot * std::mem::size_of::<Link>()) as i64;
        (None, b.ins().iadd_imm_u(links, offset))
    } else {
        // slot = ((pc >> 1) ^ (pc >> 13) ^ key) & (DIRECT_SLOTS - 1), the same slot as `direct_slot`
        let p1 = b.ins().ushr_imm_u(pc, 1);
        let p13 = b.ins().ushr_imm_u(pc, 13);
        let mix = b.ins().bxor(p1, p13);
        let mix = b.ins().bxor(mix, key_v);
        let slot = b.ins().band_imm_u(mix, (DIRECT_SLOTS - 1) as i64);
        let slot64 = b.ins().uextend(types::I64, slot);
        debug_assert_eq!(std::mem::size_of::<Link>(), 16);
        let offset = b.ins().ishl_imm_u(slot64, 4);
        (Some(slot64), b.ins().iadd(links, offset))
    };
    if let Some(hot) = hot {
        let hits_base = b.ins().load(types::I64, trusted, ctx_ptr, ctx_off(std::mem::offset_of!(BlockCtx, link_hits)));
        let hit_ptr = match (const_pc, slot_idx) {
            (Some(c), _) => {
                let slot = (((c >> 1) ^ (c >> 13) ^ u32::from(key.bits())) as usize) & (DIRECT_SLOTS - 1);
                b.ins().iadd_imm_u(hits_base, (slot * 8) as i64)
            }
            (None, Some(slot64)) => {
                let off = b.ins().ishl_imm_u(slot64, 3);
                b.ins().iadd(hits_base, off)
            }
            _ => unreachable!(),
        };
        let hits = b.ins().load(types::I64, trusted, hit_ptr, 0);
        let hits = b.ins().iadd_imm_u(hits, 1);
        b.ins().store(trusted, hits, hit_ptr, 0);
        let reached = b.ins().icmp_imm_u(IntCC::Equal, hits, hot as i64);
        let go_on = b.create_block();
        b.ins().brif(reached, no_chain, &[], go_on, &[]);
        b.switch_to_block(go_on);
    }
    let l_func = b.ins().load(types::I64, trusted, link, std::mem::offset_of!(Link, func) as i32);
    let (same_id, l_steps) = if cfg!(target_endian = "little") {
        debug_assert_eq!(std::mem::offset_of!(Link, pc), 0);
        debug_assert_eq!(std::mem::offset_of!(Link, key_steps), 4);
        // Load `pc` (bits 0..32), `key` (bits 32..40), and `steps` (bits 40..64) in one I64 load.
        let word = b.ins().load(types::I64, trusted, link, std::mem::offset_of!(Link, pc) as i32);
        let l_steps = b.ins().ushr_imm_u(word, 40);
        let l_pk = b.ins().band_imm_u(word, 0x00FF_FFFF_FFFF);
        let want_pk = if let Some(c) = const_pc {
            b.ins().iconst(types::I64, (u64::from(c) | (u64::from(key.bits()) << 32)) as i64)
        } else {
            let pc64 = b.ins().uextend(types::I64, pc);
            b.ins().bor_imm_u(pc64, (u64::from(key.bits()) << 32) as i64)
        };
        (b.ins().icmp(IntCC::Equal, l_pk, want_pk), l_steps)
    } else {
        let l_pc = b.ins().load(types::I32, trusted, link, std::mem::offset_of!(Link, pc) as i32);
        let l_ks = b.ins().load(types::I32, trusted, link, std::mem::offset_of!(Link, key_steps) as i32);
        let l_key = b.ins().band_imm_u(l_ks, 0xFF);
        let l_steps32 = b.ins().ushr_imm_u(l_ks, 8);
        let l_steps = b.ins().uextend(types::I64, l_steps32);
        let same_pc = b.ins().icmp(IntCC::Equal, l_pc, pc);
        let same_key = b.ins().icmp(IntCC::Equal, l_key, key_v);
        (b.ins().band(same_pc, same_key), l_steps)
    };
    // Same block as the CPU asks for, linked, and within both budgets.
    let linked = b.ins().icmp_imm_u(IntCC::NotEqual, l_func, 0);
    let cycle_limit = k.cycle_limit(b, ctx_ptr);
    let in_cycles = emit_cycles_fit(b, cycles, margin, cycle_limit);
    let end_steps = b.ins().iadd(steps, l_steps);
    let step_limit = Consts::step_limit(b, ctx_ptr);
    let in_steps = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end_steps, step_limit);
    let c1 = b.ins().band(same_id, linked);
    let c2 = b.ins().band(in_cycles, in_steps);
    let ok = b.ins().band(c1, c2);
    let take = b.create_block();
    b.ins().brif(ok, take, &[], no_chain, &[]);
    b.switch_to_block(take);
    b.ins().return_(&[l_func]);
}

/// Emit the native-loop test at the end of a unit: when the CPU's PC is `target_pc` (the start of
/// step `head`) and the pass of `pass_steps` steps fits both budgets of the run, materialize the
/// pending state and jump to `head`; otherwise jump to `no_loop`.
#[allow(clippy::too_many_arguments, reason = "the loop's budget and target, one value each")]
fn emit_loop_back(
    b: &mut FunctionBuilder,
    ctx_ptr: Value,
    em: &mut InlineEmitter,
    k: Consts,
    margin: u64,
    target_pc: u32,
    pass_steps: u64,
    head: Block,
    no_loop: Block,
) {
    let (const_pc, pc) = em.current_pc(b);
    let cycles = em.current_cycles(b);
    let steps = em.current_steps(b);
    let cycle_limit = k.cycle_limit(b, ctx_ptr);
    let in_cycles = emit_cycles_fit(b, cycles, margin, cycle_limit);
    let end_steps = b.ins().iadd_imm_u(steps, pass_steps as i64);
    let step_limit = Consts::step_limit(b, ctx_ptr);
    let in_steps = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end_steps, step_limit);
    let mut ok = b.ins().band(in_cycles, in_steps);
    if const_pc != Some(target_pc) {
        let at_target = b.ins().icmp_imm_u(IntCC::Equal, pc, i64::from(target_pc));
        ok = b.ins().band(ok, at_target);
    }
    // A loop head the dispatcher must see leaves the run instead (see `emit_stop_test`).
    let check = b.create_block();
    b.ins().brif(ok, check, &[], no_loop, &[]);
    b.switch_to_block(check);
    let take = b.create_block();
    let target = b.ins().iconst(types::I32, i64::from(target_pc));
    emit_stop_test(b, ctx_ptr, Some(target_pc), target, no_loop, take);

    b.switch_to_block(take);
    let saved = (em.pending_cycles, em.pending_steps, em.meta);
    em.materialize(b, ctx_ptr);
    b.ins().jump(head, &[]);
    // Restore `em` for the `no_loop` path, which branches around `take`.
    (em.pending_cycles, em.pending_steps, em.meta) = saved;
}
