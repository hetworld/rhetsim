//! Build the platform PowerManager from expanded declarations.
//!
//! Structural and authorization validation runs before realization; this
//! module only resolves domain ids to canonical `DomainPath`s and boundary
//! sides to runtime grants.

use crate::expanded::{DomainPlan, ExpandedManifest};
use rhetsim_component::{BoundaryId, PowerGrant, PowerManager};
use rhetsim_core::error::{OmniError, OmniResult};

/// Resolve `always_on` and `power_grants` into a runtime manager.
pub(crate) fn build_power_manager(
    expanded: &ExpandedManifest,
    plans: &[DomainPlan<'_>],
) -> OmniResult<PowerManager> {
    let domains = plans
        .iter()
        .map(|plan| {
            (
                plan.path.clone(),
                plan.domain.always_on,
                plan.domain.initial_power,
            )
        })
        .collect::<Vec<_>>();
    let mut grants = Vec::with_capacity(expanded.power_grants.len());
    for desc in &expanded.power_grants {
        let boundary = expanded.boundary(&desc.boundary).ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "power grant references unknown boundary '{}'",
                desc.boundary
            ))
        })?;
        let side = boundary.sides.get(desc.side.index()).ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "power grant for boundary '{}' references side {} but the boundary declares {} sides",
                desc.boundary,
                desc.side.name(),
                boundary.sides.len()
            ))
        })?;
        let requester_plan = plans
            .iter()
            .find(|plan| plan.domain.id == side.domain)
            .ok_or_else(|| {
                OmniError::InvalidConfig(format!(
                    "power grant for boundary '{}' side {}: unknown requester domain '{}'",
                    desc.boundary,
                    desc.side.name(),
                    side.domain
                ))
            })?;
        let target_plan = plans
            .iter()
            .find(|plan| plan.domain.id == desc.target)
            .ok_or_else(|| {
                OmniError::InvalidConfig(format!(
                    "power grant for boundary '{}' references unknown target domain '{}'",
                    desc.boundary, desc.target
                ))
            })?;
        grants.push(PowerGrant {
            boundary: BoundaryId::new(boundary.id.clone()),
            side: desc.side,
            requester: requester_plan.path.clone(),
            target: target_plan.path.clone(),
            actions: desc.actions.iter().copied().collect(),
        });
    }
    Ok(PowerManager::with_initial(domains, grants))
}
