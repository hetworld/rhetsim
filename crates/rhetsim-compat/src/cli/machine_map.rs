//! machine_map — -machine 名 → 基础 Manifest 模板

use std::collections::HashMap;

pub fn builtin_machines() -> HashMap<String, &'static str> {
    let mut m = HashMap::new();
    m.insert(
        "arm-riscv-gpgpu".to_string(),
        "platforms/reference/hetero/arm-riscv-gpgpu/machine.toml",
    );
    m
}
