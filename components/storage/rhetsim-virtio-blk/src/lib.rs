//! virtio-blk device backend.
//!
//! Exposes a [`BlockDevice`] image through the virtio-pci block device. Disk
//! formats (in-memory, raw file, qcow2 + COW overlay) live in
//! `rhetsim-disk-image` so other block transports can share them.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1};
use std::path::Path;

pub use rhetsim_disk_image::{
    cow_overlay_path, open_disk, BlockDevice, CowDisk, MemoryDisk, Qcow2Disk, RawFileDisk,
    SECTOR_SIZE,
};

const VIRTQ_DESC_F_WRITE: u16 = 2;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

pub struct VirtioBlk {
    disk: Box<dyn BlockDevice>,
}

impl VirtioBlk {
    /// Create a device over an in-memory image (volatile writes).
    pub fn new(disk: Vec<u8>) -> Self {
        Self {
            disk: Box::new(MemoryDisk::new(disk)),
        }
    }

    /// Create a device over a raw or qcow2 image file.
    ///
    /// Raw images are written in place. qcow2 images stay read-only; guest
    /// writes go to a `<image>.cow` overlay that persists across runs.
    pub fn from_path(path: &Path) -> OmniResult<Self> {
        Ok(Self {
            disk: open_disk(path)?,
        })
    }

    pub fn with_device(disk: Box<dyn BlockDevice>) -> Self {
        Self { disk }
    }

    fn sectors(&self) -> u64 {
        self.disk.sector_count()
    }
}

impl VirtioBackend for VirtioBlk {
    fn device_type(&self) -> u16 {
        2
    }

    fn class_code(&self) -> u32 {
        0x0001_0000
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH
    }

    fn num_queues(&self) -> u16 {
        1
    }

    fn config_read(&self, offset: u64) -> u8 {
        let sectors = self.sectors();
        match offset {
            0..=7 => (sectors >> (offset * 8)) as u8,
            _ => 0,
        }
    }

    fn handle(
        &mut self,
        _queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        if chain.len() < 2 {
            return Ok(Some(0));
        }
        let header = mem.read_guest(chain[0].addr, 16)?;
        let request = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let Some(status_index) = chain
            .iter()
            .rposition(|desc| desc.flags & VIRTQ_DESC_F_WRITE != 0)
        else {
            return Ok(Some(0));
        };
        let mut status = 0u8;
        let mut written = 1u32;
        let offset = sector.saturating_mul(SECTOR_SIZE as u64);
        match request {
            0 => {
                let mut position = offset;
                for (index, desc) in chain.iter().enumerate() {
                    if index == 0 || index == status_index || desc.flags & VIRTQ_DESC_F_WRITE == 0 {
                        continue;
                    }
                    let mut buffer = vec![0u8; desc.len as usize];
                    if self.disk.read_at(position, &mut buffer).is_err() {
                        status = 1;
                        break;
                    }
                    mem.write_guest(desc.addr, &buffer)?;
                    position += buffer.len() as u64;
                    written += buffer.len() as u32;
                }
            }
            1 => {
                let mut position = offset;
                for (index, desc) in chain.iter().enumerate() {
                    if index == 0 || index == status_index {
                        continue;
                    }
                    if desc.flags & VIRTQ_DESC_F_WRITE != 0 {
                        continue;
                    }
                    let data = mem.read_guest(desc.addr, desc.len as usize)?;
                    if self.disk.write_at(position, &data).is_err() {
                        status = 1;
                        break;
                    }
                    position += data.len() as u64;
                }
            }
            4 => {
                if self.disk.flush().is_err() {
                    status = 1;
                }
            }
            _ => status = 1,
        }
        mem.write_guest(chain[status_index].addr, &[status])?;
        Ok(Some(if request == 0 { written } else { 1 }))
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
    fn capacity_and_features() {
        let blk = VirtioBlk::new(vec![0; 4096]);
        assert_eq!(blk.device_type(), 2);
        assert_eq!(blk.features(), VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH);
        assert_eq!(blk.config_read(0), 8);
        assert_eq!(blk.config_read(8), 0);
    }

    #[test]
    fn block_requests_read_and_write() {
        let mem = TestMem::new(0x4000);
        let mut blk = VirtioBlk::new(vec![0xabu8; 1024]);

        // IN request from sector 0.
        let header = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        mem.write_guest(0x1000, &header).unwrap();
        let chain = [
            descriptor(0x1000, 16, false),
            descriptor(0x2000, 512, true),
            descriptor(0x2200, 1, true),
        ];
        assert_eq!(blk.handle(0, &chain, &mem).unwrap(), Some(513));
        assert_eq!(mem.read_guest(0x2000, 512).unwrap(), vec![0xab; 512]);
        assert_eq!(mem.read_guest(0x2200, 1).unwrap(), vec![0]);

        // OUT request overwrites sector 0 and is visible to a later IN.
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&1u32.to_le_bytes());
        mem.write_guest(0x1000, &header).unwrap();
        mem.write_guest(0x3000, &[0xcdu8; 512]).unwrap();
        let chain = [
            descriptor(0x1000, 16, false),
            descriptor(0x3000, 512, false),
            descriptor(0x2200, 1, true),
        ];
        assert_eq!(blk.handle(0, &chain, &mem).unwrap(), Some(1));
        assert_eq!(mem.read_guest(0x2200, 1).unwrap(), vec![0]);

        let header = [0u8; 16];
        mem.write_guest(0x1000, &header).unwrap();
        let chain = [
            descriptor(0x1000, 16, false),
            descriptor(0x2000, 512, true),
            descriptor(0x2200, 1, true),
        ];
        assert_eq!(blk.handle(0, &chain, &mem).unwrap(), Some(513));
        assert_eq!(mem.read_guest(0x2000, 512).unwrap(), vec![0xcd; 512]);
    }
}
