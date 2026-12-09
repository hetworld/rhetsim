//! NPU functional model — MMIO registers, descriptor queue, INT8 GEMM and
//! softmax. ABI v0.1: docs/memory/plans/npu-abi.md.

pub mod desc;
pub mod timing;

use crate::desc::{completion, dtype, opcode, Descriptor, ABI_VERSION, DESCRIPTOR_SIZE, FLAG_RELU};
use crate::timing::{NpuTiming, TimingBreakdown};
use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc, ModelGuarantees,
};
use rhetsim_component::regs::{Access, RegSpec, RegisterMap};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_component::rhetsim_core::error::OmniResult;
use rhetsim_component::rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_component::rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_component::rhetsim_core::security::SecurityWorld;
use rhetsim_component::rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use rhetsim_component::{
    Clock, DmaClient, DmaPortClient, IrqOutput, MetricDesc, MetricKind, MetricSample, MetricUnit,
    MetricsSource, Trace,
};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// MMIO register offsets.
pub const REG_VERSION: u64 = 0x000;
/// Capability register.
pub const REG_CAPS: u64 = 0x004;
/// Control register.
pub const REG_CONTROL: u64 = 0x008;
/// Status register.
pub const REG_STATUS: u64 = 0x00C;
/// Queue base low word.
pub const REG_QUEUE_BASE_LO: u64 = 0x010;
/// Queue base high word.
pub const REG_QUEUE_BASE_HI: u64 = 0x014;
/// Queue size in descriptors.
pub const REG_QUEUE_SIZE: u64 = 0x018;
/// Queue producer index.
pub const REG_QUEUE_TAIL: u64 = 0x01C;
/// Queue consumer index.
pub const REG_QUEUE_HEAD: u64 = 0x020;
/// Interrupt status (RW1C).
pub const REG_IRQ_STATUS: u64 = 0x024;
/// Interrupt enable.
pub const REG_IRQ_ENABLE: u64 = 0x028;
/// Last error code.
pub const REG_ERROR: u64 = 0x02C;
/// Doorbell.
pub const REG_DOORBELL: u64 = 0x030;

/// Last operation metrics (read-only, low/high words).
pub const REG_LAST_COMPUTE_LO: u64 = 0x040;
pub const REG_LAST_COMPUTE_HI: u64 = 0x044;
pub const REG_LAST_MEMORY_LO: u64 = 0x048;
pub const REG_LAST_MEMORY_HI: u64 = 0x04C;
pub const REG_LAST_DURATION_LO: u64 = 0x050;
pub const REG_LAST_DURATION_HI: u64 = 0x054;
pub const REG_LAST_MACS_LO: u64 = 0x058;
pub const REG_LAST_MACS_HI: u64 = 0x05C;
pub const REG_LAST_BYTES_LO: u64 = 0x060;
pub const REG_LAST_BYTES_HI: u64 = 0x064;
/// Cumulative metrics.
pub const REG_TOTAL_COMPUTE_LO: u64 = 0x068;
pub const REG_TOTAL_COMPUTE_HI: u64 = 0x06C;
pub const REG_TOTAL_MEMORY_LO: u64 = 0x070;
pub const REG_TOTAL_MEMORY_HI: u64 = 0x074;
pub const REG_TOTAL_DURATION_LO: u64 = 0x078;
pub const REG_TOTAL_DURATION_HI: u64 = 0x07C;
pub const REG_TOTAL_MACS_LO: u64 = 0x080;
pub const REG_TOTAL_MACS_HI: u64 = 0x084;
pub const REG_TOTAL_BYTES_LO: u64 = 0x088;
pub const REG_TOTAL_BYTES_HI: u64 = 0x08C;
pub const REG_DESCRIPTOR_COUNT_LO: u64 = 0x090;
pub const REG_DESCRIPTOR_COUNT_HI: u64 = 0x094;

/// MMIO window size.
pub const MMIO_SIZE: u64 = 0x1000;

/// Done interrupt bit.
pub const IRQ_DONE: u32 = 1 << 0;
/// Error interrupt bit.
pub const IRQ_ERROR: u32 = 1 << 1;
/// Queue-empty interrupt bit.
pub const IRQ_QUEUE_EMPTY: u32 = 1 << 2;

/// Device idle.
pub const STATUS_IDLE: u32 = 0;
/// Device busy.
pub const STATUS_BUSY: u32 = 1;
/// Device error.
pub const STATUS_ERROR: u32 = 2;

const CAPS: u32 = (1 << 0) | (1 << 2) | (64 << 8);

