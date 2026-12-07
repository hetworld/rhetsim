//! ExecutionScope runtime metadata and lifecycle (F1.4).
//!
//! A scope is created and owned by the Platform. It records the mode, the
//! domains it drives, its lifecycle state and the clock domain it is intended
//! to advance. F1.4 uses the clock as intent metadata while the generic
//! scheduler advances one shared virtual timeline.

use crate::execution::ExecutionScopeKind;
use crate::registry::DomainPath;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::time::ClockDomain;
use rhetsim_core::unit::UnitId;

/// Platform-allocated execution scope id.
pub type ScopeId = u32;

/// Who requested a local scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeOrigin {
    /// A domain declared `local`.
    Domain(DomainPath),
    /// A component/unit declared or inherited a local default.
    Component(UnitId),
}

impl ScopeOrigin {
    /// Stable label for listings.
    pub fn label(&self) -> String {
        match self {
            Self::Domain(path) => format!("domain:{}", path.as_str()),
            Self::Component(id) => format!("component:{}", id),
        }
    }
}

/// Lifecycle state of an execution scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionScopeState {
    /// Allocated but not running.
    #[default]
    Created,
    /// Executing its domains' units.
    Running,
    /// Execution paused; the shared clock may still advance.
    Paused,
    /// Terminal state; the domain is not destroyed.
    Stopped,
}

impl ExecutionScopeState {
    /// Stable name for logs and listings.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
        }
    }
}

/// One platform-owned execution scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionScope {
    id: ScopeId,
    mode: ExecutionScopeKind,
    origin: ScopeOrigin,
    domains: Vec<DomainPath>,
    state: ExecutionScopeState,
    clock: Option<ClockDomain>,
}

impl ExecutionScope {
    /// Create a scope in the `Created` state.
    pub fn new(id: ScopeId, mode: ExecutionScopeKind, origin: ScopeOrigin) -> Self {
        let clock = match mode {
            ExecutionScopeKind::Deterministic => Some(ClockDomain::Sim),
            ExecutionScopeKind::HostDriven => Some(ClockDomain::KvmHost),
            ExecutionScopeKind::FreeRunning => Some(ClockDomain::Inner),
        };
        Self {
            id,
            mode,
            origin,
            domains: Vec::new(),
            state: ExecutionScopeState::Created,
            clock,
        }
    }

    /// Scope id.
    pub fn id(&self) -> ScopeId {
        self.id
    }

    /// Execution mode.
    pub fn mode(&self) -> ExecutionScopeKind {
        self.mode
    }

    /// Who requested the scope.
    pub fn origin(&self) -> &ScopeOrigin {
        &self.origin
    }

    /// Domains driven by this scope, in canonical order.
    pub fn domains(&self) -> &[DomainPath] {
        &self.domains
    }

    /// Current lifecycle state.
    pub fn state(&self) -> ExecutionScopeState {
        self.state
    }

    /// Intended clock domain; F1.4 keeps this as metadata.
    pub fn clock(&self) -> Option<ClockDomain> {
        self.clock
    }

    /// Bind a domain, ignoring duplicates.
    pub fn bind_domain(&mut self, path: DomainPath) {
        if !self.domains.contains(&path) {
            self.domains.push(path);
        }
    }

    /// Whether the scope is currently executing.
    pub fn is_running(&self) -> bool {
        self.state == ExecutionScopeState::Running
    }

    /// Created -> Running.
    pub fn start(&mut self) -> OmniResult<()> {
        self.transition(
            ExecutionScopeState::Running,
            &[ExecutionScopeState::Created],
        )
    }

    /// Stopped -> Running (power-on after a power cycle).
    ///
    /// `start` keeps its F1.4 semantics; only the platform PowerManager uses
    /// this transition to re-power a domain without recreating the scope.
    pub fn restart(&mut self) -> OmniResult<()> {
        self.transition(
            ExecutionScopeState::Running,
            &[ExecutionScopeState::Stopped],
        )
    }

    /// Running -> Paused.
    pub fn pause(&mut self) -> OmniResult<()> {
        self.transition(ExecutionScopeState::Paused, &[ExecutionScopeState::Running])
    }

    /// Paused -> Running.
    pub fn resume(&mut self) -> OmniResult<()> {
        self.transition(ExecutionScopeState::Running, &[ExecutionScopeState::Paused])
    }

    /// Any non-stopped state -> Stopped.
    pub fn stop(&mut self) -> OmniResult<()> {
        self.transition(
            ExecutionScopeState::Stopped,
            &[
                ExecutionScopeState::Created,
                ExecutionScopeState::Running,
                ExecutionScopeState::Paused,
            ],
        )
    }

    fn transition(
        &mut self,
        to: ExecutionScopeState,
        allowed: &[ExecutionScopeState],
    ) -> OmniResult<()> {
        if !allowed.contains(&self.state) {
            return Err(OmniError::InvalidState(format!(
                "scope {}: {} -> {}",
                self.id,
                self.state.name(),
                to.name()
            )));
        }
        self.state = to;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            3,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(DomainPath::root()),
        )
    }

    #[test]
    fn lifecycle_transitions() {
        let mut scope = scope();
        assert_eq!(scope.state(), ExecutionScopeState::Created);
        scope.start().expect("start");
        assert!(scope.is_running());
        scope.pause().expect("pause");
        assert_eq!(scope.state(), ExecutionScopeState::Paused);
        scope.resume().expect("resume");
        assert!(scope.is_running());
        scope.stop().expect("stop");
        assert_eq!(scope.state(), ExecutionScopeState::Stopped);
        scope.restart().expect("restart");
        assert!(scope.is_running());
    }

    #[test]
    fn restart_only_accepts_stopped() {
        let mut scope = scope();
        assert!(scope.restart().is_err());
        scope.start().expect("start");
        assert!(scope.restart().is_err());
    }

    #[test]
    fn invalid_transitions_are_rejected() {
        let mut scope = scope();
        assert!(scope.pause().is_err());
        assert!(scope.resume().is_err());
        scope.start().expect("start");
        assert!(scope.start().is_err());
        assert!(scope.resume().is_err());
        scope.stop().expect("stop");
        assert!(scope.start().is_err());
        assert!(scope.stop().is_err());
    }

    #[test]
    fn clock_follows_mode() {
        assert_eq!(scope().clock(), Some(ClockDomain::Sim));
        let host = ExecutionScope::new(
            0,
            ExecutionScopeKind::HostDriven,
            ScopeOrigin::Domain(DomainPath::root()),
        );
        assert_eq!(host.clock(), Some(ClockDomain::KvmHost));
        let free = ExecutionScope::new(
            0,
            ExecutionScopeKind::FreeRunning,
            ScopeOrigin::Domain(DomainPath::root()),
        );
        assert_eq!(free.clock(), Some(ClockDomain::Inner));
    }

    #[test]
    fn bind_domain_dedupes() {
        let mut scope = scope();
        scope.bind_domain(DomainPath::root());
        scope.bind_domain(DomainPath::root());
        scope.bind_domain(DomainPath::new("dpu0"));
        assert_eq!(scope.domains().len(), 2);
    }
}
