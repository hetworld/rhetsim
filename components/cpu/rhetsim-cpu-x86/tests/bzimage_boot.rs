//! bzImage loader test: a synthetic image with a tiny 32-bit payload exercises
//! boot_params construction and the 32-bit boot-protocol entry.
//! Skipped without /dev/kvm.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::bzimage::{
    BzImage, BzImageOptions, BOOT_PARAMS_ADDR, CMDLINE_ADDR, KERNEL_LOAD_ADDR,
};
use rhetsim_cpu_x86::{CpuMode, KvmCpu};

fn put_u16(image: &mut [u8], offset: usize, value: u16) {
    image[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(image: &mut [u8], offset: usize, value: u32) {
    image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn synthetic_bzimage(protected: &[u8], init_size: u32) -> Vec<u8> {
    let setup_sects = 1usize;
    let setup_size = (setup_sects + 1) * 512;
    let mut image = vec![0u8; setup_size + protected.len()];
    image[0x1fe..0x200].copy_from_slice(&[0x55, 0xaa]);
    image[0x1f1] = setup_sects as u8;
    image[0x202..0x206].copy_from_slice(b"HdrS");
    put_u16(&mut image, 0x206, 0x020f);
    image[0x211] = 0x01; // LOADED_HIGH
    put_u32(&mut image, 0x214, KERNEL_LOAD_ADDR as u32);
    put_u32(&mut image, 0x22c, 0x37ff_ffff);
    put_u32(&mut image, 0x238, 2048);
    put_u32(&mut image, 0x260, init_size);
    image[setup_size..].copy_from_slice(protected);
    image
}

fn com1_payload32(message: &[u8]) -> Vec<u8> {
    let mut code = Vec::new();
    for &byte in message {
        code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00]); // mov edx, 0x3f8
        code.extend_from_slice(&[0xb0, byte]); // mov al, imm8
        code.push(0xee); // out dx, al
    }
    code.push(0xf4); // hlt
    code
}

#[test]
fn synthetic_bzimage_boots_32bit_payload() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM bzImage test: /dev/kvm is unavailable");
        return;
    }

    let marker = b"RHETSIM_BZIMAGE_OK\n";
    let image = synthetic_bzimage(&com1_payload32(marker), 0x20_0000);
    let bzimage = BzImage::parse(&image).expect("parse synthetic bzImage");

    let mut cpu =
        KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Protected32).expect("create CPU");
    let boot = bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline: "console=ttyS0",
                initrd: None,
                cpu_count: 1,
                acpi: false,
                viot_iommu_bdf: None,
            },
        )
        .expect("load bzImage");
    assert_eq!(boot.entry, KERNEL_LOAD_ADDR);
    assert_eq!(boot.boot_params, BOOT_PARAMS_ADDR);
    assert_eq!(boot.cmdline, CMDLINE_ADDR);
    assert!(boot.initrd.is_none());

    let params = cpu
        .read_guest(BOOT_PARAMS_ADDR, 0x1000)
        .expect("read boot_params");
    assert_eq!(&params[0x202..0x206], b"HdrS");
    assert_eq!(params[0x211] & 0x03, 0x01); // LOADED_HIGH, no KASLR
    assert_eq!(
        u32::from_le_bytes(params[0x214..0x218].try_into().unwrap()),
        KERNEL_LOAD_ADDR as u32
    );
    assert_eq!(
        u32::from_le_bytes(params[0x228..0x22c].try_into().unwrap()),
        CMDLINE_ADDR as u32
    );
    assert_eq!(params[0x1e8], 4);
    let e820 = |index: usize| {
        let offset = 0x2d0 + index * 20;
        (
            u64::from_le_bytes(params[offset..offset + 8].try_into().unwrap()),
            u64::from_le_bytes(params[offset + 8..offset + 16].try_into().unwrap()),
            u32::from_le_bytes(params[offset + 16..offset + 20].try_into().unwrap()),
        )
    };
    assert_eq!(e820(0).0, 0);
    assert_eq!(e820(0).2, 1);
    assert_eq!(e820(2).0, 0x100000);
    assert_eq!(e820(2).2, 1);
    assert_eq!(e820(3).0, 0xE000_0000);
    assert_eq!(e820(3).1, 0x100_0000);
    assert_eq!(e820(3).2, 2);
    let cmdline = cpu.read_guest(CMDLINE_ADDR, 14).expect("read cmdline");
    assert_eq!(&cmdline, b"console=ttyS0\0");

    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0);
    assert!(cpu.halted());
    assert_eq!(cpu.output(), marker);
}

