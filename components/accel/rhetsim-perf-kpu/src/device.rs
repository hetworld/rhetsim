//! Pure-performance K230 KPU device.
//!
//! The device implements the same MMIO/IRQ contract as the functional KPU
//! but never executes the functional conv/PDP/MFU math and never writes
//! guest memory. On the CTRL enable rising edge it snapshots the patched
//! GNNE program and the 512-byte tensor table from DDR, runs the independent
//! count-only replay, derives the modeled duration from [`KpuTiming`], and
//! arms a CLINT-tick deadline. The boot loop polls the device; at the
//! deadline the device reports completion, increments the job counter and
//! raises the level IRQ. The guest therefore sees modeled latency and waits
//! for the interrupt exactly as with the functional model.
//!
//! Pure performance means output tensors are not written; golden tests use
//! the functional device. The media/probe workloads never inspect KPU
//! outputs, so they run unchanged against this device.

use crate::analyze::{replay_job, AnalyzeError};
use crate::class::KPU_METRICS;
use crate::timing::KpuTiming;
use crate::work::{KpuInstructionCounts, KpuWork};
use rhetsim_accel_kpu::{
    CTRL_CPU_INTR_CLEAR, CTRL_ENABLE, L2_WINDOW_BASE, L2_WINDOW_LEN, MMIO_SIZE, REG_CTRL,
    REG_END_PC, REG_START_PC, REG_STATUS, REG_TIME_OUT, STATUS_RESET_SHIFT, STATUS_WORK_SHIFT,
    WORK_ERROR, WORK_IDLE, WORK_RUNNING,
};
use rhetsim_component::Clock;
use rhetsim_core::backend::timing::{TimingKind, TimingModel};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::bus::timing_coordinator::SharedTimingModel;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::metrics::{sample as sample_metric, MetricDesc, MetricSample, MetricsSource};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use tracing::warn;

/// Time source for the performance device.
enum DeviceClock {
    /// Shared CLINT tick counter (legacy boot path).
    Ticks(Arc<AtomicU64>),
    /// Nanosecond clock advanced by the platform timing coordinator.
    Ns(Clock),
}

impl DeviceClock {
    fn now_ns(&self, ns_per_tick: u64) -> u64 {
        match self {
            Self::Ticks(counter) => counter.load(Ordering::Relaxed).saturating_mul(ns_per_tick),
            Self::Ns(clock) => clock.now_ns(),
        }
    }

    fn advance_to(&self, now_ns: u64) -> OmniResult<()> {
        if let Self::Ns(clock) = self {
            if now_ns > clock.now_ns() {
                clock.advance_to(now_ns)?;
            }
        }
        Ok(())
    }
}

/// Instruction budget used when the timeout register is zero.
const DEFAULT_STEP_BUDGET: u64 = 50_000_000;
/// Hard cap on the per-job replay budget.
const MAX_STEP_BUDGET: u64 = 200_000_000;
/// Upper bound on a snapshot program image.
const MAX_PROGRAM: u64 = 4 << 20;

/// Immutable snapshot of the device's accumulated work and job accounting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfSnapshot {
    pub work: KpuWork,
    pub jobs: u64,
    pub failed_jobs: u64,
    pub replay_steps: u64,
    pub last_duration_ns: u64,
    pub pending: bool,
}

impl PerfSnapshot {
    /// Rebuild a snapshot from the unified metric contract.
    ///
    /// `pending` is not a metric; callers sample the device directly when they
    /// need it (the report path only runs after the boot drains the queues).
    pub fn from_metric_samples(samples: &[MetricSample]) -> Option<Self> {
        let get = |name: &str| sample_metric(samples, name).unwrap_or(0);
        Some(Self {
            work: KpuWork {
                jobs: sample_metric(samples, "jobs")?,
                instructions: get("instructions"),
                instruction_classes: KpuInstructionCounts {
                    scalar: get("scalar_steps"),
                    control: get("control_steps"),
                    l2: get("l2_steps"),
                    conv: get("conv_steps"),
                    mfu: get("mfu_steps"),
                    pdp: get("pdp_steps"),
                },
                macs: get("macs"),
                mfu_elements: get("mfu_elements"),
                pdp_elements: get("pdp_elements"),
                act0_elements: get("act0_elements"),
                l2_read_bytes: get("l2_read_bytes"),
                l2_write_bytes: get("l2_write_bytes"),
                ddr_read_bytes: get("ddr_read_bytes"),
                ddr_write_bytes: get("ddr_write_bytes"),
                fetch_bytes: get("fetch_bytes"),
            },
            jobs: sample_metric(samples, "jobs")?,
            failed_jobs: get("failed_jobs"),
            replay_steps: get("kpu_steps"),
            last_duration_ns: get("last_duration_ns"),
            pending: false,
        })
    }
}

