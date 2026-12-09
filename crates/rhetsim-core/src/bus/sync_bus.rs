//! SyncBus — 时序同步总线
//!
//! 协调混合精度仿真中不同 TimingModel 的全局时序。参与者按 UnitId 注册，
//! 运行时通过 `Unit::timing_model()` 绑定到具体 Unit；调度器按最小的
//! `next_event_ns` 推进虚拟时间。

use crate::backend::timing::TimingKind;
use crate::checker::{Checker, Violation};
use crate::error::{OmniError, OmniResult};
use crate::mem::{MemAccessKind, MemAccessSize};
use crate::time::{ClockDomain, TimelineHandle};
use crate::unit::{Unit, UnitId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// 参与全局时序同步的 Unit
pub struct SyncParticipant {
    /// 参与同步的 Unit ID
    pub unit_id: UnitId,
}

/// 时序同步总线
pub struct SyncBus {
    /// 总线 ID
    pub id: String,
    /// 参与同步的 Unit 列表
    pub participants: Vec<SyncParticipant>,
    /// 时间量子（纳秒）
    pub time_quantum_ns: u64,
    current_time_ns: u64,
    /// Deterministic participant order: insertion order of bind/add.
    order: Vec<UnitId>,
    bindings: HashMap<UnitId, Arc<Mutex<Box<dyn Unit>>>>,
    timeline: Option<TimelineHandle>,
    checker: Option<Arc<dyn Checker>>,
}

impl SyncBus {
    /// 创建指定时间量子的同步总线
    pub fn new(id: impl Into<String>, time_quantum_ns: u64) -> Self {
        Self {
            id: id.into(),
            participants: Vec::new(),
            time_quantum_ns,
            current_time_ns: 0,
            order: Vec::new(),
            bindings: HashMap::new(),
            timeline: None,
            checker: None,
        }
    }

    /// Attach a checker. Backwards time advances are recorded as
    /// `timing_backwards` violations (the advance still fails).
    pub fn set_checker(&mut self, checker: Arc<dyn Checker>) {
        self.checker = Some(checker);
    }

    /// The attached checker, if any.
    pub fn checker(&self) -> Option<&Arc<dyn Checker>> {
        self.checker.as_ref()
    }

    /// Attach a deterministic timeline. Advance events are recorded on it.
    pub fn set_timeline(&mut self, timeline: Option<TimelineHandle>) {
        self.timeline = timeline;
    }

    /// The attached timeline, if any.
    pub fn timeline(&self) -> Option<&TimelineHandle> {
        self.timeline.as_ref()
    }

    /// 注册一个同步参与者
    pub fn add_participant(&mut self, unit_id: UnitId) {
        if !self.participants.iter().any(|p| p.unit_id == unit_id) {
            self.participants.push(SyncParticipant {
                unit_id: unit_id.clone(),
            });
        }
        self.track_order(unit_id);
    }

    /// 绑定一个已注册的 Unit。未在 participants 中注册的 Unit 会被忽略。
    pub fn bind_unit(&mut self, unit: Arc<Mutex<Box<dyn Unit>>>) {
        let id = {
            let guard = unit.lock().expect("sync bus unit lock poisoned");
            guard.id().clone()
        };
        if self.participants.iter().any(|p| p.unit_id == id) {
            self.track_order(id.clone());
            self.bindings.insert(id, unit);
        }
    }

    /// 批量绑定已注册的 Unit。
    pub fn bind_units(&mut self, units: &[Arc<Mutex<Box<dyn Unit>>>]) {
        for unit in units {
            self.bind_unit(Arc::clone(unit));
        }
    }

    /// 添加并绑定一个 Unit（用于调度器自动构建时序总线）。
    pub fn add_unit(&mut self, unit: Arc<Mutex<Box<dyn Unit>>>) {
        let id = {
            let guard = unit.lock().expect("sync bus unit lock poisoned");
            guard.id().clone()
        };
        if !self.participants.iter().any(|p| p.unit_id == id) {
            self.participants.push(SyncParticipant {
                unit_id: id.clone(),
            });
        }
        self.track_order(id.clone());
        self.bindings.insert(id, unit);
    }

    fn track_order(&mut self, id: UnitId) {
        if !self.order.contains(&id) {
            self.order.push(id);
        }
    }

    /// Bound units in deterministic insertion order.
    fn ordered_bindings(&self) -> impl Iterator<Item = &Arc<Mutex<Box<dyn Unit>>>> {
        self.order.iter().filter_map(|id| self.bindings.get(id))
    }

    /// 当前全局时间（纳秒）
    pub fn current_time_ns(&self) -> u64 {
        self.current_time_ns
    }

    /// 是否存在非 Untimed 的已绑定参与者。
    pub fn has_timed_participants(&self) -> bool {
        for unit in self.ordered_bindings() {
            let Ok(mut guard) = unit.lock() else {
                continue;
            };
            if let Some(model) = guard.timing_model() {
                if model.timing_kind() != TimingKind::Untimed {
                    return true;
                }
            }
        }
        false
    }

    /// 所有参与者中最早的绝对事件时间。
    pub fn next_event_ns(&self) -> Option<u64> {
        let mut next = None;
        for unit in self.ordered_bindings() {
            let Ok(mut guard) = unit.lock() else {
                continue;
            };
            let Some(model) = guard.timing_model() else {
                continue;
            };
            if model.timing_kind() == TimingKind::Untimed {
                continue;
            }
            let Some(event) = model.next_event_ns() else {
                continue;
            };
            next = Some(next.map_or(event, |current: u64| current.min(event)));
        }
        next
    }

    /// 推进到指定时间并通知所有已绑定参与者。
    ///
    /// Time is monotonic: moving backwards is rejected. Participants are
    /// notified in deterministic insertion order.
    pub fn advance_to(&mut self, now_ns: u64) -> OmniResult<()> {
        if now_ns < self.current_time_ns {
            let detail = format!(
                "sync bus '{}': time would move backwards ({} -> {} ns)",
                self.id, self.current_time_ns, now_ns
            );
            if let Some(checker) = &self.checker {
                let _ = checker.report(Violation {
                    rule: "timing_backwards",
                    addr: now_ns,
                    size: MemAccessSize::U64,
                    kind: MemAccessKind::Write,
                    initiator: 0,
                    detail: detail.clone(),
                });
            }
            return Err(OmniError::Internal(detail));
        }
        for unit in self.ordered_bindings() {
            let mut guard = unit.lock().map_err(|_| {
                OmniError::Internal(format!("sync bus '{}': participant lock poisoned", self.id))
            })?;
            if let Some(model) = guard.timing_model() {
                model.advance(now_ns)?;
            }
        }
        self.current_time_ns = now_ns;
        if let Some(timeline) = &self.timeline {
            if let Ok(mut timeline) = timeline.lock() {
                timeline.record(
                    now_ns,
                    ClockDomain::Sim,
                    "sync.advance",
                    format!(
                        "bus={} to={} participants={}",
                        self.id,
                        now_ns,
                        self.bindings.len()
                    ),
                );
            }
        }
        Ok(())
    }

    /// Take completion/IRQ events raised by every participant.
    pub fn take_events(&mut self) -> u32 {
        let mut events = 0u32;
        for unit in self.ordered_bindings() {
            let Ok(mut guard) = unit.lock() else {
                continue;
            };
            if let Some(model) = guard.timing_model() {
                events = events.saturating_add(model.take_events());
            }
        }
        events
    }

    /// 推进一个时间量子，并通知参与者。
    pub fn tick(&mut self) -> OmniResult<u64> {
        let next = self.current_time_ns.saturating_add(self.time_quantum_ns);
        self.advance_to(next)?;
        Ok(next)
    }

    /// 按最小 next-event 推进到 `deadline_ns`，返回经过的时间。
    pub fn run_until(&mut self, deadline_ns: u64) -> OmniResult<u64> {
        if deadline_ns <= self.current_time_ns {
            return Ok(0);
        }
        let start = self.current_time_ns;
        let mut idle = 0u32;

        while self.current_time_ns < deadline_ns {
            let now = self.current_time_ns;
            let target = match self.next_event_ns() {
                Some(event) if event > now => event.min(deadline_ns),
                Some(_) => now,
                None => deadline_ns,
            };

            if target > now {
                self.advance_to(target)?;
                idle = 0;
            } else {
                // An event is due now; let participants process it in `advance`.
                self.advance_to(now)?;
                idle += 1;
                if idle > 1024 {
                    return Err(OmniError::Internal(format!(
                        "sync bus '{}': participant made no progress at {now} ns",
                        self.id
                    )));
                }
            }
        }

        Ok(deadline_ns - start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::timing::TimingModel;
    use crate::unit::UnitCaps;

    struct MockTiming {
        next: Option<u64>,
        advances: Arc<Mutex<Vec<u64>>>,
        kind: TimingKind,
    }

    impl TimingModel for MockTiming {
        fn next_event_ns(&self) -> Option<u64> {
            self.next
        }

        fn advance(&mut self, now_ns: u64) -> OmniResult<()> {
            self.advances
                .lock()
                .expect("advance log poisoned")
                .push(now_ns);
            if self.next == Some(now_ns) {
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
        fn new(id: &str, next: Option<u64>, advances: Arc<Mutex<Vec<u64>>>) -> Self {
            Self {
                id: UnitId::new(id),
                timing: MockTiming {
                    next,
                    advances,
                    kind: TimingKind::Loose,
                },
            }
        }

        fn untimed(id: &str) -> Self {
            Self {
                id: UnitId::new(id),
                timing: MockTiming {
                    next: None,
                    advances: Arc::new(Mutex::new(Vec::new())),
                    kind: TimingKind::Untimed,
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

    #[test]
    fn next_event_is_the_minimum_across_participants() {
        let mut bus = SyncBus::new("sync-test", 5);
        let log_a = Arc::new(Mutex::new(Vec::new()));
        let log_b = Arc::new(Mutex::new(Vec::new()));
        bus.add_unit(Arc::new(Mutex::new(
            Box::new(TimedUnit::new("a", Some(10), Arc::clone(&log_a))) as Box<dyn Unit>,
        )));
        bus.add_unit(Arc::new(Mutex::new(
            Box::new(TimedUnit::new("b", Some(25), Arc::clone(&log_b))) as Box<dyn Unit>,
        )));

        assert!(bus.has_timed_participants());
        assert_eq!(bus.next_event_ns(), Some(10));

        bus.advance_to(10).expect("advance to 10");
        assert_eq!(bus.next_event_ns(), Some(25));
        assert_eq!(*log_a.lock().expect("log a"), vec![10]);
        assert_eq!(*log_b.lock().expect("log b"), vec![10]);

        bus.advance_to(25).expect("advance to 25");
        assert_eq!(bus.next_event_ns(), None);
        assert_eq!(*log_a.lock().expect("log a"), vec![10, 25]);
        assert_eq!(*log_b.lock().expect("log b"), vec![10, 25]);
    }

    #[test]
    fn run_until_follows_event_times() {
        let mut bus = SyncBus::new("sync-run", 5);
        let log_a = Arc::new(Mutex::new(Vec::new()));
        let log_b = Arc::new(Mutex::new(Vec::new()));
        bus.add_unit(Arc::new(Mutex::new(
            Box::new(TimedUnit::new("a", Some(10), Arc::clone(&log_a))) as Box<dyn Unit>,
        )));
        bus.add_unit(Arc::new(Mutex::new(
            Box::new(TimedUnit::new("b", Some(25), Arc::clone(&log_b))) as Box<dyn Unit>,
        )));

        let mut times = vec![bus.current_time_ns()];
        while bus.current_time_ns() < 30 {
            let next = bus.next_event_ns().unwrap_or(30);
            bus.advance_to(next).expect("advance");
            times.push(bus.current_time_ns());
        }

        assert_eq!(times, vec![0, 10, 25, 30]);
        assert_eq!(bus.current_time_ns(), 30);
    }

    #[test]
    fn untimed_participants_do_not_drive_events() {
        let mut bus = SyncBus::new("sync-untimed", 5);
        bus.add_unit(Arc::new(Mutex::new(
            Box::new(TimedUnit::untimed("u")) as Box<dyn Unit>
        )));

        assert!(!bus.has_timed_participants());
        assert_eq!(bus.next_event_ns(), None);
    }

    #[test]
    fn tick_advances_bound_participants() {
        let mut bus = SyncBus::new("sync-tick", 7);
        let advances = Arc::new(Mutex::new(Vec::new()));
        bus.add_unit(Arc::new(Mutex::new(Box::new(TimedUnit::new(
            "tick",
            None,
            Arc::clone(&advances),
        )) as Box<dyn Unit>)));

        assert_eq!(bus.tick().expect("tick"), 7);
        assert_eq!(bus.current_time_ns(), 7);
        assert_eq!(*advances.lock().expect("advances"), vec![7]);
    }

    struct OrderTiming {
        name: &'static str,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    impl TimingModel for OrderTiming {
        fn next_event_ns(&self) -> Option<u64> {
            None
        }

        fn advance(&mut self, _now_ns: u64) -> OmniResult<()> {
            self.log.lock().expect("order log poisoned").push(self.name);
            Ok(())
        }

        fn timing_kind(&self) -> TimingKind {
            TimingKind::Loose
        }
    }

    struct OrderUnit {
        id: UnitId,
        timing: OrderTiming,
    }

    impl Unit for OrderUnit {
        fn id(&self) -> &UnitId {
            &self.id
        }

        fn kind(&self) -> &'static str {
            "order-mock"
        }

        fn caps(&self) -> UnitCaps {
            UnitCaps::TIMED
        }

        fn timing_model(&mut self) -> Option<&mut dyn TimingModel> {
            Some(&mut self.timing)
        }
    }

    fn order_unit(
        name: &'static str,
        log: Arc<Mutex<Vec<&'static str>>>,
    ) -> Arc<Mutex<Box<dyn Unit>>> {
        Arc::new(Mutex::new(Box::new(OrderUnit {
            id: UnitId::new(name),
            timing: OrderTiming { name, log },
        }) as Box<dyn Unit>))
    }

    #[test]
    fn participants_advance_in_deterministic_insertion_order() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bus = SyncBus::new("order", 1);
        bus.add_unit(order_unit("a", Arc::clone(&log)));
        bus.add_unit(order_unit("b", Arc::clone(&log)));
        bus.add_unit(order_unit("c", Arc::clone(&log)));

        bus.advance_to(1).expect("advance");
        assert_eq!(*log.lock().expect("order log"), vec!["a", "b", "c"]);
    }

    #[test]
    fn advance_rejects_backwards_time() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bus = SyncBus::new("monotonic", 1);
        bus.add_unit(order_unit("a", log));
        bus.advance_to(10).expect("forward");
        assert!(bus.advance_to(9).is_err());
        assert_eq!(bus.current_time_ns(), 10);
    }

    #[test]
    fn backwards_time_is_a_checker_violation() {
        use crate::checker::{CheckerMode, MemChecker};
        let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        let mut bus = SyncBus::new("checked", 1);
        bus.set_checker(checker.clone());
        bus.advance_to(10).expect("forward");
        assert!(bus.advance_to(9).is_err());
        let violations = checker.violations();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].rule, "timing_backwards");
        assert_eq!(violations[0].addr, 9);
    }

    #[test]
    fn advance_records_timeline_events() {
        use crate::time::Timeline;
        let timeline = Timeline::handle(0);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bus = SyncBus::new("timeline", 1);
        bus.set_timeline(Some(Arc::clone(&timeline)));
        bus.add_unit(order_unit("a", log));
        bus.advance_to(5).expect("advance 5");
        bus.advance_to(10).expect("advance 10");

        let timeline = timeline.lock().expect("timeline");
        assert_eq!(timeline.len(), 2);
        assert!(timeline.is_monotonic());
        assert!(timeline
            .events()
            .iter()
            .all(|event| event.kind == "sync.advance"));
        assert_eq!(timeline.events()[1].time_ns, 10);
    }
}
