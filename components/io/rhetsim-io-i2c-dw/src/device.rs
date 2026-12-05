//! I2C slave models attached to the DesignWare master.
//!
//! The K230 media path only needs simple register-file devices: the OV5647
//! sensor (16-bit register pointer, 8-bit values) and the LT9611 HDMI bridge
//! (8-bit pointer).  Both ACK every transfer; the sensor seeds the chip-id
//! and exposure registers the driver reads back during probe.

use std::sync::Arc;

/// Callback invoked when the sensor's streaming-control register changes.
///
/// The argument is `true` for stream-on and `false` for stream-off.  The
/// media model uses it as the synthetic frame clock: once the driver starts
/// the sensor, the ISP starts reporting frame events.
pub type StreamHook = Arc<dyn Fn(bool) + Send + Sync>;

/// A device on the bus, addressed by its 7-bit I2C address.
pub trait I2cDevice: Send {
    /// Select the device for the next transfer; returning `false` NACKs it.
    fn start(&mut self, address: u8) -> bool;
    /// Receive one data byte (a register-pointer byte or a register value).
    fn write_byte(&mut self, byte: u8);
    /// Produce the next read byte.
    fn read_byte(&mut self) -> u8;
    /// Repeated start: keep the current register pointer.
    fn restart(&mut self) {}
    /// Stop condition.
    fn stop(&mut self) {}
}

/// A register-file slave with an `address_bytes`-wide register pointer and
/// one-byte values.
pub struct RegisterSlave {
    address: u8,
    pointer_bytes: usize,
    registers: Vec<u8>,
    pointer: usize,
    address_bytes: [u8; 2],
    received: usize,
    stream_register: Option<usize>,
    stream_hook: Option<StreamHook>,
}

impl RegisterSlave {
    pub fn new(address: u8, pointer_bytes: usize) -> Self {
        let size = 1usize << (8 * pointer_bytes);
        Self {
            address,
            pointer_bytes,
            registers: vec![0; size],
            pointer: 0,
            address_bytes: [0; 2],
            received: 0,
            stream_register: None,
            stream_hook: None,
        }
    }

    /// Trigger `hook` when `register` is written, with the value's bit 0.
    pub fn set_stream_hook(&mut self, register: usize, hook: StreamHook) {
        self.stream_register = Some(register);
        self.stream_hook = Some(hook);
    }

    /// Seed a register value (used by the presets).
    pub fn set(&mut self, register: usize, value: u8) {
        if let Some(slot) = self.registers.get_mut(register) {
            *slot = value;
        }
    }

    pub fn address(&self) -> u8 {
        self.address
    }
}

impl I2cDevice for RegisterSlave {
    fn start(&mut self, address: u8) -> bool {
        self.received = 0;
        address == self.address
    }

    fn write_byte(&mut self, byte: u8) {
        if self.received < self.pointer_bytes {
            self.address_bytes[self.received] = byte;
            self.received += 1;
            if self.received == self.pointer_bytes {
                self.pointer = self
                    .address_bytes
                    .iter()
                    .take(self.pointer_bytes)
                    .fold(0usize, |pointer, byte| (pointer << 8) | usize::from(*byte));
            }
        } else {
            if let Some(slot) = self.registers.get_mut(self.pointer) {
                *slot = byte;
            }
            if Some(self.pointer) == self.stream_register {
                if let Some(hook) = &self.stream_hook {
                    hook(byte & 1 != 0);
                }
            }
            self.pointer = (self.pointer + 1) % self.registers.len();
        }
    }

    fn read_byte(&mut self) -> u8 {
        let value = self.registers[self.pointer];
        self.pointer = (self.pointer + 1) % self.registers.len();
        value
    }

    fn restart(&mut self) {}

    fn stop(&mut self) {
        self.received = 0;
    }
}

/// OV5647 on the camera bus: chip id `0x5647` and plausible exposure/gain
/// registers so the driver's probe reads return data.
pub fn ov5647(address: u8) -> RegisterSlave {
    let mut slave = RegisterSlave::new(address, 2);
    slave.set(0x300A, 0x56);
    slave.set(0x300B, 0x47);
    slave.set(0x350A, 0x00);
    slave.set(0x350B, 0x10);
    slave.set(0x3501, 0x02);
    slave.set(0x3502, 0xA0);
    slave
}

/// OV5647 whose stream-enable register (`0x0100`) drives `hook`.
pub fn ov5647_with_hook(address: u8, hook: StreamHook) -> RegisterSlave {
    let mut slave = ov5647(address);
    slave.set_stream_hook(0x0100, hook);
    slave
}

/// LT9611 HDMI bridge: reads return 0 (no hot-plug), writes are absorbed.
pub fn lt9611(address: u8) -> RegisterSlave {
    RegisterSlave::new(address, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_reads_chip_id_after_pointer_write() {
        let mut sensor = ov5647(0x36);
        assert!(sensor.start(0x36));
        sensor.write_byte(0x30);
        sensor.write_byte(0x0A);
        assert_eq!(sensor.read_byte(), 0x56);
        assert_eq!(sensor.read_byte(), 0x47);
    }

    #[test]
    fn repeated_start_keeps_the_pointer() {
        let mut sensor = ov5647(0x36);
        assert!(sensor.start(0x36));
        sensor.write_byte(0x35);
        sensor.write_byte(0x02);
        sensor.restart();
        assert_eq!(sensor.read_byte(), 0xA0);
    }

    #[test]
    fn writes_land_in_the_register_file() {
        let mut sensor = ov5647(0x36);
        assert!(sensor.start(0x36));
        sensor.write_byte(0x30);
        sensor.write_byte(0x00);
        sensor.write_byte(0x11);
        sensor.stop();
        assert!(sensor.start(0x36));
        sensor.write_byte(0x30);
        sensor.write_byte(0x00);
        assert_eq!(sensor.read_byte(), 0x11);
    }

    #[test]
    fn wrong_address_nacks() {
        let mut sensor = ov5647(0x36);
        assert!(!sensor.start(0x3B));
    }
}
