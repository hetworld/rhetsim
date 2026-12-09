//! GPGPU — functional accelerator with control registers, VRAM, and command processing.

pub mod class;
pub mod cmd_proc;
pub mod sm;
pub mod vram_ctrl;

pub use class::{gpgpu_class, GpgpuConfig, GPGPU_METRICS, KIND};

use crate::cmd_proc::GpgpuCtrl;
pub use crate::cmd_proc::GpgpuTiming;
use crate::vram_ctrl::GpgpuVram;
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::backend::transaction::{
    Completion, Request, RequestOp, TransactionEngine, TransactionId,
};
use rhetsim_core::error::OmniResult;
use rhetsim_core::metrics::{MetricDesc, MetricSample, MetricsSource};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Arc;

pub struct Gpgpu {
    id: UnitId,
    ctrl: Arc<GpgpuCtrl>,
    vram: Arc<GpgpuVram>,
}

impl Gpgpu {
    pub fn new(id: &str, vram_size: usize) -> Self {
        let vram = Arc::new(GpgpuVram::new(vram_size));
        let ctrl = Arc::new(GpgpuCtrl::new(Arc::clone(&vram)));
        Self {
            id: UnitId::new(id),
            ctrl,
            vram,
        }
    }

    /// Create a GPGPU with an analytical timing model.
    pub fn with_timing(id: &str, vram_size: usize, timing: GpgpuTiming) -> Self {
        let vram = Arc::new(GpgpuVram::new(vram_size));
        let ctrl = Arc::new(GpgpuCtrl::with_timing(Arc::clone(&vram), Some(timing)));
        Self {
            id: UnitId::new(id),
            ctrl,
            vram,
        }
    }

    /// The analytical timing model, if configured.
    pub fn timing(&self) -> Option<GpgpuTiming> {
        self.ctrl.timing()
    }

    pub fn ctrl(&self) -> &GpgpuCtrl {
        &self.ctrl
    }
    pub fn vram(&self) -> &GpgpuVram {
        self.vram.as_ref()
    }

    pub fn ctrl_arc(&self) -> Arc<GpgpuCtrl> {
        Arc::clone(&self.ctrl)
    }
    pub fn vram_arc(&self) -> Arc<GpgpuVram> {
        Arc::clone(&self.vram)
    }

    /// Submit a kernel and return its completion.
    pub fn submit_kernel(
        &self,
        entry: u64,
        grid: [u32; 3],
        block: [u32; 3],
    ) -> OmniResult<Completion> {
        self.ctrl.submit(Request::new(RequestOp::Kernel {
            entry,
            grid,
            block,
            args: 0,
        }))
    }

    /// Submit a kernel and return its transaction id for later polling.
    pub fn submit_kernel_async(
        &self,
        entry: u64,
        grid: [u32; 3],
        block: [u32; 3],
    ) -> OmniResult<TransactionId> {
        self.ctrl.submit_async(Request::new(RequestOp::Kernel {
            entry,
            grid,
            block,
            args: 0,
        }))
    }
}

impl TransactionEngine for Gpgpu {
    fn submit(&self, request: Request) -> OmniResult<Completion> {
        self.ctrl.submit(request)
    }

    fn submit_async(&self, request: Request) -> OmniResult<TransactionId> {
        self.ctrl.submit_async(request)
    }

    fn poll_completion(&self) -> Option<Completion> {
        self.ctrl.poll_completion()
    }

    fn pending(&self) -> usize {
        self.ctrl.pending()
    }
}

impl Unit for Gpgpu {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        KIND
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE | UnitCaps::ADDRESSABLE | UnitCaps::TRANSACTIONAL
    }

    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }

    fn as_transaction_engine(&self) -> Option<&dyn TransactionEngine> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        Ok(())
    }

    fn metrics_source(&self) -> Option<&dyn MetricsSource> {
        Some(self)
    }
}

impl MetricsSource for Gpgpu {
    fn metric_descs(&self) -> &[MetricDesc] {
        class::GPGPU_METRICS
    }

    fn sample_metrics(&self) -> Vec<MetricSample> {
        let (kernels, steps, bytes, last_duration_ns) = self.ctrl.counters();
        vec![
            MetricSample {
                name: "kernels",
                value: kernels,
            },
            MetricSample {
                name: "steps",
                value: steps,
            },
            MetricSample {
                name: "bytes",
                value: bytes,
            },
            MetricSample {
                name: "last_duration_ns",
                value: last_duration_ns,
            },
        ]
    }
}

impl ExecutionBackend for Gpgpu {
    fn exec(&mut self, _budget_ns: u64) -> OmniResult<u64> {
        self.ctrl.process_command()
    }

    fn reset(&mut self) -> OmniResult<()> {
        Unit::reset(self)
    }

