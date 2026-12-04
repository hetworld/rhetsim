//! AArch64 JIT frontend (core integer subset).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I64, I8};
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, Function, InstBuilder, MemFlagsData, Signature, Type, UserFuncName,
    Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use super::decode::{decode, Cond, Instruction, ShiftType, WriteBack};
use super::sysreg::{SYSREG_DAIF, SYSREG_ELR_EL1, SYSREG_NZCV, SYSREG_SPSR_EL1, SYSREG_VBAR_EL1};
use crate::engine::TcgEngine;
use crate::frontend::TcgFrontend;
use crate::host_backend::{HelperSymbol, TcgHostBackend};
use crate::host_backends::x86_64::CraneliftJitBackend;
use crate::ir::{CompiledBlock, TcgBlock};

pub const EXIT_BLOCK_END: u64 = 1;
pub const EXIT_SVC: u64 = 2;

type ArmBlockFn = unsafe extern "C" fn(*mut ArmJitState, *mut u8);

#[repr(C)]
pub struct ArmJitState {
    pub regs: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// NZCV in bits [31:28], matching the interpreter's `nzcv` field.
    pub nzcv: u64,
    pub daif: u64,
    pub vbar_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub exit_reason: u64,
    pub exit_pc: u64,
    pub insn_count: u64,
}

const STATE_SP: i32 = 31 * 8;
const STATE_PC: i32 = STATE_SP + 8;
const STATE_NZCV: i32 = STATE_PC + 8;
const STATE_DAIF: i32 = STATE_NZCV + 8;
const STATE_VBAR: i32 = STATE_DAIF + 8;
const STATE_ELR: i32 = STATE_VBAR + 8;
const STATE_SPSR: i32 = STATE_ELR + 8;
const STATE_EXIT_REASON: i32 = STATE_SPSR + 8;
const STATE_EXIT_PC: i32 = STATE_EXIT_REASON + 8;

const _: () = {
    assert!(std::mem::offset_of!(ArmJitState, sp) == STATE_SP as usize);
    assert!(std::mem::offset_of!(ArmJitState, pc) == STATE_PC as usize);
    assert!(std::mem::offset_of!(ArmJitState, nzcv) == STATE_NZCV as usize);
    assert!(std::mem::offset_of!(ArmJitState, daif) == STATE_DAIF as usize);
    assert!(std::mem::offset_of!(ArmJitState, vbar_el1) == STATE_VBAR as usize);
    assert!(std::mem::offset_of!(ArmJitState, elr_el1) == STATE_ELR as usize);
    assert!(std::mem::offset_of!(ArmJitState, spsr_el1) == STATE_SPSR as usize);
    assert!(std::mem::offset_of!(ArmJitState, exit_reason) == STATE_EXIT_REASON as usize);
    assert!(std::mem::offset_of!(ArmJitState, exit_pc) == STATE_EXIT_PC as usize);
};

#[repr(C)]
pub struct ArmHelperContext {
    pub cpu_ptr: *mut u8,
    pub load_fn: fn(*mut u8, u64, u64) -> u64,
    pub store_fn: fn(*mut u8, u64, u64, u64),
}

extern "C" fn arm_helper_load(context: *mut u8, addr: u64, size: u64) -> u64 {
    let context = unsafe { &mut *(context as *mut ArmHelperContext) };
    let load = context.load_fn;
    let cpu = context.cpu_ptr;
    load(cpu, addr, size)
}

extern "C" fn arm_helper_store(context: *mut u8, addr: u64, size: u64, value: u64) -> u64 {
    let context = unsafe { &mut *(context as *mut ArmHelperContext) };
    let store = context.store_fn;
    let cpu = context.cpu_ptr;
    store(cpu, addr, size, value);
    0
}

extern "C" fn arm_helper_sdiv(a: u64, b: u64) -> u64 {
    if b == 0 {
        0
    } else {
        (a as i64).wrapping_div(b as i64) as u64
    }
}

extern "C" fn arm_helper_udiv(a: u64, b: u64) -> u64 {
    a.checked_div(b).unwrap_or(0)
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub struct ArmKey {
    pub pc: u64,
}

/// The ARM frontend keeps only per-frontend lowering state; guest state is
/// passed in `ArmJitState`.
pub struct ArmFrontend {
    fb_ctx: FunctionBuilderContext,
}

impl ArmFrontend {
    pub fn new() -> Self {
        Self {
            fb_ctx: FunctionBuilderContext::new(),
        }
    }
}

impl Default for ArmFrontend {
    fn default() -> Self {
        Self::new()
    }
}

impl TcgFrontend for ArmFrontend {
    type State = ArmJitState;
    type Context = ArmHelperContext;
    type Key = ArmKey;

    fn arch_name(&self) -> &'static str {
        "aarch64"
    }

    fn cache_index(key: &ArmKey) -> usize {
        (key.pc >> 2) as usize
    }

    fn translate<B: TcgHostBackend>(
        &mut self,
        backend: &mut B,
        key: ArmKey,
        fetch: &dyn Fn(u64) -> Result<u64, (u64, u64)>,
    ) -> Option<TcgBlock> {
        self.compile_block(backend, key.pc, fetch)
    }

    fn execute(
        &self,
        block: &CompiledBlock,
        state: &mut ArmJitState,
        context: &mut ArmHelperContext,
    ) {
        let code: ArmBlockFn = unsafe { std::mem::transmute::<*const u8, ArmBlockFn>(block.code) };
        state.exit_reason = 0;
        state.exit_pc = state.pc;
        unsafe {
            code(state, context as *mut ArmHelperContext as *mut u8);
        }
        state.pc = state.exit_pc;
        state.insn_count = block.insn_count;
    }
}

