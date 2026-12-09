//! K230 AI2D functional model.
//!
//! The runtime writes nine 128-bit registers through `/dev/mem` (four 32-bit
//! stores per register, low to high) and starts a job by setting bit 31 of the
//! last word at `0x8C`. Completion raises PLIC source 191; the kernel driver
//! acknowledges by writing `1,0,0,0` at `0xA0`.
//!
//! K3.0 modelled the register file, the trigger/ack handshake and the
//! interrupt; K3.2 adds the functional resize/pad pipeline (see `job`): a
//! trigger runs the programmed tile synchronously, exactly like the KPU
//! enable path, and unsupported configurations report `intr_num = 2`
//! instead of hanging.

pub mod job;
pub mod metrics;
pub mod work;

pub use job::{decode, execute, Config, Outcome};
pub use work::{measure, Ai2dWork};

use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::metrics::{MetricDesc, MetricSample, MetricsSource};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::sync::{Arc, OnceLock, RwLock};

/// MMIO window size.
pub const MMIO_SIZE: u64 = 0x400;

/// Last 32-bit word of the `calc_enable` group; bit 31 triggers the job.
pub const REG_CALC_ENABLE_WORD: u64 = 0x8C;
/// Interrupt number (u16): 0 ok, 1 timeout, 2 write exception.
pub const REG_INTR_NUM: u64 = 0x90;
/// Interrupt clear: bit 0 write-one-to-clear.
pub const REG_INTR_CLEAR: u64 = 0xA0;
/// Busy/stop control.
pub const REG_STOP_BUSY: u64 = 0xB0;
/// Watchdog configuration.
pub const REG_WCD: u64 = 0xC0;

/// Interrupt status: job completed normally.
pub const INTR_OK: u16 = 0;
/// Interrupt status: watchdog timeout.
pub const INTR_TIMEOUT: u16 = 1;
/// Interrupt status: write exception.
pub const INTR_EXCEPTION: u16 = 2;

#[derive(Debug, Clone)]
struct Ai2dState {
    /// Byte image of the register file.
    regs: Vec<u8>,
    intr_num: u16,
    irq_raised: bool,
    /// Successfully completed jobs.
    jobs: u64,
    /// Unsupported-configuration jobs.
    failed_jobs: u64,
    /// Accumulated work of the completed jobs.
    work: Ai2dWork,
    last_calc_word: u32,
}

impl Default for Ai2dState {
    fn default() -> Self {
        Self {
            regs: vec![0u8; MMIO_SIZE as usize],
            intr_num: INTR_OK,
            irq_raised: false,
            jobs: 0,
            failed_jobs: 0,
            work: Ai2dWork::default(),
            last_calc_word: 0,
        }
    }
}

impl Ai2dState {
    fn read_u32(&self, offset: u64) -> u32 {
        read_u32(&self.regs, offset)
    }

    fn refresh_intr(&mut self) {
        let start = REG_INTR_NUM as usize;
        if let Some(slot) = self.regs.get_mut(start..start + 2) {
            slot.copy_from_slice(&self.intr_num.to_le_bytes());
        }
    }
}

fn read_u32(regs: &[u8], offset: u64) -> u32 {
    let start = offset as usize;
    let mut value = 0u32;
    for i in 0..4 {
        if let Some(byte) = regs.get(start + i) {
            value |= u32::from(*byte) << (i * 8);
        }
    }
    value
}

fn overlaps(start: usize, end: usize, reg: u64, len: u64) -> bool {
    let reg_start = reg as usize;
    let reg_end = reg_start + len as usize;
    start < reg_end && reg_start < end
}

/// Functional K230 AI2D model.
pub struct Ai2d {
    id: UnitId,
    base: u64,
    bus: RwLock<Option<Arc<MemBus>>>,
    initiator: u32,
    state: RwLock<Ai2dState>,
    irq_line: Option<IrqLine>,
}

impl Ai2d {
    /// Create an AI2D at `base`; the DMA bus is injected by `realize`.
    pub fn new(id: &str, base: u64) -> Self {
        Self::with_parts(id, base, None)
    }

