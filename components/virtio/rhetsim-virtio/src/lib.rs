//! VirtIO device framework.
//!
//! `pci` contains the virtio-pci (modern, MSI-X) transport and the split
//! virtqueue engine; device backends live in `rhetsim-virtio-net` and
//! `rhetsim-virtio-blk`. `console` keeps the legacy MMIO console stub used by
//! the heterogeneous reference platforms.

pub fn register() {}

mod console;
pub mod pci;

pub use console::VirtioConsole;
pub use pci::{VirtioBackend, VirtioDesc, VirtioPci, VIRTIO_F_VERSION_1, VIRTIO_NET_F_MAC};
