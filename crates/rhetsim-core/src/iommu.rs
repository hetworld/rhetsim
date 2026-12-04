//! IOMMU domains, IOVA translation and interrupt remapping (E3).
//!
//! The model is a per-device domain table with explicit IOVA mappings:
//!
//! * a device is attached to at most one domain; unattached devices cannot
//!   translate anything (default deny);
//! * a mapping grants read and/or write access to an IOVA range;
//! * an interrupt remap table maps `(device, index)` to an MSI description and
//!   is invalidated per device on FLR;
//! * translation and remap failures are reported to an optional [`Checker`]
//!   as `iommu_*` violations; `CheckerMode::Fail` turns them into
//!   `CheckerViolation` errors.
//!
//! This is the reusable E3 slice for the existing virtio-iommu and for the
//! future SR-IOV per-VF domains.

use crate::checker::{Checker, CheckerMode, Violation};
use crate::error::{OmniError, OmniResult};
use crate::irq::MsiDesc;
use crate::mem::{MemAccessKind, MemAccessSize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Stable device identifier (VIOT endpoint id for PCI functions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub u32);

/// Stable IOMMU domain identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainId(pub u32);

/// Access rights granted by a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IommuPerms {
    /// Read access.
    pub read: bool,
    /// Write access.
    pub write: bool,
}

impl IommuPerms {
    /// Read and write.
    pub const fn rw() -> Self {
        Self {
            read: true,
            write: true,
        }
    }

    /// Read only.
    pub const fn ro() -> Self {
        Self {
            read: true,
            write: false,
        }
    }

    /// Write only.
    pub const fn wo() -> Self {
        Self {
            read: false,
            write: true,
        }
    }
}

/// Direction of an IOMMU translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IommuAccess {
    /// Device reads from memory.
    Read,
    /// Device writes to memory.
    Write,
}

impl IommuAccess {
    fn kind(self) -> MemAccessKind {
        match self {
            Self::Read => MemAccessKind::Read,
            Self::Write => MemAccessKind::Write,
        }
    }

