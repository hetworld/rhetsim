//! Minimal realized platform used by the conformance harness.
//!
//! The platform contains the device under test (DUT), a recording IRQ sink
//! and a test RAM, all wired through the normal `Realizer`. Tests exercise
//! MMIO through the domain bus, IRQ through the IRQ router and DMA through
//! the DUT's initiator bus.

use rhetsim_component::rhetsim_core::backend::execution::BackendKind;
use rhetsim_component::rhetsim_core::backend::timing::{FidelityLevel, TimingKind};
use rhetsim_component::rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_component::rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_component::rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_component::rhetsim_core::irq::IrqSink;
use rhetsim_component::rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_component::{
    Clock, ComponentCatalog, ComponentCategory, ComponentClass, ComponentRole, ExecutionBinding,
    TraceEvent, TraceSink,
};
use rhetsim_manifest::{
    BusDesc, DomainDesc, ExpandedManifest, ExpandedUnit, FidelityRequest, IrqConnectionDesc,
    MemTargetDesc, Platform, Realizer, EXPANDED_SCHEMA_VERSION,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

/// MMIO base of each DUT instance.
pub const DUT_BASE: u64 = 0x1000_0000;
/// Base of the DMA test RAM.
pub const RAM_BASE: u64 = 0x8000_0000;
/// Test RAM size.
pub const RAM_SIZE: usize = 0x1_0000;

/// Recording IRQ sink used for DUT IRQ sources.
#[derive(Default)]
pub struct RecordingIrqSink {
    raised: Mutex<Vec<u32>>,
    lowered: Mutex<Vec<u32>>,
    asserted: Mutex<bool>,
}

impl RecordingIrqSink {
    /// Raised interrupt numbers in order.
    pub fn raised(&self) -> Vec<u32> {
        self.raised.lock().expect("raised").clone()
    }

    /// Lowered interrupt numbers in order.
    pub fn lowered(&self) -> Vec<u32> {
        self.lowered.lock().expect("lowered").clone()
    }

    /// Last driven level.
    pub fn is_asserted(&self) -> bool {
        *self.asserted.lock().expect("asserted")
    }

    /// Drop recorded history.
    pub fn clear(&self) {
        self.raised.lock().expect("raised").clear();
        self.lowered.lock().expect("lowered").clear();
        *self.asserted.lock().expect("asserted") = false;
    }
}

impl IrqSink for RecordingIrqSink {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        self.raised.lock().expect("raised").push(irq_num);
        *self.asserted.lock().expect("asserted") = true;
        Ok(())
    }

    fn lower(&self, irq_num: u32) -> OmniResult<()> {
        self.lowered.lock().expect("lowered").push(irq_num);
        *self.asserted.lock().expect("asserted") = false;
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        32
    }
}

/// Recording trace sink.
#[derive(Default)]
pub struct RecordingTrace {
    events: Mutex<Vec<TraceEvent>>,
}

impl RecordingTrace {
    /// Recorded events.
    pub fn events(&self) -> Vec<TraceEvent> {
        self.events.lock().expect("events").clone()
    }
}

impl TraceSink for RecordingTrace {
    fn emit(&self, event: TraceEvent) {
        self.events.lock().expect("events").push(event);
    }
}

/// Backing store for the DMA test RAM.
pub struct TestRam {
    data: RwLock<Vec<u8>>,
}

impl TestRam {
    /// Create a zeroed RAM of `size` bytes.
    pub fn new(size: usize) -> Self {
        Self {
            data: RwLock::new(vec![0u8; size]),
        }
    }

