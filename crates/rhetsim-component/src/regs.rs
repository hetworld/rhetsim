//! Register-bank helpers for MMIO components.
//!
//! `RegisterBank` owns scalar register storage, access policy, reset values
//! and write-event masks. Components keep component-specific side effects
//! (DMA kicks, IRQ updates, computed status) in their `MemTarget` impl and
//! call the bank for the storage/access rules. `regs!` generates offset
//! constants and a `RegSpec` table; `describe()` produces the serializable
//! register map used by IP packaging.

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::MemAccessSize;

/// Register access policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Read-only.
    Ro,
    /// Write-only.
    Wo,
    /// Read/write.
    Rw,
    /// Write-one-to-clear.
    W1c,
    /// Write-one-to-set.
    W1s,
    /// Read-to-clear.
    Rc,
}

impl Access {
    /// Stable name used in register maps.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Wo => "wo",
            Self::Rw => "rw",
            Self::W1c => "w1c",
            Self::W1s => "w1s",
            Self::Rc => "rc",
        }
    }

    /// Whether a read is allowed.
    pub fn readable(self) -> bool {
        !matches!(self, Self::Wo)
    }

    /// Whether a write is allowed.
    pub fn writable(self) -> bool {
        !matches!(self, Self::Ro)
    }
}

/// One scalar register description.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct RegSpec {
    /// Byte offset inside the MMIO window.
    pub offset: u64,
    /// Register name.
    pub name: &'static str,
    /// Storage width in bytes (1, 2, 4 or 8).
    pub width: u8,
    /// Access policy.
    pub access: Access,
    /// Reset value.
    pub reset: u64,
    /// Component-defined write event mask (0 = none).
    pub event: u32,
    /// The component handles reads/writes; the bank only describes it.
    pub special: bool,
    /// The value survives `reset()` (e.g. a configured queue size).
    pub preserve: bool,
}

impl RegSpec {
    /// Create a register description with no event/special/preserve flags.
    pub const fn new(
        offset: u64,
        name: &'static str,
        width: u8,
        access: Access,
        reset: u64,
    ) -> Self {
        Self {
            offset,
            name,
            width,
            access,
            reset,
            event: 0,
            special: false,
            preserve: false,
        }
    }

    /// Attach a component-defined write event mask.
    pub const fn event(mut self, event: u32) -> Self {
        self.event = event;
        self
    }

    /// Mark the register as component-computed.
    pub const fn special(mut self) -> Self {
        self.special = true;
        self
    }

    /// Keep the current value across reset.
    pub const fn preserve(mut self) -> Self {
        self.preserve = true;
        self
    }
}

/// One arrayed register region (e.g. PLIC priority/pending/enable blocks).
#[derive(Debug, Clone, serde::Serialize)]
pub struct RegisterArray {
    /// Region name.
    pub name: &'static str,
    /// Base offset.
    pub base: u64,
    /// Stride between entries in bytes.
    pub stride: u64,
    /// Number of entries.
    pub count: u64,
    /// Entry width in bytes.
    pub width: u8,
    /// Access policy.
    pub access: Access,
    /// Reset value per entry.
    pub reset: u64,
}

/// Serializable register map for tooling and IP packaging.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RegisterMap {
    /// Scalar registers.
    pub registers: Vec<RegSpec>,
    /// Arrayed register regions.
    pub arrays: Vec<RegisterArray>,
}

/// Result of a register write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOutcome {
    /// Whether the stored value changed.
    pub changed: bool,
    /// Component-defined event mask for this write.
    pub events: u32,
    /// The write was denied by the access policy (non-strict mode).
    pub denied: bool,
}

/// Scalar register bank with access policy, reset and event masks.
pub struct RegisterBank {
    specs: &'static [RegSpec],
    values: Vec<u64>,
    events: u32,
    strict: bool,
}

impl RegisterBank {
    /// Create a bank from a static register table.
    pub fn new(specs: &'static [RegSpec]) -> Self {
        let values = specs
            .iter()
            .map(|spec| spec.reset & width_mask(spec.width))
            .collect();
        Self {
            specs,
            values,
            events: 0,
            strict: false,
        }
    }

