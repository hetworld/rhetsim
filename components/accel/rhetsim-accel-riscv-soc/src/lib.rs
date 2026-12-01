//! PCIe endpoint containing a four-hart bare-metal RISC-V SoC.
//!
//! The outer x86 guest sees a PCIe function with a 1 MiB 64-bit BAR:
//!
//! - BAR + 0x0000: control registers (magic, version, host doorbell, status,
//!   hart count);
//! - BAR + 0x0800: one MSI-X table entry, BAR + 0x0900: the PBA;
//! - BAR + 0x1000: a shared-memory window into the inner SoC's DRAM.
//!
//! The inner SoC is independent of the outer machine: four RV64 harts share
//! 16 MiB of DRAM at 0x8000_0000, the shared window lives at 0x8010_0000 and
//! a doorbell page at 0x9100_0000. The firmware (see `firmware/hetero.c` and
//! `firmware/start.S`, built with `riscv64-linux-gnu-gcc -march=rv64ima
//! -mabi=lp64 -nostdlib`) makes every hart publish a slot, lets hart 0
//! publish the DONE magic and then run a mailbox service: host requests in a
//! 16-entry request ring are executed (op 1 = `a + b`, op 2 = the sum of `b`
//! u64 words at shared-window byte offset `a`) and answered in a completion
//! ring, the host doorbell value is echoed back to the shared window, and
//! each batch rings the host through MSI-X.
//!
//! The outer guest talks to the SoC entirely through the BAR: it reads the
//! shared window, writes the host doorbell register and (with a future
//! driver) enables MSI-X for completion interrupts.

use rhetsim_bus_pci::{PciConfig, PciFunction};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::{MsiDesc, MsiSender};
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_cpu_riscv::{RiscvCpu, RiscvCpuType};
use rhetsim_mem_dram::Dram;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// PCI vendor/device ID of the heterogeneous SoC endpoint.
pub const VENDOR_ID: u16 = 0x1b36;
pub const DEVICE_ID: u16 = 0x5256;

const CLASS_CODE: u32 = 0x000b_4000; // co-processor
const BAR_SIZE: u32 = 0x10_0000; // 1 MiB
const WINDOW_OFFSET: u64 = 0x1000;
const SHARED_WINDOW_SIZE: u64 = BAR_SIZE as u64 - WINDOW_OFFSET;

const INNER_DRAM_BASE: u64 = 0x8000_0000;
const INNER_DRAM_SIZE: usize = 16 * 1024 * 1024;
/// Inner address of the shared window (also the firmware's base pointer).
const SHARED_WINDOW_BASE: u64 = INNER_DRAM_BASE + 0x10_0000;
const SHARED_DRAM_OFFSET: u64 = SHARED_WINDOW_BASE - INNER_DRAM_BASE;
const DOORBELL_BASE: u64 = 0x9100_0000;
const DOORBELL_SIZE: u64 = 0x1000;

const MAGIC: u32 = 0x5253_4f43; // "RSOC"
const VERSION: u32 = 1;
/// Written by the firmware at the start of the shared window.
const DONE_MAGIC: u64 = 0x5253_4f44; // "RSOD"
const HOST_DOORBELL_OFFSET: u64 = 0x08;
const REQ_HEAD_OFFSET: u64 = 0x30;
const REQ_TAIL_OFFSET: u64 = 0x34;
const CMP_TAIL_OFFSET: u64 = 0x3c;
const REQ_RING_OFFSET: u64 = 0x40;
const CMP_RING_OFFSET: u64 = 0x240;
const REQ_ENTRY_BYTES: u64 = 32;
const CMP_ENTRY_BYTES: u64 = 16;
const STATUS_OFFSET: u64 = 0x0c;
const HART_COUNT_OFFSET: u64 = 0x10;
const MSIX_TABLE_OFFSET: u64 = 0x800;
const MSIX_PBA_OFFSET: u64 = 0x900;
const MSIX_TABLE_BYTES: usize = 16;

