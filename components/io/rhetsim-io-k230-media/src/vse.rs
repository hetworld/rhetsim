//! K230 DeWarp/VSE output model with synthetic frame injection.
//!
//! The kernel VICAP driver programs the VSE output-channel MI registers with
//! the VB buffer addresses/sizes.  This model writes a deterministic frame
//! into the programmed buffers when a channel is enabled, sets the channel's
//! status bit and raises the frame-done interrupt; the kernel ISR enqueues the
//! buffer and posts the channel semaphore that wakes `kd_mpi_vicap_dump_frame`.
//!
//! MI layout (offsets within the 4 KiB VSE window):
//!   `0x800`      global control, bit `1 << channel` enables an output
//!   `0x810/0x8B0/0x950`  per-channel block: control, plane addresses/sizes
//!   `0xA40`      interrupt mask (bits [2:0])
//!   `0xA50`      interrupt status (bits [2:0])
//!   `0xA58`      interrupt clear (write the status bits to clear)

use crate::frame::{fnv1a_update, pattern};
use crate::regfile::{extract, merge};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const MI_CONTROL: u64 = 0x800;
const MI_BLOCKS: [u64; 3] = [0x810, 0x8B0, 0x950];
const MI_MASK: u64 = 0xA40;
const MI_STATUS: u64 = 0xA50;
const MI_CLEAR: u64 = 0xA58;

const CHANNELS: usize = 3;
const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
const DRAM_BASE: u64 = 0;
const DRAM_SIZE: u64 = 0x2000_0000;
const FNV_OFFSET: u32 = 0x811c_9dc5;

#[derive(Clone, Copy, Default)]
struct Plane {
    address: u64,
    size: u64,
}

struct VseState {
    registers: HashMap<u64, u32>,
    enabled: u32,
    mask: u32,
    status: u32,
    buffers: [[Plane; CHANNELS]; CHANNELS],
    pending: [bool; CHANNELS],
}

pub struct K230Vse {
    id: UnitId,
    base: u64,
    state: Mutex<VseState>,
    bus: RwLock<Option<Arc<MemBus>>>,
    initiator: AtomicU32,
    irq: Mutex<Option<IrqLine>>,
    dwe: Mutex<Option<IrqLine>>,
    irq_asserted: AtomicBool,
    frame_limit: AtomicU64,
    frames: AtomicU64,
    first_sum: AtomicU32,
}

