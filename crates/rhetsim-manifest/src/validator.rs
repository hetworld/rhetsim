//! Validator — static manifest validation.
//!
//! Flat manifests are checked for duplicate ids, dangling bus/IRQ references
//! and overlapping memory maps. Layered manifests additionally check that
//! every CPU unit resolves to an implemented CPU profile and that the board
//! DTB (or DTS) describes each hart consistently: the SoC `isa` is a common
//! baseline and every hart's `riscv,isa` must be a subset of its profile's
//! `dts_isa`.

use crate::dtb;
use crate::expanded::{
    BoundaryDesc, BoundarySync, DomainPlan, ExpandedManifest, ExpandedUnit,
    EXPANDED_SCHEMA_VERSION, MIN_BOUNDARY_WINDOW_SIZE,
};
use crate::expander::Expander;
use crate::layers::ResolvedLayers;
use crate::manifest::{BootDesc, BusDesc, Manifest, UnitDesc};
use rhetsim_component::catalog::ComponentCatalog;
use rhetsim_component::registry::DomainPath;
use rhetsim_component::{
    BoundaryCapabilities, BoundaryKind, DomainPowerState, ExecutionBinding, PowerAction,
};
use rhetsim_core::error::OmniResult;
use rhetsim_core::unit::{BootStep, UnitCaps};
use rhetsim_riscv_isa::RiscvCpuType;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Default, Clone)]
pub struct ValidationReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Address ranges keyed by `(domain path, bus id)`; the label names the
/// target or boundary side.
type AddressRanges = HashMap<(String, String), Vec<(u64, u64, String)>>;

pub struct Validator;

impl Default for Validator {
    fn default() -> Self {
        Self::new()
    }
}

impl Validator {
    pub fn new() -> Self {
        Self
    }

    pub fn validate(&self, manifest: &Manifest) -> OmniResult<ValidationReport> {
        let mut report = ValidationReport::default();

        if manifest.name.is_empty() {
            report.errors.push("manifest.name is empty".into());
        }
        if manifest.units.is_empty() {
            report.warnings.push("manifest.units is empty".into());
        }

        self.check_duplicates(manifest, &mut report)?;
        let ids = unit_ids(manifest);
        let templates: HashSet<&str> = manifest
            .templates
            .iter()
            .map(|unit| unit.id.as_str())
            .collect();
        self.check_references(manifest, &ids, &templates, &mut report);
        self.check_addresses(manifest, &mut report);

        Ok(report)
    }

    /// Validate a layered composition: the structural checks plus SoC profile
    /// and DTB ISA consistency.
    pub fn validate_layered(&self, resolved: &ResolvedLayers) -> OmniResult<ValidationReport> {
        let mut report = self.validate(&resolved.manifest)?;
        self.check_layer_consistency(resolved, &mut report);
        Ok(report)
    }

