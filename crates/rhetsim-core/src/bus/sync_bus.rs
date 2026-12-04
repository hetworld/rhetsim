//! SyncBus — 时序同步总线
//!
//! 协调混合精度仿真中不同 TimingModel 的全局时序。参与者按 UnitId 注册，
//! 运行时通过 `Unit::timing_model()` 绑定到具体 Unit；调度器按最小的
//! `next_event_ns` 推进虚拟时间。

use crate::backend::timing::TimingKind;
use crate::error::{OmniError, OmniResult};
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
    bindings: HashMap<UnitId, Arc<Mutex<Box<dyn Unit>>>>,
}

impl SyncBus {
    /// 创建指定时间量子的同步总线
    pub fn new(id: impl Into<String>, time_quantum_ns: u64) -> Self {
        Self {
            id: id.into(),
            participants: Vec::new(),
            time_quantum_ns,
            current_time_ns: 0,
            bindings: HashMap::new(),
        }
    }

    /// 注册一个同步参与者
    pub fn add_participant(&mut self, unit_id: UnitId) {
        self.participants.push(SyncParticipant { unit_id });
    }

    /// 绑定一个已注册的 Unit。未在 participants 中注册的 Unit 会被忽略。
    pub fn bind_unit(&mut self, unit: Arc<Mutex<Box<dyn Unit>>>) {
        let id = {
            let guard = unit.lock().expect("sync bus unit lock poisoned");
            guard.id().clone()
        };
        if self.participants.iter().any(|p| p.unit_id == id) {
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
        self.bindings.insert(id, unit);
    }

    /// 当前全局时间（纳秒）
    pub fn current_time_ns(&self) -> u64 {
        self.current_time_ns
    }

    /// 是否存在非 Untimed 的已绑定参与者。
    pub fn has_timed_participants(&self) -> bool {
        for unit in self.bindings.values() {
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
        for unit in self.bindings.values() {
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
    pub fn advance_to(&mut self, now_ns: u64) -> OmniResult<()> {
        for unit in self.bindings.values() {
            let mut guard = unit.lock().map_err(|_| {
                OmniError::Internal(format!("sync bus '{}': participant lock poisoned", self.id))
            })?;
            if let Some(model) = guard.timing_model() {
                model.advance(now_ns)?;
            }
        }
        self.current_time_ns = now_ns;
        Ok(())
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
}
