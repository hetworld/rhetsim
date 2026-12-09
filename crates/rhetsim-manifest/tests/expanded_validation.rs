//! F1.1 — expanded manifest validation matrix.

use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, ExecutionBinding, ExecutionScopeKind,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    DomainDesc, ExpandedManifest, ExpandedUnit, Validator, EXPANDED_SCHEMA_VERSION,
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

fn dummy_class(kind: &str, caps: UnitCaps, singleton: bool) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(caps)
        .singleton(singleton)
        .unit_factory(move |ctx| {
            Ok(Box::new(DummyUnit {
                id: ctx.id.clone(),
                caps,
            }))
        })
        .build()
        .expect("dummy class")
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
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "validation".to_string(),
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

fn errors(manifest: &ExpandedManifest) -> String {
    Validator::new()
        .validate_expanded(manifest)
        .expect("validator")
        .errors
        .join("; ")
}

#[test]
fn rejects_wrong_schema_version() {
    let mut manifest = expanded(vec![root(Vec::new())]);
    manifest.schema_version = 1;
    assert!(errors(&manifest).contains("schema_version must be 2"));
}

#[test]
fn rejects_empty_domains() {
    assert!(errors(&expanded(Vec::new())).contains("no domains"));
}

#[test]
fn rejects_multiple_roots() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain("other", None, ExecutionBinding::Inherit, Vec::new()),
    ]);
    assert!(errors(&manifest).contains("multiple root domains"));
}

#[test]
fn rejects_non_root_root_id() {
    let manifest = expanded(vec![domain(
        "soc",
        None,
        ExecutionBinding::Inherit,
        Vec::new(),
    )]);
    assert!(errors(&manifest).contains("root domain id must be 'root'"));
}

#[test]
fn rejects_duplicate_domain_ids() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain("dpu", Some("root"), ExecutionBinding::Inherit, Vec::new()),
        domain("dpu", Some("root"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    assert!(errors(&manifest).contains("declared more than once"));
}

#[test]
fn rejects_dotted_domain_ids() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain(
            "dpu.soc",
            Some("root"),
            ExecutionBinding::Inherit,
            Vec::new(),
        ),
    ]);
    assert!(errors(&manifest).contains("single path segment"));
}

#[test]
fn rejects_unknown_parent() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain(
            "dpu",
            Some("missing"),
            ExecutionBinding::Inherit,
            Vec::new(),
        ),
    ]);
    assert!(errors(&manifest).contains("unknown parent"));
}

