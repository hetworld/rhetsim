//! ACPI poweroff/reset tests: PM1_CNT SLP_EN and the FADT reset register
//! must stop the run cleanly. Skipped without /dev/kvm.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_cpu_x86::{CpuMode, KvmCpu};

fn payload_out16(port: u16, value: u16) -> Vec<u8> {
    let mut code = vec![0xba]; // mov dx, port
    code.extend_from_slice(&port.to_le_bytes());
    code.push(0xb8); // mov ax, value
    code.extend_from_slice(&value.to_le_bytes());
    code.push(0xef); // out dx, ax
    code.push(0xf4); // hlt
    code
}

fn payload_out8(port: u16, value: u8) -> Vec<u8> {
    let mut code = vec![0xba]; // mov dx, port
    code.extend_from_slice(&port.to_le_bytes());
    code.extend_from_slice(&[0xb0, value]); // mov al, value
    code.push(0xee); // out dx, al
    code.push(0xf4); // hlt
    code
}

fn run_until_halt(payload: &[u8]) -> KvmCpu {
    let mut cpu = KvmCpu::new_with_mode("cpu0", 1024 * 1024, CpuMode::Protected32)
        .expect("create protected32 CPU");
    cpu.load(0x1000, payload).expect("load payload");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");
    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0);
    assert!(cpu.halted());
    cpu
}

#[test]
fn pm1_cnt_slp_en_powers_off() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM poweroff test: /dev/kvm is unavailable");
        return;
    }
    // \_S5 is SLP_TYP 0; SLP_EN is bit 13.
    let cpu = run_until_halt(&payload_out16(0x604, 0x2000));
    assert!(cpu.output().is_empty());
}

#[test]
fn acpi_reset_port_stops_the_run() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM reset test: /dev/kvm is unavailable");
        return;
    }
    // FADT RESET_REG points at 0xCF9 with RESET_VALUE 0x06.
    let cpu = run_until_halt(&payload_out8(0xcf9, 0x06));
    assert!(cpu.output().is_empty());
}
