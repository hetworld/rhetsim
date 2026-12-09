//! x86 CPU component

/// Default Linux command line for a bzImage boot.
pub const DEFAULT_BZIMAGE_CMDLINE: &str =
    "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr";
/// Default guest memory for a bzImage boot.
pub const DEFAULT_BZIMAGE_MEMORY: u64 = 512 * 1024 * 1024;
/// I/O port used by test payloads to request a clean exit.
pub const DEBUG_EXIT_PORT: u16 = 0xf4;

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
pub mod manifest;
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
pub use manifest::{config_boots_linux, create as create_unit};
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use rhetsim_accel_dpu::InnerOsBundle;
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub use rhetsim_virtio_net::NetBackendKind;

/// Component class for the x86 KVM CPU.
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub fn x86_class(
) -> Result<rhetsim_component::class::ComponentClass, rhetsim_component::class::ComponentError> {
    use rhetsim_component::class::{ComponentCategory, ComponentClass, ComponentRole, ModelDesc};
    use rhetsim_core::backend::timing::FidelityLevel;
    use rhetsim_core::unit::UnitCaps;
    ComponentClass::builder("rhetsim-cpu-x86", ComponentCategory::Cpu)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::EXECUTABLE)
        .roles(&[ComponentRole::Executable])
        .fidelities(&[FidelityLevel::Functional])
        .models(&[ModelDesc::new("kvm", FidelityLevel::Functional)])
        .unit_factory(manifest::create)
        .build()
}

/// Fallback class for hosts without KVM support: the kind stays visible to
/// manifests, but realization reports why it cannot run.
#[cfg(not(all(feature = "kvm", target_arch = "x86_64")))]
pub fn x86_class(
) -> Result<rhetsim_component::class::ComponentClass, rhetsim_component::class::ComponentError> {
    use rhetsim_component::class::{ComponentCategory, ComponentClass, ComponentRole, ModelDesc};
    use rhetsim_core::backend::timing::FidelityLevel;
    use rhetsim_core::error::OmniError;
    use rhetsim_core::unit::UnitCaps;
    ComponentClass::builder("rhetsim-cpu-x86", ComponentCategory::Cpu)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::EXECUTABLE)
        .roles(&[ComponentRole::Executable])
        .fidelities(&[FidelityLevel::Functional])
        .models(&[ModelDesc::new("kvm", FidelityLevel::Functional)])
        .unit_factory(|_ctx| {
            Err(OmniError::NotSupported(
                "x86 KVM requires an x86_64 host with the kvm feature",
            ))
        })
        .build()
}

rhetsim_component::register_component!(x86_class, X86_CLASS_REGISTRATION);

pub fn register() {}
