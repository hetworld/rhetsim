//! Analytical NPU timing model (N4).
//!
//! The per-operation model is deliberately simple and reproducible:
//!
//! - compute is bounded by MAC issue slots and by internal SRAM bandwidth;
//! - external memory is bounded by DMA latency plus DMA bandwidth;
//! - compute and memory overlap (L1/L2) or serialize (L3);
//! - every descriptor pays a fixed start/completion overhead, and a batch
//!   deeper than the queue depth pays one DMA latency of backpressure per
//!   overflowing descriptor.
//!
//! Times are integer nanoseconds and the breakdown always adds up:
//! `duration_ns = core_ns + overhead_ns + stall_ns`, where `core_ns` is
//! `max(compute, memory)` for overlapping models and `compute + memory` for
//! serialized models.

use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;

/// One operation's modeled breakdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimingBreakdown {
    /// MAC operations (GEMM) or equivalent operations (softmax).
    pub macs: u64,
    /// Bytes moved through DMA/SRAM (inputs + outputs).
    pub bytes: u64,
    /// Compute time in nanoseconds, bounded by MAC issue or SRAM bandwidth.
    pub compute_ns: u64,
    /// External DMA time in nanoseconds (latency + transfer).
    pub memory_ns: u64,
    /// Descriptor start/completion overhead in nanoseconds.
    pub overhead_ns: u64,
    /// Queue backpressure stall in nanoseconds.
    pub stall_ns: u64,
    /// Total modeled duration in nanoseconds.
    pub duration_ns: u64,
}

/// Analytical NPU timing parameters.
///
/// The model is deliberately simple: compute is limited by MAC issue slots and
/// SRAM bandwidth, memory by DMA bandwidth plus latency, and the two either
/// overlap (`Loose`) or serialize (`Approximate`). It is not a calibrated
/// model; the defaults are architectural assumptions, not measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NpuTiming {
    /// MAC clock in Hz.
    pub clock_hz: u64,
    /// INT8 MACs per cycle.
    pub macs_per_cycle: u32,
    /// Internal SRAM operand bandwidth in bytes per nanosecond.
    pub sram_bytes_per_ns: u64,
    /// DMA bandwidth in bytes per nanosecond (1 GB/s == 1 byte/ns).
    pub dma_bytes_per_ns: u64,
    /// Fixed DMA latency in nanoseconds.
    pub dma_latency_ns: u64,
    /// Per-descriptor queue start/completion overhead in nanoseconds.
    pub queue_overhead_ns: u64,
    /// Outstanding descriptors before backpressure adds one DMA latency.
    pub queue_depth: u32,
    /// Whether compute and memory time overlap.
    pub overlap: bool,
}

impl Default for NpuTiming {
    fn default() -> Self {
        Self {
            clock_hz: 1_000_000_000,
            macs_per_cycle: 64,
            sram_bytes_per_ns: 128,
            dma_bytes_per_ns: 25,
            dma_latency_ns: 100,
            queue_overhead_ns: 50,
            queue_depth: 64,
            overlap: true,
        }
    }
}

impl NpuTiming {
    /// Timing preset for a fidelity level.
    ///
    /// `Functional` (L0) has no timing model. `Analytical`/`Loose` overlap
    /// compute and memory; `Approximate`/`CycleAccurate` serialize them, which
    /// gives a conservative upper bound without simulating the overlap.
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

    /// Model an M x N x K INT8 GEMM as the only operation in its batch.
    pub fn gemm(&self, m: u32, n: u32, k: u32) -> TimingBreakdown {
        self.gemm_queued(m, n, k, 0)
    }

    /// Model an M x N x K INT8 GEMM at `queued` descriptors ahead in a batch.
    pub fn gemm_queued(&self, m: u32, n: u32, k: u32, queued: u32) -> TimingBreakdown {
        let macs = u64::from(m)
            .saturating_mul(u64::from(n))
            .saturating_mul(u64::from(k));
        let bytes = u64::from(m)
            .saturating_mul(u64::from(k))
            .saturating_add(u64::from(k).saturating_mul(u64::from(n)))
            .saturating_add(u64::from(m).saturating_mul(u64::from(n)).saturating_mul(4));
        self.finish(macs, bytes, queued)
    }

    /// Model a row softmax of `n` FP32 elements as the only operation.
    pub fn softmax(&self, n: u32) -> TimingBreakdown {
        self.softmax_queued(n, 0)
    }

    /// Model a row softmax of `n` FP32 elements at `queued` descriptors ahead.
    pub fn softmax_queued(&self, n: u32, queued: u32) -> TimingBreakdown {
        let count = u64::from(n);
        // max, subtract, exp, sum, divide: five element operations.
        let macs = count.saturating_mul(5);
        // One FP32 read and one FP32 write per element.
        let bytes = count.saturating_mul(8);
        self.finish(macs, bytes, queued)
    }

    /// Core time of an already-computed breakdown under this model.
    ///
    /// `duration_ns == core_ns() + overhead_ns + stall_ns` always holds.
    pub fn core_ns(&self, breakdown: &TimingBreakdown) -> u64 {
        if self.overlap {
            breakdown.compute_ns.max(breakdown.memory_ns)
        } else {
            breakdown.compute_ns.saturating_add(breakdown.memory_ns)
        }
    }

