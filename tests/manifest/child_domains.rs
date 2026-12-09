//! F1.3 — child-domain-only realization for passive multi-domain boot.

use rhetsim_component::registry::DomainPath;
use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, ExecutionBinding, ExecutionScopeKind,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::{FidelityLevel, TimingKind};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    BootDesc, ChildDomains, DomainDesc, ExpandedManifest, ExpandedUnit, FidelityRequest, Realizer,
};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

struct ProbeUnit {
    id: UnitId,
    caps: UnitCaps,
}

impl Unit for ProbeUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "test-probe"
    }
    fn caps(&self) -> UnitCaps {
        self.caps
    }
}

fn probe_class(kind: &str, caps: UnitCaps, counter: Arc<AtomicU32>) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(caps)
        .fidelities(&[FidelityLevel::Functional, FidelityLevel::Loose])
        .unit_factory(move |ctx| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(ProbeUnit {
                id: ctx.id.clone(),
                caps,
            }))
        })
        .build()
        .expect("probe class")
}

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

fn domain(
    id: &str,
    parent: Option<&str>,
    execution: ExecutionBinding,
    units: Vec<ExpandedUnit>,
) -> DomainDesc {
    DomainDesc {
        id: id.to_string(),
        parent: parent.map(str::to_string),
        execution,
        always_on: false,
        boot: None,
        units,
        buses: Vec::new(),
        initial_power: Default::default(),
        wake: Vec::new(),
    }
}

fn expanded(domains: Vec<DomainDesc>) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: 2,
        name: "child-domains".to_string(),
        boot: Default::default(),
        domains,
        boundaries: Vec::new(),
        power_grants: Vec::new(),
        profile: None,
    }
}

fn root(units: Vec<ExpandedUnit>) -> DomainDesc {
    domain("root", None, ExecutionBinding::Inherit, units)
}

fn passive(id: &str, parent: &str, units: Vec<ExpandedUnit>) -> DomainDesc {
    domain(id, Some(parent), ExecutionBinding::Passive, units)
}

fn realizer(catalog: ComponentCatalog) -> Realizer {
    Realizer::with_catalog(Arc::new(catalog))
}

#[test]
fn realize_child_domains_skips_root_and_realizes_children() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter.clone()))
        .expect("insert probe");
    let manifest = expanded(vec![
        root(vec![unit("probe0", "probe")]),
        passive("dpu0", "root", vec![unit("probe1", "probe")]),
    ]);

    let children = realizer(catalog)
        .realize_child_domains(&manifest, Path::new(""))
        .expect("child realize");

    assert_eq!(counter.load(Ordering::Relaxed), 1);
    assert_eq!(children.domains.len(), 1);
    assert!(children.root_views.is_empty());
    assert!(children.boundaries.is_empty());
    assert!(children.power.grants().is_empty());
    assert_eq!(children.domains[0].path.as_str(), "dpu0");
    assert_eq!(
        children.domains[0]
            .parent
            .as_ref()
            .map(|path| path.as_str()),
        Some("root")
    );
    assert!(children.domains[0]
        .units
        .get(&UnitId::new("dpu0.probe1"))
        .is_some());
    assert!(children.domains[0]
        .units
        .get(&UnitId::new("probe1"))
        .is_none());
    assert_eq!(children.domains[0].execution.scope, None);
    assert_eq!(children.scopes.len(), 1);
    assert_eq!(children.scopes[0].domains().len(), 1);
}

#[test]
fn realize_child_domains_for_boot_reserves_booted_domain() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter.clone()))
        .expect("insert probe");
    let mut booted = domain(
        "dpu0",
        Some("root"),
        ExecutionBinding::Local(ExecutionScopeKind::Deterministic),
        vec![unit("probe0", "probe")],
    );
    booted.boot = Some(BootDesc {
        firmware: Some("dpu.bin".to_string()),
        firmware_addr: Some(0x9000_0000),
        ..Default::default()
    });
    let manifest = expanded(vec![
        root(Vec::new()),
        passive("dpu1", "root", vec![unit("probe1", "probe")]),
        booted,
    ]);

    let children = realizer(catalog)
        .realize_child_domains_for_boot(&manifest, Path::new(""), &[DomainPath::new("dpu0")])
        .expect("filtered child realize");

    assert_eq!(counter.load(Ordering::Relaxed), 1);
    assert_eq!(children.domains.len(), 1);
    assert_eq!(children.domains[0].path.as_str(), "dpu1");
    assert_eq!(children.boot_domains.len(), 1);
    let booted = &children.boot_domains[0];
    assert_eq!(booted.path.as_str(), "dpu0");
    let scope = children
        .scope(booted.execution.scope.expect("scope"))
        .expect("allocated scope");
    assert_eq!(scope.domains().to_vec(), vec![DomainPath::new("dpu0")]);
}

