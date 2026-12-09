//! Realizer / ComponentRegistry / Platform — Manifest → 运行时平台
//!
//! The realizer is the generic assembly path: memory targets are created
//! first, mapped into their `MemBus`es, then executable units are built from
//! the registry and given a `RealizeCtx`. Concrete component crates are
//! registered by the composition root (the CLI), so this crate stays free of
//! component dependencies.

use crate::boundary_plan::{BoundarySet, BoundaryViewBinding};
use crate::compat::catalog_from_registry;
use crate::expanded::{DomainPlan, ExpandedManifest, ExpandedUnit};
use crate::expander::Expander;
use crate::manifest::{BootDesc, BusDesc, FidelityRequest, Manifest, PcieEndpointDesc, UnitDesc};
use crate::power_plan::build_power_manager;
use crate::scope_plan::{plan_scopes, ScopePlan};
use crate::validator::Validator;
use rhetsim_component::class::{ComponentClass, ComponentFactory};
use rhetsim_component::{
    Boundary, BoundaryCapabilities, BoundarySideId, Clock, Component, ComponentBuildCtx,
    ComponentCatalog, DmaPortRegistry, DomainPath, DomainPowerState, ExecutionBinding,
    ExecutionScope, PowerAction, PowerGrant, PowerManager, ResolvedExecution, ScopeId, ScopeOrigin,
    ScopedUnitRegistry, TraceSink,
};
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::bus::{
    data_bus::DataBus,
    interconnect_bus::InterconnectBus,
    irq_bus::{IrqBus, IrqRouter},
    mem_bus::MemBus,
    pcie_bus::{PcieBus, PcieEndpoint, PcieRootComplex},
    power_bus::PowerBus,
    reset_bus::ResetBus,
    sync_bus::SyncBus,
};
use rhetsim_core::error::OmniResult;
use rhetsim_core::host::HostMemory;
use rhetsim_core::irq::IrqLine;
use rhetsim_core::mem::{MemAttrs, MemTarget};
use rhetsim_core::mem_handle::UnitMemTarget;
use rhetsim_core::registry::UnitRegistry;
use rhetsim_core::snapshot::PlatformSnapshot;
use rhetsim_core::time::TimelineHandle;
use rhetsim_core::unit::{RealizeCtx, RunGate, Unit, UnitCaps, UnitId};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// 组件描述符：注册表向 Realizer、CLI 和测试暴露的元数据。
#[derive(Debug, Clone)]
pub struct ComponentDesc {
    /// Manifest `kind` 字符串。
    pub kind: String,
    /// 组件版本（SemVer）。
    pub version: String,
    /// 组件提供的能力。
    pub caps: UnitCaps,
    /// 支持的保真等级，第一个是默认等级。
    pub fidelity: Vec<FidelityLevel>,
    /// 可选的配置 schema。
    pub schema: Option<serde_json::Value>,
}

impl ComponentDesc {
    pub fn new(kind: impl Into<String>, version: impl Into<String>, caps: UnitCaps) -> Self {
        Self {
            kind: kind.into(),
            version: version.into(),
            caps,
            fidelity: vec![FidelityLevel::Functional],
            schema: None,
        }
    }

    pub fn with_fidelity(mut self, levels: &[FidelityLevel]) -> Self {
        self.fidelity = levels.to_vec();
        self
    }

    pub fn with_schema(mut self, schema: serde_json::Value) -> Self {
        self.schema = Some(schema);
        self
    }

    /// 默认保真等级。
    pub fn default_fidelity(&self) -> FidelityLevel {
        self.fidelity
            .first()
            .copied()
            .unwrap_or(FidelityLevel::Functional)
    }
}

/// 单元工厂的构建上下文。
pub struct UnitBuildCtx<'a> {
    /// 正在构建的 unit 描述。
    pub desc: &'a UnitDesc,
    /// Manifest 所在目录（解析相对路径）。
    pub manifest_dir: &'a Path,
    /// 该单元作为 initiator 的 MemBus（若参与内存总线）。
    pub mem_bus: Option<Arc<MemBus>>,
    /// Function-reset routing for `pcie_function` consumers.
    pub function_reset: Option<Arc<dyn rhetsim_core::function_reset::FunctionResetLookup>>,
    /// Realizer 为该单元解析出的实际模型保真等级。
    pub fidelity: FidelityLevel,
}