    /// Register descriptions.
    pub fn specs(&self) -> &'static [RegSpec] {
        self.specs
    }

    /// Reset every non-preserved register to its reset value.
    pub fn reset(&mut self) {
        for (index, spec) in self.specs.iter().enumerate() {
            if !spec.preserve {
                self.values[index] = spec.reset & width_mask(spec.width);
            }
        }
        self.events = 0;
    }

    /// Enable strict access checks (denied accesses become errors).
    pub fn set_strict(&mut self, strict: bool) {
        self.strict = strict;
    }

    /// Whether strict access checks are enabled.
    pub fn is_strict(&self) -> bool {
        self.strict
    }

    /// Index of the first register starting at `offset`.
    pub fn index_of(&self, offset: u64) -> Option<usize> {
        self.specs.iter().position(|spec| spec.offset == offset)
    }

    /// Read an indexed register.
    pub fn read(&mut self, index: usize, size: MemAccessSize) -> OmniResult<u64> {
        self.read_at_index(index, 0, size)
    }

    /// Write an indexed register.
    pub fn write(
        &mut self,
        index: usize,
        size: MemAccessSize,
        value: u64,
    ) -> OmniResult<WriteOutcome> {
        self.write_at_index(index, 0, size, value)
    }

    /// Read the register covering `offset`.
    pub fn read_at(&mut self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let index = self
            .find(offset, false)
            .ok_or(OmniError::AddressNotMapped(offset))?;
        let byte_offset = offset - self.specs[index].offset;
        self.read_at_index(index, byte_offset, size)
    }

    /// Write the register covering `offset`.
    pub fn write_at(
        &mut self,
        offset: u64,
        size: MemAccessSize,
        value: u64,
    ) -> OmniResult<WriteOutcome> {
        let index = self
            .find(offset, true)
            .ok_or(OmniError::AddressNotMapped(offset))?;
        let byte_offset = offset - self.specs[index].offset;
        self.write_at_index(index, byte_offset, size, value)
    }

    /// Directly update a register (status mirrors, metrics).
    pub fn set(&mut self, index: usize, value: u64) {
        if let Some(spec) = self.specs.get(index) {
            self.values[index] = value & width_mask(spec.width);
        }
    }

    /// Current register value.
    pub fn get(&self, index: usize) -> u64 {
        self.values.get(index).copied().unwrap_or(0)
    }

    /// Current value of the register at `offset`.
    pub fn get_at(&self, offset: u64) -> Option<u64> {
        self.index_of(offset).map(|index| self.values[index])
    }

    /// Drain accumulated write events.
    pub fn take_events(&mut self) -> u32 {
        std::mem::take(&mut self.events)
    }

    /// Serializable register map.
    pub fn describe(&self) -> RegisterMap {
        RegisterMap {
            registers: self.specs.to_vec(),
            arrays: Vec::new(),
        }
    }

    fn find(&self, offset: u64, write: bool) -> Option<usize> {
        let mut fallback = None;
        for (index, spec) in self.specs.iter().enumerate() {
            let end = spec.offset + u64::from(spec.width);
            if offset < spec.offset || offset >= end {
                continue;
            }
            let allowed = if write {
                spec.access.writable()
            } else {
                spec.access.readable()
            };
            if allowed {
                return Some(index);
            }
            if fallback.is_none() {
                fallback = Some(index);
            }
        }
        fallback
    }

    fn read_at_index(
        &mut self,
        index: usize,
        byte_offset: u64,
        size: MemAccessSize,
    ) -> OmniResult<u64> {
        let spec = self
            .specs
            .get(index)
            .copied()
            .ok_or(OmniError::AddressNotMapped(index as u64))?;
        if !spec.access.readable() {
            if self.strict {
                return Err(OmniError::PermissionDenied(format!(
                    "register '{}' is write-only",
                    spec.name
                )));
            }
            return Ok(0);
        }
        let value = self.values[index];
        if spec.access == Access::Rc {
            self.values[index] = 0;
        }
        let byte_offset = byte_offset.min(u64::from(spec.width.saturating_sub(1))) as u8;
        let shift = u32::from(byte_offset) * 8;
        let bytes = size_bytes(size).min(spec.width.saturating_sub(byte_offset).max(1));
        Ok((value >> shift) & width_mask(bytes))
    }

    fn write_at_index(
        &mut self,
        index: usize,
        byte_offset: u64,
        size: MemAccessSize,
        value: u64,
    ) -> OmniResult<WriteOutcome> {
        let spec = self
            .specs
            .get(index)
            .copied()
            .ok_or(OmniError::AddressNotMapped(index as u64))?;
        if !spec.access.writable() {
            if self.strict {
                return Err(OmniError::PermissionDenied(format!(
                    "register '{}' is read-only",
                    spec.name
                )));
            }
            return Ok(WriteOutcome {
                changed: false,
                events: 0,
                denied: true,
            });
        }
        let shift = u32::from(byte_offset.min(u64::from(spec.width.saturating_sub(1))) as u8) * 8;
        let bytes = size_bytes(size).min(spec.width);
        let field_mask = width_mask(bytes) << shift;
        let incoming = (value & width_mask(bytes)) << shift;
        let old = self.values[index] & width_mask(spec.width);
        let new = match spec.access {
            Access::W1c => old & !(incoming & field_mask),
            Access::W1s => old | (incoming & field_mask),
            _ => (old & !field_mask) | incoming,
        } & width_mask(spec.width);
        let changed = new != old;
        self.values[index] = new;
        let events = if changed { spec.event } else { 0 };
        self.events |= events;
        Ok(WriteOutcome {
            changed,
            events,
            denied: false,
        })
    }
}

