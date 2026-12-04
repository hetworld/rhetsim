//! Transaction / completion interface — unified submit/completion semantics.
//!
//! L0 functional components keep their synchronous fast paths
//! (`MemBus::read/write`, `IrqLine::raise/lower`). Components that can model
//! service time expose a [`TransactionEngine`]: a [`Request`] is submitted and
//! a [`Completion`] reports status, modeled time and functional work units
//! separately. Keeping work units out of `duration_ns` is deliberate — a
//! functional step count must never be silently interpreted as nanoseconds.

use crate::bus::mem_bus::MemBus;
use crate::error::{OmniError, OmniResult};
use crate::irq::IrqLine;
use crate::mem::MemAccessSize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Unique id of a submitted request within one engine.
pub type TransactionId = u64;

/// Operation carried by a [`Request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOp {
    /// Read from a memory bus.
    MemRead {
        /// Guest physical address.
        addr: u64,
        /// Access width.
        size: MemAccessSize,
        /// Initiator id used for `visible_to` filtering.
        initiator: u32,
    },
    /// Write to a memory bus.
    MemWrite {
        /// Guest physical address.
        addr: u64,
        /// Access width.
        size: MemAccessSize,
        /// Value to write.
        value: u64,
        /// Initiator id used for `visible_to` filtering.
        initiator: u32,
    },
    /// Copy `len` bytes from `src` to `dst`.
    DmaCopy {
        /// Source address.
        src: u64,
        /// Destination address.
        dst: u64,
        /// Transfer length in bytes.
        len: u64,
    },
    /// Raise or lower a bound interrupt line.
    Irq {
        /// `true` raises the line, `false` lowers it.
        level: bool,
    },
    /// Accelerator command with an engine-specific opcode.
    Accel {
        /// Engine-specific command opcode.
        opcode: u32,
        /// Command arguments.
        args: [u64; 4],
    },
    /// Launch an accelerator kernel.
    Kernel {
        /// Kernel entry address.
        entry: u64,
        /// Grid dimensions `(x, y, z)`.
        grid: [u32; 3],
        /// Block dimensions `(x, y, z)`.
        block: [u32; 3],
        /// Argument pointer reserved for the kernel ABI.
        args: u64,
    },
}

/// A unit of work submitted to a [`TransactionEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// Operation to execute.
    pub op: RequestOp,
    /// Virtual time at which the request is submitted.
    pub submit_time_ns: u64,
}

impl Request {
    /// Create a request submitted at virtual time zero.
    pub fn new(op: RequestOp) -> Self {
        Self {
            op,
            submit_time_ns: 0,
        }
    }

    /// Set the virtual submission time.
    pub fn at(mut self, submit_time_ns: u64) -> Self {
        self.submit_time_ns = submit_time_ns;
        self
    }
}

impl From<RequestOp> for Request {
    fn from(op: RequestOp) -> Self {
        Self::new(op)
    }
}

/// Error reported by a completed transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionError {
    /// Address is not mapped.
    Unmapped(u64),
    /// Access width is invalid.
    InvalidSize,
    /// Access is outside the target range.
    OutOfRange,
    /// Operation is not supported by this engine.
    Unsupported,
    /// Internal engine error.
    Internal,
}

impl TransactionError {
    /// Stable name used in reports and logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unmapped(_) => "unmapped",
            Self::InvalidSize => "invalid_size",
            Self::OutOfRange => "out_of_range",
            Self::Unsupported => "unsupported",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for TransactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unmapped(addr) => write!(f, "unmapped address {addr:#x}"),
            Self::InvalidSize => f.write_str("invalid access size"),
            Self::OutOfRange => f.write_str("access out of range"),
            Self::Unsupported => f.write_str("unsupported transaction"),
            Self::Internal => f.write_str("internal transaction error"),
        }
    }
}

/// Completion status of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    /// Request completed successfully.
    Ok,
    /// Request completed with an error.
    Error(TransactionError),
}

/// Result of a submitted [`Request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    /// Id assigned by the engine.
    pub id: TransactionId,
    /// Completion status.
    pub status: CompletionStatus,
    /// Virtual time at which the request was submitted.
    pub submit_time_ns: u64,
    /// Virtual time at which the request completed.
    pub time_ns: u64,
    /// Modeled service time in nanoseconds.
    pub duration_ns: u64,
    /// Functional work units (bytes, elements or SIMT steps).
    pub work_units: u64,
    /// Read data, result word or correlation value.
    pub value: u64,
}

