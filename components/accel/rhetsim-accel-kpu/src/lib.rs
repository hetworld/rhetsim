//! K230 KPU ("gnne") functional model.
//!
//! K3.0 models the runtime-visible register contract: the 64-bit control
//! write-mask, the idle/reset status handshake, the timeout shadow and a
//! level-sensitive completion IRQ. Jobs complete immediately.
//!
//! K3.1 adds the instruction layer: [`isa`] holds the full GNNE encoding
//! table and decoder extracted from the nncase K230 compiler, and [`vm`]
//! interprets the instruction set (scalar/control, L2 transfers, MFU, and
//! the DM/PU/ACT0/PDP0 compute pipeline).  Enabling the unit through the
//! control register runs the patched program between the start/end PCs,
//! after mirroring the CPU-visible L2 tensor-table window into internal
//! bank 0, and completes the status/IRQ handshake.
//!
//! The vendor kernel driver is only an IRQ/poll shim. The nncase K230 runtime
//! maps the register file through `/dev/mem` and drives it directly, so the
//! model exposes plain MMIO at `0x8040_0000` with the register file starting
//! at `0xF0`.

pub mod isa;
pub mod vm;

use crate::vm::{Stop, Vm, L2_BANKS, L2_BANK_SIZE};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::metrics::{MetricDesc, MetricKind, MetricSample, MetricUnit, MetricsSource};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::sync::{Arc, OnceLock, RwLock};

/// MMIO window: KPU configuration + FFT window (the AI2D has its own target).
pub const MMIO_SIZE: u64 = 0xC00;

/// Vector instruction cache configuration (unused by the demo runtime).
pub const REG_ICACHE_CFG: u64 = 0x0F0;
/// Program start PC (u32).
pub const REG_START_PC: u64 = 0x100;
/// Program end PC (u32).
pub const REG_END_PC: u64 = 0x104;
/// Breakpoint PC (u32).
pub const REG_BREAKPOINT_PC: u64 = 0x108;
/// Control register: value bits [31:0], write mask bits [63:32].
pub const REG_CTRL: u64 = 0x128;
/// Status word 0; word 1 holds the per-unit status.
pub const REG_STATUS: u64 = 0x130;
/// AI2D PC handshake (written by the GNNE when it drives AI2D).
pub const REG_AI2D_PC: u64 = 0x180;
/// Watchdog timeout in microseconds.
pub const REG_TIME_OUT: u64 = 0x190;
/// Clock-gate switch.
pub const REG_CLK_GATE: u64 = 0x200;

/// Enable the KPU.
pub const CTRL_ENABLE: u32 = 1 << 0;
/// Clear the CPU interrupt.
pub const CTRL_CPU_INTR_CLEAR: u32 = 1 << 2;
/// Enter debug mode.
pub const CTRL_DEBUG_MODE: u32 = 1 << 3;

/// CPU-visible KPU L2 window.  The nncase runtime maps 512 bytes at this
/// physical address and writes the tensor address table there; the program
/// reads the same bytes from internal L2 bank 0 with `LW rd, x0, offset`.
pub const L2_WINDOW_BASE: u64 = 0x8000_0000;
/// Size of the tensor address table window.
pub const L2_WINDOW_LEN: usize = 512;
/// Instruction budget used when the timeout register is zero.
const DEFAULT_STEP_BUDGET: u64 = 50_000_000;
/// Hard cap on the per-job instruction budget.
const MAX_STEP_BUDGET: u64 = 200_000_000;

/// `kpu_work_status` field shift in status word 0.
pub const STATUS_WORK_SHIFT: u32 = 14;
/// `reset_status` field shift in status word 0.
pub const STATUS_RESET_SHIFT: u32 = 24;
/// CPU interrupt status bit.
pub const STATUS_INTR: u64 = 1 << 31;

/// Work status: idle.
pub const WORK_IDLE: u64 = 0;
/// Work status: running.
pub const WORK_RUNNING: u64 = 1;
/// Work status: pending.
pub const WORK_PENDING: u64 = 2;
/// Work status: error.
pub const WORK_ERROR: u64 = 3;

#[derive(Debug, Clone)]
struct KpuState {
    /// Byte image of the register file (reads are served from here).
    regs: Vec<u8>,
    /// Decoded control value (write-mask already applied).
    ctrl: u32,
    /// Enable latch.
    enabled: bool,
    work_status: u64,
    exception: u64,
    reset_status: u64,
    intr_status: bool,
    intr_num: u32,
    jobs: u64,
    /// Sum of the executed instruction counts of successfully completed jobs
    /// (the functional oracle for cross-model step checks).
    steps: u64,
    last_start_pc: u32,
    last_end_pc: u32,
    /// Internal L2 banks, created on the first job and preserved across
    /// jobs like the real KPU's work memory. Reset clears them.
    l2: Option<Vec<Vec<u8>>>,
}

