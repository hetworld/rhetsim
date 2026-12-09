//! Boundary planning: turn expanded boundary declarations into runtime
//! boundary objects and per-domain side-view bindings.
//!
//! Side views are runtime-only units.  They are not inserted into the
//! expanded manifest, so `DomainView`, boot preflight and `--list-domains`
//! keep describing the authored topology.

use crate::expanded::{
    BoundaryDesc, BoundarySideDesc, DomainPlan, ExpandedManifest, IommuPermsDesc,
};
use crate::realizer::DomainRuntime;
use rhetsim_component::registry::DomainPath;
use rhetsim_component::{
    Boundary, BoundaryId, BoundaryKind, BoundarySide, BoundarySideId, ChannelBoundary,
    ChannelBuild, DeclarativeBoundary, DmaPort, DmaPortRegistry, DmaRequester, FabricPortBoundary,
    FabricRoute, IrqDomainBoundary, IrqDomainState, PcieFunctionBoundary, PcieFunctionRouting,
    SecurityBoundary, TranslationDomainBoundary, TranslationState,
};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::function_reset::{FunctionResetLookup, FunctionResetSink};
use rhetsim_core::iommu::{DomainId, IommuPerms};
use rhetsim_core::irq::MsiDesc;
use rhetsim_core::security::MemSecurity;
use rhetsim_core::unit::{Unit, UnitId};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Boundary runtimes plus the side views that must be installed while their
/// domains are realized.
#[derive(Default)]
pub(crate) struct BoundarySet {
    runtimes: Vec<Box<dyn Boundary>>,
    bindings: BTreeMap<DomainPath, Vec<BoundaryViewBinding>>,
    pcie_routing: BTreeMap<String, Arc<PcieFunctionRouting>>,
    dma_ports: Arc<DmaPortRegistry>,
    dma_targets: Vec<DmaPortTarget>,
    pcie_reset: Arc<PcieResetRegistry>,
}

/// Where a DMA port's accesses must land.
struct DmaPortTarget {
    port: String,
    domain: DomainPath,
    bus: Option<String>,
}

/// Function-reset routing keyed by `pcie_function` boundary id.
#[derive(Default)]
struct PcieResetRegistry {
    routing: BTreeMap<String, Arc<PcieFunctionRouting>>,
}

impl FunctionResetLookup for PcieResetRegistry {
    fn function_reset(&self, boundary: &str) -> Option<Arc<dyn FunctionResetSink>> {
        self.routing
            .get(boundary)
            .map(|routing| Arc::clone(routing) as Arc<dyn FunctionResetSink>)
    }
}

fn perms(perms: IommuPermsDesc) -> IommuPerms {
    match perms {
        IommuPermsDesc::Rw => IommuPerms::rw(),
        IommuPermsDesc::Ro => IommuPerms::ro(),
        IommuPermsDesc::Wo => IommuPerms::wo(),
    }
}

/// One side view to register and map in its domain.
pub(crate) struct BoundaryViewBinding {
    /// Boundary id.
    pub(crate) boundary_id: String,
    /// Side id (A/B).
    pub(crate) side: BoundarySideId,
    /// Qualified view unit id.
    pub(crate) view_id: UnitId,
    /// Domain-local memory bus id.
    pub(crate) bus: String,
    /// Window base in the domain.
    pub(crate) window_base: u64,
    /// Window size in bytes.
    pub(crate) window_size: u64,
    /// IRQ line on this side's controller.
    pub(crate) irq: Option<u32>,
    /// Qualified IRQ sink unit id.
    pub(crate) irq_sink: Option<UnitId>,
    /// The view unit; taken once by the owning domain.
    pub(crate) unit: Option<Box<dyn Unit>>,
}

