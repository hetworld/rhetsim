//! virtio-net device backend.
//!
//! The device exposes a MAC address, a TX queue and an RX queue. Packets are
//! exchanged with a pluggable [`NetBackend`]: the current choices drop TX and
//! produce no RX (`Null`) or feed transmitted frames back into the RX queue
//! (`Loopback`). The RX queue is only consumed when a frame is available, so
//! guest buffers stay queued otherwise.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1, VIRTIO_NET_F_MAC};
use std::collections::VecDeque;

const VIRTQ_DESC_F_WRITE: u16 = 2;
// VIRTIO_F_VERSION_1 always uses the 12-byte mergeable header, even when
// VIRTIO_NET_F_MRG_RXBUF is not negotiated (Linux does the same).
const VIRTIO_NET_HDR_LEN: usize = 12;
const MAX_FRAME_LEN: usize = 65535;
const LOOPBACK_QUEUE_LEN: usize = 256;

/// Packet backend for the virtio-net device.
pub trait NetBackend: Send {
    /// Send one Ethernet frame to the backend.
    fn transmit(&mut self, frame: &[u8]);
    /// Fetch one Ethernet frame to deliver to the guest, if any.
    fn receive(&mut self) -> Option<Vec<u8>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetBackendKind {
    Null,
    Loopback,
}

impl NetBackendKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "null" => Some(Self::Null),
            "loopback" => Some(Self::Loopback),
            _ => None,
        }
    }

    pub fn build(self) -> Box<dyn NetBackend> {
        match self {
            Self::Null => Box::new(NullBackend),
            Self::Loopback => Box::new(LoopbackBackend::default()),
        }
    }
}

/// Drops transmitted frames and never produces received ones.
pub struct NullBackend;

impl NetBackend for NullBackend {
    fn transmit(&mut self, _frame: &[u8]) {}
    fn receive(&mut self) -> Option<Vec<u8>> {
        None
    }
}

/// A single-port hub: every transmitted frame becomes an RX packet.
#[derive(Default)]
pub struct LoopbackBackend {
    frames: VecDeque<Vec<u8>>,
}

impl NetBackend for LoopbackBackend {
    fn transmit(&mut self, frame: &[u8]) {
        if frame.len() <= MAX_FRAME_LEN && self.frames.len() < LOOPBACK_QUEUE_LEN {
            self.frames.push_back(frame.to_vec());
        }
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }
}

pub struct VirtioNet {
    mac: [u8; 6],
    backend: Box<dyn NetBackend>,
}

impl VirtioNet {
    /// Create a NIC whose backend drops all traffic.
    pub fn new(mac: [u8; 6]) -> Self {
        Self::with_kind(mac, NetBackendKind::Null)
    }

    pub fn with_kind(mac: [u8; 6], kind: NetBackendKind) -> Self {
        Self {
            mac,
            backend: kind.build(),
        }
    }

    pub fn with_backend(mac: [u8; 6], backend: Box<dyn NetBackend>) -> Self {
        Self { mac, backend }
    }