impl Completion {
    /// Build a successful completion.
    pub fn ok(
        id: TransactionId,
        request: Request,
        duration_ns: u64,
        work_units: u64,
        value: u64,
    ) -> Self {
        Self {
            id,
            status: CompletionStatus::Ok,
            submit_time_ns: request.submit_time_ns,
            time_ns: request.submit_time_ns.saturating_add(duration_ns),
            duration_ns,
            work_units,
            value,
        }
    }

    /// Build a failed completion. Errors complete immediately.
    pub fn error(id: TransactionId, request: Request, error: TransactionError) -> Self {
        Self {
            id,
            status: CompletionStatus::Error(error),
            submit_time_ns: request.submit_time_ns,
            time_ns: request.submit_time_ns,
            duration_ns: 0,
            work_units: 0,
            value: 0,
        }
    }

    /// Whether the request completed successfully.
    pub fn is_ok(&self) -> bool {
        matches!(self.status, CompletionStatus::Ok)
    }

    /// Error code when the request failed.
    pub fn error_code(&self) -> Option<TransactionError> {
        match self.status {
            CompletionStatus::Ok => None,
            CompletionStatus::Error(error) => Some(error),
        }
    }
}

/// Id allocation and completion queue shared by component engines.
///
/// A synchronous [`TransactionEngine::submit`] call executes immediately and
/// does not touch the queue; [`TransactionEngine::submit_async`] pushes the
/// completion here for later polling.
#[derive(Debug, Default)]
pub struct CompletionQueue {
    next_id: AtomicU64,
    completions: Mutex<VecDeque<Completion>>,
}

impl CompletionQueue {
    /// Create an empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate the next transaction id.
    pub fn next_id(&self) -> TransactionId {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Execute a request synchronously under a fresh id.
    pub fn complete_now<F>(&self, request: Request, execute: F) -> OmniResult<Completion>
    where
        F: FnOnce(TransactionId, Request) -> OmniResult<Completion>,
    {
        let id = self.next_id();
        execute(id, request)
    }

    /// Execute a request and queue its completion for polling.
    pub fn queue_now<F>(&self, request: Request, execute: F) -> OmniResult<TransactionId>
    where
        F: FnOnce(TransactionId, Request) -> OmniResult<Completion>,
    {
        let id = self.next_id();
        let completion = execute(id, request)?;
        self.push(completion);
        Ok(id)
    }

    /// Append a completion.
    pub fn push(&self, completion: Completion) {
        self.completions
            .lock()
            .expect("completion queue poisoned")
            .push_back(completion);
    }

    /// Remove the oldest completion.
    pub fn pop(&self) -> Option<Completion> {
        self.completions
            .lock()
            .expect("completion queue poisoned")
            .pop_front()
    }

    /// Number of queued completions.
    pub fn pending(&self) -> usize {
        self.completions
            .lock()
            .expect("completion queue poisoned")
            .len()
    }
}

/// Unified submit/completion interface.
///
/// `submit` is the synchronous fast path used by L0 components and tests.
/// `submit_async` / `poll_completion` expose the same completion semantics to
/// timed or concurrently executing engines; L0 engines may complete before the
/// first poll.
pub trait TransactionEngine: Send + Sync {
    /// Execute a request synchronously and return its completion.
    fn submit(&self, request: Request) -> OmniResult<Completion>;

    /// Submit a request for asynchronous completion.
    fn submit_async(&self, request: Request) -> OmniResult<TransactionId> {
        let _ = request;
        Err(OmniError::NotSupported("asynchronous transactions"))
    }

    /// Return the next completed asynchronous request, if any.
    fn poll_completion(&self) -> Option<Completion> {
        None
    }