/// 可执行/可寻址单元的工厂。
pub type UnitFactory = Box<dyn Fn(&UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> + Send + Sync>;

/// 内存目标的工厂（DRAM/SRAM/GDDR 等）。
pub type MemoryFactory =
    Box<dyn Fn(&UnitBuildCtx<'_>) -> OmniResult<Arc<dyn MemTarget>> + Send + Sync>;

/// PCIe Endpoint 的工厂。
pub type PcieEndpointFactory =
    Box<dyn Fn(&UnitDesc, &PcieEndpointDesc) -> OmniResult<Arc<dyn PcieEndpoint>> + Send + Sync>;

/// PCIe Root Complex 的工厂。
pub type PcieRootComplexFactory =
    Box<dyn Fn(&UnitDesc) -> OmniResult<Arc<dyn PcieRootComplex>> + Send + Sync>;

/// 已注册单元组件。
pub struct RegisteredUnit {
    pub desc: ComponentDesc,
    pub factory: UnitFactory,
}

/// 已注册内存组件。
pub struct RegisteredMemory {
    pub desc: ComponentDesc,
    pub factory: MemoryFactory,
}

/// 已注册 PCIe Endpoint 组件。
pub struct RegisteredPcieEndpoint {
    pub desc: ComponentDesc,
    pub factory: PcieEndpointFactory,
}

/// 已注册 PCIe Root Complex 组件。
pub struct RegisteredPcieRootComplex {
    pub desc: ComponentDesc,
    pub factory: PcieRootComplexFactory,
}

/// 组件注册表
pub struct ComponentRegistry {
    units: HashMap<String, RegisteredUnit>,
    memories: HashMap<String, RegisteredMemory>,
    pcie_endpoints: HashMap<String, RegisteredPcieEndpoint>,
    pcie_root_complexes: HashMap<String, RegisteredPcieRootComplex>,
}

impl ComponentRegistry {
    pub fn new() -> Self {
        Self {
            units: HashMap::new(),
            memories: HashMap::new(),
            pcie_endpoints: HashMap::new(),
            pcie_root_complexes: HashMap::new(),
        }
    }

    /// 注册一个可执行/可寻址单元组件。
    pub fn register_unit(&mut self, desc: ComponentDesc, factory: UnitFactory) {
        self.units
            .insert(desc.kind.clone(), RegisteredUnit { desc, factory });
    }

    /// 注册一个内存目标组件。
    pub fn register_memory(&mut self, desc: ComponentDesc, factory: MemoryFactory) {
        self.memories
            .insert(desc.kind.clone(), RegisteredMemory { desc, factory });
    }

    /// 注册一个 PCIe Endpoint 组件。
    pub fn register_pcie_endpoint(&mut self, desc: ComponentDesc, factory: PcieEndpointFactory) {
        self.pcie_endpoints
            .insert(desc.kind.clone(), RegisteredPcieEndpoint { desc, factory });
    }

    /// 注册一个 PCIe Root Complex 组件。
    pub fn register_pcie_root_complex(
        &mut self,
        desc: ComponentDesc,
        factory: PcieRootComplexFactory,
    ) {
        self.pcie_root_complexes.insert(
            desc.kind.clone(),
            RegisteredPcieRootComplex { desc, factory },
        );
    }

    pub fn unit(&self, kind: &str) -> Option<&RegisteredUnit> {
        self.units.get(kind)
    }

    pub fn memory(&self, kind: &str) -> Option<&RegisteredMemory> {
        self.memories.get(kind)
    }

    pub fn pcie_endpoint(&self, kind: &str) -> Option<&RegisteredPcieEndpoint> {
        self.pcie_endpoints.get(kind)
    }

    pub fn pcie_root_complex(&self, kind: &str) -> Option<&RegisteredPcieRootComplex> {
        self.pcie_root_complexes.get(kind)
    }

    /// 按 kind 查找描述符（单元或内存）。
    pub fn describe(&self, kind: &str) -> Option<&ComponentDesc> {
        self.units
            .get(kind)
            .map(|entry| &entry.desc)
            .or_else(|| self.memories.get(kind).map(|entry| &entry.desc))
            .or_else(|| self.pcie_endpoints.get(kind).map(|entry| &entry.desc))
            .or_else(|| self.pcie_root_complexes.get(kind).map(|entry| &entry.desc))
    }

    /// 已注册的 kind 列表（已排序）。
    pub fn known_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self
            .units
            .keys()
            .chain(self.memories.keys())
            .chain(self.pcie_endpoints.keys())
            .chain(self.pcie_root_complexes.keys())
            .map(|kind| kind.as_str())
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        kinds
    }

    /// Iterate over registered unit classes (legacy compatibility adapter).
    pub fn iter_units(&self) -> impl Iterator<Item = &RegisteredUnit> {
        self.units.values()
    }

    /// Iterate over registered memory classes (legacy compatibility adapter).
    pub fn iter_memories(&self) -> impl Iterator<Item = &RegisteredMemory> {
        self.memories.values()
    }
}

impl Default for ComponentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 运行时 Bus 集合
pub struct BusSet {
    pub mem_buses: HashMap<String, Arc<MemBus>>,
    pub irq_buses: HashMap<String, IrqBus>,
    pub data_buses: HashMap<String, DataBus>,
    pub sync_buses: HashMap<String, SyncBus>,
    pub pcie_buses: HashMap<String, PcieBus>,
    pub reset_buses: HashMap<String, ResetBus>,
    pub power_buses: HashMap<String, PowerBus>,
    pub interconnect_buses: HashMap<String, InterconnectBus>,
}

impl BusSet {
    pub fn new() -> Self {
        Self {
            mem_buses: HashMap::new(),
            irq_buses: HashMap::new(),
            data_buses: HashMap::new(),
            sync_buses: HashMap::new(),
            pcie_buses: HashMap::new(),
            reset_buses: HashMap::new(),
            power_buses: HashMap::new(),
            interconnect_buses: HashMap::new(),
        }
    }
}

impl Default for BusSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Runtime state of one domain.
pub struct DomainRuntime {
    /// Domain path.
    pub path: DomainPath,
    /// Parent domain path; `None` for the root domain.
    pub parent: Option<DomainPath>,
    /// Domain-scoped unit registry.
    pub units: ScopedUnitRegistry,
    /// Domain-local buses.
    pub buses: BusSet,
    /// Host-side memory views, keyed by qualified unit id.
    pub host_memory: BTreeMap<String, Arc<dyn HostMemory>>,
    /// Domain-local IRQ router.
    pub irq_router: IrqRouter,
    /// Resolved domain execution binding.
    pub execution: ResolvedExecution,
    /// Realized component metadata.
    pub components: Vec<Component>,
}

/// Runtime state of the non-root domains realized by a boot that only
/// executes the root domain (F1.3 passive-child plumbing).
#[derive(Default)]
pub struct ChildDomains {
    /// Non-root domains in canonical plan order (parents before children).
    pub domains: Vec<DomainRuntime>,
    /// Non-root domains reserved for the boot machine (F1.9).
    pub boot_domains: Vec<ChildBootDomain>,
    /// Platform-wide scope allocation for the expanded document.
    pub scopes: Vec<ExecutionScope>,
    /// Root-side boundary views awaiting installation in the boot machine.
    pub root_views: Vec<BootBoundaryView>,
    /// Boundary runtimes; unarmed until the boot path installs root views.
    pub boundaries: Vec<Box<dyn Boundary>>,
    /// Boundary-owned DMA ports, keyed by port id.
    pub dma_ports: Arc<DmaPortRegistry>,
    /// Power state and authorization metadata for the boot path.
    pub power: PowerManager,
    /// Qualified unit id -> resolved model fidelity.
    pub fidelity: BTreeMap<String, FidelityLevel>,
    /// Qualified unit id -> raw requested fidelity.
    pub requested_fidelity: BTreeMap<String, Option<FidelityRequest>>,
    /// Warnings collected while realizing child domains.
    pub warnings: Vec<String>,
}

impl ChildDomains {
    /// Look up an allocated execution scope.
    pub fn scope(&self, id: ScopeId) -> Option<&ExecutionScope> {
        self.scopes.iter().find(|scope| scope.id() == id)
    }
}

/// One non-root domain whose units are built by the boot machine instead of
/// the generic Realizer (F1.9 active child).
pub struct ChildBootDomain {
    /// Domain path.
    pub path: DomainPath,
    /// Parent domain path.
    pub parent: Option<DomainPath>,
    /// Resolved execution binding, scope and mode.
    pub execution: ResolvedExecution,
    /// Child-side boundary views; the boot machine owns the units.
    pub boundary_views: Vec<BootBoundaryView>,
}

/// Root-side boundary view returned to the boot machine.
pub struct BootBoundaryView {
    /// Boundary id.
    pub boundary_id: String,
    /// Side id (A/B).
    pub side: BoundarySideId,
    /// Qualified view unit id.
    pub view_id: UnitId,
    /// Root-side resolved memory bus id (diagnostic).
    pub bus: String,
    /// Window base in the root domain.
    pub window_base: u64,
    /// Window size in bytes.
    pub window_size: u64,
    /// IRQ line on the root controller.
    pub irq: Option<u32>,
    /// Qualified root IRQ sink unit id.
    pub irq_sink: Option<UnitId>,
    /// The view unit; the boot machine takes it once.
    pub unit: Option<Box<dyn Unit>>,
}

impl BootBoundaryView {
    fn from_binding(binding: BoundaryViewBinding) -> Self {
        Self {
            boundary_id: binding.boundary_id,
            side: binding.side,
            view_id: binding.view_id,
            bus: binding.bus,
            window_base: binding.window_base,
            window_size: binding.window_size,
            irq: binding.irq,
            irq_sink: binding.irq_sink,
            unit: binding.unit,
        }
    }
}

/// 运行时平台 — realize 的产物
pub struct Platform {
    pub name: String,
    pub domains: Vec<DomainRuntime>,
    /// Execution scopes allocated at realization time, in id order.
    pub scopes: Vec<ExecutionScope>,
    /// Platform-owned boundaries, in declaration order.
    pub boundaries: Vec<Box<dyn Boundary>>,
    /// Boundary-owned DMA ports, keyed by port id.
    pub dma_ports: Arc<DmaPortRegistry>,
    /// Platform power state and authorization authority.
    pub power: PowerManager,
    pub boot: BootDesc,
    /// Flat author input, or the root-domain projection of a v2 document.
    pub manifest: Manifest,
    /// Full expanded document, including child domains.
    pub expanded: ExpandedManifest,
    /// Unit id -> resolved model fidelity.
    pub fidelity: BTreeMap<String, FidelityLevel>,
    /// Unit id -> raw requested fidelity (preset or level; None = default).
    pub requested_fidelity: BTreeMap<String, Option<FidelityRequest>>,
    /// 未实现或跳过的声明，供 CLI 记录。
    pub warnings: Vec<String>,
    /// Adapter-owned domain gates bound by the CLI (F1.12).
    pub domain_run_gates: BTreeMap<DomainPath, Arc<dyn RunGate>>,
}

impl Platform {
    /// Root domain.
    pub fn root(&self) -> &DomainRuntime {
        self.domains
            .iter()
            .find(|domain| domain.path.is_root())
            .expect("platform has no root domain")
    }

    /// Mutable root domain.
    pub fn root_mut(&mut self) -> &mut DomainRuntime {
        self.domains
            .iter_mut()
            .find(|domain| domain.path.is_root())
            .expect("platform has no root domain")
    }

    /// Find a domain by path.
    pub fn domain(&self, path: &DomainPath) -> Option<&DomainRuntime> {
        self.domains.iter().find(|domain| &domain.path == path)
    }

    /// Find a domain by path, mutably.
    pub fn domain_mut(&mut self, path: &DomainPath) -> Option<&mut DomainRuntime> {
        self.domains.iter_mut().find(|domain| &domain.path == path)
    }

    /// Direct children of a domain, in canonical domain order.
    pub fn children_of<'a>(
        &'a self,
        path: &'a DomainPath,
    ) -> impl Iterator<Item = &'a DomainRuntime> + 'a {
        self.domains
            .iter()
            .filter(move |domain| domain.parent.as_ref() == Some(path))
    }

    /// Allocated execution scopes in id order.
    pub fn scopes(&self) -> &[ExecutionScope] {
        &self.scopes
    }

    /// Platform-owned boundaries in declaration order.
    pub fn boundaries(&self) -> &[Box<dyn Boundary>] {
        &self.boundaries
    }

    /// Look up a boundary by id.
    pub fn boundary(&self, id: &str) -> Option<&dyn Boundary> {
        self.boundaries
            .iter()
            .find(|boundary| boundary.id().as_str() == id)
            .map(|boundary| boundary.as_ref())
    }

    /// Bind an adapter-owned execution gate to a domain (F1.12).
    pub fn bind_domain_run_gate(&mut self, path: DomainPath, gate: Arc<dyn RunGate>) {
        self.domain_run_gates.insert(path, gate);
    }

    /// Adapter-owned execution gate for a domain, when one was bound.
    pub fn domain_run_gate(&self, path: &DomainPath) -> Option<&Arc<dyn RunGate>> {
        self.domain_run_gates.get(path)
    }

    /// Reset all boundaries: clear shared state and deassert IRQ lines.
    pub fn reset_boundaries(&mut self) -> OmniResult<()> {
        for boundary in &mut self.boundaries {
            boundary.reset()?;
        }
        Ok(())
    }

    /// Current power state of a domain.
    pub fn power_state(&self, path: &DomainPath) -> Option<DomainPowerState> {
        self.power.state(path)
    }

    /// Whether the domain is declared always-on.
    pub fn is_always_on(&self, path: &DomainPath) -> bool {
        self.power.is_always_on(path)
    }

    /// Manifest power grants resolved to runtime domains.
    pub fn power_grants(&self) -> &[PowerGrant] {
        self.power.grants()
    }

    /// All execution scopes owned by a domain: the primary scope plus
    /// component-local scopes whose unit belongs to that domain.
    pub fn scopes_for_domain(&self, path: &DomainPath) -> Vec<ScopeId> {
        let mut scopes = Vec::new();
        let Some(domain) = self.domain(path) else {
            return scopes;
        };
        if let Some(primary) = domain.execution.scope {
            scopes.push(primary);
        }
        for scope in &self.scopes {
            if let ScopeOrigin::Component(unit) = scope.origin() {
                if domain.units.get(unit).is_some() && !scopes.contains(&scope.id()) {
                    scopes.push(scope.id());
                }
            }
        }
        scopes
    }

    /// Request a power action through a boundary side.  The boundary must
    /// advertise `power_control` and the manifest must grant the action.
    pub fn request_power(
        &mut self,
        boundary_id: &str,
        side: BoundarySideId,
        target: &DomainPath,
        action: PowerAction,
    ) -> OmniResult<()> {
        let (id, capabilities) = {
            let boundary = self.boundary(boundary_id).ok_or_else(|| {
                rhetsim_core::error::OmniError::UnitNotFound(format!("boundary '{boundary_id}'"))
            })?;
            (boundary.id().clone(), boundary.capabilities())
        };
        if !capabilities.contains(BoundaryCapabilities::POWER_CONTROL) {
            return Err(rhetsim_core::error::OmniError::PermissionDenied(format!(
                "boundary '{boundary_id}' has no power_control capability"
            )));
        }
        self.power.authorize(&id, side, target, action)?;
        self.apply_power(target, action)
    }

    /// Platform-owned power request (no grant check; always-on still applies).
    pub fn set_power(&mut self, target: &DomainPath, action: PowerAction) -> OmniResult<()> {
        self.apply_power(target, action)
    }

    /// Look up an execution scope by id.
    pub fn scope(&self, id: ScopeId) -> Option<&ExecutionScope> {
        self.scopes
            .get(id as usize)
            .filter(|scope| scope.id() == id)
    }

    /// Mutable execution scope lookup.
    pub fn scope_mut(&mut self, id: ScopeId) -> Option<&mut ExecutionScope> {
        self.scopes
            .get_mut(id as usize)
            .filter(|scope| scope.id() == id)
    }

    /// Primary scope driving a domain; `None` for Passive domains.
    pub fn scope_for_domain(&self, path: &DomainPath) -> Option<&ExecutionScope> {
        self.domain(path)
            .and_then(|domain| domain.execution.scope)
            .and_then(|id| self.scope(id))
    }

    /// Domains whose primary scope is `id`.
    pub fn domains_for_scope<'a>(
        &'a self,
        id: ScopeId,
    ) -> impl Iterator<Item = &'a DomainRuntime> + 'a {
        self.domains
            .iter()
            .filter(move |domain| domain.execution.scope == Some(id))
    }

    /// Effective scope for a unit (component-local scope wins).
    pub fn scope_for_unit(&self, id: &UnitId) -> Option<&ExecutionScope> {
        let domain = self
            .domains
            .iter()
            .find(|domain| domain.units.get(id).is_some())?;
        if let Some(component) = domain
            .components
            .iter()
            .find(|component| &component.id == id)
        {
            return component.execution.scope.and_then(|sid| self.scope(sid));
        }
        domain.execution.scope.and_then(|sid| self.scope(sid))
    }

    /// Start a scope (Created -> Running).
    pub fn start_scope(&mut self, id: ScopeId) -> OmniResult<()> {
        self.scope_mut(id)
            .ok_or_else(|| rhetsim_core::error::OmniError::UnitNotFound(format!("scope {id}")))?
            .start()
    }

    /// Pause a scope (Running -> Paused).
    pub fn pause_scope(&mut self, id: ScopeId) -> OmniResult<()> {
        self.scope_mut(id)
            .ok_or_else(|| rhetsim_core::error::OmniError::UnitNotFound(format!("scope {id}")))?
            .pause()
    }

    /// Resume a scope (Paused -> Running).
    pub fn resume_scope(&mut self, id: ScopeId) -> OmniResult<()> {
        self.scope_mut(id)
            .ok_or_else(|| rhetsim_core::error::OmniError::UnitNotFound(format!("scope {id}")))?
            .resume()
    }

    /// Stop a scope (terminal state; domains are not destroyed).
    pub fn stop_scope(&mut self, id: ScopeId) -> OmniResult<()> {
        self.scope_mut(id)
            .ok_or_else(|| rhetsim_core::error::OmniError::UnitNotFound(format!("scope {id}")))?
            .stop()
    }

    /// Restart a stopped scope (power-on after a power cycle).
    pub fn restart_scope(&mut self, id: ScopeId) -> OmniResult<()> {
        self.scope_mut(id)
            .ok_or_else(|| rhetsim_core::error::OmniError::UnitNotFound(format!("scope {id}")))?
            .restart()
    }

    /// Apply a power action: validate the transition, reset boundaries when
    /// requested, update every scope owned by the domain and commit the state.
    fn apply_power(&mut self, target: &DomainPath, action: PowerAction) -> OmniResult<()> {
        if self.domain(target).is_none() {
            return Err(rhetsim_core::error::OmniError::UnitNotFound(format!(
                "domain '{}'",
                target.as_str()
            )));
        }
        if let Some(primary) = self
            .domain(target)
            .and_then(|domain| domain.execution.scope)
        {
            if let Some(scope) = self.scope(primary) {
                if scope.domains() != std::slice::from_ref(target) {
                    return Err(rhetsim_core::error::OmniError::NotSupported(
                        "power transitions on a shared execution scope",
                    ));
                }
            }
        }

        let transition = self.power.begin(target, action)?;
        let gate = self.domain_run_gates.get(target).cloned();
        if let Some(gate) = &gate {
            match action {
                PowerAction::Off => gate.quiesce(),
                PowerAction::Suspend => gate.suspend(),
                PowerAction::Reset => gate.request_reset(),
                PowerAction::On | PowerAction::Resume => {}
            }
        }
        let result = (|| {
            if action == PowerAction::Reset {
                crate::power_runtime::reset_boundaries_touching(&mut self.boundaries, target)?;
            }
            for scope in self.scopes_for_domain(target) {
                crate::power_runtime::apply_scope_power(&mut self.scopes, scope, action)?;
            }
            if let Some(gate) = &gate {
                if matches!(
                    action,
                    PowerAction::On | PowerAction::Resume | PowerAction::Reset
                ) {
                    gate.resume();
                }
            }
            Ok(())
        })();
        if result.is_ok() {
            self.publish_power_states();
        }
        self.power.finish(&transition, result.is_ok());
        result
    }

    /// Publish every boundary side's peer-domain power state.
    fn publish_power_states(&mut self) {
        for boundary in &mut self.boundaries {
            if !boundary
                .capabilities()
                .contains(BoundaryCapabilities::POWER_CONTROL)
            {
                continue;
            }
            let peers = {
                let sides = boundary.sides();
                [sides[0].domain.clone(), sides[1].domain.clone()]
            };
            for side in [BoundarySideId::A, BoundarySideId::B] {
                let peer = &peers[side.peer().index()];
                if let Some(state) = self.power.state(peer) {
                    let _ = boundary.set_power_state(side, state);
                }
            }
        }
    }

    /// Root unit registry (compatibility accessor).
    pub fn unit_reg(&self) -> &UnitRegistry {
        self.root().units.inner()
    }

    /// Root bus set (compatibility accessor).
    pub fn buses(&self) -> &BusSet {
        &self.root().buses
    }

    /// Root IRQ router (compatibility accessor).
    pub fn irq_router(&self) -> &IrqRouter {
        &self.root().irq_router
    }

    /// Find a unit in any domain.
    pub fn unit(&self, id: &UnitId) -> Option<Arc<Mutex<Box<dyn Unit>>>> {
        self.domains.iter().find_map(|domain| domain.units.get(id))
    }

    /// Find a host memory view by qualified id.
    pub fn host_memory(&self, id: &str) -> Option<Arc<dyn HostMemory>> {
        self.domains
            .iter()
            .find_map(|domain| domain.host_memory.get(id).cloned())
    }

    /// All units across domains, in domain order.
    pub fn all_units(&self) -> Vec<Arc<Mutex<Box<dyn Unit>>>> {
        self.domains
            .iter()
            .flat_map(|domain| domain.units.inner().all_units())
            .collect()
    }

    /// All executable units across domains.
    pub fn executable_units(&self) -> Vec<Arc<Mutex<Box<dyn Unit>>>> {
        self.domains
            .iter()
            .flat_map(|domain| domain.units.inner().executable_units())
            .collect()
    }

    pub fn hot_add(
        &mut self,
        _unit: UnitDesc,
        _buses: Vec<BusDesc>,
        _realizer: &Realizer,
    ) -> OmniResult<UnitId> {
        Err(rhetsim_core::error::OmniError::NotSupported("hot_add"))
    }

    pub fn hot_remove(&mut self, _unit_id: &UnitId) -> OmniResult<()> {
        Err(rhetsim_core::error::OmniError::NotSupported("hot_remove"))
    }

    pub fn snapshot(&self) -> OmniResult<PlatformSnapshot> {
        Ok(PlatformSnapshot::new(&self.name))
    }

    pub fn restore(_snap: PlatformSnapshot, _realizer: &Realizer) -> OmniResult<Platform> {
        Err(rhetsim_core::error::OmniError::NotSupported("restore"))
    }
}

