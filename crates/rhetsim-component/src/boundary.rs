//! Boundary contract types shared by manifests, the realizer and the CLI.
//!
//! A boundary is the only interaction surface between two domains.  It is
//! owned by the platform (or, later, by a composite component), not by either
//! domain; its side views are registered in the domains.  F1.5 implements the
//! `Channel` kind with address windows, IRQ routes, shared state and
//! synchronous ordering.  The capability bits for DMA and power control are
//! reserved but not produced by any kind yet.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Platform-unique boundary identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundaryId(String);

impl BoundaryId {
    /// Create a boundary id.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrow the id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BoundaryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Side of a two-sided boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundarySideId {
    /// First side (A).
    A,
    /// Second side (B).
    B,
}

impl BoundarySideId {
    /// Array index of this side.
    pub fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }

    /// The other side.
    pub fn peer(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// Stable lower-case name used by CLI output and diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

/// Boundary capability bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BoundaryCapabilities(u8);

impl BoundaryCapabilities {
    /// Address windows into the boundary shared state.
    pub const ADDRESS_WINDOW: Self = Self(1 << 0);
    /// IRQ routes between the two sides.
    pub const IRQ_ROUTE: Self = Self(1 << 1);
    /// Boundary-owned shared registers/queues.
    pub const SHARED_STATE: Self = Self(1 << 2);
    /// Explicit cross-scope ordering mode.
    pub const SYNC: Self = Self(1 << 3);
    /// DMA requester/translation port (reserved, F1.5 does not implement it).
    pub const DMA_PORT: Self = Self(1 << 4);
    /// Power-control requests (reserved, F1.5 does not implement it).
    pub const POWER_CONTROL: Self = Self(1 << 5);

    /// Test whether all bits in `other` are present.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Stable capability names, in a fixed order.
    pub fn names(self) -> Vec<&'static str> {
        const NAMES: [(BoundaryCapabilities, &str); 6] = [
            (BoundaryCapabilities::ADDRESS_WINDOW, "address_window"),
            (BoundaryCapabilities::IRQ_ROUTE, "irq_route"),
            (BoundaryCapabilities::SHARED_STATE, "shared_state"),
            (BoundaryCapabilities::SYNC, "sync"),
            (BoundaryCapabilities::DMA_PORT, "dma_port"),
            (BoundaryCapabilities::POWER_CONTROL, "power_control"),
        ];
        NAMES
            .iter()
            .filter(|(cap, _)| self.contains(*cap))
            .map(|(_, name)| *name)
            .collect()
    }
}

impl std::ops::BitOr for BoundaryCapabilities {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Boundary implementation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryKind {
    /// MMIO windows plus shared state and bidirectional IRQ routes.
    Channel,
}

impl BoundaryKind {
    /// Stable manifest/CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Channel => "channel",
        }
    }

    /// Capabilities supported by this kind.
    pub fn capabilities(self) -> BoundaryCapabilities {
        match self {
            Self::Channel => {
                BoundaryCapabilities::ADDRESS_WINDOW
                    | BoundaryCapabilities::IRQ_ROUTE
                    | BoundaryCapabilities::SHARED_STATE
                    | BoundaryCapabilities::SYNC
            }
        }
    }
}

/// Runtime lifecycle state of a boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryState {
    /// Constructed but not yet wired into both domains.
    Created,
    /// Both side views are registered and the boundary accepts requests.
    Armed,
    /// Requests are quiesced; shared state is retained.
    Quiesced,
}

impl BoundaryState {
    /// Stable lower-case name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Armed => "armed",
            Self::Quiesced => "quiesced",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_capabilities_cover_the_f1_5_surface() {
        let caps = BoundaryKind::Channel.capabilities();
        assert!(caps.contains(BoundaryCapabilities::ADDRESS_WINDOW));
        assert!(caps.contains(BoundaryCapabilities::IRQ_ROUTE));
        assert!(caps.contains(BoundaryCapabilities::SHARED_STATE));
        assert!(caps.contains(BoundaryCapabilities::SYNC));
        assert!(!caps.contains(BoundaryCapabilities::DMA_PORT));
        assert!(!caps.contains(BoundaryCapabilities::POWER_CONTROL));
        assert_eq!(
            caps.names(),
            vec!["address_window", "irq_route", "shared_state", "sync"]
        );
        assert_eq!(BoundaryKind::Channel.name(), "channel");
    }

    #[test]
    fn side_ids_have_stable_indices_and_peers() {
        assert_eq!(BoundarySideId::A.index(), 0);
        assert_eq!(BoundarySideId::B.index(), 1);
        assert_eq!(BoundarySideId::A.peer(), BoundarySideId::B);
        assert_eq!(BoundarySideId::B.peer(), BoundarySideId::A);
        assert_eq!(BoundarySideId::A.name(), "a");
        assert_eq!(BoundarySideId::B.name(), "b");
    }

    #[test]
    fn boundary_id_and_state_names_are_stable() {
        let id = BoundaryId::new("mbox0");
        assert_eq!(id.as_str(), "mbox0");
        assert_eq!(id.to_string(), "mbox0");
        assert_eq!(BoundaryState::Created.name(), "created");
        assert_eq!(BoundaryState::Armed.name(), "armed");
        assert_eq!(BoundaryState::Quiesced.name(), "quiesced");
    }
}
