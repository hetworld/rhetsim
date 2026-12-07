//! Realizer / ComponentRegistry / Platform — Manifest → 运行时平台
//!
//! The realizer is the generic assembly path: memory targets are created
//! first, mapped into their `MemBus`es, then executable units are built from
//! the registry and given a `RealizeCtx`. Concrete component crates are
//! registered by the composition root (the CLI), so this crate stays free of
//! component dependencies.

use crate::compat::catalog_from_registry;
use crate::expanded::{DomainDesc, ExpandedManifest, ExpandedUnit};
use crate::expander::Expander;
use crate::manifest::{BootDesc, BusDesc, FidelityRequest, Manifest, PcieEndpointDesc, UnitDesc};
use crate::validator::Validator;
use rhetsim_component::class::{ComponentClass, ComponentFactory};
use rhetsim_component::{
    Component, ComponentBuildCtx, ComponentCatalog, DomainPath, ExecutionBinding,
    ResolvedExecution, ScopedUnitRegistry,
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
use rhetsim_core::irq::IrqLine;
use rhetsim_core::mem::{AtomicOp, MemAccessSize, MemAttrs, MemTarget};
use rhetsim_core::registry::UnitRegistry;
use rhetsim_core::snapshot::PlatformSnapshot;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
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
    /// Domain-scoped unit registry.
    pub units: ScopedUnitRegistry,
    /// Domain-local buses.
    pub buses: BusSet,
    /// Domain-local IRQ router.
    pub irq_router: IrqRouter,
    /// Resolved domain execution binding.
    pub execution: ResolvedExecution,
    /// Realized component metadata.
    pub components: Vec<Component>,
}

/// 运行时平台 — realize 的产物
pub struct Platform {
    pub name: String,
    pub domains: Vec<DomainRuntime>,
    pub boot: BootDesc,
    pub manifest: Manifest,
    /// Unit id -> resolved model fidelity.
    pub fidelity: BTreeMap<String, FidelityLevel>,
    /// Unit id -> raw requested fidelity (preset or level; None = default).
    pub requested_fidelity: BTreeMap<String, Option<FidelityRequest>>,
    /// 未实现或跳过的声明，供 CLI 记录。
    pub warnings: Vec<String>,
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
}

impl Realizer {
    pub fn new(registry: Arc<ComponentRegistry>) -> Self {
        let catalog = catalog_from_registry(Arc::clone(&registry))
            .expect("legacy component registry should convert to a catalog");
        Self {
            registry,
            catalog: Arc::new(catalog),
        }
    }

    /// Build a realizer from an explicit catalog; only catalog classes are
    /// available (the PCIe sidecar is empty).
    pub fn with_catalog(catalog: Arc<ComponentCatalog>) -> Self {
        Self {
            registry: Arc::new(ComponentRegistry::new()),
            catalog,
        }
    }

