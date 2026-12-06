//! Analytical KPU timing model (K230 L1).
//!
//! The model is deliberately simple, integer and reproducible:
//!
//! - compute is bounded by MAC/element issue slots at the assumed `ai_clk`
//!   and array utilization, and by internal L2 bandwidth;
//! - external memory is bounded by a fixed DMA latency plus DDR bandwidth;
//! - compute and memory overlap (`Analytical`/`Loose`) or serialize
//!   (`Approximate`/`CycleAccurate`);
//! - every job pays a fixed queue overhead, and a run deeper than the queue
//!   depth pays one DMA latency of backpressure per overflowing job.
//!
//! The model is accounting only: it never advances the simulation clock or
//! delays a job. Times are integer nanoseconds and the breakdown always adds
//! up: `duration_ns = core_ns + overhead_ns + stall_ns`, where `core_ns` is
//! `max(compute_ns, memory_ns)` for overlapping models and
//! `compute_ns + memory_ns` for serialized models.
//!
//! Defaults are architectural assumptions, not measurements; the report
//! exposes them together with per-network calibration error.

use crate::work::KpuWork;
use rhetsim_core::backend::timing::FidelityLevel;

/// One run's modeled breakdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpuTimingBreakdown {
    /// Traced jobs covered by the breakdown.
    pub jobs: u64,
    /// MAC + element operations.
    pub ops: u64,
    pub macs: u64,
    pub element_ops: u64,
    pub l2_bytes: u64,
    pub ddr_bytes: u64,
    /// Instruction fetch bytes (observability; excluded from DMA time).
    pub fetch_bytes: u64,
    /// Compute time in nanoseconds (issue vs SRAM bound).
    pub compute_ns: u64,
    /// Compute+memory core time before queue overhead.
    pub core_ns: u64,
    /// External-memory time in nanoseconds.
    pub memory_ns: u64,
    /// Per-job queue overhead in nanoseconds.
    pub overhead_ns: u64,
    /// Queue backpressure in nanoseconds.
    pub stall_ns: u64,
    /// Total modeled duration in nanoseconds.
    pub duration_ns: u64,
}

/// Analytical KPU timing parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KpuTiming {
    /// AI clock in Hz (default: TRM `ai_clk` = PLL0/PLL3 divided by 2).
    pub clock_hz: u64,
    /// Peak INT8 MACs per cycle (assumption).
    pub macs_per_cycle: u32,
    /// Sustained array utilization in permille (assumption).
    pub array_utilization_permille: u32,
    /// Internal L2 operand bandwidth in bytes per nanosecond.
    pub sram_bytes_per_ns: u64,
    /// DDR bandwidth in bytes per nanosecond (1 GB/s == 1 byte/ns).
    pub ddr_bytes_per_ns: u64,
    /// Fixed DMA latency in nanoseconds.
    pub dma_latency_ns: u64,
    /// Per-job queue start/completion overhead in nanoseconds.
    pub queue_overhead_ns: u64,
    /// Outstanding jobs before backpressure adds one DMA latency.
    pub queue_depth: u32,
    /// Whether compute and memory time overlap.
    pub overlap: bool,
}

impl Default for KpuTiming {
    fn default() -> Self {
        Self {
            // CanMV-K230 ai_clk: PLL0/PLL3 1.6 GHz divided by 2.
            clock_hz: 800_000_000,
            macs_per_cycle: 512,
            array_utilization_permille: 500,
            sram_bytes_per_ns: 128,
            // LPDDR3 2133 Mbps x 32-bit = 8.532 GB/s.
            ddr_bytes_per_ns: 8,
            dma_latency_ns: 100,
            queue_overhead_ns: 50,
            queue_depth: 64,
            overlap: true,
        }
    }
}

impl KpuTiming {
    /// Apply manifest config overrides to this model.
    ///
    /// The keys match the NPU/benchmark convention so the device's guest
    /// latency and the report's analytical levels cannot drift.
    pub fn with_config(mut self, config: &serde_json::Value) -> Self {
        let cfg = |key: &str, default: u64| {
            config
                .get(key)
                .and_then(|value| value.as_u64())
                .unwrap_or(default)
        };
        self.clock_hz = cfg("clock_hz", self.clock_hz);
        self.macs_per_cycle = cfg("macs_per_cycle", u64::from(self.macs_per_cycle)) as u32;
        self.array_utilization_permille = cfg(
            "array_utilization_permille",
            u64::from(self.array_utilization_permille),
        ) as u32;
        self.sram_bytes_per_ns = cfg("sram_bytes_per_ns", self.sram_bytes_per_ns);
        self.ddr_bytes_per_ns = cfg(
            "ddr_bytes_per_ns",
            cfg("bandwidth_gbps", self.ddr_bytes_per_ns),
        );
        self.dma_latency_ns = cfg("dma_latency_ns", self.dma_latency_ns);
        self.queue_overhead_ns = cfg("queue_overhead_ns", self.queue_overhead_ns);
        self.queue_depth = cfg("queue_depth", u64::from(self.queue_depth)) as u32;
        self
    }

