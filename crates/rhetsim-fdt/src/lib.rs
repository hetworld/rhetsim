//! Flattened device tree (FDT/DTB) reader, writer and `/chosen` patcher.
//!
//! The simulator needs three things from device trees: read the CPU ISA for
//! manifest validation, generate a DTB from a platform manifest, and patch a
//! supplied DTB with the initrd range and bootargs. This crate keeps those
//! operations on one lossless in-memory tree so external DTBs survive a
//! read/modify/write cycle unchanged apart from the patched properties.

mod dts;
mod parse;
mod serialize;

pub use dts::to_dts;
pub use parse::parse;
pub use serialize::to_bytes;

use std::fmt;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum FdtError {
    #[error("invalid FDT: {0}")]
    Invalid(String),
}

impl FdtError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

pub type Result<T> = std::result::Result<T, FdtError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fdt {
    pub root: Node,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub properties: Vec<Property>,
    pub children: Vec<Node>,
}

impl Node {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            properties: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn property(&self, name: &str) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.name == name)
    }

    pub fn property_mut(&mut self, name: &str) -> Option<&mut Property> {
        self.properties
            .iter_mut()
            .find(|property| property.name == name)
    }

    pub fn set_property(&mut self, property: Property) {
        if let Some(existing) = self.property_mut(&property.name) {
            *existing = property;
        } else {
            self.properties.push(property);
        }
    }

    pub fn remove_property(&mut self, name: &str) -> Option<Property> {
        let index = self
            .properties
            .iter()
            .position(|property| property.name == name)?;
        Some(self.properties.remove(index))
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Node> {
        self.children.iter_mut().find(|child| child.name == name)
    }

    pub fn add_child(&mut self, child: Node) {
        self.children.push(child);
    }

    pub fn ensure_child(&mut self, name: &str) -> &mut Node {
        if self.child(name).is_none() {
            self.children.push(Node::new(name));
        }
        self.children
            .iter_mut()
            .find(|child| child.name == name)
            .expect("child was just inserted")
    }

    pub fn string(&self, name: &str) -> Option<&str> {
        self.property(name)?.as_str()
    }

    pub fn cells(&self, name: &str) -> Option<Vec<u32>> {
        self.property(name)?.as_cells()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    pub name: String,
    pub value: Vec<u8>,
    /// Authoring hint used by the DTS printer. Parsed properties keep
    /// [`PropertyKind::Unknown`] and are formatted heuristically.
    pub kind: PropertyKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyKind {
    Unknown,
    Empty,
    Cells,
    Strings,
    Bytes,
}

impl Property {
    pub fn new(name: impl Into<String>, value: Vec<u8>, kind: PropertyKind) -> Self {
        Self {
            name: name.into(),
            value,
            kind,
        }
    }

    pub fn empty(name: impl Into<String>) -> Self {
        Self::new(name, Vec::new(), PropertyKind::Empty)
    }

    pub fn cells(name: impl Into<String>, values: &[u32]) -> Self {
        let mut value = Vec::with_capacity(values.len() * 4);
        for cell in values {
            value.extend_from_slice(&cell.to_be_bytes());
        }
        Self::new(name, value, PropertyKind::Cells)
    }

    pub fn string(name: impl Into<String>, value: &str) -> Self {
        Self::new(name, string_bytes(&[value]), PropertyKind::Strings)
    }

    pub fn strings(name: impl Into<String>, values: &[&str]) -> Self {
        Self::new(name, string_bytes(values), PropertyKind::Strings)
    }

    pub fn bytes(name: impl Into<String>, value: Vec<u8>) -> Self {
        Self::new(name, value, PropertyKind::Bytes)
    }

    pub fn as_cells(&self) -> Option<Vec<u32>> {
        if !self.value.len().is_multiple_of(4) {
            return None;
        }
        Some(
            self.value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| u32::from_be_bytes(*chunk))
                .collect(),
        )
    }

    pub fn as_strings(&self) -> Option<Vec<&str>> {
        if self.value.is_empty() || self.value.last() != Some(&0) {
            return None;
        }
        let mut values = Vec::new();
        let mut start = 0;
        for (index, &byte) in self.value.iter().enumerate() {
            if byte == 0 {
                let value = std::str::from_utf8(&self.value[start..index]).ok()?;
                if !value.is_empty() {
                    values.push(value);
                }
                start = index + 1;
            }
        }
        if start != self.value.len() || values.is_empty() {
            return None;
        }
        Some(values)
    }

    pub fn as_str(&self) -> Option<&str> {
        let value = self.value.strip_suffix(&[0])?;
        if value.contains(&0) {
            return None;
        }
        std::str::from_utf8(value).ok()
    }
}

fn string_bytes(values: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in values {
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
    }
    bytes
}

impl Fdt {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        parse(bytes)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        to_bytes(self)
    }

    pub fn to_dts(&self) -> String {
        to_dts(self)
    }

    pub fn find(&self, path: &str) -> Option<&Node> {
        find_in(&self.root, path)
    }

    pub fn find_mut(&mut self, path: &str) -> Option<&mut Node> {
        find_in_mut(&mut self.root, path)
    }

    /// Update `/chosen` with the boot arguments and initrd range. The root
    /// `#address-cells` decides how many cells the initrd properties use.
    pub fn patch_chosen(&mut self, patch: &ChosenPatch) -> Result<()> {
        let address_cells = self
            .root
            .cells("#address-cells")
            .and_then(|cells| cells.first().copied())
            .unwrap_or(2) as usize;
        let chosen = self.root.ensure_child("chosen");
        if let Some(bootargs) = &patch.bootargs {
            chosen.set_property(Property::string("bootargs", bootargs));
        }
        if let Some((start, end)) = patch.initrd {
            chosen.set_property(Property::cells(
                "linux,initrd-start",
                &encode_cells(start, address_cells)?,
            ));
            chosen.set_property(Property::cells(
                "linux,initrd-end",
                &encode_cells(end, address_cells)?,
            ));
        }
        Ok(())
    }
}

