//! Aggregate/link anchor for built-in component crates.
//!
//! `linkme` registrations only survive if their component crate is linked into
//! the final binary. The `pub use` lines below are intentional anchors; the
//! CLI depends on this crate and therefore sees every built-in class.

pub use rhetsim_accel_gpgpu;
pub use rhetsim_accel_npu;
pub use rhetsim_component;
pub use rhetsim_cpu_x86;
pub use rhetsim_intc_plic;
pub use rhetsim_io_uart;
pub use rhetsim_mem_dram;
pub use rhetsim_mem_sram;
pub use rhetsim_misc_composite_npu;
pub use rhetsim_perf_ai2d;
pub use rhetsim_perf_kpu;

use rhetsim_component::catalog::ComponentCatalog;
use rhetsim_component::class::ComponentError;

/// Build the catalog from all linked component registrations.
pub fn builtin_catalog() -> Result<ComponentCatalog, ComponentError> {
    ComponentCatalog::builtin()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let x86 = catalog.get("rhetsim-cpu-x86").expect("x86 CPU class");
        assert!(x86
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::EXECUTABLE));
        assert!(x86
            .roles
            .contains(&rhetsim_component::class::ComponentRole::Executable));
    }

    #[test]
    fn uart_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let uart = catalog.get("rhetsim-io-uart").expect("UART class");
        assert_eq!(uart.kind, "rhetsim-io-uart");
        assert!(uart
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::ADDRESSABLE));
    }

    #[test]
    fn composite_npu_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let composite = catalog
            .get("rhetsim-misc-composite-npu")
            .expect("composite class");
        assert!(composite.composite.is_some());
        assert!(catalog.get("rhetsim-mem-sram").is_some());
    }

    #[test]
    fn dram_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let dram = catalog.get("rhetsim-mem-dram").expect("DRAM class");
        assert!(dram
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::ADDRESSABLE));
    }

    #[test]
    fn plic_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let plic = catalog.get("rhetsim-intc-plic").expect("PLIC class");
        assert!(plic
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::IRQ_SINK));
    }

    #[test]
    fn npu_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let npu = catalog.get("rhetsim-accel-npu").expect("NPU class");
        assert!(npu
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::IRQ_SOURCE));
    }

    fn assert_model_family(kind: &str) {
        let catalog = builtin_catalog().expect("built-in catalog");
        let class = catalog.get(kind).expect("model family class");
        assert_eq!(class.models.len(), class.fidelities.len());
        assert_eq!(class.model_factories.len(), class.fidelities.len() - 1);
        assert!(class
            .model_factories
            .contains_key(&rhetsim_component::rhetsim_core::backend::timing::FidelityLevel::Loose));
        assert_eq!(
            class.model_name(
                rhetsim_component::rhetsim_core::backend::timing::FidelityLevel::Functional
            ),
            Some("functional")
        );
    }

    #[test]
    fn kpu_model_family_is_registered() {
        assert_model_family("rhetsim-accel-kpu");
    }

    #[test]
    fn ai2d_model_family_is_registered() {
        assert_model_family("rhetsim-accel-ai2d");
    }

    #[test]
    fn gpgpu_model_family_is_registered() {
        assert_model_family("rhetsim-accel-gpgpu");
    }
}
