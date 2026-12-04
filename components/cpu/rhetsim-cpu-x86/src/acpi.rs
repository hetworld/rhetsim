//! Minimal ACPI tables for an x86 KVM guest.
//!
//! Provides an RSDP (v2), RSDT/XSDT, FADT, MADT, MCFG, a DSDT and a FACS. The
//! MADT enumerates the local APICs and the in-kernel IOAPIC; the MCFG
//! describes the PCIe ECAM window; the DSDT gives PCI0 its bus, I/O, 32-bit
//! and 64-bit MMIO windows. The FADT advertises the SMI_CMD and PM1 blocks
//! backed by the tiny PM model in `KvmCpu`, which is enough for Linux to
//! enable the ACPI interpreter.

use crate::KvmCpu;
use rhetsim_bus_pci::{ECAM_BASE, ECAM_BUSES};
use rhetsim_core::error::{OmniError, OmniResult};

/// RSDP location (inside the reserved 0xa0000-0xfffff window).
pub const RSDP_ADDR: u64 = 0x000e_0000;
const RSDT_ADDR: u64 = 0x000e_0040;
const XSDT_ADDR: u64 = 0x000e_0080;
const FADT_ADDR: u64 = 0x000e_0100;
const MADT_ADDR: u64 = 0x000e_0240;
const DSDT_ADDR: u64 = 0x000e_0c00;
const FACS_ADDR: u64 = 0x000e_1000;
const MCFG_ADDR: u64 = 0x000e_1100;
const VIOT_ADDR: u64 = 0x000e_1200;
const IOAPIC_ADDR: u32 = 0xfec0_0000;
const LOCAL_APIC_ADDR: u32 = 0xfee0_0000;

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn checksum(bytes: &[u8]) -> u8 {
    0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)))
}

fn table_header(signature: &[u8; 4], revision: u8, length: usize) -> Vec<u8> {
    let mut table = vec![0u8; length];
    table[0..4].copy_from_slice(signature);
    put_u32(&mut table, 4, length as u32);
    table[8] = revision;
    table[10..16].copy_from_slice(b"RHETSI");
    table[16..24].copy_from_slice(b"RHETSIM ");
    put_u32(&mut table, 24, 1);
    table[28..32].copy_from_slice(b"RHET");
    put_u32(&mut table, 32, 1);
    table
}

fn finish(table: &mut [u8]) {
    table[9] = checksum(table);
}

fn gas(buf: &mut [u8], offset: usize, width: u8, access: u8, address: u64) {
    buf[offset] = 1; // System I/O
    buf[offset + 1] = width;
    buf[offset + 2] = 0;
    buf[offset + 3] = access;
    put_u64(buf, offset + 4, address);
}

fn fadt(facs: u32, dsdt: u32) -> Vec<u8> {
    // ACPI 5.0 FADT (268 bytes).
    let mut table = table_header(b"FACP", 5, 268);
    put_u32(&mut table, 0x24, facs); // FACS
    put_u32(&mut table, 0x28, dsdt); // DSDT
    put_u16(&mut table, 0x2e, 9); // SCI_INT
    put_u32(&mut table, 0x30, 0xb2); // SMI_CMD
    table[0x34] = 0xf1; // ACPI_ENABLE
    table[0x35] = 0xf0; // ACPI_DISABLE
    put_u32(&mut table, 0x38, 0x600); // PM1a_EVT_BLK
    put_u32(&mut table, 0x40, 0x604); // PM1a_CNT_BLK
    put_u32(&mut table, 0x4c, 0x608); // PM_TMR_BLK
    table[0x58] = 4; // PM1_EVT_LEN
    table[0x59] = 2; // PM1_CNT_LEN
    table[0x5b] = 4; // PM_TMR_LEN
    put_u32(&mut table, 0x70, (1 << 8) | (1 << 10)); // TMR_VAL_EXT | RESET_REG_SUP
    gas(&mut table, 0x74, 8, 1, 0xcf9); // RESET_REG (System I/O, byte access)
    table[0x80] = 0x06; // RESET_VALUE (SYS_RST | RST_CPU)
    put_u64(&mut table, 0x84, facs as u64); // X_FACS
    put_u64(&mut table, 0x8c, dsdt as u64); // X_DSDT
    gas(&mut table, 0x94, 32, 3, 0x600); // X_PM1a_EVT_BLK
    gas(&mut table, 0xac, 16, 2, 0x604); // X_PM1a_CNT_BLK
    gas(&mut table, 0xd0, 32, 3, 0x608); // X_PM_TMR_BLK
    finish(&mut table);
    table
}

