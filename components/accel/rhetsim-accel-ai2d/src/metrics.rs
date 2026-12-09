//! Metric contract shared by the functional and performance AI2D models.

use rhetsim_core::metrics::{MetricDesc, MetricKind, MetricUnit};

pub const AI2D_METRICS: &[MetricDesc] = &[
    MetricDesc {
        name: "jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "completed tile jobs",
    },
    MetricDesc {
        name: "failed_jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "jobs rejected as unsupported",
    },
    MetricDesc {
        name: "output_pixels",
        unit: MetricUnit::Pixels,
        kind: MetricKind::Counter,
        invariant: true,
        description: "content pixels written",
    },
    MetricDesc {
        name: "pad_pixels",
        unit: MetricUnit::Pixels,
        kind: MetricKind::Counter,
        invariant: true,
        description: "constant-padding pixels written",
    },
    MetricDesc {
        name: "taps",
        unit: MetricUnit::Taps,
        kind: MetricKind::Counter,
        invariant: true,
        description: "bilinear taps evaluated",
    },
    MetricDesc {
        name: "src_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: true,
        description: "source bytes read",
    },
    MetricDesc {
        name: "dst_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: true,
        description: "destination bytes written",
    },
    MetricDesc {
        name: "dma_reads",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "source row read transactions",
    },
    MetricDesc {
        name: "dma_writes",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "destination row write transactions",
    },
    MetricDesc {
        name: "last_duration_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Gauge,
        invariant: false,
        description: "last modeled batch duration",
    },
];
