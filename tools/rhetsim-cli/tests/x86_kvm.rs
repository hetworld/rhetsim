//! CLI-level x86 KVM tests.

#![cfg(target_arch = "x86_64")]

use rhetsim_cpu_x86::KvmCpu;
use std::process::Command;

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
fn quick_mode_runs_real_mode_payload() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM CLI test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let payload_path = dir.join("hello.bin");
    let marker = b"RHETSIM_X86_KVM_OK\n";
    std::fs::write(&payload_path, com1_payload(marker)).expect("write payload");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-kernel")
        .arg(&payload_path)
        .arg("-nographic")
        .output()
        .expect("run rhetsim-cli");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "rhetsim-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.as_slice(), marker.as_slice());
}

#[test]
fn manifest_mode_runs_kvm_unit() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-manifest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let marker = b"RHETSIM_X86_MANIFEST_OK\n";
    std::fs::write(dir.join("hello.bin"), com1_payload(marker)).expect("write payload");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-manifest"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 16777216
payload = "hello.bin"
console = true
"#,
    )
    .expect("write manifest");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg(dir.join("platform.toml"))
        .args(["--time", "1000"])
        .output()
        .expect("run rhetsim-cli");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "rhetsim-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.as_slice(), marker.as_slice());
}

#[test]
fn quick_mode_requires_kernel() {
    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-nographic")
        .output()
        .expect("run rhetsim-cli");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires -kernel"),
        "unexpected stderr: {stderr}"
    );
}
