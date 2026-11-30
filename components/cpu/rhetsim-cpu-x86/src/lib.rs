//! x86 CPU component

#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod kvm;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use kvm::{
    long_mode_reserved_start, CpuMode, KvmCpu, GDT_ADDR, GDT_SIZE, LONG_MODE_PAGE_TABLES_SIZE,
};

pub fn register() {}
