//! K230 GPIO bank (32 pins).
//!
//! The RT-Smart driver performs read-modify-write on `DIRECTION` and
//! `DATA_OUTPUT` and reads the pin state back from `DATA_INPUT`.  Outputs
//! reflect their programmed level; inputs read 0.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Mutex;

const DATA_OUTPUT: u64 = 0x00;
const DIRECTION: u64 = 0x04;
const INT_ENABLE: u64 = 0x30;
const INT_STATUS: u64 = 0x40;
const INT_CLEAR: u64 = 0x4C;
const DATA_INPUT: u64 = 0x50;
const VER_ID: u64 = 0x64;

const VERSION: u32 = 0x0001_0000;

struct Inner {
    data_output: u32,
    direction: u32,
    int_enable: u32,
    int_status: u32,
}

pub struct K230Gpio {
    id: UnitId,
    base: u64,
    inner: Mutex<Inner>,
}

impl K230Gpio {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            inner: Mutex::new(Inner {
                data_output: 0,
                direction: 0,
                int_enable: 0,
                int_status: 0,
            }),
        }
    }

    fn read_register(inner: &Inner, offset: u64) -> u32 {
        match offset {
            DATA_OUTPUT => inner.data_output,
            DIRECTION => inner.direction,
            INT_ENABLE => inner.int_enable,
            INT_STATUS => inner.int_status,
            // Output pins reflect their programmed level.
            DATA_INPUT => inner.data_output & inner.direction,
            VER_ID => VERSION,
            _ => 0,
        }
    }

    fn write_register(inner: &mut Inner, offset: u64, value: u32) {
        match offset {
            DATA_OUTPUT => inner.data_output = value,
            DIRECTION => inner.direction = value,
            INT_ENABLE => inner.int_enable = value,
            INT_CLEAR => inner.int_status &= !value,
            _ => {}
        }
    }
}

impl Unit for K230Gpio {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-gpio-k230"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut inner = self.inner.lock().expect("gpio state lock");
        *inner = Inner {
            data_output: 0,
            direction: 0,
            int_enable: 0,
            int_status: 0,
        };
        Ok(())
    }
}

impl MemTarget for K230Gpio {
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
        let inner = self.inner.lock().expect("gpio state lock");
        let word = Self::read_register(&inner, offset & !0x3);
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
        let mut inner = self.inner.lock().expect("gpio state lock");
        let register = offset & !0x3;
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask: u32 = if width >= 32 {
            u32::MAX
        } else {
            ((1u64 << width) - 1) as u32
        };
        let old = Self::read_register(&inner, register);
        let merged = (old & !(mask << shift)) | (((value as u32) & mask) << shift);
        Self::write_register(&mut inner, register, merged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(gpio: &K230Gpio, offset: u64, value: u32) {
        gpio.write(offset, MemAccessSize::U32, u64::from(value))
            .unwrap();
    }

    fn read(gpio: &K230Gpio, offset: u64) -> u32 {
        gpio.read(offset, MemAccessSize::U32).unwrap() as u32
    }

    #[test]
    fn output_pins_read_back() {
        let gpio = K230Gpio::new("gpio0", 0x9140_B000);
        write(&gpio, DIRECTION, 1);
        write(&gpio, DATA_OUTPUT, 1);
        assert_eq!(read(&gpio, DATA_INPUT), 1);
        assert_eq!(read(&gpio, VER_ID), VERSION);
    }

    #[test]
    fn input_pins_read_zero() {
        let gpio = K230Gpio::new("gpio0", 0x9140_B000);
        write(&gpio, DATA_OUTPUT, 0xFFFF_FFFF);
        assert_eq!(read(&gpio, DATA_INPUT), 0);
    }

    #[test]
    fn reset_clears_bank() {
        let mut gpio = K230Gpio::new("gpio0", 0x9140_B000);
        write(&gpio, DIRECTION, 0xFF);
        gpio.reset().unwrap();
        assert_eq!(read(&gpio, DIRECTION), 0);
    }
}
