//! Aperture exposing outer guest RAM to the inner SoC.
//!
//! The inner address `HOST_WINDOW_BASE + gpa` maps the outer guest physical
//! address `gpa`. The window is only installed in the M5-D inner-service
//! mode; the inner Linux `/dev/mem` service uses it to walk virtqueues.

use crate::regs::HOST_WINDOW_BASE;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemTarget};
use std::sync::Arc;

pub(crate) struct HostMemWindow {
    guest: Arc<dyn GuestMem>,
    size: u64,
}

impl HostMemWindow {
    pub(crate) fn new(guest: Arc<dyn GuestMem>, size: u64) -> Self {
        Self { guest, size }
    }

    fn access_len(size: MemAccessSize) -> usize {
        match size {
            MemAccessSize::U8 => 1,
            MemAccessSize::U16 => 2,
            MemAccessSize::U32 => 4,
            MemAccessSize::U64 => 8,
            MemAccessSize::U128 => 16,
        }
    }
}

impl MemTarget for HostMemWindow {
    fn target_id(&self) -> u32 {
        2
    }

    fn base(&self) -> u64 {
        HOST_WINDOW_BASE
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let len = Self::access_len(size);
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| OmniError::AddressNotMapped(HOST_WINDOW_BASE + offset))?;
        if end > self.size {
            return Err(OmniError::AddressNotMapped(HOST_WINDOW_BASE + offset));
        }
        let bytes = self.guest.read_guest(offset, len)?;
        Ok(u64::from_le_bytes(
            bytes
                .iter()
                .copied()
                .chain(std::iter::repeat(0))
                .take(8)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        ))
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let len = Self::access_len(size);
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| OmniError::AddressNotMapped(HOST_WINDOW_BASE + offset))?;
        if end > self.size {
            return Err(OmniError::AddressNotMapped(HOST_WINDOW_BASE + offset));
        }
        let bytes = val.to_le_bytes();
        if len > bytes.len() {
            let mut wide = [0u8; 16];
            wide[..bytes.len()].copy_from_slice(&bytes);
            self.guest.write_guest(offset, &wide[..len])
        } else {
            self.guest.write_guest(offset, &bytes[..len])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::error::OmniError;
    use std::sync::Mutex;

    struct TestGuest {
        data: Mutex<Vec<u8>>,
    }

    impl TestGuest {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self {
                data: Mutex::new(vec![0; size]),
            })
        }
    }

    impl GuestMem for TestGuest {
        fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
            let start = addr as usize;
            let end = start
                .checked_add(len)
                .ok_or(OmniError::AddressNotMapped(addr))?;
            self.data
                .lock()
                .unwrap()
                .get(start..end)
                .map(|bytes| bytes.to_vec())
                .ok_or(OmniError::AddressNotMapped(addr))
        }

        fn write_guest(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
            let start = addr as usize;
            let end = start
                .checked_add(data.len())
                .ok_or(OmniError::AddressNotMapped(addr))?;
            let mut mem = self.data.lock().unwrap();
            let dst = mem
                .get_mut(start..end)
                .ok_or(OmniError::AddressNotMapped(addr))?;
            dst.copy_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn aperture_reads_and_writes_guest_ram() {
        let guest = TestGuest::new(0x1000);
        let window = HostMemWindow::new(guest, 0x1000);
        window
            .write(0x100, MemAccessSize::U32, 0x1234_5678)
            .unwrap();
        assert_eq!(window.read(0x100, MemAccessSize::U32).unwrap(), 0x1234_5678);
        window
            .write(0x200, MemAccessSize::U64, 0x1122_3344_5566_7788)
            .unwrap();
        assert_eq!(
            window.read(0x200, MemAccessSize::U64).unwrap(),
            0x1122_3344_5566_7788
        );
        assert!(window.read(0x1000, MemAccessSize::U8).is_err());
    }
}
