//! GpgpuCtrl — control registers (MemTarget) and command processing logic.

use crate::sm::{SimtHart, StreamingMultiprocessor, Warp, DEFAULT_NUM_SMS, DEFAULT_WARP_SIZE};
use crate::vram_ctrl::GpgpuVram;
use rhetsim_core::backend::transaction::{
    Completion, CompletionQueue, Request, RequestOp, TransactionEngine, TransactionId,
};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::{MemAccessSize, MemTarget, MemoryTiming};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

const CMD_DOORBELL: u64 = 0x00;
const CMD_STATUS: u64 = 0x04;
const CMD_OP: u64 = 0x08;
const CMD_LEN: u64 = 0x0C;
const CMD_SRC_A: u64 = 0x10;
const CMD_SRC_B: u64 = 0x14;
const CMD_DST: u64 = 0x18;
const CMD_KERN_ADDR: u64 = 0x1C;
const CMD_GRID_DIM: u64 = 0x20;
const CMD_BLOCK_DIM: u64 = 0x24;

pub const STATUS_IDLE: u32 = 0;
pub const STATUS_BUSY: u32 = 1;
pub const STATUS_DONE: u32 = 2;

pub const OP_NOP: u32 = 0;
pub const OP_VECTOR_ADD: u32 = 1;
pub const OP_VECTOR_MUL: u32 = 2;
pub const OP_KERNEL: u32 = 3;

/// Analytical GPGPU timing parameters.
///
/// This is a deliberately simple throughput model: compute time comes from
/// warp-level issue slots, memory time from [`MemoryTiming`], and the two are
/// overlapped with `max`. It is not a calibrated microarchitectural model.
#[derive(Debug, Clone, Copy)]
pub struct GpgpuTiming {
    /// Core clock in Hz.
    pub clock_hz: u64,
    /// Number of streaming multiprocessors.
    pub sm_count: u32,
    /// Warp instructions issued per SM per cycle.
    pub ipc_per_sm: u32,
    /// Attached memory timing.
    pub memory: MemoryTiming,
    /// Whether compute and memory time overlap (L2 loose) or serialize (L3).
    pub overlap: bool,
}

impl Default for GpgpuTiming {
    fn default() -> Self {
        Self {
            clock_hz: 1_000_000_000,
            sm_count: DEFAULT_NUM_SMS as u32,
            ipc_per_sm: 1,
            memory: MemoryTiming::default(),
            overlap: true,
        }
    }
}

