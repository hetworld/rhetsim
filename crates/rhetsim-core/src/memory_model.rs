//! Memory-consistency model and fence primitives.
//!
//! This is a bus/device-level contract, not a full CPU microarchitecture
//! model. It defines the ordering assumptions that DMA, IRQ and accelerator
//! paths must preserve and provides a small store-buffer model for litmus
//! tests.

/// CPU memory-consistency model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryModel {
    /// x86 TSO: load-load, load-store and store-store are ordered; store-load
    /// may reorder.
    #[default]
    Tso,
    /// RISC-V RVWMO: weak ordering; fences establish order.
    Rvwmo,
}

impl MemoryModel {
    /// Stable name used in manifests and reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tso => "tso",
            Self::Rvwmo => "rvwmo",
        }
    }
}

/// Fence class between two access groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceKind {
    /// Loads before later loads.
    LoadLoad,
    /// Loads before later stores.
    LoadStore,
    /// Stores before later loads.
    StoreLoad,
    /// Stores before later stores.
    StoreStore,
    /// All prior accesses before all later accesses.
    Full,
}

impl FenceKind {
    /// Stable name used in reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::LoadLoad => "load_load",
            Self::LoadStore => "load_store",
            Self::StoreLoad => "store_load",
            Self::StoreStore => "store_store",
            Self::Full => "full",
        }
    }

    /// Whether this fence orders stores before later stores.
    pub fn orders_stores(self) -> bool {
        matches!(self, Self::StoreStore | Self::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Shared {
        cells: Mutex<Vec<u64>>,
        log: Mutex<Vec<(usize, u64)>>,
    }

    impl Shared {
        fn write(&self, index: usize, value: u64) {
            let mut cells = self.cells.lock().expect("shared cells");
            if cells.len() <= index {
                cells.resize(index + 1, 0);
            }
            cells[index] = value;
            self.log.lock().expect("shared log").push((index, value));
        }

        fn read(&self, index: usize) -> u64 {
            self.cells
                .lock()
                .expect("shared cells")
                .get(index)
                .copied()
                .unwrap_or(0)
        }

        fn log(&self) -> Vec<(usize, u64)> {
            self.log.lock().expect("shared log").clone()
        }
    }

    /// Minimal per-hart store buffer used to demonstrate store-store ordering.
    struct StoreBuffer {
        model: MemoryModel,
        pending: Mutex<Vec<(usize, u64)>>,
    }

    impl StoreBuffer {
        fn new(model: MemoryModel) -> Self {
            Self {
                model,
                pending: Mutex::new(Vec::new()),
            }
        }

        fn store(&self, shared: &Shared, index: usize, value: u64) {
            match self.model {
                MemoryModel::Tso => shared.write(index, value),
                MemoryModel::Rvwmo => self
                    .pending
                    .lock()
                    .expect("store buffer")
                    .push((index, value)),
            }
        }

        fn fence(&self, kind: FenceKind, shared: &Shared) {
            if kind.orders_stores() {
                self.flush_in_order(shared);
            }
        }

        fn flush_in_order(&self, shared: &Shared) {
            let pending: Vec<_> = self
                .pending
                .lock()
                .expect("store buffer")
                .drain(..)
                .collect();
            for (index, value) in pending {
                shared.write(index, value);
            }
        }

        /// Test-only drain that models independent store-buffer draining on a
        /// weakly ordered machine.
        fn flush_reverse(&self, shared: &Shared) {
            let pending: Vec<_> = self
                .pending
                .lock()
                .expect("store buffer")
                .drain(..)
                .collect();
            for (index, value) in pending.into_iter().rev() {
                shared.write(index, value);
            }
        }
    }

    #[test]
    fn tso_preserves_store_store_order() {
        let shared = Shared::default();
        let hart = StoreBuffer::new(MemoryModel::Tso);
        hart.store(&shared, 0, 1);
        hart.store(&shared, 1, 2);
        assert_eq!(shared.log(), vec![(0, 1), (1, 2)]);
        assert_eq!(shared.read(0), 1);
        assert_eq!(shared.read(1), 2);
    }

    #[test]
    fn rvwmo_allows_store_store_reorder_without_fence() {
        let shared = Shared::default();
        let hart = StoreBuffer::new(MemoryModel::Rvwmo);
        hart.store(&shared, 0, 1);
        hart.store(&shared, 1, 2);
        hart.flush_reverse(&shared);
        assert_eq!(shared.log(), vec![(1, 2), (0, 1)]);
    }

    #[test]
    fn rvwmo_store_store_fence_preserves_order() {
        let shared = Shared::default();
        let hart = StoreBuffer::new(MemoryModel::Rvwmo);
        hart.store(&shared, 0, 1);
        hart.store(&shared, 1, 2);
        hart.fence(FenceKind::StoreStore, &shared);
        assert_eq!(shared.log(), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn load_fence_does_not_drain_the_store_buffer() {
        let shared = Shared::default();
        let hart = StoreBuffer::new(MemoryModel::Rvwmo);
        hart.store(&shared, 0, 7);
        hart.fence(FenceKind::LoadLoad, &shared);
        assert!(shared.log().is_empty());
        hart.fence(FenceKind::Full, &shared);
        assert_eq!(shared.log(), vec![(0, 7)]);
    }
}
