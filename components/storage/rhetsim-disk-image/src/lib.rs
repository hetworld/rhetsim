//! Disk image backends shared by block transports.
//!
//! A [`BlockDevice`] is a sector-addressable image. [`MemoryDisk`] is
//! volatile, [`RawFileDisk`] reads and writes a raw image in place, and a
//! qcow2 image is served read-only through a persisted [`CowDisk`] overlay.
//! [`open_disk`] selects the backend from the image magic.

mod qcow2;

pub use qcow2::{cow_overlay_path, CowDisk, Qcow2Disk};

use rhetsim_core::error::{OmniError, OmniResult};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Sector size exposed to block transports.
pub const SECTOR_SIZE: usize = 512;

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
            .ok_or_else(|| OmniError::Internal("disk read overflow".into()))?;
        let slice = self
            .data
            .get(start..end)
            .ok_or_else(|| OmniError::Internal("disk read past end of disk".into()))?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()> {
        let start = offset as usize;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| OmniError::Internal("disk write overflow".into()))?;
        let slice = self
            .data
            .get_mut(start..end)
            .ok_or_else(|| OmniError::Internal("disk write past end of disk".into()))?;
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
                OmniError::Internal(format!("open disk image '{}': {error}", path.display()))
            })?;
        let size = file
            .metadata()
            .map_err(|error| {
                OmniError::Internal(format!("stat disk image '{}': {error}", path.display()))
            })?
            .len();
        if size == 0 || size % SECTOR_SIZE as u64 != 0 {
            return Err(OmniError::InvalidConfig(format!(
                "disk image '{}' must be a non-empty multiple of {SECTOR_SIZE} bytes",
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
            .ok_or_else(|| OmniError::Internal("disk read overflow".into()))?;
        if end > self.size {
            return Err(OmniError::Internal("disk read past end of disk".into()));
        }
        self.file
            .read_exact_at(buf, offset)
            .map_err(|error| OmniError::Internal(format!("disk image read: {error}")))
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| OmniError::Internal("disk write overflow".into()))?;
        if end > self.size {
            return Err(OmniError::Internal("disk write past end of disk".into()));
        }
        self.file
            .write_all_at(data, offset)
            .map_err(|error| OmniError::Internal(format!("disk image write: {error}")))
    }

    fn flush(&mut self) -> OmniResult<()> {
        self.file
            .sync_data()
            .map_err(|error| OmniError::Internal(format!("disk image flush: {error}")))
    }
}

/// Open a raw or qcow2 image, detecting the format by magic.
///
/// Raw images are written in place. qcow2 images stay read-only; guest writes
/// go to a `<image>.cow` overlay that persists across runs.
pub fn open_disk(path: &Path) -> OmniResult<Box<dyn BlockDevice>> {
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
        Ok(Box::new(CowDisk::open(base, &cow_overlay_path(path))?))
    } else {
        Ok(Box::new(RawFileDisk::open(path)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn raw_file_disk_round_trip() {
        let dir = std::env::temp_dir().join(format!("rhetsim-disk-{}", std::process::id()));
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
        let _ = fs::remove_dir_all(&dir);
    }
}
