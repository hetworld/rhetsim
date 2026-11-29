//! Device tree helpers for manifest validation.
//!
//! The generic FDT parser/serializer lives in `rhetsim-fdt`; this module keeps
//! the manifest-facing helper that reads `riscv,isa` from `/cpus`.

use rhetsim_fdt::Fdt;
use std::path::Path;

pub use rhetsim_fdt::{ChosenPatch, FdtError, Node, Property, PropertyKind};

/// Collect the `riscv,isa` string(s) advertised by every CPU node.
///
/// Returns one entry per CPU. An empty vector means the DTB has no CPU ISA
/// property (an old or non-RISC-V tree).
pub fn read_cpu_isa(data: &[u8]) -> Result<Vec<String>, String> {
    let fdt = Fdt::parse(data).map_err(|error| error.to_string())?;
    let cpus = fdt
        .find("/cpus")
        .ok_or_else(|| "DTB has no /cpus node".to_string())?;

    let mut values = Vec::new();
    for cpu in &cpus.children {
        if !cpu.name.starts_with("cpu") {
            continue;
        }
        let Some(property) = cpu.property("riscv,isa") else {
            continue;
        };
        if let Some(isa) = property.as_str() {
            values.push(isa.to_string());
        } else if let Some(isa_list) = property.as_strings() {
            values.extend(isa_list.into_iter().map(str::to_string));
        }
    }
    Ok(values)
}

pub fn read_cpu_isa_file(path: &Path) -> Result<Vec<String>, String> {
    let data = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    read_cpu_isa(&data).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn reference_dtb(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../platforms/reference/server")
            .join(name)
    }

    #[test]
    fn reads_isa_from_reference_dtbs() {
        for (name, prefix) in [
            ("riscv-virt.dtb", "rv64imac"),
            ("riscv-virt-u74.dtb", "rv64imafdc_"),
            ("riscv-virt-c908.dtb", "rv64imafdc_"),
            ("riscv-virt-advanced.dtb", "rv64imafdc_"),
        ] {
            let isa = read_cpu_isa_file(&reference_dtb(name)).expect(name);
            assert_eq!(isa.len(), 2, "{name} should describe two CPUs");
            assert!(isa[0].starts_with(prefix), "{name}: {}", isa[0]);
            assert_eq!(isa[0], isa[1], "{name} harts should agree");
        }
    }

    #[test]
    fn rejects_non_dtb_data() {
        let err = read_cpu_isa(&[0x55u8; 64]).unwrap_err();
        assert!(err.contains("bad magic"), "{err}");
    }
}
