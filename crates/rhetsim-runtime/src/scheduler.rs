//! Scheduler — round-robin execution driver for all executable Units,
//! with an event-driven mode for timed participants.

use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::time::{ClockDomain, TimelineHandle};
use rhetsim_core::unit::Unit;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerState {
    Idle,
    Running,
    Paused,
    Terminated,
}

#[derive(Debug, Clone, Default)]
pub struct SchedulerStats {
    pub total_ns_elapsed: u64,
    pub quanta_executed: u64,
    pub units_count: usize,
}

pub struct Scheduler {
    units: Vec<Arc<Mutex<Box<dyn Unit>>>>,
    state: SchedulerState,
    quantum_ns: u64,
    now_ns: u64,
    sync_bus: Option<SyncBus>,
    timeline: Option<TimelineHandle>,
}

impl Scheduler {
    pub fn new(quantum_ns: u64) -> Self {
        Self {
            units: Vec::new(),
            state: SchedulerState::Idle,
            quantum_ns,
            now_ns: 0,
            sync_bus: None,
            timeline: None,
        }
    }

    pub fn add_unit(&mut self, unit: Arc<Mutex<Box<dyn Unit>>>) {
        self.units.push(unit);
    }

    /// Attach a SyncBus. Participants are bound to matching units by id.
    pub fn attach_sync_bus(&mut self, mut bus: SyncBus) {
        bus.bind_units(&self.units);
        bus.set_timeline(self.timeline.clone());
        self.sync_bus = Some(bus);
    }

    /// Attach a deterministic timeline. It is shared with the SyncBus.
    pub fn attach_timeline(&mut self, timeline: TimelineHandle) {
        self.timeline = Some(timeline.clone());
        if let Some(bus) = &mut self.sync_bus {
            bus.set_timeline(Some(timeline));
        }
    }

    /// The attached timeline, if any.
    pub fn timeline(&self) -> Option<&TimelineHandle> {
        self.timeline.as_ref()
    }

    /// Current simulation time in nanoseconds.
    pub fn now_ns(&self) -> u64 {
        self.now_ns
    }

