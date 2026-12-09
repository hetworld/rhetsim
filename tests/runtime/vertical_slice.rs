//! P0 vertical slice: the same GPGPU kernel under functional and timed
//! models, plus DRAM analytical completion accounting.
//!
//! This is the "same slot, two blocks" proof: functional and analytical
//! GPGPU models produce the same kernel result; the analytical model adds an
//! explainable latency derived from compute issue slots and memory timing.

use rhetsim_accel_gpgpu::{Gpgpu, GpgpuTiming};
use rhetsim_core::backend::transaction::{Request, RequestOp, TransactionEngine};
use rhetsim_core::mem::{MemAccessSize, MemTarget, MemoryTiming};
use rhetsim_mem_dram::{Dram, DramTransaction};
use std::sync::Arc;

const VRAM_SIZE: usize = 0x10000;

// result[global_tid] = global_tid
const KERNEL: [u32; 7] = [
    0x02C580B3, // MUL  x1, x11, x12
    0x00A080B3, // ADD  x1, x1, x10
    0x00209113, // SLLI x2, x1, 2
    0x000082B7, // LUI  x5, 0x8
    0x002282B3, // ADD  x5, x5, x2
    0x0012A023, // SW   x1, 0(x5)
    0x00000073, // ECALL
];

fn run_kernel(gpu: &Gpgpu) -> (u64, u64) {
    for (i, &insn) in KERNEL.iter().enumerate() {
        gpu.vram()
            .write_u32((i * 4) as u64, insn)
            .expect("load kernel");
    }

    let completion = gpu
        .submit_kernel(0, [2, 1, 1], [4, 1, 1])
        .expect("submit kernel");
    assert!(completion.is_ok());

    let mut checksum = 0u64;
    for gtid in 0u32..8 {
        checksum += gpu
            .vram()
            .read_u32(0x8000 + u64::from(gtid) * 4)
            .expect("kernel result") as u64;
    }
    (checksum, completion.duration_ns)
}

#[test]
fn gpgpu_functional_and_timed_models_agree_on_results() {
    let functional = Gpgpu::new("gpu-functional", VRAM_SIZE);
    let timing = GpgpuTiming {
        clock_hz: 1_000_000_000,
        sm_count: 2,
        ipc_per_sm: 1,
        memory: MemoryTiming::new(100, 10, 4),
        overlap: true,
    };
    let timed = Gpgpu::with_timing("gpu-timed", VRAM_SIZE, timing);
    let accurate = Gpgpu::with_timing(
        "gpu-accurate",
        VRAM_SIZE,
        GpgpuTiming {
            overlap: false,
            ..timing
        },
    );

    let (functional_sum, functional_ns) = run_kernel(&functional);
    let (timed_sum, timed_ns) = run_kernel(&timed);
    let (accurate_sum, accurate_ns) = run_kernel(&accurate);

    assert_eq!(functional_sum, 28, "0+1+...+7");
    assert_eq!(functional_sum, timed_sum);
    assert_eq!(functional_sum, accurate_sum);
    assert!(timed_ns >= timing.memory.latency_ns);
    assert!(accurate_ns > timed_ns);
    assert_ne!(functional_ns, timed_ns);

    eprintln!(
        "vertical slice: checksum={functional_sum}, functional={functional_ns} ns, \
         balanced={timed_ns} ns, accurate={accurate_ns} ns \
         (latency={} ns, bandwidth={} GB/s, queue_depth={})",
        timing.memory.latency_ns, timing.memory.bandwidth_gbps, timing.memory.queue_depth
    );
}

#[test]
fn dram_timing_reports_latency_bandwidth_and_queueing() {
    let timing = MemoryTiming::new(100, 10, 4);
    let dram = Arc::new(Dram::with_timing("dram0", 0x1000, 0x1000, timing));
    let engine = DramTransaction::new(Arc::clone(&dram) as Arc<dyn MemTarget>, timing);

    let write = engine
        .submit(Request::new(RequestOp::MemWrite {
            addr: 0x1000,
            size: MemAccessSize::U32,
            value: 0xCAFE_F00D,
            initiator: 0,
        }))
        .expect("timed write");
    assert!(write.is_ok());
    assert_eq!(write.work_units, 4);
    assert_eq!(write.duration_ns, timing.service_ns(4, 0));

    let read = engine
        .submit(Request::new(RequestOp::MemRead {
            addr: 0x1000,
            size: MemAccessSize::U32,
            initiator: 0,
        }))
        .expect("timed read");
    assert_eq!(read.value, 0xCAFE_F00D);
    assert_eq!(read.duration_ns, timing.service_ns(4, 0));

    for _ in 0..5 {
        engine
            .submit_async(Request::new(RequestOp::MemWrite {
                addr: 0x1000,
                size: MemAccessSize::U32,
                value: 0,
                initiator: 0,
            }))
            .expect("queued write");
    }
    let mut durations = Vec::new();
    while let Some(completion) = engine.poll_completion() {
        durations.push(completion.duration_ns);
    }
    assert_eq!(durations, vec![100, 100, 100, 100, 200]);

    eprintln!(
        "DRAM slice: latency={} ns, bandwidth={} GB/s, queue_depth={}, \
         4-byte service={} ns, queued fifth={} ns",
        timing.latency_ns,
        timing.bandwidth_gbps,
        timing.queue_depth,
        timing.service_ns(4, 0),
        durations[4]
    );
}
