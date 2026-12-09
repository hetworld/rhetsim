//! Compatibility adapter from the legacy `ComponentRegistry` to the A1
//! `ComponentCatalog`.
//!
//! The legacy factories take a `UnitBuildCtx` containing a `UnitDesc`, while
//! the component model passes a `ComponentBuildCtx`. Each synthesized class
//! captures the registry and kind, reconstructs a `UnitDesc` on demand and
//! calls the original factory. This keeps every existing registration and test
//! working while the catalog becomes the single lookup path.

use crate::manifest::UnitDesc;
use crate::realizer::{ComponentRegistry, UnitBuildCtx};
use rhetsim_component::class::{
    BuiltMemory, ComponentCategory, ComponentClass, ComponentError, ComponentSource,
};
use rhetsim_component::{ComponentBuildCtx, ComponentCatalog};
use rhetsim_core::error::OmniError;
use std::sync::Arc;

fn legacy_desc(ctx: &ComponentBuildCtx<'_>) -> UnitDesc {
    UnitDesc {
        id: ctx.id.to_string(),
        kind: ctx.kind.to_string(),
        template: None,
        backend: ctx.backend,
        timing: ctx.timing,
        fidelity: None,
        config: ctx.config.clone(),
        sub_units: Vec::new(),
        count: None,
        execution: None,
        depends_on: Vec::new(),
    }
}

fn legacy_unit_class(
    registry: Arc<ComponentRegistry>,
    kind: String,
    version: String,
    caps: rhetsim_core::unit::UnitCaps,
    fidelities: Vec<rhetsim_core::backend::timing::FidelityLevel>,
) -> Result<ComponentClass, ComponentError> {
    let lookup = Arc::clone(&registry);
    let lookup_kind = kind.clone();
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .version(version)
        .source(ComponentSource::Legacy)
        .caps(caps)
        .fidelities(&fidelities)
        .unit_factory(move |ctx| {
            let registered = lookup
                .unit(&lookup_kind)
                .ok_or_else(|| OmniError::UnitNotFound(lookup_kind.clone()))?;
            let desc = legacy_desc(ctx);
            let legacy_ctx = UnitBuildCtx {
                desc: &desc,
                manifest_dir: ctx.manifest_dir,
                mem_bus: ctx.mem_bus.clone(),
                function_reset: ctx.function_reset.clone(),
                fidelity: ctx.fidelity,
            };
            (registered.factory)(&legacy_ctx)
        })
        .build()
}

fn legacy_memory_class(
    registry: Arc<ComponentRegistry>,
    kind: String,
    version: String,
    caps: rhetsim_core::unit::UnitCaps,
    fidelities: Vec<rhetsim_core::backend::timing::FidelityLevel>,
) -> Result<ComponentClass, ComponentError> {
    let lookup = Arc::clone(&registry);
    let lookup_kind = kind.clone();
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .version(version)
        .source(ComponentSource::Legacy)
        .caps(caps)
        .fidelities(&fidelities)
        .memory_factory(move |ctx| {
            let registered = lookup
                .memory(&lookup_kind)
                .ok_or_else(|| OmniError::UnitNotFound(lookup_kind.clone()))?;
            let desc = legacy_desc(ctx);
            let legacy_ctx = UnitBuildCtx {
                desc: &desc,
                manifest_dir: ctx.manifest_dir,
                mem_bus: ctx.mem_bus.clone(),
                function_reset: ctx.function_reset.clone(),
                fidelity: ctx.fidelity,
            };
            let target = (registered.factory)(&legacy_ctx)?;
            Ok(BuiltMemory { target, host: None })
        })
        .build()
}

/// Add every legacy unit and memory registration to `catalog`.
pub fn extend_catalog_from_registry(
    catalog: &mut ComponentCatalog,
    registry: Arc<ComponentRegistry>,
) -> Result<(), ComponentError> {
    let units: Vec<_> = registry
        .iter_units()
        .map(|registered| {
            (
                registered.desc.kind.clone(),
                registered.desc.version.clone(),
                registered.desc.caps,
                registered.desc.fidelity.clone(),
            )
        })
        .collect();
    for (kind, version, caps, fidelities) in units {
        let class = legacy_unit_class(Arc::clone(&registry), kind, version, caps, fidelities)?;
        catalog.insert(class)?;
    }

    let memories: Vec<_> = registry
        .iter_memories()
        .map(|registered| {
            (
                registered.desc.kind.clone(),
                registered.desc.version.clone(),
                registered.desc.caps,
                registered.desc.fidelity.clone(),
            )
        })
        .collect();
    for (kind, version, caps, fidelities) in memories {
        let class = legacy_memory_class(Arc::clone(&registry), kind, version, caps, fidelities)?;
        catalog.insert(class)?;
    }
    Ok(())
}

/// Build a catalog containing only the legacy registrations.
pub fn catalog_from_registry(
    registry: Arc<ComponentRegistry>,
) -> Result<ComponentCatalog, ComponentError> {
    let mut catalog = ComponentCatalog::new();
    extend_catalog_from_registry(&mut catalog, registry)?;
    Ok(catalog)
}
