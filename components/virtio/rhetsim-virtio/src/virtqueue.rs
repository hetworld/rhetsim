//! Split virtqueue engine shared by the virtio-pci and virtio-mmio transports.
//!
//! Both transports use the same descriptor/avail/used ring layout; the queue
//! state lives in the transport (MMIO registers or PCI common config) and the
//! engine in [`process_available`] walks the available ring, invokes the device
//! backend and publishes completions through the used ring.

use crate::pci::{VirtioBackend, VirtioDesc};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::GuestMem;
use std::sync::atomic::{fence, Ordering};

pub const VIRTQ_DESC_F_NEXT: u16 = 1;

/// Read a 16-bit little-endian value from guest memory.
pub fn read_u16(mem: &dyn GuestMem, addr: u64) -> OmniResult<u16> {
    let bytes = mem.read_guest(addr, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Walk one descriptor chain starting at `head`.
pub fn read_chain(mem: &dyn GuestMem, desc: u64, head: u16) -> OmniResult<Vec<VirtioDesc>> {
    let mut chain = Vec::new();
    let mut index = head;
    for _ in 0..64 {
        let table_entry = desc + u64::from(index) * 16;
        let bytes = mem.read_guest(table_entry, 16)?;
        let descriptor = VirtioDesc {
            addr: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            len: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            flags: u16::from_le_bytes(bytes[12..14].try_into().unwrap()),
        };
        let next = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
        chain.push(descriptor);
        if descriptor.flags & VIRTQ_DESC_F_NEXT == 0 {
            return Ok(chain);
        }
        index = next;
    }
    Err(OmniError::InvalidConfig(
        "virtio descriptor chain too long".into(),
    ))
}

/// Drain the available ring of one queue.
///
/// Returns the updated `last_avail` index and whether any descriptor chain was
/// completed. Guest-memory or backend errors stop the walk; the transport can
/// retry on the next notification.
#[allow(clippy::too_many_arguments)]
pub fn process_available(
    backend: &mut dyn VirtioBackend,
    mem: &dyn GuestMem,
    queue_index: u16,
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    mut last_avail: u16,
) -> (u16, bool) {
    if desc == 0 || avail == 0 || used == 0 {
        return (last_avail, false);
    }
    let avail_idx = match read_u16(mem, avail + 2) {
        Ok(value) => value,
        Err(_) => return (last_avail, false),
    };
    let mut processed = false;
    for _ in 0..size {
        if last_avail == avail_idx {
            break;
        }
        let slot = avail + 4 + u64::from(last_avail % size) * 2;
        let head = match read_u16(mem, slot) {
            Ok(value) => value,
            Err(_) => break,
        };
        let chain = match read_chain(mem, desc, head) {
            Ok(chain) => chain,
            Err(_) => break,
        };
        let used_len = match backend.handle(queue_index, &chain, mem) {
            Ok(Some(len)) => len,
            Ok(None) => break,
            Err(_) => break,
        };
        let used_idx = match read_u16(mem, used + 2) {
            Ok(value) => value,
            Err(_) => break,
        };
        let entry_slot = used + 4 + u64::from(used_idx % size) * 8;
        let mut entry = [0u8; 8];
        entry[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        entry[4..8].copy_from_slice(&used_len.to_le_bytes());
        let _ = mem.write_guest(entry_slot, &entry);
        let _ = mem.write_guest(used + 2, &used_idx.wrapping_add(1).to_le_bytes());
        fence(Ordering::SeqCst);
        last_avail = last_avail.wrapping_add(1);
        processed = true;
    }
    (last_avail, processed)
}
