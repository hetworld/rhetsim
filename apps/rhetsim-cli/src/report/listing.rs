//! Human-readable listings for domains, scopes, boundaries, power and boot.

use rhetsim_component::ExecutionBinding;

pub(crate) fn print_domains(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!("Domains ({}) for '{}':", plans.len(), expanded.name);
    for plan in plans {
        let depth = if plan.path.is_root() {
            0
        } else {
            plan.path.as_str().split('.').count()
        };
        let parent = plan
            .parent
            .as_ref()
            .map(|path| path.as_str())
            .unwrap_or("-");
        let declared = binding_label(plan.domain.execution);
        let effective = binding_label(plan.execution);
        let execution = if declared == effective {
            declared
        } else {
            format!("{declared} (effective {effective})")
        };
        let scope = match scope_plan.domain_scope(&plan.path) {
            Some(id) => format!(
                "{id} {}",
                scope_plan
                    .scope(id)
                    .map(|scope| scope.mode().name())
                    .unwrap_or("-")
            ),
            None => "-".to_string(),
        };
        println!(
            "{}{}  parent={}  execution={}  units={}  buses={}  boot={}  scope={}",
            "  ".repeat(depth),
            plan.path.as_str(),
            parent,
            execution,
            plan.domain.units.len(),
            plan.domain.buses.len(),
            boot_role(plan),
            scope
        );
    }
}

pub(crate) fn print_scopes(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!(
        "Execution scopes ({}) for '{}':",
        scope_plan.scopes().len(),
        expanded.name
    );
    for scope in scope_plan.scopes() {
        let domains = if scope.domains().is_empty() {
            "-".to_string()
        } else {
            scope
                .domains()
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut units = 0usize;
        let mut buses = 0usize;
        for plan in plans {
            for unit in &plan.domain.units {
                let id = plan.path.qualify(&unit.id);
                if scope_plan.unit_scope(&id) == Some(scope.id()) {
                    units += 1;
                }
            }
            if scope_plan.domain_scope(&plan.path) == Some(scope.id()) {
                buses += plan
                    .domain
                    .buses
                    .iter()
                    .filter(|bus| matches!(bus, rhetsim_manifest::BusDesc::Sync { .. }))
                    .count();
            }
        }
        println!(
            "  [{}] mode={} origin={} state={} domains={} units={} buses={}",
            scope.id(),
            scope.mode().name(),
            scope.origin().label(),
            scope.state().name(),
            domains,
            units,
            buses
        );
    }
    for warning in scope_plan.warnings() {
        println!("  warning: {warning}");
    }
}

pub(crate) fn print_boundaries(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
) {
    println!(
        "Boundaries ({}) for '{}':",
        expanded.boundaries.len(),
        expanded.name
    );
    for boundary in &expanded.boundaries {
        let caps = boundary.capabilities();
        let mut details = Vec::new();
        if caps.contains(rhetsim_component::BoundaryCapabilities::FUNCTION_RESET) {
            details.push("flr".to_string());
        }
        if !boundary.dma_ports.is_empty() {
            details.push(format!("dma_ports={}", boundary.dma_ports.len()));
        }
        if boundary.translation.is_some() {
            details.push("translation".to_string());
        }
        if let Some(irq) = &boundary.irq_domain {
            details.push(format!(
                "irq_domain(intid_base={},vectors={})",
                irq.intid_base, irq.vectors
            ));
        }
        if boundary.security.is_some() {
            details.push("security".to_string());
        }
        if boundary.fabric.is_some() {
            details.push("fabric".to_string());
        }
        let declarative = if boundary.declarative {
            "  declarative=true"
        } else {
            ""
        };
        let details = if details.is_empty() {
            String::new()
        } else {
            format!("  details={}", details.join(","))
        };
        println!(
            "  {}  kind={}  owner={}  sync={}  state=declared  caps={}{declarative}{details}",
            boundary.id,
            boundary.kind.name(),
            boundary.owner.name(),
            boundary.sync.name(),
            caps.names().join(",")
        );
        let viewless = matches!(
            boundary.kind,
            rhetsim_component::BoundaryKind::FabricPort
                | rhetsim_component::BoundaryKind::TranslationDomain
                | rhetsim_component::BoundaryKind::IrqDomain
                | rhetsim_component::BoundaryKind::SecurityDomain
        );
        for (index, side) in boundary.sides.iter().enumerate() {
            let side_name = if index == 0 { "a" } else { "b" };
            let view = if viewless {
                "-".to_string()
            } else {
                boundary.view_id(side)
            };
            let bus = boundary_side_bus(plans, &side.domain, side.bus.as_deref());
            let irq = match (side.irq, side.irq_sink.as_deref()) {
                (Some(line), Some(sink)) => format!("{line}->{sink}"),
                (Some(line), None) => format!("{line}->-"),
                _ => "-".to_string(),
            };
            // Declarative and viewless boundaries own no side window:
            // pcie_function keeps its PCI data paths in the adapter, a
            // declarative channel keeps the vendor IPCM data path in the
            // machine, and fabric/translation/IRQ/security boundaries are
            // metadata-only routing objects.
            let window = if boundary.kind == rhetsim_component::BoundaryKind::PcieFunction
                || boundary.declarative
                || viewless
            {
                "-".to_string()
            } else {
                format!("0x{:x}+0x{:x}", side.window_base, side.window_size)
            };
            println!(
                "    side {side_name}  domain={}  view={view}  bus={bus}  window={window}  irq={irq}",
                side.domain
            );
        }
    }
}

pub(crate) fn print_power(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!("Power domains ({}) for '{}':", plans.len(), expanded.name);
    for plan in plans {
        let scope = scope_plan
            .domain_scope(&plan.path)
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".to_string());
        let initial = plan.domain.initial_power.name();
        println!(
            "  {}  always_on={}  scope={scope}  initial={initial}",
            plan.path.as_str(),
            plan.domain.always_on
        );
    }
    println!("Power grants ({}):", expanded.power_grants.len());
    for grant in &expanded.power_grants {
        let actions = grant
            .actions
            .iter()
            .map(|action| action.name())
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "  {} side {} -> {}  actions={actions}",
            grant.boundary,
            grant.side.name(),
            grant.target
        );
    }
    let steps = expanded
        .root_boot()
        .map(|boot| boot.sequence.as_slice())
        .unwrap_or(&[]);
    print_boot_sequence(steps);
}