    /// Create an AI2D with a pre-attached DMA bus (unit tests).
    pub fn with_bus(id: &str, base: u64, bus: Arc<MemBus>) -> Self {
        Self::with_parts(id, base, Some(bus))
    }

    fn with_parts(id: &str, base: u64, bus: Option<Arc<MemBus>>) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            bus: RwLock::new(bus),
            initiator: 3,
            state: RwLock::new(Ai2dState::default()),
            irq_line: None,
        }
    }

    /// Bus initiator id used for DMA (hart 0/1 keep 0/1).
    pub fn initiator(&self) -> u32 {
        self.initiator
    }

    /// Set the bus initiator id (boot path / manifest).
    pub fn set_initiator(&mut self, initiator: u32) {
        self.initiator = initiator;
    }

    /// Attach the DMA bus after the platform bus is built.
    pub fn set_bus(&self, bus: Arc<MemBus>) {
        *self.bus.write().expect("ai2d bus lock poisoned") = Some(bus);
    }

    /// Attach the completion interrupt line.
    pub fn attach_irq(&mut self, line: IrqLine) {
        self.irq_line = Some(line);
    }

    /// Completed job count (successful triggers only).
    pub fn jobs(&self) -> u64 {
        self.state.read().expect("ai2d state").jobs
    }

    /// Unsupported-configuration job count.
    pub fn failed_jobs(&self) -> u64 {
        self.state.read().expect("ai2d state").failed_jobs
    }

    /// Accumulated work of the completed jobs.
    pub fn work(&self) -> Ai2dWork {
        self.state.read().expect("ai2d state").work
    }
}

