//! Boundary-owned DMA ports (A5).
//!
//! A DMA port is the only cross-domain data path for a device: the requester
//! side names the domain that issues the accesses, the target side names the
//! domain whose memory bus serves them.  Translation is optional; without a
//! [`TranslationState`] the port is an identity window.
//!
//! The port checks security attributes and `visible_to` filters on the target
//! bus using the requester stream as the initiator id.  v1 completes
//! synchronously and reports faults through [`DmaStatus`].

use crate::boundary::BoundarySideId;
use crate::boundary_ext::TranslationState;
use crate::registry::DomainPath;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::dma_port::{DmaFault, DmaPortLookup};
use rhetsim_core::error::OmniError;
use rhetsim_core::iommu::IommuAccess;
use rhetsim_core::security::SecurityWorld;
use rhetsim_core::unit::{RealizeCtx, UnitId};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Direction of one DMA access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaDirection {
    /// Memory to requester.
    Read,
    /// Requester to memory.
    Write,
}

/// Requester identity of a DMA port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaRequester {
    /// Boundary side that issues the accesses.
    pub side: BoundarySideId,
    /// Domain of that side.
    pub domain: DomainPath,
    /// Device unit when the side names one.
    pub unit: Option<UnitId>,
    /// Requester/stream id used for translation and visibility.
    pub stream: u32,
}

/// One DMA access request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaRequest {
    /// IOVA (or PA for identity ports).
    pub iova: u64,
    /// Access length in bytes.
    pub len: u64,
    /// Access direction.
    pub direction: DmaDirection,
    /// Issuing security world.
    pub world: SecurityWorld,
    /// Caller tag echoed in the completion.
    pub tag: u64,
}

impl DmaRequest {
    /// Build a request with tag zero and the normal world.
    pub fn new(iova: u64, len: u64, direction: DmaDirection) -> Self {
        Self {
            iova,
            len,
            direction,
            world: SecurityWorld::Normal,
            tag: 0,
        }
    }
}

/// Outcome of a DMA access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaStatus {
    /// Access completed.
    Ok,
    /// No translation covers the IOVA.
    TranslationFault,
    /// The translation or security attributes deny the access.
    PermissionDenied,
    /// The target bus could not serve the access.
    TargetFault,
    /// The port has no target bus bound yet.
    NotReady,
    /// The port was reset and is disabled.
    Reset,
    /// The request cannot be represented by this port.
    NotSupported,
}

/// Completion of one DMA access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaCompletion {
    /// Access outcome.
    pub status: DmaStatus,
    /// Bytes transferred.
    pub bytes: u64,
    /// Translated physical address (zero on translation faults).
    pub pa: u64,
    /// Requester identity.
    pub requester: DmaRequester,
    /// Caller tag, echoed.
    pub tag: u64,
}

/// Accumulated port counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DmaPortStats {
    /// Successful reads.
    pub reads: u64,
    /// Successful writes.
    pub writes: u64,
    /// Failed accesses.
    pub faults: u64,
    /// Bytes transferred by successful accesses.
    pub bytes: u64,
}

/// Boundary-owned DMA port.
pub struct DmaPort {
    id: String,
    requester: DmaRequester,
    translation: Option<Arc<TranslationState>>,
    target: RwLock<Option<Arc<MemBus>>>,
    enabled: AtomicBool,
    reads: AtomicU64,
    writes: AtomicU64,
    faults: AtomicU64,
    bytes: AtomicU64,
}