/// Metric contract exposed by every NPU model.
pub const NPU_METRICS: &[MetricDesc] = &[
    MetricDesc {
        name: "descriptors",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "processed descriptors",
    },
    MetricDesc {
        name: "total_macs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "MAC operations performed",
    },
    MetricDesc {
        name: "total_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: true,
        description: "bytes moved by DMA",
    },
    MetricDesc {
        name: "total_compute_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Counter,
        invariant: false,
        description: "modeled compute time",
    },
    MetricDesc {
        name: "total_memory_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Counter,
        invariant: false,
        description: "modeled memory time",
    },
    MetricDesc {
        name: "total_duration_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Counter,
        invariant: false,
        description: "modeled operation duration",
    },
];

/// Counters reported by the NPU performance model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NpuMetrics {
    /// Last operation breakdown.
    pub last: TimingBreakdown,
    /// Cumulative compute time.
    pub total_compute_ns: u64,
    /// Cumulative memory time.
    pub total_memory_ns: u64,
    /// Cumulative modeled duration.
    pub total_duration_ns: u64,
    /// Cumulative MAC operations.
    pub total_macs: u64,
    /// Cumulative bytes moved.
    pub total_bytes: u64,
    /// Processed descriptors.
    pub descriptors: u64,
}

#[derive(Debug, Clone)]
struct NpuState {
    control: u32,
    status: u32,
    queue_base: u64,
    queue_size: u32,
    queue_tail: u32,
    queue_head: u32,
    irq_status: u32,
    irq_enable: u32,
    error: u32,
    metrics: NpuMetrics,
    work_descriptors: u64,
    work_macs: u64,
    work_bytes: u64,
}

impl Default for NpuState {
    fn default() -> Self {
        Self {
            control: 0,
            status: STATUS_IDLE,
            queue_base: 0,
            queue_size: 64,
            queue_tail: 0,
            queue_head: 0,
            irq_status: 0,
            irq_enable: 0,
            error: 0,
            metrics: NpuMetrics::default(),
            work_descriptors: 0,
            work_macs: 0,
            work_bytes: 0,
        }
    }
}

/// Work performed by one successfully completed compute descriptor.
fn descriptor_work(descriptor: &Descriptor) -> Option<(u64, u64)> {
    match descriptor.opcode {
        opcode::GEMM_INT8 => {
            let m = u64::from(descriptor.m);
            let n = u64::from(descriptor.n);
            let k = u64::from(descriptor.k);
            let macs = m.saturating_mul(n).saturating_mul(k);
            let bytes = m
                .saturating_mul(k)
                .saturating_add(k.saturating_mul(n))
                .saturating_add(m.saturating_mul(n).saturating_mul(4));
            Some((macs, bytes))
        }
        opcode::SOFTMAX => {
            let n = u64::from(descriptor.n);
            Some((n.saturating_mul(5), n.saturating_mul(8)))
        }
        _ => None,
    }
}

/// NPU DMA transport: a direct bus client or a boundary-owned DMA port.
#[derive(Clone)]
enum NpuDma {
    Local(DmaClient),
    Port(DmaPortClient),
}

/// Functional NPU model.
pub struct Npu {
    id: UnitId,
    base: u64,
    dma: RwLock<Option<NpuDma>>,
    dma_port: Option<String>,
    state: RwLock<NpuState>,
    irq: IrqOutput,
    clock: Clock,
    trace: Mutex<Trace>,
    timing: Option<NpuTiming>,
}

impl Npu {
    /// Create an NPU at `base`; the DMA bus is injected by `realize`.
    pub fn new(id: &str, base: u64) -> Self {
        Self::with_parts(id, base, None, None)
    }

    /// Create an NPU with an analytical timing model.
    pub fn with_timing(id: &str, base: u64, timing: NpuTiming) -> Self {
        Self::with_parts(id, base, None, Some(timing))
    }

    /// Create an NPU with a pre-attached DMA bus (unit tests).
    pub fn with_bus(id: &str, base: u64, bus: Arc<MemBus>) -> Self {
        Self::with_parts(id, base, Some(bus), None)
    }

    /// Create an NPU with a pre-attached DMA bus and an analytical model.
    pub fn with_bus_and_timing(id: &str, base: u64, bus: Arc<MemBus>, timing: NpuTiming) -> Self {
        Self::with_parts(id, base, Some(bus), Some(timing))
    }

