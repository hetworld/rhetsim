//! Pure-performance K230 AI2D device.
//!
//! The device implements the same MMIO/IRQ contract as the functional AI2D
//! but never executes the bilinear resize and never touches guest memory. On
//! each `calc_enable` trigger it decodes the 36-word register window, derives
//! the tile work, turns it into a modeled duration with [`Ai2dTiming`], and
//! queues the tile behind the ones already in flight. The boot loop polls the
//! device; jobs complete serially at their modeled deadlines, and the level
//! IRQ 191 is raised on the batch's unmasked tile (`intr_mask == 0`). The
//! guest therefore sees modeled latency and wakes from its blocking
//! `poll(fd, POLLIN, -1)` exactly as with the functional model.
//!
//! The vendor builder submits a whole batch of tile windows (here fifteen)
//! before its single poll, so a trigger may not be dropped while a tile is
//! in flight: every trigger is a job, and completion advances with modeled
//! time, not with guest polls.
//!
//! Pure performance means the resized output is not written; the AI golden
//! comparison uses the functional device. A configuration the functional
//! decoder rejects fails immediately with `intr_num = 2` and an IRQ (the
//! probe's empty window), without touching the queue.

use crate::class::AI2D_METRICS;
use crate::timing::Ai2dTiming;
use crate::work::{prepare, Ai2dWork};
use rhetsim_accel_ai2d::{
    INTR_EXCEPTION, INTR_OK, MMIO_SIZE, REG_CALC_ENABLE_WORD, REG_INTR_CLEAR, REG_INTR_NUM,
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
use std::collections::VecDeque;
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

/// Immutable snapshot of the device's accumulated work and job accounting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfSnapshot {
    pub work: Ai2dWork,
    pub jobs: u64,
    pub failed_jobs: u64,
    pub last_duration_ns: u64,
    pub pending: bool,
}

impl PerfSnapshot {
    /// Rebuild a snapshot from the unified metric contract.
    pub fn from_metric_samples(samples: &[MetricSample]) -> Option<Self> {
        let get = |name: &str| sample_metric(samples, name).unwrap_or(0);
        Some(Self {
            work: Ai2dWork {
                jobs: sample_metric(samples, "jobs")?,
                output_pixels: get("output_pixels"),
                pad_pixels: get("pad_pixels"),
                taps: get("taps"),
                src_bytes: get("src_bytes"),
                dst_bytes: get("dst_bytes"),
                dma_reads: get("dma_reads"),
                dma_writes: get("dma_writes"),
            },
            jobs: sample_metric(samples, "jobs")?,
            failed_jobs: get("failed_jobs"),
            last_duration_ns: get("last_duration_ns"),
            pending: false,
        })
    }
}

/// One tile in the serialized AI2D pipeline.
#[derive(Debug, Clone, Copy)]
struct QueuedJob {
    work: Ai2dWork,
    duration_ns: u64,
    cmd_id: bool,
    intr_mask: bool,
}

#[derive(Debug, Clone)]
struct PerfState {
    regs: Vec<u8>,
    intr_num: u16,
    irq_raised: bool,
    /// Successfully completed tiles.
    jobs: u64,
    /// Unsupported-configuration triggers.
    failed_jobs: u64,
    /// Accumulated work of completed tiles (`work.jobs == jobs`).
    work: Ai2dWork,
    /// The tile currently executing, if any.
    active: Option<QueuedJob>,
    /// Tiles submitted after the active one, in trigger order.
    pending: VecDeque<QueuedJob>,
    deadline_tick: Option<u64>,
    last_duration_ns: u64,
}

impl Default for PerfState {
    fn default() -> Self {
        Self {
            regs: vec![0u8; MMIO_SIZE as usize],
            intr_num: INTR_OK,
            irq_raised: false,
            jobs: 0,
            failed_jobs: 0,
            work: Ai2dWork::default(),
            active: None,
            pending: VecDeque::new(),
            deadline_tick: None,
            last_duration_ns: 0,
        }
    }
}

