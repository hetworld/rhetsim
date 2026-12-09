//! F1.5 — Channel boundary runtime integration tests.

use rhetsim_component::{ComponentCatalog, ComponentCategory, ComponentClass};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::IrqSink;
use rhetsim_core::mem::MemAccessSize;
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    load_document_from_str, BoundaryCapabilities, BoundaryKind, BoundarySideId, BoundaryState,
    ManifestDocument, Platform, Realizer,
};
use std::path::Path;
use std::sync::{Arc, Mutex};

const TWO_DOMAIN_CHANNEL: &str = r#"
schema_version = 2
name = "boundary-runtime"

[[domains]]
id = "root"

[[domains.units]]
id = "sink0"
kind = "test-sink-root"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "sink1"
kind = "test-sink-child"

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
view = "mbox0"
window_base = 0x10000000
irq = 1
irq_sink = "sink0"

[[boundaries.sides]]
domain = "dpu0"
view = "mbox0"
window_base = 0x0
irq = 2
irq_sink = "sink1"
"#;

const ROOT_WINDOW: u64 = 0x1000_0000;
const CHILD_WINDOW: u64 = 0x0;

const DECLARATIVE_CHANNEL: &str = r#"
schema_version = 2
name = "declarative-channel-runtime"

[[domains]]
id = "root"

[[domains.buses]]
kind = "mem"
id = "dram0"
initiators = []
targets = []

[[domains]]
id = "little"
parent = "root"
execution = "passive"

[[domains]]
id = "big"
parent = "root"
execution = "passive"

[[boundaries]]
id = "ipcm0"
kind = "channel"
declarative = true

[[boundaries.sides]]
domain = "little"

[[boundaries.sides]]
domain = "big"
"#;

fn realize_declarative_channel() -> Platform {
    let loaded = load_document_from_str(DECLARATIVE_CHANNEL).expect("load declarative fixture");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded manifest");
    };
    let catalog: ComponentCatalog = ComponentCatalog::new();
    Realizer::with_catalog(Arc::new(catalog))
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize declarative platform")
}

#[derive(Default)]
struct RecordingSink {
    raised: Mutex<Vec<u32>>,
    lowered: Mutex<Vec<u32>>,
}

impl IrqSink for RecordingSink {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        self.raised.lock().expect("raised").push(irq_num);
        Ok(())
    }

    fn lower(&self, irq_num: u32) -> OmniResult<()> {
        self.lowered.lock().expect("lowered").push(irq_num);
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        32
    }
}

struct SinkUnit {
    id: UnitId,
    sink: Arc<RecordingSink>,
}

impl Unit for SinkUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "test-sink"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::IRQ_SINK
    }

    fn as_irq_sink(&self) -> Option<Arc<dyn IrqSink>> {
        Some(self.sink.clone())
    }
}

fn sink_class(kind: &str, sink: Arc<RecordingSink>) -> ComponentClass {
    ComponentClass::builder(kind, ComponentCategory::Misc)
        .caps(UnitCaps::IRQ_SINK)
        .unit_factory(move |ctx| {
            Ok(Box::new(SinkUnit {
                id: ctx.id.clone(),
                sink: Arc::clone(&sink),
            }))
        })
        .build()
        .expect("sink class")
}

fn catalog_with(classes: Vec<ComponentClass>) -> ComponentCatalog {
    let mut catalog = ComponentCatalog::new();
    for class in classes {
        catalog.insert(class).expect("insert class");
    }
    catalog
}

fn realize() -> (
    Platform,
    rhetsim_manifest::ExpandedManifest,
    Realizer,
    Arc<RecordingSink>,
    Arc<RecordingSink>,
) {
    let loaded = load_document_from_str(TWO_DOMAIN_CHANNEL).expect("load fixture");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded manifest");
    };
    let root_sink = Arc::new(RecordingSink::default());
    let child_sink = Arc::new(RecordingSink::default());
    let catalog = catalog_with(vec![
        sink_class("test-sink-root", Arc::clone(&root_sink)),
        sink_class("test-sink-child", Arc::clone(&child_sink)),
    ]);
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    let platform = realizer
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize boundary platform");
    (platform, expanded, realizer, root_sink, child_sink)
}

fn bus<'a>(platform: &'a Platform, domain: &str, bus_id: &str) -> &'a MemBus {
    platform
        .domains
        .iter()
        .find(|entry| entry.path.as_str() == domain)
        .unwrap_or_else(|| panic!("missing domain {domain}"))
        .buses
        .mem_buses
        .get(bus_id)
        .unwrap_or_else(|| panic!("missing bus {bus_id}"))
}