impl K230Vse {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            state: Mutex::new(VseState {
                registers: HashMap::new(),
                enabled: 0,
                mask: 0,
                status: 0,
                buffers: [[Plane::default(); CHANNELS]; CHANNELS],
                pending: [false; CHANNELS],
            }),
            bus: RwLock::new(None),
            initiator: AtomicU32::new(4),
            irq: Mutex::new(None),
            dwe: Mutex::new(None),
            irq_asserted: AtomicBool::new(false),
            frame_limit: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            first_sum: AtomicU32::new(0),
        }
    }

    pub fn set_bus(&self, bus: Arc<MemBus>) {
        *self.bus.write().expect("vse bus lock") = Some(bus);
    }

    pub fn set_initiator(&self, initiator: u32) {
        self.initiator.store(initiator, Ordering::Relaxed);
    }

    pub fn attach_irq(&self, line: IrqLine) {
        *self.irq.lock().expect("vse irq lock") = Some(line);
    }

    /// Attach one interrupt port (`irq` or `dwe`).
    pub fn attach_irq_port(&self, port: &str, line: IrqLine) {
        if port == "dwe" {
            *self.dwe.lock().expect("vse irq lock") = Some(line);
        } else {
            *self.irq.lock().expect("vse irq lock") = Some(line);
        }
    }

    /// Stop injecting after `limit` frames (0 = unlimited).
    pub fn set_frame_limit(&self, limit: u64) {
        self.frame_limit.store(limit, Ordering::Relaxed);
    }

    /// Injected frame count.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Checksum of the first injected frame.
    pub fn first_checksum(&self) -> u32 {
        self.first_sum.load(Ordering::Relaxed)
    }

    fn read_register(state: &VseState, offset: u64) -> u32 {
        match offset {
            MI_STATUS => state.status,
            _ => state.registers.get(&offset).copied().unwrap_or(0),
        }
    }

    fn update_irq(&self, state: &VseState) {
        let should = state.status & state.mask & 0x7 != 0;
        if should == self.irq_asserted.load(Ordering::Relaxed) {
            return;
        }
        if let Some(line) = self.irq.lock().expect("vse irq lock").as_ref() {
            let _ = if should { line.raise() } else { line.lower() };
            self.irq_asserted.store(should, Ordering::Relaxed);
        }
    }

    fn try_inject(&self, state: &mut VseState, channel: usize) {
        if state.enabled & (1 << channel) == 0 || state.pending[channel] {
            return;
        }
        let frames = self.frames.load(Ordering::Relaxed);
        let limit = self.frame_limit.load(Ordering::Relaxed);
        if limit != 0 && frames >= limit {
            return;
        }
        let Some(bus) = self.bus.read().expect("vse bus lock").clone() else {
            return;
        };
        let mut sum = FNV_OFFSET;
        let mut wrote = false;
        for (plane_index, plane) in state.buffers[channel].iter().enumerate() {
            let plane = *plane;
            if plane.address == 0 || plane.size == 0 {
                continue;
            }
            let size = plane.size.min(MAX_FRAME_BYTES);
            if plane.address.saturating_add(size) > DRAM_BASE + DRAM_SIZE {
                tracing::warn!(
                    target: "rhetsim_io_k230_media",
                    channel,
                    address = plane.address,
                    "vse: buffer outside DRAM"
                );
                continue;
            }
            let data = pattern(channel, frames, plane_index, size as usize);
            if bus
                .write_bytes(plane.address, &data, self.initiator.load(Ordering::Relaxed))
                .is_err()
            {
                tracing::warn!(
                    target: "rhetsim_io_k230_media",
                    channel,
                    address = plane.address,
                    "vse: buffer write failed"
                );
                continue;
            }
            sum = fnv1a_update(sum, &data);
            wrote = true;
        }
        if !wrote {
            return;
        }
        state.status |= 1 << channel;
        state.pending[channel] = true;
        let count = self.frames.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 {
            self.first_sum.store(sum, Ordering::Relaxed);
        }
        tracing::info!(
            target: "rhetsim_io_k230_media",
            channel,
            frame = count,
            checksum = sum,
            "vse: frame injected"
        );
        self.update_irq(state);
    }

    fn write_register(&self, state: &mut VseState, offset: u64, size: MemAccessSize, value: u64) {
        let (register, merged) = merge(&state.registers, offset, size, value);
        match register {
            MI_CONTROL => {
                state.enabled = merged & 0x7;
                state.registers.insert(register, merged);
                for channel in 0..CHANNELS {
                    self.try_inject(state, channel);
                }
            }
            MI_MASK => {
                state.mask = merged;
                state.registers.insert(register, merged);
                self.update_irq(state);
            }
            MI_STATUS => {}
            MI_CLEAR => {
                state.status &= !(merged & 0x7);
                for (channel, pending) in state.pending.iter_mut().enumerate() {
                    if merged & (1 << channel) != 0 {
                        *pending = false;
                    }
                }
                self.update_irq(state);
            }
            _ => {
                state.registers.insert(register, merged);
                if let Some((channel, plane_index, is_size)) = decode_mi(register) {
                    {
                        let plane = &mut state.buffers[channel][plane_index];
                        if is_size {
                            plane.size = u64::from(merged);
                        } else {
                            plane.address = u64::from(merged);
                        }
                    }
                    self.try_inject(state, channel);
                }
            }
        }
    }
}

fn decode_mi(register: u64) -> Option<(usize, usize, bool)> {
    for (channel, base) in MI_BLOCKS.iter().enumerate() {
        match register.wrapping_sub(*base) {
            0x14 => return Some((channel, 0, false)),
            0x18 => return Some((channel, 0, true)),
            0x30 => return Some((channel, 1, false)),
            0x34 => return Some((channel, 1, true)),
            0x3C => return Some((channel, 2, false)),
            0x40 => return Some((channel, 2, true)),
            _ => {}
        }
    }
    None
}

impl Unit for K230Vse {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-k230-vse"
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
            ["dwe", "irq"]
                .iter()
                .map(|name| IrqSourceDesc {
                    name: (*name).to_string(),
                    kind: IrqKind::LevelSensitive,
                })
                .collect()
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        for (name, slot) in [("dwe", &self.dwe), ("irq", &self.irq)] {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), name) {
                *slot.lock().expect("vse irq lock") = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut state = self.state.lock().expect("vse state lock");
        let was_asserted = self.irq_asserted.swap(false, Ordering::Relaxed);
        if was_asserted {
            if let Some(line) = self.irq.lock().expect("vse irq lock").as_ref() {
                let _ = line.lower();
            }
        }
        *state = VseState {
            registers: HashMap::new(),
            enabled: 0,
            mask: 0,
            status: 0,
            buffers: [[Plane::default(); CHANNELS]; CHANNELS],
            pending: [false; CHANNELS],
        };
        self.frames.store(0, Ordering::Relaxed);
        self.first_sum.store(0, Ordering::Relaxed);
        Ok(())
    }
}

