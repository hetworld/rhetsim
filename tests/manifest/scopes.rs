//! F1.4 — execution-scope allocation tests.

use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, DomainPath, ExecutionBinding,
    ExecutionScopeKind, ExecutionScopeState, ScopeOrigin,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    plan_scopes, BusDesc, DomainDesc, ExpandedManifest, ExpandedUnit, DEFAULT_ROOT_SCOPE_MODE,
};

struct DummyUnit {
    id: UnitId,
    caps: UnitCaps,
}

impl Unit for DummyUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "test-dummy"
    }
    fn caps(&self) -> UnitCaps {
        self.caps
    }
}

fn dummy_class(kind: &str, caps: UnitCaps, default_execution: ExecutionBinding) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(caps)
        .default_execution(default_execution)
        .unit_factory(move |ctx| {
            Ok(Box::new(DummyUnit {
                id: ctx.id.clone(),
                caps,
            }))
        })
        .build()
        .expect("dummy class")
}

fn uart_class() -> ComponentClass {
    rhetsim_io_uart::uart_class().expect("UART class")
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

fn unit_with(id: &str, kind: &str, execution: ExecutionBinding) -> ExpandedUnit {
    let mut unit = unit(id, kind);
    unit.execution = Some(execution);
    unit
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
        name: "scopes".to_string(),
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

fn catalog_with(class: ComponentClass) -> ComponentCatalog {
    let mut catalog = ComponentCatalog::new();
    catalog.insert(class).expect("insert class");
    catalog
}

#[test]
fn root_inherit_allocates_default_deterministic_scope() {
    let manifest = expanded(vec![root(vec![unit("uart0", "rhetsim-io-uart")])]);
    let plan = plan_scopes(&manifest, &catalog_with(uart_class())).expect("plan");

    assert_eq!(plan.scopes().len(), 1);
    let scope = &plan.scopes()[0];
    assert_eq!(scope.id(), 0);
    assert_eq!(scope.mode(), DEFAULT_ROOT_SCOPE_MODE);
    assert_eq!(scope.mode(), ExecutionScopeKind::Deterministic);
    assert_eq!(scope.state(), ExecutionScopeState::Created);
    assert_eq!(scope.domains(), &[DomainPath::root()]);
    assert_eq!(plan.domain_scope(&DomainPath::root()), Some(0));
    assert_eq!(plan.unit_scope(&UnitId::new("uart0")), Some(0));
    assert!(plan.warnings().is_empty());
}

#[test]
fn child_inherit_shares_parent_scope() {
    let manifest = expanded(vec![
        domain(
            "root",
            None,
            ExecutionBinding::Local(ExecutionScopeKind::HostDriven),
            vec![unit("uart0", "rhetsim-io-uart")],
        ),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![unit("uart1", "rhetsim-io-uart")],
        ),
    ]);
    let plan = plan_scopes(&manifest, &catalog_with(uart_class())).expect("plan");

    assert_eq!(plan.scopes().len(), 1);
    assert_eq!(plan.scopes()[0].mode(), ExecutionScopeKind::HostDriven);
    assert_eq!(plan.domain_scope(&DomainPath::new("dpu0")), Some(0));
    assert_eq!(plan.unit_scope(&UnitId::new("dpu0.uart1")), Some(0));
    assert_eq!(plan.scopes()[0].domains().len(), 2);
}

#[test]
fn child_local_creates_new_scope() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Local(ExecutionScopeKind::Deterministic),
            Vec::new(),
        ),
        domain("sub0", Some("dpu0"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    let plan = plan_scopes(&manifest, &ComponentCatalog::new()).expect("plan");

    assert_eq!(plan.scopes().len(), 2);
    assert_eq!(plan.domain_scope(&DomainPath::new("dpu0")), Some(1));
    assert_eq!(plan.domain_scope(&DomainPath::new("dpu0.sub0")), Some(1));
}

#[test]
fn nested_local_restarts_lineage() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Local(ExecutionScopeKind::Deterministic),
            Vec::new(),
        ),
        domain(
            "sub0",
            Some("dpu0"),
            ExecutionBinding::Local(ExecutionScopeKind::Deterministic),
            Vec::new(),
        ),
        domain("sub1", Some("sub0"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    let plan = plan_scopes(&manifest, &ComponentCatalog::new()).expect("plan");

    assert_eq!(plan.scopes().len(), 3);
    assert_eq!(plan.domain_scope(&DomainPath::new("dpu0.sub0")), Some(2));
    assert_eq!(
        plan.domain_scope(&DomainPath::new("dpu0.sub0.sub1")),
        Some(2)
    );
}

#[test]
fn unit_local_creates_component_scope() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-exec",
            UnitCaps::EXECUTABLE,
            ExecutionBinding::Inherit,
        ))
        .expect("insert class");
    catalog.insert(uart_class()).expect("insert uart");
    let manifest = expanded(vec![root(vec![
        unit_with(
            "cpu0",
            "test-exec",
            ExecutionBinding::Local(ExecutionScopeKind::FreeRunning),
        ),
        unit("uart0", "rhetsim-io-uart"),
    ])]);
    let plan = plan_scopes(&manifest, &catalog).expect("plan");

    assert_eq!(plan.scopes().len(), 2);
    assert_eq!(plan.unit_scope(&UnitId::new("cpu0")), Some(1));
    assert_eq!(plan.unit_scope(&UnitId::new("uart0")), Some(0));
    let scope = plan.scope(1).expect("component scope");
    assert_eq!(scope.mode(), ExecutionScopeKind::FreeRunning);
    assert_eq!(scope.origin(), &ScopeOrigin::Component(UnitId::new("cpu0")));
    assert!(plan
        .warnings()
        .iter()
        .any(|warning| warning.contains("executed as deterministic virtual time")));
}

