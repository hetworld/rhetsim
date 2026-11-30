//! x86 CPU component

#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod kvm;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use kvm::{CpuMode, KvmCpu, GDT_ADDR, GDT_SIZE};

pub fn register() {}
