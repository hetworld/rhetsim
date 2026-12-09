//! Component class metadata and factories.

use crate::config::{validate_config_impl, ComponentConfig};
use crate::context::ComponentBuildCtx;
use crate::execution::{ExecutionBinding, ResolvedExecution};
use crate::registry::DomainPath;
use crate::regs::RegisterMap;
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::error::OmniResult;
use rhetsim_core::host::HostMemory;
use rhetsim_core::mem::MemTarget;
use rhetsim_core::metrics::MetricDesc;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::Arc;

/// Errors raised while building the catalog or a component class.
#[derive(Debug, thiserror::Error)]
pub enum ComponentError {
    /// Two classes claim the same manifest kind.
    #[error("duplicate component kind '{0}'")]
    DuplicateKind(String),
    /// A class definition is incomplete or inconsistent.
    #[error("invalid component class '{kind}': {message}")]
    InvalidClass { kind: String, message: String },
}

/// Broad component category used for discovery and documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentCategory {
    Cpu,
    Accelerator,
    Memory,
    InterruptController,
    Io,
    Bus,
    Cache,
    Storage,
    Net,
    Char,
    Misc,
}

impl ComponentCategory {
    /// Stable name for listings and expanded manifests.
    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Accelerator => "accelerator",
            Self::Memory => "memory",
            Self::InterruptController => "interrupt-controller",
            Self::Io => "io",
            Self::Bus => "bus",
            Self::Cache => "cache",
            Self::Storage => "storage",
            Self::Net => "net",
            Self::Char => "char",
            Self::Misc => "misc",
        }
    }
}

/// Capability roles advertised to the platform and tooling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentRole {
    MmioDevice,
    IrqSource,
    IrqSink,
    DmaInitiator,
    Executable,
    Memory,
    Composite,
    TimingModel,
}

impl ComponentRole {
    /// Stable name used by listings and descriptors.
    pub fn name(self) -> &'static str {
        match self {
            Self::MmioDevice => "mmio_device",
            Self::IrqSource => "irq_source",
            Self::IrqSink => "irq_sink",
            Self::DmaInitiator => "dma_initiator",
            Self::Executable => "executable",
            Self::Memory => "memory",
            Self::Composite => "composite",
            Self::TimingModel => "timing_model",
        }
    }
}

/// Behavioral guarantees a model makes to the rest of the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ModelGuarantees {
    /// The model keeps the same MMIO/IRQ/software contract.
    pub io_contract: bool,
    /// Metrics marked invariant match the functional model on the same
    /// workload.
    pub preserves_invariant_metrics: bool,
    /// The model reports non-zero modeled latency.
    pub latency_modeled: bool,
    /// Completions are delivered through `TimingModel` after time advances.
    pub deferred_completion: bool,
    /// The model is deterministic for a fixed workload.
    pub deterministic: bool,
}

impl ModelGuarantees {
    /// Functional model: no modeled time, synchronous completions.
    pub const FUNCTIONAL: Self = Self {
        io_contract: true,
        preserves_invariant_metrics: true,
        latency_modeled: false,
        deferred_completion: false,
        deterministic: true,
    };
    /// Analytical/accounting model: reports duration, completes synchronously.
    pub const ACCOUNTING: Self = Self {
        io_contract: true,
        preserves_invariant_metrics: true,
        latency_modeled: true,
        deferred_completion: false,
        deterministic: true,
    };
    /// Event-timed model: reports duration and defers completion to time.
    pub const EVENT_TIMED: Self = Self {
        io_contract: true,
        preserves_invariant_metrics: true,
        latency_modeled: true,
        deferred_completion: true,
        deterministic: true,
    };
}

impl Default for ModelGuarantees {
    fn default() -> Self {
        Self::FUNCTIONAL
    }
}

/// A named functional or performance model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelDesc {
    /// Model name shown to users.
    pub name: String,
    /// Fidelity level implemented by this model.
    pub fidelity: FidelityLevel,
    /// Behavioral guarantees of this model.
    pub guarantees: ModelGuarantees,
    /// Metrics exposed by this model.
    pub metrics: Vec<MetricDesc>,
}

impl ModelDesc {
    /// Create a model descriptor with functional guarantees and no metrics.
    pub fn new(name: impl Into<String>, fidelity: FidelityLevel) -> Self {
        Self {
            name: name.into(),
            fidelity,
            guarantees: ModelGuarantees::FUNCTIONAL,
            metrics: Vec::new(),
        }
    }

    /// Set the model guarantees.
    pub fn guarantees(mut self, guarantees: ModelGuarantees) -> Self {
        self.guarantees = guarantees;
        self
    }

    /// Set the metrics exposed by this model.
    pub fn metrics(mut self, metrics: &[MetricDesc]) -> Self {
        self.metrics = metrics.to_vec();
        self
    }

    /// Fidelity level implemented by this model.
    pub fn level(&self) -> FidelityLevel {
        self.fidelity
    }
}

/// Where a component class came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentSource {
    /// Linked through `register_component!`.
    Builtin,
    /// Synthesized from the legacy component registry.
    Legacy,
    /// Inserted by a conformance harness or an external author.
    External,
}

