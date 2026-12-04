//! Checker — declarative memory-access validation.
//!
//! The checker is attached to a `MemBus` and validates each access against
//! the bus mapping (mapped range, alignment, access attributes). It can record
//! violations in warn mode or fail the access in fail mode.

use crate::error::{OmniError, OmniResult};
use crate::mem::{MemAccessKind, MemAccessSize};
use std::sync::Mutex;

/// Checker enforcement mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CheckerMode {
    /// No checks.
    #[default]
    Off,
    /// Record violations and let the access proceed.
    Warn,
    /// Record the violation and fail the access.
    Fail,
}

/// A single checker violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Stable rule name (`unmapped`, `misaligned`, `out_of_bounds`,
    /// `read_only`, `unreadable`).
    pub rule: &'static str,
    /// Accessed address.
    pub addr: u64,
    /// Access width.
    pub size: MemAccessSize,
    /// Access kind.
    pub kind: MemAccessKind,
    /// Initiator unit id.
    pub initiator: u32,
    /// Human-readable detail.
    pub detail: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {:?} {:?} at {:#x} (initiator {}): {}",
            self.rule, self.kind, self.size, self.addr, self.initiator, self.detail
        )
    }
}

/// Violation counts grouped by rule, in deterministic rule-name order.
///
/// Evidence gates use this to compare recorded violations against an expected
/// set without depending on event order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViolationSummary {
    /// Total recorded violations.
    pub total: usize,
    /// Counts per rule, sorted by rule name.
    pub by_rule: Vec<(String, usize)>,
}

impl ViolationSummary {
    /// Group `violations` by rule name.
    pub fn from_violations(violations: &[Violation]) -> Self {
        let mut counts = std::collections::BTreeMap::<&'static str, usize>::new();
        for violation in violations {
            *counts.entry(violation.rule).or_default() += 1;
        }
        Self {
            total: violations.len(),
            by_rule: counts
                .into_iter()
                .map(|(rule, count)| (rule.to_string(), count))
                .collect(),
        }
    }
}

/// Memory access checker.
pub trait Checker: Send + Sync {
    /// Enforcement mode.
    fn mode(&self) -> CheckerMode;

    /// Record a violation.
    fn record(&self, violation: Violation);

    /// All recorded violations.
    fn violations(&self) -> Vec<Violation>;

    /// Record a violation and fail the access in fail mode.
    fn report(&self, violation: Violation) -> OmniResult<()> {
        let message = violation.to_string();
        let mode = self.mode();
        self.record(violation);
        if mode == CheckerMode::Fail {
            Err(OmniError::CheckerViolation(message))
        } else {
            Ok(())
        }
    }
}

/// Default in-memory checker.
#[derive(Debug)]
pub struct MemChecker {
    mode: CheckerMode,
    violations: Mutex<Vec<Violation>>,
}

impl MemChecker {
    /// Create a checker with the given mode.
    pub fn new(mode: CheckerMode) -> Self {
        Self {
            mode,
            violations: Mutex::new(Vec::new()),
        }
    }
}

impl Default for MemChecker {
    fn default() -> Self {
        Self::new(CheckerMode::Off)
    }
}

impl Checker for MemChecker {
    fn mode(&self) -> CheckerMode {
        self.mode
    }

    fn record(&self, violation: Violation) {
        self.violations
            .lock()
            .expect("checker violations poisoned")
            .push(violation);
    }

    fn violations(&self) -> Vec<Violation> {
        self.violations
            .lock()
            .expect("checker violations poisoned")
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mem_bus::MemBus;
    use crate::mem::{MemAttrs, MemTarget};
    use std::sync::Arc;

    struct TestRam {
        size: usize,
    }

    impl MemTarget for TestRam {
        fn target_id(&self) -> u32 {
            7
        }

        fn base(&self) -> u64 {
            0x1000
        }

        fn size(&self) -> u64 {
            self.size as u64
        }

        fn read(&self, _offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
            Ok(0)
        }

        fn write(&self, _offset: u64, _size: MemAccessSize, _val: u64) -> OmniResult<()> {
            Ok(())
        }
    }

    fn bus() -> Arc<MemBus> {
        let mut bus = MemBus::new("checker-test");
        bus.map(
            Arc::new(TestRam { size: 0x102 }) as Arc<dyn MemTarget>,
            0x1000,
            MemAttrs::rw(),
            None,
        )
        .expect("map rw");
        bus.map(
            Arc::new(TestRam { size: 0x102 }) as Arc<dyn MemTarget>,
            0x2000,
            MemAttrs::ro(),
            None,
        )
        .expect("map ro");
        Arc::new(bus)
    }

    #[test]
    fn fail_mode_reports_misalignment_bounds_and_read_only() {
        let bus = bus();
        let checker = Arc::new(MemChecker::new(CheckerMode::Fail));
        bus.set_checker(checker.clone());

        let error = bus
            .read(0x1001, MemAccessSize::U32, 1)
            .expect_err("misaligned read");
        assert!(error.to_string().contains("misaligned"), "{error}");

        let error = bus
            .read(0x1100, MemAccessSize::U32, 1)
            .expect_err("out-of-bounds read");
        assert!(error.to_string().contains("out_of_bounds"), "{error}");

        let error = bus
            .write(0x2000, MemAccessSize::U32, 0, 1)
            .expect_err("read-only write");
        assert!(error.to_string().contains("read_only"), "{error}");

        let error = bus
            .read(0x3000, MemAccessSize::U32, 1)
            .expect_err("unmapped read");
        assert!(error.to_string().contains("unmapped"), "{error}");

        let violations = checker.violations();
        assert_eq!(violations.len(), 4);
        assert_eq!(violations[0].rule, "misaligned");
        assert_eq!(violations[1].rule, "out_of_bounds");
        assert_eq!(violations[2].rule, "read_only");
        assert_eq!(violations[3].rule, "unmapped");
    }

    #[test]
    fn warn_mode_records_but_allows_the_access() {
        let bus = bus();
        let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        bus.set_checker(checker.clone());

        let value = bus
            .read(0x1001, MemAccessSize::U32, 1)
            .expect("warn mode read");
        assert_eq!(value, 0);
        assert_eq!(checker.violations().len(), 1);
    }

    #[test]
    fn no_checker_means_no_overhead_or_violations() {
        let bus = bus();
        assert!(bus.checker().is_none());
        bus.read(0x1001, MemAccessSize::U32, 1)
            .expect("unchecked read");
    }

    #[test]
    fn summary_groups_rules_in_name_order() {
        let bus = bus();
        let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        bus.set_checker(checker.clone());
        let _ = bus.read(0x1001, MemAccessSize::U32, 1); // misaligned
        let _ = bus.read(0x3000, MemAccessSize::U32, 1); // unmapped
        let _ = bus.read(0x3004, MemAccessSize::U32, 1); // unmapped
        let summary = ViolationSummary::from_violations(&checker.violations());
        assert_eq!(summary.total, 3);
        assert_eq!(
            summary.by_rule,
            vec![("misaligned".to_string(), 1), ("unmapped".to_string(), 2)]
        );
    }
}
