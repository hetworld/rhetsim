//! TCG intermediate representations.
//!
//! Cranelift IR is the current shared IR: a frontend lowers guest instructions
//! into a Cranelift `Function`, and a host backend compiles that function to
//! native code. A custom architecture-neutral IR remains a future option.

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