/// Number of inner RISC-V harts.
pub const HART_COUNT: usize = 4;

/// The bare-metal firmware built from `firmware/hetero.c`.
///
/// It runs at 0x8000_0000 with the hart ID in a0 and:
/// - stores 1 in `shared + 0x10 + 8 * hart`;
/// - hart 0 waits for the other three slots, stores DONE_MAGIC at
///   `shared + 0`, then loops: echoes the host doorbell to `shared + 8`,
///   processes request-ring entries (`shared + 0x40`, 32-byte
///   {op, a, b, pad}) into the completion ring (`shared + 0x240`, 16-byte
///   {result, status}), advances `shared + 0x30`/`shared + 0x3c` and rings.
const FIRMWARE: [u8; 416] = [
    0x37, 0x11, 0x08, 0x00, 0x1b, 0x01, 0xf1, 0xff, 0x13, 0x11, 0xc1, 0x00, 0x6f, 0x00, 0x40, 0x00,
    0x93, 0x06, 0x05, 0x00, 0x37, 0x17, 0x80, 0x00, 0x93, 0x87, 0x26, 0x00, 0x93, 0x97, 0x37, 0x00,
    0x13, 0x17, 0x87, 0x00, 0xb3, 0x87, 0xe7, 0x00, 0x13, 0x06, 0x10, 0x00, 0x23, 0xb0, 0xc7, 0x00,
    0x63, 0x8c, 0x06, 0x00, 0x73, 0x00, 0x50, 0x10, 0x73, 0x00, 0x50, 0x10, 0x6f, 0xf0, 0x9f, 0xff,
    0x83, 0x37, 0x07, 0x02, 0x63, 0x9c, 0x07, 0x00, 0x83, 0x37, 0x87, 0x01, 0xe3, 0x9a, 0x07, 0xfe,
    0x83, 0x37, 0x87, 0x01, 0xe3, 0x8a, 0x07, 0xfe, 0x6f, 0xf0, 0x9f, 0xfe, 0x83, 0x37, 0x87, 0x02,
    0xe3, 0x84, 0x07, 0xfe, 0xb7, 0x57, 0x53, 0x52, 0x93, 0x87, 0x47, 0xf4, 0x37, 0x13, 0x80, 0x00,
    0x13, 0x0f, 0x10, 0x09, 0x13, 0x13, 0x83, 0x00, 0x23, 0x30, 0xf7, 0x00, 0x13, 0x1f, 0x8f, 0x01,
    0x93, 0x07, 0x10, 0x00, 0x23, 0x30, 0xff, 0x00, 0x13, 0x06, 0x00, 0x00, 0x93, 0x07, 0x00, 0x00,
    0x13, 0x0e, 0x10, 0x00, 0x13, 0x08, 0x03, 0x04, 0x93, 0x0f, 0x20, 0x00, 0xb7, 0xf2, 0x0f, 0x00,
    0x93, 0x0e, 0x03, 0x24, 0x6f, 0x00, 0x80, 0x04, 0x63, 0x8a, 0xf5, 0x0b, 0x13, 0x07, 0x00, 0x00,
    0x93, 0x05, 0x10, 0x00, 0x93, 0x96, 0x47, 0x00, 0x93, 0x87, 0x06, 0x00, 0x93, 0x87, 0x87, 0x00,
    0xb3, 0x86, 0xd6, 0x01, 0x23, 0xb0, 0xe6, 0x00, 0xb3, 0x87, 0xd7, 0x01, 0x23, 0xb0, 0xb7, 0x00,
    0x1b, 0x06, 0x16, 0x00, 0x63, 0x1a, 0xc5, 0x02, 0x23, 0x28, 0xa3, 0x02, 0x23, 0x2e, 0xa3, 0x02,
    0x23, 0x30, 0xcf, 0x01, 0x13, 0x06, 0x05, 0x00, 0x93, 0x87, 0x08, 0x00, 0x83, 0x38, 0x8f, 0x00,
    0x63, 0x86, 0x17, 0x01, 0x23, 0x34, 0x13, 0x01, 0x23, 0x30, 0xcf, 0x01, 0x83, 0x27, 0x43, 0x03,
    0x1b, 0x85, 0x07, 0x00, 0xe3, 0x00, 0xf6, 0xfe, 0x93, 0x77, 0xf6, 0x00, 0x1b, 0x97, 0x27, 0x00,
    0x9b, 0x06, 0x17, 0x00, 0x1b, 0x07, 0x27, 0x00, 0x93, 0x96, 0x06, 0x02, 0x13, 0x17, 0x07, 0x02,
    0x93, 0x95, 0x57, 0x00, 0x93, 0xd6, 0x06, 0x02, 0x13, 0x57, 0x07, 0x02, 0xb3, 0x85, 0x05, 0x01,
    0x93, 0x96, 0x36, 0x00, 0x13, 0x17, 0x37, 0x00, 0x83, 0xb5, 0x05, 0x00, 0xb3, 0x86, 0x06, 0x01,
    0x33, 0x07, 0x07, 0x01, 0x83, 0xb6, 0x06, 0x00, 0x03, 0x37, 0x07, 0x00, 0xe3, 0x9e, 0xc5, 0xf5,
    0x33, 0x07, 0xd7, 0x00, 0x93, 0x05, 0x00, 0x00, 0x6f, 0xf0, 0xdf, 0xf5, 0x63, 0xe8, 0xd2, 0x00,
    0xb3, 0x83, 0xd2, 0x40, 0x93, 0xd3, 0x33, 0x00, 0x63, 0xf6, 0xe3, 0x00, 0x13, 0x07, 0x00, 0x00,
    0x6f, 0xf0, 0x5f, 0xf4, 0xb3, 0x86, 0x66, 0x00, 0x63, 0x00, 0x07, 0x02, 0x13, 0x17, 0x37, 0x00,
    0xb3, 0x03, 0xd7, 0x00, 0x13, 0x07, 0x00, 0x00, 0x83, 0xb5, 0x06, 0x00, 0x93, 0x86, 0x86, 0x00,
    0x33, 0x07, 0xb7, 0x00, 0xe3, 0x9a, 0xd3, 0xfe, 0x93, 0x05, 0x00, 0x00, 0x6f, 0xf0, 0x9f, 0xf1,
];

