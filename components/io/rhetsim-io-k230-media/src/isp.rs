//! K230 ISP register file.
//!
//! The user-space HAL maps the ISP window and programs it directly; the
//! kernel driver owns the status/clear pairs.  Reads return the last write,
//! except the status registers, which are synthesized.
//!
//! The ISP also acts as the frame source for the demo's dump channel: when
//! the MI output channel 1 (RGB888 planar) is programmed and enabled it
//! writes a deterministic frame into the three plane buffers, sets the MI
//! path-done latch and raises the MI interrupt, mirroring the hardware frame
//! completion the kernel driver turns into buffer events.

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

const STATUS: u64 = 0x3D74;
const STATUS_CLEAR: u64 = 0x3D78;
const MI_STATUS: u64 = 0x5C4;
const MI_CLEAR: u64 = 0x5C8;
const CONTROL: u64 = 0x3D60;
/// MI path-done latches: the kernel MI ISR drains `0x16D0` and turns its bits
/// into per-channel buffer events; it clears them through `0x16D8`.
const PATH_STATUS: u64 = 0x16D0;
const PATH_CLEAR: u64 = 0x16D8;

/// MI output channel 1 (RGB888 planar): enable plus three plane
/// address/size pairs.
const CHN1_ENABLE: u64 = 0x143C;
const CHN1_PLANES: [(u64, u64); 3] = [(0x1440, 0x1444), (0x145C, 0x1460), (0x1468, 0x146C)];

/// Bit 12 is the MI/RDMA frame-done status the camera engine's RDMA handler
/// expects; bit 1 asks the ISP handler to apply its shadow configuration.
/// The low six bits name the ISP output paths whose frame-done latches the
/// kernel MI ISR drains into per-channel buffer events.
const SYNTHETIC_FRAME_PATHS: u32 = 0x3F;
const SYNTHETIC_FRAME_STATUS: u32 = 0x1002;
const SYNTHETIC_CONTROL: u32 = SYNTHETIC_FRAME_PATHS | 0x1000;

const PLANES: usize = 3;
const MAX_PLANE_BYTES: u64 = 16 * 1024 * 1024;
const DRAM_BASE: u64 = 0;
const DRAM_SIZE: u64 = 0x2000_0000;
const FNV_OFFSET: u32 = 0x811c_9dc5;
const FRAME_CHANNEL: usize = 2;

#[derive(Clone, Copy, Default)]
struct Plane {
    address: u64,
    size: u64,
}

struct IspState {
    registers: HashMap<u64, u32>,
    pending: u32,
    mi_status: u32,
    path_status: u32,
    chn1_enabled: bool,
    chn1_configured: bool,
    chn1_planes: [Plane; PLANES],
}

pub struct K230Isp {
    id: UnitId,
    base: u64,
    state: Mutex<IspState>,
    mi: Mutex<Option<IrqLine>>,
    fe: Mutex<Option<IrqLine>>,
    irq: Mutex<Option<IrqLine>>,
    mi_asserted: AtomicBool,
    bus: RwLock<Option<Arc<MemBus>>>,
    initiator: AtomicU32,
    frame_limit: AtomicU64,
    frames: AtomicU64,
    first_sum: AtomicU32,
}

