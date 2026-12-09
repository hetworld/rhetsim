//! Independent K230 AI2D L1 performance model.
//!
//! The functional AI2D model executes each tile and writes the resized
//! output; this crate owns the count-only side. It decodes the same 36-word
//! register window, derives the tile work without touching guest memory, and
//! turns that work into an integer-nanosecond timing breakdown.
//!
//! The performance model is cross-checked against the functional executor:
//! both use the shared decoded geometry, and the functional loops count the
//! rows, pixels and bytes they actually move. The delayed-completion device
//! and the deterministic report build on these modules.

pub mod class;
pub mod device;
pub mod report;
pub mod timing;
pub mod work;

pub use class::{ai2d_class, Ai2dConfig, AI2D_METRICS, KIND};
pub use device::{Ai2dPerf, PerfSnapshot};
pub use timing::{Ai2dTiming, Ai2dTimingBreakdown};
pub use work::{prepare, Ai2dWork, PreparedJob};

rhetsim_component::register_component!(class::ai2d_class, AI2D_CLASS_REGISTRATION);
