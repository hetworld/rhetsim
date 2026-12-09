//! A1 domain-scoped registry, execution metadata and singleton conformance.

use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, DomainPath, ExecutionBinding,
    ExecutionScopeKind,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker};
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemTarget};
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

/// Odd-sized RAM target used to exercise checker bounds through a domain bus.
struct TestRam {
    size: u64,
}

impl MemTarget for TestRam {
    fn target_id(&self) -> u32 {
        7
    }

    fn base(&self) -> u64 {
        0x1000
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, _offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        Ok(0)
    }

    fn write(&self, _offset: u64, _size: MemAccessSize, _value: u64) -> OmniResult<()> {
        Ok(())
    }
}

struct RamUnit {
    id: UnitId,
    ram: TestRam,
}

impl Unit for RamUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "test-ram"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(&self.ram)
    }
}

fn ram_class() -> ComponentClass {
    ComponentClass::builder("test-ram", ComponentCategory::Misc)
        .caps(UnitCaps::ADDRESSABLE)
        .default_execution(ExecutionBinding::Inherit)
        .unit_factory(|ctx| {
            Ok(Box::new(RamUnit {
                id: ctx.id.clone(),
                ram: TestRam { size: 0x102 },
            }))
        })
        .build()
        .expect("ram class")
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
        initial_power: Default::default(),
        wake: Vec::new(),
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
        profile: None,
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
fn scoped_registries_reject_other_domains_units() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_io_uart::uart_class().expect("UART class"))
        .expect("insert UART");
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let manifest = expanded(vec![
        root(
            vec![expanded_unit("root_uart", "rhetsim-io-uart", None)],
            ExecutionBinding::Inherit,
        ),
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

    let root_units = &platform.domains[0].units;
    let dpu0 = &platform.domains[1].units;
    assert!(root_units.get(&UnitId::new("root_uart")).is_some());
    assert!(dpu0.get(&UnitId::new("dpu0.uart0")).is_some());
    // A domain registry only resolves its own units; there is no direct
    // cross-domain handle.
    assert!(dpu0.get(&UnitId::new("dpu1.uart0")).is_none());
    assert!(dpu0.get(&UnitId::new("root_uart")).is_none());
    assert!(root_units.get(&UnitId::new("dpu0.uart0")).is_none());
}

#[test]
fn checker_rejects_out_of_bounds_access_through_a_domain_bus() {
    let text = r#"
schema_version = 2
name = "checker-isolation"

[[domains]]
id = "root"

[[domains.units]]
id = "ram0"
kind = "test-ram"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []

[[domains.buses.targets]]
unit = "ram0"
base = 0x1000
size = 0x102
"#;
    let loaded = load_document_from_str(text).expect("load checker manifest");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded manifest");
    };
    let mut catalog = ComponentCatalog::new();
    catalog.insert(ram_class()).expect("insert test-ram");
    let platform = Realizer::with_catalog(Arc::new(catalog))
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize checker platform");
    let bus = platform.domains[0]
        .buses
        .mem_buses
        .get("sys-bus")
        .expect("sys-bus");
    let checker = Arc::new(MemChecker::new(CheckerMode::Fail));
    bus.set_checker(checker.clone());

    // 0x1000..0x1102 is mapped; a 4-byte read at 0x1100 ends past the
    // target's declared size.
    bus.read(0x10fc, MemAccessSize::U32, 0)
        .expect("in-bounds read");
    let error = bus
        .read(0x1100, MemAccessSize::U32, 0)
        .expect_err("out-of-bounds read");
    assert!(error.to_string().contains("out_of_bounds"), "{error}");
    let violations = checker.violations();
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].rule, "out_of_bounds");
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
