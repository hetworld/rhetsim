//! DTB construction from platform manifests.
//!
//! The generic FDT parser/serializer lives in `rhetsim-fdt`; this crate maps a
//! loaded [`rhetsim_manifest::Manifest`] to the device tree a machine boots.

mod builder;

pub use builder::{
    read_dtb, CpuProfileSource, DtbBuilder, DtbError, DtbOptions, RiscvProfileSource,
};
