//! F1.2 — domain-scoped view over an expanded manifest.

use rhetsim_component::{DomainPath, ExecutionBinding};
use rhetsim_manifest::{
    BusDesc, DomainDesc, DomainView, ExpandedManifest, ExpandedUnit, IrqConnectionDesc,
    MemTargetDesc,
};

fn unit(id: &str, kind: &str, config: serde_json::Value) -> ExpandedUnit {
    ExpandedUnit {
        id: id.to_string(),
        kind: kind.to_string(),
        backend: Default::default(),
        timing: Default::default(),
        fidelity: None,
        config,
        execution: None,
        depends_on: Vec::new(),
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
        execution: ExecutionBinding::Inherit,
        always_on: false,
        boot: None,
        units,
        buses,
        initial_power: Default::default(),
        wake: Vec::new(),
    }
}

fn expanded(domains: Vec<DomainDesc>) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: 2,
        name: "view-test".to_string(),
        boot: Default::default(),
        domains,
        boundaries: Vec::new(),
        power_grants: Vec::new(),
        profile: None,
    }
}

fn mem_bus(id: &str, unit: &str, base: u64, size: Option<u64>) -> BusDesc {
    BusDesc::Mem {
        id: id.to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: vec![MemTargetDesc {
            unit: unit.to_string(),
            base,
            size,
            visible_to: None,
        }],
    }
}

fn irq_bus(id: &str, connections: Vec<IrqConnectionDesc>) -> BusDesc {
    BusDesc::Irq {
        id: id.to_string(),
        connections,
    }
}

fn connection(from: &str, port: Option<&str>, irq: Option<u32>) -> IrqConnectionDesc {
    IrqConnectionDesc {
        from: from.to_string(),
        to: "plic0".to_string(),
        port: port.map(str::to_string),
        irq,
    }
}

#[test]
fn root_selects_root_plan_from_unordered_tree() {
    let manifest = expanded(vec![
        domain(
            "dpu0",
            Some("root"),
            vec![unit("uart1", "rhetsim-io-uart", serde_json::Value::Null)],
            Vec::new(),
        ),
        domain(
            "root",
            None,
            vec![unit("uart0", "rhetsim-io-uart", serde_json::Value::Null)],
            Vec::new(),
        ),
    ]);
    let view = DomainView::root(&manifest).expect("root view");
    assert_eq!(view.path().as_str(), "root");
    assert_eq!(view.name(), "view-test");
    assert_eq!(view.units().len(), 1);
    assert_eq!(view.units()[0].id, "uart0");
    assert!(view.boot().is_none());
}

#[test]
fn root_view_scopes_units_and_buses_to_root() {
    let manifest = expanded(vec![
        domain(
            "root",
            None,
            vec![unit(
                "uart0",
                "rhetsim-io-uart",
                serde_json::json!({"marker": 1}),
            )],
            vec![mem_bus("root-bus", "uart0", 0x1000, None)],
        ),
        domain(
            "dpu0",
            Some("root"),
            vec![unit(
                "uart0",
                "rhetsim-io-uart",
                serde_json::json!({"marker": 2}),
            )],
            vec![mem_bus("child-bus", "uart0", 0x2000, None)],
        ),
    ]);
    let view = DomainView::root(&manifest).expect("root view");
    assert_eq!(
        view.unit("uart0").expect("root uart0").config["marker"],
        serde_json::json!(1)
    );
    assert!(view.unit("child-only").is_none());
    assert_eq!(
        view.first_of_kind("rhetsim-io-uart").expect("uart").id,
        "uart0"
    );
    assert_eq!(view.units_of_kind("rhetsim-io-uart").count(), 1);
    assert_eq!(view.buses().len(), 1);
    assert_eq!(view.target_base("uart0"), Some(0x1000));
}

#[test]
fn to_manifest_projects_the_selected_domain() {
    let manifest = expanded(vec![domain(
        "root",
        None,
        vec![unit("uart0", "rhetsim-io-uart", serde_json::Value::Null)],
        vec![mem_bus("bus0", "uart0", 0x1000, None)],
    )]);
    let view = DomainView::root(&manifest).expect("root view");
    let flat = view.to_manifest();
    assert_eq!(flat.name, "view-test");
    assert_eq!(flat.units.len(), 1);
    assert_eq!(flat.units[0].id, "uart0");
    assert_eq!(flat.buses.len(), 1);
    assert!(flat.boot.firmware.is_none());
}