#[derive(Debug, Clone)]
struct PerfState {
    regs: Vec<u8>,
    ctrl: u32,
    enabled: bool,
    work_status: u64,
    exception: u64,
    reset_status: u64,
    intr_status: bool,
    intr_num: u32,
    jobs: u64,
    failed_jobs: u64,
    /// Accumulated work of completed jobs (`work.jobs == jobs`).
    work: KpuWork,
    /// Accumulated replay instruction count of completed jobs.
    replay_steps: u64,
    pending_work: Option<KpuWork>,
    pending_steps: u64,
    deadline_tick: Option<u64>,
    last_duration_ns: u64,
}

impl Default for PerfState {
    fn default() -> Self {
        let mut state = Self {
            regs: vec![0u8; MMIO_SIZE as usize],
            ctrl: 0,
            enabled: false,
            work_status: WORK_IDLE,
            exception: 0,
            reset_status: 0,
            intr_status: false,
            intr_num: 0,
            jobs: 0,
            failed_jobs: 0,
            work: KpuWork::default(),
            replay_steps: 0,
            pending_work: None,
            pending_steps: 0,
            deadline_tick: None,
            last_duration_ns: 0,
        };
        state.refresh_status();
        state
    }
}

impl PerfState {
    fn read_u32(&self, offset: u64) -> u32 {
        read_u32(&self.regs, offset)
    }

    fn refresh_status(&mut self) {
        let low = (self.work_status << STATUS_WORK_SHIFT)
            | (self.exception << 22)
            | (self.reset_status << STATUS_RESET_SHIFT)
            | (u64::from(self.intr_status) << 31)
            | (u64::from(self.intr_num) << 32);
        write_u64(&mut self.regs, REG_STATUS, low);
        write_u64(&mut self.regs, REG_STATUS + 8, 0);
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

fn write_u64(regs: &mut [u8], offset: u64, value: u64) {
    let start = offset as usize;
    for i in 0..8 {
        if let Some(byte) = regs.get_mut(start + i) {
            *byte = (value >> (i * 8)) as u8;
        }
    }
}

fn overlaps(start: usize, end: usize, reg: u64, len: u64) -> bool {
    let reg_start = reg as usize;
    let reg_end = reg_start + len as usize;
    start < reg_end && reg_start < end
}

/// Pure-performance K230 KPU.
pub struct KpuPerf {
    id: UnitId,
    base: u64,
    bus: RwLock<Option<Arc<MemBus>>>,
    initiator: u32,
    state: RwLock<PerfState>,
    irq_line: Option<IrqLine>,
    /// Platform time source.
    clock: DeviceClock,
    /// Nanoseconds per CLINT tick.
    ns_per_tick: u64,
    timing: KpuTiming,
    timing_kind: TimingKind,
    /// Completion events raised since the last `take_events`.
    events: AtomicU32,
}

impl KpuPerf {
    /// Create a device with an external CLINT-tick clock.
    /// Create a device with an external CLINT-tick clock.
    pub fn new(
        id: &str,
        base: u64,
        timing: KpuTiming,
        clock: Arc<AtomicU64>,
        ns_per_tick: u64,
    ) -> Self {
        Self::with_parts(
            id,
            base,
            timing,
            DeviceClock::Ticks(clock),
            ns_per_tick,
            None,
            TimingKind::Loose,
        )
    }

    /// Create a device driven by a platform nanosecond clock.
    pub fn with_clock(
        id: &str,
        base: u64,
        timing: KpuTiming,
        clock: Clock,
        ns_per_tick: u64,
        timing_kind: TimingKind,
    ) -> Self {
        Self::with_parts(
            id,
            base,
            timing,
            DeviceClock::Ns(clock),
            ns_per_tick,
            None,
            timing_kind,
        )
    }

    /// Create a device with a pre-attached DMA bus (tests).
    pub fn with_bus(
        id: &str,
        base: u64,
        timing: KpuTiming,
        clock: Arc<AtomicU64>,
        ns_per_tick: u64,
        bus: Arc<MemBus>,
    ) -> Self {
        Self::with_parts(
            id,
            base,
            timing,
            DeviceClock::Ticks(clock),
            ns_per_tick,
            Some(bus),
            TimingKind::Loose,
        )
    }

    fn with_parts(
        id: &str,
        base: u64,
        timing: KpuTiming,
        clock: DeviceClock,
        ns_per_tick: u64,
        bus: Option<Arc<MemBus>>,
        timing_kind: TimingKind,
    ) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            bus: RwLock::new(bus),
            initiator: 2,
            state: RwLock::new(PerfState::default()),
            irq_line: None,
            clock,
            ns_per_tick: ns_per_tick.max(1),
            timing,
            timing_kind,
            events: AtomicU32::new(0),
        }
    }

