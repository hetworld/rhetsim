//! virtio-rng device backend.
//!
//! The guest submits device-writable buffers and the device fills them from
//! the configured host entropy source (by default `/dev/urandom`).

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1};
use std::fs::File;
use std::io::Read;

const VIRTQ_DESC_F_WRITE: u16 = 2;

/// Host entropy source used to fill guest buffers.
pub trait RngSource: Send {
    fn fill(&mut self, buf: &mut [u8]) -> OmniResult<()>;
}

/// Reads entropy from the host's `/dev/urandom`.
pub struct Urandom {
    file: File,
}

impl Urandom {
    pub fn new() -> OmniResult<Self> {
        let file = File::open("/dev/urandom")
            .map_err(|error| OmniError::Internal(format!("open /dev/urandom: {error}")))?;
        Ok(Self { file })
    }
}

impl RngSource for Urandom {
    fn fill(&mut self, buf: &mut [u8]) -> OmniResult<()> {
        self.file
            .read_exact(buf)
            .map_err(|error| OmniError::Internal(format!("read /dev/urandom: {error}")))
    }
}

/// virtio-rng (device ID 4, one queue, no config space fields).
pub struct VirtioRng {
    source: Box<dyn RngSource>,
}

impl VirtioRng {
    pub fn new() -> OmniResult<Self> {
        Ok(Self {
            source: Box::new(Urandom::new()?),
        })
    }

    pub fn with_source(source: Box<dyn RngSource>) -> Self {
        Self { source }
    }
}

impl VirtioBackend for VirtioRng {
    fn device_type(&self) -> u16 {
        4
    }

    fn class_code(&self) -> u32 {
        0x00_ff_00
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn num_queues(&self) -> u16 {
        1
    }

    fn config_read(&self, _offset: u64) -> u8 {
        0
    }

    fn handle(
        &mut self,
        _queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        let mut written = 0u32;
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE == 0 {
                continue;
            }
            let mut data = vec![0u8; desc.len as usize];
            self.source.fill(&mut data)?;
            mem.write_guest(desc.addr, &data)?;
            written = written.saturating_add(desc.len);
        }
        Ok(Some(written))
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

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

    struct FixedSource(u8);

    impl RngSource for FixedSource {
        fn fill(&mut self, buf: &mut [u8]) -> OmniResult<()> {
            buf.fill(self.0);
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct SharedSource(Arc<Mutex<Vec<u8>>>);

    impl RngSource for SharedSource {
        fn fill(&mut self, buf: &mut [u8]) -> OmniResult<()> {
            buf.fill(0x5a);
            self.0.lock().unwrap().extend_from_slice(&[0x5a; 4]);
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
    fn config_and_features() {
        let rng = VirtioRng::with_source(Box::new(FixedSource(0x5a)));
        assert_eq!(rng.device_type(), 4);
        assert_eq!(rng.features(), VIRTIO_F_VERSION_1);
        assert_eq!(rng.num_queues(), 1);
        assert_eq!(rng.config_read(0), 0);
    }

    #[test]
    fn fills_every_writable_buffer() {
        let mut rng = VirtioRng::with_source(Box::new(FixedSource(0x5a)));
        let mem = TestMem::new(0x2000);
        let chain = [descriptor(0x1000, 16, true), descriptor(0x1100, 32, true)];
        assert_eq!(rng.handle(0, &chain, &mem).unwrap(), Some(48));
        assert_eq!(mem.read_guest(0x1000, 16).unwrap(), vec![0x5a; 16]);
        assert_eq!(mem.read_guest(0x1100, 32).unwrap(), vec![0x5a; 32]);
    }

    #[test]
    fn urandom_fills_and_skips_read_only_buffers() {
        let mut rng = VirtioRng::new().unwrap();
        let mem = TestMem::new(0x2000);
        let chain = [descriptor(0x1000, 8, false), descriptor(0x1100, 16, true)];
        assert_eq!(rng.handle(0, &chain, &mem).unwrap(), Some(16));
        assert_eq!(mem.read_guest(0x1000, 8).unwrap(), vec![0; 8]);
        let random = mem.read_guest(0x1100, 16).unwrap();
        assert!(random.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn shared_source_receives_fill_requests() {
        let source = SharedSource::default();
        let mut rng = VirtioRng::with_source(Box::new(source.clone()));
        let mem = TestMem::new(0x2000);
        let chain = [descriptor(0x1000, 4, true)];
        rng.handle(0, &chain, &mem).unwrap();
        assert_eq!(&*source.0.lock().unwrap(), &[0x5a; 4]);
    }
}
