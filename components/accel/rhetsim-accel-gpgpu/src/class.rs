//! Component class and model family for the GPGPU.
//!
//! Functional and analytical models share one executable/transactional unit;
//! fidelity selects whether kernel completions carry modeled duration.

use crate::cmd_proc::GpgpuTiming;
use crate::Gpgpu;
use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc, ModelGuarantees,
};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::error::OmniResult;
use rhetsim_component::rhetsim_core::mem::MemoryTiming;
use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_component::{ComponentBuildCtx, MetricDesc, MetricKind, MetricUnit};

/// Canonical manifest kind.
pub const KIND: &str = "rhetsim-accel-gpgpu";

/// Metrics exposed by every GPGPU model.
pub const GPGPU_METRICS: &[MetricDesc] = &[
    MetricDesc {
        name: "kernels",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "completed kernels",
    },
    MetricDesc {
        name: "steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "SIMT instructions executed",
    },
    MetricDesc {
        name: "bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: true,
        description: "bytes moved",
    },
    MetricDesc {
        name: "last_duration_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Gauge,
        invariant: false,
        description: "last modeled kernel duration",
    },
];

/// Typed manifest configuration for the GPGPU.
#[derive(
    Debug, Clone, Default, serde::Deserialize, serde::Serialize, rhetsim_component::ComponentConfig,
)]
pub struct GpgpuConfig {
    /// VRAM size in bytes.
    #[serde(default)]
    pub vram_size: Option<u64>,
    /// Core clock in Hz.
    #[serde(default)]
    pub clock_hz: Option<u64>,
    /// Streaming multiprocessors.
    #[serde(default)]
    pub sm_count: Option<u32>,
    /// Warp instructions issued per SM per cycle.
    #[serde(default)]
    pub ipc_per_sm: Option<u32>,
    /// Attached memory latency.
    #[serde(default)]
    pub latency_ns: Option<u64>,
    /// Attached memory bandwidth in GB/s.
    #[serde(default)]
    pub bandwidth_gbps: Option<u64>,
    /// Attached memory queue depth.
    #[serde(default)]
    pub queue_depth: Option<u32>,
}

fn build_gpgpu(ctx: &ComponentBuildCtx<'_>, level: FidelityLevel) -> OmniResult<Box<dyn Unit>> {
    let config = ctx.config::<GpgpuConfig>()?;
    let vram_size = config.vram_size.unwrap_or(64 * 1024) as usize;
    if level == FidelityLevel::Functional {
        return Ok(Box::new(Gpgpu::new(ctx.id.as_str(), vram_size)));
    }
    let timing = GpgpuTiming {
        clock_hz: config.clock_hz.unwrap_or(1_000_000_000),
        sm_count: config.sm_count.unwrap_or(2),
        ipc_per_sm: config.ipc_per_sm.unwrap_or(1),
        memory: MemoryTiming::new(
            config.latency_ns.unwrap_or(80),
            config.bandwidth_gbps.unwrap_or(25),
            config.queue_depth.unwrap_or(16),
        ),
        overlap: level != FidelityLevel::Approximate,
    };
    Ok(Box::new(Gpgpu::with_timing(
        ctx.id.as_str(),
        vram_size,
        timing,
    )))
}

/// Component class for the GPGPU model family.
pub fn gpgpu_class() -> Result<ComponentClass, ComponentError> {
    let models = [
        ModelDesc::new("functional", FidelityLevel::Functional)
            .guarantees(ModelGuarantees::FUNCTIONAL)
            .metrics(GPGPU_METRICS),
        ModelDesc::new("analytical", FidelityLevel::Analytical)
            .guarantees(ModelGuarantees::ACCOUNTING)
            .metrics(GPGPU_METRICS),
        ModelDesc::new("loose", FidelityLevel::Loose)
            .guarantees(ModelGuarantees::ACCOUNTING)
            .metrics(GPGPU_METRICS),
        ModelDesc::new("approximate", FidelityLevel::Approximate)
            .guarantees(ModelGuarantees::ACCOUNTING)
            .metrics(GPGPU_METRICS),
    ];
    ComponentClass::builder(KIND, ComponentCategory::Accelerator)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::EXECUTABLE | UnitCaps::ADDRESSABLE | UnitCaps::TRANSACTIONAL)
        .roles(&[
            ComponentRole::Executable,
            ComponentRole::Memory,
            ComponentRole::TimingModel,
        ])
        .fidelities(&[
            FidelityLevel::Functional,
            FidelityLevel::Analytical,
            FidelityLevel::Loose,
            FidelityLevel::Approximate,
        ])
        .models(&models)
        .config::<GpgpuConfig>()
        .unit_factory(|ctx| build_gpgpu(ctx, FidelityLevel::Functional))
        .unit_model_factory(FidelityLevel::Analytical, |ctx| {
            build_gpgpu(ctx, FidelityLevel::Analytical)
        })
        .unit_model_factory(FidelityLevel::Loose, |ctx| {
            build_gpgpu(ctx, FidelityLevel::Loose)
        })
        .unit_model_factory(FidelityLevel::Approximate, |ctx| {
            build_gpgpu(ctx, FidelityLevel::Approximate)
        })
        .build()
}
