//! DesignWare I2C master model (K230 media path).
//!
//! The RT-Smart driver uses the controller in polling mode: enable it, set
//! `IC_TAR`, push the register-pointer bytes through `IC_DATA_CMD`, then
//! issue read commands and pop the RX FIFO.  Transfers execute synchronously
//! against the attached register-file slaves, so every status bit is ready on
//! the first poll and there is no interrupt path.
//!
//! Register offsets and bit positions follow the driver header
//! (`board/interdrv/i2c/drv_i2c.h`).  Registers without special semantics
//! read back the last value written.

mod device;

pub use device::{lt9611, ov5647, ov5647_with_hook, I2cDevice, RegisterSlave, StreamHook};

use rhetsim_core::diag::trace;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

const IC_TAR: u64 = 0x04;
const IC_DATA_CMD: u64 = 0x10;
const IC_INTR_STAT: u64 = 0x2C;
const IC_INTR_MASK: u64 = 0x30;
const IC_RAW_INTR_STAT: u64 = 0x34;
const IC_CLR_INTR: u64 = 0x40;
const IC_CLR_TX_ABRT: u64 = 0x54;
const IC_CLR_STOP_DET: u64 = 0x60;
const IC_CLR_START_DET: u64 = 0x64;
const IC_ENABLE: u64 = 0x6C;
const IC_STATUS: u64 = 0x70;
const IC_TXFLR: u64 = 0x74;
const IC_RXFLR: u64 = 0x78;
const IC_TX_ABRT_SOURCE: u64 = 0x80;
const IC_ENABLE_STATUS: u64 = 0x9C;
const IC_COMP_PARAM_1: u64 = 0xF4;
const IC_COMP_VERSION: u64 = 0xF8;
const IC_COMP_TYPE: u64 = 0xFC;

const DATA_CMD_READ: u32 = 1 << 8;
const DATA_CMD_STOP: u32 = 1 << 9;
const DATA_CMD_RESTART: u32 = 1 << 10;

const RAW_TX_EMPTY: u32 = 1 << 4;
const RAW_TX_ABRT: u32 = 1 << 6;
const RAW_STOP_DET: u32 = 1 << 9;
const RAW_START_DET: u32 = 1 << 10;

const STATUS_TFNF: u32 = 1 << 1;
const STATUS_TFE: u32 = 1 << 2;
const STATUS_RFNE: u32 = 1 << 3;

const COMP_TYPE: u32 = 0x4457_0140;
const RX_FIFO_DEPTH: usize = 16;

struct Inner {
    enabled: bool,
    target: u8,
    devices: HashMap<u8, Box<dyn I2cDevice>>,
    rx_fifo: VecDeque<u8>,
    stop_det: bool,
    start_det: bool,
    tx_abrt: bool,
    shadow: HashMap<u64, u32>,
}

pub struct DwI2c {
    id: UnitId,
    base: u64,
    irq: Mutex<Option<IrqLine>>,
    inner: Mutex<Inner>,
}