    /// Set the starting simulation time. Used when a scheduler is recreated
    /// across a reboot so the unified clock stays monotonic.
    pub fn set_now_ns(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    /// The attached SyncBus, if any.
    pub fn sync_bus(&self) -> Option<&SyncBus> {
        self.sync_bus.as_ref()
    }

    pub fn state(&self) -> SchedulerState {
        self.state
    }

    pub fn units_count(&self) -> usize {
        self.units.len()
    }

    /// Execute one quantum: drive every executable unit's backend for up to `quantum_ns`.
    pub fn run_quantum(&mut self, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        self.state = SchedulerState::Running;
        let mut stats = SchedulerStats {
            units_count: self.units.len(),
            ..Default::default()
        };

        for unit_arc in &self.units {
            let mut unit = unit_arc
                .lock()
                .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
            if let Some(backend) = unit.execution_backend() {
                let consumed = backend.exec(quantum_ns)?;
                stats.total_ns_elapsed += consumed;
            }
        }

        stats.quanta_executed = 1;
        self.now_ns = self.now_ns.saturating_add(quantum_ns);
        self.record(
            "scheduler.quantum",
            format!(
                "budget={} consumed={} now={}",
                quantum_ns, stats.total_ns_elapsed, self.now_ns
            ),
        );
        Ok(stats)
    }

    /// Run the simulation for `total_ns`.
    ///
    /// If any unit exposes a non-Untimed `TimingModel`, or an attached SyncBus
    /// has timed participants, the scheduler advances by the minimum next-event
    /// time. Otherwise it keeps the existing quantum loop. Both modes record
    /// start/stop (and per-step) events when a timeline is attached.
    pub fn run(&mut self, total_ns: u64, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        let bus_timed = self
            .sync_bus
            .as_ref()
            .map(SyncBus::has_timed_participants)
            .unwrap_or(false);
        let timed = bus_timed || self.has_timed_units()?;
        let mode = if timed { "event" } else { "quantum" };
        self.record(
            "scheduler.start",
            format!(
                "mode={} total_ns={} quantum_ns={} units={} now={}",
                mode,
                total_ns,
                quantum_ns,
                self.units.len(),
                self.now_ns
            ),
        );

        let result = if timed {
            self.ensure_sync_bus(quantum_ns)
                .and_then(|()| self.run_event_driven(total_ns, quantum_ns))
        } else {
            self.run_quantum_loop(total_ns, quantum_ns)
        };

        match &result {
            Ok(stats) => self.record(
                "scheduler.stop",
                format!(
                    "mode={} elapsed={} quanta={} now={}",
                    mode, stats.total_ns_elapsed, stats.quanta_executed, self.now_ns
                ),
            ),
            Err(error) => self.record("scheduler.error", format!("mode={mode} error={error}")),
        }
        result
    }

    /// Run using the default quantum configured at construction.
    pub fn run_default(&mut self, total_ns: u64) -> OmniResult<SchedulerStats> {
        self.run(total_ns, self.quantum_ns)
    }

    pub fn pause(&mut self) {
        self.state = SchedulerState::Paused;
    }

    pub fn stop(&mut self) {
        self.state = SchedulerState::Terminated;
    }

    fn has_timed_units(&mut self) -> OmniResult<bool> {
        for unit_arc in &self.units {
            let mut unit = unit_arc
                .lock()
                .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
            if let Some(model) = unit.timing_model() {
                if model.timing_kind() != TimingKind::Untimed {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn ensure_sync_bus(&mut self, quantum_ns: u64) -> OmniResult<()> {
        let already_timed = self
            .sync_bus
            .as_ref()
            .map(SyncBus::has_timed_participants)
            .unwrap_or(false);
        if already_timed {
            return Ok(());
        }

        let mut bus = self
            .sync_bus
            .take()
            .unwrap_or_else(|| SyncBus::new("scheduler-sync", quantum_ns));
        for unit_arc in &self.units {
            let timed = {
                let mut unit = unit_arc
                    .lock()
                    .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
                unit.timing_model()
                    .map(|model| model.timing_kind() != TimingKind::Untimed)
                    .unwrap_or(false)
            };
            if timed {
                bus.add_unit(Arc::clone(unit_arc));
            } else {
                bus.bind_unit(Arc::clone(unit_arc));
            }
        }
        bus.set_timeline(self.timeline.clone());
        self.sync_bus = Some(bus);
        Ok(())
    }

    /// Record a scheduler event on the attached timeline at the current time.
    fn record(&self, kind: &str, detail: String) {
        if let Some(timeline) = &self.timeline {
            if let Ok(mut timeline) = timeline.lock() {
                timeline.record(self.now_ns, ClockDomain::Sim, kind, detail);
            }
        }
    }

    fn run_event_driven(&mut self, total_ns: u64, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        if self.state == SchedulerState::Terminated {
            return Ok(SchedulerStats {
                total_ns_elapsed: 0,
                quanta_executed: 0,
                units_count: self.units.len(),
            });
        }
        self.state = SchedulerState::Running;
        let start = self.now_ns.max(
            self.sync_bus
                .as_ref()
                .map(SyncBus::current_time_ns)
                .unwrap_or(0),
        );
        let deadline = start.saturating_add(total_ns);
        let units = &self.units;
        let Some(bus) = self.sync_bus.as_mut() else {
            self.state = SchedulerState::Idle;
            return Ok(SchedulerStats {
                total_ns_elapsed: 0,
                quanta_executed: 0,
                units_count: self.units.len(),
            });
        };
        if bus.current_time_ns() < start {
            bus.advance_to(start)?;
            self.now_ns = start;
        }

        // Clone the handle so per-step recording does not borrow all of `self`
        // while the SyncBus field is mutably borrowed.
        let timeline = self.timeline.clone();
        let record = move |time_ns: u64, kind: &str, detail: String| {
            if let Some(timeline) = &timeline {
                if let Ok(mut timeline) = timeline.lock() {
                    timeline.record(time_ns, ClockDomain::Sim, kind, detail);
                }
            }
        };

        let mut events = 0u64;
        let mut idle = 0u32;
        while bus.current_time_ns() < deadline {
            let now = bus.current_time_ns();
            let target = match bus.next_event_ns() {
                Some(event) if event > now => event.min(deadline),
                Some(_) => now,
                None => deadline,
            };

            if target > now {
                Self::step_untimed_units(units, quantum_ns, target - now)?;
                bus.advance_to(target)?;
                record(
                    target,
                    "scheduler.advance",
                    format!("from={now} to={target}"),
                );
                events += 1;
                idle = 0;
            } else {
                bus.advance_to(now)?;
                record(now, "scheduler.event", format!("due={now}"));
                events += 1;
                idle += 1;
                if idle > 1024 {
                    self.state = SchedulerState::Idle;
                    return Err(OmniError::Internal(format!(
                        "scheduler: timed participant made no progress at {now} ns"
                    )));
                }
            }
        }

        self.now_ns = bus.current_time_ns();
        self.state = SchedulerState::Idle;
        Ok(SchedulerStats {
            total_ns_elapsed: deadline - start,
            quanta_executed: events,
            units_count: self.units.len(),
        })
    }

    /// Step untimed executable units in quantum-sized chunks up to `budget`.
    fn step_untimed_units(
        units: &[Arc<Mutex<Box<dyn Unit>>>],
        quantum_ns: u64,
        budget: u64,
    ) -> OmniResult<u64> {
        if budget == 0 {
            return Ok(0);
        }

        let mut has_untimed = false;
        for unit_arc in units {
            let mut unit = unit_arc
                .lock()
                .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
            let timed = unit
                .timing_model()
                .map(|model| model.timing_kind() != TimingKind::Untimed)
                .unwrap_or(false);
            if !timed && unit.execution_backend().is_some() {
                has_untimed = true;
                break;
            }
        }
        if !has_untimed {
            return Ok(0);
        }

        let quantum = quantum_ns.max(1);
        let mut remaining = budget;
        while remaining > 0 {
            let chunk = remaining.min(quantum);
            for unit_arc in units {
                let mut unit = unit_arc
                    .lock()
                    .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
                let timed = unit
                    .timing_model()
                    .map(|model| model.timing_kind() != TimingKind::Untimed)
                    .unwrap_or(false);
                if timed {
                    continue;
                }
                if let Some(backend) = unit.execution_backend() {
                    backend.exec(chunk)?;
                }
            }
            remaining -= chunk;
        }
        Ok(budget)
    }

    fn run_quantum_loop(&mut self, total_ns: u64, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        let mut aggregate = SchedulerStats {
            units_count: self.units.len(),
            ..Default::default()
        };
        let mut remaining = total_ns;

        while remaining > 0 {
            if self.state == SchedulerState::Terminated {
                break;
            }
            let budget = remaining.min(quantum_ns);
            let step = self.run_quantum(budget)?;
            aggregate.total_ns_elapsed += step.total_ns_elapsed;
            aggregate.quanta_executed += 1;
            remaining = remaining.saturating_sub(budget);
        }

        self.state = SchedulerState::Idle;
        Ok(aggregate)
    }
}
