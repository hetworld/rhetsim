//! Boot-side guest PowerControl service (F1.10).
//!
//! Drains Channel power requests at a deterministic safe point, authorizes
//! them through the platform PowerManager and applies the resulting
//! transition to the active child's dedicated scope and ChildMachine.

use crate::boot::child::ChildMachine;
use crate::ActiveChildSpec;
use rhetsim_component::{
    Boundary, BoundaryCapabilities, BoundaryPowerCompletion, BoundaryPowerRequest,
    BoundaryPowerResult, DomainPowerState, ExecutionScope, ExecutionScopeState, PowerAction,
    PowerManager, ScopeId,
};
use rhetsim_core::error::OmniError;
use rhetsim_manifest::power_runtime::{apply_scope_power, reset_boundaries_touching};
use std::path::Path;
use tracing::{info, warn};

/// Publish every boundary side's peer-domain state after a transition.
pub(crate) fn publish_power_states(boundaries: &mut [Box<dyn Boundary>], power: &PowerManager) {
    for boundary in boundaries {
        if !boundary
            .capabilities()
            .contains(BoundaryCapabilities::POWER_CONTROL)
        {
            continue;
        }
        let peers = {
            let sides = boundary.sides();
            [sides[0].domain.clone(), sides[1].domain.clone()]
        };
        for side in [
            rhetsim_component::BoundarySideId::A,
            rhetsim_component::BoundarySideId::B,
        ] {
            let peer = &peers[side.peer().index()];
            if let Some(state) = power.state(peer) {
                if let Err(error) = boundary.set_power_state(side, state) {
                    warn!(target: "boot", "cannot publish power state: {error}");
                }
            }
        }
    }
}

/// Whether a domain in `state` keeps a live child machine.
pub(crate) fn power_state_runs_child(state: DomainPowerState) -> bool {
    matches!(state, DomainPowerState::On | DomainPowerState::Suspended)
}

fn scope_state(scopes: &[ExecutionScope], id: ScopeId) -> Result<ExecutionScopeState, String> {
    scopes
        .iter()
        .find(|scope| scope.id() == id)
        .map(ExecutionScope::state)
        .ok_or_else(|| format!("execution scope {id} is missing"))
}

fn set_scope_state(
    scopes: &mut [ExecutionScope],
    id: ScopeId,
    action: PowerAction,
) -> Result<(), String> {
    apply_scope_power(scopes, id, action).map_err(|error| error.to_string())
}