    /// Validate an expanded v2 manifest: domain tree, per-domain namespaces,
    /// local references and cross-domain isolation.
    pub fn validate_expanded(&self, manifest: &ExpandedManifest) -> OmniResult<ValidationReport> {
        let mut report = ValidationReport::default();
        if manifest.schema_version != EXPANDED_SCHEMA_VERSION {
            report.errors.push(format!(
                "expanded manifest schema_version must be {EXPANDED_SCHEMA_VERSION}, found {}",
                manifest.schema_version
            ));
        }
        if manifest.name.is_empty() {
            report.errors.push("expanded manifest name is empty".into());
        }

        let plans = match manifest.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                report.errors.push(error.to_string());
                return Ok(report);
            }
        };

        if let Err(error) = manifest.check_boot_selection() {
            report.errors.push(error.to_string());
        }
        self.check_boot_desc(&manifest.boot, "boot", &mut report, false);
        for plan in &plans {
            if let Some(boot) = &plan.domain.boot {
                self.check_boot_desc(
                    boot,
                    &format!("domain '{}' boot", plan.path.as_str()),
                    &mut report,
                    true,
                );
            }
        }

        let domain_ids: Vec<(DomainPath, HashSet<String>)> = plans
            .iter()
            .map(|plan| {
                (
                    plan.path.clone(),
                    plan.domain
                        .units
                        .iter()
                        .map(|unit| unit.id.clone())
                        .collect(),
                )
            })
            .collect();

        for plan in &plans {
            let path = &plan.path;
            let mut local_units = HashSet::new();
            for unit in &plan.domain.units {
                if !local_units.insert(unit.id.clone()) {
                    report.errors.push(format!(
                        "domain '{}' has duplicate unit id '{}'",
                        path.as_str(),
                        unit.id
                    ));
                }
            }
            let mut local_buses = HashSet::new();
            for bus in &plan.domain.buses {
                if !local_buses.insert(bus.id().to_string()) {
                    report.errors.push(format!(
                        "domain '{}' has duplicate bus id '{}'",
                        path.as_str(),
                        bus.id()
                    ));
                }
            }

            for unit in &plan.domain.units {
                for dependency in &unit.depends_on {
                    if local_units.contains(dependency) {
                        continue;
                    }
                    let other = cross_domain_match(dependency, path, &domain_ids);
                    match other {
                        Some(other) => report.errors.push(format!(
                            "domain '{}': unit '{}' depends on '{dependency}' (matches a unit in domain '{}'); cross-domain references must go through a Boundary (not supported yet)",
                            path.as_str(),
                            unit.id,
                            other.as_str()
                        )),
                        None => report.errors.push(format!(
                            "domain '{}': unit '{}' depends on unknown unit '{dependency}'",
                            path.as_str(),
                            unit.id
                        )),
                    }
                }
            }

            for bus in &plan.domain.buses {
                let bus_id = bus.id().to_string();
                visit_bus_refs(bus, |field, reference, signal| {
                    let exists = if signal {
                        reference_exists(reference, &local_units)
                    } else {
                        local_units.contains(reference)
                    };
                    if exists {
                        return;
                    }
                    let other = cross_domain_match(reference, path, &domain_ids);
                    match other {
                        Some(other) => report.errors.push(format!(
                            "domain '{}': bus '{bus_id}' references '{reference}' in {field} (matches a unit in domain '{}'); cross-domain references must go through a Boundary (not supported yet)",
                            path.as_str(),
                            other.as_str()
                        )),
                        None => report.errors.push(format!(
                            "domain '{}': bus '{bus_id}' references unknown unit '{reference}' in {field}",
                            path.as_str()
                        )),
                    }
                });
            }

            self.check_expanded_addresses(
                plan.domain.units.as_slice(),
                path,
                &plan.domain.buses,
                &mut report,
            );
        }

        self.check_boundaries(manifest, &plans, &mut report);
        self.check_power_grants(manifest, &plans, &mut report);
        self.check_boot_sequence(manifest, &plans, &mut report);

        Ok(report)
    }

    /// Catalog-dependent expanded checks: execution binding, Passive domains
    /// and singleton policy. Unknown kinds remain warnings at realize time.
    pub fn validate_expanded_with_catalog(
        &self,
        manifest: &ExpandedManifest,
        catalog: &ComponentCatalog,
    ) -> OmniResult<ValidationReport> {
        let mut report = self.validate_expanded(manifest)?;
        if !report.is_ok() {
            return Ok(report);
        }
        let plans = match manifest.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                report.errors.push(error.to_string());
                return Ok(report);
            }
        };

        for plan in &plans {
            let path = &plan.path;
            let mut singletons: HashMap<&str, &str> = HashMap::new();
            for unit in &plan.domain.units {
                let Some(class) = catalog.get(&unit.kind) else {
                    continue;
                };
                let resolved = ExecutionBinding::resolve(
                    plan.execution,
                    unit.execution,
                    class.default_execution,
                );
                let qualified = path.qualify(&unit.id);
                if let Err(message) = (class.validate_config)(&unit.config) {
                    report.errors.push(format!(
                        "unit '{}' (kind '{}'): invalid config: {message}",
                        qualified, unit.kind
                    ));
                }
                if plan.execution == ExecutionBinding::Passive
                    && class.caps.contains(UnitCaps::EXECUTABLE)
                {
                    report.errors.push(format!(
                        "domain '{}' is Passive but contains executable unit '{}'",
                        path.as_str(),
                        qualified
                    ));
                } else if resolved == ExecutionBinding::Passive
                    && class.caps.contains(UnitCaps::EXECUTABLE)
                {
                    report.errors.push(format!(
                        "unit '{}' is executable but its execution binding is Passive",
                        qualified
                    ));
                }
                if class.singleton {
                    if let Some(previous) = singletons.insert(class.kind.as_str(), unit.id.as_str())
                    {
                        report.errors.push(format!(
                            "singleton component '{}' is instantiated more than once in domain '{}' ('{}' and '{}')",
                            class.kind,
                            path.as_str(),
                            previous,
                            unit.id
                        ));
                    }
                }
            }
        }

        for boundary in &manifest.boundaries {
            for (index, side) in boundary.sides.iter().enumerate() {
                let Some(sink_id) = side.irq_sink.as_deref() else {
                    continue;
                };
                let side_name = if index == 0 { "a" } else { "b" };
                let Some(plan) = plans.iter().find(|plan| plan.domain.id == side.domain) else {
                    continue;
                };
                let Some(unit) = plan.domain.units.iter().find(|unit| unit.id == sink_id) else {
                    continue;
                };
                let Some(class) = catalog.get(&unit.kind) else {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: irq_sink '{}' has unknown kind '{}'",
                        boundary.id, sink_id, unit.kind
                    ));
                    continue;
                };
                if !class.caps.contains(UnitCaps::IRQ_SINK) {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: irq_sink '{}' (kind '{}') does not declare IRQ_SINK",
                        boundary.id, sink_id, unit.kind
                    ));
                }
            }
        }

        Ok(report)
    }

    /// Validate one boot description without touching the filesystem.
    fn check_boot_desc(
        &self,
        boot: &BootDesc,
        label: &str,
        report: &mut ValidationReport,
        warn_empty: bool,
    ) {
        for (field, value) in [
            ("firmware", &boot.firmware),
            ("kernel", &boot.kernel),
            ("initrd", &boot.initrd),
            ("dtb", &boot.dtb),
        ] {
            if value.as_deref().is_some_and(str::is_empty) {
                report
                    .errors
                    .push(format!("{label}: {field} path is empty"));
            }
        }
        if boot.kernel.is_none() {
            if boot.initrd.is_some() || boot.initrd_addr.is_some() {
                report
                    .warnings
                    .push(format!("{label}: initrd is declared without a kernel"));
            }
            if boot.append.is_some() {
                report
                    .warnings
                    .push(format!("{label}: append is declared without a kernel"));
            }
        }
        if warn_empty && boot.is_empty() {
            report
                .warnings
                .push(format!("{label}: boot description is empty"));
        }
    }

    /// Validate initial domain power, wake declarations and boot steps.
    fn check_boot_sequence(
        &self,
        manifest: &ExpandedManifest,
        plans: &[DomainPlan<'_>],
        report: &mut ValidationReport,
    ) {
        for plan in plans {
            if plan.domain.always_on && plan.domain.initial_power == DomainPowerState::Off {
                report.errors.push(format!(
                    "domain '{}': always_on cannot start in state off",
                    plan.path.as_str()
                ));
            }
            if !matches!(
                plan.domain.initial_power,
                DomainPowerState::On | DomainPowerState::Off
            ) {
                report.errors.push(format!(
                    "domain '{}': initial_power must be on or off",
                    plan.path.as_str()
                ));
            }
            for source in &plan.domain.wake {
                match source.channel.as_deref() {
                    None => report.warnings.push(format!(
                        "domain '{}': empty wake source is a declaration only",
                        plan.path.as_str()
                    )),
                    Some(id) => match manifest.boundary(id) {
                        None => report.errors.push(format!(
                            "domain '{}': wake channel '{id}' does not exist",
                            plan.path.as_str()
                        )),
                        Some(boundary) if boundary.kind != BoundaryKind::Channel => {
                            report.errors.push(format!(
                                "domain '{}': wake source '{id}' is not a channel boundary",
                                plan.path.as_str()
                            ));
                        }
                        Some(_) => report.warnings.push(format!(
                            "domain '{}': wake channel '{id}' is a declaration in A5",
                            plan.path.as_str()
                        )),
                    },
                }
            }
        }

        let root_initial = manifest
            .root()
            .map(|root| root.initial_power)
            .unwrap_or(DomainPowerState::On);
        if let Some(boot) = manifest.root_boot() {
            Self::check_sequence_steps(manifest, plans, &boot.sequence, "root", report);
            if root_initial == DomainPowerState::Off
                && !boot
                    .sequence
                    .iter()
                    .any(|step| matches!(step, BootStep::Release { domain } if domain == "root"))
            {
                report.errors.push(
                    "root domain starts Off but the boot sequence never releases it".to_string(),
                );
            }
        } else if root_initial == DomainPowerState::Off {
            report.errors.push(
                "root domain starts Off but declares no boot sequence to release it".to_string(),
            );
        }

        for plan in plans {
            let Some(boot) = &plan.domain.boot else {
                continue;
            };
            if boot.sequence.is_empty() || plan.path.is_root() {
                continue;
            }
            report.warnings.push(format!(
                "domain '{}': boot sequence is validated but only the root sequence is executed",
                plan.path.as_str()
            ));
            Self::check_sequence_steps(manifest, plans, &boot.sequence, plan.path.as_str(), report);
        }
    }

    fn check_sequence_steps(
        manifest: &ExpandedManifest,
        plans: &[DomainPlan<'_>],
        steps: &[BootStep],
        label: &str,
        report: &mut ValidationReport,
    ) {
        for (index, step) in steps.iter().enumerate() {
            let step_label = format!("{label} boot step {index}");
            let domain = match step {
                BootStep::PowerOn { domain }
                | BootStep::PowerOff { domain }
                | BootStep::Reset { domain }
                | BootStep::LoadFirmware { domain }
                | BootStep::Release { domain } => domain,
                BootStep::WaitReady { domain, .. } => domain,
                BootStep::Delay { .. } => continue,
            };
            let Some(plan) = plans.iter().find(|plan| plan.domain.id == *domain) else {
                report
                    .errors
                    .push(format!("{step_label}: unknown target domain '{domain}'"));
                continue;
            };
            let BootStep::WaitReady {
                boundary: boundary_id,
                side,
                register,
                timeout_steps,
                ..
            } = step
            else {
                continue;
            };
            if *timeout_steps == 0 {
                report
                    .errors
                    .push(format!("{step_label}: timeout_steps must be non-zero"));
            }
            if *register >= 8 {
                report.errors.push(format!(
                    "{step_label}: register {register} is outside the channel DATA window 0..8"
                ));
            }
            let Some(boundary) = manifest.boundary(boundary_id) else {
                report.errors.push(format!(
                    "{step_label}: wait_ready boundary '{boundary_id}' does not exist"
                ));
                continue;
            };
            if boundary.kind != BoundaryKind::Channel {
                report.errors.push(format!(
                    "{step_label}: wait_ready requires a channel boundary, '{}' is {}",
                    boundary.id,
                    boundary.kind.name()
                ));
                continue;
            }
            if boundary.declarative {
                report.errors.push(format!(
                    "{step_label}: wait_ready cannot poll declarative channel '{}'",
                    boundary.id
                ));
                continue;
            }
            let Some(side_desc) = boundary.sides.get(side.index()) else {
                report.errors.push(format!(
                    "{step_label}: boundary '{}' has no side {}",
                    boundary.id,
                    side.name()
                ));
                continue;
            };
            if side_desc.domain != plan.domain.id {
                report.errors.push(format!(
                    "{step_label}: boundary '{}' side {} belongs to domain '{}', not '{}'",
                    boundary.id,
                    side.name(),
                    side_desc.domain,
                    domain
                ));
            }
        }
    }

    /// Validate platform-owned boundaries: two distinct side domains, local
    /// view ids, memory windows and IRQ sinks.
    fn check_boundaries(
        &self,
        manifest: &ExpandedManifest,
        plans: &[DomainPlan<'_>],
        report: &mut ValidationReport,
    ) {
        if manifest.boundaries.is_empty() {
            return;
        }

        let mut manifest_ranges: AddressRanges = HashMap::new();
        for plan in plans {
            for bus in &plan.domain.buses {
                let BusDesc::Mem {
                    id,
                    overlap,
                    targets,
                    ..
                } = bus
                else {
                    continue;
                };
                if *overlap {
                    continue;
                }
                for target in targets {
                    let size = target.size.or_else(|| {
                        plan.domain
                            .units
                            .iter()
                            .find(|unit| unit.id == target.unit)
                            .and_then(expanded_unit_size)
                    });
                    let Some(size) = size else {
                        continue;
                    };
                    let Some(end) = target.base.checked_add(size) else {
                        continue;
                    };
                    manifest_ranges
                        .entry((plan.path.as_str().to_string(), id.clone()))
                        .or_default()
                        .push((target.base, end, target.unit.clone()));
                }
            }
        }

        let mut seen_ids = HashSet::new();
        let mut seen_views: HashMap<String, HashSet<String>> = HashMap::new();
        let mut boundary_ranges: AddressRanges = HashMap::new();
        let mut seen_dma_ports: HashSet<String> = HashSet::new();

        for boundary in &manifest.boundaries {
            if boundary.id.is_empty() {
                report.errors.push("boundary id is empty".into());
                continue;
            }
            if !seen_ids.insert(boundary.id.clone()) {
                report.errors.push(format!(
                    "boundary '{}' is declared more than once",
                    boundary.id
                ));
            }
            if boundary.sync != BoundarySync::Synchronous {
                report.errors.push(format!(
                    "boundary '{}' uses sync = '{}'; only synchronous boundaries are implemented in F1.5",
                    boundary.id,
                    boundary.sync.name()
                ));
            }
            let pcie = boundary.kind == BoundaryKind::PcieFunction;
            if boundary.declarative && boundary.kind != BoundaryKind::Channel {
                report.errors.push(format!(
                    "boundary '{}' uses declarative = true with kind '{}'; only channel boundaries support it",
                    boundary.id,
                    boundary.kind.name()
                ));
            }
            if pcie {
                if !boundary.owner.is_composite() {
                    report.errors.push(format!(
                        "boundary '{}' is a pcie_function and requires owner = 'composite'",
                        boundary.id
                    ));
                }
            } else if !boundary.owner.is_platform()
                && !(boundary.owner.is_composite() && boundary.owner_unit.is_some())
            {
                report.errors.push(format!(
                    "boundary '{}' uses owner = '{}'; only platform-owned boundaries (or composite-owned boundaries with owner_unit) are implemented for kind '{}'",
                    boundary.id,
                    boundary.owner.name(),
                    boundary.kind.name()
                ));
            }
            if boundary.sides.len() != 2 {
                report.errors.push(format!(
                    "boundary '{}' must declare exactly two sides, found {}",
                    boundary.id,
                    boundary.sides.len()
                ));
                continue;
            }

            let mut side_domains = HashSet::new();
            for (index, side) in boundary.sides.iter().enumerate() {
                let side_name = if index == 0 { "a" } else { "b" };
                let Some(plan) = plans.iter().find(|plan| plan.domain.id == side.domain) else {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: unknown domain '{}'",
                        boundary.id, side.domain
                    ));
                    continue;
                };
                if !side_domains.insert(side.domain.clone()) {
                    report.errors.push(format!(
                        "boundary '{}' sides must be in distinct domains; both use '{}'",
                        boundary.id, side.domain
                    ));
                }

                let viewless = matches!(
                    boundary.kind,
                    BoundaryKind::FabricPort
                        | BoundaryKind::TranslationDomain
                        | BoundaryKind::IrqDomain
                        | BoundaryKind::SecurityDomain
                );
                if viewless {
                    if side.bus.is_some() || side.irq.is_some() || side.irq_sink.is_some() {
                        report.errors.push(format!(
                            "boundary '{}' ({}) sides do not take bus/irq/irq_sink",
                            boundary.id,
                            boundary.kind.name()
                        ));
                    }
                    continue;
                }

                if pcie {
                    if index == 0 && side.domain != "root" {
                        report.errors.push(format!(
                            "boundary '{}' is a pcie_function; side a must be the root host domain",
                            boundary.id
                        ));
                    }
                    if index == 1 && side.domain == "root" {
                        report.errors.push(format!(
                            "boundary '{}' is a pcie_function; side b must be a child device domain",
                            boundary.id
                        ));
                    }
                    if side.bus.is_some() || side.irq.is_some() || side.irq_sink.is_some() {
                        report.errors.push(format!(
                            "boundary '{}' is a pcie_function; sides do not take bus/irq/irq_sink (the adapter owns the PCI data paths)",
                            boundary.id
                        ));
                    }
                    let view = boundary.view_id(side);
                    if view.is_empty() {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: view id is empty",
                            boundary.id
                        ));
                    } else if !plan.domain.units.iter().any(|unit| unit.id == view) {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: view '{view}' must name a unit in domain '{}'",
                            boundary.id,
                            plan.path.as_str()
                        ));
                    }
                    // The PCIe data paths are declarative in F1.12: no
                    // window, bus or IRQ-line validation applies.
                    continue;
                }
                if boundary.declarative {
                    if side.bus.is_some() || side.irq.is_some() || side.irq_sink.is_some() {
                        report.errors.push(format!(
                            "boundary '{}' is declarative; sides do not take bus/irq/irq_sink (the adapter owns the data path)",
                            boundary.id
                        ));
                    }
                    // Declarative channels carry no side windows or views.
                    continue;
                }

                let view = boundary.view_id(side);
                if view.is_empty() {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: view id is empty",
                        boundary.id
                    ));
                } else {
                    if plan.domain.units.iter().any(|unit| unit.id == view) {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: view '{}' collides with a unit in domain '{}'",
                            boundary.id,
                            view,
                            plan.path.as_str()
                        ));
                    }
                    if !seen_views
                        .entry(plan.path.as_str().to_string())
                        .or_default()
                        .insert(view.clone())
                    {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: view '{}' is already used by another boundary in domain '{}'",
                            boundary.id,
                            view,
                            plan.path.as_str()
                        ));
                    }
                }

                let size = side.window_size;
                if size < MIN_BOUNDARY_WINDOW_SIZE {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: window_size 0x{size:x} is smaller than the minimum 0x{MIN_BOUNDARY_WINDOW_SIZE:x}",
                        boundary.id
                    ));
                }
                if !size.is_multiple_of(4) {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: window_size 0x{size:x} must be 4-byte aligned",
                        boundary.id
                    ));
                }
                if !side.window_base.is_multiple_of(4) {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: window_base 0x{:x} must be 4-byte aligned",
                        boundary.id, side.window_base
                    ));
                }
                let Some(end) = side.window_base.checked_add(size) else {
                    report.errors.push(format!(
                        "boundary '{}' side {side_name}: window address overflows u64",
                        boundary.id
                    ));
                    continue;
                };

                let mem_buses: Vec<&str> = plan
                    .domain
                    .buses
                    .iter()
                    .filter_map(|bus| match bus {
                        BusDesc::Mem { id, .. } => Some(id.as_str()),
                        _ => None,
                    })
                    .collect();
                let bus = match side.bus.as_deref() {
                    Some(id) if mem_buses.contains(&id) => id.to_string(),
                    Some(id) => {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: bus '{}' is not a memory bus in domain '{}'",
                            boundary.id,
                            id,
                            plan.path.as_str()
                        ));
                        continue;
                    }
                    None if mem_buses.len() == 1 => mem_buses[0].to_string(),
                    None if mem_buses.is_empty() => {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: domain '{}' has no memory bus for the window",
                            boundary.id,
                            plan.path.as_str()
                        ));
                        continue;
                    }
                    None => {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: domain '{}' has multiple memory buses; set `bus`",
                            boundary.id,
                            plan.path.as_str()
                        ));
                        continue;
                    }
                };

                let overlap = plan.domain.buses.iter().any(|candidate| {
                    matches!(
                        candidate,
                        BusDesc::Mem { id, overlap, .. } if id == &bus && *overlap
                    )
                });
                if !overlap {
                    let key = (plan.path.as_str().to_string(), bus.clone());
                    let mut conflicts: Vec<String> = Vec::new();
                    if let Some(ranges) = boundary_ranges.get(&key) {
                        for (start, other_end, label) in ranges {
                            if side.window_base < *other_end && *start < end {
                                conflicts.push(label.clone());
                            }
                        }
                    }
                    if let Some(ranges) = manifest_ranges.get(&key) {
                        for (start, other_end, label) in ranges {
                            if side.window_base < *other_end && *start < end {
                                conflicts.push(label.clone());
                            }
                        }
                    }
                    for other in conflicts {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: window [0x{:x}..0x{end:x}) overlaps '{other}' in domain '{}' bus '{bus}'",
                            boundary.id,
                            side.window_base,
                            plan.path.as_str()
                        ));
                    }
                    boundary_ranges.entry(key).or_default().push((
                        side.window_base,
                        end,
                        format!("boundary '{}' side {side_name}", boundary.id),
                    ));
                }

                match (side.irq, side.irq_sink.as_deref()) {
                    (Some(_), None) => report.errors.push(format!(
                        "boundary '{}' side {side_name}: `irq` requires `irq_sink`",
                        boundary.id
                    )),
                    (None, Some(_)) => report.errors.push(format!(
                        "boundary '{}' side {side_name}: `irq_sink` requires `irq`",
                        boundary.id
                    )),
                    (Some(_), Some(sink))
                        if !plan.domain.units.iter().any(|unit| unit.id == sink) =>
                    {
                        report.errors.push(format!(
                            "boundary '{}' side {side_name}: irq_sink '{sink}' is not a unit in domain '{}'",
                            boundary.id,
                            plan.path.as_str()
                        ));
                    }
                    _ => {}
                }
            }
            for port in &boundary.dma_ports {
                if !seen_dma_ports.insert(port.id.clone()) {
                    report
                        .errors
                        .push(format!("DMA port '{}' is declared more than once", port.id));
                }
            }
            Self::check_boundary_blocks(manifest, boundary, plans, report);
        }
    }

    fn check_boundary_blocks(
        manifest: &ExpandedManifest,
        boundary: &BoundaryDesc,
        plans: &[DomainPlan<'_>],
        report: &mut ValidationReport,
    ) {
        let kind = boundary.kind;
        for (present, allowed, block) in [
            (
                boundary.fabric.is_some(),
                kind == BoundaryKind::FabricPort,
                "fabric",
            ),
            (
                boundary.translation.is_some(),
                kind == BoundaryKind::TranslationDomain,
                "translation",
            ),
            (
                boundary.irq_domain.is_some(),
                kind == BoundaryKind::IrqDomain,
                "irq_domain",
            ),
            (
                boundary.security.is_some(),
                kind == BoundaryKind::SecurityDomain,
                "security",
            ),
            (
                boundary.pcie.is_some(),
                kind == BoundaryKind::PcieFunction,
                "pcie",
            ),
        ] {
            if present && !allowed {
                report.errors.push(format!(
                    "boundary '{}': '{}' block is not valid for kind '{}'",
                    boundary.id,
                    block,
                    kind.name()
                ));
            }
        }
        if !boundary.dma_ports.is_empty()
            && !matches!(
                kind,
                BoundaryKind::Channel
                    | BoundaryKind::PcieFunction
                    | BoundaryKind::FabricPort
                    | BoundaryKind::TranslationDomain
            )
        {
            report.errors.push(format!(
                "boundary '{}': dma_ports are not valid for kind '{}'",
                boundary.id,
                kind.name()
            ));
        }

        match kind {
            BoundaryKind::FabricPort => {
                let Some(fabric) = &boundary.fabric else {
                    report.errors.push(format!(
                        "boundary '{}': fabric_port requires a fabric block",
                        boundary.id
                    ));
                    return;
                };
                if fabric.routes.is_empty() {
                    report.errors.push(format!(
                        "boundary '{}': fabric_port requires at least one route",
                        boundary.id
                    ));
                }
                for route in &fabric.routes {
                    if route.size == 0 {
                        report.errors.push(format!(
                            "boundary '{}': fabric route has zero size",
                            boundary.id
                        ));
                    }
                    if route.base.checked_add(route.size).is_none() {
                        report.errors.push(format!(
                            "boundary '{}': fabric route overflows u64",
                            boundary.id
                        ));
                    }
                }
                if fabric.qos.is_some() {
                    report.warnings.push(format!(
                        "boundary '{}': fabric QoS is a declaration only in A5",
                        boundary.id
                    ));
                }
            }
            BoundaryKind::TranslationDomain => {
                let Some(translation) = &boundary.translation else {
                    report.errors.push(format!(
                        "boundary '{}': translation_domain requires a translation block",
                        boundary.id
                    ));
                    return;
                };
                let mut streams = HashSet::new();
                for stream in &translation.streams {
                    if !streams.insert(stream.id) {
                        report.errors.push(format!(
                            "boundary '{}': stream {:#x} is declared more than once",
                            boundary.id, stream.id
                        ));
                    }
                }
                for mapping in &translation.mappings {
                    if !streams.contains(&mapping.stream) {
                        report.errors.push(format!(
                            "boundary '{}': mapping stream {:#x} is not declared",
                            boundary.id, mapping.stream
                        ));
                    }
                    if mapping.iova_end <= mapping.iova_start {
                        report.errors.push(format!(
                            "boundary '{}': mapping range {:#x}..{:#x} is empty",
                            boundary.id, mapping.iova_start, mapping.iova_end
                        ));
                    } else if mapping
                        .pa_start
                        .checked_add(mapping.iova_end - mapping.iova_start)
                        .is_none()
                    {
                        report.errors.push(format!(
                            "boundary '{}': mapping PA {:#x} overflows u64",
                            boundary.id, mapping.pa_start
                        ));
                    }
                }
                if translation.ats || translation.pri {
                    report.warnings.push(format!(
                        "boundary '{}': ATS/PRI are declarations only in A5",
                        boundary.id
                    ));
                }
            }
            BoundaryKind::IrqDomain => {
                let Some(irq) = &boundary.irq_domain else {
                    report.errors.push(format!(
                        "boundary '{}': irq_domain requires an irq_domain block",
                        boundary.id
                    ));
                    return;
                };
                if irq.vectors == 0 {
                    report.errors.push(format!(
                        "boundary '{}': irq_domain vectors must be non-zero",
                        boundary.id
                    ));
                }
                let end = irq.intid_base.checked_add(irq.vectors);
                if end.is_none() {
                    report.errors.push(format!(
                        "boundary '{}': INTID range overflows u32",
                        boundary.id
                    ));
                }
                let mut routes = HashSet::new();
                for route in &irq.routes {
                    if !routes.insert((route.stream, route.vector)) {
                        report.errors.push(format!(
                            "boundary '{}': stream {:#x} vector {} is routed twice",
                            boundary.id, route.stream, route.vector
                        ));
                    }
                    if route.vector >= irq.vectors {
                        report.errors.push(format!(
                            "boundary '{}': vector {} is outside the declared range",
                            boundary.id, route.vector
                        ));
                    }
                    if let Some(end) = end {
                        if route.intid < irq.intid_base || route.intid >= end {
                            report.errors.push(format!(
                                "boundary '{}': INTID {} is outside {:#x}..{end:#x}",
                                boundary.id, route.intid, irq.intid_base
                            ));
                        }
                    }
                }
                if irq.its || irq.vgic {
                    report.warnings.push(format!(
                        "boundary '{}': ITS/vGIC are declarations only in A5",
                        boundary.id
                    ));
                }
            }
            BoundaryKind::SecurityDomain => {
                if boundary.security.is_none() {
                    report.errors.push(format!(
                        "boundary '{}': security_domain requires a security block",
                        boundary.id
                    ));
                }
            }
            BoundaryKind::Channel | BoundaryKind::PcieFunction => {}
        }

        if let Some(owner) = &boundary.owner_unit {
            if !boundary.owner.is_composite() {
                report.errors.push(format!(
                    "boundary '{}': owner_unit requires owner = 'composite'",
                    boundary.id
                ));
            }
            let owner_in = |domain: &str| {
                plans.iter().any(|plan| {
                    plan.domain.id == domain
                        && plan.domain.units.iter().any(|unit| unit.id == *owner)
                })
            };
            let owner_side = boundary.sides.iter().find(|side| owner_in(&side.domain));
            match owner_side {
                None => report.errors.push(format!(
                    "boundary '{}': owner_unit '{}' is not a unit in either side domain",
                    boundary.id, owner
                )),
                Some(owner_side) => {
                    for side in &boundary.sides {
                        if side.domain == owner_side.domain {
                            continue;
                        }
                        let parent = plans
                            .iter()
                            .find(|plan| plan.domain.id == side.domain)
                            .and_then(|plan| plan.domain.parent.as_deref());
                        if parent != Some(owner_side.domain.as_str()) {
                            report.errors.push(format!(
                                "boundary '{}': domain '{}' must be a direct child of the owner unit's domain '{}'",
                                boundary.id, side.domain, owner_side.domain
                            ));
                        }
                    }
                }
            }
        }

        if let Some(pcie) = &boundary.pcie {
            Self::check_boundary_reference(
                manifest,
                boundary,
                pcie.translation.as_deref(),
                BoundaryKind::TranslationDomain,
                "translation",
                report,
            );
            Self::check_boundary_reference(
                manifest,
                boundary,
                pcie.irq_domain.as_deref(),
                BoundaryKind::IrqDomain,
                "irq_domain",
                report,
            );
        }

        for port in &boundary.dma_ports {
            if port.requester_side == port.target_side {
                report.errors.push(format!(
                    "boundary '{}' DMA port '{}': requester and target sides must differ",
                    boundary.id, port.id
                ));
            }
            let has_translation = port.translation.is_some();
            if port.identity == has_translation {
                report.errors.push(format!(
                    "boundary '{}' DMA port '{}': set exactly one of identity or translation",
                    boundary.id, port.id
                ));
            }
            if let Some(translation) = &port.translation {
                Self::check_boundary_reference(
                    manifest,
                    boundary,
                    Some(translation),
                    BoundaryKind::TranslationDomain,
                    "translation",
                    report,
                );
            }
            let target_domain = &boundary.sides[port.target_side.index()].domain;
            if let Some(plan) = plans.iter().find(|plan| plan.domain.id == *target_domain) {
                let mem_buses: Vec<&str> = plan
                    .domain
                    .buses
                    .iter()
                    .filter_map(|bus| match bus {
                        BusDesc::Mem { id, .. } => Some(id.as_str()),
                        _ => None,
                    })
                    .collect();
                match port.target_bus.as_deref() {
                    Some(bus) if !mem_buses.contains(&bus) => report.errors.push(format!(
                        "boundary '{}' DMA port '{}': target_bus '{}' is not a memory bus in '{}'",
                        boundary.id, port.id, bus, target_domain
                    )),
                    None if mem_buses.len() != 1 => report.errors.push(format!(
                        "boundary '{}' DMA port '{}': domain '{}' must have exactly one memory bus or set target_bus",
                        boundary.id, port.id, target_domain
                    )),
                    _ => {}
                }
            }
        }
    }

    fn check_boundary_reference(
        manifest: &ExpandedManifest,
        boundary: &BoundaryDesc,
        reference: Option<&str>,
        expected_kind: BoundaryKind,
        label: &str,
        report: &mut ValidationReport,
    ) {
        let Some(reference) = reference else {
            return;
        };
        let Some(target) = manifest
            .boundaries
            .iter()
            .find(|candidate| candidate.id == reference)
        else {
            report.errors.push(format!(
                "boundary '{}': {} reference '{}' does not exist",
                boundary.id, label, reference
            ));
            return;
        };
        if target.kind != expected_kind {
            report.errors.push(format!(
                "boundary '{}': {} reference '{}' is not a {} boundary",
                boundary.id,
                label,
                reference,
                expected_kind.name()
            ));
        }
        let domains = |value: &BoundaryDesc| -> BTreeSet<String> {
            value.sides.iter().map(|side| side.domain.clone()).collect()
        };
        if domains(boundary) != domains(target) {
            report.errors.push(format!(
                "boundary '{}': {} reference '{}' must connect the same two domains",
                boundary.id, label, reference
            ));
        }
    }

    /// Validate power grants: known boundary side/target, non-empty actions,
    /// capability support, always-on protection and an acyclic control graph.
    fn check_power_grants(
        &self,
        manifest: &ExpandedManifest,
        plans: &[DomainPlan<'_>],
        report: &mut ValidationReport,
    ) {
        if manifest.power_grants.is_empty() {
            return;
        }
        let domains: HashMap<&str, &DomainPlan<'_>> = plans
            .iter()
            .map(|plan| (plan.domain.id.as_str(), plan))
            .collect();
        let boundaries: HashMap<&str, &crate::expanded::BoundaryDesc> = manifest
            .boundaries
            .iter()
            .map(|boundary| (boundary.id.as_str(), boundary))
            .collect();
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();

        for grant in &manifest.power_grants {
            let Some(boundary) = boundaries.get(grant.boundary.as_str()) else {
                report.errors.push(format!(
                    "power grant references unknown boundary '{}'",
                    grant.boundary
                ));
                continue;
            };
            let Some(plan) = domains.get(grant.target.as_str()) else {
                report.errors.push(format!(
                    "power grant for boundary '{}' references unknown target domain '{}'",
                    grant.boundary, grant.target
                ));
                continue;
            };
            let Some(side) = boundary.sides.get(grant.side.index()) else {
                report.errors.push(format!(
                    "power grant for boundary '{}' references side {} but the boundary declares {} sides",
                    grant.boundary,
                    grant.side.name(),
                    boundary.sides.len()
                ));
                continue;
            };
            let Some(requester_plan) = domains.get(side.domain.as_str()) else {
                report.errors.push(format!(
                    "power grant for boundary '{}' side {}: unknown requester domain '{}'",
                    grant.boundary,
                    grant.side.name(),
                    side.domain
                ));
                continue;
            };
            if grant.actions.is_empty() {
                report.errors.push(format!(
                    "power grant for boundary '{}' side {} -> '{}' has no actions",
                    grant.boundary,
                    grant.side.name(),
                    grant.target
                ));
            }
            let mut actions = HashSet::new();
            for action in &grant.actions {
                if !actions.insert(*action) {
                    report.errors.push(format!(
                        "power grant for boundary '{}' side {} -> '{}' lists action '{}' more than once",
                        grant.boundary,
                        grant.side.name(),
                        grant.target,
                        action.name()
                    ));
                }
            }
            if !boundary
                .kind
                .capabilities()
                .contains(BoundaryCapabilities::POWER_CONTROL)
            {
                report.errors.push(format!(
                    "power grant for boundary '{}': boundary kind '{}' does not support power control",
                    grant.boundary,
                    boundary.kind.name()
                ));
            }
            if plan.domain.always_on && actions.contains(&PowerAction::Off) {
                report.errors.push(format!(
                    "power grant for boundary '{}' side {} -> '{}': target domain is always_on and cannot be granted 'off'",
                    grant.boundary,
                    grant.side.name(),
                    grant.target
                ));
            }
            edges
                .entry(requester_plan.domain.id.clone())
                .or_default()
                .push(plan.domain.id.clone());
        }

        fn visit(
            node: &str,
            edges: &HashMap<String, Vec<String>>,
            colors: &mut HashMap<String, u8>,
        ) -> Option<String> {
            match colors.get(node).copied().unwrap_or(0) {
                1 => return Some(node.to_string()),
                2 => return None,
                _ => {}
            }
            colors.insert(node.to_string(), 1);
            if let Some(neighbors) = edges.get(node) {
                for neighbor in neighbors {
                    if let Some(cycle) = visit(neighbor, edges, colors) {
                        return Some(cycle);
                    }
                }
            }
            colors.insert(node.to_string(), 2);
            None
        }

        let mut colors: HashMap<String, u8> = HashMap::new();
        let nodes: Vec<String> = edges.keys().cloned().collect();
        for node in nodes {
            if let Some(cycle) = visit(&node, &edges, &mut colors) {
                report.errors.push(format!(
                    "power grant control graph contains a cycle involving domain '{cycle}'"
                ));
                break;
            }
        }
    }

    fn check_expanded_addresses(
        &self,
        units: &[ExpandedUnit],
        path: &DomainPath,
        buses: &[BusDesc],
        report: &mut ValidationReport,
    ) {
        let units: HashMap<&str, &ExpandedUnit> =
            units.iter().map(|unit| (unit.id.as_str(), unit)).collect();
        for bus in buses {
            let BusDesc::Mem {
                id,
                overlap,
                targets,
                ..
            } = bus
            else {
                continue;
            };
            if *overlap {
                continue;
            }
            let mut ranges: Vec<(u64, u64, &str)> = Vec::new();
            for target in targets {
                let size = target.size.or_else(|| {
                    units
                        .get(target.unit.as_str())
                        .and_then(|unit| expanded_unit_size(unit))
                });
                let Some(size) = size else {
                    report.warnings.push(format!(
                        "domain '{}': bus '{id}': address range for target '{}' is unknown; overlap not checked",
                        path.as_str(),
                        target.unit
                    ));
                    continue;
                };
                let Some(end) = target.base.checked_add(size) else {
                    report.errors.push(format!(
                        "domain '{}': bus '{id}': target '{}' address overflows u64",
                        path.as_str(),
                        target.unit
                    ));
                    continue;
                };
                ranges.push((target.base, end, target.unit.as_str()));
            }
            ranges.sort_by_key(|range| range.0);
            for pair in ranges.windows(2) {
                let (start_a, end_a, unit_a) = pair[0];
                let (start_b, _, unit_b) = pair[1];
                if end_a > start_b {
                    report.errors.push(format!(
                        "domain '{}': bus '{id}': targets '{unit_a}' [0x{start_a:x}..0x{end_a:x}) and '{unit_b}' [0x{start_b:x}..) overlap",
                        path.as_str()
                    ));
                }
            }
        }
    }

    fn check_duplicates(
        &self,
        manifest: &Manifest,
        report: &mut ValidationReport,
    ) -> OmniResult<()> {
        let expanded = Expander::new().expand_v1(manifest)?;
        let mut unit_seen = HashSet::new();
        for unit in &expanded.units {
            if !unit_seen.insert(unit.id.clone()) {
                report
                    .errors
                    .push(format!("duplicate unit id '{}'", unit.id));
            }
        }

        let mut sub_seen = HashSet::new();
        for unit in &manifest.units {
            for child in &unit.sub_units {
                check_sub_unit_ids(child, &unit.id, &mut sub_seen, report);
            }
        }

        let mut bus_seen = HashSet::new();
        for bus in &manifest.buses {
            if !bus_seen.insert(bus.id().to_string()) {
                report
                    .errors
                    .push(format!("duplicate bus id '{}'", bus.id()));
            }
        }

        let mut template_seen = HashSet::new();
        for template in &manifest.templates {
            if !template_seen.insert(template.id.clone()) {
                report
                    .errors
                    .push(format!("duplicate template id '{}'", template.id));
            }
        }
        Ok(())
    }

    fn check_references(
        &self,
        manifest: &Manifest,
        ids: &HashSet<String>,
        templates: &HashSet<&str>,
        report: &mut ValidationReport,
    ) {
        for unit in &manifest.units {
            check_unit_references(unit, ids, templates, report);
        }

        for bus in &manifest.buses {
            match bus {
                BusDesc::Mem {
                    id,
                    initiators,
                    targets,
                    ..
                } => {
                    for initiator in initiators {
                        if !ids.contains(initiator) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown initiator '{initiator}'"
                            ));
                        }
                    }
                    for target in targets {
                        if !ids.contains(&target.unit) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown target unit '{}'",
                                target.unit
                            ));
                        }
                    }
                }
                BusDesc::Irq { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "from", &connection.from, ids, report);
                        check_signal_ref(id, "to", &connection.to, ids, report);
                    }
                }
                BusDesc::Data {
                    id,
                    producers,
                    consumers,
                } => {
                    for producer in producers {
                        if !ids.contains(producer) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown producer '{producer}'"
                            ));
                        }
                    }
                    for consumer in consumers {
                        if !ids.contains(consumer) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown consumer '{consumer}'"
                            ));
                        }
                    }
                }
                BusDesc::Sync {
                    id, participants, ..
                } => {
                    for participant in participants {
                        if !ids.contains(participant) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown participant '{participant}'"
                            ));
                        }
                    }
                }
                BusDesc::Pcie {
                    id,
                    root_complex,
                    endpoints,
                } => {
                    if !ids.contains(root_complex) {
                        report.errors.push(format!(
                            "bus '{id}' references unknown root complex '{root_complex}'"
                        ));
                    }
                    for endpoint in endpoints {
                        if !ids.contains(&endpoint.unit) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown endpoint unit '{}'",
                                endpoint.unit
                            ));
                        }
                    }
                }
                BusDesc::Reset { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "from", &connection.from, ids, report);
                        check_signal_ref(id, "to", &connection.to, ids, report);
                    }
                }
                BusDesc::Power { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "controller", &connection.controller, ids, report);
                        check_signal_ref(id, "target", &connection.target, ids, report);
                    }
                }
                BusDesc::Interconnect { id, nodes, .. } => {
                    for node in nodes {
                        if !ids.contains(node) {
                            report
                                .errors
                                .push(format!("bus '{id}' references unknown node '{node}'"));
                        }
                    }
                }
            }
        }
    }

    fn check_addresses(&self, manifest: &Manifest, report: &mut ValidationReport) {
        let units: HashMap<&str, &UnitDesc> = manifest
            .units
            .iter()
            .map(|unit| (unit.id.as_str(), unit))
            .collect();

        for bus in &manifest.buses {
            let BusDesc::Mem {
                id,
                overlap,
                targets,
                ..
            } = bus
            else {
                continue;
            };
            if *overlap {
                continue;
            }

            let mut ranges: Vec<(u64, u64, &str)> = Vec::new();
            for target in targets {
                let size = target.size.or_else(|| {
                    units
                        .get(target.unit.as_str())
                        .and_then(|unit| unit_size(unit))
                });
                let Some(size) = size else {
                    report.warnings.push(format!(
                        "bus '{id}': address range for target '{}' is unknown; overlap not checked",
                        target.unit
                    ));
                    continue;
                };
                let Some(end) = target.base.checked_add(size) else {
                    report.errors.push(format!(
                        "bus '{id}': target '{}' address overflows u64",
                        target.unit
                    ));
                    continue;
                };
                ranges.push((target.base, end, target.unit.as_str()));
            }

            ranges.sort_by_key(|range| range.0);
            for pair in ranges.windows(2) {
                let (start_a, end_a, unit_a) = pair[0];
                let (start_b, _, unit_b) = pair[1];
                if end_a > start_b {
                    report.errors.push(format!(
                        "bus '{id}': targets '{unit_a}' [0x{start_a:x}..0x{end_a:x}) and \
                         '{unit_b}' [0x{start_b:x}..) overlap"
                    ));
                }
            }
        }
    }

    fn check_layer_consistency(&self, resolved: &ResolvedLayers, report: &mut ValidationReport) {
        let cpu_units: Vec<&UnitDesc> = resolved
            .manifest
            .units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .collect();
        let mut profiles: Vec<Option<RiscvCpuType>> = Vec::with_capacity(cpu_units.len());
        for unit in &cpu_units {
            match effective_profile(unit, resolved.cpu_profile.as_deref()) {
                Some(name) => match RiscvCpuType::parse(name) {
                    Ok(cpu_type) => match cpu_type.ensure_implemented() {
                        Ok(()) => profiles.push(Some(cpu_type)),
                        Err(error) => {
                            report.errors.push(format!("unit '{}': {error}", unit.id));
                            profiles.push(None);
                        }
                    },
                    Err(error) => {
                        report.errors.push(format!("unit '{}': {error}", unit.id));
                        profiles.push(None);
                    }
                },
                None => {
                    report.warnings.push(format!(
                        "unit '{}' does not declare cpu_type; cannot verify a CPU profile",
                        unit.id
                    ));
                    profiles.push(None);
                }
            }
        }

        let Some(declared) = &resolved.isa else {
            report.warnings.push(
                "layered manifest does not declare a SoC ISA; DTB consistency not checked".into(),
            );
            return;
        };
        let entries = match board_cpu_entries(resolved) {
            Ok(Some(entries)) => entries,
            Ok(None) => {
                report
                    .warnings
                    .push("no board DTB or DTS is available; ISA consistency not checked".into());
                return;
            }
            Err(error) => {
                report.errors.push(error);
                return;
            }
        };
        if entries.is_empty() {
            report.warnings.push(
                "board DTB advertises no CPU riscv,isa properties; ISA consistency not checked"
                    .into(),
            );
            return;
        }
        let declared = normalize_isa(declared);
        let mapped = map_cpu_entries(&entries, cpu_units.len(), report);
        for (index, slot) in mapped.iter().enumerate() {
            let Some(entry) = slot else {
                continue;
            };
            let Some(isa) = entry.isa.as_deref() else {
                report.warnings.push(format!(
                    "board DTB node for unit '{}' has no riscv,isa; ISA not checked",
                    cpu_units[index].id
                ));
                continue;
            };
            let actual = normalize_isa(isa);
            let missing: BTreeSet<_> = declared.difference(&actual).cloned().collect();
            if !missing.is_empty() {
                report.errors.push(format!(
                    "SoC ISA does not match the board DTB: declared [{}], hart {} DTB [{}] (missing: [{}])",
                    join(&declared),
                    hart_label(entry, index),
                    join(&actual),
                    join(&missing)
                ));
            }
            if let Some(Some(profile)) = profiles.get(index) {
                let profile_isa = normalize_isa(profile.profile().dts_isa);
                let extra: BTreeSet<_> = actual.difference(&profile_isa).cloned().collect();
                if !extra.is_empty() {
                    report.errors.push(format!(
                        "unit '{}' uses '{}', but hart {} advertises extensions the profile does not declare: [{}]",
                        cpu_units[index].id,
                        profile.name(),
                        hart_label(entry, index),
                        join(&extra)
                    ));
                }
            }
        }
    }
}

