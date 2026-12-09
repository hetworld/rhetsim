//! F1.6 — power grant declaration and validation tests.

use rhetsim_component::{BoundaryKind, BoundarySideId, ExecutionBinding, PowerAction};
use rhetsim_manifest::{
    load_document_from_str, BoundaryDesc, BoundaryOwner, BoundarySideDesc, BoundarySync, BusDesc,
    DomainDesc, ExpandedManifest, PowerGrantDesc, Validator, DEFAULT_BOUNDARY_WINDOW_SIZE,
    EXPANDED_SCHEMA_VERSION,
};

fn mem_bus(id: &str) -> BusDesc {
    BusDesc::Mem {
        id: id.to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: Vec::new(),
    }
}

fn domain(id: &str, parent: Option<&str>, always_on: bool) -> DomainDesc {
    DomainDesc {
        id: id.to_string(),
        parent: parent.map(str::to_string),
        execution: ExecutionBinding::Inherit,
        always_on,
        boot: None,
        units: Vec::new(),
        buses: vec![mem_bus(&format!("{id}-bus"))],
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

fn boundary(id: &str) -> BoundaryDesc {
    BoundaryDesc {
        id: id.to_string(),
        kind: BoundaryKind::Channel,
        owner: BoundaryOwner::default(),
        sync: BoundarySync::default(),
        declarative: false,
        sides: vec![side("root", 0x1000_0000), side("dpu0", 0x0)],
        ..BoundaryDesc::default()
    }
}

fn grant(side: BoundarySideId, target: &str, actions: &[PowerAction]) -> PowerGrantDesc {
    PowerGrantDesc {
        boundary: "mbox0".to_string(),
        side,
        target: target.to_string(),
        actions: actions.to_vec(),
    }
}

fn expanded(
    domains: Vec<DomainDesc>,
    boundaries: Vec<BoundaryDesc>,
    power_grants: Vec<PowerGrantDesc>,
) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "power".to_string(),
        boot: Default::default(),
        domains,
        boundaries,
        power_grants,
        profile: None,
    }
}

fn two_domains(always_on: bool) -> Vec<DomainDesc> {
    vec![
        domain("root", None, false),
        domain("dpu0", Some("root"), always_on),
    ]
}

fn errors(manifest: &ExpandedManifest) -> String {
    Validator::new()
        .validate_expanded(manifest)
        .expect("validate expanded")
        .errors
        .join("; ")
}

#[test]
fn power_grants_and_always_on_roundtrip() {
    let text = r#"
schema_version = 2
name = "power-roundtrip"

[[domains]]
id = "root"

[[domains.buses]]
kind = "mem"
id = "root-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
always_on = true

[[domains.buses]]
kind = "mem"
id = "dpu0-bus"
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

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["on", "reset"]
"#;
    let loaded = load_document_from_str(text).expect("load power manifest");
    let expanded = loaded.document.to_expanded().expect("expanded");
    assert_eq!(expanded.power_grants.len(), 1);
    let grant = &expanded.power_grants[0];
    assert_eq!(grant.boundary, "mbox0");
    assert_eq!(grant.side, BoundarySideId::A);
    assert_eq!(grant.target, "dpu0");
    assert_eq!(grant.actions, vec![PowerAction::On, PowerAction::Reset]);
    assert!(expanded.domains[1].always_on);

    let serialized = expanded.to_toml().expect("serialize");
    let reloaded = load_document_from_str(&serialized).expect("reload");
    let reloaded = reloaded.document.to_expanded().expect("re-expanded");
    assert_eq!(reloaded.power_grants.len(), 1);
    assert!(reloaded.domains[1].always_on);

    let canonical = expanded.canonicalized().expect("canonicalize");
    assert_eq!(canonical.power_grants.len(), 1);
    assert!(canonical.domains[1].always_on);
}

#[test]
fn rejects_unknown_boundary_and_target() {
    let unknown_boundary = expanded(
        two_domains(false),
        vec![boundary("mbox0")],
        vec![PowerGrantDesc {
            boundary: "missing".to_string(),
            ..grant(BoundarySideId::A, "dpu0", &[PowerAction::Off])
        }],
    );
    assert!(errors(&unknown_boundary).contains("unknown boundary 'missing'"));

    let unknown_target = expanded(
        two_domains(false),
        vec![boundary("mbox0")],
        vec![grant(BoundarySideId::A, "missing", &[PowerAction::Off])],
    );
    assert!(errors(&unknown_target).contains("unknown target domain 'missing'"));
}

#[test]
fn rejects_empty_or_duplicate_actions() {
    let empty = expanded(
        two_domains(false),
        vec![boundary("mbox0")],
        vec![grant(BoundarySideId::A, "dpu0", &[])],
    );
    assert!(errors(&empty).contains("has no actions"));

    let duplicate = expanded(
        two_domains(false),
        vec![boundary("mbox0")],
        vec![grant(
            BoundarySideId::A,
            "dpu0",
            &[PowerAction::On, PowerAction::On],
        )],
    );
    assert!(errors(&duplicate).contains("more than once"));
}

#[test]
fn rejects_always_on_off_grant() {
    let manifest = expanded(
        two_domains(true),
        vec![boundary("mbox0")],
        vec![grant(BoundarySideId::A, "dpu0", &[PowerAction::Off])],
    );
    assert!(errors(&manifest).contains("always_on and cannot be granted 'off'"));
}

#[test]
fn rejects_power_grant_cycle() {
    let manifest = expanded(
        two_domains(false),
        vec![boundary("mbox0")],
        vec![
            grant(BoundarySideId::A, "dpu0", &[PowerAction::Off]),
            grant(BoundarySideId::B, "root", &[PowerAction::Off]),
        ],
    );
    assert!(errors(&manifest).contains("contains a cycle"));
}

#[test]
fn v1_power_grants_are_rejected_with_hint() {
    let text = r#"
name = "flat"

[[units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["off"]
"#;
    let error = load_document_from_str(text).expect_err("v1 power grants");
    assert!(error.to_string().contains("expanded v2"), "{error}");
}

#[test]
fn unknown_grant_side_is_rejected_at_parse_time() {
    let text = r#"
schema_version = 2
name = "bad-side"

[[domains]]
id = "root"

[[power_grants]]
boundary = "mbox0"
side = "c"
target = "root"
actions = ["off"]
"#;
    let error = load_document_from_str(text).expect_err("bad side");
    assert!(error.to_string().contains("unknown variant"), "{error}");
}
