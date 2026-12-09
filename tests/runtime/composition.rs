//! Composition and lifecycle tests: instantiate -> realize -> connect ->
//! reset -> run -> snapshot, across components from different classes.

use rhetsim_accel_gpgpu::Gpgpu;
use rhetsim_core::bus::pcie_bus::{BarDesc, PcieEndpoint, PcieRootComplex};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_cpu_mock::MockCpu;
use rhetsim_intc_clint::Clint;
use rhetsim_intc_plic::Plic;
use rhetsim_io_uart::Uart;
use rhetsim_manifest::{load_from_str, ComponentDesc, ComponentRegistry, Platform, Realizer};
use rhetsim_mem_dram::Dram;
use rhetsim_mem_gddr::Gddr;
use rhetsim_mem_sram::Sram;
use rhetsim_runtime::{Scheduler, SchedulerStats};
use std::sync::Arc;

fn memory_factory(ctx: &rhetsim_manifest::UnitBuildCtx<'_>) -> OmniResult<Arc<dyn MemTarget>> {
    let desc = ctx.desc;
    let size_mb = desc
        .config
        .get("size_mb")
        .and_then(|value| value.as_u64())
        .unwrap_or(64) as usize;
    let size = desc
        .config
        .get("size")
        .and_then(|value| value.as_u64())
        .unwrap_or((size_mb * 1024 * 1024) as u64) as usize;
    let base = desc
        .config
        .get("base")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    match desc.kind.as_str() {
        "rhetsim-mem-dram" => Ok(Arc::new(Dram::with_base(&desc.id, size, base))),
        "rhetsim-mem-sram" => Ok(Arc::new(Sram::with_base(&desc.id, size, base))),
        "rhetsim-mem-gddr" => Ok(Arc::new(Gddr::with_base(&desc.id, size, base))),
        other => Err(OmniError::InvalidConfig(format!(
            "'{other}' is not a memory kind"
        ))),
    }
}

