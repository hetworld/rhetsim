//! Component class and model family for the K230 KPU.
//!
//! Both the functional golden model and the count-only performance model
//! implement the same MMIO/IRQ contract under one manifest kind. The class
//! selects the implementation by resolved fidelity, so switching models never
//! changes the manifest beyond `fidelity`.

use crate::timing::KpuTiming;
use crate::KpuPerf;
use rhetsim_accel_kpu::Kpu;
use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc, ModelGuarantees,
};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_component::{ComponentBuildCtx, MetricDesc, MetricKind, MetricUnit};

/// Canonical manifest kind.
pub const KIND: &str = "rhetsim-accel-kpu";

/// Metrics exposed by every KPU model.
pub const KPU_METRICS: &[MetricDesc] = &[
    MetricDesc {
        name: "jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "completed jobs",
    },
    MetricDesc {
        name: "failed_jobs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "jobs rejected by replay or timeout",
    },
    MetricDesc {
        name: "kpu_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: true,
        description: "executed (functional) or replayed (performance) steps",
    },
    MetricDesc {
        name: "last_duration_ns",
        unit: MetricUnit::Nanoseconds,
        kind: MetricKind::Gauge,
        invariant: false,
        description: "last modeled job duration",
    },
    MetricDesc {
        name: "instructions",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "replayed instructions",
    },
    MetricDesc {
        name: "scalar_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "scalar/control instructions",
    },
    MetricDesc {
        name: "control_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "ALU/control/config instructions",
    },
    MetricDesc {
        name: "l2_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "L2/DDR tensor mover instructions",
    },
    MetricDesc {
        name: "conv_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "conv/PU/DM/ACT0 instructions",
    },
    MetricDesc {
        name: "mfu_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "MFU instructions",
    },
    MetricDesc {
        name: "pdp_steps",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "PDP0 instructions",
    },
    MetricDesc {
        name: "macs",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "MAC operations",
    },
    MetricDesc {
        name: "mfu_elements",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "MFU element operations",
    },
    MetricDesc {
        name: "pdp_elements",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "PDP element operations",
    },
    MetricDesc {
        name: "act0_elements",
        unit: MetricUnit::Count,
        kind: MetricKind::Counter,
        invariant: false,
        description: "ACT0 element operations",
    },
    MetricDesc {
        name: "l2_read_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: false,
        description: "L2 tensor read bytes",
    },
    MetricDesc {
        name: "l2_write_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: false,
        description: "L2 tensor write bytes",
    },
    MetricDesc {
        name: "ddr_read_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: false,
        description: "DDR tensor read bytes",
    },
    MetricDesc {
        name: "ddr_write_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: false,
        description: "DDR tensor write bytes",
    },
    MetricDesc {
        name: "fetch_bytes",
        unit: MetricUnit::Bytes,
        kind: MetricKind::Counter,
        invariant: false,
        description: "instruction fetch bytes",
    },
];

/// Typed manifest configuration for the KPU.
#[derive(
    Debug, Clone, Default, serde::Deserialize, serde::Serialize, rhetsim_component::ComponentConfig,
)]
pub struct KpuConfig {
    /// MMIO base; the memory map owns placement.
    #[serde(default)]
    pub base: Option<u64>,
    /// DMA initiator id.
    #[serde(default)]
    pub initiator_id: Option<u32>,
}

fn build_kpu(ctx: &ComponentBuildCtx<'_>, level: FidelityLevel) -> OmniResult<Box<dyn Unit>> {
    let config = ctx.config::<KpuConfig>()?;
    let base = config.base.unwrap_or(0x8040_0000);
    let initiator = config.initiator_id.unwrap_or(2);
    if level == FidelityLevel::Functional {
        let mut kpu = Kpu::new(ctx.id.as_str(), base);
        kpu.set_initiator(initiator);
        return Ok(Box::new(kpu));
    }
    let timing = KpuTiming::for_fidelity(level)
        .ok_or_else(|| {
            OmniError::InvalidConfig(format!(
                "KPU has no timing model for fidelity '{}'",
                level.name()
            ))
        })?
        .with_config(ctx.config);
    let mut kpu = KpuPerf::with_clock(
        ctx.id.as_str(),
        base,
        timing,
        ctx.clock(),
        100,
        rhetsim_component::rhetsim_core::backend::timing::TimingKind::Loose,
    );
    kpu.set_initiator(initiator);
    Ok(Box::new(kpu))
}

/// Component class for both KPU models.
pub fn kpu_class() -> Result<ComponentClass, ComponentError> {
    let models = [
        ModelDesc::new("functional", FidelityLevel::Functional)
            .guarantees(ModelGuarantees::FUNCTIONAL)
            .metrics(KPU_METRICS),
        ModelDesc::new("performance-analytical", FidelityLevel::Analytical)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(KPU_METRICS),
        ModelDesc::new("performance", FidelityLevel::Loose)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(KPU_METRICS),
        ModelDesc::new("performance-accurate", FidelityLevel::Approximate)
            .guarantees(ModelGuarantees::EVENT_TIMED)
            .metrics(KPU_METRICS),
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
        .config::<KpuConfig>()
        .unit_factory(|ctx| build_kpu(ctx, FidelityLevel::Functional))
        .unit_model_factory(FidelityLevel::Analytical, |ctx| {
            build_kpu(ctx, FidelityLevel::Analytical)
        })
        .unit_model_factory(FidelityLevel::Loose, |ctx| {
            build_kpu(ctx, FidelityLevel::Loose)
        })
        .unit_model_factory(FidelityLevel::Approximate, |ctx| {
            build_kpu(ctx, FidelityLevel::Approximate)
        })
        .build()
}