    /// Number of asynchronous requests waiting to be polled.
    fn pending(&self) -> usize {
        0
    }
}

/// Map a bus error to a completion error code.
pub fn transaction_error(error: &OmniError) -> TransactionError {
    match error {
        OmniError::AddressNotMapped(addr) => TransactionError::Unmapped(*addr),
        OmniError::InvalidAccessSize(_) => TransactionError::InvalidSize,
        OmniError::NotSupported(_) => TransactionError::Unsupported,
        _ => TransactionError::Internal,
    }
}

/// Reference memory transaction engine over a [`MemBus`].
pub struct MemTransaction {
    bus: Arc<MemBus>,
    queue: CompletionQueue,
}

impl MemTransaction {
    /// Create an engine over `bus`.
    pub fn new(bus: Arc<MemBus>) -> Self {
        Self {
            bus,
            queue: CompletionQueue::new(),
        }
    }

    /// The underlying bus.
    pub fn bus(&self) -> &MemBus {
        &self.bus
    }

    fn execute(&self, id: TransactionId, request: Request) -> OmniResult<Completion> {
        match request.op {
            RequestOp::MemRead {
                addr,
                size,
                initiator,
            } => match self.bus.read(addr, size, initiator) {
                Ok(value) => Ok(Completion::ok(id, request, 0, size as u64, value)),
                Err(error) => Ok(Completion::error(id, request, transaction_error(&error))),
            },
            RequestOp::MemWrite {
                addr,
                size,
                value,
                initiator,
            } => match self.bus.write(addr, size, value, initiator) {
                Ok(()) => Ok(Completion::ok(id, request, 0, size as u64, 0)),
                Err(error) => Ok(Completion::error(id, request, transaction_error(&error))),
            },
            _ => Err(OmniError::NotSupported("memory transaction op")),
        }
    }
}

impl TransactionEngine for MemTransaction {
    fn submit(&self, request: Request) -> OmniResult<Completion> {
        self.queue
            .complete_now(request, |id, request| self.execute(id, request))
    }

    fn submit_async(&self, request: Request) -> OmniResult<TransactionId> {
        self.queue
            .queue_now(request, |id, request| self.execute(id, request))
    }

    fn poll_completion(&self) -> Option<Completion> {
        self.queue.pop()
    }

    fn pending(&self) -> usize {
        self.queue.pending()
    }
}

/// Reference interrupt transaction engine over a bound [`IrqLine`].
pub struct IrqTransaction {
    line: IrqLine,
    queue: CompletionQueue,
}

impl IrqTransaction {
    /// Create an engine over `line`.
    pub fn new(line: IrqLine) -> Self {
        Self {
            line,
            queue: CompletionQueue::new(),
        }
    }

    /// The underlying line.
    pub fn line(&self) -> &IrqLine {
        &self.line
    }

    fn execute(&self, id: TransactionId, request: Request) -> OmniResult<Completion> {
        match request.op {
            RequestOp::Irq { level } => {
                let result = if level {
                    self.line.raise()
                } else {
                    self.line.lower()
                };
                match result {
                    Ok(()) => Ok(Completion::ok(id, request, 0, 1, self.line.irq_num as u64)),
                    Err(error) => Ok(Completion::error(id, request, transaction_error(&error))),
                }
            }
            _ => Err(OmniError::NotSupported("irq transaction op")),
        }
    }
}

impl TransactionEngine for IrqTransaction {
    fn submit(&self, request: Request) -> OmniResult<Completion> {
        self.queue
            .complete_now(request, |id, request| self.execute(id, request))
    }

    fn submit_async(&self, request: Request) -> OmniResult<TransactionId> {
        self.queue
            .queue_now(request, |id, request| self.execute(id, request))
    }

    fn poll_completion(&self) -> Option<Completion> {
        self.queue.pop()
    }

    fn pending(&self) -> usize {
        self.queue.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::IrqSink;
    use crate::mem::{MemAttrs, MemTarget};
    use std::sync::atomic::AtomicU32;

    struct TestRam {
        data: Mutex<Vec<u8>>,
    }

    impl TestRam {
        fn new(size: usize) -> Self {
            Self {
                data: Mutex::new(vec![0; size]),
            }
        }
    }

    impl MemTarget for TestRam {
        fn target_id(&self) -> u32 {
            1
        }

        fn base(&self) -> u64 {
            0x1000
        }

        fn size(&self) -> u64 {
            self.data.lock().expect("test ram poisoned").len() as u64
        }

        fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
            let data = self.data.lock().expect("test ram poisoned");
            let width = size as usize;
            let start = offset as usize;
            if start + width > data.len() {
                return Err(OmniError::AddressNotMapped(offset));
            }
            let mut value = 0u64;
            for (i, byte) in data[start..start + width].iter().enumerate() {
                value |= (*byte as u64) << (8 * i);
            }
            Ok(value)
        }

        fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
            let mut data = self.data.lock().expect("test ram poisoned");
            let width = size as usize;
            let start = offset as usize;
            if start + width > data.len() {
                return Err(OmniError::AddressNotMapped(offset));
            }
            for i in 0..width {
                data[start + i] = (val >> (8 * i)) as u8;
            }
            Ok(())
        }
    }

