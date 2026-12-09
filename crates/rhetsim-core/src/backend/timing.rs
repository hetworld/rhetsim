//! TimingModel / TimingKind — 时序模型接口
//!
//! 与 ExecutionBackend 正交，描述 Unit 如何参与全局时间推进。

use crate::error::OmniResult;

/// 时序模型接口 — 由 SyncBus 协调混合精度仿真。
///
/// `next_event_ns` 返回绝对仿真时间；`None` 表示当前没有待处理事件。
/// L0 功能模型应返回 `None`（`TimingKind::Untimed`）。
pub trait TimingModel: Send + Sync {
    /// Unit 请求推进到的下一个绝对时间点。
    fn next_event_ns(&self) -> Option<u64>;

    /// 通知 Unit 时间已推进到 `now_ns`
    fn advance(&mut self, now_ns: u64) -> OmniResult<()>;

    /// 时序精度类型
    fn timing_kind(&self) -> TimingKind;

    /// Take the completion/IRQ events raised since the last call.
    ///
    /// Event-driven drivers use this to wake CPUs after time advances. Models
    /// without observable events keep the default of zero.
    fn take_events(&mut self) -> u32 {
        0
    }
}

/// 时序精度级别
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum TimingKind {
    /// 无时序（功能仿真，默认）
    #[default]
    Untimed,
    /// 松散时序（事件驱动，误差在时间量子内）
    Loose,
    /// 周期精确（每周期精确建模）
    CycleAccurate,
}

/// 组件模型的保真等级。
///
/// 组件描述符声明支持哪些等级，Manifest 选择本次使用哪一个；运行时报告
/// 实际等级。`Functional`（L0）始终是默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FidelityLevel {
    /// L0：只保证功能等价，不建模时间。
    #[default]
    Functional,
    /// L1：解析式延迟/带宽，无事件调度。
    Analytical,
    /// L2：松散时序，事件驱动，误差在时间量子内。
    Loose,
    /// L3：近似周期模型，关键路径近似。
    Approximate,
    /// L4：周期精确。
    CycleAccurate,
}

impl FidelityLevel {
    /// Stable name used in manifests, CLI flags and reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Functional => "functional",
            Self::Analytical => "analytical",
            Self::Loose => "loose",
            Self::Approximate => "approximate",
            Self::CycleAccurate => "cycle_accurate",
        }
    }
}
