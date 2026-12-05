//! KPU register handshake and interrupt tests.

use rhetsim_accel_kpu::{
    Kpu, REG_CTRL, REG_END_PC, REG_START_PC, REG_STATUS, STATUS_INTR, STATUS_WORK_SHIFT, WORK_IDLE,
};
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqLine, IrqSink};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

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

fn attach(mut kpu: Kpu) -> (Kpu, Arc<Sink>) {
    let sink = Arc::new(Sink {
        raises: AtomicU32::new(0),
        lowers: AtomicU32::new(0),
    });
    kpu.attach_irq(IrqLine::new(Arc::clone(&sink) as Arc<dyn IrqSink>, 189));
    (kpu, sink)
}

fn write_u64(kpu: &Kpu, offset: u64, value: u64) {
    kpu.write(offset, MemAccessSize::U64, value).expect("write");
}

fn status(kpu: &Kpu) -> u64 {
    kpu.read(REG_STATUS, MemAccessSize::U64).expect("status")
}

#[test]
fn enable_completes_and_raises_irq() {
    let (kpu, sink) = attach(Kpu::new("kpu0", 0x8040_0000));
    kpu.write(REG_START_PC, MemAccessSize::U32, 0x1000)
        .expect("start pc");
    kpu.write(REG_END_PC, MemAccessSize::U32, 0x2000)
        .expect("end pc");
    write_u64(&kpu, REG_CTRL, 0x0000_0009_0000_0009);
    assert_eq!((status(&kpu) >> STATUS_WORK_SHIFT) & 3, WORK_IDLE);
    assert_ne!(status(&kpu) & STATUS_INTR, 0);
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    assert_eq!(kpu.last_pc_range(), (0x1000, 0x2000));
    assert_eq!(kpu.jobs(), 1);
}

#[test]
fn driver_ack_lowers_irq_and_disable_rearms() {
    let (kpu, sink) = attach(Kpu::new("kpu0", 0x8040_0000));
    write_u64(&kpu, REG_CTRL, 0x0000_0009_0000_0009);
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);

    // The vendor driver acknowledges with 0x400000004 at 0x128.
    write_u64(&kpu, REG_CTRL, 0x0000_0004_0000_0004);
    assert_eq!(status(&kpu) & STATUS_INTR, 0);
    assert!(sink.lowers.load(Ordering::SeqCst) >= 1);

    // gnne_init() disables, then the next enable must complete again.
    write_u64(&kpu, REG_CTRL, 0x0000_0001_0000_0000);
    write_u64(&kpu, REG_CTRL, 0x0000_0009_0000_0009);
    assert_eq!(sink.raises.load(Ordering::SeqCst), 2);
    assert_eq!(kpu.jobs(), 2);
}

#[test]
fn double_enable_without_disable_is_not_a_new_job() {
    let (kpu, _sink) = attach(Kpu::new("kpu0", 0x8040_0000));
    write_u64(&kpu, REG_CTRL, 0x0000_0009_0000_0009);
    write_u64(&kpu, REG_CTRL, 0x0000_0009_0000_0009);
    assert_eq!(kpu.jobs(), 1);
}