impl BoundarySet {
    /// Build boundary runtimes and distribute side views to their domains.
    pub(crate) fn build(expanded: &ExpandedManifest, plans: &[DomainPlan<'_>]) -> OmniResult<Self> {
        let mut set = Self::default();
        // Translation and IRQ domain state must exist before a PCIe function
        // or a DMA port references it, so build the shared state in a prepass
        // and let the runtime loop attach it.
        let mut translations: BTreeMap<String, Arc<TranslationState>> = BTreeMap::new();
        let mut irq_domains: BTreeMap<String, Arc<IrqDomainState>> = BTreeMap::new();
        for desc in &expanded.boundaries {
            match desc.kind {
                BoundaryKind::TranslationDomain => {
                    let state = Arc::new(TranslationState::new());
                    if let Some(translation) = &desc.translation {
                        for stream in &translation.streams {
                            state.attach(stream.id, DomainId(stream.id))?;
                        }
                        for mapping in &translation.mappings {
                            state.attach(mapping.stream, DomainId(mapping.stream))?;
                            state.map(
                                mapping.stream,
                                mapping.iova_start,
                                mapping.iova_end,
                                mapping.pa_start,
                                perms(mapping.perms),
                            )?;
                        }
                    }
                    translations.insert(desc.id.clone(), state);
                }
                BoundaryKind::IrqDomain => {
                    let (intid_base, vectors) = desc
                        .irq_domain
                        .as_ref()
                        .map(|irq| (irq.intid_base, irq.vectors))
                        .unwrap_or((0, 0));
                    let state = Arc::new(IrqDomainState::new(intid_base, vectors));
                    if let Some(irq) = &desc.irq_domain {
                        for route in &irq.routes {
                            state.program(
                                route.stream,
                                route.vector,
                                route.intid,
                                MsiDesc {
                                    addr: 0,
                                    data: route.intid,
                                    vector: route.vector,
                                },
                                None,
                            )?;
                        }
                    }
                    irq_domains.insert(desc.id.clone(), state);
                }
                _ => {}
            }
        }
        for desc in &expanded.boundaries {
            let [side_desc_a, side_desc_b] = desc.sides.as_slice() else {
                return Err(OmniError::InvalidConfig(format!(
                    "boundary '{}' must declare exactly two sides",
                    desc.id
                )));
            };
            match desc.kind {
                BoundaryKind::Channel if desc.declarative => {
                    // Declarative channel (EM-1 IPCM): the vendor data path
                    // stays in the machine; the boundary has no side views.
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    set.runtimes
                        .push(Box::new(DeclarativeBoundary::declarative_channel(
                            BoundaryId::new(desc.id.clone()),
                            [side_a, side_b],
                        )));
                }
                BoundaryKind::Channel => {
                    let (side_a, bus_a) =
                        resolve_side(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let (side_b, bus_b) =
                        resolve_side(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let ChannelBuild { boundary, views } = ChannelBoundary::build(
                        BoundaryId::new(desc.id.clone()),
                        [side_a.clone(), side_b.clone()],
                    );
                    let [view_a, view_b] = views;
                    set.runtimes.push(Box::new(boundary));
                    set.bindings
                        .entry(side_a.domain.clone())
                        .or_default()
                        .push(binding(desc.id.clone(), side_a, bus_a, view_a));
                    set.bindings
                        .entry(side_b.domain.clone())
                        .or_default()
                        .push(binding(desc.id.clone(), side_b, bus_b, view_b));
                }
                BoundaryKind::PcieFunction => {
                    // Adapter-first: config/BAR/MSI/DMA stay in the host
                    // device. The boundary routes function-level reset and
                    // optionally owns DMA ports.
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let stream = desc
                        .pcie
                        .as_ref()
                        .and_then(|pcie| pcie.stream_id)
                        .unwrap_or(0);
                    let translation = desc
                        .pcie
                        .as_ref()
                        .and_then(|pcie| pcie.translation.as_ref())
                        .and_then(|id| translations.get(id).cloned());
                    let irq = desc
                        .pcie
                        .as_ref()
                        .and_then(|pcie| pcie.irq_domain.as_ref())
                        .and_then(|id| irq_domains.get(id).cloned());
                    let routing = Arc::new(PcieFunctionRouting::new(translation, irq, stream));
                    let mut boundary = PcieFunctionBoundary::new(
                        BoundaryId::new(desc.id.clone()),
                        [side_a, side_b],
                        Arc::clone(&routing),
                    );
                    if !desc.dma_ports.is_empty() {
                        boundary = boundary.with_dma_port();
                    }
                    set.pcie_routing.insert(desc.id.clone(), routing);
                    set.runtimes.push(Box::new(boundary));
                }
                BoundaryKind::FabricPort => {
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let routes = desc
                        .fabric
                        .as_ref()
                        .map(|fabric| {
                            fabric
                                .routes
                                .iter()
                                .map(|route| FabricRoute {
                                    side: route.side,
                                    base: route.base,
                                    size: route.size,
                                    target_base: route.target_base,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut boundary = FabricPortBoundary::new(
                        BoundaryId::new(desc.id.clone()),
                        [side_a, side_b],
                        routes,
                    );
                    if desc
                        .fabric
                        .as_ref()
                        .is_some_and(|fabric| fabric.qos.is_some())
                    {
                        boundary = boundary.with_qos();
                    }
                    set.runtimes.push(Box::new(boundary));
                }
                BoundaryKind::TranslationDomain => {
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let state = translations
                        .get(&desc.id)
                        .cloned()
                        .unwrap_or_else(|| Arc::new(TranslationState::new()));
                    set.runtimes
                        .push(Box::new(TranslationDomainBoundary::with_state(
                            BoundaryId::new(desc.id.clone()),
                            [side_a, side_b],
                            state,
                        )));
                }
                BoundaryKind::IrqDomain => {
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let (intid_base, vectors) = desc
                        .irq_domain
                        .as_ref()
                        .map(|irq| (irq.intid_base, irq.vectors))
                        .unwrap_or((0, 0));
                    let state = irq_domains
                        .get(&desc.id)
                        .cloned()
                        .unwrap_or_else(|| Arc::new(IrqDomainState::new(intid_base, vectors)));
                    set.runtimes.push(Box::new(IrqDomainBoundary::with_state(
                        BoundaryId::new(desc.id.clone()),
                        [side_a, side_b],
                        state,
                    )));
                }
                BoundaryKind::SecurityDomain => {
                    let side_a =
                        resolve_side_without_bus(desc, side_desc_a, BoundarySideId::A, plans)?;
                    let side_b =
                        resolve_side_without_bus(desc, side_desc_b, BoundarySideId::B, plans)?;
                    let worlds = desc
                        .security
                        .as_ref()
                        .map(|security| security.worlds)
                        .unwrap_or([MemSecurity::NonSecure; 2]);
                    set.runtimes.push(Box::new(SecurityBoundary::new(
                        BoundaryId::new(desc.id.clone()),
                        [side_a, side_b],
                        worlds,
                    )));
                }
            }
        }

        // 2. Boundary-owned DMA ports. Translation states are complete now,
        // so ports may reference any TranslationDomain declared on any
        // boundary. Target buses are bound after the domains are realized.
        let mut dma_ports = DmaPortRegistry::new();
        for desc in &expanded.boundaries {
            for port in &desc.dma_ports {
                let requester_side = port.requester_side.index();
                let target_side = port.target_side.index();
                let requester_plan = plan_for(plans, &desc.sides[requester_side].domain)
                    .ok_or_else(|| {
                        OmniError::InvalidConfig(format!(
                            "DMA port '{}': unknown requester domain '{}'",
                            port.id, desc.sides[requester_side].domain
                        ))
                    })?;
                let target_plan =
                    plan_for(plans, &desc.sides[target_side].domain).ok_or_else(|| {
                        OmniError::InvalidConfig(format!(
                            "DMA port '{}': unknown target domain '{}'",
                            port.id, desc.sides[target_side].domain
                        ))
                    })?;
                let translation = match &port.translation {
                    Some(id) => Some(translations.get(id).cloned().ok_or_else(|| {
                        OmniError::InvalidConfig(format!(
                            "DMA port '{}': unknown translation domain '{id}'",
                            port.id
                        ))
                    })?),
                    None if port.identity => None,
                    None => {
                        return Err(OmniError::InvalidConfig(format!(
                            "DMA port '{}': set `identity` or reference a translation domain",
                            port.id
                        )))
                    }
                };
                let view = if matches!(
                    desc.kind,
                    BoundaryKind::FabricPort
                        | BoundaryKind::TranslationDomain
                        | BoundaryKind::IrqDomain
                        | BoundaryKind::SecurityDomain
                ) {
                    String::new()
                } else {
                    desc.view_id(&desc.sides[requester_side])
                };
                let requester = DmaRequester {
                    side: port.requester_side,
                    domain: requester_plan.path.clone(),
                    unit: (!view.is_empty()).then(|| requester_plan.path.qualify(&view)),
                    stream: port.stream_id,
                };
                dma_ports.insert(Arc::new(DmaPort::new(
                    port.id.clone(),
                    requester,
                    translation,
                )));
                set.dma_targets.push(DmaPortTarget {
                    port: port.id.clone(),
                    domain: target_plan.path.clone(),
                    bus: port.target_bus.clone(),
                });
            }
        }
        set.dma_ports = Arc::new(dma_ports);
        set.pcie_reset = Arc::new(PcieResetRegistry {
            routing: set.pcie_routing.clone(),
        });
        Ok(set)
    }

    /// Registry handed to `RealizeCtx` and exposed on the platform.
    pub(crate) fn dma_registry(&self) -> Arc<DmaPortRegistry> {
        Arc::clone(&self.dma_ports)
    }

    /// Function-reset routing handed to component factories.
    pub(crate) fn function_reset_registry(&self) -> Arc<dyn FunctionResetLookup> {
        Arc::clone(&self.pcie_reset) as Arc<dyn FunctionResetLookup>
    }

    /// Bind every port to its target domain's memory bus.
    ///
    /// Domains that were reserved for an adapter (or not realized yet, such
    /// as the root in the child-domain boot path) leave the port unbound and
    /// not-ready; a warning records the reason.
    pub(crate) fn bind_dma_buses(&self, domains: &[DomainRuntime]) -> Vec<String> {
        let mut warnings = Vec::new();
        for target in &self.dma_targets {
            let Some(port) = self.dma_ports.get(&target.port) else {
                continue;
            };
            let Some(runtime) = domains.iter().find(|runtime| runtime.path == target.domain) else {
                warnings.push(format!(
                    "DMA port '{}': target domain '{}' was not realized; port stays not-ready",
                    target.port,
                    target.domain.as_str()
                ));
                continue;
            };
            let bus = match target.bus.as_deref() {
                Some(id) => runtime.buses.mem_buses.get(id).cloned(),
                None if runtime.buses.mem_buses.len() == 1 => {
                    runtime.buses.mem_buses.values().next().cloned()
                }
                None => None,
            };
            match bus {
                Some(bus) => port.attach_target(bus),
                None => warnings.push(format!(
                    "DMA port '{}': target domain '{}' has no unique memory bus; port stays not-ready",
                    target.port,
                    target.domain.as_str()
                )),
            }
        }
        warnings
    }

    /// Function-reset routing state for a PCIe boundary.
    #[allow(dead_code)] // Used by the DC-1 FLR bridge (A5.3).
    pub(crate) fn pcie_routing(&self, id: &str) -> Option<&Arc<PcieFunctionRouting>> {
        self.pcie_routing.get(id)
    }

    /// Take the side views belonging to one domain.
    pub(crate) fn take_bindings(&mut self, path: &DomainPath) -> Vec<BoundaryViewBinding> {
        self.bindings.remove(path).unwrap_or_default()
    }

    /// Arm every boundary after all domains have been realized.
    pub(crate) fn arm(&mut self) -> OmniResult<()> {
        for boundary in &mut self.runtimes {
            boundary.arm()?;
        }
        Ok(())
    }

    /// Transfer ownership of the runtime boundaries to the platform.
    pub(crate) fn into_boundaries(self) -> Vec<Box<dyn Boundary>> {
        self.runtimes
    }
}

fn binding(
    boundary_id: String,
    side: BoundarySide,
    bus: String,
    unit: Box<dyn Unit>,
) -> BoundaryViewBinding {
    BoundaryViewBinding {
        boundary_id,
        side: side.id,
        view_id: side.view,
        bus,
        window_base: side.window_base,
        window_size: side.window_size,
        irq: side.irq,
        irq_sink: side.irq_sink,
        unit: Some(unit),
    }
}

fn plan_for<'p, 'm>(plans: &'p [DomainPlan<'m>], domain: &str) -> Option<&'p DomainPlan<'m>> {
    plans.iter().find(|plan| plan.domain.id == domain)
}

fn resolve_side(
    boundary: &BoundaryDesc,
    side: &BoundarySideDesc,
    side_id: BoundarySideId,
    plans: &[DomainPlan<'_>],
) -> OmniResult<(BoundarySide, String)> {
    let plan = plans
        .iter()
        .find(|plan| plan.domain.id == side.domain)
        .ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "boundary '{}' side {}: unknown domain '{}'",
                boundary.id,
                side_id.name(),
                side.domain
            ))
        })?;
    let view = plan.path.qualify(&boundary.view_id(side));
    let bus = resolve_mem_bus(boundary, side, &side_id, plan)?;
    let irq_sink = side.irq_sink.as_deref().map(|sink| plan.path.qualify(sink));
    let runtime = BoundarySide {
        id: side_id,
        domain: plan.path.clone(),
        view,
        window_base: side.window_base,
        window_size: side.window_size,
        irq: side.irq,
        irq_sink,
    };
    Ok((runtime, bus))
}

fn resolve_side_without_bus(
    boundary: &BoundaryDesc,
    side: &BoundarySideDesc,
    side_id: BoundarySideId,
    plans: &[DomainPlan<'_>],
) -> OmniResult<BoundarySide> {
    let plan = plans
        .iter()
        .find(|plan| plan.domain.id == side.domain)
        .ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "boundary '{}' side {}: unknown domain '{}'",
                boundary.id,
                side_id.name(),
                side.domain
            ))
        })?;
    Ok(BoundarySide {
        id: side_id,
        domain: plan.path.clone(),
        view: plan.path.qualify(&boundary.view_id(side)),
        window_base: side.window_base,
        window_size: side.window_size,
        irq: side.irq,
        irq_sink: side.irq_sink.as_deref().map(|sink| plan.path.qualify(sink)),
    })
}

