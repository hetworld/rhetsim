//! rhetsim-core — RhetSim L1+L2 接口定义
//!
//! 零业务依赖（仅允许 std + thiserror + bitflags）。
//! 所有其他 crate 的唯一共同依赖。

pub mod backend;
pub mod bus;
pub mod checker;
pub mod coherence;
pub mod dataflow;
pub mod diag;
pub mod dma_port;
pub mod error;
pub mod function_reset;
pub mod host;
pub mod iommu;
pub mod irq;
pub mod mem;
pub mod mem_handle;
pub mod memory_model;
pub mod metrics;
pub mod network;
pub mod registry;
pub mod security;
pub mod snapshot;
pub mod time;
pub mod unit;
pub mod wake;

/// 常用类型重导出
pub mod prelude {
    pub use crate::backend::execution::ExecutionBackend;
    pub use crate::backend::timing::{TimingKind, TimingModel};
    pub use crate::backend::transaction::{Completion, CompletionStatus, Request, RequestOp};
    pub use crate::bus::timing_coordinator::{SharedTimingModel, TimingAdvance, TimingCoordinator};
    pub use crate::checker::{Checker, CheckerMode, MemChecker, Violation};
    pub use crate::dataflow::{DataDesc, DataEndpoint, DataOp};
    pub use crate::dma_port::{DmaFault, DmaPortLookup};
    pub use crate::error::{OmniError, OmniResult};
    pub use crate::function_reset::{FunctionResetLookup, FunctionResetSink};
    pub use crate::host::{ConsoleIo, HostMemory};
    pub use crate::iommu::{DeviceId, DomainId, Iommu, IommuAccess, IommuPerms, IrqRemapTable};
    pub use crate::irq::{IrqLine, IrqLineSource, IrqSink, IrqSource, MsiSender};
    pub use crate::mem::{MemAccess, MemAccessSize, MemAttrs, MemSpace, MemTarget, MemoryTiming};
    pub use crate::memory_model::{FenceKind, MemoryModel};
    pub use crate::metrics::{MetricDesc, MetricKind, MetricSample, MetricUnit, MetricsSource};
    pub use crate::registry::UnitRegistry;
    pub use crate::snapshot::{PlatformSnapshot, UnitSnapshot};
    pub use crate::time::{
        ClockDomain, EventId, HostTimeBridge, Timeline, TimelineEvent, TimelineHandle,
        TimelineSummary, VirtualClock,
    };
    pub use crate::unit::{BootSide, BootStep, RealizeCtx, Unit, UnitCaps, UnitId};
}