struct State {
    config: PciConfig,
    host_doorbell: u32,
    msix_table: [u8; MSIX_TABLE_BYTES],
    msi: Arc<dyn MsiSender>,
}

/// A PCIe endpoint that embeds the four-hart RISC-V SoC.
pub struct RiscvSocDevice {
    bdf: (u8, u8, u8),
    state: Arc<Mutex<State>>,
    dram: Arc<Dram>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl RiscvSocDevice {
    /// Create the device and start the four inner harts.
    pub fn new(bdf: (u8, u8, u8), msi: Arc<dyn MsiSender>) -> OmniResult<Self> {
        let mut config = PciConfig::new_64(VENDOR_ID, DEVICE_ID, 1, CLASS_CODE, BAR_SIZE);
        {
            let data = config.data_mut();
            data[0x06] |= 0x10; // capabilities list
            data[0x34] = 0x40; // first capability
                               // MSI-X capability: one vector, table/PBA in BAR0.
            data[0x40] = 0x11;
            data[0x41] = 0x50;
            data[0x42] = 0;
            data[0x43] = 0;
            data[0x44..0x48].copy_from_slice(&((MSIX_TABLE_OFFSET as u32) & !0x7).to_le_bytes());
            data[0x48..0x4c].copy_from_slice(&((MSIX_PBA_OFFSET as u32) & !0x7).to_le_bytes());
            // PCIe capability: version 2, endpoint, link up at 5 GT/s x1.
            data[0x50] = 0x10;
            data[0x51] = 0x00;
            data[0x52] = 0x02;
            data[0x5c..0x60].copy_from_slice(&0x12u32.to_le_bytes());
            data[0x62..0x64].copy_from_slice(&0x2012u16.to_le_bytes());
        }
        let state = Arc::new(Mutex::new(State {
            config,
            host_doorbell: 0,
            msix_table: [0u8; MSIX_TABLE_BYTES],
            msi,
        }));
        let dram = Arc::new(Dram::with_base(
            "riscv-soc-dram",
            INNER_DRAM_SIZE,
            INNER_DRAM_BASE,
        ));
        dram.write_bulk(0, &FIRMWARE)?;

        let mut bus = MemBus::new("riscv-soc-bus");
        bus.map(
            Arc::clone(&dram) as Arc<dyn MemTarget>,
            INNER_DRAM_BASE,
            MemAttrs::rw(),
            None,
        )?;
        bus.map(
            Arc::new(DoorbellTarget {
                state: Arc::clone(&state),
            }) as Arc<dyn MemTarget>,
            DOORBELL_BASE,
            MemAttrs::rw(),
            None,
        )?;
        let bus = Arc::new(bus);

        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(HART_COUNT);
        for hart in 0..HART_COUNT {
            let bus = Arc::clone(&bus);
            let stop = Arc::clone(&stop);
            workers.push(thread::spawn(move || hart_loop(bus, hart, stop)));
        }
        Ok(Self {
            bdf,
            state,
            dram,
            stop,
            workers,
        })
    }

    fn control_read(&self, offset: u64, data: &mut [u8]) {
        let Ok(state) = self.state.lock() else {
            data.fill(0);
            return;
        };
        let done = self
            .dram
            .read(SHARED_DRAM_OFFSET, MemAccessSize::U64)
            .map(|value| value == DONE_MAGIC)
            .unwrap_or(false);
        let status = 1u32 | if done { 2 } else { 0 };
        let hart_count = HART_COUNT as u32;
        for (index, byte) in data.iter_mut().enumerate() {
            let at = offset + index as u64;
            *byte = match at {
                0x00..=0x03 => MAGIC.to_le_bytes()[at as usize],
                0x04..=0x07 => VERSION.to_le_bytes()[(at - 0x04) as usize],
                HOST_DOORBELL_OFFSET..=0x0b => {
                    state.host_doorbell.to_le_bytes()[(at - HOST_DOORBELL_OFFSET) as usize]
                }
                STATUS_OFFSET..=0x0f => status.to_le_bytes()[(at - STATUS_OFFSET) as usize],
                HART_COUNT_OFFSET..=0x13 => {
                    hart_count.to_le_bytes()[(at - HART_COUNT_OFFSET) as usize]
                }
                0x800..=0x80f => state.msix_table[(at - 0x800) as usize],
                0x900..=0x907 => 0,
                _ => 0,
            };
        }
    }

    fn control_write(&self, offset: u64, data: &[u8]) {
        if let Ok(mut state) = self.state.lock() {
            if offset == HOST_DOORBELL_OFFSET && data.len() >= 4 {
                state.host_doorbell = u32::from_le_bytes(data[..4].try_into().unwrap());
            } else if offset >= MSIX_TABLE_OFFSET
                && offset + data.len() as u64 <= MSIX_TABLE_OFFSET + MSIX_TABLE_BYTES as u64
            {
                let start = (offset - MSIX_TABLE_OFFSET) as usize;
                state.msix_table[start..start + data.len()].copy_from_slice(data);
            }
        }
    }
}

impl PciFunction for RiscvSocDevice {
    fn bdf(&self) -> (u8, u8, u8) {
        self.bdf
    }