    /// Model name for logs and reports.
    pub fn model(&self) -> &'static str {
        "performance"
    }

    pub fn initiator(&self) -> u32 {
        self.initiator
    }

    pub fn set_initiator(&mut self, initiator: u32) {
        self.initiator = initiator;
    }

    pub fn set_bus(&self, bus: Arc<MemBus>) {
        *self.bus.write().expect("kpu perf bus lock poisoned") = Some(bus);
    }

    pub fn attach_irq(&mut self, line: IrqLine) {
        self.irq_line = Some(line);
    }

    /// Replace the CLINT clock (used when the boot path builds the CLINT).
    pub fn set_clock(&mut self, clock: Arc<AtomicU64>, ns_per_tick: u64) {
        self.clock = DeviceClock::Ticks(clock);
        self.ns_per_tick = ns_per_tick.max(1);
    }

    /// Completed jobs (incremented at modeled completion, not at enable).
    pub fn jobs(&self) -> u64 {
        self.state.read().expect("kpu perf state").jobs
    }

    /// Enable attempts that could not be replayed.
    pub fn failed_jobs(&self) -> u64 {
        self.state.read().expect("kpu perf state").failed_jobs
    }

    /// Accumulated replay instruction count of completed jobs.
    pub fn replay_steps(&self) -> u64 {
        self.state.read().expect("kpu perf state").replay_steps
    }

    /// Accumulated work of completed jobs.
    pub fn work(&self) -> KpuWork {
        self.state.read().expect("kpu perf state").work
    }

    pub fn snapshot(&self) -> PerfSnapshot {
        let state = self.state.read().expect("kpu perf state");
        PerfSnapshot {
            work: state.work,
            jobs: state.jobs,
            failed_jobs: state.failed_jobs,
            replay_steps: state.replay_steps,
            last_duration_ns: state.last_duration_ns,
            pending: state.deadline_tick.is_some(),
        }
    }

    /// Absolute tick of the pending modeled deadline.
    pub fn next_event_tick(&self) -> Option<u64> {
        self.state.read().expect("kpu perf state").deadline_tick
    }

    /// Complete the pending job when `now_tick` reaches its deadline.
    ///
    /// Returns `true` when the completion interrupt was raised (the caller
    /// should wake parked harts). Safe to call at any time; a completed or
    /// cancelled job is not completed twice.
    pub fn poll(&self, now_tick: u64) -> bool {
        {
            let mut state = self.state.write().expect("kpu perf state");
            let Some(deadline) = state.deadline_tick else {
                return false;
            };
            if now_tick < deadline {
                return false;
            }
            let work = state.pending_work.take().unwrap_or_default();
            let steps = state.pending_steps;
            state.pending_steps = 0;
            state.deadline_tick = None;
            state.work.accumulate(&work);
            state.work.jobs = state.work.jobs.saturating_add(1);
            state.replay_steps = state.replay_steps.saturating_add(steps);
            state.jobs = state.jobs.saturating_add(1);
            state.work_status = WORK_IDLE;
            state.exception = 0;
            state.reset_status = 0;
            state.intr_status = true;
            state.intr_num = 0;
            state.refresh_status();
        }
        self.events.fetch_add(1, Ordering::Relaxed);
        if let Some(line) = &self.irq_line {
            let _ = line.raise();
        }
        true
    }

    fn fail_job(&self, state: &mut PerfState, reason: &str) {
        state.work_status = WORK_ERROR;
        state.exception = 1;
        state.reset_status = 0;
        state.intr_status = true;
        state.intr_num = 0;
        state.failed_jobs = state.failed_jobs.saturating_add(1);
        state.pending_work = None;
        state.pending_steps = 0;
        state.deadline_tick = None;
        state.refresh_status();
        warn!(target: "kpu.perf", reason, "kpu perf: job rejected");
    }

    fn start_job(&self, state: &mut PerfState) {
        let start = state.read_u32(REG_START_PC);
        let end = state.read_u32(REG_END_PC);
        let timeout = u64::from(state.read_u32(REG_TIME_OUT));
        let step_limit = if timeout == 0 {
            DEFAULT_STEP_BUDGET
        } else {
            timeout.saturating_mul(1000).min(MAX_STEP_BUDGET)
        };
        let bus = self.bus.read().expect("kpu perf bus lock poisoned").clone();
        let Some(bus) = bus else {
            self.fail_job(state, "no DMA bus");
            return;
        };
        if end < start {
            self.fail_job(state, "end PC below start PC");
            return;
        }
        let len = u64::from(end - start) + 4;
        if len > MAX_PROGRAM {
            self.fail_job(state, "program snapshot too large");
            return;
        }
        let program = match bus.read_bytes(u64::from(start), len as usize, self.initiator) {
            Ok(program) => program,
            Err(_) => {
                self.fail_job(state, "program snapshot read failed");
                return;
            }
        };
        let table = match bus.read_bytes(L2_WINDOW_BASE, L2_WINDOW_LEN, self.initiator) {
            Ok(table) => table,
            Err(_) => {
                self.fail_job(state, "tensor table read failed");
                return;
            }
        };
        let replay = match replay_job(0, &program, &table, start, end, step_limit) {
            Ok(replay) => replay,
            Err(AnalyzeError::StepLimit { .. }) => {
                self.fail_job(state, "replay step budget exhausted");
                return;
            }
            Err(_) => {
                self.fail_job(state, "replay failed");
                return;
            }
        };
        let mut one = replay.work;
        one.jobs = 1;
        let duration_ns = self.timing.account(&one).duration_ns;
        let ticks = duration_ns.div_ceil(self.ns_per_tick).max(1);
        let now = self.clock.now_ns(self.ns_per_tick) / self.ns_per_tick;
        state.pending_work = Some(replay.work);
        state.pending_steps = replay.steps;
        state.deadline_tick = Some(now.saturating_add(ticks));
        state.last_duration_ns = duration_ns;
        state.work_status = WORK_RUNNING;
        state.exception = 0;
        state.reset_status = 0;
        state.refresh_status();
    }

    fn handle_ctrl_write(&self, state: &mut PerfState, end: usize) {
        let value = state.read_u32(REG_CTRL);
        // A 32-bit store at 0x128 carries the value with an implicit all-ones
        // mask; 0x12C carries the write mask; a 64-bit store carries both.
        let mask = if end <= REG_CTRL as usize + 4 {
            0xFFFF_FFFF
        } else {
            state.read_u32(REG_CTRL + 4)
        };
        state.ctrl = (state.ctrl & !mask) | (value & mask);

        let now_enabled = state.ctrl & CTRL_ENABLE != 0;
        if now_enabled && !state.enabled {
            state.enabled = true;
            self.start_job(state);
        } else if !now_enabled && state.enabled {
            state.enabled = false;
            // Disabling a running job cancels it without accounting.
            state.deadline_tick = None;
            state.pending_work = None;
            state.pending_steps = 0;
            state.work_status = WORK_IDLE;
            state.reset_status = 0;
            state.refresh_status();
        }

        if state.ctrl & CTRL_CPU_INTR_CLEAR != 0 {
            state.intr_status = false;
            state.intr_num = 0;
            state.ctrl &= !CTRL_CPU_INTR_CLEAR;
            state.refresh_status();
        }
        write_u64(
            &mut state.regs,
            REG_CTRL,
            u64::from(state.ctrl) | (u64::from(mask) << 32),
        );
    }
}

