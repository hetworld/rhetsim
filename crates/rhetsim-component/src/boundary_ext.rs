//! Cross-cutting boundary kinds (A5).
//!
//! These runtimes are deliberately small test doubles for the hardware models
//! that follow later: a Fabric port keeps a route table, a TranslationDomain
//! wraps the core `Iommu`, an IrqDomain wraps `IrqRemapTable`, a
//! SecurityDomain checks side worlds, and a PcieFunction routes function-level
//! reset. None of them models SMMU command queues, ITS/LPI/vGIC, NoC
//! arbitration or TrustZone world switching.

use crate::boundary::{
    Boundary, BoundaryCapabilities, BoundaryId, BoundaryKind, BoundarySide, BoundarySideId,
    BoundaryState,
};
use crate::power::DomainPowerState;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::iommu::{DeviceId, DomainId, Iommu, IommuAccess, IommuPerms, IrqRemapTable};
use rhetsim_core::irq::{IrqLine, MsiDesc, MsiSender};
use rhetsim_core::security::MemSecurity;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

fn arm_state(state: &mut BoundaryState, id: &BoundaryId) -> OmniResult<()> {
    match state {
        BoundaryState::Created | BoundaryState::Quiesced => {
            *state = BoundaryState::Armed;
            Ok(())
        }
        BoundaryState::Armed => Err(OmniError::InvalidState(format!(
            "boundary '{}' is already armed",
            id
        ))),
    }
}

fn quiesce_state(state: &mut BoundaryState, id: &BoundaryId) -> OmniResult<()> {
    match state {
        BoundaryState::Armed => {
            *state = BoundaryState::Quiesced;
            Ok(())
        }
        _ => Err(OmniError::InvalidState(format!(
            "boundary '{}' is not armed",
            id
        ))),
    }
}

/// One Fabric/NoC window route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FabricRoute {
    /// Side that sees the window.
    pub side: BoundarySideId,
    /// Window base in that side's domain.
    pub base: u64,
    /// Window size in bytes.
    pub size: u64,
    /// Target base in the peer domain.
    pub target_base: u64,
}

/// Fabric port: a window route table (no arbitration or QoS enforcement).
pub struct FabricPortBoundary {
    id: BoundaryId,
    sides: [BoundarySide; 2],
    state: BoundaryState,
    routes: Vec<FabricRoute>,
    capabilities: BoundaryCapabilities,
}

impl FabricPortBoundary {
    /// Create a Fabric port with `routes`.
    pub fn new(id: BoundaryId, sides: [BoundarySide; 2], routes: Vec<FabricRoute>) -> Self {
        Self {
            id,
            sides,
            state: BoundaryState::Created,
            routes,
            capabilities: BoundaryKind::FabricPort.capabilities(),
        }
    }

    /// Mark the QoS declaration as present (metadata only).
    pub fn with_qos(mut self) -> Self {
        self.capabilities |= BoundaryCapabilities::QOS;
        self
    }

    /// Route covering `addr` on `side`, if any.
    pub fn route_for(&self, side: BoundarySideId, addr: u64) -> Option<&FabricRoute> {
        self.routes.iter().find(|route| {
            route.side == side && addr >= route.base && addr < route.base.saturating_add(route.size)
        })
    }
}

impl Boundary for FabricPortBoundary {
    fn id(&self) -> &BoundaryId {
        &self.id
    }

    fn kind(&self) -> BoundaryKind {
        BoundaryKind::FabricPort
    }

    fn capabilities(&self) -> BoundaryCapabilities {
        self.capabilities
    }

    fn sides(&self) -> &[BoundarySide; 2] {
        &self.sides
    }

    fn state(&self) -> BoundaryState {
        self.state
    }

    fn arm(&mut self) -> OmniResult<()> {
        arm_state(&mut self.state, &self.id)
    }

    fn quiesce(&mut self) -> OmniResult<()> {
        quiesce_state(&mut self.state, &self.id)
    }

    fn reset(&mut self) -> OmniResult<()> {
        Ok(())
    }
}

/// IOVA translation state backed by the core `Iommu`.
pub struct TranslationState {
    iommu: Iommu,
    streams: Mutex<BTreeMap<u32, DomainId>>,
}

impl Default for TranslationState {
    fn default() -> Self {
        Self::new()
    }
}

