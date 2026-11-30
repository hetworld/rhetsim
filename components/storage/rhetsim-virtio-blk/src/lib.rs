//! virtio-blk device backend.
//!
//! Serves a raw or qcow2 disk image through a [`BlockDevice`]. The default
//! backend is an in-memory image (`MemoryDisk`, writes are volatile); a
//! file-backed [`RawFileDisk`] persists guest writes and is used for rootfs
//! images. qcow2 images are opened read-only behind a [`CowDisk`] overlay.

mod qcow2;

pub use qcow2::{cow_overlay_path, CowDisk, Qcow2Disk};

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;

const VIRTQ_DESC_F_WRITE: u16 = 2;
const SECTOR_SIZE: usize = 512;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

/// A sector-addressable block device.
pub trait BlockDevice: Send {
    fn sector_count(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> OmniResult<()>;
    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()>;
    fn flush(&mut self) -> OmniResult<()>;
}

/// A raw image held in host memory; writes are volatile.
pub struct MemoryDisk {
    data: Vec<u8>,
}

impl MemoryDisk {
    pub fn new(mut data: Vec<u8>) -> Self {
        data.truncate(data.len() / SECTOR_SIZE * SECTOR_SIZE);
        Self { data }
    }
}

impl BlockDevice for MemoryDisk {
    fn sector_count(&self) -> u64 {
        (self.data.len() / SECTOR_SIZE) as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        let start = offset as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| OmniError::Internal("virtio-blk read overflow".into()))?;
        let slice = self
            .data
            .get(start..end)
            .ok_or_else(|| OmniError::Internal("virtio-blk read past end of disk".into()))?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()> {
        let start = offset as usize;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| OmniError::Internal("virtio-blk write overflow".into()))?;
        let slice = self
            .data
            .get_mut(start..end)
            .ok_or_else(|| OmniError::Internal("virtio-blk write past end of disk".into()))?;
        slice.copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> OmniResult<()> {
        Ok(())
    }
}

/// A raw image backed by a host file; guest writes are persisted.
pub struct RawFileDisk {
    file: File,
    size: u64,
}

impl RawFileDisk {
    pub fn open(path: &Path) -> OmniResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| {
                OmniError::Internal(format!(
                    "open virtio-blk image '{}': {error}",
                    path.display()
                ))
            })?;
        let size = file
            .metadata()
            .map_err(|error| {
                OmniError::Internal(format!(
                    "stat virtio-blk image '{}': {error}",
                    path.display()
                ))
            })?
            .len();
        if size == 0 || size % SECTOR_SIZE as u64 != 0 {
            return Err(OmniError::InvalidConfig(format!(
                "virtio-blk image '{}' must be a non-empty multiple of {SECTOR_SIZE} bytes",
                path.display()
            )));
        }
        Ok(Self { file, size })
    }
}

impl BlockDevice for RawFileDisk {
    fn sector_count(&self) -> u64 {
        self.size / SECTOR_SIZE as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| OmniError::Internal("virtio-blk read overflow".into()))?;
        if end > self.size {
            return Err(OmniError::Internal(
                "virtio-blk read past end of disk".into(),
            ));
        }
        self.file
            .read_exact_at(buf, offset)
            .map_err(|error| OmniError::Internal(format!("virtio-blk image read: {error}")))
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| OmniError::Internal("virtio-blk write overflow".into()))?;
        if end > self.size {
            return Err(OmniError::Internal(
                "virtio-blk write past end of disk".into(),
            ));
        }
        self.file
            .write_all_at(data, offset)
            .map_err(|error| OmniError::Internal(format!("virtio-blk image write: {error}")))
    }

    fn flush(&mut self) -> OmniResult<()> {
        self.file
            .sync_data()
            .map_err(|error| OmniError::Internal(format!("virtio-blk image flush: {error}")))
    }
}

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
        let mut file = File::open(path).map_err(|error| {
            OmniError::Internal(format!("open disk image '{}': {error}", path.display()))
        })?;
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).map_err(|error| {
            OmniError::InvalidConfig(format!(
                "disk image '{}' is too short: {error}",
                path.display()
            ))
        })?;
        drop(file);
        if u32::from_be_bytes(magic) == qcow2::QCOW2_MAGIC {
            let base: Box<dyn BlockDevice> = Box::new(Qcow2Disk::open(path)?);
            let overlay = CowDisk::open(base, &cow_overlay_path(path))?;
            Ok(Self {
                disk: Box::new(overlay),
            })
        } else {
            Ok(Self {
                disk: Box::new(RawFileDisk::open(path)?),
            })
        }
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
    fn raw_file_disk_round_trip() {
        let dir = std::env::temp_dir().join(format!("rhetsim-blk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let mut disk = RawFileDisk::open(&path).unwrap();
        assert_eq!(disk.sector_count(), 8);
        let data = [0x5au8; SECTOR_SIZE];
        disk.write_at(SECTOR_SIZE as u64, &data).unwrap();
        disk.flush().unwrap();
        let mut read_back = [0u8; SECTOR_SIZE];
        disk.read_at(SECTOR_SIZE as u64, &mut read_back).unwrap();
        assert_eq!(read_back, data);
        drop(disk);
        let _ = std::fs::remove_dir_all(&dir);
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