pub(crate) fn print_boot_sequence(steps: &[rhetsim_core::unit::BootStep]) {
    println!("Boot sequence ({} step(s)):", steps.len());
    for (index, step) in steps.iter().enumerate() {
        use rhetsim_core::unit::BootStep;
        let text = match step {
            BootStep::PowerOn { domain } => format!("power_on {domain}"),
            BootStep::PowerOff { domain } => format!("power_off {domain}"),
            BootStep::Reset { domain } => format!("reset {domain}"),
            BootStep::LoadFirmware { domain } => format!("load_firmware {domain}"),
            BootStep::WaitReady {
                domain,
                boundary,
                side,
                register,
                value,
                timeout_steps,
            } => format!(
                "wait_ready {domain} boundary={boundary} side={} register={register} value={value:#x} timeout={timeout_steps}",
                side.name()
            ),
            BootStep::Release { domain } => format!("release {domain}"),
            BootStep::Delay { steps } => format!("delay {steps}"),
        };
        println!("  {index}  {text}");
    }
}

pub(crate) fn print_boot_plan(
    plan: &rhetsim_manifest::BootAssetPlan,
    name: &str,
    steps: &[rhetsim_core::unit::BootStep],
) {
    println!("Boot asset plan for '{name}':");
    for domain in &plan.domains {
        let source = domain
            .boot_source
            .map(|source| source.name())
            .unwrap_or("-");
        println!(
            "  {}  role={}  execution={}  boot={source}  runnable={}",
            domain.path.as_str(),
            domain.role.name(),
            execution_binding_name(domain.execution),
            if domain.runnable { "yes" } else { "no" }
        );
        if let Some(reason) = &domain.reason {
            println!("    reason: {reason}");
        }
        for asset in &domain.assets {
            match (&asset.declared_path, &asset.resolved_path) {
                (Some(declared), Some(resolved)) => println!(
                    "    {}  manifest=\"{declared}\"  path=\"{}\"  addr=0x{:x}",
                    asset.kind.name(),
                    resolved.display(),
                    asset.addr.unwrap_or(0)
                ),
                _ => println!(
                    "    {}  addr=0x{:x} (address-only hint)",
                    asset.kind.name(),
                    asset.addr.unwrap_or(0)
                ),
            }
        }
        if domain.dtb_generated {
            println!("    dtb  generated from the domain view");
        }
    }
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
    print_boot_sequence(steps);
}

pub(crate) fn binding_label(binding: ExecutionBinding) -> String {
    match binding {
        ExecutionBinding::Inherit => "inherit".to_string(),
        ExecutionBinding::Passive => "passive".to_string(),
        ExecutionBinding::Local(kind) => format!("local({})", kind.name()),
    }
}

pub(crate) fn boot_role(plan: &rhetsim_manifest::DomainPlan<'_>) -> &'static str {
    if plan.path.is_root() {
        "root"
    } else if plan.execution == ExecutionBinding::Passive {
        "passive"
    } else {
        "active"
    }
}

pub(crate) fn execution_binding_name(binding: rhetsim_component::ExecutionBinding) -> String {
    match binding {
        rhetsim_component::ExecutionBinding::Inherit => "inherit".to_string(),
        rhetsim_component::ExecutionBinding::Passive => "passive".to_string(),
        rhetsim_component::ExecutionBinding::Local(kind) => {
            format!("local({})", kind.name())
        }
    }
}

pub(crate) fn boundary_side_bus(
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    domain: &str,
    bus: Option<&str>,
) -> String {
    if let Some(bus) = bus {
        return bus.to_string();
    }
    let Some(plan) = plans.iter().find(|plan| plan.domain.id == domain) else {
        return "-".to_string();
    };
    let buses: Vec<&str> = plan
        .domain
        .buses
        .iter()
        .filter_map(|bus| match bus {
            rhetsim_manifest::BusDesc::Mem { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    if buses.len() == 1 {
        buses[0].to_string()
    } else {
        "-".to_string()
    }
}