impl Unit for KpuPerf {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-accel-kpu"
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
        if self
            .bus
            .read()
            .expect("kpu perf bus lock poisoned")
            .is_none()
        {
            *self.bus.write().expect("kpu perf bus lock poisoned") = ctx.mem_bus.clone();
        }
        if self.irq_line.is_none() {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
                self.irq_line = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        *self.state.write().expect("kpu perf state") = PerfState::default();
        self.events.store(0, Ordering::Relaxed);
        if let Some(line) = &self.irq_line {
            let _ = line.lower();
        }
        Ok(())
    }

    fn timing_model(&mut self) -> Option<&mut dyn TimingModel> {
        Some(self)
    }

    fn metrics_source(&self) -> Option<&dyn MetricsSource> {
        Some(self)
    }
}

impl MetricsSource for KpuPerf {
    fn metric_descs(&self) -> &[MetricDesc] {
        KPU_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        let state = self.state.read().expect("kpu perf state");
        let work = state.work;
        vec![
            MetricSample {
                name: "jobs",
                value: state.jobs,
            },
            MetricSample {
                name: "failed_jobs",
                value: state.failed_jobs,
            },
            MetricSample {
                name: "kpu_steps",
                value: state.replay_steps,
            },
            MetricSample {
                name: "last_duration_ns",
                value: state.last_duration_ns,
            },
            MetricSample {
                name: "instructions",
                value: work.instructions,
            },
            MetricSample {
                name: "scalar_steps",
                value: work.instruction_classes.scalar,
            },
            MetricSample {
                name: "control_steps",
                value: work.instruction_classes.control,
            },
            MetricSample {
                name: "l2_steps",
                value: work.instruction_classes.l2,
            },
            MetricSample {
                name: "conv_steps",
                value: work.instruction_classes.conv,
            },
            MetricSample {
                name: "mfu_steps",
                value: work.instruction_classes.mfu,
            },
            MetricSample {
                name: "pdp_steps",
                value: work.instruction_classes.pdp,
            },
            MetricSample {
                name: "macs",
                value: work.macs,
            },
            MetricSample {
                name: "mfu_elements",
                value: work.mfu_elements,
            },
            MetricSample {
                name: "pdp_elements",
                value: work.pdp_elements,
            },
            MetricSample {
                name: "act0_elements",
                value: work.act0_elements,
            },
            MetricSample {
                name: "l2_read_bytes",
                value: work.l2_read_bytes,
            },
            MetricSample {
                name: "l2_write_bytes",
                value: work.l2_write_bytes,
            },
            MetricSample {
                name: "ddr_read_bytes",
                value: work.ddr_read_bytes,
            },
            MetricSample {
                name: "ddr_write_bytes",
                value: work.ddr_write_bytes,
            },
            MetricSample {
                name: "fetch_bytes",
                value: work.fetch_bytes,
            },
        ]
    }
}