/// Realizer — 把 Manifest 转换为运行时 Platform
pub struct Realizer {
    /// PCIe endpoint/root-complex sidecar until A3 class factories cover them.
    registry: Arc<ComponentRegistry>,
    /// Authoritative unit/memory class catalog.
    catalog: Arc<ComponentCatalog>,
    /// Deterministic clock injected into component build contexts.
    clock: Option<Clock>,
    /// Optional process-wide timeline injected into component build contexts.
    timeline: Option<TimelineHandle>,
    /// Optional trace sink injected into component build contexts.
    trace_sink: Option<Arc<dyn TraceSink>>,
}

impl Realizer {
    pub fn new(registry: Arc<ComponentRegistry>) -> Self {
        let catalog = catalog_from_registry(Arc::clone(&registry))
            .expect("legacy component registry should convert to a catalog");
        Self {
            registry,
            catalog: Arc::new(catalog),
            clock: None,
            timeline: None,
            trace_sink: None,
        }
    }

    /// Build a realizer from an explicit catalog; only catalog classes are
    /// available (the PCIe sidecar is empty).
    pub fn with_catalog(catalog: Arc<ComponentCatalog>) -> Self {
        Self {
            registry: Arc::new(ComponentRegistry::new()),
            catalog,
            clock: None,
            timeline: None,
            trace_sink: None,
        }
    }