fn facs() -> Vec<u8> {
    let mut table = vec![0u8; 64];
    table[0..4].copy_from_slice(b"FACS");
    put_u32(&mut table, 4, 64);
    table[32] = 2; // version
    table
}

fn madt(cpu_count: usize) -> Vec<u8> {
    let entries = cpu_count * 8 + 12 + 10;
    let mut table = table_header(b"APIC", 5, 44 + entries);
    put_u32(&mut table, 36, LOCAL_APIC_ADDR);
    put_u32(&mut table, 40, 1); // PCAT_COMPAT

    let mut offset = 44;
    for cpu in 0..cpu_count {
        table[offset] = 0; // Processor Local APIC
        table[offset + 1] = 8;
        table[offset + 2] = cpu as u8; // ACPI processor ID
        table[offset + 3] = cpu as u8; // APIC ID
        put_u32(&mut table, offset + 4, 1); // enabled
        offset += 8;
    }

    table[offset] = 1; // IOAPIC
    table[offset + 1] = 12;
    table[offset + 2] = 0; // IOAPIC ID
    put_u32(&mut table, offset + 4, IOAPIC_ADDR);
    put_u32(&mut table, offset + 8, 0); // GSI base
    offset += 12;

    // ISA IRQ0 is wired to GSI2 on a PC.
    table[offset] = 2; // Interrupt Source Override
    table[offset + 1] = 10;
    table[offset + 2] = 0; // bus 0 (ISA)
    table[offset + 3] = 0; // source IRQ0
    put_u32(&mut table, offset + 4, 2); // GSI2
    put_u16(&mut table, offset + 8, 0); // conforms to bus
    finish(&mut table);
    table
}

fn mcfg() -> Vec<u8> {
    let mut table = table_header(b"MCFG", 1, 44 + 16);
    put_u64(&mut table, 44, ECAM_BASE);
    put_u16(&mut table, 52, 0); // PCI segment group
    table[54] = 0; // start bus
    table[55] = (ECAM_BUSES - 1) as u8;
    finish(&mut table);
    table
}

