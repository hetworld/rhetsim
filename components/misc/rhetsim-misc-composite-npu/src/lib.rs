//! Composite accelerator reference component (A5).
//!
//! The unit is a passive owner: expansion creates a child domain with an NPU
//! and its SRAM, plus one composite-owned `pcie_function` boundary and one
//! declarative management channel.  It is the DC-2 accelerator stand-in and
//! models no accelerator behavior itself.

use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_component::{
    BoundaryKind, ComponentCategory, ComponentClass, ComponentError, ComponentRole,
    CompositeClassDesc, CompositePortDesc, ModelDesc, ModelGuarantees,
};

/// Manifest kind of the composite accelerator.
pub const KIND: &str = "rhetsim-misc-composite-npu";

/// Typed manifest configuration (currently empty).
#[derive(Debug, Clone, Default, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
pub struct CompositeNpuConfig {}

/// Passive owner unit left in the parent domain after expansion.
pub struct CompositeNpu {
    id: UnitId,
}

impl Unit for CompositeNpu {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        KIND
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::COMPOSITE
    }
}

/// Child domain and port declaration expanded by the manifest layer.
pub fn composite_desc() -> CompositeClassDesc {
    CompositeClassDesc {
        child_domain: serde_json::json!({
            "execution": "passive",
            "units": [
                {
                    "id": "npu0",
                    "kind": "rhetsim-accel-npu",
                    "config": { "base": 0x1000_1000u64 }
                },
                {
                    "id": "sram0",
                    "kind": "rhetsim-mem-sram",
                    "config": { "size": 65536u64, "base": 0u64 }
                }
            ],
            "buses": [{
                "kind": "mem",
                "id": "npu-bus",
                "overlap": false,
                "initiators": ["npu0"],
                "targets": [{
                    "unit": "sram0",
                    "base": 0u64,
                    "size": serde_json::Value::Null,
                    "visible_to": serde_json::Value::Null
                }]
            }]
        }),
        ports: vec![
            CompositePortDesc {
                suffix: "pf".to_string(),
                child_view: Some("npu0".to_string()),
                ..CompositePortDesc::new("pf", BoundaryKind::PcieFunction)
            },
            CompositePortDesc {
                declarative: true,
                ..CompositePortDesc::new("mbox", BoundaryKind::Channel)
            },
        ],
    }
}

/// Component class metadata and factory for the composite accelerator.
pub fn composite_npu_class() -> Result<ComponentClass, ComponentError> {
    ComponentClass::builder(KIND, ComponentCategory::Misc)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::COMPOSITE)
        .roles(&[ComponentRole::Composite])
        .models(&[ModelDesc::new(
            "functional",
            rhetsim_component::rhetsim_core::backend::timing::FidelityLevel::Functional,
        )
        .guarantees(ModelGuarantees::FUNCTIONAL)])
        .config::<CompositeNpuConfig>()
        .composite(composite_desc())
        .unit_factory(|ctx| Ok(Box::new(CompositeNpu { id: ctx.id.clone() })))
        .build()
}

rhetsim_component::register_component!(composite_npu_class, COMPOSITE_NPU_CLASS_REGISTRATION);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_declares_a_passive_child_domain_and_two_ports() {
        let class = composite_npu_class().expect("class");
        assert_eq!(class.kind, KIND);
        assert!(class.caps.contains(UnitCaps::COMPOSITE));
        let composite = class.composite.as_ref().expect("composite desc");
        assert_eq!(composite.ports.len(), 2);
        assert_eq!(composite.ports[0].kind, BoundaryKind::PcieFunction);
        assert_eq!(composite.ports[0].child_view.as_deref(), Some("npu0"));
        assert!(composite.ports[1].declarative);
        let child: serde_json::Value = composite.child_domain.clone();
        assert_eq!(child["execution"], serde_json::json!("passive"));
        assert_eq!(child["units"].as_array().expect("units").len(), 2);
    }
}