    /// Inject a deterministic clock into every component build context.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Inject the process-wide timeline into every component build context.
    pub fn with_timeline(mut self, timeline: TimelineHandle) -> Self {
        self.timeline = Some(timeline);
        self
    }

    /// Inject a trace sink into every component build context.
    pub fn with_trace_sink(mut self, sink: Arc<dyn TraceSink>) -> Self {
        self.trace_sink = Some(sink);
        self
    }

    /// Build a realizer from a catalog plus a legacy registry sidecar for
    /// PCIe endpoint/root-complex factories.
    pub fn with_catalog_and_registry(
        catalog: Arc<ComponentCatalog>,
        registry: Arc<ComponentRegistry>,
    ) -> Self {
        Self {
            registry,
            catalog,
            clock: None,
            timeline: None,
            trace_sink: None,
        }
    }

    fn class(&self, kind: &str) -> Option<&ComponentClass> {
        self.catalog.get(kind).map(|class| class.as_ref())
    }

    /// 组装平台；相对路径以当前目录为基准（兼容旧调用）。
    pub fn realize(&self, manifest: &Manifest) -> OmniResult<Platform> {
        self.realize_with_dir(manifest, Path::new(""))
    }

    /// 组装平台：内存目标 → Mem 总线 → 其余总线 → 单元 → realize()。
    pub fn realize_with_dir(
        &self,
        manifest: &Manifest,
        manifest_dir: &Path,
    ) -> OmniResult<Platform> {
        let validator = Validator::new();
        let report = validator.validate(manifest)?;
        if !report.is_ok() {
            return Err(rhetsim_core::error::OmniError::RealizeFailed(
                report.errors.join("; "),
            ));
        }

        let expanded = Expander::new().expand(manifest)?;
        self.realize_expanded_domains(&expanded, manifest_dir, Some(manifest))
    }

