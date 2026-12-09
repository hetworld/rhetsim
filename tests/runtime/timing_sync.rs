//! B3: SyncBus wiring and the scheduler's event-driven mode.
//!
//! Two timed components with events at 10 ns and 25 ns must advance in
//! deterministic order; untimed units keep their quantum-sized execution.

use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::backend::timing::{TimingKind, TimingModel};
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::time::{ClockDomain, Timeline};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_runtime::Scheduler;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct MockTiming {
    next: Option<u64>,
    fired: Arc<Mutex<Vec<u64>>>,
    kind: TimingKind,
}

impl TimingModel for MockTiming {
    fn next_event_ns(&self) -> Option<u64> {
        self.next
    }

    fn advance(&mut self, now_ns: u64) -> OmniResult<()> {
        if self.next == Some(now_ns) {
            self.fired.lock().expect("event log").push(now_ns);
            self.next = None;
        }
        Ok(())
    }

    fn timing_kind(&self) -> TimingKind {
        self.kind
    }
}

struct TimedUnit {
    id: UnitId,
    timing: MockTiming,
}

impl TimedUnit {
    fn new(id: &str, next: u64, fired: Arc<Mutex<Vec<u64>>>) -> Self {
        Self {
            id: UnitId::new(id),
            timing: MockTiming {
                next: Some(next),
                fired,
                kind: TimingKind::Loose,
            },
        }
    }
}

impl Unit for TimedUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "timed-mock"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::TIMED
    }

    fn timing_model(&mut self) -> Option<&mut dyn TimingModel> {
        Some(&mut self.timing)
    }
}

struct CountingUnit {
    id: UnitId,
    calls: Arc<AtomicU64>,
    consumed: Arc<AtomicU64>,
}

impl Unit for CountingUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "counting-mock"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }

    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }
}

impl ExecutionBackend for CountingUnit {
    fn exec(&mut self, budget_ns: u64) -> OmniResult<u64> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.consumed.fetch_add(budget_ns, Ordering::SeqCst);
        Ok(budget_ns)
    }

    fn reset(&mut self) -> OmniResult<()> {
        Ok(())
    }

    fn save_state(&self) -> OmniResult<Vec<u8>> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _data: &[u8]) -> OmniResult<()> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "counting-mock"
    }
}

fn unit(unit: impl Unit + 'static) -> Arc<Mutex<Box<dyn Unit>>> {
    Arc::new(Mutex::new(Box::new(unit)))
}

#[test]
fn scheduler_follows_minimum_next_event() {
    let fired_a = Arc::new(Mutex::new(Vec::new()));
    let fired_b = Arc::new(Mutex::new(Vec::new()));

    let mut scheduler = Scheduler::new(5);
    scheduler.add_unit(unit(TimedUnit::new("a", 10, Arc::clone(&fired_a))));
    scheduler.add_unit(unit(TimedUnit::new("b", 25, Arc::clone(&fired_b))));

    let stats = scheduler.run(30, 5).expect("event-driven run");

    assert_eq!(stats.total_ns_elapsed, 30);
    assert_eq!(*fired_a.lock().expect("a events"), vec![10]);
    assert_eq!(*fired_b.lock().expect("b events"), vec![25]);
}

#[test]
fn explicit_sync_bus_binds_and_advances_participants() {
    let fired_a = Arc::new(Mutex::new(Vec::new()));
    let fired_b = Arc::new(Mutex::new(Vec::new()));

    let mut bus = SyncBus::new("sync0", 5);
    bus.add_participant(UnitId::new("a"));
    bus.add_participant(UnitId::new("b"));

    let mut scheduler = Scheduler::new(5);
    scheduler.add_unit(unit(TimedUnit::new("a", 10, Arc::clone(&fired_a))));
    scheduler.add_unit(unit(TimedUnit::new("b", 25, Arc::clone(&fired_b))));
    scheduler.attach_sync_bus(bus);

    let stats = scheduler.run(30, 5).expect("sync bus run");

    assert_eq!(stats.total_ns_elapsed, 30);
    assert_eq!(
        scheduler
            .sync_bus()
            .expect("attached bus")
            .current_time_ns(),
        30
    );
    assert_eq!(*fired_a.lock().expect("a events"), vec![10]);
    assert_eq!(*fired_b.lock().expect("b events"), vec![25]);
}