/// Start/stop/pause one child scope according to its persisted power state.
pub(crate) fn prepare_child_scope(
    scope: &mut ExecutionScope,
    state: DomainPowerState,
    rebooting: bool,
) -> Result<(), String> {
    match state {
        DomainPowerState::On => {
            if rebooting {
                if scope.state() != ExecutionScopeState::Stopped {
                    scope.stop().map_err(|error| error.to_string())?;
                }
                scope.restart().map_err(|error| error.to_string())?;
            } else {
                match scope.state() {
                    ExecutionScopeState::Created => {
                        scope.start().map_err(|error| error.to_string())?;
                    }
                    ExecutionScopeState::Stopped => {
                        scope.restart().map_err(|error| error.to_string())?;
                    }
                    ExecutionScopeState::Paused => {
                        scope.resume().map_err(|error| error.to_string())?;
                    }
                    ExecutionScopeState::Running => {}
                }
            }
        }
        DomainPowerState::Suspended => {
            match scope.state() {
                ExecutionScopeState::Created => {
                    scope.start().map_err(|error| error.to_string())?;
                }
                ExecutionScopeState::Stopped => {
                    scope.restart().map_err(|error| error.to_string())?;
                }
                ExecutionScopeState::Running | ExecutionScopeState::Paused => {}
            }
            if scope.state() == ExecutionScopeState::Running {
                scope.pause().map_err(|error| error.to_string())?;
            }
        }
        DomainPowerState::Off
        | DomainPowerState::Error
        | DomainPowerState::Resetting
        | DomainPowerState::Transitioning => {
            if scope.state() != ExecutionScopeState::Stopped {
                scope.stop().map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(())
}

/// Build and load one active child machine.
pub(crate) fn build_child_machine(
    child: &ActiveChildSpec<'_>,
    manifest_dir: &Path,
    jit: bool,
) -> Result<ChildMachine, String> {
    let mut machine = ChildMachine::build(
        &child.view,
        &child.boot,
        &child.views,
        child.scope,
        manifest_dir,
        jit,
    )?;
    let entry = machine.boot(&child.assets)?;
    info!(
        target: "boot",
        "active child '{}' entry 0x{:08X} in scope {} ({}, dtb={})",
        child.path.as_str(),
        entry,
        child.scope,
        if child.assets.kernel.is_some() {
            "linux"
        } else {
            "bare-metal"
        },
        if child.assets.dtb_generated {
            "generated"
        } else if child.assets.dtb.is_empty() {
            "none"
        } else {
            "manifest"
        }
    );
    Ok(machine)
}

/// Prepare scopes and machines for one root boot according to power state.
pub(crate) fn prepare_boot_children(
    children: &[ActiveChildSpec<'_>],
    scopes: &mut [ExecutionScope],
    power: &PowerManager,
    manifest_dir: &Path,
    jit: bool,
    rebooting: bool,
) -> Result<Vec<Option<ChildMachine>>, String> {
    let mut machines = Vec::with_capacity(children.len());
    for child in children {
        let state = power.state(&child.path).unwrap_or(DomainPowerState::On);
        let scope = scopes
            .iter_mut()
            .find(|scope| scope.id() == child.scope)
            .ok_or_else(|| {
                format!(
                    "active child '{}' scope {} is missing",
                    child.path.as_str(),
                    child.scope
                )
            })?;
        prepare_child_scope(scope, state, rebooting)?;
        let machine = if power_state_runs_child(state) {
            Some(build_child_machine(child, manifest_dir, jit)?)
        } else {
            None
        };
        info!(
            target: "boot",
            "active child '{}' power={} scope={} machine={}",
            child.path.as_str(),
            state.name(),
            scope.state().name(),
            if machine.is_some() { "built" } else { "none" }
        );
        machines.push(machine);
    }
    Ok(machines)
}

fn map_power_error(error: &OmniError) -> BoundaryPowerResult {
    match error {
        OmniError::PermissionDenied(_) => BoundaryPowerResult::Denied,
        OmniError::Busy(_) => BoundaryPowerResult::Busy,
        OmniError::InvalidState(_) => BoundaryPowerResult::InvalidState,
        OmniError::NotSupported(_) => BoundaryPowerResult::NotSupported,
        OmniError::UnitNotFound(_) => BoundaryPowerResult::BadTarget,
        _ => BoundaryPowerResult::Error,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_target_action(
    boundaries: &mut [Box<dyn Boundary>],
    children: &[ActiveChildSpec<'_>],
    machines: &mut [Option<ChildMachine>],
    scopes: &mut [ExecutionScope],
    index: usize,
    action: PowerAction,
    manifest_dir: &Path,
    jit: bool,
) -> Result<(), String> {
    let child = &children[index];
    match action {
        PowerAction::Off => {
            set_scope_state(scopes, child.scope, PowerAction::Off)?;
            machines[index] = None;
        }
        PowerAction::On => {
            if scope_state(scopes, child.scope)? != ExecutionScopeState::Stopped {
                set_scope_state(scopes, child.scope, PowerAction::Off)?;
            }
            machines[index] = None;
            let machine = build_child_machine(child, manifest_dir, jit)?;
            machines[index] = Some(machine);
            if let Err(error) = set_scope_state(scopes, child.scope, PowerAction::On) {
                machines[index] = None;
                let _ = set_scope_state(scopes, child.scope, PowerAction::Off);
                return Err(error);
            }
        }
        PowerAction::Suspend => {
            if machines[index].is_none() {
                return Err(format!(
                    "child '{}' has no powered machine to suspend",
                    child.path.as_str()
                ));
            }
            set_scope_state(scopes, child.scope, PowerAction::Suspend)?;
        }
        PowerAction::Resume => {
            if machines[index].is_none() {
                return Err(format!(
                    "child '{}' has no powered machine to resume",
                    child.path.as_str()
                ));
            }
            set_scope_state(scopes, child.scope, PowerAction::Resume)?;
        }
        PowerAction::Reset => {
            reset_boundaries_touching(boundaries, &child.path)
                .map_err(|error| error.to_string())?;
            if scope_state(scopes, child.scope)? != ExecutionScopeState::Stopped {
                set_scope_state(scopes, child.scope, PowerAction::Off)?;
            }
            machines[index] = None;
            let machine = build_child_machine(child, manifest_dir, jit)?;
            machines[index] = Some(machine);
            if let Err(error) = set_scope_state(scopes, child.scope, PowerAction::On) {
                machines[index] = None;
                let _ = set_scope_state(scopes, child.scope, PowerAction::Off);
                return Err(error);
            }
        }
    }
    Ok(())
}

fn complete(
    boundaries: &mut [Box<dyn Boundary>],
    boundary_id: &rhetsim_component::BoundaryId,
    completion: BoundaryPowerCompletion,
) {
    let Some(boundary) = boundaries
        .iter_mut()
        .find(|boundary| boundary.id() == boundary_id)
    else {
        warn!(
            target: "boot",
            "power completion for unknown boundary '{}'",
            boundary_id
        );
        return;
    };
    if let Err(error) = boundary.complete_power_request(completion) {
        warn!(target: "boot", "cannot complete power request: {error}");
    }
}

#[allow(clippy::too_many_arguments)]
fn process_request(
    request: BoundaryPowerRequest,
    boundaries: &mut [Box<dyn Boundary>],
    power: &mut PowerManager,
    children: &[ActiveChildSpec<'_>],
    machines: &mut [Option<ChildMachine>],
    scopes: &mut [ExecutionScope],
    manifest_dir: &Path,
    jit: bool,
) {
    let Some(target) = boundaries
        .iter()
        .find(|boundary| boundary.id() == &request.boundary)
        .map(|boundary| boundary.sides()[request.side.peer().index()].domain.clone())
    else {
        warn!(
            target: "boot",
            "power request for unknown boundary '{}'",
            request.boundary
        );
        return;
    };
    info!(
        target: "boot",
        "power request boundary={} side={} target={} action={} seq={}",
        request.boundary,
        request.side.name(),
        target.as_str(),
        request.action.name(),
        request.sequence
    );

    let action_code = request.action.code();
    let Some(index) = children.iter().position(|child| child.path == target) else {
        complete(
            boundaries,
            &request.boundary,
            BoundaryPowerCompletion {
                side: request.side,
                action_code,
                sequence: request.sequence,
                result: BoundaryPowerResult::NotSupported,
            },
        );
        return;
    };

    if let Err(error) = power.authorize(&request.boundary, request.side, &target, request.action) {
        let result = map_power_error(&error);
        warn!(
            target: "boot",
            "power request denied: boundary={} side={} target={} action={}: {error}",
            request.boundary,
            request.side.name(),
            target.as_str(),
            request.action.name()
        );
        publish_power_states(boundaries, power);
        complete(
            boundaries,
            &request.boundary,
            BoundaryPowerCompletion {
                side: request.side,
                action_code,
                sequence: request.sequence,
                result,
            },
        );
        info!(
            target: "boot",
            "power complete boundary={} side={} target={} action={} seq={} result={} state={}",
            request.boundary,
            request.side.name(),
            target.as_str(),
            request.action.name(),
            request.sequence,
            result.name(),
            power
                .state(&target)
                .map(|state| state.name())
                .unwrap_or("-")
        );
        return;
    }

    let transition = match power.begin(&target, request.action) {
        Ok(transition) => transition,
        Err(error) => {
            let result = map_power_error(&error);
            warn!(
                target: "boot",
                "power transition rejected: target={} action={}: {error}",
                target.as_str(),
                request.action.name()
            );
            publish_power_states(boundaries, power);
            complete(
                boundaries,
                &request.boundary,
                BoundaryPowerCompletion {
                    side: request.side,
                    action_code,
                    sequence: request.sequence,
                    result,
                },
            );
            info!(
                target: "boot",
                "power complete boundary={} side={} target={} action={} seq={} result={} state={}",
                request.boundary,
                request.side.name(),
                target.as_str(),
                request.action.name(),
                request.sequence,
                result.name(),
                power
                    .state(&target)
                    .map(|state| state.name())
                    .unwrap_or("-")
            );
            return;
        }
    };

    let applied = apply_target_action(
        boundaries,
        children,
        machines,
        scopes,
        index,
        request.action,
        manifest_dir,
        jit,
    );
    let result = match &applied {
        Ok(()) => BoundaryPowerResult::Ok,
        Err(error) => {
            warn!(
                target: "boot",
                "power action failed: target={} action={}: {error}",
                target.as_str(),
                request.action.name()
            );
            BoundaryPowerResult::Error
        }
    };
    power.finish(&transition, applied.is_ok());
    publish_power_states(boundaries, power);
    let state = power.state(&target);
    complete(
        boundaries,
        &request.boundary,
        BoundaryPowerCompletion {
            side: request.side,
            action_code,
            sequence: request.sequence,
            result,
        },
    );
    info!(
        target: "boot",
        "power complete boundary={} side={} target={} action={} seq={} result={} state={}",
        request.boundary,
        request.side.name(),
        target.as_str(),
        request.action.name(),
        request.sequence,
        result.name(),
        state.map(|state| state.name()).unwrap_or("-")
    );
}

/// Drain and service all pending guest power requests once.
pub(crate) fn service_power_requests(
    boundaries: &mut [Box<dyn Boundary>],
    power: &mut PowerManager,
    children: &[ActiveChildSpec<'_>],
    machines: &mut [Option<ChildMachine>],
    scopes: &mut [ExecutionScope],
    manifest_dir: &Path,
    jit: bool,
) {
    let mut requests = Vec::new();
    for boundary in boundaries.iter_mut() {
        match boundary.take_power_requests() {
            Ok(mut drained) => requests.append(&mut drained),
            Err(error) => warn!(
                target: "boot",
                "cannot drain boundary '{}' power requests: {error}",
                boundary.id()
            ),
        }
    }
    for request in requests {
        process_request(
            request,
            boundaries,
            power,
            children,
            machines,
            scopes,
            manifest_dir,
            jit,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_component::{
        encode_power_status, BoundaryId, BoundaryPowerPhase, BoundaryPowerResult, BoundarySide,
        BoundarySideId, DomainPath, ExecutionScopeKind, PowerGrant, ScopeOrigin,
    };
    use rhetsim_core::mem::MemAccessSize;
    use rhetsim_core::unit::Unit;
    use rhetsim_manifest::loader::load_document_from_str;
    use rhetsim_manifest::{DomainView, ManifestDocument};
    use std::collections::BTreeSet;

    fn hello_program() -> Vec<u8> {
        let mut program: Vec<u32> = Vec::new();
        program.push(0x1000_05B7); // LUI a1, 0x10000000
        for &ch in b"Hello from RhetSim!\n" {
            program.push(((ch as u32) << 20) | 0x0000_0513);
            program.push(0x00A5_8023);
        }
        program.push(0x0000_0073);
        program.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn child_manifest() -> rhetsim_manifest::ExpandedManifest {
        let text = r#"
schema_version = 2
name = "boot-power"

[[domains]]
id = "root"

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "child.bin"
firmware_addr = 0x40000000

[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[domains.units.config]
base = 0x40000000
size_mb = 1

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"
[domains.units.config]
base = 0x44000000
num_harts = 1

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[domains.units.config]
base = 0x45000000
num_sources = 8
num_contexts = 2

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
[domains.units.config]
base = 0x10000000

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x40000000

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = ["cpu0"]
targets = [
  { unit = "dram0", base = 0x40000000, size = 1048576 },
  { unit = "clint0", base = 0x44000000, size = 65536 },
  { unit = "plic0", base = 0x45000000, size = 4194304 },
  { unit = "uart0", base = 0x10000000, size = 4096 },
]
"#;
        let loaded = load_document_from_str(text).expect("manifest");
        match loaded.document {
            ManifestDocument::Expanded(expanded) => expanded,
            ManifestDocument::Author(_) => panic!("expected expanded manifest"),
        }
    }

    fn boundary() -> (rhetsim_component::ChannelBoundary, [Box<dyn Unit>; 2]) {
        let build = rhetsim_component::ChannelBoundary::build(
            BoundaryId::new("mbox0"),
            [
                BoundarySide {
                    id: BoundarySideId::A,
                    domain: DomainPath::new("root"),
                    view: rhetsim_core::unit::UnitId::new("mbox0"),
                    window_base: 0x3000_0000,
                    window_size: 0x1000,
                    irq: None,
                    irq_sink: None,
                },
                BoundarySide {
                    id: BoundarySideId::B,
                    domain: DomainPath::new("dpu0"),
                    view: rhetsim_core::unit::UnitId::new("dpu0.mbox0"),
                    window_base: 0x4700_0000,
                    window_size: 0x1000,
                    irq: None,
                    irq_sink: None,
                },
            ],
        );
        (build.boundary, build.views)
    }

    fn manager(always_on: bool, actions: &[PowerAction]) -> PowerManager {
        PowerManager::new(
            vec![
                (DomainPath::new("root"), false),
                (DomainPath::new("dpu0"), always_on),
            ],
            vec![PowerGrant {
                boundary: BoundaryId::new("mbox0"),
                side: BoundarySideId::A,
                requester: DomainPath::new("root"),
                target: DomainPath::new("dpu0"),
                actions: actions.iter().copied().collect::<BTreeSet<_>>(),
            }],
        )
    }

    fn write_request(view: &dyn Unit, action: PowerAction, sequence: u8) {
        view.as_mem_target()
            .expect("addressable view")
            .write(
                rhetsim_component::CHANNEL_REG_POWER_REQ,
                MemAccessSize::U32,
                action.code() as u64 | ((sequence as u64) << 8),
            )
            .expect("write request");
    }

    fn read_status(view: &dyn Unit) -> u64 {
        view.as_mem_target()
            .expect("addressable view")
            .read(
                rhetsim_component::CHANNEL_REG_POWER_STATUS,
                MemAccessSize::U32,
            )
            .expect("read status")
    }

    fn expected(
        phase: BoundaryPowerPhase,
        result: BoundaryPowerResult,
        action: u8,
        sequence: u8,
    ) -> u64 {
        encode_power_status(phase, result, action, sequence) as u64
    }

    #[test]
    fn off_on_rebuilds_machine_and_reloads_firmware() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Off, PowerAction::On]);
        let mut machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                .expect("prepare");
        assert!(machines[0].is_some());
        let (channel, views) = boundary();
        let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

        write_request(views[0].as_ref(), PowerAction::Off, 2);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::Off));
        assert_eq!(scopes[0].state(), ExecutionScopeState::Stopped);
        assert!(machines[0].is_none());
        assert_eq!(
            read_status(views[0].as_ref()),
            expected(BoundaryPowerPhase::Done, BoundaryPowerResult::Ok, 1, 2)
        );

        write_request(views[0].as_ref(), PowerAction::On, 3);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::On));
        assert_eq!(scopes[0].state(), ExecutionScopeState::Running);
        let machine = machines[0].as_mut().expect("rebuilt machine");
        assert_eq!(machine.steps, 0);
        machine.exec(10_000).expect("exec");
        assert_eq!(machine.drain_uart(), b"Hello from RhetSim!\n");
        assert_eq!(
            read_status(views[0].as_ref()),
            expected(BoundaryPowerPhase::Done, BoundaryPowerResult::Ok, 0, 3)
        );
    }

    #[test]
    fn suspend_resume_retains_the_machine() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Suspend, PowerAction::Resume]);
        let mut machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                .expect("prepare");
        let (channel, views) = boundary();
        let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

        write_request(views[0].as_ref(), PowerAction::Suspend, 1);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::Suspended));
        assert_eq!(scopes[0].state(), ExecutionScopeState::Paused);
        let steps = machines[0].as_ref().expect("retained machine").steps;

        write_request(views[0].as_ref(), PowerAction::Resume, 2);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::On));
        assert_eq!(scopes[0].state(), ExecutionScopeState::Running);
        assert_eq!(machines[0].as_ref().expect("retained machine").steps, steps);
    }

    #[test]
    fn denied_and_always_on_leave_the_machine_alive() {
        for (manager_kind, action) in [
            ("denied", PowerAction::Off),
            ("always_on", PowerAction::Off),
        ] {
            let expanded = child_manifest();
            let path = DomainPath::new("dpu0");
            let view = DomainView::at(&expanded, &path).expect("view");
            let boot = view.boot().expect("boot").clone();
            let spec = ActiveChildSpec {
                path: path.clone(),
                view,
                boot,
                scope: 1,
                assets: crate::boot::child::ChildBootAssets::bare_metal(
                    hello_program(),
                    0x4000_0000,
                ),
                views: Vec::new(),
            };
            let children = [spec];
            let mut scopes = vec![ExecutionScope::new(
                1,
                ExecutionScopeKind::Deterministic,
                ScopeOrigin::Domain(path.clone()),
            )];
            let mut power = if manager_kind == "always_on" {
                manager(true, &[PowerAction::Off])
            } else {
                manager(false, &[PowerAction::On])
            };
            let mut machines =
                prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                    .expect("prepare");
            let (channel, views) = boundary();
            let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

            write_request(views[0].as_ref(), action, 2);
            service_power_requests(
                &mut boundaries,
                &mut power,
                &children,
                &mut machines,
                &mut scopes,
                Path::new("."),
                true,
            );
            assert_eq!(
                power.state(&path),
                Some(DomainPowerState::On),
                "{manager_kind}"
            );
            assert_eq!(
                scopes[0].state(),
                ExecutionScopeState::Running,
                "{manager_kind}"
            );
            assert!(machines[0].is_some(), "{manager_kind}");
            assert_eq!(
                read_status(views[0].as_ref()),
                expected(BoundaryPowerPhase::Done, BoundaryPowerResult::Denied, 1, 2),
                "{manager_kind}"
            );
        }
    }

    #[test]
    fn invalid_transition_reports_invalid_state() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Off]);
        let mut machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                .expect("prepare");
        let (channel, views) = boundary();
        let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

        write_request(views[0].as_ref(), PowerAction::Off, 1);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        write_request(views[0].as_ref(), PowerAction::Off, 2);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::Off));
        assert_eq!(
            read_status(views[0].as_ref()),
            expected(
                BoundaryPowerPhase::Done,
                BoundaryPowerResult::InvalidState,
                1,
                2
            )
        );
    }

    #[test]
    fn reset_clears_boundary_data_and_rebuilds() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Reset]);
        let mut machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                .expect("prepare");
        let (channel, views) = boundary();
        let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

        views[0]
            .as_mem_target()
            .expect("addressable")
            .write(0, MemAccessSize::U32, 0xCAFE_BABE)
            .expect("data");
        write_request(views[0].as_ref(), PowerAction::Reset, 5);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(power.state(&path), Some(DomainPowerState::On));
        assert!(machines[0].is_some());
        assert_eq!(machines[0].as_ref().expect("machine").steps, 0);
        assert_eq!(
            views[0]
                .as_mem_target()
                .expect("addressable")
                .read(0, MemAccessSize::U32)
                .expect("data"),
            0
        );
        assert_eq!(
            read_status(views[0].as_ref()),
            expected(BoundaryPowerPhase::Done, BoundaryPowerResult::Ok, 4, 5)
        );
    }

    #[test]
    fn child_side_cannot_power_off_root() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Off]);
        let mut machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
                .expect("prepare");
        let (channel, views) = boundary();
        let mut boundaries: Vec<Box<dyn Boundary>> = vec![Box::new(channel)];

        write_request(views[1].as_ref(), PowerAction::Off, 7);
        service_power_requests(
            &mut boundaries,
            &mut power,
            &children,
            &mut machines,
            &mut scopes,
            Path::new("."),
            true,
        );
        assert_eq!(
            power.state(&DomainPath::new("root")),
            Some(DomainPowerState::On)
        );
        assert_eq!(
            read_status(views[1].as_ref()),
            expected(
                BoundaryPowerPhase::Done,
                BoundaryPowerResult::NotSupported,
                1,
                7
            )
        );
    }

    #[test]
    fn prepare_boot_children_respects_off_and_suspended_states() {
        let expanded = child_manifest();
        let path = DomainPath::new("dpu0");
        let view = DomainView::at(&expanded, &path).expect("view");
        let boot = view.boot().expect("boot").clone();
        let spec = ActiveChildSpec {
            path: path.clone(),
            view,
            boot,
            scope: 1,
            assets: crate::boot::child::ChildBootAssets::bare_metal(hello_program(), 0x4000_0000),
            views: Vec::new(),
        };
        let children = [spec];
        let mut scopes = vec![ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(path.clone()),
        )];
        let mut power = manager(false, &[PowerAction::Off, PowerAction::Suspend]);

        prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, false)
            .expect("first boot");

        let transition = power.begin(&path, PowerAction::Off).expect("off");
        power.finish(&transition, true);
        let machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, true)
                .expect("off reboot");
        assert!(machines[0].is_none());
        assert_eq!(scopes[0].state(), ExecutionScopeState::Stopped);

        let transition = power.begin(&path, PowerAction::On).expect("on");
        power.finish(&transition, true);
        let transition = power.begin(&path, PowerAction::Suspend).expect("suspend");
        power.finish(&transition, true);
        let machines =
            prepare_boot_children(&children, &mut scopes, &power, Path::new("."), true, true)
                .expect("suspend reboot");
        assert!(machines[0].is_some());
        assert_eq!(scopes[0].state(), ExecutionScopeState::Paused);
    }
}
