//! Expanded manifest v2: author manifest -> root Domain.
//!
//! A1 only produces the root Domain; author-supplied domains and boundaries
//! are a later stage. The concrete `ExpandedUnit` fields intentionally avoid
//! `serde(flatten)` with `deny_unknown_fields`, which Serde does not support.

use crate::manifest::{BootDesc, BusDesc, FidelityRequest, Manifest, UnitDesc};
use rhetsim_component::registry::DomainPath;
use rhetsim_component::ExecutionBinding;
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::error::{OmniError, OmniResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Version of the expanded manifest format.
pub const EXPANDED_SCHEMA_VERSION: u32 = 2;

fn default_schema_version() -> u32 {
    EXPANDED_SCHEMA_VERSION
}

/// Runtime-facing manifest after count expansion, reference rewriting and
/// root-domain wrapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpandedManifest {
    /// Version of the expanded manifest format.
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Platform name.
    pub name: String,
    /// Boot description.
    #[serde(default)]
    pub boot: BootDesc,
    /// Domains; the expanded form always has a root domain.
    #[serde(default)]
    pub domains: Vec<DomainDesc>,
}

impl ExpandedManifest {
    /// Serialize to TOML for `--print-expanded`.
    pub fn to_toml(&self) -> OmniResult<String> {
        toml::to_string(self).map_err(|error| OmniError::InvalidConfig(error.to_string()))
    }

    /// The root domain, if present.
    pub fn root(&self) -> Option<&DomainDesc> {
        self.domains.iter().find(|domain| domain.parent.is_none())
    }

    /// Validate the domain tree and return domains in canonical order
    /// (root first, then parents before children).
    pub fn domain_plan(&self) -> OmniResult<Vec<DomainPlan<'_>>> {
        if self.domains.is_empty() {
            return Err(OmniError::InvalidConfig(
                "expanded manifest has no domains; exactly one root domain is required".into(),
            ));
        }

        let mut indices: HashMap<&str, usize> = HashMap::new();
        for (index, domain) in self.domains.iter().enumerate() {
            if domain.id.is_empty() {
                return Err(OmniError::InvalidConfig(
                    "expanded manifest contains a domain with an empty id".into(),
                ));
            }
            if domain.id != "root" && domain.id.contains('.') {
                return Err(OmniError::InvalidConfig(format!(
                    "domain '{}' must be a single path segment; declare parent = '{}' and id = '{}'",
                    domain.id,
                    domain.id.rsplit_once('.').map(|(parent, _)| parent).unwrap_or("root"),
                    domain.id.rsplit_once('.').map(|(_, leaf)| leaf).unwrap_or(&domain.id)
                )));
            }
            if indices.insert(domain.id.as_str(), index).is_some() {
                return Err(OmniError::InvalidConfig(format!(
                    "domain '{}' is declared more than once",
                    domain.id
                )));
            }
        }

        let mut roots = self
            .domains
            .iter()
            .enumerate()
            .filter(|(_, domain)| domain.parent.is_none());
        let Some((root_index, root)) = roots.next() else {
            return Err(OmniError::InvalidConfig(
                "expanded manifest has no root domain".into(),
            ));
        };
        if root.id != "root" {
            return Err(OmniError::InvalidConfig(format!(
                "root domain id must be 'root', found '{}'",
                root.id
            )));
        }
        if let Some((_, extra)) = roots.next() {
            return Err(OmniError::InvalidConfig(format!(
                "expanded manifest has multiple root domains: 'root', '{}'",
                extra.id
            )));
        }

        for domain in &self.domains {
            let Some(parent) = domain.parent.as_deref() else {
                continue;
            };
            if parent == domain.id {
                return Err(OmniError::InvalidConfig(format!(
                    "domain '{}' must not be its own parent",
                    domain.id
                )));
            }
            if !indices.contains_key(parent) {
                return Err(OmniError::InvalidConfig(format!(
                    "domain '{}' has unknown parent '{}'",
                    domain.id, parent
                )));
            }
        }