#[test]
fn realizes_channel_boundary_and_metadata() {
    let (platform, _, _, _, _) = realize();
    assert_eq!(platform.boundaries().len(), 1);
    let boundary = platform.boundary("mbox0").expect("mbox0");
    assert_eq!(boundary.kind(), BoundaryKind::Channel);
    assert_eq!(boundary.state(), BoundaryState::Armed);
    let caps = boundary.capabilities();
    assert!(caps.contains(BoundaryCapabilities::ADDRESS_WINDOW));
    assert!(caps.contains(BoundaryCapabilities::IRQ_ROUTE));
    assert!(caps.contains(BoundaryCapabilities::SHARED_STATE));
    assert!(caps.contains(BoundaryCapabilities::SYNC));
    assert_eq!(boundary.sides()[0].domain.as_str(), "root");
    assert_eq!(boundary.sides()[0].view.as_str(), "mbox0");
    assert_eq!(boundary.sides()[0].window_base, ROOT_WINDOW);
    assert_eq!(boundary.sides()[1].domain.as_str(), "dpu0");
    assert_eq!(boundary.sides()[1].view.as_str(), "dpu0.mbox0");
    assert_eq!(boundary.sides()[1].window_base, CHILD_WINDOW);
    assert!(platform.boundary("missing").is_none());
}

#[test]
fn channel_window_routes_shared_state() {
    let (platform, _, _, _, _) = realize();
    let root = bus(&platform, "root", "sys-bus");
    let child = bus(&platform, "dpu0", "dpu-bus");

    root.write(ROOT_WINDOW, MemAccessSize::U32, 0x1234_5678, 0)
        .expect("root data write");
    assert_eq!(
        child
            .read(CHILD_WINDOW, MemAccessSize::U32, 0)
            .expect("child data read"),
        0x1234_5678
    );
    child
        .write(CHILD_WINDOW + 4, MemAccessSize::U32, 0xfeed, 0)
        .expect("child data write");
    assert_eq!(
        root.read(ROOT_WINDOW + 4, MemAccessSize::U32, 0)
            .expect("root data read"),
        0xfeed
    );
    assert_eq!(
        root.read(ROOT_WINDOW + 0x2C, MemAccessSize::U32, 0)
            .expect("channel id"),
        0x4348_4E4C
    );
}