    fn save_state(&self) -> OmniResult<Vec<u8>> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _data: &[u8]) -> OmniResult<()> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "gpgpu-functional"
    }
}

pub fn register() {}

rhetsim_component::register_component!(class::gpgpu_class, GPGPU_CLASS_REGISTRATION);

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::mem::{MemAccessSize, MemTarget, MemoryTiming};

    #[test]
    fn test_gpgpu_vram_read_write() {
        let gpu = Gpgpu::new("gpu0", 64 * 1024);
        gpu.vram().write(0, MemAccessSize::U32, 0xDEADBEEF).unwrap();
        assert_eq!(gpu.vram().read(0, MemAccessSize::U32).unwrap(), 0xDEADBEEF);

        gpu.vram()
            .write(100, MemAccessSize::U64, 0x0123456789ABCDEF)
            .unwrap();
        assert_eq!(
            gpu.vram().read(100, MemAccessSize::U64).unwrap(),
            0x0123456789ABCDEF
        );
    }

    #[test]
    fn test_gpgpu_idle() {
        let mut gpu = Gpgpu::new("gpu0", 64 * 1024);
        let consumed = gpu.exec(1000).unwrap();
        assert_eq!(consumed, 0);
    }

    #[test]
    fn test_gpgpu_vector_add() {
        let mut gpu = Gpgpu::new("gpu0", 64 * 1024);

        let src_a_off: u64 = 0x0000;
        let src_b_off: u64 = 0x1000;
        let dst_off: u64 = 0x2000;
        let len: u32 = 4;

        let vec_a: [u32; 4] = [1, 2, 3, 4];
        let vec_b: [u32; 4] = [10, 20, 30, 40];

        for (i, &v) in vec_a.iter().enumerate() {
            gpu.vram().write_u32(src_a_off + (i as u64) * 4, v).unwrap();
        }
        for (i, &v) in vec_b.iter().enumerate() {
            gpu.vram().write_u32(src_b_off + (i as u64) * 4, v).unwrap();
        }

        // Set up command registers
        gpu.ctrl()
            .write(0x08, MemAccessSize::U32, cmd_proc::OP_VECTOR_ADD as u64)
            .unwrap();
        gpu.ctrl()
            .write(0x0C, MemAccessSize::U32, len as u64)
            .unwrap();
        gpu.ctrl()
            .write(0x10, MemAccessSize::U32, src_a_off)
            .unwrap();
        gpu.ctrl()
            .write(0x14, MemAccessSize::U32, src_b_off)
            .unwrap();
        gpu.ctrl().write(0x18, MemAccessSize::U32, dst_off).unwrap();
        // Ring doorbell
        gpu.ctrl().write(0x00, MemAccessSize::U32, 1).unwrap();

        let consumed = gpu.exec(1000).unwrap();
        assert_eq!(consumed, 4);

        // Verify status
        let status = gpu.ctrl().read(0x04, MemAccessSize::U32).unwrap();
        assert_eq!(status, cmd_proc::STATUS_DONE as u64);

        // Verify result
        let expected: [u32; 4] = [11, 22, 33, 44];
        for (i, &exp) in expected.iter().enumerate() {
            let val = gpu.vram().read_u32(dst_off + (i as u64) * 4).unwrap();
            assert_eq!(val, exp, "mismatch at index {i}");
        }
    }

    #[test]
    fn test_gpgpu_kernel_dispatch() {
        let mut gpu = Gpgpu::new("gpu0", 0x10000);

        // Load kernel: result[global_tid] = vec_a[global_tid] + vec_b[global_tid]
        // global_tid = block_id * block_dim + thread_id
        // a0=tid, a1=block_id, a2=block_dim
        // vec_a at 0x4000, vec_b at 0x5000, result at 0x6000
        let kernel: Vec<u32> = vec![
            0x02C580B3, // MUL  x1, x11, x12     ; x1 = block_id * block_dim
            0x00A080B3, // ADD  x1, x1, x10      ; x1 = global_tid
            0x00209113, // SLLI x2, x1, 2         ; x2 = global_tid * 4
            0x000042B7, // LUI  x5, 0x4
            0x002282B3, // ADD  x5, x5, x2
            0x0002A183, // LW   x3, 0(x5)         ; vec_a[gtid]
            0x00005337, // LUI  x6, 0x5
            0x00230333, // ADD  x6, x6, x2
            0x00032203, // LW   x4, 0(x6)         ; vec_b[gtid]
            0x004183B3, // ADD  x7, x3, x4
            0x00006437, // LUI  x8, 0x6
            0x00240433, // ADD  x8, x8, x2
            0x00742023, // SW   x7, 0(x8)         ; result[gtid]
            0x00000073, // ECALL
        ];
        for (i, &insn) in kernel.iter().enumerate() {
            gpu.vram().write_u32((i * 4) as u64, insn).unwrap();
        }

        // Write input vectors
        let vec_a: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
        let vec_b: [u32; 8] = [10, 20, 30, 40, 50, 60, 70, 80];
        for (i, &v) in vec_a.iter().enumerate() {
            gpu.vram().write_u32(0x4000 + (i as u64) * 4, v).unwrap();
        }
        for (i, &v) in vec_b.iter().enumerate() {
            gpu.vram().write_u32(0x5000 + (i as u64) * 4, v).unwrap();
        }

        // Dispatch kernel: 2 blocks × 4 threads
        gpu.ctrl()
            .write(0x08, MemAccessSize::U32, cmd_proc::OP_KERNEL as u64)
            .unwrap();
        gpu.ctrl().write(0x1C, MemAccessSize::U32, 0).unwrap(); // kernel at VRAM 0
        gpu.ctrl().write(0x20, MemAccessSize::U32, 2).unwrap(); // grid_dim = 2
        gpu.ctrl().write(0x24, MemAccessSize::U32, 4).unwrap(); // block_dim = 4
        gpu.ctrl().write(0x00, MemAccessSize::U32, 1).unwrap(); // doorbell

        let consumed = gpu.exec(1000).unwrap();
        assert!(consumed > 0);

        let status = gpu.ctrl().read(0x04, MemAccessSize::U32).unwrap();
        assert_eq!(status, cmd_proc::STATUS_DONE as u64);

        let expected: [u32; 8] = [11, 22, 33, 44, 55, 66, 77, 88];
        for (i, &exp) in expected.iter().enumerate() {
            let val = gpu.vram().read_u32(0x6000 + (i as u64) * 4).unwrap();
            assert_eq!(val, exp, "mismatch at index {i}");
        }
    }

    #[test]
    fn test_submit_kernel_completion_matches_async() {
        let gpu = Gpgpu::new("gpu0", 0x10000);

        // Kernel: result[global_tid] = global_tid
        let kernel: Vec<u32> = vec![
            0x02C580B3, // MUL  x1, x11, x12
            0x00A080B3, // ADD  x1, x1, x10
            0x00209113, // SLLI x2, x1, 2
            0x000082B7, // LUI  x5, 0x8
            0x002282B3, // ADD  x5, x5, x2
            0x0012A023, // SW   x1, 0(x5)
            0x00000073, // ECALL
        ];
        for (i, &insn) in kernel.iter().enumerate() {
            gpu.vram().write_u32((i * 4) as u64, insn).unwrap();
        }

        let sync = gpu
            .submit_kernel(0, [2, 1, 1], [4, 1, 1])
            .expect("sync kernel");
        assert!(sync.is_ok());
        assert!(sync.work_units > 0);
        assert_eq!(sync.duration_ns, sync.work_units);
        assert_eq!(sync.time_ns, sync.work_units);

        for gtid in 0u32..8 {
            assert_eq!(
                gpu.vram().read_u32(0x8000 + (gtid as u64) * 4).unwrap(),
                gtid
            );
        }

        let async_id = gpu
            .submit_kernel_async(0, [2, 1, 1], [4, 1, 1])
            .expect("async kernel");
        let async_completion = gpu.poll_completion().expect("kernel completion");
        assert_eq!(async_completion.id, async_id);
        assert_eq!(async_completion.work_units, sync.work_units);
        assert_eq!(async_completion.status, sync.status);
        assert_eq!(gpu.pending(), 0);

        for gtid in 0u32..8 {
            assert_eq!(
                gpu.vram().read_u32(0x8000 + (gtid as u64) * 4).unwrap(),
                gtid
            );
        }
    }

    #[test]
    fn metrics_report_completed_kernel_work() {
        let gpu = Gpgpu::new("gpu0", 0x10000);
        gpu.vram().write_u32(0, 0x0000_0073).unwrap(); // ECALL
        let completion = gpu.submit_kernel(0, [1, 1, 1], [1, 1, 1]).expect("kernel");
        assert!(completion.is_ok());

        let samples = MetricsSource::sample_metrics(&gpu);
        let sample = |name| rhetsim_core::metrics::sample(&samples, name);
        assert_eq!(sample("kernels"), Some(1));
        assert_eq!(sample("steps"), Some(completion.work_units));
        assert_eq!(sample("last_duration_ns"), Some(completion.duration_ns));
    }

    #[test]
    fn timed_model_preserves_work_counts() {
        let functional = Gpgpu::new("gpu", 0x10000);
        functional.vram().write_u32(0, 0x0000_0073).unwrap(); // ECALL
        let functional_completion = functional
            .submit_kernel(0, [1, 1, 1], [1, 1, 1])
            .expect("functional kernel");

        let timed = Gpgpu::with_timing("gpu", 0x10000, GpgpuTiming::default());
        timed.vram().write_u32(0, 0x0000_0073).unwrap();
        let timed_completion = timed
            .submit_kernel(0, [1, 1, 1], [1, 1, 1])
            .expect("timed kernel");

        assert_eq!(
            timed_completion.work_units, functional_completion.work_units,
            "work counts are invariant across models"
        );
        assert!(timed_completion.duration_ns >= functional_completion.duration_ns);
        let functional_samples = MetricsSource::sample_metrics(&functional);
        let timed_samples = MetricsSource::sample_metrics(&timed);
        assert_eq!(
            rhetsim_core::metrics::sample(&functional_samples, "steps"),
            rhetsim_core::metrics::sample(&timed_samples, "steps")
        );
    }

    #[test]
    fn test_gpgpu_analytical_timing_model() {
        let kernel: [u32; 7] = [
            0x02C580B3, // MUL  x1, x11, x12
            0x00A080B3, // ADD  x1, x1, x10
            0x00209113, // SLLI x2, x1, 2
            0x000082B7, // LUI  x5, 0x8
            0x002282B3, // ADD  x5, x5, x2
            0x0012A023, // SW   x1, 0(x5)
            0x00000073, // ECALL
        ];

        let slow_timing = GpgpuTiming {
            clock_hz: 1_000_000_000,
            sm_count: 2,
            ipc_per_sm: 1,
            memory: MemoryTiming::new(100, 10, 4),
            overlap: true,
        };
        let fast_timing = GpgpuTiming {
            memory: MemoryTiming::new(10, 100, 4),
            ..slow_timing
        };
        let slow = Gpgpu::with_timing("gpu0", 0x10000, slow_timing);
        let fast = Gpgpu::with_timing("gpu0", 0x10000, fast_timing);

        for gpu in [&slow, &fast] {
            for (i, &insn) in kernel.iter().enumerate() {
                gpu.vram()
                    .write_u32((i * 4) as u64, insn)
                    .expect("load kernel");
            }
        }

        let slow_completion = slow
            .submit_kernel(0, [2, 1, 1], [4, 1, 1])
            .expect("slow kernel");
        let fast_completion = fast
            .submit_kernel(0, [2, 1, 1], [4, 1, 1])
            .expect("fast kernel");

        assert_eq!(slow_completion.work_units, fast_completion.work_units);
        assert!(slow_completion.duration_ns > fast_completion.duration_ns);
        assert!(slow_completion.duration_ns >= slow_timing.memory.latency_ns);

        for gtid in 0u32..8 {
            let offset = 0x8000 + (gtid as u64) * 4;
            assert_eq!(slow.vram().read_u32(offset).expect("slow result"), gtid);
            assert_eq!(fast.vram().read_u32(offset).expect("fast result"), gtid);
        }
    }

    #[test]
    fn test_gpgpu_vector_mul() {
        let mut gpu = Gpgpu::new("gpu0", 64 * 1024);

        let src_a_off: u64 = 0x0000;
        let src_b_off: u64 = 0x1000;
        let dst_off: u64 = 0x2000;

        let vec_a: [u32; 3] = [2, 3, 5];
        let vec_b: [u32; 3] = [7, 11, 13];

        for (i, &v) in vec_a.iter().enumerate() {
            gpu.vram().write_u32(src_a_off + (i as u64) * 4, v).unwrap();
        }
        for (i, &v) in vec_b.iter().enumerate() {
            gpu.vram().write_u32(src_b_off + (i as u64) * 4, v).unwrap();
        }

        gpu.ctrl()
            .write(0x08, MemAccessSize::U32, cmd_proc::OP_VECTOR_MUL as u64)
            .unwrap();
        gpu.ctrl().write(0x0C, MemAccessSize::U32, 3).unwrap();
        gpu.ctrl()
            .write(0x10, MemAccessSize::U32, src_a_off)
            .unwrap();
        gpu.ctrl()
            .write(0x14, MemAccessSize::U32, src_b_off)
            .unwrap();
        gpu.ctrl().write(0x18, MemAccessSize::U32, dst_off).unwrap();
        gpu.ctrl().write(0x00, MemAccessSize::U32, 1).unwrap();

        let consumed = gpu.exec(1000).unwrap();
        assert_eq!(consumed, 3);

        let expected: [u32; 3] = [14, 33, 65];
        for (i, &exp) in expected.iter().enumerate() {
            let val = gpu.vram().read_u32(dst_off + (i as u64) * 4).unwrap();
            assert_eq!(val, exp, "mismatch at index {i}");
        }
    }
}
