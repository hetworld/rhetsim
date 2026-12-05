//! K230 CMU / RMU / SYSCTL register file.
//!
//! The media path programs media clocks (CMU `0x6C`), resets (RMU `0x80`/
//! `0x90`) and power domains (SYSCTL PWR).  All registers read back the last
//! write; a power-up/down request additionally latches the matching state bit
//! so the connector driver's state poll returns immediately.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::collections::HashMap;
use std::sync::Mutex;

/// Power-domain control registers; the state register sits at `offset + 4`.
const POWER_CONTROLS: &[u64] = &[
    0x008, 0x018, 0x028, 0x03C, 0x07C, 0x108, 0x118, 0x128, 0x138, 0x148, 0x158,
];

pub struct K230Sysctl {
    id: UnitId,
    base: u64,
    registers: Mutex<HashMap<u64, u32>>,
}

impl K230Sysctl {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            registers: Mutex::new(HashMap::new()),
        }
    }

    fn read_register(registers: &HashMap<u64, u32>, offset: u64) -> u32 {
        registers.get(&offset).copied().unwrap_or(0)
    }

    fn write_register(registers: &mut HashMap<u64, u32>, offset: u64, value: u32) {
        if POWER_CONTROLS.contains(&offset) {
            let state = registers.entry(offset + 4).or_insert(0);
            if value & 2 != 0 {
                *state |= 2;
            }
            if value & 1 != 0 {
                *state |= 1;
            }
        }
        registers.insert(offset, value);
    }
}

impl Unit for K230Sysctl {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-misc-k230-sysctl"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.registers.lock().expect("sysctl state lock").clear();
        Ok(())
    }
}

impl MemTarget for K230Sysctl {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        0x4000
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let registers = self.registers.lock().expect("sysctl state lock");
        let word = Self::read_register(&registers, offset & !0x3);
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
        let mut registers = self.registers.lock().expect("sysctl state lock");
        let register = offset & !0x3;
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask: u32 = if width >= 32 {
            u32::MAX
        } else {
            ((1u64 << width) - 1) as u32
        };
        let old = Self::read_register(&registers, register);
        let merged = (old & !(mask << shift)) | (((value as u32) & mask) << shift);
        Self::write_register(&mut registers, register, merged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(sysctl: &K230Sysctl, offset: u64, value: u32) {
        sysctl
            .write(offset, MemAccessSize::U32, u64::from(value))
            .unwrap();
    }

    fn read(sysctl: &K230Sysctl, offset: u64) -> u32 {
        sysctl.read(offset, MemAccessSize::U32).unwrap() as u32
    }

    #[test]
    fn registers_read_back_last_write() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        write(&sysctl, 0x06C, 0x5);
        assert_eq!(read(&sysctl, 0x06C), 0x5);
    }

    #[test]
    fn display_power_state_latches() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        write(&sysctl, 0x03C, 0x0002_0000 | 2);
        assert_ne!(read(&sysctl, 0x040) & 2, 0);
    }

    #[test]
    fn isp_power_state_latches() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        write(&sysctl, 0x148, 0x0002_0000 | 2);
        assert_ne!(read(&sysctl, 0x14C) & 2, 0);
    }
}
