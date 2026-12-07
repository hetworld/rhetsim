//! Scheduler — scope-gated round-robin execution driver for executable Units,
//! with an event-driven mode for timed participants.

use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::time::{ClockDomain, TimelineHandle};
use rhetsim_core::unit::{Unit, UnitId};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

/// Scope used by the legacy `add_unit`/`attach_sync_bus` API.
pub const DEFAULT_SCOPE: u32 = 0;

type UnitArc = Arc<Mutex<Box<dyn Unit>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerState {
    Idle,
    Running,
    Paused,
    Terminated,
}

/// Scheduler-visible lifecycle state of an execution scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRunState {
    Created,
    Running,
    Paused,
    Stopped,
}

impl ScopeRunState {
    /// Stable name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
        }
    }

    /// Running or Paused scopes keep their clocks advancing.
    pub const fn is_clocked(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }

    /// Only Running scopes execute units.
    pub const fn is_executing(self) -> bool {
        matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SchedulerStats {
    pub total_ns_elapsed: u64,
    pub quanta_executed: u64,
    pub units_count: usize,
}

struct ScopedUnit {
    scope: u32,
    unit: UnitArc,
}

struct ScopedSyncBus {
    scope: u32,
    bus: SyncBus,
}

pub struct Scheduler {
    units: Vec<ScopedUnit>,
    state: SchedulerState,
    quantum_ns: u64,
    now_ns: u64,
    sync_buses: Vec<ScopedSyncBus>,
    auto_sync_buses: BTreeMap<u32, SyncBus>,
    timeline: Option<TimelineHandle>,
    scopes: BTreeMap<u32, ScopeRunState>,
}

impl Scheduler {
    pub fn new(quantum_ns: u64) -> Self {
        Self {
            units: Vec::new(),
            state: SchedulerState::Idle,
            quantum_ns,
            now_ns: 0,
            sync_buses: Vec::new(),
            auto_sync_buses: BTreeMap::new(),
            timeline: None,
            scopes: BTreeMap::new(),
        }
    }

    /// Register a scope in the `Created` state.
    pub fn add_scope(&mut self, scope: u32) {
        self.scopes.entry(scope).or_insert(ScopeRunState::Created);
    }

    /// Register a unit in the legacy default scope.
    pub fn add_unit(&mut self, unit: UnitArc) {
        self.add_unit_in_scope(DEFAULT_SCOPE, unit);
    }

    /// Register a unit in a scope. A missing scope is auto-created Running.
    pub fn add_unit_in_scope(&mut self, scope: u32, unit: UnitArc) {
        self.scopes.entry(scope).or_insert(ScopeRunState::Running);
        self.units.push(ScopedUnit { scope, unit });
    }

    /// Attach a SyncBus to the legacy default scope.
    pub fn attach_sync_bus(&mut self, bus: SyncBus) {
        self.attach_sync_bus_in_scope(DEFAULT_SCOPE, bus);
    }

    /// Attach a SyncBus to a scope. Only units in that scope are bound.
    pub fn attach_sync_bus_in_scope(&mut self, scope: u32, mut bus: SyncBus) {
        self.scopes.entry(scope).or_insert(ScopeRunState::Running);
        let units: Vec<UnitArc> = self
            .units
            .iter()
            .filter(|scoped| scoped.scope == scope)
            .map(|scoped| Arc::clone(&scoped.unit))
            .collect();
        bus.bind_units(&units);
        bus.set_timeline(self.timeline.clone());
        self.sync_buses.push(ScopedSyncBus { scope, bus });
    }

    /// Attach a deterministic timeline. It is shared with all SyncBuses.
    pub fn attach_timeline(&mut self, timeline: TimelineHandle) {
        self.timeline = Some(timeline.clone());
        for scoped in &mut self.sync_buses {
            scoped.bus.set_timeline(Some(timeline.clone()));
        }
        for bus in self.auto_sync_buses.values_mut() {
            bus.set_timeline(Some(timeline.clone()));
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

    /// Set the starting simulation time.
    pub fn set_now_ns(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    /// First explicit SyncBus, else the first automatic bus.
    pub fn sync_bus(&self) -> Option<&SyncBus> {
        self.sync_buses
            .first()
            .map(|scoped| &scoped.bus)
            .or_else(|| self.auto_sync_buses.values().next())
    }

    /// All explicit SyncBuses.
    pub fn sync_buses(&self) -> impl Iterator<Item = &SyncBus> {
        self.sync_buses.iter().map(|scoped| &scoped.bus)
    }

    /// First explicit SyncBus attached to a scope, else its automatic bus.
    pub fn sync_bus_for_scope(&self, scope: u32) -> Option<&SyncBus> {
        self.sync_buses
            .iter()
            .find(|scoped| scoped.scope == scope)
            .map(|scoped| &scoped.bus)
            .or_else(|| self.auto_sync_buses.get(&scope))
    }

    pub fn state(&self) -> SchedulerState {
        self.state
    }

    /// Scope lifecycle state, if registered.
    pub fn scope_state(&self, scope: u32) -> Option<ScopeRunState> {
        self.scopes.get(&scope).copied()
    }

    /// Created -> Running.
    pub fn start_scope(&mut self, scope: u32) -> OmniResult<()> {
        self.transition_scope(scope, ScopeRunState::Running, &[ScopeRunState::Created])
    }

    /// Running -> Paused.
    pub fn pause_scope(&mut self, scope: u32) -> OmniResult<()> {
        self.transition_scope(scope, ScopeRunState::Paused, &[ScopeRunState::Running])
    }

    /// Paused -> Running.
    pub fn resume_scope(&mut self, scope: u32) -> OmniResult<()> {
        self.transition_scope(scope, ScopeRunState::Running, &[ScopeRunState::Paused])
    }

    /// Any non-stopped state -> Stopped.
    pub fn stop_scope(&mut self, scope: u32) -> OmniResult<()> {
        self.transition_scope(
            scope,
            ScopeRunState::Stopped,
            &[
                ScopeRunState::Created,
                ScopeRunState::Running,
                ScopeRunState::Paused,
            ],
        )
    }

    fn transition_scope(
        &mut self,
        scope: u32,
        to: ScopeRunState,
        allowed: &[ScopeRunState],
    ) -> OmniResult<()> {
        let Some(current) = self.scopes.get(&scope).copied() else {
            return Err(OmniError::UnitNotFound(format!("scope {scope}")));
        };
        if !allowed.contains(&current) {
            return Err(OmniError::InvalidState(format!(
                "scope {scope}: {} -> {}",
                current.name(),
                to.name()
            )));
        }
        self.scopes.insert(scope, to);
        self.record(
            "scheduler.scope",
            format!("scope={scope} state={}", to.name()),
        );
        Ok(())
    }

    pub fn units_count(&self) -> usize {
        self.units.len()
    }

    /// Execute one quantum on every unit in a running scope.
    pub fn run_quantum(&mut self, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        if !self.any_scope_running() {
            return Ok(SchedulerStats {
                units_count: self.units.len(),
                ..Default::default()
            });
        }
        self.state = SchedulerState::Running;
        let mut stats = SchedulerStats {
            units_count: self.units.len(),
            ..Default::default()
        };

        for scoped in &self.units {
            if !self.scope_is_executing(scoped.scope) {
                continue;
            }
            let mut unit = scoped
                .unit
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
    pub fn run(&mut self, total_ns: u64, quantum_ns: u64) -> OmniResult<SchedulerStats> {
        if !self.any_scope_running() {
            self.record(
                "scheduler.start",
                format!("mode=idle total_ns={} quantum_ns={}", total_ns, quantum_ns),
            );
            let stats = SchedulerStats {
                units_count: self.units.len(),
                ..Default::default()
            };
            self.record("scheduler.stop", "mode=idle elapsed=0 quanta=0".to_string());
            return Ok(stats);
        }

        let bus_timed = self.any_clocked_bus_timed();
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
            self.ensure_auto_buses(quantum_ns)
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

    /// Clear a global pause.
    pub fn resume(&mut self) {
        if self.state == SchedulerState::Paused {
            self.state = SchedulerState::Idle;
        }
    }

    pub fn stop(&mut self) {
        self.state = SchedulerState::Terminated;
    }

    fn any_scope_running(&self) -> bool {
        self.scopes.values().any(|state| state.is_executing())
    }

    fn scope_is_executing(&self, scope: u32) -> bool {
        self.scopes
            .get(&scope)
            .is_some_and(|state| state.is_executing())
    }

    fn scope_is_clocked(&self, scope: u32) -> bool {
        self.scopes
            .get(&scope)
            .is_some_and(|state| state.is_clocked())
    }

    fn any_clocked_bus_timed(&self) -> bool {
        self.sync_buses.iter().any(|scoped| {
            self.scope_is_clocked(scoped.scope) && scoped.bus.has_timed_participants()
        })
    }

    fn has_timed_units(&mut self) -> OmniResult<bool> {
        for scoped in &self.units {
            if !self.scope_is_clocked(scoped.scope) {
                continue;
            }
            let mut unit = scoped
                .unit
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

    fn ensure_auto_buses(&mut self, quantum_ns: u64) -> OmniResult<()> {
        let scopes: Vec<u32> = self
            .scopes
            .iter()
            .filter(|(_, state)| state.is_clocked())
            .map(|(scope, _)| *scope)
            .collect();

        for scope in scopes {
            if self.auto_sync_buses.contains_key(&scope) {
                continue;
            }
            let explicit_timed = self
                .sync_buses
                .iter()
                .any(|bus| bus.scope == scope && bus.bus.has_timed_participants());
            if explicit_timed {
                continue;
            }

            let explicit_ids: HashSet<UnitId> = self
                .sync_buses
                .iter()
                .filter(|bus| bus.scope == scope)
                .flat_map(|bus| bus.bus.participants.iter().map(|part| part.unit_id.clone()))
                .collect();
            let mut timed_units = Vec::new();
            for scoped in &self.units {
                if scoped.scope != scope {
                    continue;
                }
                let timed = {
                    let mut unit = scoped
                        .unit
                        .lock()
                        .map_err(|e| OmniError::Internal(format!("unit lock poisoned: {e}")))?;
                    let id = unit.id().clone();
                    if explicit_ids.contains(&id) {
                        false
                    } else {
                        unit.timing_model()
                            .map(|model| model.timing_kind() != TimingKind::Untimed)
                            .unwrap_or(false)
                    }
                };
                if timed {
                    timed_units.push(Arc::clone(&scoped.unit));
                }
            }
            if timed_units.is_empty() {
                continue;
            }

            let id = if scope == DEFAULT_SCOPE {
                "scheduler-sync".to_string()
            } else {
                format!("scheduler-sync-{scope}")
            };
            let mut bus = SyncBus::new(id, quantum_ns);
            for unit in timed_units {
                bus.add_unit(unit);
            }
            bus.set_timeline(self.timeline.clone());
            self.auto_sync_buses.insert(scope, bus);
        }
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

    fn max_clocked_bus_time(&self) -> u64 {
        self.sync_buses
            .iter()
            .filter(|scoped| self.scope_is_clocked(scoped.scope))
            .map(|scoped| scoped.bus.current_time_ns())
            .chain(
                self.auto_sync_buses
                    .iter()
                    .filter(|(scope, _)| self.scope_is_clocked(**scope))
                    .map(|(_, bus)| bus.current_time_ns()),
            )
            .max()
            .unwrap_or(0)
    }

    fn next_clocked_event(&self) -> Option<u64> {
        self.sync_buses
            .iter()
            .filter(|scoped| self.scope_is_clocked(scoped.scope))
            .filter_map(|scoped| scoped.bus.next_event_ns())
            .chain(
                self.auto_sync_buses
                    .iter()
                    .filter(|(scope, _)| self.scope_is_clocked(**scope))
                    .filter_map(|(_, bus)| bus.next_event_ns()),
            )
            .min()
    }

    fn advance_clocked_buses(&mut self, target: u64) -> OmniResult<()> {
        let scopes = &self.scopes;
        for scoped in &mut self.sync_buses {
            if scopes
                .get(&scoped.scope)
                .is_some_and(|state| state.is_clocked())
                && scoped.bus.current_time_ns() <= target
            {
                scoped.bus.advance_to(target)?;
            }
        }
        for (scope, bus) in &mut self.auto_sync_buses {
            if scopes.get(scope).is_some_and(|state| state.is_clocked())
                && bus.current_time_ns() <= target
            {
                bus.advance_to(target)?;
            }
        }
        Ok(())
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
        let start = self.now_ns.max(self.max_clocked_bus_time());
        self.advance_clocked_buses(start)?;
        self.now_ns = start;
        let deadline = start.saturating_add(total_ns);

        // Clone the handle so per-step recording does not borrow all of `self`
        // while the SyncBus fields are mutably borrowed.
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
        while self.now_ns < deadline {
            let now = self.now_ns;
            let target = match self.next_clocked_event() {
                Some(event) if event > now => event.min(deadline),
                Some(_) => now,
                None => deadline,
            };

            if target > now {
                Self::step_untimed_units(&self.units, &self.scopes, quantum_ns, target - now)?;
                self.advance_clocked_buses(target)?;
                self.now_ns = target;
                record(
                    target,
                    "scheduler.advance",
                    format!("from={now} to={target}"),
                );
                events += 1;
                idle = 0;
            } else {
                self.advance_clocked_buses(now)?;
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

        self.advance_clocked_buses(deadline)?;
        self.now_ns = deadline;
        self.state = SchedulerState::Idle;
        Ok(SchedulerStats {
            total_ns_elapsed: deadline - start,
            quanta_executed: events,
            units_count: self.units.len(),
        })
    }

    /// Step untimed executable units in running scopes up to `budget`.
    fn step_untimed_units(
        units: &[ScopedUnit],
        scopes: &BTreeMap<u32, ScopeRunState>,
        quantum_ns: u64,
        budget: u64,
    ) -> OmniResult<u64> {
        if budget == 0 {
            return Ok(0);
        }

        let executes = |scope: u32| scopes.get(&scope).is_some_and(|state| state.is_executing());
        let mut has_untimed = false;
        for scoped in units {
            if !executes(scoped.scope) {
                continue;
            }
            let mut unit = scoped
                .unit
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
            for scoped in units {
                if !executes(scoped.scope) {
                    continue;
                }
                let mut unit = scoped
                    .unit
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
