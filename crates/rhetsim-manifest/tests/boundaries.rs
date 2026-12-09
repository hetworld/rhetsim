//! F1.5 — boundary declaration and validation tests.

use rhetsim_component::{ComponentCatalog, ComponentCategory, ComponentClass, ExecutionBinding};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    load_document_from_str, BoundaryDesc, BoundaryKind, BoundaryOwner, BoundarySideDesc,
    BoundarySync, BusDesc, DomainDesc, ExpandedManifest, ExpandedUnit, Validator,
    DEFAULT_BOUNDARY_WINDOW_SIZE, EXPANDED_SCHEMA_VERSION,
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

fn dummy_class(kind: &str, caps: UnitCaps) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(caps)
        .default_execution(ExecutionBinding::Inherit)
        .unit_factory(move |ctx| {
            Ok(Box::new(DummyUnit {
                id: ctx.id.clone(),
                caps,
            }))
        })
        .build()
        .expect("dummy class")
}

fn catalog_with(classes: Vec<ComponentClass>) -> ComponentCatalog {
    let mut catalog = ComponentCatalog::new();
    for class in classes {
        catalog.insert(class).expect("insert class");
    }
    catalog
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

fn mem_bus(id: &str) -> BusDesc {
    BusDesc::Mem {
        id: id.to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: Vec::new(),
    }
}

fn domain(
    id: &str,
    parent: Option<&str>,
    units: Vec<ExpandedUnit>,
    buses: Vec<BusDesc>,
) -> DomainDesc {
    DomainDesc {
        id: id.to_string(),
        parent: parent.map(str::to_string),
        execution: if parent.is_none() {
            ExecutionBinding::Inherit
        } else {
            ExecutionBinding::Passive
        },
        always_on: false,
        boot: None,
        units,
        buses,
        initial_power: Default::default(),
        wake: Vec::new(),
    }
}

fn side(domain: &str, window_base: u64) -> BoundarySideDesc {
    BoundarySideDesc {
        domain: domain.to_string(),
        view: None,
        bus: None,
        window_base,
        window_size: DEFAULT_BOUNDARY_WINDOW_SIZE,
        irq: None,
        irq_sink: None,
    }
}

fn boundary(id: &str, sides: Vec<BoundarySideDesc>) -> BoundaryDesc {
    BoundaryDesc {
        id: id.to_string(),
        kind: BoundaryKind::Channel,
        owner: BoundaryOwner::default(),
        sync: BoundarySync::default(),
        declarative: false,
        sides,
        ..BoundaryDesc::default()
    }
}

fn expanded(domains: Vec<DomainDesc>, boundaries: Vec<BoundaryDesc>) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "boundaries".to_string(),
        boot: Default::default(),
        domains,
        boundaries,
        power_grants: Vec::new(),
        profile: None,
    }
}

fn two_domains() -> Vec<DomainDesc> {
    vec![
        domain("root", None, Vec::new(), vec![mem_bus("sys-bus")]),
        domain("dpu0", Some("root"), Vec::new(), vec![mem_bus("dpu-bus")]),
    ]
}

fn errors(manifest: &ExpandedManifest) -> String {
    Validator::new()
        .validate_expanded(manifest)
        .expect("validate expanded")
        .errors
        .join("; ")
}

fn pcie_side(domain: &str, view: &str) -> BoundarySideDesc {
    BoundarySideDesc {
        domain: domain.to_string(),
        view: Some(view.to_string()),
        bus: None,
        window_base: 0,
        window_size: 0,
        irq: None,
        irq_sink: None,
    }
}

fn pcie_manifest(owner: BoundaryOwner, sides: Vec<BoundarySideDesc>) -> ExpandedManifest {
    let domains = vec![
        domain("root", None, vec![unit("cpu0", "test-host")], Vec::new()),
        domain(
            "dpu0",
            Some("root"),
            vec![unit("soc0", "test-device")],
            Vec::new(),
        ),
    ];
    let boundary = BoundaryDesc {
        id: "dpu-pf".to_string(),
        kind: BoundaryKind::PcieFunction,
        owner,
        sync: BoundarySync::default(),
        declarative: false,
        sides,
        ..BoundaryDesc::default()
    };
    expanded(domains, vec![boundary])
}

