//! Analytical virtio-net data-plane timing model (D4).
//!
//! The model charges a configured link rate for the bytes moved through the
//! VF's queue pair plus a fixed per-frame descriptor/backend overhead and a
//! per-notification (MMIO kick) cost. It does not depend on wall-clock time,
//! so benchmark reports are reproducible.
//!
//! `FidelityLevel::Functional` has no timing model. The loose level overlaps
//! the wire time with the per-frame overhead (a pipelined device); the
//! approximate level serializes them, so it is never faster.

use rhetsim_core::backend::timing::FidelityLevel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetTiming {
    /// Link rate shared by the VF's transmit and receive directions.
    pub link_rate_bps: u64,
    /// Descriptor walk, virtio-net header and backend processing per frame.
    pub per_frame_overhead_ns: u64,
    /// Notify/MMIO kick and queue wakeup cost per batch.
    pub notify_overhead_ns: u64,
    /// Overlap wire time with per-frame overhead (pipelined).
    pub overlap: bool,
}

impl NetTiming {
    /// A 10 Gb/s VF with 120 ns per-frame overhead and a 500 ns kick.
    pub fn default_10g() -> Self {
        Self {
            link_rate_bps: 10_000_000_000,
            per_frame_overhead_ns: 120,
            notify_overhead_ns: 500,
            overlap: true,
        }
    }

    /// Timing model for a fidelity level; `None` is the functional model.
    pub fn for_fidelity(level: FidelityLevel) -> Option<Self> {
        match level {
            FidelityLevel::Functional => None,
            FidelityLevel::Analytical | FidelityLevel::Loose => Some(Self::default_10g()),
            FidelityLevel::Approximate | FidelityLevel::CycleAccurate => Some(Self {
                overlap: false,
                ..Self::default_10g()
            }),
        }
    }

    /// Time to move `bytes` over the link.
    pub fn wire_ns(&self, bytes: u64) -> u64 {
        if self.link_rate_bps == 0 {
            return 0;
        }
        bytes.saturating_mul(8).saturating_mul(1_000_000_000) / self.link_rate_bps
    }

    /// Service time for `frames` frames totalling `bytes`.
    pub fn batch_ns(&self, frames: u64, bytes: u64) -> u64 {
        let wire = self.wire_ns(bytes);
        let overhead = frames.saturating_mul(self.per_frame_overhead_ns);
        let data_ns = if self.overlap {
            wire.max(overhead)
        } else {
            wire.saturating_add(overhead)
        };
        self.notify_overhead_ns.saturating_add(data_ns)
    }

    /// Split the batch cost for reporting.
    pub fn breakdown(&self, frames: u64, bytes: u64) -> (u64, u64, u64) {
        let wire = self.wire_ns(bytes);
        let overhead = frames.saturating_mul(self.per_frame_overhead_ns);
        let data_ns = if self.overlap {
            wire.max(overhead)
        } else {
            wire.saturating_add(overhead)
        };
        (wire, overhead, data_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functional_has_no_timing() {
        assert!(NetTiming::for_fidelity(FidelityLevel::Functional).is_none());
    }

    #[test]
    fn serial_is_never_faster_than_overlapped() {
        let balanced = NetTiming::for_fidelity(FidelityLevel::Loose).unwrap();
        let accurate = NetTiming::for_fidelity(FidelityLevel::Approximate).unwrap();
        for (frames, bytes) in [(1, 64), (8, 8 * 1514), (64, 64 * 64)] {
            assert!(
                accurate.batch_ns(frames, bytes) >= balanced.batch_ns(frames, bytes),
                "frames={frames} bytes={bytes}"
            );
        }
    }

    #[test]
    fn wire_time_matches_the_link_rate() {
        let timing = NetTiming::default_10g();
        assert_eq!(timing.wire_ns(10_000_000_000 / 8), 1_000_000_000);
        assert_eq!(timing.wire_ns(1250), 1000);
        assert_eq!(
            timing.batch_ns(0, 0),
            timing.notify_overhead_ns,
            "an empty batch still pays the kick"
        );
    }
}
