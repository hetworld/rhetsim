//! A1 domain-scoped registry, execution metadata and singleton conformance.

use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, DomainPath, ExecutionBinding,
    ExecutionScopeKind,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    load_document_from_str, DomainDesc, ExpandedManifest, ExpandedUnit, ManifestDocument, Realizer,
};
use std::path::Path;
use std::sync::Arc;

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

fn dummy_class(
    kind: &str,
    caps: UnitCaps,
    singleton: bool,
    default_execution: ExecutionBinding,
) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(caps)
        .singleton(singleton)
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

fn expanded_unit(id: &str, kind: &str, execution: Option<ExecutionBinding>) -> ExpandedUnit {
    ExpandedUnit {
        id: id.to_string(),
        kind: kind.to_string(),
        backend: BackendKind::default(),
        timing: TimingKind::default(),
        fidelity: None,
        config: serde_json::Value::Null,
        execution,
        depends_on: Vec::new(),
    }
}

fn memory_unit(id: &str, size: u64, base: u64) -> ExpandedUnit {
    ExpandedUnit {
        id: id.to_string(),
        kind: "rhetsim-mem-dram".to_string(),
        backend: BackendKind::default(),
        timing: TimingKind::default(),
        fidelity: None,
        config: serde_json::json!({"size": size, "base": base}),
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
    }
}

fn expanded(domains: Vec<DomainDesc>) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: 2,
        name: "domains".to_string(),
        boot: Default::default(),
        domains,
        boundaries: Vec::new(),
        power_grants: Vec::new(),
    }
}

fn root(units: Vec<ExpandedUnit>, execution: ExecutionBinding) -> DomainDesc {
    domain("root", None, execution, units)
}

#[test]
fn two_domains_with_same_local_id_are_independent() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("insert UART");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![
        root(Vec::new(), ExecutionBinding::Inherit),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![expanded_unit("uart0", "rhetsim-io-uart", None)],
        ),
        domain(
            "dpu1",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![expanded_unit("uart0", "rhetsim-io-uart", None)],
        ),
    ]);
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize domains");

    assert_eq!(platform.domains.len(), 3);
    let first = UnitId::new("dpu0.uart0");
    let second = UnitId::new("dpu1.uart0");
    assert!(platform.unit(&first).is_some());
    assert!(platform.unit(&second).is_some());
    assert!(platform.unit(&UnitId::new("uart0")).is_none());
    assert_eq!(platform.domains[1].components[0].id, first);
    assert_eq!(platform.domains[2].components[0].id, second);
    assert_eq!(platform.domains[1].components[0].domain.as_str(), "dpu0");
}

#[test]
fn same_kind_two_instances_in_root_are_distinct() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("insert UART");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![root(
        vec![
            expanded_unit("uart0", "rhetsim-io-uart", None),
            expanded_unit("uart1", "rhetsim-io-uart", None),
        ],
        ExecutionBinding::Inherit,
    )]);
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize");
    assert!(platform.unit(&UnitId::new("uart0")).is_some());
    assert!(platform.unit(&UnitId::new("uart1")).is_some());
    assert_eq!(platform.root().components.len(), 2);
}

#[test]
fn singleton_is_rejected_within_a_domain() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-singleton",
            UnitCaps::empty(),
            true,
            ExecutionBinding::Inherit,
        ))
        .expect("insert singleton");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![root(
        vec![
            expanded_unit("a", "test-singleton", None),
            expanded_unit("b", "test-singleton", None),
        ],
        ExecutionBinding::Inherit,
    )]);
    let error = match realizer.realize_expanded(&manifest, Path::new("")) {
        Ok(_) => panic!("singleton duplicate accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("singleton"), "{error}");
}

#[test]
fn passive_domain_rejects_executable_unit() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-exec",
            UnitCaps::EXECUTABLE,
            false,
            ExecutionBinding::Inherit,
        ))
        .expect("insert executable");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![root(
        vec![expanded_unit("cpu0", "test-exec", None)],
        ExecutionBinding::Passive,
    )]);
    let error = match realizer.realize_expanded(&manifest, Path::new("")) {
        Ok(_) => panic!("passive executable accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("Passive"), "{error}");
}

#[test]
fn two_dram_instances_are_independent() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_mem_dram::dram_class().expect("DRAM class"))
        .expect("insert DRAM");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![root(
        vec![
            memory_unit("dram0", 4096, 0),
            memory_unit("dram1", 8192, 0x1000),
        ],
        ExecutionBinding::Inherit,
    )]);
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize memory");

    let first = platform.host_memory("dram0").expect("dram0 host");
    let second = platform.host_memory("dram1").expect("dram1 host");
    assert_eq!(first.base(), 0);
    assert_eq!(first.size(), 4096);
    assert_eq!(second.base(), 0x1000);
    assert_eq!(second.size(), 8192);

    first.write_bytes(0, b"hello").expect("write dram0");
    let mut buffer = [0u8; 5];
    first.read_bytes(0, &mut buffer).expect("read dram0");
    assert_eq!(&buffer, b"hello");
    second.read_bytes(0, &mut buffer).expect("read dram1");
    assert_eq!(buffer, [0u8; 5]);

    assert!(first.enable_mttcg_raw().is_some());
    assert_eq!(platform.root().components.len(), 2);
}

