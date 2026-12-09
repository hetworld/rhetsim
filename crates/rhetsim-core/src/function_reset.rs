//! Function-level reset contract (A5).
//!
//! A PCIe function-level reset (FLR) invalidates the function's translation
//! and interrupt state without touching its device domain or harts.  The
//! contract lives in `rhetsim-core` so devices that do not depend on the
//! component crate (such as the RISC-V SoC endpoint) can receive a sink.

use crate::error::OmniResult;
use std::sync::Arc;

/// Receiver for a function-level reset (PCIe FLR).
pub trait FunctionResetSink: Send + Sync {
    /// Reset the function's translation/IRQ state without touching the
    /// device domain or its harts.
    fn reset_function(&self) -> OmniResult<()>;
}

/// Resolve the function-reset sink of a `pcie_function` boundary.
pub trait FunctionResetLookup: Send + Sync {
    /// Sink routing function resets for `boundary`, if it exists.
    fn function_reset(&self, boundary: &str) -> Option<Arc<dyn FunctionResetSink>>;
}
