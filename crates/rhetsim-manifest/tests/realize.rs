//! Generic Realizer assembly tests: descriptors, buses, units and realize().

use rhetsim_component::ComponentCatalog;
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::bus::pcie_bus::{BarDesc, PcieEndpoint, PcieRootComplex};
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSink, IrqSourceDesc};
use rhetsim_core::mem::MemAccessSize;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use rhetsim_cpu_mock::MockCpu;
use rhetsim_manifest::{
    load_from_str, ComponentDesc, ComponentRegistry, FidelityRequest, Realizer,
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

fn dram_factory(
    ctx: &rhetsim_manifest::UnitBuildCtx<'_>,
) -> OmniResult<Arc<dyn rhetsim_core::mem::MemTarget>> {
    let desc = ctx.desc;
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
fn realize_builds_uart_from_catalog() {
    let manifest = load_from_str(
        r#"
name = "catalog"
[[units]]
id = "uart0"
kind = "rhetsim-io-uart"
[units.config]
reg_shift = 2
"#,
    )
    .expect("catalog manifest");

    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("catalog insert");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let platform = realizer.realize(&manifest).expect("realize");

    let unit = platform
        .unit_reg()
        .get(&UnitId::new("uart0"))
        .expect("UART unit");
    let guard = unit.lock().expect("UART lock");
    assert_eq!(guard.kind(), "rhetsim-io-uart");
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

    let bus = platform.buses().mem_buses.get("sys-bus").expect("sys-bus");
    assert_eq!(
        bus.read(0x8000_0000, MemAccessSize::U32, 0).expect("read"),
        0
    );
    assert_eq!(platform.unit_reg().executable_units().len(), 1);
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
    assert!(platform.unit_reg().executable_units().is_empty());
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
    let bus = platform.buses().sync_buses.get("sync0").expect("sync0");
    assert_eq!(bus.participants.len(), 1);
    assert_eq!(bus.time_quantum_ns, 1000);
}

#[derive(Default)]
struct SinkState {
    raised: AtomicBool,
    irq: AtomicU32,
}

struct SinkHandle(Arc<SinkState>);

impl IrqSink for SinkHandle {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        self.0.irq.store(irq_num, Ordering::SeqCst);
        self.0.raised.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn lower(&self, _irq_num: u32) -> OmniResult<()> {
        self.0.raised.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        64
    }
}

struct SinkUnit {
    id: UnitId,
    state: Arc<SinkState>,
}

impl Unit for SinkUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "probe-sink"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::IRQ_SINK
    }

    fn as_irq_sink(&self) -> Option<Arc<dyn IrqSink>> {
        Some(Arc::new(SinkHandle(Arc::clone(&self.state))))
    }
}

struct SourceUnit {
    id: UnitId,
    line: Arc<Mutex<Option<IrqLine>>>,
}

impl Unit for SourceUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "probe-src"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::IRQ_SOURCE
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        static DESCS: OnceLock<Vec<IrqSourceDesc>> = OnceLock::new();
        DESCS.get_or_init(|| {
            vec![IrqSourceDesc {
                name: "irq".to_string(),
                kind: IrqKind::LevelSensitive,
            }]
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
            *self.line.lock().expect("source line") = Some(line);
        }
        Ok(())
    }
}

