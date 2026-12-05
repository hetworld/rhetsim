//! K230 MIPI DSI host stub.
//!
//! The VO/DSI bring-up only needs the PHY status registers to look alive:
//! the PHY configuration polls `0xB0` until it reads the lane-ready value
//! `0x1FBD` and `0xB8` until it reads the PHY lock value `0x580`.  Without a
//! model those reads return zero and the VO thread spins forever (the demo
//! joins that thread before entering its inference loop).
//!
//! Those two status registers are synthesized; every other register reads
//! back the last write.  No real DSI traffic is generated.

use crate::regfile::{extract, RegFile};
use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Mutex;

/// DSI PHY lane status polled by `k230_dsi_config_4lan_phy`.
const PHY_LANES: u64 = 0xB0;
const PHY_LANES_READY: u64 = 0x1FBD;
/// DSI PHY status/lock value polled by `k230_dsi_phy1_config`.
const PHY_STATUS: u64 = 0xB8;
const PHY_LOCK: u64 = 0x580;

pub struct K230Dsi {
    id: UnitId,
    base: u64,
    registers: Mutex<RegFile>,
}

impl K230Dsi {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            registers: Mutex::new(RegFile::new()),
        }
    }
}

impl Unit for K230Dsi {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-k230-dsi"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.registers.lock().expect("dsi state lock").clear();
        Ok(())
    }
}

impl MemTarget for K230Dsi {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        0x1000
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let value = match offset & !0x3 {
            PHY_LANES => extract(PHY_LANES_READY as u32, offset, size),
            PHY_STATUS => extract(PHY_LOCK as u32, offset, size),
            _ => self
                .registers
                .lock()
                .expect("dsi state lock")
                .read(offset, size),
        };
        tracing::trace!(target: trace::MMIO, unit = "dsi", offset, value, "dsi read");
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        tracing::trace!(target: trace::MMIO, unit = "dsi", offset, value, "dsi write");
        self.registers
            .lock()
            .expect("dsi state lock")
            .write(offset, size, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phy_status_reports_lock() {
        let dsi = K230Dsi::new("dsi0", 0x9085_0000);
        assert_eq!(dsi.read(PHY_STATUS, MemAccessSize::U32).unwrap(), PHY_LOCK);
        assert_eq!(
            dsi.read(PHY_LANES, MemAccessSize::U32).unwrap(),
            PHY_LANES_READY
        );
        dsi.write(PHY_STATUS, MemAccessSize::U32, 0x10003).unwrap();
        assert_eq!(dsi.read(PHY_STATUS, MemAccessSize::U32).unwrap(), PHY_LOCK);
    }

    #[test]
    fn other_registers_read_back() {
        let dsi = K230Dsi::new("dsi0", 0x9085_0000);
        dsi.write(0xB4, MemAccessSize::U32, 2).unwrap();
        assert_eq!(dsi.read(0xB4, MemAccessSize::U32).unwrap(), 2);
        assert_eq!(dsi.read(0xA0, MemAccessSize::U32).unwrap(), 0);
    }
}
