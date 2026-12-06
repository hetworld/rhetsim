//! Pure-performance K230 AI2D device.
//!
//! The device implements the same MMIO/IRQ contract as the functional AI2D
//! but never executes the bilinear resize and never touches guest memory. On
//! the `calc_enable` trigger it decodes the 36-word register window, derives
//! the tile work, turns it into a modeled duration with [`Ai2dTiming`], and
//! arms a CLINT-tick deadline. The boot loop polls the device; at the
//! deadline the device writes `intr_num` and raises the level IRQ 191. The
//! guest therefore sees modeled latency and wakes from its blocking
//! `poll(fd, POLLIN, -1)` exactly as with the functional model.
//!
//! Pure performance means the resized output is not written; the AI golden
//! comparison uses the functional device. A configuration the functional
//! decoder rejects fails immediately with `intr_num = 2` and an IRQ (the
//! probe's empty window), without arming a deadline.

use crate::timing::Ai2dTiming;
use crate::work::{prepare, Ai2dWork};
use rhetsim_accel_ai2d::{
    INTR_EXCEPTION, INTR_OK, MMIO_SIZE, REG_CALC_ENABLE_WORD, REG_INTR_CLEAR, REG_INTR_NUM,
};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use tracing::warn;

/// Immutable snapshot of the device's accumulated work and job accounting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfSnapshot {
    pub work: Ai2dWork,
    pub jobs: u64,
    pub failed_jobs: u64,
    pub last_duration_ns: u64,
    pub pending: bool,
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
    pending_work: Option<Ai2dWork>,
    pending_cmd_id: bool,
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
            pending_work: None,
            pending_cmd_id: false,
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
    /// CLINT shared mtime clock (ticks).
    clock: Arc<AtomicU64>,
    /// Nanoseconds per CLINT tick.
    ns_per_tick: u64,
    timing: Ai2dTiming,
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
        Self::with_parts(id, base, timing, clock, ns_per_tick, None)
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
        Self::with_parts(id, base, timing, clock, ns_per_tick, Some(bus))
    }

    fn with_parts(
        id: &str,
        base: u64,
        timing: Ai2dTiming,
        clock: Arc<AtomicU64>,
        ns_per_tick: u64,
        bus: Option<Arc<MemBus>>,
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
        self.clock = clock;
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
            pending: state.deadline_tick.is_some(),
        }
    }

    /// Absolute tick of the pending modeled deadline.
    pub fn next_event_tick(&self) -> Option<u64> {
        self.state.read().expect("ai2d perf state").deadline_tick
    }

    /// Complete the pending tile when `now_tick` reaches its deadline.
    ///
    /// Returns `true` when the completion interrupt was raised (the caller
    /// should wake parked harts). A `cmd_id` tile completes without a CPU
    /// interrupt, matching the functional model. Safe to call at any time; a
    /// completed job is not completed twice.
    pub fn poll(&self, now_tick: u64) -> bool {
        let raise;
        let lower;
        {
            let mut state = self.state.write().expect("ai2d perf state");
            let Some(deadline) = state.deadline_tick else {
                return false;
            };
            if now_tick < deadline {
                return false;
            }
            let work = state.pending_work.take().unwrap_or_default();
            let cmd_id = state.pending_cmd_id;
            state.pending_cmd_id = false;
            state.deadline_tick = None;
            state.work.accumulate(&work);
            state.jobs = state.jobs.saturating_add(1);
            state.intr_num = INTR_OK;
            state.refresh_intr();
            if cmd_id {
                state.irq_raised = false;
                raise = false;
                lower = true;
            } else {
                state.irq_raised = true;
                raise = true;
                lower = false;
            }
        }
        if let Some(line) = &self.irq_line {
            if raise {
                let _ = line.raise();
            } else if lower {
                let _ = line.lower();
            }
        }
        raise
    }

    fn fail_job(&self, state: &mut PerfState, reason: &str) {
        state.intr_num = INTR_EXCEPTION;
        state.irq_raised = true;
        state.failed_jobs = state.failed_jobs.saturating_add(1);
        state.pending_work = None;
        state.pending_cmd_id = false;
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
        let duration_ns = self.timing.account(&job.work).duration_ns;
        let ticks = duration_ns.div_ceil(self.ns_per_tick).max(1);
        let now = self.clock.load(Ordering::Relaxed);
        state.pending_work = Some(job.work);
        state.pending_cmd_id = job.cmd_id;
        state.deadline_tick = Some(now.saturating_add(ticks));
        state.last_duration_ns = duration_ns;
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
        if let Some(line) = &self.irq_line {
            let _ = line.lower();
        }
        Ok(())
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
                if state.deadline_tick.is_some() {
                    warn!(target: "ai2d.perf", "ai2d perf: trigger while a tile is pending");
                } else {
                    self.start_job(&mut state);
                }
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
    fn trigger_while_pending_is_ignored() {
        let (perf, _sink, _clock) = build(None);
        write_words(&perf, &valid_words());
        let deadline = perf.next_event_tick().expect("deadline");
        write_words(&perf, &valid_words());
        assert_eq!(perf.next_event_tick(), Some(deadline));
        assert!(perf.poll(deadline));
        assert_eq!(perf.jobs(), 1);
        assert_eq!(perf.failed_jobs(), 0);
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
