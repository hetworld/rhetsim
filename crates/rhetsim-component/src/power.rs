//! Domain power state and authorization contracts.
//!
//! The platform owns one [`PowerManager`].  It is the only writer of domain
//! power state and enforces manifest-declared [`PowerGrant`]s.  Boundary
//! requests are represented by the boundary id and side; the platform applies
//! the resulting [`PowerTransition`] to execution scopes.

use crate::boundary::{BoundaryId, BoundarySideId};
use crate::registry::DomainPath;
use rhetsim_core::error::{OmniError, OmniResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Domain power state (contract §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainPowerState {
    /// No power; no scope activity.
    Off,
    /// Powered; the scope is Running.
    #[default]
    On,
    /// State retained; the scope is Paused.
    Suspended,
    /// Resetting; the scope is Stopped.
    Resetting,
    /// A transition is in progress.
    Transitioning,
    /// Power error; the PowerManager decides how to recover.
    Error,
}

impl DomainPowerState {
    /// Stable lower-case name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Suspended => "suspended",
            Self::Resetting => "resetting",
            Self::Transitioning => "transitioning",
            Self::Error => "error",
        }
    }

    /// Stable 3-bit code used by the guest power-state register.
    pub const fn code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::On => 1,
            Self::Suspended => 2,
            Self::Resetting => 3,
            Self::Transitioning => 4,
            Self::Error => 5,
        }
    }
}

/// Power action requested by a boundary or the host platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// Power on.
    On,
    /// Power off.
    Off,
    /// Suspend execution and retain state.
    Suspend,
    /// Resume from suspend.
    Resume,
    /// Reset the domain and return to On.
    Reset,
}

impl PowerAction {
    /// Stable lower-case name used by manifests, CLI and errors.
    pub fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Suspend => "suspend",
            Self::Resume => "resume",
            Self::Reset => "reset",
        }
    }

    /// Stable 3-bit code used by the guest power-request register.
    pub const fn code(self) -> u8 {
        match self {
            Self::On => 0,
            Self::Off => 1,
            Self::Suspend => 2,
            Self::Resume => 3,
            Self::Reset => 4,
        }
    }

    /// Decode a guest power-request action code.
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::On),
            1 => Some(Self::Off),
            2 => Some(Self::Suspend),
            3 => Some(Self::Resume),
            4 => Some(Self::Reset),
            _ => None,
        }
    }
}

/// Manifest authorization for one boundary side to act on one target domain.
#[derive(Debug, Clone)]
pub struct PowerGrant {
    /// Requesting boundary.
    pub boundary: BoundaryId,
    /// Requesting boundary side.
    pub side: BoundarySideId,
    /// Domain that hosts the requesting side view.
    pub requester: DomainPath,
    /// Target domain.
    pub target: DomainPath,
    /// Allowed actions.
    pub actions: BTreeSet<PowerAction>,
}

/// A validated transition returned by [`PowerManager::begin`].
#[derive(Debug, Clone)]
pub struct PowerTransition {
    /// Target domain.
    pub target: DomainPath,
    /// Requested action.
    pub action: PowerAction,
    /// State before the transition.
    pub from: DomainPowerState,
    /// Final state after a successful transition.
    pub to: DomainPowerState,
}

/// Platform-owned power state and authorization authority.
#[derive(Debug, Clone, Default)]
pub struct PowerManager {
    states: BTreeMap<DomainPath, DomainPowerState>,
    always_on: BTreeSet<DomainPath>,
    grants: Vec<PowerGrant>,
}

impl PowerManager {
    /// Create a manager with every domain initially On.
    pub fn new(
        domains: impl IntoIterator<Item = (DomainPath, bool)>,
        grants: Vec<PowerGrant>,
    ) -> Self {
        let mut states = BTreeMap::new();
        let mut always_on = BTreeSet::new();
        for (path, always) in domains {
            states.insert(path.clone(), DomainPowerState::On);
            if always {
                always_on.insert(path);
            }
        }
        Self {
            states,
            always_on,
            grants,
        }
    }

    /// Create a manager with explicit initial states.
    pub fn with_initial(
        domains: impl IntoIterator<Item = (DomainPath, bool, DomainPowerState)>,
        grants: Vec<PowerGrant>,
    ) -> Self {
        let mut states = BTreeMap::new();
        let mut always_on = BTreeSet::new();
        for (path, always, initial) in domains {
            states.insert(path.clone(), initial);
            if always {
                always_on.insert(path);
            }
        }
        Self {
            states,
            always_on,
            grants,
        }
    }