#[test]
fn unit_explicit_inherit_overrides_class_default_local() {
    let class = dummy_class(
        "test-local",
        UnitCaps::EXECUTABLE,
        ExecutionBinding::Local(ExecutionScopeKind::HostDriven),
    );
    let manifest = expanded(vec![root(vec![
        unit_with("cpu0", "test-local", ExecutionBinding::Inherit),
        unit("cpu1", "test-local"),
    ])]);
    let plan = plan_scopes(&manifest, &catalog_with(class)).expect("plan");

    assert_eq!(plan.scopes().len(), 2);
    assert_eq!(plan.unit_scope(&UnitId::new("cpu0")), Some(0));
    assert_eq!(plan.unit_scope(&UnitId::new("cpu1")), Some(1));
}

#[test]
fn passive_domain_and_component_have_no_scope() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Passive,
            vec![unit("uart0", "rhetsim-io-uart")],
        ),
    ]);
    let plan = plan_scopes(&manifest, &catalog_with(uart_class())).expect("plan");

    assert_eq!(plan.domain_scope(&DomainPath::new("dpu0")), None);
    assert_eq!(plan.unit_scope(&UnitId::new("dpu0.uart0")), None);
}

#[test]
fn scope_ids_are_stable_across_plans() {
    let manifest = expanded(vec![
        root(vec![unit("uart0", "rhetsim-io-uart")]),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Local(ExecutionScopeKind::HostDriven),
            Vec::new(),
        ),
    ]);
    let catalog = catalog_with(uart_class());
    let first = plan_scopes(&manifest, &catalog).expect("first plan");
    let second = plan_scopes(&manifest, &catalog).expect("second plan");
    let ids: Vec<(u32, ExecutionScopeKind, ScopeOrigin)> = first
        .scopes()
        .iter()
        .map(|scope| (scope.id(), scope.mode(), scope.origin().clone()))
        .collect();
    let ids_again: Vec<(u32, ExecutionScopeKind, ScopeOrigin)> = second
        .scopes()
        .iter()
        .map(|scope| (scope.id(), scope.mode(), scope.origin().clone()))
        .collect();
    assert_eq!(ids, ids_again);
}

#[test]
fn sync_bus_cannot_mix_execution_scopes() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-exec",
            UnitCaps::EXECUTABLE,
            ExecutionBinding::Inherit,
        ))
        .expect("insert class");
    catalog.insert(uart_class()).expect("insert uart");
    let mut root_domain = root(vec![
        unit("uart0", "rhetsim-io-uart"),
        unit_with(
            "cpu0",
            "test-exec",
            ExecutionBinding::Local(ExecutionScopeKind::Deterministic),
        ),
    ]);
    root_domain.buses.push(BusDesc::Sync {
        id: "sync0".to_string(),
        participants: vec!["uart0".to_string(), "cpu0".to_string()],
        time_quantum_ns: 1_000_000,
    });
    let manifest = expanded(vec![root_domain]);

    let error = plan_scopes(&manifest, &catalog).expect_err("cross-scope bus");
    assert!(error.to_string().contains("requires a Boundary"), "{error}");
}

#[test]
fn unit_cannot_appear_in_two_sync_buses() {
    let manifest = expanded(vec![{
        let mut domain = root(vec![unit("uart0", "rhetsim-io-uart")]);
        domain.buses.push(BusDesc::Sync {
            id: "sync0".to_string(),
            participants: vec!["uart0".to_string()],
            time_quantum_ns: 1_000_000,
        });
        domain.buses.push(BusDesc::Sync {
            id: "sync1".to_string(),
            participants: vec!["uart0".to_string()],
            time_quantum_ns: 1_000_000,
        });
        domain
    }]);
    let error = plan_scopes(&manifest, &catalog_with(uart_class())).expect_err("duplicate bus");
    assert!(error.to_string().contains("multiple sync buses"), "{error}");
}

#[test]
fn passive_domain_sync_bus_warns() {
    let manifest = expanded(vec![domain(
        "root",
        None,
        ExecutionBinding::Passive,
        vec![unit("uart0", "rhetsim-io-uart")],
    )
    .with_bus(BusDesc::Sync {
        id: "sync0".to_string(),
        participants: vec!["uart0".to_string()],
        time_quantum_ns: 1_000_000,
    })]);
    let plan = plan_scopes(&manifest, &catalog_with(uart_class())).expect("plan");
    assert!(plan.scopes().is_empty());
    assert!(plan
        .warnings()
        .iter()
        .any(|warning| warning.contains("has no ExecutionScope")));
}

trait WithBus {
    fn with_bus(self, bus: BusDesc) -> Self;
}

impl WithBus for DomainDesc {
    fn with_bus(mut self, bus: BusDesc) -> Self {
        self.buses.push(bus);
        self
    }
}
