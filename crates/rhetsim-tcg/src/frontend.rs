//! TcgFrontend — guest-ISA translation frontend.

use crate::host_backend::TcgHostBackend;
use crate::ir::{CompiledBlock, TcgBlock};

/// A guest instruction-set frontend.
///
/// The frontend owns the guest state layout, the translation-block key and the
/// calling convention used to execute a compiled block. It lowers guest
/// instructions into the shared IR (currently a Cranelift `Function`).
pub trait TcgFrontend {
    type State;
    type Context;
    type Key: Copy + Eq + std::hash::Hash;

    fn arch_name(&self) -> &'static str;

    /// Slot in the engine's direct-mapped fast TB cache.
    fn cache_index(key: &Self::Key) -> usize;

    /// Translate the block selected by `key` into host-neutral IR.
    fn translate<B: TcgHostBackend>(
        &mut self,
        backend: &mut B,
        key: Self::Key,
        fetch: &dyn Fn(u64) -> Result<u64, (u64, u64)>,
    ) -> Option<TcgBlock>;

    /// Execute a compiled block. The frontend owns the native ABI.
    fn execute(&self, block: &CompiledBlock, state: &mut Self::State, context: &mut Self::Context);
}
