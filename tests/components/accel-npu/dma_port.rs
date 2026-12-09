//! A5.2 — NPU DMA through a boundary-owned port.

use rhetsim_accel_npu::desc::{dtype, opcode, Descriptor};
use rhetsim_accel_npu::{
    Npu, REG_CONTROL, REG_DOORBELL, REG_QUEUE_BASE_HI, REG_QUEUE_BASE_LO, REG_QUEUE_SIZE,
    REG_QUEUE_TAIL, REG_STATUS, STATUS_IDLE,
};
use rhetsim_component::rhetsim_core::bus::irq_bus::IrqRouter;
use rhetsim_component::rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_component::rhetsim_core::dma_port::DmaPortLookup;
use rhetsim_component::rhetsim_core::iommu::{DomainId, IommuPerms};
use rhetsim_component::rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_component::rhetsim_core::registry::UnitRegistry;
use rhetsim_component::rhetsim_core::unit::{RealizeCtx, Unit, UnitId};
use rhetsim_component::{
    BoundarySideId, DmaPort, DmaPortRegistry, DmaRequester, DomainPath, TranslationState,
};
use rhetsim_mem_dram::Dram;
use std::sync::Arc;

const NPU_BASE: u64 = 0x1000_0000;
const QUEUE_IOVA: u64 = 0x2000;
const INPUT_IOVA: u64 = 0x3000;
const OUTPUT_IOVA: u64 = 0x4000;
const QUEUE_SIZE: u32 = 16;

fn bus() -> Arc<MemBus> {
    let mut bus = MemBus::new("sys");
    bus.map(
        Arc::new(Dram::with_base("dram0", 0x10000, 0)) as Arc<dyn MemTarget>,
        0,
        MemAttrs::rw(),
        None,
    )
    .expect("map dram");
    Arc::new(bus)
}

fn port(bus: &Arc<MemBus>) -> (Arc<DmaPort>, Arc<TranslationState>) {
    let translation = Arc::new(TranslationState::new());
    translation.attach(7, DomainId(7)).expect("attach stream");
    translation
        .map(7, 0x1000, 0x9000, 0, IommuPerms::rw())
        .expect("map window");
    let port = Arc::new(DmaPort::new(
        "dev0.dma0",
        DmaRequester {
            side: BoundarySideId::B,
            domain: DomainPath::new("dev0"),
            unit: Some(UnitId::new("dev0.npu0")),
            stream: 7,
        },
        Some(Arc::clone(&translation)),
    ));
    port.attach_target(Arc::clone(bus));
    (port, translation)
}

fn npu_with_port(port: Arc<DmaPort>) -> Npu {
    let mut registry = DmaPortRegistry::new();
    registry.insert(port);
    let lookup: Arc<dyn DmaPortLookup> = Arc::new(registry);
    let mut npu = Npu::new("npu0", NPU_BASE);
    npu.set_dma_port(Some("dev0.dma0".to_string()));
    let mut irq_router = IrqRouter::new();
    let unit_registry = UnitRegistry::new();
    let mut ctx = RealizeCtx {
        mem_space: None,
        mem_bus: None,
        dma_ports: Some(lookup),
        irq_router: &mut irq_router,
        registry: &unit_registry,
    };
    npu.realize(&mut ctx).expect("realize NPU");
    npu
}

fn write_bytes(bus: &MemBus, addr: u64, data: &[u8]) {
    for (offset, byte) in data.iter().enumerate() {
        bus.write(addr + offset as u64, MemAccessSize::U8, u64::from(*byte), 0)
            .expect("write byte");
    }
}

fn configure(npu: &Npu) {
    npu.write(REG_QUEUE_BASE_LO, MemAccessSize::U32, QUEUE_IOVA)
        .expect("queue base lo");
    npu.write(REG_QUEUE_BASE_HI, MemAccessSize::U32, 0)
        .expect("queue base hi");
    npu.write(REG_QUEUE_SIZE, MemAccessSize::U32, u64::from(QUEUE_SIZE))
        .expect("queue size");
    npu.write(REG_CONTROL, MemAccessSize::U32, 1)
        .expect("enable");
    npu.write(REG_QUEUE_TAIL, MemAccessSize::U32, 1)
        .expect("tail");
    npu.write(REG_DOORBELL, MemAccessSize::U32, 1)
        .expect("doorbell");
}

#[test]
fn npu_dma_goes_through_the_translated_port() {
    let bus = bus();
    let (port, _translation) = port(&bus);
    let npu = npu_with_port(Arc::clone(&port));

    // Descriptor and buffers live at physical addresses; the NPU sees IOVAs.
    let descriptor = Descriptor {
        opcode: opcode::GEMM_INT8,
        input_addr: INPUT_IOVA,
        input_len: 8,
        output_addr: OUTPUT_IOVA,
        output_len: 16,
        m: 2,
        n: 2,
        k: 2,
        dtype: dtype::INT8,
        ..Descriptor::default()
    };
    write_bytes(&bus, 0x1000, &descriptor.encode());
    write_bytes(&bus, 0x2000, &[1, 2, 3, 4, 5, 6, 7, 8]);

    configure(&npu);

    assert_eq!(
        npu.read(REG_STATUS, MemAccessSize::U32).expect("status") as u32,
        STATUS_IDLE
    );
    let expected = [19u32, 22, 43, 50];
    for (index, value) in expected.iter().enumerate() {
        let raw = bus
            .read(0x3000 + index as u64 * 4, MemAccessSize::U32, 0)
            .expect("output word") as u32;
        assert_eq!(raw, *value, "C[{index}]");
    }
    let stats = port.stats();
    assert!(stats.reads > 0, "port reads: {stats:?}");
    assert!(stats.writes > 0, "port writes: {stats:?}");
    assert_eq!(stats.faults, 0, "port faults: {stats:?}");
}