#[test]
fn bzimage_loads_initrd_below_memory() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM bzImage test: /dev/kvm is unavailable");
        return;
    }

    let image = synthetic_bzimage(&com1_payload32(b"X"), 0x20_0000);
    let bzimage = BzImage::parse(&image).expect("parse synthetic bzImage");
    let initrd = vec![0x5au8; 0x2000];

    let mut cpu =
        KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Protected32).expect("create CPU");
    let boot = bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline: "console=ttyS0",
                initrd: Some(&initrd),
                cpu_count: 1,
                acpi: false,
                viot_iommu_bdf: None,
            },
        )
        .expect("load bzImage with initrd");

    let (addr, size) = boot.initrd.expect("initrd recorded");
    assert_eq!(size, initrd.len() as u64);
    assert_eq!(addr % 4096, 0);
    assert!(addr + size <= 16 * 1024 * 1024);
    assert_eq!(cpu.read_guest(addr, initrd.len()).unwrap(), initrd);

    let params = cpu
        .read_guest(BOOT_PARAMS_ADDR, 0x1000)
        .expect("read boot_params");
    assert_eq!(
        u32::from_le_bytes(params[0x218..0x21c].try_into().unwrap()) as u64,
        addr
    );
    assert_eq!(
        u32::from_le_bytes(params[0x21c..0x220].try_into().unwrap()) as u64,
        size
    );
}

