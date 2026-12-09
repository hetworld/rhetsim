//! x86 KVM smoke test: run a tiny real-mode payload that writes to COM1 and
//! halts. Skipped when /dev/kvm is unavailable.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::KvmCpu;

/// 16-bit real-mode code: `mov dx, 0x3f8; mov al, <byte>; out dx, al` per byte,
/// then `hlt`.
fn com1_payload(message: &[u8]) -> Vec<u8> {
    let mut code = Vec::new();
    for &byte in message {
        code.extend_from_slice(&[0xba, 0xf8, 0x03]); // mov dx, 0x03f8
        code.extend_from_slice(&[0xb0, byte]); // mov al, imm8
        code.push(0xee); // out dx, al
    }
    code.push(0xf4); // hlt
    code
}

#[test]
fn real_mode_writes_com1_and_halts() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM smoke test: /dev/kvm is unavailable");
        return;
    }

    let marker = b"RHETSIM_X86_KVM_OK\n";
    let mut cpu = KvmCpu::new("cpu0", 16 * 1024 * 1024).expect("create KVM CPU");
    cpu.load(0x1000, &com1_payload(marker))
        .expect("load real-mode payload");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0, "the vCPU should have produced at least one exit");
    assert!(cpu.halted(), "the payload should halt");
    assert_eq!(cpu.output(), marker);
}
