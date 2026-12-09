//! SRAM memory component — Vec<u8> backed, implements Unit + MemTarget.

use rhetsim_component::class::{
    BuiltMemory, ComponentCategory, ComponentClass, ComponentError, ModelDesc, ModelGuarantees,
};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::{Arc, RwLock};

pub struct Sram {
    id: UnitId,
    base: u64,
    data: RwLock<Vec<u8>>,
}

impl Sram {
    pub fn new(id: &str, size: usize) -> Self {
        Self {
            id: UnitId::new(id),
            base: 0,
            data: RwLock::new(vec![0u8; size]),
        }
    }

    pub fn with_base(id: &str, size: usize, base: u64) -> Self {
        Self {
            id: UnitId::new(id),
            base,
            data: RwLock::new(vec![0u8; size]),
        }
    }
}

impl Unit for Sram {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "rhetsim-mem-sram"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::SNAPSHOTTABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut data = self
            .data
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        data.fill(0);
        Ok(())
    }
}

impl MemTarget for Sram {
    fn target_id(&self) -> u32 {
        0
    }
    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.data.read().map(|d| d.len() as u64).unwrap_or(0)
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let data = self
            .data
            .read()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        let off = offset as usize;
        let nbytes = size as usize;
        if off + nbytes > data.len() {
            return Err(OmniError::AddressNotMapped(self.base + offset));
        }
        let val = match size {
            MemAccessSize::U8 => data[off] as u64,
            MemAccessSize::U16 => {
                let mut buf = [0u8; 2];
                buf.copy_from_slice(&data[off..off + 2]);
                u16::from_le_bytes(buf) as u64
            }
            MemAccessSize::U32 => {
                let mut buf = [0u8; 4];
                buf.copy_from_slice(&data[off..off + 4]);
                u32::from_le_bytes(buf) as u64
            }
            MemAccessSize::U64 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&data[off..off + 8]);
                u64::from_le_bytes(buf)
            }
            MemAccessSize::U128 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&data[off..off + 8]);
                u64::from_le_bytes(buf)
            }
        };
        Ok(val)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let mut data = self
            .data
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        let off = offset as usize;
        let nbytes = size as usize;
        if off + nbytes > data.len() {
            return Err(OmniError::AddressNotMapped(self.base + offset));
        }
        match size {
            MemAccessSize::U8 => data[off] = val as u8,
            MemAccessSize::U16 => data[off..off + 2].copy_from_slice(&(val as u16).to_le_bytes()),
            MemAccessSize::U32 => data[off..off + 4].copy_from_slice(&(val as u32).to_le_bytes()),
            MemAccessSize::U64 => data[off..off + 8].copy_from_slice(&val.to_le_bytes()),
            MemAccessSize::U128 => data[off..off + 8].copy_from_slice(&val.to_le_bytes()),
        }
        Ok(())
    }

    fn read_bulk(&self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        let data = self
            .data
            .read()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        let off = offset as usize;
        if off + buf.len() > data.len() {
            return Err(OmniError::AddressNotMapped(self.base + offset));
        }
        buf.copy_from_slice(&data[off..off + buf.len()]);
        Ok(())
    }

    fn write_bulk(&self, offset: u64, buf: &[u8]) -> OmniResult<()> {
        let mut data = self
            .data
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        let off = offset as usize;
        if off + buf.len() > data.len() {
            return Err(OmniError::AddressNotMapped(self.base + offset));
        }
        data[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

pub fn register() {}

/// Component configuration for SRAM.
#[derive(Debug, Clone, Default, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
#[config(validate = "validate_sram_config")]
pub struct SramConfig {
    /// Size in bytes.
    #[serde(default)]
    pub size: Option<u64>,
    /// Size in KiB; used when `size` is absent.
    #[serde(default)]
    pub size_kb: Option<u64>,
    /// Guest physical base address.
    #[serde(default)]
    pub base: Option<u64>,
}

fn validate_sram_config(config: &SramConfig) -> Result<(), String> {
    if config.size == Some(0) || config.size_kb == Some(0) {
        return Err("SRAM size must be non-zero".to_string());
    }
    Ok(())
}

/// Component class metadata and memory factory for SRAM.
pub fn sram_class() -> Result<ComponentClass, ComponentError> {
    const FIDELITIES: &[FidelityLevel] = &[FidelityLevel::Functional, FidelityLevel::Analytical];
    ComponentClass::builder("rhetsim-mem-sram", ComponentCategory::Memory)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::SNAPSHOTTABLE)
        .roles(&[rhetsim_component::ComponentRole::Memory])
        .fidelities(FIDELITIES)
        .models(&[
            ModelDesc::new("functional", FidelityLevel::Functional)
                .guarantees(ModelGuarantees::FUNCTIONAL),
            ModelDesc::new("analytical", FidelityLevel::Analytical)
                .guarantees(ModelGuarantees::ACCOUNTING),
        ])
        .config::<SramConfig>()
        .memory_factory(|ctx| {
            let config = ctx.config::<SramConfig>()?;
            let size = config
                .size
                .unwrap_or_else(|| config.size_kb.unwrap_or(64) * 1024)
                as usize;
            let base = config.base.unwrap_or(0);
            let sram = Arc::new(Sram::with_base(ctx.id.as_str(), size, base));
            let target: Arc<dyn MemTarget> = sram;
            Ok(BuiltMemory { target, host: None })
        })
        .build()
}

rhetsim_component::register_component!(sram_class, SRAM_CLASS_REGISTRATION);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sram_read_write() {
        let sram = Sram::new("test-sram", 1024);
        sram.write(0, MemAccessSize::U32, 0xCAFEBABE).unwrap();
        assert_eq!(sram.read(0, MemAccessSize::U32).unwrap(), 0xCAFEBABE);
    }

    #[test]
    fn test_sram_bulk() {
        let sram = Sram::new("test-sram", 1024);
        let src = b"SRAM test";
        sram.write_bulk(0, src).unwrap();
        let mut dst = vec![0u8; src.len()];
        sram.read_bulk(0, &mut dst).unwrap();
        assert_eq!(&dst, src);
    }
}