    fn check_expanded_with_catalog(&self, expanded: &ExpandedManifest) -> OmniResult<()> {
        let validator = Validator::new();
        let report = validator.validate_expanded_with_catalog(expanded, &self.catalog)?;
        if report.is_ok() {
            Ok(())
        } else {
            Err(rhetsim_core::error::OmniError::RealizeFailed(
                report.errors.join("; "),
            ))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn realize_plans(
        &self,
        plans: &[DomainPlan<'_>],
        manifest_dir: &Path,
        fidelity: &mut BTreeMap<String, FidelityLevel>,
        requested_fidelity: &mut BTreeMap<String, Option<FidelityRequest>>,
        warnings: &mut Vec<String>,
        scope_plan: &ScopePlan,
        boundary_set: &mut BoundarySet,
    ) -> OmniResult<Vec<DomainRuntime>> {
        let mut domains = Vec::with_capacity(plans.len());
        for plan in plans {
            domains.push(self.realize_domain(
                plan,
                manifest_dir,
                fidelity,
                requested_fidelity,
                warnings,
                scope_plan,
                boundary_set,
            )?);
        }
        Ok(domains)
    }

    fn realize_expanded_domains(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
        author: Option<&Manifest>,
    ) -> OmniResult<Platform> {
        let expanded = crate::composite::expand_composites(expanded, &self.catalog)?;
        self.check_expanded_with_catalog(&expanded)?;
        let scope_plan = plan_scopes(&expanded, &self.catalog)?;
        let plans = expanded.domain_plan()?;
        let mut boundary_set = BoundarySet::build(&expanded, &plans)?;
        let mut fidelity = BTreeMap::new();
        let mut requested_fidelity = BTreeMap::new();
        let mut warnings = scope_plan.warnings().to_vec();
        let domains = self.realize_plans(
            &plans,
            manifest_dir,
            &mut fidelity,
            &mut requested_fidelity,
            &mut warnings,
            &scope_plan,
            &mut boundary_set,
        )?;
        warnings.extend(boundary_set.bind_dma_buses(&domains));
        boundary_set.arm()?;
        let dma_ports = boundary_set.dma_registry();
        let power = build_power_manager(&expanded, &plans)?;

        let manifest = match author {
            Some(manifest) => manifest.clone(),
            None => expanded.root_manifest().ok_or_else(|| {
                rhetsim_core::error::OmniError::RealizeFailed(
                    "expanded manifest has no root domain".to_string(),
                )
            })?,
        };
        Ok(Platform {
            name: expanded.name.clone(),
            domains,
            scopes: scope_plan.into_scopes(),
            boundaries: boundary_set.into_boundaries(),
            dma_ports,
            power,
            boot: expanded.root_boot().cloned().unwrap_or_default(),
            manifest,
            expanded: expanded.clone(),
            fidelity,
            requested_fidelity,
            warnings,
            domain_run_gates: BTreeMap::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn realize_domain(
        &self,
        plan: &DomainPlan<'_>,
        manifest_dir: &Path,
        fidelity: &mut BTreeMap<String, FidelityLevel>,
        requested_fidelity: &mut BTreeMap<String, Option<FidelityRequest>>,
        warnings: &mut Vec<String>,
        scope_plan: &ScopePlan,
        boundary_set: &mut BoundarySet,
    ) -> OmniResult<DomainRuntime> {
        let domain = plan.domain;
        let path = &plan.path;
        let mut boundary_views = boundary_set.take_bindings(path);
        let buses_desc = domain
            .buses
            .iter()
            .map(|bus| qualify_bus(bus, path))
            .collect::<Vec<_>>();

        // Resolve the requested fidelity for every declared unit. Unknown kinds
        // are reported by the assembly phase below.
        for desc in &domain.units {
            let id = path.qualify(&desc.id);
            requested_fidelity.insert(id.to_string(), desc.fidelity);
            if let Some(class) = self.class(&desc.kind) {
                fidelity.insert(
                    id.to_string(),
                    crate::fidelity::resolve_fidelity(
                        &id.to_string(),
                        &desc.kind,
                        desc.fidelity,
                        &class.fidelities,
                        warnings,
                    )?,
                );
            }
        }

        // 1. 内存目标。
        let mut mem_targets: HashMap<String, Arc<dyn MemTarget>> = HashMap::new();
        let mut host_memory: BTreeMap<String, Arc<dyn HostMemory>> = BTreeMap::new();
        for desc in &domain.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            let id = path.qualify(&desc.id);
            let level = fidelity.get(id.as_str()).copied().unwrap_or_default();
            let ComponentFactory::Memory(factory) = class.factory_for(level) else {
                continue;
            };
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: level,
                manifest_dir,
                mem_bus: None,
                function_reset: None,
                clock: self.clock.clone(),
                timeline: self.timeline.clone(),
                trace_sink: self.trace_sink.clone(),
            };
            let built = factory(&ctx)?;
            if let Some(host) = built.host.clone() {
                host_memory.insert(id.to_string(), host);
            }
            mem_targets.insert(id.to_string(), built.target);
        }

        // 2. 非可执行（addressable）单元。它们不依赖 MemBus，先建出来，
        //    以便把 MemTarget 句柄映射进总线。
        let mut unit_reg = UnitRegistry::new();
        for desc in &domain.units {
            let id = path.qualify(&desc.id);
            let Some(class) = self.class(&desc.kind) else {
                // Endpoint-only components are not executable units.
                let pcie_sidecar = path.is_root()
                    && (self.registry.pcie_endpoint(&desc.kind).is_some()
                        || self.registry.pcie_root_complex(&desc.kind).is_some());
                if !pcie_sidecar {
                    warnings.push(format!("unknown unit kind '{}' for '{}'", desc.kind, id));
                }
                continue;
            };
            let level = fidelity.get(id.as_str()).copied().unwrap_or_default();
            let ComponentFactory::Unit(factory) = class.factory_for(level) else {
                continue;
            };
            if class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: level,
                manifest_dir,
                mem_bus: None,
                function_reset: None,
                clock: self.clock.clone(),
                timeline: self.timeline.clone(),
                trace_sink: self.trace_sink.clone(),
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        // 2b. Boundary side views are runtime-only units. Register them so
        //     the window mapping below and the realize pass can see them.
        for binding in &mut boundary_views {
            let Some(unit) = binding.unit.take() else {
                continue;
            };
            unit_reg.try_register(unit).map_err(|error| {
                rhetsim_core::error::OmniError::RealizeFailed(format!(
                    "boundary view '{}': {error}",
                    binding.view_id
                ))
            })?;
            let unit = unit_reg.get(&binding.view_id).ok_or_else(|| {
                rhetsim_core::error::OmniError::RealizeFailed(format!(
                    "boundary view '{}' was not registered",
                    binding.view_id
                ))
            })?;
            mem_targets.insert(
                binding.view_id.to_string(),
                Arc::new(UnitMemTarget::new(unit)) as Arc<dyn MemTarget>,
            );
        }

        // 3. Mem 总线：内存目标和 addressable 单元句柄。
        let mut buses = BusSet::new();
        for bus_desc in &buses_desc {
            if let BusDesc::Mem { id, targets, .. } = bus_desc {
                let mut bus = MemBus::new(id.clone());
                for target_desc in targets {
                    let target = mem_targets.get(&target_desc.unit).cloned().or_else(|| {
                        let unit = unit_reg.get(&UnitId::new(target_desc.unit.clone()))?;
                        let addressable = unit
                            .lock()
                            .map(|guard| guard.as_mem_target().is_some())
                            .unwrap_or(false);
                        addressable.then(|| {
                            Arc::new(UnitMemTarget::new(Arc::clone(&unit))) as Arc<dyn MemTarget>
                        })
                    });
                    match target {
                        Some(target) => {
                            if let Err(error) =
                                bus.map(Arc::clone(&target), target_desc.base, MemAttrs::rw(), None)
                            {
                                warnings.push(format!(
                                    "mem bus '{id}': map '{}' at 0x{:x}: {error}",
                                    target_desc.unit, target_desc.base
                                ));
                            }
                        }
                        None => warnings.push(format!(
                            "mem bus '{id}': target '{}' is not a registered memory or addressable unit",
                            target_desc.unit
                        )),
                    }
                }
                for view in boundary_views.iter().filter(|view| view.bus == *id) {
                    let target =
                        mem_targets
                            .get(view.view_id.as_str())
                            .cloned()
                            .ok_or_else(|| {
                                rhetsim_core::error::OmniError::RealizeFailed(format!(
                                    "boundary view '{}': window target is missing",
                                    view.view_id
                                ))
                            })?;
                    bus.map(target, view.window_base, MemAttrs::rw(), None)?;
                }
                buses.mem_buses.insert(id.clone(), Arc::new(bus));
            }
        }

        // 4. 其余总线。IRQ 总线在单元创建后接线；PCIe 端点通过注册表挂载。
        let mut irq_router = IrqRouter::new();
        for bus_desc in &buses_desc {
            match bus_desc {
                BusDesc::Mem { .. } => {}
                // IRQ buses are wired after the units exist (sinks/sources).
                BusDesc::Irq { .. } => {}
                BusDesc::Sync {
                    id,
                    participants,
                    time_quantum_ns,
                } => {
                    let mut bus = SyncBus::new(id.clone(), *time_quantum_ns);
                    for participant in participants {
                        bus.add_participant(UnitId::new(participant.clone()));
                    }
                    buses.sync_buses.insert(id.clone(), bus);
                }
                BusDesc::Reset { id, .. } => {
                    buses
                        .reset_buses
                        .insert(id.clone(), ResetBus::new(id.clone()));
                }
                BusDesc::Power { id, .. } => {
                    buses
                        .power_buses
                        .insert(id.clone(), PowerBus::new(id.clone()));
                }
                BusDesc::Data { id, .. } => {
                    buses
                        .data_buses
                        .insert(id.clone(), DataBus::new(id.clone()));
                }
                BusDesc::Interconnect { id, addr_mode, .. } => {
                    let bus = match addr_mode.as_str() {
                        "windowed" => InterconnectBus::new_windowed(id.clone()),
                        _ => InterconnectBus::new_unified(id.clone()),
                    };
                    buses.interconnect_buses.insert(id.clone(), bus);
                }
                BusDesc::Pcie {
                    id,
                    root_complex,
                    endpoints,
                } => {
                    let mut bus = PcieBus::new(id.clone());
                    if path.is_root() {
                        let rc_unit = domain
                            .units
                            .iter()
                            .find(|unit| unit.id.as_str() == root_complex.as_str());
                        match rc_unit.and_then(|unit| {
                            let desc = unit.to_unit_desc();
                            self.registry
                                .pcie_root_complex(&unit.kind)
                                .map(|provider| (desc, provider))
                        }) {
                            Some((desc, provider)) => {
                                bus.root_complex = Some((provider.factory)(&desc)?);
                            }
                            None => warnings.push(format!(
                                "pcie bus '{id}': no root complex provider for '{root_complex}'"
                            )),
                        }
                        for endpoint in endpoints {
                            let unit = domain.units.iter().find(|unit| unit.id == endpoint.unit);
                            match unit.and_then(|unit| {
                                let desc = unit.to_unit_desc();
                                self.registry
                                    .pcie_endpoint(&unit.kind)
                                    .map(|provider| (desc, provider))
                            }) {
                                Some((desc, provider)) => {
                                    let ep = (provider.factory)(&desc, endpoint)?;
                                    bus.add_endpoint(ep);
                                }
                                None => warnings.push(format!(
                                    "pcie bus '{id}': no endpoint provider for '{}'",
                                    endpoint.unit
                                )),
                            }
                        }
                    }
                    buses.pcie_buses.insert(id.clone(), bus);
                }
            }
        }

        // 5. 可执行单元（需要 MemBus 注入）。
        for desc in &domain.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            if !class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let id = path.qualify(&desc.id);
            let level = fidelity.get(id.as_str()).copied().unwrap_or_default();
            let ComponentFactory::Unit(factory) = class.factory_for(level) else {
                continue;
            };
            let mem_bus = find_bus_for_initiator(id.as_str(), &buses.mem_buses, &buses_desc);
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: level,
                manifest_dir,
                mem_bus,
                function_reset: Some(boundary_set.function_reset_registry()),
                clock: self.clock.clone(),
                timeline: self.timeline.clone(),
                trace_sink: self.trace_sink.clone(),
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        // 6. IRQ 接线（需要单元存在后取得 sink/source）。
        wire_irq_buses(
            &buses_desc,
            &unit_reg,
            &mut buses,
            &mut irq_router,
            warnings,
        );
        wire_boundary_irqs(&boundary_views, &unit_reg, &mut irq_router)?;

        // 7. 让本域的每个单元完成 realize。
        let ids = unit_reg.all_ids();
        for id in ids {
            if let Some(unit) = unit_reg.get(&id) {
                let mem_bus = find_bus_for_initiator(id.as_str(), &buses.mem_buses, &buses_desc);
                let mut guard = unit.lock().map_err(|_| {
                    rhetsim_core::error::OmniError::RealizeFailed(format!(
                        "unit registry mutex poisoned while realizing '{id}'"
                    ))
                })?;
                let mut ctx = RealizeCtx {
                    mem_space: None,
                    mem_bus,
                    dma_ports: Some(boundary_set.dma_registry()),
                    irq_router: &mut irq_router,
                    registry: &unit_reg,
                };
                guard.realize(&mut ctx)?;
            }
        }

        let components = collect_components(
            &domain.units,
            &plan.execution,
            &self.catalog,
            path,
            scope_plan,
        )?;
        let scope = scope_plan.domain_scope(path);
        Ok(DomainRuntime {
            path: path.clone(),
            parent: plan.parent.clone(),
            units: ScopedUnitRegistry::from_registry(path.clone(), unit_reg),
            buses,
            host_memory,
            irq_router,
            execution: ResolvedExecution {
                binding: plan.execution,
                scope,
                mode: scope
                    .and_then(|sid| scope_plan.scope(sid))
                    .map(|scope| scope.mode()),
            },
            components,
        })
    }

    /// Realize an expanded manifest, including child domains.
    pub fn realize_expanded(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
    ) -> OmniResult<Platform> {
        self.realize_expanded_domains(expanded, manifest_dir, None)
    }

    /// Realize an expanded manifest while reserving adapter-owned domains
    /// (F1.12).
    ///
    /// Reserved domains are validated, keep their tree position, execution
    /// scope and power metadata, but are not realized here: the adapter
    /// (for DC-1, the x86 PCI host device) owns their runtime. Boundary side
    /// views are still built for non-reserved domains.
    pub fn realize_expanded_reserved(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
        reserved: &[DomainPath],
    ) -> OmniResult<Platform> {
        let expanded = crate::composite::expand_composites(expanded, &self.catalog)?;
        self.check_expanded_with_catalog(&expanded)?;
        let scope_plan = plan_scopes(&expanded, &self.catalog)?;
        let plans = expanded.domain_plan()?;
        let mut boundary_set = BoundarySet::build(&expanded, &plans)?;
        let mut fidelity = BTreeMap::new();
        let mut requested_fidelity = BTreeMap::new();
        let mut warnings = scope_plan.warnings().to_vec();
        let mut domains = Vec::with_capacity(plans.len());
        for plan in &plans {
            if reserved.contains(&plan.path) {
                let scope = scope_plan.domain_scope(&plan.path);
                domains.push(DomainRuntime {
                    path: plan.path.clone(),
                    parent: plan.parent.clone(),
                    units: ScopedUnitRegistry::new(plan.path.clone()),
                    buses: BusSet::new(),
                    host_memory: BTreeMap::new(),
                    irq_router: IrqRouter::new(),
                    execution: ResolvedExecution {
                        binding: plan.execution,
                        scope,
                        mode: scope
                            .and_then(|sid| scope_plan.scope(sid))
                            .map(|scope| scope.mode()),
                    },
                    components: Vec::new(),
                });
                continue;
            }
            domains.push(self.realize_domain(
                plan,
                manifest_dir,
                &mut fidelity,
                &mut requested_fidelity,
                &mut warnings,
                &scope_plan,
                &mut boundary_set,
            )?);
        }
        warnings.extend(boundary_set.bind_dma_buses(&domains));
        boundary_set.arm()?;
        let dma_ports = boundary_set.dma_registry();
        let power = build_power_manager(&expanded, &plans)?;
        let manifest = expanded.root_manifest().ok_or_else(|| {
            rhetsim_core::error::OmniError::RealizeFailed(
                "expanded manifest has no root domain".to_string(),
            )
        })?;
        Ok(Platform {
            name: expanded.name.clone(),
            domains,
            scopes: scope_plan.into_scopes(),
            boundaries: boundary_set.into_boundaries(),
            dma_ports,
            power,
            boot: expanded.root_boot().cloned().unwrap_or_default(),
            manifest,
            expanded: expanded.clone(),
            fidelity,
            requested_fidelity,
            warnings,
            domain_run_gates: BTreeMap::new(),
        })
    }

    /// Realize every non-root domain without realizing the root.
    ///
    /// The whole expanded document is validated against this realizer's
    /// catalog first, so Passive domains with executable units and
    /// cross-domain references fail here. Root units are never built; the
    /// boot path owns the root runtime through [`crate::DomainView`].
    /// Boundary side views in child domains are registered normally; root
    /// side views and the boundary/PowerManager metadata are returned for
    /// the boot machine to install.
    pub fn realize_child_domains(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
    ) -> OmniResult<ChildDomains> {
        self.realize_child_domains_for_boot(expanded, manifest_dir, &[])
    }

    /// Realize child domains while reserving `booted` domains for the boot
    /// machine (F1.9).
    ///
    /// Booted domains are validated but not built. Their child-side boundary
    /// views are taken out of the boundary set and returned in
    /// [`ChildDomains::boot_domains`], so the boot machine can install them
    /// without realizing the domain twice.
    pub fn realize_child_domains_for_boot(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
        booted: &[DomainPath],
    ) -> OmniResult<ChildDomains> {
        let expanded = crate::composite::expand_composites(expanded, &self.catalog)?;
        self.check_expanded_with_catalog(&expanded)?;
        let scope_plan = plan_scopes(&expanded, &self.catalog)?;
        let plans = expanded.domain_plan()?;
        for path in booted {
            if path.is_root() || !plans.iter().any(|plan| &plan.path == path) {
                return Err(rhetsim_core::error::OmniError::InvalidConfig(format!(
                    "booted child domain '{}' is not a non-root domain",
                    path.as_str()
                )));
            }
        }
        let mut boundary_set = BoundarySet::build(&expanded, &plans)?;
        let realized: Vec<DomainPlan<'_>> = plans
            .iter()
            .filter(|plan| !plan.path.is_root() && !booted.contains(&plan.path))
            .cloned()
            .collect();

        let mut fidelity = BTreeMap::new();
        let mut requested_fidelity = BTreeMap::new();
        let mut warnings = scope_plan.warnings().to_vec();
        let domains = self.realize_plans(
            &realized,
            manifest_dir,
            &mut fidelity,
            &mut requested_fidelity,
            &mut warnings,
            &scope_plan,
            &mut boundary_set,
        )?;
        warnings.extend(boundary_set.bind_dma_buses(&domains));

        let mut boot_domains = Vec::new();
        for plan in plans.iter().filter(|plan| booted.contains(&plan.path)) {
            let boundary_views = boundary_set
                .take_bindings(&plan.path)
                .into_iter()
                .map(BootBoundaryView::from_binding)
                .collect();
            let scope = scope_plan.domain_scope(&plan.path);
            boot_domains.push(ChildBootDomain {
                path: plan.path.clone(),
                parent: plan.parent.clone(),
                execution: ResolvedExecution {
                    binding: plan.execution,
                    scope,
                    mode: scope
                        .and_then(|id| scope_plan.scope(id))
                        .map(|scope| scope.mode()),
                },
                boundary_views,
            });
        }

        let root_views = boundary_set
            .take_bindings(&DomainPath::root())
            .into_iter()
            .map(BootBoundaryView::from_binding)
            .collect();
        let dma_ports = boundary_set.dma_registry();
        let boundaries = boundary_set.into_boundaries();
        let power = build_power_manager(&expanded, &plans)?;

        Ok(ChildDomains {
            domains,
            boot_domains,
            scopes: scope_plan.into_scopes(),
            root_views,
            boundaries,
            dma_ports,
            power,
            fidelity,
            requested_fidelity,
            warnings,
        })
    }
}

fn qualify_ref(path: &DomainPath, reference: &str) -> String {
    path.qualify(reference).to_string()
}

fn qualify_list(path: &DomainPath, references: &[String]) -> Vec<String> {
    references
        .iter()
        .map(|reference| qualify_ref(path, reference))
        .collect()
}

fn qualify_bus(bus: &BusDesc, path: &DomainPath) -> BusDesc {
    let mut bus = bus.clone();
    match &mut bus {
        BusDesc::Mem {
            initiators,
            targets,
            ..
        } => {
            *initiators = qualify_list(path, initiators);
            for target in targets {
                target.unit = qualify_ref(path, &target.unit);
                if let Some(visible_to) = &mut target.visible_to {
                    *visible_to = qualify_list(path, visible_to);
                }
            }
        }
        BusDesc::Irq { connections, .. } => {
            for connection in connections {
                connection.from = qualify_ref(path, &connection.from);
                connection.to = qualify_ref(path, &connection.to);
            }
        }
        BusDesc::Data {
            producers,
            consumers,
            ..
        } => {
            *producers = qualify_list(path, producers);
            *consumers = qualify_list(path, consumers);
        }
        BusDesc::Sync { participants, .. } => {
            *participants = qualify_list(path, participants);
        }
        BusDesc::Pcie {
            root_complex,
            endpoints,
            ..
        } => {
            *root_complex = qualify_ref(path, root_complex);
            for endpoint in endpoints {
                endpoint.unit = qualify_ref(path, &endpoint.unit);
            }
        }
        BusDesc::Reset { connections, .. } => {
            for connection in connections {
                connection.from = qualify_ref(path, &connection.from);
                connection.to = qualify_ref(path, &connection.to);
            }
        }
        BusDesc::Power { connections, .. } => {
            for connection in connections {
                connection.controller = qualify_ref(path, &connection.controller);
                connection.target = qualify_ref(path, &connection.target);
            }
        }
        BusDesc::Interconnect { nodes, .. } => {
            *nodes = qualify_list(path, nodes);
        }
    }
    bus
}

fn collect_components(
    units: &[ExpandedUnit],
    domain_execution: &ExecutionBinding,
    catalog: &ComponentCatalog,
    path: &DomainPath,
    scope_plan: &ScopePlan,
) -> OmniResult<Vec<Component>> {
    let mut components = Vec::new();
    let mut singleton_seen: BTreeMap<String, UnitId> = BTreeMap::new();
    for unit in units {
        let Some(class) = catalog.get(&unit.kind) else {
            continue;
        };
        let id = path.qualify(&unit.id);
        let binding =
            ExecutionBinding::resolve(*domain_execution, unit.execution, class.default_execution);
        if matches!(binding, ExecutionBinding::Passive) && class.caps.contains(UnitCaps::EXECUTABLE)
        {
            return Err(rhetsim_core::error::OmniError::InvalidConfig(format!(
                "unit '{}' is executable but its execution binding is Passive",
                id
            )));
        }
        let scope = scope_plan.unit_scope(&id);
        let execution = ResolvedExecution {
            binding,
            scope,
            mode: scope
                .and_then(|sid| scope_plan.scope(sid))
                .map(|scope| scope.mode()),
        };
        if class.singleton {
            if let Some(previous) = singleton_seen.insert(class.kind.clone(), id.clone()) {
                return Err(rhetsim_core::error::OmniError::InvalidConfig(format!(
                    "singleton component '{}' is instantiated more than once in a domain ('{}' and '{}')",
                    class.kind, previous, id
                )));
            }
        }
        components.push(Component {
            id,
            class_kind: class.kind.clone(),
            domain: path.clone(),
            singleton: class.singleton,
            execution,
        });
    }
    Ok(components)
}

/// 把 Manifest 中的 IRQ 连接接成 IrqLine。
///
/// `port` 缺省时取源单元声明中的第一个输出；`irq` 是目标控制器上的线号，
/// 必须显式声明，否则无法确定映射。
fn wire_irq_buses(
    buses: &[BusDesc],
    unit_reg: &UnitRegistry,
    platform_buses: &mut BusSet,
    irq_router: &mut IrqRouter,
    warnings: &mut Vec<String>,
) {
    for bus_desc in buses {
        let BusDesc::Irq { id, connections } = bus_desc else {
            continue;
        };
        let mut bus = IrqBus::new(id.clone());
        for connection in connections {
            let Some(irq) = connection.irq else {
                warnings.push(format!(
                    "irq bus '{id}': connection {}->{} has no `irq` line",
                    connection.from, connection.to
                ));
                continue;
            };
            let from = UnitId::new(connection.from.clone());
            let to = UnitId::new(connection.to.clone());

            let sink = unit_reg
                .get(&to)
                .and_then(|unit| unit.lock().ok().and_then(|guard| guard.as_irq_sink()));
            let Some(sink) = sink else {
                warnings.push(format!(
                    "irq bus '{id}': sink '{}' does not expose an IrqSink",
                    connection.to
                ));
                continue;
            };

            let port = connection.port.clone().or_else(|| {
                unit_reg.get(&from).and_then(|unit| {
                    unit.lock().ok().and_then(|guard| {
                        guard
                            .irq_source_descs()
                            .first()
                            .map(|desc| desc.name.clone())
                    })
                })
            });
            let Some(port) = port else {
                warnings.push(format!(
                    "irq bus '{id}': source '{}' has no irq source port",
                    connection.from
                ));
                continue;
            };

            let line = IrqLine::new(Arc::clone(&sink), irq);
            irq_router.register_line(&from, &port, line);
            bus.connect(from, port, sink, irq);
        }
        platform_buses.irq_buses.insert(id.clone(), bus);
    }
}

/// Register boundary side-view IRQ lines in the domain router.
///
/// Line-number semantics are controller-specific (PLIC starts at 1, GIC SPIs
/// at 32), so the range is left to the sink's raise/lower implementation.
fn wire_boundary_irqs(
    views: &[BoundaryViewBinding],
    unit_reg: &UnitRegistry,
    irq_router: &mut IrqRouter,
) -> OmniResult<()> {
    for view in views {
        let (Some(irq), Some(sink_id)) = (view.irq, view.irq_sink.as_ref()) else {
            continue;
        };
        let sink = unit_reg
            .get(sink_id)
            .and_then(|unit| unit.lock().ok().and_then(|guard| guard.as_irq_sink()));
        let Some(sink) = sink else {
            return Err(rhetsim_core::error::OmniError::RealizeFailed(format!(
                "boundary view '{}': irq sink '{}' is not an IrqSink",
                view.view_id, sink_id
            )));
        };
        irq_router.register_line(&view.view_id, "irq", IrqLine::new(sink, irq));
    }
    Ok(())
}

/// 找到某个 initiator 所属的 MemBus。
fn find_bus_for_initiator(
    unit_id: &str,
    buses: &HashMap<String, Arc<MemBus>>,
    bus_descs: &[BusDesc],
) -> Option<Arc<MemBus>> {
    for desc in bus_descs {
        if let BusDesc::Mem { id, initiators, .. } = desc {
            if initiators.iter().any(|initiator| initiator == unit_id) {
                return buses.get(id).cloned();
            }
        }
    }
    None
}
