//! Composite expansion (A5).
//!
//! A component class may declare a child domain template and ports. Every
//! instance of that class stays in its parent domain as the composite owner;
//! expansion adds one child domain directly under the parent and one
//! composite-owned boundary per port.

use crate::expanded::{
    BoundaryDesc, BoundaryOwner, BoundarySideDesc, BoundarySync, DomainDesc, ExpandedManifest,
    ExpandedUnit,
};
use crate::manifest::BusDesc;
use rhetsim_component::registry::DomainPath;
use rhetsim_component::ExecutionBinding;
use rhetsim_component::{BoundaryKind, ComponentCatalog, CompositePortDesc};
use rhetsim_core::error::{OmniError, OmniResult};
use serde::Deserialize;
use std::collections::BTreeSet;

/// Domain template fields accepted from a component class (no id/parent).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DomainTemplate {
    #[serde(default)]
    execution: ExecutionBinding,
    #[serde(default)]
    always_on: bool,
    #[serde(default = "default_initial_power")]
    initial_power: rhetsim_component::DomainPowerState,
    #[serde(default)]
    wake: Vec<crate::expanded::WakeSourceDesc>,
    #[serde(default)]
    boot: Option<crate::manifest::BootDesc>,
    #[serde(default)]
    units: Vec<ExpandedUnit>,
    #[serde(default)]
    buses: Vec<BusDesc>,
}

/// Expand every composite component instance into a child domain and ports.
///
/// Expansion is idempotence-guarded: a generated domain or boundary id that
/// already exists is an error rather than a silent overwrite.
pub fn expand_composites(
    expanded: &ExpandedManifest,
    catalog: &ComponentCatalog,
) -> OmniResult<ExpandedManifest> {
    let mut result = expanded.clone();
    let mut domain_ids: BTreeSet<String> = result.domains.iter().map(|d| d.id.clone()).collect();
    let mut boundary_ids: BTreeSet<String> = result
        .boundaries
        .iter()
        .map(|boundary| boundary.id.clone())
        .collect();
    let parent_domains: Vec<DomainDesc> = result.domains.clone();

    for domain in &parent_domains {
        for unit in &domain.units {
            let Some(class) = catalog.get(&unit.kind) else {
                continue;
            };
            let Some(composite) = &class.composite else {
                continue;
            };
            let child_id = child_domain_id(&domain.id, &unit.id);
            if !domain_ids.insert(child_id.clone()) {
                return Err(OmniError::InvalidConfig(format!(
                    "composite unit '{}' in domain '{}' would create existing domain '{}'",
                    unit.id, domain.id, child_id
                )));
            }
            let template: DomainTemplate = serde_json::from_value(composite.child_domain.clone())
                .map_err(|error| {
                OmniError::InvalidConfig(format!(
                    "component class '{}': invalid composite child domain: {error}",
                    unit.kind
                ))
            })?;
            let child_units: BTreeSet<&str> =
                template.units.iter().map(|unit| unit.id.as_str()).collect();
            let mut boundaries = Vec::with_capacity(composite.ports.len());
            for port in &composite.ports {
                let boundary_id = format!("{child_id}.{}", port.suffix);
                if !boundary_ids.insert(boundary_id.clone()) {
                    return Err(OmniError::InvalidConfig(format!(
                        "composite unit '{}' would create existing boundary '{boundary_id}'",
                        unit.id
                    )));
                }
                boundaries.push(port_boundary(
                    &boundary_id,
                    &domain.id,
                    &child_id,
                    &unit.id,
                    &child_units,
                    port,
                )?);
            }
            result.domains.push(DomainDesc {
                id: child_id.clone(),
                parent: Some(domain.id.clone()),
                execution: template.execution,
                always_on: template.always_on,
                initial_power: template.initial_power,
                wake: template.wake,
                boot: template.boot,
                units: template.units,
                buses: template.buses,
            });
            result.boundaries.extend(boundaries);
        }
    }
    Ok(result)
}

fn default_initial_power() -> rhetsim_component::DomainPowerState {
    rhetsim_component::DomainPowerState::On
}

fn child_domain_id(parent: &str, unit: &str) -> String {
    if DomainPath::new(parent).is_root() {
        unit.to_string()
    } else {
        format!("{parent}.{unit}")
    }
}

fn port_boundary(
    boundary_id: &str,
    parent_domain: &str,
    child_domain: &str,
    owner_unit: &str,
    child_units: &BTreeSet<&str>,
    port: &CompositePortDesc,
) -> OmniResult<BoundaryDesc> {
    let (view_a, view_b) = match (port.kind, port.declarative) {
        (BoundaryKind::PcieFunction, false) => {
            let child_view = port.child_view.as_deref().ok_or_else(|| {
                OmniError::InvalidConfig(format!(
                    "composite port '{boundary_id}' is a pcie_function and requires child_view"
                ))
            })?;
            if !child_units.contains(child_view) {
                return Err(OmniError::InvalidConfig(format!(
                    "composite port '{boundary_id}': child_view '{child_view}' is not a unit in domain '{child_domain}'"
                )));
            }
            (Some(owner_unit.to_string()), Some(child_view.to_string()))
        }
        (BoundaryKind::Channel, true) => (None, None),
        (kind, _) => {
            return Err(OmniError::NotSupported(if kind == BoundaryKind::Channel {
                "composite channel ports must be declarative in A5"
            } else {
                "only pcie_function and declarative channel composite ports are supported in A5"
            }));
        }
    };
    let side = |domain: &str, view: Option<String>| BoundarySideDesc {
        domain: domain.to_string(),
        view,
        bus: None,
        window_base: 0,
        window_size: 0,
        irq: None,
        irq_sink: None,
    };
    Ok(BoundaryDesc {
        id: boundary_id.to_string(),
        kind: port.kind,
        owner: BoundaryOwner::Composite,
        owner_unit: Some(owner_unit.to_string()),
        sync: BoundarySync::default(),
        declarative: port.declarative,
        sides: vec![side(parent_domain, view_a), side(child_domain, view_b)],
        ..BoundaryDesc::default()
    })
}