    /// Read a 32-bit little-endian word at `offset`.
    pub fn read_u32(&self, offset: u64) -> u32 {
        let data = self.data.read().expect("ram");
        let start = offset as usize;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&data[start..start + 4]);
        u32::from_le_bytes(bytes)
    }

    /// Write a 32-bit little-endian word at `offset`.
    pub fn write_u32(&self, offset: u64, value: u32) {
        let mut data = self.data.write().expect("ram");
        let start = offset as usize;
        data[start..start + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// Snapshot of the backing store.
    pub fn bytes(&self) -> Vec<u8> {
        self.data.read().expect("ram").clone()
    }
}

impl MemTarget for TestRam {
    fn target_id(&self) -> u32 {
        0x5445_5354
    }

    fn base(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        self.data.read().expect("ram").len() as u64
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let data = self.data.read().expect("ram");
        let start = usize::try_from(offset).map_err(|_| OmniError::AddressNotMapped(offset))?;
        let width = size as usize;
        if start + width > data.len() {
            return Err(OmniError::AddressNotMapped(offset));
        }
        let mut value = 0u64;
        for index in 0..width {
            value |= u64::from(data[start + index]) << (index * 8);
        }
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        let mut data = self.data.write().expect("ram");
        let start = usize::try_from(offset).map_err(|_| OmniError::AddressNotMapped(offset))?;
        let width = size as usize;
        if start + width > data.len() {
            return Err(OmniError::AddressNotMapped(offset));
        }
        for index in 0..width {
            data[start + index] = (value >> (index * 8)) as u8;
        }
        Ok(())
    }
}

struct SinkUnit {
    id: UnitId,
    sink: Arc<RecordingIrqSink>,
}

impl Unit for SinkUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "conformance-irq-sink"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::IRQ_SINK
    }

    fn as_irq_sink(&self) -> Option<Arc<dyn IrqSink>> {
        Some(self.sink.clone())
    }
}

struct RamUnit {
    id: UnitId,
    ram: Arc<TestRam>,
}

impl Unit for RamUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "conformance-ram"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self.ram.as_ref())
    }
}

fn sink_class(sink: Arc<RecordingIrqSink>) -> ComponentClass {
    ComponentClass::builder("conformance-irq-sink", ComponentCategory::Misc)
        .caps(UnitCaps::IRQ_SINK)
        .roles(&[ComponentRole::IrqSink])
        .unit_factory(move |ctx| {
            Ok(Box::new(SinkUnit {
                id: ctx.id.clone(),
                sink: Arc::clone(&sink),
            }))
        })
        .build()
        .expect("conformance IRQ sink class")
}

fn ram_class(ram: Arc<TestRam>) -> ComponentClass {
    ComponentClass::builder("conformance-ram", ComponentCategory::Memory)
        .caps(UnitCaps::ADDRESSABLE)
        .roles(&[ComponentRole::Memory])
        .unit_factory(move |ctx| {
            Ok(Box::new(RamUnit {
                id: ctx.id.clone(),
                ram: Arc::clone(&ram),
            }))
        })
        .build()
        .expect("conformance RAM class")
}

/// A realized test platform with the DUT, IRQ recorder and DMA RAM.
pub struct TestPlatform {
    platform: Platform,
    dut_ids: Vec<UnitId>,
    mem_bases: BTreeMap<UnitId, u64>,
    clock: Clock,
    irq: Option<Arc<RecordingIrqSink>>,
    ram: Option<Arc<TestRam>>,
    trace: Arc<RecordingTrace>,
}

