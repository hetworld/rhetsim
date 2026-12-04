//! x86 CPU component

#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod acpi;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub mod bzimage;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod console;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod fwcfg;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod iommu;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod kvm;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
mod uart;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use console::ConsoleFilter;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use kvm::{
    long_mode_reserved_start, CpuMode, KvmCpu, COM1_PORT, GDT_ADDR, GDT_SIZE,
    LONG_MODE_PAGE_TABLES_SIZE,
};
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use rhetsim_accel_riscv_soc::InnerOsBundle;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use rhetsim_virtio_net::NetBackendKind;

pub fn register() {}