impl TranslationState {
    /// Create an empty, default-deny translation state.
    pub fn new() -> Self {
        Self {
            iommu: Iommu::new(),
            streams: Mutex::new(BTreeMap::new()),
        }
    }

    fn streams(&self) -> OmniResult<std::sync::MutexGuard<'_, BTreeMap<u32, DomainId>>> {
        self.streams
            .lock()
            .map_err(|_| OmniError::Internal("translation streams poisoned".to_string()))
    }

    /// Attach `stream` to `domain`.
    pub fn attach(&self, stream: u32, domain: DomainId) -> OmniResult<()> {
        self.streams()?.insert(stream, domain);
        self.iommu.attach(DeviceId(stream), domain);
        Ok(())
    }

    /// Map `[iova_start, iova_end)` for `stream` in its domain.
    pub fn map(
        &self,
        stream: u32,
        iova_start: u64,
        iova_end: u64,
        pa_start: u64,
        perms: IommuPerms,
    ) -> OmniResult<()> {
        let domain = self.streams()?.get(&stream).copied().ok_or_else(|| {
            OmniError::InvalidConfig(format!("stream {stream:#x} is not attached"))
        })?;
        self.iommu
            .map(domain, iova_start, iova_end, pa_start, perms)
    }

    /// Translate an IOVA for `stream`.
    pub fn translate(
        &self,
        stream: u32,
        iova: u64,
        len: u64,
        access: IommuAccess,
    ) -> OmniResult<u64> {
        self.iommu.translate(DeviceId(stream), iova, len, access)
    }

    /// Invalidate one stream (FLR scope).
    pub fn reset_stream(&self, stream: u32) {
        if let Ok(mut streams) = self.streams.lock() {
            streams.remove(&stream);
        }
        self.iommu.reset_device(DeviceId(stream));
    }

    /// Invalidate every stream.
    pub fn clear(&self) {
        if let Ok(streams) = self.streams.lock() {
            for stream in streams.keys() {
                self.iommu.reset_device(DeviceId(*stream));
            }
        }
        if let Ok(mut streams) = self.streams.lock() {
            streams.clear();
        }
    }
}

/// Translation domain boundary (SMMU/MPU test double).
pub struct TranslationDomainBoundary {
    id: BoundaryId,
    sides: [BoundarySide; 2],
    state: BoundaryState,
    translation: Arc<TranslationState>,
}

impl TranslationDomainBoundary {
    /// Create a translation boundary with default-deny state.
    pub fn new(id: BoundaryId, sides: [BoundarySide; 2]) -> Self {
        Self::with_state(id, sides, Arc::new(TranslationState::new()))
    }

    /// Create a translation boundary over shared state.
    pub fn with_state(
        id: BoundaryId,
        sides: [BoundarySide; 2],
        translation: Arc<TranslationState>,
    ) -> Self {
        Self {
            id,
            sides,
            state: BoundaryState::Created,
            translation,
        }
    }

    /// Shared translation state.
    pub fn translation(&self) -> &Arc<TranslationState> {
        &self.translation
    }
}

impl Boundary for TranslationDomainBoundary {
    fn id(&self) -> &BoundaryId {
        &self.id
    }

    fn kind(&self) -> BoundaryKind {
        BoundaryKind::TranslationDomain
    }

    fn capabilities(&self) -> BoundaryCapabilities {
        self.kind().capabilities()
    }

    fn sides(&self) -> &[BoundarySide; 2] {
        &self.sides
    }

    fn state(&self) -> BoundaryState {
        self.state
    }

    fn arm(&mut self) -> OmniResult<()> {
        arm_state(&mut self.state, &self.id)
    }

    fn quiesce(&mut self) -> OmniResult<()> {
        quiesce_state(&mut self.state, &self.id)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.translation.clear();
        Ok(())
    }
}

/// One interrupt-domain route.
#[derive(Clone)]
pub struct IrqRoute {
    /// Target INTID.
    pub intid: u32,
    /// Optional level line raised on delivery.
    pub line: Option<IrqLine>,
}

/// IRQ remap state backed by `IrqRemapTable`.
pub struct IrqDomainState {
    remap: IrqRemapTable,
    intid_base: u32,
    vectors: u32,
    routes: Mutex<BTreeMap<(u32, u32), IrqRoute>>,
}