    fn test_bus() -> Arc<MemBus> {
        let mut bus = MemBus::new("transaction-test");
        bus.map(
            Arc::new(TestRam::new(0x1000)) as Arc<dyn MemTarget>,
            0x1000,
            MemAttrs::rw(),
            None,
        )
        .expect("map test ram");
        Arc::new(bus)
    }

    #[test]
    fn mem_transaction_sync_and_async_match() {
        let engine = MemTransaction::new(test_bus());

        let write = Request::new(RequestOp::MemWrite {
            addr: 0x1000,
            size: MemAccessSize::U32,
            value: 0xDEAD_BEEF,
            initiator: 0,
        })
        .at(10);
        let sync_write = engine.submit(write).expect("sync write");
        assert!(sync_write.is_ok());
        assert_eq!(sync_write.time_ns, 10);
        assert_eq!(sync_write.work_units, 4);

        let read = Request::new(RequestOp::MemRead {
            addr: 0x1000,
            size: MemAccessSize::U32,
            initiator: 0,
        })
        .at(20);
        let async_id = engine.submit_async(read).expect("async read");
        let async_read = engine.poll_completion().expect("async completion");
        assert_eq!(async_read.id, async_id);
        assert_eq!(async_read.value, 0xDEAD_BEEF);
        assert_eq!(async_read.time_ns, 20);
        assert_eq!(engine.pending(), 0);

        let sync_read = engine.submit(read).expect("sync read");
        assert_eq!(sync_read.value, async_read.value);
        assert_eq!(sync_read.work_units, async_read.work_units);
        assert_eq!(sync_read.duration_ns, async_read.duration_ns);
    }

    #[test]
    fn mem_transaction_reports_unmapped() {
        let engine = MemTransaction::new(test_bus());
        let completion = engine
            .submit(Request::new(RequestOp::MemRead {
                addr: 0,
                size: MemAccessSize::U32,
                initiator: 0,
            }))
            .expect("completion");
        assert_eq!(
            completion.status,
            CompletionStatus::Error(TransactionError::Unmapped(0))
        );
        assert_eq!(completion.duration_ns, 0);
    }

    #[derive(Default)]
    struct MockSink {
        raised: AtomicU32,
    }

    impl IrqSink for MockSink {
        fn raise(&self, irq_num: u32) -> OmniResult<()> {
            self.raised.store(irq_num + 1, Ordering::SeqCst);
            Ok(())
        }

        fn lower(&self, _irq_num: u32) -> OmniResult<()> {
            self.raised.store(0, Ordering::SeqCst);
            Ok(())
        }

        fn irq_count(&self) -> u32 {
            8
        }
    }

    #[test]
    fn irq_transaction_sync_and_async_match() {
        let sink = Arc::new(MockSink::default());
        let engine = IrqTransaction::new(IrqLine::new(sink.clone(), 7));

        let raise = engine
            .submit(Request::new(RequestOp::Irq { level: true }))
            .expect("raise");
        assert!(raise.is_ok());
        assert_eq!(raise.value, 7);
        assert_eq!(raise.work_units, 1);
        assert_eq!(sink.raised.load(Ordering::SeqCst), 8);

        let async_id = engine
            .submit_async(Request::new(RequestOp::Irq { level: false }))
            .expect("async lower");
        let lower = engine.poll_completion().expect("lower completion");
        assert_eq!(lower.id, async_id);
        assert_eq!(lower.value, 7);
        assert_eq!(sink.raised.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn completion_queue_ids_are_monotonic() {
        let queue = CompletionQueue::new();
        assert_eq!(queue.next_id(), 1);
        assert_eq!(queue.next_id(), 2);
        assert_eq!(queue.pending(), 0);
    }
}
