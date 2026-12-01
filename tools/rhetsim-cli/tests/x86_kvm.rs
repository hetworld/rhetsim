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

/// 32-bit protected-mode code that writes `message` to COM1 and then exits
/// through the debug port (the bzImage CLI path uses an in-kernel irqchip, so
/// HLT would park in the kernel).
fn com1_payload32_debug_exit(message: &[u8]) -> Vec<u8> {
    let mut code = com1_payload32(message);
    code.pop(); // drop hlt
    code.extend_from_slice(&[0xb0, 0x00, 0xe6, 0xf4]); // mov al, 0; out 0xf4, al
    code
}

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
    image[0x211] = 0x01;
    put_u32(&mut image, 0x214, 0x0010_0000);
    put_u32(&mut image, 0x22c, 0x37ff_ffff);
    put_u32(&mut image, 0x238, 2048);
    put_u32(&mut image, 0x260, init_size);
    image[setup_size..].copy_from_slice(protected);
    image
}

#[test]
fn quick_mode_boots_bzimage() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM CLI test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-bzimage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let marker = b"RHETSIM_CLI_BZIMAGE_OK\n";
    let image = synthetic_bzimage(&com1_payload32_debug_exit(marker), 0x20_0000);
    let kernel_path = dir.join("fake.bzImage");
    std::fs::write(&kernel_path, image).expect("write bzImage");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-kernel")
        .arg(&kernel_path)
        .args(["-m", "16M", "-append", "console=ttyS0", "-nographic"])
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
fn quick_mode_boots_smp_bzimage() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM CLI test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-smp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let marker = b"RHETSIM_CLI_SMP_BZIMAGE_OK\n";
    let image = synthetic_bzimage(&com1_payload32_debug_exit(marker), 0x20_0000);
    let kernel_path = dir.join("fake.bzImage");
    std::fs::write(&kernel_path, image).expect("write bzImage");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg("-machine")
        .arg("x86-kvm")
        .arg("-kernel")
        .arg(&kernel_path)
        .args([
            "-m",
            "16M",
            "-smp",
            "2",
            "--boot-timeout",
            "10",
            "-append",
            "console=ttyS0",
            "-nographic",
        ])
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
fn manifest_mode_boots_smp_bzimage() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest bzImage test: /dev/kvm is unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("rhetsim-cli-x86-mp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let marker = b"RHETSIM_MANIFEST_SMP_BZIMAGE_OK\n";
    let image = synthetic_bzimage(&com1_payload32_debug_exit(marker), 0x20_0000);
    std::fs::write(dir.join("fake.bzImage"), image).expect("write bzImage");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-smp-bzimage"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 33554432
payload = "fake.bzImage"
vcpus = 2
cmdline = "console=ttyS0"
"#,
    )
    .expect("write manifest");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg(dir.join("platform.toml"))
        .args(["--time", "200000000"])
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

/// 32-bit protected-mode code that reads the vendor/device ID of 0000:01:00.0
/// through the legacy CF8/CFC config ports and prints `P` on a match, `F`
/// otherwise, then exits through the debug port.
fn pci_enum_payload(expected: u32) -> Vec<u8> {
    let mut code = Vec::new();
    code.push(0xb8); // mov eax, 0x80010000 (bus 1, dev 0, fn 0, reg 0)
    code.extend_from_slice(&0x8001_0000u32.to_le_bytes());
    code.extend_from_slice(&[0xba, 0xf8, 0x0c, 0x00, 0x00, 0xef]); // mov edx,0xcf8; out dx,eax
    code.extend_from_slice(&[0xba, 0xfc, 0x0c, 0x00, 0x00, 0xed]); // mov edx,0xcfc; in eax,dx
    code.push(0x3d); // cmp eax, expected vendor/device
    code.extend_from_slice(&expected.to_le_bytes());
    code.extend_from_slice(&[0xb0, b'F']); // mov al,'F'
    code.extend_from_slice(&[0x75, 0x02]); // jne +2 (skip mov al,'P')
    code.extend_from_slice(&[0xb0, b'P']); // mov al,'P'
    code.extend_from_slice(&[0xba, 0xf8, 0x03, 0x00, 0x00, 0xee]); // out COM1
    code.extend_from_slice(&[0xb0, 0x00, 0xe6, 0xf4]); // out 0xf4
    code
}

#[test]
fn manifest_mode_enumerates_virtio_net() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest virtio-net test: /dev/kvm is unavailable");
        return;
    }

    let dir =
        std::env::temp_dir().join(format!("rhetsim-cli-x86-virtio-net-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let image = synthetic_bzimage(&pci_enum_payload(0x1041_1af4), 0x20_0000);
    std::fs::write(dir.join("fake.bzImage"), image).expect("write bzImage");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-virtio-net"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 33554432
payload = "fake.bzImage"
virtio_net = true
cmdline = "console=ttyS0"
"#,
    )
    .expect("write manifest");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg(dir.join("platform.toml"))
        .args(["--time", "200000000"])
        .output()
        .expect("run rhetsim-cli");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "rhetsim-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.as_slice(), b"P");
}

#[test]
fn manifest_mode_enumerates_virtio_blk() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest virtio-blk test: /dev/kvm is unavailable");
        return;
    }

    let dir =
        std::env::temp_dir().join(format!("rhetsim-cli-x86-virtio-blk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let image = synthetic_bzimage(&pci_enum_payload(0x1042_1af4), 0x20_0000);
    std::fs::write(dir.join("fake.bzImage"), image).expect("write bzImage");
    std::fs::write(dir.join("disk.img"), vec![0u8; 4096]).expect("write disk");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-virtio-blk"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 33554432
payload = "fake.bzImage"
virtio_blk = "disk.img"
cmdline = "console=ttyS0"
"#,
    )
    .expect("write manifest");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg(dir.join("platform.toml"))
        .args(["--time", "200000000"])
        .output()
        .expect("run rhetsim-cli");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "rhetsim-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.as_slice(), b"P");
}

#[test]
fn manifest_mode_enumerates_riscv_soc() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM manifest RISC-V SoC test: /dev/kvm is unavailable");
        return;
    }

    let dir =
        std::env::temp_dir().join(format!("rhetsim-cli-x86-riscv-soc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let image = synthetic_bzimage(&pci_enum_payload(0x5256_1b36), 0x20_0000);
    std::fs::write(dir.join("fake.bzImage"), image).expect("write bzImage");
    std::fs::write(
        dir.join("platform.toml"),
        r#"name = "x86-kvm-riscv-soc"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 33554432
payload = "fake.bzImage"
riscv_soc = true
cmdline = "console=ttyS0"
"#,
    )
    .expect("write manifest");

    let output = Command::new(env!("CARGO_BIN_EXE_rhetsim-cli"))
        .arg(dir.join("platform.toml"))
        .args(["--time", "200000000"])
        .output()
        .expect("run rhetsim-cli");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "rhetsim-cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.as_slice(), b"P");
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
