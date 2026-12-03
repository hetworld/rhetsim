//! Generic Realizer assembly tests: descriptors, buses, units and realize().

use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::MemAccessSize;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use rhetsim_cpu_mock::MockCpu;
use rhetsim_manifest::{load_from_str, ComponentDesc, ComponentRegistry, Realizer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn dram_factory(
    desc: &rhetsim_manifest::UnitDesc,
) -> OmniResult<Arc<dyn rhetsim_core::mem::MemTarget>> {
    let size = desc
        .config
        .get("size")
        .and_then(|value| value.as_u64())
        .unwrap_or(4096) as usize;
    let base = desc
        .config
        .get("base")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    Ok(Arc::new(rhetsim_mem_dram::Dram::with_base(
        &desc.id, size, base,
    )))
}

fn mock_factory(ctx: &rhetsim_manifest::UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    Ok(Box::new(MockCpu::new(&ctx.desc.id)))
}

fn registry() -> ComponentRegistry {
    let mut registry = ComponentRegistry::new();
    registry.register_memory(
        ComponentDesc::new("mem", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(dram_factory),
    );
    registry.register_unit(
        ComponentDesc::new("cpu", "0.1.0", UnitCaps::EXECUTABLE),
        Box::new(mock_factory),
    );
    registry
}

#[test]
fn descriptors_and_known_kinds() {
    let registry = registry();
    assert_eq!(registry.known_kinds(), vec!["cpu", "mem"]);
    let cpu = registry.describe("cpu").expect("cpu descriptor");
    assert_eq!(cpu.version, "0.1.0");
    assert_eq!(cpu.default_fidelity(), FidelityLevel::Functional);
    assert!(registry.describe("missing").is_none());
}

#[test]
fn realize_builds_mem_bus_and_units() {
    let manifest = load_from_str(
        r#"
name = "realize-test"

[[units]]
id = "dram0"
kind = "mem"
[units.config]
size = 4096
base = 0x80000000

[[units]]
id = "cpu0"
kind = "cpu"

[[buses]]
kind = "mem"
id = "sys-bus"
initiators = ["cpu0"]

[[buses.targets]]
unit = "dram0"
base = 0x80000000
"#,
    )
    .expect("parse manifest");

    let platform = Realizer::new(Arc::new(registry()))
        .realize(&manifest)
        .expect("realize");

    let bus = platform.buses.mem_buses.get("sys-bus").expect("sys-bus");
    assert_eq!(
        bus.read(0x8000_0000, MemAccessSize::U32, 0).expect("read"),
        0
    );
    assert_eq!(platform.unit_reg.executable_units().len(), 1);
    assert!(platform.warnings.is_empty(), "{:?}", platform.warnings);
}

struct Probe {
    id: UnitId,
    realized: Arc<AtomicBool>,
}

impl Unit for Probe {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "probe"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }

    fn realize(&mut self, _ctx: &mut RealizeCtx) -> OmniResult<()> {
        self.realized.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn realize_calls_unit_realize() {
    let realized = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&realized);
    let mut registry = ComponentRegistry::new();
    registry.register_unit(
        ComponentDesc::new("probe", "0.1.0", UnitCaps::EXECUTABLE),
        Box::new(move |ctx| {
            Ok(Box::new(Probe {
                id: UnitId::new(ctx.desc.id.clone()),
                realized: Arc::clone(&flag),
            }) as Box<dyn Unit>)
        }),
    );

    let manifest = load_from_str(
        r#"
name = "realize-probe"
[[units]]
id = "probe0"
kind = "probe"
"#,
    )
    .expect("parse manifest");

    Realizer::new(Arc::new(registry))
        .realize(&manifest)
        .expect("realize");
    assert!(realized.load(Ordering::SeqCst));
}

#[test]
fn realize_warns_about_unknown_unit_kinds() {
    let manifest = load_from_str(
        r#"
name = "realize-unknown"
[[units]]
id = "mystery0"
kind = "missing-kind"
"#,
    )
    .expect("parse manifest");

    let platform = Realizer::new(Arc::new(registry()))
        .realize(&manifest)
        .expect("realize");
    assert!(platform.unit_reg.executable_units().is_empty());
    assert!(
        platform
            .warnings
            .iter()
            .any(|warning| warning.contains("missing-kind")),
        "{:?}",
        platform.warnings
    );
}

#[test]
fn realize_builds_sync_bus() {
    let manifest = load_from_str(
        r#"
name = "realize-sync"
[[units]]
id = "cpu0"
kind = "cpu"

[[buses]]
kind = "sync"
id = "sync0"
participants = ["cpu0"]
time_quantum_ns = 1000
"#,
    )
    .expect("parse manifest");

    let platform = Realizer::new(Arc::new(registry()))
        .realize(&manifest)
        .expect("realize");
    let bus = platform.buses.sync_buses.get("sync0").expect("sync0");
    assert_eq!(bus.participants.len(), 1);
    assert_eq!(bus.time_quantum_ns, 1000);
}
