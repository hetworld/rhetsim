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
/// Hardware semaphores follow the mailbox groups (`0xA0 + num * 4`).
const HARDLOCK_OFFSET: u64 = 0xA0;
const HARDLOCK_COUNT: usize = 128;

fn hardlock_index(offset: u64) -> Option<usize> {
    let rel = offset.checked_sub(HARDLOCK_OFFSET)? & !0x3;
    if rel < HARDLOCK_COUNT as u64 * 4 {
        Some((rel / 4) as usize)
    } else {
        None
    }
}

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
    /// Hardware semaphores at `0xA0 + num * 4`.  A read of a free lock
    /// acquires it and returns 0; a further read returns nonzero; a write of
    /// 0 releases it.  Both the RT-Smart and Linux hardlock drivers use this
    /// protocol (`readl` to lock, `writel(0)` to unlock); the Linux driver
    /// lacks the `+0xA0` base and therefore reads the mailbox registers.
    hardlocks: Mutex<[bool; HARDLOCK_COUNT]>,
}

impl Mailbox {
    pub fn new(id: &str, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            state: Mutex::new(std::array::from_fn(|_| Group::default())),
            irq_lines: Mutex::new(std::array::from_fn(|_| None)),
            irq_asserted: Mutex::new([false; MAILBOX_GROUPS]),
            hardlocks: Mutex::new([false; HARDLOCK_COUNT]),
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
        *self.hardlocks.lock().expect("mailbox hardlock lock") = [false; HARDLOCK_COUNT];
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
        // Read-to-acquire hardware semaphores.  The RT-Smart hardlock driver
        // maps this array at `MAILBOX_BASE + 0xA0`.
        if let Some(num) = hardlock_index(offset) {
            let mut locks = self.hardlocks.lock().expect("mailbox hardlock lock");
            let value = if locks[num] {
                1
            } else {
                locks[num] = true;
                0
            };
            return Ok(value);
        }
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
        if let Some(num) = hardlock_index(offset) {
            let mut locks = self.hardlocks.lock().expect("mailbox hardlock lock");
            locks[num] = value != 0;
            return Ok(());
        }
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
    fn hardlock_is_read_to_acquire() {
        let dev = device();
        // A read of a free semaphore acquires it and returns 0; the next read
        // sees it held.  Unlock writes 0 after reading the nonzero value.
        assert_eq!(read(&dev, HARDLOCK_OFFSET + 3 * 4), 0);
        assert_eq!(read(&dev, HARDLOCK_OFFSET + 3 * 4), 1);
        write(&dev, HARDLOCK_OFFSET + 3 * 4, 0);
        assert_eq!(read(&dev, HARDLOCK_OFFSET + 3 * 4), 0);
    }

    #[test]
    fn hardlock_does_not_disturb_mailbox_status() {
        let dev = device();
        write(&dev, REG_EN, EN_INTR);
        write(&dev, REG_SET, 0);
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 1);
        // The Linux hardlock driver's missing +0xA0 base reads REG_STATUS;
        // that must stay the mailbox status, not become a semaphore.
        assert_eq!(read(&dev, REG_STATUS) & 0x3, 1);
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
