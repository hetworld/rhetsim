//! Platform-level helpers built on the manifest and FDT crates.

pub mod dtb;

pub use dtb::{CpuProfileSource, DtbBuilder, DtbError, DtbOptions, RiscvProfileSource};