    fn with_parts(
        id: &str,
        base: u64,
        bus: Option<Arc<MemBus>>,
        timing: Option<NpuTiming>,
    ) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            dma: RwLock::new(bus.map(|bus| NpuDma::Local(DmaClient::new(bus, 0)))),
            dma_port: None,
            state: RwLock::new(NpuState::default()),
            irq: IrqOutput::default(),
            clock: Clock::manual(),
            trace: Mutex::new(Trace::new("rhetsim-accel-npu")),
            timing,
        }
    }

    /// Route DMA through a boundary-owned port instead of the local bus.
    pub fn set_dma_port(&mut self, port: Option<String>) {
        self.dma_port = port;
    }

    /// The configured DMA port id, if any.
    pub fn dma_port(&self) -> Option<&str> {
        self.dma_port.as_deref()
    }

    /// The analytical timing model, if configured.
    pub fn timing(&self) -> Option<NpuTiming> {
        self.timing
    }

    /// Current performance counters.
    pub fn metrics(&self) -> NpuMetrics {
        self.state.read().expect("npu state").metrics
    }

    /// Attach the DMA bus after the unit has been mapped (boot path).
    pub fn set_bus(&self, bus: Arc<MemBus>) {
        *self.dma.write().expect("npu dma lock poisoned") =
            Some(NpuDma::Local(DmaClient::new(bus, 0)));
    }

    /// Attach the completion interrupt line.
    pub fn attach_irq(&mut self, line: IrqLine) {
        self.irq.attach(line);
    }

    /// Install the deterministic clock provided by the platform.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    /// Current clock handle.
    pub fn clock(&self) -> Clock {
        self.clock.clone()
    }

    /// Install the Component API trace handle.
    pub fn set_trace(&self, trace: Trace) {
        *self.trace.lock().expect("npu trace lock") = trace;
    }

    fn trace_event(&self, category: &str, message: impl Into<String>) {
        let trace = self.trace.lock().expect("npu trace lock");
        if trace.enabled() {
            trace.event(category, message.into());
        }
    }

    fn process_queue(&self) {
        let (enabled, queue_base, queue_size, tail, mut head) = {
            let state = self.state.read().expect("npu state");
            (
                state.control & 1 != 0,
                state.queue_base,
                state.queue_size,
                state.queue_tail,
                state.queue_head,
            )
        };
        if !enabled {
            return;
        }
        if queue_size == 0
            || !queue_size.is_power_of_two()
            || !(16..=256).contains(&queue_size)
            || queue_base % DESCRIPTOR_SIZE as u64 != 0
        {
            self.finish_with_error(completion::QUEUE_ERROR);
            return;
        }

        let pending = tail.wrapping_sub(head);
        if u64::from(pending) > u64::from(queue_size) {
            self.finish_with_error(completion::QUEUE_ERROR);
            return;
        }
        if pending == 0 {
            let raise = {
                let mut state = self.state.write().expect("npu state");
                state.irq_status |= IRQ_QUEUE_EMPTY;
                state.irq_status & state.irq_enable != 0
            };
            if raise {
                let _ = self.irq.raise();
            }
            return;
        }

        {
            let mut state = self.state.write().expect("npu state");
            state.status = STATUS_BUSY;
            state.error = 0;
            state.irq_status = 0;
        }

        let mut error = None;
        for queued in 0..pending {
            let index = head % queue_size;
            let desc_addr = queue_base + u64::from(index) * DESCRIPTOR_SIZE as u64;
            let mut bytes = [0u8; DESCRIPTOR_SIZE];
            match self.read_bytes(desc_addr, DESCRIPTOR_SIZE as u64) {
                Ok(data) => bytes.copy_from_slice(&data),
                Err(code) => {
                    if error.is_none() {
                        error = Some(code);
                    }
                    head = head.wrapping_add(1);
                    continue;
                }
            }

            let descriptor = Descriptor::decode(&bytes).unwrap_or_default();
            let status = self.execute(&descriptor);
            if status == completion::DONE {
                self.record_metrics(&descriptor, queued);
            } else if error.is_none() {
                error = Some(status);
            }
            if let Err(code) = self.write_u32(desc_addr + 0x3C, status) {
                if error.is_none() {
                    error = Some(code);
                }
            }
            head = head.wrapping_add(1);
        }

        let raise = {
            let mut state = self.state.write().expect("npu state");
            state.queue_head = head;
            if let Some(code) = error {
                state.error = code;
                state.status = STATUS_ERROR;
                state.irq_status |= IRQ_ERROR;
            } else {
                state.status = STATUS_IDLE;
            }
            state.irq_status |= IRQ_DONE;
            state.irq_status & state.irq_enable != 0
        };
        if raise {
            let _ = self.irq.raise();
        }
    }

    fn finish_with_error(&self, code: u32) {
        let raise = {
            let mut state = self.state.write().expect("npu state");
            state.error = code;
            state.status = STATUS_ERROR;
            state.irq_status |= IRQ_ERROR;
            state.irq_status & state.irq_enable != 0
        };
        if raise {
            let _ = self.irq.raise();
        }
    }

    fn execute(&self, descriptor: &Descriptor) -> u32 {
        match descriptor.opcode {
            opcode::NOP | opcode::SYNC => completion::DONE,
            opcode::GEMM_INT8 => self.execute_gemm_int8(descriptor),
            opcode::SOFTMAX => self.execute_softmax(descriptor),
            _ => completion::INVALID_OPCODE,
        }
    }

    /// Account one completed compute descriptor in the timing model.
    ///
    /// Only successfully completed GEMM/softmax descriptors count: NOP/SYNC
    /// carry no modeled work and failed descriptors did not execute. Work
    /// counts (descriptors/MACs/bytes) are always accumulated so functional
    /// and timed models expose the same invariant metrics; only the
    /// nanosecond totals depend on the timing model.
    fn record_metrics(&self, descriptor: &Descriptor, queued: u32) {
        if let Some((macs, bytes)) = descriptor_work(descriptor) {
            let mut state = self.state.write().expect("npu state");
            state.work_descriptors = state.work_descriptors.saturating_add(1);
            state.work_macs = state.work_macs.saturating_add(macs);
            state.work_bytes = state.work_bytes.saturating_add(bytes);
        }
        let Some(timing) = self.timing else {
            return;
        };
        let breakdown = match descriptor.opcode {
            opcode::GEMM_INT8 => {
                timing.gemm_queued(descriptor.m, descriptor.n, descriptor.k, queued)
            }
            opcode::SOFTMAX => timing.softmax_queued(descriptor.n, queued),
            _ => return,
        };
        let mut state = self.state.write().expect("npu state");
        state.metrics.last = breakdown;
        state.metrics.total_compute_ns = state
            .metrics
            .total_compute_ns
            .saturating_add(breakdown.compute_ns);
        state.metrics.total_memory_ns = state
            .metrics
            .total_memory_ns
            .saturating_add(breakdown.memory_ns);
        state.metrics.total_duration_ns = state
            .metrics
            .total_duration_ns
            .saturating_add(breakdown.duration_ns);
        state.metrics.total_macs = state.metrics.total_macs.saturating_add(breakdown.macs);
        state.metrics.total_bytes = state.metrics.total_bytes.saturating_add(breakdown.bytes);
        state.metrics.descriptors = state.metrics.descriptors.saturating_add(1);
    }

    fn execute_gemm_int8(&self, descriptor: &Descriptor) -> u32 {
        if descriptor.dtype != dtype::INT8
            || descriptor.flags & !FLAG_RELU != 0
            || descriptor.scale != 0
        {
            return completion::INVALID_OPCODE;
        }

        let m = u64::from(descriptor.m);
        let n = u64::from(descriptor.n);
        let k = u64::from(descriptor.k);
        if m == 0 || n == 0 || k == 0 {
            return completion::OUT_OF_RANGE;
        }
        let Some(a_len) = m.checked_mul(k) else {
            return completion::OUT_OF_RANGE;
        };
        let Some(b_len) = k.checked_mul(n) else {
            return completion::OUT_OF_RANGE;
        };
        let Some(c_len) = m.checked_mul(n).and_then(|value| value.checked_mul(4)) else {
            return completion::OUT_OF_RANGE;
        };
        if descriptor.input_len < a_len.saturating_add(b_len) || descriptor.output_len < c_len {
            return completion::OUT_OF_RANGE;
        }
        let Some(total_len) = a_len.checked_add(b_len) else {
            return completion::OUT_OF_RANGE;
        };
        let Ok(total_len) = usize::try_from(total_len) else {
            return completion::OUT_OF_RANGE;
        };
        let Ok(m_usize) = usize::try_from(m) else {
            return completion::OUT_OF_RANGE;
        };
        let Ok(n_usize) = usize::try_from(n) else {
            return completion::OUT_OF_RANGE;
        };
        let Ok(k_usize) = usize::try_from(k) else {
            return completion::OUT_OF_RANGE;
        };

        let data = match self.read_bytes(descriptor.input_addr, total_len as u64) {
            Ok(data) => data,
            Err(code) => return code,
        };
        let (a, b) = data.split_at(a_len as usize);

        let mut output = Vec::with_capacity(m_usize * n_usize);
        for i in 0..m_usize {
            for j in 0..n_usize {
                let mut acc = 0i32;
                for kk in 0..k_usize {
                    let av = a[i * k_usize + kk] as i8 as i32;
                    let bv = b[kk * n_usize + j] as i8 as i32;
                    acc = acc.saturating_add(av.saturating_mul(bv));
                }
                if descriptor.flags & FLAG_RELU != 0 {
                    acc = acc.max(0);
                }
                output.push(acc as u32);
            }
        }

        for (index, value) in output.iter().enumerate() {
            if let Err(code) = self.write_u32(descriptor.output_addr + index as u64 * 4, *value) {
                return code;
            }
        }
        completion::DONE
    }

    fn execute_softmax(&self, descriptor: &Descriptor) -> u32 {
        if descriptor.dtype != dtype::FP32 || descriptor.flags != 0 || descriptor.scale != 0 {
            return completion::INVALID_OPCODE;
        }
        let n = descriptor.n as usize;
        if n == 0 {
            return completion::OUT_OF_RANGE;
        }
        let bytes = match u64::try_from(n).ok().and_then(|n| n.checked_mul(4)) {
            Some(bytes) => bytes,
            None => return completion::OUT_OF_RANGE,
        };
        if descriptor.input_len < bytes || descriptor.output_len < bytes {
            return completion::OUT_OF_RANGE;
        }
        let data = match self.read_bytes(descriptor.input_addr, bytes) {
            Ok(data) => data,
            Err(code) => return code,
        };
        let mut values = Vec::with_capacity(n);
        for chunk in data.as_chunks::<4>().0 {
            values.push(f32::from_le_bytes(*chunk));
        }
        let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let exps: Vec<f32> = values.iter().map(|value| (value - max).exp()).collect();
        let sum: f32 = exps.iter().sum();
        for (index, value) in exps.iter().enumerate() {
            let normalized = value / sum;
            if let Err(code) = self.write_u32(
                descriptor.output_addr + index as u64 * 4,
                normalized.to_bits(),
            ) {
                return code;
            }
        }
        completion::DONE
    }

    fn read_bytes(&self, addr: u64, len: u64) -> Result<Vec<u8>, u32> {
        let dma = self.dma.read().expect("npu dma lock poisoned").clone();
        let Some(dma) = dma else {
            return Err(completion::DEVICE_ERROR);
        };
        let Ok(len) = usize::try_from(len) else {
            return Err(completion::OUT_OF_RANGE);
        };
        match dma {
            NpuDma::Local(client) => client
                .read_bytes(addr, len)
                .map_err(|_| completion::BAD_ADDRESS),
            NpuDma::Port(client) => client
                .read_bytes(addr, len, SecurityWorld::Normal)
                .map_err(|_| completion::BAD_ADDRESS),
        }
    }

    fn write_u32(&self, addr: u64, value: u32) -> Result<(), u32> {
        let dma = self.dma.read().expect("npu dma lock poisoned").clone();
        let Some(dma) = dma else {
            return Err(completion::DEVICE_ERROR);
        };
        match dma {
            NpuDma::Local(client) => client
                .write_u32(addr, value)
                .map_err(|_| completion::BAD_ADDRESS),
            NpuDma::Port(client) => client
                .write_u32(addr, value, SecurityWorld::Normal)
                .map_err(|_| completion::BAD_ADDRESS),
        }
    }
}

