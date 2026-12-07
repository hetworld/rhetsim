//! Execution binding metadata and resolved scope references.
//!
//! M2 carries the binding through the author and expanded manifests; the
//! Realizer allocates scope ids via `rhetsim-manifest`'s scope planner and
//! the runtime scheduler consumes them.

use crate::scope::ScopeId;
use serde::{Deserialize, Serialize};

/// A binding after inheritance and scope allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResolvedExecution {
    /// Effective binding.
    pub binding: ExecutionBinding,
    /// Effective execution scope, when the binding has one.
    pub scope: Option<ScopeId>,
    /// Effective scope mode.
    pub mode: Option<ExecutionScopeKind>,
}

/// How a component/domain binds to an execution scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionBinding {
    /// Use the parent domain's scope (default).
    #[default]
    Inherit,
    /// Create a local scope for the component/domain.
    Local(ExecutionScopeKind),
    /// No execution; driven synchronously by boundaries.
    Passive,
}

/// Execution scope modes from the frozen contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionScopeKind {
    /// Coordinator advances virtual time; canonical digest.
    Deterministic,
    /// Host thread advances; observed time.
    HostDriven,
    /// Local work clock; best-effort in v1.
    FreeRunning,
}

impl ExecutionScopeKind {
    /// Stable name used by CLI listings.
    pub fn name(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::HostDriven => "host_driven",
            Self::FreeRunning => "free_running",
        }
    }
}

impl ExecutionBinding {
    /// Resolve `Inherit` against the effective parent binding.
    pub fn inherit_from(self, parent: Self) -> Self {
        match self {
            Self::Inherit => parent,
            binding => binding,
        }
    }

    /// Resolve a unit binding: explicit unit value, then class default, then
    /// the domain's effective binding.
    pub fn resolve(domain: Self, unit: Option<Self>, class: Self) -> Self {
        match unit {
            Some(binding) => binding.inherit_from(domain),
            None if class != Self::Inherit => class.inherit_from(domain),
            None => domain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherit_resolves_to_parent() {
        let local = ExecutionBinding::Local(ExecutionScopeKind::HostDriven);
        assert_eq!(ExecutionBinding::Inherit.inherit_from(local), local);
        assert_eq!(local.inherit_from(ExecutionBinding::Passive), local);
        assert_eq!(
            ExecutionBinding::Passive.inherit_from(local),
            ExecutionBinding::Passive
        );
    }

    #[test]
    fn resolve_prefers_unit_then_class() {
        let domain = ExecutionBinding::Local(ExecutionScopeKind::Deterministic);
        let class = ExecutionBinding::Local(ExecutionScopeKind::HostDriven);
        assert_eq!(
            ExecutionBinding::resolve(domain, Some(ExecutionBinding::Passive), class),
            ExecutionBinding::Passive
        );
        assert_eq!(
            ExecutionBinding::resolve(domain, None, class),
            ExecutionBinding::Local(ExecutionScopeKind::HostDriven)
        );
        assert_eq!(
            ExecutionBinding::resolve(domain, None, ExecutionBinding::Inherit),
            domain
        );
    }

    #[test]
    fn explicit_unit_inherit_uses_domain_binding() {
        let domain = ExecutionBinding::Local(ExecutionScopeKind::FreeRunning);
        assert_eq!(
            ExecutionBinding::resolve(
                domain,
                Some(ExecutionBinding::Inherit),
                ExecutionBinding::Inherit
            ),
            domain
        );
    }

    #[test]
    fn scope_kind_names_match_manifest_spelling() {
        assert_eq!(ExecutionScopeKind::Deterministic.name(), "deterministic");
        assert_eq!(ExecutionScopeKind::HostDriven.name(), "host_driven");
        assert_eq!(ExecutionScopeKind::FreeRunning.name(), "free_running");
    }
}
