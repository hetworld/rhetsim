//! Analytical K230 AI2D L1 timing model.
//!
//! The model is deliberately simple, integer and reproducible:
//!
//! - pixel processing is bounded by `pixels_per_cycle` at the assumed
//!   `clock_hz`, and by the internal line-buffer bandwidth;
//! - external memory is a fixed per-tile DMA latency plus the DDR transfer
//!   time for the source and destination bytes;
//! - compute and memory overlap (`Analytical`/`Loose`) or serialize
//!   (`Approximate`/`CycleAccurate`);
//! - every tile pays a fixed trigger/decode overhead; one tile is outstanding
//!   at a time, so there is no queue backpressure.
//!
//! The model is accounting only: it never advances the simulation clock.
//! Times are integer nanoseconds and the breakdown always adds up:
//! `duration_ns = core_ns + overhead_ns + stall_ns`, where `core_ns` is
//! `max(compute_ns, memory_ns)` for overlapping models and
//! `compute_ns + memory_ns` for serialized models.
//!
//! Defaults are architectural assumptions, not measurements; the report
//! exposes them alongside the measured work.

use crate::work::Ai2dWork;
use rhetsim_core::backend::timing::FidelityLevel;

/// One run's modeled breakdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ai2dTimingBreakdown {
    /// Completed tile jobs covered by the breakdown.
    pub jobs: u64,
    /// Content pixels written.
    pub output_pixels: u64,
    /// Constant-padding pixels written.
    pub pad_pixels: u64,
    /// Bilinear taps evaluated.
    pub taps: u64,
    /// Source bytes read.
    pub src_bytes: u64,
    /// Destination bytes written.
    pub dst_bytes: u64,
    /// Pixel-issue time in nanoseconds.
    pub px_ns: u64,
    /// Internal line-buffer time in nanoseconds.
    pub sram_ns: u64,
    /// Compute time in nanoseconds (`max(px_ns, sram_ns)`).
    pub compute_ns: u64,
    /// DDR transfer time in nanoseconds.
    pub transfer_ns: u64,
    /// Per-tile DMA latency plus DDR transfer.
    pub memory_ns: u64,
    /// Compute+memory core time before tile overhead.
    pub core_ns: u64,
    /// Per-tile trigger/decode overhead in nanoseconds.
    pub overhead_ns: u64,
    /// Queue backpressure (always zero: one tile outstanding).
    pub stall_ns: u64,
    /// Total modeled duration in nanoseconds.
    pub duration_ns: u64,
}

/// Analytical AI2D timing parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ai2dTiming {
    /// AI2D clock in Hz.
    pub clock_hz: u64,
    /// Output pixels processed per cycle (assumption).
    pub pixels_per_cycle: u32,
    /// Internal line-buffer bandwidth.
    pub sram_bytes_per_ns: u64,
    /// External DDR bandwidth in bytes per nanosecond.
    pub ddr_bytes_per_ns: u64,
    /// Fixed DMA latency paid per tile.
    pub dma_latency_ns: u64,
    /// Fixed trigger/decode overhead paid per tile.
    pub tile_overhead_ns: u64,
    /// Overlap compute and memory (balanced) or serialize them (accurate).
    pub overlap: bool,
}

impl Default for Ai2dTiming {
    fn default() -> Self {
        Self {
            clock_hz: 800_000_000,
            pixels_per_cycle: 2,
            sram_bytes_per_ns: 64,
            ddr_bytes_per_ns: 8,
            dma_latency_ns: 100,
            tile_overhead_ns: 200,
            overlap: true,
        }
    }
}

impl Ai2dTiming {
    /// Override the defaults from a unit's manifest config.
    pub fn with_config(mut self, config: &serde_json::Value) -> Self {
        let cfg = |key: &str, default: u64| {
            config
                .get(key)
                .and_then(|value| value.as_u64())
                .unwrap_or(default)
        };
        self.clock_hz = cfg("clock_hz", self.clock_hz);
        self.pixels_per_cycle = cfg("pixels_per_cycle", u64::from(self.pixels_per_cycle)) as u32;
        self.sram_bytes_per_ns = cfg("sram_bytes_per_ns", self.sram_bytes_per_ns);
        self.ddr_bytes_per_ns = if config.get("ddr_bytes_per_ns").is_some() {
            cfg("ddr_bytes_per_ns", self.ddr_bytes_per_ns)
        } else {
            cfg("bandwidth_gbps", self.ddr_bytes_per_ns)
        };
        self.dma_latency_ns = cfg("dma_latency_ns", self.dma_latency_ns);
        self.tile_overhead_ns = cfg("tile_overhead_ns", self.tile_overhead_ns);
        self
    }

    /// Preset for a fidelity level; `Functional` means no timing model.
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

