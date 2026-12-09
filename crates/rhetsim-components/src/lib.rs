//! Aggregate/link anchor for built-in component crates.
//!
//! `linkme` registrations only survive if their component crate is linked into
//! the final binary. The `pub use` lines below are intentional anchors; the
//! CLI depends on this crate and therefore sees every built-in class.

pub use rhetsim_accel_npu;
pub use rhetsim_component;
pub use rhetsim_intc_plic;
pub use rhetsim_io_uart;
pub use rhetsim_mem_dram;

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
    fn uart_class_is_registered() {
        let catalog = builtin_catalog().expect("built-in catalog");
        let uart = catalog.get("rhetsim-io-uart").expect("UART class");
        assert_eq!(uart.kind, "rhetsim-io-uart");
        assert!(uart
            .caps
            .contains(rhetsim_component::rhetsim_core::unit::UnitCaps::ADDRESSABLE));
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
}
