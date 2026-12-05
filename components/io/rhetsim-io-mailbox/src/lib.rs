//! K230 mailbox (IPCM doorbell) at `0x9110_4000`.
//!
//! The block has four independent interrupt groups; each group carries two
//! directions (`CPU2DSP`: little -> big core, `DSP2CPU`: big -> little core)
//! and 16 channels. A `SET` write increments the 2-bit count of the channel
//! in the written value, a `CLEAR` write decrements it, and the direction's
//! `EN.0` bit gates the interrupt. The PLIC sees one line per group
//! (sources 109..112 on the K230); the line is shared by both directions,
//! which matches the SoC wiring used by the vendor IPCM driver.

use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::sync::Mutex;

/// Mailbox MMIO window (the driver ioremaps 64 KiB; the register file is 4 KiB).
pub const MAILBOX_WINDOW_SIZE: u64 = 0x1000;
/// Number of interrupt groups / PLIC lines.
pub const MAILBOX_GROUPS: usize = 4;
/// Channels per direction and group.
pub const MAILBOX_CHANNELS: usize = 16;

/// Register stride between groups (10 registers).
const GROUP_STRIDE: u64 = 0x28;

/// Direction indices.
const CPU2DSP: usize = 0;
const DSP2CPU: usize = 1;

const REG_EN: u64 = 0x00;
const REG_SET: u64 = 0x04;
const REG_CLEAR: u64 = 0x08;
const REG_STATUS: u64 = 0x0C;
const REG_ERR: u64 = 0x10;
const REG_EN_OTHER: u64 = 0x14;
const REG_SET_OTHER: u64 = 0x18;
const REG_CLEAR_OTHER: u64 = 0x1C;
const REG_STATUS_OTHER: u64 = 0x20;
const REG_ERR_OTHER: u64 = 0x24;

const EN_INTR: u32 = 1 << 0;
const EN_SOFT_RST: u32 = 1 << 1;

/// One interrupt group.
#[derive(Default)]
struct Group {
    /// Direction enable registers (bit 0 = interrupt enable, bit 1 = reset).
    en: [u32; 2],
    /// 2-bit interrupt counts per channel.
    counts: [[u8; MAILBOX_CHANNELS]; 2],
    err: [u32; 2],
}

impl Group {
    fn status(&self, dir: usize) -> u32 {
        let mut value = 0u32;
        for (ch, &count) in self.counts[dir].iter().enumerate() {
            value |= (count as u32) << (2 * ch);
        }
        value
    }

    fn set(&mut self, dir: usize, value: u32) {
        let channel = (value & 0xF) as usize;
        let count = &mut self.counts[dir][channel];
        if *count < 3 {
            *count += 1;
        } else {
            self.err[dir] |= 1 << channel;
        }
    }

    fn clear(&mut self, dir: usize, value: u32) {
        let channel = (value & 0xF) as usize;
        let count = &mut self.counts[dir][channel];
        *count = count.saturating_sub(1);
    }

    fn soft_reset(&mut self) {
        for dir in 0..2 {
            self.counts[dir] = [0; MAILBOX_CHANNELS];
            self.err[dir] = 0;
        }
    }

    fn asserted(&self) -> bool {
        (0..2).any(|dir| {
            self.en[dir] & EN_INTR != 0 && self.counts[dir].iter().any(|&count| count > 0)
        })
    }
}

/// K230 mailbox / IPCM doorbell block.
pub struct Mailbox {
    id: UnitId,
    base: u64,
    state: Mutex<[Group; MAILBOX_GROUPS]>,
    irq_lines: Mutex<[Option<IrqLine>; MAILBOX_GROUPS]>,
    irq_asserted: Mutex<[bool; MAILBOX_GROUPS]>,
}

impl Mailbox {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            state: Mutex::new(std::array::from_fn(|_| Group::default())),
            irq_lines: Mutex::new(std::array::from_fn(|_| None)),
            irq_asserted: Mutex::new([false; MAILBOX_GROUPS]),
        }
    }

    pub fn set_irq_line(&self, group: usize, line: IrqLine) {
        if let Some(slot) = self
            .irq_lines
            .lock()
            .expect("mailbox irq lock")
            .get_mut(group)
        {
            *slot = Some(line);
        }
        self.update_irq(group);
    }

    fn update_irq(&self, group: usize) {
        let asserted = {
            let state = self.state.lock().expect("mailbox state lock");
            state[group].asserted()
        };
        let mut flags = self.irq_asserted.lock().expect("mailbox irq flags");
        if flags[group] == asserted {
            return;
        }
        flags[group] = asserted;
        let lines = self.irq_lines.lock().expect("mailbox irq lock");
        if let Some(line) = lines[group].as_ref() {
            let _ = if asserted { line.raise() } else { line.lower() };
        }
    }
}