    fn allowed(self, perms: IommuPerms) -> bool {
        match self {
            Self::Read => perms.read,
            Self::Write => perms.write,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Mapping {
    iova_start: u64,
    iova_end: u64,
    pa_start: u64,
    perms: IommuPerms,
}

#[derive(Debug, Default)]
struct IommuState {
    domains: BTreeMap<DomainId, Vec<Mapping>>,
    devices: BTreeMap<DeviceId, DomainId>,
}

/// IOMMU with per-device domains.
pub struct Iommu {
    state: Mutex<IommuState>,
    irq: IrqRemapTable,
    checker: Option<Arc<dyn Checker>>,
}

impl Iommu {
    /// Create an IOMMU with no device attached (default deny).
    pub fn new() -> Self {
        Self {
            state: Mutex::new(IommuState::default()),
            irq: IrqRemapTable::new(),
            checker: None,
        }
    }

    /// Create an IOMMU that reports violations to `checker`.
    pub fn with_checker(checker: Arc<dyn Checker>) -> Self {
        Self {
            state: Mutex::new(IommuState::default()),
            irq: IrqRemapTable::with_checker(Arc::clone(&checker)),
            checker: Some(checker),
        }
    }

    /// Attach a device to a domain (an existing attachment is replaced).
    pub fn attach(&self, device: DeviceId, domain: DomainId) {
        if let Ok(mut state) = self.state.lock() {
            state.devices.insert(device, domain);
        }
    }

    /// Detach a device; it can no longer translate.
    pub fn detach(&self, device: DeviceId) {
        if let Ok(mut state) = self.state.lock() {
            state.devices.remove(&device);
        }
    }

    /// The domain a device is attached to.
    pub fn device_domain(&self, device: DeviceId) -> Option<DomainId> {
        self.state.lock().ok()?.devices.get(&device).copied()
    }

    /// Map `[iova_start, iova_end)` to `pa_start` in a domain.
    ///
    /// Overlapping mappings are allowed; translation uses the first match.
    pub fn map(
        &self,
        domain: DomainId,
        iova_start: u64,
        iova_end: u64,
        pa_start: u64,
        perms: IommuPerms,
    ) -> OmniResult<()> {
        if iova_end <= iova_start {
            return Err(OmniError::InvalidConfig(format!(
                "IOMMU map with empty range {iova_start:#x}..{iova_end:#x}"
            )));
        }
        if pa_start.checked_add(iova_end - iova_start).is_none() {
            return Err(OmniError::InvalidConfig(format!(
                "IOMMU map at {iova_start:#x} overflows PA {pa_start:#x}"
            )));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("IOMMU state poisoned".into()))?;
        state.domains.entry(domain).or_default().push(Mapping {
            iova_start,
            iova_end,
            pa_start,
            perms,
        });
        Ok(())
    }

    /// Unmap `[iova_start, iova_end)`, splitting mappings at the boundaries.
    pub fn unmap(&self, domain: DomainId, iova_start: u64, iova_end: u64) {
        if iova_end <= iova_start {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(mappings) = state.domains.get_mut(&domain) else {
            return;
        };
        let old = std::mem::take(mappings);
        for mapping in old {
            if mapping.iova_end <= iova_start || mapping.iova_start >= iova_end {
                mappings.push(mapping);
                continue;
            }
            if mapping.iova_start < iova_start {
                mappings.push(Mapping {
                    iova_end: iova_start,
                    ..mapping
                });
            }
            if mapping.iova_end > iova_end {
                mappings.push(Mapping {
                    iova_start: iova_end,
                    pa_start: mapping.pa_start + (iova_end - mapping.iova_start),
                    ..mapping
                });
            }
        }
    }

    /// Clear every mapping and device attachment, including IRQ remaps.
    pub fn clear_all(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.domains.clear();
            state.devices.clear();
        }
        self.irq.clear();
    }

    /// Clear one domain: mappings, attached devices and their IRQ remaps.
    pub fn reset_domain(&self, domain: DomainId) {
        let devices: Vec<DeviceId> = match self.state.lock() {
            Ok(mut state) => {
                state.domains.remove(&domain);
                let devices = state
                    .devices
                    .iter()
                    .filter(|(_, attached)| **attached == domain)
                    .map(|(device, _)| *device)
                    .collect();
                for device in &devices {
                    state.devices.remove(device);
                }
                devices
            }
            Err(_) => return,
        };
        for device in devices {
            self.irq.invalidate_device(device);
        }
    }

    /// FLR: detach a device and invalidate its interrupt remaps.
    ///
    /// Domain mappings are shared state and are kept (VT-d semantics: the
    /// device context is invalidated, the domain page tables are not).
    pub fn reset_device(&self, device: DeviceId) {
        self.detach(device);
        self.irq.invalidate_device(device);
    }

    /// Translate an IOVA for a device.
    pub fn translate(
        &self,
        device: DeviceId,
        iova: u64,
        len: u64,
        access: IommuAccess,
    ) -> OmniResult<u64> {
        let domain = self.device_domain(device);
        let Some(domain) = domain else {
            return Err(self.deny(
                violation(
                    "iommu_no_domain",
                    iova,
                    len,
                    access,
                    device,
                    format!("device {} is not attached to an IOMMU domain", device.0),
                ),
                OmniError::AddressNotMapped(iova),
            ));
        };
        self.translate_in(domain, device, iova, len, access)
    }

    /// Translate an IOVA in an explicit domain (no device attachment needed).
    pub fn translate_domain(
        &self,
        domain: DomainId,
        iova: u64,
        len: u64,
        access: IommuAccess,
    ) -> OmniResult<u64> {
        self.translate_in(domain, DeviceId(u32::MAX), iova, len, access)
    }

    /// Translate without a domain filter (single-device compatibility path).
    pub fn translate_any(&self, iova: u64, len: u64, access: IommuAccess) -> OmniResult<u64> {
        let Ok(state) = self.state.lock() else {
            return Err(OmniError::Internal("IOMMU state poisoned".into()));
        };
        let mut found = None;
        for mappings in state.domains.values() {
            if let Some(pa) = translate_mappings(mappings, iova, len, access) {
                found = Some(pa);
                break;
            }
        }
        drop(state);
        match found {
            Some(pa) => Ok(pa),
            None => Err(self.deny(
                violation(
                    "iommu_unmapped",
                    iova,
                    len,
                    access,
                    DeviceId(u32::MAX),
                    format!("no domain mapping for IOVA {iova:#x}+{len:#x}"),
                ),
                OmniError::AddressNotMapped(iova),
            )),
        }
    }

    /// Program an interrupt remap entry for `(device, index)`.
    pub fn program_irq(&self, device: DeviceId, index: u32, desc: MsiDesc) -> OmniResult<()> {
        self.irq.program(device, index, desc)
    }

    /// Mask or unmask an interrupt remap entry.
    pub fn mask_irq(&self, device: DeviceId, index: u32, masked: bool) -> OmniResult<()> {
        self.irq.mask(device, index, masked)
    }

    /// Look up the remapped interrupt for `(device, index)`.
    pub fn lookup_irq(&self, device: DeviceId, index: u32) -> OmniResult<MsiDesc> {
        self.irq.lookup(device, index)
    }

    /// Invalidate every remap entry of a device.
    pub fn invalidate_irq(&self, device: DeviceId) {
        self.irq.invalidate_device(device);
    }

    /// Whether the device has any interrupt remap entries.
    pub fn has_irq_entries(&self, device: DeviceId) -> bool {
        self.irq.has_entries(device)
    }

    fn translate_in(
        &self,
        domain: DomainId,
        device: DeviceId,
        iova: u64,
        len: u64,
        access: IommuAccess,
    ) -> OmniResult<u64> {
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("IOMMU state poisoned".into()))?;
        let Some(mappings) = state.domains.get(&domain) else {
            return Err(self.deny(
                violation(
                    "iommu_unmapped",
                    iova,
                    len,
                    access,
                    device,
                    format!("domain {} has no mappings", domain.0),
                ),
                OmniError::AddressNotMapped(iova),
            ));
        };
        // Distinguish "no mapping" from "mapping without permission" so the
        // checker can report a precise rule.
        if let Some(pa) = translate_mappings(mappings, iova, len, access) {
            return Ok(pa);
        }
        let permitted = mappings
            .iter()
            .any(|mapping| mapping_contains(mapping, iova, len));
        let (rule, detail) = if permitted {
            (
                "iommu_permission",
                format!(
                    "domain {} denies {} access at IOVA {iova:#x}+{len:#x}",
                    domain.0,
                    access.name()
                ),
            )
        } else {
            (
                "iommu_unmapped",
                format!(
                    "domain {} has no mapping for IOVA {iova:#x}+{len:#x}",
                    domain.0
                ),
            )
        };
        let fallback = if permitted {
            OmniError::PermissionDenied(format!(
                "IOMMU device {} {} access at {iova:#x}",
                device.0,
                access.name()
            ))
        } else {
            OmniError::AddressNotMapped(iova)
        };
        Err(self.deny(violation(rule, iova, len, access, device, detail), fallback))
    }

    fn deny(&self, violation: Violation, fallback: OmniError) -> OmniError {
        if let Some(checker) = &self.checker {
            if checker.mode() == CheckerMode::Off {
                return fallback;
            }
            if let Err(error) = checker.report(violation) {
                return error;
            }
        }
        fallback
    }
}

impl Default for Iommu {
    fn default() -> Self {
        Self::new()
    }
}

fn mapping_contains(mapping: &Mapping, iova: u64, len: u64) -> bool {
    iova >= mapping.iova_start
        && iova
            .checked_add(len)
            .is_some_and(|end| end <= mapping.iova_end)
}

fn translate_mappings(
    mappings: &[Mapping],
    iova: u64,
    len: u64,
    access: IommuAccess,
) -> Option<u64> {
    mappings.iter().find_map(|mapping| {
        if mapping_contains(mapping, iova, len) && access.allowed(mapping.perms) {
            mapping.pa_start.checked_add(iova - mapping.iova_start)
        } else {
            None
        }
    })
}

fn violation(
    rule: &'static str,
    addr: u64,
    len: u64,
    access: IommuAccess,
    device: DeviceId,
    detail: String,
) -> Violation {
    Violation {
        rule,
        addr,
        size: size_for_len(len),
        kind: access.kind(),
        initiator: device.0,
        detail,
    }
}

fn size_for_len(len: u64) -> MemAccessSize {
    match len {
        1 => MemAccessSize::U8,
        2 => MemAccessSize::U16,
        4 => MemAccessSize::U32,
        8 => MemAccessSize::U64,
        16 => MemAccessSize::U128,
        _ => MemAccessSize::U8,
    }
}

/// One interrupt remap entry.
#[derive(Debug, Clone, Copy)]
struct RemapEntry {
    desc: MsiDesc,
    masked: bool,
}

/// MSI/X interrupt remap table keyed by `(device, index)`.
pub struct IrqRemapTable {
    state: Mutex<BTreeMap<(DeviceId, u32), RemapEntry>>,
    checker: Option<Arc<dyn Checker>>,
}

impl IrqRemapTable {
    /// Create an empty table (default deny).
    pub fn new() -> Self {
        Self {
            state: Mutex::new(BTreeMap::new()),
            checker: None,
        }
    }

    /// Create a table that reports invalid vectors to `checker`.
    pub fn with_checker(checker: Arc<dyn Checker>) -> Self {
        Self {
            state: Mutex::new(BTreeMap::new()),
            checker: Some(checker),
        }
    }

    /// Program an entry; an existing entry for the key is replaced.
    pub fn program(&self, device: DeviceId, index: u32, desc: MsiDesc) -> OmniResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("IRQ remap table poisoned".into()))?;
        state.insert(
            (device, index),
            RemapEntry {
                desc,
                masked: false,
            },
        );
        Ok(())
    }

