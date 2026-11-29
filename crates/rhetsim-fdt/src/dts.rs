use crate::{Fdt, Node, Property, PropertyKind};
use std::fmt::Write;

pub fn to_dts(fdt: &Fdt) -> String {
    let mut out = String::from("/dts-v1/;\n\n");
    print_node(&fdt.root, 0, true, &mut out);
    out
}

fn print_node(node: &Node, indent: usize, root: bool, out: &mut String) {
    let pad = "    ".repeat(indent);
    if root {
        out.push_str("/ {\n");
    } else {
        let _ = writeln!(out, "{pad}{} {{", node.name);
    }

    let property_pad = "    ".repeat(indent + 1);
    for property in &node.properties {
        let _ = writeln!(out, "{property_pad}{};", format_property(property));
    }
    for child in &node.children {
        print_node(child, indent + 1, false, out);
    }

    let _ = writeln!(out, "{pad}}};");
}

fn format_property(property: &Property) -> String {
    let kind = match property.kind {
        PropertyKind::Unknown => guess_kind(&property.name, &property.value),
        kind => kind,
    };
    match kind {
        PropertyKind::Empty => property.name.clone(),
        PropertyKind::Cells => {
            format!("{} = {}", property.name, format_cells(&property.value))
        }
        PropertyKind::Strings => {
            format!("{} = {}", property.name, format_strings(&property.value))
        }
        PropertyKind::Bytes | PropertyKind::Unknown => {
            format!("{} = {}", property.name, format_bytes(&property.value))
        }
    }
}

fn format_cells(value: &[u8]) -> String {
    let cells: Vec<String> = value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| format!("0x{:x}", u32::from_be_bytes(*chunk)))
        .collect();
    format!("<{}>", cells.join(" "))
}

fn format_strings(value: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, &byte) in value.iter().enumerate() {
        if byte == 0 {
            parts.push(quote(&String::from_utf8_lossy(&value[start..index])));
            start = index + 1;
        }
    }
    if start < value.len() {
        parts.push(quote(&String::from_utf8_lossy(&value[start..])));
    }
    parts.join(", ")
}

fn quote(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn format_bytes(value: &[u8]) -> String {
    let bytes: Vec<String> = value.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("[{}]", bytes.join(" "))
}

fn guess_kind(name: &str, value: &[u8]) -> PropertyKind {
    if value.is_empty() {
        return PropertyKind::Empty;
    }
    if is_cell_name(name) && value.len().is_multiple_of(4) {
        return PropertyKind::Cells;
    }
    if is_string_name(name) && is_string_list(value) {
        return PropertyKind::Strings;
    }
    if is_string_list(value) {
        return PropertyKind::Strings;
    }
    if value.len().is_multiple_of(4) {
        return PropertyKind::Cells;
    }
    PropertyKind::Bytes
}

fn is_cell_name(name: &str) -> bool {
    matches!(
        name,
        "reg"
            | "#address-cells"
            | "#size-cells"
            | "#interrupt-cells"
            | "interrupt-parent"
            | "interrupts"
            | "interrupts-extended"
            | "phandle"
            | "linux,phandle"
            | "riscv,ndev"
            | "clock-frequency"
            | "timebase-frequency"
            | "reg-shift"
            | "reg-io-width"
            | "linux,initrd-start"
            | "linux,initrd-end"
    )
}

fn is_string_name(name: &str) -> bool {
    matches!(
        name,
        "compatible"
            | "model"
            | "status"
            | "device_type"
            | "riscv,isa"
            | "riscv,isa-base"
            | "stdout-path"
            | "bootargs"
            | "mmu-type"
            | "method"
    )
}

fn is_string_list(value: &[u8]) -> bool {
    value.last() == Some(&0)
        && value
            .iter()
            .all(|&byte| byte == 0 || (0x20..=0x7e).contains(&byte))
        && value.iter().any(|&byte| byte != 0)
}
