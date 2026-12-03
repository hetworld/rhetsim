//! AArch64 TCG frontend.
//!
//! The first milestone supports the core integer subset used by the ARM
//! interpreter tests: MOVZ/MOVK/MOVN, ADD/SUB (immediate and register, with
//! flags), logical register/immediate ops, MADD/MSUB, SDIV/UDIV, variable
//! shifts, LDR/STR/LDP/STP, branches, ADR/ADRP, NOP, WFI, SVC, ERET and the
//! NZCV/DAIF/VBAR/ELR/SPSR system registers. Anything else falls back to the
//! interpreter.

pub mod decode;
pub mod jit;
pub mod sysreg;

pub use jit::{ArmFrontend, ArmHelperContext, ArmJitEngine, ArmJitState, EXIT_BLOCK_END, EXIT_SVC};
