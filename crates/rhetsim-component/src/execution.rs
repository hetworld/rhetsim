//! Execution binding metadata (A2 manifest field; runtime is A3).
//!
//! M2 only carries the binding through the author and expanded manifests.
//! Scope allocation and enforcement live in the later domain runtime.

use serde::{Deserialize, Serialize};

/// A binding after inheritance and scope allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResolvedExecution {
    /// Effective binding.
    pub binding: ExecutionBinding,
    /// Allocated scope id, when a local scope was created (A2 runtime).
    pub scope: Option<u32>,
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