#[test]
fn rejects_self_parent() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain("dpu", Some("dpu"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    assert!(errors(&manifest).contains("must not be its own parent"));
}

#[test]
fn rejects_unreachable_domains() {
    let manifest = expanded(vec![
        root(Vec::new()),
        domain("a", Some("b"), ExecutionBinding::Inherit, Vec::new()),
        domain("b", Some("a"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    let errors = errors(&manifest);
    assert!(errors.contains("cycle or unreachable"), "{errors}");
}

#[test]
fn rejects_duplicate_unit_and_bus_ids() {
    let mut root_domain = root(vec![
        unit("uart0", "rhetsim-io-uart"),
        unit("uart0", "rhetsim-io-uart"),
    ]);
    root_domain.buses.push(rhetsim_manifest::BusDesc::Mem {
        id: "bus0".to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: Vec::new(),
    });
    root_domain.buses.push(rhetsim_manifest::BusDesc::Mem {
        id: "bus0".to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: Vec::new(),
    });
    let errors = errors(&expanded(vec![root_domain]));
    assert!(errors.contains("duplicate unit id"));
    assert!(errors.contains("duplicate bus id"));
}

#[test]
fn rejects_unknown_local_reference() {
    let mut root_domain = root(vec![unit("uart0", "rhetsim-io-uart")]);
    root_domain.buses.push(rhetsim_manifest::BusDesc::Mem {
        id: "bus0".to_string(),
        overlap: false,
        initiators: vec!["missing".to_string()],
        targets: Vec::new(),
    });
    let errors = errors(&expanded(vec![root_domain]));
    assert!(errors.contains("references unknown unit 'missing' in initiator"));
}

#[test]
fn rejects_cross_domain_reference() {
    let mut child = domain(
        "dpu0",
        Some("root"),
        ExecutionBinding::Inherit,
        vec![unit("uart0", "rhetsim-io-uart")],
    );
    child.buses.push(rhetsim_manifest::BusDesc::Mem {
        id: "bus0".to_string(),
        overlap: false,
        initiators: vec!["uart0".to_string()],
        targets: vec![rhetsim_manifest::MemTargetDesc {
            unit: "root0".to_string(),
            base: 0x1000,
            size: None,
            visible_to: None,
        }],
    });
    let manifest = expanded(vec![root(vec![unit("root0", "rhetsim-io-uart")]), child]);
    let errors = errors(&manifest);
    assert!(
        errors.contains("cross-domain references must go through a Boundary"),
        "{errors}"
    );
}

#[test]
fn same_local_ids_in_different_domains_are_allowed() {
    let manifest = expanded(vec![
        root(vec![unit("uart0", "rhetsim-io-uart")]),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![unit("uart0", "rhetsim-io-uart")],
        ),
    ]);
    assert!(errors(&manifest).is_empty());
}

#[test]
fn rejects_cross_domain_dependency() {
    let mut child_unit = unit("uart1", "rhetsim-io-uart");
    child_unit.depends_on.push("uart0".to_string());
    let manifest = expanded(vec![
        root(vec![unit("uart0", "rhetsim-io-uart")]),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![child_unit],
        ),
    ]);
    let errors = errors(&manifest);
    assert!(
        errors.contains("cross-domain references must go through a Boundary"),
        "{errors}"
    );
}

#[test]
fn signal_suffix_references_are_accepted() {
    let mut root_domain = root(vec![
        unit("uart0", "rhetsim-io-uart"),
        unit("plic0", "rhetsim-intc-plic"),
    ]);
    root_domain.buses.push(rhetsim_manifest::BusDesc::Irq {
        id: "irq0".to_string(),
        connections: vec![rhetsim_manifest::IrqConnectionDesc {
            from: "uart0.tx".to_string(),
            to: "plic0.irq".to_string(),
            port: None,
            irq: Some(10),
        }],
    });
    assert!(errors(&expanded(vec![root_domain])).is_empty());
}

#[derive(Debug, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
#[config(validate = "validate_strict_config")]
struct StrictConfig {
    limit: u32,
}

fn validate_strict_config(config: &StrictConfig) -> Result<(), String> {
    if config.limit == 0 {
        return Err("limit must be positive".to_string());
    }
    Ok(())
}

#[test]
fn catalog_typed_config_is_validated_before_realize() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(
            ComponentClass::builder("test-strict", ComponentCategory::Misc)
                .config::<StrictConfig>()
                .unit_factory(|ctx| {
                    Ok(Box::new(DummyUnit {
                        id: ctx.id.clone(),
                        caps: UnitCaps::empty(),
                    }))
                })
                .build()
                .expect("strict class"),
        )
        .expect("insert class");
    let mut dev = unit("dev0", "test-strict");
    dev.config = serde_json::json!({"limit": 0});
    let manifest = expanded(vec![root(vec![dev])]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&manifest, &catalog)
        .expect("validator");
    assert!(
        report
            .errors
            .join("; ")
            .contains("invalid config: limit must be positive"),
        "{:?}",
        report.errors
    );
}

#[test]
fn passive_domain_rejects_executable_units_with_catalog() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class("test-exec", UnitCaps::EXECUTABLE, false))
        .expect("insert class");
    let manifest = expanded(vec![domain(
        "root",
        None,
        ExecutionBinding::Passive,
        vec![unit("cpu0", "test-exec")],
    )]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&manifest, &catalog)
        .expect("validator");
    assert!(
        report
            .errors
            .join("; ")
            .contains("is Passive but contains executable unit"),
        "{:?}",
        report.errors
    );
}

