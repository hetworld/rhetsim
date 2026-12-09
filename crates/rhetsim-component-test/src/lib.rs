//! RhetSim Component Kit conformance harness.
//!
//! Component crates add a `tests/conformance.rs` that builds a
//! [`Conformance`] from their class factory, supplies a representative
//! configuration and optional MMIO/IRQ/DMA cases, and calls `run().assert_ok()`.
//!
//! ```ignore
//! #[test]
//! fn conformance() {
//!     rhetsim_component_test::Conformance::new(uart_class().expect("class"))
//!         .config(serde_json::json!({"reg_shift": 0}))
//!         .case("mmio", |platform| {
//!             platform
//!                 .mmio_write(0, MemAccessSize::U8, b'A' as u64)
//!                 .map_err(|error| error.to_string())
//!         })
//!         .run()
//!         .assert_ok();
//! }
//! ```

pub mod conformance;
pub mod platform;
pub mod report;

pub use conformance::Conformance;
pub use platform::{
    RecordingIrqSink, RecordingTrace, TestPlatform, TestRam, DUT_BASE, RAM_BASE, RAM_SIZE,
};
pub use report::{CaseResult, ConformanceReport};