impl PerfState {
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

/// Pure-performance K230 AI2D.
pub struct Ai2dPerf {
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
    timing: Ai2dTiming,
    timing_kind: TimingKind,
    /// Completion events raised since the last `take_events`.
    events: AtomicU32,
}

impl Ai2dPerf {
    /// Create a device with an external CLINT-tick clock.
    pub fn new(
        id: &str,
        base: u64,
        timing: Ai2dTiming,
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
        timing: Ai2dTiming,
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

    /// Create a device with a pre-attached (unused) DMA bus.
    pub fn with_bus(
        id: &str,
        base: u64,
        timing: Ai2dTiming,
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
        timing: Ai2dTiming,
        clock: DeviceClock,
        ns_per_tick: u64,
        bus: Option<Arc<MemBus>>,
        timing_kind: TimingKind,
    ) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            bus: RwLock::new(bus),
            initiator: 3,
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
        *self.bus.write().expect("ai2d perf bus lock poisoned") = Some(bus);
    }

    pub fn attach_irq(&mut self, line: IrqLine) {
        self.irq_line = Some(line);
    }

    /// Replace the CLINT clock (used when the boot path builds the CLINT).
    pub fn set_clock(&mut self, clock: Arc<AtomicU64>, ns_per_tick: u64) {
        self.clock = DeviceClock::Ticks(clock);
        self.ns_per_tick = ns_per_tick.max(1);
    }

    /// Completed tiles (incremented at modeled completion).
    pub fn jobs(&self) -> u64 {
        self.state.read().expect("ai2d perf state").jobs
    }

    /// Triggers the decoder rejected.
    pub fn failed_jobs(&self) -> u64 {
        self.state.read().expect("ai2d perf state").failed_jobs
    }

    /// Accumulated work of completed tiles.
    pub fn work(&self) -> Ai2dWork {
        self.state.read().expect("ai2d perf state").work
    }

    pub fn snapshot(&self) -> PerfSnapshot {
        let state = self.state.read().expect("ai2d perf state");
        PerfSnapshot {
            work: state.work,
            jobs: state.jobs,
            failed_jobs: state.failed_jobs,
            last_duration_ns: state.last_duration_ns,
            pending: state.deadline_tick.is_some() || !state.pending.is_empty(),
        }
    }

    /// Absolute tick of the pending modeled deadline.
    pub fn next_event_tick(&self) -> Option<u64> {
        self.state.read().expect("ai2d perf state").deadline_tick
    }