#[test]
fn realize_child_domains_returns_resolved_and_requested_fidelity() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter))
        .expect("insert probe");
    let mut child_unit = unit("probe0", "probe");
    child_unit.fidelity = Some(FidelityRequest::Loose);
    let manifest = expanded(vec![
        root(Vec::new()),
        passive("dpu0", "root", vec![child_unit]),
    ]);

    let children = realizer(catalog)
        .realize_child_domains(&manifest, Path::new(""))
        .expect("child realize");

    assert_eq!(
        children.fidelity.get("dpu0.probe0"),
        Some(&FidelityLevel::Loose)
    );
    assert_eq!(
        children.requested_fidelity.get("dpu0.probe0"),
        Some(&Some(FidelityRequest::Loose))
    );
}

#[test]
fn realize_child_domains_returns_empty_for_single_root() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter.clone()))
        .expect("insert probe");
    let manifest = expanded(vec![root(vec![unit("probe0", "probe")])]);

    let children: ChildDomains = realizer(catalog)
        .realize_child_domains(&manifest, Path::new(""))
        .expect("child realize");

    assert!(children.domains.is_empty());
    assert_eq!(children.scopes.len(), 1);
    assert!(children.fidelity.is_empty());
    assert!(children.warnings.is_empty());
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

#[test]
fn realize_child_domains_collects_warnings() {
    let manifest = expanded(vec![
        root(Vec::new()),
        passive("dpu0", "root", vec![unit("mystery0", "missing-kind")]),
    ]);

    let children = realizer(ComponentCatalog::new())
        .realize_child_domains(&manifest, Path::new(""))
        .expect("child realize");

    assert_eq!(children.domains.len(), 1);
    assert!(
        children.warnings.iter().any(|warning| warning
            .contains("unknown unit kind 'missing-kind'")
            && warning.contains("dpu0.mystery0")),
        "{:?}",
        children.warnings
    );
}

#[test]
fn realize_child_domains_rejects_passive_executable_child() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("test-exec", UnitCaps::EXECUTABLE, counter))
        .expect("insert class");
    let manifest = expanded(vec![
        root(Vec::new()),
        passive("dpu0", "root", vec![unit("cpu0", "test-exec")]),
    ]);

    let error = match realizer(catalog).realize_child_domains(&manifest, Path::new("")) {
        Ok(_) => panic!("passive executable child must fail"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("is Passive but contains executable unit 'dpu0.cpu0'"),
        "{message}"
    );
}

#[test]
fn realize_child_domains_realizes_nested_children_in_canonical_order() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter))
        .expect("insert probe");
    let manifest = expanded(vec![
        root(Vec::new()),
        passive("dpu0", "root", vec![unit("probe0", "probe")]),
        domain(
            "sub0",
            Some("dpu0"),
            ExecutionBinding::Inherit,
            vec![unit("probe1", "probe")],
        ),
    ]);

    let children = realizer(catalog)
        .realize_child_domains(&manifest, Path::new(""))
        .expect("child realize");
    let paths: Vec<&str> = children
        .domains
        .iter()
        .map(|domain| domain.path.as_str())
        .collect();
    assert_eq!(paths, ["dpu0", "dpu0.sub0"]);
    assert!(children.domains[1]
        .units
        .get(&UnitId::new("dpu0.sub0.probe1"))
        .is_some());
}

#[test]
fn reserved_domains_keep_scope_and_skip_realization() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(probe_class("probe", UnitCaps::ADDRESSABLE, counter.clone()))
        .expect("insert probe");
    let manifest = expanded(vec![
        root(vec![unit("host0", "probe")]),
        domain(
            "dpu",
            Some("root"),
            ExecutionBinding::Local(ExecutionScopeKind::FreeRunning),
            vec![unit("soc0", "probe")],
        ),
    ]);

    let platform = realizer(catalog)
        .realize_expanded_reserved(&manifest, Path::new(""), &[DomainPath::new("dpu")])
        .expect("reserved realize");

    assert_eq!(counter.load(Ordering::Relaxed), 1);
    let dpu = platform
        .domains
        .iter()
        .find(|domain| domain.path.as_str() == "dpu")
        .expect("reserved domain");
    assert!(dpu.units.inner().all_units().is_empty());
    assert_eq!(dpu.parent.as_ref().map(|path| path.as_str()), Some("root"));
    assert!(dpu.execution.scope.is_some());
    assert_eq!(dpu.execution.mode, Some(ExecutionScopeKind::FreeRunning));
    assert!(platform.domain_run_gate(&DomainPath::new("dpu")).is_none());
}
