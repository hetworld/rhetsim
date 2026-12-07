//! Domain-scoped unit registry.

use crate::class::ComponentError;
use rhetsim_core::registry::UnitRegistry;
use rhetsim_core::unit::{Unit, UnitId};

/// Path of a domain within the platform tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainPath(String);

impl DomainPath {
    /// The platform root domain.
    pub fn root() -> Self {
        Self("root".to_string())
    }

    /// Create a domain path from an id.
    pub fn new(path: impl Into<String>) -> Self {
        Self(path.into())
    }

    /// Path string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the root domain.
    pub fn is_root(&self) -> bool {
        self.0 == "root"
    }

    /// Child domain path. Root children live directly under the platform
    /// namespace (no `root.` prefix); nested children append a segment.
    pub fn child(&self, segment: &str) -> Self {
        if self.is_root() {
            Self(segment.to_string())
        } else {
            Self(format!("{}.{}", self.0, segment))
        }
    }

    /// Qualify a domain-local unit id; root domains keep the original id.
    pub fn qualify(&self, local: &str) -> UnitId {
        if self.is_root() {
            UnitId::new(local)
        } else {
            UnitId::new(format!("{}.{}", self.0, local))
        }
    }
}

impl Default for DomainPath {
    fn default() -> Self {
        Self::root()
    }
}

/// A unit registry bound to one domain.
pub struct ScopedUnitRegistry {
    path: DomainPath,
    inner: UnitRegistry,
}

impl ScopedUnitRegistry {
    /// Create a registry for `path`.
    pub fn new(path: DomainPath) -> Self {
        Self {
            path,
            inner: UnitRegistry::new(),
        }
    }

    /// Create a registry around an already-built flat registry.
    pub fn from_registry(path: DomainPath, inner: UnitRegistry) -> Self {
        Self { path, inner }
    }

    /// Domain path.
    pub fn path(&self) -> &DomainPath {
        &self.path
    }

    /// Register a unit, rejecting duplicate ids.
    pub fn register(&mut self, unit: Box<dyn Unit>) -> Result<UnitId, ComponentError> {
        let id = unit.id().clone();
        self.inner
            .try_register(unit)
            .map_err(|error| ComponentError::InvalidClass {
                kind: "unit-registry".to_string(),
                message: format!("unit '{}': {error}", id),
            })?;
        Ok(id)
    }

    /// Look up a unit by id.
    pub fn get(&self, id: &UnitId) -> Option<std::sync::Arc<std::sync::Mutex<Box<dyn Unit>>>> {
        self.inner.get(id)
    }

    /// Domain-local id, qualified for this domain.
    pub fn local(&self, name: &str) -> UnitId {
        self.path.qualify(name)
    }

    /// Underlying flat registry (for legacy `RealizeCtx`).
    pub fn inner(&self) -> &UnitRegistry {
        &self.inner
    }

    /// Mutable access for the realizer's realize pass.
    pub fn inner_mut(&mut self) -> &mut UnitRegistry {
        &mut self.inner
    }

    /// All ids in deterministic order.
    pub fn all_ids(&self) -> Vec<UnitId> {
        self.inner.all_ids()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_path_skips_root_segment() {
        let root = DomainPath::root();
        let dpu = root.child("dpu0");
        assert_eq!(dpu.as_str(), "dpu0");
        assert!(!dpu.is_root());
        assert_eq!(dpu.qualify("uart0").as_str(), "dpu0.uart0");
    }

    #[test]
    fn nested_child_path_concatenates_segments() {
        let sub = DomainPath::root().child("dpu0").child("soc0");
        assert_eq!(sub.as_str(), "dpu0.soc0");
        assert_eq!(sub.qualify("uart0").as_str(), "dpu0.soc0.uart0");
    }
}
