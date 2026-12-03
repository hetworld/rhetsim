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

/// Count the CPU nodes under `/cpus`.
///
/// A node counts when its `device_type` is `"cpu"`. Trees without that
/// property fall back to children named `cpu@...`; `cpu-map` and other
/// non-CPU children are never counted.
pub fn count_cpu_nodes(fdt: &Fdt) -> usize {
    let Some(cpus) = fdt.find("/cpus") else {
        return 0;
    };
    let typed = cpus
        .children
        .iter()
        .filter(|node| node.string("device_type") == Some("cpu"))
        .count();
    if typed > 0 {
        return typed;
    }
    cpus.children
        .iter()
        .filter(|node| node.name.starts_with("cpu@"))
        .count()
}

pub fn count_cpu_nodes_bytes(data: &[u8]) -> Result<usize, String> {
    let fdt = Fdt::parse(data).map_err(|error| error.to_string())?;
    Ok(count_cpu_nodes(&fdt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn reference_dtb(machine: &str, name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../platforms/reference")
            .join(machine)
            .join("soc")
            .join(name)
    }

    #[test]
    fn reads_isa_from_reference_dtbs() {
        for (machine, name, prefix) in [
            ("embedded/riscv-virt", "riscv-virt.dtb", "rv64imac"),
            ("embedded/visionfive2", "riscv-virt-u74.dtb", "rv64imafdc_"),
            ("embedded/k230", "riscv-virt-c908-full.dtb", "rv64imafdc_"),
            (
                "server/riscv-virt-advanced",
                "riscv-virt-advanced.dtb",
                "rv64imafdc_",
            ),
        ] {
            let isa = read_cpu_isa_file(&reference_dtb(machine, name)).expect(name);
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

    #[test]
    fn counts_reference_dtb_cpus() {
        for (machine, name) in [
            ("embedded/riscv-virt", "riscv-virt.dtb"),
            ("embedded/visionfive2", "riscv-virt-u74.dtb"),
            ("embedded/k230", "riscv-virt-c908-full.dtb"),
            ("server/riscv-virt-advanced", "riscv-virt-advanced.dtb"),
        ] {
            let count = count_cpu_nodes_bytes(
                &std::fs::read(reference_dtb(machine, name)).expect("read reference DTB"),
            )
            .expect(name);
            assert_eq!(count, 2, "{name} should describe two CPUs");
        }
    }

    #[test]
    fn counts_device_type_cpus_and_ignores_cpu_map() {
        let mut root = Node::new("");
        let mut cpus = Node::new("cpus");
        for index in 0..4 {
            let mut cpu = Node::new(format!("cpu@{index}"));
            cpu.set_property(Property::string("device_type", "cpu"));
            cpus.add_child(cpu);
        }
        cpus.add_child(Node::new("cpu-map"));
        root.add_child(cpus);
        let fdt = Fdt { root };
        assert_eq!(count_cpu_nodes(&fdt), 4);
    }

    #[test]
    fn falls_back_to_cpu_node_names() {
        let mut root = Node::new("");
        let mut cpus = Node::new("cpus");
        cpus.add_child(Node::new("cpu@0"));
        cpus.add_child(Node::new("cpu@1"));
        cpus.add_child(Node::new("cpu-map"));
        root.add_child(cpus);
        let fdt = Fdt { root };
        assert_eq!(count_cpu_nodes(&fdt), 2);
    }

    #[test]
    fn missing_cpus_counts_zero() {
        let fdt = Fdt {
            root: Node::new(""),
        };
        assert_eq!(count_cpu_nodes(&fdt), 0);
    }
}