impl K230Isp {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            state: Mutex::new(IspState {
                registers: HashMap::new(),
                pending: 0,
                mi_status: 0,
                path_status: 0,
                chn1_enabled: false,
                chn1_configured: false,
                chn1_planes: [Plane::default(); PLANES],
            }),
            mi: Mutex::new(None),
            fe: Mutex::new(None),
            irq: Mutex::new(None),
            mi_asserted: AtomicBool::new(false),
            bus: RwLock::new(None),
            initiator: AtomicU32::new(5),
            frame_limit: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            first_sum: AtomicU32::new(0),
        }
    }

    pub fn set_bus(&self, bus: Arc<MemBus>) {
        *self.bus.write().expect("isp bus lock") = Some(bus);
    }

    pub fn set_initiator(&self, initiator: u32) {
        self.initiator.store(initiator, Ordering::Relaxed);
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

    fn read_register(state: &IspState, offset: u64) -> u32 {
        match offset {
            CONTROL => state.registers.get(&offset).copied().unwrap_or(0),
            STATUS => state.pending,
            MI_STATUS => state.mi_status,
            PATH_STATUS => state.path_status,
            // The user-space HAL tolerates zero read-back for configuration
            // registers (the pre-model behaviour) and polls self-clearing
            // command bits; return zero until a specific register needs a
            // modelled value.
            _ => 0,
        }
    }

    fn update_irq(&self, state: &IspState) {
        let control = state.registers.get(&CONTROL).copied().unwrap_or(0);
        let should = control & 1 != 0 && state.pending != 0;
        if should == self.mi_asserted.load(Ordering::Relaxed) {
            return;
        }
        if let Some(line) = self.mi.lock().expect("isp irq lock").as_ref() {
            let _ = if should { line.raise() } else { line.lower() };
            self.mi_asserted.store(should, Ordering::Relaxed);
        }
    }

    /// Arm one synthetic MI frame event.
    ///
    /// The line is driven by the `0x3D74` pending word exactly like the
    /// model's original single event: the kernel ISR clears that word early,
    /// which drops the line before it drains the path-done latch.  Keeping
    /// the line high until the latch is drained would re-enter the ISR while
    /// it is still running.
    fn raise_frame_irq(&self, state: &mut IspState) {
        state.registers.insert(CONTROL, SYNTHETIC_CONTROL);
        state.pending |= SYNTHETIC_FRAME_STATUS;
        state.path_status |= SYNTHETIC_FRAME_PATHS;
        self.update_irq(state);
    }

    /// Write one deterministic frame into the programmed RGB888 planes and
    /// report it as a path-done frame event.
    ///
    /// Injection stops once `frame_limit` frames have been produced: after
    /// that the demo keeps consuming the VB buffers the kernel already
    /// queued, and continuing to blast frames (and megabytes of pixel data)
    /// would slow the simulation down for no gain.
    fn try_inject_chn1(&self, state: &mut IspState) {
        let frames = self.frames.load(Ordering::Relaxed);
        let limit = self.frame_limit.load(Ordering::Relaxed);
        if limit != 0 && frames >= limit {
            return;
        }
        let Some(bus) = self.bus.read().expect("isp bus lock").clone() else {
            return;
        };
        let mut sum = FNV_OFFSET;
        let mut wrote = false;
        for (plane_index, plane) in state.chn1_planes.iter().enumerate() {
            if plane.address == 0 || plane.size == 0 {
                continue;
            }
            let size = plane.size.min(MAX_PLANE_BYTES);
            if plane.address.saturating_add(size) > DRAM_BASE + DRAM_SIZE {
                tracing::warn!(
                    target: "rhetsim_io_k230_media",
                    plane = plane_index,
                    address = plane.address,
                    "isp: plane outside DRAM"
                );
                continue;
            }
            let data = pattern(FRAME_CHANNEL, frames, plane_index, size as usize);
            if bus
                .write_bytes(plane.address, &data, self.initiator.load(Ordering::Relaxed))
                .is_err()
            {
                continue;
            }
            sum = fnv1a_update(sum, &data);
            wrote = true;
        }
        if !wrote {
            return;
        }
        self.raise_frame_irq(state);
        let count = self.frames.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 {
            self.first_sum.store(sum, Ordering::Relaxed);
        }
        tracing::info!(
            target: "rhetsim_io_k230_media",
            frame = count,
            checksum = sum,
            "isp: frame injected"
        );
    }

    /// The sensor started (`enabled`) or stopped streaming.
    ///
    /// Streaming is the frame clock for the ISP: report one synthetic frame
    /// event so the camera engine's capture callback can complete the
    /// asynchronous start-streaming command.
    pub fn sensor_stream(&self, enabled: bool) {
        if !enabled {
            return;
        }
        let mut state = self.state.lock().expect("isp state lock");
        self.raise_frame_irq(&mut state);
        if state.chn1_enabled && state.chn1_configured {
            state.chn1_configured = false;
            self.try_inject_chn1(&mut state);
        }
        tracing::info!(
            target: "rhetsim_io_k230_media",
            pending = state.pending,
            "isp: synthetic frame event"
        );
    }

    /// Attach one interrupt port (`mi`, `fe` or `irq`).
    pub fn attach_irq_port(&self, port: &str, line: IrqLine) {
        let slot = match port {
            "mi" => &self.mi,
            "fe" => &self.fe,
            _ => &self.irq,
        };
        *slot.lock().expect("isp irq lock") = Some(line);
    }
}