fn check_sub_unit_ids(
    unit: &UnitDesc,
    prefix: &str,
    seen: &mut HashSet<String>,
    report: &mut ValidationReport,
) {
    let path = format!("{prefix}.{}", unit.id);
    if !seen.insert(path.clone()) {
        report
            .errors
            .push(format!("duplicate sub-unit id '{path}'"));
    }
    for child in &unit.sub_units {
        check_sub_unit_ids(child, &path, seen, report);
    }
}

fn check_unit_references(
    unit: &UnitDesc,
    ids: &HashSet<String>,
    templates: &HashSet<&str>,
    report: &mut ValidationReport,
) {
    for dependency in &unit.depends_on {
        if !ids.contains(dependency) {
            report.errors.push(format!(
                "unit '{}' depends on unknown unit '{dependency}'",
                unit.id
            ));
        }
    }
    if let Some(template) = &unit.template {
        if !templates.contains(template.as_str()) {
            report.errors.push(format!(
                "unit '{}' references unknown template '{template}'",
                unit.id
            ));
        }
    }
    for child in &unit.sub_units {
        check_unit_references(child, ids, templates, report);
    }
}

/// Visit every unit reference in a bus descriptor.
///
/// `signal` is true for fields that name a unit port/signal (IRQ, reset,
/// power), where dotted suffixes such as `uart.tx` are allowed.
fn visit_bus_refs(bus: &BusDesc, mut visit: impl FnMut(&str, &str, bool)) {
    match bus {
        BusDesc::Mem {
            initiators,
            targets,
            ..
        } => {
            for initiator in initiators {
                visit("initiator", initiator, false);
            }
            for target in targets {
                visit("target unit", &target.unit, false);
                for visible in target.visible_to.as_deref().unwrap_or_default() {
                    visit("visible-to unit", visible, false);
                }
            }
        }
        BusDesc::Irq { connections, .. } => {
            for connection in connections {
                visit("from", &connection.from, true);
                visit("to", &connection.to, true);
            }
        }
        BusDesc::Data {
            producers,
            consumers,
            ..
        } => {
            for producer in producers {
                visit("producer", producer, false);
            }
            for consumer in consumers {
                visit("consumer", consumer, false);
            }
        }
        BusDesc::Sync { participants, .. } => {
            for participant in participants {
                visit("participant", participant, false);
            }
        }
        BusDesc::Pcie {
            root_complex,
            endpoints,
            ..
        } => {
            visit("root complex", root_complex, false);
            for endpoint in endpoints {
                visit("endpoint unit", &endpoint.unit, false);
            }
        }
        BusDesc::Reset { connections, .. } => {
            for connection in connections {
                visit("from", &connection.from, true);
                visit("to", &connection.to, true);
            }
        }
        BusDesc::Power { connections, .. } => {
            for connection in connections {
                visit("controller", &connection.controller, true);
                visit("target", &connection.target, true);
            }
        }
        BusDesc::Interconnect { nodes, .. } => {
            for node in nodes {
                visit("node", node, false);
            }
        }
    }
}

