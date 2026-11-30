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
    assert_eq!(params[0x1e8], 3);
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
fn rejects_non_bzimage() {
    let mut image = synthetic_bzimage(&com1_payload32(b"X"), 0x20_0000);
    image[0x202] = 0;
    assert!(BzImage::parse(&image).is_err());
}
