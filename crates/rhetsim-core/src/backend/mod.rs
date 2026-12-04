//! Backend 层 — 执行维度与时序维度抽象

pub mod execution;
pub mod timing;
pub mod transaction;

pub use execution::{BackendEvent, BackendKind, DebugBackend, ExecutionBackend, StepResult};
pub use timing::{TimingKind, TimingModel};
pub use transaction::{
    Completion, CompletionQueue, CompletionStatus, IrqTransaction, MemTransaction, Request,
    RequestOp, TransactionEngine, TransactionError, TransactionId,
};
