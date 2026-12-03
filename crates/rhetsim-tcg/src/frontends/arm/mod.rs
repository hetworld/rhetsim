//! AArch64 TCG frontend.
//!
//! The first milestone supports the core integer subset used by the ARM
//! interpreter tests: MOVZ/MOVK/MOVN, ADD/SUB (immediate and register, with
//! flags), logical register/immediate ops, MADD/MSUB, variable shifts,
//! LDR/STR/LDP/STP, branches, ADR/ADRP, NOP and SVC. Anything else falls back
//! to the interpreter.

pub mod decode;
pub mod jit;

pub use jit::{ArmFrontend, ArmHelperContext, ArmJitEngine, ArmJitState, EXIT_BLOCK_END, EXIT_SVC};