impl Unit for K230Isp {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-k230-isp"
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
            ["mi", "fe", "irq"]
                .iter()
                .map(|name| IrqSourceDesc {
                    name: (*name).to_string(),
                    kind: IrqKind::LevelSensitive,
                })
                .collect()
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        for (name, slot) in [("mi", &self.mi), ("fe", &self.fe), ("irq", &self.irq)] {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), name) {
                *slot.lock().expect("isp irq lock") = Some(line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut state = self.state.lock().expect("isp state lock");
        state.registers.clear();
        state.pending = 0;
        state.mi_status = 0;
        state.path_status = 0;
        state.chn1_enabled = false;
        state.chn1_configured = false;
        state.chn1_planes = [Plane::default(); PLANES];
        self.frames.store(0, Ordering::Relaxed);
        self.first_sum.store(0, Ordering::Relaxed);
        let was_asserted = self.mi_asserted.swap(false, Ordering::Relaxed);
        if was_asserted {
            if let Some(line) = self.mi.lock().expect("isp irq lock").as_ref() {
                let _ = line.lower();
            }
        }
        Ok(())
    }
}

impl MemTarget for K230Isp {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        0x8000
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let state = self.state.lock().expect("isp state lock");
        let value = extract(Self::read_register(&state, offset & !0x3), offset, size);
        tracing::trace!(target: trace::MMIO, unit = "isp", offset, value, "isp read");
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        tracing::trace!(target: trace::MMIO, unit = "isp", offset, value, "isp write");
        let mut state = self.state.lock().expect("isp state lock");
        let (register, merged) = merge(&state.registers, offset, size, value);
        match register {
            STATUS_CLEAR => {
                state.pending &= !merged;
                self.update_irq(&state);
            }
            MI_CLEAR => state.mi_status &= !merged,
            PATH_CLEAR => state.path_status &= !merged,
            _ => {
                state.registers.insert(register, merged);
                if register == CONTROL {
                    self.update_irq(&state);
                } else if register == CHN1_ENABLE {
                    state.chn1_enabled = merged & 1 != 0;
                } else {
                    for (index, (address_register, size_register)) in CHN1_PLANES.iter().enumerate()
                    {
                        if register == *address_register {
                            state.chn1_planes[index].address = u64::from(merged);
                        } else if register == *size_register {
                            state.chn1_planes[index].size = u64::from(merged);
                            if index == PLANES - 1 {
                                state.chn1_configured = true;
                                if state.chn1_enabled {
                                    state.chn1_configured = false;
                                    self.try_inject_chn1(&mut state);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::irq::IrqSink;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct Sink {
        level: AtomicBool,
    }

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

    #[test]
    fn configuration_registers_read_back_zero() {
        let isp = K230Isp::new("isp0", 0x9000_0000);
        isp.write(0x700, MemAccessSize::U32, 1).unwrap();
        assert_eq!(isp.read(0x700, MemAccessSize::U32).unwrap(), 0);
    }

    #[test]
    fn status_clear_pair_starts_idle() {
        let isp = K230Isp::new("isp0", 0x9000_0000);
        assert_eq!(isp.read(STATUS, MemAccessSize::U32).unwrap(), 0);
        assert_eq!(isp.read(MI_STATUS, MemAccessSize::U32).unwrap(), 0);
        isp.write(STATUS_CLEAR, MemAccessSize::U32, 0xFFFF).unwrap();
        assert_eq!(isp.read(STATUS, MemAccessSize::U32).unwrap(), 0);
    }

    #[test]
    fn sensor_stream_raises_mi_until_the_driver_clears_it() {
        let isp = K230Isp::new("isp0", 0x9000_0000);
        let sink = Arc::new(Sink {
            level: AtomicBool::new(false),
        });
        isp.attach_irq_port("mi", IrqLine::new(sink.clone(), 127));
        isp.sensor_stream(true);
        assert_ne!(
            isp.read(STATUS, MemAccessSize::U32).unwrap() & u64::from(SYNTHETIC_FRAME_STATUS),
            0
        );
        assert!(sink.level.load(Ordering::Relaxed));
        assert_eq!(
            isp.read(PATH_STATUS, MemAccessSize::U32).unwrap(),
            u64::from(SYNTHETIC_FRAME_PATHS)
        );
        isp.write(
            STATUS_CLEAR,
            MemAccessSize::U32,
            u64::from(SYNTHETIC_FRAME_STATUS),
        )
        .unwrap();
        isp.write(
            PATH_CLEAR,
            MemAccessSize::U32,
            u64::from(SYNTHETIC_FRAME_PATHS),
        )
        .unwrap();
        assert_eq!(isp.read(PATH_STATUS, MemAccessSize::U32).unwrap(), 0);
        isp.write(CONTROL, MemAccessSize::U32, 2).unwrap();
        assert!(!sink.level.load(Ordering::Relaxed));
        assert_eq!(isp.read(STATUS, MemAccessSize::U32).unwrap(), 0);
    }

    #[test]
    fn sensor_stream_off_does_not_raise() {
        let isp = K230Isp::new("isp0", 0x9000_0000);
        let sink = Arc::new(Sink {
            level: AtomicBool::new(false),
        });
        isp.attach_irq_port("mi", IrqLine::new(sink.clone(), 127));
        isp.sensor_stream(false);
        assert!(!sink.level.load(Ordering::Relaxed));
    }

    #[test]
    fn enabled_chn1_buffers_receive_a_frame() {
        use rhetsim_core::mem::MemAttrs;

        let isp = K230Isp::new("isp0", 0x9000_0000);
        let ram = Arc::new(Ram {
            data: RwLock::new(vec![0u8; 0x1_0000]),
        });
        let mut bus = MemBus::new("isp-test");
        bus.map(ram, 0, MemAttrs::rw(), None).expect("map");
        let bus = Arc::new(bus);
        isp.set_bus(bus.clone());
        let sink = Arc::new(Sink {
            level: AtomicBool::new(false),
        });
        isp.attach_irq_port("mi", IrqLine::new(sink.clone(), 127));
        for (plane, (address_register, size_register)) in CHN1_PLANES.iter().enumerate() {
            isp.write(
                *address_register,
                MemAccessSize::U32,
                0x1000 + plane as u64 * 0x100,
            )
            .unwrap();
            isp.write(*size_register, MemAccessSize::U32, 0x20).unwrap();
        }
        assert_eq!(isp.frames(), 0);
        isp.write(CHN1_ENABLE, MemAccessSize::U32, 1).unwrap();
        assert_eq!(isp.frames(), 0);
        isp.sensor_stream(true);
        assert_eq!(isp.frames(), 1);
        assert!(sink.level.load(Ordering::Relaxed));
        assert_ne!(isp.first_checksum(), 0);
        let expected = pattern(FRAME_CHANNEL, 0, 1, 0x20);
        for (i, byte) in expected.iter().enumerate() {
            assert_eq!(bus.read_bytes(0x1100 + i as u64, 1, 0).unwrap()[0], *byte);
        }
        isp.write(PATH_CLEAR, MemAccessSize::U32, 0x3F).unwrap();
        isp.write(CONTROL, MemAccessSize::U32, 0).unwrap();
        assert!(!sink.level.load(Ordering::Relaxed));
    }
}
