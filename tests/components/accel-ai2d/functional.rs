//! AI2D register trigger/ack and interrupt tests.

use rhetsim_accel_ai2d::{
    Ai2d, INTR_EXCEPTION, INTR_OK, REG_CALC_ENABLE_WORD, REG_INTR_CLEAR, REG_INTR_NUM,
};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqLine, IrqSink};
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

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

struct Ram {
    data: RwLock<Vec<u8>>,
}

impl Ram {
    fn new(size: usize) -> Self {
        Self {
            data: RwLock::new(vec![0u8; size]),
        }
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
        self.data.read().expect("ram").len() as u64
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let data = self.data.read().expect("ram");
        let start = offset as usize;
        let mut value = 0u64;
        for i in 0..size as usize {
            value |= u64::from(data[start + i]) << (i * 8);
        }
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        let mut data = self.data.write().expect("ram");
        let start = offset as usize;
        for i in 0..size as usize {
            data[start + i] = (value >> (i * 8)) as u8;
        }
        Ok(())
    }
}

fn bus() -> Arc<MemBus> {
    let mut bus = MemBus::new("ai2d-test");
    bus.map(Arc::new(Ram::new(0x1_0000)), 0, MemAttrs::rw(), None)
        .expect("map ram");
    Arc::new(bus)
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

fn write_words(ai2d: &Ai2d, words: &[u32; 36]) {
    for (index, word) in words.iter().enumerate() {
        ai2d.write(index as u64 * 4, MemAccessSize::U32, u64::from(*word))
            .expect("config word");
    }
}

#[test]
fn trigger_raises_irq_and_clear_lowers() {
    let (ai2d, sink) = attach(Ai2d::new("ai2d0", 0x8040_0C00));
    // The builder writes the last 128-bit word at 0x8C with calc_enable set.
    ai2d.write(REG_CALC_ENABLE_WORD, MemAccessSize::U32, 0x8000_0000)
        .expect("trigger");
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    assert_eq!(ai2d.jobs(), 1);
    assert_eq!(ai2d.failed_jobs(), 0);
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

#[test]
fn successful_trigger_counts_work_and_jobs() {
    let (ai2d, sink) = attach(Ai2d::with_bus("ai2d0", 0x8040_0C00, bus()));
    write_words(&ai2d, &valid_words());
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    assert_eq!(ai2d.jobs(), 1);
    assert_eq!(ai2d.failed_jobs(), 0);
    let work = ai2d.work();
    assert_eq!(work.jobs, 1);
    assert_eq!(work.output_pixels, 8);
    assert_eq!(work.pad_pixels, 0);
    assert_eq!(work.taps, 32);
    assert_eq!(work.src_bytes, 32);
    assert_eq!(work.dst_bytes, 8);
    assert_eq!(work.dma_reads, 8);
    assert_eq!(work.dma_writes, 4);
}

#[test]
fn exception_trigger_counts_a_failed_job_not_a_success() {
    let (ai2d, sink) = attach(Ai2d::with_bus("ai2d0", 0x8040_0C00, bus()));
    // The probe writes an empty window: the decoder rejects it.
    ai2d.write(REG_CALC_ENABLE_WORD, MemAccessSize::U32, 0x8000_0000)
        .expect("trigger");
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
    assert_eq!(ai2d.jobs(), 0);
    assert_eq!(ai2d.failed_jobs(), 1);
    assert_eq!(ai2d.work().pixels(), 0);
    assert_eq!(
        ai2d.read(REG_INTR_NUM, MemAccessSize::U16).expect("intr"),
        u64::from(INTR_EXCEPTION)
    );
}