fn dsdt() -> Vec<u8> {
    // Scope(\_SB) { Device(PCI0) { _HID PNP0A08 (PCIe bus), _CID PNP0A03, _UID 0, _OSC
    // (PCIe UUID, revision 1, grants PCIe capability control), _PRT mapping
    // INTA# of the PCIe root ports at 00:04.0-00:1c.0 to GSIs 16-22, _CRS:
    // buses 0-15, 0xCF8 config ports, a small I/O window, a 256 MiB 32-bit
    // MMIO window and a 512 MiB 64-bit MMIO window at 0x100000000 } }, plus
    // Name(\_S5, Package(2) { 0, 0 }). Compiled from ASL with iasl.
    //
    // The _OSC method is the minimal PCIe negotiation Linux needs before it
    // treats the host bridge as a PCIe root complex.
    const AML: [u8; 363] = [
        0x10, 0x40, 0x16, 0x5f, 0x53, 0x42, 0x5f, 0x5b, 0x82, 0x48, 0x15, 0x50, 0x43, 0x49, 0x30,
        0x08, 0x5f, 0x48, 0x49, 0x44, 0x0c, 0x41, 0xd0, 0x0a, 0x08, 0x08, 0x5f, 0x43, 0x49, 0x44,
        0x0c, 0x41, 0xd0, 0x0a, 0x03, 0x08, 0x5f, 0x55, 0x49, 0x44, 0x00, 0x14, 0x44, 0x07, 0x5f,
        0x4f, 0x53, 0x43, 0x0c, 0x8a, 0x6b, 0x00, 0x43, 0x44, 0x57, 0x31, 0xa0, 0x46, 0x05, 0x93,
        0x68, 0x11, 0x13, 0x0a, 0x10, 0x5b, 0x4d, 0xdb, 0x33, 0xf7, 0x1f, 0x1c, 0x40, 0x96, 0x57,
        0x74, 0x41, 0xc0, 0x3d, 0xd7, 0x66, 0xa0, 0x30, 0x93, 0x69, 0x01, 0xa0, 0x1e, 0x93, 0x6a,
        0x0a, 0x03, 0x8a, 0x6b, 0x0a, 0x08, 0x43, 0x44, 0x57, 0x33, 0x7b, 0x43, 0x44, 0x57, 0x33,
        0x0a, 0x10, 0x43, 0x44, 0x57, 0x33, 0x70, 0x00, 0x43, 0x44, 0x57, 0x31, 0xa1, 0x0c, 0x7d,
        0x43, 0x44, 0x57, 0x31, 0x0a, 0x10, 0x43, 0x44, 0x57, 0x31, 0xa1, 0x0c, 0x7d, 0x43, 0x44,
        0x57, 0x31, 0x0a, 0x08, 0x43, 0x44, 0x57, 0x31, 0xa1, 0x0c, 0x7d, 0x43, 0x44, 0x57, 0x31,
        0x0a, 0x04, 0x43, 0x44, 0x57, 0x31, 0xa4, 0x6b, 0x08, 0x5f, 0x50, 0x52, 0x54, 0x12, 0x47,
        0x05, 0x07, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x04, 0x00, 0x00, 0x00, 0x0a, 0x10, 0x12,
        0x0b, 0x04, 0x0c, 0xff, 0xff, 0x08, 0x00, 0x00, 0x00, 0x0a, 0x11, 0x12, 0x0b, 0x04, 0x0c,
        0xff, 0xff, 0x0c, 0x00, 0x00, 0x00, 0x0a, 0x12, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x10,
        0x00, 0x00, 0x00, 0x0a, 0x13, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x14, 0x00, 0x00, 0x00,
        0x0a, 0x14, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x18, 0x00, 0x00, 0x00, 0x0a, 0x15, 0x12,
        0x0b, 0x04, 0x0c, 0xff, 0xff, 0x1c, 0x00, 0x00, 0x00, 0x0a, 0x16, 0x08, 0x5f, 0x43, 0x52,
        0x53, 0x11, 0x40, 0x06, 0x0a, 0x5c, 0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x0f, 0x00, 0x00, 0x00, 0x10, 0x00, 0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08,
        0x47, 0x01, 0x00, 0x10, 0xfe, 0x10, 0x01, 0xff, 0x86, 0x09, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x80, 0x00, 0x00, 0x00, 0x10, 0x8a, 0x2b, 0x00, 0x00, 0x0c, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff,
        0x1f, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x79, 0x00, 0x08, 0x5f, 0x53, 0x35, 0x5f, 0x12, 0x04,
        0x02, 0x00, 0x00,
    ];
    let mut table = table_header(b"DSDT", 2, 36 + AML.len());
    table[36..].copy_from_slice(&AML);
    finish(&mut table);
    table
}

fn rsdt_entry(table: &mut [u8], index: usize, address: u32) {
    put_u32(table, 36 + index * 4, address);
}

fn xsdt_entry(table: &mut [u8], index: usize, address: u64) {
    put_u64(table, 36 + index * 8, address);
}

fn viot(iommu_bdf: u16) -> Vec<u8> {
    // VIOT: a PCI range covering the buses after the IOMMU's own bus, plus
    // the virtio-iommu PCI node. The IOMMU and devices attached before it
    // (boot disks) must stay outside its scope.
    let start_bus = (iommu_bdf >> 8).wrapping_add(1);
    let mut table = table_header(b"VIOT", 0, 88);
    put_u16(&mut table, 36, 2); // node_count
    put_u16(&mut table, 38, 48); // node_offset

    // acpi_viot_pci_range at table offset 48.
    table[48] = 0x01;
    put_u16(&mut table, 50, 24);
    put_u32(&mut table, 52, 0); // endpoint_start
    put_u16(&mut table, 56, 0); // segment_start
    put_u16(&mut table, 58, 0); // segment_end
    put_u16(&mut table, 60, start_bus << 8); // BDF start
    put_u16(&mut table, 62, 0x0fff); // BDF end: bus 15, all dev/fn
    put_u16(&mut table, 64, 72); // output IOMMU node offset

    // acpi_viot_virtio_iommu_pci at table offset 72.
    table[72] = 0x03;
    put_u16(&mut table, 74, 16);
    put_u16(&mut table, 76, 0); // segment
    put_u16(&mut table, 78, iommu_bdf);
    finish(&mut table);
    table
}

