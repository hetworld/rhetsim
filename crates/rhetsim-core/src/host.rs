//! Host-side access to a guest memory object.
//!
//! Boot code, dumps and MTTCG need operations that are not part of the guest
//! MMIO contract: raw byte copies, host pointer information and the direct
//! memory handle. Keeping this trait in core lets the catalog expose memory
//! components without leaking concrete types into the CLI.

use crate::error::OmniResult;
use crate::mem::DirectMemory;
use crate::wake::WakeHook;

/// Host-side console view of a UART-like component.
pub trait ConsoleIo: Send + Sync {
    /// Drain bytes produced by the guest.
    fn take_output(&self) -> Vec<u8>;
    /// Queue bytes for the guest to read.
    fn push_input(&self, data: &[u8]);
    /// Whether queued input is pending.
    fn has_input(&self) -> bool;
    /// Mirror guest output directly to the process console.
    fn set_console(&self, enable: bool);
    /// Install or clear the MTTCG wake hint.
    fn set_wake_hook(&self, hook: Option<WakeHook>);
}

/// Host-side view of a guest memory backing store.
pub trait HostMemory: Send + Sync {
    /// Guest physical base address.
    fn base(&self) -> u64;
    /// Backing-store size in bytes.
    fn size(&self) -> u64;
    /// Copy `out.len()` bytes at guest offset `offset`.
    fn read_bytes(&self, offset: u64, out: &mut [u8]) -> OmniResult<()>;
    /// Write bytes at guest offset `offset`.
    fn write_bytes(&self, offset: u64, data: &[u8]) -> OmniResult<()>;
    /// Host pointer, guest base and size of the backing store.
    fn host_info(&self) -> (*mut u8, u64, u64);
    /// Enable the MTTCG raw fast path, if the backing store is suitable.
    fn enable_mttcg_raw(&self) -> Option<DirectMemory>;
}
