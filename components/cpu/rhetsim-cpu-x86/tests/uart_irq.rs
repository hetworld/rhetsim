//! COM1 UART interrupt test: the guest enables THRE interrupts, writes a byte
//! and waits; IRQ4 must reach the handler, which writes a second byte.
//! Skipped without /dev/kvm.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::{CpuMode, KvmCpu};

const IDT_ADDR: u64 = 0x2000;
const HANDLER_ADDR: u64 = 0x3000;
const IDT_DESC_ADDR: u64 = 0x4000;
const DEBUG_EXIT_PORT: u16 = 0xf4;
const UART_VECTOR: u8 = 0x24; // IRQ4 after a PIC base of 0x20

fn idt_entry(handler: u64) -> [u8; 8] {
    let mut entry = [0u8; 8];
    entry[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
    entry[2..4].copy_from_slice(&0x0008u16.to_le_bytes());
    entry[4] = 0;
    entry[5] = 0x8e;
    entry[6..8].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
    entry
}

fn main_payload() -> Vec<u8> {
    let mut code = Vec::new();
    // mov eax, IDT_DESC_ADDR; lidt [eax]
    code.push(0xb8);
    code.extend_from_slice(&(IDT_DESC_ADDR as u32).to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x01, 0x18]);

    // PIC init with IRQ4 unmasked (vector base 0x20).
    for (value, port) in [
        (0x11, 0x20),
        (0x11, 0xa0),
        (0x20, 0x21),
        (0x28, 0xa1),
        (0x04, 0x21),
        (0x02, 0xa1),
        (0x01, 0x21),
        (0x01, 0xa1),
        (0xef, 0x21),
    ] {
        code.extend_from_slice(&[0xb0, value, 0xe6, port]);
    }

    // MCR: DTR | RTS | OUT2 (OUT2 gates the PC IRQ line), then IER = THRE,
    // then write 'U' to THR (UART ports need DX addressing).
    code.extend_from_slice(&[0xba, 0xfc, 0x03, 0x00, 0x00, 0xb0, 0x0b, 0xee]); // mov edx,0x3fc; mov al,0xb; out dx,al
    code.extend_from_slice(&[0xba, 0xf9, 0x03, 0x00, 0x00, 0xb0, 0x02, 0xee]); // mov edx,0x3f9; mov al,2; out dx,al
    code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00, 0xb0, b'U', 0xee]); // mov edx,0x3f8; mov al,'U'; out dx,al

    // sti; read LSR to trigger an IRQ-line update with IF=1; spin until the IRQ
    // (or fall back to the debug exit).
    code.push(0xfb);
    code.extend_from_slice(&[0xba, 0xfd, 0x03, 0x00, 0x00, 0xec]); // mov edx,0x3fd; in al,dx
    code.push(0xb9);
    code.extend_from_slice(&0x0100_0000u32.to_le_bytes());
    code.extend_from_slice(&[0xe2, 0xfe]);
    code.extend_from_slice(&[0xe6, DEBUG_EXIT_PORT as u8]);
    code
}

fn handler_payload() -> Vec<u8> {
    let mut code = Vec::new();
    // Read IIR to acknowledge, send EOI, then write 'I' to COM1.
    code.extend_from_slice(&[0xba, 0xfa, 0x03, 0x00, 0x00]); // mov edx, 0x3fa
    code.push(0xec); // in al, dx
    code.extend_from_slice(&[0xb0, 0x20, 0xe6, 0x20]); // EOI
    code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00]); // mov edx, 0x3f8
    code.extend_from_slice(&[0xb0, b'I']);
    code.push(0xee);
    code.extend_from_slice(&[0xb0, 0x01, 0xe6, DEBUG_EXIT_PORT as u8]);
    code
}

#[test]
fn uart_irq4_reaches_guest_handler() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM UART test: /dev/kvm is unavailable");
        return;
    }

    let mut cpu = KvmCpu::new_with_irqchip("cpu0", 16 * 1024 * 1024, CpuMode::Protected32)
        .expect("create CPU with irqchip");
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);

    let mut idt = vec![0u8; 4096];
    let slot = UART_VECTOR as usize * 8;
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
    assert_eq!(cpu.output(), b"UI");
}