fn unit_factory(ctx: &rhetsim_manifest::UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    let desc = ctx.desc;
    match desc.kind.as_str() {
        "rhetsim-cpu-mock" => Ok(Box::new(MockCpu::new(&desc.id))),
        "rhetsim-accel-gpgpu" => {
            let vram_size = desc
                .config
                .get("vram_size")
                .and_then(|value| value.as_u64())
                .unwrap_or(64 * 1024) as usize;
            Ok(Box::new(Gpgpu::new(&desc.id, vram_size)))
        }
        "rhetsim-io-uart" => Ok(Box::new(Uart::new(&desc.id))),
        "rhetsim-intc-clint" => {
            let num_harts = desc
                .config
                .get("num_harts")
                .and_then(|value| value.as_u64())
                .unwrap_or(1) as usize;
            let base = desc
                .config
                .get("base")
                .and_then(|value| value.as_u64())
                .unwrap_or(0x0200_0000);
            Ok(Box::new(Clint::new(&desc.id, num_harts, base)))
        }
        "rhetsim-intc-plic" => {
            let num_sources = desc
                .config
                .get("num_sources")
                .and_then(|value| value.as_u64())
                .unwrap_or(64) as usize;
            let num_contexts = desc
                .config
                .get("num_contexts")
                .and_then(|value| value.as_u64())
                .unwrap_or(2) as usize;
            let base = desc
                .config
                .get("base")
                .and_then(|value| value.as_u64())
                .unwrap_or(0x0c00_0000);
            Ok(Box::new(Plic::new(
                &desc.id,
                num_sources,
                num_contexts,
                base,
            )))
        }
        other => Err(OmniError::InvalidConfig(format!(
            "'{other}' is not a unit kind"
        ))),
    }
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

struct ProbeRootComplex;

impl PcieRootComplex for ProbeRootComplex {
    fn host_mem_read(&self, _addr: u64, _buf: &mut [u8]) -> OmniResult<()> {
        Ok(())
    }

    fn host_mem_write(&self, _addr: u64, _buf: &[u8]) -> OmniResult<()> {
        Ok(())
    }

    fn dispatch_msi(&self, _addr: u64, _data: u32) -> OmniResult<()> {
        Ok(())
    }
}

fn registry() -> ComponentRegistry {
    let version = env!("CARGO_PKG_VERSION");
    let mut registry = ComponentRegistry::new();

    for kind in ["rhetsim-mem-dram", "rhetsim-mem-sram", "rhetsim-mem-gddr"] {
        registry.register_memory(
            ComponentDesc::new(kind, version, UnitCaps::ADDRESSABLE),
            Box::new(memory_factory),
        );
    }
    for kind in ["rhetsim-cpu-mock", "rhetsim-accel-gpgpu"] {
        registry.register_unit(
            ComponentDesc::new(kind, version, UnitCaps::EXECUTABLE),
            Box::new(unit_factory),
        );
    }
    for kind in ["rhetsim-io-uart", "rhetsim-intc-clint", "rhetsim-intc-plic"] {
        registry.register_unit(
            ComponentDesc::new(kind, version, UnitCaps::ADDRESSABLE),
            Box::new(unit_factory),
        );
    }
    registry.register_pcie_endpoint(
        ComponentDesc::new("probe-ep", version, UnitCaps::ADDRESSABLE),
        Box::new(|_unit, endpoint| {
            Ok(Arc::new(ProbeEndpoint {
                bdf: (endpoint.bus, endpoint.device, endpoint.function),
            }) as Arc<dyn PcieEndpoint>)
        }),
    );
    registry.register_pcie_root_complex(
        ComponentDesc::new("probe-rc", version, UnitCaps::ADDRESSABLE),
        Box::new(|_unit| Ok(Arc::new(ProbeRootComplex) as Arc<dyn PcieRootComplex>)),
    );
    registry
}

fn realize(toml: &str) -> Platform {
    let manifest = load_from_str(toml).expect("parse manifest");
    Realizer::new(Arc::new(registry()))
        .realize(&manifest)
        .expect("realize")
}

fn reset(platform: &Platform) {
    for id in platform.unit_reg().all_ids() {
        let unit = platform.unit_reg().get(&id).expect("unit");
        unit.lock().expect("unit lock").reset().expect("reset");
    }
}

fn run(platform: &Platform, total_ns: u64) -> SchedulerStats {
    let mut scheduler = Scheduler::new(1_000_000);
    for unit in platform.unit_reg().executable_units() {
        scheduler.add_unit(unit);
    }
    scheduler.run_default(total_ns).expect("run")
}

fn snapshot(platform: &Platform) {
    let snap = platform.snapshot().expect("snapshot");
    assert_eq!(snap.platform_name, platform.name);
}

#[test]
fn cpu_mem_io_lifecycle() {
    let platform = realize(
        r#"
name = "compose-cpu-mem-io"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-mock"

[[units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[units.config]
size = 0x100000
base = 0x80000000

[[units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[buses]]
kind = "mem"
id = "sys-bus"
initiators = ["cpu0"]

[[buses.targets]]
unit = "dram0"
base = 0x80000000
size = 0x100000

[[buses.targets]]
unit = "uart0"
base = 0x10000000
size = 0x100
"#,
    );

    assert_eq!(platform.unit_reg().executable_units().len(), 1);
    let bus = platform.buses().mem_buses.get("sys-bus").expect("sys-bus");
    let lsr = bus
        .read(0x1000_0005, MemAccessSize::U8, 0)
        .expect("uart LSR");
    assert_eq!(lsr & 0x60, 0x60);

    reset(&platform);
    let stats = run(&platform, 5_000_000);
    assert_eq!(stats.units_count, 1);
    assert_eq!(stats.quanta_executed, 5);
    snapshot(&platform);
}

#[test]
fn cpu_mem_intc_lifecycle() {
    let platform = realize(
        r#"
name = "compose-cpu-mem-intc"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-mock"

[[units]]
id = "sram0"
kind = "rhetsim-mem-sram"
[units.config]
size = 0x10000
base = 0

[[units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[units.config]
num_sources = 64
num_contexts = 2
base = 0x0c000000

[[units]]
id = "clint0"
kind = "rhetsim-intc-clint"
[units.config]
num_harts = 1
base = 0x02000000

[[buses]]
kind = "mem"
id = "sys-bus"
initiators = ["cpu0"]

[[buses.targets]]
unit = "sram0"
base = 0
size = 0x10000

[[buses.targets]]
unit = "uart0"
base = 0x10000000
size = 0x100

[[buses.targets]]
unit = "plic0"
base = 0x0c000000
size = 0x4000000

[[buses.targets]]
unit = "clint0"
base = 0x02000000
size = 0x10000

[[buses]]
kind = "irq"
id = "plic-irq"
[[buses.connections]]
from = "uart0"
to = "plic0"
port = "irq"
irq = 10
"#,
    );

    let line = platform
        .irq_router()
        .get_line(&rhetsim_core::unit::UnitId::new("uart0"), "irq")
        .expect("uart irq line");
    line.raise().expect("raise");

    let bus = platform.buses().mem_buses.get("sys-bus").expect("sys-bus");
    let pending = bus
        .read(0x0c00_1000, MemAccessSize::U32, 0)
        .expect("plic pending");
    assert_eq!(pending & (1 << 10), 1 << 10);

    reset(&platform);
    let stats = run(&platform, 5_000_000);
    assert_eq!(stats.units_count, 1);
    snapshot(&platform);
}

#[test]
fn accel_mem_pcie_lifecycle() {
    let platform = realize(
        r#"
name = "compose-accel-mem-pcie"

[[units]]
id = "gpgpu0"
kind = "rhetsim-accel-gpgpu"
[units.config]
vram_size = 0x10000

[[units]]
id = "gddr0"
kind = "rhetsim-mem-gddr"
[units.config]
size = 0x100000
base = 0

[[units]]
id = "rc0"
kind = "probe-rc"

[[units]]
id = "ep0"
kind = "probe-ep"

[[buses]]
kind = "mem"
id = "fb-bus"
initiators = ["gpgpu0"]

[[buses.targets]]
unit = "gddr0"
base = 0
size = 0x100000

[[buses]]
kind = "pcie"
id = "pcie0"
root_complex = "rc0"

[[buses.endpoints]]
unit = "ep0"
bus = 1
device = 0
function = 0
"#,
    );

    assert_eq!(platform.unit_reg().executable_units().len(), 1);
    let bus = platform.buses().pcie_buses.get("pcie0").expect("pcie0");
    assert!(bus.root_complex.is_some());
    assert_eq!(bus.endpoints.len(), 1);
    assert_eq!(bus.endpoints[0].bdf(), (1, 0, 0));

    reset(&platform);
    let stats = run(&platform, 5_000_000);
    assert_eq!(stats.units_count, 1);
    snapshot(&platform);
}
