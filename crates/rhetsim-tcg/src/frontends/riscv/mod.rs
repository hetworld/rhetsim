//! RISC-V TCG frontend.
//!
//! The Cranelift-based translation engine lives here together with the ISA
//! definitions it lowers: instruction decoding, CPU profiles and the shared
//! floating-point semantics used by the interpreter and the JIT helpers.

pub mod decode;
pub mod fp;
pub mod jit;
pub mod profile;

pub use profile::RiscvCpuType;
