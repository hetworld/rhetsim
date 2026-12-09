//! CLI boot-sequencer backend (A5.4).
//!
//! Powers domains through the platform `PowerManager`, builds/rebuilds active
//! child machines, runs the ready target and polls non-declarative channel
//! boundaries through `Boundary::probe`.  Root execution starts only after
//! the sequence returns, so a `Release { root }` step unblocks the AP.

use crate::boot::child::ChildMachine;
use crate::ActiveChildSpec;
use rhetsim_component::{
    Boundary, BoundaryProbe, BoundarySideId, DomainPath, DomainPowerState, PowerAction,
    PowerManager,
};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::unit::BootSide;
use rhetsim_manifest::power_runtime::apply_scope_power;
use rhetsim_runtime::BootBackend;
use std::io::Write as IoWrite;
use std::path::Path;

/// Ready-poll iteration budget per engine step.
const READY_BATCH: u64 = 10_000;

/// One boot sequence's runtime state.
pub(crate) struct CliBootBackend<'a, 'b> {
    pub(crate) children: &'a [ActiveChildSpec<'b>],
    pub(crate) machines: &'a mut Vec<Option<ChildMachine>>,
    pub(crate) scopes: &'a mut [rhetsim_component::ExecutionScope],
    pub(crate) power: &'a mut PowerManager,
    pub(crate) boundaries: &'a mut [Box<dyn Boundary>],
    pub(crate) logs: &'a mut [Option<std::fs::File>],
    pub(crate) console_out: &'a mut Option<Box<dyn IoWrite>>,
    pub(crate) all_output: &'a mut Vec<u8>,
    pub(crate) manifest_dir: &'a Path,
    pub(crate) jit: bool,
    /// Set by `Release { domain: "root" }`.
    pub(crate) root_released: bool,
}

impl CliBootBackend<'_, '_> {
    fn child_index(&self, domain: &str) -> Option<usize> {
        self.children
            .iter()
            .position(|child| child.path.as_str() == domain)
    }

    fn path(domain: &str) -> DomainPath {
        DomainPath::new(domain)
    }

    fn state(&self, domain: &str) -> OmniResult<DomainPowerState> {
        let path = Self::path(domain);
        self.power
            .state(&path)
            .ok_or_else(|| OmniError::UnitNotFound(format!("boot sequence domain '{domain}'")))
    }

    fn set_scope(&mut self, child: usize, action: PowerAction) -> OmniResult<()> {
        let scope = self.children[child].scope;
        apply_scope_power(self.scopes, scope, action)
    }

    fn build_machine(&mut self, child: usize) -> OmniResult<()> {
        if self
            .machines
            .get(child)
            .and_then(|machine| machine.as_ref())
            .is_some()
        {
            return Ok(());
        }
        let machine = crate::boot::power::build_child_machine(
            &self.children[child],
            self.manifest_dir,
            self.jit,
        )
        .map_err(OmniError::InvalidConfig)?;
        if let Some(slot) = self.machines.get_mut(child) {
            *slot = Some(machine);
        }
        Ok(())
    }

    fn transition(
        &mut self,
        domain: &str,
        action: PowerAction,
        perform: impl FnOnce(&mut Self) -> OmniResult<()>,
    ) -> OmniResult<()> {
        let path = Self::path(domain);
        let from = self.state(domain)?;
        let to = match action {
            PowerAction::Off => DomainPowerState::Off,
            PowerAction::On | PowerAction::Reset => DomainPowerState::On,
            PowerAction::Suspend => DomainPowerState::Suspended,
            PowerAction::Resume => DomainPowerState::On,
        };
        if from == to {
            return perform(self);
        }
        let transition = self.power.begin(&path, action)?;
        match perform(self) {
            Ok(()) => {
                self.power.finish(&transition, true);
                Ok(())
            }
            Err(error) => {
                self.power.finish(&transition, false);
                Err(error)
            }
        }
    }

    fn probe_ready(
        &self,
        boundary_id: &str,
        side: BootSide,
        register: u8,
        value: u64,
    ) -> OmniResult<bool> {
        let boundary = self
            .boundaries
            .iter()
            .find(|boundary| boundary.id().as_str() == boundary_id)
            .ok_or_else(|| {
                OmniError::UnitNotFound(format!("boot sequence boundary '{boundary_id}'"))
            })?;
        let side = match side {
            BootSide::A => BoundarySideId::A,
            BootSide::B => BoundarySideId::B,
        };
        let probe = BoundaryProbe::DataRegister { index: register };
        Ok(boundary.probe(side, &probe)? == value)
    }