fn cross_domain_match<'a>(
    reference: &str,
    local: &DomainPath,
    domains: &'a [(DomainPath, HashSet<String>)],
) -> Option<&'a DomainPath> {
    domains
        .iter()
        .find(|(path, ids)| path != local && reference_exists(reference, ids))
        .map(|(path, _)| path)
}

fn expanded_unit_size(unit: &ExpandedUnit) -> Option<u64> {
    match unit.kind.as_str() {
        "rhetsim-mem-dram" | "rhetsim-mem-sram" | "rhetsim-mem-gddr" => {
            if let Some(size) = unit.config.get("size").and_then(|value| value.as_u64()) {
                Some(size)
            } else {
                unit.config
                    .get("size_mb")
                    .and_then(|value| value.as_u64())
                    .and_then(|mb| mb.checked_mul(1024 * 1024))
            }
        }
        _ => None,
    }
}

fn check_signal_ref(
    bus: &str,
    field: &str,
    reference: &str,
    ids: &HashSet<String>,
    report: &mut ValidationReport,
) {
    if !reference_exists(reference, ids) {
        report.errors.push(format!(
            "bus '{bus}' references unknown unit '{reference}' in {field}"
        ));
    }
}

/// Accept plain unit ids, dotted paths and signal suffixes such as
/// `soc.uart.tx` or `host.pcie-rc.perst#`.
fn reference_exists(reference: &str, ids: &HashSet<String>) -> bool {
    if ids.contains(reference) {
        return true;
    }
    let trimmed = reference.trim_end_matches('#');
    if ids.contains(trimmed) {
        return true;
    }

    let mut prefix = String::new();
    for part in reference.split(['.', '#']) {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(part);
        if ids.contains(&prefix) {
            return true;
        }
    }

    reference
        .split(['.', '#'])
        .next_back()
        .map(|leaf| ids.contains(leaf))
        .unwrap_or(false)
}