impl Unit for Npu {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-accel-npu"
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
        if self.dma.read().expect("npu dma lock poisoned").is_none() {
            let port_client = self
                .dma_port
                .as_deref()
                .and_then(|port| DmaPortClient::from_ctx(ctx, port));
            let transport = match port_client {
                Some(client) => Some(NpuDma::Port(client)),
                None => DmaClient::from_ctx(ctx, 0).map(NpuDma::Local),
            };
            *self.dma.write().expect("npu dma lock poisoned") = transport;
        }
        if let Some(irq) = IrqOutput::resolve(ctx.irq_router, self.id(), "irq") {
            self.irq = irq;
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        let queue_size = self.state.read().expect("npu state").queue_size;
        *self.state.write().expect("npu state") = NpuState {
            queue_size,
            ..NpuState::default()
        };
        let _ = self.irq.lower();
        Ok(())
    }

    fn metrics_source(&self) -> Option<&dyn MetricsSource> {
        Some(self)
    }
}

impl MetricsSource for Npu {
    fn metric_descs(&self) -> &[MetricDesc] {
        NPU_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        let state = self.state.read().expect("npu state");
        vec![
            MetricSample {
                name: "descriptors",
                value: state.work_descriptors,
            },
            MetricSample {
                name: "total_macs",
                value: state.work_macs,
            },
            MetricSample {
                name: "total_bytes",
                value: state.work_bytes,
            },
            MetricSample {
                name: "total_compute_ns",
                value: state.metrics.total_compute_ns,
            },
            MetricSample {
                name: "total_memory_ns",
                value: state.metrics.total_memory_ns,
            },
            MetricSample {
                name: "total_duration_ns",
                value: state.metrics.total_duration_ns,
            },
        ]
    }
}