    fn drain_child(&mut self, child: usize) -> OmniResult<()> {
        let Some(machine) = self
            .machines
            .get_mut(child)
            .and_then(|machine| machine.as_mut())
        else {
            return Ok(());
        };
        let out = machine.drain_uart();
        if out.is_empty() {
            return Ok(());
        }
        if let Some(Some(file)) = self.logs.get_mut(child) {
            file.write_all(&out)
                .map_err(|error| OmniError::InvalidConfig(format!("child UART log: {error}")))?;
            let _ = file.flush();
        }
        if let Some(writer) = self.console_out.as_mut() {
            writer.write_all(&out).map_err(|error| {
                OmniError::InvalidConfig(format!("child UART console: {error}"))
            })?;
            let _ = writer.flush();
        }
        self.all_output.extend_from_slice(&out);
        Ok(())
    }
}

impl BootBackend for CliBootBackend<'_, '_> {
    fn power_on(&mut self, domain: &str) -> OmniResult<()> {
        let child = self.child_index(domain);
        self.transition(domain, PowerAction::On, |backend| {
            if let Some(child) = child {
                backend.build_machine(child)?;
                backend.set_scope(child, PowerAction::On)?;
            }
            Ok(())
        })
    }

    fn power_off(&mut self, domain: &str) -> OmniResult<()> {
        let child = self.child_index(domain);
        self.transition(domain, PowerAction::Off, |backend| {
            if let Some(child) = child {
                backend.set_scope(child, PowerAction::Off)?;
                if let Some(slot) = backend.machines.get_mut(child) {
                    *slot = None;
                }
            }
            Ok(())
        })
    }

    fn reset(&mut self, domain: &str) -> OmniResult<()> {
        let child = self.child_index(domain);
        self.transition(domain, PowerAction::Reset, |backend| {
            if let Some(child) = child {
                backend.set_scope(child, PowerAction::Off)?;
                if let Some(slot) = backend.machines.get_mut(child) {
                    *slot = None;
                }
                backend.build_machine(child)?;
                backend.set_scope(child, PowerAction::On)?;
            }
            Ok(())
        })
    }

    fn load_firmware(&mut self, domain: &str) -> OmniResult<()> {
        match self.child_index(domain) {
            None => Ok(()),
            Some(child) => {
                if self
                    .machines
                    .get(child)
                    .and_then(|machine| machine.as_ref())
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(OmniError::InvalidState(format!(
                        "boot sequence: domain '{domain}' has no machine; add a power_on step first"
                    )))
                }
            }
        }
    }

    fn run_until_ready(
        &mut self,
        domain: &str,
        boundary: &str,
        side: BootSide,
        register: u8,
        value: u64,
        timeout_steps: u64,
    ) -> OmniResult<bool> {
        let child = self.child_index(domain).ok_or_else(|| {
            OmniError::UnitNotFound(format!(
                "boot sequence wait_ready domain '{domain}' has no active child machine"
            ))
        })?;
        if self
            .machines
            .get(child)
            .and_then(|machine| machine.as_ref())
            .is_none()
        {
            return Err(OmniError::InvalidState(format!(
                "boot sequence: domain '{domain}' is not powered on"
            )));
        }
        let mut retired = 0u64;
        loop {
            if self.probe_ready(boundary, side, register, value)? {
                self.drain_child(child)?;
                return Ok(true);
            }
            if retired >= timeout_steps {
                self.drain_child(child)?;
                return Ok(false);
            }
            let budget = (timeout_steps - retired).clamp(1, READY_BATCH);
            let executed = {
                let machine = self
                    .machines
                    .get_mut(child)
                    .and_then(|machine| machine.as_mut())
                    .ok_or_else(|| {
                        OmniError::InvalidState(format!(
                            "boot sequence: domain '{domain}' lost its machine"
                        ))
                    })?;
                machine.tick(budget);
                machine.wake_idle_harts(budget);
                machine.exec(budget).map_err(OmniError::InvalidConfig)?
            };
            retired = retired.saturating_add(executed.max(1));
            self.drain_child(child)?;
        }
    }

    fn release(&mut self, domain: &str) -> OmniResult<()> {
        self.power_on(domain)?;
        if domain == "root" {
            self.root_released = true;
        }
        Ok(())
    }

    fn delay(&mut self, steps: u64) -> OmniResult<()> {
        for machine in self.machines.iter_mut().flatten() {
            machine.tick(steps);
            machine.wake_idle_harts(steps);
        }
        Ok(())
    }
}
