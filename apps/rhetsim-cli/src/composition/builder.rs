//! Platform builder: manifest document to realized runtime platform.

use crate::composition::catalog::catalog_and_registry;
use crate::UnitArc;
use rhetsim_component::{Clock, ExecutionScopeKind, ScopeId};
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker};
use rhetsim_core::time::TimelineHandle;
use rhetsim_core::unit::UnitCaps;
use rhetsim_manifest::{FidelityRequest, ManifestDocument, Realizer};
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

pub(crate) struct BuiltScope {
    pub(crate) id: ScopeId,
    pub(crate) mode: ExecutionScopeKind,
    pub(crate) units: Vec<UnitArc>,
    pub(crate) sync_buses: Vec<SyncBus>,
    pub(crate) exec_units: usize,
}

pub(crate) struct BuiltPlatform {
    pub(crate) platform: rhetsim_manifest::Platform,
    pub(crate) exec_units: Vec<(String, String, UnitArc)>,
    pub(crate) scopes: Vec<BuiltScope>,
    pub(crate) checker: Option<Arc<MemChecker>>,
}

pub(crate) fn build_platform(
    document: &ManifestDocument,
    manifest_dir: &Path,
    checker_mode: CheckerMode,
    timeline: Option<TimelineHandle>,
) -> Result<BuiltPlatform, String> {
    let (catalog, registry) = catalog_and_registry()?;
    let mut realizer = Realizer::with_catalog_and_registry(Arc::new(catalog), registry)
        .with_clock(Clock::manual());
    if let Some(timeline) = timeline {
        realizer = realizer.with_timeline(timeline);
    }
    let (document, dc1) = crate::composition::adapters::dc1::fold(document)?;
    let mut platform = match &document {
        ManifestDocument::Author(manifest) => realizer.realize_with_dir(manifest, manifest_dir),
        ManifestDocument::Expanded(expanded) => match &dc1 {
            Some(binding) => realizer.realize_expanded_reserved(
                expanded,
                manifest_dir,
                std::slice::from_ref(&binding.dpu),
            ),
            None => realizer.realize_expanded(expanded, manifest_dir),
        },
    }
    .map_err(|error| error.to_string())?;

    if let Some(binding) = &dc1 {
        let host = platform.unit(&binding.host_unit).ok_or_else(|| {
            format!(
                "DC-1 host unit '{}' is missing after realization",
                binding.host_unit
            )
        })?;
        let gate = {
            let guard = host
                .lock()
                .map_err(|_| "unit registry mutex poisoned".to_string())?;
            guard.run_gate()
        };
        let gate = gate.ok_or_else(|| {
            format!(
                "DC-1 host unit '{}' has no attached RiscvSoc execution gate",
                binding.host_unit
            )
        })?;
        if platform.boundary(&binding.boundary_id).is_none() {
            return Err(format!(
                "DC-1 boundary '{}' was not realized",
                binding.boundary_id
            ));
        }
        platform.bind_domain_run_gate(binding.dpu.clone(), gate);
        info!(
            target: "platform",
            "DC-1 adapter: domain '{}' bound to boundary '{}'",
            binding.dpu.as_str(),
            binding.boundary_id
        );
    }

    let checker = if checker_mode == CheckerMode::Off {
        None
    } else {
        Some(Arc::new(MemChecker::new(checker_mode)))
    };
    if let Some(checker) = &checker {
        for domain in &mut platform.domains {
            for bus in domain.buses.mem_buses.values() {
                bus.set_checker(Arc::clone(checker) as Arc<dyn Checker>);
            }
        }
    }

    for warning in &platform.warnings {
        warn!(target: "platform", "{warning}");
    }
    for (id, actual) in &platform.fidelity {
        let requested = platform
            .requested_fidelity
            .get(id)
            .and_then(|request| *request)
            .map(FidelityRequest::name)
            .unwrap_or("default");
        info!(
            target: "platform",
            "fidelity {id}: requested={requested} actual={}",
            actual.name()
        );
    }

    let mut exec_units = Vec::new();
    for unit in platform.executable_units() {
        let guard = unit
            .lock()
            .map_err(|_| "unit registry mutex poisoned".to_string())?;
        let id = guard.id().as_str().to_string();
        let kind = guard.kind().to_string();
        drop(guard);
        exec_units.push((id, kind, Arc::clone(&unit)));
    }

    let component_scopes: std::collections::BTreeMap<rhetsim_core::unit::UnitId, Option<ScopeId>> =
        platform
            .domains
            .iter()
            .flat_map(|domain| domain.components.iter())
            .map(|component| (component.id.clone(), component.execution.scope))
            .collect();
    let mut scopes: std::collections::BTreeMap<ScopeId, BuiltScope> = platform
        .scopes
        .iter()
        .map(|scope| {
            (
                scope.id(),
                BuiltScope {
                    id: scope.id(),
                    mode: scope.mode(),
                    units: Vec::new(),
                    sync_buses: Vec::new(),
                    exec_units: 0,
                },
            )
        })
        .collect();

    for domain in &mut platform.domains {
        let domain_scope = domain.execution.scope;
        let mut sync_buses: Vec<SyncBus> = std::mem::take(&mut domain.buses.sync_buses)
            .into_values()
            .collect();
        sync_buses.sort_by(|left, right| left.id.cmp(&right.id));
        if let Some(scope) = domain_scope {
            if let Some(group) = scopes.get_mut(&scope) {
                group.sync_buses.extend(sync_buses);
            }
        }
        for unit in domain.units.inner().all_units() {
            let (id, executable) = {
                let guard = unit
                    .lock()
                    .map_err(|_| "unit registry mutex poisoned".to_string())?;
                (
                    guard.id().clone(),
                    guard.caps().contains(UnitCaps::EXECUTABLE),
                )
            };
            let scope = component_scopes
                .get(&id)
                .copied()
                .flatten()
                .or(domain_scope);
            let Some(scope) = scope else {
                if executable {
                    return Err(format!("executable unit '{}' has no execution scope", id));
                }
                continue;
            };
            let group = scopes.get_mut(&scope).ok_or_else(|| {
                format!("executable unit '{}' references missing scope {scope}", id)
            })?;
            group.units.push(unit);
            if executable {
                group.exec_units += 1;
            }
        }
    }

    let scopes: Vec<BuiltScope> = scopes.into_values().collect();
    Ok(BuiltPlatform {
        platform,
        exec_units,
        scopes,
        checker,
    })
}
