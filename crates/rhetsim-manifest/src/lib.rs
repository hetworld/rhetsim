pub mod boot_plan;
mod boundary_plan;
pub mod compat;
pub mod composite;
pub mod dtb;
pub mod expanded;
pub mod expander;
pub mod fidelity;
pub mod layers;
pub mod loader;
pub mod manifest;
mod power_plan;
pub mod power_runtime;
pub mod profile;
pub mod realizer;
pub mod scope_plan;
pub mod validator;
pub mod view;

pub use boot_plan::{
    domain_dram, plan_boot_assets, BootAssetPlan, BootDescSource, BootDomainRole, DomainBootAsset,
    DomainBootPlan, DEFAULT_DRAM_BASE, DEFAULT_DRAM_SIZE, DEFAULT_DTB_OFFSET,
    DEFAULT_FIRMWARE_OFFSET, DEFAULT_INITRD_OFFSET, DEFAULT_KERNEL_OFFSET,
};
pub use compat::{catalog_from_registry, extend_catalog_from_registry};
pub use composite::expand_composites;
pub use expanded::{
    BoundaryDesc, BoundaryOwner, BoundarySideDesc, BoundarySync, DmaPortDesc, DomainDesc,
    DomainPlan, ExpandedManifest, ExpandedUnit, FabricPortDesc, FabricQosDesc, FabricRouteDesc,
    IommuPermsDesc, IrqDomainDesc, IrqRouteDesc, PcieFunctionDesc, PowerGrantDesc,
    SecurityDomainDesc, StreamDesc, TranslationDomainDesc, TranslationMapDesc, WakeSourceDesc,
    DEFAULT_BOUNDARY_WINDOW_SIZE, EXPANDED_SCHEMA_VERSION, MIN_BOUNDARY_WINDOW_SIZE,
};
pub use expander::Expander;
pub use fidelity::resolve_fidelity;

pub use layers::{is_layered_toml, load_layered, LayerDef, MachineDef, ResolvedLayers};
pub use loader::{
    load_document_from_file, load_document_from_str, load_from_file, load_from_file_with_report,
    load_from_str, LoadedDocument, ManifestDocument,
};
pub use manifest::{
    BootAssetKind, BootAssetRef, BootDesc, BusDesc, FidelityRequest, IrqConnectionDesc, Manifest,
    MemTargetDesc, UnitDesc,
};
pub use power_runtime::{apply_scope_power, reset_boundaries_touching};
pub use profile::{ProfileConsoleDesc, ProfileDesc, ProfilePerfDesc, ProfileStopDesc};
pub use realizer::{
    BootBoundaryView, ChildBootDomain, ChildDomains, ComponentDesc, ComponentRegistry,
    DomainRuntime, MemoryFactory, Platform, Realizer, RegisteredMemory, RegisteredUnit,
    UnitBuildCtx, UnitFactory,
};
pub use rhetsim_component::{
    Boundary, BoundaryCapabilities, BoundaryId, BoundaryKind, BoundarySide, BoundarySideId,
    BoundaryState, DomainPowerState, ExecutionScope, ExecutionScopeState, PowerAction, PowerGrant,
    PowerManager, PowerTransition, ScopeId, ScopeOrigin,
};
pub use scope_plan::{plan_scopes, ScopePlan, DEFAULT_ROOT_SCOPE_MODE};
pub use validator::{ValidationReport, Validator};
pub use view::DomainView;