    fn finish(&self, macs: u64, bytes: u64, queued: u32) -> TimingBreakdown {
        let issue_per_ns =
            u128::from(self.macs_per_cycle) * u128::from(self.clock_hz) / 1_000_000_000;
        let issue_ns = if macs == 0 || issue_per_ns == 0 {
            0
        } else {
            div_ceil_u128(u128::from(macs), issue_per_ns) as u64
        };
        let sram_ns = if bytes == 0 || self.sram_bytes_per_ns == 0 {
            0
        } else {
            div_ceil_u64(bytes, self.sram_bytes_per_ns)
        };
        let compute_ns = issue_ns.max(sram_ns);
        let transfer_ns = if bytes == 0 || self.dma_bytes_per_ns == 0 {
            0
        } else {
            div_ceil_u64(bytes, self.dma_bytes_per_ns)
        };
        let memory_ns = self.dma_latency_ns.saturating_add(transfer_ns);
        let core_ns = if self.overlap {
            compute_ns.max(memory_ns)
        } else {
            compute_ns.saturating_add(memory_ns)
        };
        let stall_ns = if self.queue_depth == 0 || queued < self.queue_depth {
            0
        } else {
            self.dma_latency_ns
        };
        TimingBreakdown {
            macs,
            bytes,
            compute_ns,
            memory_ns,
            overhead_ns: self.queue_overhead_ns,
            stall_ns,
            duration_ns: core_ns
                .saturating_add(self.queue_overhead_ns)
                .saturating_add(stall_ns),
        }
    }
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
    fn gemm_accounts_for_macs_bytes_and_time() {
        let timing = NpuTiming::default();
        let breakdown = timing.gemm(16, 16, 16);
        assert_eq!(breakdown.macs, 16 * 16 * 16);
        assert_eq!(breakdown.bytes, 16 * 16 + 16 * 16 + 16 * 16 * 4);
        // 4096 MACs at 64 MACs/cycle == 64 cycles == 64 ns at 1 GHz.
        assert_eq!(breakdown.compute_ns, 64);
        // 1536 bytes / 25 B/ns, rounded up, plus 100 ns latency.
        assert_eq!(breakdown.memory_ns, 100 + 62);
        assert_eq!(breakdown.overhead_ns, 50);
        assert_eq!(breakdown.stall_ns, 0);
        assert_eq!(breakdown.duration_ns, 162 + 50);
    }

    #[test]
    fn softmax_accounts_for_elements() {
        let timing = NpuTiming::default();
        let breakdown = timing.softmax(256);
        assert_eq!(breakdown.macs, 256 * 5);
        assert_eq!(breakdown.bytes, 256 * 8);
        assert_eq!(breakdown.compute_ns, 20);
        assert_eq!(breakdown.memory_ns, 100 + 82);
        assert_eq!(breakdown.duration_ns, 182 + 50);
    }

    #[test]
    fn breakdown_adds_up_for_both_models() {
        for overlap in [true, false] {
            let timing = NpuTiming {
                overlap,
                ..NpuTiming::default()
            };
            let breakdown = timing.gemm(64, 64, 64);
            assert_eq!(
                breakdown.duration_ns,
                timing.core_ns(&breakdown) + breakdown.overhead_ns + breakdown.stall_ns
            );
        }
    }

    #[test]
    fn overlap_is_not_slower_than_serial() {
        let base = NpuTiming::default();
        let serial = NpuTiming {
            overlap: false,
            ..base
        };
        assert!(base.gemm(64, 64, 64).duration_ns <= serial.gemm(64, 64, 64).duration_ns);
        assert!(base.softmax(256).duration_ns <= serial.softmax(256).duration_ns);
    }

    #[test]
    fn sram_bandwidth_bounds_compute() {
        let timing = NpuTiming {
            sram_bytes_per_ns: 1,
            ..NpuTiming::default()
        };
        let breakdown = timing.gemm(16, 16, 16);
        assert_eq!(breakdown.compute_ns, breakdown.bytes);
        assert!(breakdown.compute_ns > 64);
    }

    #[test]
    fn queue_backpressure_adds_one_latency() {
        let timing = NpuTiming::default();
        let queued_below = timing.gemm_queued(2, 2, 2, timing.queue_depth - 1);
        let queued_at = timing.gemm_queued(2, 2, 2, timing.queue_depth);
        let queued_above = timing.gemm_queued(2, 2, 2, timing.queue_depth + 7);
        assert_eq!(queued_below.stall_ns, 0);
        assert_eq!(queued_at.stall_ns, timing.dma_latency_ns);
        assert_eq!(queued_above.stall_ns, timing.dma_latency_ns);
        assert_eq!(
            queued_at.duration_ns,
            queued_below.duration_ns + timing.dma_latency_ns
        );
    }

    #[test]
    fn fidelity_presets_select_timing() {
        assert!(NpuTiming::for_fidelity(FidelityLevel::Functional).is_none());
        let loose = NpuTiming::for_fidelity(FidelityLevel::Loose).expect("L2 timing");
        let approximate = NpuTiming::for_fidelity(FidelityLevel::Approximate).expect("L3 timing");
        assert!(loose.overlap);
        assert!(!approximate.overlap);
        assert!(approximate.gemm(64, 64, 64).duration_ns > loose.gemm(64, 64, 64).duration_ns);
    }
}
