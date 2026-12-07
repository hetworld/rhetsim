//! Execution-scope allocation from an expanded manifest (F1.4).

use crate::expanded::ExpandedManifest;
use crate::manifest::BusDesc;
use rhetsim_component::{
    ComponentCatalog, DomainPath, ExecutionBinding, ExecutionScope, ExecutionScopeKind, ScopeId,
    ScopeOrigin,
};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::unit::{UnitCaps, UnitId};
use std::collections::{BTreeMap, BTreeSet};

/// Default mode for a root domain that declares `inherit`.
pub const DEFAULT_ROOT_SCOPE_MODE: ExecutionScopeKind = ExecutionScopeKind::Deterministic;

/// Scope allocation result shared by the Realizer and CLI listings.
#[derive(Debug)]
pub struct ScopePlan {
    scopes: Vec<ExecutionScope>,
    domain_scopes: BTreeMap<DomainPath, Option<ScopeId>>,
    unit_scopes: BTreeMap<UnitId, Option<ScopeId>>,
    warnings: Vec<String>,
}

impl ScopePlan {
    /// Allocated scopes in id order.
    pub fn scopes(&self) -> &[ExecutionScope] {
        &self.scopes
    }

    /// Look up a scope by id.
    pub fn scope(&self, id: ScopeId) -> Option<&ExecutionScope> {
        self.scopes
            .get(id as usize)
            .filter(|scope| scope.id() == id)
    }

    /// Primary scope for a domain; `None` for Passive domains.
    pub fn domain_scope(&self, path: &DomainPath) -> Option<ScopeId> {
        self.domain_scopes.get(path).copied().flatten()
    }

    /// Effective scope for a unit; `None` for Passive units.
    pub fn unit_scope(&self, id: &UnitId) -> Option<ScopeId> {
        self.unit_scopes.get(id).copied().flatten()
    }

    /// Scope allocation warnings.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Consume the plan.
    pub fn into_scopes(self) -> Vec<ExecutionScope> {
        self.scopes
    }
}

fn alloc(
    scopes: &mut Vec<ExecutionScope>,
    mode: ExecutionScopeKind,
    origin: ScopeOrigin,
) -> OmniResult<ScopeId> {
    let id = u32::try_from(scopes.len())
        .map_err(|_| OmniError::InvalidConfig("too many execution scopes".into()))?;
    scopes.push(ExecutionScope::new(id, mode, origin));
    Ok(id)
}

/// Allocate scopes for every domain and component in `expanded`.
pub fn plan_scopes(
    expanded: &ExpandedManifest,
    catalog: &ComponentCatalog,
) -> OmniResult<ScopePlan> {
    let plans = expanded.domain_plan()?;
    let mut scopes = Vec::new();
    let mut domain_scopes: BTreeMap<DomainPath, Option<ScopeId>> = BTreeMap::new();
    let mut warnings = Vec::new();

    // Domain pass: declared binding decides whether a scope is created.
    for plan in &plans {
        let parent_scope = plan
            .parent
            .as_ref()
            .and_then(|parent| domain_scopes.get(parent))
            .copied()
            .flatten();
        let scope = match plan.domain.execution {
            ExecutionBinding::Passive => None,
            ExecutionBinding::Inherit if plan.parent.is_none() => {
                Some(alloc(
                    &mut scopes,
                    DEFAULT_ROOT_SCOPE_MODE,
                    ScopeOrigin::Domain(plan.path.clone()),
                )?)
            }
            ExecutionBinding::Inherit => parent_scope,
            ExecutionBinding::Local(kind) => Some(alloc(
                &mut scopes,
                kind,
                ScopeOrigin::Domain(plan.path.clone()),
            )?),
        };
        if let Some(id) = scope {
            scopes[id as usize].bind_domain(plan.path.clone());
        }
        domain_scopes.insert(plan.path.clone(), scope);
    }

    // Component pass: unit/class Local creates a component scope.
    let mut unit_scopes: BTreeMap<UnitId, Option<ScopeId>> = BTreeMap::new();
    let mut warned_modes: BTreeSet<ScopeId> = BTreeSet::new();
    for plan in &plans {
        let domain_scope = domain_scopes.get(&plan.path).copied().flatten();
        for unit in &plan.domain.units {
            let Some(class) = catalog.get(&unit.kind) else {
                continue;
            };
            let id = plan.path.qualify(&unit.id);
            let effective = ExecutionBinding::resolve(
                plan.execution,
                unit.execution,
                class.default_execution,
            );
            let creates_local = match unit.execution {
                Some(ExecutionBinding::Local(kind)) => Some(kind),
                Some(_) => None,
                None => match class.default_execution {
                    ExecutionBinding::Local(kind) => Some(kind),
                    _ => None,
                },
            };
            let scope = match creates_local {
                Some(kind) => {
                    let sid = alloc(
                        &mut scopes,
                        kind,
                        ScopeOrigin::Component(id.clone()),
                    )?;
                    if !class.caps.contains(UnitCaps::EXECUTABLE) {
                        warnings.push(format!(
                            "component '{}' requests a local scope but is not executable",
                            id
                        ));
                    }
                    Some(sid)
                }
                None if effective == ExecutionBinding::Passive => None,
                None => domain_scope,
            };
            if let Some(sid) = scope {
                let mode = scopes[sid as usize].mode();
                if class.caps.contains(UnitCaps::EXECUTABLE)
                    && mode != ExecutionScopeKind::Deterministic
                    && warned_modes.insert(sid)
                {
                    warnings.push(format!(
                        "scope {sid} mode={} is executed as deterministic virtual time in F1.4 (best effort)",
                        mode.name()
                    ));
                }
            }
            unit_scopes.insert(id, scope);
        }
    }

    // Sync buses must stay inside one execution scope.
    let mut bus_participants: BTreeSet<(ScopeId, UnitId)> = BTreeSet::new();
    for plan in &plans {
        let domain_scope = domain_scopes.get(&plan.path).copied().flatten();
        for bus in &plan.domain.buses {
            let BusDesc::Sync { id, participants, .. } = bus else {
                continue;
            };
            let Some(domain_scope) = domain_scope else {
                warnings.push(format!(
                    "domain '{}' is Passive: sync bus '{}' has no ExecutionScope and is not advanced",
                    plan.path.as_str(),
                    id
                ));
                continue;
            };
            for participant in participants {
                let unit_id = plan.path.qualify(participant);
                let Some(scope) = unit_scopes.get(&unit_id).copied() else {
                    continue;
                };
                match scope {
                    Some(sid) if sid != domain_scope => {
                        return Err(OmniError::InvalidConfig(format!(
                            "sync bus '{}' in domain '{}' mixes execution scopes; \
                             cross-scope synchronization requires a Boundary",
                            id,
                            plan.path.as_str()
                        )));
                    }
                    None => {
                        return Err(OmniError::InvalidConfig(format!(
                            "sync bus '{}' in domain '{}' has a Passive participant '{}'",
                            id,
                            plan.path.as_str(),
                            participant
                        )));
                    }
                    Some(sid) => {
                        if !bus_participants.insert((sid, unit_id.clone())) {
                            return Err(OmniError::InvalidConfig(format!(
                                "unit '{}' participates in multiple sync buses in the same execution scope",
                                unit_id
                            )));
                        }
                    }
                }
            }
        }
    }

    for plan in &plans {
        domain_scopes
            .entry(plan.path.clone())
            .or_insert(None);
    }

    Ok(ScopePlan {
        scopes,
        domain_scopes,
        unit_scopes,
        warnings,
    })
}