impl IrqDomainState {
    /// Create a domain covering `vectors` INTIDs from `intid_base`.
    pub fn new(intid_base: u32, vectors: u32) -> Self {
        Self {
            remap: IrqRemapTable::new(),
            intid_base,
            vectors,
            routes: Mutex::new(BTreeMap::new()),
        }
    }

    fn routes(&self) -> OmniResult<std::sync::MutexGuard<'_, BTreeMap<(u32, u32), IrqRoute>>> {
        self.routes
            .lock()
            .map_err(|_| OmniError::Internal("IRQ domain routes poisoned".to_string()))
    }

    /// Program `(stream, vector)` to `intid`, optionally raising `line`.
    pub fn program(
        &self,
        stream: u32,
        vector: u32,
        intid: u32,
        desc: MsiDesc,
        line: Option<IrqLine>,
    ) -> OmniResult<()> {
        if vector >= self.vectors {
            return Err(OmniError::InvalidConfig(format!(
                "IRQ domain vector {vector} outside 0..{}",
                self.vectors
            )));
        }
        let end = self
            .intid_base
            .checked_add(self.vectors)
            .ok_or_else(|| OmniError::InvalidConfig("IRQ domain INTID range overflows".into()))?;
        if intid < self.intid_base || intid >= end {
            return Err(OmniError::InvalidConfig(format!(
                "INTID {intid} outside {:#x}..{end:#x}",
                self.intid_base
            )));
        }
        self.remap.program(DeviceId(stream), vector, desc)?;
        self.routes()?
            .insert((stream, vector), IrqRoute { intid, line });
        Ok(())
    }

    /// Deliver `(stream, vector)`, returning the routed INTID.
    pub fn deliver(&self, stream: u32, vector: u32) -> OmniResult<u32> {
        let desc = self.remap.lookup(DeviceId(stream), vector)?;
        let route = {
            let routes = self.routes()?;
            routes.get(&(stream, vector)).cloned().ok_or_else(|| {
                OmniError::InvalidConfig(format!(
                    "stream {stream:#x} vector {vector} has no IRQ route"
                ))
            })?
        };
        let _ = desc;
        if let Some(line) = &route.line {
            line.raise()?;
        }
        Ok(route.intid)
    }

    /// Invalidate one stream (FLR scope).
    pub fn reset_stream(&self, stream: u32) {
        self.remap.invalidate_device(DeviceId(stream));
        if let Ok(mut routes) = self.routes.lock() {
            routes.retain(|(attached, _), _| *attached != stream);
        }
    }

    /// Clear all remap entries and routes.
    pub fn clear(&self) {
        self.remap.clear();
        if let Ok(mut routes) = self.routes.lock() {
            routes.clear();
        }
    }
}

/// `MsiSender` backed by an [`IrqDomainState`].
pub struct RemapMsiSender {
    state: Arc<IrqDomainState>,
    stream: u32,
}

impl RemapMsiSender {
    /// Create a sender for `stream`.
    pub fn new(state: Arc<IrqDomainState>, stream: u32) -> Self {
        Self { state, stream }
    }
}

impl MsiSender for RemapMsiSender {
    fn send_msi(&self, desc: &MsiDesc) -> OmniResult<()> {
        self.state.deliver(self.stream, desc.vector)?;
        Ok(())
    }
}

/// IRQ-domain boundary (ITS/vGIC test double).
pub struct IrqDomainBoundary {
    id: BoundaryId,
    sides: [BoundarySide; 2],
    state: BoundaryState,
    irq: Arc<IrqDomainState>,
}

impl IrqDomainBoundary {
    /// Create an IRQ-domain boundary with `intid_base`/`vectors`.
    pub fn new(id: BoundaryId, sides: [BoundarySide; 2], intid_base: u32, vectors: u32) -> Self {
        Self::with_state(
            id,
            sides,
            Arc::new(IrqDomainState::new(intid_base, vectors)),
        )
    }

    /// Create an IRQ-domain boundary over shared state.
    pub fn with_state(id: BoundaryId, sides: [BoundarySide; 2], irq: Arc<IrqDomainState>) -> Self {
        Self {
            id,
            sides,
            state: BoundaryState::Created,
            irq,
        }
    }

    /// Shared IRQ-domain state.
    pub fn irq(&self) -> &Arc<IrqDomainState> {
        &self.irq
    }
}