    /// Timing preset for a fidelity level.
    ///
    /// `Functional` (L0) has no timing model. `Analytical`/`Loose` overlap
    /// compute and memory; `Approximate`/`CycleAccurate` serialize them,
    /// which is a conservative upper bound without simulating the overlap.
    pub fn for_fidelity(level: FidelityLevel) -> Option<Self> {
        match level {
            FidelityLevel::Functional => None,
            FidelityLevel::Analytical | FidelityLevel::Loose => Some(Self::default()),
            FidelityLevel::Approximate | FidelityLevel::CycleAccurate => Some(Self {
                overlap: false,
                ..Self::default()
            }),
        }
    }

    /// Model one run from its work counters.
    pub fn account(&self, work: &KpuWork) -> KpuTimingBreakdown {
        let jobs = work.jobs;
        let element_ops = work.element_ops();
        let ops = work.macs.saturating_add(element_ops);
        // issue_ns = ceil(ops * 1e12 / (clock * macs_per_cycle * util_permille))
        let issue_denominator = u128::from(self.clock_hz)
            .saturating_mul(u128::from(self.macs_per_cycle))
            .saturating_mul(u128::from(self.array_utilization_permille));
        let issue_ns = if ops == 0 || issue_denominator == 0 {
            0
        } else {
            div_ceil_u128(
                u128::from(ops).saturating_mul(1_000_000_000_000),
                issue_denominator,
            ) as u64
        };
        let l2_bytes = work.l2_bytes();
        let sram_ns = if l2_bytes == 0 || self.sram_bytes_per_ns == 0 {
            0
        } else {
            div_ceil_u64(l2_bytes, self.sram_bytes_per_ns)
        };
        let compute_ns = issue_ns.max(sram_ns);
        let ddr_bytes = work.ddr_bytes();
        let transfer_ns = if ddr_bytes == 0 || self.ddr_bytes_per_ns == 0 {
            0
        } else {
            div_ceil_u64(ddr_bytes, self.ddr_bytes_per_ns)
        };
        let memory_ns = jobs
            .saturating_mul(self.dma_latency_ns)
            .saturating_add(transfer_ns);
        let core_ns = if self.overlap {
            compute_ns.max(memory_ns)
        } else {
            compute_ns.saturating_add(memory_ns)
        };
        let overhead_ns = jobs.saturating_mul(self.queue_overhead_ns);
        let stall_ns = if self.queue_depth == 0 || jobs <= u64::from(self.queue_depth) {
            0
        } else {
            (jobs - u64::from(self.queue_depth)).saturating_mul(self.dma_latency_ns)
        };
        KpuTimingBreakdown {
            jobs,
            ops,
            macs: work.macs,
            element_ops,
            l2_bytes,
            ddr_bytes,
            fetch_bytes: work.fetch_bytes,
            compute_ns,
            core_ns,
            memory_ns,
            overhead_ns,
            stall_ns,
            duration_ns: core_ns.saturating_add(overhead_ns).saturating_add(stall_ns),
        }
    }

    /// Model a published network's pure MAC-issue time (batch 1, one job,
    /// no activation/weight byte counts). This is the calibration view; it
    /// intentionally ignores memory traffic so the FPS figure is the
    /// compute-only headroom implied by the assumed array parameters.
    pub fn calibrate(&self, network: &CalibrationNetwork) -> CalibrationResult {
        let work = KpuWork {
            jobs: 1,
            macs: network.macs,
            ..KpuWork::default()
        };
        let breakdown = self.account(&work);
        let implied_gmac_s = network.target_fps.saturating_mul(network.macs) / 1_000_000_000;
        let modeled_fps_milli = 1_000_000_000_000u64 / breakdown.duration_ns.max(1);
        let target_milli = i128::from(network.target_fps) * 1000;
        let error_permille = if target_milli == 0 {
            0
        } else {
            ((i128::from(modeled_fps_milli) - target_milli) * 1000 / target_milli) as i64
        };
        CalibrationResult {
            network: network.name,
            macs: network.macs,
            target_fps: network.target_fps,
            implied_gmac_s,
            duration_ns: breakdown.duration_ns,
            modeled_fps_milli,
            error_permille,
        }
    }
}

/// One datasheet calibration point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationNetwork {
    /// Report label.
    pub name: &'static str,
    /// MACs (multiply-adds) per inference.
    pub macs: u64,
    /// Datasheet INT8 FPS target.
    pub target_fps: u64,
}

/// Datasheet INT8 acceptance targets (K230 KPU spike section 8).
///
/// MAC counts are multiply-adds per inference. Sources sometimes publish
/// "FLOPs" at two FLOPs per MAC; the report documents which convention each
/// row uses. These are calibration points, not measured model outputs.
pub const CALIBRATION_NETWORKS: [CalibrationNetwork; 3] = [
    CalibrationNetwork {
        name: "resnet50",
        macs: 4_090_000_000,
        target_fps: 85,
    },
    CalibrationNetwork {
        name: "mobilenetv2",
        macs: 300_000_000,
        target_fps: 670,
    },
    CalibrationNetwork {
        name: "yolov5s",
        macs: 3_600_000_000,
        target_fps: 38,
    },
];

