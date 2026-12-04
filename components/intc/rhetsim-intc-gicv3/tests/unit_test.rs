//! GICv3 unit tests

use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::Unit;
use rhetsim_intc_gicv3::Gicv3;

#[test]
fn test_gicv3_new() {
    let gic = Gicv3::new("gic0", 2, 64, 0x0800_0000);
    assert_eq!(gic.pending_irq(0), None);
    assert_eq!(gic.pending_irq(1), None);
}

#[test]
fn sink_handle_raises_spi() {
    let gic = Gicv3::new("gic0", 2, 64, 0x0800_0000);
    let sink = Unit::as_irq_sink(&gic).expect("sink");
    sink.raise(32).expect("raise SPI 32");
    let ispendr1 = gic.read(0x204, MemAccessSize::U32).expect("ISPENDR1");
    assert_eq!(ispendr1 & 1, 1);
    sink.lower(32).expect("lower SPI 32");
    let ispendr1 = gic.read(0x204, MemAccessSize::U32).expect("ISPENDR1");
    assert_eq!(ispendr1 & 1, 0);
}