impl SharedTimingModel for KpuPerf {
    fn next_event_ns(&self) -> Option<u64> {
        self.next_event_tick()
            .map(|tick| tick.saturating_mul(self.ns_per_tick))
    }

    fn advance_ns(&self, now_ns: u64) -> OmniResult<()> {
        self.clock.advance_to(now_ns)?;
        let now_tick = now_ns / self.ns_per_tick.max(1);
        self.poll(now_tick);
        Ok(())
    }

    fn timing_kind(&self) -> TimingKind {
        self.timing_kind
    }

    fn take_events(&self) -> u32 {
        self.events.swap(0, Ordering::Relaxed)
    }
}

impl TimingModel for KpuPerf {
    fn next_event_ns(&self) -> Option<u64> {
        SharedTimingModel::next_event_ns(self)
    }

    fn advance(&mut self, now_ns: u64) -> OmniResult<()> {
        SharedTimingModel::advance_ns(self, now_ns)
    }

    fn timing_kind(&self) -> TimingKind {
        SharedTimingModel::timing_kind(self)
    }

    fn take_events(&mut self) -> u32 {
        SharedTimingModel::take_events(self)
    }
}

impl MemTarget for KpuPerf {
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
        let state = self.state.read().expect("kpu perf state");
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
            let mut state = self.state.write().expect("kpu perf state");
            for i in 0..n {
                if let Some(byte) = state.regs.get_mut(start + i) {
                    *byte = (val >> (i * 8)) as u8;
                }
            }
            if overlaps(start, end, REG_CTRL, 8) {
                self.handle_ctrl_write(&mut state, end);
            }
            raise = state.intr_status;
            lower = !raise;
            // Status fields are synthesized; restore them after any write.
            state.refresh_status();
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
    use rhetsim_accel_kpu::isa;
    use rhetsim_accel_kpu::STATUS_INTR;
    use rhetsim_core::error::OmniResult;
    use rhetsim_core::irq::IrqSink;
    use rhetsim_core::mem::{MemAttrs, MemTarget};
    use std::sync::atomic::AtomicU32;

