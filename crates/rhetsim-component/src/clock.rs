//! Clock handle for component authors.
//!
//! A deterministic manual clock: it never reads the host wall clock and is
//! advanced explicitly by the platform or a conformance test. Components use
//! it for elapsed-time accounting; binding the clock to the scheduler is a
//! later phase.

use rhetsim_core::error::{OmniError, OmniResult};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Deterministic virtual clock.
#[derive(Clone, Default)]
pub struct Clock {
    now_ns: Arc<AtomicU64>,
}

impl Clock {
    /// Create a clock at time zero.
    pub fn manual() -> Self {
        Self::default()
    }

    /// Current time in nanoseconds.
    pub fn now_ns(&self) -> u64 {
        self.now_ns.load(Ordering::SeqCst)
    }

    /// Advance by `delta_ns`, returning the new time.
    pub fn advance_by(&self, delta_ns: u64) -> u64 {
        self.now_ns.fetch_add(delta_ns, Ordering::SeqCst) + delta_ns
    }

    /// Advance to an absolute time; moving backwards is an error.
    pub fn advance_to(&self, now_ns: u64) -> OmniResult<u64> {
        let mut current = self.now_ns.load(Ordering::SeqCst);
        loop {
            if now_ns < current {
                return Err(OmniError::InvalidState(format!(
                    "clock cannot move backwards: {current} -> {now_ns}"
                )));
            }
            match self
                .now_ns
                .compare_exchange(current, now_ns, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(now_ns),
                Err(observed) => current = observed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_manual_and_monotonic() {
        let clock = Clock::manual();
        assert_eq!(clock.now_ns(), 0);
        assert_eq!(clock.advance_by(10), 10);
        assert_eq!(clock.advance_to(25).expect("advance"), 25);
        assert!(clock.advance_to(20).is_err());
        let clone = clock.clone();
        clone.advance_by(5);
        assert_eq!(clock.now_ns(), 30);
    }
}