impl Unit for Ai2d {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-accel-ai2d"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        static DESCS: OnceLock<Vec<IrqSourceDesc>> = OnceLock::new();
        DESCS.get_or_init(|| {
            vec![IrqSourceDesc {
                name: "irq".to_string(),
                kind: IrqKind::LevelSensitive,
            }]
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if self.bus.read().expect("ai2d bus lock poisoned").is_none() {
            *self.bus.write().expect("ai2d bus lock poisoned") = ctx.mem_bus.clone();
        }
        if self.irq_line.is_none() {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
                self.irq_line = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        *self.state.write().expect("ai2d state") = Ai2dState::default();
        if let Some(line) = &self.irq_line {
            let _ = line.lower();
        }
        Ok(())
    }

    fn metrics_source(&self) -> Option<&dyn MetricsSource> {
        Some(self)
    }
}

impl MetricsSource for Ai2d {
    fn metric_descs(&self) -> &[MetricDesc] {
        metrics::AI2D_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        let work = self.work();
        vec![
            MetricSample {
                name: "jobs",
                value: self.jobs(),
            },
            MetricSample {
                name: "failed_jobs",
                value: self.failed_jobs(),
            },
            MetricSample {
                name: "output_pixels",
                value: work.output_pixels,
            },
            MetricSample {
                name: "pad_pixels",
                value: work.pad_pixels,
            },
            MetricSample {
                name: "taps",
                value: work.taps,
            },
            MetricSample {
                name: "src_bytes",
                value: work.src_bytes,
            },
            MetricSample {
                name: "dst_bytes",
                value: work.dst_bytes,
            },
            MetricSample {
                name: "dma_reads",
                value: work.dma_reads,
            },
            MetricSample {
                name: "dma_writes",
                value: work.dma_writes,
            },
            MetricSample {
                name: "last_duration_ns",
                value: 0,
            },
        ]
    }
}

impl MemTarget for Ai2d {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        MMIO_SIZE
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let state = self.state.read().expect("ai2d state");
        let count = (size as usize).min(8);
        let mut value = 0u64;
        for i in 0..count {
            if let Some(byte) = state.regs.get(offset as usize + i) {
                value |= u64::from(*byte) << (i * 8);
            }
        }
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let n = (size as usize).min(8);
        let start = offset as usize;
        let end = start + n;
        let raise;
        let lower;
        {
            let mut state = self.state.write().expect("ai2d state");
            for i in 0..n {
                if let Some(byte) = state.regs.get_mut(start + i) {
                    *byte = (val >> (i * 8)) as u8;
                }
            }

            let mut trigger = false;
            if overlaps(start, end, REG_CALC_ENABLE_WORD, 4) {
                let word = state.read_u32(REG_CALC_ENABLE_WORD);
                state.last_calc_word = word;
                trigger = word & 0x8000_0000 != 0;
            }
            if trigger {
                state.intr_num = INTR_OK;
                state.irq_raised = true;
                let bus = self.bus.read().expect("ai2d bus lock poisoned").clone();
                if let Some(bus) = bus {
                    let mut words = [0u32; 36];
                    for (index, word) in words.iter_mut().enumerate() {
                        *word = state.read_u32(index as u64 * 4);
                    }
                    match job::execute(&words, &bus, self.initiator) {
                        Ok(outcome) => {
                            state.jobs = state.jobs.saturating_add(1);
                            state.work.accumulate(&outcome.work);
                            state.intr_num = INTR_OK;
                            if outcome.cmd_id {
                                // The KPU driver polls the status instead of
                                // taking the CPU interrupt.
                                state.irq_raised = false;
                            }
                        }
                        Err(reason) => {
                            state.failed_jobs = state.failed_jobs.saturating_add(1);
                            state.intr_num = INTR_EXCEPTION;
                            tracing::warn!(
                                target: "rhetsim_accel_ai2d",
                                reason,
                                "ai2d: unsupported configuration"
                            );
                        }
                    }
                } else {
                    // No DMA bus (register-only unit tests): keep the
                    // handshake and count one completed job with no work.
                    state.jobs = state.jobs.saturating_add(1);
                    state.work.accumulate(&Ai2dWork {
                        jobs: 1,
                        ..Ai2dWork::default()
                    });
                }
                tracing::trace!(
                    target: trace::MMIO,
                    unit = "ai2d",
                    jobs = state.jobs,
                    failed_jobs = state.failed_jobs,
                    intr = state.intr_num,
                    "ai2d: trigger"
                );
            }

            if overlaps(start, end, REG_INTR_CLEAR, 4) && state.read_u32(REG_INTR_CLEAR) & 1 != 0 {
                state.irq_raised = false;
                let clear = state.read_u32(REG_INTR_CLEAR) & !1;
                let clear_start = REG_INTR_CLEAR as usize;
                if let Some(slot) = state.regs.get_mut(clear_start..clear_start + 4) {
                    slot.copy_from_slice(&clear.to_le_bytes());
                }
            }
            state.refresh_intr();
            raise = state.irq_raised;
            lower = !raise;
        }
        if let Some(line) = &self.irq_line {
            if raise {
                let _ = line.raise();
            } else if lower {
                let _ = line.lower();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(ai2d: &Ai2d) {
        ai2d.write(REG_CALC_ENABLE_WORD, MemAccessSize::U32, 0x8000_0000)
            .expect("trigger");
    }

    #[test]
    fn trigger_sets_intr_and_clear_resets() {
        let ai2d = Ai2d::new("ai2d0", 0x8040_0C00);
        trigger(&ai2d);
        assert_eq!(
            ai2d.read(REG_INTR_NUM, MemAccessSize::U16).expect("intr"),
            u64::from(INTR_OK)
        );
        assert_eq!(ai2d.jobs(), 1);
        assert_eq!(ai2d.failed_jobs(), 0);
        assert_eq!(ai2d.work().jobs, 1);
        ai2d.write(REG_INTR_CLEAR, MemAccessSize::U32, 1)
            .expect("clear");
        assert_eq!(
            ai2d.read(REG_INTR_CLEAR, MemAccessSize::U32)
                .expect("clear"),
            0
        );
    }

    #[test]
    fn registers_are_byte_addressable() {
        let ai2d = Ai2d::new("ai2d0", 0x8040_0C00);
        ai2d.write(0x00, MemAccessSize::U32, 0x1234_5678)
            .expect("src addr");
        assert_eq!(
            ai2d.read(0x00, MemAccessSize::U32).expect("read"),
            0x1234_5678
        );
        assert_eq!(ai2d.read(0x01, MemAccessSize::U8).expect("byte"), 0x56);
    }
}