impl DwI2c {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            irq: Mutex::new(None),
            inner: Mutex::new(Inner {
                enabled: false,
                target: 0,
                devices: HashMap::new(),
                rx_fifo: VecDeque::new(),
                stop_det: false,
                start_det: false,
                tx_abrt: false,
                shadow: HashMap::new(),
            }),
        }
    }

    /// Attach a slave; `address` is the 7-bit I2C address.
    pub fn attach_device(&mut self, address: u8, device: Box<dyn I2cDevice>) {
        self.inner
            .get_mut()
            .expect("i2c state lock")
            .devices
            .insert(address, device);
    }

    pub fn set_irq_line(&self, line: IrqLine) {
        *self.irq.lock().expect("i2c irq lock") = Some(line);
    }

    fn read_register(inner: &mut Inner, offset: u64) -> u32 {
        match offset {
            IC_STATUS => {
                let mut status = 0;
                if inner.enabled {
                    status |= STATUS_TFNF | STATUS_TFE;
                }
                if !inner.rx_fifo.is_empty() {
                    status |= STATUS_RFNE;
                }
                status
            }
            IC_RAW_INTR_STAT => {
                let mut raw = RAW_TX_EMPTY;
                if inner.tx_abrt {
                    raw |= RAW_TX_ABRT;
                }
                if inner.stop_det {
                    raw |= RAW_STOP_DET;
                }
                if inner.start_det {
                    raw |= RAW_START_DET;
                }
                raw
            }
            IC_INTR_STAT => {
                let mask = inner.shadow.get(&IC_INTR_MASK).copied().unwrap_or(0);
                Self::read_register(inner, IC_RAW_INTR_STAT) & mask
            }
            IC_ENABLE_STATUS => u32::from(inner.enabled),
            IC_TXFLR => 0,
            IC_RXFLR => inner.rx_fifo.len() as u32,
            IC_COMP_TYPE => COMP_TYPE,
            IC_COMP_PARAM_1 => 0x0000_0000,
            IC_COMP_VERSION => 0x3130_312A,
            IC_TX_ABRT_SOURCE => u32::from(inner.tx_abrt),
            IC_DATA_CMD => inner.rx_fifo.pop_front().map(u32::from).unwrap_or(0),
            // Clear registers are read-to-clear on the DW controller.
            IC_CLR_STOP_DET => {
                inner.stop_det = false;
                0
            }
            IC_CLR_START_DET => {
                inner.start_det = false;
                0
            }
            IC_CLR_TX_ABRT => {
                inner.tx_abrt = false;
                0
            }
            IC_CLR_INTR => {
                inner.stop_det = false;
                inner.start_det = false;
                inner.tx_abrt = false;
                0
            }
            _ => inner.shadow.get(&offset).copied().unwrap_or(0),
        }
    }

    fn write_register(inner: &mut Inner, offset: u64, value: u32) {
        match offset {
            IC_ENABLE => {
                let enable = value & 1 != 0;
                if enable != inner.enabled {
                    if !enable {
                        inner.rx_fifo.clear();
                        inner.stop_det = false;
                        inner.start_det = false;
                        inner.tx_abrt = false;
                    }
                    inner.enabled = enable;
                }
            }
            IC_TAR => {
                inner.target = (value & 0x7F) as u8;
                if let Some(device) = inner.devices.get_mut(&inner.target) {
                    if !device.start(inner.target) {
                        inner.tx_abrt = true;
                    }
                    inner.start_det = true;
                }
                inner.shadow.insert(offset, value);
            }
            IC_DATA_CMD => {
                let Some(device) = inner.devices.get_mut(&inner.target) else {
                    inner.tx_abrt = true;
                    return;
                };
                if value & DATA_CMD_RESTART != 0 {
                    device.restart();
                }
                if value & DATA_CMD_READ != 0 {
                    let byte = device.read_byte();
                    if inner.rx_fifo.len() < RX_FIFO_DEPTH {
                        inner.rx_fifo.push_back(byte);
                    } else {
                        inner.tx_abrt = true;
                    }
                } else {
                    device.write_byte((value & 0xFF) as u8);
                }
                if value & DATA_CMD_STOP != 0 {
                    device.stop();
                    inner.stop_det = true;
                }
            }
            IC_CLR_STOP_DET => inner.stop_det = false,
            IC_CLR_START_DET => inner.start_det = false,
            IC_CLR_TX_ABRT => inner.tx_abrt = false,
            IC_CLR_INTR => {
                inner.stop_det = false;
                inner.start_det = false;
                inner.tx_abrt = false;
            }
            _ => {
                inner.shadow.insert(offset, value);
            }
        }
    }
}

impl Unit for DwI2c {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-i2c-dw"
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
            vec![IrqSourceDesc {
                name: "irq".to_string(),
                kind: IrqKind::LevelSensitive,
            }]
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
            self.set_irq_line(line);
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut inner = self.inner.lock().expect("i2c state lock");
        inner.enabled = false;
        inner.target = 0;
        inner.rx_fifo.clear();
        inner.stop_det = false;
        inner.start_det = false;
        inner.tx_abrt = false;
        inner.shadow.clear();
        Ok(())
    }
}

