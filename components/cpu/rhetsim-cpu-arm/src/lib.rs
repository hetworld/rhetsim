//! AArch64 CPU component
pub fn register() {}
pub mod cpu;
pub mod mmu;

// The instruction decoder and the TCG frontend live with the TCG crate.
pub use rhetsim_tcg::frontends::arm::decode;