fn size_bytes(size: MemAccessSize) -> u8 {
    match size {
        MemAccessSize::U8 => 1,
        MemAccessSize::U16 => 2,
        MemAccessSize::U32 => 4,
        MemAccessSize::U64 => 8,
        MemAccessSize::U128 => 16,
    }
}

fn width_mask(width: u8) -> u64 {
    match width {
        0 => 0,
        8.. => u64::MAX,
        bytes => (1u64 << (u32::from(bytes) * 8)) - 1,
    }
}

/// Map a `regs!` access keyword to [`Access`].
#[macro_export]
#[doc(hidden)]
macro_rules! __reg_access {
    (ro) => {
        $crate::regs::Access::Ro
    };
    (wo) => {
        $crate::regs::Access::Wo
    };
    (rw) => {
        $crate::regs::Access::Rw
    };
    (w1c) => {
        $crate::regs::Access::W1c
    };
    (w1s) => {
        $crate::regs::Access::W1s
    };
    (rc) => {
        $crate::regs::Access::Rc
    };
}

/// Declare a scalar register map.
///
/// ```ignore
/// rhetsim_component::regs! {
///     pub mod uart_regs {
///         RBR = 0x00, u8, ro, 0x00, special;
///         THR = 0x00, u8, wo, 0x00, special;
///         IER = 0x01, u8, rw, 0x00;
///     }
/// }
/// ```
#[macro_export]
macro_rules! regs {
    (
        $(#[$meta:meta])*
        $vis:vis mod $name:ident {
            $(
                $reg:ident = $offset:expr, $width:ty, $access:ident, $reset:expr $(, $flag:ident)* ;
            )+
        }
    ) => {
        $(#[$meta])*
        $vis mod $name {
            use $crate::regs::RegSpec;

            $(
                #[doc = concat!("Byte offset of `", stringify!($reg), "`.")]
                pub const $reg: u64 = $offset;
            )+

            /// Register descriptions for a [`RegisterBank`](crate::regs::RegisterBank).
            pub static REGS: &[RegSpec] = &[
                $(
                    RegSpec::new(
                        $offset,
                        stringify!($reg),
                        ::core::mem::size_of::<$width>() as u8,
                        $crate::__reg_access!($access),
                        $reset,
                    )
                    $(.$flag())*
                ),+
            ];
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    regs! {
        pub mod test_regs {
            CTRL = 0x00, u32, rw, 0x0;
            STATUS = 0x04, u32, ro, 0x60, special;
            IRQ = 0x08, u32, w1c, 0x0;
            QUEUE = 0x0c, u32, rw, 0x10, preserve;
        }
    }

    fn bank() -> RegisterBank {
        RegisterBank::new(test_regs::REGS)
    }

    #[test]
    fn reset_and_access_policies_match_the_spec() {
        let mut bank = bank();
        let status = bank.index_of(test_regs::STATUS).expect("status");
        let queue = bank.index_of(test_regs::QUEUE).expect("queue");
        assert_eq!(bank.get(status), 0x60);
        let denied = bank
            .write_at(test_regs::STATUS, MemAccessSize::U32, 0)
            .expect("ro write");
        assert!(denied.denied);
        bank.set_strict(true);
        assert!(bank
            .write_at(test_regs::STATUS, MemAccessSize::U32, 0)
            .is_err());

        bank.write_at(test_regs::CTRL, MemAccessSize::U32, 0x1234)
            .expect("ctrl write");
        assert_eq!(bank.get_at(test_regs::CTRL), Some(0x1234));
        bank.set(queue, 0x40);
        bank.reset();
        assert_eq!(bank.get_at(test_regs::CTRL), Some(0));
        assert_eq!(bank.get_at(test_regs::QUEUE), Some(0x40));
    }

    #[test]
    fn w1c_and_sub_word_writes() {
        let mut bank = bank();
        let irq = bank.index_of(test_regs::IRQ).expect("irq");
        bank.set(irq, 0xf);
        bank.write_at(test_regs::IRQ, MemAccessSize::U32, 0x5)
            .expect("clear irq bits");
        assert_eq!(bank.get_at(test_regs::IRQ), Some(0xa));

        bank.write_at(test_regs::CTRL, MemAccessSize::U8, 0x11)
            .expect("low byte");
        bank.write_at(test_regs::CTRL + 1, MemAccessSize::U8, 0x22)
            .expect("high byte");
        assert_eq!(bank.get_at(test_regs::CTRL), Some(0x2211));
        assert_eq!(
            bank.read_at(test_regs::CTRL + 1, MemAccessSize::U8)
                .expect("high byte read"),
            0x22
        );
    }

    #[test]
    fn describe_lists_the_registers() {
        let bank = bank();
        let map = bank.describe();
        assert_eq!(map.registers.len(), 4);
        assert_eq!(map.registers[0].name, "CTRL");
        assert_eq!(map.registers[1].access, Access::Ro);
        assert!(map.registers[1].special);
        assert!(map.registers[3].preserve);
    }
}