/// Build and load the ACPI tables for `cpu_count` local APICs.
///
/// When `viot_iommu_bdf` is set, a VIOT table associates PCI buses 2-15 with
/// that virtio-iommu PCI function. Returns the RSDP address to store in
/// `boot_params.acpi_rsdp_addr`.
pub(crate) fn install(
    cpu: &mut KvmCpu,
    cpu_count: usize,
    viot_iommu_bdf: Option<u16>,
) -> OmniResult<u64> {
    if cpu_count == 0 || cpu_count > 256 {
        return Err(OmniError::InvalidConfig(format!(
            "invalid ACPI CPU count {cpu_count}"
        )));
    }

    let dsdt = dsdt();
    let facs = facs();
    let fadt = fadt(FACS_ADDR as u32, DSDT_ADDR as u32);
    let madt = madt(cpu_count);
    let mcfg = mcfg();

    let viot_table = viot_iommu_bdf.map(viot);
    let entry_count = if viot_table.is_some() { 5 } else { 4 };
    let mut rsdt = table_header(b"RSDT", 1, 36 + 4 * entry_count);
    rsdt_entry(&mut rsdt, 0, FADT_ADDR as u32);
    rsdt_entry(&mut rsdt, 1, MADT_ADDR as u32);
    rsdt_entry(&mut rsdt, 2, DSDT_ADDR as u32);
    rsdt_entry(&mut rsdt, 3, MCFG_ADDR as u32);
    if viot_table.is_some() {
        rsdt_entry(&mut rsdt, 4, VIOT_ADDR as u32);
    }
    finish(&mut rsdt);

    let mut xsdt = table_header(b"XSDT", 1, 36 + 8 * entry_count);
    xsdt_entry(&mut xsdt, 0, FADT_ADDR);
    xsdt_entry(&mut xsdt, 1, MADT_ADDR);
    xsdt_entry(&mut xsdt, 2, DSDT_ADDR);
    xsdt_entry(&mut xsdt, 3, MCFG_ADDR);
    if viot_table.is_some() {
        xsdt_entry(&mut xsdt, 4, VIOT_ADDR);
    }
    finish(&mut xsdt);

    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"RHETSI");
    rsdp[15] = 2; // ACPI 2.0+
    put_u32(&mut rsdp, 16, RSDT_ADDR as u32);
    put_u32(&mut rsdp, 20, 36);
    put_u64(&mut rsdp, 24, XSDT_ADDR);
    rsdp[8] = checksum(&rsdp[..20]);
    rsdp[32] = checksum(&rsdp);

    cpu.load(RSDP_ADDR, &rsdp)?;
    cpu.load(RSDT_ADDR, &rsdt)?;
    cpu.load(XSDT_ADDR, &xsdt)?;
    cpu.load(FADT_ADDR, &fadt)?;
    cpu.load(MADT_ADDR, &madt)?;
    cpu.load(DSDT_ADDR, &dsdt)?;
    cpu.load(MCFG_ADDR, &mcfg)?;
    if let Some(viot) = viot_table {
        cpu.load(VIOT_ADDR, &viot)?;
    }
    cpu.load(FACS_ADDR, &facs)?;
    Ok(RSDP_ADDR)
}

/// ACPI tables packaged for OVMF's QEMU fw_cfg linker/loader.
pub(crate) struct FirmwareAcpi {
    /// `etc/acpi/tables` contents: XSDT container, FADT, MADT, MCFG, DSDT.
    pub tables: Vec<u8>,
    /// `etc/table-loader` contents (128-byte QEMU loader commands).
    pub loader: Vec<u8>,
}

const LOADER_ENTRY_SIZE: usize = 128;
const LOADER_FILE_NAME_SIZE: usize = 56;
const LOADER_ALLOCATE: u32 = 1;
const LOADER_ADD_POINTER: u32 = 2;
const LOADER_ADD_CHECKSUM: u32 = 3;
const LOADER_ALLOC_HIGH: u8 = 1;

fn loader_entry(kind: u32) -> [u8; LOADER_ENTRY_SIZE] {
    let mut entry = [0u8; LOADER_ENTRY_SIZE];
    entry[0..4].copy_from_slice(&kind.to_le_bytes());
    entry
}

