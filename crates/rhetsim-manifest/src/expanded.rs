//! Expanded manifest v2: author manifest -> root Domain.
//!
//! A1 only produces the root Domain; author-supplied domains and boundaries
//! are a later stage. The concrete `ExpandedUnit` fields intentionally avoid
//! `serde(flatten)` with `deny_unknown_fields`, which Serde does not support.

use crate::manifest::{BootDesc, BusDesc, FidelityRequest};
use rhetsim_component::ExecutionBinding;
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::error::{OmniError, OmniResult};
use serde::{Deserialize, Serialize};

/// Runtime-facing manifest after count expansion, reference rewriting and
/// root-domain wrapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedManifest {
    /// Version of the expanded manifest format.
    pub schema_version: u32,
    /// Platform name.
    pub name: String,
    /// Boot description.
    pub boot: BootDesc,
    /// Domains; A1 emits exactly one root domain.
    pub domains: Vec<DomainDesc>,
}

impl ExpandedManifest {
    /// Serialize to TOML for `--print-expanded`.
    pub fn to_toml(&self) -> OmniResult<String> {
        toml::to_string(self).map_err(|error| OmniError::InvalidConfig(error.to_string()))
    }

    /// The root domain, if present.
    pub fn root(&self) -> Option<&DomainDesc> {
        self.domains.first()
    }
}

/// One domain and its units/buses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainDesc {
    /// Domain id; A1 uses "root".
    pub id: String,
    /// Parent domain id.
    pub parent: Option<String>,
    /// Execution binding for the domain.
    #[serde(default)]
    pub execution: ExecutionBinding,
    /// Expanded units.
    pub units: Vec<ExpandedUnit>,
    /// Rewritten buses.
    pub buses: Vec<BusDesc>,
}

/// A unit after count expansion and reference rewriting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedUnit {
    /// Expanded unit id (`base` or `base[i]`).
    pub id: String,
    /// Canonical manifest kind.
    pub kind: String,
    /// Execution backend.
    pub backend: BackendKind,
    /// Timing kind.
    pub timing: TimingKind,
    /// Requested fidelity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fidelity: Option<FidelityRequest>,
    /// Raw component configuration.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub config: serde_json::Value,
    /// Optional execution binding override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionBinding>,
    /// Expanded dependency ids.
    #[serde(default)]
    pub depends_on: Vec<String>,
}