#[test]
fn bus_lookups_keep_first_match_semantics() {
    let manifest = expanded(vec![domain(
        "root",
        None,
        vec![
            unit("uart0", "rhetsim-io-uart", serde_json::Value::Null),
            unit("mbox0", "rhetsim-io-mailbox", serde_json::Value::Null),
        ],
        vec![
            mem_bus("bus0", "uart0", 0x1000, None),
            mem_bus("bus1", "uart0", 0x2000, Some(0x2000)),
            irq_bus(
                "bus2",
                vec![
                    connection("uart0", None, None),
                    connection("uart0", None, Some(10)),
                    connection("mbox0", Some("irq0"), Some(109)),
                    connection("mbox0", Some("irq1"), Some(110)),
                ],
            ),
        ],
    )]);
    let view = DomainView::root(&manifest).expect("root view");
    assert_eq!(view.target_base("uart0"), Some(0x1000));
    // First matching connection with irq = None shadows later connections.
    assert_eq!(view.irq_number("uart0"), None);
    assert_eq!(view.irq_number_for_port("mbox0", "irq1"), Some(110));
    assert_eq!(view.irq_number_for_port("mbox0", "missing"), None);
    assert!(view.targets_overlap(0x1800, 0x100));
    assert!(!view.targets_overlap(0x5000, 0x100));
    assert!(view.targets_overlap(0x1800, 0x1000));
}

#[test]
fn unit_config_u64_defaults_for_missing_unit_or_key() {
    let manifest = expanded(vec![domain(
        "root",
        None,
        vec![unit(
            "uart0",
            "rhetsim-io-uart",
            serde_json::json!({"reg_shift": 2}),
        )],
        Vec::new(),
    )]);
    let view = DomainView::root(&manifest).expect("root view");
    assert_eq!(view.unit_config_u64("uart0", "reg_shift", 0), 2);
    assert_eq!(view.unit_config_u64("uart0", "missing", 7), 7);
    assert_eq!(view.unit_config_u64("missing", "reg_shift", 3), 3);
    assert_eq!(view.unit_config_u64("uart0", "reg_shift", 0), 2);
}

#[test]
fn root_view_rejects_manifest_without_root() {
    let empty = expanded(Vec::new());
    let error = DomainView::root(&empty).expect_err("empty domains");
    assert!(error.to_string().contains("no domains"));

    let orphan = expanded(vec![domain("dpu0", Some("root"), Vec::new(), Vec::new())]);
    let error = DomainView::root(&orphan).expect_err("missing root");
    assert!(error.to_string().contains("no root domain"));
}

#[test]
fn at_selects_child_domain() {
    let manifest = expanded(vec![
        domain(
            "root",
            None,
            vec![unit(
                "uart0",
                "rhetsim-io-uart",
                serde_json::json!({"marker": 1}),
            )],
            vec![mem_bus("root-bus", "uart0", 0x1000, None)],
        ),
        domain(
            "dpu0",
            Some("root"),
            vec![unit(
                "uart0",
                "rhetsim-io-uart",
                serde_json::json!({"marker": 2}),
            )],
            vec![mem_bus("child-bus", "uart0", 0x2000, None)],
        ),
    ]);
    let view = DomainView::at(&manifest, &DomainPath::new("dpu0")).expect("child view");
    assert_eq!(view.path().as_str(), "dpu0");
    assert_eq!(
        view.unit("uart0").expect("child uart0").config["marker"],
        serde_json::json!(2)
    );
    assert_eq!(view.buses().len(), 1);
    assert_eq!(view.target_base("uart0"), Some(0x2000));
    assert_eq!(view.name(), "view-test");
}

#[test]
fn at_selects_nested_domain() {
    let manifest = expanded(vec![
        domain("root", None, Vec::new(), Vec::new()),
        domain(
            "dpu0",
            Some("root"),
            vec![unit("uart0", "rhetsim-io-uart", serde_json::Value::Null)],
            Vec::new(),
        ),
        domain(
            "sub0",
            Some("dpu0"),
            vec![unit("uart1", "rhetsim-io-uart", serde_json::Value::Null)],
            Vec::new(),
        ),
    ]);
    let view = DomainView::at(&manifest, &DomainPath::new("dpu0.sub0")).expect("nested view");
    assert_eq!(view.path().as_str(), "dpu0.sub0");
    assert_eq!(view.units()[0].id, "uart1");
}

#[test]
fn at_rejects_unknown_domain() {
    let manifest = expanded(vec![domain("root", None, Vec::new(), Vec::new())]);
    let error = DomainView::at(&manifest, &DomainPath::new("missing")).expect_err("unknown domain");
    assert!(error.to_string().contains("has no domain 'missing'"));
}

#[test]
fn at_root_matches_root_view() {
    let manifest = expanded(vec![
        domain("root", None, Vec::new(), Vec::new()),
        domain("dpu0", Some("root"), Vec::new(), Vec::new()),
    ]);
    let selected = DomainView::at(&manifest, &DomainPath::root()).expect("root by path");
    let root = DomainView::root(&manifest).expect("root view");
    assert_eq!(selected.path(), root.path());
    assert_eq!(selected.units().len(), root.units().len());
}