    fn config_read(&mut self, offset: usize, size: usize) -> u32 {
        self.state
            .lock()
            .map_or(0xffff_ffff, |state| state.config.read(offset, size))
    }

    fn config_write(&mut self, offset: usize, size: usize, value: u32) {
        if let Ok(mut state) = self.state.lock() {
            state.config.write(offset, size, value);
        }
    }

    fn bar0(&self) -> Option<(u64, u64)> {
        let state = self.state.lock().ok()?;
        let base = state.config.bar0_base();
        (base != 0).then_some((base, u64::from(BAR_SIZE)))
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) -> bool {
        if offset < WINDOW_OFFSET {
            self.control_read(offset, data);
            return true;
        }
        let relative = offset - WINDOW_OFFSET;
        if relative + data.len() as u64 > SHARED_WINDOW_SIZE {
            return false;
        }
        self.dram
            .read_bulk(SHARED_DRAM_OFFSET + relative, data)
            .is_ok()
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) -> bool {
        if offset < WINDOW_OFFSET {
            self.control_write(offset, data);
            return true;
        }
        let relative = offset - WINDOW_OFFSET;
        if relative + data.len() as u64 > SHARED_WINDOW_SIZE {
            return false;
        }
        self.dram
            .write_bulk(SHARED_DRAM_OFFSET + relative, data)
            .is_ok()
    }
}

impl Drop for RiscvSocDevice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Inside the SoC, the doorbell page: reads return the host doorbell value,
/// a write to offset 0 rings the host through MSI-X.
struct DoorbellTarget {
    state: Arc<Mutex<State>>,
}

impl MemTarget for DoorbellTarget {
    fn target_id(&self) -> u32 {
        1
    }

