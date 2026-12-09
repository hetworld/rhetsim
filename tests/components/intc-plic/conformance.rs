//! CK conformance suite for the PLIC.

use rhetsim_component::prelude::MemAccessSize;
use rhetsim_component_test::Conformance;
use rhetsim_intc_plic::plic_class;

const PRIORITY_BASE: u64 = 0x0000;
const PENDING_BASE: u64 = 0x1000;

#[test]
fn plic_conformance() {
    Conformance::new(plic_class().expect("PLIC class"))
        .config(serde_json::json!({"num_sources": 32, "num_contexts": 2}))
        .case("priority_mmio", |platform| {
            platform
                .mmio_write(PRIORITY_BASE + 4, MemAccessSize::U32, 3)
                .map_err(|error| error.to_string())?;
            let value = platform
                .mmio_read(PRIORITY_BASE + 4, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if value != 3 {
                return Err(format!("priority read back {value}"));
            }
            Ok(())
        })
        .case("raise_pending", |platform| {
            let sink = platform.irq_sink().ok_or("PLIC has no IrqSink view")?;
            sink.raise(5).map_err(|error| error.to_string())?;
            let pending = platform
                .mmio_read(PENDING_BASE, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if pending & (1 << 5) == 0 {
                return Err(format!("source 5 is not pending ({pending:#x})"));
            }
            sink.lower(5).map_err(|error| error.to_string())
        })
        .run()
        .assert_ok();
}
