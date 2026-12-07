//! MemTarget adapter for a unit held by the unit registry.

use crate::error::{OmniError, OmniResult};
use crate::mem::{AtomicOp, MemAccessSize, MemTarget};
use crate::unit::Unit;
use std::sync::{Arc, Mutex};

/// A `MemTarget` view over an addressable unit.
///
/// The registry owns the unit; this handle shares the same `Arc`, so bus
/// accesses are forwarded to the component's `MemTarget` implementation.
pub struct UnitMemTarget {
    unit: Arc<Mutex<Box<dyn Unit>>>,
}

impl UnitMemTarget {
    /// Wrap a registered unit.
    pub fn new(unit: Arc<Mutex<Box<dyn Unit>>>) -> Self {
        Self { unit }
    }

    fn with_target<R>(&self, f: impl FnOnce(&dyn MemTarget) -> R) -> OmniResult<R> {
        let guard = self
            .unit
            .lock()
            .map_err(|_| OmniError::Internal("unit registry mutex poisoned".into()))?;
        let target = guard.as_mem_target().ok_or_else(|| {
            OmniError::Internal(format!("unit '{}' is not addressable", guard.id()))
        })?;
        Ok(f(target))
    }
}

impl MemTarget for UnitMemTarget {
    fn target_id(&self) -> u32 {
        self.with_target(|target| target.target_id()).unwrap_or(0)
    }

    fn base(&self) -> u64 {
        self.with_target(|target| target.base()).unwrap_or(0)
    }

    fn size(&self) -> u64 {
        self.with_target(|target| target.size()).unwrap_or(0)
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.with_target(|target| target.read(offset, size))?
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        self.with_target(|target| target.write(offset, size, value))?
    }

    fn atomic_load(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_load(offset, size))?
    }

    fn atomic_rmw(
        &self,
        offset: u64,
        size: MemAccessSize,
        op: AtomicOp,
        src: u64,
    ) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_rmw(offset, size, op, src))?
    }

    fn atomic_cas(
        &self,
        offset: u64,
        size: MemAccessSize,
        expected: u64,
        new: u64,
    ) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_cas(offset, size, expected, new))?
    }

    fn read_bulk(&self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        self.with_target(|target| target.read_bulk(offset, buf))?
    }

    fn write_bulk(&self, offset: u64, buf: &[u8]) -> OmniResult<()> {
        self.with_target(|target| target.write_bulk(offset, buf))?
    }
}