impl MemTarget for Npu {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        MMIO_SIZE
    }

    fn read(&self, offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        let state = self.state.read().expect("npu state");
        let value = match offset {
            REG_VERSION => ABI_VERSION,
            REG_CAPS => CAPS,
            REG_CONTROL => state.control,
            REG_STATUS => state.status,
            REG_QUEUE_BASE_LO => state.queue_base as u32,
            REG_QUEUE_BASE_HI => (state.queue_base >> 32) as u32,
            REG_QUEUE_SIZE => state.queue_size,
            REG_QUEUE_TAIL => state.queue_tail,
            REG_QUEUE_HEAD => state.queue_head,
            REG_IRQ_STATUS => state.irq_status,
            REG_IRQ_ENABLE => state.irq_enable,
            REG_ERROR => state.error,
            REG_LAST_COMPUTE_LO => state.metrics.last.compute_ns as u32,
            REG_LAST_COMPUTE_HI => (state.metrics.last.compute_ns >> 32) as u32,
            REG_LAST_MEMORY_LO => state.metrics.last.memory_ns as u32,
            REG_LAST_MEMORY_HI => (state.metrics.last.memory_ns >> 32) as u32,
            REG_LAST_DURATION_LO => state.metrics.last.duration_ns as u32,
            REG_LAST_DURATION_HI => (state.metrics.last.duration_ns >> 32) as u32,
            REG_LAST_MACS_LO => state.metrics.last.macs as u32,
            REG_LAST_MACS_HI => (state.metrics.last.macs >> 32) as u32,
            REG_LAST_BYTES_LO => state.metrics.last.bytes as u32,
            REG_LAST_BYTES_HI => (state.metrics.last.bytes >> 32) as u32,
            REG_TOTAL_COMPUTE_LO => state.metrics.total_compute_ns as u32,
            REG_TOTAL_COMPUTE_HI => (state.metrics.total_compute_ns >> 32) as u32,
            REG_TOTAL_MEMORY_LO => state.metrics.total_memory_ns as u32,
            REG_TOTAL_MEMORY_HI => (state.metrics.total_memory_ns >> 32) as u32,
            REG_TOTAL_DURATION_LO => state.metrics.total_duration_ns as u32,
            REG_TOTAL_DURATION_HI => (state.metrics.total_duration_ns >> 32) as u32,
            REG_TOTAL_MACS_LO => state.metrics.total_macs as u32,
            REG_TOTAL_MACS_HI => (state.metrics.total_macs >> 32) as u32,
            REG_TOTAL_BYTES_LO => state.metrics.total_bytes as u32,
            REG_TOTAL_BYTES_HI => (state.metrics.total_bytes >> 32) as u32,
            REG_DESCRIPTOR_COUNT_LO => state.metrics.descriptors as u32,
            REG_DESCRIPTOR_COUNT_HI => (state.metrics.descriptors >> 32) as u32,
            _ => 0,
        };
        Ok(u64::from(value))
    }

    fn write(&self, offset: u64, _size: MemAccessSize, val: u64) -> OmniResult<()> {
        let mut trigger = false;
        let mut irq_action = 0i8;
        let mut reset = false;
        {
            let mut state = self.state.write().expect("npu state");
            let value = val as u32;
            match offset {
                REG_CONTROL => {
                    state.control = value;
                    if value & 2 != 0 {
                        let queue_size = state.queue_size;
                        *state = NpuState {
                            queue_size,
                            ..NpuState::default()
                        };
                        reset = true;
                    }
                }
                REG_QUEUE_BASE_LO => {
                    state.queue_base = (state.queue_base & !0xFFFF_FFFF) | u64::from(value);
                }
                REG_QUEUE_BASE_HI => {
                    state.queue_base = (state.queue_base & 0xFFFF_FFFF) | (u64::from(value) << 32);
                }
                REG_QUEUE_SIZE => {
                    if value.is_power_of_two() && (16..=256).contains(&value) {
                        state.queue_size = value;
                    } else {
                        state.error = completion::QUEUE_ERROR;
                        state.status = STATUS_ERROR;
                    }
                }
                REG_QUEUE_TAIL => {
                    state.queue_tail = value;
                }
                REG_IRQ_STATUS => {
                    state.irq_status &= !value;
                    irq_action = if state.irq_status == 0 { -1 } else { 1 };
                }
                REG_IRQ_ENABLE => {
                    state.irq_enable = value;
                }
                REG_DOORBELL => {
                    trigger = value & 1 != 0;
                }
                _ => {}
            }
        }

        if reset {
            let _ = self.irq.lower();
        }
        if trigger {
            self.trace_event("mmio", "doorbell");
            self.process_queue();
        } else if irq_action > 0 {
            let _ = self.irq.raise();
        } else if irq_action < 0 {
            let _ = self.irq.lower();
        }
        Ok(())
    }
}