#[test]
fn pcie_function_accepts_composite_owner_and_unit_anchors() {
    let manifest = pcie_manifest(
        BoundaryOwner::Composite,
        vec![pcie_side("root", "cpu0"), pcie_side("dpu0", "soc0")],
    );
    let errors = errors(&manifest);
    assert!(errors.is_empty(), "{errors}");
}

#[test]
fn pcie_function_requires_composite_owner() {
    let manifest = pcie_manifest(
        BoundaryOwner::Platform,
        vec![pcie_side("root", "cpu0"), pcie_side("dpu0", "soc0")],
    );
    let errors = errors(&manifest);
    assert!(errors.contains("requires owner = 'composite'"), "{errors}");
}

#[test]
fn pcie_function_requires_root_side_a() {
    let manifest = pcie_manifest(
        BoundaryOwner::Composite,
        vec![pcie_side("dpu0", "soc0"), pcie_side("root", "cpu0")],
    );
    let errors = errors(&manifest);
    assert!(
        errors.contains("side a must be the root host domain"),
        "{errors}"
    );
}

#[test]
fn pcie_function_rejects_bus_and_irq_fields() {
    let mut sides = vec![pcie_side("root", "cpu0"), pcie_side("dpu0", "soc0")];
    sides[0].irq = Some(1);
    sides[0].irq_sink = Some("cpu0".to_string());
    sides[1].bus = Some("dpu-bus".to_string());
    let manifest = pcie_manifest(BoundaryOwner::Composite, sides);
    let errors = errors(&manifest);
    assert!(
        errors.contains("sides do not take bus/irq/irq_sink"),
        "{errors}"
    );
}

#[test]
fn pcie_function_view_must_name_a_unit() {
    let manifest = pcie_manifest(
        BoundaryOwner::Composite,
        vec![pcie_side("root", "missing"), pcie_side("dpu0", "soc0")],
    );
    let errors = errors(&manifest);
    assert!(
        errors.contains("must name a unit in domain 'root'"),
        "{errors}"
    );
}

fn declarative_side(domain: &str) -> BoundarySideDesc {
    BoundarySideDesc {
        domain: domain.to_string(),
        view: None,
        bus: None,
        window_base: 0,
        window_size: 0,
        irq: None,
        irq_sink: None,
    }
}

fn declarative_channel(sides: Vec<BoundarySideDesc>) -> ExpandedManifest {
    let domains = vec![
        domain("root", None, Vec::new(), vec![mem_bus("dram0")]),
        domain("little", Some("root"), Vec::new(), Vec::new()),
        domain("big", Some("root"), Vec::new(), Vec::new()),
    ];
    let boundary = BoundaryDesc {
        id: "ipcm0".to_string(),
        kind: BoundaryKind::Channel,
        owner: BoundaryOwner::default(),
        sync: BoundarySync::default(),
        declarative: true,
        sides,
        ..BoundaryDesc::default()
    };
    expanded(domains, vec![boundary])
}

#[test]
fn declarative_channel_accepts_sibling_domains_without_windows() {
    let manifest = declarative_channel(vec![declarative_side("little"), declarative_side("big")]);
    let errors = errors(&manifest);
    assert!(errors.is_empty(), "{errors}");
}

#[test]
fn declarative_channel_rejects_bus_and_irq_fields() {
    let mut side_a = declarative_side("little");
    side_a.bus = Some("dram0".to_string());
    let mut side_b = declarative_side("big");
    side_b.irq = Some(109);
    side_b.irq_sink = Some("plic0".to_string());
    let manifest = declarative_channel(vec![side_a, side_b]);
    let errors = errors(&manifest);
    assert!(
        errors.contains("is declarative; sides do not take bus/irq/irq_sink"),
        "{errors}"
    );
}

#[test]
fn declarative_true_is_rejected_on_non_channel_boundaries() {
    let mut manifest = pcie_manifest(
        BoundaryOwner::Composite,
        vec![pcie_side("root", "cpu0"), pcie_side("dpu0", "soc0")],
    );
    manifest.boundaries[0].declarative = true;
    let errors = errors(&manifest);
    assert!(
        errors.contains("only channel boundaries support it"),
        "{errors}"
    );
}