impl Unit for Mailbox {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-mailbox"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        static DESCS: std::sync::OnceLock<Vec<IrqSourceDesc>> = std::sync::OnceLock::new();
        DESCS.get_or_init(|| {
            (0..MAILBOX_GROUPS)
                .map(|group| IrqSourceDesc {
                    name: format!("irq{group}"),
                    kind: IrqKind::LevelSensitive,
                })
                .collect()
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        for group in 0..MAILBOX_GROUPS {
            if let Ok(line) = ctx.irq_router.get_line(self.id(), &format!("irq{group}")) {
                self.set_irq_line(group, line);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        {
            let mut state = self.state.lock().expect("mailbox state lock");
            for group in state.iter_mut() {
                group.soft_reset();
            }
        }
        for group in 0..MAILBOX_GROUPS {
            self.update_irq(group);
        }
        Ok(())
    }
}

impl MemTarget for Mailbox {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        MAILBOX_WINDOW_SIZE
    }

    fn read(&self, offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        let state = self.state.lock().expect("mailbox state lock");
        let (group, reg) = (offset / GROUP_STRIDE, offset % GROUP_STRIDE);
        let group = group as usize;
        if group >= MAILBOX_GROUPS {
            return Ok(0);
        }
        let g = &state[group];
        let value = match reg {
            REG_EN => g.en[CPU2DSP],
            REG_STATUS => g.status(CPU2DSP),
            REG_ERR => g.err[CPU2DSP],
            REG_EN_OTHER => g.en[DSP2CPU],
            REG_STATUS_OTHER => g.status(DSP2CPU),
            REG_ERR_OTHER => g.err[DSP2CPU],
            // SET/CLEAR are write-only.
            _ => 0,
        };
        Ok(value as u64)
    }

    fn write(&self, offset: u64, _size: MemAccessSize, value: u64) -> OmniResult<()> {
        let group = (offset / GROUP_STRIDE) as usize;
        let reg = offset % GROUP_STRIDE;
        if group >= MAILBOX_GROUPS {
            return Ok(());
        }
        let value = value as u32;
        if reg == REG_EN || reg == REG_EN_OTHER {
            let dir = if reg == REG_EN { CPU2DSP } else { DSP2CPU };
            let soft_reset = value & EN_SOFT_RST != 0;
            {
                let mut state = self.state.lock().expect("mailbox state lock");
                if soft_reset {
                    state[group].soft_reset();
                }
                // Bit 1 is a reset command, but the rest of the write still
                // updates the enable register (the vendor driver writes
                // `RAW_EN | SOFT_RST | INTR_EN` in one go at init).
                state[group].en[dir] = value;
            }
            self.update_irq(group);
            return Ok(());
        }
        if reg != REG_SET && reg != REG_CLEAR && reg != REG_SET_OTHER && reg != REG_CLEAR_OTHER {
            return Ok(());
        }
        let dir = if reg == REG_SET || reg == REG_CLEAR {
            CPU2DSP
        } else {
            DSP2CPU
        };
        {
            let mut state = self.state.lock().expect("mailbox state lock");
            let g = &mut state[group];
            if reg == REG_SET || reg == REG_SET_OTHER {
                g.set(dir, value);
            } else {
                g.clear(dir, value);
            }
        }
        self.update_irq(group);
        Ok(())
    }
}

pub fn register() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Mailbox {
        Mailbox::new("mb0", 0x9110_4000)
    }

    fn write(dev: &Mailbox, offset: u64, value: u32) {
        dev.write(offset, MemAccessSize::U32, value as u64).unwrap();
    }

    fn read(dev: &Mailbox, offset: u64) -> u32 {
        dev.read(offset, MemAccessSize::U32).unwrap() as u32
    }

    #[test]
    fn set_and_clear_track_counters() {
        let dev = device();
        write(&dev, REG_EN, EN_INTR);
        write(&dev, REG_SET, 0);
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 1);
        write(&dev, REG_SET, 0);
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 2);
        write(&dev, REG_CLEAR, 0);
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 1);
        write(&dev, REG_CLEAR, 0);
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 0);
    }

    #[test]
    fn enable_gates_the_interrupt() {
        let dev = device();
        write(&dev, REG_SET, 0);
        assert!(!dev.state.lock().unwrap()[0].asserted());
        write(&dev, REG_EN, EN_INTR);
        assert!(dev.state.lock().unwrap()[0].asserted());
        write(&dev, REG_EN, 0);
        assert!(!dev.state.lock().unwrap()[0].asserted());
    }

    #[test]
    fn opposite_direction_uses_the_same_line() {
        let dev = device();
        write(&dev, REG_EN_OTHER, EN_INTR);
        write(&dev, REG_SET_OTHER, 0);
        assert!(dev.state.lock().unwrap()[0].asserted());
        write(&dev, REG_CLEAR_OTHER, 0);
        assert!(!dev.state.lock().unwrap()[0].asserted());
    }

    #[test]
    fn soft_reset_clears_counts() {
        let dev = device();
        write(&dev, REG_EN, EN_INTR);
        write(&dev, REG_SET, 3);
        write(&dev, REG_EN, EN_INTR | EN_SOFT_RST);
        assert_eq!(read(&dev, REG_STATUS), 0);
    }

    #[test]
    fn soft_reset_keeps_the_enable_written_in_the_same_store() {
        let dev = device();
        write(&dev, REG_EN, (1 << 16) | EN_SOFT_RST | EN_INTR);
        assert_eq!(read(&dev, REG_EN), (1 << 16) | EN_SOFT_RST | EN_INTR);
        write(&dev, REG_SET, 0);
        assert!(dev.state.lock().unwrap()[0].asserted());
    }
}