/// Typed manifest configuration for the NPU.
#[derive(Debug, Clone, Default, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
pub struct NpuConfig {
    /// MMIO base address.
    #[serde(default)]
    pub base: Option<u64>,
    /// MAC clock in Hz (timed fidelities only).
    #[serde(default)]
    pub clock_hz: Option<u64>,
    /// INT8 MACs per cycle.
    #[serde(default)]
    pub macs_per_cycle: Option<u32>,
    /// Internal SRAM bandwidth in bytes per nanosecond.
    #[serde(default)]
    pub sram_bytes_per_ns: Option<u64>,
    /// DMA bandwidth in bytes per nanosecond.
    #[serde(default)]
    pub dma_bytes_per_ns: Option<u64>,
    /// DMA bandwidth in GB/s; used when `dma_bytes_per_ns` is absent.
    #[serde(default)]
    pub bandwidth_gbps: Option<u64>,
    /// Fixed DMA latency in nanoseconds.
    #[serde(default)]
    pub dma_latency_ns: Option<u64>,
    /// Per-descriptor queue overhead in nanoseconds.
    #[serde(default)]
    pub queue_overhead_ns: Option<u64>,
    /// Outstanding descriptors before backpressure.
    #[serde(default)]
    pub queue_depth: Option<u32>,
    /// Boundary-owned DMA port to use instead of the local bus.
    #[serde(default)]
    pub dma_port: Option<String>,
}