impl Default for KpuState {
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
            steps: 0,
            last_start_pc: 0,
            last_end_pc: 0,
            l2: None,
        };
        state.refresh_status();
        state
    }
}

impl KpuState {
    fn read_u32(&self, offset: u64) -> u32 {
        read_u32(&self.regs, offset)
    }

    /// Rebuild status words 0/1 in the register image.
    fn refresh_status(&mut self) {
        let low = (self.work_status << STATUS_WORK_SHIFT)
            | (self.exception << 22)
            | (self.reset_status << STATUS_RESET_SHIFT)
            | (u64::from(self.intr_status) << 31)
            | (u64::from(self.intr_num) << 32);
        write_u64(&mut self.regs, REG_STATUS, low);
        write_u64(&mut self.regs, REG_STATUS + 8, 0);
    }

    fn complete_job(&mut self) {
        self.work_status = WORK_IDLE;
        self.exception = 0;
        self.reset_status = 0;
        self.intr_status = true;
        self.intr_num = 0;
        self.jobs = self.jobs.saturating_add(1);
        self.refresh_status();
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

/// Functional K230 KPU model.
pub struct Kpu {
    id: UnitId,
    base: u64,
    bus: RwLock<Option<Arc<MemBus>>>,
    initiator: u32,
    state: RwLock<KpuState>,
    irq_line: Option<IrqLine>,
}

impl Kpu {
    /// Create a KPU at `base`; the DMA bus is injected by `realize`.
    pub fn new(id: &str, base: u64) -> Self {
        Self::with_parts(id, base, None)
    }

    /// Create a KPU with a pre-attached DMA bus (unit tests).
    pub fn with_bus(id: &str, base: u64, bus: Arc<MemBus>) -> Self {
        Self::with_parts(id, base, Some(bus))
    }

    fn with_parts(id: &str, base: u64, bus: Option<Arc<MemBus>>) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            bus: RwLock::new(bus),
            initiator: 2,
            state: RwLock::new(KpuState::default()),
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
        *self.bus.write().expect("kpu bus lock poisoned") = Some(bus);
    }

    /// Attach the completion interrupt line.
    pub fn attach_irq(&mut self, line: IrqLine) {
        self.irq_line = Some(line);
    }

    /// Completed job count (probe/benchmark observability).
    pub fn jobs(&self) -> u64 {
        self.state.read().expect("kpu state").jobs
    }

    /// Sum of the executed instruction counts of successfully completed jobs.
    pub fn kpu_steps(&self) -> u64 {
        self.state.read().expect("kpu state").steps
    }

    /// Program counter range of the last enabled job.
    pub fn last_pc_range(&self) -> (u32, u32) {
        let state = self.state.read().expect("kpu state");
        (state.last_start_pc, state.last_end_pc)
    }

    /// Execute the enabled job with the interpreter and update the status
    /// handshake.  Faults and step-limit exhaustion set the error status and
    /// still raise the interrupt so the runtime never hangs.
    fn run_job(&self, state: &mut KpuState) {
        let bus = self.bus.read().expect("kpu bus lock poisoned").clone();
        let Some(bus) = bus else {
            // Unit tests without a bus keep the immediate-completion mode.
            state.complete_job();
            return;
        };
        // The KPU's internal L2 is device memory: carry it across jobs.
        let l2 = state
            .l2
            .take()
            .unwrap_or_else(|| (0..L2_BANKS).map(|_| vec![0u8; L2_BANK_SIZE]).collect());
        let mut vm = Vm::with_l2_storage(&bus, self.initiator, l2);
        // Mirror the CPU-visible L2 window into internal bank 0 before the
        // program reads the tensor address table.
        if let Ok(table) = bus.read_bytes(L2_WINDOW_BASE, L2_WINDOW_LEN, self.initiator) {
            let _ = vm.l2_write(0, &table);
        }
        let timeout = u64::from(state.read_u32(REG_TIME_OUT));
        let budget = if timeout == 0 {
            DEFAULT_STEP_BUDGET
        } else {
            timeout.saturating_mul(1000).min(MAX_STEP_BUDGET)
        };
        let start = state.last_start_pc;
        let outcome = vm.run(start, state.last_end_pc, budget);
        state.l2 = Some(vm.into_l2());
        match outcome {
            Ok(Stop::End { steps, .. }) | Ok(Stop::Interrupt { steps, .. }) => {
                state.steps = state.steps.saturating_add(steps);
                tracing::trace!(
                    target: trace::MMIO,
                    unit = "kpu",
                    steps,
                    "kpu: complete"
                );
                state.complete_job();
            }
            Ok(Stop::PcOutOfRange { pc, steps }) if pc > state.last_end_pc => {
                // The runtime's end PC may cut the program before its END.
                state.steps = state.steps.saturating_add(steps);
                state.complete_job();
            }
            Ok(Stop::PcOutOfRange { pc, .. }) => {
                Self::fail_job(state, "pc below start");
                tracing::warn!(target: trace::MMIO, unit = "kpu", pc, "kpu: pc fault");
            }
            Ok(Stop::StepLimit { pc, steps }) => {
                Self::fail_job(state, "step limit");
                tracing::warn!(
                    target: trace::MMIO,
                    unit = "kpu",
                    pc,
                    steps,
                    "kpu: step limit"
                );
            }
            Err(fault) => {
                Self::fail_job(state, "instruction fault");
                tracing::warn!(target: trace::MMIO, unit = "kpu", %fault, "kpu: fault");
            }
        }
    }

    fn fail_job(state: &mut KpuState, reason: &str) {
        state.work_status = WORK_ERROR;
        state.exception = 1;
        state.intr_status = true;
        state.intr_num = 0;
        state.refresh_status();
        tracing::warn!(target: trace::MMIO, unit = "kpu", reason, "kpu: error");
    }

    fn handle_ctrl_write(&self, state: &mut KpuState, end: usize) {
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
            state.last_start_pc = state.read_u32(REG_START_PC);
            state.last_end_pc = state.read_u32(REG_END_PC);
            tracing::trace!(
                target: trace::MMIO,
                unit = "kpu",
                start_pc = state.last_start_pc,
                end_pc = state.last_end_pc,
                "kpu: enable"
            );
            // Run the patched program from the runtime-provided range.
            self.run_job(state);
        } else if !now_enabled && state.enabled {
            state.enabled = false;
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
        // Keep the control image coherent with the decoded latch.
        write_u64(
            &mut state.regs,
            REG_CTRL,
            u64::from(state.ctrl) | (u64::from(mask) << 32),
        );
    }
}

impl Unit for Kpu {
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
        if self.bus.read().expect("kpu bus lock poisoned").is_none() {
            *self.bus.write().expect("kpu bus lock poisoned") = ctx.mem_bus.clone();
        }
        if self.irq_line.is_none() {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
                self.irq_line = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        *self.state.write().expect("kpu state") = KpuState::default();
        if let Some(line) = &self.irq_line {
            let _ = line.lower();
        }
        Ok(())
    }

