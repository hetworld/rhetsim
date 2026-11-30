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

/// 32-bit protected-mode variant: `mov edx, 0x3f8; mov al, <byte>; out dx, al`.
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
fn quick_mode_runs_protected32_payload() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM CLI test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-p32-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let payload_path = dir.join("hello.bin");
    let marker = b"RHETSIM_X86_PROTECTED_OK\n";
    std::fs::write(&payload_path, com1_payload32(marker)).expect("write payload");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-kernel")
        .arg(&payload_path)
        .args(["--mode", "protected32", "-nographic"])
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
fn quick_mode_runs_long64_payload() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM CLI test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-lm64-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let payload_path = dir.join("hello.bin");
    let marker = b"RHETSIM_X86_LONG64_OK\n";
    std::fs::write(&payload_path, com1_payload32(marker)).expect("write payload");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-kernel")
        .arg(&payload_path)
        .args(["--mode", "long64", "-nographic"])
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
fn manifest_mode_routes_mmio_through_bus() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest MMIO test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-mmio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    // mov byte ptr [0x20000000], 0x5a; mov al, byte ptr [0x20000000];
    // mov edx, 0x3f8; out dx, al; hlt
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0xc6, 0x05]);
    payload.extend_from_slice(&0x2000_0000u32.to_le_bytes());
    payload.push(0x5a);
    payload.push(0xa0);
    payload.extend_from_slice(&0x2000_0000u32.to_le_bytes());
    payload.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00]);
    payload.extend_from_slice(&[0xee, 0xf4]);
    std::fs::write(dir.join("mmio.bin"), payload).expect("write payload");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-mmio"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 16777216
payload = "mmio.bin"
mode = "protected32"
console = true

[[units]]
id = "sram0"
kind = "rhetsim-mem-sram"

[units.config]
size = 4096
base = 0x20000000

[[buses]]
kind = "mem"
id = "sys"
initiators = ["cpu0"]
targets = [{ unit = "sram0", base = 0x20000000 }]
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
    assert_eq!(output.stdout, vec![0x5a]);
}

#[test]
fn manifest_mode_runs_long64_unit() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!(
        "rhetsim-cli-x86-manifest-lm64-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let marker = b"RHETSIM_X86_MANIFEST_LONG64_OK\n";
    std::fs::write(dir.join("hello.bin"), com1_payload32(marker)).expect("write payload");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-long64"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 16777216
payload = "hello.bin"
mode = "long64"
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
