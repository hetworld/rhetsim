//! virtio-net device backend.
//!
//! The device exposes a MAC address and a TX queue. TX buffers are accepted
//! and dropped; RX is not fed yet, so the guest sees a link that can transmit
//! but receives nothing.

use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1, VIRTIO_NET_F_MAC};

pub struct VirtioNet {
    mac: [u8; 6],
}

impl VirtioNet {
    pub fn new(mac: [u8; 6]) -> Self {
        Self { mac }
    }
}

impl VirtioBackend for VirtioNet {
    fn device_type(&self) -> u16 {
        1
    }

    fn class_code(&self) -> u32 {
        0x0002_0000
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC
    }

    fn num_queues(&self) -> u16 {
        2
    }

    fn config_read(&self, offset: u64) -> u8 {
        match offset {
            0..=5 => self.mac[offset as usize],
            6..=7 => u16::to_le_bytes(1)[offset as usize - 6], // link up
            8..=9 => u16::to_le_bytes(1)[offset as usize - 8], // one queue pair
            _ => 0,
        }
    }

    fn handles_queue(&self, queue: u16) -> bool {
        queue == 1 // TX only; RX descriptors stay queued until a backend feeds them
    }

    fn handle(
        &mut self,
        _queue: u16,
        _chain: &[VirtioDesc],
        _mem: &dyn GuestMem,
    ) -> rhetsim_core::error::OmniResult<u32> {
        Ok(0)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_mac_and_one_queue_pair() {
        let net = VirtioNet::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        assert_eq!(net.device_type(), 1);
        assert_eq!(net.num_queues(), 2);
        assert_ne!(net.features() & VIRTIO_NET_F_MAC, 0);
        assert_eq!(net.config_read(0), 0x52);
        assert_eq!(net.config_read(9), 0);
    }
}