impl MemTarget for K230Vse {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        0x1000
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let state = self.state.lock().expect("vse state lock");
        let value = extract(Self::read_register(&state, offset & !0x3), offset, size);
        tracing::trace!(target: trace::MMIO, unit = "vse", offset, value, "vse read");
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        tracing::trace!(target: trace::MMIO, unit = "vse", offset, value, "vse write");
        let mut state = self.state.lock().expect("vse state lock");
        self.write_register(&mut state, offset, size, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::irq::IrqSink;
    use rhetsim_core::mem::MemAttrs;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct Ram {
        data: RwLock<Vec<u8>>,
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
            let mut value = 0u64;
            for i in 0..size as usize {
                value |= u64::from(data[offset as usize + i]) << (i * 8);
            }
            Ok(value)
        }
        fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
            let mut data = self.data.write().expect("ram");
            for i in 0..size as usize {
                data[offset as usize + i] = (value >> (i * 8)) as u8;
            }
            Ok(())
        }
    }

    struct Sink {
        level: AtomicBool,
    }

    impl IrqSink for Sink {
        fn raise(&self, _irq_num: u32) -> OmniResult<()> {
            self.level.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn lower(&self, _irq_num: u32) -> OmniResult<()> {
            self.level.store(false, Ordering::Relaxed);
            Ok(())
        }
        fn irq_count(&self) -> u32 {
            1
        }
    }

    fn vse_with_bus() -> (K230Vse, Arc<MemBus>, Arc<Sink>) {
        let vse = K230Vse::new("vse0", 0x9000_8000);
        let ram = Arc::new(Ram {
            data: RwLock::new(vec![0u8; 0x1_0000]),
        });
        let mut bus = MemBus::new("vse-test");
        bus.map(ram, 0, MemAttrs::rw(), None).expect("map");
        let bus = Arc::new(bus);
        vse.set_bus(bus.clone());
        let sink = Arc::new(Sink {
            level: AtomicBool::new(false),
        });
        vse.attach_irq(IrqLine::new(sink.clone(), 204));
        (vse, bus, sink)
    }

    fn program(vse: &K230Vse, channel: usize, address: u32, size: u32) {
        let base = MI_BLOCKS[channel];
        vse.write(base + 0x14, MemAccessSize::U32, u64::from(address))
            .unwrap();
        vse.write(base + 0x18, MemAccessSize::U32, u64::from(size))
            .unwrap();
    }

    #[test]
    fn enable_after_programming_injects_a_frame() {
        let (vse, bus, sink) = vse_with_bus();
        program(&vse, 1, 0x1000, 32);
        vse.write(MI_MASK, MemAccessSize::U32, 0x7).unwrap();
        vse.write(MI_CONTROL, MemAccessSize::U32, 1 << 1).unwrap();
        assert_eq!(vse.frames(), 1);
        assert_ne!(vse.read(MI_STATUS, MemAccessSize::U32).unwrap() & 2, 0);
        assert!(sink.level.load(Ordering::Relaxed));
        let expected = pattern(1, 0, 0, 32);
        for (i, byte) in expected.iter().enumerate() {
            assert_eq!(bus.read_bytes(0x1000 + i as u64, 1, 0).unwrap()[0], *byte);
        }
        vse.write(MI_CLEAR, MemAccessSize::U32, 2).unwrap();
        assert_eq!(vse.read(MI_STATUS, MemAccessSize::U32).unwrap() & 2, 0);
        assert!(!sink.level.load(Ordering::Relaxed));
    }

    #[test]
    fn pending_frame_blocks_reinjection() {
        let (vse, _, _) = vse_with_bus();
        program(&vse, 1, 0x1000, 32);
        vse.write(MI_CONTROL, MemAccessSize::U32, 1 << 1).unwrap();
        assert_eq!(vse.frames(), 1);
        // Reprogramming the buffer while the frame is pending must not inject.
        program(&vse, 1, 0x2000, 32);
        assert_eq!(vse.frames(), 1);
    }

    #[test]
    fn mask_suppresses_the_interrupt() {
        let (vse, _, sink) = vse_with_bus();
        program(&vse, 1, 0x1000, 32);
        vse.write(MI_MASK, MemAccessSize::U32, 0).unwrap();
        vse.write(MI_CONTROL, MemAccessSize::U32, 1 << 1).unwrap();
        assert_eq!(vse.frames(), 1);
        assert!(!sink.level.load(Ordering::Relaxed));
    }

    #[test]
    fn frame_limit_stops_injection() {
        let (vse, _, _) = vse_with_bus();
        vse.set_frame_limit(1);
        program(&vse, 1, 0x1000, 32);
        vse.write(MI_CONTROL, MemAccessSize::U32, 1 << 1).unwrap();
        assert_eq!(vse.frames(), 1);
        vse.write(MI_CLEAR, MemAccessSize::U32, 2).unwrap();
        program(&vse, 1, 0x2000, 32);
        assert_eq!(vse.frames(), 1);
    }

    #[test]
    fn out_of_dram_buffers_are_rejected() {
        let (vse, _, _) = vse_with_bus();
        program(&vse, 1, 0xFFFF_F000, 0x1000);
        vse.write(MI_CONTROL, MemAccessSize::U32, 1 << 1).unwrap();
        assert_eq!(vse.frames(), 0);
    }
}