fn unit_ids(manifest: &Manifest) -> HashSet<String> {
    let mut ids = HashSet::new();
    collect_unit_ids(&manifest.units, "", &mut ids);
    if let Ok(expanded) = Expander::new().expand_v1(manifest) {
        for unit in &expanded.units {
            ids.insert(unit.id.clone());
        }
    }
    ids
}

fn collect_unit_ids(units: &[UnitDesc], prefix: &str, ids: &mut HashSet<String>) {
    for unit in units {
        let path = if prefix.is_empty() {
            unit.id.clone()
        } else {
            format!("{prefix}.{}", unit.id)
        };
        ids.insert(path.clone());
        ids.insert(unit.id.clone());
        collect_unit_ids(&unit.sub_units, &path, ids);
    }
}

fn unit_size(unit: &UnitDesc) -> Option<u64> {
    match unit.kind.as_str() {
        "rhetsim-mem-dram" | "rhetsim-mem-sram" | "rhetsim-mem-gddr" => {
            if let Some(size) = unit.config.get("size").and_then(|value| value.as_u64()) {
                Some(size)
            } else {
                unit.config
                    .get("size_mb")
                    .and_then(|value| value.as_u64())
                    .and_then(|mb| mb.checked_mul(1024 * 1024))
            }
        }
        _ => None,
    }
}