#[test]
fn realize_wires_irq_lines() {
    let sink_state = Arc::new(SinkState::default());
    let source_line: Arc<Mutex<Option<IrqLine>>> = Arc::new(Mutex::new(None));

    let mut registry = ComponentRegistry::new();
    let state = Arc::clone(&sink_state);
    registry.register_unit(
        ComponentDesc::new("probe-sink", "0.1.0", UnitCaps::IRQ_SINK),
        Box::new(move |ctx| {
            Ok(Box::new(SinkUnit {
                id: UnitId::new(ctx.desc.id.clone()),
                state: Arc::clone(&state),
            }) as Box<dyn Unit>)
        }),
    );
    let line_slot = Arc::clone(&source_line);
    registry.register_unit(
        ComponentDesc::new("probe-src", "0.1.0", UnitCaps::IRQ_SOURCE),
        Box::new(move |ctx| {
            Ok(Box::new(SourceUnit {
                id: UnitId::new(ctx.desc.id.clone()),
                line: Arc::clone(&line_slot),
            }) as Box<dyn Unit>)
        }),
    );

    let manifest = load_from_str(
        r#"
name = "irq-wiring"

[[units]]
id = "src0"
kind = "probe-src"

[[units]]
id = "sink0"
kind = "probe-sink"

[[buses]]
kind = "irq"
id = "irq0"

[[buses.connections]]
from = "src0"
to = "sink0"
port = "irq"
irq = 7
"#,
    )
    .expect("parse manifest");

    let registry = Arc::new(registry);
    let platform = Realizer::new(Arc::clone(&registry))
        .realize(&manifest)
        .expect("realize");

    assert!(platform.buses().irq_buses.contains_key("irq0"));
    assert!(platform.warnings.is_empty(), "{:?}", platform.warnings);

    // The source fetched its line during realize, and raising it reaches the sink.
    let line = source_line
        .lock()
        .expect("source line")
        .clone()
        .expect("source realize fetched the line");
    line.raise().expect("raise");
    assert!(sink_state.raised.load(Ordering::SeqCst));
    assert_eq!(sink_state.irq.load(Ordering::SeqCst), 7);

    // The router exposes the same line for direct callers.
    let router_line = platform
        .irq_router()
        .get_line(&UnitId::new("src0"), "irq")
        .expect("router line");
    router_line.raise().expect("raise via router");
}

struct ProbeEndpoint {
    bdf: (u8, u8, u8),
}

impl PcieEndpoint for ProbeEndpoint {
    fn bdf(&self) -> (u8, u8, u8) {
        self.bdf
    }

    fn bars(&self) -> &[BarDesc] {
        &[]
    }

    fn config_read(&self, _offset: u16, _size: MemAccessSize) -> OmniResult<u32> {
        Ok(0)
    }

    fn config_write(&self, _offset: u16, _size: MemAccessSize, _val: u32) -> OmniResult<()> {
        Ok(())
    }

    fn dma_read_host(&self, _host_addr: u64, _buf: &mut [u8]) -> OmniResult<()> {
        Ok(())
    }

    fn dma_write_host(&self, _host_addr: u64, _buf: &[u8]) -> OmniResult<()> {
        Ok(())
    }
}

struct ProbeRootComplex {
    msi: Arc<AtomicBool>,
}

impl PcieRootComplex for ProbeRootComplex {
    fn host_mem_read(&self, _addr: u64, _buf: &mut [u8]) -> OmniResult<()> {
        Ok(())
    }

    fn host_mem_write(&self, _addr: u64, _buf: &[u8]) -> OmniResult<()> {
        Ok(())
    }

