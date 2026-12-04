//! Host-side command channel to the M5-D inner Linux virtio service.

use crate::regs::{
    M5D_CMD_OFFSET, M5D_CMP_OFFSET, M5D_MAX_DESCS, M5D_READY_MAGIC, M5D_READY_OFFSET, M5D_VERSION,
};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::MemTarget;
use rhetsim_mem_dram::Dram;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const COMMAND_BYTES: usize = 24 + M5D_MAX_DESCS * 16;
const COMPLETION_BYTES: usize = 24;

#[derive(Clone, Copy, Debug)]
pub struct VirtioChainDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u32,
}

pub struct VirtioService {
    dram: Arc<Dram>,
    shared_offset: u64,
    seq: Mutex<u64>,
}

impl VirtioService {
    pub(crate) fn new(dram: Arc<Dram>, shared_offset: u64) -> Self {
        Self {
            dram,
            shared_offset,
            seq: Mutex::new(0),
        }
    }

    fn read_ready(&self) -> OmniResult<(u64, u32)> {
        let mut data = [0u8; 16];
        self.dram
            .read_bulk(self.shared_offset + M5D_READY_OFFSET, &mut data)?;
        Ok((
            u64::from_le_bytes(data[0..8].try_into().unwrap()),
            u32::from_le_bytes(data[8..12].try_into().unwrap()),
        ))
    }

    pub fn ready(&self) -> bool {
        self.read_ready()
            .map(|(magic, version)| magic == M5D_READY_MAGIC && version == M5D_VERSION)
            .unwrap_or(false)
    }

    pub fn submit(&self, queue: u16, descs: &[VirtioChainDesc]) -> OmniResult<u32> {
        if descs.is_empty() || descs.len() > M5D_MAX_DESCS {
            return Err(OmniError::InvalidConfig(format!(
                "virtio chain has {} descriptors (limit {M5D_MAX_DESCS})",
                descs.len()
            )));
        }
        let mut seq_guard = self
            .seq
            .lock()
            .map_err(|_| OmniError::Internal("virtio service seq poisoned".into()))?;
        *seq_guard = seq_guard.wrapping_add(1);
        let seq = *seq_guard;

        let mut command = [0u8; COMMAND_BYTES];
        command[0..8].copy_from_slice(&seq.to_le_bytes());
        command[8..12].copy_from_slice(&(descs.len() as u32).to_le_bytes());
        command[12..16].copy_from_slice(&u32::from(queue).to_le_bytes());
        for (index, desc) in descs.iter().enumerate() {
            let base = 24 + index * 16;
            command[base..base + 8].copy_from_slice(&desc.addr.to_le_bytes());
            command[base + 8..base + 12].copy_from_slice(&desc.len.to_le_bytes());
            command[base + 12..base + 16].copy_from_slice(&desc.flags.to_le_bytes());
        }
        self.dram
            .write_bulk(self.shared_offset + M5D_CMD_OFFSET, &command)?;

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut completion = [0u8; COMPLETION_BYTES];
            self.dram
                .read_bulk(self.shared_offset + M5D_CMP_OFFSET, &mut completion)?;
            let done = u64::from_le_bytes(completion[0..8].try_into().unwrap());
            if done == seq {
                return Ok(u32::from_le_bytes(completion[8..12].try_into().unwrap()));
            }
            if Instant::now() >= deadline {
                return Err(OmniError::Internal(format!(
                    "inner virtio service timed out (seq {seq})"
                )));
            }
            thread::sleep(Duration::from_micros(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_completion_handshake() {
        let dram = Arc::new(Dram::new("m5d-test", 0x10_0000));
        let service = Arc::new(VirtioService::new(Arc::clone(&dram), 0));
        let worker_dram = Arc::clone(&dram);
        let worker = thread::spawn(move || {
            let mut ready = [0u8; 16];
            ready[0..8].copy_from_slice(&M5D_READY_MAGIC.to_le_bytes());
            ready[8..12].copy_from_slice(&M5D_VERSION.to_le_bytes());
            worker_dram.write_bulk(M5D_READY_OFFSET, &ready).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let mut command = [0u8; 8];
                worker_dram.read_bulk(M5D_CMD_OFFSET, &mut command).unwrap();
                let seq = u64::from_le_bytes(command);
                if seq != 0 {
                    let mut completion = [0u8; COMPLETION_BYTES];
                    completion[0..8].copy_from_slice(&seq.to_le_bytes());
                    completion[8..12].copy_from_slice(&7u32.to_le_bytes());
                    worker_dram.write_bulk(M5D_CMP_OFFSET, &completion).unwrap();
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("test service did not receive a command");
                }
                thread::sleep(Duration::from_micros(50));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !service.ready() {
            assert!(Instant::now() < deadline, "service did not become ready");
            thread::sleep(Duration::from_micros(50));
        }
        let used = service
            .submit(
                0,
                &[VirtioChainDesc {
                    addr: 0,
                    len: 16,
                    flags: 0,
                }],
            )
            .unwrap();
        assert_eq!(used, 7);
        worker.join().unwrap();
    }
}
