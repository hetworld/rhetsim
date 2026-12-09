//! Unified component metrics contract.
//!
//! Components expose counters and modeled latencies through the same stable
//! metric names in every model (functional, analytical, loose, ...). Metrics
//! marked `invariant` must match across models for the same workload; they are
//! the cross-check that A4 conformance and the closeout gate rely on.

/// Unit of a metric value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MetricUnit {
    /// A plain count (jobs, descriptors, steps).
    Count,
    /// A byte count.
    Bytes,
    /// Nanoseconds of modeled time.
    Nanoseconds,
    /// Pixels processed.
    Pixels,
    /// Filter taps performed.
    Taps,
}

/// How a metric behaves over the lifetime of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MetricKind {
    /// Monotonically increasing total since reset.
    Counter,
    /// Instantaneous value read at sampling time.
    Gauge,
}

/// Declaration of one metric exposed by a component model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MetricDesc {
    /// Stable contract id, for example `"kpu_steps"`.
    pub name: &'static str,
    /// Unit of the value.
    pub unit: MetricUnit,
    /// Counter or gauge.
    pub kind: MetricKind,
    /// When true the value must be identical across models on the same
    /// workload.
    pub invariant: bool,
    /// Human-readable description for listings and reports.
    pub description: &'static str,
}

/// One sampled metric value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MetricSample {
    /// Contract id matching a [`MetricDesc::name`].
    pub name: &'static str,
    /// Current value.
    pub value: u64,
}

/// Read-only access to a component's declared and current metrics.
///
/// Object-safe so it can be returned from `Unit::metrics_source`.
pub trait MetricsSource: Send + Sync {
    /// Stable metric declarations for this component.
    fn metric_descs(&self) -> &[MetricDesc];
    /// Sample every declared metric.
    fn sample_metrics(&self) -> Vec<MetricSample>;
}

/// Look up one sampled metric by name.
pub fn sample(samples: &[MetricSample], name: &str) -> Option<u64> {
    samples
        .iter()
        .find(|sample| sample.name == name)
        .map(|sample| sample.value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_finds_named_metric() {
        let samples = [MetricSample {
            name: "jobs",
            value: 3,
        }];
        assert_eq!(sample(&samples, "jobs"), Some(3));
        assert_eq!(sample(&samples, "missing"), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn metric_names_serialize_as_stable_strings() {
        let desc = MetricDesc {
            name: "kpu_steps",
            unit: MetricUnit::Count,
            kind: MetricKind::Counter,
            invariant: true,
            description: "replayed KPU steps",
        };
        let json = serde_json::to_value(desc).expect("serialize metric desc");
        assert_eq!(json["unit"], "count");
        assert_eq!(json["kind"], "counter");
        assert_eq!(json["invariant"], true);
    }
}
