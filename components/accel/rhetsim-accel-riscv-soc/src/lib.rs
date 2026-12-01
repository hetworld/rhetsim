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
use rhetsim_core::irq::MsiSender;
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemAttrs, MemTarget};
use rhetsim_cpu_riscv::{RiscvCpu, RiscvCpuType};
use rhetsim_mem_dram::Dram;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

mod dma;
mod msix;
mod regs;

use dma::{DmaContext, DmaRegs};
use regs::*;

pub use regs::{DEVICE_ID, HART_COUNT, VENDOR_ID};

/// Options for the endpoint. DMA is enabled when guest memory is supplied.
#[derive(Default)]
pub struct RiscvSocOptions {
    pub guest_mem: Option<Arc<dyn GuestMem>>,
    pub guest_size: u64,
}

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

pub(crate) struct State {
    pub(crate) config: PciConfig,
    pub(crate) host_doorbell: u32,
    pub(crate) msix_table: [u8; MSIX_TABLE_BYTES],
    pub(crate) msix_pending: u16,
    pub(crate) msi: Arc<dyn MsiSender>,
    pub(crate) dma: DmaRegs,
    pub(crate) whitelist: [u8; WHITELIST_BYTES],
}

/// A PCIe endpoint that embeds the four-hart RISC-V SoC.
pub struct RiscvSocDevice {
    bdf: (u8, u8, u8),
    state: Arc<Mutex<State>>,
    dram: Arc<Dram>,
    stop: Arc<AtomicBool>,
    dma: Arc<DmaContext>,
    workers: Vec<JoinHandle<()>>,
}

impl RiscvSocDevice {
    /// Create the device and start the four inner harts.
    ///
    /// DMA stays disabled (`ENODEV` on START) until `new_with_options` is
    /// given guest memory.
    pub fn new(bdf: (u8, u8, u8), msi: Arc<dyn MsiSender>) -> OmniResult<Self> {
        Self::new_with_options(bdf, msi, RiscvSocOptions::default())
    }