impl GpgpuTiming {
    /// Modeled kernel duration from warp steps and touched bytes.
    pub fn model_ns(&self, steps: u64, bytes: u64, queued: u32) -> u64 {
        let issue_width = u64::from(self.sm_count).saturating_mul(u64::from(self.ipc_per_sm));
        let compute_ns = if self.clock_hz == 0 || issue_width == 0 {
            0
        } else {
            ((u128::from(steps) * 1_000_000_000)
                / (u128::from(self.clock_hz) * u128::from(issue_width))) as u64
        };
        let memory_ns = self.memory.service_ns(bytes, queued);
        if self.overlap {
            compute_ns.max(memory_ns)
        } else {
            compute_ns.saturating_add(memory_ns)
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct KernelStats {
    steps: u64,
    bytes: u64,
}

pub struct GpgpuCtrl {
    status: AtomicU32,
    pending: AtomicU32,
    op: AtomicU32,
    len: AtomicU32,
    src_a: AtomicU32,
    src_b: AtomicU32,
    dst: AtomicU32,
    kern_addr: AtomicU32,
    grid_dim: AtomicU32,
    block_dim: AtomicU32,
    vram: Arc<GpgpuVram>,
    queue: CompletionQueue,
    timing: Option<GpgpuTiming>,
    kernels: AtomicU64,
    steps: AtomicU64,
    bytes: AtomicU64,
    last_duration_ns: AtomicU64,
}

impl GpgpuCtrl {
    pub fn new(vram: Arc<GpgpuVram>) -> Self {
        Self::with_timing(vram, None)
    }

    /// Create a controller with an optional analytical timing model.
    pub fn with_timing(vram: Arc<GpgpuVram>, timing: Option<GpgpuTiming>) -> Self {
        Self {
            status: AtomicU32::new(STATUS_IDLE),
            pending: AtomicU32::new(0),
            op: AtomicU32::new(OP_NOP),
            len: AtomicU32::new(0),
            src_a: AtomicU32::new(0),
            src_b: AtomicU32::new(0),
            dst: AtomicU32::new(0),
            kern_addr: AtomicU32::new(0),
            grid_dim: AtomicU32::new(0),
            block_dim: AtomicU32::new(0),
            vram,
            queue: CompletionQueue::new(),
            timing,
            kernels: AtomicU64::new(0),
            steps: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            last_duration_ns: AtomicU64::new(0),
        }
    }

    /// Completed kernel/operation counters and the last modeled duration.
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        (
            self.kernels.load(Ordering::Acquire),
            self.steps.load(Ordering::Acquire),
            self.bytes.load(Ordering::Acquire),
            self.last_duration_ns.load(Ordering::Acquire),
        )
    }

    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    /// The analytical timing model, if configured.
    pub fn timing(&self) -> Option<GpgpuTiming> {
        self.timing
    }

    pub fn process_command(&self) -> OmniResult<u64> {
        if !self.has_pending() {
            return Ok(0);
        }

        let request = self.pending_request();
        let id = self.queue.next_id();
        let completion = self.execute(id, request)?;
        self.pending.store(0, Ordering::Release);
        self.status.store(STATUS_DONE, Ordering::Release);
        Ok(completion.duration_ns)
    }

    fn pending_request(&self) -> Request {
        let op = self.op.load(Ordering::Acquire);
        if op == OP_KERNEL {
            Request::new(RequestOp::Kernel {
                entry: self.kern_addr.load(Ordering::Acquire) as u64,
                grid: [self.grid_dim.load(Ordering::Acquire), 1, 1],
                block: [self.block_dim.load(Ordering::Acquire), 1, 1],
                args: 0,
            })
        } else {
            Request::new(RequestOp::Accel {
                opcode: op,
                args: [
                    self.len.load(Ordering::Acquire) as u64,
                    self.src_a.load(Ordering::Acquire) as u64,
                    self.src_b.load(Ordering::Acquire) as u64,
                    self.dst.load(Ordering::Acquire) as u64,
                ],
            })
        }
    }

    fn execute(&self, id: TransactionId, request: Request) -> OmniResult<Completion> {
        self.status.store(STATUS_BUSY, Ordering::Release);
        let completion = match request.op {
            RequestOp::Kernel {
                entry, grid, block, ..
            } => {
                let stats = self.exec_kernel(entry, grid[0], block[0]);
                let duration = self
                    .timing
                    .map(|timing| timing.model_ns(stats.steps, stats.bytes, 0))
                    // L0 placeholder: one SIMT step costs one simulated ns.
                    .unwrap_or(stats.steps);
                self.kernels.fetch_add(1, Ordering::AcqRel);
                self.steps.fetch_add(stats.steps, Ordering::AcqRel);
                self.bytes.fetch_add(stats.bytes, Ordering::AcqRel);
                self.last_duration_ns.store(duration, Ordering::Release);
                Completion::ok(id, request, duration, stats.steps, 0)
            }
            RequestOp::Accel { opcode, args } => {
                let len = self.exec_accel(opcode, args);
                let bytes = len.saturating_mul(12);
                let duration = self
                    .timing
                    .map(|timing| timing.model_ns(len, bytes, 0))
                    .unwrap_or(len);
                self.steps.fetch_add(len, Ordering::AcqRel);
                self.bytes.fetch_add(bytes, Ordering::AcqRel);
                self.last_duration_ns.store(duration, Ordering::Release);
                Completion::ok(id, request, duration, len, 0)
            }
            _ => {
                self.status.store(STATUS_DONE, Ordering::Release);
                return Err(OmniError::NotSupported("gpgpu transaction op"));
            }
        };
        self.status.store(STATUS_DONE, Ordering::Release);
        Ok(completion)
    }

    fn exec_accel(&self, opcode: u32, args: [u64; 4]) -> u64 {
        match opcode {
            OP_VECTOR_ADD => self.exec_vector_op(true, args[0] as usize, args[1], args[2], args[3]),
            OP_VECTOR_MUL => {
                self.exec_vector_op(false, args[0] as usize, args[1], args[2], args[3])
            }
            _ => 0,
        }
    }

    fn exec_vector_op(
        &self,
        is_add: bool,
        len: usize,
        src_a_off: u64,
        src_b_off: u64,
        dst_off: u64,
    ) -> u64 {
        for i in 0..len {
            let off = (i as u64) * 4;
            let a = self.vram.read_u32(src_a_off + off).unwrap_or(0);
            let b = self.vram.read_u32(src_b_off + off).unwrap_or(0);
            let result = if is_add {
                a.wrapping_add(b)
            } else {
                a.wrapping_mul(b)
            };
            let _ = self.vram.write_u32(dst_off + off, result);
        }
        len as u64
    }

    fn exec_kernel(&self, kern_addr: u64, grid_dim: u32, block_dim: u32) -> KernelStats {
        let warp_size = DEFAULT_WARP_SIZE;
        let num_sms = DEFAULT_NUM_SMS;

        let mut sms: Vec<StreamingMultiprocessor> = (0..num_sms)
            .map(|i| StreamingMultiprocessor::new(i as u32, Arc::clone(&self.vram)))
            .collect();

        let mut warp_idx = 0usize;
        for block_id in 0..grid_dim {
            let mut block_threads: Vec<SimtHart> = (0..block_dim)
                .map(|tid| SimtHart::new(kern_addr, tid, block_id, block_dim, grid_dim))
                .collect();

            while !block_threads.is_empty() {
                let chunk_end = block_threads.len().min(warp_size);
                let chunk: Vec<SimtHart> = block_threads.drain(..chunk_end).collect();
                sms[warp_idx % num_sms].add_warp(Warp::new(chunk));
                warp_idx += 1;
            }
        }

        let mut total_steps = 0u64;
        loop {
            let mut all_done = true;
            for sm in &mut sms {
                if !sm.is_done() {
                    sm.step();
                    total_steps += 1;
                    all_done = false;
                }
            }
            if all_done {
                break;
            }
        }

        let bytes = sms.iter().map(StreamingMultiprocessor::mem_bytes).sum();
        KernelStats {
            steps: total_steps,
            bytes,
        }
    }
}

impl TransactionEngine for GpgpuCtrl {
    fn submit(&self, request: Request) -> OmniResult<Completion> {
        self.queue
            .complete_now(request, |id, request| self.execute(id, request))
    }

    fn submit_async(&self, request: Request) -> OmniResult<TransactionId> {
        self.queue
            .queue_now(request, |id, request| self.execute(id, request))
    }

    fn poll_completion(&self) -> Option<Completion> {
        self.queue.pop()
    }

    fn pending(&self) -> usize {
        self.queue.pending()
    }
}

impl MemTarget for GpgpuCtrl {
    fn target_id(&self) -> u32 {
        0
    }
    fn base(&self) -> u64 {
        0
    }
    fn size(&self) -> u64 {
        256
    }

    fn read(&self, offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        let val = match offset {
            CMD_STATUS => self.status.load(Ordering::Acquire),
            CMD_OP => self.op.load(Ordering::Acquire),
            CMD_LEN => self.len.load(Ordering::Acquire),
            CMD_SRC_A => self.src_a.load(Ordering::Acquire),
            CMD_SRC_B => self.src_b.load(Ordering::Acquire),
            CMD_DST => self.dst.load(Ordering::Acquire),
            CMD_KERN_ADDR => self.kern_addr.load(Ordering::Acquire),
            CMD_GRID_DIM => self.grid_dim.load(Ordering::Acquire),
            CMD_BLOCK_DIM => self.block_dim.load(Ordering::Acquire),
            _ => 0,
        };
        Ok(val as u64)
    }

    fn write(&self, offset: u64, _size: MemAccessSize, val: u64) -> OmniResult<()> {
        let v = val as u32;
        match offset {
            CMD_DOORBELL => {
                self.pending.store(1, Ordering::Release);
            }
            CMD_OP => {
                self.op.store(v, Ordering::Release);
            }
            CMD_LEN => {
                self.len.store(v, Ordering::Release);
            }
            CMD_SRC_A => {
                self.src_a.store(v, Ordering::Release);
            }
            CMD_SRC_B => {
                self.src_b.store(v, Ordering::Release);
            }
            CMD_DST => {
                self.dst.store(v, Ordering::Release);
            }
            CMD_KERN_ADDR => {
                self.kern_addr.store(v, Ordering::Release);
            }
            CMD_GRID_DIM => {
                self.grid_dim.store(v, Ordering::Release);
            }
            CMD_BLOCK_DIM => {
                self.block_dim.store(v, Ordering::Release);
            }
            _ => {}
        }
        Ok(())
    }
}