impl ArmFrontend {
    fn compile_block<B: TcgHostBackend>(
        &mut self,
        backend: &mut B,
        start_pc: u64,
        fetch: &dyn Fn(u64) -> Result<u64, (u64, u64)>,
    ) -> Option<TcgBlock> {
        let mut insns = Vec::new();
        let mut pc = start_pc;
        while insns.len() < 128 {
            let raw = match fetch(pc) {
                Ok(raw) => raw as u32,
                Err(_) => break,
            };
            if raw == 0 {
                break;
            }
            let insn = decode(raw);
            if !is_supported(insn) {
                return None;
            }
            let end = is_block_end(insn);
            insns.push((insn, pc));
            pc += 4;
            if end {
                break;
            }
        }
        if insns.is_empty() {
            return None;
        }
        let end_pc = pc;

        let mut signature = Signature::new(CallConv::SystemV);
        signature.params.push(AbiParam::new(I64));
        signature.params.push(AbiParam::new(I64));
        let mut func = Function::with_name_signature(UserFuncName::testcase("arm_tb"), signature);
        let load_ref = backend.declare_helper(&mut func, "arm_helper_load");
        let store_ref = backend.declare_helper(&mut func, "arm_helper_store");
        let sdiv_ref = backend.declare_helper(&mut func, "arm_helper_sdiv");
        let udiv_ref = backend.declare_helper(&mut func, "arm_helper_udiv");
        let frontend_config = backend.target_config();

        let mut terminated = false;
        {
            let mut builder = FunctionBuilder::new(&mut func, &mut self.fb_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let state_ptr = builder.block_params(entry)[0];
            let mem_ctx = builder.block_params(entry)[1];
            let exit_block = builder.create_block();
            let ctx = EmitCtx {
                state_ptr,
                mem_ctx,
                load_ref,
                store_ref,
                sdiv_ref,
                udiv_ref,
                exit_block,
            };

            for &(insn, insn_pc) in &insns {
                if emit_instruction(&mut builder, &ctx, insn, insn_pc) {
                    terminated = true;
                    break;
                }
            }

            if !terminated {
                emit_exit_const(&mut builder, &ctx, end_pc, EXIT_BLOCK_END);
                builder.ins().jump(exit_block, &[]);
            }

            builder.switch_to_block(exit_block);
            builder.seal_block(exit_block);
            builder.ins().return_(&[]);
            builder.finalize(frontend_config);
        }

        Some(TcgBlock {
            function: func,
            guest_pc: start_pc,
            guest_end_pc: end_pc,
            insn_count: insns.len() as u64,
        })
    }
}

/// Facade for the ARM component/tests.
pub struct ArmJitEngine {
    engine: TcgEngine<ArmFrontend, CraneliftJitBackend>,
}

unsafe impl Send for ArmJitEngine {}
unsafe impl Sync for ArmJitEngine {}

impl Default for ArmJitEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ArmJitEngine {
    pub fn new() -> Self {
        Self {
            engine: TcgEngine::new(
                ArmFrontend::new(),
                CraneliftJitBackend::new(&arm_helper_symbols()),
            ),
        }
    }

    pub fn execute(
        &mut self,
        state: &mut ArmJitState,
        context: &mut ArmHelperContext,
        fetch: &dyn Fn(u64) -> Result<u64, (u64, u64)>,
    ) -> bool {
        let key = ArmKey { pc: state.pc };
        self.engine.execute(state, context, key, fetch)
    }

    pub fn set_hot_threshold(&mut self, threshold: u32) {
        self.engine.set_hot_threshold(threshold);
    }

    pub fn invalidate_all(&mut self) {
        self.engine.invalidate_all();
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        self.engine.stats()
    }

    pub fn cache_stats(&self) -> (u64, u64) {
        self.engine.cache_stats()
    }