    /// Mask or unmask an entry.
    pub fn mask(&self, device: DeviceId, index: u32, masked: bool) -> OmniResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("IRQ remap table poisoned".into()))?;
        let Some(entry) = state.get_mut(&(device, index)) else {
            drop(state);
            return Err(self.deny(vector_violation(
                "iommu_irq_unmapped",
                device,
                index,
                format!("device {} has no remap entry for vector {index}", device.0),
            )));
        };
        entry.masked = masked;
        Ok(())
    }

    /// Remove one entry.
    pub fn remove(&self, device: DeviceId, index: u32) {
        if let Ok(mut state) = self.state.lock() {
            state.remove(&(device, index));
        }
    }

    /// Invalidate every entry of a device (FLR).
    pub fn invalidate_device(&self, device: DeviceId) {
        if let Ok(mut state) = self.state.lock() {
            state.retain(|(attached, _), _| *attached != device);
        }
    }

    /// Remove all entries.
    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.clear();
        }
    }

    /// Number of programmed entries.
    pub fn len(&self) -> usize {
        self.state.lock().map(|state| state.len()).unwrap_or(0)
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the device has any programmed entry.
    pub fn has_entries(&self, device: DeviceId) -> bool {
        self.state
            .lock()
            .map(|state| state.keys().any(|(attached, _)| *attached == device))
            .unwrap_or(false)
    }

    /// Look up the remapped interrupt for `(device, index)`.
    pub fn lookup(&self, device: DeviceId, index: u32) -> OmniResult<MsiDesc> {
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("IRQ remap table poisoned".into()))?;
        let Some(entry) = state.get(&(device, index)) else {
            drop(state);
            return Err(self.deny(vector_violation(
                "iommu_irq_unmapped",
                device,
                index,
                format!("device {} has no remap entry for vector {index}", device.0),
            )));
        };
        if entry.masked {
            let desc = entry.desc;
            drop(state);
            return Err(self.deny(vector_violation(
                "iommu_irq_masked",
                device,
                index,
                format!(
                    "device {} vector {index} is masked (target vector {})",
                    device.0, desc.vector
                ),
            )));
        }
        Ok(entry.desc)
    }

    fn deny(&self, violation: Violation) -> OmniError {
        let fallback = OmniError::AddressNotMapped(violation.addr);
        if let Some(checker) = &self.checker {
            if checker.mode() == CheckerMode::Off {
                return fallback;
            }
            if let Err(error) = checker.report(violation) {
                return error;
            }
        }
        fallback
    }
}

