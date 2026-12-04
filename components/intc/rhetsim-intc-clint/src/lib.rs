//! RISC-V CLINT (Core Local Interruptor)
//!
//! Memory map (per-hart, up to 4095 harts):
//!   0x0000 ..= 0x3FFF  msip[hart]      (4 bytes each, bit 0 = MSIP)
//!   0x4000 ..= 0xBFF7  mtimecmp[hart]   (8 bytes each)
//!   0xBFF8 ..= 0xBFFF  mtime            (8 bytes, shared)
//!
//! Total size: 0xC000 (48 KiB)

use rhetsim_core::diag::trace as trace_cat;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::{IrqLineSource, IrqSink};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_core::wake::WakeHook;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const MSIP_BASE: u64 = 0x0000;
const MTIMECMP_BASE: u64 = 0x4000;
const MTIME_OFFSET: u64 = 0xBFF8;
const CLINT_SIZE: u64 = 0xC000;
const MAX_HARTS: usize = 4095;

pub struct Clint {
    id: UnitId,
    base: u64,
    num_harts: usize,
    mtime: Arc<AtomicU64>,
    msip: RwLock<Vec<u32>>,
    mtimecmp: RwLock<Vec<u64>>,
    wake_hook: Mutex<Option<WakeHook>>,
}

impl Clint {
    pub fn new(id: &str, num_harts: usize, base: u64) -> Self {
        assert!(num_harts > 0 && num_harts <= MAX_HARTS);
        Self {
            id: UnitId::new(id),
            base,
            num_harts,
            mtime: Arc::new(AtomicU64::new(0)),
            msip: RwLock::new(vec![0u32; num_harts]),
            mtimecmp: RwLock::new(vec![u64::MAX; num_harts]),
            wake_hook: Mutex::new(None),
        }
    }

    /// Shared handle to the CLINT's `mtime` atomic. The MTTCG runtime uses the
    /// same atomic as its platform clock so `time`, Sstc and MTIP agree.
    pub fn shared_clock(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.mtime)
    }

    /// Install (or clear) the MTTCG wake hint. Unset in the default runtime.
    pub fn set_wake_hook(&self, hook: Option<WakeHook>) {
        let mut slot = self.wake_hook.lock().unwrap_or_else(|e| e.into_inner());
        *slot = hook;
    }

    fn notify_wake(&self) {
        let hook = {
            let slot = self.wake_hook.lock().unwrap_or_else(|e| e.into_inner());
            slot.clone()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn tick(&self, delta: u64) {
        self.mtime.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn mtime(&self) -> u64 {
        self.mtime.load(Ordering::Relaxed)
    }

    pub fn mtimecmp(&self, hart: usize) -> u64 {
        if hart >= self.num_harts {
            return u64::MAX;
        }
        self.mtimecmp.read().unwrap()[hart]
    }

    pub fn timer_pending(&self, hart: usize) -> bool {
        if hart >= self.num_harts {
            return false;
        }
        let mtime = self.mtime.load(Ordering::Relaxed);
        let mtimecmp = self.mtimecmp.read().unwrap();
        mtime >= mtimecmp[hart]
    }

    pub fn sw_pending(&self, hart: usize) -> bool {
        if hart >= self.num_harts {
            return false;
        }
        let msip = self.msip.read().unwrap();
        msip[hart] & 1 != 0
    }
}

/// CLINT 的 timer/software 输出线，可由 RISC-V CPU 轮询同步到 mip。
pub struct ClintLine {
    clint: Arc<Clint>,
    hart: usize,
    timer: bool,
}

impl ClintLine {
    pub fn new(clint: Arc<Clint>, hart: usize, timer: bool) -> Self {
        Self { clint, hart, timer }
    }
}

impl IrqLineSource for ClintLine {
    fn is_asserted(&self) -> bool {
        if self.timer {
            self.clint.timer_pending(self.hart)
        } else {
            self.clint.sw_pending(self.hart)
        }
    }
}

impl Unit for Clint {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "riscv-clint"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.mtime.store(0, Ordering::Relaxed);
        let mut msip = self
            .msip
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        msip.fill(0);
        let mut mtimecmp = self
            .mtimecmp
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        mtimecmp.fill(u64::MAX);
        Ok(())
    }
}

impl MemTarget for Clint {
    fn target_id(&self) -> u32 {
        0
    }
    fn base(&self) -> u64 {
        self.base
    }
    fn size(&self) -> u64 {
        CLINT_SIZE
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        if (MTIME_OFFSET..MTIME_OFFSET + 8).contains(&offset) {
            let mtime = self.mtime.load(Ordering::Relaxed);
            let byte_off = (offset - MTIME_OFFSET) as usize;
            return Ok(extract_bytes(mtime, byte_off, size));
        }

        if (MTIMECMP_BASE..MTIME_OFFSET).contains(&offset) {
            let rel = offset - MTIMECMP_BASE;
            let hart = (rel / 8) as usize;
            if hart < self.num_harts {
                let mtimecmp = self
                    .mtimecmp
                    .read()
                    .map_err(|e| OmniError::Internal(e.to_string()))?;
                let byte_off = (rel % 8) as usize;
                return Ok(extract_bytes(mtimecmp[hart], byte_off, size));
            }
        }

        if (MSIP_BASE..MTIMECMP_BASE).contains(&offset) {
            let rel = offset - MSIP_BASE;
            let hart = (rel / 4) as usize;
            if hart < self.num_harts {
                let msip = self
                    .msip
                    .read()
                    .map_err(|e| OmniError::Internal(e.to_string()))?;
                let byte_off = (rel % 4) as usize;
                return Ok(extract_bytes(msip[hart] as u64, byte_off, size));
            }
        }

        Ok(0)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        if (MTIME_OFFSET..MTIME_OFFSET + 8).contains(&offset) {
            let byte_off = (offset - MTIME_OFFSET) as usize;
            let mut old = self.mtime.load(Ordering::Relaxed);
            loop {
                let new = deposit_bytes(old, byte_off, size, val);
                match self.mtime.compare_exchange_weak(
                    old,
                    new,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        tracing::trace!(target: trace_cat::CLINT, mtime = new, "write mtime");
                        break;
                    }
                    Err(actual) => old = actual,
                }
            }
            self.notify_wake();
            return Ok(());
        }

        if (MTIMECMP_BASE..MTIME_OFFSET).contains(&offset) {
            let rel = offset - MTIMECMP_BASE;
            let hart = (rel / 8) as usize;
            if hart < self.num_harts {
                let mut mtimecmp = self
                    .mtimecmp
                    .write()
                    .map_err(|e| OmniError::Internal(e.to_string()))?;
                let byte_off = (rel % 8) as usize;
                mtimecmp[hart] = deposit_bytes(mtimecmp[hart], byte_off, size, val);
                tracing::trace!(
                    target: trace_cat::CLINT,
                    hart,
                    mtimecmp = format_args!("0x{:016X}", mtimecmp[hart]),
                    "write mtimecmp"
                );
            }
            self.notify_wake();
            return Ok(());
        }

        if (MSIP_BASE..MTIMECMP_BASE).contains(&offset) {
            let rel = offset - MSIP_BASE;
            let hart = (rel / 4) as usize;
            if hart < self.num_harts {
                let mut msip = self
                    .msip
                    .write()
                    .map_err(|e| OmniError::Internal(e.to_string()))?;
                msip[hart] = (val as u32) & 1;
                tracing::trace!(target: trace_cat::CLINT, hart, msip = msip[hart], "write msip");
            }
            self.notify_wake();
            return Ok(());
        }

        Ok(())
    }
}

