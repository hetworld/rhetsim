//! DMA register block, IOMMU-lite whitelist and the single in-flight DMA
//! worker for the heterogeneous SoC endpoint.

use crate::msix::queue_msi;
use crate::regs::*;
use crate::State;
use rhetsim_core::checker::{Checker, Violation};
use rhetsim_core::mem::{GuestMem, MemAccessKind, MemAccessSize, MemTarget};
use rhetsim_mem_dram::Dram;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

#[derive(Clone, Copy, Debug)]
pub(crate) struct DmaRegs {
    pub host_addr: u64,
    pub inner_addr: u64,
    pub len: u32,
    pub op: u32,
    pub ctrl: u32,
    pub status: u32,
    pub seq: u32,
    pub xferred: u32,
    pub err_addr: u64,
    /// DMA-safe inner range size: 15 MiB for the bare-metal dataplane and
    /// one shared window for the OpenSBI/Linux mode.
    pub inner_size: u32,
}

impl Default for DmaRegs {
    fn default() -> Self {
        Self {
            host_addr: 0,
            inner_addr: 0,
            len: 0,
            op: 0,
            ctrl: 0,
            status: 0,
            seq: 0,
            xferred: 0,
            err_addr: 0,
            inner_size: DMA_INNER_SIZE,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DmaJob {
    host_addr: u64,
    inner_addr: u64,
    len: u32,
    op: u32,
    irq_en: bool,
}

pub(crate) struct DmaContext {
    state: Arc<Mutex<State>>,
    dram: Arc<Dram>,
    guest: Option<Arc<dyn GuestMem>>,
    guest_size: u64,
    job: Mutex<Option<DmaJob>>,
    cv: Condvar,
    stop: Arc<AtomicBool>,
}

impl DmaRegs {
    pub(crate) fn read_byte(&self, offset: u64) -> u8 {
        match offset {
            0x100..=0x103 => DMA_ID.to_le_bytes()[(offset - 0x100) as usize],
            0x104..=0x107 => DMA_VERSION.to_le_bytes()[(offset - 0x104) as usize],
            0x108..=0x10f => dma_caps(self.inner_size).to_le_bytes()[(offset - 0x108) as usize],
            0x110..=0x117 => self.host_addr.to_le_bytes()[(offset - 0x110) as usize],
            0x118..=0x11f => self.inner_addr.to_le_bytes()[(offset - 0x118) as usize],
            0x120..=0x123 => self.len.to_le_bytes()[(offset - 0x120) as usize],
            0x124..=0x127 => self.op.to_le_bytes()[(offset - 0x124) as usize],
            0x128..=0x12b => self.ctrl.to_le_bytes()[(offset - 0x128) as usize],
            0x12c..=0x12f => self.status.to_le_bytes()[(offset - 0x12c) as usize],
            0x130..=0x133 => self.seq.to_le_bytes()[(offset - 0x130) as usize],
            0x134..=0x137 => self.xferred.to_le_bytes()[(offset - 0x134) as usize],
            0x138..=0x13f => self.err_addr.to_le_bytes()[(offset - 0x138) as usize],
            0x140..=0x147 => DMA_INNER_BASE.to_le_bytes()[(offset - 0x140) as usize],
            0x148..=0x14b => self.inner_size.to_le_bytes()[(offset - 0x148) as usize],
            _ => 0,
        }
    }

    /// Apply a byte-wise MMIO write. Returns true when CTRL.START was set.
    pub(crate) fn write_bytes(&mut self, offset: u64, data: &[u8]) -> bool {
        for (index, byte) in data.iter().enumerate() {
            let at = offset + index as u64;
            match at {
                0x110..=0x117 => write_u64_byte(&mut self.host_addr, at - 0x110, *byte),
                0x118..=0x11f => write_u64_byte(&mut self.inner_addr, at - 0x118, *byte),
                0x120..=0x123 => write_u32_byte(&mut self.len, at - 0x120, *byte),
                0x124..=0x127 => write_u32_byte(&mut self.op, at - 0x124, *byte),
                0x128..=0x12b => write_u32_byte(&mut self.ctrl, at - 0x128, *byte),
                _ => {}
            }
        }
        if self.ctrl & DMA_CTRL_START != 0 {
            self.ctrl &= !DMA_CTRL_START;
            true
        } else {
            false
        }
    }
}

fn write_u64_byte(value: &mut u64, index: u64, byte: u8) {
    let mut bytes = value.to_le_bytes();
    bytes[index as usize] = byte;
    *value = u64::from_le_bytes(bytes);
}

fn write_u32_byte(value: &mut u32, index: u64, byte: u8) {
    let mut bytes = value.to_le_bytes();
    bytes[index as usize] = byte;
    *value = u32::from_le_bytes(bytes);
}

fn whitelist_entry(state: &State, slot: usize) -> Option<(u64, u64, u32)> {
    let offset = slot * WHITELIST_ENTRY_BYTES as usize;
    let base = u64::from_le_bytes(state.whitelist[offset..offset + 8].try_into().ok()?);
    let len = u64::from_le_bytes(state.whitelist[offset + 8..offset + 16].try_into().ok()?);
    let flags = u32::from_le_bytes(state.whitelist[offset + 16..offset + 20].try_into().ok()?);
    Some((base, len, flags))
}

fn whitelisted(state: &State, addr: u64, len: u64, flag: u32) -> bool {
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    (0..WHITELIST_SLOTS).any(|slot| {
        let Some((base, slot_len, flags)) = whitelist_entry(state, slot) else {
            return false;
        };
        let Some(slot_end) = base.checked_add(slot_len) else {
            return false;
        };
        flags & WL_VALID != 0 && flags & flag != 0 && addr >= base && end <= slot_end
    })
}

fn overlaps(addr: u64, end: u64, base: u64, limit: u64) -> bool {
    addr < limit && base < end
}

/// Inner metadata (legacy ring page and job queues) is not DMA-writable.
fn inner_reserved(addr: u64, len: u64) -> bool {
    let Some(end) = addr.checked_add(len) else {
        return true;
    };
    overlaps(addr, end, SHARED_WINDOW_BASE, RESERVED_HEAD_END)
        || overlaps(addr, end, JOB_QUEUE_BASE, JOB_QUEUE_END)
}

fn fail(regs: &mut DmaRegs, code: u32, err_addr: u64) {
    regs.status = status_value(code);
    regs.seq = regs.seq.wrapping_add(1);
    regs.xferred = 0;
    regs.err_addr = err_addr;
}

fn dma_size(len: u64) -> MemAccessSize {
    match len {
        0..=1 => MemAccessSize::U8,
        2..=3 => MemAccessSize::U16,
        4..=7 => MemAccessSize::U32,
        8..=15 => MemAccessSize::U64,
        _ => MemAccessSize::U128,
    }
}

/// Record a DMA rule violation without changing the status-code contract.
fn record_dma_violation(
    state: &State,
    rule: &'static str,
    addr: u64,
    len: u64,
    op: u32,
    detail: String,
) {
    let kind = if op == DMA_OP_COPY_D2H {
        MemAccessKind::Write
    } else {
        MemAccessKind::Read
    };
    state.dma_checker.record(Violation {
        rule,
        addr,
        size: dma_size(len),
        kind,
        initiator: state.device_id,
        detail,
    });
}

impl DmaContext {
    pub(crate) fn new(
        state: Arc<Mutex<State>>,
        dram: Arc<Dram>,
        guest: Option<Arc<dyn GuestMem>>,
        guest_size: u64,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state,
            dram,
            guest,
            guest_size,
            job: Mutex::new(None),
            cv: Condvar::new(),
            stop,
        })
    }

    pub(crate) fn spawn(self: &Arc<Self>) -> JoinHandle<()> {
        let context = Arc::clone(self);
        thread::spawn(move || context.worker())
    }

    /// Wake the worker and make it exit at the next safe point.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.cv.notify_all();
    }