fn loader_name(entry: &mut [u8; LOADER_ENTRY_SIZE], offset: usize, name: &str) {
    let bytes = name.as_bytes();
    let length = bytes.len().min(LOADER_FILE_NAME_SIZE - 1);
    entry[offset..offset + length].copy_from_slice(&bytes[..length]);
}

fn loader_allocate(name: &str, alignment: u32, zone: u8) -> [u8; LOADER_ENTRY_SIZE] {
    let mut entry = loader_entry(LOADER_ALLOCATE);
    loader_name(&mut entry, 4, name);
    entry[60..64].copy_from_slice(&alignment.to_le_bytes());
    entry[64] = zone;
    entry
}

fn loader_add_pointer(
    pointer_file: &str,
    pointee_file: &str,
    pointer_offset: u32,
    pointer_size: u8,
) -> [u8; LOADER_ENTRY_SIZE] {
    let mut entry = loader_entry(LOADER_ADD_POINTER);
    loader_name(&mut entry, 4, pointer_file);
    loader_name(&mut entry, 60, pointee_file);
    entry[116..120].copy_from_slice(&pointer_offset.to_le_bytes());
    entry[120] = pointer_size;
    entry
}

fn loader_add_checksum(
    file: &str,
    result_offset: u32,
    start: u32,
    length: u32,
) -> [u8; LOADER_ENTRY_SIZE] {
    let mut entry = loader_entry(LOADER_ADD_CHECKSUM);
    loader_name(&mut entry, 4, file);
    entry[60..64].copy_from_slice(&result_offset.to_le_bytes());
    entry[64..68].copy_from_slice(&start.to_le_bytes());
    entry[68..72].copy_from_slice(&length.to_le_bytes());
    entry
}

