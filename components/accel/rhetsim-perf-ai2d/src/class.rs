//! Component class and model family for the K230 AI2D engine.
//!
//! The functional model and the count-only performance model share the same
//! register window and IRQ contract. Fidelity selects the implementation.

use crate::timing::Ai2dTiming;
use crate::Ai2dPerf;
use rhetsim_accel_ai2d::Ai2d;
use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc, ModelGuarantees,
};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_component::{ComponentBuildCtx, MetricDesc, MetricKind, MetricUnit};

/// Canonical manifest kind.
pub const KIND: &str = "rhetsim-accel-ai2d";

/// Metrics exposed by every AI2D model.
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

/// Typed manifest configuration for the AI2D.
#[derive(
    Debug, Clone, Default, serde::Deserialize, serde::Serialize, rhetsim_component::ComponentConfig,
)]
pub struct Ai2dConfig {
    /// MMIO base; the memory map owns placement.
    #[serde(default)]
    pub base: Option<u64>,
    /// DMA initiator id.
    #[serde(default)]
    pub initiator_id: Option<u32>,
}

fn build_ai2d(ctx: &ComponentBuildCtx<'_>, level: FidelityLevel) -> OmniResult<Box<dyn Unit>> {
    let config = ctx.config::<Ai2dConfig>()?;
    let base = config.base.unwrap_or(0x8040_0C00);
    let initiator = config.initiator_id.unwrap_or(3);
    if level == FidelityLevel::Functional {
        let mut ai2d = Ai2d::new(ctx.id.as_str(), base);
        ai2d.set_initiator(initiator);
        return Ok(Box::new(ai2d));
    }
    let timing = Ai2dTiming::for_fidelity(level)
        .ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "AI2D has no timing model for fidelity '{}'",
                level.name()
            ))
        })?
        .with_config(ctx.config);
    let mut ai2d = Ai2dPerf::with_clock(
        ctx.id.as_str(),
        base,
        timing,
        ctx.clock(),
        100,
        rhetsim_component::rhetsim_core::backend::timing::TimingKind::Loose,
    );
    ai2d.set_initiator(initiator);
    Ok(Box::new(ai2d))
}

/// Component class for both AI2D models.
pub fn ai2d_class() -> Result<ComponentClass, ComponentError> {
    let models = [
        ModelDesc::new("functional", FidelityLevel::Functional)
            .guarantees(ModelGuarantees::FUNCTIONAL)
            .metrics(AI2D_METRICS),
        ModelDesc::new("performance-analytical", FidelityLevel::Analytical)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(AI2D_METRICS),
        ModelDesc::new("performance", FidelityLevel::Loose)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(AI2D_METRICS),
        ModelDesc::new("performance-accurate", FidelityLevel::Approximate)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(AI2D_METRICS),
    ];
    ComponentClass::builder(KIND, ComponentCategory::Accelerator)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE)
        .roles(&[ComponentRole::MmioDevice, ComponentRole::IrqSource])
        .fidelities(&[
            FidelityLevel::Functional,
            FidelityLevel::Analytical,
            FidelityLevel::Loose,
            FidelityLevel::Approximate,
        ])
        .models(&models)
        .config::<Ai2dConfig>()
        .unit_factory(|ctx| build_ai2d(ctx, FidelityLevel::Functional))
        .unit_model_factory(FidelityLevel::Analytical, |ctx| {
            build_ai2d(ctx, FidelityLevel::Analytical)
        })
        .unit_model_factory(FidelityLevel::Loose, |ctx| {
            build_ai2d(ctx, FidelityLevel::Loose)
        })
        .unit_model_factory(FidelityLevel::Approximate, |ctx| {
            build_ai2d(ctx, FidelityLevel::Approximate)
        })
        .build()
}