/// Result of calibrating one network against one timing model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationResult {
    pub network: &'static str,
    pub macs: u64,
    pub target_fps: u64,
    /// Throughput implied by the datasheet target (GMAC/s, truncated).
    pub implied_gmac_s: u64,
    /// MAC-issue-only duration from this model (jobs = 1).
    pub duration_ns: u64,
    /// Modeled FPS in thousandths.
    pub modeled_fps_milli: u64,
    /// `(modeled - target) / target`, permille, truncated toward zero.
    pub error_permille: i64,
}

fn div_ceil_u64(value: u64, divisor: u64) -> u64 {
    value.div_ceil(divisor)
}

fn div_ceil_u128(value: u128, divisor: u128) -> u128 {
    value.div_ceil(divisor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fidelity_presets() {
        assert_eq!(KpuTiming::for_fidelity(FidelityLevel::Functional), None);
        assert!(
            KpuTiming::for_fidelity(FidelityLevel::Analytical)
                .expect("analytical")
                .overlap
        );
        assert!(
            KpuTiming::for_fidelity(FidelityLevel::Loose)
                .expect("loose")
                .overlap
        );
        assert!(
            !KpuTiming::for_fidelity(FidelityLevel::Approximate)
                .expect("approximate")
                .overlap
        );
        assert!(
            !KpuTiming::for_fidelity(FidelityLevel::CycleAccurate)
                .expect("cycle accurate")
                .overlap
        );
    }

    #[test]
    fn breakdown_decomposes_overlapping() {
        let timing = KpuTiming::default();
        let work = KpuWork {
            jobs: 2,
            macs: 204_800,
            l2_read_bytes: 200,
            l2_write_bytes: 56,
            ddr_read_bytes: 800,
            ..KpuWork::default()
        };
        let b = timing.account(&work);
        assert_eq!(b.jobs, 2);
        assert_eq!(b.ops, 204_800);
        assert_eq!(b.compute_ns, 1000, "204800 MAC at 204.8 MAC/ns");
        assert_eq!(b.memory_ns, 300, "2*100 ns latency + 800/8 ns");
        assert_eq!(b.core_ns, 1000);
        assert_eq!(b.overhead_ns, 100);
        assert_eq!(b.stall_ns, 0);
        assert_eq!(b.duration_ns, 1100);
        assert_eq!(b.duration_ns, b.core_ns + b.overhead_ns + b.stall_ns);
    }

    #[test]
    fn serialized_is_the_upper_bound() {
        let overlap = KpuTiming::default().account(&KpuWork {
            jobs: 1,
            macs: 204_800,
            ddr_read_bytes: 800,
            ..KpuWork::default()
        });
        let serial = KpuTiming {
            overlap: false,
            ..KpuTiming::default()
        }
        .account(&KpuWork {
            jobs: 1,
            macs: 204_800,
            ddr_read_bytes: 800,
            ..KpuWork::default()
        });
        assert!(serial.duration_ns >= overlap.duration_ns);
        assert_eq!(
            serial.duration_ns,
            serial.core_ns + serial.overhead_ns + serial.stall_ns
        );
        assert_eq!(serial.core_ns, serial.compute_ns + serial.memory_ns);
    }

    #[test]
    fn queue_backpressure_beyond_depth() {
        let timing = KpuTiming::default();
        let b = timing.account(&KpuWork {
            jobs: 66,
            ..KpuWork::default()
        });
        // memory = 66 * 100 ns latency; core (overlap) = memory.
        assert_eq!(b.memory_ns, 6600);
        assert_eq!(b.overhead_ns, 3300);
        assert_eq!(b.stall_ns, 200);
        assert_eq!(b.duration_ns, 10_100);
    }

    #[test]
    fn zero_work_is_zero_time() {
        let b = KpuTiming::default().account(&KpuWork::default());
        assert_eq!(b.duration_ns, 0);
    }

    #[test]
    fn calibration_is_integer_and_reports_error() {
        let timing = KpuTiming::default();
        let resnet = timing.calibrate(&CALIBRATION_NETWORKS[0]);
        assert_eq!(resnet.network, "resnet50");
        assert_eq!(resnet.target_fps, 85);
        assert_eq!(resnet.implied_gmac_s, 347);
        assert_eq!(resnet.modeled_fps_milli, 50_073);
        assert_eq!(resnet.error_permille, -410);

        let mobilenet = timing.calibrate(&CALIBRATION_NETWORKS[1]);
        assert_eq!(mobilenet.implied_gmac_s, 201);
        assert_eq!(mobilenet.modeled_fps_milli, 682_643);
        assert_eq!(mobilenet.error_permille, 18);

        let yolo = timing.calibrate(&CALIBRATION_NETWORKS[2]);
        assert_eq!(yolo.implied_gmac_s, 136);
        assert_eq!(yolo.modeled_fps_milli, 56_888);
        assert_eq!(yolo.error_permille, 497);
    }
}
