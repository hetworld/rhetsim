//! RISC-V RV64IMA CPU component

pub mod cpu;
pub mod csr;
pub mod decode;
pub mod fp;
pub mod jit;
pub mod mmu;
pub mod pmp;
pub mod profile;
pub mod smp;

pub use cpu::{RiscvCpu, RiscvIrqLine};
pub use profile::{CpuProfile, IsaExtensions, RiscvCpuType};
pub use smp::AtomicMonitor;

pub fn register() {}
