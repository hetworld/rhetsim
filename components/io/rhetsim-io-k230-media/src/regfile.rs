//! Small helpers for 32-bit register files with byte-lane access.

use rhetsim_core::mem::MemAccessSize;
use std::collections::HashMap;

/// Merge an access value into the 32-bit word holding `offset`.
pub fn merge(
    registers: &HashMap<u64, u32>,
    offset: u64,
    size: MemAccessSize,
    value: u64,
) -> (u64, u32) {
    let register = offset & !0x3;
    let shift = (offset & 0x3) * 8;
    let width = size as u32 * 8;
    let lane_mask: u32 = if width >= 32 {
        u32::MAX
    } else {
        ((1u64 << width) - 1) as u32
    };
    let mask = lane_mask << shift;
    let old = registers.get(&register).copied().unwrap_or(0);
    let merged = (old & !mask) | (((value as u32) & lane_mask) << shift);
    (register, merged)
}

/// Extract the lanes addressed by `offset`/`size` from a register word.
pub fn extract(word: u32, offset: u64, size: MemAccessSize) -> u64 {
    let shift = (offset & 0x3) * 8;
    let width = size as u32 * 8;
    let mask = if width >= 32 {
        u32::MAX as u64
    } else {
        (1u64 << width) - 1
    };
    (u64::from(word) >> shift) & mask
}

/// Plain "read back the last write, default zero" register file.
pub struct RegFile {
    registers: HashMap<u64, u32>,
}

impl RegFile {
    pub fn new() -> Self {
        Self {
            registers: HashMap::new(),
        }
    }

    pub fn read(&self, offset: u64, size: MemAccessSize) -> u64 {
        extract(
            self.registers.get(&(offset & !0x3)).copied().unwrap_or(0),
            offset,
            size,
        )
    }

    pub fn write(&mut self, offset: u64, size: MemAccessSize, value: u64) {
        let (register, merged) = merge(&self.registers, offset, size, value);
        self.registers.insert(register, merged);
    }

    pub fn clear(&mut self) {
        self.registers.clear();
    }
}

impl Default for RegFile {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_access_round_trips() {
        let mut registers = RegFile::new();
        registers.write(0x20, MemAccessSize::U32, 0x1234_5678);
        assert_eq!(registers.read(0x20, MemAccessSize::U32), 0x1234_5678);
    }

    #[test]
    fn byte_lanes_share_a_word() {
        let mut registers = RegFile::new();
        registers.write(0x21, MemAccessSize::U8, 0xAB);
        assert_eq!(registers.read(0x20, MemAccessSize::U32), 0x0000_AB00);
        assert_eq!(registers.read(0x21, MemAccessSize::U8), 0xAB);
    }
}
