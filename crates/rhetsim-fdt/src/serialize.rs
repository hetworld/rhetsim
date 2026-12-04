use crate::{Fdt, FdtError, Node, Result};
use std::collections::HashMap;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

const HEADER_SIZE: usize = 40;
const MEM_RSVMAP_SIZE: usize = 16;

pub fn to_bytes(fdt: &Fdt) -> Result<Vec<u8>> {
    let mut names = Vec::new();
    collect_names(&fdt.root, &mut names);

    let mut strings = Vec::new();
    let mut offsets = HashMap::new();
    for name in &names {
        let offset = u32::try_from(strings.len())
            .map_err(|_| FdtError::invalid("strings block exceeds 4 GiB"))?;
        offsets.insert(name.clone(), offset);
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
    }

    let mut structure = Vec::new();
    emit_node(&fdt.root, &mut structure, &offsets)?;
    push_be32(&mut structure, FDT_END);

    let structure_len = u32::try_from(structure.len())
        .map_err(|_| FdtError::invalid("structure block exceeds 4 GiB"))?;
    let strings_len = u32::try_from(strings.len())
        .map_err(|_| FdtError::invalid("strings block exceeds 4 GiB"))?;

    let off_mem_rsvmap = HEADER_SIZE as u32;
    let off_struct = off_mem_rsvmap + MEM_RSVMAP_SIZE as u32;
    let off_strings = off_struct
        .checked_add(structure_len)
        .ok_or_else(|| FdtError::invalid("structure offset overflow"))?;
    let totalsize = align4(
        (off_strings as usize)
            .checked_add(strings.len())
            .ok_or_else(|| FdtError::invalid("DTB size overflow"))?,
    );
    let totalsize = u32::try_from(totalsize).map_err(|_| FdtError::invalid("DTB exceeds 4 GiB"))?;

    let mut out = Vec::with_capacity(totalsize as usize);
    push_be32(&mut out, FDT_MAGIC);
    push_be32(&mut out, totalsize);
    push_be32(&mut out, off_struct);
    push_be32(&mut out, off_strings);
    push_be32(&mut out, off_mem_rsvmap);
    push_be32(&mut out, 17);
    push_be32(&mut out, 16);
    push_be32(&mut out, 0);
    push_be32(&mut out, strings_len);
    push_be32(&mut out, structure_len);
    debug_assert_eq!(out.len(), HEADER_SIZE);

    out.extend_from_slice(&[0u8; MEM_RSVMAP_SIZE]);
    out.extend_from_slice(&structure);
    out.extend_from_slice(&strings);
    pad4(&mut out);
    debug_assert_eq!(out.len(), totalsize as usize);
    Ok(out)
}

fn collect_names(node: &Node, names: &mut Vec<String>) {
    for property in &node.properties {
        if !names.iter().any(|name| name == &property.name) {
            names.push(property.name.clone());
        }
    }
    for child in &node.children {
        collect_names(child, names);
    }
}

fn emit_node(node: &Node, out: &mut Vec<u8>, offsets: &HashMap<String, u32>) -> Result<()> {
    push_be32(out, FDT_BEGIN_NODE);
    out.extend_from_slice(node.name.as_bytes());
    out.push(0);
    pad4(out);

    for property in &node.properties {
        if property.name.is_empty() {
            return Err(FdtError::invalid("empty property name"));
        }
        let value_len = u32::try_from(property.value.len())
            .map_err(|_| FdtError::invalid("property value exceeds 4 GiB"))?;
        let name_offset = offsets
            .get(&property.name)
            .copied()
            .ok_or_else(|| FdtError::invalid("property name was not collected"))?;
        push_be32(out, FDT_PROP);
        push_be32(out, value_len);
        push_be32(out, name_offset);
        out.extend_from_slice(&property.value);
        pad4(out);
    }

    for child in &node.children {
        emit_node(child, out, offsets)?;
    }
    push_be32(out, FDT_END_NODE);
    Ok(())
}

fn push_be32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}
