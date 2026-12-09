//! BootSequencer — typed, executable boot ordering.
//!
//! The sequencer owns ordering and timeout policy; the platform supplies a
//! [`BootBackend`] that powers domains, builds and runs child machines, and
//! polls boundary side registers.  An empty sequence is a no-op, preserving
//! the pre-sequencer boot path.

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::unit::{BootSide, BootStep};

/// Platform operations invoked by the boot sequencer.
pub trait BootBackend {
    /// Power on `domain` and start its execution scope.
    fn power_on(&mut self, domain: &str) -> OmniResult<()>;
    /// Power off `domain` and stop its execution scope.
    fn power_off(&mut self, domain: &str) -> OmniResult<()>;
    /// Reset `domain` back to On.
    fn reset(&mut self, domain: &str) -> OmniResult<()>;
    /// Load `domain`'s boot assets (the machine must be built).
    fn load_firmware(&mut self, domain: &str) -> OmniResult<()>;
    /// Run `domain` until its boundary side register reads `value`.
    ///
    /// Returns `false` if `timeout_steps` retired steps elapse first.
    fn run_until_ready(
        &mut self,
        domain: &str,
        boundary: &str,
        side: BootSide,
        register: u8,
        value: u64,
        timeout_steps: u64,
    ) -> OmniResult<bool>;
    /// Release a domain that was held before root execution.
    fn release(&mut self, domain: &str) -> OmniResult<()>;
    /// Advance virtual time without executing a domain.
    fn delay(&mut self, steps: u64) -> OmniResult<()>;
}

/// Executes a typed boot sequence against a backend.
#[derive(Debug, Default)]
pub struct BootSequencer;

impl BootSequencer {
    /// Create a sequencer.
    pub fn new() -> Self {
        Self
    }

    /// Execute `steps` in order.
    pub fn run(backend: &mut dyn BootBackend, steps: &[BootStep]) -> OmniResult<()> {
        for (index, step) in steps.iter().enumerate() {
            match step {
                BootStep::PowerOn { domain } => backend.power_on(domain)?,
                BootStep::PowerOff { domain } => backend.power_off(domain)?,
                BootStep::Reset { domain } => backend.reset(domain)?,
                BootStep::LoadFirmware { domain } => backend.load_firmware(domain)?,
                BootStep::WaitReady {
                    domain,
                    boundary,
                    side,
                    register,
                    value,
                    timeout_steps,
                } => {
                    let ready = backend.run_until_ready(
                        domain,
                        boundary,
                        *side,
                        *register,
                        *value,
                        *timeout_steps,
                    )?;
                    if !ready {
                        return Err(OmniError::Timeout(format!(
                            "boot step {index}: domain '{domain}' did not report ready on boundary '{boundary}' side {} register {register} (expected {value:#x}) within {timeout_steps} steps",
                            side.name()
                        )));
                    }
                }
                BootStep::Release { domain } => backend.release(domain)?,
                BootStep::Delay { steps } => backend.delay(*steps)?,
            }
        }
        Ok(())
    }
}
