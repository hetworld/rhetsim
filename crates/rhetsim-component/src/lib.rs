//! RhetSim component object model (A1).
//!
//! This crate is the foundation for the Component Kit. It defines the
//! component class metadata, typed configuration, the build context, the
//! self-registration catalog and the scoped registry. It deliberately does
//! not depend on `rhetsim-manifest`: the manifest layer adapts author
//! manifests into this model.

pub mod boundary;
pub mod catalog;
pub mod class;
pub mod config;
pub mod context;
pub mod execution;
pub mod power;
pub mod registry;
pub mod scope;

pub use rhetsim_core;

pub use boundary::{
    encode_power_status, Boundary, BoundaryCapabilities, BoundaryId, BoundaryKind,
    BoundaryPowerCompletion, BoundaryPowerPhase, BoundaryPowerRequest, BoundaryPowerResult,
    BoundarySide, BoundarySideId, BoundaryState, ChannelBoundary, ChannelBuild,
    PcieFunctionBoundary, CHANNEL_REG_POWER_ACK, CHANNEL_REG_POWER_REQ, CHANNEL_REG_POWER_STATE,
    CHANNEL_REG_POWER_STATUS, CHANNEL_WINDOW_MIN, CHANNEL_WINDOW_SIZE,
};
pub use catalog::{ClassFactory, ComponentCatalog, COMPONENT_CLASSES};
pub use class::{
    BuiltMemory, Component, ComponentCategory, ComponentClass, ComponentClassBuilder,
    ComponentError, ComponentFactory, ComponentRole, MemoryFactory, ModelDesc, UnitFactory,
};
pub use config::ComponentConfig;
pub use context::ComponentBuildCtx;
pub use execution::{ExecutionBinding, ExecutionScopeKind, ResolvedExecution};
pub use power::{DomainPowerState, PowerAction, PowerGrant, PowerManager, PowerTransition};
pub use registry::{DomainPath, ScopedUnitRegistry};
pub use scope::{ExecutionScope, ExecutionScopeState, ScopeId, ScopeOrigin};

#[doc(hidden)]
pub use linkme;

/// Register a component class factory in the built-in catalog.
///
/// The generated attribute currently requires the calling component crate to
/// depend on `linkme`; this is the one build-time exception to the "components
/// only depend on the component model" rule in A1. The dependency can be
/// hidden later when the registration mechanism changes.
#[macro_export]
macro_rules! register_component {
    ($factory:path, $name:ident) => {
        #[$crate::linkme::distributed_slice($crate::catalog::COMPONENT_CLASSES)]
        static $name: $crate::catalog::ClassFactory = $factory;
    };
}
