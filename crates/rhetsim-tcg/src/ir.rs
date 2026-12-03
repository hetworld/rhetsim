//! TCG intermediate representations.
//!
//! Cranelift IR is the current shared IR: a frontend lowers guest instructions
//! into a Cranelift `Function`, and a host backend compiles that function to
//! native code. `TcgIrBlock`/`TcgOp` is a small architecture-neutral IR kept
//! for the future custom translator; the Cranelift path does not use it.

use cranelift_codegen::ir::Function;

/// A translated guest block ready for host compilation.
pub struct TcgBlock {
    pub function: Function,
    pub guest_pc: u64,
    pub guest_end_pc: u64,
    pub insn_count: u64,
}

/// A compiled block, executable through the frontend's calling convention.
#[derive(Clone, Copy)]
pub struct CompiledBlock {
    /// Entry point of the generated native function.
    pub code: *const u8,
    pub guest_pc: u64,
    pub guest_end_pc: u64,
    pub insn_count: u64,
}

#[derive(Debug, Clone)]
pub enum TcgOp {
    LoadReg { dst: u32, src_reg: u32 },
    StoreReg { src: u32, dst_reg: u32 },
    Add { dst: u32, a: u32, b: u32 },
    Sub { dst: u32, a: u32, b: u32 },
    Load { dst: u32, addr: u32, size: u8 },
    Store { src: u32, addr: u32, size: u8 },
    Branch { cond: u32, target: u64 },
    Call { target: u64 },
    Exit,
}

#[derive(Debug, Clone)]
pub struct TcgIrBlock {
    pub guest_pc: u64,
    pub ops: Vec<TcgOp>,
    pub num_temps: u32,
}

impl TcgIrBlock {
    pub fn new(guest_pc: u64) -> Self {
        Self {
            guest_pc,
            ops: Vec::new(),
            num_temps: 0,
        }
    }
}
