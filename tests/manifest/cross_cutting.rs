//! A5 cross-cutting boundary validation tests.

use rhetsim_component::ExecutionBinding;
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::security::MemSecurity;
use rhetsim_manifest::{
    BoundaryDesc, BoundaryKind, BoundaryOwner, BoundarySideDesc, BoundarySideId, BoundarySync,
    BusDesc, DmaPortDesc, DomainDesc, ExpandedManifest, ExpandedUnit, FabricPortDesc,
    FabricRouteDesc, IrqDomainDesc, IrqRouteDesc, SecurityDomainDesc, StreamDesc,
    TranslationDomainDesc, TranslationMapDesc, Validator, EXPANDED_SCHEMA_VERSION,
};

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

fn domain(id: &str, parent: Option<&str>, units: Vec<ExpandedUnit>) -> DomainDesc {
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
        buses: Vec::new(),
        initial_power: Default::default(),
        wake: Vec::new(),
    }
}

fn side(domain: &str) -> BoundarySideDesc {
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

fn sides(a: &str, b: &str) -> Vec<BoundarySideDesc> {
    vec![side(a), side(b)]
}

fn boundary(id: &str, kind: BoundaryKind) -> BoundaryDesc {
    BoundaryDesc {
        id: id.to_string(),
        kind,
        owner: BoundaryOwner::default(),
        sync: BoundarySync::default(),
        declarative: false,
        sides: sides("root", "dev0"),
        ..BoundaryDesc::default()
    }
}

fn expanded(boundaries: Vec<BoundaryDesc>) -> ExpandedManifest {
    ExpandedManifest {
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "cross-cutting".to_string(),
        boot: Default::default(),
        domains: vec![
            domain("root", None, Vec::new()),
            domain("dev0", Some("root"), Vec::new()),
        ],
        boundaries,
        power_grants: Vec::new(),
        profile: None,
    }
}

fn errors(manifest: &ExpandedManifest) -> String {
    Validator::new()
        .validate_expanded(manifest)
        .expect("validate expanded")
        .errors
        .join("; ")
}

#[test]
fn fabric_port_routes_validate() {
    let mut fabric = boundary("noc0", BoundaryKind::FabricPort);
    fabric.fabric = Some(FabricPortDesc {
        routes: vec![FabricRouteDesc {
            side: BoundarySideId::A,
            base: 0x1000,
            size: 0x1000,
            target_base: 0,
        }],
        qos: None,
    });
    assert_eq!(errors(&expanded(vec![fabric])), "");
}

#[test]
fn translation_domain_streams_and_mappings_validate() {
    let mut translation = boundary("smmu0", BoundaryKind::TranslationDomain);
    translation.translation = Some(TranslationDomainDesc {
        streams: vec![StreamDesc {
            id: 0x100,
            domain: Some("dev0".to_string()),
        }],
        mappings: vec![TranslationMapDesc {
            stream: 0x100,
            iova_start: 0x1000,
            iova_end: 0x2000,
            pa_start: 0x8000_0000,
            perms: Default::default(),
        }],
        default_domain: None,
        ats: true,
        pri: false,
    });
    assert_eq!(errors(&expanded(vec![translation])), "");

    let mut bad = boundary("smmu0", BoundaryKind::TranslationDomain);
    bad.translation = Some(TranslationDomainDesc {
        streams: Vec::new(),
        mappings: vec![TranslationMapDesc {
            stream: 0x100,
            iova_start: 0x1000,
            iova_end: 0x2000,
            pa_start: 0x8000_0000,
            perms: Default::default(),
        }],
        default_domain: None,
        ats: false,
        pri: false,
    });
    assert!(errors(&expanded(vec![bad])).contains("mapping stream"));
}

#[test]
fn irq_domain_routes_validate() {
    let mut irq = boundary("its0", BoundaryKind::IrqDomain);
    irq.irq_domain = Some(IrqDomainDesc {
        intid_base: 8192,
        vectors: 32,
        its: true,
        vgic: false,
        routes: vec![IrqRouteDesc {
            stream: 7,
            vector: 3,
            intid: 8195,
            irq_sink: None,
        }],
    });
    assert_eq!(errors(&expanded(vec![irq])), "");

    let mut bad = boundary("its0", BoundaryKind::IrqDomain);
    bad.irq_domain = Some(IrqDomainDesc {
        intid_base: 8192,
        vectors: 32,
        its: false,
        vgic: false,
        routes: vec![IrqRouteDesc {
            stream: 7,
            vector: 40,
            intid: 8195,
            irq_sink: None,
        }],
    });
    assert!(errors(&expanded(vec![bad])).contains("outside the declared range"));
}

#[test]
fn security_domain_requires_a_block() {
    let security = boundary("sec0", BoundaryKind::SecurityDomain);
    assert!(errors(&expanded(vec![security])).contains("requires a security block"));

    let mut security = boundary("sec0", BoundaryKind::SecurityDomain);
    security.security = Some(SecurityDomainDesc {
        worlds: [MemSecurity::Secure, MemSecurity::NonSecure],
    });
    assert_eq!(errors(&expanded(vec![security])), "");
}

#[test]
fn blocks_must_match_the_boundary_kind() {
    let mut channel = boundary("mbox0", BoundaryKind::Channel);
    channel.declarative = true;
    channel.fabric = Some(FabricPortDesc::default());
    assert!(errors(&expanded(vec![channel])).contains("not valid for kind 'channel'"));
}

#[test]
fn composite_owner_unit_must_parent_the_other_side() {
    let mut manifest = expanded(Vec::new());
    manifest.domains = vec![
        domain("root", None, vec![unit("accel0", "test-composite")]),
        domain("mid", Some("root"), Vec::new()),
        domain("leaf", Some("mid"), Vec::new()),
    ];
    let mut pcie = BoundaryDesc {
        id: "accel0.pf".to_string(),
        kind: BoundaryKind::PcieFunction,
        owner: BoundaryOwner::Composite,
        owner_unit: Some("accel0".to_string()),
        sync: BoundarySync::default(),
        declarative: false,
        sides: vec![
            BoundarySideDesc {
                domain: "root".to_string(),
                view: Some("accel0".to_string()),
                bus: None,
                window_base: 0,
                window_size: 0,
                irq: None,
                irq_sink: None,
            },
            BoundarySideDesc {
                domain: "leaf".to_string(),
                view: Some("npu0".to_string()),
                bus: None,
                window_base: 0,
                window_size: 0,
                irq: None,
                irq_sink: None,
            },
        ],
        ..BoundaryDesc::default()
    };
    manifest.domains[2].units.push(unit("npu0", "test-npu"));
    manifest.boundaries.push(pcie.clone());
    let text = errors(&manifest);
    assert!(text.contains("direct child"), "{text}");

    pcie.sides[1].domain = "mid".to_string();
    manifest.boundaries[0] = pcie;
    manifest.domains[1].units.push(unit("npu0", "test-npu"));
    manifest.domains[2].units.clear();
    assert_eq!(errors(&manifest), "");
}

#[test]
fn dma_ports_require_exactly_one_translation_mode() {
    let mut translation = boundary("smmu0", BoundaryKind::TranslationDomain);
    translation.translation = Some(TranslationDomainDesc {
        streams: vec![StreamDesc {
            id: 0x100,
            domain: None,
        }],
        mappings: Vec::new(),
        default_domain: None,
        ats: false,
        pri: false,
    });
    translation.dma_ports = vec![DmaPortDesc {
        id: "smmu0.dma0".to_string(),
        requester_side: BoundarySideId::B,
        target_side: BoundarySideId::A,
        stream_id: 0x100,
        target_bus: None,
        translation: None,
        identity: true,
    }];
    let mut manifest = expanded(vec![translation.clone()]);
    manifest.domains[0].buses.push(BusDesc::Mem {
        id: "sys".to_string(),
        overlap: false,
        initiators: Vec::new(),
        targets: Vec::new(),
    });
    assert_eq!(errors(&manifest), "");

    let mut bad = translation;
    bad.dma_ports[0].identity = false;
    manifest.boundaries[0] = bad;
    assert!(errors(&manifest).contains("exactly one"));
}