impl DmaPort {
    /// Create a port; `translation` is `None` for identity windows.
    pub fn new(
        id: impl Into<String>,
        requester: DmaRequester,
        translation: Option<Arc<TranslationState>>,
    ) -> Self {
        Self {
            id: id.into(),
            requester,
            translation,
            target: RwLock::new(None),
            enabled: AtomicBool::new(true),
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            faults: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    /// Port id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Requester identity.
    pub fn requester(&self) -> &DmaRequester {
        &self.requester
    }

    /// Shared translation state, if this port translates.
    pub fn translation(&self) -> Option<&Arc<TranslationState>> {
        self.translation.as_ref()
    }

    /// Bind the target domain's memory bus.
    pub fn attach_target(&self, bus: Arc<MemBus>) {
        *self.target.write().expect("DMA port target lock poisoned") = Some(bus);
    }

    /// Whether a target bus is bound.
    pub fn has_target(&self) -> bool {
        self.target
            .read()
            .expect("DMA port target lock poisoned")
            .is_some()
    }

    /// Disable the port and invalidate its translation stream (function
    /// reset scope).
    pub fn reset(&self) {
        self.enabled.store(false, Ordering::Release);
        if let Some(translation) = &self.translation {
            translation.reset_stream(self.requester.stream);
        }
    }

    /// Re-enable a reset port.
    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Whether the port accepts accesses.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Port counters.
    pub fn stats(&self) -> DmaPortStats {
        DmaPortStats {
            reads: self.reads.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            faults: self.faults.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }

    /// Read `request.len` bytes at `request.iova`.
    pub fn read(&self, request: &DmaRequest) -> (DmaCompletion, Vec<u8>) {
        let len = match self.prepare(request.len) {
            Ok(len) => len,
            Err(status) => return (self.fault_status(request, status, 0), Vec::new()),
        };
        // `prepare` succeeded, so a target bus is bound.
        let bus = self.target().expect("DMA port prepared without a target");
        let pa = match self.translate(request, request.len) {
            Ok(pa) => pa,
            Err(status) => return (self.fault_status(request, status, 0), Vec::new()),
        };
        if let Err(status) = self.check_security(&bus, pa, request.world) {
            return (self.fault_status(request, status, pa), Vec::new());
        }
        match bus.read_bytes(pa, len, self.requester.stream) {
            Ok(data) => {
                self.reads.fetch_add(1, Ordering::Relaxed);
                self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                (
                    self.completion(DmaStatus::Ok, data.len() as u64, pa, request.tag),
                    data,
                )
            }
            Err(error) => (
                self.fault_status(request, bus_status(&error), pa),
                Vec::new(),
            ),
        }
    }

    /// Write `data` at `request.iova`.
    pub fn write(&self, request: &DmaRequest, data: &[u8]) -> DmaCompletion {
        if let Err(status) = self.prepare(data.len() as u64) {
            return self.fault_status(request, status, 0);
        }
        let bus = self.target().expect("DMA port prepared without a target");
        let pa = match self.translate(request, data.len() as u64) {
            Ok(pa) => pa,
            Err(status) => return self.fault_status(request, status, 0),
        };
        if let Err(status) = self.check_security(&bus, pa, request.world) {
            return self.fault_status(request, status, pa);
        }
        match bus.write_bytes(pa, data, self.requester.stream) {
            Ok(()) => {
                self.writes.fetch_add(1, Ordering::Relaxed);
                self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                self.completion(DmaStatus::Ok, data.len() as u64, pa, request.tag)
            }
            Err(error) => self.fault_status(request, bus_status(&error), pa),
        }
    }

    /// Submit a request in its declared direction.
    pub fn submit(&self, request: &DmaRequest, data: &[u8]) -> DmaCompletion {
        match request.direction {
            DmaDirection::Read => self.read(request).0,
            DmaDirection::Write => self.write(request, data),
        }
    }

    fn target(&self) -> Option<Arc<MemBus>> {
        self.target
            .read()
            .expect("DMA port target lock poisoned")
            .clone()
    }

    fn prepare(&self, len: u64) -> Result<usize, DmaStatus> {
        if !self.is_enabled() {
            return Err(DmaStatus::Reset);
        }
        if !self.has_target() {
            return Err(DmaStatus::NotReady);
        }
        usize::try_from(len).map_err(|_| DmaStatus::NotSupported)
    }

    fn translate(&self, request: &DmaRequest, len: u64) -> Result<u64, DmaStatus> {
        let Some(translation) = &self.translation else {
            return Ok(request.iova);
        };
        let access = match request.direction {
            DmaDirection::Read => IommuAccess::Read,
            DmaDirection::Write => IommuAccess::Write,
        };
        translation
            .translate(self.requester.stream, request.iova, len, access)
            .map_err(|error| match error {
                OmniError::AddressNotMapped(_) => DmaStatus::TranslationFault,
                OmniError::PermissionDenied(_) => DmaStatus::PermissionDenied,
                _ => DmaStatus::TargetFault,
            })
    }

    fn check_security(&self, bus: &MemBus, pa: u64, world: SecurityWorld) -> Result<(), DmaStatus> {
        match bus.check_security(pa, self.requester.stream, world) {
            Ok(()) => Ok(()),
            Err(error) => Err(bus_status(&error)),
        }
    }

    fn completion(&self, status: DmaStatus, bytes: u64, pa: u64, tag: u64) -> DmaCompletion {
        DmaCompletion {
            status,
            bytes,
            pa,
            requester: self.requester.clone(),
            tag,
        }
    }

    fn fault_status(&self, request: &DmaRequest, status: DmaStatus, pa: u64) -> DmaCompletion {
        self.faults.fetch_add(1, Ordering::Relaxed);
        self.completion(status, 0, pa, request.tag)
    }
}

fn bus_status(error: &OmniError) -> DmaStatus {
    match error {
        OmniError::PermissionDenied(_) | OmniError::SecurityViolation(_, _) => {
            DmaStatus::PermissionDenied
        }
        _ => DmaStatus::TargetFault,
    }
}

/// Registry of boundary-owned DMA ports.
#[derive(Default)]
pub struct DmaPortRegistry {
    ports: BTreeMap<String, Arc<DmaPort>>,
}

impl DmaPortRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `port`, replacing any port with the same id.
    pub fn insert(&mut self, port: Arc<DmaPort>) {
        self.ports.insert(port.id().to_string(), port);
    }

    /// Look up a port by id.
    pub fn get(&self, id: &str) -> Option<Arc<DmaPort>> {
        self.ports.get(id).cloned()
    }

    /// Port ids in order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ports.keys().map(String::as_str)
    }

    /// Number of ports.
    pub fn len(&self) -> usize {
        self.ports.len()
    }

    /// Whether no ports are registered.
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
    }
}

