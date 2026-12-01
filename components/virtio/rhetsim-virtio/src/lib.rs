//! VirtIO device framework.
//!
//! `pci` contains the virtio-pci (modern, MSI-X) transport, `mmio` the modern
//! virtio-mmio (version 2) transport, and `virtqueue` the split virtqueue
//! engine they share. Device backends live in `rhetsim-virtio-net`,
//! `rhetsim-virtio-blk`, `rhetsim-virtio-console` and `rhetsim-virtio-rng`.
//! `console` keeps the legacy MMIO console stub used by the heterogeneous
//! reference platforms.

pub fn register() {}

/// Callback used by host-side readers to make a vCPU poll a receive queue.
pub trait RxKicker: Send + Sync {
    fn kick(&self);
}

/// A kicker for devices whose receive queue is fed synchronously.
pub struct NullKicker;

impl RxKicker for NullKicker {
    fn kick(&self) {}
}

mod console;
pub mod mmio;
pub mod pci;
pub mod virtqueue;

pub use console::VirtioConsole;
pub use mmio::{VirtioMmio, VIRTIO_MMIO_SIZE};
pub use pci::{VirtioBackend, VirtioDesc, VirtioPci, VIRTIO_F_VERSION_1, VIRTIO_NET_F_MAC};