    fn base(&self) -> u64 {
        DOORBELL_BASE
    }

    fn size(&self) -> u64 {
        DOORBELL_SIZE
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        if offset == 8 {
            let state = self
                .state
                .lock()
                .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
            Ok(u64::from(state.host_doorbell) & size_mask(size))
        } else {
            Ok(0)
        }
    }

    fn write(&self, offset: u64, _size: MemAccessSize, _val: u64) -> OmniResult<()> {
        if offset == 0 {
            ring_host(&self.state);
        }
        Ok(())
    }
}

fn size_mask(size: MemAccessSize) -> u64 {
    match size {
        MemAccessSize::U8 => 0xff,
        MemAccessSize::U16 => 0xffff,
        MemAccessSize::U32 => 0xffff_ffff,
        MemAccessSize::U64 | MemAccessSize::U128 => u64::MAX,
    }
}

fn ring_host(state: &Arc<Mutex<State>>) {
    let Ok(state) = state.lock() else {
        return;
    };
    let control = state.config.read(0x42, 2) as u16;
    if control & 0x8000 == 0 {
        return;
    }
    let address = u64::from_le_bytes(state.msix_table[0..8].try_into().unwrap());
    let data = u32::from_le_bytes(state.msix_table[8..12].try_into().unwrap());
    let entry_control = u32::from_le_bytes(state.msix_table[12..16].try_into().unwrap());
    if entry_control & 1 != 0 {
        return;
    }
    let _ = state.msi.send_msi(&MsiDesc {
        addr: address,
        data,
        vector: 0,
    });
}

fn hart_loop(bus: Arc<MemBus>, hart: usize, stop: Arc<AtomicBool>) {
    let mut cpu = RiscvCpu::with_bus_type(
        &format!("riscv-soc-hart{hart}"),
        bus,
        INNER_DRAM_BASE,
        RiscvCpuType::default(),
    );
    cpu.set_hartid(hart as u64);
    cpu.set_reg(10, hart as u64); // a0: hart ID for the firmware
    cpu.set_pc(INNER_DRAM_BASE);
    while !stop.load(Ordering::Relaxed) && !cpu.is_halted() {
        if cpu.exec(1_000_000).is_err() {
            if std::env::var_os("RHETSIM_HETERO_DEBUG").is_some() {
                eprintln!("riscv-soc hart {hart} stopped at pc=0x{:x}", cpu.pc());
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<MsiDesc>>,
    }

    impl MsiSender for Recorder {
        fn send_msi(&self, desc: &MsiDesc) -> OmniResult<()> {
            self.sent.lock().unwrap().push(*desc);
            Ok(())
        }
    }

    fn read_u64(device: &mut RiscvSocDevice, offset: u64) -> u64 {
        let mut bytes = [0u8; 8];
        assert!(device.mmio_read(offset, &mut bytes));
        u64::from_le_bytes(bytes)
    }

    fn read_u32(device: &mut RiscvSocDevice, offset: u64) -> u32 {
        let mut bytes = [0u8; 4];
        assert!(device.mmio_read(offset, &mut bytes));
        u32::from_le_bytes(bytes)
    }

    fn wait_until<F: FnMut() -> bool>(mut ready: F) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("inner SoC did not make progress");
    }

    #[test]
    fn four_harts_run_and_echo_the_host_doorbell() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 0), recorder.clone()).unwrap();