#[test]
fn execution_resolution_prefers_unit_then_class() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-exec",
            UnitCaps::empty(),
            false,
            ExecutionBinding::Local(ExecutionScopeKind::HostDriven),
        ))
        .expect("insert class");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![root(
        vec![
            expanded_unit("class_default", "test-exec", None),
            expanded_unit(
                "unit_override",
                "test-exec",
                Some(ExecutionBinding::Passive),
            ),
        ],
        ExecutionBinding::Inherit,
    )]);
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize");
    let components = &platform.root().components;
    assert_eq!(
        components[0].execution.binding,
        ExecutionBinding::Local(ExecutionScopeKind::HostDriven)
    );
    assert_eq!(components[0].execution.scope, Some(1));
    assert_eq!(
        components[0].execution.mode,
        Some(ExecutionScopeKind::HostDriven)
    );
    assert_eq!(components[1].execution.binding, ExecutionBinding::Passive);
    assert_eq!(components[1].execution.scope, None);
    assert_eq!(platform.scopes().len(), 2);
    assert_eq!(platform.root().execution.scope, Some(0));
}

#[test]
fn two_domain_manifest_realizes_from_toml() {
    let text = r#"
schema_version = 2
name = "two-domain"

[[domains]]
id = "root"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[domains]]
id = "dpu0"
parent = "root"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;
    let loaded = load_document_from_str(text).expect("v2 document");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded document");
    };
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("insert UART");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let platform = realizer
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize");

    assert_eq!(platform.domains.len(), 2);
    assert!(platform.unit(&UnitId::new("uart0")).is_some());
    assert!(platform.unit(&UnitId::new("dpu0.uart0")).is_some());
    let dpu = platform
        .domain(&DomainPath::new("dpu0"))
        .expect("dpu0 runtime");
    assert_eq!(dpu.parent.as_ref().map(|path| path.as_str()), Some("root"));
    assert_eq!(platform.children_of(&DomainPath::root()).count(), 1);
}

#[test]
fn nested_domains_get_paths_and_inherited_execution() {
    let text = r#"
schema_version = 2
name = "nested"

[[domains]]
id = "root"
execution = { local = "host_driven" }

[[domains]]
id = "dpu0"
parent = "root"

[[domains]]
id = "sub0"
parent = "dpu0"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;
    let loaded = load_document_from_str(text).expect("v2 document");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded document");
    };
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("insert UART");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let platform = realizer
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize");

    let paths: Vec<&str> = platform
        .domains
        .iter()
        .map(|domain| domain.path.as_str())
        .collect();
    assert_eq!(paths, ["root", "dpu0", "dpu0.sub0"]);
    let sub = platform
        .domain(&DomainPath::new("dpu0.sub0"))
        .expect("nested domain");
    assert_eq!(sub.parent.as_ref().map(|path| path.as_str()), Some("dpu0"));
    let component = sub
        .components
        .iter()
        .find(|component| component.id.as_str() == "dpu0.sub0.uart0")
        .expect("nested UART component");
    assert_eq!(
        component.execution.binding,
        ExecutionBinding::Local(ExecutionScopeKind::HostDriven)
    );
    assert_eq!(component.execution.scope, Some(0));
    assert_eq!(platform.scopes().len(), 1);
    assert_eq!(
        platform
            .scope_for_domain(&DomainPath::new("dpu0.sub0"))
            .map(|scope| scope.id()),
        Some(0)
    );
    assert_eq!(platform.domains_for_scope(0).count(), 3);
}

#[test]
fn declaration_order_is_canonicalized_parent_first() {
    let manifest = expanded(vec![
        domain("sub0", Some("dpu0"), ExecutionBinding::Inherit, Vec::new()),
        domain("dpu0", Some("root"), ExecutionBinding::Inherit, Vec::new()),
        root(Vec::new(), ExecutionBinding::Inherit),
    ]);
    let realizer = Realizer::with_catalog(Arc::new(ComponentCatalog::new()));
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize");
    let paths: Vec<&str> = platform
        .domains
        .iter()
        .map(|domain| domain.path.as_str())
        .collect();
    assert_eq!(paths, ["root", "dpu0", "dpu0.sub0"]);
}

#[test]
fn singleton_is_per_domain() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class(
            "test-single",
            UnitCaps::ADDRESSABLE,
            true,
            ExecutionBinding::Inherit,
        ))
        .expect("insert class");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![
        root(
            vec![expanded_unit("one", "test-single", None)],
            ExecutionBinding::Inherit,
        ),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![expanded_unit("one", "test-single", None)],
        ),
    ]);
    let platform = realizer
        .realize_expanded(&manifest, Path::new(""))
        .expect("realize");
    assert_eq!(platform.domains.len(), 2);
    assert_eq!(platform.root().components.len(), 1);
}