    /// Complete every tile whose modeled deadline has arrived.
    ///
    /// Jobs execute serially: completing one starts the next queued tile at
    /// `previous_deadline + duration`. The level IRQ is raised on the batch's
    /// unmasked tile (`intr_mask == 0`), matching the runtime's batch
    /// submit/one-poll pattern; masked intermediate tiles complete silently.
    /// Returns `true` when the completion interrupt was raised (the caller
    /// should wake parked harts). A `cmd_id` tile also completes without a
    /// CPU interrupt. Safe to call at any time; a completed job is not
    /// completed twice.
    pub fn poll(&self, now_tick: u64) -> bool {
        let mut raised = false;
        let mut lower = false;
        {
            let mut state = self.state.write().expect("ai2d perf state");
            while let Some(deadline) = state.deadline_tick {
                if now_tick < deadline {
                    break;
                }
                let Some(job) = state.active.take() else {
                    state.deadline_tick = None;
                    break;
                };
                state.work.accumulate(&job.work);
                state.jobs = state.jobs.saturating_add(1);
                state.last_duration_ns = job.duration_ns;
                if !job.cmd_id && !job.intr_mask {
                    state.intr_num = INTR_OK;
                    state.refresh_intr();
                    state.irq_raised = true;
                    raised = true;
                } else {
                    // Masked intermediate tile or cmd_id: complete silently.
                    state.irq_raised = false;
                    lower = true;
                }
                match state.pending.pop_front() {
                    Some(next) => {
                        let ticks = next.duration_ns.div_ceil(self.ns_per_tick).max(1);
                        state.deadline_tick = Some(deadline.saturating_add(ticks));
                        state.active = Some(next);
                    }
                    None => {
                        state.deadline_tick = None;
                    }
                }
            }
        }
        if raised {
            self.events.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(line) = &self.irq_line {
            if raised {
                let _ = line.raise();
            } else if lower {
                let _ = line.lower();
            }
        }
        raised
    }

    fn fail_job(&self, state: &mut PerfState, reason: &str) {
        state.intr_num = INTR_EXCEPTION;
        state.irq_raised = true;
        state.failed_jobs = state.failed_jobs.saturating_add(1);
        state.active = None;
        state.pending.clear();
        state.deadline_tick = None;
        state.refresh_intr();
        warn!(target: "ai2d.perf", reason, "ai2d perf: job rejected");
    }

    fn start_job(&self, state: &mut PerfState) {
        let mut words = [0u32; 36];
        for (index, word) in words.iter_mut().enumerate() {
            *word = state.read_u32(index as u64 * 4);
        }
        let job = match prepare(&words) {
            Ok(job) => job,
            Err(reason) => {
                self.fail_job(state, reason);
                return;
            }
        };
        let queued = QueuedJob {
            work: job.work,
            duration_ns: self.timing.account(&job.work).duration_ns,
            cmd_id: job.cmd_id,
            intr_mask: job.intr_mask,
        };
        if state.active.is_none() {
            let ticks = queued.duration_ns.div_ceil(self.ns_per_tick).max(1);
            let now = self.clock.now_ns(self.ns_per_tick) / self.ns_per_tick;
            state.deadline_tick = Some(now.saturating_add(ticks));
            state.active = Some(queued);
        } else {
            state.pending.push_back(queued);
        }
        state.intr_num = INTR_OK;
        state.irq_raised = false;
        state.refresh_intr();
    }
}

impl Unit for Ai2dPerf {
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
        if self
            .bus
            .read()
            .expect("ai2d perf bus lock poisoned")
            .is_none()
        {
            *self.bus.write().expect("ai2d perf bus lock poisoned") = ctx.mem_bus.clone();
        }
        if self.irq_line.is_none() {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
                self.irq_line = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        *self.state.write().expect("ai2d perf state") = PerfState::default();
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

impl MetricsSource for Ai2dPerf {
    fn metric_descs(&self) -> &[MetricDesc] {
        AI2D_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        let state = self.state.read().expect("ai2d perf state");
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
                value: state.last_duration_ns,
            },
        ]
    }
}

impl SharedTimingModel for Ai2dPerf {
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

impl TimingModel for Ai2dPerf {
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

impl MemTarget for Ai2dPerf {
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
        let state = self.state.read().expect("ai2d perf state");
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
            let mut state = self.state.write().expect("ai2d perf state");
            for i in 0..n {
                if let Some(byte) = state.regs.get_mut(start + i) {
                    *byte = (val >> (i * 8)) as u8;
                }
            }
            if overlaps(start, end, REG_CALC_ENABLE_WORD, 4)
                && state.read_u32(REG_CALC_ENABLE_WORD) & 0x8000_0000 != 0
            {
                // The vendor builder submits a whole batch of tile windows
                // before its single poll, so every trigger is a queued job.
                self.start_job(&mut state);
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
    use rhetsim_core::irq::IrqSink;
    use rhetsim_core::mem::MemAttrs;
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

    /// 4x4 two-channel source, scale 2, one 2x2 tile at the origin.
    fn valid_words() -> [u32; 36] {
        let mut w = [0u32; 36];
        w[0] = 0x1000;
        w[1] = 0x1010;
        w[2] = 0x1020;
        w[3] = 0x1030;
        w[4] = 0x2000;
        w[5] = 0x2004;
        w[6] = 0x2008;
        w[7] = 0x200c;
        w[8] = 4 | (4 << 16);
        w[10] = 2 | (2 << 16);
        w[12] = 2048.0f32.to_bits();
        w[15] = 2048.0f32.to_bits();
        w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
        w[31] = 2 | (2 << 16);
        w[34] = 0;
        w[35] = 0x8000_0000;
        w
    }

    type TestPlatform = (Arc<Ai2dPerf>, Arc<Sink>, Arc<AtomicU64>);

    fn build(bus: Option<Arc<MemBus>>) -> TestPlatform {
        let clock = Arc::new(AtomicU64::new(0));
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
            lowers: AtomicU32::new(0),
        });
        let mut perf = match bus {
            Some(bus) => Ai2dPerf::with_bus(
                "ai2d0",
                0x8040_0C00,
                Ai2dTiming::default(),
                clock.clone(),
                100,
                bus,
            ),
            None => Ai2dPerf::new(
                "ai2d0",
                0x8040_0C00,
                Ai2dTiming::default(),
                clock.clone(),
                100,
            ),
        };
        perf.attach_irq(IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 191));
        (Arc::new(perf), sink, clock)
    }