    /// Current power state of a domain.
    pub fn state(&self, domain: &DomainPath) -> Option<DomainPowerState> {
        self.states.get(domain).copied()
    }

    /// Whether the domain is declared always-on.
    pub fn is_always_on(&self, domain: &DomainPath) -> bool {
        self.always_on.contains(domain)
    }

    /// Declared grants.
    pub fn grants(&self) -> &[PowerGrant] {
        &self.grants
    }

    /// Check that a boundary side is authorized for `action` on `target`.
    pub fn authorize(
        &self,
        boundary: &BoundaryId,
        side: BoundarySideId,
        target: &DomainPath,
        action: PowerAction,
    ) -> OmniResult<()> {
        let allowed = self.grants.iter().any(|grant| {
            &grant.boundary == boundary
                && grant.side == side
                && &grant.target == target
                && grant.actions.contains(&action)
        });
        if allowed {
            Ok(())
        } else {
            Err(OmniError::PermissionDenied(format!(
                "power grant denied for boundary '{}' side {} -> '{}' action {}",
                boundary,
                side.name(),
                target.as_str(),
                action.name()
            )))
        }
    }

    /// Validate a transition and mark the target Transitioning.
    pub fn begin(
        &mut self,
        target: &DomainPath,
        action: PowerAction,
    ) -> OmniResult<PowerTransition> {
        let from = self
            .states
            .get(target)
            .copied()
            .ok_or_else(|| OmniError::UnitNotFound(format!("domain '{}'", target.as_str())))?;
        if from == DomainPowerState::Transitioning {
            return Err(OmniError::Busy(format!(
                "domain '{}' already has a power transition in progress",
                target.as_str()
            )));
        }
        if action == PowerAction::Off && self.always_on.contains(target) {
            return Err(OmniError::PermissionDenied(format!(
                "domain '{}' is always_on and cannot be powered off",
                target.as_str()
            )));
        }
        let allowed = match action {
            PowerAction::On => matches!(from, DomainPowerState::Off | DomainPowerState::Error),
            PowerAction::Off => {
                matches!(from, DomainPowerState::On | DomainPowerState::Suspended)
            }
            PowerAction::Suspend => from == DomainPowerState::On,
            PowerAction::Resume => from == DomainPowerState::Suspended,
            PowerAction::Reset => matches!(
                from,
                DomainPowerState::On | DomainPowerState::Suspended | DomainPowerState::Error
            ),
        };
        if !allowed {
            return Err(OmniError::InvalidState(format!(
                "domain '{}': {} -> {}",
                target.as_str(),
                from.name(),
                action.name()
            )));
        }
        let to = match action {
            PowerAction::Off => DomainPowerState::Off,
            PowerAction::Suspend => DomainPowerState::Suspended,
            PowerAction::On | PowerAction::Resume | PowerAction::Reset => DomainPowerState::On,
        };
        self.states
            .insert(target.clone(), DomainPowerState::Transitioning);
        Ok(PowerTransition {
            target: target.clone(),
            action,
            from,
            to,
        })
    }