    fn record_copy_violation(
        &self,
        rule: &'static str,
        addr: u64,
        len: u32,
        op: u32,
        detail: String,
    ) {
        if let Ok(state) = self.state.lock() {
            record_dma_violation(&state, rule, addr, u64::from(len), op, detail);
        }
    }

    /// Copy between an already-translated host PA and the inner DRAM.
    ///
    /// The caller (the per-VF IOMMU) validated the host IOVA; this helper
    /// still enforces the inner bounds and reserved regions and returns a
    /// DMA status code.
    pub(crate) fn copy_translated(
        &self,
        host_pa: u64,
        inner_addr: u64,
        len: u32,
        op: u32,
    ) -> Result<(), u32> {
        let Some(guest) = self.guest.as_ref() else {
            self.record_copy_violation(
                "dma_no_guest",
                0,
                len,
                op,
                "translated DMA without guest memory".into(),
            );
            return Err(STATUS_ENODEV);
        };
        if len == 0 {
            self.record_copy_violation("dma_len_zero", host_pa, len, op, "zero-length DMA".into());
            return Err(STATUS_EINVAL);
        }
        if op > DMA_OP_COPY_D2H {
            self.record_copy_violation(
                "dma_bad_op",
                0,
                len,
                op,
                format!("unsupported DMA op {op}"),
            );
            return Err(STATUS_EOPNOTSUPP);
        }
        let len64 = u64::from(len);
        if host_pa
            .checked_add(len64)
            .is_none_or(|host_end| host_end > self.guest_size)
        {
            self.record_copy_violation(
                "dma_host_out_of_bounds",
                host_pa,
                len,
                op,
                "host range outside guest memory".into(),
            );
            return Err(STATUS_ERANGE);
        }
        let inner_size = self
            .state
            .lock()
            .map(|state| state.dma.inner_size)
            .unwrap_or(0);
        let Some(inner_end) = inner_addr.checked_add(len64) else {
            self.record_copy_violation(
                "dma_range_overflow",
                inner_addr,
                len,
                op,
                "inner address range overflows".into(),
            );
            return Err(STATUS_ERANGE);
        };
        if inner_addr < DMA_INNER_BASE
            || inner_end > DMA_INNER_BASE + u64::from(inner_size)
            || inner_reserved(inner_addr, len64)
        {
            self.record_copy_violation(
                "dma_inner_out_of_bounds",
                inner_addr,
                len,
                op,
                "inner range outside the DMA window or reserved".into(),
            );
            return Err(STATUS_ERANGE);
        }
        let inner_off = inner_addr - INNER_DRAM_BASE;
        let mut done = 0usize;
        let mut buf = vec![0u8; DMA_CHUNK_BYTES];
        while done < len as usize {
            let n = (len as usize - done).min(DMA_CHUNK_BYTES);
            let host = host_pa + done as u64;
            let offset = inner_off + done as u64;
            let result = if op == DMA_OP_COPY_H2D {
                match guest.read_guest(host, n) {
                    Ok(bytes) => self.dram.write_bulk(offset, &bytes).map_err(|_| inner_addr),
                    Err(_) => Err(host),
                }
            } else {
                match self.dram.read_bulk(offset, &mut buf[..n]) {
                    Ok(()) => guest.write_guest(host, &buf[..n]).map_err(|_| host),
                    Err(_) => Err(inner_addr),
                }
            };
            match result {
                Ok(()) => done += n,
                Err(err_addr) => {
                    self.record_copy_violation(
                        "dma_copy_error",
                        err_addr,
                        len,
                        op,
                        format!("copy failed at {err_addr:#x} after {done} bytes"),
                    );
                    return Err(STATUS_EIO);
                }
            }
        }
        Ok(())
    }

