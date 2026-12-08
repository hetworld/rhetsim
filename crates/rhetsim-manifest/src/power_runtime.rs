//! Reusable power application helpers (F1.10).
//!
//! The generic `Platform` and the Linux boot coordinator share the same
//! scope/boundary transition semantics; only the domain runtime differs.

use rhetsim_component::{
    Boundary, BoundaryState, DomainPath, ExecutionScope, ExecutionScopeState, PowerAction, ScopeId,
};
use rhetsim_core::error::{OmniError, OmniResult};

/// Apply one power action to an execution scope.
pub fn apply_scope_power(
    scopes: &mut [ExecutionScope],
    id: ScopeId,
    action: PowerAction,
) -> OmniResult<()> {
    let scope = scopes
        .iter_mut()
        .find(|scope| scope.id() == id)
        .ok_or_else(|| OmniError::UnitNotFound(format!("scope {id}")))?;
    let state = scope.state();
    match action {
        PowerAction::Off => {
            if state != ExecutionScopeState::Stopped {
                scope.stop()?;
            }
        }
        PowerAction::On => match state {
            ExecutionScopeState::Stopped => scope.restart()?,
            ExecutionScopeState::Created => scope.start()?,
            ExecutionScopeState::Paused => scope.resume()?,
            ExecutionScopeState::Running => {}
        },
        PowerAction::Suspend => {
            if state == ExecutionScopeState::Running {
                scope.pause()?;
            }
        }
        PowerAction::Resume => {
            if state == ExecutionScopeState::Paused {
                scope.resume()?;
            }
        }
        PowerAction::Reset => {
            if state != ExecutionScopeState::Stopped {
                scope.stop()?;
            }
            scope.restart()?;
        }
    }
    Ok(())
}

/// Quiesce, reset and re-arm every boundary that has a side in `target`.
pub fn reset_boundaries_touching(
    boundaries: &mut [Box<dyn Boundary>],
    target: &DomainPath,
) -> OmniResult<()> {
    for boundary in boundaries {
        if !boundary.sides().iter().any(|side| &side.domain == target) {
            continue;
        }
        if boundary.state() == BoundaryState::Armed {
            boundary.quiesce()?;
        }
        boundary.reset()?;
        boundary.arm()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_component::{ExecutionScopeKind, ScopeOrigin};

    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            1,
            ExecutionScopeKind::Deterministic,
            ScopeOrigin::Domain(DomainPath::new("dpu0")),
        )
    }

    fn state(scopes: &[ExecutionScope]) -> ExecutionScopeState {
        scopes[0].state()
    }

    #[test]
    fn scope_power_actions_follow_the_contract_mapping() {
        let mut scopes = vec![scope()];
        apply_scope_power(&mut scopes, 1, PowerAction::On).expect("first start");
        assert_eq!(state(&scopes), ExecutionScopeState::Running);

        apply_scope_power(&mut scopes, 1, PowerAction::Suspend).expect("suspend");
        assert_eq!(state(&scopes), ExecutionScopeState::Paused);
        apply_scope_power(&mut scopes, 1, PowerAction::Resume).expect("resume");
        assert_eq!(state(&scopes), ExecutionScopeState::Running);

        apply_scope_power(&mut scopes, 1, PowerAction::Off).expect("off");
        assert_eq!(state(&scopes), ExecutionScopeState::Stopped);
        apply_scope_power(&mut scopes, 1, PowerAction::On).expect("on");
        assert_eq!(state(&scopes), ExecutionScopeState::Running);

        apply_scope_power(&mut scopes, 1, PowerAction::Reset).expect("reset");
        assert_eq!(state(&scopes), ExecutionScopeState::Running);
    }
}