impl Default for IrqRemapTable {
    fn default() -> Self {
        Self::new()
    }
}

fn vector_violation(rule: &'static str, device: DeviceId, index: u32, detail: String) -> Violation {
    Violation {
        rule,
        addr: u64::from(index),
        size: MemAccessSize::U32,
        kind: MemAccessKind::Write,
        initiator: device.0,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::MemChecker;

    fn desc(vector: u32, data: u32) -> MsiDesc {
        MsiDesc {
            addr: 0xfee0_0000,
            data,
            vector,
        }
    }

    #[test]
    fn domains_isolate_devices() {
        let iommu = Iommu::new();
        iommu
            .map(DomainId(1), 0x1000, 0x2000, 0x8000, IommuPerms::rw())
            .expect("domain 1 map");
        iommu
            .map(DomainId(2), 0x1000, 0x2000, 0x9000, IommuPerms::rw())
            .expect("domain 2 map");
        iommu.attach(DeviceId(10), DomainId(1));
        iommu.attach(DeviceId(20), DomainId(2));

        assert_eq!(
            iommu
                .translate(DeviceId(10), 0x1100, 8, IommuAccess::Read)
                .expect("device A"),
            0x8100
        );
        assert_eq!(
            iommu
                .translate(DeviceId(20), 0x1100, 8, IommuAccess::Write)
                .expect("device B"),
            0x9100
        );
        assert!(iommu
            .translate(DeviceId(30), 0x1100, 8, IommuAccess::Read)
            .is_err());
        // Device A cannot use domain 2's address space; it only sees domain 1.
        iommu.unmap(DomainId(1), 0x1000, 0x2000);
        assert!(iommu
            .translate(DeviceId(10), 0x1100, 8, IommuAccess::Read)
            .is_err());
        assert!(iommu
            .translate(DeviceId(20), 0x1100, 8, IommuAccess::Read)
            .is_ok());
    }

    #[test]
    fn permissions_are_enforced() {
        let iommu = Iommu::new();
        iommu
            .map(DomainId(1), 0x1000, 0x2000, 0x8000, IommuPerms::ro())
            .expect("map");
        iommu.attach(DeviceId(1), DomainId(1));
        assert!(iommu
            .translate(DeviceId(1), 0x1000, 8, IommuAccess::Read)
            .is_ok());
        let error = iommu
            .translate(DeviceId(1), 0x1000, 8, IommuAccess::Write)
            .expect_err("write must be denied");
        assert!(error.to_string().contains("write access"), "{error}");
    }

    #[test]
    fn unmap_splits_mappings() {
        let iommu = Iommu::new();
        iommu
            .map(DomainId(1), 0x1000, 0x3000, 0x8000, IommuPerms::rw())
            .expect("map");
        iommu.attach(DeviceId(1), DomainId(1));
        iommu.unmap(DomainId(1), 0x1800, 0x2000);
        assert_eq!(
            iommu
                .translate(DeviceId(1), 0x1000, 0x100, IommuAccess::Read)
                .expect("low half"),
            0x8000
        );
        assert_eq!(
            iommu
                .translate(DeviceId(1), 0x2000, 0x100, IommuAccess::Read)
                .expect("high half"),
            0x9000
        );
        assert!(iommu
            .translate(DeviceId(1), 0x1800, 1, IommuAccess::Read)
            .is_err());
    }

    #[test]
    fn violations_are_reported_to_the_checker() {
        let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        let iommu = Iommu::with_checker(Arc::clone(&checker) as Arc<dyn Checker>);
        iommu.attach(DeviceId(7), DomainId(1));
        assert!(iommu
            .translate(DeviceId(7), 0x1000, 8, IommuAccess::Read)
            .is_err());
        let violations = checker.violations();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].rule, "iommu_unmapped");
        assert_eq!(violations[0].initiator, 7);

        let fail = Arc::new(MemChecker::new(CheckerMode::Fail));
        let iommu = Iommu::with_checker(Arc::clone(&fail) as Arc<dyn Checker>);
        let error = iommu
            .translate(DeviceId(9), 0x2000, 4, IommuAccess::Write)
            .expect_err("fail mode");
        assert!(error.to_string().contains("iommu_no_domain"), "{error}");
    }

    #[test]
    fn irq_remap_delivers_the_programmed_vector() {
        let table = IrqRemapTable::new();
        let device = DeviceId(3);
        table
            .program(device, 0, desc(0, 0x1234))
            .expect("program vector 0");
        table
            .program(device, 1, desc(1, 0x5678))
            .expect("program vector 1");
        assert_eq!(table.lookup(device, 0).expect("vector 0").data, 0x1234);
        assert_eq!(table.lookup(device, 1).expect("vector 1").data, 0x5678);
        assert!(table.lookup(device, 2).is_err());
        table.mask(device, 0, true).expect("mask");
        assert!(table.lookup(device, 0).is_err());
        table.mask(device, 0, false).expect("unmask");
        assert!(table.lookup(device, 0).is_ok());
        table.invalidate_device(device);
        assert!(!table.has_entries(device));
        assert!(table.lookup(device, 1).is_err());
    }

    #[test]
    fn flr_detaches_the_device_and_invalidates_only_its_irqs() {
        let iommu = Iommu::new();
        iommu
            .map(DomainId(1), 0x1000, 0x2000, 0x8000, IommuPerms::rw())
            .expect("map");
        iommu.attach(DeviceId(1), DomainId(1));
        iommu.attach(DeviceId(2), DomainId(1));
        iommu
            .program_irq(DeviceId(1), 0, desc(0, 1))
            .expect("irq 1");
        iommu
            .program_irq(DeviceId(2), 0, desc(0, 2))
            .expect("irq 2");

        iommu.reset_device(DeviceId(1));

        assert!(iommu
            .translate(DeviceId(1), 0x1000, 8, IommuAccess::Read)
            .is_err());
        assert!(!iommu.has_irq_entries(DeviceId(1)));
        // Domain mappings and the other device stay intact.
        assert!(iommu
            .translate(DeviceId(2), 0x1000, 8, IommuAccess::Read)
            .is_ok());
        assert!(iommu.lookup_irq(DeviceId(2), 0).is_ok());
    }

    #[test]
    fn reset_domain_clears_devices_and_irqs() {
        let iommu = Iommu::new();
        iommu
            .map(DomainId(5), 0x1000, 0x2000, 0x8000, IommuPerms::rw())
            .expect("map");
        iommu.attach(DeviceId(1), DomainId(5));
        iommu.program_irq(DeviceId(1), 0, desc(0, 1)).expect("irq");
        iommu.reset_domain(DomainId(5));
        assert!(iommu
            .translate(DeviceId(1), 0x1000, 8, IommuAccess::Read)
            .is_err());
        assert!(!iommu.has_irq_entries(DeviceId(1)));
    }

    #[test]
    fn invalid_vectors_are_reported_to_the_checker() {
        let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        let table = IrqRemapTable::with_checker(Arc::clone(&checker) as Arc<dyn Checker>);
        assert!(table.lookup(DeviceId(4), 9).is_err());
        let violations = checker.violations();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].rule, "iommu_irq_unmapped");
        assert_eq!(violations[0].addr, 9);
    }
}
