//! virtio-blk device backend.
//!
//! Serves a raw disk image held in host memory. Guest writes are volatile:
//! they are not persisted back to the source file.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1};

const VIRTQ_DESC_F_WRITE: u16 = 2;
const SECTOR_SIZE: usize = 512;

pub struct VirtioBlk {
    disk: Vec<u8>,
}

impl VirtioBlk {
    pub fn new(mut disk: Vec<u8>) -> Self {
        disk.truncate(disk.len() / SECTOR_SIZE * SECTOR_SIZE);
        Self { disk }
    }

    fn sectors(&self) -> u64 {
        (self.disk.len() / SECTOR_SIZE) as u64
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
        VIRTIO_F_VERSION_1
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
                if offset >= self.disk.len() as u64 {
                    status = 1;
                } else {
                    let mut source = offset as usize;
                    for (index, desc) in chain.iter().enumerate() {
                        if index == 0
                            || index == status_index
                            || desc.flags & VIRTQ_DESC_F_WRITE == 0
                        {
                            continue;
                        }
                        let available = self.disk.len().saturating_sub(source);
                        let count = (desc.len as usize).min(available);
                        mem.write_guest(desc.addr, &self.disk[source..source + count])?;
                        source += count;
                        written += count as u32;
                        if source >= self.disk.len() {
                            break;
                        }
                    }
                }
            }
            1 => {
                if offset >= self.disk.len() as u64 {
                    status = 1;
                } else {
                    let mut destination = offset as usize;
                    for (index, desc) in chain.iter().enumerate() {
                        if index == 0 || index == status_index {
                            continue;
                        }
                        if desc.flags & VIRTQ_DESC_F_WRITE != 0 {
                            continue;
                        }
                        let data = mem.read_guest(desc.addr, desc.len as usize)?;
                        let end = (destination + data.len()).min(self.disk.len());
                        let count = end - destination;
                        self.disk[destination..end].copy_from_slice(&data[..count]);
                        destination = end;
                        if destination >= self.disk.len() {
                            break;
                        }
                    }
                }
            }
            4 => {}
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

    #[test]
    fn capacity_and_features() {
        let blk = VirtioBlk::new(vec![0; 4096]);
        assert_eq!(blk.device_type(), 2);
        assert_eq!(blk.features(), VIRTIO_F_VERSION_1);
        assert_eq!(blk.config_read(0), 8);
        assert_eq!(blk.config_read(8), 0);
    }
}