    /// Create the device, optionally wiring the host guest-memory DMA path.
    pub fn new_with_options(
        bdf: (u8, u8, u8),
        msi: Arc<dyn MsiSender>,
        options: RiscvSocOptions,
    ) -> OmniResult<Self> {
        let mut config = PciConfig::new_64(VENDOR_ID, DEVICE_ID, 1, CLASS_CODE, BAR_SIZE);
        {
            let data = config.data_mut();
            data[0x06] |= 0x10; // capabilities list
            data[0x34] = 0x40; // first capability
                               // MSI-X capability: two vectors, table/PBA in BAR0.
            data[0x40] = 0x11;
            data[0x41] = 0x50;
            data[0x42] = MSIX_TABLE_SIZE_FIELD as u8;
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
            msix_pending: 0,
            msi,
            dma: DmaRegs::default(),
            whitelist: [0u8; WHITELIST_BYTES],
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
        let dma = DmaContext::new(
            Arc::clone(&state),
            Arc::clone(&dram),
            options.guest_mem,
            options.guest_size,
            Arc::clone(&stop),
        );
        let mut workers = Vec::with_capacity(HART_COUNT + 1);
        workers.push(dma.spawn());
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
            dma,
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
        let pba = msix::pba(&state).to_le_bytes();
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
                FEATURES_OFFSET..=0x17 => FEATURES.to_le_bytes()[(at - FEATURES_OFFSET) as usize],
                at if (DMA_ID_OFFSET..DMA_REG_END).contains(&at) => state.dma.read_byte(at),
                at if (WHITELIST_OFFSET..WHITELIST_END).contains(&at) => {
                    state.whitelist[(at - WHITELIST_OFFSET) as usize]
                }
                at if at >= MSIX_TABLE_OFFSET
                    && at < MSIX_TABLE_OFFSET + MSIX_TABLE_BYTES as u64 =>
                {
                    state.msix_table[(at - MSIX_TABLE_OFFSET) as usize]
                }
                at if (MSIX_PBA_OFFSET..MSIX_PBA_OFFSET + 8).contains(&at) => {
                    pba[(at - MSIX_PBA_OFFSET) as usize]
                }
                _ => 0,
            };
        }
    }

    fn control_write(&self, offset: u64, data: &[u8]) {
        let mut start_dma = false;
        let mut flush = false;
        if let Ok(mut state) = self.state.lock() {
            if offset == HOST_DOORBELL_OFFSET && data.len() >= 4 {
                state.host_doorbell = u32::from_le_bytes(data[..4].try_into().unwrap());
            } else if (DMA_ID_OFFSET..DMA_REG_END).contains(&offset) {
                start_dma = state.dma.write_bytes(offset, data);
            } else if offset >= WHITELIST_OFFSET && offset + data.len() as u64 <= WHITELIST_END {
                let start = (offset - WHITELIST_OFFSET) as usize;
                state.whitelist[start..start + data.len()].copy_from_slice(data);
            } else if offset >= MSIX_TABLE_OFFSET
                && offset + data.len() as u64 <= MSIX_TABLE_OFFSET + MSIX_TABLE_BYTES as u64
            {
                let start = (offset - MSIX_TABLE_OFFSET) as usize;
                state.msix_table[start..start + data.len()].copy_from_slice(data);
                flush = true;
            }
        }
        if start_dma {
            self.dma.start();
        }
        if flush {
            msix::flush_pending(&self.state);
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
        let mut flush = false;
        if let Ok(mut state) = self.state.lock() {
            state.config.write(offset, size, value);
            let enabled = {
                let data = state.config.data_mut();
                // Table size is read-only; keep the enable and function-mask
                // bits the guest wrote.
                data[0x42] = MSIX_TABLE_SIZE_FIELD as u8;
                data[0x43] &= 0xc0;
                data[0x43] & 0x80 != 0
            };
            if !enabled {
                state.msix_pending = 0;
            } else if offset < 0x44 && offset + size > 0x42 {
                flush = true;
            }
        }
        if flush {
            msix::flush_pending(&self.state);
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
        self.dma.stop();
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
            msix::queue_msi(&self.state, 0);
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
    use rhetsim_core::irq::MsiDesc;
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

        // Program vector 0 before enabling MSI-X: the firmware rings the
        // doorbell once at DONE, which stays pending while MSI-X is disabled.
        let mut entry = [0u8; MSIX_TABLE_BYTES];
        entry[0..8].copy_from_slice(&0xFEE0_0000u64.to_le_bytes());
        entry[8..12].copy_from_slice(&0x42u32.to_le_bytes());
        assert!(device.mmio_write(MSIX_TABLE_OFFSET, &entry));
        assert_eq!(read_u64(&mut device, MSIX_TABLE_OFFSET), 0xFEE0_0000);
        device.config_write(0x42, 2, 0x8000);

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

    struct MockGuest {
        mem: Mutex<Vec<u8>>,
    }

    impl MockGuest {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self {
                mem: Mutex::new(vec![0u8; size]),
            })
        }

        fn len(&self) -> usize {
            self.mem.lock().unwrap().len()
        }

        fn fill<F: Fn(usize) -> u8>(&self, offset: usize, pattern: F) {
            let mut mem = self.mem.lock().unwrap();
            for (index, byte) in mem[offset..].iter_mut().enumerate() {
                *byte = pattern(index);
            }
        }

        fn bytes(&self, offset: usize, len: usize) -> Vec<u8> {
            self.mem.lock().unwrap()[offset..offset + len].to_vec()
        }
    }

    impl GuestMem for MockGuest {
        fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
            let start = usize::try_from(addr)
                .map_err(|_| OmniError::Internal("guest address overflow".into()))?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| OmniError::Internal("guest range overflow".into()))?;
            let mem = self.mem.lock().unwrap();
            if end > mem.len() {
                return Err(OmniError::Internal("guest read out of bounds".into()));
            }
            Ok(mem[start..end].to_vec())
        }

        fn write_guest(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
            let start = usize::try_from(addr)
                .map_err(|_| OmniError::Internal("guest address overflow".into()))?;
            let end = start
                .checked_add(data.len())
                .ok_or_else(|| OmniError::Internal("guest range overflow".into()))?;
            let mut mem = self.mem.lock().unwrap();
            if end > mem.len() {
                return Err(OmniError::Internal("guest write out of bounds".into()));
            }
            mem[start..end].copy_from_slice(data);
            Ok(())
        }
    }

    fn dma_device(
        recorder: &Arc<Recorder>,
        guest: &Arc<MockGuest>,
        guest_size: u64,
    ) -> RiscvSocDevice {
        let guest_mem: Arc<dyn GuestMem> = guest.clone();
        RiscvSocDevice::new_with_options(
            (1, 0, 1),
            recorder.clone(),
            RiscvSocOptions {
                guest_mem: Some(guest_mem),
                guest_size,
            },
        )
        .unwrap()
    }

    fn write_mmio(device: &mut RiscvSocDevice, offset: u64, data: &[u8]) {
        assert!(
            device.mmio_write(offset, data),
            "MMIO write at {offset:#x} rejected"
        );
    }

    fn program_whitelist(
        device: &mut RiscvSocDevice,
        slot: usize,
        base: u64,
        len: u64,
        flags: u32,
    ) {
        let mut entry = [0u8; WHITELIST_ENTRY_BYTES as usize];
        entry[0..8].copy_from_slice(&base.to_le_bytes());
        entry[8..16].copy_from_slice(&len.to_le_bytes());
        entry[16..20].copy_from_slice(&flags.to_le_bytes());
        write_mmio(
            device,
            WHITELIST_OFFSET + slot as u64 * WHITELIST_ENTRY_BYTES,
            &entry,
        );
    }

    fn program_msix(
        device: &mut RiscvSocDevice,
        vector: usize,
        addr: u64,
        data: u32,
        masked: bool,
    ) {
        let base = MSIX_TABLE_OFFSET + vector as u64 * 16;
        let mut entry = [0u8; 16];
        entry[0..8].copy_from_slice(&addr.to_le_bytes());
        entry[8..12].copy_from_slice(&data.to_le_bytes());
        if masked {
            entry[12] = 1;
        }
        write_mmio(device, base, &entry);
    }

    fn enable_msix(device: &mut RiscvSocDevice) {
        device.config_write(0x42, 2, 0x8000);
    }

    fn submit_dma(
        device: &mut RiscvSocDevice,
        host: u64,
        inner: u64,
        len: u32,
        op: u32,
        irq_en: bool,
    ) {
        write_mmio(device, DMA_HOST_ADDR_OFFSET, &host.to_le_bytes());
        write_mmio(device, DMA_INNER_ADDR_OFFSET, &inner.to_le_bytes());
        write_mmio(device, DMA_LEN_OFFSET, &len.to_le_bytes());
        write_mmio(device, DMA_OP_OFFSET, &op.to_le_bytes());
        let ctrl = DMA_CTRL_START | if irq_en { DMA_CTRL_IRQ_EN } else { 0 };
        write_mmio(device, DMA_CTRL_OFFSET, &ctrl.to_le_bytes());
        assert_eq!(read_u32(device, DMA_CTRL_OFFSET) & DMA_CTRL_START, 0);
    }

    fn wait_dma(device: &mut RiscvSocDevice) -> u32 {
        wait_until(|| {
            let status = read_u32(device, DMA_STATUS_OFFSET);
            status & (DMA_STATUS_DONE | DMA_STATUS_ERROR) != 0 && status & DMA_STATUS_BUSY == 0
        });
        read_u32(device, DMA_STATUS_OFFSET)
    }

    fn vector_count(recorder: &Arc<Recorder>, vector: u32) -> usize {
        recorder
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|desc| desc.vector == vector)
            .count()
    }

    fn pba(device: &mut RiscvSocDevice) -> u64 {
        read_u64(device, MSIX_PBA_OFFSET)
    }

    #[test]
    fn dma_registers_and_msix_layout() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 2), recorder).unwrap();

        assert_eq!(read_u32(&mut device, 0x00), MAGIC);
        assert_eq!(read_u32(&mut device, 0x04), VERSION);
        assert_eq!(read_u32(&mut device, FEATURES_OFFSET), FEATURES);
        assert_eq!(read_u32(&mut device, DMA_ID_OFFSET), DMA_ID);
        assert_eq!(read_u32(&mut device, DMA_VERSION_OFFSET), DMA_VERSION);
        assert_eq!(
            read_u64(&mut device, DMA_CAPS_OFFSET) & 0xff,
            u64::from(DMA_HAS_READ | DMA_HAS_WRITE)
        );
        assert_eq!(
            read_u64(&mut device, DMA_CAPS_OFFSET) >> 32,
            u64::from(DMA_INNER_SIZE)
        );
        assert_eq!(read_u64(&mut device, DMA_INNER_BASE_OFFSET), DMA_INNER_BASE);
        assert_eq!(read_u32(&mut device, DMA_INNER_SIZE_OFFSET), DMA_INNER_SIZE);
        assert_eq!(
            device.config_read(0x42, 2) as u16 & 0x7ff,
            MSIX_TABLE_SIZE_FIELD
        );

        // The table-size field is read-only and START always reads as 0.
        device.config_write(0x42, 2, 0xffff);
        assert_eq!(device.config_read(0x42, 2) as u16 & 0x7ff, 1);
        write_mmio(&mut device, DMA_CTRL_OFFSET, &1u32.to_le_bytes());
        assert_eq!(read_u32(&mut device, DMA_CTRL_OFFSET) & 1, 0);
    }

    #[test]
    fn dma_registers_accept_partial_writes() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 3), recorder).unwrap();

        let host = 0x1122_3344_5566_7788u64;
        for (index, byte) in host.to_le_bytes().iter().enumerate() {
            write_mmio(&mut device, DMA_HOST_ADDR_OFFSET + index as u64, &[*byte]);
        }
        assert_eq!(read_u64(&mut device, DMA_HOST_ADDR_OFFSET), host);

        let len = 0x0002_0000u32;
        for (index, byte) in len.to_le_bytes().iter().enumerate() {
            write_mmio(&mut device, DMA_LEN_OFFSET + index as u64, &[*byte]);
        }
        assert_eq!(read_u32(&mut device, DMA_LEN_OFFSET), len);

        // Read-only/completion registers ignore writes.
        write_mmio(&mut device, DMA_ID_OFFSET, &0xffff_ffffu32.to_le_bytes());
        write_mmio(
            &mut device,
            DMA_STATUS_OFFSET,
            &0xffff_ffffu32.to_le_bytes(),
        );
        assert_eq!(read_u32(&mut device, DMA_ID_OFFSET), DMA_ID);
        assert_eq!(read_u32(&mut device, DMA_STATUS_OFFSET), 0);
    }

    #[test]
    fn dma_copies_both_directions_and_completes_with_vector_one() {
        let recorder = Arc::new(Recorder::default());
        let guest = MockGuest::new(1024 * 1024);
        guest.fill(0x1000, |index| (index.wrapping_mul(7) + 3) as u8);
        let mut device = dma_device(&recorder, &guest, guest.len() as u64);

        program_whitelist(
            &mut device,
            0,
            0x1000,
            0x50000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );
        program_msix(&mut device, 0, 0xFEE0_0000, 0x42, false);
        program_msix(&mut device, 1, 0xFEE0_1000, 0x43, false);
        enable_msix(&mut device);
        wait_until(|| vector_count(&recorder, 0) >= 1);

        let inner = DMA_INNER_BASE + 0x1_0000;
        let len = 0x2_0000u32;
        submit_dma(&mut device, 0x1000, inner, len, DMA_OP_COPY_H2D, true);
        let status = wait_dma(&mut device);
        assert_eq!(status & DMA_STATUS_DONE, DMA_STATUS_DONE);
        assert_eq!(status_code(status), STATUS_OK);
        assert_eq!(read_u32(&mut device, DMA_XFERRED_OFFSET), len);
        assert_eq!(read_u32(&mut device, DMA_SEQ_OFFSET), 1);

        let mut window = vec![0u8; len as usize];
        assert!(device.mmio_read(WINDOW_OFFSET + 0x1_0000, &mut window));
        assert_eq!(window, guest.bytes(0x1000, len as usize));
        wait_until(|| vector_count(&recorder, 1) == 1);

        guest.fill(0x30000, |_| 0);
        let pattern: Vec<u8> = (0..len as usize)
            .map(|index| (index.wrapping_mul(13) ^ 0x5a) as u8)
            .collect();
        write_mmio(&mut device, WINDOW_OFFSET + 0x1_0000, &pattern);
        submit_dma(&mut device, 0x30000, inner, len, DMA_OP_COPY_D2H, true);
        let status = wait_dma(&mut device);
        assert_eq!(status & DMA_STATUS_DONE, DMA_STATUS_DONE);
        assert_eq!(status_code(status), STATUS_OK);
        assert_eq!(read_u32(&mut device, DMA_XFERRED_OFFSET), len);
        assert_eq!(read_u32(&mut device, DMA_SEQ_OFFSET), 2);
        assert_eq!(guest.bytes(0x30000, len as usize), pattern);
        wait_until(|| vector_count(&recorder, 1) == 2);

        // The legacy ring keeps working next to DMA: sum the four words the
        // H2D copy left in the shared window.
        let mut expected = 0u64;
        for index in 0..4 {
            let mut word = [0u8; 8];
            word.copy_from_slice(&pattern[index * 8..index * 8 + 8]);
            expected = expected.wrapping_add(u64::from_le_bytes(word));
        }
        let base = WINDOW_OFFSET + REQ_RING_OFFSET;
        write_mmio(&mut device, base, &2u64.to_le_bytes());
        write_mmio(&mut device, base + 8, &0x1_0000u64.to_le_bytes());
        write_mmio(&mut device, base + 16, &4u64.to_le_bytes());
        write_mmio(&mut device, base + 24, &0u64.to_le_bytes());
        write_mmio(
            &mut device,
            WINDOW_OFFSET + REQ_TAIL_OFFSET,
            &1u32.to_le_bytes(),
        );
        let rings_before = vector_count(&recorder, 0);
        write_mmio(&mut device, HOST_DOORBELL_OFFSET, &0xabcd_u32.to_le_bytes());
        wait_until(|| read_u32(&mut device, WINDOW_OFFSET + CMP_TAIL_OFFSET) >= 1);
        assert_eq!(
            read_u64(&mut device, WINDOW_OFFSET + CMP_RING_OFFSET),
            expected
        );
        assert_eq!(
            read_u64(&mut device, WINDOW_OFFSET + CMP_RING_OFFSET + 8),
            0
        );
        wait_until(|| vector_count(&recorder, 0) > rings_before);
    }

    #[test]
    fn dma_error_status_codes() {
        let recorder = Arc::new(Recorder::default());
        let guest = MockGuest::new(1024 * 1024);
        guest.fill(0x1000, |index| index as u8);
        let mut device = dma_device(&recorder, &guest, 0x5_0000);

        program_whitelist(
            &mut device,
            0,
            0x1000,
            0x2000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );
        program_whitelist(&mut device, 1, 0x8000, 0x10000, WL_VALID | WL_HOST_READ);
        program_whitelist(
            &mut device,
            2,
            0x40000,
            0x1000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );
        program_whitelist(
            &mut device,
            3,
            0x41000,
            0x1000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );

        let safe_inner = DMA_INNER_BASE + 0x1_0000;
        let cases = [
            // Zero length.
            (0x1000, safe_inner, 0, DMA_OP_COPY_H2D, STATUS_EINVAL),
            // Unknown op.
            (0x1000, safe_inner, 16, 2, STATUS_EOPNOTSUPP),
            // Unregistered host range.
            (0x30000, safe_inner, 16, DMA_OP_COPY_H2D, STATUS_ENOREG),
            // Registered for reads only; D2H needs HOST_WRITE.
            (0x8000, safe_inner, 16, DMA_OP_COPY_D2H, STATUS_ENOREG),
            // Host range crosses two whitelist slots.
            (0x40800, safe_inner, 0x1000, DMA_OP_COPY_H2D, STATUS_ENOREG),
            // Host range exceeds guest memory.
            (0x1000, safe_inner, 0x50000, DMA_OP_COPY_H2D, STATUS_ERANGE),
            // Inner range starts below the DMA-safe base.
            (
                0x1000,
                DMA_INNER_BASE - 0x1000,
                16,
                DMA_OP_COPY_H2D,
                STATUS_ERANGE,
            ),
            // Inner range crosses the DMA-safe end.
            (
                0x1000,
                DMA_INNER_BASE + u64::from(DMA_INNER_SIZE) - 8,
                16,
                DMA_OP_COPY_H2D,
                STATUS_ERANGE,
            ),
            // Host address overflow.
            (u64::MAX, safe_inner, 16, DMA_OP_COPY_H2D, STATUS_ERANGE),
        ];

        for (index, (host, inner, len, op, code)) in cases.iter().enumerate() {
            submit_dma(&mut device, *host, *inner, *len, *op, false);
            let status = wait_dma(&mut device);
            assert_eq!(status & DMA_STATUS_ERROR, DMA_STATUS_ERROR, "case {index}");
            assert_eq!(status_code(status), *code, "case {index}");
            assert_eq!(read_u32(&mut device, DMA_XFERRED_OFFSET), 0);
            assert_eq!(read_u32(&mut device, DMA_SEQ_OFFSET), index as u32 + 1);
        }
        assert_eq!(vector_count(&recorder, 1), 0);
        assert_eq!(pba(&mut device) & 0b10, 0);
    }

    #[test]
    fn dma_without_guest_memory_returns_enodev() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 4), recorder).unwrap();

        program_whitelist(
            &mut device,
            0,
            0,
            0x1000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );
        submit_dma(&mut device, 0, DMA_INNER_BASE, 16, DMA_OP_COPY_H2D, false);
        let status = wait_dma(&mut device);
        assert_eq!(status & DMA_STATUS_ERROR, DMA_STATUS_ERROR);
        assert_eq!(status_code(status), STATUS_ENODEV);
        assert_eq!(read_u32(&mut device, DMA_SEQ_OFFSET), 1);
    }

    #[test]
    fn masked_vector_one_sets_pba_and_fires_once_on_unmask() {
        let recorder = Arc::new(Recorder::default());
        let guest = MockGuest::new(1024 * 1024);
        guest.fill(0, |index| index as u8);
        let mut device = dma_device(&recorder, &guest, guest.len() as u64);

        program_whitelist(
            &mut device,
            0,
            0,
            0x1000,
            WL_VALID | WL_HOST_READ | WL_HOST_WRITE,
        );
        program_msix(&mut device, 1, 0xFEE0_1000, 0x43, true);
        enable_msix(&mut device);

        submit_dma(
            &mut device,
            0,
            DMA_INNER_BASE + 0x1000,
            0x1000,
            DMA_OP_COPY_H2D,
            true,
        );
        let status = wait_dma(&mut device);
        assert_eq!(status & DMA_STATUS_DONE, DMA_STATUS_DONE);
        wait_until(|| pba(&mut device) & 0b10 != 0);
        assert_eq!(vector_count(&recorder, 1), 0);

        // Clear the entry mask in the MSI-X table: the pending bit fires once.
        write_mmio(
            &mut device,
            MSIX_TABLE_OFFSET + 16 + 12,
            &0u32.to_le_bytes(),
        );
        wait_until(|| vector_count(&recorder, 1) == 1);
        assert_eq!(pba(&mut device) & 0b10, 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(vector_count(&recorder, 1), 1);
        let sent = recorder.sent.lock().unwrap();
        let desc = sent.iter().find(|desc| desc.vector == 1).unwrap();
        assert_eq!(desc.addr, 0xFEE0_1000);
        assert_eq!(desc.data, 0x43);
    }
}
