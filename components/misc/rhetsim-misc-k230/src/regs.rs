//! Generic K230 register-window stub.
//!
//! Several K230 blocks are declared in the device tree and probed by Linux or
//! the RT-Smart firmware but have no functional consumer in the acceptance
//! workloads (display VO, PDMA, timers, WDT, temperature sensor, PUF/RSA,
//! NOC and USB OTG). Mapping them explicitly completes the address map and
//! keeps the unmapped-MMIO trace quiet.
//!
//! By default the window reads as zero and ignores writes, which matches the
//! previous unmapped behaviour; set `readback = true` to latch writes for a
//! window whose driver needs the written value back.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::collections::HashMap;
use std::sync::Mutex;

/// A register window with no modelled behaviour.
pub struct K230Regs {
    id: UnitId,
    base: u64,
    size: u64,
    readback: bool,
    registers: Mutex<HashMap<u64, u32>>,
}

impl K230Regs {
    pub fn new(id: &str, base: u64, size: u64, readback: bool) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            size: size.max(4),
            readback,
            registers: Mutex::new(HashMap::new()),
        }
    }
}

impl Unit for K230Regs {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-misc-k230-regs"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.registers.lock().expect("k230 regs state lock").clear();
        Ok(())
    }
}

impl MemTarget for K230Regs {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        if !self.readback {
            return Ok(0);
        }
        let registers = self.registers.lock().expect("k230 regs state lock");
        let word = registers.get(&(offset & !0x3)).copied().unwrap_or(0);
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask = if width >= 32 {
            u32::MAX as u64
        } else {
            (1u64 << width) - 1
        };
        Ok((u64::from(word) >> shift) & mask)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        if !self.readback {
            return Ok(());
        }
        let mut registers = self.registers.lock().expect("k230 regs state lock");
        let register = offset & !0x3;
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask: u32 = if width >= 32 {
            u32::MAX
        } else {
            ((1u64 << width) - 1) as u32
        };
        let old = registers.get(&register).copied().unwrap_or(0);
        registers.insert(
            register,
            (old & !(mask << shift)) | (((value as u32) & mask) << shift),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_window_ignores_writes() {
        let regs = K230Regs::new("vo0", 0x9084_0000, 0x1_0000, false);
        regs.write(0x10, MemAccessSize::U32, 0xDEAD_BEEF).unwrap();
        assert_eq!(regs.read(0x10, MemAccessSize::U32).unwrap(), 0);
        assert_eq!(regs.base(), 0x9084_0000);
        assert_eq!(regs.size(), 0x1_0000);
    }

    #[test]
    fn readback_window_latches_writes() {
        let regs = K230Regs::new("adc0", 0x9140_D000, 0x1000, true);
        regs.write(0x24, MemAccessSize::U32, 0x1234_5678).unwrap();
        assert_eq!(regs.read(0x24, MemAccessSize::U32).unwrap(), 0x1234_5678);
        regs.write(0x24, MemAccessSize::U8, 0xAA).unwrap();
        assert_eq!(regs.read(0x24, MemAccessSize::U32).unwrap(), 0x1234_56AA);
    }

    #[test]
    fn reset_clears_readback_state() {
        let mut regs = K230Regs::new("adc0", 0x9140_D000, 0x1000, true);
        regs.write(0, MemAccessSize::U32, 1).unwrap();
        Unit::reset(&mut regs).unwrap();
        assert_eq!(regs.read(0, MemAccessSize::U32).unwrap(), 0);
    }
}