impl IrqSink for Clint {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        let hart = irq_num as usize;
        if hart >= self.num_harts {
            return Err(OmniError::IrqNotFound(format!(
                "hart {} out of range",
                hart
            )));
        }
        {
            let mut msip = self
                .msip
                .write()
                .map_err(|e| OmniError::Internal(e.to_string()))?;
            msip[hart] |= 1;
        }
        tracing::trace!(target: trace_cat::CLINT, hart, "raise msip");
        self.notify_wake();
        Ok(())
    }

    fn lower(&self, irq_num: u32) -> OmniResult<()> {
        let hart = irq_num as usize;
        if hart >= self.num_harts {
            return Err(OmniError::IrqNotFound(format!(
                "hart {} out of range",
                hart
            )));
        }
        {
            let mut msip = self
                .msip
                .write()
                .map_err(|e| OmniError::Internal(e.to_string()))?;
            msip[hart] &= !1;
        }
        tracing::trace!(target: trace_cat::CLINT, hart, "lower msip");
        self.notify_wake();
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        self.num_harts as u32
    }
}

fn extract_bytes(val: u64, byte_off: usize, size: MemAccessSize) -> u64 {
    let shift = byte_off * 8;
    match size {
        MemAccessSize::U8 => (val >> shift) & 0xFF,
        MemAccessSize::U16 => (val >> shift) & 0xFFFF,
        MemAccessSize::U32 => (val >> shift) & 0xFFFF_FFFF,
        MemAccessSize::U64 | MemAccessSize::U128 => val >> shift,
    }
}

fn deposit_bytes(old: u64, byte_off: usize, size: MemAccessSize, val: u64) -> u64 {
    let shift = byte_off * 8;
    let mask: u64 = match size {
        MemAccessSize::U8 => 0xFF << shift,
        MemAccessSize::U16 => 0xFFFF << shift,
        MemAccessSize::U32 => 0xFFFF_FFFF << shift,
        MemAccessSize::U64 | MemAccessSize::U128 => !0u64,
    };
    (old & !mask) | ((val << shift) & mask)
}

