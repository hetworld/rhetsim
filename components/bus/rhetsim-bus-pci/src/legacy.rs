//! Legacy PCI host bridge (0xCF8/0xCFC configuration access).
//!
//! This is the bus-side half of a PCI machine: 256-byte type-0 config space,
//! one 32-bit memory BAR per function, BAR sizing/assignment and MMIO
//! dispatch. Device models (virtio-pci etc.) implement [`PciFunction`].

use rhetsim_core::error::OmniError;

/// A PCI function attached to the host bridge.
pub trait PciFunction: Send {
    fn bdf(&self) -> (u8, u8, u8);
    fn config_read(&mut self, offset: usize, size: usize) -> u32;
    fn config_write(&mut self, offset: usize, size: usize, value: u32);
    /// Current BAR0 `(base, size)`, or None while unmapped.
    fn bar0(&self) -> Option<(u64, u64)>;
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) -> bool;
    fn mmio_write(&mut self, offset: u64, data: &[u8]) -> bool;
    /// Poll a device that can receive host-side data (virtio-net RX).
    fn poll_rx(&mut self) {}
}

/// A 256-byte type-0 configuration space with one 32-bit MMIO BAR0.
pub struct PciConfig {
    data: [u8; 256],
    bar0_size: u32,
    bar0_probing: bool,
}

impl PciConfig {
    /// Create a type-0 function. `class_code` is the 24-bit class word with
    /// the programming interface in its low byte (as in config space).
    pub fn new(
        vendor_id: u16,
        device_id: u16,
        revision: u8,
        class_code: u32,
        bar0_size: u32,
    ) -> Self {
        let mut data = [0u8; 256];
        data[0x00..0x02].copy_from_slice(&vendor_id.to_le_bytes());
        data[0x02..0x04].copy_from_slice(&device_id.to_le_bytes());
        data[0x08] = revision;
        data[0x09..0x0c].copy_from_slice(&class_code.to_le_bytes()[..3]);
        data[0x0e] = 0; // header type 0
        data[0x3d] = 0; // no INTx pin; MSI-X only
        Self {
            data,
            bar0_size,
            bar0_probing: false,
        }
    }

    pub fn data_mut(&mut self) -> &mut [u8; 256] {
        &mut self.data
    }

    pub fn bar0_base(&self) -> u64 {
        if self.bar0_size == 0 || self.bar0_probing {
            return 0;
        }
        (self.read_u32(0x10) & !(self.bar0_size - 1) & !0xf) as u64
    }

    pub fn msix_control(&self) -> u16 {
        u16::from_le_bytes([self.data[0x42], self.data[0x43]])
    }

    /// Whether MSI-X is enabled and not globally masked.
    pub fn msix_enabled(&self) -> bool {
        self.msix_control() & 0x8000 != 0 && self.msix_control() & 0x4000 == 0
    }

    pub fn read(&self, offset: usize, size: usize) -> u32 {
        let mut value = 0u32;
        for index in 0..size.min(4) {
            let byte = if offset + index >= 0x10 && offset + index < 0x14 && self.bar0_probing {
                let mask = self.bar0_mask();
                ((mask >> (8 * (offset + index - 0x10))) & 0xff) as u8
            } else {
                self.data.get(offset + index).copied().unwrap_or(0xff)
            };
            value |= (byte as u32) << (8 * index);
        }
        value
    }

    pub fn write(&mut self, offset: usize, size: usize, value: u32) {
        if offset == 0x10 && size == 4 {
            if value == 0xffff_ffff {
                self.bar0_probing = true;
            } else {
                self.bar0_probing = false;
                let size_mask = self.bar0_size.saturating_sub(1);
                let base = value & !size_mask & !0xf;
                self.data[0x10..0x14].copy_from_slice(&base.to_le_bytes());
            }
            return;
        }
        // BAR1-5 and the read-only identification fields are ignored.
        if (0x14..0x28).contains(&offset) {
            return;
        }
        for index in 0..size.min(4) {
            let byte_offset = offset + index;
            if Self::is_writable(byte_offset) {
                self.data[byte_offset] = ((value >> (8 * index)) & 0xff) as u8;
            }
        }
    }

    fn bar0_mask(&self) -> u32 {
        if self.bar0_size == 0 {
            0
        } else {
            !(self.bar0_size - 1) & 0xffff_fff0
        }
    }

    fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes([
            self.data[offset],
            self.data[offset + 1],
            self.data[offset + 2],
            self.data[offset + 3],
        ])
    }

    fn is_writable(offset: usize) -> bool {
        matches!(offset, 0x04..=0x05 | 0x3c | 0x40..=0x9f)
    }
}

/// The PCI host bridge: legacy config space, BAR routing and device MMIO.
pub struct PciHost {
    config_address: u32,
    devices: Vec<Box<dyn PciFunction>>,
}

impl Default for PciHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PciHost {
    pub fn new() -> Self {
        let config = {
            let mut config = PciConfig::new(0x8086, 0x1237, 0, 0x0006_0000, 0);
            config.data_mut()[0x06] |= 0x80; // fast back-to-back capable
            config
        };
        Self {
            config_address: 0,
            devices: vec![Box::new(HostBridge {
                bdf: (0, 0, 0),
                config,
            })],
        }
    }

