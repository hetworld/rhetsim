//! F1.6 — platform PowerManager integration tests.

use rhetsim_component::{
    ComponentCatalog, ComponentCategory, ComponentClass, DomainPath, ExecutionScopeState,
    PowerAction,
};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniError;
use rhetsim_core::mem::MemAccessSize;
use rhetsim_core::unit::{RunGate, RunGatePhase, Unit, UnitCaps, UnitId};
use rhetsim_manifest::{
    load_document_from_str, BoundarySideId, BoundaryState, DomainPowerState, ManifestDocument,
    Platform, Realizer,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const ROOT_WINDOW: u64 = 0x1000_0000;

const POWER_RUNTIME: &str = r#"
schema_version = 2
name = "power-runtime"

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
execution = { local = "deterministic" }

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

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["off", "on", "reset"]
"#;

const POWER_ALWAYS_ON: &str = r#"
schema_version = 2
name = "power-always-on"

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
execution = { local = "deterministic" }
always_on = true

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

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["on", "reset"]
"#;

const POWER_SHARED_SCOPE: &str = r#"
schema_version = 2
name = "power-shared"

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

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["off", "on"]
"#;

const POWER_COMPONENT_SCOPE: &str = r#"
schema_version = 2
name = "power-component"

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
execution = { local = "deterministic" }

[[domains.units]]
id = "cpu0"
kind = "test-exec"
execution = { local = "deterministic" }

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

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["off", "on"]
"#;

struct DummyUnit {
    id: UnitId,
}

impl Unit for DummyUnit {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "test-exec"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }
}

fn executable_catalog() -> ComponentCatalog {
    let class = ComponentClass::builder("test-exec", ComponentCategory::Misc)
        .caps(UnitCaps::EXECUTABLE)
        .unit_factory(|ctx| Ok(Box::new(DummyUnit { id: ctx.id.clone() })))
        .build()
        .expect("test-exec class");
    let mut catalog = ComponentCatalog::new();
    catalog.insert(class).expect("insert class");
    catalog
}

fn realize(text: &str, catalog: ComponentCatalog) -> Platform {
    let loaded = load_document_from_str(text).expect("load fixture");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded manifest");
    };
    let realizer = Realizer::with_catalog(Arc::new(catalog));
    realizer
        .realize_expanded(&expanded, Path::new(""))
        .expect("realize power platform")
}

fn dpu() -> DomainPath {
    DomainPath::new("dpu0")
}

fn start_all_scopes(platform: &mut Platform) {
    let ids: Vec<_> = platform.scopes().iter().map(|scope| scope.id()).collect();
    for id in ids {
        platform.start_scope(id).expect("start scope");
    }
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
fn power_off_stops_scope_and_on_restarts() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let scope = platform.scope_for_domain(&dpu()).expect("child scope").id();
    assert!(platform.scope(scope).expect("scope").is_running());

    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Off)
        .expect("power off");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::Off));
    assert_eq!(
        platform.scope(scope).expect("scope").state(),
        rhetsim_component::ExecutionScopeState::Stopped
    );
    assert_eq!(
        platform.boundary("mbox0").expect("boundary").state(),
        BoundaryState::Armed
    );

    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::On)
        .expect("power on");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::On));
    assert!(platform.scope(scope).expect("scope").is_running());
}

#[test]
fn suspend_pauses_and_resume_runs() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let scope = platform.scope_for_domain(&dpu()).expect("scope").id();

    platform
        .set_power(&dpu(), PowerAction::Suspend)
        .expect("suspend");
    assert_eq!(
        platform.power_state(&dpu()),
        Some(DomainPowerState::Suspended)
    );
    assert_eq!(
        platform.scope(scope).expect("scope").state(),
        rhetsim_component::ExecutionScopeState::Paused
    );
    platform
        .set_power(&dpu(), PowerAction::Resume)
        .expect("resume");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::On));
    assert!(platform.scope(scope).expect("scope").is_running());
}

#[test]
fn unauthorized_power_request_is_denied() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let error =
        match platform.request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Suspend) {
            Ok(()) => panic!("suspend is not granted"),
            Err(error) => error,
        };
    assert!(matches!(error, OmniError::PermissionDenied(_)), "{error}");
    let error = match platform.request_power("mbox0", BoundarySideId::B, &dpu(), PowerAction::Off) {
        Ok(()) => panic!("side b is not granted"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::PermissionDenied(_)), "{error}");
}

#[test]
fn host_set_power_bypasses_grants() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let error =
        match platform.request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Suspend) {
            Ok(()) => panic!("suspend is not granted"),
            Err(error) => error,
        };
    assert!(matches!(error, OmniError::PermissionDenied(_)), "{error}");
    platform
        .set_power(&dpu(), PowerAction::Suspend)
        .expect("host suspend");
    assert_eq!(
        platform.power_state(&dpu()),
        Some(DomainPowerState::Suspended)
    );
}

#[test]
fn always_on_cannot_be_powered_off() {
    let mut platform = realize(POWER_ALWAYS_ON, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    assert!(platform.is_always_on(&dpu()));
    let error = match platform.set_power(&dpu(), PowerAction::Off) {
        Ok(()) => panic!("always_on off must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::PermissionDenied(_)), "{error}");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::On));
}

#[test]
fn reset_resets_boundary_and_restarts_scope() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let scope = platform.scope_for_domain(&dpu()).expect("scope").id();
    bus(&platform, "root", "root-bus")
        .write(ROOT_WINDOW, MemAccessSize::U32, 0xdead_beef, 0)
        .expect("write boundary data");

    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Reset)
        .expect("reset");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::On));
    assert!(platform.scope(scope).expect("scope").is_running());
    assert_eq!(
        bus(&platform, "dpu0", "dpu-bus")
            .read(0, MemAccessSize::U32, 0)
            .expect("read data"),
        0
    );
}

