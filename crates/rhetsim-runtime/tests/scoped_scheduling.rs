//! F1.4 — scope-gated scheduler tests.

use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::backend::timing::{TimingKind, TimingModel};
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_runtime::scheduler::{Scheduler, ScopeRunState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct CountingUnit {
    id: UnitId,
    calls: Arc<AtomicU64>,
    consumed: Arc<AtomicU64>,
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
        "counting"
    }
}

impl Unit for CountingUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "counting"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }
    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }
}

struct PeriodicModel {
    period: u64,
    next: u64,
    fired: Arc<Mutex<Vec<u64>>>,
}

impl TimingModel for PeriodicModel {
    fn next_event_ns(&self) -> Option<u64> {
        Some(self.next)
    }

    fn advance(&mut self, now_ns: u64) -> OmniResult<()> {
        while self.next <= now_ns {
            self.fired.lock().expect("fired").push(self.next);
            self.next = self.next.saturating_add(self.period);
        }
        Ok(())
    }

    fn timing_kind(&self) -> TimingKind {
        TimingKind::Loose
    }
}

struct TimedUnit {
    id: UnitId,
    model: PeriodicModel,
}

impl Unit for TimedUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "timed"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }
    fn timing_model(&mut self) -> Option<&mut dyn TimingModel> {
        Some(&mut self.model)
    }
}

fn counting(
    id: &str,
    calls: Arc<AtomicU64>,
    consumed: Arc<AtomicU64>,
) -> Arc<Mutex<Box<dyn Unit>>> {
    Arc::new(Mutex::new(Box::new(CountingUnit {
        id: UnitId::new(id),
        calls,
        consumed,
    })))
}

fn timed(id: &str, period: u64, fired: Arc<Mutex<Vec<u64>>>) -> Arc<Mutex<Box<dyn Unit>>> {
    Arc::new(Mutex::new(Box::new(TimedUnit {
        id: UnitId::new(id),
        model: PeriodicModel {
            period,
            next: period,
            fired,
        },
    })))
}

#[test]
fn multiple_sync_buses_advance_together() {
    let fired_a = Arc::new(Mutex::new(Vec::new()));
    let fired_b = Arc::new(Mutex::new(Vec::new()));
    let mut bus_a = SyncBus::new("a", 5);
    bus_a.add_participant(UnitId::new("a"));
    let mut bus_b = SyncBus::new("b", 5);
    bus_b.add_participant(UnitId::new("b"));

    let mut scheduler = Scheduler::new(5);
    scheduler.add_unit(timed("a", 10, Arc::clone(&fired_a)));
    scheduler.add_unit(timed("b", 25, Arc::clone(&fired_b)));
    scheduler.attach_sync_bus(bus_a);
    scheduler.attach_sync_bus(bus_b);

    let stats = scheduler.run(30, 5).expect("run");
    assert_eq!(stats.total_ns_elapsed, 30);
    assert_eq!(*fired_a.lock().expect("a"), vec![10, 20, 30]);
    assert_eq!(*fired_b.lock().expect("b"), vec![25]);
    assert_eq!(scheduler.sync_buses().count(), 2);
    for bus in scheduler.sync_buses() {
        assert_eq!(bus.current_time_ns(), 30);
    }
}

