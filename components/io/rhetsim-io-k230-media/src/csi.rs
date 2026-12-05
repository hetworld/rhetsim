//! K230 CSI/VI register file.
//!
//! The kernel VICAP driver programs the MIPI CSI-2 PHY and the per-CSI image
//! pipe configuration; no MIPI data is needed because frames are synthesized
//! at the VSE output.  Reads return the last write.

use crate::regfile::RegFile;
use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Mutex;

pub struct K230Csi {
    id: UnitId,
    base: u64,
    size: u64,
    registers: Mutex<RegFile>,
}

impl K230Csi {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            size: 0x7000,
            registers: Mutex::new(RegFile::new()),
        }
    }
}

impl Unit for K230Csi {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-k230-csi"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.registers.lock().expect("csi state lock").clear();
        Ok(())
    }
}

impl MemTarget for K230Csi {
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
        let value = self
            .registers
            .lock()
            .expect("csi state lock")
            .read(offset, size);
        tracing::trace!(target: trace::MMIO, unit = "csi", offset, value, "csi read");
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        tracing::trace!(target: trace::MMIO, unit = "csi", offset, value, "csi write");
        self.registers
            .lock()
            .expect("csi state lock")
            .write(offset, size, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_read_back_last_write() {
        let csi = K230Csi::new("csi0", 0x9000_9000);
        csi.write(0xB0, MemAccessSize::U32, 7).unwrap();
        assert_eq!(csi.read(0xB0, MemAccessSize::U32).unwrap(), 7);
        csi.write(0x800 | 0x60, MemAccessSize::U32, 0x2A).unwrap();
        assert_eq!(csi.read(0x860, MemAccessSize::U32).unwrap(), 0x2A);
    }
}