impl Boundary for IrqDomainBoundary {
    fn id(&self) -> &BoundaryId {
        &self.id
    }

    fn kind(&self) -> BoundaryKind {
        BoundaryKind::IrqDomain
    }

    fn capabilities(&self) -> BoundaryCapabilities {
        self.kind().capabilities()
    }

    fn sides(&self) -> &[BoundarySide; 2] {
        &self.sides
    }

    fn state(&self) -> BoundaryState {
        self.state
    }

    fn arm(&mut self) -> OmniResult<()> {
        arm_state(&mut self.state, &self.id)
    }

    fn quiesce(&mut self) -> OmniResult<()> {
        quiesce_state(&mut self.state, &self.id)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.irq.clear();
        Ok(())
    }
}

/// Security-domain boundary with one world per side.
pub struct SecurityBoundary {
    id: BoundaryId,
    sides: [BoundarySide; 2],
    state: BoundaryState,
    worlds: [MemSecurity; 2],
}

impl SecurityBoundary {
    /// Create a security boundary.
    pub fn new(id: BoundaryId, sides: [BoundarySide; 2], worlds: [MemSecurity; 2]) -> Self {
        Self {
            id,
            sides,
            state: BoundaryState::Created,
            worlds,
        }
    }

    /// Whether `side` may access memory with the `required` attribute.
    pub fn check(&self, side: BoundarySideId, required: MemSecurity) -> OmniResult<()> {
        let world = self.worlds[side.index()];
        let allowed = match required {
            MemSecurity::NonSecure => true,
            MemSecurity::Secure => world != MemSecurity::NonSecure,
            MemSecurity::Realm => world == MemSecurity::Realm,
        };
        if allowed {
            Ok(())
        } else {
            Err(OmniError::PermissionDenied(format!(
                "boundary '{}' side {} ({:?}) cannot access {:?} memory",
                self.id,
                side.name(),
                world,
                required
            )))
        }
    }
}

impl Boundary for SecurityBoundary {
    fn id(&self) -> &BoundaryId {
        &self.id
    }

    fn kind(&self) -> BoundaryKind {
        BoundaryKind::SecurityDomain
    }

    fn capabilities(&self) -> BoundaryCapabilities {
        self.kind().capabilities()
    }

    fn sides(&self) -> &[BoundarySide; 2] {
        &self.sides
    }

    fn state(&self) -> BoundaryState {
        self.state
    }

    fn arm(&mut self) -> OmniResult<()> {
        arm_state(&mut self.state, &self.id)
    }

    fn quiesce(&mut self) -> OmniResult<()> {
        quiesce_state(&mut self.state, &self.id)
    }

    fn reset(&mut self) -> OmniResult<()> {
        Ok(())
    }

    fn security_world(&self, side: BoundarySideId) -> OmniResult<MemSecurity> {
        Ok(self.worlds[side.index()])
    }
}

pub use rhetsim_core::function_reset::FunctionResetSink;

/// Translation/IRQ state owned by one PCIe function.
pub struct PcieFunctionRouting {
    translation: Option<Arc<TranslationState>>,
    irq: Option<Arc<IrqDomainState>>,
    stream: u32,
    epoch: AtomicU64,
}

impl PcieFunctionRouting {
    /// Create routing state for `stream`.
    pub fn new(
        translation: Option<Arc<TranslationState>>,
        irq: Option<Arc<IrqDomainState>>,
        stream: u32,
    ) -> Self {
        Self {
            translation,
            irq,
            stream,
            epoch: AtomicU64::new(0),
        }
    }