#[test]
fn doorbell_raises_and_ack_lowers() {
    let (platform, _, _, _, child_sink) = realize();
    let root = bus(&platform, "root", "sys-bus");
    let child = bus(&platform, "dpu0", "dpu-bus");

    root.write(ROOT_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
        .expect("root doorbell");
    assert_eq!(*child_sink.raised.lock().expect("raised"), vec![2]);
    assert_eq!(
        child
            .read(CHILD_WINDOW + 0x20, MemAccessSize::U32, 0)
            .expect("child status"),
        1
    );
    child
        .write(CHILD_WINDOW + 0x28, MemAccessSize::U32, 1, 0)
        .expect("child ack");
    assert_eq!(*child_sink.lowered.lock().expect("lowered"), vec![2]);
    assert_eq!(
        child
            .read(CHILD_WINDOW + 0x20, MemAccessSize::U32, 0)
            .expect("child status"),
        0
    );
    root.write(ROOT_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
        .expect("root doorbell again");
    assert_eq!(*child_sink.raised.lock().expect("raised"), vec![2, 2]);
}

#[test]
fn bidirectional_irq_routes() {
    let (platform, _, _, root_sink, _) = realize();
    let root = bus(&platform, "root", "sys-bus");
    let child = bus(&platform, "dpu0", "dpu-bus");

    child
        .write(CHILD_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
        .expect("child doorbell");
    assert_eq!(*root_sink.raised.lock().expect("raised"), vec![1]);
    root.write(ROOT_WINDOW + 0x28, MemAccessSize::U32, 1, 0)
        .expect("root ack");
    assert_eq!(*root_sink.lowered.lock().expect("lowered"), vec![1]);
}

#[test]
fn reset_boundary_clears_state_and_lines() {
    let (mut platform, _, _, _, child_sink) = realize();
    {
        let root = bus(&platform, "root", "sys-bus");
        root.write(ROOT_WINDOW, MemAccessSize::U32, 0xdead_beef, 0)
            .expect("data");
        root.write(ROOT_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
            .expect("doorbell");
    }
    platform.reset_boundaries().expect("reset boundaries");
    let child = bus(&platform, "dpu0", "dpu-bus");
    assert_eq!(child_sink.lowered.lock().expect("lowered").as_slice(), &[2]);
    assert_eq!(
        child
            .read(CHILD_WINDOW, MemAccessSize::U32, 0)
            .expect("data"),
        0
    );
    assert_eq!(
        child
            .read(CHILD_WINDOW + 0x20, MemAccessSize::U32, 0)
            .expect("status"),
        0
    );
}

#[test]
fn reset_with_pending_irqs_on_both_sides_clears_state() {
    let (mut platform, _, _, root_sink, child_sink) = realize();
    {
        let root = bus(&platform, "root", "sys-bus");
        let child = bus(&platform, "dpu0", "dpu-bus");
        root.write(ROOT_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
            .expect("root doorbell");
        child
            .write(CHILD_WINDOW + 0x24, MemAccessSize::U32, 1, 0)
            .expect("child doorbell");
    }
    assert_eq!(*root_sink.raised.lock().expect("raised"), vec![1]);
    assert_eq!(*child_sink.raised.lock().expect("raised"), vec![2]);

    platform.reset_boundaries().expect("reset boundaries");
    assert_eq!(*root_sink.lowered.lock().expect("lowered"), vec![1]);
    assert_eq!(*child_sink.lowered.lock().expect("lowered"), vec![2]);
    let root = bus(&platform, "root", "sys-bus");
    let child = bus(&platform, "dpu0", "dpu-bus");
    for (bus, window) in [(root, ROOT_WINDOW), (child, CHILD_WINDOW)] {
        assert_eq!(bus.read(window, MemAccessSize::U32, 0).expect("data"), 0);
        assert_eq!(
            bus.read(window + 0x20, MemAccessSize::U32, 0)
                .expect("status"),
            0
        );
    }
}

#[test]
fn root_bus_cannot_reach_child_view() {
    let (platform, _, _, _, _) = realize();
    let root = bus(&platform, "root", "sys-bus");
    let error = root
        .read(CHILD_WINDOW, MemAccessSize::U32, 0)
        .expect_err("root must not map the child window");
    assert!(matches!(error, OmniError::AddressNotMapped(_)), "{error}");
}

#[test]
fn child_domain_boot_path_retains_boundaries_and_root_views() {
    let (_platform, expanded, realizer, _, _) = realize();
    let children = realizer
        .realize_child_domains(&expanded, Path::new(""))
        .expect("child-domain boot path realizes boundaries");

    assert_eq!(children.boundaries.len(), 1);
    assert_eq!(children.root_views.len(), 1);
    let root = &children.root_views[0];
    assert_eq!(root.side, BoundarySideId::A);
    assert_eq!(root.view_id.as_str(), "mbox0");
    assert_eq!(root.window_base, ROOT_WINDOW);
    assert_eq!(root.irq, Some(1));
    assert_eq!(
        root.irq_sink.as_ref().map(|sink| sink.as_str()),
        Some("sink0")
    );
    assert!(root.unit.is_some());

    let child = &children.domains[0];
    assert!(child.units.get(&UnitId::new("dpu0.mbox0")).is_some());
    let child_bus = child.buses.mem_buses.get("dpu-bus").expect("child bus");
    child_bus
        .write(CHILD_WINDOW, MemAccessSize::U32, 0x55aa, 0)
        .expect("child window write");
    assert_eq!(
        child_bus
            .read(CHILD_WINDOW, MemAccessSize::U32, 0)
            .expect("child window read"),
        0x55aa
    );
    assert_eq!(children.boundaries[0].state(), BoundaryState::Created);
    assert_eq!(
        children
            .power
            .state(&rhetsim_component::DomainPath::new("dpu0")),
        Some(rhetsim_manifest::DomainPowerState::On)
    );
}

#[test]
fn declarative_channel_realizes_sync_and_power_only() {
    let platform = realize_declarative_channel();
    assert_eq!(platform.boundaries().len(), 1);
    let boundary = platform.boundary("ipcm0").expect("ipcm0");
    assert_eq!(boundary.kind(), BoundaryKind::Channel);
    assert_eq!(boundary.state(), BoundaryState::Armed);
    let caps = boundary.capabilities();
    assert!(caps.contains(BoundaryCapabilities::SYNC));
    assert!(caps.contains(BoundaryCapabilities::POWER_CONTROL));
    assert!(!caps.contains(BoundaryCapabilities::ADDRESS_WINDOW));
    assert!(!caps.contains(BoundaryCapabilities::IRQ_ROUTE));
    assert!(!caps.contains(BoundaryCapabilities::SHARED_STATE));
    assert!(!caps.contains(BoundaryCapabilities::DMA_PORT));
    assert_eq!(boundary.sides()[0].domain.as_str(), "little");
    assert_eq!(boundary.sides()[1].domain.as_str(), "big");
    // No side views are installed for a declarative channel: the domains
    // realize as empty passive scopes.
    for domain in ["little", "big"] {
        let entry = platform
            .domains
            .iter()
            .find(|entry| entry.path.as_str() == domain)
            .unwrap_or_else(|| panic!("missing domain {domain}"));
        assert!(entry.units.all_ids().is_empty());
    }
}