impl NpuConfig {
    /// Resolve the analytical timing model for a fidelity level.
    fn timing(&self, level: FidelityLevel) -> Option<NpuTiming> {
        let mut timing = NpuTiming::for_fidelity(level)?;
        if let Some(value) = self.clock_hz {
            timing.clock_hz = value;
        }
        if let Some(value) = self.macs_per_cycle {
            timing.macs_per_cycle = value;
        }
        if let Some(value) = self.sram_bytes_per_ns {
            timing.sram_bytes_per_ns = value;
        }
        if let Some(value) = self.dma_bytes_per_ns.or(self.bandwidth_gbps) {
            timing.dma_bytes_per_ns = value;
        }
        if let Some(value) = self.dma_latency_ns {
            timing.dma_latency_ns = value;
        }
        if let Some(value) = self.queue_overhead_ns {
            timing.queue_overhead_ns = value;
        }
        if let Some(value) = self.queue_depth {
            timing.queue_depth = value;
        }
        Some(timing)
    }
}

/// Component class metadata and factory for the NPU.
pub fn npu_class() -> Result<ComponentClass, ComponentError> {
    const FIDELITIES: &[FidelityLevel] = &[
        FidelityLevel::Functional,
        FidelityLevel::Analytical,
        FidelityLevel::Loose,
        FidelityLevel::Approximate,
    ];
    ComponentClass::builder("rhetsim-accel-npu", ComponentCategory::Accelerator)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE)
        .roles(&[
            ComponentRole::MmioDevice,
            ComponentRole::IrqSource,
            ComponentRole::DmaInitiator,
        ])
        .fidelities(FIDELITIES)
        .models(&[
            ModelDesc::new("functional", FidelityLevel::Functional)
                .guarantees(ModelGuarantees::FUNCTIONAL)
                .metrics(NPU_METRICS),
            ModelDesc::new("analytical", FidelityLevel::Analytical)
                .guarantees(ModelGuarantees::ACCOUNTING)
                .metrics(NPU_METRICS),
            ModelDesc::new("loose", FidelityLevel::Loose)
                .guarantees(ModelGuarantees::ACCOUNTING)
                .metrics(NPU_METRICS),
            ModelDesc::new("approximate", FidelityLevel::Approximate)
                .guarantees(ModelGuarantees::ACCOUNTING)
                .metrics(NPU_METRICS),
        ])
        .config::<NpuConfig>()
        .registers(npu_register_map())
        .unit_factory(|ctx| {
            let config = ctx.config::<NpuConfig>()?;
            let base = config.base.unwrap_or(0);
            let mut npu = match config.timing(ctx.fidelity) {
                Some(timing) => Npu::with_timing(ctx.id.as_str(), base, timing),
                None => Npu::new(ctx.id.as_str(), base),
            };
            npu.set_dma_port(config.dma_port.clone());
            npu.set_clock(ctx.clock());
            npu.set_trace(ctx.trace("rhetsim-accel-npu"));
            Ok(Box::new(npu))
        })
        .build()
}

