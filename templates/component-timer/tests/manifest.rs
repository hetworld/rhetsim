//! The template ships one manifest; this test proves it realizes unchanged.

use component_timer::timer_class;
use rhetsim_component::prelude::{MemAccessSize, UnitId};
use rhetsim_component::ComponentCatalog;
use rhetsim_manifest::Realizer;
use std::sync::Arc;

const MANIFEST: &str = r#"
name = "component-timer"

[[units]]
id = "timer0"
kind = "component-timer"
[units.config]
period_ns = 1000

[[buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = [{ unit = "timer0", base = 0x1000, size = 0x100 }]
"#;

#[test]
fn timer_manifest_realizes() {
    let manifest = rhetsim_manifest::load_from_str(MANIFEST).expect("load template manifest");
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(timer_class().expect("timer class"))
        .expect("insert timer class");
    let platform = Realizer::with_catalog(Arc::new(catalog))
        .realize(&manifest)
        .expect("realize template manifest");
    let unit = platform.unit(&UnitId::new("timer0")).expect("timer0 unit");
    let kind = {
        let guard = unit.lock().expect("timer unit lock");
        guard.kind().to_string()
    };
    assert_eq!(kind, "component-timer");

    let bus = platform.domains[0]
        .buses
        .mem_buses
        .get("sys-bus")
        .expect("sys-bus");
    bus.write(0x1000, MemAccessSize::U32, 1, 0)
        .expect("enable timer");
    let status = bus
        .read(0x1000 + 0x04, MemAccessSize::U32, 0)
        .expect("read status");
    assert_eq!(status & 1, 0, "timer must not expire without clock advance");
}