    /// Commit a transition; failures leave the domain in `Error`.
    pub fn finish(&mut self, transition: &PowerTransition, success: bool) {
        self.states.insert(
            transition.target.clone(),
            if success {
                transition.to
            } else {
                DomainPowerState::Error
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> DomainPath {
        DomainPath::root()
    }

    fn dpu() -> DomainPath {
        DomainPath::new("dpu0")
    }

    fn manager(always_on: bool) -> PowerManager {
        PowerManager::new(vec![(root(), false), (dpu(), always_on)], Vec::new())
    }

    fn grant(actions: &[PowerAction]) -> PowerGrant {
        PowerGrant {
            boundary: BoundaryId::new("mbox0"),
            side: BoundarySideId::A,
            requester: root(),
            target: dpu(),
            actions: actions.iter().copied().collect(),
        }
    }

    #[test]
    fn power_initial_states_are_on() {
        let power = manager(false);
        assert_eq!(power.state(&root()), Some(DomainPowerState::On));
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::On));
        assert!(!power.is_always_on(&dpu()));
    }

    #[test]
    fn power_grants_authorize_actions() {
        let power = PowerManager::new(
            vec![(root(), false), (dpu(), false)],
            vec![grant(&[PowerAction::Off, PowerAction::On])],
        );
        let boundary = BoundaryId::new("mbox0");
        power
            .authorize(&boundary, BoundarySideId::A, &dpu(), PowerAction::Off)
            .expect("granted off");
        power
            .authorize(&boundary, BoundarySideId::A, &dpu(), PowerAction::On)
            .expect("granted on");
        assert!(power
            .authorize(&boundary, BoundarySideId::A, &dpu(), PowerAction::Reset)
            .is_err());
        assert!(power
            .authorize(&boundary, BoundarySideId::B, &dpu(), PowerAction::Off)
            .is_err());
        assert!(power
            .authorize(
                &BoundaryId::new("other"),
                BoundarySideId::A,
                &dpu(),
                PowerAction::Off
            )
            .is_err());
    }

    #[test]
    fn always_on_off_is_denied() {
        let mut power = manager(true);
        let error = match power.begin(&dpu(), PowerAction::Off) {
            Ok(_) => panic!("always_on off must fail"),
            Err(error) => error,
        };
        assert!(matches!(error, OmniError::PermissionDenied(_)), "{error}");
    }

    #[test]
    fn invalid_power_transitions() {
        let mut power = manager(false);
        assert!(power.begin(&dpu(), PowerAction::Resume).is_err());
        assert!(power.begin(&dpu(), PowerAction::On).is_err());
        let suspend = power.begin(&dpu(), PowerAction::Suspend).expect("suspend");
        power.finish(&suspend, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::Suspended));
        assert!(power.begin(&dpu(), PowerAction::Suspend).is_err());
        let resume = power.begin(&dpu(), PowerAction::Resume).expect("resume");
        power.finish(&resume, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::On));
        let off = power.begin(&dpu(), PowerAction::Off).expect("off");
        power.finish(&off, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::Off));
        assert!(power.begin(&dpu(), PowerAction::Off).is_err());
        assert!(power.begin(&dpu(), PowerAction::Suspend).is_err());
        let on = power.begin(&dpu(), PowerAction::On).expect("on");
        power.finish(&on, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::On));
    }

    #[test]
    fn transitioning_returns_busy() {
        let mut power = manager(false);
        let transition = power.begin(&dpu(), PowerAction::Off).expect("first");
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::Transitioning));
        let error = match power.begin(&dpu(), PowerAction::Off) {
            Ok(_) => panic!("second begin must fail"),
            Err(error) => error,
        };
        assert!(matches!(error, OmniError::Busy(_)), "{error}");
        power.finish(&transition, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::Off));
    }

    #[test]
    fn suspend_resume_and_reset() {
        let mut power = manager(false);
        let suspend = power.begin(&dpu(), PowerAction::Suspend).expect("suspend");
        power.finish(&suspend, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::Suspended));
        let resume = power.begin(&dpu(), PowerAction::Resume).expect("resume");
        power.finish(&resume, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::On));
        let reset = power.begin(&dpu(), PowerAction::Reset).expect("reset");
        assert_eq!(reset.to, DomainPowerState::On);
        power.finish(&reset, true);
        assert_eq!(power.state(&dpu()), Some(DomainPowerState::On));
    }

    #[test]
    fn power_action_names_are_stable() {
        assert_eq!(PowerAction::On.name(), "on");
        assert_eq!(PowerAction::Off.name(), "off");
        assert_eq!(PowerAction::Suspend.name(), "suspend");
        assert_eq!(PowerAction::Resume.name(), "resume");
        assert_eq!(PowerAction::Reset.name(), "reset");
        assert_eq!(DomainPowerState::On.name(), "on");
        assert_eq!(DomainPowerState::Suspended.name(), "suspended");
        assert_eq!(DomainPowerState::Resetting.name(), "resetting");
        assert_eq!(DomainPowerState::Transitioning.name(), "transitioning");
        assert_eq!(DomainPowerState::Error.name(), "error");
    }

    #[test]
    fn guest_action_and_state_codes_are_stable() {
        for (action, code) in [
            (PowerAction::On, 0),
            (PowerAction::Off, 1),
            (PowerAction::Suspend, 2),
            (PowerAction::Resume, 3),
            (PowerAction::Reset, 4),
        ] {
            assert_eq!(action.code(), code);
            assert_eq!(PowerAction::from_code(code), Some(action));
        }
        assert_eq!(PowerAction::from_code(5), None);
        for (state, code) in [
            (DomainPowerState::Off, 0),
            (DomainPowerState::On, 1),
            (DomainPowerState::Suspended, 2),
            (DomainPowerState::Resetting, 3),
            (DomainPowerState::Transitioning, 4),
            (DomainPowerState::Error, 5),
        ] {
            assert_eq!(state.code(), code);
        }
    }
}
