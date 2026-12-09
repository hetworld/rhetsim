//! Default machine profile: no platform policy.

use super::{BootHooks, MachineProfile};

/// Profile used when the manifest selects none.
pub(crate) struct Generic;

impl MachineProfile for Generic {
    fn name(&self) -> &'static str {
        "generic"
    }
}

/// Hooks that do nothing; the generic boot path has no platform stop rules.
pub(crate) struct NoHooks;

impl BootHooks for NoHooks {}