#[test]
fn explicit_passive_unit_with_executable_class_is_rejected() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class("test-exec", UnitCaps::EXECUTABLE, false))
        .expect("insert class");
    let mut cpu = unit("cpu0", "test-exec");
    cpu.execution = Some(ExecutionBinding::Passive);
    let manifest = expanded(vec![root(vec![cpu])]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&manifest, &catalog)
        .expect("validator");
    assert!(
        report
            .errors
            .join("; ")
            .contains("execution binding is Passive"),
        "{:?}",
        report.errors
    );
}

#[test]
fn singleton_is_per_domain() {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(dummy_class("test-single", UnitCaps::ADDRESSABLE, true))
        .expect("insert class");
    let allowed = expanded(vec![
        root(vec![unit("one", "test-single")]),
        domain(
            "dpu0",
            Some("root"),
            ExecutionBinding::Inherit,
            vec![unit("one", "test-single")],
        ),
    ]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&allowed, &catalog)
        .expect("validator");
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    let rejected = expanded(vec![root(vec![
        unit("one", "test-single"),
        unit("two", "test-single"),
    ])]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&rejected, &catalog)
        .expect("validator");
    assert!(
        report.errors.join("; ").contains("singleton"),
        "{:?}",
        report.errors
    );
}

#[test]
fn domain_execution_inherits_through_parent_chain() {
    let manifest = expanded(vec![
        domain(
            "root",
            None,
            ExecutionBinding::Local(ExecutionScopeKind::HostDriven),
            Vec::new(),
        ),
        domain("dpu0", Some("root"), ExecutionBinding::Inherit, Vec::new()),
        domain("sub0", Some("dpu0"), ExecutionBinding::Inherit, Vec::new()),
    ]);
    let plans = manifest.domain_plan().expect("plan");
    assert_eq!(
        plans[1].execution,
        ExecutionBinding::Local(ExecutionScopeKind::HostDriven)
    );
    assert_eq!(
        plans[2].execution,
        ExecutionBinding::Local(ExecutionScopeKind::HostDriven)
    );
    assert_eq!(plans[2].path.as_str(), "dpu0.sub0");
    assert_eq!(
        plans[2].parent.as_ref().map(|path| path.as_str()),
        Some("dpu0")
    );
}

#[test]
fn all_reference_machines_expand_and_validate() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut checked = 0;
    for entry in walk_machines(&root) {
        let loaded = rhetsim_manifest::loader::load_document_from_file(&entry)
            .unwrap_or_else(|error| panic!("{}: {error}", entry.display()));
        let expanded = loaded
            .document
            .to_expanded()
            .unwrap_or_else(|error| panic!("{}: {error}", entry.display()));
        let report = Validator::new()
            .validate_expanded(&expanded)
            .unwrap_or_else(|error| panic!("{}: {error}", entry.display()));
        assert!(report.is_ok(), "{}: {:?}", entry.display(), report.errors);
        assert_eq!(expanded.domains.len(), 1);
        checked += 1;
    }
    assert!(checked > 0, "no reference machines found");
}

fn walk_machines(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let reference = root.join("platforms/reference");
    for entry in std::fs::read_dir(&reference).expect("reference dir") {
        let entry = entry.expect("dir entry");
        if !entry.file_type().expect("file type").is_dir() {
            continue;
        }
        for family in std::fs::read_dir(entry.path()).expect("family dir") {
            let family = family.expect("dir entry");
            if !family.file_type().expect("file type").is_dir() {
                continue;
            }
            let machine = family.path().join("machine.toml");
            if machine.is_file() {
                found.push(machine);
            }
        }
    }
    found
}
