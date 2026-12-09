//! Component conformance suite for the timer template.

use component_timer::{timer_class, timer_regs};
use rhetsim_component::prelude::MemAccessSize;
use rhetsim_component_test::Conformance;

#[test]
fn timer_conformance() {
    Conformance::new(timer_class().expect("timer class"))
        .config(serde_json::json!({"period_ns": 1000}))
        .case("timer_expires", |platform| {
            platform
                .mmio_write(timer_regs::CTRL, MemAccessSize::U32, 1)
                .map_err(|error| error.to_string())?;
            platform.clock().advance_by(2000);
            let status = platform
                .mmio_read(timer_regs::STATUS, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if status & 1 == 0 {
                return Err("timer did not expire".to_string());
            }
            let irq = platform.irq().ok_or("IRQ recorder missing")?;
            if !irq.is_asserted() {
                return Err("timer IRQ was not asserted".to_string());
            }
            platform
                .mmio_write(timer_regs::CTRL, MemAccessSize::U32, 0)
                .map_err(|error| error.to_string())?;
            if irq.is_asserted() {
                return Err("timer IRQ stayed asserted after disable".to_string());
            }
            Ok(())
        })
        .run()
        .assert_ok();
}