    /// Model one or more completed tiles.
    pub fn account(&self, work: &Ai2dWork) -> Ai2dTimingBreakdown {
        let jobs = work.jobs;
        let pixels = work.output_pixels;
        let bytes = work.src_bytes.saturating_add(work.dst_bytes);
        let px_denominator =
            u128::from(self.clock_hz).saturating_mul(u128::from(self.pixels_per_cycle));
        let px_ns = if pixels == 0 || px_denominator == 0 {
            0
        } else {
            ((u128::from(pixels) * 1_000_000_000 + px_denominator - 1) / px_denominator) as u64
        };
        let sram_ns = if bytes == 0 || self.sram_bytes_per_ns == 0 {
            0
        } else {
            ((u128::from(bytes) + u128::from(self.sram_bytes_per_ns) - 1)
                / u128::from(self.sram_bytes_per_ns)) as u64
        };
        let compute_ns = px_ns.max(sram_ns);
        let transfer_ns = if bytes == 0 || self.ddr_bytes_per_ns == 0 {
            0
        } else {
            ((u128::from(bytes) + u128::from(self.ddr_bytes_per_ns) - 1)
                / u128::from(self.ddr_bytes_per_ns)) as u64
        };
        let memory_ns = jobs
            .saturating_mul(self.dma_latency_ns)
            .saturating_add(transfer_ns);
        let core_ns = if self.overlap {
            compute_ns.max(memory_ns)
        } else {
            compute_ns.saturating_add(memory_ns)
        };
        let overhead_ns = jobs.saturating_mul(self.tile_overhead_ns);
        let stall_ns = 0;
        let duration_ns = core_ns.saturating_add(overhead_ns).saturating_add(stall_ns);
        Ai2dTimingBreakdown {
            jobs,
            output_pixels: work.output_pixels,
            pad_pixels: work.pad_pixels,
            taps: work.taps,
            src_bytes: work.src_bytes,
            dst_bytes: work.dst_bytes,
            px_ns,
            sram_ns,
            compute_ns,
            transfer_ns,
            memory_ns,
            core_ns,
            overhead_ns,
            stall_ns,
            duration_ns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workload() -> Ai2dWork {
        Ai2dWork {
            jobs: 15,
            output_pixels: 172_800,
            pad_pixels: 134_400,
            taps: 691_200,
            src_bytes: 277_560,
            dst_bytes: 307_200,
            dma_reads: 1_620,
            dma_writes: 1_350,
        }
    }

    #[test]
    fn account_balances_and_orders_the_levels() {
        let balanced = Ai2dTiming::default().account(&workload());
        assert_eq!(balanced.px_ns, 108_000);
        assert_eq!(balanced.sram_ns, 9_137);
        assert_eq!(balanced.compute_ns, 108_000);
        assert_eq!(balanced.transfer_ns, 73_095);
        assert_eq!(balanced.memory_ns, 74_595);
        assert_eq!(balanced.core_ns, 108_000);
        assert_eq!(balanced.overhead_ns, 3_000);
        assert_eq!(balanced.stall_ns, 0);
        assert_eq!(balanced.duration_ns, 111_000);
        assert_eq!(
            balanced.duration_ns,
            balanced.core_ns + balanced.overhead_ns + balanced.stall_ns
        );

        let accurate = Ai2dTiming {
            overlap: false,
            ..Ai2dTiming::default()
        }
        .account(&workload());
        assert_eq!(accurate.core_ns, 182_595);
        assert_eq!(accurate.duration_ns, 185_595);
        assert!(accurate.duration_ns >= balanced.duration_ns);
    }

    #[test]
    fn with_config_overrides_the_assumptions() {
        let config = serde_json::json!({
            "clock_hz": 1_000_000_000u64,
            "pixels_per_cycle": 4u64,
            "sram_bytes_per_ns": 128u64,
            "bandwidth_gbps": 16u64,
            "dma_latency_ns": 50u64,
            "tile_overhead_ns": 10u64,
        });
        let timing = Ai2dTiming::default().with_config(&config);
        assert_eq!(timing.clock_hz, 1_000_000_000);
        assert_eq!(timing.pixels_per_cycle, 4);
        assert_eq!(timing.sram_bytes_per_ns, 128);
        assert_eq!(timing.ddr_bytes_per_ns, 16);
        assert_eq!(timing.dma_latency_ns, 50);
        assert_eq!(timing.tile_overhead_ns, 10);
    }

    #[test]
    fn fidelity_presets_toggle_overlap() {
        assert!(Ai2dTiming::for_fidelity(FidelityLevel::Functional).is_none());
        assert!(
            Ai2dTiming::for_fidelity(FidelityLevel::Loose)
                .expect("loose")
                .overlap
        );
        assert!(
            !Ai2dTiming::for_fidelity(FidelityLevel::Approximate)
                .expect("approximate")
                .overlap
        );
    }
}
