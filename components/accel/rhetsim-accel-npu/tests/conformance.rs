//! CK conformance suite for the NPU.

use rhetsim_accel_npu::desc::{completion, dtype, opcode, Descriptor, ABI_VERSION};
use rhetsim_accel_npu::{
    npu_class, IRQ_QUEUE_EMPTY, REG_CONTROL, REG_DOORBELL, REG_IRQ_ENABLE, REG_QUEUE_BASE_HI,
    REG_QUEUE_BASE_LO, REG_QUEUE_HEAD, REG_QUEUE_SIZE, REG_QUEUE_TAIL, REG_VERSION,
};
use rhetsim_component::prelude::MemAccessSize;
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component_test::{Conformance, TestPlatform, RAM_BASE};

/// Run one 2x2x2 INT8 GEMM at every model fidelity.
fn run_gemm(_level: FidelityLevel, platform: &TestPlatform) -> Result<(), String> {
    let descriptor = Descriptor {
        opcode: opcode::GEMM_INT8,
        input_addr: RAM_BASE + 0x1000,
        input_len: 8,
        output_addr: RAM_BASE + 0x2000,
        output_len: 16,
        m: 2,
        n: 2,
        k: 2,
        dtype: dtype::INT8,
        ..Descriptor::default()
    };
    let ram = platform.ram().ok_or("test RAM missing")?;
    for (index, bytes) in descriptor.encode().chunks(4).enumerate() {
        let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        ram.write_u32((index as u64) * 4, word);
    }
    platform
        .mmio_write(REG_CONTROL, MemAccessSize::U32, 1)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(
            REG_QUEUE_BASE_LO,
            MemAccessSize::U32,
            RAM_BASE & 0xFFFF_FFFF,
        )
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_QUEUE_BASE_HI, MemAccessSize::U32, RAM_BASE >> 32)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_QUEUE_SIZE, MemAccessSize::U32, 16)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_QUEUE_TAIL, MemAccessSize::U32, 1)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_DOORBELL, MemAccessSize::U32, 1)
        .map_err(|error| error.to_string())?;
    let status = ram.read_u32(0x3C);
    if status != completion::DONE {
        return Err(format!("descriptor completion {status:#x}"));
    }
    Ok(())
}

#[test]
fn npu_conformance() {
    Conformance::new(npu_class().expect("NPU class"))
        .config(serde_json::json!({}))
        .case("mmio_identity", |platform| {
            let version = platform
                .mmio_read(REG_VERSION, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if version != u64::from(ABI_VERSION) {
                return Err(format!("VERSION read {version:#x}"));
            }
            Ok(())
        })
        .case("dma_nop_descriptor", |platform| {
            platform
                .mmio_write(REG_CONTROL, MemAccessSize::U32, 1)
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(
                    REG_QUEUE_BASE_LO,
                    MemAccessSize::U32,
                    RAM_BASE & 0xFFFF_FFFF,
                )
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(REG_QUEUE_BASE_HI, MemAccessSize::U32, RAM_BASE >> 32)
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(REG_QUEUE_SIZE, MemAccessSize::U32, 16)
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(REG_QUEUE_TAIL, MemAccessSize::U32, 1)
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(REG_DOORBELL, MemAccessSize::U32, 1)
                .map_err(|error| error.to_string())?;
            let ram = platform.ram().ok_or("test RAM missing")?;
            let status = ram.read_u32(0x3C);
            if status != completion::DONE {
                return Err(format!("descriptor completion {status:#x}"));
            }
            let head = platform
                .mmio_read(REG_QUEUE_HEAD, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if head != 1 {
                return Err(format!("queue head {head}, expected 1"));
            }
            Ok(())
        })
        .case("irq_queue_empty", |platform| {
            platform
                .mmio_write(
                    REG_IRQ_ENABLE,
                    MemAccessSize::U32,
                    u64::from(IRQ_QUEUE_EMPTY),
                )
                .map_err(|error| error.to_string())?;
            platform
                .mmio_write(REG_DOORBELL, MemAccessSize::U32, 1)
                .map_err(|error| error.to_string())?;
            let irq = platform.irq().ok_or("IRQ recorder missing")?;
            if !irq.is_asserted() {
                return Err("NPU queue-empty IRQ was not asserted".to_string());
            }
            Ok(())
        })
        .cross_model("gemm_across_models", run_gemm)
        .run()
        .assert_ok();
}