fn status_to_fault(status: DmaStatus, iova: u64) -> DmaFault {
    match status {
        DmaStatus::Ok => unreachable!("successful completion mapped as fault"),
        DmaStatus::TranslationFault => DmaFault::Translation(iova),
        DmaStatus::PermissionDenied => DmaFault::Permission,
        DmaStatus::TargetFault => DmaFault::Target,
        DmaStatus::NotReady => DmaFault::NotReady,
        DmaStatus::Reset => DmaFault::Reset,
        DmaStatus::NotSupported => DmaFault::NotSupported,
    }
}

impl DmaPortLookup for DmaPortRegistry {
    fn dma_read(
        &self,
        port: &str,
        iova: u64,
        len: usize,
        world: SecurityWorld,
    ) -> Result<(Vec<u8>, u64), DmaFault> {
        let Some(port) = self.get(port) else {
            return Err(DmaFault::UnknownPort(port.to_string()));
        };
        let request = DmaRequest {
            iova,
            len: len as u64,
            direction: DmaDirection::Read,
            world,
            tag: 0,
        };
        let (completion, data) = port.read(&request);
        match completion.status {
            DmaStatus::Ok => Ok((data, completion.pa)),
            status => Err(status_to_fault(status, iova)),
        }
    }

    fn dma_write(
        &self,
        port: &str,
        iova: u64,
        data: &[u8],
        world: SecurityWorld,
    ) -> Result<u64, DmaFault> {
        let Some(port) = self.get(port) else {
            return Err(DmaFault::UnknownPort(port.to_string()));
        };
        let request = DmaRequest {
            iova,
            len: data.len() as u64,
            direction: DmaDirection::Write,
            world,
            tag: 0,
        };
        let completion = port.write(&request, data);
        match completion.status {
            DmaStatus::Ok => Ok(completion.pa),
            status => Err(status_to_fault(status, iova)),
        }
    }

    fn dma_reset(&self, port: &str) -> Result<(), DmaFault> {
        let Some(port) = self.get(port) else {
            return Err(DmaFault::UnknownPort(port.to_string()));
        };
        port.reset();
        Ok(())
    }
}

/// Cloneable component-side handle for one boundary-owned DMA port.
#[derive(Clone)]
pub struct DmaPortClient {
    lookup: Arc<dyn DmaPortLookup>,
    id: String,
}