#[test]
fn acpi_tables_are_valid() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM bzImage test: /dev/kvm is unavailable");
        return;
    }

    let image = synthetic_bzimage(&com1_payload32(b"X"), 0x20_0000);
    let bzimage = BzImage::parse(&image).expect("parse synthetic bzImage");
    let mut cpu =
        KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Protected32).expect("create CPU");
    bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline: "console=ttyS0",
                initrd: None,
                cpu_count: 1,
                acpi: true,
                viot_iommu_bdf: None,
            },
        )
        .expect("load bzImage with ACPI");

    let params = cpu.read_guest(BOOT_PARAMS_ADDR, 0x1000).unwrap();
    let rsdp_addr = u64::from_le_bytes(params[0x70..0x78].try_into().unwrap());
    assert_eq!(rsdp_addr, 0x000e_0000);
    let rsdp = cpu.read_guest(rsdp_addr, 36).unwrap();
    assert_eq!(&rsdp[0..8], b"RSD PTR ");
    assert_eq!(rsdp.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

    let fadt = cpu.read_guest(0x000e_0100, 268).unwrap();
    assert_eq!(&fadt[0..4], b"FACP");
    assert_eq!(
        u32::from_le_bytes(fadt[0x38..0x3c].try_into().unwrap()),
        0x600
    );
    assert_eq!(
        u32::from_le_bytes(fadt[0x40..0x44].try_into().unwrap()),
        0x604
    );
    assert_eq!(fadt[0x58], 4);
    assert_eq!(fadt[0x59], 2);
    assert_eq!(fadt[0x34], 0xf1);
    assert_eq!(
        u32::from_le_bytes(fadt[0x30..0x34].try_into().unwrap()),
        0xb2
    );
    assert_eq!(fadt[0xac], 1); // X_PM1a_CNT_BLK space id: System I/O
    assert_eq!(
        u64::from_le_bytes(fadt[0xb0..0xb8].try_into().unwrap()),
        0x604
    );
    assert_eq!(fadt[0x94], 1); // X_PM1a_EVT_BLK
    assert_eq!(
        u64::from_le_bytes(fadt[0x98..0xa0].try_into().unwrap()),
        0x600
    );
    let flags = u32::from_le_bytes(fadt[0x70..0x74].try_into().unwrap());
    assert_ne!(flags & (1 << 10), 0); // RESET_REG_SUP
    assert_eq!(fadt[0x74], 1); // RESET_REG space: System I/O
    assert_eq!(fadt[0x75], 8); // RESET_REG bit width
    assert_eq!(fadt[0x77], 1); // RESET_REG access size: byte
    assert_eq!(
        u64::from_le_bytes(fadt[0x78..0x80].try_into().unwrap()),
        0xcf9
    );
    assert_eq!(fadt[0x80], 0x06); // RESET_VALUE
    assert_eq!(fadt.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

    let mcfg = cpu.read_guest(0x000e_1100, 60).unwrap();
    assert_eq!(&mcfg[0..4], b"MCFG");
    assert_eq!(
        u64::from_le_bytes(mcfg[44..52].try_into().unwrap()),
        0xE000_0000
    );
    assert_eq!(mcfg[54], 0); // start bus
    assert_eq!(mcfg[55], 15); // end bus
    assert_eq!(mcfg.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

    let dsdt = cpu.read_guest(0x000e_0c00, 399).unwrap();
    assert_eq!(&dsdt[0..4], b"DSDT");
    assert_eq!(u32::from_le_bytes(dsdt[4..8].try_into().unwrap()), 399);
    assert!(dsdt[36..].windows(4).any(|name| name == b"_S5_"));
    assert!(dsdt[36..].windows(4).any(|name| name == b"PCI0"));
    assert!(dsdt[36..].windows(4).any(|name| name == b"_PRT"));
    assert!(dsdt[36..].contains(&0x8a)); // QWordMemory descriptor
    assert!(dsdt[36..]
        .windows(4)
        .any(|id| id == [0x41, 0xd0, 0x0a, 0x08])); // PNP0A08
    let end = dsdt.len();
    assert_eq!(
        &dsdt[end - 10..],
        &[0x08, 0x5f, 0x53, 0x35, 0x5f, 0x12, 0x04, 0x02, 0x00, 0x00]
    );
}

#[test]
fn acpi_madt_lists_requested_cpus() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM bzImage test: /dev/kvm is unavailable");
        return;
    }

    let image = synthetic_bzimage(&com1_payload32(b"X"), 0x20_0000);
    let bzimage = BzImage::parse(&image).expect("parse synthetic bzImage");
    let mut cpu = KvmCpu::new_with_irqchip_smp("cpu0", 16 * 1024 * 1024, CpuMode::Protected32, 2)
        .expect("create 2-vCPU VM");
    bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline: "console=ttyS0",
                initrd: None,
                cpu_count: 2,
                acpi: true,
                viot_iommu_bdf: None,
            },
        )
        .expect("load bzImage with ACPI and two CPUs");

    let params = cpu.read_guest(BOOT_PARAMS_ADDR, 0x1000).unwrap();
    let rsdp_addr = u64::from_le_bytes(params[0x70..0x78].try_into().unwrap());
    let rsdp = cpu.read_guest(rsdp_addr, 36).unwrap();
    let xsdt_addr = u64::from_le_bytes(rsdp[24..32].try_into().unwrap());
    let xsdt_header = cpu.read_guest(xsdt_addr, 36).unwrap();
    let xsdt_len = u32::from_le_bytes(xsdt_header[4..8].try_into().unwrap()) as usize;
    let xsdt = cpu.read_guest(xsdt_addr, xsdt_len).unwrap();

    let madt_addr = xsdt[36..]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| u64::from_le_bytes(*entry))
        .find(|&addr| {
            cpu.read_guest(addr, 4)
                .map(|sig| &sig == b"APIC")
                .unwrap_or(false)
        })
        .expect("MADT present in XSDT");
    let madt_header = cpu.read_guest(madt_addr, 44).unwrap();
    let madt_len = u32::from_le_bytes(madt_header[4..8].try_into().unwrap()) as usize;
    let madt = cpu.read_guest(madt_addr, madt_len).unwrap();
    assert_eq!(madt.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

    let mut local_apics = Vec::new();
    let mut offset = 44;
    while offset + 2 <= madt_len {
        let entry_type = madt[offset];
        let entry_len = madt[offset + 1] as usize;
        assert!(entry_len >= 2, "MADT entry too short at {offset}");
        if entry_type == 0 {
            local_apics.push(madt[offset + 3]); // APIC ID
        }
        offset += entry_len;
    }
    assert_eq!(local_apics, vec![0, 1]);
}

#[test]
fn rejects_non_bzimage() {
    let mut image = synthetic_bzimage(&com1_payload32(b"X"), 0x20_0000);
    image[0x202] = 0;
    assert!(BzImage::parse(&image).is_err());
}