/// Plain-data view of one component class for tooling and documentation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComponentDescriptor {
    /// Canonical manifest kind.
    pub kind: String,
    /// Component version.
    pub version: String,
    /// Broad category.
    pub category: ComponentCategory,
    /// Advertised roles.
    pub roles: Vec<ComponentRole>,
    /// Runtime capability bits.
    pub caps: u32,
    /// Supported fidelity levels.
    pub fidelities: Vec<FidelityLevel>,
    /// Named models.
    pub models: Vec<ModelDesc>,
    /// At most one instance per domain when true.
    pub singleton: bool,
    /// Registration source.
    pub source: ComponentSource,
    /// Rust type name of the typed configuration.
    pub config_type: &'static str,
    /// Optional draft-07 JSON schema for the configuration.
    pub schema: Option<serde_json::Value>,
    /// Optional MMIO register map.
    pub registers: Option<RegisterMap>,
}

/// A memory component's build result.
pub struct BuiltMemory {
    /// Addressable target mapped into a MemBus.
    pub target: Arc<dyn MemTarget>,
    /// Host-side view for boot/dumps/MTTCG, when the component provides one.
    pub host: Option<Arc<dyn HostMemory>>,
}

/// Factory for a behavior unit.
pub type UnitFactory =
    Arc<dyn Fn(&ComponentBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> + Send + Sync>;

/// Factory for a memory target.
pub type MemoryFactory =
    Arc<dyn Fn(&ComponentBuildCtx<'_>) -> OmniResult<BuiltMemory> + Send + Sync>;

/// The two factory shapes supported by the A1 catalog.
#[derive(Clone)]
pub enum ComponentFactory {
    Unit(UnitFactory),
    Memory(MemoryFactory),
}

/// Metadata and factory for one component class.
#[derive(Clone)]
pub struct ComponentClass {
    /// Canonical manifest kind.
    pub kind: String,
    /// Component version.
    pub version: String,
    /// Broad category.
    pub category: ComponentCategory,
    /// Advertised roles.
    pub roles: Vec<ComponentRole>,
    /// Runtime capabilities.
    pub caps: UnitCaps,
    /// Named models (metadata in A1).
    pub models: Vec<ModelDesc>,
    /// Supported fidelity levels; the first is the default.
    pub fidelities: Vec<FidelityLevel>,
    /// At most one instance per domain when true.
    pub singleton: bool,
    /// Default execution binding when the manifest does not override it.
    pub default_execution: ExecutionBinding,
    /// Where the class came from.
    pub source: ComponentSource,
    /// Rust type name of the typed configuration.
    pub config_type: &'static str,
    /// Validates a raw manifest config object.
    pub validate_config: fn(&serde_json::Value) -> Result<(), String>,
    /// Optional draft-07 JSON schema for the configuration.
    pub schema_json: Option<serde_json::Value>,
    /// Optional MMIO register map.
    pub registers: Option<RegisterMap>,
    /// Component factory.
    pub factory: ComponentFactory,
}

impl ComponentClass {
    /// Start building a component class.
    pub fn builder(kind: impl Into<String>, category: ComponentCategory) -> ComponentClassBuilder {
        ComponentClassBuilder {
            kind: kind.into(),
            version: "0.1.0".to_string(),
            category,
            roles: Vec::new(),
            caps: UnitCaps::empty(),
            models: Vec::new(),
            fidelities: vec![FidelityLevel::Functional],
            singleton: false,
            default_execution: ExecutionBinding::Inherit,
            source: ComponentSource::Builtin,
            config_type: "",
            validate_config: |_| Ok(()),
            schema_raw: None,
            registers: None,
            factory: None,
        }
    }

    /// Default fidelity level.
    pub fn default_fidelity(&self) -> FidelityLevel {
        self.fidelities
            .first()
            .copied()
            .unwrap_or(FidelityLevel::Functional)
    }

    /// Plain-data descriptor for tooling and documentation.
    pub fn descriptor(&self) -> ComponentDescriptor {
        ComponentDescriptor {
            kind: self.kind.clone(),
            version: self.version.clone(),
            category: self.category,
            roles: self.roles.clone(),
            caps: self.caps.bits(),
            fidelities: self.fidelities.clone(),
            models: self.models.clone(),
            singleton: self.singleton,
            source: self.source,
            config_type: self.config_type,
            schema: self.schema_json.clone(),
            registers: self.registers.clone(),
        }
    }
}

/// Metadata for a realized component instance within a domain.
#[derive(Debug, Clone)]
pub struct Component {
    /// Fully qualified unit id.
    pub id: UnitId,
    /// Canonical class kind.
    pub class_kind: String,
    /// Owning domain.
    pub domain: DomainPath,
    /// Singleton policy from the class.
    pub singleton: bool,
    /// Resolved execution binding.
    pub execution: ResolvedExecution,
}

/// Builder for [`ComponentClass`].
pub struct ComponentClassBuilder {
    kind: String,
    version: String,
    category: ComponentCategory,
    roles: Vec<ComponentRole>,
    caps: UnitCaps,
    models: Vec<ModelDesc>,
    fidelities: Vec<FidelityLevel>,
    singleton: bool,
    default_execution: ExecutionBinding,
    source: ComponentSource,
    config_type: &'static str,
    validate_config: fn(&serde_json::Value) -> Result<(), String>,
    schema_raw: Option<String>,
    registers: Option<RegisterMap>,
    factory: Option<ComponentFactory>,
}

impl ComponentClassBuilder {
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    pub fn roles(mut self, roles: &[ComponentRole]) -> Self {
        self.roles = roles.to_vec();
        self
    }

    pub fn caps(mut self, caps: UnitCaps) -> Self {
        self.caps = caps;
        self
    }

    pub fn models(mut self, models: &[ModelDesc]) -> Self {
        self.models = models.to_vec();
        self
    }

    pub fn fidelities(mut self, levels: &[FidelityLevel]) -> Self {
        self.fidelities = levels.to_vec();
        self
    }

    pub fn singleton(mut self, singleton: bool) -> Self {
        self.singleton = singleton;
        self
    }

    pub fn default_execution(mut self, binding: ExecutionBinding) -> Self {
        self.default_execution = binding;
        self
    }

    pub fn source(mut self, source: ComponentSource) -> Self {
        self.source = source;
        self
    }

    pub fn config<C: ComponentConfig>(mut self) -> Self {
        self.config_type = std::any::type_name::<C>();
        self.validate_config = validate_config_impl::<C>;
        self.schema_raw = C::schema_json();
        self
    }

    pub fn schema(mut self, schema: impl Into<String>) -> Self {
        self.schema_raw = Some(schema.into());
        self
    }

    pub fn registers(mut self, registers: RegisterMap) -> Self {
        self.registers = Some(registers);
        self
    }

    pub fn unit_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ComponentBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> + Send + Sync + 'static,
    {
        self.factory = Some(ComponentFactory::Unit(Arc::new(factory)));
        self
    }

    pub fn memory_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ComponentBuildCtx<'_>) -> OmniResult<BuiltMemory> + Send + Sync + 'static,
    {
        self.factory = Some(ComponentFactory::Memory(Arc::new(factory)));
        self
    }

    /// Validate and finish the class.
    pub fn build(self) -> Result<ComponentClass, ComponentError> {
        if self.kind.is_empty() {
            return Err(ComponentError::InvalidClass {
                kind: self.kind,
                message: "kind must not be empty".to_string(),
            });
        }
        let Some(factory) = self.factory else {
            return Err(ComponentError::InvalidClass {
                kind: self.kind,
                message: "factory is required".to_string(),
            });
        };
        let fidelities = if self.fidelities.is_empty() {
            vec![FidelityLevel::Functional]
        } else {
            self.fidelities
        };
        let schema_json = match self.schema_raw {
            Some(raw) => {
                let schema: serde_json::Value =
                    serde_json::from_str(&raw).map_err(|error| ComponentError::InvalidClass {
                        kind: self.kind.clone(),
                        message: format!("invalid config schema: {error}"),
                    })?;
                if !schema.is_object() {
                    return Err(ComponentError::InvalidClass {
                        kind: self.kind,
                        message: "config schema must be a JSON object".to_string(),
                    });
                }
                Some(schema)
            }
            None => None,
        };
        Ok(ComponentClass {
            kind: self.kind,
            version: self.version,
            category: self.category,
            roles: self.roles,
            caps: self.caps,
            models: self.models,
            fidelities,
            singleton: self.singleton,
            default_execution: self.default_execution,
            source: self.source,
            config_type: self.config_type,
            validate_config: self.validate_config,
            schema_json,
            registers: self.registers,
            factory,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::metrics::{MetricKind, MetricUnit};

    const JOBS: MetricDesc = MetricDesc {
        name: "jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "completed jobs",
    };

    #[test]
    fn model_desc_defaults_to_functional_guarantees() {
        let model = ModelDesc::new("functional", FidelityLevel::Functional);
        assert_eq!(model.guarantees, ModelGuarantees::FUNCTIONAL);
        assert!(model.metrics.is_empty());
        assert_eq!(model.level(), FidelityLevel::Functional);
    }

    #[test]
    fn model_desc_builders_set_guarantees_and_metrics() {
        let model = ModelDesc::new("loose", FidelityLevel::Loose)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(&[JOBS]);
        assert!(model.guarantees.deferred_completion);
        assert_eq!(model.metrics, vec![JOBS]);
    }

    #[test]
    fn model_desc_serializes_guarantees_and_metrics() {
        let model = ModelDesc::new("loose", FidelityLevel::Loose)
            .guarantees(ModelGuarantees::ACCOUNTING)
            .metrics(&[JOBS]);
        let json = serde_json::to_value(&model).expect("serialize model");
        assert_eq!(json["name"], "loose");
        assert_eq!(json["fidelity"], "loose");
        assert_eq!(json["guarantees"]["latency_modeled"], true);
        assert_eq!(json["guarantees"]["deferred_completion"], false);
        assert_eq!(json["metrics"][0]["name"], "jobs");
        assert_eq!(json["metrics"][0]["invariant"], true);
    }
}
