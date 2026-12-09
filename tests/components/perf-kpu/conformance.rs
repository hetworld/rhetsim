//! CK conformance suite for the K230 KPU model family.

use rhetsim_accel_kpu::{
    isa, MMIO_SIZE, REG_CTRL, REG_END_PC, REG_START_PC, REG_STATUS, STATUS_WORK_SHIFT, WORK_IDLE,
};
use rhetsim_component::prelude::MemAccessSize;
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component_test::{Conformance, TestPlatform, DUT_BASE};
use rhetsim_perf_kpu::kpu_class;

const PROGRAM_OFFSET: u64 = 0x100;
const PROGRAM_ADDR: u64 = 0x8000_0000 + PROGRAM_OFFSET;

fn run_program(level: FidelityLevel, platform: &TestPlatform) -> Result<(), String> {
    let mut program =
        isa::encode("ADDI", &[("rd", 1), ("rs", 0), ("imm", 42)]).ok_or("encode ADDI")?;
    program.extend(isa::encode("END", &[("rs", 0)]).ok_or("encode END")?);
    while program.len() % 4 != 0 {
        program.push(0);
    }
    let ram = platform.ram().ok_or("test RAM missing")?;
    for (index, bytes) in program.chunks(4).enumerate() {
        let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        ram.write_u32(PROGRAM_OFFSET + (index as u64) * 4, word);
    }
    let end = PROGRAM_ADDR + program.len() as u64 - 4;
    platform
        .mmio_write(REG_START_PC, MemAccessSize::U32, PROGRAM_ADDR)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_END_PC, MemAccessSize::U32, end)
        .map_err(|error| error.to_string())?;
    platform
        .mmio_write(REG_CTRL, MemAccessSize::U64, 0x0000_0009_0000_0009)
        .map_err(|error| error.to_string())?;

    let model = kpu_class()
        .map_err(|error| error.to_string())?
        .model_for(level)
        .cloned()
        .ok_or_else(|| format!("no model for {}", level.name()))?;
    if model.guarantees.deferred_completion {
        while platform
            .advance_to_next_event()
            .map_err(|error| error.to_string())?
            .is_some()
        {}
    }
    let status = platform
        .mmio_read(REG_STATUS, MemAccessSize::U64)
        .map_err(|error| error.to_string())?;
    if (status >> STATUS_WORK_SHIFT) & 3 != WORK_IDLE {
        return Err(format!("KPU still running after the workload: {status:#x}"));
    }
    Ok(())
}

#[test]
fn kpu_conformance() {
    Conformance::new(kpu_class().expect("KPU class"))
        .config(serde_json::json!({ "base": DUT_BASE, "initiator_id": 0 }))
        .case("register_roundtrip", |platform| {
            if MMIO_SIZE == 0 {
                return Err("MMIO window is empty".to_string());
            }
            platform
                .mmio_write(REG_START_PC, MemAccessSize::U32, 0x1234)
                .map_err(|error| error.to_string())?;
            let value = platform
                .mmio_read(REG_START_PC, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if value != 0x1234 {
                return Err(format!("START_PC read back {value:#x}"));
            }
            Ok(())
        })
        .cross_model("run_program_across_models", run_program)
        .run()
        .assert_ok();
}