impl DmaPortClient {
    /// Create a client for `id` over `lookup`.
    pub fn new(lookup: Arc<dyn DmaPortLookup>, id: impl Into<String>) -> Self {
        Self {
            lookup,
            id: id.into(),
        }
    }

    /// Resolve a client from a realize context, if it exposes DMA ports.
    pub fn from_ctx(ctx: &RealizeCtx<'_>, id: impl Into<String>) -> Option<Self> {
        ctx.dma_ports
            .as_ref()
            .map(|lookup| Self::new(Arc::clone(lookup), id))
    }

    /// Port id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Read `len` bytes at `iova`.
    pub fn read_bytes(
        &self,
        iova: u64,
        len: usize,
        world: SecurityWorld,
    ) -> Result<Vec<u8>, DmaFault> {
        self.lookup
            .dma_read(&self.id, iova, len, world)
            .map(|(data, _)| data)
    }

    /// Write `data` at `iova`, returning the translated PA.
    pub fn write_bytes(
        &self,
        iova: u64,
        data: &[u8],
        world: SecurityWorld,
    ) -> Result<u64, DmaFault> {
        self.lookup.dma_write(&self.id, iova, data, world)
    }

    /// Read one little-endian u32.
    pub fn read_u32(&self, iova: u64, world: SecurityWorld) -> Result<u32, DmaFault> {
        let data = self.read_bytes(iova, 4, world)?;
        Ok(u32::from_le_bytes(
            data.as_slice().try_into().expect("4-byte read"),
        ))
    }

    /// Write one little-endian u32.
    pub fn write_u32(&self, iova: u64, value: u32, world: SecurityWorld) -> Result<(), DmaFault> {
        self.write_bytes(iova, &value.to_le_bytes(), world)
            .map(|_| ())
    }

    /// Reset the port and invalidate its translation stream.
    pub fn reset(&self) -> Result<(), DmaFault> {
        self.lookup.dma_reset(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::error::OmniResult;
    use rhetsim_core::iommu::{DomainId, IommuPerms};
    use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
    use rhetsim_core::security::MemSecurity;
    use std::sync::RwLock as StdRwLock;

    struct Ram {
        data: StdRwLock<Vec<u8>>,
    }

    impl Ram {
        fn new(size: usize) -> Self {
            Self {
                data: StdRwLock::new(vec![0u8; size]),
            }
        }
    }

    impl MemTarget for Ram {
        fn target_id(&self) -> u32 {
            1
        }
        fn base(&self) -> u64 {
            0
        }
        fn size(&self) -> u64 {
            self.data.read().expect("ram").len() as u64
        }
        fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
            let data = self.data.read().expect("ram");
            let start = offset as usize;
            let mut value = 0u64;
            for index in 0..size as usize {
                value |= u64::from(data[start + index]) << (index * 8);
            }
            Ok(value)
        }
        fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
            let mut data = self.data.write().expect("ram");
            let start = offset as usize;
            for index in 0..size as usize {
                data[start + index] = (value >> (index * 8)) as u8;
            }
            Ok(())
        }
    }

    fn bus_with_ram(security: MemSecurity) -> Arc<MemBus> {
        let mut bus = MemBus::new("sys");
        let mut attrs = MemAttrs::rw();
        attrs.security = security;
        bus.map(Arc::new(Ram::new(0x100)), 0x1000, attrs, None)
            .expect("map ram");
        Arc::new(bus)
    }

    fn requester(stream: u32) -> DmaRequester {
        DmaRequester {
            side: BoundarySideId::B,
            domain: DomainPath::new("dev0"),
            unit: Some(UnitId::new("dev0.npu0")),
            stream,
        }
    }

    fn translating_port(stream: u32) -> (DmaPort, Arc<TranslationState>) {
        let translation = Arc::new(TranslationState::new());
        translation
            .attach(stream, DomainId(stream))
            .expect("attach stream");
        (
            DmaPort::new(
                "dev0.dma0",
                requester(stream),
                Some(Arc::clone(&translation)),
            ),
            translation,
        )
    }