    fn build_with_clock(clock: Clock) -> (Ai2dPerf, Arc<Sink>) {
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
            lowers: AtomicU32::new(0),
        });
        let mut perf = Ai2dPerf::with_clock(
            "ai2d0",
            0x8040_0C00,
            Ai2dTiming::default(),
            clock,
            100,
            TimingKind::Loose,
        );
        perf.attach_irq(IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 191));
        (perf, sink)
    }

    #[test]
    fn timing_model_advance_completes_batches_and_reports_events() {
        let clock = Clock::manual();
        let (mut perf, sink) = build_with_clock(clock.clone());
        write_words(&perf, &valid_words());
        let deadline_ns = TimingModel::next_event_ns(&perf).expect("timing event");
        assert!(deadline_ns > 0);
        assert_eq!(TimingModel::timing_kind(&perf), TimingKind::Loose);
        perf.advance(deadline_ns - 1).expect("advance early");
        assert_eq!(perf.jobs(), 0);
        assert_eq!(TimingModel::take_events(&mut perf), 0);
        perf.advance(deadline_ns).expect("advance to deadline");
        assert_eq!(perf.jobs(), 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        assert_eq!(TimingModel::take_events(&mut perf), 1);
        assert_eq!(TimingModel::take_events(&mut perf), 0);
        assert_eq!(clock.now_ns(), deadline_ns);

        let samples = MetricsSource::sample_metrics(&perf);
        assert_eq!(sample_metric(&samples, "jobs"), Some(1));
        assert_eq!(sample_metric(&samples, "output_pixels"), Some(8));
        let reconstructed = PerfSnapshot::from_metric_samples(&samples).expect("snapshot");
        assert_eq!(reconstructed.jobs, 1);
        assert_eq!(
            reconstructed.work.output_pixels,
            perf.work().output_pixels,
            "work counters rebuild from metrics"
        );
        assert_eq!(
            reconstructed.last_duration_ns,
            perf.snapshot().last_duration_ns
        );
    }

    fn write_words(perf: &Ai2dPerf, words: &[u32; 36]) {
        for (index, word) in words.iter().enumerate() {
            perf.write(index as u64 * 4, MemAccessSize::U32, u64::from(*word))
                .expect("config word");
        }
    }

    fn trigger_empty(perf: &Ai2dPerf) {
        perf.write(REG_CALC_ENABLE_WORD, MemAccessSize::U32, 0x8000_0000)
            .expect("trigger");
    }

    fn intr_num(perf: &Ai2dPerf) -> u16 {
        perf.read(REG_INTR_NUM, MemAccessSize::U16).expect("intr") as u16
    }

    #[test]
    fn trigger_arms_a_deadline_and_completes_with_work() {
        let (perf, sink, _clock) = build(None);
        write_words(&perf, &valid_words());
        assert_eq!(perf.jobs(), 0);
        assert_eq!(perf.failed_jobs(), 0);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
        assert_eq!(intr_num(&perf), INTR_OK);
        let deadline = perf.next_event_tick().expect("deadline");
        assert!(deadline > 0);
        assert!(!perf.poll(deadline - 1));
        assert_eq!(perf.jobs(), 0);
        assert!(perf.poll(deadline));
        assert_eq!(perf.jobs(), 1);
        assert_eq!(perf.failed_jobs(), 0);
        let work = perf.work();
        assert_eq!(work.jobs, 1);
        assert_eq!(work.output_pixels, 8);
        assert_eq!(work.taps, 32);
        assert_eq!(work.src_bytes, 32);
        assert_eq!(work.dst_bytes, 8);
        assert_eq!(intr_num(&perf), INTR_OK);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        assert!(!perf.poll(deadline + 1000));
        assert_eq!(perf.jobs(), 1);
    }

    #[test]
    fn deadline_matches_the_timing_model() {
        let (perf, _sink, _clock) = build(None);
        let words = valid_words();
        write_words(&perf, &words);
        let deadline = perf.next_event_tick().expect("deadline");
        let work = prepare(&words).expect("job").work;
        let ns = Ai2dTiming::default().account(&work).duration_ns;
        assert_eq!(deadline, ns.div_ceil(100).max(1));
    }

    #[test]
    fn exception_trigger_raises_an_irq_and_counts_a_failed_job() {
        let (perf, sink, _clock) = build(None);
        trigger_empty(&perf);
        assert_eq!(perf.jobs(), 0);
        assert_eq!(perf.failed_jobs(), 1);
        assert_eq!(perf.next_event_tick(), None);
        assert_eq!(intr_num(&perf), INTR_EXCEPTION);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cmd_id_suppresses_the_completion_irq() {
        let (perf, sink, _clock) = build(None);
        let mut words = valid_words();
        words[25] |= 1 << 26;
        write_words(&perf, &words);
        let deadline = perf.next_event_tick().expect("deadline");
        assert!(!perf.poll(deadline));
        assert_eq!(perf.jobs(), 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
        assert_eq!(intr_num(&perf), INTR_OK);
    }

    #[test]
    fn ack_clears_the_irq() {
        let (perf, sink, _clock) = build(None);
        write_words(&perf, &valid_words());
        let deadline = perf.next_event_tick().expect("deadline");
        assert!(perf.poll(deadline));
        perf.write(REG_INTR_CLEAR, MemAccessSize::U32, 1)
            .expect("ack");
        assert!(sink.lowers.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            perf.read(REG_INTR_CLEAR, MemAccessSize::U32).expect("ack"),
            0
        );
    }

    #[test]
    fn reset_clears_jobs_work_and_lowers_the_line() {
        use rhetsim_core::unit::Unit;
        let (perf, sink, _clock) = build(None);
        write_words(&perf, &valid_words());
        let deadline = perf.next_event_tick().expect("deadline");
        assert!(perf.poll(deadline));
        assert_eq!(perf.jobs(), 1);
        let mut perf = Arc::try_unwrap(perf).ok().expect("sole owner");
        perf.reset().unwrap();
        assert_eq!(perf.jobs(), 0);
        assert_eq!(perf.work(), Ai2dWork::default());
        assert_eq!(intr_num(&perf), INTR_OK);
        assert!(sink.lowers.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn batch_triggers_queue_and_complete_serially() {
        let (perf, sink, _clock) = build(None);
        write_words(&perf, &valid_words());
        let first_deadline = perf.next_event_tick().expect("first deadline");
        // The vendor builder submits the whole batch before its single poll.
        write_words(&perf, &valid_words());
        assert_eq!(perf.next_event_tick(), Some(first_deadline));
        assert!(perf.poll(first_deadline));
        assert_eq!(perf.jobs(), 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        let second_deadline = perf.next_event_tick().expect("second deadline");
        assert!(second_deadline > first_deadline);
        assert!(perf.poll(second_deadline));
        assert_eq!(perf.jobs(), 2);
        assert_eq!(perf.failed_jobs(), 0);
        assert_eq!(perf.work().output_pixels, 16);
        assert_eq!(perf.work().jobs, 2);
    }

    #[test]
    fn masked_intermediate_tiles_defer_the_completion_irq() {
        let (perf, sink, _clock) = build(None);
        let mut masked = valid_words();
        masked[31] |= 1 << 30;
        write_words(&perf, &masked);
        let first_deadline = perf.next_event_tick().expect("first deadline");
        write_words(&perf, &valid_words());
        assert!(!perf.poll(first_deadline));
        assert_eq!(perf.jobs(), 1);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
        let second_deadline = perf.next_event_tick().expect("second deadline");
        assert!(perf.poll(second_deadline));
        assert_eq!(perf.jobs(), 2);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn completes_without_writing_guest_memory() {
        let mut bus = MemBus::new("ai2d-perf-test");
        let ram = Arc::new(Ram::new(0x1_0000));
        bus.map(ram.clone(), 0, MemAttrs::rw(), None).unwrap();
        let bus = Arc::new(bus);
        bus.write_bytes(0x1000, &[0xA5u8; 64], 3).unwrap();
        let before = ram.bytes(0x1000, 64);
        let (perf, _sink, _clock) = build(Some(bus.clone()));
        write_words(&perf, &valid_words());
        let deadline = perf.next_event_tick().expect("deadline");
        assert!(perf.poll(deadline));
        assert_eq!(ram.bytes(0x1000, 64), before);
        assert_eq!(bus.read_bytes(0x1000, 64, 3).unwrap(), before);
    }
}
