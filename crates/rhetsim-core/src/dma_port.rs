//! Boundary-owned DMA port contract (A5).
//!
//! The runtime implementation lives in `rhetsim-component`; this module holds
//! the core-visible lookup so `RealizeCtx` can expose ports to components
//! without a component dependency in `rhetsim-core`.

use crate::security::SecurityWorld;

/// Why a DMA port access could not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmaFault {
    /// No translation covers the IOVA.
    Translation(u64),
    /// The translation exists but does not permit the access.
    Permission,
    /// The target bus could not serve the access.
    Target,
    /// The port has no target bus bound yet.
    NotReady,
    /// The port was reset and is disabled.
    Reset,
    /// No port is registered under this id.
    UnknownPort(String),
    /// The port does not support the request.
    NotSupported,
}

impl std::fmt::Display for DmaFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Translation(iova) => write!(f, "translation fault at {iova:#x}"),
            Self::Permission => f.write_str("permission denied"),
            Self::Target => f.write_str("target fault"),
            Self::NotReady => f.write_str("port has no target bus"),
            Self::Reset => f.write_str("port is reset"),
            Self::UnknownPort(id) => write!(f, "unknown DMA port '{id}'"),
            Self::NotSupported => f.write_str("request is not supported"),
        }
    }
}

impl std::error::Error for DmaFault {}

/// Lookup and access for boundary-owned DMA ports.
pub trait DmaPortLookup: Send + Sync {
    /// Read `len` bytes at `iova`, returning the data and the translated PA.
    fn dma_read(
        &self,
        port: &str,
        iova: u64,
        len: usize,
        world: SecurityWorld,
    ) -> Result<(Vec<u8>, u64), DmaFault>;

    /// Write `data` at `iova`, returning the translated PA.
    fn dma_write(
        &self,
        port: &str,
        iova: u64,
        data: &[u8],
        world: SecurityWorld,
    ) -> Result<u64, DmaFault>;

    /// Reset a port's translation state and disable it.
    fn dma_reset(&self, port: &str) -> Result<(), DmaFault>;
}
