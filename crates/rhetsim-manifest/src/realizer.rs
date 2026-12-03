//! Realizer / ComponentRegistry / Platform — Manifest → 运行时平台
//!
//! The realizer is the generic assembly path: memory targets are created
//! first, mapped into their `MemBus`es, then executable units are built from
//! the registry and given a `RealizeCtx`. Concrete component crates are
//! registered by the composition root (the CLI), so this crate stays free of
//! component dependencies.

use crate::expander::Expander;
use crate::manifest::{BootDesc, BusDesc, Manifest, UnitDesc};
use crate::validator::Validator;
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::bus::{
    data_bus::DataBus,
    interconnect_bus::InterconnectBus,
    irq_bus::{IrqBus, IrqRouter},
    mem_bus::MemBus,
    pcie_bus::PcieBus,
    power_bus::PowerBus,
    reset_bus::ResetBus,
    sync_bus::SyncBus,
};
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAttrs, MemTarget};
use rhetsim_core::registry::UnitRegistry;
use rhetsim_core::snapshot::PlatformSnapshot;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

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
}

/// 可执行/可寻址单元的工厂。
pub type UnitFactory = Box<dyn Fn(&UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> + Send + Sync>;

/// 内存目标的工厂（DRAM/SRAM/GDDR 等）。
pub type MemoryFactory = Box<dyn Fn(&UnitDesc) -> OmniResult<Arc<dyn MemTarget>> + Send + Sync>;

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

/// 组件注册表
pub struct ComponentRegistry {
    units: HashMap<String, RegisteredUnit>,
    memories: HashMap<String, RegisteredMemory>,
}

impl ComponentRegistry {
    pub fn new() -> Self {
        Self {
            units: HashMap::new(),
            memories: HashMap::new(),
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

    pub fn unit(&self, kind: &str) -> Option<&RegisteredUnit> {
        self.units.get(kind)
    }

    pub fn memory(&self, kind: &str) -> Option<&RegisteredMemory> {
        self.memories.get(kind)
    }

    /// 按 kind 查找描述符（单元或内存）。
    pub fn describe(&self, kind: &str) -> Option<&ComponentDesc> {
        self.units
            .get(kind)
            .map(|entry| &entry.desc)
            .or_else(|| self.memories.get(kind).map(|entry| &entry.desc))
    }

    /// 已注册的 kind 列表（已排序）。
    pub fn known_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self
            .units
            .keys()
            .chain(self.memories.keys())
            .map(|kind| kind.as_str())
            .collect();
        kinds.sort_unstable();
        kinds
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

/// 运行时平台 — realize 的产物
pub struct Platform {
    pub name: String,
    pub unit_reg: UnitRegistry,
    pub buses: BusSet,
    pub irq_router: IrqRouter,
    pub boot: BootDesc,
    pub manifest: Manifest,
    /// 未实现或跳过的声明，供 CLI 记录。
    pub warnings: Vec<String>,
}

impl Platform {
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
    registry: Arc<ComponentRegistry>,
}

impl Realizer {
    pub fn new(registry: Arc<ComponentRegistry>) -> Self {
        Self { registry }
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
        let mut warnings = Vec::new();

        // 1. 内存目标。
        let mut mem_targets: HashMap<String, Arc<dyn MemTarget>> = HashMap::new();
        for desc in &expanded.units {
            if let Some(registered) = self.registry.memory(&desc.kind) {
                let target = (registered.factory)(desc)?;
                mem_targets.insert(desc.id.clone(), target);
            }
        }

        // 2. Mem 总线与映射。
        let mut buses = BusSet::new();
        for bus_desc in &expanded.buses {
            if let BusDesc::Mem { id, targets, .. } = bus_desc {
                let mut bus = MemBus::new(id.clone());
                for target_desc in targets {
                    match mem_targets.get(&target_desc.unit) {
                        Some(target) => {
                            if let Err(error) =
                                bus.map(Arc::clone(target), target_desc.base, MemAttrs::rw(), None)
                            {
                                warnings.push(format!(
                                    "mem bus '{id}': map '{}' at 0x{:x}: {error}",
                                    target_desc.unit, target_desc.base
                                ));
                            }
                        }
                        None => warnings.push(format!(
                            "mem bus '{id}': target '{}' is not a registered memory unit",
                            target_desc.unit
                        )),
                    }
                }
                buses.mem_buses.insert(id.clone(), Arc::new(bus));
            }
        }

        // 3. 其余总线。IRQ 连接与 PCIe 端点需要单元句柄，留到后续阶段接线。
        let mut irq_router = IrqRouter::new();
        for bus_desc in &expanded.buses {
            match bus_desc {
                BusDesc::Mem { .. } => {}
                BusDesc::Irq { id, connections } => {
                    irq_router.add_bus(IrqBus::new(id.clone()));
                    if !connections.is_empty() {
                        warnings.push(format!(
                            "irq bus '{id}': {} connection(s) not wired yet",
                            connections.len()
                        ));
                    }
                }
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
                    warnings.push(format!("pcie bus '{id}' is declared but not realized yet"));
                }
            }
        }

        // 4. 单元。
        let mut unit_reg = UnitRegistry::new();
        for desc in &expanded.units {
            if self.registry.memory(&desc.kind).is_some() {
                continue;
            }
            match self.registry.unit(&desc.kind) {
                Some(registered) => {
                    let mem_bus =
                        find_bus_for_initiator(&desc.id, &buses.mem_buses, &expanded.buses);
                    let ctx = UnitBuildCtx {
                        desc,
                        manifest_dir,
                        mem_bus,
                    };
                    let unit = (registered.factory)(&ctx)?;
                    unit_reg.register(unit);
                }
                None => warnings.push(format!(
                    "unknown unit kind '{}' for '{}'",
                    desc.kind, desc.id
                )),
            }
        }

        let mut platform = Platform {
            name: manifest.name.clone(),
            unit_reg,
            buses,
            irq_router,
            boot: manifest.boot.clone(),
            manifest: manifest.clone(),
            warnings,
        };

        // 5. 让每个单元完成 realize。
        let ids = platform.unit_reg.all_ids();
        for id in ids {
            if let Some(unit) = platform.unit_reg.get(&id) {
                let mut guard = unit.lock().map_err(|_| {
                    rhetsim_core::error::OmniError::RealizeFailed(format!(
                        "unit registry mutex poisoned while realizing '{id}'"
                    ))
                })?;
                let mut ctx = RealizeCtx {
                    // Units receive their MemBus through UnitBuildCtx; MemSpace
                    // injection lands with the bus-injection step.
                    mem_space: None,
                    irq_router: &mut platform.irq_router,
                    registry: &platform.unit_reg,
                };
                guard.realize(&mut ctx)?;
            }
        }

        Ok(platform)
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
