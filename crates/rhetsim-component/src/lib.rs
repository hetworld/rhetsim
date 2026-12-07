//! RhetSim component object model (A1).
//!
//! This crate is the foundation for the Component Kit. It defines the
//! component class metadata, typed configuration, the build context, the
//! self-registration catalog and the scoped registry. It deliberately does
//! not depend on `rhetsim-manifest`: the manifest layer adapts author
//! manifests into this model.

pub mod catalog;
pub mod class;
pub mod config;
pub mod context;

pub use rhetsim_core;

pub use catalog::{ClassFactory, ComponentCatalog, COMPONENT_CLASSES};
pub use class::{
    BuiltMemory, ComponentCategory, ComponentClass, ComponentClassBuilder, ComponentError,
    ComponentFactory, ComponentRole, MemoryFactory, ModelDesc, UnitFactory,
};
pub use config::ComponentConfig;
pub use context::ComponentBuildCtx;

#[doc(hidden)]
pub use linkme;

/// Register a component class factory in the built-in catalog.
///
/// The registration mechanism is an implementation detail of this crate; the
/// component crate only needs `register_component!`.
#[macro_export]
macro_rules! register_component {
    ($factory:path, $name:ident) => {
        #[$crate::linkme::distributed_slice($crate::catalog::COMPONENT_CLASSES)]
        static $name: $crate::catalog::ClassFactory = $factory;
    };
}