fn resolve_mem_bus(
    boundary: &BoundaryDesc,
    side: &BoundarySideDesc,
    side_id: &BoundarySideId,
    plan: &DomainPlan<'_>,
) -> OmniResult<String> {
    let mem_buses: Vec<&str> = plan
        .domain
        .buses
        .iter()
        .filter_map(|bus| match bus {
            crate::manifest::BusDesc::Mem { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    match side.bus.as_deref() {
        Some(id) if mem_buses.contains(&id) => Ok(id.to_string()),
        Some(id) => Err(OmniError::InvalidConfig(format!(
            "boundary '{}' side {}: bus '{}' is not a memory bus in domain '{}'",
            boundary.id,
            side_id.name(),
            id,
            plan.path.as_str()
        ))),
        None if mem_buses.len() == 1 => Ok(mem_buses[0].to_string()),
        None if mem_buses.is_empty() => Err(OmniError::InvalidConfig(format!(
            "boundary '{}' side {}: domain '{}' has no memory bus for the window",
            boundary.id,
            side_id.name(),
            plan.path.as_str()
        ))),
        None => Err(OmniError::InvalidConfig(format!(
            "boundary '{}' side {}: domain '{}' has multiple memory buses; set `bus`",
            boundary.id,
            side_id.name(),
            plan.path.as_str()
        ))),
    }
}
