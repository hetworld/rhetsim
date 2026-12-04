//! Wake notification hooks for MTTCG devices.
//!
//! A device calls the hook after a state change that could make a parked hart
//! runnable (an IPI, a new timer deadline, a pending external IRQ). The hook is
//! intentionally minimal: it must not take any device lock. It is `None` in the
//! default single-threaded runtime.

use std::sync::Arc;

/// A device-level wake hint shared with the MTTCG wake hub.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;
