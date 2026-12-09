//! Protected-mode MMIO test: a 32-bit flat payload writes to and reads from a
//! device mapped on a MemBus. Skipped when /dev/kvm is unavailable.

#![cfg(all(feature = "kvm", target_arch = "x86_64"))]

use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_cpu_x86::{CpuMode, KvmCpu};
use std::sync::{Arc, Mutex};

const MMIO_BASE: u64 = 0xf000_0000;
const MMIO_SIZE: u64 = 0x1000;

struct MockMmio {
    reads: Mutex<Vec<(u64, MemAccessSize)>>,
    writes: Mutex<Vec<(u64, u64)>>,
}

impl MockMmio {
    fn new() -> Self {
        Self {
            reads: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
        }
    }
}

impl MemTarget for MockMmio {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        MMIO_SIZE
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        self.reads.lock().unwrap().push((offset, size));
        Ok(0xcafe_babe)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let _ = size;
        self.writes.lock().unwrap().push((offset, val));
        Ok(())
    }
}

/// 32-bit protected-mode code:
///   mov dword ptr [0xf0000000], 0x12345678
///   mov eax, dword ptr [0xf0000004]
///   hlt
fn mmio_payload() -> Vec<u8> {
    let mut code = Vec::new();
    // C7 05 <disp32> <imm32>
    code.extend_from_slice(&[0xc7, 0x05]);
    code.extend_from_slice(&(MMIO_BASE as u32).to_le_bytes());
    code.extend_from_slice(&0x1234_5678u32.to_le_bytes());
    // A1 <disp32>
    code.push(0xa1);
    code.extend_from_slice(&((MMIO_BASE + 4) as u32).to_le_bytes());
    code.push(0xf4); // hlt
    code
}

#[test]
fn protected32_routes_mmio_to_bus() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM MMIO test: /dev/kvm is unavailable");
        return;
    }

    let mmio = Arc::new(MockMmio::new());
    let mut bus = MemBus::new("mmio-test");
    bus.map(
        mmio.clone() as Arc<dyn MemTarget>,
        MMIO_BASE,
        MemAttrs::rw(),
        None,
    )
    .expect("map MMIO target");

    let mut cpu =
        KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Protected32).expect("create CPU");
    cpu.set_bus(Arc::new(bus));
    cpu.load(0x1000, &mmio_payload())
        .expect("load protected-mode payload");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    let exits = cpu.run().expect("run vCPU");
    assert!(exits > 0);
    assert!(cpu.halted());

    let writes = mmio.writes.lock().unwrap();
    assert_eq!(writes.as_slice(), &[(0, 0x1234_5678)]);
    let reads = mmio.reads.lock().unwrap();
    assert_eq!(reads.as_slice(), &[(4, MemAccessSize::U32)]);
}

#[test]
fn mmio_without_bus_is_an_error() {
    if !KvmCpu::available() {
        eprintln!("skipping x86 KVM MMIO test: /dev/kvm is unavailable");
        return;
    }

    let mut cpu =
        KvmCpu::new_with_mode("cpu0", 16 * 1024 * 1024, CpuMode::Protected32).expect("create CPU");
    cpu.load(0x1000, &mmio_payload())
        .expect("load protected-mode payload");
    cpu.set_entry(0x1000, 0x8000).expect("set entry");

    let error = cpu.run().expect_err("MMIO without a bus must fail");
    assert!(
        matches!(error, rhetsim_core::error::OmniError::AddressNotMapped(addr) if addr == MMIO_BASE),
        "unexpected error: {error}"
    );
}