        let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, domain) in self.domains.iter().enumerate() {
            if let Some(parent) = domain.parent.as_deref() {
                children.entry(parent).or_default().push(index);
            }
        }

        let mut plan = Vec::with_capacity(self.domains.len());
        let mut visited = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((
            root_index,
            DomainPath::root(),
            None,
            ExecutionBinding::Inherit,
        ));
        while let Some((index, path, parent, parent_execution)) = queue.pop_front() {
            if !visited.insert(index) {
                continue;
            }
            let domain = &self.domains[index];
            let execution = domain.execution.inherit_from(parent_execution);
            plan.push(DomainPlan {
                domain,
                path: path.clone(),
                parent: parent.clone(),
                execution,
            });
            if let Some(child_indices) = children.get(domain.id.as_str()) {
                for &child_index in child_indices {
                    let child = &self.domains[child_index];
                    queue.push_back((
                        child_index,
                        path.child(&child.id),
                        Some(path.clone()),
                        execution,
                    ));
                }
            }
        }

        if plan.len() != self.domains.len() {
            let mut unreachable: Vec<&str> = self
                .domains
                .iter()
                .filter(|domain| !plan.iter().any(|item| std::ptr::eq(item.domain, *domain)))
                .map(|domain| domain.id.as_str())
                .collect();
            unreachable.sort_unstable();
            return Err(OmniError::InvalidConfig(format!(
                "domain tree contains a cycle or unreachable domains: {}",
                unreachable.join(", ")
            )));
        }

        Ok(plan)
    }

    /// Return a copy with domains in canonical order.
    pub fn canonicalized(&self) -> OmniResult<Self> {
        let plan = self.domain_plan()?;
        let domains = plan.into_iter().map(|item| item.domain.clone()).collect();
        Ok(Self {
            schema_version: self.schema_version,
            name: self.name.clone(),
            boot: self.boot.clone(),
            domains,
        })
    }

    /// Flat compatibility projection for `--flatten` and x86 bzImage checks.
    ///
    /// The RISC-V Linux boot path consumes [`crate::DomainView`] directly and
    /// no longer uses this projection.
    pub fn root_manifest(&self) -> Option<Manifest> {
        let root = self.root()?;
        Some(Manifest {
            name: self.name.clone(),
            templates: Vec::new(),
            units: root.units.iter().map(ExpandedUnit::to_unit_desc).collect(),
            buses: root.buses.clone(),
            boot: self.boot.clone(),
        })
    }
}

/// One domain in canonical plan order.
#[derive(Debug, Clone)]
pub struct DomainPlan<'a> {
    /// Domain declaration.
    pub domain: &'a DomainDesc,
    /// Domain path after parent composition.
    pub path: DomainPath,
    /// Parent domain path; `None` for the root domain.
    pub parent: Option<DomainPath>,
    /// Effective execution binding after inheritance.
    pub execution: ExecutionBinding,
}

/// One domain and its units/buses.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainDesc {
    /// Domain id; the root domain is "root".
    pub id: String,
    /// Parent domain id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Execution binding for the domain.
    #[serde(default)]
    pub execution: ExecutionBinding,
    /// Expanded units.
    #[serde(default)]
    pub units: Vec<ExpandedUnit>,
    /// Rewritten buses.
    #[serde(default)]
    pub buses: Vec<BusDesc>,
}

/// A unit after count expansion and reference rewriting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpandedUnit {
    /// Expanded unit id (`base` or `base[i]`).
    pub id: String,
    /// Canonical manifest kind.
    pub kind: String,
    /// Execution backend.
    #[serde(default)]
    pub backend: BackendKind,
    /// Timing kind.
    #[serde(default)]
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

impl ExpandedUnit {
    /// Reconstruct the legacy flat descriptor for boot/compat paths.
    pub fn to_unit_desc(&self) -> UnitDesc {
        UnitDesc {
            id: self.id.clone(),
            kind: self.kind.clone(),
            template: None,
            backend: self.backend,
            timing: self.timing,
            fidelity: self.fidelity,
            config: self.config.clone(),
            sub_units: Vec::new(),
            count: None,
            execution: self.execution,
            depends_on: self.depends_on.clone(),
        }
    }
}
