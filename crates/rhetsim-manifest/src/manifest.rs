//! Manifest / UnitDesc / BusDesc / BootDesc — 平台声明式描述

use rhetsim_component::ExecutionBinding;
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::backend::timing::{FidelityLevel, TimingKind};
use rhetsim_core::unit::BootStep;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub templates: Vec<UnitDesc>,
    #[serde(default)]
    pub units: Vec<UnitDesc>,
    #[serde(default)]
    pub buses: Vec<BusDesc>,
    #[serde(default)]
    pub boot: BootDesc,
    /// Optional machine-profile data carried through flattening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::profile::ProfileDesc>,
}

/// Requested model fidelity: a user-facing preset or an explicit level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FidelityRequest {
    /// Preset: functional (L0) model.
    Fast,
    /// Preset: loose (L2) model.
    Balanced,
    /// Preset: approximate (L3) model.
    Accurate,
    /// Explicit L0.
    Functional,
    /// Explicit L1.
    Analytical,
    /// Explicit L2.
    Loose,
    /// Explicit L3.
    Approximate,
    /// Explicit L4.
    CycleAccurate,
}

impl FidelityRequest {
    /// Concrete fidelity level selected by this request.
    pub fn level(self) -> FidelityLevel {
        match self {
            Self::Fast | Self::Functional => FidelityLevel::Functional,
            Self::Balanced | Self::Loose => FidelityLevel::Loose,
            Self::Accurate | Self::Approximate => FidelityLevel::Approximate,
            Self::Analytical => FidelityLevel::Analytical,
            Self::CycleAccurate => FidelityLevel::CycleAccurate,
        }
    }

    /// Whether this request is a user-facing preset rather than an explicit
    /// level. Presets degrade to the nearest supported level; explicit levels
    /// are strict.
    pub fn is_preset(self) -> bool {
        matches!(self, Self::Fast | Self::Balanced | Self::Accurate)
    }

