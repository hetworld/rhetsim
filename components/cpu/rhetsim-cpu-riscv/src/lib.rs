//! RISC-V RV64IMA CPU component

pub mod cpu;
pub mod csr;
pub mod mmu;
pub mod pmp;
mod rvv_census;
pub mod smp;

// ISA definitions and the JIT now live in the TCG crate. Re-export them so
// the component keeps its existing public paths (`rhetsim_cpu_riscv::decode`,
// `::fp`, `::jit`, `::profile`).
pub use rhetsim_tcg::frontends::riscv::{decode, fp, jit, profile};

pub use cpu::{RiscvCpu, RiscvIrqLine};
pub use profile::{CpuProfile, IsaExtensions, RiscvCpuType};
pub use smp::AtomicMonitor;

pub fn register() {}