/// The profile a CPU unit resolves to: explicit `cpu_type`, the legacy
/// per-unit `isa`, then the layer default.
fn effective_profile<'a>(unit: &'a UnitDesc, layer_default: Option<&'a str>) -> Option<&'a str> {
    unit.config
        .get("cpu_type")
        .and_then(|value| value.as_str())
        .or_else(|| unit.config.get("isa").and_then(|value| value.as_str()))
        .or(layer_default)
}

/// Read the board CPU nodes with their hart ids, from the DTB or the DTS.
fn board_cpu_entries(resolved: &ResolvedLayers) -> Result<Option<Vec<dtb::CpuIsaEntry>>, String> {
    if let Some(dtb) = &resolved.machine.boot.dtb {
        let path = resolved.base_dir.join(dtb);
        let data =
            std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
        return dtb::read_cpu_isa_entries(&data)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display()));
    }
    if let Some(dts) = &resolved.board.dts {
        let path = resolved.board_dir.join(dts);
        let values = read_dts_isa(&path)?;
        return Ok(Some(
            values
                .into_iter()
                .map(|isa| dtb::CpuIsaEntry {
                    reg: None,
                    isa: Some(isa),
                })
                .collect(),
        ));
    }
    Ok(None)
}

/// Map DTB CPU nodes to manifest CPU units. Hart ids (`reg`) are preferred;
/// trees without them fall back to positional matching with a warning.
fn map_cpu_entries<'a>(
    entries: &'a [dtb::CpuIsaEntry],
    unit_count: usize,
    report: &mut ValidationReport,
) -> Vec<Option<&'a dtb::CpuIsaEntry>> {
    let mut mapped: Vec<Option<&dtb::CpuIsaEntry>> = vec![None; unit_count];
    if entries.iter().all(|entry| entry.reg.is_some()) {
        let mut seen = HashSet::new();
        for entry in entries {
            let reg = entry.reg.expect("all entries carry a reg");
            if !seen.insert(reg) {
                report
                    .errors
                    .push(format!("board DTB lists hart {reg} more than once"));
                continue;
            }
            match usize::try_from(reg) {
                Ok(index) if index < unit_count => mapped[index] = Some(entry),
                _ => report.warnings.push(format!(
                    "board DTB hart {reg} has no manifest CPU unit; ISA not checked"
                )),
            }
        }
        for (index, slot) in mapped.iter().enumerate() {
            if slot.is_none() {
                report.warnings.push(format!(
                    "manifest CPU unit {index} has no board DTB node; ISA not checked"
                ));
            }
        }
    } else {
        report
            .warnings
            .push("board DTB CPU nodes lack reg cells; matching them to units by position".into());
        for (index, entry) in entries.iter().enumerate() {
            if index < unit_count {
                mapped[index] = Some(entry);
            } else {
                report.warnings.push(format!(
                    "board DTB CPU node {index} has no manifest CPU unit; ISA not checked"
                ));
            }
        }
        for index in entries.len()..unit_count {
            report.warnings.push(format!(
                "manifest CPU unit {index} has no board DTB node; ISA not checked"
            ));
        }
    }
    mapped
}

