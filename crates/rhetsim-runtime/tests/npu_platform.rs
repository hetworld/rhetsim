//! Realizer integration: the NPU is mapped into the MemBus and receives its
//! DMA bus through RealizeCtx.

use rhetsim_accel_npu::desc::{dtype, opcode, Descriptor};
use rhetsim_accel_npu::{
    Npu, IRQ_DONE, REG_CONTROL, REG_DOORBELL, REG_IRQ_ENABLE, REG_QUEUE_BASE_HI, REG_QUEUE_BASE_LO,
    REG_QUEUE_HEAD, REG_QUEUE_SIZE, REG_QUEUE_TAIL,
};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_manifest::{load_from_str, ComponentDesc, ComponentRegistry, Realizer, UnitBuildCtx};
use std::sync::Arc;

const NPU_BASE: u64 = 0x1000_1000;
const QUEUE_BASE: u64 = 0x2000;
const INPUT_BASE: u64 = 0x3000;
const OUTPUT_BASE: u64 = 0x4000;

fn dram_factory(ctx: &UnitBuildCtx<'_>) -> OmniResult<Arc<dyn MemTarget>> {
    let size = ctx
        .desc
        .config
        .get("size")
        .and_then(|value| value.as_u64())
        .unwrap_or(0x1_0000) as usize;
    let base = ctx
        .desc
        .config
        .get("base")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    Ok(Arc::new(rhetsim_mem_dram::Dram::with_base(
        &ctx.desc.id,
        size,
        base,
    )))
}

fn npu_factory(ctx: &UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    let base = ctx
        .desc
        .config
        .get("base")
        .and_then(|value| value.as_u64())
        .unwrap_or(NPU_BASE);
    Ok(Box::new(Npu::new(&ctx.desc.id, base)))
}

fn write_bytes(bus: &MemBus, addr: u64, data: &[u8]) {
    for (offset, byte) in data.iter().enumerate() {
        bus.write(addr + offset as u64, MemAccessSize::U8, u64::from(*byte), 0)
            .expect("write byte");
    }
}

#[test]
fn realized_npu_is_addressable_and_dma_capable() {
    let mut registry = ComponentRegistry::new();
    registry.register_memory(
        ComponentDesc::new("rhetsim-mem-dram", "0.1.0", UnitCaps::ADDRESSABLE),
        Box::new(dram_factory),
    );
    registry.register_unit(
        ComponentDesc::new(
            "rhetsim-accel-npu",
            "0.1.0",
            UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE,
        ),
        Box::new(npu_factory),
    );

    let manifest = load_from_str(
        r#"
name = "npu-platform"

[[units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[units.config]
size = 65536
base = 0

[[units]]
id = "npu0"
kind = "rhetsim-accel-npu"
[units.config]
base = 0x10001000

[[buses]]
kind = "mem"
id = "sys-bus"
initiators = ["npu0"]

[[buses.targets]]
unit = "dram0"
base = 0

[[buses.targets]]
unit = "npu0"
base = 0x10001000
"#,
    )
    .expect("parse manifest");

    let platform = Realizer::new(Arc::new(registry))
        .realize(&manifest)
        .expect("realize");
    let bus = platform.buses().mem_buses.get("sys-bus").expect("sys-bus");

    // Queue and A||B input live in DRAM; C is written back through the bus
    // injected into the NPU during realize().
    write_bytes(bus, INPUT_BASE, &[1, 2, 3, 4, 5, 6, 7, 8]);
    let descriptor = Descriptor {
        opcode: opcode::GEMM_INT8,
        input_addr: INPUT_BASE,
        input_len: 8,
        output_addr: OUTPUT_BASE,
        output_len: 16,
        m: 2,
        n: 2,
        k: 2,
        dtype: dtype::INT8,
        ..Descriptor::default()
    };
    write_bytes(bus, QUEUE_BASE, &descriptor.encode());

    bus.write(
        NPU_BASE + REG_QUEUE_BASE_LO,
        MemAccessSize::U32,
        QUEUE_BASE,
        0,
    )
    .expect("queue base lo");
    bus.write(NPU_BASE + REG_QUEUE_BASE_HI, MemAccessSize::U32, 0, 0)
        .expect("queue base hi");
    bus.write(NPU_BASE + REG_QUEUE_SIZE, MemAccessSize::U32, 16, 0)
        .expect("queue size");
    bus.write(NPU_BASE + REG_CONTROL, MemAccessSize::U32, 1, 0)
        .expect("enable");
    bus.write(
        NPU_BASE + REG_IRQ_ENABLE,
        MemAccessSize::U32,
        u64::from(IRQ_DONE),
        0,
    )
    .expect("irq enable");
    bus.write(NPU_BASE + REG_QUEUE_TAIL, MemAccessSize::U32, 1, 0)
        .expect("tail");
    bus.write(NPU_BASE + REG_DOORBELL, MemAccessSize::U32, 1, 0)
        .expect("doorbell");

    let head = bus
        .read(NPU_BASE + REG_QUEUE_HEAD, MemAccessSize::U32, 0)
        .expect("head");
    assert_eq!(head, 1);

    let expected = [19u32, 22, 43, 50];
    for (index, value) in expected.iter().enumerate() {
        let actual = bus
            .read(OUTPUT_BASE + index as u64 * 4, MemAccessSize::U32, 0)
            .expect("C");
        assert_eq!(actual as u32, *value, "C[{index}]");
    }
}