    /// Number of function resets performed.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

impl FunctionResetSink for PcieFunctionRouting {
    fn reset_function(&self) -> OmniResult<()> {
        if let Some(translation) = &self.translation {
            translation.reset_stream(self.stream);
        }
        if let Some(irq) = &self.irq {
            irq.reset_stream(self.stream);
        }
        self.epoch.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// PCIe function boundary: function-level reset routing.
pub struct PcieFunctionBoundary {
    id: BoundaryId,
    sides: [BoundarySide; 2],
    state: BoundaryState,
    routing: Arc<PcieFunctionRouting>,
    power_states: [DomainPowerState; 2],
    capabilities: BoundaryCapabilities,
}

impl PcieFunctionBoundary {
    /// Create a PCIe-function boundary.
    pub fn new(
        id: BoundaryId,
        sides: [BoundarySide; 2],
        routing: Arc<PcieFunctionRouting>,
    ) -> Self {
        Self {
            id,
            sides,
            state: BoundaryState::Created,
            routing,
            power_states: [DomainPowerState::On; 2],
            capabilities: BoundaryKind::PcieFunction.capabilities(),
        }
    }

    /// Shared function routing state for the adapter device.
    pub fn routing(&self) -> &Arc<PcieFunctionRouting> {
        &self.routing
    }

    /// Add the DMA-port capability when the manifest declares a port.
    pub fn with_dma_port(mut self) -> Self {
        self.capabilities |= BoundaryCapabilities::DMA_PORT;
        self
    }
}

impl Boundary for PcieFunctionBoundary {
    fn id(&self) -> &BoundaryId {
        &self.id
    }

    fn kind(&self) -> BoundaryKind {
        BoundaryKind::PcieFunction
    }

    fn capabilities(&self) -> BoundaryCapabilities {
        self.capabilities
    }

    fn sides(&self) -> &[BoundarySide; 2] {
        &self.sides
    }

    fn state(&self) -> BoundaryState {
        self.state
    }

    fn arm(&mut self) -> OmniResult<()> {
        arm_state(&mut self.state, &self.id)
    }

    fn quiesce(&mut self) -> OmniResult<()> {
        quiesce_state(&mut self.state, &self.id)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.power_states = [DomainPowerState::On; 2];
        self.state = BoundaryState::Created;
        Ok(())
    }

    fn set_power_state(&mut self, side: BoundarySideId, state: DomainPowerState) -> OmniResult<()> {
        self.power_states[side.index()] = state;
        Ok(())
    }

    fn reset_function(&mut self, _side: BoundarySideId) -> OmniResult<()> {
        self.routing.reset_function()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::BoundaryProbe;
    use crate::registry::DomainPath;
    use rhetsim_core::irq::IrqSink;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn side(id: BoundarySideId, domain: &str, view: &str) -> BoundarySide {
        BoundarySide {
            id,
            domain: DomainPath::new(domain),
            view: rhetsim_core::unit::UnitId::new(view),
            window_base: 0,
            window_size: 0x1000,
            irq: None,
            irq_sink: None,
        }
    }

    fn sides() -> [BoundarySide; 2] {
        [
            side(BoundarySideId::A, "root", "a0"),
            side(BoundarySideId::B, "child", "b0"),
        ]
    }

    struct Sink {
        raises: AtomicU32,
    }

    impl IrqSink for Sink {
        fn raise(&self, _irq_num: u32) -> OmniResult<()> {
            self.raises.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn lower(&self, _irq_num: u32) -> OmniResult<()> {
            Ok(())
        }
        fn irq_count(&self) -> u32 {
            1
        }
    }

    #[test]
    fn new_kinds_advertise_their_capabilities() {
        assert_eq!(BoundaryKind::FabricPort.name(), "fabric_port");
        assert!(BoundaryKind::FabricPort
            .capabilities()
            .contains(BoundaryCapabilities::FABRIC_WINDOW));
        assert!(BoundaryKind::TranslationDomain
            .capabilities()
            .contains(BoundaryCapabilities::TRANSLATION));
        assert!(BoundaryKind::IrqDomain
            .capabilities()
            .contains(BoundaryCapabilities::IRQ_REMAP));
        assert!(BoundaryKind::SecurityDomain
            .capabilities()
            .contains(BoundaryCapabilities::SECURITY));
        let pcie = BoundaryKind::PcieFunction.capabilities();
        assert!(pcie.contains(BoundaryCapabilities::FUNCTION_RESET));
        assert!(pcie.contains(BoundaryCapabilities::DECLARATIVE_PATH));
        assert!(!pcie.contains(BoundaryCapabilities::ADDRESS_WINDOW));
        assert!(!pcie.contains(BoundaryCapabilities::DMA_PORT));
    }

    #[test]
    fn translation_state_maps_and_resets_per_stream() {
        let state = TranslationState::new();
        state.attach(0x100, DomainId(1)).expect("attach");
        state
            .map(0x100, 0x1000, 0x2000, 0x8000_0000, IommuPerms::rw())
            .expect("map");
        assert_eq!(
            state
                .translate(0x100, 0x1800, 4, IommuAccess::Read)
                .expect("translate"),
            0x8000_0800
        );
        state
            .map(0x100, 0x3000, 0x4000, 0x9000_0000, IommuPerms::ro())
            .expect("map ro");
        assert!(state
            .translate(0x100, 0x3000, 4, IommuAccess::Write)
            .is_err());
        state.reset_stream(0x100);
        assert!(state
            .translate(0x100, 0x1800, 4, IommuAccess::Read)
            .is_err());
    }

    #[test]
    fn irq_domain_routes_and_resets_per_stream() {
        let state = IrqDomainState::new(8192, 32);
        let sink = Arc::new(Sink {
            raises: AtomicU32::new(0),
        });
        let line = IrqLine::new(sink.clone() as Arc<dyn IrqSink>, 40);
        state
            .program(
                7,
                3,
                8195,
                MsiDesc {
                    addr: 0,
                    data: 0,
                    vector: 3,
                },
                Some(line),
            )
            .expect("program");
        assert_eq!(state.deliver(7, 3).expect("deliver"), 8195);
        assert_eq!(sink.raises.load(Ordering::SeqCst), 1);
        state.reset_stream(7);
        assert!(state.deliver(7, 3).is_err());
    }

    #[test]
    fn security_boundary_checks_side_worlds() {
        let boundary = SecurityBoundary::new(
            BoundaryId::new("sec0"),
            sides(),
            [MemSecurity::Secure, MemSecurity::NonSecure],
        );
        assert!(boundary
            .check(BoundarySideId::A, MemSecurity::Secure)
            .is_ok());
        assert!(boundary
            .check(BoundarySideId::A, MemSecurity::NonSecure)
            .is_ok());
        assert!(boundary
            .check(BoundarySideId::B, MemSecurity::Secure)
            .is_err());
        assert!(boundary
            .check(BoundarySideId::B, MemSecurity::NonSecure)
            .is_ok());
    }

    #[test]
    fn pcie_function_reset_invalidates_only_the_function_stream() {
        let translation = Arc::new(TranslationState::new());
        translation.attach(0x100, DomainId(1)).expect("attach");
        translation.attach(0x200, DomainId(2)).expect("attach");
        translation
            .map(0x100, 0x0, 0x1000, 0x8000_0000, IommuPerms::rw())
            .expect("map 100");
        translation
            .map(0x200, 0x0, 0x1000, 0x9000_0000, IommuPerms::rw())
            .expect("map 200");
        let irq = Arc::new(IrqDomainState::new(0, 8));
        for stream in [0x100, 0x200] {
            irq.program(
                stream,
                0,
                stream & 0x7,
                MsiDesc {
                    addr: 0,
                    data: stream,
                    vector: 0,
                },
                None,
            )
            .expect("program IRQ route");
        }
        let routing = Arc::new(PcieFunctionRouting::new(
            Some(Arc::clone(&translation)),
            Some(Arc::clone(&irq)),
            0x100,
        ));
        let mut boundary =
            PcieFunctionBoundary::new(BoundaryId::new("pf0"), sides(), routing.clone());
        boundary.reset_function(BoundarySideId::A).expect("flr");
        assert!(translation
            .translate(0x100, 0, 4, IommuAccess::Read)
            .is_err());
        assert!(translation
            .translate(0x200, 0, 4, IommuAccess::Read)
            .is_ok());
        assert!(irq.deliver(0x100, 0).is_err(), "function vector removed");
        assert!(irq.deliver(0x200, 0).is_ok(), "peer stream survives");
        assert_eq!(routing.epoch(), 1);
    }

    #[test]
    fn channel_probe_reads_shared_data() {
        let build = crate::boundary::ChannelBoundary::build(BoundaryId::new("mhu0"), sides());
        let mut boundary = build.boundary;
        boundary.arm().expect("arm");
        // The shared data register is written by the view; probing it here
        // exercises the boundary-owned observation path.
        assert_eq!(
            boundary
                .probe(BoundarySideId::A, &BoundaryProbe::DataRegister { index: 0 })
                .expect("probe"),
            0
        );
        assert!(boundary
            .probe(BoundarySideId::A, &BoundaryProbe::DataRegister { index: 9 })
            .is_err());
    }
}