    fn transmit_packet(&mut self, chain: &[VirtioDesc], mem: &dyn GuestMem) -> OmniResult<()> {
        let mut packet = Vec::new();
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE != 0 {
                continue;
            }
            let bytes = mem.read_guest(desc.addr, desc.len as usize)?;
            packet.extend_from_slice(&bytes);
            if packet.len() > MAX_FRAME_LEN + VIRTIO_NET_HDR_LEN {
                break;
            }
        }
        if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
            eprintln!(
                "virtio-net tx: {} bytes (hdr first={:?})",
                packet.len(),
                &packet[..packet.len().min(16)]
            );
        }
        if packet.len() > VIRTIO_NET_HDR_LEN && packet[1] == 0 {
            self.backend.transmit(&packet[VIRTIO_NET_HDR_LEN..]);
        }
        Ok(())
    }

    fn receive_packet(
        &mut self,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        let Some(frame) = self.backend.receive() else {
            return Ok(None);
        };
        if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
            eprintln!("virtio-net rx: {} bytes", frame.len());
        }
        let capacity: usize = chain
            .iter()
            .filter(|desc| desc.flags & VIRTQ_DESC_F_WRITE != 0)
            .map(|desc| desc.len as usize)
            .sum();
        let total = VIRTIO_NET_HDR_LEN + frame.len();
        if capacity < total {
            // Drop the frame; leave the guest buffer available for a later one.
            return Ok(None);
        }
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(&frame);
        let mut written = 0usize;
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE == 0 {
                continue;
            }
            let count = (desc.len as usize).min(packet.len() - written);
            mem.write_guest(desc.addr, &packet[written..written + count])?;
            written += count;
            if written == packet.len() {
                break;
            }
        }
        Ok(Some(written as u32))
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

    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        match queue {
            0 => self.receive_packet(chain, mem),
            1 => {
                self.transmit_packet(chain, mem)?;
                Ok(Some(0))
            }
            _ => Ok(Some(0)),
        }
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::error::OmniError;
    use std::sync::Mutex;

    struct TestMem {
        data: Mutex<Vec<u8>>,
    }

    impl TestMem {
        fn new(size: usize) -> Self {
            Self {
                data: Mutex::new(vec![0; size]),
            }
        }
    }

    impl GuestMem for TestMem {
        fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
            let data = self.data.lock().unwrap();
            let start = addr as usize;
            let end = start
                .checked_add(len)
                .ok_or_else(|| OmniError::InvalidConfig("guest read overflow".into()))?;
            data.get(start..end)
                .map(|slice| slice.to_vec())
                .ok_or(OmniError::AddressNotMapped(addr))
        }

        fn write_guest(&self, addr: u64, bytes: &[u8]) -> OmniResult<()> {
            let mut data = self.data.lock().unwrap();
            let start = addr as usize;
            let end = start
                .checked_add(bytes.len())
                .ok_or_else(|| OmniError::InvalidConfig("guest write overflow".into()))?;
            let slice = data
                .get_mut(start..end)
                .ok_or(OmniError::AddressNotMapped(addr))?;
            slice.copy_from_slice(bytes);
            Ok(())
        }
    }

    fn descriptor(addr: u64, len: u32, writable: bool) -> VirtioDesc {
        VirtioDesc {
            addr,
            len,
            flags: if writable { VIRTQ_DESC_F_WRITE } else { 0 },
        }
    }

    #[test]
    fn loopback_delivers_tx_frames_to_rx() {
        let mem = TestMem::new(0x4000);
        let frame = b"RHETSIM_VIRTIO_NET_RX_OK";
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(frame);
        mem.write_guest(0x1000, &packet).unwrap();

        let mut net =
            VirtioNet::with_kind([0x52, 0x54, 0, 0x12, 0x34, 0x56], NetBackendKind::Loopback);
        let tx = [descriptor(0x1000, packet.len() as u32, false)];
        assert_eq!(net.handle(1, &tx, &mem).unwrap(), Some(0));

        let rx = [descriptor(0x2000, 2048, true)];
        assert_eq!(
            net.handle(0, &rx, &mem).unwrap(),
            Some((VIRTIO_NET_HDR_LEN + frame.len()) as u32)
        );
        let received = mem
            .read_guest(0x2000, VIRTIO_NET_HDR_LEN + frame.len())
            .unwrap();
        assert_eq!(&received[..VIRTIO_NET_HDR_LEN], &[0u8; VIRTIO_NET_HDR_LEN]);
        assert_eq!(&received[VIRTIO_NET_HDR_LEN..], frame);
    }

    #[test]
    fn rx_without_a_frame_leaves_the_buffer_available() {
        let mem = TestMem::new(0x4000);
        let mut net = VirtioNet::with_kind([0x52, 0x54, 0, 0x12, 0x34, 0x56], NetBackendKind::Null);
        let rx = [descriptor(0x2000, 2048, true)];
        assert_eq!(net.handle(0, &rx, &mem).unwrap(), None);
    }

    #[test]
    fn tx_frame_can_span_descriptors() {
        let mem = TestMem::new(0x4000);
        let frame = b"split frame";
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(frame);
        mem.write_guest(0x1000, &packet[..5]).unwrap();
        mem.write_guest(0x1100, &packet[5..]).unwrap();

        let mut net =
            VirtioNet::with_kind([0x52, 0x54, 0, 0x12, 0x34, 0x56], NetBackendKind::Loopback);
        let tx = [
            descriptor(0x1000, 5, false),
            descriptor(0x1100, (packet.len() - 5) as u32, false),
        ];
        assert_eq!(net.handle(1, &tx, &mem).unwrap(), Some(0));

        let rx = [descriptor(0x2000, 8, true), descriptor(0x2100, 2048, true)];
        assert_eq!(
            net.handle(0, &rx, &mem).unwrap(),
            Some((VIRTIO_NET_HDR_LEN + frame.len()) as u32)
        );
        let first = mem.read_guest(0x2000, 8).unwrap();
        assert_eq!(first, [0u8; 8]);
        let second = mem
            .read_guest(0x2100, VIRTIO_NET_HDR_LEN + frame.len() - 8)
            .unwrap();
        assert_eq!(&second[VIRTIO_NET_HDR_LEN - 8..], frame);
    }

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