impl MemTarget for DwI2c {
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
        let mut inner = self.inner.lock().expect("i2c state lock");
        let register = offset & !0x3;
        let word = Self::read_register(&mut inner, register);
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask = if width >= 32 {
            u32::MAX as u64
        } else {
            (1u64 << width) - 1
        };
        tracing::trace!(target: trace::MMIO, unit = "i2c", offset, value = word, "i2c read");
        Ok((u64::from(word) >> shift) & mask)
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        let mut inner = self.inner.lock().expect("i2c state lock");
        let register = offset & !0x3;
        let shift = (offset & 0x3) * 8;
        let width = size as u32 * 8;
        let mask: u32 = if width >= 32 {
            u32::MAX
        } else {
            ((1u64 << width) - 1) as u32
        };
        let old = Self::read_register(&mut inner, register);
        let merged = (old & !(mask << shift)) | (((value as u32) & mask) << shift);
        tracing::trace!(target: trace::MMIO, unit = "i2c", offset, value = merged, "i2c write");
        Self::write_register(&mut inner, register, merged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(address: u8) -> DwI2c {
        let mut i2c = DwI2c::new("i2c3", 0x9140_8000);
        i2c.attach_device(address, Box::new(ov5647(address)));
        i2c
    }

    fn write(i2c: &DwI2c, offset: u64, value: u32) {
        i2c.write(offset, MemAccessSize::U32, u64::from(value))
            .unwrap();
    }

    fn read(i2c: &DwI2c, offset: u64) -> u32 {
        i2c.read(offset, MemAccessSize::U32).unwrap() as u32
    }

    #[test]
    fn enable_status_mirrors_enable() {
        let i2c = controller(0x36);
        write(&i2c, IC_ENABLE, 1);
        assert_eq!(read(&i2c, IC_ENABLE_STATUS) & 1, 1);
        assert_eq!(
            read(&i2c, IC_STATUS) & (STATUS_TFNF | STATUS_TFE),
            STATUS_TFNF | STATUS_TFE
        );
        write(&i2c, IC_ENABLE, 0);
        assert_eq!(read(&i2c, IC_ENABLE_STATUS) & 1, 0);
    }

    #[test]
    fn sensor_probe_transfer_returns_chip_id() {
        let i2c = controller(0x36);
        write(&i2c, IC_ENABLE, 1);
        write(&i2c, IC_TAR, 0x36);
        // Register pointer 0x300A, written as two plain data bytes.
        write(&i2c, IC_DATA_CMD, 0x30);
        write(&i2c, IC_DATA_CMD, 0x0A);
        // One read command with STOP.
        write(&i2c, IC_DATA_CMD, DATA_CMD_READ | DATA_CMD_STOP);
        assert_ne!(read(&i2c, IC_STATUS) & STATUS_RFNE, 0);
        assert_eq!(read(&i2c, IC_DATA_CMD), 0x56);
        assert_ne!(read(&i2c, IC_RAW_INTR_STAT) & RAW_STOP_DET, 0);
        read(&i2c, IC_CLR_STOP_DET);
        assert_eq!(read(&i2c, IC_RAW_INTR_STAT) & RAW_STOP_DET, 0);

        // Second read continues at 0x300B (auto-increment).
        write(&i2c, IC_DATA_CMD, DATA_CMD_READ);
        assert_eq!(read(&i2c, IC_DATA_CMD), 0x47);
    }

    #[test]
    fn exposure_registers_return_data() {
        let i2c = controller(0x36);
        write(&i2c, IC_ENABLE, 1);
        write(&i2c, IC_TAR, 0x36);
        write(&i2c, IC_DATA_CMD, 0x35);
        write(&i2c, IC_DATA_CMD, 0x02);
        write(&i2c, IC_DATA_CMD, DATA_CMD_READ | DATA_CMD_STOP);
        assert_eq!(read(&i2c, IC_DATA_CMD), 0xA0);
    }

    #[test]
    fn unknown_slave_sets_tx_abort() {
        let i2c = DwI2c::new("i2c4", 0x9140_9000);
        write(&i2c, IC_ENABLE, 1);
        write(&i2c, IC_TAR, 0x3B);
        write(&i2c, IC_DATA_CMD, 0x00);
        assert_ne!(read(&i2c, IC_RAW_INTR_STAT) & RAW_TX_ABRT, 0);
        read(&i2c, IC_CLR_TX_ABRT);
        assert_eq!(read(&i2c, IC_RAW_INTR_STAT) & RAW_TX_ABRT, 0);
    }

    #[test]
    fn plain_registers_read_back_last_write() {
        let i2c = controller(0x36);
        write(&i2c, 0x00, 0x0064);
        assert_eq!(read(&i2c, 0x00), 0x0064);
        write(&i2c, 0x1C, 0x1234);
        assert_eq!(read(&i2c, 0x1C), 0x1234);
    }
}