    fn metrics_source(&self) -> Option<&dyn MetricsSource> {
        Some(self)
    }
}

/// Metrics exposed by the functional KPU model.
pub const FUNCTIONAL_KPU_METRICS: &[MetricDesc] = &[
    MetricDesc {
        name: "jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "completed jobs",
    },
    MetricDesc {
        name: "failed_jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "rejected jobs",
    },
    MetricDesc {
        name: "kpu_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "executed instructions",
    },
    MetricDesc {
        name: "last_duration_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Gauge,
        invariant: false,
        description: "no modeled duration in the functional model",
    },
];

impl MetricsSource for Kpu {
    fn metric_descs(&self) -> &[MetricDesc] {
        FUNCTIONAL_KPU_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        vec![
            MetricSample {
                name: "jobs",
                value: self.jobs(),
            },
            MetricSample {
                name: "failed_jobs",
                value: 0,
            },
            MetricSample {
                name: "kpu_steps",
                value: self.kpu_steps(),
            },
            MetricSample {
                name: "last_duration_ns",
                value: 0,
            },
        ]
    }
}

impl MemTarget for Kpu {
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
        let state = self.state.read().expect("kpu state");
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
            let mut state = self.state.write().expect("kpu state");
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

    #[test]
    fn reset_is_idle() {
        let kpu = Kpu::new("kpu0", 0x8040_0000);
        let status = kpu.read(REG_STATUS, MemAccessSize::U64).expect("status");
        assert_eq!((status >> STATUS_WORK_SHIFT) & 3, WORK_IDLE);
        assert_eq!(status & STATUS_INTR, 0);
    }

    #[test]
    fn ctrl_write_mask_and_status_image() {
        let kpu = Kpu::new("kpu0", 0x8040_0000);
        kpu.write(REG_START_PC, MemAccessSize::U32, 0x1000)
            .expect("start pc");
        kpu.write(REG_END_PC, MemAccessSize::U32, 0x2000)
            .expect("end pc");
        // Enable with a 64-bit value+mask write, as the runtime does.
        kpu.write(REG_CTRL, MemAccessSize::U64, 0x0000_0009_0000_0009)
            .expect("ctrl");
        let status = kpu.read(REG_STATUS, MemAccessSize::U64).expect("status");
        assert_eq!((status >> STATUS_WORK_SHIFT) & 3, WORK_IDLE);
        assert_ne!(status & STATUS_INTR, 0, "completion interrupt pending");
        assert_eq!(kpu.last_pc_range(), (0x1000, 0x2000));
        assert_eq!(kpu.jobs(), 1);
        // Driver ack clears the interrupt.
        kpu.write(REG_CTRL, MemAccessSize::U64, 0x0000_0004_0000_0004)
            .expect("ack");
        let status = kpu.read(REG_STATUS, MemAccessSize::U64).expect("status");
        assert_eq!(status & STATUS_INTR, 0);
    }
}