    #[test]
    fn identity_port_reads_and_writes() {
        let port = DmaPort::new("dev0.dma0", requester(7), None);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        let request = DmaRequest::new(0x1000, 4, DmaDirection::Write);
        let completion = port.write(&request, &[1, 2, 3, 4]);
        assert_eq!(completion.status, DmaStatus::Ok);
        assert_eq!(completion.pa, 0x1000);
        assert_eq!(completion.bytes, 4);
        let (completion, data) = port.read(&DmaRequest::new(0x1000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::Ok);
        assert_eq!(data, vec![1, 2, 3, 4]);
        let stats = port.stats();
        assert_eq!(
            (stats.reads, stats.writes, stats.faults, stats.bytes),
            (1, 1, 0, 8)
        );
    }

    #[test]
    fn translation_port_maps_iova() {
        let (port, translation) = translating_port(7);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        translation
            .map(7, 0x8000, 0x9000, 0x1000, IommuPerms::rw())
            .expect("map");
        let completion = port.write(
            &DmaRequest::new(0x8004, 4, DmaDirection::Write),
            &[9, 8, 7, 6],
        );
        assert_eq!(completion.status, DmaStatus::Ok);
        assert_eq!(completion.pa, 0x1004);
        let (completion, data) = port.read(&DmaRequest::new(0x8004, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::Ok);
        assert_eq!(data, vec![9, 8, 7, 6]);
    }

    #[test]
    fn unmapped_iova_is_a_translation_fault() {
        let (port, _translation) = translating_port(7);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        let (completion, data) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::TranslationFault);
        assert!(data.is_empty());
        assert_eq!(port.stats().faults, 1);
    }

    #[test]
    fn write_only_mapping_denies_reads() {
        let (port, translation) = translating_port(7);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        translation
            .map(7, 0x8000, 0x9000, 0x1000, IommuPerms::wo())
            .expect("map");
        let (completion, _) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::PermissionDenied);
    }

    #[test]
    fn target_miss_is_a_target_fault() {
        let (port, translation) = translating_port(7);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        translation
            .map(7, 0x8000, 0x9000, 0x9000, IommuPerms::rw())
            .expect("map");
        let (completion, _) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::TargetFault);
    }

    #[test]
    fn unbound_port_is_not_ready() {
        let port = DmaPort::new("dev0.dma0", requester(7), None);
        let (completion, _) = port.read(&DmaRequest::new(0x1000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::NotReady);
    }

    #[test]
    fn reset_disables_the_port_and_invalidates_its_stream() {
        let (port, translation) = translating_port(7);
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        translation
            .map(7, 0x8000, 0x9000, 0x1000, IommuPerms::rw())
            .expect("map");
        port.reset();
        assert!(!port.is_enabled());
        let (completion, _) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::Reset);
        port.enable();
        let (completion, _) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::TranslationFault);
        translation
            .attach(7, DomainId(7))
            .expect("re-attach after reset");
        let (completion, _) = port.read(&DmaRequest::new(0x8000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::Ok);
    }

    #[test]
    fn secure_memory_rejects_the_normal_world() {
        let port = DmaPort::new("dev0.dma0", requester(7), None);
        port.attach_target(bus_with_ram(MemSecurity::Secure));
        let (completion, _) = port.read(&DmaRequest::new(0x1000, 4, DmaDirection::Read));
        assert_eq!(completion.status, DmaStatus::PermissionDenied);
        let mut request = DmaRequest::new(0x1000, 4, DmaDirection::Read);
        request.world = SecurityWorld::Secure;
        let (completion, _) = port.read(&request);
        assert_eq!(completion.status, DmaStatus::Ok);
    }

    #[test]
    fn registry_and_client_share_one_port() {
        let port = Arc::new(DmaPort::new("dev0.dma0", requester(7), None));
        port.attach_target(bus_with_ram(MemSecurity::NonSecure));
        let mut registry = DmaPortRegistry::new();
        registry.insert(Arc::clone(&port));
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.ids().collect::<Vec<_>>(), vec!["dev0.dma0"]);
        let lookup: Arc<dyn DmaPortLookup> = Arc::new(registry);
        let client = DmaPortClient::new(lookup, "dev0.dma0");
        client
            .write_u32(0x1000, 0x1234_5678, SecurityWorld::Normal)
            .expect("write");
        assert_eq!(
            client
                .read_u32(0x1000, SecurityWorld::Normal)
                .expect("read"),
            0x1234_5678
        );
        assert_eq!(port.stats().writes, 1);
        assert_eq!(port.stats().reads, 1);
    }
}