fn hart_label(entry: &dtb::CpuIsaEntry, index: usize) -> String {
    entry
        .reg
        .map(|reg| reg.to_string())
        .unwrap_or_else(|| index.to_string())
}

fn read_dts_isa(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut values = Vec::new();
    for line in text.lines() {
        let Some(index) = line.find("riscv,isa") else {
            continue;
        };
        let rest = line[index + "riscv,isa".len()..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        if let Some(end) = rest.find('"') {
            values.push(rest[..end].to_string());
        }
    }
    if values.is_empty() {
        Err(format!("{}: no riscv,isa property", path.display()))
    } else {
        Ok(values)
    }
}

fn normalize_isa(isa: &str) -> BTreeSet<String> {
    let mut extensions = BTreeSet::new();
    for (index, token) in isa
        .trim()
        .to_ascii_lowercase()
        .split('_')
        .filter(|token| !token.is_empty())
        .enumerate()
    {
        if index == 0 {
            let token = token
                .strip_prefix("rv32")
                .or_else(|| token.strip_prefix("rv64"))
                .unwrap_or(token);
            for (position, letter) in token.char_indices() {
                match letter {
                    'g' => {
                        for extension in ["i", "m", "a", "f", "d", "zicsr", "zifencei"] {
                            extensions.insert(extension.to_string());
                        }
                    }
                    'b' => {
                        for extension in ["zba", "zbb", "zbs"] {
                            extensions.insert(extension.to_string());
                        }
                    }
                    'x' | 'z' => {
                        // Multi-letter extensions may follow the single-letter
                        // tail without an underscore (`rv64imafdcvxthead`).
                        extensions.insert(strip_version(&token[position..]).to_string());
                        break;
                    }
                    other => {
                        extensions.insert(other.to_string());
                    }
                }
            }
        } else {
            extensions.insert(strip_version(token).to_string());
        }
    }
    extensions
}

/// Drop a trailing `NpM` version suffix (`zicsr2p0` -> `zicsr`).
fn strip_version(token: &str) -> &str {
    match token.find(|c: char| c.is_ascii_digit()) {
        Some(position) if token[position..].contains('p') => &token[..position],
        _ => token,
    }
}

fn join(values: &BTreeSet<String>) -> String {
    values.iter().cloned().collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::from_toml;

    fn validate(toml: &str) -> ValidationReport {
        Validator::new()
            .validate(&from_toml(toml).expect("parse manifest"))
            .expect("validate")
    }

    #[test]
    fn rejects_duplicate_units_and_buses() {
        let report = validate(
            r#"
            name = "dupes"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[buses]]
            kind = "data"
            id = "data0"
            producers = []
            consumers = []
            [[buses]]
            kind = "data"
            id = "data0"
            producers = []
            consumers = []
            "#,
        );
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("duplicate unit id")));
        assert!(report.errors.iter().any(|e| e.contains("duplicate bus id")));
    }

    #[test]
    fn rejects_dangling_bus_references() {
        let report = validate(
            r#"
            name = "dangling"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0", "cpu9"]
            [[buses.targets]]
            unit = "dram9"
            base = 0x80000000
            "#,
        );
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("unknown initiator 'cpu9'")));
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("unknown target unit 'dram9'")));
    }

    #[test]
    fn accepts_signal_suffix_references() {
        let report = validate(
            r#"
            name = "signals"
            [[units]]
            id = "soc"
            kind = "mock-cpu"
            [[units]]
            id = "gpgpu0"
            kind = "rhetsim-accel-gpgpu"
            [[buses]]
            kind = "reset"
            id = "reset0"
            [[buses.connections]]
            from = "soc.reset_ctrl.perst#"
            to = "gpgpu0.reset_in"
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn rejects_overlapping_memory_targets() {
        let report = validate(
            r#"
            name = "overlap"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x80001000
            "#,
        );
        assert!(report.errors.iter().any(|e| e.contains("overlap")));
    }

    #[test]
    fn allows_adjacent_memory_targets() {
        let report = validate(
            r#"
            name = "adjacent"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x84000000
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn overlap_bus_allows_aliases() {
        let report = validate(
            r#"
            name = "aliases"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            overlap = true
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x80000000
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn normalizes_g_and_b_aliases() {
        let g = normalize_isa("rv64gc");
        for extension in ["i", "m", "a", "f", "d", "c", "zicsr", "zifencei"] {
            assert!(g.contains(extension), "{extension}");
        }
        let b = normalize_isa("rv64imacb");
        for extension in ["zba", "zbb", "zbs"] {
            assert!(b.contains(extension), "{extension}");
        }
    }

    #[test]
    fn normalizes_vector_and_versioned_tokens() {
        let v = normalize_isa("rv64gcv");
        assert!(v.contains("v"), "{v:?}");
        assert!(v.contains("i"), "{v:?}");

        // A multi-letter tail without an underscore stays one token.
        let vendor = normalize_isa("rv64imafdcvxthead");
        assert!(vendor.contains("v"), "{vendor:?}");
        assert!(vendor.contains("xthead"), "{vendor:?}");

        // Trailing NpM version suffixes are stripped.
        let versioned = normalize_isa("RV64IMAFDC_ZICSR2P0_ZIFENCEI");
        assert!(versioned.contains("zicsr"), "{versioned:?}");
        assert!(!versioned.contains("zicsr2p0"), "{versioned:?}");
        assert!(versioned.contains("zifencei"), "{versioned:?}");
    }

    #[test]
    fn dts_isa_reader_skips_extensions_property() {
        let dir = std::env::temp_dir().join(format!("rhetsim-dts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("board.dts");
        std::fs::write(
            &path,
            r#"
            cpu@0 {
                riscv,isa = "rv64imac";
                riscv,isa-extensions = "i", "m", "a", "c";
            };
            "#,
        )
        .expect("write dts");
        let values = read_dts_isa(&path).expect("parse dts");
        assert_eq!(values, vec!["rv64imac".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