/// Patch `/chosen` in a serialized DTB.
pub fn patch_chosen_bytes(data: &[u8], patch: &ChosenPatch) -> Result<Vec<u8>> {
    let mut fdt = Fdt::parse(data)?;
    fdt.patch_chosen(patch)?;
    fdt.to_bytes()
}

#[derive(Debug, Clone, Default)]
pub struct ChosenPatch {
    pub bootargs: Option<String>,
    pub initrd: Option<(u64, u64)>,
}

fn encode_cells(value: u64, cells: usize) -> Result<Vec<u32>> {
    match cells {
        1 if value <= u32::MAX as u64 => Ok(vec![value as u32]),
        1 => Err(FdtError::invalid(format!(
            "value 0x{value:x} does not fit one address cell"
        ))),
        2 => Ok(vec![(value >> 32) as u32, value as u32]),
        other => Err(FdtError::invalid(format!(
            "unsupported #address-cells value {other}"
        ))),
    }
}

fn path_parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn find_in<'a>(root: &'a Node, path: &str) -> Option<&'a Node> {
    let mut node = root;
    for part in path_parts(path) {
        node = node.child(part)?;
    }
    Some(node)
}

fn find_in_mut<'a>(root: &'a mut Node, path: &str) -> Option<&'a mut Node> {
    let mut node = root;
    for part in path_parts(path) {
        node = node.children.iter_mut().find(|child| child.name == part)?;
    }
    Some(node)
}

impl fmt::Display for Property {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_roundtrip() {
        let property = Property::cells("reg", &[0x8000_0000, 0x400_0000]);
        assert_eq!(property.as_cells(), Some(vec![0x8000_0000, 0x400_0000]));
    }

    #[test]
    fn strings_roundtrip() {
        let property = Property::strings("compatible", &["riscv", "riscv-virtio"]);
        assert_eq!(property.as_strings(), Some(vec!["riscv", "riscv-virtio"]));
        assert_eq!(property.as_str(), None);
    }

    #[test]
    fn patches_address_cells_one() {
        let mut fdt = Fdt {
            root: Node::new(""),
        };
        fdt.root
            .set_property(Property::cells("#address-cells", &[1]));
        fdt.root.set_property(Property::cells("#size-cells", &[1]));
        fdt.patch_chosen(&ChosenPatch {
            bootargs: Some("console=ttyS0".into()),
            initrd: Some((0x8100_0000, 0x8100_1000)),
        })
        .expect("patch");
        let chosen = fdt.find("/chosen").expect("chosen");
        assert_eq!(chosen.string("bootargs"), Some("console=ttyS0"));
        assert_eq!(chosen.cells("linux,initrd-start"), Some(vec![0x8100_0000]));
    }
}