pub fn register() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mtime_tick() {
        let clint = Clint::new("clint0", 1, 0x200_0000);
        assert_eq!(clint.mtime(), 0);
        clint.tick(100);
        assert_eq!(clint.mtime(), 100);
        clint.tick(50);
        assert_eq!(clint.mtime(), 150);
    }

    #[test]
    fn test_mtime_read_write() {
        let clint = Clint::new("clint0", 1, 0x200_0000);
        clint
            .write(MTIME_OFFSET, MemAccessSize::U64, 0x12345678_ABCDEF00)
            .unwrap();
        let val = clint.read(MTIME_OFFSET, MemAccessSize::U64).unwrap();
        assert_eq!(val, 0x12345678_ABCDEF00);
    }

    #[test]
    fn test_mtimecmp_timer_pending() {
        let clint = Clint::new("clint0", 2, 0x200_0000);
        assert!(!clint.timer_pending(0));

        clint.write(MTIMECMP_BASE, MemAccessSize::U64, 100).unwrap();
        assert!(!clint.timer_pending(0));

        clint.tick(100);
        assert!(clint.timer_pending(0));
        assert!(!clint.timer_pending(1));
    }

    #[test]
    fn test_msip() {
        let clint = Clint::new("clint0", 2, 0x200_0000);
        assert!(!clint.sw_pending(0));

        clint.write(MSIP_BASE, MemAccessSize::U32, 1).unwrap();
        assert!(clint.sw_pending(0));
        assert!(!clint.sw_pending(1));

        clint.write(MSIP_BASE + 4, MemAccessSize::U32, 1).unwrap();
        assert!(clint.sw_pending(1));

        clint.write(MSIP_BASE, MemAccessSize::U32, 0).unwrap();
        assert!(!clint.sw_pending(0));
    }

    #[test]
    fn test_irq_sink() {
        let clint = Clint::new("clint0", 2, 0x200_0000);
        clint.raise(0).unwrap();
        assert!(clint.sw_pending(0));
        clint.lower(0).unwrap();
        assert!(!clint.sw_pending(0));
    }

    #[test]
    fn test_reset() {
        let mut clint = Clint::new("clint0", 1, 0x200_0000);
        clint.tick(500);
        clint.write(MSIP_BASE, MemAccessSize::U32, 1).unwrap();
        clint.write(MTIMECMP_BASE, MemAccessSize::U64, 42).unwrap();

        clint.reset().unwrap();
        assert_eq!(clint.mtime(), 0);
        assert!(!clint.sw_pending(0));
        assert!(!clint.timer_pending(0));
    }

    #[test]
    fn test_partial_access() {
        let clint = Clint::new("clint0", 1, 0x200_0000);
        clint
            .write(MTIME_OFFSET, MemAccessSize::U32, 0xDEADBEEF)
            .unwrap();
        let lo = clint.read(MTIME_OFFSET, MemAccessSize::U32).unwrap();
        assert_eq!(lo, 0xDEADBEEF);

        clint
            .write(MTIME_OFFSET + 4, MemAccessSize::U32, 0xCAFEBABE)
            .unwrap();
        let full = clint.read(MTIME_OFFSET, MemAccessSize::U64).unwrap();
        assert_eq!(full, 0xCAFEBABE_DEADBEEF);
    }

    #[test]
    fn test_shared_clock_is_mtime() {
        let clint = Clint::new("clint0", 1, 0x200_0000);
        let clock = clint.shared_clock();
        clock.fetch_add(7, Ordering::Relaxed);
        assert_eq!(clint.mtime(), 7);
        clint.tick(3);
        assert_eq!(clock.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn test_wake_hook_fires_on_state_changes() {
        use std::sync::atomic::AtomicUsize;

        let clint = Clint::new("clint0", 1, 0x200_0000);
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        clint.set_wake_hook(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })));
        clint.write(MSIP_BASE, MemAccessSize::U32, 1).unwrap();
        clint.write(MTIMECMP_BASE, MemAccessSize::U64, 10).unwrap();
        clint.write(MTIME_OFFSET, MemAccessSize::U64, 1).unwrap();
        clint.raise(0).unwrap();
        assert!(count.load(Ordering::Relaxed) >= 4);
        clint.set_wake_hook(None);
    }

    #[test]
    fn test_concurrent_partial_mtime_writes() {
        use std::thread;

        let clint = Arc::new(Clint::new("clint0", 1, 0x200_0000));
        let mut handles = Vec::new();
        for i in 0..8u64 {
            let clint = Arc::clone(&clint);
            handles.push(thread::spawn(move || {
                clint
                    .write(MTIME_OFFSET + i, MemAccessSize::U8, 0x10 + i)
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let val = clint.read(MTIME_OFFSET, MemAccessSize::U64).unwrap();
        for i in 0..8u64 {
            assert_eq!((val >> (i * 8)) & 0xFF, 0x10 + i);
        }
    }
}
