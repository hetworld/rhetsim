//! Expander — count expansion, reference rewriting and root-domain wrapping.
//!
//! `expand` produces the v2 runtime-facing manifest. `expand_v1` preserves the
//! old count-only behavior used by `--flatten` and by the author validator.

use crate::expanded::{DomainDesc, ExpandedManifest, ExpandedUnit};
use crate::manifest::{BusDesc, CountSpec, Manifest, UnitDesc};
use rhetsim_component::ExecutionBinding;
use rhetsim_core::error::{OmniError, OmniResult};
use std::collections::{BTreeMap, HashSet};

/// Manifest expander.
pub struct Expander;

impl Default for Expander {
    fn default() -> Self {
        Self::new()
    }
}

impl Expander {
    /// Create an expander.
    pub fn new() -> Self {
        Self
    }

    /// Expand an author manifest into the v2 runtime manifest.
    pub fn expand(&self, manifest: &Manifest) -> OmniResult<ExpandedManifest> {
        reject_unsupported(manifest)?;

        let mut aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut units: Vec<ExpandedUnit> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for desc in &manifest.units {
            let expanded = expand_unit(desc)?;
            let ids: Vec<String> = expanded.iter().map(|unit| unit.id.clone()).collect();
            aliases.insert(desc.id.clone(), ids);
            for unit in expanded {
                if !seen.insert(unit.id.clone()) {
                    return Err(OmniError::InvalidConfig(format!(
                        "count expansion generated duplicate unit id '{}'",
                        unit.id
                    )));
                }
                units.push(unit);
            }
        }

        for unit in &mut units {
            unit.depends_on = rewrite_list(&unit.depends_on, &aliases)?;
        }

        let buses = manifest
            .buses
            .iter()
            .map(|bus| rewrite_bus(bus, &aliases))
            .collect::<OmniResult<Vec<_>>>()?;

        Ok(ExpandedManifest {
            schema_version: crate::expanded::EXPANDED_SCHEMA_VERSION,
            name: manifest.name.clone(),
            boot: manifest.boot.clone(),
            domains: vec![DomainDesc {
                id: "root".to_string(),
                parent: None,
                execution: ExecutionBinding::Inherit,
                always_on: false,
                initial_power: rhetsim_component::DomainPowerState::On,
                wake: Vec::new(),
                boot: None,
                units,
                buses,
            }],
            boundaries: Vec::new(),
            power_grants: Vec::new(),
            profile: manifest.profile.clone(),
        })
    }

    /// Expand an author manifest and component-declared composites.
    pub fn expand_with_catalog(
        &self,
        manifest: &Manifest,
        catalog: &rhetsim_component::ComponentCatalog,
    ) -> OmniResult<ExpandedManifest> {
        let expanded = self.expand(manifest)?;
        crate::composite::expand_composites(&expanded, catalog)
    }

    /// Old v1 count-only expansion, kept for `--flatten` and author validation.
    pub fn expand_v1(&self, manifest: &Manifest) -> OmniResult<Manifest> {
        let mut expanded = manifest.clone();
        expanded.units = manifest.units.iter().flat_map(expand_unit_v1).collect();
        Ok(expanded)
    }
}

fn reject_unsupported(manifest: &Manifest) -> OmniResult<()> {
    if !manifest.templates.is_empty() {
        return Err(OmniError::NotSupported(
            "manifest templates are not expanded in A1",
        ));
    }
    for unit in &manifest.units {
        reject_unit(unit)?;
    }
    Ok(())
}

fn reject_unit(unit: &UnitDesc) -> OmniResult<()> {
    if unit.template.is_some() {
        return Err(OmniError::NotSupported(
            "unit templates are not expanded in A1",
        ));
    }
    if !unit.sub_units.is_empty() {
        return Err(OmniError::NotSupported(
            "composite sub_units are not expanded in A1",
        ));
    }
    Ok(())
}

fn count_instances(count: &Option<CountSpec>) -> OmniResult<(u32, u32)> {
    match count {
        None => Ok((0, 1)),
        Some(CountSpec::Fixed(n)) => Ok((0, *n)),
        Some(CountSpec::Range { from, to }) => {
            if from > to {
                return Err(OmniError::InvalidConfig(format!(
                    "count range {from}..{to} is empty or reversed"
                )));
            }
            Ok((*from, to.saturating_sub(*from) + 1))
        }
    }
}