        assert_eq!(device.config_read(0x00, 2) as u16, VENDOR_ID);
        assert_eq!(device.config_read(0x02, 2) as u16, DEVICE_ID);
        assert_eq!(device.config_read(0x40, 1) & 0xff, 0x11); // MSI-X capability

        wait_until(|| read_u64(&mut device, WINDOW_OFFSET) == DONE_MAGIC);
        for hart in 0..HART_COUNT {
            let slot = read_u64(&mut device, WINDOW_OFFSET + 0x10 + 8 * hart as u64);
            assert_eq!(slot, 1, "hart {hart} did not publish its slot");
        }

        // Enable MSI-X and point vector 0 at a recognizable address.
        device.config_write(0x42, 2, 0x8000);
        let mut entry = [0u8; MSIX_TABLE_BYTES];
        entry[0..8].copy_from_slice(&0xFEE0_0000u64.to_le_bytes());
        entry[8..12].copy_from_slice(&0x42u32.to_le_bytes());
        assert!(device.mmio_write(MSIX_TABLE_OFFSET, &entry));

        // Prepare the SUM input in the shared window.
        let data = [10u64, 20, 30, 40];
        for (index, value) in data.iter().enumerate() {
            let base = WINDOW_OFFSET + 0x400 + index as u64 * 8;
            assert!(device.mmio_write(base, &value.to_le_bytes()));
        }

        // Two add requests and one sum request through the shared ring.
        let requests = [
            (1u64, 7u64, 8u64, 15u64),
            (1, 100, 200, 300),
            (2, 0x400, 4, 100),
        ];
        for (index, (op, a, b, _)) in requests.iter().enumerate() {
            let base = WINDOW_OFFSET + REQ_RING_OFFSET + index as u64 * REQ_ENTRY_BYTES;
            assert!(device.mmio_write(base, &op.to_le_bytes()));
            assert!(device.mmio_write(base + 8, &a.to_le_bytes()));
            assert!(device.mmio_write(base + 16, &b.to_le_bytes()));
            assert!(device.mmio_write(base + 24, &0u64.to_le_bytes()));
        }
        assert!(device.mmio_write(
            WINDOW_OFFSET + REQ_TAIL_OFFSET,
            &(requests.len() as u32).to_le_bytes()
        ));

        let doorbell = 0x1234_5678u32;
        assert!(device.mmio_write(HOST_DOORBELL_OFFSET, &doorbell.to_le_bytes()));
        wait_until(|| read_u64(&mut device, WINDOW_OFFSET + 0x08) == u64::from(doorbell));

        wait_until(|| read_u32(&mut device, WINDOW_OFFSET + CMP_TAIL_OFFSET) >= 3);
        for (index, (_, _, _, expected)) in requests.iter().enumerate() {
            let base = WINDOW_OFFSET + CMP_RING_OFFSET + index as u64 * CMP_ENTRY_BYTES;
            assert_eq!(read_u64(&mut device, base), *expected);
            assert_eq!(read_u64(&mut device, base + 8), 0);
        }

        wait_until(|| !recorder.sent.lock().unwrap().is_empty());
        let sent = recorder.sent.lock().unwrap();
        assert_eq!(sent[0].addr, 0xFEE0_0000);
        assert_eq!(sent[0].data, 0x42);
    }
}
