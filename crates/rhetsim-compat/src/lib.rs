//! QEMU command-line and QMP compatibility layer (L4).
//!
//! The QMP server is implemented and tested but not yet wired into
//! `rhetsim-cli`; see the roadmap.

pub mod cli;
pub mod qmp;
