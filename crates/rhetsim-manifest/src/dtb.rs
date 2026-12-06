//! Device tree helpers for manifest validation.
//!
//! The generic FDT parser/serializer lives in `rhetsim-fdt`; this module keeps
//! the manifest-facing helper that reads `riscv,isa` from `/cpus`.

pub use rhetsim_fdt::{ChosenPatch, Fdt, FdtError, Node, Property, PropertyKind};
use std::path::Path;

/// One CPU node's identity and ISA claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuIsaEntry {
    /// Hart id from `reg` when the node provides one or two cells.
    pub reg: Option<u64>,
    /// `riscv,isa` string when the node advertises one.
    pub isa: Option<String>,
}

/// Collect the `riscv,isa` string(s) advertised by every CPU node.
///
/// Returns one entry per CPU. An empty vector means the DTB has no CPU ISA
/// property (an old or non-RISC-V tree).
pub fn read_cpu_isa(data: &[u8]) -> Result<Vec<String>, String> {
    Ok(read_cpu_isa_entries(data)?
        .into_iter()
        .filter_map(|entry| entry.isa)
        .collect())
}

/// Collect one entry per CPU node with its `reg` (hart id) and `riscv,isa`.
///
/// The CPU-node predicate matches [`count_cpu_nodes`]: typed
/// `device_type = "cpu"` nodes win; otherwise children named `cpu@...` are
/// used, so `cpu-map` and other children are never included.
pub fn read_cpu_isa_entries(data: &[u8]) -> Result<Vec<CpuIsaEntry>, String> {
    let fdt = Fdt::parse(data).map_err(|error| error.to_string())?;
    let cpus = fdt
        .find("/cpus")
        .ok_or_else(|| "DTB has no /cpus node".to_string())?;

    let mut entries = Vec::new();
    for cpu in cpu_nodes(cpus) {
        let reg = match cpu.cells("reg").as_deref() {
            Some([id]) => Some(u64::from(*id)),
            Some([hi, lo]) => Some((u64::from(*hi) << 32) | u64::from(*lo)),
            _ => None,
        };
        let isa = cpu.property("riscv,isa").and_then(|property| {
            property.as_str().map(str::to_string).or_else(|| {
                property
                    .as_strings()
                    .and_then(|values| values.first().copied().map(str::to_string))
            })
        });
        entries.push(CpuIsaEntry { reg, isa });
    }
    Ok(entries)
}

/// CPU children of `/cpus`, using the typed-then-name rule.
fn cpu_nodes(cpus: &Node) -> Vec<&Node> {
    let typed: Vec<&Node> = cpus
        .children
        .iter()
        .filter(|node| node.string("device_type") == Some("cpu"))
        .collect();
    if !typed.is_empty() {
        return typed;
    }
    cpus.children
        .iter()
        .filter(|node| node.name.starts_with("cpu@"))
        .collect()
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
            ("embedded/visionfive2", "u74.dtb", "rv64imafdc_"),
            ("embedded/c908-full", "c908-full.dtb", "rv64imafdc_"),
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
    fn reads_per_hart_isa_from_canmv_k230() {
        let path = reference_dtb("embedded/canmv-k230", "k230.dtb");
        let data = std::fs::read(&path).expect("read k230.dtb");
        let entries = read_cpu_isa_entries(&data).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].reg, Some(0));
        assert_eq!(entries[0].isa.as_deref(), Some("rv64imac"));
        assert_eq!(entries[1].reg, Some(1));
        assert_eq!(entries[1].isa.as_deref(), Some("rv64imafdcv"));
    }

    #[test]
    fn entries_tolerate_missing_reg_and_isa() {
        let mut root = Node::new("");
        let mut cpus = Node::new("cpus");
        let mut first = Node::new("cpu@0");
        first.set_property(Property::string("device_type", "cpu"));
        first.set_property(Property::string("riscv,isa", "rv64imac"));
        cpus.add_child(first);
        let mut second = Node::new("cpu@1");
        second.set_property(Property::string("device_type", "cpu"));
        cpus.add_child(second);
        root.add_child(cpus);

        let bytes = Fdt { root }.to_bytes().expect("serialize");
        let entries = read_cpu_isa_entries(&bytes).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].reg, None);
        assert_eq!(entries[0].isa.as_deref(), Some("rv64imac"));
        assert_eq!(entries[1].reg, None);
        assert_eq!(entries[1].isa, None);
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
            ("embedded/visionfive2", "u74.dtb"),
            ("embedded/c908-full", "c908-full.dtb"),
            ("embedded/canmv-k230", "k230.dtb"),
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
