//! Built-in component catalog and self-registration.

use crate::class::{ComponentCategory, ComponentClass, ComponentError};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A function that constructs one component class.
pub type ClassFactory = fn() -> Result<ComponentClass, ComponentError>;

/// Distributed slice populated by `register_component!`.
#[linkme::distributed_slice]
pub static COMPONENT_CLASSES: [ClassFactory] = [..];

/// Immutable catalog of component classes, keyed by canonical kind.
#[derive(Default)]
pub struct ComponentCatalog {
    classes: BTreeMap<String, Arc<ComponentClass>>,
}

impl ComponentCatalog {
    /// Create an empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build the catalog from all linked component registrations.
    pub fn builtin() -> Result<Self, ComponentError> {
        let mut catalog = Self::new();
        for factory in COMPONENT_CLASSES.iter() {
            catalog.insert(factory()?)?;
        }
        Ok(catalog)
    }

    /// Insert a class; duplicate kinds are hard errors.
    pub fn insert(&mut self, class: ComponentClass) -> Result<(), ComponentError> {
        if self.classes.contains_key(&class.kind) {
            return Err(ComponentError::DuplicateKind(class.kind));
        }
        self.classes.insert(class.kind.clone(), Arc::new(class));
        Ok(())
    }

    /// Look up a class by canonical kind.
    pub fn get(&self, kind: &str) -> Option<&Arc<ComponentClass>> {
        self.classes.get(kind)
    }

    /// Sorted list of known kinds.
    pub fn known_kinds(&self) -> Vec<&str> {
        self.classes.keys().map(String::as_str).collect()
    }

    /// Plain-data descriptors for every class, sorted by kind.
    pub fn descriptors(&self) -> Vec<crate::class::ComponentDescriptor> {
        self.classes
            .values()
            .map(|class| class.descriptor())
            .collect()
    }

    /// Configuration schema for one kind, when the class provides one.
    pub fn schema(&self, kind: &str) -> Option<&serde_json::Value> {
        self.get(kind).and_then(|class| class.schema_json.as_ref())
    }

    /// Classes in one category, sorted by kind.
    pub fn by_category(&self, category: ComponentCategory) -> Vec<&Arc<ComponentClass>> {
        self.classes
            .values()
            .filter(|class| class.category == category)
            .collect()
    }

    /// Number of registered classes.
    pub fn len(&self) -> usize {
        self.classes.len()
    }

    /// Whether the catalog is empty.
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class::{ComponentCategory, ComponentRole, ComponentSource};
    use crate::context::ComponentBuildCtx;
    use rhetsim_core::error::OmniResult;
    use rhetsim_core::unit::{Unit, UnitCaps, UnitId};

    struct Dummy {
        id: UnitId,
    }

    impl Unit for Dummy {
        fn id(&self) -> &UnitId {
            &self.id
        }
        fn kind(&self) -> &'static str {
            "dummy"
        }
        fn caps(&self) -> UnitCaps {
            UnitCaps::empty()
        }
    }

    #[derive(Debug, serde::Deserialize, crate::ComponentConfig)]
    #[allow(dead_code)]
    struct WithSchema {
        #[serde(default)]
        count: u32,
    }

    fn dummy_class(kind: &str) -> ComponentClass {
        ComponentClass::builder(kind, ComponentCategory::Misc)
            .roles(&[ComponentRole::MmioDevice])
            .unit_factory(|ctx: &ComponentBuildCtx<'_>| -> OmniResult<Box<dyn Unit>> {
                Ok(Box::new(Dummy { id: ctx.id.clone() }))
            })
            .build()
            .expect("dummy class")
    }

    #[test]
    fn catalog_sorts_kinds_and_rejects_duplicates() {
        let mut catalog = ComponentCatalog::new();
        catalog.insert(dummy_class("b")).unwrap();
        catalog.insert(dummy_class("a")).unwrap();
        assert_eq!(catalog.known_kinds(), vec!["a", "b"]);
        let err = catalog.insert(dummy_class("a")).unwrap_err();
        assert!(matches!(err, ComponentError::DuplicateKind(kind) if kind == "a"));
    }

    #[test]
    fn descriptors_expose_schema_and_source() {
        let class = ComponentClass::builder("with-schema", ComponentCategory::Misc)
            .config::<WithSchema>()
            .unit_factory(|ctx: &ComponentBuildCtx<'_>| -> OmniResult<Box<dyn Unit>> {
                Ok(Box::new(Dummy { id: ctx.id.clone() }))
            })
            .build()
            .expect("schema class");
        let mut catalog = ComponentCatalog::new();
        catalog.insert(class).expect("insert");
        let descriptors = catalog.descriptors();
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].kind, "with-schema");
        assert_eq!(descriptors[0].source, ComponentSource::Builtin);
        assert_eq!(descriptors[0].caps, 0);
        let schema = descriptors[0].schema.as_ref().expect("schema");
        assert!(schema["properties"]["count"].is_object());
        assert!(catalog.schema("with-schema").is_some());
    }

    #[test]
    fn malformed_schema_is_rejected() {
        let error = match ComponentClass::builder("bad-schema", ComponentCategory::Misc)
            .schema("{not json")
            .unit_factory(|ctx: &ComponentBuildCtx<'_>| -> OmniResult<Box<dyn Unit>> {
                Ok(Box::new(Dummy { id: ctx.id.clone() }))
            })
            .build()
        {
            Ok(_) => panic!("bad schema accepted"),
            Err(error) => error,
        };
        assert!(matches!(error, ComponentError::InvalidClass { .. }));
    }
}