#[test]
fn declarative_channel_roundtrips_through_toml() {
    let manifest = declarative_channel(vec![declarative_side("little"), declarative_side("big")]);
    let text = manifest.to_toml().expect("serialize");
    assert!(text.contains("declarative = true"), "{text}");
    let reloaded = load_document_from_str(&text).expect("reload");
    let reloaded = reloaded.document.to_expanded().expect("re-expand");
    assert!(reloaded.boundaries[0].declarative);
    assert_eq!(reloaded.boundaries[0].sides.len(), 2);
}

#[test]
fn boundary_defaults_and_roundtrip() {
    let text = r#"
schema_version = 2
name = "boundary-roundtrip"

[[domains]]
id = "root"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = []
targets = []

[[boundaries]]
id = "mbox0"
kind = "channel"

[[boundaries.sides]]
domain = "root"
window_base = 0x10000000

[[boundaries.sides]]
domain = "dpu0"
window_base = 0x0
"#;
    let loaded = load_document_from_str(text).expect("load v2 boundary");
    let expanded = loaded.document.to_expanded().expect("expanded");
    assert_eq!(expanded.boundaries.len(), 1);
    let boundary = &expanded.boundaries[0];
    assert_eq!(boundary.id, "mbox0");
    assert_eq!(boundary.kind, BoundaryKind::Channel);
    assert_eq!(boundary.owner, BoundaryOwner::Platform);
    assert_eq!(boundary.sync, BoundarySync::Synchronous);
    assert_eq!(boundary.sides.len(), 2);
    assert_eq!(boundary.sides[0].domain, "root");
    assert_eq!(boundary.sides[1].domain, "dpu0");
    assert_eq!(boundary.sides[0].window_size, 0x1000);
    assert_eq!(boundary.sides[0].view, None);
    assert_eq!(boundary.view_id(&boundary.sides[0]), "mbox0");

    let serialized = expanded.to_toml().expect("serialize");
    let reloaded = load_document_from_str(&serialized).expect("reload");
    let reloaded = reloaded.document.to_expanded().expect("re-expanded");
    assert_eq!(reloaded.boundaries.len(), 1);
    assert_eq!(reloaded.boundaries[0].sides.len(), 2);

    let canonical = expanded.canonicalized().expect("canonicalize");
    assert_eq!(canonical.boundaries.len(), 1);
}

#[test]
fn requires_exactly_two_distinct_domains() {
    let one_side = expanded(
        two_domains(),
        vec![boundary("mbox0", vec![side("root", 0x1000_0000)])],
    );
    assert!(errors(&one_side).contains("exactly two sides"));

    let same_domain = expanded(
        two_domains(),
        vec![boundary(
            "mbox0",
            vec![side("root", 0x1000_0000), side("root", 0x2000_0000)],
        )],
    );
    assert!(errors(&same_domain).contains("distinct domains"));
}

#[test]
fn rejects_unknown_domain_and_view_collision() {
    let unknown = expanded(
        two_domains(),
        vec![boundary(
            "mbox0",
            vec![side("root", 0x1000_0000), side("missing", 0x0)],
        )],
    );
    assert!(errors(&unknown).contains("unknown domain 'missing'"));

    let mut domains = two_domains();
    domains[0].units.push(unit("mbox0", "rhetsim-io-uart"));
    let collision = expanded(
        domains,
        vec![boundary(
            "mbox0",
            vec![side("root", 0x1000_0000), side("dpu0", 0x0)],
        )],
    );
    assert!(errors(&collision).contains("collides with a unit"));
}

