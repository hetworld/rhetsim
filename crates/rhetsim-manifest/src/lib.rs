pub mod compat;
pub mod dtb;
pub mod expanded;
pub mod expander;
pub mod layers;
pub mod loader;
pub mod manifest;
pub mod realizer;
pub mod validator;

pub use compat::{catalog_from_registry, extend_catalog_from_registry};
pub use expanded::{DomainDesc, ExpandedManifest, ExpandedUnit};
pub use expander::Expander;

pub use layers::{is_layered_toml, load_layered, LayerDef, MachineDef, ResolvedLayers};
pub use loader::{load_from_file, load_from_file_with_report, load_from_str};
pub use manifest::{BootDesc, BusDesc, FidelityRequest, Manifest, UnitDesc};
pub use realizer::{
    ComponentDesc, ComponentRegistry, MemoryFactory, Platform, Realizer, RegisteredMemory,
    RegisteredUnit, UnitBuildCtx, UnitFactory,
};
pub use validator::{ValidationReport, Validator};
