//! NPU functional tests: queue, INT8 GEMM, softmax, errors and queue wrap.

use rhetsim_accel_npu::desc::{completion, dtype, opcode, Descriptor, ABI_VERSION};
use rhetsim_accel_npu::{
    Npu, IRQ_DONE, IRQ_ERROR, REG_CAPS, REG_CONTROL, REG_DOORBELL, REG_ERROR, REG_IRQ_ENABLE,
    REG_IRQ_STATUS, REG_QUEUE_BASE_HI, REG_QUEUE_BASE_LO, REG_QUEUE_HEAD, REG_QUEUE_SIZE,
    REG_QUEUE_TAIL, REG_STATUS, REG_VERSION, STATUS_ERROR, STATUS_IDLE,
};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqLine, IrqSink};
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_mem_dram::Dram;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

const NPU_BASE: u64 = 0x1000_0000;
const QUEUE_BASE: u64 = 0x2000;
const INPUT_BASE: u64 = 0x3000;
const OUTPUT_BASE: u64 = 0x4000;
const QUEUE_SIZE: u32 = 16;
const DESC_SIZE: u64 = 64;

struct Sink {
    raises: AtomicU32,
}

impl IrqSink for Sink {
    fn raise(&self, _irq_num: u32) -> OmniResult<()> {
        self.raises.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn lower(&self, _irq_num: u32) -> OmniResult<()> {
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        1
    }
}

fn platform() -> (Arc<MemBus>, Npu, Arc<Sink>) {
    let mut bus = MemBus::new("npu-test");
    bus.map(
        Arc::new(Dram::with_base("dram0", 0x10000, 0)) as Arc<dyn MemTarget>,
        0,
        MemAttrs::rw(),
        None,
    )
    .expect("map dram");
    let bus = Arc::new(bus);
    let mut npu = Npu::with_bus("npu0", NPU_BASE, Arc::clone(&bus));
    let sink = Arc::new(Sink {
        raises: AtomicU32::new(0),
    });
    npu.attach_irq(IrqLine::new(Arc::clone(&sink) as Arc<dyn IrqSink>, 7));
    (bus, npu, sink)
}

fn write_bytes(bus: &MemBus, addr: u64, data: &[u8]) {
    for (offset, byte) in data.iter().enumerate() {
        bus.write(addr + offset as u64, MemAccessSize::U8, u64::from(*byte), 0)
            .expect("write byte");
    }
}

fn write_descriptor(bus: &MemBus, index: u32, descriptor: &Descriptor) {
    write_bytes(
        bus,
        QUEUE_BASE + u64::from(index) * DESC_SIZE,
        &descriptor.encode(),
    );
}

fn configure(npu: &Npu, tail: u32) {
    npu.write(REG_QUEUE_BASE_LO, MemAccessSize::U32, QUEUE_BASE)
        .expect("queue base lo");
    npu.write(REG_QUEUE_BASE_HI, MemAccessSize::U32, 0)
        .expect("queue base hi");
    npu.write(REG_QUEUE_SIZE, MemAccessSize::U32, u64::from(QUEUE_SIZE))
        .expect("queue size");
    npu.write(REG_CONTROL, MemAccessSize::U32, 1)
        .expect("enable");
    npu.write(
        REG_IRQ_ENABLE,
        MemAccessSize::U32,
        u64::from(IRQ_DONE | IRQ_ERROR),
    )
    .expect("irq enable");
    npu.write(REG_QUEUE_TAIL, MemAccessSize::U32, u64::from(tail))
        .expect("tail");
    npu.write(REG_DOORBELL, MemAccessSize::U32, 1)
        .expect("doorbell");
}

fn read_u32(bus: &MemBus, addr: u64) -> u32 {
    bus.read(addr, MemAccessSize::U32, 0).expect("read u32") as u32
}

#[test]
fn registers_report_version_and_caps() {
    let (_bus, npu, _sink) = platform();
    assert_eq!(
        npu.read(REG_VERSION, MemAccessSize::U32).expect("version") as u32,
        ABI_VERSION
    );
    let caps = npu.read(REG_CAPS, MemAccessSize::U32).expect("caps") as u32;
    assert_ne!(caps & (1 << 0), 0, "GEMM_INT8 capability");
    assert_ne!(caps & (1 << 2), 0, "SOFTMAX capability");
}

#[test]
fn int8_gemm_matches_scalar_golden() {
    let (bus, npu, sink) = platform();
    // A = [[1,2],[3,4]], B = [[5,6],[7,8]]; A is followed by B in the buffer.
    write_bytes(&bus, INPUT_BASE, &[1, 2, 3, 4, 5, 6, 7, 8]);
    write_descriptor(
        &bus,
        0,
        &Descriptor {
            opcode: opcode::GEMM_INT8,
            input_addr: INPUT_BASE,
            input_len: 8,
            output_addr: OUTPUT_BASE,
            output_len: 16,
            m: 2,
            n: 2,
            k: 2,
            dtype: dtype::INT8,
            ..Descriptor::default()
        },
    );
    configure(&npu, 1);

    assert_eq!(
        npu.read(REG_QUEUE_HEAD, MemAccessSize::U32).expect("head") as u32,
        1
    );
    assert_eq!(
        npu.read(REG_STATUS, MemAccessSize::U32).expect("status") as u32,
        STATUS_IDLE
    );
    assert_eq!(
        npu.read(REG_ERROR, MemAccessSize::U32).expect("error") as u32,
        0
    );
    assert_ne!(
        npu.read(REG_IRQ_STATUS, MemAccessSize::U32)
            .expect("irq status") as u32
            & IRQ_DONE,
        0
    );
    assert_eq!(sink.raises.load(Ordering::SeqCst), 1);

    let expected = [19u32, 22, 43, 50];
    for (index, value) in expected.iter().enumerate() {
        assert_eq!(
            read_u32(&bus, OUTPUT_BASE + index as u64 * 4),
            *value,
            "C[{index}]"
        );
    }
}

#[test]
fn softmax_matches_scalar_golden() {
    let (bus, npu, _sink) = platform();
    let values = [1.0f32, 2.0, 3.0];
    let mut input = Vec::new();
    for value in values {
        input.extend_from_slice(&value.to_le_bytes());
    }
    write_bytes(&bus, INPUT_BASE, &input);
    write_descriptor(
        &bus,
        0,
        &Descriptor {
            opcode: opcode::SOFTMAX,
            input_addr: INPUT_BASE,
            input_len: 12,
            output_addr: OUTPUT_BASE,
            output_len: 12,
            n: 3,
            dtype: dtype::FP32,
            ..Descriptor::default()
        },
    );
    configure(&npu, 1);

    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = values.iter().map(|value| (value - max).exp()).collect();
    let sum: f32 = exps.iter().sum();
    for (index, value) in exps.iter().enumerate() {
        let expected = value / sum;
        let actual = f32::from_bits(read_u32(&bus, OUTPUT_BASE + index as u64 * 4));
        assert!(
            (actual - expected).abs() < 1e-6,
            "softmax[{index}] = {actual}, expected {expected}"
        );
    }
}

#[test]
fn bad_output_address_reports_bad_address() {
    let (bus, npu, _sink) = platform();
    write_bytes(&bus, INPUT_BASE, &[1, 2, 3, 4, 5, 6, 7, 8]);
    write_descriptor(
        &bus,
        0,
        &Descriptor {
            opcode: opcode::GEMM_INT8,
            input_addr: INPUT_BASE,
            input_len: 8,
            output_addr: 0x2_0000,
            output_len: 16,
            m: 2,
            n: 2,
            k: 2,
            dtype: dtype::INT8,
            ..Descriptor::default()
        },
    );
    configure(&npu, 1);

    assert_eq!(
        npu.read(REG_STATUS, MemAccessSize::U32).expect("status") as u32,
        STATUS_ERROR
    );
    assert_eq!(
        npu.read(REG_ERROR, MemAccessSize::U32).expect("error") as u32,
        completion::BAD_ADDRESS
    );
    assert_ne!(
        npu.read(REG_IRQ_STATUS, MemAccessSize::U32)
            .expect("irq status") as u32
            & IRQ_ERROR,
        0
    );

    let mut bytes = [0u8; DESC_SIZE as usize];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = bus
            .read(QUEUE_BASE + index as u64, MemAccessSize::U8, 0)
            .expect("descriptor byte") as u8;
    }
    let descriptor = Descriptor::decode(&bytes).expect("descriptor");
    assert_eq!(descriptor.status, completion::BAD_ADDRESS);
}

#[test]
fn queue_wraps_after_a_batch() {
    let (bus, npu, sink) = platform();
    for index in 0..QUEUE_SIZE {
        write_descriptor(
            &bus,
            index,
            &Descriptor {
                opcode: opcode::NOP,
                ..Descriptor::default()
            },
        );
    }
    configure(&npu, QUEUE_SIZE);
    assert_eq!(
        npu.read(REG_QUEUE_HEAD, MemAccessSize::U32).expect("head") as u32,
        QUEUE_SIZE
    );

    // The next descriptor reuses slot 0 after the ring wraps.
    write_descriptor(
        &bus,
        0,
        &Descriptor {
            opcode: opcode::NOP,
            ..Descriptor::default()
        },
    );
    npu.write(
        REG_QUEUE_TAIL,
        MemAccessSize::U32,
        u64::from(QUEUE_SIZE + 1),
    )
    .expect("tail");
    npu.write(REG_DOORBELL, MemAccessSize::U32, 1)
        .expect("doorbell");

    assert_eq!(
        npu.read(REG_QUEUE_HEAD, MemAccessSize::U32).expect("head") as u32,
        QUEUE_SIZE + 1
    );
    assert_eq!(sink.raises.load(Ordering::SeqCst), 2);
}
