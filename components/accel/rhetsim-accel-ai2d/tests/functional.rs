//! AI2D register trigger/ack and interrupt tests.

use rhetsim_accel_ai2d::{Ai2d, INTR_OK, REG_CALC_ENABLE_WORD, REG_INTR_CLEAR, REG_INTR_NUM};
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

fn attach(mut ai2d: Ai2d) -> (Ai2d, Arc<Sink>) {
    let sink = Arc::new(Sink {
        raises: AtomicU32::new(0),
        lowers: AtomicU32::new(0),
    });
    ai2d.attach_irq(IrqLine::new(Arc::clone(&sink) as Arc<dyn IrqSink>, 191));
    (ai2d, sink)
}

#[test]
fn trigger_raises_irq_and_clear_lowers() {
    let (ai2d, sink) = attach(Ai2d::new("ai2d0", 0x8040_0C00));
    // The builder writes the last 128-bit word at 0x8C with calc_enable set.
    ai2d.write(REG_CALC_ENABLE_WORD, MemAccessSize::U32, 0x8000_0000)
        .expect("trigger");
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    assert_eq!(ai2d.jobs(), 1);
    assert_eq!(
        ai2d.read(REG_INTR_NUM, MemAccessSize::U16).expect("intr"),
        u64::from(INTR_OK)
    );

    // The kernel driver acknowledges with 1,0,0,0 at 0xA0.
    ai2d.write(REG_INTR_CLEAR, MemAccessSize::U32, 1)
        .expect("clear");
    assert!(sink.lowers.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        ai2d.read(REG_INTR_CLEAR, MemAccessSize::U32)
            .expect("clear"),
        0
    );
}

#[test]
fn writes_without_calc_enable_do_not_trigger() {
    let (ai2d, sink) = attach(Ai2d::new("ai2d0", 0x8040_0C00));
    // Four 32-bit stores fill the 0x80 register group; only the last word
    // carries bit 31.
    for (offset, value) in [(0x80u64, 1u32), (0x84, 2), (0x88, 3), (0x8C, 4)] {
        ai2d.write(offset, MemAccessSize::U32, u64::from(value))
            .expect("config");
    }
    assert_eq!(sink.raises.load(Ordering::SeqCst), 0);
    assert_eq!(ai2d.jobs(), 0);
}
