use crate::{Fdt, FdtError, Node, Property, PropertyKind, Result};

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

const HEADER_SIZE: usize = 40;
const MAX_DEPTH: usize = 64;

pub fn parse(data: &[u8]) -> Result<Fdt> {
    if data.len() < HEADER_SIZE {
        return Err(FdtError::invalid("truncated header"));
    }

    let magic = be32(data, 0)?;
    if magic != FDT_MAGIC {
        return Err(FdtError::invalid(format!("bad magic 0x{magic:08x}")));
    }
    let totalsize = be32(data, 4)? as usize;
    if totalsize < HEADER_SIZE || totalsize > data.len() {
        return Err(FdtError::invalid(format!(
            "bad totalsize {totalsize} (file is {} bytes)",
            data.len()
        )));
    }
    let version = be32(data, 20)?;
    if version < 16 {
        return Err(FdtError::invalid(format!(
            "unsupported FDT version {version}"
        )));
    }

    let off_struct = be32(data, 8)? as usize;
    let off_strings = be32(data, 12)? as usize;
    if off_struct >= totalsize || off_strings > totalsize {
        return Err(FdtError::invalid("header offsets out of range"));
    }

    let mut pos = off_struct;
    let root = parse_node(data, &mut pos, off_strings, totalsize, 0)?;

    loop {
        let token = read_token(data, &mut pos, totalsize)?;
        match token {
            FDT_NOP => {}
            FDT_END => break,
            other => {
                return Err(FdtError::invalid(format!(
                    "unexpected token 0x{other:x} after root node"
                )))
            }
        }
    }

    Ok(Fdt { root })
}

fn parse_node(
    data: &[u8],
    pos: &mut usize,
    off_strings: usize,
    totalsize: usize,
    depth: usize,
) -> Result<Node> {
    if depth > MAX_DEPTH {
        return Err(FdtError::invalid("node nesting is too deep"));
    }
    let token = read_token(data, pos, totalsize)?;
    if token != FDT_BEGIN_NODE {
        return Err(FdtError::invalid(format!(
            "expected FDT_BEGIN_NODE, got 0x{token:x}"
        )));
    }
    let name = read_node_name(data, pos, totalsize)?;
    parse_node_body(name, data, pos, off_strings, totalsize, depth)
}

fn parse_node_body(
    name: String,
    data: &[u8],
    pos: &mut usize,
    off_strings: usize,
    totalsize: usize,
    depth: usize,
) -> Result<Node> {
    if depth > MAX_DEPTH {
        return Err(FdtError::invalid("node nesting is too deep"));
    }
    let mut node = Node::new(name);
    loop {
        let token = read_token(data, pos, totalsize)?;
        match token {
            FDT_BEGIN_NODE => {
                let child_name = read_node_name(data, pos, totalsize)?;
                let child =
                    parse_node_body(child_name, data, pos, off_strings, totalsize, depth + 1)?;
                node.add_child(child);
            }
            FDT_PROP => {
                let len = be32(data, *pos)? as usize;
                *pos += 4;
                let nameoff = be32(data, *pos)? as usize;
                *pos += 4;
                let end = pos
                    .checked_add(len)
                    .ok_or_else(|| FdtError::invalid("property length overflow"))?;
                if end > totalsize {
                    return Err(FdtError::invalid("property value exceeds DTB"));
                }
                let value = data[*pos..end].to_vec();
                *pos = align4(end);
                let name_start = off_strings
                    .checked_add(nameoff)
                    .ok_or_else(|| FdtError::invalid("property name offset overflow"))?;
                if name_start >= totalsize {
                    return Err(FdtError::invalid("property name offset out of range"));
                }
                let name = cstr_at(data, name_start, totalsize)?;
                node.properties
                    .push(Property::new(name, value, PropertyKind::Unknown));
            }
            FDT_END_NODE => return Ok(node),
            FDT_NOP => {}
            FDT_END => return Err(FdtError::invalid("FDT_END before the end of the node tree")),
            other => {
                return Err(FdtError::invalid(format!(
                    "unexpected token 0x{other:x} inside a node"
                )))
            }
        }
    }
}

fn read_token(data: &[u8], pos: &mut usize, limit: usize) -> Result<u32> {
    let end = pos
        .checked_add(4)
        .ok_or_else(|| FdtError::invalid("structure offset overflow"))?;
    if end > limit {
        return Err(FdtError::invalid("truncated structure block"));
    }
    let token = be32(data, *pos)?;
    *pos = end;
    Ok(token)
}

fn read_node_name(data: &[u8], pos: &mut usize, limit: usize) -> Result<String> {
    let name = cstr_at(data, *pos, limit)?;
    let end = pos
        .checked_add(name.len())
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| FdtError::invalid("node name offset overflow"))?;
    *pos = align4(end);
    Ok(name)
}

fn cstr_at(data: &[u8], start: usize, limit: usize) -> Result<String> {
    let end_limit = limit.min(data.len());
    if start >= end_limit {
        return Err(FdtError::invalid(format!(
            "string offset {start} out of range"
        )));
    }
    let len = data[start..end_limit]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| FdtError::invalid(format!("unterminated string at offset {start}")))?;
    Ok(String::from_utf8_lossy(&data[start..start + len]).into_owned())
}

fn be32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| FdtError::invalid(format!("truncated at offset {offset}")))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}