#[test]
fn invalid_power_state_is_rejected() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let error = match platform.set_power(&dpu(), PowerAction::On) {
        Ok(()) => panic!("on while on must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::InvalidState(_)), "{error}");
    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Off)
        .expect("off");
    let error = match platform.request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Off) {
        Ok(()) => panic!("off while off must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::InvalidState(_)), "{error}");
}

#[test]
fn begin_twice_reports_busy() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    let transition = platform
        .power
        .begin(&dpu(), PowerAction::Off)
        .expect("first begin");
    let error = match platform.power.begin(&dpu(), PowerAction::Off) {
        Ok(_) => panic!("second begin must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::Busy(_)), "{error}");
    platform.power.finish(&transition, true);
}

#[test]
fn power_updates_component_scopes() {
    let mut platform = realize(POWER_COMPONENT_SCOPE, executable_catalog());
    start_all_scopes(&mut platform);
    let scopes = platform.scopes_for_domain(&dpu());
    assert_eq!(scopes.len(), 2, "{scopes:?}");
    for scope in &scopes {
        assert!(platform.scope(*scope).expect("scope").is_running());
    }
    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Off)
        .expect("off");
    for scope in &scopes {
        assert_eq!(
            platform.scope(*scope).expect("scope").state(),
            rhetsim_component::ExecutionScopeState::Stopped
        );
    }
    platform
        .request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::On)
        .expect("on");
    for scope in &scopes {
        assert!(platform.scope(*scope).expect("scope").is_running());
    }
}

#[test]
fn child_domain_boot_returns_power_and_root_views() {
    let loaded = load_document_from_str(POWER_RUNTIME).expect("load fixture");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded manifest");
    };
    let realizer = Realizer::with_catalog(Arc::new(ComponentCatalog::new()));
    let children = realizer
        .realize_child_domains(&expanded, Path::new(""))
        .expect("realize child boot domains");
    assert_eq!(children.root_views.len(), 1);
    assert_eq!(children.boundaries.len(), 1);
    assert_eq!(children.boundaries[0].state(), BoundaryState::Created);
    assert_eq!(children.power.state(&dpu()), Some(DomainPowerState::On));
    assert_eq!(children.power.grants().len(), 1);
    assert!(children.domains[0]
        .units
        .get(&UnitId::new("dpu0.mbox0"))
        .is_some());
}

#[test]
fn shared_scope_power_transition_is_rejected() {
    let mut platform = realize(POWER_SHARED_SCOPE, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let error = match platform.request_power("mbox0", BoundarySideId::A, &dpu(), PowerAction::Off) {
        Ok(()) => panic!("shared scope must reject power transitions"),
        Err(error) => error,
    };
    assert!(matches!(error, OmniError::NotSupported(_)), "{error}");
    assert_eq!(platform.power_state(&dpu()), Some(DomainPowerState::On));
}

struct FakeGate {
    phase: Mutex<RunGatePhase>,
    epoch: AtomicU64,
}

impl FakeGate {
    fn new() -> Self {
        Self {
            phase: Mutex::new(RunGatePhase::Running),
            epoch: AtomicU64::new(0),
        }
    }
}

impl RunGate for FakeGate {
    fn phase(&self) -> RunGatePhase {
        *self.phase.lock().expect("gate phase")
    }

    fn suspend(&self) {
        *self.phase.lock().expect("gate phase") = RunGatePhase::Paused;
    }

    fn resume(&self) {
        *self.phase.lock().expect("gate phase") = RunGatePhase::Running;
    }

    fn quiesce(&self) {
        *self.phase.lock().expect("gate phase") = RunGatePhase::Quiesced;
    }

    fn request_reset(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn reset_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    fn exec_slices(&self) -> u64 {
        0
    }
}

#[test]
fn bound_run_gate_follows_domain_power_actions() {
    let mut platform = realize(POWER_RUNTIME, ComponentCatalog::new());
    start_all_scopes(&mut platform);
    let gate = Arc::new(FakeGate::new());
    platform.bind_domain_run_gate(dpu(), Arc::clone(&gate) as Arc<dyn RunGate>);

    platform
        .set_power(&dpu(), PowerAction::Suspend)
        .expect("suspend");
    assert_eq!(gate.phase(), RunGatePhase::Paused);
    assert_eq!(
        platform.scope_for_domain(&dpu()).map(|scope| scope.state()),
        Some(ExecutionScopeState::Paused)
    );

    platform
        .set_power(&dpu(), PowerAction::Resume)
        .expect("resume");
    assert_eq!(gate.phase(), RunGatePhase::Running);

    platform.set_power(&dpu(), PowerAction::Off).expect("off");
    assert_eq!(gate.phase(), RunGatePhase::Quiesced);
    assert_eq!(
        platform.scope_for_domain(&dpu()).map(|scope| scope.state()),
        Some(ExecutionScopeState::Stopped)
    );

    platform.set_power(&dpu(), PowerAction::On).expect("on");
    assert_eq!(gate.phase(), RunGatePhase::Running);

    let epoch = gate.reset_epoch();
    platform
        .set_power(&dpu(), PowerAction::Reset)
        .expect("reset");
    assert_eq!(gate.reset_epoch(), epoch + 1);
    assert_eq!(gate.phase(), RunGatePhase::Running);
}