    /// Build a realizer from a catalog plus a legacy registry sidecar for
    /// PCIe endpoint/root-complex factories.
    pub fn with_catalog_and_registry(
        catalog: Arc<ComponentCatalog>,
        registry: Arc<ComponentRegistry>,
    ) -> Self {
        Self { registry, catalog }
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

        let expander = Expander::new();
        let expanded = expander.expand(manifest)?;
        if expanded.domains.len() != 1 {
            return Err(rhetsim_core::error::OmniError::NotSupported(
                "multi-domain manifests are not realized in A1",
            ));
        }
        let root = expanded.domains.first().ok_or_else(|| {
            rhetsim_core::error::OmniError::RealizeFailed(
                "expanded manifest has no root domain".to_string(),
            )
        })?;
        let domain = DomainPath::root();
        let mut warnings = Vec::new();

        // Resolve the requested fidelity for every declared unit. Unknown kinds
        // are reported by the assembly phase below.
        let mut fidelity = BTreeMap::new();
        let mut requested_fidelity = BTreeMap::new();
        for desc in &root.units {
            requested_fidelity.insert(desc.id.clone(), desc.fidelity);
            if let Some(class) = self.class(&desc.kind) {
                fidelity.insert(
                    desc.id.clone(),
                    resolve_fidelity(&desc.id, &desc.kind, desc.fidelity, &class.fidelities)?,
                );
            }
        }

        // 1. 内存目标。
        let mut mem_targets: HashMap<String, Arc<dyn MemTarget>> = HashMap::new();
        for desc in &root.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            let ComponentFactory::Memory(factory) = &class.factory else {
                continue;
            };
            let id = UnitId::new(desc.id.clone());
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &domain,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(&desc.id).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus: None,
            };
            let built = factory(&ctx)?;
            mem_targets.insert(desc.id.clone(), built.target);
        }

        // 2. 非可执行（addressable）单元。它们不依赖 MemBus，先建出来，
        //    以便把 MemTarget 句柄映射进总线。
        let mut unit_reg = UnitRegistry::new();
        for desc in &root.units {
            let Some(class) = self.class(&desc.kind) else {
                // Endpoint-only components are not executable units.
                if self.registry.pcie_endpoint(&desc.kind).is_none()
                    && self.registry.pcie_root_complex(&desc.kind).is_none()
                {
                    warnings.push(format!(
                        "unknown unit kind '{}' for '{}'",
                        desc.kind, desc.id
                    ));
                }
                continue;
            };
            let ComponentFactory::Unit(factory) = &class.factory else {
                continue;
            };
            if class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let id = UnitId::new(desc.id.clone());
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &domain,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(&desc.id).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus: None,
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        // 3. Mem 总线：内存目标和 addressable 单元句柄。
        let mut buses = BusSet::new();
        for bus_desc in &root.buses {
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
                            Arc::new(UnitMemHandle {
                                unit: Arc::clone(&unit),
                            }) as Arc<dyn MemTarget>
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
                buses.mem_buses.insert(id.clone(), Arc::new(bus));
            }
        }

        // 4. 其余总线。IRQ 总线在单元创建后接线；PCIe 端点通过注册表挂载。
        let mut irq_router = IrqRouter::new();
        for bus_desc in &root.buses {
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
                    let rc_unit = root
                        .units
                        .iter()
                        .find(|unit| unit.id.as_str() == root_complex.as_str());
                    match rc_unit.and_then(|unit| {
                        let desc = expanded_to_unit_desc(unit);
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
                        let unit = root.units.iter().find(|unit| unit.id == endpoint.unit);
                        match unit.and_then(|unit| {
                            let desc = expanded_to_unit_desc(unit);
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
                    buses.pcie_buses.insert(id.clone(), bus);
                }
            }
        }

        // 5. 可执行单元（需要 MemBus 注入）。
        for desc in &root.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            let ComponentFactory::Unit(factory) = &class.factory else {
                continue;
            };
            if !class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let mem_bus = find_bus_for_initiator(&desc.id, &buses.mem_buses, &root.buses);
            let id = UnitId::new(desc.id.clone());
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &domain,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(&desc.id).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus,
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        // 6. IRQ 接线（需要单元存在后取得 sink/source）。
        wire_irq_buses(
            &root.buses,
            &unit_reg,
            &mut buses,
            &mut irq_router,
            &mut warnings,
        );

        // 7. 让根域的每个单元完成 realize。
        let ids = unit_reg.all_ids();
        for id in ids {
            if let Some(unit) = unit_reg.get(&id) {
                let mem_bus = find_bus_for_initiator(id.as_str(), &buses.mem_buses, &root.buses);
                let mut guard = unit.lock().map_err(|_| {
                    rhetsim_core::error::OmniError::RealizeFailed(format!(
                        "unit registry mutex poisoned while realizing '{id}'"
                    ))
                })?;
                let mut ctx = RealizeCtx {
                    mem_space: None,
                    mem_bus,
                    irq_router: &mut irq_router,
                    registry: &unit_reg,
                };
                guard.realize(&mut ctx)?;
            }
        }

        let components = collect_components(
            &root.units,
            &root.execution,
            &self.catalog,
            &DomainPath::root(),
        )?;
        let domain_execution = resolve_domain_execution(root.execution);
        let root_domain = DomainRuntime {
            path: DomainPath::root(),
            units: ScopedUnitRegistry::from_registry(DomainPath::root(), unit_reg),
            buses,
            irq_router,
            execution: domain_execution,
            components,
        };
        let platform = Platform {
            name: manifest.name.clone(),
            domains: vec![root_domain],
            boot: manifest.boot.clone(),
            manifest: manifest.clone(),
            fidelity,
            requested_fidelity,
            warnings,
        };

        Ok(platform)
    }

    /// Realize a manually built expanded manifest, including child domains.
    ///
    /// A1 keeps the boot path root-only; this entry point exists for domain
    /// conformance tests and the future multi-domain boot (A2).
    pub fn realize_expanded(
        &self,
        expanded: &ExpandedManifest,
        manifest_dir: &Path,
    ) -> OmniResult<Platform> {
        let root = expanded
            .domains
            .iter()
            .find(|domain| domain.id == "root")
            .ok_or_else(|| {
                rhetsim_core::error::OmniError::RealizeFailed(
                    "expanded manifest has no root domain".to_string(),
                )
            })?;
        let root_manifest = Manifest {
            name: expanded.name.clone(),
            templates: Vec::new(),
            units: root.units.iter().map(expanded_to_unit_desc).collect(),
            buses: root.buses.clone(),
            boot: expanded.boot.clone(),
        };
        let mut platform = self.realize_with_dir(&root_manifest, manifest_dir)?;
        let root_components = collect_components(
            &root.units,
            &root.execution,
            &self.catalog,
            &DomainPath::root(),
        )?;
        let root_runtime = platform.root_mut();
        root_runtime.components = root_components;
        root_runtime.execution = resolve_domain_execution(root.execution);
        for domain in expanded.domains.iter().filter(|domain| domain.id != "root") {
            let binding = if domain.execution == ExecutionBinding::Inherit {
                root.execution
            } else {
                domain.execution
            };
            let runtime = self.realize_child_domain(
                domain,
                binding,
                manifest_dir,
                &mut platform.fidelity,
                &mut platform.requested_fidelity,
                &mut platform.warnings,
            )?;
            platform.domains.push(runtime);
        }
        Ok(platform)
    }

    #[allow(clippy::too_many_arguments)]
    fn realize_child_domain(
        &self,
        domain: &DomainDesc,
        binding: ExecutionBinding,
        manifest_dir: &Path,
        fidelity: &mut BTreeMap<String, FidelityLevel>,
        requested_fidelity: &mut BTreeMap<String, Option<FidelityRequest>>,
        warnings: &mut Vec<String>,
    ) -> OmniResult<DomainRuntime> {
        let path = DomainPath::new(domain.id.clone());
        let buses_desc = domain
            .buses
            .iter()
            .map(|bus| qualify_bus(bus, &path))
            .collect::<Vec<_>>();

        for desc in &domain.units {
            let id = path.qualify(&desc.id);
            requested_fidelity.insert(id.to_string(), desc.fidelity);
            if let Some(class) = self.class(&desc.kind) {
                fidelity.insert(
                    id.to_string(),
                    resolve_fidelity(
                        &id.to_string(),
                        &desc.kind,
                        desc.fidelity,
                        &class.fidelities,
                    )?,
                );
            }
        }

        let mut mem_targets: HashMap<String, Arc<dyn MemTarget>> = HashMap::new();
        for desc in &domain.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            let ComponentFactory::Memory(factory) = &class.factory else {
                continue;
            };
            let id = path.qualify(&desc.id);
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(id.as_str()).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus: None,
            };
            let built = factory(&ctx)?;
            mem_targets.insert(id.to_string(), built.target);
        }

        let mut unit_reg = UnitRegistry::new();
        for desc in &domain.units {
            let Some(class) = self.class(&desc.kind) else {
                warnings.push(format!(
                    "unknown unit kind '{}' for '{}'",
                    desc.kind, desc.id
                ));
                continue;
            };
            let ComponentFactory::Unit(factory) = &class.factory else {
                continue;
            };
            if class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let id = path.qualify(&desc.id);
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(id.as_str()).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus: None,
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        let mut buses = BusSet::new();
        for bus_desc in &buses_desc {
            match bus_desc {
                BusDesc::Mem { id, targets, .. } => {
                    let mut bus = MemBus::new(id.clone());
                    for target_desc in targets {
                        let target = mem_targets.get(&target_desc.unit).cloned().or_else(|| {
                            let unit = unit_reg.get(&UnitId::new(target_desc.unit.clone()))?;
                            let addressable = unit
                                .lock()
                                .map(|guard| guard.as_mem_target().is_some())
                                .unwrap_or(false);
                            addressable.then(|| {
                                Arc::new(UnitMemHandle {
                                    unit: Arc::clone(&unit),
                                }) as Arc<dyn MemTarget>
                            })
                        });
                        match target {
                            Some(target) => {
                                if let Err(error) = bus.map(
                                    Arc::clone(&target),
                                    target_desc.base,
                                    MemAttrs::rw(),
                                    None,
                                ) {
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
                    buses.mem_buses.insert(id.clone(), Arc::new(bus));
                }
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
                BusDesc::Pcie { id, .. } => {
                    buses
                        .pcie_buses
                        .insert(id.clone(), PcieBus::new(id.clone()));
                }
            }
        }

        let mut irq_router = IrqRouter::new();
        for desc in &domain.units {
            let Some(class) = self.class(&desc.kind) else {
                continue;
            };
            let ComponentFactory::Unit(factory) = &class.factory else {
                continue;
            };
            if !class.caps.contains(UnitCaps::EXECUTABLE) {
                continue;
            }
            let id = path.qualify(&desc.id);
            let mem_bus = find_bus_for_initiator(id.as_str(), &buses.mem_buses, &buses_desc);
            let ctx = ComponentBuildCtx {
                id: &id,
                domain: &path,
                kind: &desc.kind,
                config: &desc.config,
                backend: desc.backend,
                timing: desc.timing,
                fidelity: fidelity.get(id.as_str()).copied().unwrap_or_default(),
                manifest_dir,
                mem_bus,
            };
            let unit = factory(&ctx)?;
            unit_reg.register(unit);
        }

        wire_irq_buses(
            &buses_desc,
            &unit_reg,
            &mut buses,
            &mut irq_router,
            warnings,
        );
        for id in unit_reg.all_ids() {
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
                    irq_router: &mut irq_router,
                    registry: &unit_reg,
                };
                guard.realize(&mut ctx)?;
            }
        }

        let components = collect_components(&domain.units, &binding, &self.catalog, &path)?;
        Ok(DomainRuntime {
            path: path.clone(),
            units: ScopedUnitRegistry::from_registry(path, unit_reg),
            buses,
            irq_router,
            execution: resolve_domain_execution(binding),
            components,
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

fn resolve_domain_execution(binding: ExecutionBinding) -> ResolvedExecution {
    ResolvedExecution {
        binding,
        scope: None,
        mode: match binding {
            ExecutionBinding::Local(kind) => Some(kind),
            _ => None,
        },
    }
}

fn resolve_unit_execution(
    domain: ExecutionBinding,
    unit: Option<ExecutionBinding>,
    class: ExecutionBinding,
) -> ResolvedExecution {
    let binding = unit
        .or_else(|| (class != ExecutionBinding::Inherit).then_some(class))
        .unwrap_or(domain);
    resolve_domain_execution(binding)
}

fn collect_components(
    units: &[ExpandedUnit],
    domain_execution: &ExecutionBinding,
    catalog: &ComponentCatalog,
    path: &DomainPath,
) -> OmniResult<Vec<Component>> {
    let mut components = Vec::new();
    let mut singleton_seen: BTreeMap<String, UnitId> = BTreeMap::new();
    for unit in units {
        let Some(class) = catalog.get(&unit.kind) else {
            continue;
        };
        let id = path.qualify(&unit.id);
        let execution =
            resolve_unit_execution(*domain_execution, unit.execution, class.default_execution);
        if matches!(execution.binding, ExecutionBinding::Passive)
            && class.caps.contains(UnitCaps::EXECUTABLE)
        {
            return Err(rhetsim_core::error::OmniError::InvalidConfig(format!(
                "unit '{}' is executable but its execution binding is Passive",
                id
            )));
        }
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

/// 把 addressable 单元的 `MemTarget` 视图包装成可放进 MemBus 的句柄。
///
/// 单元本身由 `UnitRegistry` 持有；句柄共享同一个 `Arc`，因此总线访问会
/// 透传到组件实现的 `MemTarget`。
struct UnitMemHandle {
    unit: Arc<Mutex<Box<dyn Unit>>>,
}

impl UnitMemHandle {
    fn with_target<R>(&self, f: impl FnOnce(&dyn MemTarget) -> R) -> OmniResult<R> {
        let guard = self.unit.lock().map_err(|_| {
            rhetsim_core::error::OmniError::Internal("unit registry mutex poisoned".into())
        })?;
        let target = guard.as_mem_target().ok_or_else(|| {
            rhetsim_core::error::OmniError::Internal(format!(
                "unit '{}' is not addressable",
                guard.id()
            ))
        })?;
        Ok(f(target))
    }
}

impl MemTarget for UnitMemHandle {
    fn target_id(&self) -> u32 {
        self.with_target(|target| target.target_id()).unwrap_or(0)
    }

    fn base(&self) -> u64 {
        self.with_target(|target| target.base()).unwrap_or(0)
    }

    fn size(&self) -> u64 {
        self.with_target(|target| target.size()).unwrap_or(0)
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.with_target(|target| target.read(offset, size))?
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        self.with_target(|target| target.write(offset, size, value))?
    }

    fn atomic_load(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_load(offset, size))?
    }

    fn atomic_rmw(
        &self,
        offset: u64,
        size: MemAccessSize,
        op: AtomicOp,
        src: u64,
    ) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_rmw(offset, size, op, src))?
    }

    fn atomic_cas(
        &self,
        offset: u64,
        size: MemAccessSize,
        expected: u64,
        new: u64,
    ) -> OmniResult<u64> {
        self.with_target(|target| target.atomic_cas(offset, size, expected, new))?
    }

    fn read_bulk(&self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        self.with_target(|target| target.read_bulk(offset, buf))?
    }

    fn write_bulk(&self, offset: u64, buf: &[u8]) -> OmniResult<()> {
        self.with_target(|target| target.write_bulk(offset, buf))?
    }
}

/// Convert an expanded unit back to the legacy descriptor shape used by the
/// PCIe endpoint/root-complex sidecar until A3 class factories cover them.
fn expanded_to_unit_desc(unit: &ExpandedUnit) -> UnitDesc {
    UnitDesc {
        id: unit.id.clone(),
        kind: unit.kind.clone(),
        template: None,
        backend: unit.backend,
        timing: unit.timing,
        fidelity: unit.fidelity,
        config: unit.config.clone(),
        sub_units: Vec::new(),
        count: None,
        execution: unit.execution,
        depends_on: unit.depends_on.clone(),
    }
}

/// Resolve a unit's requested fidelity against the component's supported set.
fn resolve_fidelity(
    id: &str,
    kind: &str,
    request: Option<FidelityRequest>,
    supported: &[FidelityLevel],
) -> OmniResult<FidelityLevel> {
    match request {
        Some(request) => {
            let level = request.level();
            if !supported.contains(&level) {
                let names = supported
                    .iter()
                    .map(|level| level.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(rhetsim_core::error::OmniError::InvalidConfig(format!(
                    "unit '{}' requests fidelity '{}' ({}) but component '{}' supports: {}",
                    id,
                    request.name(),
                    level.name(),
                    kind,
                    names
                )));
            }
            Ok(level)
        }
        None => Ok(supported
            .first()
            .copied()
            .unwrap_or(FidelityLevel::Functional)),
    }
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
