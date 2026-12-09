//! A5.2 — boundary-owned DMA port integration tests.

use rhetsim_component::{
    ComponentCatalog, DmaDirection, DmaRequest, DmaStatus, DomainPath, ExecutionBinding,
};
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::TimingKind;
use rhetsim_core::security::SecurityWorld;
use rhetsim_manifest::{
    BoundaryDesc, BoundaryKind, BoundaryOwner, BoundarySideDesc, BoundarySideId, BoundarySync,
    BusDesc, DmaPortDesc, DomainDesc, ExpandedManifest, ExpandedUnit, IommuPermsDesc,
    MemTargetDesc, PcieFunctionDesc, Realizer, StreamDesc, TranslationDomainDesc,
    TranslationMapDesc, EXPANDED_SCHEMA_VERSION,
};
use std::sync::Arc;

fn unit(id: &str, kind: &str, config: serde_json::Value) -> ExpandedUnit {
    ExpandedUnit {
        id: id.to_string(),
        kind: kind.to_string(),
        backend: BackendKind::default(),
        timing: TimingKind::default(),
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

fn manifest() -> ExpandedManifest {
    let translation = BoundaryDesc {
        id: "smmu0".to_string(),
        kind: BoundaryKind::TranslationDomain,
        owner: BoundaryOwner::Platform,
        sync: BoundarySync::default(),
        declarative: false,
        sides: vec![side("root"), side("dev0")],
        dma_ports: vec![
            DmaPortDesc {
                id: "dev0.dma0".to_string(),
                requester_side: BoundarySideId::B,
                target_side: BoundarySideId::A,
                stream_id: 7,
                target_bus: Some("sys".to_string()),
                translation: Some("smmu0".to_string()),
                identity: false,
            },
            DmaPortDesc {
                id: "dev0.dma1".to_string(),
                requester_side: BoundarySideId::B,
                target_side: BoundarySideId::A,
                stream_id: 9,
                target_bus: Some("sys".to_string()),
                translation: None,
                identity: true,
            },
        ],
        translation: Some(TranslationDomainDesc {
            streams: vec![StreamDesc {
                id: 7,
                domain: Some("dev0".to_string()),
            }],
            mappings: vec![TranslationMapDesc {
                stream: 7,
                iova_start: 0x1000,
                iova_end: 0x2000,
                pa_start: 0x8000_0000,
                perms: IommuPermsDesc::Rw,
            }],
            default_domain: None,
            ats: false,
            pri: false,
        }),
        ..BoundaryDesc::default()
    };
    ExpandedManifest {
        schema_version: EXPANDED_SCHEMA_VERSION,
        name: "dma-port".to_string(),
        boot: Default::default(),
        domains: vec![
            domain(
                "root",
                None,
                vec![unit(
                    "dram0",
                    "rhetsim-mem-dram",
                    serde_json::json!({"size": 4096, "base": 0x8000_0000u64}),
                )],
                vec![BusDesc::Mem {
                    id: "sys".to_string(),
                    overlap: false,
                    initiators: Vec::new(),
                    targets: vec![MemTargetDesc {
                        unit: "dram0".to_string(),
                        base: 0x8000_0000,
                        size: None,
                        visible_to: None,
                    }],
                }],
            ),
            domain(
                "dev0",
                Some("root"),
                vec![unit(
                    "npu0",
                    "rhetsim-accel-npu",
                    serde_json::json!({
                        "base": 0x1000_1000u64,
                        "dma_port": "dev0.dma0",
                    }),
                )],
                Vec::new(),
            ),
        ],
        boundaries: vec![translation, pcie_function()],
        power_grants: Vec::new(),
        profile: None,
    }
}

fn pcie_function() -> BoundaryDesc {
    BoundaryDesc {
        id: "dev0.pf".to_string(),
        kind: BoundaryKind::PcieFunction,
        owner: BoundaryOwner::Composite,
        owner_unit: Some("dram0".to_string()),
        sync: BoundarySync::default(),
        declarative: false,
        sides: vec![
            BoundarySideDesc {
                domain: "root".to_string(),
                view: Some("dram0".to_string()),
                bus: None,
                window_base: 0,
                window_size: 0,
                irq: None,
                irq_sink: None,
            },
            BoundarySideDesc {
                domain: "dev0".to_string(),
                view: Some("npu0".to_string()),
                bus: None,
                window_base: 0,
                window_size: 0,
                irq: None,
                irq_sink: None,
            },
        ],
        pcie: Some(PcieFunctionDesc {
            translation: Some("smmu0".to_string()),
            irq_domain: None,
            stream_id: Some(7),
        }),
        ..BoundaryDesc::default()
    }
}

fn catalog() -> ComponentCatalog {
    let mut catalog = ComponentCatalog::new();
    catalog
        .insert(rhetsim_mem_dram::dram_class().expect("dram class"))
        .expect("insert dram");
    catalog
        .insert(rhetsim_accel_npu::npu_class().expect("npu class"))
        .expect("insert npu");
    catalog
}

fn platform() -> rhetsim_manifest::Platform {
    Realizer::with_catalog(Arc::new(catalog()))
        .realize_expanded(&manifest(), std::path::Path::new("."))
        .expect("realize platform")
}

#[test]
fn builds_ports_and_binds_the_target_bus() {
    let platform = platform();
    assert_eq!(platform.dma_ports.len(), 2);
    let port = platform
        .dma_ports
        .get("dev0.dma0")
        .expect("translated port");
    assert!(port.has_target());
    assert_eq!(port.requester().stream, 7);
    assert_eq!(port.requester().domain, DomainPath::new("dev0"));
    assert_eq!(port.requester().unit, None);
    let identity = platform.dma_ports.get("dev0.dma1").expect("identity port");
    assert!(identity.has_target());
    assert!(identity.translation().is_none());
}

#[test]
fn translated_and_identity_ports_reach_root_memory() {
    let platform = platform();
    let port = platform
        .dma_ports
        .get("dev0.dma0")
        .expect("translated port");
    let write = DmaRequest {
        iova: 0x1000,
        len: 4,
        direction: DmaDirection::Write,
        world: SecurityWorld::Normal,
        tag: 1,
    };
    let completion = port.write(&write, &[1, 2, 3, 4]);
    assert_eq!(completion.status, DmaStatus::Ok);
    assert_eq!(completion.pa, 0x8000_0000);
    assert_eq!(completion.tag, 1);

    let (completion, data) = port.read(&DmaRequest {
        iova: 0x1000,
        len: 4,
        direction: DmaDirection::Read,
        world: SecurityWorld::Normal,
        tag: 2,
    });
    assert_eq!(completion.status, DmaStatus::Ok);
    assert_eq!(data, vec![1, 2, 3, 4]);
    assert_eq!(port.stats().bytes, 8);

    let root = platform
        .domain(&DomainPath::new("root"))
        .expect("root domain");
    let bus = root.buses.mem_buses.get("sys").expect("root memory bus");
    assert_eq!(
        bus.read_bytes(0x8000_0000, 4, 7).expect("root read"),
        vec![1, 2, 3, 4]
    );

    let identity = platform.dma_ports.get("dev0.dma1").expect("identity port");
    let completion = identity.write(
        &DmaRequest {
            iova: 0x8000_0100,
            len: 4,
            direction: DmaDirection::Write,
            world: SecurityWorld::Normal,
            tag: 3,
        },
        &[9, 9, 9, 9],
    );
    assert_eq!(completion.status, DmaStatus::Ok);
    assert_eq!(completion.pa, 0x8000_0100);
    assert_eq!(
        bus.read_bytes(0x8000_0100, 4, 9).expect("identity read"),
        vec![9, 9, 9, 9]
    );
}

#[test]
fn unmapped_iova_reports_a_translation_fault() {
    let platform = platform();
    let port = platform
        .dma_ports
        .get("dev0.dma0")
        .expect("translated port");
    let (completion, _) = port.read(&DmaRequest {
        iova: 0x3000,
        len: 4,
        direction: DmaDirection::Read,
        world: SecurityWorld::Normal,
        tag: 4,
    });
    assert_eq!(completion.status, DmaStatus::TranslationFault);
    assert_eq!(port.stats().faults, 1);
}

#[test]
fn pcie_function_reset_invalidates_the_shared_translation_stream() {
    let mut platform = platform();
    let boundary = platform
        .boundaries
        .iter_mut()
        .find(|boundary| boundary.id().as_str() == "dev0.pf")
        .expect("pcie_function boundary");
    boundary
        .reset_function(BoundarySideId::A)
        .expect("function reset");

    let port = platform
        .dma_ports
        .get("dev0.dma0")
        .expect("translated port");
    let (completion, _) = port.read(&DmaRequest {
        iova: 0x1000,
        len: 4,
        direction: DmaDirection::Read,
        world: SecurityWorld::Normal,
        tag: 5,
    });
    assert_eq!(completion.status, DmaStatus::TranslationFault);
    assert!(
        platform
            .dma_ports
            .get("dev0.dma1")
            .expect("identity port")
            .read(&DmaRequest {
                iova: 0x8000_0000,
                len: 4,
                direction: DmaDirection::Read,
                world: SecurityWorld::Normal,
                tag: 6,
            })
            .0
            .status
            == DmaStatus::Ok,
        "identity port is unaffected by the function reset"
    );
}