impl TestPlatform {
    /// Realize `instances` copies of `class` with `config` and `fidelity`.
    pub fn new(
        class: &ComponentClass,
        config: serde_json::Value,
        fidelity: FidelityLevel,
        instances: usize,
    ) -> Result<Self, String> {
        if instances == 0 {
            return Err("conformance platform requires at least one instance".to_string());
        }
        let clock = Clock::manual();
        let trace = Arc::new(RecordingTrace::default());
        let irq = Arc::new(RecordingIrqSink::default());
        let ram = Arc::new(TestRam::new(RAM_SIZE));

        let mut catalog = ComponentCatalog::new();
        catalog
            .insert(class.clone())
            .map_err(|error| error.to_string())?;
        let irq_source = class.caps.contains(UnitCaps::IRQ_SOURCE);
        let addressable = class.caps.contains(UnitCaps::ADDRESSABLE);
        if irq_source {
            catalog
                .insert(sink_class(Arc::clone(&irq)))
                .map_err(|error| error.to_string())?;
        }
        if addressable {
            catalog
                .insert(ram_class(Arc::clone(&ram)))
                .map_err(|error| error.to_string())?;
        }

        let mut units = Vec::new();
        let mut dut_ids = Vec::new();
        let mut mem_bases = BTreeMap::new();
        for index in 0..instances {
            let id = format!("dev{index}");
            let unit_id = UnitId::new(&id);
            units.push(ExpandedUnit {
                id: id.clone(),
                kind: class.kind.clone(),
                backend: BackendKind::default(),
                timing: TimingKind::default(),
                fidelity: Some(fidelity_request(fidelity)),
                config: config.clone(),
                execution: None,
                depends_on: Vec::new(),
            });
            if irq_source {
                units.push(ExpandedUnit {
                    id: format!("irq{index}"),
                    kind: "conformance-irq-sink".to_string(),
                    backend: BackendKind::default(),
                    timing: TimingKind::default(),
                    fidelity: None,
                    config: serde_json::Value::Null,
                    execution: None,
                    depends_on: Vec::new(),
                });
            }
            mem_bases.insert(unit_id.clone(), DUT_BASE + index as u64 * 0x0100_0000);
            dut_ids.push(unit_id);
        }
        if addressable {
            units.push(ExpandedUnit {
                id: "ram0".to_string(),
                kind: "conformance-ram".to_string(),
                backend: BackendKind::default(),
                timing: TimingKind::default(),
                fidelity: None,
                config: serde_json::Value::Null,
                execution: None,
                depends_on: Vec::new(),
            });
        }

        let mut buses = Vec::new();
        if addressable {
            let mut targets = Vec::new();
            for (id, base) in &mem_bases {
                targets.push(MemTargetDesc {
                    unit: id.as_str().to_string(),
                    base: *base,
                    size: None,
                    visible_to: None,
                });
            }
            targets.push(MemTargetDesc {
                unit: "ram0".to_string(),
                base: 0,
                size: Some(RAM_SIZE as u64),
                visible_to: None,
            });
            targets.push(MemTargetDesc {
                unit: "ram0".to_string(),
                base: RAM_BASE,
                size: Some(RAM_SIZE as u64),
                visible_to: None,
            });
            buses.push(BusDesc::Mem {
                id: "sys-bus".to_string(),
                overlap: false,
                initiators: dut_ids.iter().map(|id| id.as_str().to_string()).collect(),
                targets,
            });
        }
        if irq_source {
            let connections = (0..instances)
                .map(|index| IrqConnectionDesc {
                    from: format!("dev{index}"),
                    to: format!("irq{index}"),
                    port: None,
                    irq: Some(index as u32 + 1),
                })
                .collect();
            buses.push(BusDesc::Irq {
                id: "irq-bus".to_string(),
                connections,
            });
        }

        let manifest = ExpandedManifest {
            schema_version: EXPANDED_SCHEMA_VERSION,
            name: "conformance".to_string(),
            boot: Default::default(),
            domains: vec![DomainDesc {
                id: "root".to_string(),
                parent: None,
                execution: ExecutionBinding::Inherit,
                always_on: false,
                boot: None,
                units,
                buses,
                initial_power: Default::default(),
                wake: Vec::new(),
            }],
            boundaries: Vec::new(),
            power_grants: Vec::new(),
            profile: None,
        };
        let realizer = Realizer::with_catalog(Arc::new(catalog))
            .with_clock(clock.clone())
            .with_trace_sink(trace.clone());
        let platform = realizer
            .realize_expanded(&manifest, std::path::Path::new("."))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            platform,
            dut_ids,
            mem_bases,
            clock,
            irq: irq_source.then_some(irq),
            ram: addressable.then_some(ram),
            trace,
        })
    }

    /// First DUT id.
    pub fn dut_id(&self) -> &UnitId {
        &self.dut_ids[0]
    }

    /// All DUT ids.
    pub fn dut_ids(&self) -> &[UnitId] {
        &self.dut_ids
    }

    /// Realized platform.
    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    /// Look up a realized unit.
    pub fn unit(&self, id: &str) -> Option<Arc<Mutex<Box<dyn Unit>>>> {
        self.platform.unit(&UnitId::new(id))
    }

    /// MMIO read from the first DUT.
    pub fn mmio_read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.mmio_read_at(self.dut_id(), offset, size)
    }

    /// MMIO write to the first DUT.
    pub fn mmio_write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        self.mmio_write_at(self.dut_id(), offset, size, value)
    }

    /// MMIO read from a specific DUT.
    pub fn mmio_read_at(&self, id: &UnitId, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let bus = self.bus()?;
        let base = *self
            .mem_bases
            .get(id)
            .ok_or_else(|| OmniError::UnitNotFound(id.to_string()))?;
        bus.read(base + offset, size, 0)
    }

    /// MMIO write to a specific DUT.
    pub fn mmio_write_at(
        &self,
        id: &UnitId,
        offset: u64,
        size: MemAccessSize,
        value: u64,
    ) -> OmniResult<()> {
        let bus = self.bus()?;
        let base = *self
            .mem_bases
            .get(id)
            .ok_or_else(|| OmniError::UnitNotFound(id.to_string()))?;
        bus.write(base + offset, size, value, 0)
    }

    /// Read through the domain bus (DMA RAM addresses).
    pub fn bus_read(&self, addr: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.bus()?.read(addr, size, 0)
    }

    /// Write through the domain bus (DMA RAM addresses).
    pub fn bus_write(&self, addr: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        self.bus()?.write(addr, size, value, 0)
    }

    /// IRQ recorder for a DUT source.
    pub fn irq(&self) -> Option<&Arc<RecordingIrqSink>> {
        self.irq.as_ref()
    }

    /// DUT viewed as an IRQ sink.
    pub fn irq_sink(&self) -> Option<Arc<dyn IrqSink>> {
        let unit = self.platform.unit(self.dut_id())?;
        let guard = unit.lock().ok()?;
        guard.as_irq_sink()
    }

    /// DMA test RAM.
    pub fn ram(&self) -> Option<&Arc<TestRam>> {
        self.ram.as_ref()
    }

    /// Deterministic clock injected into the component.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Earliest pending timing event of the first DUT, if any.
    pub fn next_timing_event_ns(&self) -> Option<u64> {
        let unit = self.unit(self.dut_id().as_str())?;
        let mut bus = SyncBus::new("conformance-timing", 1);
        bus.add_unit(unit);
        bus.next_event_ns()
    }

    /// Advance the DUT timing model to an absolute nanosecond time.
    pub fn advance_timing_to(&self, now_ns: u64) -> Result<(), String> {
        let unit = self
            .unit(self.dut_id().as_str())
            .ok_or_else(|| "DUT was not realized".to_string())?;
        let mut bus = SyncBus::new("conformance-timing", 1);
        bus.add_unit(unit);
        bus.advance_to(now_ns).map_err(|error| error.to_string())
    }

    /// Advance to the next timing event, returning the event time.
    pub fn advance_to_next_event(&self) -> Result<Option<u64>, String> {
        let Some(event) = self.next_timing_event_ns() else {
            return Ok(None);
        };
        self.advance_timing_to(event)?;
        Ok(Some(event))
    }

    /// Recorded trace events.
    pub fn trace_events(&self) -> Vec<TraceEvent> {
        self.trace.events()
    }

    /// Resolved fidelity for a unit.
    pub fn fidelity(&self, id: &UnitId) -> Option<FidelityLevel> {
        self.platform.fidelity.get(id.as_str()).copied()
    }

    /// Reset the first DUT.
    pub fn reset(&self) -> OmniResult<()> {
        let unit = self
            .platform
            .unit(self.dut_id())
            .ok_or_else(|| OmniError::UnitNotFound(self.dut_id().to_string()))?;
        let result = unit
            .lock()
            .map_err(|_| OmniError::Internal("unit mutex poisoned".to_string()))?
            .reset();
        result
    }

    /// Unrealize the first DUT.
    pub fn unrealize(&self) -> OmniResult<()> {
        let unit = self
            .platform
            .unit(self.dut_id())
            .ok_or_else(|| OmniError::UnitNotFound(self.dut_id().to_string()))?;
        let result = unit
            .lock()
            .map_err(|_| OmniError::Internal("unit mutex poisoned".to_string()))?
            .unrealize();
        result
    }

    fn bus(&self) -> OmniResult<&MemBus> {
        self.platform
            .domains
            .iter()
            .find(|domain| domain.path.is_root())
            .and_then(|domain| domain.buses.mem_buses.get("sys-bus"))
            .map(|bus| bus.as_ref())
            .ok_or(OmniError::NotSupported("platform has no sys-bus"))
    }
}

fn fidelity_request(level: FidelityLevel) -> FidelityRequest {
    match level {
        FidelityLevel::Functional => FidelityRequest::Functional,
        FidelityLevel::Analytical => FidelityRequest::Analytical,
        FidelityLevel::Loose => FidelityRequest::Loose,
        FidelityLevel::Approximate => FidelityRequest::Approximate,
        FidelityLevel::CycleAccurate => FidelityRequest::CycleAccurate,
    }
}