    /// Device number for the next endpoint on bus 0.
    pub fn next_bdf(&self) -> (u8, u8, u8) {
        (0, self.devices.len() as u8, 0)
    }

    pub fn add_device(&mut self, device: Box<dyn PciFunction>) {
        self.devices.push(device);
    }

    fn device(&mut self, bdf: (u8, u8, u8)) -> Option<&mut Box<dyn PciFunction>> {
        self.devices.iter_mut().find(|device| device.bdf() == bdf)
    }

    fn decode_address(&self) -> Option<(u8, u8, u8, usize)> {
        if self.config_address & 0x8000_0000 == 0 {
            return None;
        }
        let bus = ((self.config_address >> 16) & 0xff) as u8;
        let device = ((self.config_address >> 11) & 0x1f) as u8;
        let function = ((self.config_address >> 8) & 0x07) as u8;
        let register = (self.config_address & 0xfc) as usize;
        Some((bus, device, function, register))
    }

    /// Handle a legacy config-space I/O read.
    pub fn io_read(&mut self, port: u16, data: &mut [u8]) -> bool {
        if (0xcf8..=0xcff).contains(&port) {
            if std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
                eprintln!("pci io_read port={port:#x} size={}", data.len());
            }
            let mut value = 0xffff_ffff;
            if port < 0xcfc {
                value = self.config_address;
            } else if let Some((bus, device, function, register)) = self.decode_address() {
                if bus == 0 {
                    if let Some(dev) = self.device((bus, device, function)) {
                        value = dev.config_read(register + (port as usize - 0xcfc), data.len());
                    }
                }
            }
            for (index, byte) in data.iter_mut().enumerate() {
                *byte = (value >> (8 * index.min(3))) as u8;
            }
            return true;
        }
        false
    }

    /// Handle a legacy config-space I/O write.
    pub fn io_write(&mut self, port: u16, data: &[u8]) -> bool {
        if (0xcf8..=0xcff).contains(&port) {
            if std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
                eprintln!("pci io_write port={port:#x} data={data:02x?}");
            }
            let mut value = 0u32;
            for (index, byte) in data.iter().enumerate().take(4) {
                value |= (*byte as u32) << (8 * index);
            }
            if port < 0xcfc {
                let shift = (port as usize - 0xcf8) * 8;
                if data.len() == 4 {
                    self.config_address = value;
                } else {
                    let mask = !(0xffu32 << shift);
                    self.config_address = (self.config_address & mask) | (value << shift);
                }
            } else if let Some((bus, device, function, register)) = self.decode_address() {
                if bus == 0 {
                    if let Some(dev) = self.device((bus, device, function)) {
                        dev.config_write(register + (port as usize - 0xcfc), data.len(), value);
                    }
                }
            }
            return true;
        }
        false
    }

    pub fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> bool {
        for device in self.devices.iter_mut() {
            if let Some((base, size)) = device.bar0() {
                if base != 0 && addr >= base && addr + data.len() as u64 <= base + size {
                    return device.mmio_read(addr - base, data);
                }
            }
        }
        false
    }

    pub fn mmio_write(&mut self, addr: u64, data: &[u8]) -> bool {
        for device in self.devices.iter_mut() {
            if let Some((base, size)) = device.bar0() {
                if base != 0 && addr >= base && addr + data.len() as u64 <= base + size {
                    return device.mmio_write(addr - base, data);
                }
            }
        }
        false
    }

    /// Poll every function for host-side receive data.
    pub fn poll_rx(&mut self) {
        for device in self.devices.iter_mut() {
            device.poll_rx();
        }
    }

    pub fn lock_error() -> OmniError {
        OmniError::Internal("PCI bus lock poisoned".into())
    }
}

struct HostBridge {
    bdf: (u8, u8, u8),
    config: PciConfig,
}

impl PciFunction for HostBridge {
    fn bdf(&self) -> (u8, u8, u8) {
        self.bdf
    }

    fn config_read(&mut self, offset: usize, size: usize) -> u32 {
        self.config.read(offset, size)
    }

    fn config_write(&mut self, offset: usize, size: usize, value: u32) {
        self.config.write(offset, size, value);
    }

    fn bar0(&self) -> Option<(u64, u64)> {
        None
    }

    fn mmio_read(&mut self, _offset: u64, _data: &mut [u8]) -> bool {
        false
    }

    fn mmio_write(&mut self, _offset: u64, _data: &[u8]) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_sizing_and_assignment() {
        let mut config = PciConfig::new(0x1af4, 0x1042, 1, 0x010000, 0x4000);
        assert_eq!(config.read(0x10, 4), 0);
        config.write(0x10, 4, 0xffff_ffff);
        assert_eq!(config.read(0x10, 4), 0xffff_c000);
        config.write(0x10, 4, 0x8000_1234);
        assert_eq!(config.bar0_base(), 0x8000_0000);
    }

    #[test]
    fn config_round_trip() {
        let config = PciConfig::new(0x1af4, 0x1042, 1, 0x010000, 0x4000);
        assert_eq!(config.read(0x00, 2), 0x1af4);
        assert_eq!(config.read(0x02, 2), 0x1042);
        assert_eq!(config.read(0x0b, 1), 0x01); // mass storage base class
        assert_eq!(config.read(0x09, 1), 0x00);
    }
}
