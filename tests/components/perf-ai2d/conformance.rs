//! CK conformance suite for the K230 AI2D model family.

use rhetsim_accel_ai2d::REG_CALC_ENABLE_WORD;
use rhetsim_component::prelude::MemAccessSize;
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component_test::{Conformance, TestPlatform, DUT_BASE};
use rhetsim_perf_ai2d::ai2d_class;

fn valid_words() -> [u32; 36] {
    let mut w = [0u32; 36];
    w[0] = 0x1000;
    w[1] = 0x1010;
    w[2] = 0x1020;
    w[3] = 0x1030;
    w[4] = 0x2000;
    w[5] = 0x2004;
    w[6] = 0x2008;
    w[7] = 0x200c;
    w[8] = 4 | (4 << 16);
    w[10] = 2 | (2 << 16);
    w[12] = 2048.0f32.to_bits();
    w[15] = 2048.0f32.to_bits();
    w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
    w[31] = 2 | (2 << 16);
    w[34] = 0;
    w[35] = 0x8000_0000;
    w
}

fn run_tile(level: FidelityLevel, platform: &TestPlatform) -> Result<(), String> {
    for (index, word) in valid_words().iter().enumerate() {
        platform
            .mmio_write(index as u64 * 4, MemAccessSize::U32, u64::from(*word))
            .map_err(|error| error.to_string())?;
    }
    let model = ai2d_class()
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
    let intr = platform
        .mmio_read(0x90, MemAccessSize::U16)
        .map_err(|error| error.to_string())?;
    if intr != 0 {
        return Err(format!("AI2D reported interrupt status {intr}"));
    }
    Ok(())
}

#[test]
fn ai2d_conformance() {
    Conformance::new(ai2d_class().expect("AI2D class"))
        .config(serde_json::json!({ "base": DUT_BASE, "initiator_id": 0 }))
        .case("register_window", |platform| {
            platform
                .mmio_write(0x00, MemAccessSize::U32, 0x1234_5678)
                .map_err(|error| error.to_string())?;
            let value = platform
                .mmio_read(0x00, MemAccessSize::U32)
                .map_err(|error| error.to_string())?;
            if value != 0x1234_5678 {
                return Err(format!("window read back {value:#x}"));
            }
            if REG_CALC_ENABLE_WORD != 0x8C {
                return Err("unexpected trigger offset".to_string());
            }
            Ok(())
        })
        .cross_model("run_tile_across_models", run_tile)
        .run()
        .assert_ok();
}
