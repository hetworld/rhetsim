//! Independent K230 KPU L1 performance model.
//!
//! The functional KPU model only runs jobs and records per-job traces
//! ([`rhetsim_accel_kpu::KpuJobTrace`]): the patched GNNE program, the
//! CPU-visible tensor table and the functional instruction count.  This crate
//! owns a separate, count-only replay of those traces: it tracks scalar and
//! configuration state, derives MAC/element/L2/DDR work from the
//! configuration, and never executes the functional conv/PDP/MFU math.
//!
//! The replay is cross-checked against the functional model: its dynamic
//! instruction count must equal the traced functional step count.  A mismatch
//! fails the analysis instead of silently reporting numbers from a divergent
//! model.
//!
//! `timing` turns the work counters into integer-nanosecond analytical
//! breakdowns and datasheet calibration rows; `report` writes the
//! deterministic JSON+Markdown report.

pub mod analyze;
pub mod class;
pub mod device;
pub mod report;
pub mod timing;
pub mod work;

pub use analyze::{analyze, replay_job, Analysis, AnalyzeError, JobReplay, KpuJobTrace};
pub use class::{kpu_class, KpuConfig, KIND, KPU_METRICS};
pub use device::{KpuPerf, PerfSnapshot};
pub use work::{KpuInstructionCounts, KpuWork};

rhetsim_component::register_component!(class::kpu_class, KPU_CLASS_REGISTRATION);