    fn dispatch_msi(&self, _addr: u64, _data: u32) -> OmniResult<()> {
        self.msi.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn realize_attaches_pcie_root_complex_and_endpoints() {
    let msi = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&msi);
    let mut registry = ComponentRegistry::new();
    registry.register_pcie_root_complex(
        ComponentDesc::new("probe-rc", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(move |_unit| {
            Ok(Arc::new(ProbeRootComplex {
                msi: Arc::clone(&flag),
            }) as Arc<dyn PcieRootComplex>)
        }),
    );
    registry.register_pcie_endpoint(
        ComponentDesc::new("probe-ep", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(|_unit, endpoint| {
            Ok(Arc::new(ProbeEndpoint {
                bdf: (endpoint.bus, endpoint.device, endpoint.function),
            }) as Arc<dyn PcieEndpoint>)
        }),
    );

    let manifest = load_from_str(
        r#"
name = "pcie-wiring"

[[units]]
id = "rc0"
kind = "probe-rc"

[[units]]
id = "ep0"
kind = "probe-ep"

[[buses]]
kind = "pcie"
id = "pcie0"
root_complex = "rc0"

[[buses.endpoints]]
unit = "ep0"
bus = 1
device = 2
function = 3
"#,
    )
    .expect("parse manifest");

    let platform = Realizer::new(Arc::new(registry))
        .realize(&manifest)
        .expect("realize");

    let bus = platform.buses().pcie_buses.get("pcie0").expect("pcie0");
    let root_complex = bus.root_complex.as_ref().expect("root complex");
    root_complex.dispatch_msi(0, 0).expect("dispatch msi");
    assert!(msi.load(Ordering::SeqCst));

    assert_eq!(bus.endpoints.len(), 1);
    assert_eq!(bus.endpoints[0].bdf(), (1, 2, 3));
    assert!(platform.warnings.is_empty(), "{:?}", platform.warnings);
}

#[test]
fn realize_reference_machine_wires_uart_to_plic() {
    let mut registry = ComponentRegistry::new();
    registry.register_memory(
        ComponentDesc::new("rhetsim-mem-dram", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(dram_factory),
    );
    registry.register_unit(
        ComponentDesc::new("rhetsim-io-uart", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(|ctx| Ok(Box::new(rhetsim_io_uart::Uart::new(&ctx.desc.id)) as Box<dyn Unit>)),
    );
    registry.register_unit(
        ComponentDesc::new("rhetsim-intc-plic", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(|ctx| {
            let config = &ctx.desc.config;
            let num_sources = config
                .get("num_sources")
                .and_then(|value| value.as_u64())
                .unwrap_or(64) as usize;
            let num_contexts = config
                .get("num_contexts")
                .and_then(|value| value.as_u64())
                .unwrap_or(2) as usize;
            let base = config
                .get("base")
                .and_then(|value| value.as_u64())
                .unwrap_or(0x0c00_0000);
            Ok(Box::new(rhetsim_intc_plic::Plic::new(
                &ctx.desc.id,
                num_sources,
                num_contexts,
                base,
            )) as Box<dyn Unit>)
        }),
    );

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../platforms/reference/embedded/riscv-virt/machine.toml");
    let manifest = rhetsim_manifest::load_from_file(&path).expect("load machine");
    let platform = Realizer::new(Arc::new(registry))
        .realize(&manifest)
        .expect("realize");

    let bus = platform.buses().mem_buses.get("sys-bus").expect("sys-bus");

    // Addressable units are mapped into the bus through UnitMemHandle.
    let lsr = bus
        .read(0x1000_0005, MemAccessSize::U8, 0)
        .expect("uart0 LSR");
    assert_eq!(lsr & 0x60, 0x60, "uart0 THRE/TEMT");

    let line = platform
        .irq_router()
        .get_line(&UnitId::new("uart0"), "irq")
        .expect("uart0 irq line");
    line.raise().expect("raise through the PLIC sink");

    // The PLIC pending word is visible through the same bus.
    let pending = bus
        .read(0x0c00_1000, MemAccessSize::U32, 0)
        .expect("plic pending");
    assert_eq!(pending & (1 << 10), 1 << 10);
}

#[test]
fn realize_selects_and_rejects_fidelity() {
    let mut registry = ComponentRegistry::new();
    registry.register_unit(
        ComponentDesc::new("probe", "0.1.0", UnitCaps::EXECUTABLE)
            .with_fidelity(&[FidelityLevel::Functional, FidelityLevel::Loose]),
        Box::new(mock_factory),
    );

    let manifest = load_from_str(
        r#"
name = "fidelity-selected"
[[units]]
id = "cpu0"
kind = "probe"
fidelity = "loose"
"#,
    )
    .expect("parse manifest");
    assert_eq!(manifest.units[0].fidelity, Some(FidelityRequest::Loose));

    let registry = Arc::new(registry);
    let platform = Realizer::new(Arc::clone(&registry))
        .realize(&manifest)
        .expect("realize");
    assert_eq!(platform.fidelity.get("cpu0"), Some(&FidelityLevel::Loose));
    assert_eq!(
        platform.requested_fidelity.get("cpu0"),
        Some(&Some(FidelityRequest::Loose))
    );

    let manifest = load_from_str(
        r#"
name = "fidelity-rejected"
[[units]]
id = "cpu0"
kind = "probe"
fidelity = "cycle_accurate"
"#,
    )
    .expect("parse manifest");
    let error = match Realizer::new(Arc::clone(&registry)).realize(&manifest) {
        Ok(_) => panic!("unsupported fidelity should fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("supports: functional, loose"), "{error}");
}

#[test]
fn realize_resolves_fidelity_presets() {
    let mut registry = ComponentRegistry::new();
    registry.register_unit(
        ComponentDesc::new("probe", "0.1.0", UnitCaps::EXECUTABLE).with_fidelity(&[
            FidelityLevel::Functional,
            FidelityLevel::Loose,
            FidelityLevel::Approximate,
        ]),
        Box::new(mock_factory),
    );
    let registry = Arc::new(registry);

    for (request, expected) in [
        (FidelityRequest::Fast, FidelityLevel::Functional),
        (FidelityRequest::Balanced, FidelityLevel::Loose),
        (FidelityRequest::Accurate, FidelityLevel::Approximate),
    ] {
        let manifest = load_from_str(&format!(
            "name = \"preset\"\n[[units]]\nid = \"cpu0\"\nkind = \"probe\"\nfidelity = \"{}\"\n",
            request.name()
        ))
        .expect("parse preset manifest");
        let platform = Realizer::new(Arc::clone(&registry))
            .realize(&manifest)
            .expect("realize preset");
        assert_eq!(platform.fidelity.get("cpu0"), Some(&expected));
        assert_eq!(
            platform.requested_fidelity.get("cpu0"),
            Some(&Some(request))
        );
    }
}

#[test]
fn realize_passes_selected_fidelity_to_factories() {
    let seen = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&seen);
    let mut registry = ComponentRegistry::new();
    registry.register_unit(
        ComponentDesc::new("probe", "0.1.0", UnitCaps::EXECUTABLE)
            .with_fidelity(&[FidelityLevel::Functional, FidelityLevel::Loose]),
        Box::new(move |ctx| {
            *slot.lock().expect("fidelity slot") = Some(ctx.fidelity);
            Ok(Box::new(MockCpu::new(&ctx.desc.id)) as Box<dyn Unit>)
        }),
    );

    let manifest = load_from_str(
        r#"
name = "fidelity-ctx"
[[units]]
id = "cpu0"
kind = "probe"
fidelity = "balanced"
"#,
    )
    .expect("parse manifest");
    Realizer::new(Arc::new(registry))
        .realize(&manifest)
        .expect("realize");

    assert_eq!(
        *seen.lock().expect("fidelity slot"),
        Some(FidelityLevel::Loose)
    );
}

#[test]
fn author_realize_matches_expanded_realize_for_single_root() {
    let manifest = load_from_str(
        r#"
name = "equivalent"

[[units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[buses]]
kind = "irq"
id = "irq0"

[[buses.connections]]
from = "uart0"
to = "uart0"
irq = 10
"#,
    )
    .expect("manifest");
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("catalog insert");
    let realizer = Realizer::with_catalog(Arc::new(catalog));

    let from_author = realizer.realize(&manifest).expect("author realize");
    let expanded = rhetsim_manifest::Expander::new()
        .expand(&manifest)
        .expect("expand");
    let from_expanded = realizer
        .realize_expanded(&expanded, std::path::Path::new(""))
        .expect("expanded realize");

    let ids = |platform: &rhetsim_manifest::Platform| {
        platform
            .all_units()
            .into_iter()
            .map(|unit| unit.lock().expect("unit lock").id().clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&from_author), ids(&from_expanded));
    assert_eq!(from_author.domains.len(), 1);
    assert_eq!(from_expanded.domains.len(), 1);
    assert_eq!(from_author.root().components.len(), 1);
    assert_eq!(
        from_author.root().components[0].id,
        from_expanded.root().components[0].id
    );
    assert_eq!(from_author.fidelity, from_expanded.fidelity);
    assert_eq!(
        from_author
            .root()
            .buses
            .irq_buses
            .keys()
            .collect::<Vec<_>>(),
        from_expanded
            .root()
            .buses
            .irq_buses
            .keys()
            .collect::<Vec<_>>()
    );
}
