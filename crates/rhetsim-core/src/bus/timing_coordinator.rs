//! Timing coordinator for drivers that own typed devices.
//!
//! The Scheduler drives `TimingModel`s through `SyncBus` when it owns the
//! units. The boot loop owns concrete device handles instead, so it registers
//! them here through [`SharedTimingModel`]; each device is wrapped in a
//! [`TimingBridge`] unit and bound to a private `SyncBus`. Time therefore
//! advances with the same semantics (deterministic order, due-event handling)
//! without a second timing implementation.

use crate::backend::timing::{TimingKind, TimingModel};
use crate::bus::sync_bus::SyncBus;
use crate::error::{OmniError, OmniResult};
use crate::unit::{Unit, UnitCaps, UnitId};
use std::sync::{Arc, Mutex};

/// Shared, interior-mutable timing contract for a driver-owned device.
pub trait SharedTimingModel: Send + Sync {
    /// Absolute time of the next event, if any.
    fn next_event_ns(&self) -> Option<u64>;
    /// Advance the device to `now_ns`.
    fn advance_ns(&self, now_ns: u64) -> OmniResult<()>;
    /// Timing precision of the device.
    fn timing_kind(&self) -> TimingKind;
    /// Take the events raised since the last call.
    fn take_events(&self) -> u32;
}

/// `Unit`/`TimingModel` adapter that binds a [`SharedTimingModel`] to a bus.
pub struct TimingBridge {
    id: UnitId,
    kind: &'static str,
    model: Arc<dyn SharedTimingModel>,
}

impl TimingBridge {
    /// Wrap a shared timing model as a unit.
    pub fn new(id: UnitId, kind: &'static str, model: Arc<dyn SharedTimingModel>) -> Self {
        Self { id, kind, model }
    }
}

impl Unit for TimingBridge {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        self.kind
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::TIMED
    }

    fn timing_model(&mut self) -> Option<&mut dyn TimingModel> {
        Some(self)
    }
}

impl TimingModel for TimingBridge {
    fn next_event_ns(&self) -> Option<u64> {
        self.model.next_event_ns()
    }

    fn advance(&mut self, now_ns: u64) -> OmniResult<()> {
        self.model.advance_ns(now_ns)
    }

    fn timing_kind(&self) -> TimingKind {
        self.model.timing_kind()
    }

    fn take_events(&mut self) -> u32 {
        self.model.take_events()
    }
}

/// Result of advancing the coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingAdvance {
    /// Coordinator time before the advance.
    pub from_ns: u64,
    /// Coordinator time after the advance.
    pub to_ns: u64,
    /// Completion/IRQ events raised during the advance.
    pub events: u32,
}

/// Framework timing driver for a boot loop that owns typed devices.
pub struct TimingCoordinator {
    bus: Mutex<SyncBus>,
}

impl TimingCoordinator {
    /// Create an empty coordinator.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            bus: Mutex::new(SyncBus::new(id, 1)),
        }
    }

    fn lock(&self) -> OmniResult<std::sync::MutexGuard<'_, SyncBus>> {
        self.bus
            .lock()
            .map_err(|_| OmniError::Internal("timing coordinator lock poisoned".to_string()))
    }

    /// Register a shared device model.
    pub fn add_model(
        &self,
        id: UnitId,
        kind: &'static str,
        model: Arc<dyn SharedTimingModel>,
    ) -> OmniResult<()> {
        let bridge: Box<dyn Unit> = Box::new(TimingBridge::new(id, kind, model));
        self.lock()?.add_unit(Arc::new(Mutex::new(bridge)));
        Ok(())
    }

    /// Current coordinator time in nanoseconds.
    pub fn now_ns(&self) -> u64 {
        self.lock().map(|bus| bus.current_time_ns()).unwrap_or(0)
    }

    /// Earliest pending event across all registered devices.
    pub fn next_event_ns(&self) -> Option<u64> {
        self.lock().ok().and_then(|bus| bus.next_event_ns())
    }

    /// Advance to an absolute nanosecond time and collect raised events.
    pub fn advance_to(&self, now_ns: u64) -> OmniResult<TimingAdvance> {
        let mut bus = self.lock()?;
        let from_ns = bus.current_time_ns();
        bus.advance_to(now_ns)?;
        let events = bus.take_events();
        Ok(TimingAdvance {
            from_ns,
            to_ns: now_ns,
            events,
        })
    }

    /// Advance to an absolute CLINT-tick time.
    pub fn advance_ticks(&self, ticks: u64, ns_per_tick: u64) -> OmniResult<TimingAdvance> {
        self.advance_to(ticks.saturating_mul(ns_per_tick))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    struct MockTiming {
        deadline_ns: AtomicU64,
        events: AtomicU32,
        advanced_to: AtomicU64,
    }

    impl MockTiming {
        fn new(deadline_ns: u64) -> Arc<Self> {
            Arc::new(Self {
                deadline_ns: AtomicU64::new(deadline_ns),
                events: AtomicU32::new(0),
                advanced_to: AtomicU64::new(0),
            })
        }
    }

    impl SharedTimingModel for MockTiming {
        fn next_event_ns(&self) -> Option<u64> {
            let deadline = self.deadline_ns.load(Ordering::SeqCst);
            (deadline > 0).then_some(deadline)
        }

        fn advance_ns(&self, now_ns: u64) -> OmniResult<()> {
            self.advanced_to.store(now_ns, Ordering::SeqCst);
            let deadline = self.deadline_ns.load(Ordering::SeqCst);
            if deadline > 0 && now_ns >= deadline {
                self.deadline_ns.store(0, Ordering::SeqCst);
                self.events.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        fn timing_kind(&self) -> TimingKind {
            TimingKind::Loose
        }

        fn take_events(&self) -> u32 {
            self.events.swap(0, Ordering::SeqCst)
        }
    }

    #[test]
    fn coordinator_advances_to_the_earliest_event_and_counts_events() {
        let coordinator = TimingCoordinator::new("test");
        let first = MockTiming::new(100);
        let second = MockTiming::new(250);
        coordinator
            .add_model(UnitId::new("first"), "mock", first.clone())
            .expect("add first");
        coordinator
            .add_model(UnitId::new("second"), "mock", second.clone())
            .expect("add second");
        assert_eq!(coordinator.next_event_ns(), Some(100));
        let advance = coordinator.advance_to(100).expect("advance");
        assert_eq!(advance.events, 1);
        assert_eq!(first.advanced_to.load(Ordering::SeqCst), 100);
        assert_eq!(first.take_events(), 0, "event was taken by the bus");
        assert_eq!(coordinator.next_event_ns(), Some(250));
        let advance = coordinator.advance_ticks(3, 100).expect("advance ticks");
        assert_eq!(advance.to_ns, 300);
        assert_eq!(advance.events, 1);
        assert_eq!(second.advanced_to.load(Ordering::SeqCst), 300);
        assert_eq!(coordinator.next_event_ns(), None);
    }

    #[test]
    fn coordinator_rejects_time_going_backwards() {
        let coordinator = TimingCoordinator::new("test");
        coordinator
            .add_model(UnitId::new("first"), "mock", MockTiming::new(100))
            .expect("add");
        coordinator.advance_to(200).expect("advance");
        assert!(coordinator.advance_to(150).is_err());
    }
}
