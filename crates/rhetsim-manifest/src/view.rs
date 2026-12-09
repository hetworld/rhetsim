//! Domain-scoped view over an expanded manifest for single-domain boot.
//!
//! A `DomainView` projects exactly one [`DomainPlan`]: unit ids stay
//! domain-local and bus lookups scan only the selected domain's buses. The
//! view never falls back to a parent or child domain, matching the manifest
//! rule that cross-domain references must go through a Boundary.

use crate::expanded::{DomainPlan, ExpandedManifest, ExpandedUnit};
use crate::manifest::{BootDesc, BusDesc, Manifest};
use rhetsim_component::registry::DomainPath;
use rhetsim_core::error::{OmniError, OmniResult};

/// Read-only view of one domain's units and buses.
#[derive(Debug, Clone)]
pub struct DomainView<'a> {
    manifest: &'a ExpandedManifest,
    plan: DomainPlan<'a>,
}

impl<'a> DomainView<'a> {
    /// Select the root domain; validates the whole domain tree.
    pub fn root(manifest: &'a ExpandedManifest) -> OmniResult<Self> {
        let plans = manifest.domain_plan()?;
        let plan = plans
            .into_iter()
            .find(|plan| plan.path.is_root())
            .ok_or_else(|| {
                OmniError::InvalidConfig("expanded manifest has no root domain".into())
            })?;
        Ok(Self { manifest, plan })
    }

    /// Select a domain by its canonical path; validates the whole domain tree.
    pub fn at(manifest: &'a ExpandedManifest, path: &DomainPath) -> OmniResult<Self> {
        let plans = manifest.domain_plan()?;
        let plan = plans
            .into_iter()
            .find(|plan| &plan.path == path)
            .ok_or_else(|| {
                OmniError::InvalidConfig(format!(
                    "expanded manifest has no domain '{}'",
                    path.as_str()
                ))
            })?;
        Ok(Self { manifest, plan })
    }

    /// Platform name.
    pub fn name(&self) -> &'a str {
        &self.manifest.name
    }

    /// Effective boot description for this domain.
    ///
    /// Root falls back to the top-level `[boot]` table; child domains only
    /// see their own `[domains.boot]` declaration.
    pub fn boot(&self) -> Option<&'a BootDesc> {
        if self.plan.path.is_root() {
            self.manifest.root_boot()
        } else {
            self.plan.domain.boot.as_ref()
        }
    }

    /// Domain path.
    pub fn path(&self) -> &DomainPath {
        &self.plan.path
    }

    /// Project this domain into the flat manifest used by legacy builders
    /// such as `DtbBuilder`. The projection never falls back to a sibling or
    /// parent domain.
    pub fn to_manifest(&self) -> Manifest {
        Manifest {
            name: self.name().to_string(),
            templates: Vec::new(),
            units: self
                .units()
                .iter()
                .map(ExpandedUnit::to_unit_desc)
                .collect(),
            buses: self.buses().to_vec(),
            boot: self.boot().cloned().unwrap_or_default(),
            profile: self.manifest.profile.clone(),
        }
    }

    /// Machine-profile data selected by this manifest.
    pub fn profile(&self) -> Option<&'a crate::profile::ProfileDesc> {
        self.manifest.profile.as_ref()
    }

    /// Units declared in this domain, in declaration order.
    pub fn units(&self) -> &'a [ExpandedUnit] {
        &self.plan.domain.units
    }

    /// Buses declared in this domain.
    pub fn buses(&self) -> &'a [BusDesc] {
        &self.plan.domain.buses
    }

    /// Find a unit by its domain-local id.
    pub fn unit(&self, local_id: &str) -> Option<&'a ExpandedUnit> {
        self.plan
            .domain
            .units
            .iter()
            .find(|unit| unit.id == local_id)
    }

    /// First unit of `kind` in declaration order.
    pub fn first_of_kind(&self, kind: &str) -> Option<&'a ExpandedUnit> {
        self.plan.domain.units.iter().find(|unit| unit.kind == kind)
    }

    /// All units of `kind` in declaration order.
    pub fn units_of_kind<'b>(&'b self, kind: &str) -> impl Iterator<Item = &'a ExpandedUnit> + 'b {
        let kind = kind.to_string();
        self.plan
            .domain
            .units
            .iter()
            .filter(move |unit| unit.kind == kind)
    }

    /// Read a u64 config value for a domain-local unit id.
    pub fn unit_config_u64(&self, local_id: &str, key: &str, default: u64) -> u64 {
        self.unit(local_id)
            .and_then(|unit| unit.config.get(key))
            .and_then(|value| value.as_u64())
            .unwrap_or(default)
    }

    /// First memory-target base for a domain-local unit id.
    pub fn target_base(&self, local_id: &str) -> Option<u64> {
        for bus in &self.plan.domain.buses {
            if let BusDesc::Mem { targets, .. } = bus {
                for target in targets {
                    if target.unit == local_id {
                        return Some(target.base);
                    }
                }
            }
        }
        None
    }

    /// First memory-target size for a domain-local unit id, defaulting to one
    /// page when the manifest omits it.
    pub fn target_window(&self, local_id: &str) -> Option<u64> {
        for bus in &self.plan.domain.buses {
            if let BusDesc::Mem { targets, .. } = bus {
                for target in targets {
                    if target.unit == local_id {
                        return Some(target.size.unwrap_or(0x1000));
                    }
                }
            }
        }
        None
    }

    /// First IRQ number connected from a domain-local unit id.
    ///
    /// Returns the first matching connection's `irq` even when it is `None`;
    /// this preserves the historical boot lookup semantics.
    pub fn irq_number(&self, local_id: &str) -> Option<u32> {
        for bus in &self.plan.domain.buses {
            if let BusDesc::Irq { connections, .. } = bus {
                for connection in connections {
                    if connection.from == local_id {
                        return connection.irq;
                    }
                }
            }
        }
        None
    }

    /// First IRQ number connected from a named port of a unit.
    pub fn irq_number_for_port(&self, local_id: &str, port: &str) -> Option<u32> {
        for bus in &self.plan.domain.buses {
            if let BusDesc::Irq { connections, .. } = bus {
                for connection in connections {
                    if connection.from == local_id && connection.port.as_deref() == Some(port) {
                        return connection.irq;
                    }
                }
            }
        }
        None
    }

    /// Whether any memory target in this domain overlaps `[base, base+size)`.
    pub fn targets_overlap(&self, base: u64, size: u64) -> bool {
        let end = base.saturating_add(size);
        self.plan.domain.buses.iter().any(|bus| match bus {
            BusDesc::Mem { targets, .. } => targets.iter().any(|target| {
                let target_end = target.base.saturating_add(target.size.unwrap_or(0x1000));
                target.base < end && base < target_end
            }),
            _ => false,
        })
    }
}
