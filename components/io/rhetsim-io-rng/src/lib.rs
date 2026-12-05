//! K230 true random number generator (`canaan,k230-rng`).
//!
//! The vendor driver (`drivers/char/hw_random/k230-rng.c`) reads only the
//! 32-bit data register at offset `0x2a0` of the `trng@91213000` window. The
//! model answers with a deterministic xorshift64* sequence, so the guest sees
//! fresh data on every read while boot remains reproducible.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Mutex;

/// Data register read by `k230_rng_read()`.
pub const TRNG_DATA_OFFSET: u64 = 0x2A0;
/// MMIO window. The DTB declares 0x2ac bytes; the unit maps a full page.
pub const RNG_WINDOW_SIZE: u64 = 0x1000;

/// A memory-mapped K230 TRNG.
pub struct Rng {
    id: UnitId,
    base: u64,
    state: Mutex<u64>,
}

impl Rng {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            state: Mutex::new(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn next_u32(&self) -> u32 {
        let mut state = self.state.lock().expect("rng state lock");
        let mut x = *state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *state = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
}

impl Unit for Rng {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-rng"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }
}

impl MemTarget for Rng {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        RNG_WINDOW_SIZE
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        if offset == TRNG_DATA_OFFSET {
            let value = self.next_u32() as u64;
            let width = size as usize;
            Ok(if width >= 4 {
                value
            } else {
                value & ((1u64 << (8 * width)) - 1)
            })
        } else {
            // PUF control/status registers are not modeled.
            Ok(0)
        }
    }

    fn write(&self, _offset: u64, _size: MemAccessSize, _value: u64) -> OmniResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_register_changes_on_every_read() {
        let rng = Rng::new("trng0", 0x9121_3000);
        let first = rng.read(TRNG_DATA_OFFSET, MemAccessSize::U32).unwrap();
        let second = rng.read(TRNG_DATA_OFFSET, MemAccessSize::U32).unwrap();
        assert_ne!(first, second);
        assert!(first <= u32::MAX as u64);
    }

    #[test]
    fn other_registers_read_as_zero() {
        let rng = Rng::new("trng0", 0x9121_3000);
        assert_eq!(rng.read(0, MemAccessSize::U32).unwrap(), 0);
    }
}
