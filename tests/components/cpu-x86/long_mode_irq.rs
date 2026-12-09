//! Long-mode interrupt test: a 64-bit payload enables interrupts and waits for
//! an MSI injected from the host. The handler writes to COM1 and exits through
//! a debug I/O port, so the test cannot hang in an in-kernel HLT.
//! Skipped without /dev/kvm.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::{CpuMode, KvmCpu};

const IDT_ADDR: u64 = 0x2000;
const HANDLER_ADDR: u64 = 0x3000;
const IDT_DESC_ADDR: u64 = 0x4000;
const DEBUG_EXIT_PORT: u16 = 0xf4;
const VECTOR: u8 = 0x40;

fn idt_entry(handler: u64) -> [u8; 16] {
    let mut entry = [0u8; 16];
    entry[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
    entry[2..4].copy_from_slice(&0x0008u16.to_le_bytes());
    entry[4] = 0; // IST
    entry[5] = 0x8e; // present, DPL 0, 64-bit interrupt gate
    entry[6..8].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
    entry[8..12].copy_from_slice(&((handler >> 32) as u32).to_le_bytes());
    entry
}

/// `mov rax, IDT_DESC_ADDR; lidt [rax]; sti; nop; nop; out 0x80, al;
/// out 0xf4, al`
///
/// The harmless port 0x80 write forces a VM exit so KVM re-enters the guest
/// and can inject a pending interrupt; the debug exit after it keeps the test
/// from blocking in an in-kernel HLT if delivery fails.
fn main_payload() -> Vec<u8> {
    let mut code = Vec::new();
    code.extend_from_slice(&[0x48, 0xb8]); // mov rax, imm64
    code.extend_from_slice(&IDT_DESC_ADDR.to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x01, 0x18]); // lidt [rax]
    code.extend_from_slice(&[0xfb, 0x90, 0x90]); // sti; nop; nop
    code.extend_from_slice(&[0xb0, 0x00, 0xe6, 0x80]); // mov al, 0; out 0x80, al
    code.extend_from_slice(&[0xb0, 0x00, 0xe6, 0xf4]); // mov al, 0; out 0xf4, al
    code
}

/// `mov edx, 0x3f8; mov al, 'I'; out dx, al; mov al, 1; out 0xf4, al`
fn handler_payload() -> Vec<u8> {
    let mut code = Vec::new();
    code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00]);
    code.extend_from_slice(&[0xb0, b'I']);
    code.extend_from_slice(&[0xee]); // out dx, al
    code.extend_from_slice(&[0xb0, 0x01, 0xe6, 0xf4]); // mov al, 1; out 0xf4, al
    code
}

#[test]
fn long_mode_delivers_software_interrupt() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM long-mode test: /dev/kvm is unavailable");
        return;
    }

    let mut cpu = KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Long64)
        .expect("create long-mode CPU");
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);

    let mut idt = vec![0u8; 4096];
    let slot = VECTOR as usize * 16;
    idt[slot..slot + 16].copy_from_slice(&idt_entry(HANDLER_ADDR));

    let mut descriptor = [0u8; 10];
    descriptor[0..2].copy_from_slice(&0x0fffu16.to_le_bytes());
    descriptor[2..10].copy_from_slice(&IDT_ADDR.to_le_bytes());

    let mut payload = Vec::new();
    payload.extend_from_slice(&[0x48, 0xb8]); // mov rax, imm64
    payload.extend_from_slice(&IDT_DESC_ADDR.to_le_bytes());
    payload.extend_from_slice(&[0x0f, 0x01, 0x18]); // lidt [rax]
    payload.extend_from_slice(&[0xcd, VECTOR]); // int vector
    payload.push(0xf4); // hlt (handler should exit first)

    cpu.load(0x1000, &payload).expect("load payload");
    cpu.load(IDT_ADDR, &idt).expect("load IDT");
    cpu.load(HANDLER_ADDR, &handler_payload())
        .expect("load handler");
    cpu.load(IDT_DESC_ADDR, &descriptor)
        .expect("load IDT descriptor");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0);
    assert_eq!(cpu.output(), b"I");
}

#[test]
fn long_mode_delivers_msi_interrupt() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM long-mode test: /dev/kvm is unavailable");
        return;
    }

    let mut cpu = KvmCpu::new_with_irqchip("cpu0", 16 * 1024 * 1024, CpuMode::Long64)
        .expect("create long-mode CPU with irqchip");
    cpu.enable_lapic().expect("enable LAPIC");
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);
    cpu.set_stop_io_port(0x80);

    let mut idt = vec![0u8; 4096];
    let slot = VECTOR as usize * 16;
    idt[slot..slot + 16].copy_from_slice(&idt_entry(HANDLER_ADDR));

    let mut descriptor = [0u8; 10];
    descriptor[0..2].copy_from_slice(&0x0fffu16.to_le_bytes());
    descriptor[2..10].copy_from_slice(&IDT_ADDR.to_le_bytes());

    cpu.load(0x1000, &main_payload()).expect("load payload");
    cpu.load(IDT_ADDR, &idt).expect("load IDT");
    cpu.load(HANDLER_ADDR, &handler_payload())
        .expect("load handler");
    cpu.load(IDT_DESC_ADDR, &descriptor)
        .expect("load IDT descriptor");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    // Run to the harmless port-0x80 sync point, then inject while the vCPU is
    // stopped between two KVM_RUN calls.
    let exits = cpu.run().expect("run to sync point");
    assert!(exits > 0);
    assert!(cpu.output().is_empty());

    // Vector 0x40 is bit 0 of IRR register 0x220.
    assert_eq!(cpu.lapic_register(0x220).expect("read IRR") & 1, 0);
    cpu.inject_interrupt(VECTOR).expect("inject MSI");
    assert_eq!(cpu.lapic_register(0x220).expect("read IRR") & 1, 1);

    let exits = cpu.run().expect("run after interrupt");
    assert!(exits > 0);
    assert_eq!(cpu.output(), b"I");
}

#[test]
fn irqchip_exposes_line_injection() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM irqchip test: /dev/kvm is unavailable");
        return;
    }

    let cpu = KvmCpu::new_with_irqchip("cpu0", 16 * 1024 * 1024, CpuMode::Long64)
        .expect("create CPU with irqchip");
    cpu.set_irq_line(4, true).expect("assert IRQ4");
    cpu.set_irq_line(4, false).expect("deassert IRQ4");
}
