//! DMA client handle for component authors.
//!
//! Wraps the unit's initiator memory bus so components do not reach into
//! `RealizeCtx` directly and DMA accesses carry the correct initiator id
//! (IOMMU/checker visibility).

use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::MemAccessSize;
use rhetsim_core::unit::RealizeCtx;
use std::sync::Arc;

/// Bounded DMA access to the component's memory bus.
#[derive(Clone)]
pub struct DmaClient {
    bus: Arc<MemBus>,
    initiator: u32,
}

impl DmaClient {
    /// Build a client for one initiator.
    pub fn new(bus: Arc<MemBus>, initiator: u32) -> Self {
        Self { bus, initiator }
    }

    /// Build a client from a realize context, when the unit has a bus.
    pub fn from_ctx(ctx: &RealizeCtx<'_>, initiator: u32) -> Option<Self> {
        ctx.mem_bus.clone().map(|bus| Self::new(bus, initiator))
    }

    /// Initiator id used for accesses.
    pub fn initiator(&self) -> u32 {
        self.initiator
    }

    /// Read `len` bytes.
    pub fn read_bytes(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        self.bus.read_bytes(addr, len, self.initiator)
    }

    /// Write `data` bytes.
    pub fn write_bytes(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
        self.bus.write_bytes(addr, data, self.initiator)
    }

    /// Read one little-endian u32.
    pub fn read_u32(&self, addr: u64) -> OmniResult<u32> {
        self.bus
            .read(addr, MemAccessSize::U32, self.initiator)
            .map(|value| value as u32)
    }

    /// Write one little-endian u32.
    pub fn write_u32(&self, addr: u64, value: u32) -> OmniResult<()> {
        self.bus
            .write(addr, MemAccessSize::U32, u64::from(value), self.initiator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::mem::{MemAttrs, MemTarget};

    struct Ram {
        data: std::sync::RwLock<Vec<u8>>,
    }

    impl MemTarget for Ram {
        fn target_id(&self) -> u32 {
            1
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
            let bytes = size as usize;
            let mut value = 0u64;
            for index in 0..bytes {
                value |= u64::from(data[start + index]) << (index * 8);
            }
            Ok(value)
        }
        fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
            let mut data = self.data.write().expect("ram");
            let start = offset as usize;
            for index in 0..size as usize {
                data[start + index] = (value >> (index * 8)) as u8;
            }
            Ok(())
        }
    }

    #[test]
    fn dma_round_trips_through_the_bus() {
        let mut bus = MemBus::new("dma");
        let ram = Arc::new(Ram {
            data: std::sync::RwLock::new(vec![0u8; 0x100]),
        });
        bus.map(ram, 0x1000, MemAttrs::rw(), None).expect("map");
        let bus = Arc::new(bus);
        let dma = DmaClient::new(Arc::clone(&bus), 5);
        dma.write_bytes(0x1000, &[1, 2, 3, 4]).expect("write");
        assert_eq!(dma.read_bytes(0x1000, 4).expect("read"), vec![1, 2, 3, 4]);
        dma.write_u32(0x1004, 0x1234_5678).expect("u32");
        assert_eq!(dma.read_u32(0x1004).expect("u32 read"), 0x1234_5678);
        assert_eq!(
            bus.read(0x1004, MemAccessSize::U32, 5).expect("bus read"),
            0x1234_5678
        );
    }

    #[test]
    fn from_ctx_requires_a_bus() {
        let mut router = rhetsim_core::bus::irq_bus::IrqRouter::new();
        let registry = rhetsim_core::registry::UnitRegistry::new();
        let ctx = RealizeCtx {
            mem_space: None,
            mem_bus: None,
            dma_ports: None,
            irq_router: &mut router,
            registry: &registry,
        };
        assert!(DmaClient::from_ctx(&ctx, 0).is_none());
    }
}