    /// Stable name used in manifests, CLI flags and reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Accurate => "accurate",
            Self::Functional => "functional",
            Self::Analytical => "analytical",
            Self::Loose => "loose",
            Self::Approximate => "approximate",
            Self::CycleAccurate => "cycle_accurate",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitDesc {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub backend: BackendKind,
    #[serde(default)]
    pub timing: TimingKind,
    /// Requested model fidelity; `None` uses the component's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fidelity: Option<FidelityRequest>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub config: serde_json::Value,
    #[serde(default)]
    pub sub_units: Vec<UnitDesc>,
    #[serde(default)]
    pub count: Option<CountSpec>,
    /// Optional execution binding override (M2 carries metadata only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionBinding>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CountSpec {
    Fixed(u32),
    Range { from: u32, to: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BusDesc {
    Mem {
        id: String,
        #[serde(default)]
        overlap: bool,
        initiators: Vec<String>,
        targets: Vec<MemTargetDesc>,
    },
    Irq {
        id: String,
        connections: Vec<IrqConnectionDesc>,
    },
    Data {
        id: String,
        producers: Vec<String>,
        consumers: Vec<String>,
    },
    Sync {
        id: String,
        participants: Vec<String>,
        #[serde(default = "default_quantum")]
        time_quantum_ns: u64,
    },
    Pcie {
        id: String,
        root_complex: String,
        endpoints: Vec<PcieEndpointDesc>,
    },
    Reset {
        id: String,
        connections: Vec<ResetConnectionDesc>,
    },
    Power {
        id: String,
        connections: Vec<PowerConnectionDesc>,
    },
    Interconnect {
        id: String,
        addr_mode: String,
        nodes: Vec<String>,
    },
}

impl BusDesc {
    pub fn id(&self) -> &str {
        match self {
            BusDesc::Mem { id, .. }
            | BusDesc::Irq { id, .. }
            | BusDesc::Data { id, .. }
            | BusDesc::Sync { id, .. }
            | BusDesc::Pcie { id, .. }
            | BusDesc::Reset { id, .. }
            | BusDesc::Power { id, .. }
            | BusDesc::Interconnect { id, .. } => id,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            BusDesc::Mem { .. } => "mem",
            BusDesc::Irq { .. } => "irq",
            BusDesc::Data { .. } => "data",
            BusDesc::Sync { .. } => "sync",
            BusDesc::Pcie { .. } => "pcie",
            BusDesc::Reset { .. } => "reset",
            BusDesc::Power { .. } => "power",
            BusDesc::Interconnect { .. } => "interconnect",
        }
    }
}

fn default_quantum() -> u64 {
    1_000_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemTargetDesc {
    pub unit: String,
    pub base: u64,
    pub size: Option<u64>,
    pub visible_to: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrqConnectionDesc {
    /// Source unit id.
    pub from: String,
    /// Sink unit id (an interrupt controller).
    pub to: String,
    /// Source port name; defaults to the source's first `irq_source_descs` entry.
    #[serde(default)]
    pub port: Option<String>,
    /// Sink line number. Required to wire the connection.
    #[serde(default)]
    pub irq: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PcieEndpointDesc {
    pub unit: String,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetConnectionDesc {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PowerConnectionDesc {
    pub controller: String,
    pub target: String,
    pub domain: String,
}

/// One boot asset a [`BootDesc`] can declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootAssetKind {
    /// Boot firmware (for example OpenSBI).
    Firmware,
    /// Kernel image.
    Kernel,
    /// Initial ramdisk.
    Initrd,
    /// Device tree blob.
    Dtb,
}

impl BootAssetKind {
    /// Stable manifest/CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Firmware => "firmware",
            Self::Kernel => "kernel",
            Self::Initrd => "initrd",
            Self::Dtb => "dtb",
        }
    }
}

/// Borrowed declaration of one boot asset.
#[derive(Debug, Clone, Copy)]
pub struct BootAssetRef<'a> {
    /// Asset kind.
    pub kind: BootAssetKind,
    /// Declared path, if any.
    pub path: Option<&'a str>,
    /// Declared load address, if any.
    pub addr: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BootDesc {
    #[serde(default)]
    pub firmware: Option<String>,
    #[serde(default)]
    pub firmware_addr: Option<u64>,
    #[serde(default)]
    pub kernel: Option<String>,
    #[serde(default)]
    pub kernel_addr: Option<u64>,
    #[serde(default)]
    pub initrd: Option<String>,
    #[serde(default)]
    pub initrd_addr: Option<u64>,
    #[serde(default)]
    pub dtb: Option<String>,
    #[serde(default)]
    pub dtb_addr: Option<u64>,
    #[serde(default)]
    pub append: Option<String>,
    #[serde(default)]
    pub sequence: Vec<BootStep>,
}

impl BootDesc {
    /// Whether no asset, address, append string or sequence is declared.
    pub fn is_empty(&self) -> bool {
        self.firmware.is_none()
            && self.firmware_addr.is_none()
            && self.kernel.is_none()
            && self.kernel_addr.is_none()
            && self.initrd.is_none()
            && self.initrd_addr.is_none()
            && self.dtb.is_none()
            && self.dtb_addr.is_none()
            && self.append.is_none()
            && self.sequence.is_empty()
    }

    /// Declared assets in firmware/kernel/initrd/dtb order.
    pub fn assets(&self) -> [BootAssetRef<'_>; 4] {
        [
            BootAssetRef {
                kind: BootAssetKind::Firmware,
                path: self.firmware.as_deref(),
                addr: self.firmware_addr,
            },
            BootAssetRef {
                kind: BootAssetKind::Kernel,
                path: self.kernel.as_deref(),
                addr: self.kernel_addr,
            },
            BootAssetRef {
                kind: BootAssetKind::Initrd,
                path: self.initrd.as_deref(),
                addr: self.initrd_addr,
            },
            BootAssetRef {
                kind: BootAssetKind::Dtb,
                path: self.dtb.as_deref(),
                addr: self.dtb_addr,
            },
        ]
    }
}