#[test]
fn rejects_bus_ambiguity_and_unknown_bus() {
    let mut domains = two_domains();
    domains[0].buses.push(mem_bus("sys-bus-2"));
    let ambiguous = expanded(
        domains,
        vec![boundary(
            "mbox0",
            vec![side("root", 0x1000_0000), side("dpu0", 0x0)],
        )],
    );
    assert!(errors(&ambiguous).contains("multiple memory buses"));

    let mut side_a = side("root", 0x1000_0000);
    side_a.bus = Some("missing-bus".to_string());
    let unknown_bus = expanded(
        two_domains(),
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    assert!(errors(&unknown_bus).contains("is not a memory bus"));
}

#[test]
fn rejects_window_size_and_alignment_errors() {
    let mut side_a = side("root", 0x1000_0001);
    side_a.window_size = 0x20;
    let manifest = expanded(
        two_domains(),
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    let text = errors(&manifest);
    assert!(text.contains("smaller than the minimum"), "{text}");
    assert!(text.contains("4-byte aligned"), "{text}");
}

#[test]
fn rejects_window_overlap_with_manifest_target() {
    let mut domains = two_domains();
    domains[0].units.push(unit("uart0", "rhetsim-io-uart"));
    domains[0].buses[0] = BusDesc::Mem {
        id: "sys-bus".to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: vec![rhetsim_manifest::MemTargetDesc {
            unit: "uart0".to_string(),
            base: 0x1000_0000,
            size: Some(0x1000),
            visible_to: None,
        }],
    };
    let manifest = expanded(
        domains,
        vec![boundary(
            "mbox0",
            vec![side("root", 0x1000_0000), side("dpu0", 0x0)],
        )],
    );
    assert!(errors(&manifest).contains("overlaps 'uart0'"));
}

#[test]
fn rejects_irq_without_a_sink_and_sink_without_irq() {
    let mut side_a = side("root", 0x1000_0000);
    side_a.irq = Some(1);
    let manifest = expanded(
        two_domains(),
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    assert!(errors(&manifest).contains("`irq` requires `irq_sink`"));

    let mut side_a = side("root", 0x1000_0000);
    side_a.irq_sink = Some("plic0".to_string());
    let manifest = expanded(
        two_domains(),
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    assert!(errors(&manifest).contains("`irq_sink` requires `irq`"));
}

#[test]
fn rejects_non_synchronous_sync() {
    let mut desc = boundary("mbox0", vec![side("root", 0x1000_0000), side("dpu0", 0x0)]);
    desc.sync = BoundarySync::Event;
    let manifest = expanded(two_domains(), vec![desc]);
    assert!(errors(&manifest).contains("only synchronous boundaries"));
}

#[test]
fn irq_sink_must_declare_irq_sink_capability() {
    let mut domains = two_domains();
    domains[0].units.push(unit("plic0", "test-sink"));
    domains[0].units.push(unit("plain0", "test-plain"));
    let mut side_a = side("root", 0x1000_0000);
    side_a.irq = Some(1);
    side_a.irq_sink = Some("plic0".to_string());
    let manifest = expanded(
        domains,
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    let catalog = catalog_with(vec![
        dummy_class("test-sink", UnitCaps::IRQ_SINK),
        dummy_class("test-plain", UnitCaps::empty()),
    ]);
    let report = Validator::new()
        .validate_expanded_with_catalog(&manifest, &catalog)
        .expect("validate");
    assert!(report.is_ok(), "{:?}", report.errors);

    let mut domains = two_domains();
    domains[0].units.push(unit("plain0", "test-plain"));
    let mut side_a = side("root", 0x1000_0000);
    side_a.irq = Some(1);
    side_a.irq_sink = Some("plain0".to_string());
    let manifest = expanded(
        domains,
        vec![boundary("mbox0", vec![side_a, side("dpu0", 0x0)])],
    );
    let report = Validator::new()
        .validate_expanded_with_catalog(&manifest, &catalog)
        .expect("validate");
    assert!(
        report
            .errors
            .join("; ")
            .contains("does not declare IRQ_SINK"),
        "{:?}",
        report.errors
    );
}

#[test]
fn v1_author_manifest_with_boundaries_is_rejected() {
    let text = r#"
name = "flat"

[[units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[boundaries]]
id = "mbox0"
kind = "channel"
"#;
    let error = load_document_from_str(text).expect_err("v1 boundaries");
    assert!(error.to_string().contains("expanded v2"), "{error}");
}
