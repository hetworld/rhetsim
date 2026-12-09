//! In-kernel PIT test: the guest initializes the 8259 PIC, programs PIT
//! channel 0, enables interrupts and spins; IRQ0 must reach the handler.
//! Skipped without /dev/kvm.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::{CpuMode, KvmCpu};

const IDT_ADDR: u64 = 0x2000;
const HANDLER_ADDR: u64 = 0x3000;
const IDT_DESC_ADDR: u64 = 0x4000;
const DEBUG_EXIT_PORT: u16 = 0xf4;
const TIMER_VECTOR: u8 = 0x20;

fn idt_entry(handler: u64) -> [u8; 8] {
    let mut entry = [0u8; 8];
    entry[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
    entry[2..4].copy_from_slice(&0x0008u16.to_le_bytes());
    entry[4] = 0;
    entry[5] = 0x8e; // present, DPL 0, 32-bit interrupt gate
    entry[6..8].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
    entry
}

fn main_payload() -> Vec<u8> {
    let mut code = Vec::new();
    // mov eax, IDT_DESC_ADDR; lidt [eax]
    code.push(0xb8);
    code.extend_from_slice(&(IDT_DESC_ADDR as u32).to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x01, 0x18]);

    // PIC init: ICW1..ICW4, then unmask IRQ0 (vector base 0x20).
    let pic_writes = [
        (0x11, 0x20),
        (0x11, 0xa0),
        (0x20, 0x21),
        (0x28, 0xa1),
        (0x04, 0x21),
        (0x02, 0xa1),
        (0x01, 0x21),
        (0x01, 0xa1),
        (0xfe, 0x21),
    ];
    for (value, port) in pic_writes {
        code.extend_from_slice(&[0xb0, value, 0xe6, port]);
    }

    // PIT channel 0: mode 2, lobyte/hibyte, divisor 0x1000 (~291 Hz).
    for (value, port) in [(0x34, 0x43), (0x00, 0x40), (0x10, 0x40)] {
        code.extend_from_slice(&[0xb0, value, 0xe6, port]);
    }

    // sti; mov ecx, 0x01000000; loop $; out 0xf4, al (failure fallback).
    code.push(0xfb);
    code.push(0xb9);
    code.extend_from_slice(&0x0100_0000u32.to_le_bytes());
    code.extend_from_slice(&[0xe2, 0xfe]);
    code.extend_from_slice(&[0xe6, DEBUG_EXIT_PORT as u8]);
    code
}

fn handler_payload() -> Vec<u8> {
    let mut code = Vec::new();
    // EOI, then write 'P' to COM1 and exit through the debug port.
    code.extend_from_slice(&[0xb0, 0x20, 0xe6, 0x20]);
    code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00]);
    code.extend_from_slice(&[0xb0, b'P']);
    code.push(0xee);
    code.extend_from_slice(&[0xb0, 0x01, 0xe6, DEBUG_EXIT_PORT as u8]);
    code
}

#[test]
fn pit_irq0_reaches_guest_handler() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM PIT test: /dev/kvm is unavailable");
        return;
    }

    let mut cpu = KvmCpu::new_with_irqchip("cpu0", 16 * 1024 * 1024, CpuMode::Protected32)
        .expect("create CPU with irqchip");
    if !cpu.pit_available() {
        eprintln!("skipping x86 KVM PIT test: in-kernel PIT is unavailable");
        return;
    }
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);

    let mut idt = vec![0u8; 4096];
    let slot = TIMER_VECTOR as usize * 8;
    idt[slot..slot + 8].copy_from_slice(&idt_entry(HANDLER_ADDR));

    let mut descriptor = [0u8; 6];
    descriptor[0..2].copy_from_slice(&0x07ffu16.to_le_bytes());
    descriptor[2..6].copy_from_slice(&(IDT_ADDR as u32).to_le_bytes());

    cpu.load(0x1000, &main_payload()).expect("load payload");
    cpu.load(IDT_ADDR, &idt).expect("load IDT");
    cpu.load(HANDLER_ADDR, &handler_payload())
        .expect("load handler");
    cpu.load(IDT_DESC_ADDR, &descriptor)
        .expect("load IDT descriptor");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0);
    assert_eq!(cpu.output(), b"P");
}
