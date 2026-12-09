//! RhetSim component object model (A1/A3).
//!
//! This crate is the foundation for the RhetSim Component Kit (RCK). It
//! defines the component class metadata, typed configuration and schema,
//! the build context, the self-registration catalog and the scoped
//! registry. It deliberately does not depend on `rhetsim-manifest`: the
//! manifest layer adapts author manifests into this model.

extern crate self as rhetsim_component;

pub mod boundary;
pub mod boundary_ext;
pub mod catalog;
pub mod class;
pub mod clock;
pub mod config;
pub mod context;
pub mod dma;
pub mod dma_port;
pub mod execution;
pub mod irq;
pub mod power;
pub mod registry;
pub mod regs;
pub mod scope;
pub mod trace;

pub use rhetsim_core;
pub use rhetsim_core::metrics::{MetricDesc, MetricKind, MetricSample, MetricUnit, MetricsSource};

pub use boundary::{
    encode_power_status, Boundary, BoundaryCapabilities, BoundaryId, BoundaryKind,
    BoundaryPowerCompletion, BoundaryPowerPhase, BoundaryPowerRequest, BoundaryPowerResult,
    BoundaryProbe, BoundarySide, BoundarySideId, BoundaryState, ChannelBoundary, ChannelBuild,
    DeclarativeBoundary, CHANNEL_REG_POWER_ACK, CHANNEL_REG_POWER_REQ, CHANNEL_REG_POWER_STATE,
    CHANNEL_REG_POWER_STATUS, CHANNEL_WINDOW_MIN, CHANNEL_WINDOW_SIZE,
};
pub use boundary_ext::{
    FabricPortBoundary, FabricRoute, FunctionResetSink, IrqDomainBoundary, IrqDomainState,
    IrqRoute, PcieFunctionBoundary, PcieFunctionRouting, RemapMsiSender, SecurityBoundary,
    TranslationDomainBoundary, TranslationState,
};
pub use catalog::{ClassFactory, ComponentCatalog, COMPONENT_CLASSES};
pub use class::{
    BuiltMemory, Component, ComponentCategory, ComponentClass, ComponentClassBuilder,
    ComponentDescriptor, ComponentError, ComponentFactory, ComponentRole, ComponentSource,
    CompositeClassDesc, CompositePortDesc, MemoryFactory, ModelDesc, ModelGuarantees, UnitFactory,
};
pub use clock::Clock;
pub use config::ComponentConfig;
pub use context::ComponentBuildCtx;
pub use dma::DmaClient;
pub use dma_port::{
    DmaCompletion, DmaDirection, DmaPort, DmaPortClient, DmaPortRegistry, DmaPortStats, DmaRequest,
    DmaRequester, DmaStatus,
};
pub use execution::{ExecutionBinding, ExecutionScopeKind, ResolvedExecution};
pub use irq::IrqOutput;
pub use power::{DomainPowerState, PowerAction, PowerGrant, PowerManager, PowerTransition};
pub use registry::{DomainPath, ScopedUnitRegistry};
pub use regs::{Access, RegSpec, RegisterArray, RegisterBank, RegisterMap, WriteOutcome};
pub use scope::{ExecutionScope, ExecutionScopeState, ScopeId, ScopeOrigin};
pub use trace::{Trace, TraceEvent, TraceSink};

/// Derive macro for typed component configuration and its JSON schema.
pub use rhetsim_component_macros::ComponentConfig;

/// Common Component API imports for component authors.
pub mod prelude {
    pub use crate::catalog::ComponentCatalog;
    pub use crate::class::{
        BuiltMemory, ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc,
        ModelGuarantees,
    };
    pub use crate::clock::Clock;
    pub use crate::config::ComponentConfig;
    pub use crate::context::ComponentBuildCtx;
    pub use crate::dma::DmaClient;
    pub use crate::dma_port::DmaPortClient;
    pub use crate::irq::IrqOutput;
    pub use crate::registry::DomainPath;
    pub use crate::regs::{
        Access, RegSpec, RegisterArray, RegisterBank, RegisterMap, WriteOutcome,
    };
    pub use crate::trace::{Trace, TraceEvent, TraceSink};
    pub use rhetsim_core::backend::timing::FidelityLevel;
    pub use rhetsim_core::diag::TraceCategory;
    pub use rhetsim_core::error::{OmniError, OmniResult};
    pub use rhetsim_core::host::ConsoleIo;
    pub use rhetsim_core::irq::{IrqSink, IrqSourceDesc};
    pub use rhetsim_core::mem::{MemAccessSize, MemTarget};
    pub use rhetsim_core::metrics::{
        MetricDesc, MetricKind, MetricSample, MetricUnit, MetricsSource,
    };
    pub use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
}

#[doc(hidden)]
pub use linkme;

/// Register a component class factory in the built-in catalog.
///
/// The macro hides the `linkme` dependency: component crates depend only on
/// `rhetsim-component` and do not need to declare `linkme` themselves.
#[macro_export]
macro_rules! register_component {
    ($factory:path, $name:ident) => {
        #[$crate::linkme::distributed_slice($crate::catalog::COMPONENT_CLASSES)]
        #[linkme(crate = $crate::linkme)]
        static $name: $crate::catalog::ClassFactory = $factory;
    };
}