#[test]
fn created_scope_does_not_execute_until_started() {
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_scope(1);
    scheduler.add_unit_in_scope(
        1,
        counting("cpu0", Arc::clone(&calls), Arc::clone(&consumed)),
    );

    let stats = scheduler.run(100, 10).expect("idle run");
    assert_eq!(stats.total_ns_elapsed, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(scheduler.now_ns(), 0);

    scheduler.start_scope(1).expect("start");
    scheduler.run(100, 10).expect("running run");
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    assert_eq!(consumed.load(Ordering::SeqCst), 100);
}

#[test]
fn paused_scope_is_skipped_while_others_run() {
    let calls0 = Arc::new(AtomicU64::new(0));
    let calls1 = Arc::new(AtomicU64::new(0));
    let consumed0 = Arc::new(AtomicU64::new(0));
    let consumed1 = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_scope(0);
    scheduler.add_scope(1);
    scheduler.add_unit_in_scope(
        0,
        counting("cpu0", Arc::clone(&calls0), Arc::clone(&consumed0)),
    );
    scheduler.add_unit_in_scope(
        1,
        counting("cpu1", Arc::clone(&calls1), Arc::clone(&consumed1)),
    );
    scheduler.start_scope(0).expect("start 0");
    scheduler.start_scope(1).expect("start 1");
    scheduler.pause_scope(1).expect("pause 1");

    scheduler.run(100, 10).expect("run");
    assert_eq!(calls0.load(Ordering::SeqCst), 10);
    assert_eq!(calls1.load(Ordering::SeqCst), 0);
    assert_eq!(scheduler.now_ns(), 100);
}

#[test]
fn paused_scope_bus_remains_clocked() {
    let fired = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(5);
    scheduler.add_scope(0);
    scheduler.add_scope(1);
    scheduler.add_unit_in_scope(0, counting("cpu0", calls, consumed));
    scheduler.add_unit_in_scope(1, timed("gpu0", 10, Arc::clone(&fired)));
    scheduler.start_scope(0).expect("start 0");
    scheduler.start_scope(1).expect("start 1");
    scheduler.pause_scope(1).expect("pause 1");

    scheduler.run(30, 5).expect("run");
    assert!(!fired.lock().expect("fired").is_empty());
}

#[test]
fn all_scopes_paused_run_does_not_advance_time() {
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_scope(0);
    scheduler.add_unit_in_scope(0, counting("cpu0", calls, consumed));
    scheduler.start_scope(0).expect("start");
    scheduler.pause_scope(0).expect("pause");

    let stats = scheduler.run(100, 10).expect("paused run");
    assert_eq!(stats.total_ns_elapsed, 0);
    assert_eq!(scheduler.now_ns(), 0);
}

#[test]
fn stopped_scope_never_executes_again() {
    let calls = Arc::new(AtomicU64::new(0));
    let consumed = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_scope(0);
    scheduler.add_unit_in_scope(
        0,
        counting("cpu0", Arc::clone(&calls), Arc::clone(&consumed)),
    );
    scheduler.start_scope(0).expect("start");
    scheduler.run(20, 10).expect("first run");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    scheduler.stop_scope(0).expect("stop");
    scheduler.run(100, 10).expect("stopped run");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(scheduler.now_ns(), 20);
}

#[test]
fn quantum_accounting_with_two_scopes() {
    let calls0 = Arc::new(AtomicU64::new(0));
    let calls1 = Arc::new(AtomicU64::new(0));
    let consumed0 = Arc::new(AtomicU64::new(0));
    let consumed1 = Arc::new(AtomicU64::new(0));
    let mut scheduler = Scheduler::new(10);
    scheduler.add_scope(0);
    scheduler.add_scope(1);
    scheduler.add_unit_in_scope(
        0,
        counting("cpu0", Arc::clone(&calls0), Arc::clone(&consumed0)),
    );
    scheduler.add_unit_in_scope(
        1,
        counting("cpu1", Arc::clone(&calls1), Arc::clone(&consumed1)),
    );
    scheduler.start_scope(0).expect("start 0");
    scheduler.start_scope(1).expect("start 1");

    let stats = scheduler.run(100, 10).expect("run");
    assert_eq!(stats.total_ns_elapsed, 200);
    assert_eq!(calls0.load(Ordering::SeqCst), 10);
    assert_eq!(calls1.load(Ordering::SeqCst), 10);

    scheduler.pause_scope(1).expect("pause");
    let stats = scheduler.run(100, 10).expect("run 2");
    assert_eq!(stats.total_ns_elapsed, 100);
    assert_eq!(calls0.load(Ordering::SeqCst), 20);
    assert_eq!(calls1.load(Ordering::SeqCst), 10);
}

#[test]
fn scope_transitions_are_enforced() {
    let mut scheduler = Scheduler::new(1);
    scheduler.add_scope(3);
    assert_eq!(scheduler.scope_state(3), Some(ScopeRunState::Created));
    assert!(scheduler.pause_scope(3).is_err());
    scheduler.start_scope(3).expect("start");
    assert!(scheduler.start_scope(3).is_err());
    scheduler.pause_scope(3).expect("pause");
    scheduler.resume_scope(3).expect("resume");
    scheduler.stop_scope(3).expect("stop");
    assert!(scheduler.resume_scope(3).is_err());
}