    /// Validate the current registers and queue the job. Validation failures
    /// are terminal DMA completions (SEQ advances and vector 1 may fire).
    pub(crate) fn start(self: &Arc<Self>) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(e) => e.into_inner(),
        };
        if guard.dma.status & DMA_STATUS_BUSY != 0 {
            return;
        }
        let irq_en = guard.dma.ctrl & DMA_CTRL_IRQ_EN != 0;
        let len = u64::from(guard.dma.len);
        let op = guard.dma.op;
        let host_addr = guard.dma.host_addr;
        let inner_addr = guard.dma.inner_addr;

        let failure: Option<(&'static str, u32, u64)> = if self.guest.is_none() {
            Some(("dma_no_guest", STATUS_ENODEV, 0))
        } else if len == 0 {
            Some(("dma_len_zero", STATUS_EINVAL, host_addr))
        } else if op > DMA_OP_COPY_D2H {
            Some(("dma_bad_op", STATUS_EOPNOTSUPP, 0))
        } else {
            let host_end = host_addr.checked_add(len);
            let inner_end = inner_addr.checked_add(len);
            let required = if op == DMA_OP_COPY_H2D {
                WL_HOST_READ
            } else {
                WL_HOST_WRITE
            };
            match (host_end, inner_end) {
                (Some(host_end), Some(inner_end))
                    if host_end <= self.guest_size
                        && whitelisted(&guard, host_addr, len, required)
                        && inner_addr >= DMA_INNER_BASE
                        && inner_end <= DMA_INNER_BASE + u64::from(guard.dma.inner_size)
                        && !inner_reserved(inner_addr, len) =>
                {
                    None
                }
                (Some(host_end), Some(inner_end)) => {
                    if host_end > self.guest_size {
                        Some(("dma_host_out_of_bounds", STATUS_ERANGE, host_addr))
                    } else if !whitelisted(&guard, host_addr, len, required) {
                        Some(("dma_not_whitelisted", STATUS_ENOREG, host_addr))
                    } else if inner_addr < DMA_INNER_BASE
                        || inner_end > DMA_INNER_BASE + u64::from(guard.dma.inner_size)
                        || inner_reserved(inner_addr, len)
                    {
                        Some(("dma_inner_out_of_bounds", STATUS_ERANGE, inner_addr))
                    } else {
                        Some(("dma_range_overflow", STATUS_ERANGE, 0))
                    }
                }
                _ => Some(("dma_range_overflow", STATUS_ERANGE, 0)),
            }
        };

        if let Some((rule, code, err_addr)) = failure {
            record_dma_violation(
                &guard,
                rule,
                err_addr,
                len,
                op,
                format!("DMA start rejected ({rule})"),
            );
            fail(&mut guard.dma, code, err_addr);
            drop(guard);
            if irq_en {
                queue_msi(&self.state, 1);
            }
            return;
        }

        guard.dma.status = DMA_STATUS_BUSY;
        guard.dma.xferred = 0;
        guard.dma.err_addr = 0;
        let job = DmaJob {
            host_addr,
            inner_addr,
            len: guard.dma.len,
            op,
            irq_en,
        };
        drop(guard);
        if let Ok(mut slot) = self.job.lock() {
            *slot = Some(job);
            self.cv.notify_one();
        }
    }

    fn worker(&self) {
        loop {
            let job = {
                let mut slot = match self.job.lock() {
                    Ok(slot) => slot,
                    Err(e) => e.into_inner(),
                };
                while slot.is_none() {
                    if self.stop.load(Ordering::Acquire) {
                        return;
                    }
                    slot = match self.cv.wait(slot) {
                        Ok(slot) => slot,
                        Err(e) => e.into_inner(),
                    };
                }
                if self.stop.load(Ordering::Acquire) {
                    return;
                }
                slot.take().expect("job slot checked")
            };
            self.run_job(job);
        }
    }

    fn run_job(&self, job: DmaJob) {
        let Some(guest) = self.guest.as_ref() else {
            return;
        };
        let len = job.len as usize;
        let inner_off = job.inner_addr - INNER_DRAM_BASE;
        let mut done = 0usize;
        let mut error: Option<(u32, u64)> = None;
        let mut buf = vec![0u8; DMA_CHUNK_BYTES];

        while done < len {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let n = (len - done).min(DMA_CHUNK_BYTES);
            let host = job.host_addr + done as u64;
            let inner = job.inner_addr + done as u64;
            let dram_offset = inner_off + done as u64;
            let result = if job.op == DMA_OP_COPY_H2D {
                match guest.read_guest(host, n) {
                    Ok(bytes) => self.dram.write_bulk(dram_offset, &bytes).map_err(|_| inner),
                    Err(_) => Err(host),
                }
            } else {
                match self.dram.read_bulk(dram_offset, &mut buf[..n]) {
                    Ok(()) => guest.write_guest(host, &buf[..n]).map_err(|_| host),
                    Err(_) => Err(inner),
                }
            };
            match result {
                Ok(()) => done += n,
                Err(err_addr) => {
                    error = Some((STATUS_EIO, err_addr));
                    break;
                }
            }
        }

        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(e) => e.into_inner(),
        };
        if let Some((code, err_addr)) = error {
            record_dma_violation(
                &guard,
                "dma_copy_error",
                err_addr,
                u64::from(job.len),
                job.op,
                format!("DMA copy failed at {err_addr:#x}"),
            );
            guard.dma.status = status_value(code);
            guard.dma.xferred = done as u32;
            guard.dma.err_addr = err_addr;
        } else {
            guard.dma.status = DMA_STATUS_DONE;
            guard.dma.xferred = done as u32;
            guard.dma.err_addr = 0;
        }
        guard.dma.seq = guard.dma.seq.wrapping_add(1);
        let irq_en = job.irq_en;
        drop(guard);
        if irq_en {
            queue_msi(&self.state, 1);
        }
    }
}