fn npu_register_map() -> RegisterMap {
    let ro = |offset, name, reset| RegSpec::new(offset, name, 4, Access::Ro, reset).special();
    let rw = |offset, name, reset| RegSpec::new(offset, name, 4, Access::Rw, reset);
    RegisterMap {
        registers: vec![
            ro(REG_VERSION, "VERSION", 0),
            ro(REG_CAPS, "CAPS", 0),
            rw(REG_CONTROL, "CONTROL", 0),
            ro(REG_STATUS, "STATUS", u64::from(STATUS_IDLE)),
            rw(REG_QUEUE_BASE_LO, "QUEUE_BASE_LO", 0),
            rw(REG_QUEUE_BASE_HI, "QUEUE_BASE_HI", 0),
            RegSpec::new(REG_QUEUE_SIZE, "QUEUE_SIZE", 4, Access::Rw, 64).preserve(),
            rw(REG_QUEUE_TAIL, "QUEUE_TAIL", 0),
            ro(REG_QUEUE_HEAD, "QUEUE_HEAD", 0),
            RegSpec::new(REG_IRQ_STATUS, "IRQ_STATUS", 4, Access::W1c, 0),
            rw(REG_IRQ_ENABLE, "IRQ_ENABLE", 0),
            ro(REG_ERROR, "ERROR", 0),
            RegSpec::new(REG_DOORBELL, "DOORBELL", 4, Access::Wo, 0),
            ro(REG_LAST_COMPUTE_LO, "LAST_COMPUTE_LO", 0),
            ro(REG_LAST_COMPUTE_HI, "LAST_COMPUTE_HI", 0),
            ro(REG_LAST_MEMORY_LO, "LAST_MEMORY_LO", 0),
            ro(REG_LAST_MEMORY_HI, "LAST_MEMORY_HI", 0),
            ro(REG_LAST_DURATION_LO, "LAST_DURATION_LO", 0),
            ro(REG_LAST_DURATION_HI, "LAST_DURATION_HI", 0),
            ro(REG_LAST_MACS_LO, "LAST_MACS_LO", 0),
            ro(REG_LAST_MACS_HI, "LAST_MACS_HI", 0),
            ro(REG_LAST_BYTES_LO, "LAST_BYTES_LO", 0),
            ro(REG_LAST_BYTES_HI, "LAST_BYTES_HI", 0),
            ro(REG_TOTAL_COMPUTE_LO, "TOTAL_COMPUTE_LO", 0),
            ro(REG_TOTAL_COMPUTE_HI, "TOTAL_COMPUTE_HI", 0),
            ro(REG_TOTAL_MEMORY_LO, "TOTAL_MEMORY_LO", 0),
            ro(REG_TOTAL_MEMORY_HI, "TOTAL_MEMORY_HI", 0),
            ro(REG_TOTAL_DURATION_LO, "TOTAL_DURATION_LO", 0),
            ro(REG_TOTAL_DURATION_HI, "TOTAL_DURATION_HI", 0),
            ro(REG_TOTAL_MACS_LO, "TOTAL_MACS_LO", 0),
            ro(REG_TOTAL_MACS_HI, "TOTAL_MACS_HI", 0),
            ro(REG_TOTAL_BYTES_LO, "TOTAL_BYTES_LO", 0),
            ro(REG_TOTAL_BYTES_HI, "TOTAL_BYTES_HI", 0),
            ro(REG_DESCRIPTOR_COUNT_LO, "DESCRIPTOR_COUNT_LO", 0),
            ro(REG_DESCRIPTOR_COUNT_HI, "DESCRIPTOR_COUNT_HI", 0),
        ],
        arrays: Vec::new(),
    }
}

rhetsim_component::register_component!(npu_class, NPU_CLASS_REGISTRATION);

#[cfg(test)]
mod class_tests {
    use super::*;

    #[test]
    fn npu_class_metadata_and_typed_config() {
        let class = npu_class().expect("NPU class");
        assert_eq!(class.kind, "rhetsim-accel-npu");
        assert_eq!(class.category, ComponentCategory::Accelerator);
        assert!(class.caps.contains(UnitCaps::ADDRESSABLE));
        assert_eq!(class.default_fidelity(), FidelityLevel::Functional);
        let registers = class.registers.as_ref().expect("register map");
        assert_eq!(registers.registers.len(), 35);
        assert_eq!(registers.registers[0].name, "VERSION");

        assert!((class.validate_config)(
            &serde_json::json!({"base": 0x1000_1000, "dma_latency_ns": 50})
        )
        .is_ok());
        assert!((class.validate_config)(&serde_json::json!({"unknown": 1})).is_err());
    }
}