    struct Ram {
        data: RwLock<Vec<u8>>,
    }

    impl Ram {
        fn new(size: usize) -> Self {
            Self {
                data: RwLock::new(vec![0u8; size]),
            }
        }
        fn bytes(&self, offset: usize, len: usize) -> Vec<u8> {
            self.data.read().unwrap()[offset..offset + len].to_vec()
        }
    }

    impl MemTarget for Ram {
        fn target_id(&self) -> u32 {
            0
        }
        fn base(&self) -> u64 {
            0
        }
        fn size(&self) -> u64 {
            self.data.read().unwrap().len() as u64
        }
        fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
            let data = self.data.read().unwrap();
            let start = offset as usize;
            let mut value = 0u64;
            for i in 0..size as usize {
                value |= u64::from(data[start + i]) << (i * 8);
            }
            Ok(value)
        }
        fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
            let mut data = self.data.write().unwrap();
            let start = offset as usize;
            for i in 0..size as usize {
                data[start + i] = (value >> (i * 8)) as u8;
            }
            Ok(())
        }
    }

    struct Sink {
        raises: AtomicU32,
        lowers: AtomicU32,
    }

    impl IrqSink for Sink {
        fn raise(&self, _irq_num: u32) -> OmniResult<()> {
            self.raises.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn lower(&self, _irq_num: u32) -> OmniResult<()> {
            self.lowers.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn irq_count(&self) -> u32 {
            1
        }
    }

    fn table() -> Vec<u8> {
        vec![0u8; 512]
    }

    fn simple_program() -> Vec<u8> {
        let mut program = isa::encode("ADDI", &[("rd", 1), ("rs", 0), ("imm", 42)]).unwrap();
        program.extend(isa::encode("END", &[("rs", 0)]).unwrap());
        program
    }

    type TestPlatform = (Arc<KpuPerf>, Arc<Sink>, Arc<MemBus>, Arc<Ram>, Arc<Ram>);

    fn build(program: &[u8], clock: Arc<AtomicU64>) -> TestPlatform {
        let mut bus = MemBus::new("kpu-perf-test");
        let ddr = Arc::new(Ram::new(0x1_0000));
        let l2 = Arc::new(Ram::new(0x1000));
        bus.map(ddr.clone(), 0, MemAttrs::rw(), None).unwrap();
        bus.map(l2.clone(), L2_WINDOW_BASE, MemAttrs::rw(), None)
            .unwrap();
        bus.write_bytes(0x100, program, 2).unwrap();
        bus.write_bytes(L2_WINDOW_BASE, &table(), 2).unwrap();
        let bus = Arc::new(bus);
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
            lowers: AtomicU32::new(0),
        });
        let mut kpu = KpuPerf::with_bus(
            "kpu0",
            0x8040_0000,
            KpuTiming::default(),
            clock,
            100,
            bus.clone(),
        );
        kpu.attach_irq(IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 189));
        (Arc::new(kpu), sink, bus, ddr, l2)
    }

    fn build_with_clock(program: &[u8], clock: Clock) -> TestPlatform {
        let mut bus = MemBus::new("kpu-perf-clock-test");
        let ddr = Arc::new(Ram::new(0x1_0000));
        let l2 = Arc::new(Ram::new(0x1000));
        bus.map(ddr.clone(), 0, MemAttrs::rw(), None).unwrap();
        bus.map(l2.clone(), L2_WINDOW_BASE, MemAttrs::rw(), None)
            .unwrap();
        bus.write_bytes(0x100, program, 2).unwrap();
        bus.write_bytes(L2_WINDOW_BASE, &table(), 2).unwrap();
        let bus = Arc::new(bus);
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
            lowers: AtomicU32::new(0),
        });
        let mut kpu = KpuPerf::with_clock(
            "kpu0",
            0x8040_0000,
            KpuTiming::default(),
            clock,
            100,
            TimingKind::Loose,
        );
        kpu.set_bus(bus.clone());
        kpu.attach_irq(IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 189));
        (Arc::new(kpu), sink, bus, ddr, l2)
    }

    #[test]
    fn timing_model_advance_completes_jobs_and_reports_events() {
        let clock = Clock::manual();
        let (kpu, sink, _bus, _ddr, _l2) = build_with_clock(&simple_program(), clock.clone());
        enable(&kpu, 0x100, 0x1000);
        let deadline_ns = TimingModel::next_event_ns(kpu.as_ref()).expect("timing event");
        assert!(deadline_ns > 0);
        assert_eq!(TimingModel::timing_kind(kpu.as_ref()), TimingKind::Loose);
        let mut kpu = match Arc::try_unwrap(kpu) {
            Ok(unit) => unit,
            Err(_) => panic!("test holds the only KPU reference"),
        };
        kpu.advance(deadline_ns - 1).expect("advance early");
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(TimingModel::take_events(&mut kpu), 0);
        kpu.advance(deadline_ns).expect("advance to deadline");
        assert_eq!(kpu.jobs(), 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        assert_eq!(TimingModel::take_events(&mut kpu), 1);
        assert_eq!(TimingModel::take_events(&mut kpu), 0);
        assert_eq!(clock.now_ns(), deadline_ns);

        let samples = MetricsSource::sample_metrics(&kpu);
        assert_eq!(sample_metric(&samples, "jobs"), Some(1));
        assert_eq!(sample_metric(&samples, "kpu_steps"), Some(2));
        let reconstructed = PerfSnapshot::from_metric_samples(&samples).expect("snapshot");
        assert_eq!(reconstructed.jobs, 1);
        assert_eq!(reconstructed.replay_steps, kpu.replay_steps());
        assert_eq!(
            reconstructed.work.instructions,
            kpu.work().instructions,
            "work counters rebuild from metrics"
        );
        assert_eq!(
            reconstructed.last_duration_ns,
            kpu.snapshot().last_duration_ns
        );
    }

    fn enable(kpu: &KpuPerf, start: u32, end: u32) {
        kpu.write(REG_START_PC, MemAccessSize::U32, u64::from(start))
            .unwrap();
        kpu.write(REG_END_PC, MemAccessSize::U32, u64::from(end))
            .unwrap();
        kpu.write(REG_CTRL, MemAccessSize::U64, 0x0000_0009_0000_0009)
            .unwrap();
    }

    fn status(kpu: &KpuPerf) -> u64 {
        kpu.read(REG_STATUS, MemAccessSize::U64).unwrap()
    }

    #[test]
    fn enable_is_running_until_the_modeled_deadline() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, sink, _bus, _ddr, _l2) = build(&simple_program(), clock);
        enable(&kpu, 0x100, 0x1000);
        assert_eq!((status(&kpu) >> STATUS_WORK_SHIFT) & 3, WORK_RUNNING);
        assert_eq!(status(&kpu) & STATUS_INTR, 0);
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
        let deadline = kpu.next_event_tick().expect("deadline");
        assert!(deadline > 0);
        assert!(!kpu.poll(deadline - 1));
        assert_eq!(kpu.jobs(), 0);
        assert!(kpu.poll(deadline));
        assert_eq!((status(&kpu) >> STATUS_WORK_SHIFT) & 3, WORK_IDLE);
        assert_ne!(status(&kpu) & STATUS_INTR, 0);
        assert_eq!(kpu.jobs(), 1);
        assert_eq!(kpu.replay_steps(), 2, "ADDI + END");
        assert_eq!(kpu.work().jobs, 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        // A second poll after completion is a no-op.
        assert!(!kpu.poll(deadline + 1000));
    }

    #[test]
    fn modeled_deadline_matches_the_timing_model() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, _sink, _bus, _ddr, _l2) = build(&simple_program(), clock);
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        // Recompute the expected duration from a one-element trace replay.
        let program = simple_program();
        let replay = replay_job(0, &program, &table(), 0x100, 0x1000, 100).unwrap();
        let mut one = replay.work;
        one.jobs = 1;
        let ns = KpuTiming::default().account(&one).duration_ns;
        let expected_ticks = ns.div_ceil(100).max(1);
        assert_eq!(deadline, expected_ticks);
    }

    #[test]
    fn disable_cancels_a_running_job_without_accounting() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, sink, _bus, _ddr, _l2) = build(&simple_program(), clock);
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        kpu.write(REG_CTRL, MemAccessSize::U64, 0x0000_0001_0000_0000)
            .unwrap();
        assert!(kpu.next_event_tick().is_none());
        assert!(!kpu.poll(deadline + 1000));
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(kpu.replay_steps(), 0);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn double_enable_does_not_start_a_second_job() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, _sink, _bus, _ddr, _l2) = build(&simple_program(), clock);
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        enable(&kpu, 0x100, 0x1000);
        assert_eq!(kpu.next_event_tick(), Some(deadline));
        assert!(kpu.poll(deadline));
        assert_eq!(kpu.jobs(), 1);
        assert!(!kpu.poll(deadline + 1000));
        assert_eq!(kpu.jobs(), 1);
    }

    #[test]
    fn invalid_program_fails_immediately_with_an_irq() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, sink, _bus, _ddr, _l2) = build(&[0x7f, 0x00, 0x00, 0x00], clock);
        enable(&kpu, 0x100, 0x1000);
        assert_eq!((status(&kpu) >> STATUS_WORK_SHIFT) & 3, WORK_ERROR);
        assert_ne!(status(&kpu) & STATUS_INTR, 0);
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(kpu.failed_jobs(), 1);
        assert_eq!(kpu.next_event_tick(), None);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn step_budget_exhaustion_fails_the_job() {
        let clock = Arc::new(AtomicU64::new(0));
        let program = {
            let mut program = isa::encode("ADDI", &[("rd", 1), ("rs", 1), ("imm", 1)]).unwrap();
            program
                .extend(isa::encode("BEQ", &[("rs1", 0), ("rs2", 0), ("offset", 0xffc)]).unwrap());
            program
        };
        let (kpu, sink, _bus, _ddr, _l2) = build(&program, clock);
        kpu.write(REG_TIME_OUT, MemAccessSize::U32, 1).unwrap();
        enable(&kpu, 0x100, 0x1000);
        assert_eq!((status(&kpu) >> STATUS_WORK_SHIFT) & 3, WORK_ERROR);
        assert_eq!(kpu.failed_jobs(), 1);
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn completes_without_writing_guest_memory() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, _sink, bus, ddr, l2) = build(&simple_program(), clock);
        let ddr_before = ddr.bytes(0x100, 64);
        let l2_before = l2.bytes(0, 512);
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        assert!(kpu.poll(deadline));
        assert_eq!(ddr.bytes(0x100, 64), ddr_before);
        assert_eq!(l2.bytes(0, 512), l2_before);
        // The bus contents are still what the guest wrote.
        assert_eq!(bus.read_bytes(L2_WINDOW_BASE, 512, 2).unwrap(), l2_before);
    }

    #[test]
    fn intr_clear_lowers_the_line() {
        let clock = Arc::new(AtomicU64::new(0));
        let (kpu, sink, _bus, _ddr, _l2) = build(&simple_program(), clock);
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        assert!(kpu.poll(deadline));
        kpu.write(REG_CTRL, MemAccessSize::U64, 0x0000_0004_0000_0004)
            .unwrap();
        assert_eq!(status(&kpu) & STATUS_INTR, 0);
        assert!(sink.lowers.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn reset_clears_jobs_and_lowers_the_line() {
        use rhetsim_core::unit::Unit;
        let clock = Arc::new(AtomicU64::new(0));
        let mut bus = MemBus::new("kpu-perf-reset");
        let ddr = Arc::new(Ram::new(0x1_0000));
        let l2 = Arc::new(Ram::new(0x1000));
        bus.map(ddr, 0, MemAttrs::rw(), None).unwrap();
        bus.map(l2, L2_WINDOW_BASE, MemAttrs::rw(), None).unwrap();
        bus.write_bytes(0x100, &simple_program(), 2).unwrap();
        bus.write_bytes(L2_WINDOW_BASE, &table(), 2).unwrap();
        let bus = Arc::new(bus);
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
            lowers: AtomicU32::new(0),
        });
        let mut kpu = KpuPerf::with_bus("kpu0", 0x8040_0000, KpuTiming::default(), clock, 100, bus);
        kpu.attach_irq(IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 189));
        enable(&kpu, 0x100, 0x1000);
        let deadline = kpu.next_event_tick().expect("deadline");
        assert!(kpu.poll(deadline));
        assert_eq!(kpu.jobs(), 1);
        kpu.reset().unwrap();
        assert_eq!(kpu.jobs(), 0);
        assert_eq!(kpu.replay_steps(), 0);
        assert_eq!(status(&kpu) & STATUS_INTR, 0);
        assert!(sink.lowers.load(Ordering::SeqCst) >= 1);
    }
}
