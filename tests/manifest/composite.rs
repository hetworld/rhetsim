//! A5.3 — component-declared composite expansion tests.

use rhetsim_component::{ComponentCatalog, ExecutionBinding};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_manifest::{
    expand_composites, BoundaryKind, BoundaryOwner, BusDesc, DomainDesc, ExpandedManifest,
    ExpandedUnit, Realizer, EXPANDED_SCHEMA_VERSION,
};
use std::sync::Arc;

fn unit(id: &str, kind: &str) -> ExpandedUnit {
    ExpandedUnit {
        id: id.to_string(),
        kind: kind.to_string(),
        backend: BackendKind::default(),
        timing: TimingKind::default(),
        fidelity: None,
        config: serde_json::Value::Null,
        execution: None,
        depends_on: Vec::new(),
    }
}

fn manifest() -> ExpandedManifest {
    ExpandedManifest {
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "composite".to_string(),
        boot: Default::default(),
        domains: vec![DomainDesc {
            id: "root".to_string(),
            parent: None,
            execution: ExecutionBinding::Inherit,
            always_on: false,
            boot: None,
            units: vec![unit("accel0", "rhetsim-misc-composite-npu")],
            buses: Vec::new(),
            initial_power: Default::default(),
            wake: Vec::new(),
        }],
        boundaries: Vec::new(),
        power_grants: Vec::new(),
        profile: None,
    }
}

fn catalog() -> ComponentCatalog {
    let mut catalog = ComponentCatalog::new();
    for class in [
        rhetsim_misc_composite_npu::composite_npu_class().expect("composite class"),
        rhetsim_accel_npu::npu_class().expect("npu class"),
        rhetsim_mem_sram::sram_class().expect("sram class"),
    ] {
        catalog.insert(class).expect("insert class");
    }
    catalog
}

#[test]
fn expands_a_composite_into_a_child_domain_and_owned_ports() {
    let expanded = expand_composites(&manifest(), &catalog()).expect("expand composites");
    assert_eq!(expanded.domains.len(), 2, "root + accel0");
    let child = expanded
        .domains
        .iter()
        .find(|domain| domain.id == "accel0")
        .expect("child domain");
    assert_eq!(child.parent.as_deref(), Some("root"));
    assert_eq!(child.execution, ExecutionBinding::Passive);
    let ids: Vec<_> = child.units.iter().map(|unit| unit.id.as_str()).collect();
    assert_eq!(ids, vec!["npu0", "sram0"]);
    assert!(matches!(child.buses.as_slice(), [BusDesc::Mem { id, .. }] if id == "npu-bus"));

    assert_eq!(expanded.boundaries.len(), 2);
    let pf = expanded
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "accel0.pf")
        .expect("pcie port");
    assert_eq!(pf.kind, BoundaryKind::PcieFunction);
    assert_eq!(pf.owner, BoundaryOwner::Composite);
    assert_eq!(pf.owner_unit.as_deref(), Some("accel0"));
    assert_eq!(pf.sides[0].domain, "root");
    assert_eq!(pf.sides[0].view.as_deref(), Some("accel0"));
    assert_eq!(pf.sides[1].domain, "accel0");
    assert_eq!(pf.sides[1].view.as_deref(), Some("npu0"));
    let mbox = expanded
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "accel0.mbox")
        .expect("management port");
    assert_eq!(mbox.kind, BoundaryKind::Channel);
    assert!(mbox.declarative);
}

#[test]
fn expansion_is_idempotence_guarded() {
    let expanded = expand_composites(&manifest(), &catalog()).expect("expand");
    let error = expand_composites(&expanded, &catalog()).expect_err("double expansion");
    assert!(error.to_string().contains("existing domain"), "{error}");
}

#[test]
fn realize_expanded_expands_composites_implicitly() {
    let realizer = Realizer::with_catalog(Arc::new(catalog()));
    let platform = realizer
        .realize_expanded(&manifest(), std::path::Path::new("."))
        .expect("realize");
    assert!(platform
        .domain(&rhetsim_component::DomainPath::new("accel0"))
        .is_some());
    assert!(platform
        .domain(&rhetsim_component::DomainPath::new("accel0"))
        .expect("child")
        .units
        .get(&rhetsim_core::unit::UnitId::new("accel0.npu0"))
        .is_some());
    assert!(platform
        .boundaries
        .iter()
        .any(|boundary| boundary.id().as_str() == "accel0.pf"));
    assert!(platform
        .boundaries
        .iter()
        .any(|boundary| boundary.id().as_str() == "accel0.mbox"));
    assert_eq!(platform.expanded.domains.len(), 2);
}