    pub fn fallback_count(&self) -> u64 {
        self.engine.fallback_count()
    }
}

fn arm_helper_symbols() -> Vec<HelperSymbol> {
    const LOAD: &[Type] = &[I64, I64, I64];
    const STORE: &[Type] = &[I64, I64, I64, I64];
    vec![
        HelperSymbol {
            name: "arm_helper_load",
            params: LOAD,
            returns: &[I64],
            address: arm_helper_load as *const u8,
        },
        HelperSymbol {
            name: "arm_helper_store",
            params: STORE,
            returns: &[I64],
            address: arm_helper_store as *const u8,
        },
        HelperSymbol {
            name: "arm_helper_sdiv",
            params: &[I64, I64],
            returns: &[I64],
            address: arm_helper_sdiv as *const u8,
        },
        HelperSymbol {
            name: "arm_helper_udiv",
            params: &[I64, I64],
            returns: &[I64],
            address: arm_helper_udiv as *const u8,
        },
    ]
}

struct EmitCtx {
    state_ptr: Value,
    mem_ctx: Value,
    load_ref: FuncRef,
    store_ref: FuncRef,
    sdiv_ref: FuncRef,
    udiv_ref: FuncRef,
    exit_block: Block,
}

fn memflags() -> MemFlagsData {
    MemFlagsData::new()
}

fn iconst(builder: &mut FunctionBuilder, value: u64) -> Value {
    builder.ins().iconst(I64, value as i64)
}

fn load_state(builder: &mut FunctionBuilder, state_ptr: Value, offset: i32) -> Value {
    builder.ins().load(I64, memflags(), state_ptr, offset)
}

fn store_state(builder: &mut FunctionBuilder, state_ptr: Value, offset: i32, value: Value) {
    builder.ins().store(memflags(), value, state_ptr, offset);
}

fn load_gpr(builder: &mut FunctionBuilder, state_ptr: Value, reg: u8) -> Value {
    if reg == 31 {
        iconst(builder, 0)
    } else {
        load_state(builder, state_ptr, (reg as i32) * 8)
    }
}

fn load_gpr_or_sp(builder: &mut FunctionBuilder, state_ptr: Value, reg: u8) -> Value {
    if reg == 31 {
        load_state(builder, state_ptr, STATE_SP)
    } else {
        load_state(builder, state_ptr, (reg as i32) * 8)
    }
}

fn store_gpr(builder: &mut FunctionBuilder, state_ptr: Value, reg: u8, value: Value) {
    if reg != 31 {
        store_state(builder, state_ptr, (reg as i32) * 8, value);
    }
}

fn store_gpr_or_sp(builder: &mut FunctionBuilder, state_ptr: Value, reg: u8, value: Value) {
    if reg == 31 {
        store_state(builder, state_ptr, STATE_SP, value);
    } else {
        store_gpr(builder, state_ptr, reg, value);
    }
}

fn trunc(builder: &mut FunctionBuilder, value: Value, sf: bool) -> Value {
    if sf {
        value
    } else {
        builder.ins().band_imm_s(value, 0xFFFF_FFFF)
    }
}

fn emit_exit_const(builder: &mut FunctionBuilder, ctx: &EmitCtx, exit_pc: u64, reason: u64) {
    let pc = iconst(builder, exit_pc);
    store_state(builder, ctx.state_ptr, STATE_EXIT_PC, pc);
    let reason = iconst(builder, reason);
    store_state(builder, ctx.state_ptr, STATE_EXIT_REASON, reason);
}

fn emit_exit_value(builder: &mut FunctionBuilder, ctx: &EmitCtx, exit_pc: Value, reason: u64) {
    store_state(builder, ctx.state_ptr, STATE_EXIT_PC, exit_pc);
    let reason = iconst(builder, reason);
    store_state(builder, ctx.state_ptr, STATE_EXIT_REASON, reason);
}

fn emit_instruction(
    builder: &mut FunctionBuilder,
    ctx: &EmitCtx,
    insn: Instruction,
    insn_pc: u64,
) -> bool {
    match insn {
        Instruction::MovZ { sf, rd, imm, hw } => {
            let value = (imm as u64) << (hw as u64 * 16);
            let raw = iconst(builder, value);
            let value = trunc(builder, raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, value);
        }
        Instruction::MovK { sf, rd, imm, hw } => {
            let old = load_gpr(builder, ctx.state_ptr, rd);
            let mask = !(0xFFFFu64 << (hw as u64 * 16));
            let old = builder.ins().band_imm_s(old, mask as i64);
            let value = builder
                .ins()
                .bor_imm_s(old, ((imm as u64) << (hw as u64 * 16)) as i64);
            let value = trunc(builder, value, sf);
            store_gpr(builder, ctx.state_ptr, rd, value);
        }
        Instruction::MovN { sf, rd, imm, hw } => {
            let value = !((imm as u64) << (hw as u64 * 16));
            let raw = iconst(builder, value);
            let value = trunc(builder, raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, value);
        }
        Instruction::AddImm {
            sf,
            rd,
            rn,
            imm,
            shift,
        } => {
            let a = load_gpr_or_sp(builder, ctx.state_ptr, rn);
            let b = iconst(builder, (imm as u64) << if shift { 12 } else { 0 });
            let __raw = builder.ins().iadd(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr_or_sp(builder, ctx.state_ptr, rd, result);
        }
        Instruction::SubImm {
            sf,
            rd,
            rn,
            imm,
            shift,
        } => {
            let a = load_gpr_or_sp(builder, ctx.state_ptr, rn);
            let b = iconst(builder, (imm as u64) << if shift { 12 } else { 0 });
            let __raw = builder.ins().isub(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr_or_sp(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AddsImm {
            sf,
            rd,
            rn,
            imm,
            shift,
        } => {
            let a = load_gpr_or_sp(builder, ctx.state_ptr, rn);
            let b = iconst(builder, (imm as u64) << if shift { 12 } else { 0 });
            emit_add_flags(builder, ctx, a, b, sf);
            let __raw = builder.ins().iadd(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::SubsImm {
            sf,
            rd,
            rn,
            imm,
            shift,
        } => {
            let a = load_gpr_or_sp(builder, ctx.state_ptr, rn);
            let b = iconst(builder, (imm as u64) << if shift { 12 } else { 0 });
            emit_sub_flags(builder, ctx, a, b, sf);
            let __raw = builder.ins().isub(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AddReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            let __raw = builder.ins().iadd(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::SubReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            let __raw = builder.ins().isub(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AddsReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            emit_add_flags(builder, ctx, a, b, sf);
            let __raw = builder.ins().iadd(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::SubsReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            emit_sub_flags(builder, ctx, a, b, sf);
            let __raw = builder.ins().isub(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AndReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            let __raw = builder.ins().band(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::OrrReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            let __raw = builder.ins().bor(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::EorReg {
            sf,
            rd,
            rn,
            rm,
            shift,
            amount,
        } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let rm_value = load_gpr(builder, ctx.state_ptr, rm);
            let b = shifted(builder, rm_value, shift, amount, sf);
            let __raw = builder.ins().bxor(a, b);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AndImm { sf, rd, rn, imm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let __raw = builder.ins().band_imm_s(a, imm as i64);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::OrrImm { sf, rd, rn, imm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let __raw = builder.ins().bor_imm_s(a, imm as i64);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::EorImm { sf, rd, rn, imm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let __raw = builder.ins().bxor_imm_s(a, imm as i64);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::AndsImm { sf, rd, rn, imm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let __raw = builder.ins().band_imm_s(a, imm as i64);
            let result = trunc(builder, __raw, sf);
            emit_logic_flags(builder, ctx, result, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Madd { sf, rd, rn, rm, ra } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let b = load_gpr(builder, ctx.state_ptr, rm);
            let c = load_gpr(builder, ctx.state_ptr, ra);
            let product = builder.ins().imul(a, b);
            let __raw = builder.ins().iadd(c, product);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Msub { sf, rd, rn, rm, ra } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let b = load_gpr(builder, ctx.state_ptr, rm);
            let c = load_gpr(builder, ctx.state_ptr, ra);
            let product = builder.ins().imul(a, b);
            let __raw = builder.ins().isub(c, product);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Sdiv { sf, rd, rn, rm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let b = load_gpr(builder, ctx.state_ptr, rm);
            let call = builder.ins().call(ctx.sdiv_ref, &[a, b]);
            let raw = builder.inst_results(call)[0];
            let result = trunc(builder, raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Udiv { sf, rd, rn, rm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let b = load_gpr(builder, ctx.state_ptr, rm);
            let call = builder.ins().call(ctx.udiv_ref, &[a, b]);
            let raw = builder.inst_results(call)[0];
            let result = trunc(builder, raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Lslv { sf, rd, rn, rm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let raw_shift = load_gpr(builder, ctx.state_ptr, rm);
            let shift = builder
                .ins()
                .band_imm_s(raw_shift, if sf { 63 } else { 31 });
            let __raw = builder.ins().ishl(a, shift);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Lsrv { sf, rd, rn, rm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let raw_shift = load_gpr(builder, ctx.state_ptr, rm);
            let shift = builder
                .ins()
                .band_imm_s(raw_shift, if sf { 63 } else { 31 });
            let __raw = builder.ins().ushr(a, shift);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::Asrv { sf, rd, rn, rm } => {
            let a = load_gpr(builder, ctx.state_ptr, rn);
            let raw_shift = load_gpr(builder, ctx.state_ptr, rm);
            let shift = builder
                .ins()
                .band_imm_s(raw_shift, if sf { 63 } else { 31 });
            let a = sign_extend_for_asr(builder, a, sf);
            let __raw = builder.ins().sshr(a, shift);
            let result = trunc(builder, __raw, sf);
            store_gpr(builder, ctx.state_ptr, rd, result);
        }
        Instruction::LdrImm {
            sf,
            rt,
            rn,
            offset,
            wb,
        } => {
            emit_load(
                builder,
                ctx,
                rt,
                rn,
                offset,
                wb,
                if sf { 8 } else { 4 },
                false,
            );
        }
        Instruction::StrImm {
            sf,
            rt,
            rn,
            offset,
            wb,
        } => {
            emit_store(builder, ctx, rt, rn, offset, wb, if sf { 8 } else { 4 });
        }
        Instruction::LdrbImm { rt, rn, offset, wb } => {
            emit_load(builder, ctx, rt, rn, offset, wb, 1, false);
        }
        Instruction::StrbImm { rt, rn, offset, wb } => {
            emit_store(builder, ctx, rt, rn, offset, wb, 1);
        }
        Instruction::LdrhImm { rt, rn, offset, wb } => {
            emit_load(builder, ctx, rt, rn, offset, wb, 2, false);
        }
        Instruction::StrhImm { rt, rn, offset, wb } => {
            emit_store(builder, ctx, rt, rn, offset, wb, 2);
        }
        Instruction::LdrswImm { rt, rn, offset, wb } => {
            emit_load(builder, ctx, rt, rn, offset, wb, 4, true);
        }
        Instruction::LdrLit { sf, rt, offset } => {
            let addr = iconst(builder, insn_pc.wrapping_add(offset as u64));
            let value = call_load(builder, ctx, addr, if sf { 8 } else { 4 });
            let value = trunc(builder, value, sf);
            store_gpr(builder, ctx.state_ptr, rt, value);
        }
        Instruction::Ldp {
            sf,
            rt,
            rt2,
            rn,
            offset,
            wb,
        } => {
            let size = if sf { 8 } else { 4 };
            let (addr, writeback) = address(builder, ctx, rn, offset, wb);
            let first = call_load(builder, ctx, addr, size);
            let second_addr = builder.ins().iadd_imm_s(addr, size as i64);
            let second = call_load(builder, ctx, second_addr, size);
            let first = trunc(builder, first, sf);
            let second = trunc(builder, second, sf);
            store_gpr(builder, ctx.state_ptr, rt, first);
            store_gpr(builder, ctx.state_ptr, rt2, second);
            if let Some(value) = writeback {
                store_gpr_or_sp(builder, ctx.state_ptr, rn, value);
            }
        }
        Instruction::Stp {
            sf,
            rt,
            rt2,
            rn,
            offset,
            wb,
        } => {
            let size = if sf { 8 } else { 4 };
            let (addr, writeback) = address(builder, ctx, rn, offset, wb);
            let first = load_gpr(builder, ctx.state_ptr, rt);
            call_store(builder, ctx, addr, size, first);
            let second_addr = builder.ins().iadd_imm_s(addr, size as i64);
            let second = load_gpr(builder, ctx.state_ptr, rt2);
            call_store(builder, ctx, second_addr, size, second);
            if let Some(value) = writeback {
                store_gpr_or_sp(builder, ctx.state_ptr, rn, value);
            }
        }
        Instruction::B { offset } => {
            emit_exit_const(
                builder,
                ctx,
                insn_pc.wrapping_add(offset as u64),
                EXIT_BLOCK_END,
            );
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Bl { offset } => {
            let lr = iconst(builder, insn_pc.wrapping_add(4));
            store_gpr(builder, ctx.state_ptr, 30, lr);
            emit_exit_const(
                builder,
                ctx,
                insn_pc.wrapping_add(offset as u64),
                EXIT_BLOCK_END,
            );
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Br { rn } => {
            let target = load_gpr(builder, ctx.state_ptr, rn);
            emit_exit_value(builder, ctx, target, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Blr { rn } => {
            let target = load_gpr(builder, ctx.state_ptr, rn);
            let lr = iconst(builder, insn_pc.wrapping_add(4));
            store_gpr(builder, ctx.state_ptr, 30, lr);
            emit_exit_value(builder, ctx, target, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Ret { rn } => {
            let target = load_gpr(builder, ctx.state_ptr, rn);
            emit_exit_value(builder, ctx, target, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::BCond { cond, offset } => {
            let taken = cond_value(builder, ctx, cond);
            let target = iconst(builder, insn_pc.wrapping_add(offset as u64));
            let fallthrough = iconst(builder, insn_pc.wrapping_add(4));
            let next = builder.ins().select(taken, target, fallthrough);
            emit_exit_value(builder, ctx, next, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Cbz { sf, rt, offset } => {
            let value = load_gpr(builder, ctx.state_ptr, rt);
            let value = trunc(builder, value, sf);
            let zero = builder.ins().icmp_imm_s(IntCC::Equal, value, 0);
            let target = iconst(builder, insn_pc.wrapping_add(offset as u64));
            let fallthrough = iconst(builder, insn_pc.wrapping_add(4));
            let next = builder.ins().select(zero, target, fallthrough);
            emit_exit_value(builder, ctx, next, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Cbnz { sf, rt, offset } => {
            let value = load_gpr(builder, ctx.state_ptr, rt);
            let value = trunc(builder, value, sf);
            let nonzero = builder.ins().icmp_imm_s(IntCC::NotEqual, value, 0);
            let target = iconst(builder, insn_pc.wrapping_add(offset as u64));
            let fallthrough = iconst(builder, insn_pc.wrapping_add(4));
            let next = builder.ins().select(nonzero, target, fallthrough);
            emit_exit_value(builder, ctx, next, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Adr { rd, offset } => {
            let value = iconst(builder, insn_pc.wrapping_add(offset as u64));
            store_gpr(builder, ctx.state_ptr, rd, value);
        }
        Instruction::Adrp { rd, offset } => {
            let base = insn_pc & !0xFFF;
            let value = iconst(builder, base.wrapping_add(offset as u64));
            store_gpr(builder, ctx.state_ptr, rd, value);
        }
        Instruction::Mrs { rt, sysreg } => {
            let value = match sysreg {
                SYSREG_NZCV => load_state(builder, ctx.state_ptr, STATE_NZCV),
                SYSREG_DAIF => load_state(builder, ctx.state_ptr, STATE_DAIF),
                SYSREG_VBAR_EL1 => load_state(builder, ctx.state_ptr, STATE_VBAR),
                SYSREG_ELR_EL1 => load_state(builder, ctx.state_ptr, STATE_ELR),
                SYSREG_SPSR_EL1 => load_state(builder, ctx.state_ptr, STATE_SPSR),
                _ => return false,
            };
            store_gpr(builder, ctx.state_ptr, rt, value);
        }
        Instruction::Msr { rt, sysreg } => {
            let value = load_gpr(builder, ctx.state_ptr, rt);
            match sysreg {
                SYSREG_NZCV => {
                    let value = builder.ins().band_imm_s(value, 0xF000_0000);
                    store_state(builder, ctx.state_ptr, STATE_NZCV, value);
                }
                SYSREG_DAIF => {
                    let value = builder.ins().band_imm_s(value, 0x3C0);
                    store_state(builder, ctx.state_ptr, STATE_DAIF, value);
                }
                SYSREG_VBAR_EL1 => store_state(builder, ctx.state_ptr, STATE_VBAR, value),
                SYSREG_ELR_EL1 => store_state(builder, ctx.state_ptr, STATE_ELR, value),
                SYSREG_SPSR_EL1 => store_state(builder, ctx.state_ptr, STATE_SPSR, value),
                _ => return false,
            }
        }
        Instruction::Eret => {
            let target = load_state(builder, ctx.state_ptr, STATE_ELR);
            let spsr = load_state(builder, ctx.state_ptr, STATE_SPSR);
            let nzcv = builder.ins().band_imm_s(spsr, 0xF000_0000);
            store_state(builder, ctx.state_ptr, STATE_NZCV, nzcv);
            let daif = builder.ins().band_imm_s(spsr, 0x3C0);
            store_state(builder, ctx.state_ptr, STATE_DAIF, daif);
            emit_exit_value(builder, ctx, target, EXIT_BLOCK_END);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        Instruction::Wfi => {}
        Instruction::Nop => {}
        Instruction::Svc { .. } => {
            emit_exit_const(builder, ctx, insn_pc, EXIT_SVC);
            builder.ins().jump(ctx.exit_block, &[]);
            return true;
        }
        _ => return false,
    }
    false
}

fn is_supported(insn: Instruction) -> bool {
    match insn {
        Instruction::AddImm { .. }
        | Instruction::SubImm { .. }
        | Instruction::AddsImm { .. }
        | Instruction::SubsImm { .. }
        | Instruction::MovZ { .. }
        | Instruction::MovK { .. }
        | Instruction::MovN { .. }
        | Instruction::AndImm { .. }
        | Instruction::OrrImm { .. }
        | Instruction::EorImm { .. }
        | Instruction::AndsImm { .. }
        | Instruction::Madd { .. }
        | Instruction::Msub { .. }
        | Instruction::Sdiv { .. }
        | Instruction::Udiv { .. }
        | Instruction::Lslv { .. }
        | Instruction::Lsrv { .. }
        | Instruction::Asrv { .. }
        | Instruction::LdrImm { .. }
        | Instruction::StrImm { .. }
        | Instruction::LdrLit { .. }
        | Instruction::Ldp { .. }
        | Instruction::Stp { .. }
        | Instruction::LdrbImm { .. }
        | Instruction::StrbImm { .. }
        | Instruction::LdrhImm { .. }
        | Instruction::StrhImm { .. }
        | Instruction::LdrswImm { .. }
        | Instruction::B { .. }
        | Instruction::Bl { .. }
        | Instruction::Br { .. }
        | Instruction::Blr { .. }
        | Instruction::Ret { .. }
        | Instruction::BCond { .. }
        | Instruction::Cbz { .. }
        | Instruction::Cbnz { .. }
        | Instruction::Svc { .. }
        | Instruction::Nop
        | Instruction::Wfi
        | Instruction::Eret
        | Instruction::Adr { .. }
        | Instruction::Adrp { .. } => true,
        Instruction::Mrs { sysreg, .. } | Instruction::Msr { sysreg, .. } => {
            supported_sysreg(sysreg)
        }
        Instruction::AddReg { shift, .. }
        | Instruction::SubReg { shift, .. }
        | Instruction::AddsReg { shift, .. }
        | Instruction::SubsReg { shift, .. }
        | Instruction::AndReg { shift, .. }
        | Instruction::OrrReg { shift, .. }
        | Instruction::EorReg { shift, .. } => shift != ShiftType::Ror,
        _ => false,
    }
}

fn supported_sysreg(sysreg: u16) -> bool {
    matches!(
        sysreg,
        SYSREG_NZCV | SYSREG_DAIF | SYSREG_VBAR_EL1 | SYSREG_ELR_EL1 | SYSREG_SPSR_EL1
    )
}

fn is_block_end(insn: Instruction) -> bool {
    matches!(
        insn,
        Instruction::B { .. }
            | Instruction::Bl { .. }
            | Instruction::Br { .. }
            | Instruction::Blr { .. }
            | Instruction::Ret { .. }
            | Instruction::BCond { .. }
            | Instruction::Cbz { .. }
            | Instruction::Cbnz { .. }
            | Instruction::Svc { .. }
            | Instruction::Eret
    )
}

fn call_load(builder: &mut FunctionBuilder, ctx: &EmitCtx, addr: Value, size: u64) -> Value {
    let size = iconst(builder, size);
    let call = builder.ins().call(ctx.load_ref, &[ctx.mem_ctx, addr, size]);
    builder.inst_results(call)[0]
}

fn call_store(builder: &mut FunctionBuilder, ctx: &EmitCtx, addr: Value, size: u64, value: Value) {
    let size = iconst(builder, size);
    let _ = builder
        .ins()
        .call(ctx.store_ref, &[ctx.mem_ctx, addr, size, value]);
}

fn address(
    builder: &mut FunctionBuilder,
    ctx: &EmitCtx,
    rn: u8,
    offset: i64,
    wb: WriteBack,
) -> (Value, Option<Value>) {
    let base = load_gpr_or_sp(builder, ctx.state_ptr, rn);
    match wb {
        WriteBack::None => (builder.ins().iadd_imm_s(base, offset), None),
        WriteBack::Pre => {
            let addr = builder.ins().iadd_imm_s(base, offset);
            (addr, Some(addr))
        }
        WriteBack::Post => (base, Some(builder.ins().iadd_imm_s(base, offset))),
    }
}

#[allow(clippy::too_many_arguments)] // codegen helper; grouping would obscure call sites
fn emit_load(
    builder: &mut FunctionBuilder,
    ctx: &EmitCtx,
    rt: u8,
    rn: u8,
    offset: i64,
    wb: WriteBack,
    size: u64,
    sign_extend: bool,
) {
    let (addr, writeback) = address(builder, ctx, rn, offset, wb);
    let mut value = call_load(builder, ctx, addr, size);
    if sign_extend {
        value = builder.ins().ishl_imm_s(value, 32);
        value = builder.ins().sshr_imm_s(value, 32);
    } else if size < 8 {
        value = builder.ins().band_imm_s(
            value,
            if size == 4 {
                0xFFFF_FFFF
            } else {
                (1i64 << (size * 8)) - 1
            },
        );
    }
    store_gpr(builder, ctx.state_ptr, rt, value);
    if let Some(value) = writeback {
        store_gpr_or_sp(builder, ctx.state_ptr, rn, value);
    }
}

fn emit_store(
    builder: &mut FunctionBuilder,
    ctx: &EmitCtx,
    rt: u8,
    rn: u8,
    offset: i64,
    wb: WriteBack,
    size: u64,
) {
    let (addr, writeback) = address(builder, ctx, rn, offset, wb);
    let value = load_gpr(builder, ctx.state_ptr, rt);
    call_store(builder, ctx, addr, size, value);
    if let Some(value) = writeback {
        store_gpr_or_sp(builder, ctx.state_ptr, rn, value);
    }
}

fn shifted(
    builder: &mut FunctionBuilder,
    value: Value,
    shift: ShiftType,
    amount: u8,
    sf: bool,
) -> Value {
    let amount = (amount as u32 % if sf { 64 } else { 32 }) as i64;
    match shift {
        ShiftType::Lsl => builder.ins().ishl_imm_s(value, amount),
        ShiftType::Lsr => builder.ins().ushr_imm_s(value, amount),
        ShiftType::Asr => {
            let value = sign_extend_for_asr(builder, value, sf);
            builder.ins().sshr_imm_s(value, amount)
        }
        ShiftType::Ror => value,
    }
}

fn sign_extend_for_asr(builder: &mut FunctionBuilder, value: Value, sf: bool) -> Value {
    if sf {
        value
    } else {
        let shifted = builder.ins().ishl_imm_s(value, 32);
        builder.ins().sshr_imm_s(shifted, 32)
    }
}

fn emit_add_flags(builder: &mut FunctionBuilder, ctx: &EmitCtx, a: Value, b: Value, sf: bool) {
    let a = trunc(builder, a, sf);
    let b = trunc(builder, b, sf);
    let raw = builder.ins().iadd(a, b);
    let result = trunc(builder, raw, sf);
    let bit = if sf { 63 } else { 31 };
    let shifted = builder.ins().ushr_imm_s(result, bit);
    let n = builder.ins().band_imm_s(shifted, 1);
    let z_bool = builder.ins().icmp_imm_s(IntCC::Equal, result, 0);
    let z = builder.ins().uextend(I64, z_bool);
    let c_bool = builder.ins().icmp(IntCC::UnsignedLessThan, result, a);
    let c = builder.ins().uextend(I64, c_bool);
    let not_b = builder.ins().bnot(b);
    let xor_ab = builder.ins().bxor(a, not_b);
    let xor_ar = builder.ins().bxor(a, result);
    let overflow = builder.ins().band(xor_ab, xor_ar);
    let shifted = builder.ins().ushr_imm_s(overflow, bit);
    let v = builder.ins().band_imm_s(shifted, 1);
    store_nzcv(builder, ctx, n, z, c, v);
}

fn emit_sub_flags(builder: &mut FunctionBuilder, ctx: &EmitCtx, a: Value, b: Value, sf: bool) {
    let a = trunc(builder, a, sf);
    let b = trunc(builder, b, sf);
    let raw = builder.ins().isub(a, b);
    let result = trunc(builder, raw, sf);
    let bit = if sf { 63 } else { 31 };
    let shifted = builder.ins().ushr_imm_s(result, bit);
    let n = builder.ins().band_imm_s(shifted, 1);
    let z_bool = builder.ins().icmp_imm_s(IntCC::Equal, result, 0);
    let z = builder.ins().uextend(I64, z_bool);
    let c_bool = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, a, b);
    let c = builder.ins().uextend(I64, c_bool);
    let xor_ab = builder.ins().bxor(a, b);
    let xor_ar = builder.ins().bxor(a, result);
    let overflow = builder.ins().band(xor_ab, xor_ar);
    let shifted = builder.ins().ushr_imm_s(overflow, bit);
    let v = builder.ins().band_imm_s(shifted, 1);
    store_nzcv(builder, ctx, n, z, c, v);
}

fn emit_logic_flags(builder: &mut FunctionBuilder, ctx: &EmitCtx, result: Value, sf: bool) {
    let bit = if sf { 63 } else { 31 };
    let shifted = builder.ins().ushr_imm_s(result, bit);
    let n = builder.ins().band_imm_s(shifted, 1);
    let z_bool = builder.ins().icmp_imm_s(IntCC::Equal, result, 0);
    let z = builder.ins().uextend(I64, z_bool);
    let zero = iconst(builder, 0);
    store_nzcv(builder, ctx, n, z, zero, zero);
}

fn store_nzcv(
    builder: &mut FunctionBuilder,
    ctx: &EmitCtx,
    n: Value,
    z: Value,
    c: Value,
    v: Value,
) {
    let n = builder.ins().ishl_imm_s(n, 31);
    let z = builder.ins().ishl_imm_s(z, 30);
    let c = builder.ins().ishl_imm_s(c, 29);
    let v = builder.ins().ishl_imm_s(v, 28);
    let nz = builder.ins().bor(n, z);
    let cv = builder.ins().bor(c, v);
    let value = builder.ins().bor(nz, cv);
    store_state(builder, ctx.state_ptr, STATE_NZCV, value);
}

fn cond_value(builder: &mut FunctionBuilder, ctx: &EmitCtx, cond: Cond) -> Value {
    let nzcv = load_state(builder, ctx.state_ptr, STATE_NZCV);
    let shifted = builder.ins().ushr_imm_s(nzcv, 31);
    let n = builder.ins().band_imm_s(shifted, 1);
    let shifted = builder.ins().ushr_imm_s(nzcv, 30);
    let z = builder.ins().band_imm_s(shifted, 1);
    let shifted = builder.ins().ushr_imm_s(nzcv, 29);
    let c = builder.ins().band_imm_s(shifted, 1);
    let shifted = builder.ins().ushr_imm_s(nzcv, 28);
    let v = builder.ins().band_imm_s(shifted, 1);
    let n = builder.ins().icmp_imm_s(IntCC::NotEqual, n, 0);
    let z = builder.ins().icmp_imm_s(IntCC::NotEqual, z, 0);
    let c = builder.ins().icmp_imm_s(IntCC::NotEqual, c, 0);
    let v = builder.ins().icmp_imm_s(IntCC::NotEqual, v, 0);
    // Conditions are I8 booleans; bitwise NOT would leave 0xFE for false.
    let ne = builder.ins().bxor_imm_s(z, 1);
    let cc = builder.ins().bxor_imm_s(c, 1);
    let pl = builder.ins().bxor_imm_s(n, 1);
    let vc = builder.ins().bxor_imm_s(v, 1);
    match cond {
        Cond::Eq => z,
        Cond::Ne => ne,
        Cond::Cs => c,
        Cond::Cc => cc,
        Cond::Mi => n,
        Cond::Pl => pl,
        Cond::Vs => v,
        Cond::Vc => vc,
        Cond::Hi => builder.ins().band(c, ne),
        Cond::Ls => builder.ins().bor(cc, z),
        Cond::Ge => builder.ins().icmp(IntCC::Equal, n, v),
        Cond::Lt => {
            let ge = builder.ins().icmp(IntCC::Equal, n, v);
            builder.ins().bxor_imm_s(ge, 1)
        }
        Cond::Gt => {
            let ge = builder.ins().icmp(IntCC::Equal, n, v);
            builder.ins().band(ne, ge)
        }
        Cond::Le => {
            let ge = builder.ins().icmp(IntCC::Equal, n, v);
            let lt = builder.ins().bxor_imm_s(ge, 1);
            builder.ins().bor(z, lt)
        }
        Cond::Al | Cond::Nv => builder.ins().iconst(I8, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestMem {
        memory: Vec<u8>,
    }

    fn test_load(cpu: *mut u8, addr: u64, size: u64) -> u64 {
        let cpu = unsafe { &*(cpu as *const TestMem) };
        let start = addr as usize;
        let end = start + size as usize;
        if end > cpu.memory.len() {
            return 0;
        }
        let mut value = 0u64;
        for (index, byte) in cpu.memory[start..end].iter().enumerate() {
            value |= (*byte as u64) << (index * 8);
        }
        value
    }

    fn test_store(cpu: *mut u8, addr: u64, size: u64, value: u64) {
        let cpu = unsafe { &mut *(cpu as *mut TestMem) };
        let start = addr as usize;
        let end = start + size as usize;
        if end > cpu.memory.len() {
            return;
        }
        for index in 0..size as usize {
            cpu.memory[start + index] = (value >> (index * 8)) as u8;
        }
    }

    fn run(insns: &[u32]) -> ArmJitState {
        let mut memory = TestMem {
            memory: vec![0u8; 65536],
        };
        for (index, insn) in insns.iter().enumerate() {
            let offset = index * 4;
            memory.memory[offset..offset + 4].copy_from_slice(&insn.to_le_bytes());
        }
        let mut state = ArmJitState {
            regs: [0; 31],
            sp: memory.memory.len() as u64,
            pc: 0,
            nzcv: 0,
            daif: 0,
            vbar_el1: 0,
            elr_el1: 0,
            spsr_el1: 0,
            exit_reason: 0,
            exit_pc: 0,
            insn_count: 0,
        };
        let mut context = ArmHelperContext {
            cpu_ptr: &mut memory as *mut TestMem as *mut u8,
            load_fn: test_load,
            store_fn: test_store,
        };
        let mut engine = ArmJitEngine::new();
        engine.set_hot_threshold(1);
        let fetch = |pc: u64| -> Result<u64, (u64, u64)> {
            let start = pc as usize;
            if start + 4 > memory.memory.len() {
                return Err((0, pc));
            }
            Ok(u32::from_le_bytes(memory.memory[start..start + 4].try_into().unwrap()) as u64)
        };
        for _ in 0..1000 {
            engine.execute(&mut state, &mut context, &fetch);
            if state.exit_reason == EXIT_SVC {
                break;
            }
        }
        state
    }

    #[test]
    fn movz_add() {
        let state = run(&[
            0xD2800140, // MOVZ X0, #10
            0xD2800281, // MOVZ X1, #20
            0x8B010002, // ADD X2, X0, X1
            0xD4000001, // SVC #0
        ]);
        assert_eq!(state.regs[2], 30);
    }

    #[test]
    fn sub_imm() {
        let state = run(&[
            0xD2800C80, // MOVZ X0, #100
            0xD100A801, // SUB X1, X0, #42
            0xD4000001,
        ]);
        assert_eq!(state.regs[1], 58);
    }

    #[test]
    fn str_ldr() {
        let state = run(&[
            0xD2800540, // MOVZ X0, #42
            0xD2802001, // MOVZ X1, #0x100
            0xF9000020, // STR X0, [X1]
            0xF9400022, // LDR X2, [X1]
            0xD4000001,
        ]);
        assert_eq!(state.regs[2], 42);
    }

    #[test]
    fn b_cond() {
        let state = run(&[
            0xD2800140, // MOVZ X0, #10
            0xD2800141, // MOVZ X1, #10
            0xEB01001F, // SUBS XZR, X0, X1
            0x54000040, // B.EQ +8
            0xD2800C62, // MOVZ X2, #99
            0xD2800023, // MOVZ X3, #1
            0xD4000001,
        ]);
        assert_eq!(state.regs[2], 0);
        assert_eq!(state.regs[3], 1);
    }

    #[test]
    fn bl_ret() {
        let state = run(&[
            0x94000003, // BL +12
            0xD2800C60, // MOVZ X0, #99
            0xD4000001, // SVC #0
            0xD2800541, // MOVZ X1, #42
            0xD65F03C0, // RET
        ]);
        assert_eq!(state.regs[1], 42);
        assert_eq!(state.regs[0], 99);
    }

    #[test]
    fn cbz() {
        let state = run(&[
            0xD2800000, // MOVZ X0, #0
            0xB4000040, // CBZ X0, +8
            0xD2800C61, // MOVZ X1, #99
            0xD2800022, // MOVZ X2, #1
            0xD4000001,
        ]);
        assert_eq!(state.regs[1], 0);
        assert_eq!(state.regs[2], 1);
    }

    #[test]
    fn b_ne_not_taken() {
        let state = run(&[
            0xD2800080, // MOVZ X0, #4
            0xF1001001, // SUBS X1, X0, #4 (Z=1)
            0x54000041, // B.NE +8 (not taken)
            0xD2800C62, // MOVZ X2, #99
            0xD2800023, // MOVZ X3, #1
            0xD4000001,
        ]);
        assert_eq!(state.regs[2], 99);
        assert_eq!(state.regs[3], 1);
    }

    #[test]
    fn sdiv_udiv() {
        let state = run(&[
            0xD2800540, // MOVZ X0, #42
            0xD28000E1, // MOVZ X1, #7
            0x9AC10C02, // SDIV X2, X0, X1
            0x9AC10803, // UDIV X3, X0, X1
            0xD4000001,
        ]);
        assert_eq!(state.regs[2], 6);
        assert_eq!(state.regs[3], 6);
    }

    #[test]
    fn msr_mrs_nzcv() {
        let state = run(&[
            0xD2A80000, // MOVZ X0, #0x4000, LSL #16 (Z flag)
            0xD51B4200, // MSR NZCV, X0
            0xD53B4201, // MRS X1, NZCV
            0xD4000001,
        ]);
        assert_eq!(state.regs[1], 0x4000_0000);
    }

    #[test]
    fn wfi_advances() {
        let state = run(&[
            0xD2800020, // MOVZ X0, #1
            0xD503207F, // WFI
            0xD2800041, // MOVZ X1, #2
            0xD4000001,
        ]);
        assert_eq!(state.regs[0], 1);
        assert_eq!(state.regs[1], 2);
    }

    #[test]
    fn eret_to_elr() {
        let state = run(&[
            0xD2800200, // MOVZ X0, #0x10
            0xD5184020, // MSR ELR_EL1, X0
            0xD69F03E0, // ERET
            0xD503201F, // NOP
            0xD4000001, // SVC at 0x10
        ]);
        assert_eq!(state.exit_reason, EXIT_SVC);
    }
}