/// Build the ACPI tables and QEMU loader script for an OVMF firmware boot.
///
/// The tables live in one `etc/acpi/tables` blob. Cross-table pointers start
/// as offsets into that blob; the loader adds the OVMF-chosen allocation base,
/// then recomputes the table checksums. OVMF installs every AddPointer target
/// that looks like an ACPI table, so the XSDT entries and the FADT's X_DSDT
/// drive installation. RSDT/XSDT themselves are rebuilt by the ACPI table
/// protocol. A VIOT table is added when `viot_iommu_bdf` names a
/// virtio-iommu function.
pub(crate) fn firmware_acpi(
    cpu_count: usize,
    viot_iommu_bdf: Option<u16>,
) -> OmniResult<FirmwareAcpi> {
    if cpu_count == 0 || cpu_count > 256 {
        return Err(OmniError::InvalidConfig(format!(
            "invalid ACPI CPU count {cpu_count}"
        )));
    }

    let mut madt = madt(cpu_count);
    let mut mcfg = mcfg();
    let mut dsdt = dsdt();
    let mut viot_table = viot_iommu_bdf.map(viot);
    // The loader computes the checksums after patching pointers.
    madt[9] = 0;
    mcfg[9] = 0;
    dsdt[9] = 0;
    if let Some(table) = viot_table.as_mut() {
        table[9] = 0;
    }
    let mut fadt = fadt(0, 0);
    fadt[9] = 0;

    let align4 = |value: usize| (value + 3) & !3;
    let entry_count = if viot_table.is_some() { 5 } else { 4 };
    let xsdt_len = 36 + 8 * entry_count;
    let fadt_off = align4(xsdt_len);
    let madt_off = align4(fadt_off + fadt.len());
    let mcfg_off = align4(madt_off + madt.len());
    let dsdt_off = align4(mcfg_off + mcfg.len());
    let viot_off = viot_table.as_ref().map(|_| align4(dsdt_off + dsdt.len()));
    let tables_len = viot_off.map_or(dsdt_off + dsdt.len(), |offset| {
        offset + viot_table.as_ref().map_or(0, Vec::len)
    });
    put_u64(&mut fadt, 0x8c, dsdt_off as u64); // X_DSDT (relative to the blob)

    let mut xsdt = table_header(b"XSDT", 1, xsdt_len);
    xsdt_entry(&mut xsdt, 0, fadt_off as u64);
    xsdt_entry(&mut xsdt, 1, madt_off as u64);
    xsdt_entry(&mut xsdt, 2, dsdt_off as u64);
    xsdt_entry(&mut xsdt, 3, mcfg_off as u64);
    if let Some(offset) = viot_off {
        xsdt_entry(&mut xsdt, 4, offset as u64);
    }
    xsdt[9] = 0;

    let mut tables = vec![0u8; tables_len];
    tables[..xsdt.len()].copy_from_slice(&xsdt);
    tables[fadt_off..fadt_off + fadt.len()].copy_from_slice(&fadt);
    tables[madt_off..madt_off + madt.len()].copy_from_slice(&madt);
    tables[mcfg_off..mcfg_off + mcfg.len()].copy_from_slice(&mcfg);
    tables[dsdt_off..dsdt_off + dsdt.len()].copy_from_slice(&dsdt);
    if let (Some(offset), Some(table)) = (viot_off, viot_table.as_ref()) {
        tables[offset..offset + table.len()].copy_from_slice(table);
    }

    let file = "etc/acpi/tables";
    let mut loader = Vec::new();
    loader.extend_from_slice(&loader_allocate(file, 0x1000, LOADER_ALLOC_HIGH));
    for index in 0..entry_count {
        loader.extend_from_slice(&loader_add_pointer(file, file, (36 + index * 8) as u32, 8));
    }
    loader.extend_from_slice(&loader_add_pointer(file, file, (fadt_off + 0x8c) as u32, 8));
    let mut checksums = vec![
        (fadt_off, fadt.len()),
        (madt_off, madt.len()),
        (mcfg_off, mcfg.len()),
        (dsdt_off, dsdt.len()),
    ];
    if let (Some(offset), Some(table)) = (viot_off, viot_table.as_ref()) {
        checksums.push((offset, table.len()));
    }
    for (offset, length) in checksums {
        loader.extend_from_slice(&loader_add_checksum(
            file,
            (offset + 9) as u32,
            offset as u32,
            length as u32,
        ));
    }

    Ok(FirmwareAcpi { tables, loader })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn viot_pci_range_and_iommu_node_layout() {
        let table = viot(0x0100);
        assert_eq!(&table[0..4], b"VIOT");
        assert_eq!(u32_at(&table, 4), 88);
        assert_eq!(checksum(&table), 0);
        assert_eq!(u16_at(&table, 36), 2); // node_count
        assert_eq!(u16_at(&table, 38), 48); // node_offset

        // PCI range node: buses 2-15, endpoint_start 0, output IOMMU node.
        assert_eq!(table[48], 0x01);
        assert_eq!(u16_at(&table, 50), 24);
        assert_eq!(u32_at(&table, 52), 0);
        assert_eq!(u16_at(&table, 56), 0); // segment_start
        assert_eq!(u16_at(&table, 58), 0); // segment_end
        assert_eq!(u16_at(&table, 60), 0x0200);
        assert_eq!(u16_at(&table, 62), 0x0fff);
        assert_eq!(u16_at(&table, 64), 72);

        // Virtio-iommu PCI node at offset 72, BDF 0x0100.
        assert_eq!(table[72], 0x03);
        assert_eq!(u16_at(&table, 74), 16);
        assert_eq!(u16_at(&table, 76), 0);
        assert_eq!(u16_at(&table, 78), 0x0100);
    }

    #[test]
    fn viot_range_starts_after_the_iommu_bus() {
        let table = viot(0x0200);
        assert_eq!(u16_at(&table, 60), 0x0300);
        assert_eq!(u16_at(&table, 62), 0x0fff);
    }

    #[test]
    fn firmware_acpi_adds_viot_when_requested() {
        let acpi = firmware_acpi(1, Some(0x0200)).expect("firmware ACPI");
        assert_eq!(u32_at(&acpi.tables, 4), 36 + 8 * 5);
        let offset = {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&acpi.tables[36 + 8 * 4..36 + 8 * 5]);
            u64::from_le_bytes(bytes) as usize
        };
        assert_eq!(&acpi.tables[offset..offset + 4], b"VIOT");
        assert_eq!(acpi.tables[offset + 9], 0); // loader fills the checksum
                                                // 1 Allocate + 5 XSDT pointers + 1 X_DSDT pointer + 5 checksums.
        assert_eq!(acpi.loader.len(), 12 * LOADER_ENTRY_SIZE);
        let pointers = (0..12)
            .filter(|index| {
                let start = index * LOADER_ENTRY_SIZE;
                u32::from_le_bytes(acpi.loader[start..start + 4].try_into().unwrap())
                    == LOADER_ADD_POINTER
            })
            .count();
        assert_eq!(pointers, 6);
    }
}