fn expand_unit(desc: &UnitDesc) -> OmniResult<Vec<ExpandedUnit>> {
    let (offset, count) = count_instances(&desc.count)?;
    let mut units = Vec::with_capacity(count as usize);
    for index in 0..count {
        let id = if desc.count.is_some() {
            format!("{}[{}]", desc.id, offset + index)
        } else {
            desc.id.clone()
        };
        units.push(ExpandedUnit {
            id,
            kind: desc.kind.clone(),
            backend: desc.backend,
            timing: desc.timing,
            fidelity: desc.fidelity,
            config: desc.config.clone(),
            execution: desc.execution,
            depends_on: desc.depends_on.clone(),
        });
    }
    Ok(units)
}

fn expand_unit_v1(desc: &UnitDesc) -> Vec<UnitDesc> {
    match &desc.count {
        None => vec![desc.clone()],
        Some(CountSpec::Fixed(n)) => (0..*n)
            .map(|index| {
                let mut expanded = desc.clone();
                expanded.id = format!("{}[{}]", desc.id, index);
                expanded.count = None;
                expanded
            })
            .collect(),
        Some(CountSpec::Range { from, to }) => (*from..=*to)
            .map(|index| {
                let mut expanded = desc.clone();
                expanded.id = format!("{}[{}]", desc.id, index);
                expanded.count = None;
                expanded
            })
            .collect(),
    }
}

fn expand_ref(reference: &str, aliases: &BTreeMap<String, Vec<String>>) -> OmniResult<Vec<String>> {
    if let Some(ids) = aliases.get(reference) {
        return Ok(ids.clone());
    }
    for (base, ids) in aliases {
        if let Some(suffix) = reference.strip_prefix(base.as_str()) {
            if suffix.starts_with('.') || suffix.starts_with('#') {
                return Ok(ids.iter().map(|id| format!("{id}{suffix}")).collect());
            }
        }
    }
    Ok(vec![reference.to_string()])
}

fn rewrite_singular(
    reference: &str,
    aliases: &BTreeMap<String, Vec<String>>,
) -> OmniResult<String> {
    let expanded = expand_ref(reference, aliases)?;
    match expanded.as_slice() {
        [id] => Ok(id.clone()),
        _ => Err(OmniError::InvalidConfig(format!(
            "reference '{reference}' is ambiguous after count expansion; use explicit instance ids"
        ))),
    }
}

fn rewrite_list(
    references: &[String],
    aliases: &BTreeMap<String, Vec<String>>,
) -> OmniResult<Vec<String>> {
    let mut expanded = Vec::new();
    for reference in references {
        expanded.extend(expand_ref(reference, aliases)?);
    }
    Ok(expanded)
}

fn rewrite_bus(bus: &BusDesc, aliases: &BTreeMap<String, Vec<String>>) -> OmniResult<BusDesc> {
    let mut bus = bus.clone();
    match &mut bus {
        BusDesc::Mem {
            initiators,
            targets,
            ..
        } => {
            *initiators = rewrite_list(initiators, aliases)?;
            for target in targets {
                target.unit = rewrite_singular(&target.unit, aliases)?;
                if let Some(visible_to) = &mut target.visible_to {
                    *visible_to = rewrite_list(visible_to, aliases)?;
                }
            }
        }
        BusDesc::Irq { connections, .. } => {
            for connection in connections {
                connection.from = rewrite_singular(&connection.from, aliases)?;
                connection.to = rewrite_singular(&connection.to, aliases)?;
            }
        }
        BusDesc::Data {
            producers,
            consumers,
            ..
        } => {
            *producers = rewrite_list(producers, aliases)?;
            *consumers = rewrite_list(consumers, aliases)?;
        }
        BusDesc::Sync { participants, .. } => {
            *participants = rewrite_list(participants, aliases)?;
        }
        BusDesc::Pcie {
            root_complex,
            endpoints,
            ..
        } => {
            *root_complex = rewrite_singular(root_complex, aliases)?;
            for endpoint in endpoints {
                endpoint.unit = rewrite_singular(&endpoint.unit, aliases)?;
            }
        }
        BusDesc::Reset { connections, .. } => {
            for connection in connections {
                connection.from = rewrite_singular(&connection.from, aliases)?;
                connection.to = rewrite_singular(&connection.to, aliases)?;
            }
        }
        BusDesc::Power { connections, .. } => {
            for connection in connections {
                connection.controller = rewrite_singular(&connection.controller, aliases)?;
                connection.target = rewrite_singular(&connection.target, aliases)?;
            }
        }
        BusDesc::Interconnect { nodes, .. } => {
            *nodes = rewrite_list(nodes, aliases)?;
        }
    }
    Ok(bus)
}