#[test]
fn untimed_units_keep_quantum_execution() {
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_unit(unit(CountingUnit {
        id: UnitId::new("cpu0"),
        calls: Arc::clone(&calls),
        consumed: Arc::clone(&consumed),
    }));

    let stats = scheduler.run(100, 10).expect("quantum run");

    assert_eq!(stats.total_ns_elapsed, 100);
    assert_eq!(stats.quanta_executed, 10);
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    assert_eq!(consumed.load(Ordering::SeqCst), 100);
}

#[test]
fn mixed_timed_and_untimed_units_advance_together() {
    let fired = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));

    let mut scheduler = Scheduler::new(5);
    scheduler.add_unit(unit(TimedUnit::new("gpu0", 10, Arc::clone(&fired))));
    scheduler.add_unit(unit(CountingUnit {
        id: UnitId::new("cpu0"),
        calls: Arc::clone(&calls),
        consumed: Arc::clone(&consumed),
    }));

    let stats = scheduler.run(30, 5).expect("mixed run");

    assert_eq!(stats.total_ns_elapsed, 30);
    assert_eq!(*fired.lock().expect("gpu events"), vec![10]);
    assert_eq!(consumed.load(Ordering::SeqCst), 30);
    assert_eq!(calls.load(Ordering::SeqCst), 6);
}

#[test]
fn scheduler_timeline_is_deterministic() {
    let run = || {
        let fired_a = Arc::new(Mutex::new(Vec::new()));
        let fired_b = Arc::new(Mutex::new(Vec::new()));
        let timeline = Timeline::handle(0);
        let mut scheduler = Scheduler::new(5);
        scheduler.attach_timeline(Arc::clone(&timeline));
        scheduler.add_unit(unit(TimedUnit::new("a", 10, Arc::clone(&fired_a))));
        scheduler.add_unit(unit(TimedUnit::new("b", 25, Arc::clone(&fired_b))));

        let stats = scheduler.run(30, 5).expect("timed run");
        assert_eq!(stats.total_ns_elapsed, 30);
        assert_eq!(scheduler.now_ns(), 30);

        let log = timeline.lock().expect("timeline");
        assert!(log.is_monotonic(), "timeline moved backwards");
        assert!(log.domain_monotonic(ClockDomain::Sim));
        log.to_jsonl()
    };

    assert_eq!(run(), run(), "same input must replay the same timeline");
}

#[test]
fn kvm_budget_exec_and_devices_replay_deterministically() {
    // KVM's `exec` reports the scheduler's budget instead of host wall time;
    // this is the same contract, so KVM plus a timed device must replay to the
    // same canonical digest.
    let run = || {
        let fired = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicU64::new(0));
        let consumed = Arc::new(AtomicU64::new(0));
        let timeline = Timeline::handle(0);
        let mut scheduler = Scheduler::new(5);
        scheduler.attach_timeline(Arc::clone(&timeline));
        scheduler.add_unit(unit(CountingUnit {
            id: UnitId::new("cpu0"),
            calls,
            consumed,
        }));
        scheduler.add_unit(unit(TimedUnit::new("npu0", 10, Arc::clone(&fired))));

        scheduler.run(30, 5).expect("mixed run");
        let log = timeline.lock().expect("timeline");
        assert!(log.is_monotonic());
        assert_eq!(*fired.lock().expect("npu events"), vec![10]);
        log.to_jsonl()
    };

    assert_eq!(run(), run(), "KVM-like replay must be deterministic");
}

#[test]
fn scheduler_quantum_advances_unified_time() {
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let timeline = Timeline::handle(0);
    let mut scheduler = Scheduler::new(10);
    scheduler.attach_timeline(Arc::clone(&timeline));
    scheduler.add_unit(unit(CountingUnit {
        id: UnitId::new("cpu0"),
        calls: Arc::clone(&calls),
        consumed: Arc::clone(&consumed),
    }));

    let stats = scheduler.run(100, 10).expect("quantum run");

    assert_eq!(stats.total_ns_elapsed, 100);
    assert_eq!(scheduler.now_ns(), 100);
    let log = timeline.lock().expect("timeline");
    assert!(log.is_monotonic());
    assert_eq!(
        log.events().first().map(|event| event.kind.as_str()),
        Some("scheduler.start")
    );
    assert_eq!(
        log.events().last().map(|event| event.kind.as_str()),
        Some("scheduler.stop")
    );
    assert_eq!(
        log.events()
            .iter()
            .filter(|event| event.kind == "scheduler.quantum")
            .count(),
        10
    );
}
