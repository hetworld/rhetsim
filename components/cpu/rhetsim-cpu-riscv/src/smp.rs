//! Shared state for opt-in MTTCG hart threads.
//!
//! AMO/LR/SC instructions exit the JIT and run in the interpreter. Under MTTCG
//! they must be serialized across harts and SC must not succeed after another
//! hart's atomic operation. The monitor below provides both: a process-wide
//! mutex for atomic-op execution and an epoch that invalidates outstanding LR
//! reservations whenever any AMO/SC completes. Spurious SC failure is
//! architecturally allowed; a lost AMO is not.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Copy, Debug)]
struct Reservation {
    pa: u64,
    size: u8,
    value: u64,
    epoch: u64,
}

pub struct MonitorState {
    epoch: u64,
    reservations: HashMap<u64, Reservation>,
}

/// Global atomic-operation monitor shared by all MTTCG harts.
pub struct AtomicMonitor {
    state: Mutex<MonitorState>,
}

impl Default for AtomicMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomicMonitor {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MonitorState {
                epoch: 0,
                reservations: HashMap::new(),
            }),
        }
    }

    /// Lock the monitor. Poisoning is ignored: a panicking hart aborts the
    /// whole run, and shutdown must not deadlock on a poisoned mutex.
    pub fn lock(&self) -> MutexGuard<'_, MonitorState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl MonitorState {
    /// Record a completed AMO; invalidates outstanding SC windows.
    pub fn amo_done(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Record a successful SC.
    pub fn sc_done(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Record an LR reservation for `hart` on physical address `pa`.
    pub fn reserve(&mut self, hart: u64, pa: u64, size: u8, value: u64) {
        self.reservations.insert(
            hart,
            Reservation {
                pa,
                size,
                value,
                epoch: self.epoch,
            },
        );
    }

    /// Return the value loaded by the matching LR if the reservation is still
    /// valid. A stale or mismatched reservation is dropped.
    pub fn check_reservation(&mut self, hart: u64, pa: u64, size: u8) -> Option<u64> {
        let res = *self.reservations.get(&hart)?;
        if res.pa != pa || res.size != size || res.epoch != self.epoch {
            self.reservations.remove(&hart);
            return None;
        }
        Some(res.value)
    }

    pub fn clear(&mut self, hart: u64) {
        self.reservations.remove(&hart);
    }
}
