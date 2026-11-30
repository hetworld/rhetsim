//! x86 CPU component

#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod kvm;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use kvm::KvmCpu;

pub fn register() {}
