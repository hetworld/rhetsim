//! K230 CMU / RMU / SYSCTL register file.
//!
//! The media path programs media clocks (CMU `0x6C`), resets (RMU `0x80`/
//! `0x90`) and power domains (SYSCTL PWR).  All registers read back the last
//! write; a power-up/down request to the SYSCTL power page additionally
//! latches the matching state bit so the kernel power-domain driver's state
//! poll returns immediately.
//!
//! The power page sits at `SYSCTL_BASE + 0x3000` (`sysctl_power@91103000`).
//! Each domain has a `*_lpi_ctl` register followed by its `*_lpi_state`;
//! writing `BIT(1)`/`BIT(0)` together with the two write-enable bits
//! (`BIT(17)`/`BIT(16)`) powers the domain on/off.  The `repair_status`
//! register at page offset `0x160` must report the repaired memories after a
//! `repair_en` write, otherwise the AI-domain poll times out.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::collections::HashMap;
use std::sync::Mutex;

/// Offset of the SYSCTL power page inside the 0x91100000 window.
const POWER_PAGE: u64 = 0x3000;
/// Power-domain `*_lpi_ctl` registers (page offsets); state is `ctl + 4`.
const POWER_CONTROLS: &[u64] = &[
    0x008, 0x018, 0x028, 0x03C, 0x068, 0x07C, 0x09C, 0x108, 0x118, 0x128, 0x138, 0x148, 0x158,
];
/// `repair_status` page offset.
const REPAIR_STATUS: u64 = 0x160;
/// Repair enable write: `BIT(repair_bit=4) | BIT(repair_wen_bit=20)`.
const REPAIR_EN_BITS: u32 = (1 << 4) | (1 << 20);
/// Repaired-memory bits polled by `k230_power_on`.
const REPAIR_DONE: u32 = 0x7;

/// `sysctl_boot` page (`0x91102000`) holding the four PLL register blocks.
const SYSCTL_BOOT_PAGE: u64 = 0x2000;
/// PLL lock registers inside `sysctl_boot`: pll0..3 at 0x0C/0x1C/0x2C/0x3C.
/// Bit 0 reads as locked; the clock driver otherwise warns that the PLL is
/// unlocked and returns a zero rate.
const PLL_LOCK_OFFSETS: &[u64] = &[0x00C, 0x01C, 0x02C, 0x03C];

/// Boot-time PLL programming left by the vendor BootROM/DDR init.  The
/// Linux and RT-Smart clock drivers compute the rates from these dividers
/// (`24 MHz * (fb+1) / (ref+1) / (out+1)`), so a zeroed register reads as a
/// 24 MHz PLL and skews every derived clock.
///
/// - pll0: 1.6 GHz (`fb=199, ref=2`) for DDR
/// - pll1: 2.376 GHz (`fb=98`) for the sensor MCLK
/// - pll2: 2.664 GHz (`fb=110`, the value U-Boot's DDR init writes)
/// - pll3: 1.6 GHz (`fb=199, ref=2`) for CPU1/KPU DVFS
///
/// The gate registers are left at reset (disabled): seeding the enable bit
/// changes the self-built RT-Smart's clock consumers and reproducibly
/// corrupts the little-core kernel's page tables, so only the dividers are
/// modelled for now.
const PLL_BOOT_VALUES: &[(u64, u32)] = &[
    (SYSCTL_BOOT_PAGE, 199 | (2 << 16)),
    (SYSCTL_BOOT_PAGE + 0x010, 98),
    (SYSCTL_BOOT_PAGE + 0x020, 110),
    (SYSCTL_BOOT_PAGE + 0x030, 199 | (2 << 16)),
];

fn is_pll_lock_register(offset: u64) -> bool {
    offset
        .checked_sub(SYSCTL_BOOT_PAGE)
        .is_some_and(|page_offset| PLL_LOCK_OFFSETS.contains(&page_offset))
}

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
            registers: Mutex::new(Self::default_registers()),
        }
    }

    fn default_registers() -> HashMap<u64, u32> {
        PLL_BOOT_VALUES.iter().copied().collect()
    }

    fn read_register(registers: &HashMap<u64, u32>, offset: u64) -> u32 {
        registers.get(&offset).copied().unwrap_or(0)
    }

    fn write_register(registers: &mut HashMap<u64, u32>, offset: u64, value: u32) {
        if let Some(page_offset) = offset.checked_sub(POWER_PAGE) {
            if POWER_CONTROLS.contains(&page_offset) {
                let state = registers.entry(offset + 4).or_insert(0);
                // BIT(1) powers on and BIT(0) powers off; the two state bits
                // are mutually exclusive, matching the hardware.
                if value & 2 != 0 {
                    *state = (*state & !1) | 2;
                } else if value & 1 != 0 {
                    *state = (*state & !2) | 1;
                }
                if value & REPAIR_EN_BITS == REPAIR_EN_BITS {
                    registers.insert(POWER_PAGE + REPAIR_STATUS, REPAIR_DONE);
                }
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
        *self.registers.lock().expect("sysctl state lock") = Self::default_registers();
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
        let register = offset & !0x3;
        let mut word = Self::read_register(&registers, register);
        if is_pll_lock_register(register) {
            word |= 1;
        }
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
        // PM_PWR_EN for disp_domain is 0x9110303c, the state is 0x91103040.
        write(&sysctl, 0x303C, 0x0002_0000 | 2);
        assert_ne!(read(&sysctl, 0x3040) & 2, 0);
    }

    #[test]
    fn power_on_and_off_are_mutually_exclusive() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        write(&sysctl, 0x303C, 0x0003_0002);
        assert_eq!(read(&sysctl, 0x3040), 2);
        write(&sysctl, 0x303C, 0x0003_0001);
        assert_eq!(read(&sysctl, 0x3040), 1);
    }

    #[test]
    fn isp_power_state_latches() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        write(&sysctl, 0x3148, 0x0002_0000 | 2);
        assert_ne!(read(&sysctl, 0x314C) & 2, 0);
    }

    #[test]
    fn repair_status_reports_done() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        // AI domain: repair_en is BIT(4) | BIT(20) at the ctl offset 0x28.
        write(&sysctl, 0x3028, 0x0010_0010);
        assert_eq!(read(&sysctl, 0x3160) & 0x7, 0x7);
    }

    #[test]
    fn pll_lock_status_reports_locked() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        for offset in PLL_LOCK_OFFSETS {
            assert_eq!(read(&sysctl, SYSCTL_BOOT_PAGE + offset) & 1, 1);
        }
    }

    #[test]
    fn pll_defaults_match_the_clock_tree() {
        let sysctl = K230Sysctl::new("sysctl0", 0x9110_0000);
        let rate = |offset: u64| {
            let cfg0 = read(&sysctl, offset);
            let fb = u64::from(cfg0 & 0x1FFF) + 1;
            let nr = u64::from((cfg0 >> 16) & 0x3F) + 1;
            let od = u64::from((cfg0 >> 24) & 0xF) + 1;
            24_000_000u64 * fb / nr / od
        };
        assert_eq!(rate(0x2000), 1_600_000_000);
        assert_eq!(rate(0x2010), 2_376_000_000);
        assert_eq!(rate(0x2020), 2_664_000_000);
        assert_eq!(rate(0x2030), 1_600_000_000);
    }
}
