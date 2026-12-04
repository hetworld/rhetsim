//! MSI-X helpers for the heterogeneous SoC endpoint.
//!
//! Vector 0 is the firmware ring/doorbell notification; vector 1 is the DMA
//! completion. The table/PBA offsets and the M1-M3 vector-0 layout are
//! unchanged.

use crate::regs::MSIX_VECTORS;
use crate::State;
use rhetsim_core::iommu::DeviceId;
use rhetsim_core::irq::MsiDesc;
use std::sync::{Arc, Mutex};

fn msix_control(state: &State) -> u16 {
    state.config.read(0x42, 2) as u16
}

fn entry_masked(state: &State, vector: usize) -> bool {
    let base = vector * 16;
    let control = u32::from_le_bytes(state.msix_table[base + 12..base + 16].try_into().unwrap());
    control & 1 != 0
}

fn entry_desc(state: &State, vector: usize) -> MsiDesc {
    let base = vector * 16;
    let addr = u64::from_le_bytes(state.msix_table[base..base + 8].try_into().unwrap());
    let data = u32::from_le_bytes(state.msix_table[base + 8..base + 12].try_into().unwrap());
    MsiDesc {
        addr,
        data,
        vector: vector as u32,
    }
}

/// Queue one MSI-X vector. If the function or entry is masked (or MSI-X is
/// globally disabled), set the PBA bit and leave delivery to `flush_pending`.
/// The actual `send_msi` call runs without the state lock.
pub(crate) fn queue_msi(state: &Arc<Mutex<State>>, vector: usize) {
    if vector >= MSIX_VECTORS {
        return;
    }
    let bit = 1u16 << vector;
    let (sender, desc) = {
        let Ok(mut guard) = state.lock() else {
            return;
        };
        let control = msix_control(&guard);
        if control & 0x8000 == 0 || control & 0x4000 != 0 || entry_masked(&guard, vector) {
            guard.msix_pending |= bit;
            return;
        }
        guard.msix_pending &= !bit;
        let device = DeviceId(guard.device_id);
        let desc = if guard.irq_remap.has_entries(device) {
            match guard.irq_remap.lookup(device, vector as u32) {
                Ok(desc) => desc,
                Err(_) => {
                    // A programmed remap table is authoritative: a missing or
                    // masked vector stays pending instead of silently using
                    // the guest table.
                    guard.msix_pending |= bit;
                    return;
                }
            }
        } else {
            entry_desc(&guard, vector)
        };
        (Arc::clone(&guard.msi), desc)
    };
    if sender.send_msi(&desc).is_err() {
        if let Ok(mut guard) = state.lock() {
            guard.msix_pending |= bit;
        }
    }
}

/// Retry every PBA-pending vector after an unmask or MSI-X enable.
pub(crate) fn flush_pending(state: &Arc<Mutex<State>>) {
    let pending = state.lock().map(|guard| guard.msix_pending).unwrap_or(0);
    for vector in 0..MSIX_VECTORS {
        if pending & (1u16 << vector) != 0 {
            queue_msi(state, vector);
        }
    }
}

/// Read the PBA as a 64-bit little-endian value (only the low two bits used).
pub(crate) fn pba(state: &State) -> u64 {
    u64::from(state.msix_pending)
}
