//! Minimal flattened device tree (DTB) reader.
//!
//! Layered manifests declare the ISA of their SoC, and the machine points at
//! the board DTB that the guest boots with. The two must agree; this module
//! reads just enough of the DTB structure block to collect the `riscv,isa`
//! strings from `/cpus/cpu@*`.
//!
//! The parser deliberately ignores memory reservations, phandles and typed
//! cell values: manifest validation only needs string properties.

use std::path::Path;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

fn be_u32(data: &[u8], off: usize) -> Result<u32, String> {
    let bytes = data
        .get(off..off + 4)
        .ok_or_else(|| format!("DTB truncated at offset {off}"))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn c_str(data: &[u8], off: usize) -> Result<(&str, usize), String> {
    let tail = data
        .get(off..)
        .ok_or_else(|| format!("DTB string offset {off} out of range"))?;
    let len = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| format!("unterminated DTB string at offset {off}"))?;
    let s = std::str::from_utf8(&tail[..len])
        .map_err(|e| format!("invalid UTF-8 in DTB string at offset {off}: {e}"))?;
    Ok((s, off + len + 1))
}

fn string_list(value: &[u8]) -> Vec<String> {
    value
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .filter_map(|part| std::str::from_utf8(part).ok())
        .map(str::to_string)
        .collect()
}

fn is_cpu_node(path: &[String]) -> bool {
    // Root is the first element (empty name), so a CPU node lives at
    // "/cpus/cpu@N" and its parent is "cpus".
    path.len() >= 3
        && path[path.len() - 2] == "cpus"
        && path
            .last()
            .map(|name| name.starts_with("cpu"))
            .unwrap_or(false)
}

/// Collect the `riscv,isa` string(s) advertised by every CPU node.
///
/// Returns one entry per CPU. An empty vector means the DTB has no CPU ISA
/// property (an old or non-RISC-V tree).
pub fn read_cpu_isa(data: &[u8]) -> Result<Vec<String>, String> {
    let magic = be_u32(data, 0)?;
    if magic != FDT_MAGIC {
        return Err(format!("not a DTB (bad magic 0x{magic:08x})"));
    }
    let off_struct = be_u32(data, 8)? as usize;
    let off_strings = be_u32(data, 12)? as usize;
    if off_struct >= data.len() || off_strings >= data.len() {
        return Err("DTB header offsets are out of range".to_string());
    }

    let mut pos = off_struct;
    let mut path: Vec<String> = Vec::new();
    let mut isa = Vec::new();
    loop {
        let token_off = pos;
        let token = be_u32(data, pos)?;
        pos += 4;
        match token {
            FDT_BEGIN_NODE => {
                let (name, next) = c_str(data, pos)?;
                pos = align4(next);
                path.push(name.to_string());
            }
            FDT_END_NODE => {
                path.pop();
            }
            FDT_PROP => {
                let len = be_u32(data, pos)? as usize;
                pos += 4;
                let nameoff = be_u32(data, pos)? as usize;
                pos += 4;
                let end = pos
                    .checked_add(len)
                    .ok_or_else(|| "DTB property length overflow".to_string())?;
                let value = data
                    .get(pos..end)
                    .ok_or_else(|| format!("DTB property at offset {pos} out of range"))?;
                pos = align4(end);
                let (name, _) = c_str(data, off_strings + nameoff)?;
                if name == "riscv,isa" && is_cpu_node(&path) {
                    isa.extend(string_list(value));
                }
            }
            FDT_NOP => {}
            FDT_END => break,
            other => {
                return Err(format!(
                    "unexpected DTB token 0x{other:x} at offset {token_off}"
                ))
            }
        }
    }
    Ok(isa)
}

pub fn read_cpu_isa_file(path: &Path) -> Result<Vec<String>, String> {
    let data = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    read_cpu_isa(&data).map_err(|e| format!("{}: {e}", path.display()))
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
        let err = read_cpu_isa(b"not a device tree").unwrap_err();
        assert!(err.contains("bad magic"), "{err}");
    }
}
