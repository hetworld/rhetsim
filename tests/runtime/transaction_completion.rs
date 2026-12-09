//! Transaction/completion integration: memory, DMA and GPGPU share one
//! submit/completion contract, and the L0 fast paths stay unchanged.

use rhetsim_accel_gpgpu::Gpgpu;
use rhetsim_core::backend::transaction::{MemTransaction, Request, RequestOp, TransactionEngine};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_core::unit::Unit;
use rhetsim_io_dma::DmaEngine;
use rhetsim_mem_dram::Dram;
use std::sync::Arc;

fn test_bus() -> Arc<MemBus> {
    let mut bus = MemBus::new("transaction-bus");
    bus.map(
        Arc::new(Dram::with_base("dram0", 0x1000, 0)) as Arc<dyn MemTarget>,
        0,
        MemAttrs::rw(),
        None,
    )
    .expect("map dram");
    Arc::new(bus)
}

#[test]
fn memory_transactions_match_the_fast_path() {
    let bus = test_bus();
    let mem = MemTransaction::new(Arc::clone(&bus));

    let write = mem
        .submit(Request::new(RequestOp::MemWrite {
            addr: 0x40,
            size: MemAccessSize::U32,
            value: 0x1234_5678,
            initiator: 0,
        }))
        .expect("write completion");
    assert!(write.is_ok());
    assert_eq!(write.work_units, 4);
    assert_eq!(
        bus.read(0x40, MemAccessSize::U32, 0).expect("fast read"),
        0x1234_5678
    );

    let read = Request::new(RequestOp::MemRead {
        addr: 0x40,
        size: MemAccessSize::U32,
        initiator: 0,
    });
    let async_id = mem.submit_async(read).expect("async read");
    let async_read = mem.poll_completion().expect("read completion");
    assert_eq!(async_read.id, async_id);

    let sync_read = mem.submit(read).expect("sync read");
    assert_eq!(sync_read.value, async_read.value);
    assert_eq!(sync_read.value, 0x1234_5678);
    assert_eq!(sync_read.work_units, async_read.work_units);
    assert_eq!(mem.pending(), 0);
}

#[test]
fn dma_transactions_match_the_fast_path() {
    let bus = test_bus();
    bus.write(0x40, MemAccessSize::U32, 0xA5A5_5A5A, 0)
        .expect("seed source");

    let dma = DmaEngine::new("dma0", 0x1000_0000, Arc::clone(&bus));
    let engine = (&dma as &dyn Unit)
        .as_transaction_engine()
        .expect("dma transaction engine");

    let sync = engine
        .submit(Request::new(RequestOp::DmaCopy {
            src: 0x40,
            dst: 0x80,
            len: 4,
        }))
        .expect("sync copy");
    assert!(sync.is_ok());
    assert_eq!(sync.work_units, 4);

    let async_id = engine
        .submit_async(Request::new(RequestOp::DmaCopy {
            src: 0x40,
            dst: 0xC0,
            len: 4,
        }))
        .expect("async copy");
    let async_copy = engine.poll_completion().expect("copy completion");
    assert_eq!(async_copy.id, async_id);
    assert_eq!(async_copy.work_units, sync.work_units);

    assert_eq!(
        bus.read(0x80, MemAccessSize::U32, 0)
            .expect("fast dst 0x80"),
        0xA5A5_5A5A
    );
    assert_eq!(
        bus.read(0xC0, MemAccessSize::U32, 0)
            .expect("fast dst 0xC0"),
        0xA5A5_5A5A
    );
}

#[test]
fn gpgpu_kernel_transactions_match_the_exec_path() {
    let gpu = Gpgpu::new("gpu0", 0x10000);

    // Kernel: result[global_tid] = global_tid
    let kernel: [u32; 7] = [
        0x02C580B3, // MUL  x1, x11, x12
        0x00A080B3, // ADD  x1, x1, x10
        0x00209113, // SLLI x2, x1, 2
        0x000082B7, // LUI  x5, 0x8
        0x002282B3, // ADD  x5, x5, x2
        0x0012A023, // SW   x1, 0(x5)
        0x00000073, // ECALL
    ];
    for (i, &insn) in kernel.iter().enumerate() {
        gpu.vram()
            .write_u32((i * 4) as u64, insn)
            .expect("load kernel");
    }

    let engine = (&gpu as &dyn Unit)
        .as_transaction_engine()
        .expect("gpgpu transaction engine");
    let launch = Request::new(RequestOp::Kernel {
        entry: 0,
        grid: [2, 1, 1],
        block: [4, 1, 1],
        args: 0,
    });

    let sync = engine.submit(launch).expect("sync kernel");
    assert!(sync.is_ok());
    assert!(sync.work_units > 0);
    assert_eq!(sync.duration_ns, sync.work_units);

    let async_id = engine.submit_async(launch).expect("async kernel");
    let async_kernel = engine.poll_completion().expect("kernel completion");
    assert_eq!(async_kernel.id, async_id);
    assert_eq!(async_kernel.work_units, sync.work_units);

    for gtid in 0u32..8 {
        assert_eq!(
            gpu.vram()
                .read_u32(0x8000 + (gtid as u64) * 4)
                .expect("kernel result"),
            gtid
        );
    }
}
