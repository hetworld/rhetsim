//! KVM-backed x86 CPU unit.
//!
//! This is the first real x86 execution path in rhetsim: instead of an
//! interpreter, guest code runs on the host's hardware virtualization engine.
//! The initial version is deliberately small:
//!
//! * one vCPU, started in 16-bit real mode, 32-bit protected mode or 64-bit
//!   long mode;
//! * one guest-memory slot backed by a page-aligned host buffer;
//! * COM1 is a 16550-compatible UART with interrupt-driven transmit on IRQ4;
//! * MMIO exits are routed to an optional `MemBus`;
//! * an optional in-kernel irqchip (PIC/IOAPIC/LAPIC) with MSI and GSI
//!   injection.
//!
//! With an in-kernel irqchip a guest `hlt` parks in the kernel until an
//! interrupt arrives instead of returning `KVM_EXIT_HLT`, so guests that need
//! to stop should use an I/O exit port.
//!
//! The real-mode entry point matches where an x86 boot loader starts, so the
//! same lifecycle can grow into the Linux bzImage boot path later.

use crate::console::ConsoleFilter;
use crate::fwcfg::FwCfg;
use crate::iommu::{viot_endpoint, IovaGuestMem, IovaMap, VirtioIommu, VIRTIO_F_ACCESS_PLATFORM};
use crate::uart::Serial8250;
use kvm_bindings::{
    kvm_msi, kvm_msr_entry, kvm_pit_config, kvm_segment, kvm_userspace_memory_region, Msrs,
    KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY,
};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};
use rhetsim_accel_dpu::{
    DpuRunGate, InnerOsBundle, RiscvSocDevice, RiscvSocOptions, VfNetConfig, VirtioChainDesc,
    VirtioService,
};
use rhetsim_bus_pci::{PciHost, ROOT_PORT_GSI_BASE};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::function_reset::FunctionResetSink;
use rhetsim_core::irq::{MsiDesc, MsiSender};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemTarget};
use rhetsim_core::time::TimelineHandle;
use rhetsim_core::unit::{RunGate, Unit, UnitCaps, UnitId};
use rhetsim_mem_dram::Dram;
use rhetsim_virtio::{VirtioBackend, VirtioDesc, VirtioPci};
use rhetsim_virtio_blk::{BlockDevice, VirtioBlk, SECTOR_SIZE};
use rhetsim_virtio_console::{ConsoleInput, VirtioConsole};
use rhetsim_virtio_net::{NetBackendKind, RxKicker, VirtioNet};
use rhetsim_virtio_rng::VirtioRng;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

/// Host page size used for the KVM memory slot.
pub const PAGE_SIZE: usize = 4096;
/// Default real-mode load address.
pub const DEFAULT_ENTRY: u64 = 0x1000;
/// Default real-mode stack pointer (inside the first 64 KiB).
pub const DEFAULT_STACK: u64 = 0x8000;
/// COM1 data port captured by this backend.
pub const COM1_PORT: u16 = 0x3f8;
/// ISA IRQ line used by COM1.
const COM1_IRQ: u32 = 4;

/// Guest address of the flat GDT used by protected mode (three entries).
pub const GDT_ADDR: u64 = 0x800;
/// Size of the flat GDT in bytes.
pub const GDT_SIZE: u64 = 24;
/// Page tables reserved at the top of guest RAM in long mode (3 pages).
pub const LONG_MODE_PAGE_TABLES_SIZE: u64 = 3 * PAGE_SIZE as u64;
/// MemBus initiator id for KVM MMIO accesses.
const MMIO_INITIATOR: u32 = 0;

/// VMX requires a three-page TSS area outside guest RAM.
const TSS_ADDR: usize = 0xfffb_d000;
/// VMX identity-map page, also outside guest RAM.
const IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;
/// Guard against a payload that never halts or keeps trapping.
const MAX_EXITS: u64 = 1_000_000;

/// Firmware flash images end just below 4 GiB, where the reset vector lives.
const FIRMWARE_TOP: u64 = 1 << 32;
/// Largest firmware image that fits in the reset-vector window.
const FIRMWARE_MAX_SIZE: usize = 4 * 1024 * 1024;

/// Initial privilege/mode of the vCPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CpuMode {
    /// 16-bit real mode, the x86 reset/boot-loader state.
    #[default]
    Real16,
    /// 32-bit protected mode with flat code/data segments and no paging.
    Protected32,
    /// 64-bit long mode with identity-mapped 2 MiB pages.
    Long64,
}

/// First guest address reserved for long-mode page tables.
///
/// The three page-table pages sit at the top of guest RAM, so payloads and
/// stacks must stay below this address.
pub fn long_mode_reserved_start(memory_size: usize) -> u64 {
    let rounded = memory_size.max(PAGE_SIZE).div_ceil(PAGE_SIZE) * PAGE_SIZE;
    (rounded as u64).saturating_sub(LONG_MODE_PAGE_TABLES_SIZE)
}

fn kvm_err(context: &str, err: impl std::fmt::Display) -> OmniError {
    OmniError::Internal(format!("kvm: {context}: {err}"))
}

/// Page-aligned, zeroed guest RAM backing one KVM memory slot.
pub(crate) struct GuestMemory {
    /// Stored as `usize` so the owner can be `Send + Sync` without a manual
    /// unsafe impl; the allocation itself is still owned and freed in `Drop`.
    ptr: usize,
    size: usize,
    layout: Layout,
}

impl GuestMemory {
    pub(crate) fn new(size: usize) -> OmniResult<Self> {
        let size = size.max(PAGE_SIZE).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let layout = Layout::from_size_align(size, PAGE_SIZE)
            .map_err(|e| OmniError::InvalidConfig(format!("guest memory layout: {e}")))?;
        // SAFETY: the layout is valid (non-zero size, power-of-two alignment).
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(OmniError::Internal(format!(
                "failed to allocate {size} bytes of guest memory"
            )));
        }
        Ok(Self {
            ptr: ptr as usize,
            size,
            layout,
        })
    }

    fn as_ptr(&self) -> *mut u8 {
        self.ptr as *mut u8
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    pub(crate) fn write(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
        let addr = usize::try_from(addr).map_err(|_| {
            OmniError::InvalidConfig(format!("guest address {addr:#x} does not fit host usize"))
        })?;
        let end = addr
            .checked_add(data.len())
            .ok_or_else(|| OmniError::InvalidConfig("guest load address overflow".into()))?;
        if end > self.size {
            return Err(OmniError::InvalidConfig(format!(
                "guest image {addr:#x}..{end:#x} does not fit {} bytes of guest memory",
                self.size
            )));
        }
        // SAFETY: the range was bounds-checked above and the buffer is owned by
        // this object, stable for its lifetime.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.as_ptr().add(addr), data.len());
        }
        Ok(())
    }

    pub(crate) fn read(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        let addr = usize::try_from(addr).map_err(|_| {
            OmniError::InvalidConfig(format!("guest address {addr:#x} does not fit host usize"))
        })?;
        let end = addr
            .checked_add(len)
            .ok_or_else(|| OmniError::InvalidConfig("guest read address overflow".into()))?;
        if end > self.size {
            return Err(OmniError::InvalidConfig(format!(
                "guest read {addr:#x}..{end:#x} does not fit {} bytes of guest memory",
                self.size
            )));
        }
        let mut data = vec![0u8; len];
        // SAFETY: the range was bounds-checked above and the buffer is owned by
        // this object, stable for its lifetime.
        unsafe {
            std::ptr::copy_nonoverlapping(self.as_ptr().add(addr), data.as_mut_ptr(), len);
        }
        Ok(data)
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: the pointer and layout come from the matching `alloc_zeroed`.
        unsafe { dealloc(self.ptr as *mut u8, self.layout) };
    }
}

/// Minimal PC CMOS/RTC model (ports 0x70/0x71).
///
/// Firmware such as OVMF uses CMOS registers 0x34/0x35 to size guest RAM
/// (above 16 MiB, in 64 KiB units) when the QEMU fw_cfg interface is absent.
pub(crate) struct Cmos {
    index: u8,
    data: [u8; 256],
}

impl Cmos {
    fn new(memory_size: usize) -> Self {
        let mut data = [0u8; 256];
        // Status A: no update in progress. Status B: 24-hour mode.
        data[0x0a] = 0x26;
        data[0x0b] = 0x02;
        let above_16m = memory_size.saturating_sub(0x0100_0000);
        let units = ((above_16m >> 16) & 0xffff) as u16;
        data[0x34] = units as u8;
        data[0x35] = (units >> 8) as u8;
        Self { index: 0, data }
    }

    fn write_index(&mut self, value: u8) {
        self.index = value;
    }

    fn read_data(&self) -> u8 {
        self.data[self.index as usize]
    }

    fn write_data(&mut self, value: u8) {
        self.data[self.index as usize] = value;
    }
}

fn cmos_write(cmos: &Arc<Mutex<Cmos>>, port: u16, data: &[u8]) -> bool {
    match port {
        0x70 => {
            if let (Ok(mut cmos), Some(&value)) = (cmos.lock(), data.first()) {
                cmos.write_index(value);
            }
            true
        }
        0x71 => {
            if let (Ok(mut cmos), Some(&value)) = (cmos.lock(), data.first()) {
                cmos.write_data(value);
            }
            true
        }
        _ => false,
    }
}

fn cmos_read(cmos: &Arc<Mutex<Cmos>>, port: u16, data: &mut [u8]) -> bool {
    match port {
        0x70 => {
            if let Ok(cmos) = cmos.lock() {
                data.fill(cmos.index);
            }
            true
        }
        0x71 => {
            if let Ok(cmos) = cmos.lock() {
                data.fill(cmos.read_data());
            }
            true
        }
        _ => false,
    }
}

impl GuestMem for GuestMemory {
    fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        GuestMemory::read(self, addr, len)
    }

    fn write_guest(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
        GuestMemory::write(self, addr, data)
    }
}

/// State shared by the per-vCPU threads of an SMP VM.
struct SmpShared {
    vm: Arc<VmFd>,
    uart: Arc<Mutex<Serial8250>>,
    cmos: Arc<Mutex<Cmos>>,
    fw_cfg: Arc<Mutex<FwCfg>>,
    bus: Option<Arc<MemBus>>,
    pci: Arc<Mutex<PciHost>>,
    rx: Arc<RxKickerState>,
    irqchip: bool,
    io_exit_port: Option<u16>,
    acpi_enabled: Arc<AtomicBool>,
    pm_start: Instant,
    stop: AtomicBool,
    halted: AtomicBool,
    /// The stop was a reset (reboot) rather than a poweroff.
    reset: AtomicBool,
    error: Mutex<Option<String>>,
    /// `pthread_t` of every vCPU thread, used to interrupt blocked KVM_RUNs.
    threads: Mutex<Vec<libc::pthread_t>>,
}

static STOP_SIGNAL_INIT: Once = Once::new();

extern "C" fn stop_signal_handler(_signal: libc::c_int) {}

fn install_stop_signal() {
    STOP_SIGNAL_INIT.call_once(|| {
        // SAFETY: installing a no-op handler with no SA_RESTART so KVM_RUN
        // returns EINTR when a vCPU thread is asked to stop.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = stop_signal_handler as *const () as usize;
            action.sa_flags = 0;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut());
        }
    });
}

fn smp_pm_write(shared: &SmpShared, port: u16, value: u32) -> bool {
    if port == 0xb2 {
        match value as u8 {
            0xf1 => shared.acpi_enabled.store(true, Ordering::Relaxed),
            0xf0 => shared.acpi_enabled.store(false, Ordering::Relaxed),
            _ => {}
        }
        return false;
    }
    if !shutdown_requested(port, value) {
        return false;
    }
    if is_reset(port, value) {
        shared.reset.store(true, Ordering::Relaxed);
    }
    true
}

/// Whether a PM/legacy I/O write asks the guest to power off or reset.
///
/// ACPI poweroff writes SLP_TYP (0 for our `\_S5`) plus SLP_EN to
/// PM1_CNT; the FADT reset register and the keyboard controller are the
/// usual reboot paths.
fn shutdown_requested(port: u16, value: u32) -> bool {
    match port {
        0x604 => value & (1 << 13) != 0 && (value >> 10) & 0x7 == 0,
        0xcf9 => value & 0x02 != 0,
        0x64 => value == 0xfe,
        _ => false,
    }
}

/// Whether the shutdown request is a reset (reboot) rather than a poweroff.
fn is_reset(port: u16, value: u32) -> bool {
    match port {
        0xcf9 => value & 0x02 != 0,
        0x64 => value == 0xfe,
        _ => false,
    }
}

fn smp_pm_read(acpi_enabled: &AtomicBool, pm_start: Instant, port: u16, data: &mut [u8]) -> bool {
    let value: u32 = match port {
        0x600 => 0,
        0x604 => u32::from(acpi_enabled.load(Ordering::Relaxed)),
        0x608 => {
            let ticks = pm_start.elapsed().as_nanos().saturating_mul(3_579_545) / 1_000_000_000;
            ticks as u32
        }
        0xb2 | 0x601..=0x603 | 0x605..=0x607 | 0x609..=0x60f => 0,
        _ => return false,
    };
    let bytes = value.to_le_bytes();
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = bytes.get(index).copied().unwrap_or(0);
    }
    true
}

fn smp_mmio_read(
    pci: &Arc<Mutex<PciHost>>,
    bus: &Option<Arc<MemBus>>,
    addr: u64,
    data: &mut [u8],
) -> OmniResult<()> {
    {
        let mut pci = pci.lock().map_err(|_| PciHost::lock_error())?;
        if pci.mmio_read(addr, data) {
            return Ok(());
        }
    }
    let bus = bus.as_ref().ok_or(OmniError::AddressNotMapped(addr))?;
    let size = mmio_size(data.len()).ok_or(OmniError::InvalidAccessSize(data.len() as u8))?;
    let value = bus.read(addr, size, MMIO_INITIATOR)?;
    data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
    Ok(())
}

fn smp_mmio_write(
    pci: &Arc<Mutex<PciHost>>,
    bus: &Option<Arc<MemBus>>,
    addr: u64,
    data: &[u8],
) -> OmniResult<()> {
    {
        let mut pci = pci.lock().map_err(|_| PciHost::lock_error())?;
        if pci.mmio_write(addr, data) {
            return Ok(());
        }
    }
    let bus = bus.as_ref().ok_or(OmniError::AddressNotMapped(addr))?;
    let size = mmio_size(data.len()).ok_or(OmniError::InvalidAccessSize(data.len() as u8))?;
    let mut bytes = [0u8; 8];
    bytes[..data.len()].copy_from_slice(data);
    bus.write(addr, size, u64::from_le_bytes(bytes), MMIO_INITIATOR)
}

fn smp_poll_rx(shared: &SmpShared) -> OmniResult<()> {
    let mut pci = shared.pci.lock().map_err(|_| PciHost::lock_error())?;
    pci.poll_rx();
    Ok(())
}

fn pulse_uart_irq(vm: &VmFd) -> OmniResult<()> {
    vm.set_irq_line(COM1_IRQ, true)
        .map_err(|e| kvm_err("set UART IRQ line", e))?;
    vm.set_irq_line(COM1_IRQ, false)
        .map_err(|e| kvm_err("clear UART IRQ line", e))
}

fn set_smp_error(shared: &SmpShared, message: String) {
    if let Ok(mut slot) = shared.error.lock() {
        if slot.is_none() {
            *slot = Some(message);
        }
    }
    shared.stop.store(true, Ordering::Relaxed);
}

/// Print a vCPU's architectural state when `RHETSIM_X86_DEBUG` is set.
fn dump_vcpu_state(vcpu: &VcpuFd, index: usize) {
    if std::env::var_os("RHETSIM_X86_DEBUG").is_none() {
        return;
    }
    if let Ok(regs) = vcpu.get_regs() {
        eprintln!(
            "vcpu{index}: rip={:#x} rsp={:#x} rflags={:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}",
            regs.rip, regs.rsp, regs.rflags, regs.rax, regs.rbx, regs.rcx, regs.rdx
        );
    }
    if let Ok(sregs) = vcpu.get_sregs() {
        eprintln!(
            "vcpu{index}: cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x}",
            sregs.cr0, sregs.cr3, sregs.cr4, sregs.efer
        );
    }
    if let Ok(mp) = vcpu.get_mp_state() {
        eprintln!("vcpu{index}: mp_state={}", mp.mp_state);
    }
    if let Ok(lapic) = vcpu.get_lapic() {
        let pending = |range: std::ops::Range<usize>| {
            lapic.regs[range].iter().filter(|&&byte| byte != 0).count()
        };
        eprintln!(
            "vcpu{index}: lapic isr_bytes={} irr_bytes={}",
            pending(0x100..0x110),
            pending(0x200..0x210)
        );
    }
}

fn run_vcpu_thread(shared: Arc<SmpShared>, vcpu: VcpuFd, index: usize) -> VcpuFd {
    // SAFETY: pthread_self has no preconditions.
    let tid = unsafe { libc::pthread_self() };
    if let Ok(mut threads) = shared.threads.lock() {
        threads[index] = tid;
    }
    let _rx_guard = shared.rx.register();

    loop {
        if shared.stop.load(Ordering::Relaxed) {
            dump_vcpu_state(&vcpu, index);
            break;
        }
        if shared.rx.take_pending() {
            if let Err(error) = smp_poll_rx(&shared) {
                set_smp_error(&shared, error.to_string());
                break;
            }
        }
        vcpu.set_kvm_immediate_exit(0);
        match vcpu.run() {
            Ok(VcpuExit::IoOut(port, data)) => {
                let pci_handled = match shared.pci.lock() {
                    Ok(mut pci) => pci.io_write(port, data),
                    Err(_) => {
                        set_smp_error(&shared, PciHost::lock_error().to_string());
                        break;
                    }
                };
                if pci_handled {
                    continue;
                }
                if (COM1_PORT..=COM1_PORT + 7).contains(&port) {
                    let offset = (port - COM1_PORT) as u8;
                    let asserted = match shared.uart.lock() {
                        Ok(mut uart) => {
                            for &byte in data {
                                uart.write(offset, byte);
                            }
                            uart.irq_asserted()
                        }
                        Err(_) => {
                            set_smp_error(&shared, "UART lock poisoned".into());
                            break;
                        }
                    };
                    if shared.irqchip && asserted {
                        if let Err(error) = pulse_uart_irq(&shared.vm) {
                            set_smp_error(&shared, error.to_string());
                            break;
                        }
                    }
                } else if shared
                    .fw_cfg
                    .lock()
                    .map(|mut fw_cfg| fw_cfg.write(port, data))
                    .unwrap_or(false)
                {
                    // handled by fw_cfg
                } else if cmos_write(&shared.cmos, port, data) {
                    // handled by the CMOS model
                } else {
                    let mut bytes = [0u8; 4];
                    let len = data.len().min(bytes.len());
                    bytes[..len].copy_from_slice(&data[..len]);
                    if smp_pm_write(&shared, port, u32::from_le_bytes(bytes)) {
                        if std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
                            eprintln!("x86 vCPU{index}: shutdown requested via port {port:#x}");
                        }
                        shared.halted.store(true, Ordering::Relaxed);
                        shared.stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                if shared.io_exit_port == Some(port) {
                    shared.halted.store(true, Ordering::Relaxed);
                    shared.stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Ok(VcpuExit::IoIn(port, data)) => {
                let pci_handled = match shared.pci.lock() {
                    Ok(mut pci) => pci.io_read(port, data),
                    Err(_) => {
                        set_smp_error(&shared, PciHost::lock_error().to_string());
                        break;
                    }
                };
                if pci_handled {
                    continue;
                }
                if (COM1_PORT..=COM1_PORT + 7).contains(&port) {
                    let offset = (port - COM1_PORT) as u8;
                    let asserted = match shared.uart.lock() {
                        Ok(mut uart) => {
                            for byte in data.iter_mut() {
                                *byte = uart.read(offset);
                            }
                            uart.irq_asserted()
                        }
                        Err(_) => {
                            set_smp_error(&shared, "UART lock poisoned".into());
                            break;
                        }
                    };
                    if shared.irqchip && asserted {
                        if let Err(error) = pulse_uart_irq(&shared.vm) {
                            set_smp_error(&shared, error.to_string());
                            break;
                        }
                    }
                } else if shared
                    .fw_cfg
                    .lock()
                    .map(|mut fw_cfg| fw_cfg.read(port, data))
                    .unwrap_or(false)
                {
                    // handled by fw_cfg
                } else if !cmos_read(&shared.cmos, port, data)
                    && !smp_pm_read(&shared.acpi_enabled, shared.pm_start, port, data)
                {
                    data.fill(0);
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                if let Err(error) = smp_mmio_read(&shared.pci, &shared.bus, addr, data) {
                    set_smp_error(&shared, error.to_string());
                    break;
                }
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                if let Err(error) = smp_mmio_write(&shared.pci, &shared.bus, addr, data) {
                    set_smp_error(&shared, error.to_string());
                    break;
                }
            }
            Ok(VcpuExit::Hlt) => {
                if !shared.irqchip {
                    shared.halted.store(true, Ordering::Relaxed);
                    shared.stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Ok(VcpuExit::Shutdown) => {
                shared.halted.store(true, Ordering::Relaxed);
                set_smp_error(&shared, "x86 vCPU shutdown (triple fault?)".into());
                break;
            }
            Ok(VcpuExit::FailEntry(reason, cpu)) => {
                set_smp_error(
                    &shared,
                    format!("x86 vCPU entry failed: reason={reason:#x} cpu={cpu}"),
                );
                break;
            }
            Ok(VcpuExit::Intr) => {
                if shared.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            Ok(other) => {
                set_smp_error(&shared, format!("unhandled x86 KVM exit: {other:?}"));
                break;
            }
            Err(error) => {
                if shared.stop.load(Ordering::Relaxed) {
                    break;
                }
                // KVM_RUN on a vCPU still in wait-for-SIPI (or one that got a
                // host signal) can return EAGAIN/EINTR; both mean "retry".
                if matches!(error.errno(), libc::EAGAIN | libc::EINTR) {
                    if shared.rx.take_pending() {
                        if let Err(error) = smp_poll_rx(&shared) {
                            set_smp_error(&shared, error.to_string());
                            break;
                        }
                    }
                    std::thread::yield_now();
                    continue;
                }
                set_smp_error(&shared, kvm_err("KVM_RUN", error).to_string());
                break;
            }
        }
    }
    vcpu
}

fn real_mode_segment(seg_type: u8) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit: 0xffff,
        selector: 0,
        type_: seg_type,
        present: 1,
        dpl: 0,
        db: 0,
        s: 1,
        l: 0,
        g: 0,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

fn protected_mode_segment(selector: u16, seg_type: u8) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector,
        type_: seg_type,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

fn long_mode_segment(selector: u16, seg_type: u8, code: bool) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector,
        type_: seg_type,
        present: 1,
        dpl: 0,
        db: if code { 0 } else { 1 },
        s: 1,
        l: if code { 1 } else { 0 },
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

/// Encode a flat GDT descriptor (base 0, 4 KiB granularity).
fn gdt_entry(access: u8, flags: u8, limit: u32) -> u64 {
    let limit_low = (limit & 0xffff) as u64;
    let access = (access as u64) << 40;
    let limit_flags = (((limit >> 16) & 0xf) as u64) << 48;
    let flags = (flags as u64) << 52;
    limit_low | access | limit_flags | flags
}

fn mmio_size(len: usize) -> Option<MemAccessSize> {
    match len {
        1 => Some(MemAccessSize::U8),
        2 => Some(MemAccessSize::U16),
        4 => Some(MemAccessSize::U32),
        8 => Some(MemAccessSize::U64),
        _ => None,
    }
}

/// A KVM x86 vCPU.
pub struct KvmCpu {
    id: UnitId,
    /// VM shared by every vCPU.
    vm: Arc<VmFd>,
    /// vCPU 0 is the BSP; secondaries start in the KVM wait-for-SIPI state.
    vcpus: Vec<VcpuFd>,
    /// Guest RAM registered with the VM.
    mem: Arc<GuestMemory>,
    /// Firmware flash image mapped just below 4 GiB (KVM slot 1), if any.
    firmware_mem: Option<GuestMemory>,
    entry: u64,
    stack: u64,
    halted: bool,
    /// The guest reset the machine instead of powering off.
    reset_requested: bool,
    /// Run `exec` for its budget instead of until the guest halts.
    ///
    /// Set by a bzImage boot, whose guest has no natural halt and would
    /// otherwise block the manifest scheduler forever.
    budgeted_exec: bool,
    /// Scheduler time accumulated towards the next uninterrupted run slice.
    budget_debt_ns: u64,
    /// 16550-compatible COM1 model shared by all vCPUs.
    uart: Arc<Mutex<Serial8250>>,
    /// CMOS/RTC index and data registers (ports 0x70/0x71).
    cmos: Arc<Mutex<Cmos>>,
    /// QEMU fw_cfg items (firmware boots only).
    fw_cfg: Arc<Mutex<FwCfg>>,
    /// Bytes already mirrored to stdout by the console mode.
    console_written: usize,
    /// Drops terminal resize requests emitted by firmware from the mirror.
    console_filter: ConsoleFilter,
    max_exits: u64,
    /// Host stdin feeds the COM1 receive path (firmware console).
    serial_input: bool,
    /// Debug: count I/O port accesses when RHETSIM_X86_DEBUG is set.
    debug_io: bool,
    debug_ports: Mutex<std::collections::HashMap<u16, u64>>,
    /// Mirror COM1 bytes to stdout while the guest runs (CLI manifest mode).
    console: bool,
    /// Initial execution mode used by `reset`.
    mode: CpuMode,
    /// Optional device bus for MMIO exits.
    bus: Option<Arc<MemBus>>,
    /// PCI host bridge and virtio-pci devices.
    pci: Arc<Mutex<PciHost>>,
    /// Shared IOVA map when a virtio-iommu function is attached.
    iommu_map: Option<Arc<IovaMap>>,
    /// Route subsequently attached virtio devices through the IOMMU.
    iommu_wraps_virtio: bool,
    /// First bus covered by the VIOT PCI range (the IOMMU bus plus one).
    viot_start_bus: u8,
    /// FIFO for host keyboard input to the inner SoC UART.
    riscv_inner_uart_input: Option<PathBuf>,
    /// Bare-metal firmware for the inner SoC endpoint.
    riscv_soc_firmware: Option<Arc<Vec<u8>>>,
    /// Execution gate of the attached inner SoC (F1.12).
    riscv_soc_gate: Option<Arc<DpuRunGate>>,
    /// Optional virtio-net backend for the SoC's SR-IOV VFs.
    riscv_soc_vf_net: Option<NetBackendKind>,
    /// Function-reset routing for the inner SoC endpoint.
    riscv_soc_flr_sink: Option<Arc<dyn FunctionResetSink>>,
    /// Optional E2 timeline; forwarded to the inner SoC for time bridging.
    timeline: Option<TimelineHandle>,
    /// Host-side RX kick state for socket/TAP net backends.
    rx: Arc<RxKickerState>,
    /// In-kernel irqchip (PIC/IOAPIC/LAPIC) is available.
    irqchip: bool,
    /// In-kernel PIT is available.
    pit: bool,
    /// Treat an I/O write to this port as a guest exit (debug-exit device).
    io_exit_port: Option<u16>,
    /// Return from `run` when the guest writes this port, without halting.
    stop_io_port: Option<u16>,
    /// ACPI SMI_CMD enable state (SCI_EN).
    acpi_enabled: Arc<AtomicBool>,
    /// Reference point for the ACPI PM timer.
    pm_start: Instant,
}

/// Host-side RX kick state shared with socket/TAP readers.
struct RxKickerState {
    pending: AtomicBool,
    tids: Mutex<Vec<libc::pthread_t>>,
}

impl RxKickerState {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            tids: Mutex::new(Vec::new()),
        }
    }

    fn register(self: &Arc<Self>) -> RxKickGuard {
        // SAFETY: pthread_self has no preconditions.
        let tid = unsafe { libc::pthread_self() };
        if let Ok(mut tids) = self.tids.lock() {
            tids.push(tid);
        }
        RxKickGuard {
            state: Arc::clone(self),
            tid,
        }
    }

    fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::SeqCst)
    }
}

impl RxKicker for RxKickerState {
    fn kick(&self) {
        self.pending.store(true, Ordering::SeqCst);
        if let Ok(tids) = self.tids.lock() {
            for &tid in tids.iter() {
                if tid != 0 {
                    // SAFETY: tid was registered by a live vCPU thread. The
                    // SIGUSR1 handler is a no-op; KVM_RUN returns EINTR.
                    unsafe { libc::pthread_kill(tid, libc::SIGUSR1) };
                }
            }
        }
    }
}

struct RxKickGuard {
    state: Arc<RxKickerState>,
    tid: libc::pthread_t,
}

impl Drop for RxKickGuard {
    fn drop(&mut self) {
        if let Ok(mut tids) = self.state.tids.lock() {
            if let Some(position) = tids.iter().position(|&tid| tid == self.tid) {
                tids.swap_remove(position);
            }
        }
    }
}

/// MSI-X message injection through `KVM_SIGNAL_MSI`.
struct KvmMsiSender {
    vm: Arc<VmFd>,
}

impl MsiSender for KvmMsiSender {
    fn send_msi(&self, desc: &MsiDesc) -> OmniResult<()> {
        let msi = kvm_msi {
            address_lo: desc.addr as u32,
            address_hi: (desc.addr >> 32) as u32,
            data: desc.data,
            flags: 0,
            devid: 0,
            pad: [0; 12],
        };
        let _ret = self
            .vm
            .signal_msi(msi)
            .map_err(|e| kvm_err("signal MSI-X", e))?;
        Ok(())
    }

    fn set_irq_line(&self, gsi: u32, level: bool) -> OmniResult<()> {
        self.vm
            .set_irq_line(gsi, level)
            .map_err(|e| kvm_err("set IRQ line", e))
    }
}

impl KvmCpu {
    /// Whether `/dev/kvm` can be opened on this host.
    pub fn available() -> bool {
        Kvm::new().is_ok()
    }

    fn bsp(&self) -> &VcpuFd {
        &self.vcpus[0]
    }

    /// Record and (first few times) log an I/O port access for debugging.
    fn note_io(&self, port: u16, out: bool) {
        if !self.debug_io {
            return;
        }
        let Ok(mut ports) = self.debug_ports.lock() else {
            return;
        };
        let count = ports.entry(port).or_insert(0);
        if *count < 3 {
            eprintln!("x86 io {} port={port:#x}", if out { "out" } else { "in" });
        }
        *count += 1;
    }

    fn dump_io_ports(&self) {
        if !self.debug_io {
            return;
        }
        let Ok(ports) = self.debug_ports.lock() else {
            return;
        };
        let mut ports: Vec<_> = ports.iter().collect();
        ports.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (port, count) in ports.into_iter().take(12) {
            eprintln!("x86 io port {port:#x}: {count}");
        }
    }

    fn uart(&self) -> OmniResult<std::sync::MutexGuard<'_, Serial8250>> {
        self.uart
            .lock()
            .map_err(|_| OmniError::Internal("UART lock poisoned".into()))
    }

    /// Create a vCPU with `memory_size` bytes of guest RAM at physical 0,
    /// starting in 16-bit real mode.
    pub fn new(id: &str, memory_size: usize) -> OmniResult<Self> {
        Self::new_inner(id, memory_size, CpuMode::Real16, false, 1)
    }

    /// Create a vCPU with an explicit initial execution mode.
    pub fn new_with_mode(id: &str, memory_size: usize, mode: CpuMode) -> OmniResult<Self> {
        Self::new_inner(id, memory_size, mode, false, 1)
    }

    /// Create a vCPU with an in-kernel irqchip (PIC/IOAPIC/LAPIC).
    ///
    /// Note that with an in-kernel irqchip a guest `hlt` parks in the kernel
    /// until an interrupt arrives instead of returning `KVM_EXIT_HLT`; guests
    /// should terminate through [`set_io_exit_port`](Self::set_io_exit_port)
    /// or a similar side effect.
    pub fn new_with_irqchip(id: &str, memory_size: usize, mode: CpuMode) -> OmniResult<Self> {
        Self::new_inner(id, memory_size, mode, true, 1)
    }

    /// Create an SMP VM with `vcpu_count` vCPUs and an in-kernel irqchip.
    ///
    /// Only the BSP (vCPU 0) is configured for the boot protocol; secondaries
    /// stay in KVM's wait-for-SIPI state until the guest sends INIT/SIPI.
    pub fn new_with_irqchip_smp(
        id: &str,
        memory_size: usize,
        mode: CpuMode,
        vcpu_count: usize,
    ) -> OmniResult<Self> {
        Self::new_inner(id, memory_size, mode, true, vcpu_count)
    }

    /// Create a VM that starts at the architectural x86 reset vector with a
    /// firmware image (for example `OVMF.fd`) mapped just below 4 GiB.
    pub fn new_with_irqchip_firmware(
        id: &str,
        memory_size: usize,
        vcpu_count: usize,
        firmware: &[u8],
    ) -> OmniResult<Self> {
        let mut cpu = Self::new_inner(id, memory_size, CpuMode::Real16, true, vcpu_count)?;
        cpu.load_firmware(firmware)?;
        cpu.enable_fw_cfg(vcpu_count, None)?;
        Ok(cpu)
    }

    /// Publish the ACPI tables through the QEMU fw_cfg interface.
    ///
    /// OVMF downloads `etc/table-loader` and `etc/acpi/tables`, patches the
    /// relative pointers/checksums and installs the tables, giving Linux the
    /// FADT/DSDT/MADT/MCFG that describe poweroff, reset, SMP and PCIe.
    pub fn enable_fw_cfg(
        &mut self,
        cpu_count: usize,
        viot_iommu_bdf: Option<u16>,
    ) -> OmniResult<()> {
        let acpi = crate::acpi::firmware_acpi(cpu_count, viot_iommu_bdf)?;
        let mut fw_cfg = self
            .fw_cfg
            .lock()
            .map_err(|_| OmniError::Internal("fw_cfg lock poisoned".into()))?;
        *fw_cfg = FwCfg::new();
        fw_cfg.add_file("etc/acpi/tables", acpi.tables);
        fw_cfg.add_file("etc/table-loader", acpi.loader);
        Ok(())
    }

    fn new_inner(
        id: &str,
        memory_size: usize,
        mode: CpuMode,
        with_irqchip: bool,
        vcpu_count: usize,
    ) -> OmniResult<Self> {
        if vcpu_count == 0 || vcpu_count > 256 {
            return Err(OmniError::InvalidConfig(format!(
                "invalid vCPU count {vcpu_count}"
            )));
        }
        let kvm = Kvm::new().map_err(|e| kvm_err("open /dev/kvm", e))?;
        let vm = kvm.create_vm().map_err(|e| kvm_err("create VM", e))?;
        if kvm.check_extension(Cap::SetTssAddr) {
            vm.set_tss_address(TSS_ADDR)
                .map_err(|e| kvm_err("set TSS address", e))?;
        }
        if kvm.check_extension(Cap::SetIdentityMapAddr) {
            vm.set_identity_map_address(IDENTITY_MAP_ADDR)
                .map_err(|e| kvm_err("set identity-map address", e))?;
        }

        let mem = GuestMemory::new(memory_size)?;
        let region = kvm_userspace_memory_region {
            slot: 0,
            guest_phys_addr: 0,
            memory_size: mem.size() as u64,
            userspace_addr: mem.as_ptr() as u64,
            flags: 0,
        };
        // SAFETY: `userspace_addr`/`memory_size` describe the live, page-aligned
        // buffer owned by `mem`, and slot 0 does not overlap another slot.
        unsafe { vm.set_user_memory_region(region) }
            .map_err(|e| kvm_err("register guest memory", e))?;

        // The in-kernel irqchip must exist before the first vCPU is created.
        // It is opt-in because it changes HLT semantics (the vCPU parks in the
        // kernel waiting for an interrupt instead of exiting to userspace).
        let irqchip = if with_irqchip {
            if !kvm.check_extension(Cap::Irqchip) {
                return Err(OmniError::NotSupported("x86 in-kernel irqchip"));
            }
            vm.create_irq_chip()
                .map_err(|e| kvm_err("create irqchip", e))?;
            true
        } else {
            false
        };

        let pit = if irqchip && kvm.check_extension(Cap::Pit2) {
            // The speaker stub makes KVM emulate port 0x61 in sync with PIT
            // channel 2. Linux's TSC calibration polls 0x61 for the channel-2
            // output; without this it spins forever before bringing up APs.
            vm.create_pit2(kvm_pit_config {
                flags: KVM_PIT_SPEAKER_DUMMY,
                pad: [0; 15],
            })
            .is_ok()
        } else {
            false
        };

        let cpuid = kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(|e| kvm_err("get supported CPUID", e))?;
        let mut vcpus = Vec::with_capacity(vcpu_count);
        for index in 0..vcpu_count {
            let vcpu = vm
                .create_vcpu(index as u64)
                .map_err(|e| kvm_err("create vCPU", e))?;
            vcpu.set_cpuid2(&cpuid)
                .map_err(|e| kvm_err("set CPUID", e))?;
            vcpus.push(vcpu);
        }

        let mut cpu = Self {
            id: UnitId::new(id),
            vm: Arc::new(vm),
            vcpus,
            mem: Arc::new(mem),
            firmware_mem: None,
            entry: DEFAULT_ENTRY,
            stack: DEFAULT_STACK,
            halted: false,
            reset_requested: false,
            budgeted_exec: false,
            budget_debt_ns: 0,
            uart: Arc::new(Mutex::new(Serial8250::new())),
            cmos: Arc::new(Mutex::new(Cmos::new(memory_size))),
            fw_cfg: Arc::new(Mutex::new(FwCfg::new())),
            console_written: 0,
            console_filter: ConsoleFilter::new(),
            max_exits: MAX_EXITS,
            serial_input: false,
            debug_io: std::env::var_os("RHETSIM_X86_DEBUG").is_some(),
            debug_ports: Mutex::new(std::collections::HashMap::new()),
            console: false,
            mode,
            bus: None,
            pci: Arc::new(Mutex::new(PciHost::new())),
            iommu_map: None,
            iommu_wraps_virtio: false,
            viot_start_bus: 0,
            riscv_inner_uart_input: None,
            riscv_soc_firmware: None,
            riscv_soc_gate: None,
            riscv_soc_vf_net: None,
            riscv_soc_flr_sink: None,
            timeline: None,
            rx: Arc::new(RxKickerState::new()),
            irqchip,
            pit,
            io_exit_port: None,
            stop_io_port: None,
            acpi_enabled: Arc::new(AtomicBool::new(false)),
            pm_start: Instant::now(),
        };
        cpu.reset_hart()?;
        Ok(cpu)
    }

    /// Load bytes into guest physical memory.
    pub fn load(&mut self, addr: u64, data: &[u8]) -> OmniResult<()> {
        self.mem.write(addr, data)
    }

    /// Map `firmware` as a writable flash region ending at 4 GiB and reset the
    /// BSP to the architectural reset vector.
    ///
    /// Slot 1 backs the image, so OVMF can execute from the high flash window
    /// and persist its variable store; DRAM remains slot 0.
    pub fn load_firmware(&mut self, firmware: &[u8]) -> OmniResult<()> {
        if firmware.is_empty() {
            return Err(OmniError::InvalidConfig("firmware image is empty".into()));
        }
        if self.firmware_mem.is_some() {
            return Err(OmniError::InvalidConfig(
                "firmware is already loaded".into(),
            ));
        }
        if firmware.len() > FIRMWARE_MAX_SIZE {
            return Err(OmniError::InvalidConfig(format!(
                "firmware image is {} bytes; the reset-vector window holds at most {FIRMWARE_MAX_SIZE}",
                firmware.len()
            )));
        }
        let size = firmware.len().max(PAGE_SIZE).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let base = FIRMWARE_TOP - size as u64;
        let mem = GuestMemory::new(size)?;
        mem.write(0, firmware)?;
        let region = kvm_userspace_memory_region {
            slot: 1,
            guest_phys_addr: base,
            memory_size: size as u64,
            userspace_addr: mem.as_ptr() as u64,
            flags: 0,
        };
        // SAFETY: the region describes the live, page-aligned firmware buffer
        // owned by `mem`, and slot 1 does not overlap DRAM slot 0.
        unsafe { self.vm.set_user_memory_region(region) }
            .map_err(|e| kvm_err("register firmware memory", e))?;
        self.firmware_mem = Some(mem);
        self.reset_hart()
    }

    /// Read bytes from guest physical memory (tests/debugging).
    pub fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        self.mem.read(addr, len)
    }

    /// Set the real-mode entry and stack pointers and reset the vCPU to them.
    pub fn set_entry(&mut self, entry: u64, stack: u64) -> OmniResult<()> {
        self.entry = entry;
        self.stack = stack;
        self.reset_hart()
    }

    /// Change the initial execution mode and reset the vCPU.
    pub fn set_mode(&mut self, mode: CpuMode) -> OmniResult<()> {
        self.mode = mode;
        self.reset_hart()
    }

    /// Attach the MemBus used to service MMIO exits.
    pub fn set_bus(&mut self, bus: Arc<MemBus>) {
        self.bus = Some(bus);
    }

    /// Attach a virtio-blk device backed by a raw disk image in host memory.
    pub fn add_virtio_blk(&mut self, disk: Vec<u8>) -> OmniResult<()> {
        self.attach_virtio_blk(VirtioBlk::new(disk))
    }

    /// Attach a virtio-blk device backed by a raw image file (persistent writes).
    pub fn add_virtio_blk_file(&mut self, path: &Path) -> OmniResult<()> {
        self.attach_virtio_blk(VirtioBlk::from_path(path)?)
    }

    fn attach_virtio_blk(&mut self, blk: VirtioBlk) -> OmniResult<()> {
        self.attach_virtio(Box::new(blk))
    }

    /// Attach a virtio-console device wired to host stdin/stdout.
    pub fn add_virtio_console(&mut self) -> OmniResult<()> {
        install_stop_signal();
        self.attach_virtio(Box::new(VirtioConsole::with_stdin(self.rx.clone())))
    }

    /// Attach a virtio-console over a caller-owned stdin queue.
    ///
    /// A reboot loop keeps one [`ConsoleInput`] (and its stdin reader) across
    /// VMs and only replaces the vCPU kicker.
    pub fn add_virtio_console_with_input(&mut self, input: Arc<ConsoleInput>) -> OmniResult<()> {
        install_stop_signal();
        input.set_kicker(self.rx.clone());
        self.attach_virtio(Box::new(VirtioConsole::with_shared_stdin(input)))
    }

    /// Attach a virtio-rng device backed by the host's `/dev/urandom`.
    pub fn add_virtio_rng(&mut self) -> OmniResult<()> {
        self.attach_virtio(Box::new(VirtioRng::new()?))
    }

    /// Attach a virtio-iommu PCI function and return its BDF (segment 0).
    ///
    /// Must be called before `BzImage::load` so ACPI can build the VIOT table
    /// and the rest of the PCI devices are associated with it.
    pub fn add_virtio_iommu(&mut self) -> OmniResult<u16> {
        let mem: Arc<dyn GuestMem> = self.mem.clone();
        let msi: Arc<dyn MsiSender> = Arc::new(KvmMsiSender {
            vm: Arc::clone(&self.vm),
        });
        let map = Arc::new(IovaMap::new());
        let mut bus = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        let bdf = bus.next_bdf().ok_or_else(|| {
            OmniError::InvalidConfig("no free PCIe root port for virtio-iommu".into())
        })?;
        let mut device =
            VirtioPci::new(bdf, Box::new(VirtioIommu::new(Arc::clone(&map))), mem, msi);
        device.set_interrupt_line(ROOT_PORT_GSI_BASE.wrapping_add(bdf.0 - 1));
        bus.add_device(Box::new(device))?;
        self.iommu_map = Some(map);
        self.viot_start_bus = bdf.0.wrapping_add(1);
        Ok((u16::from(bdf.0) << 8) | (u16::from(bdf.1) << 3) | u16::from(bdf.2))
    }

    /// Attach a virtio-iommu and route subsequently attached virtio devices
    /// through it.
    ///
    /// Boot disks must be attached first: firmware such as OVMF does not drive
    /// the IOMMU, so they stay outside the VIOT range. The next virtio
    /// function gets the first bus covered by the VIOT table.
    pub fn add_virtio_iommu_for_virtio(&mut self) -> OmniResult<u16> {
        let bdf = self.add_virtio_iommu()?;
        self.iommu_wraps_virtio = true;
        Ok(bdf)
    }

    /// Route host keyboard input from `path` (a FIFO) to the inner UART.
    ///
    /// Only used in the OpenSBI/Linux inner mode; the path is opened when the
    /// endpoint is attached.
    pub fn set_riscv_inner_uart_input(&mut self, path: Option<PathBuf>) {
        self.riscv_inner_uart_input = path;
    }

    /// Set the bare-metal firmware for the inner SoC endpoint.
    pub fn set_riscv_soc_firmware(&mut self, firmware: Option<Arc<Vec<u8>>>) {
        self.riscv_soc_firmware = firmware;
    }

    /// Select the virtio-net backend for the SoC's SR-IOV VFs.
    ///
    /// `None` (the default) keeps the generic config-space-only VF
    /// personality; `Some(kind)` makes every VF a modern virtio-net
    /// function that the in-tree virtio-pci/virtio-net drivers bind to.
    pub fn set_riscv_soc_vf_net(&mut self, kind: Option<NetBackendKind>) {
        self.riscv_soc_vf_net = kind;
    }

    /// Route function-level resets (FLR) of the inner SoC endpoint.
    pub fn set_riscv_soc_flr_sink(&mut self, sink: Option<Arc<dyn FunctionResetSink>>) {
        self.riscv_soc_flr_sink = sink;
    }

    /// Attach the heterogeneous PCIe endpoint with its four-hart RISC-V SoC.
    ///
    /// The device gets the guest-memory view so its DMA engine can copy
    /// between whitelisted guest pages and inner DRAM.
    pub fn add_riscv_soc(&mut self) -> OmniResult<()> {
        self.attach_riscv_soc(None, None, false, false)
    }

    /// Attach the endpoint in OpenSBI/Linux mode.
    ///
    /// The bundle is loaded into the inner 64 MiB DRAM before the four inner
    /// harts start; the inner UART is mirrored to `inner_uart_log` (stdout
    /// when the path is `None`).
    /// Attach the E2 timeline. Inner-SoC bridge samples are recorded when the
    /// SoC endpoint is created after this call.
    pub fn set_timeline(&mut self, timeline: TimelineHandle) {
        self.timeline = Some(timeline);
    }

    pub fn add_riscv_soc_with_inner_os(
        &mut self,
        inner_os: Arc<InnerOsBundle>,
        inner_uart_log: Option<PathBuf>,
    ) -> OmniResult<()> {
        self.attach_riscv_soc(Some(inner_os), inner_uart_log, false, false)
    }

    /// Attach the endpoint with a virtio-blk function backed by endpoint SRAM.
    pub fn add_riscv_soc_with_virtio_blk(&mut self) -> OmniResult<()> {
        self.attach_riscv_soc(None, None, true, false)
    }

    /// Attach the OpenSBI/Linux endpoint plus its virtio-blk function.
    pub fn add_riscv_soc_with_inner_os_and_virtio_blk(
        &mut self,
        inner_os: Arc<InnerOsBundle>,
        inner_uart_log: Option<PathBuf>,
    ) -> OmniResult<()> {
        self.attach_riscv_soc(Some(inner_os), inner_uart_log, true, false)
    }

    /// Attach the OpenSBI/Linux endpoint with the M5-D inner virtio service.
    pub fn add_riscv_soc_with_inner_os_and_virtio_inner(
        &mut self,
        inner_os: Arc<InnerOsBundle>,
        inner_uart_log: Option<PathBuf>,
    ) -> OmniResult<()> {
        self.attach_riscv_soc(Some(inner_os), inner_uart_log, true, true)
    }

    fn attach_riscv_soc(
        &mut self,
        inner_os: Option<Arc<InnerOsBundle>>,
        inner_uart_log: Option<PathBuf>,
        virtio_blk: bool,
        virtio_inner: bool,
    ) -> OmniResult<()> {
        if virtio_inner && (!virtio_blk || inner_os.is_none()) {
            return Err(OmniError::InvalidConfig(
                "inner virtio service requires virtio-blk and an inner OS bundle".into(),
            ));
        }
        let mem: Arc<dyn GuestMem> = self.mem.clone();
        let guest_size = self.mem.size() as u64;
        let iommu_map = self.iommu_map.clone();
        let endpoint_mem: Arc<dyn GuestMem> = match &iommu_map {
            Some(map) => Arc::new(IovaGuestMem::new(Arc::clone(&mem), Arc::clone(map))),
            None => Arc::clone(&mem),
        };
        let msi: Arc<dyn MsiSender> = Arc::new(KvmMsiSender {
            vm: Arc::clone(&self.vm),
        });
        let vf_net = self.riscv_soc_vf_net.clone().map(|kind| {
            if kind.needs_kick() {
                install_stop_signal();
            }
            let kicker = Arc::clone(&self.rx) as Arc<dyn RxKicker>;
            VfNetConfig::new(kind, kicker)
        });
        let mut bus = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        let bdf = bus.next_bdf().ok_or_else(|| {
            OmniError::InvalidConfig("no free PCIe root port for the RISC-V SoC".into())
        })?;
        let mut soc = RiscvSocDevice::new_with_options(
            bdf,
            Arc::clone(&msi),
            RiscvSocOptions {
                guest_mem: Some(Arc::clone(&mem)),
                guest_size,
                firmware: self.riscv_soc_firmware.clone(),
                inner_os,
                inner_uart_log,
                inner_uart_input: self.riscv_inner_uart_input.clone(),
                inner_virtio: virtio_inner,
                sriov_vfs: 1,
                vf_net,
                run_gate: None,
                flr_sink: self.riscv_soc_flr_sink.clone(),
            },
        )?;
        self.riscv_soc_gate = Some(soc.run_gate());
        soc.attach_timeline(self.timeline.clone());
        let sram = soc.virtio_sram();
        let service = if virtio_inner {
            soc.virtio_service()
        } else {
            None
        };
        if virtio_blk {
            soc.set_multifunction();
        }
        bus.add_device(Box::new(soc))?;
        if virtio_blk {
            let fallback = VirtioBlk::with_device(Box::new(SramDisk::new(Arc::clone(&sram))));
            let backend: Box<dyn VirtioBackend> = if virtio_inner {
                let service = service.ok_or_else(|| {
                    OmniError::InvalidConfig("inner virtio service was not created".into())
                })?;
                Box::new(InnerVirtioBlk::new(service, fallback, iommu_map.clone()))
            } else {
                Box::new(fallback)
            };
            let backend: Box<dyn VirtioBackend> = if iommu_map.is_some() {
                Box::new(AccessPlatformBackend { inner: backend })
            } else {
                backend
            };
            let mut function = VirtioPci::new((bdf.0, 0, 1), backend, endpoint_mem, msi);
            function.set_multifunction();
            function.set_interrupt_line(ROOT_PORT_GSI_BASE.wrapping_add(bdf.0 - 1));
            bus.add_device(Box::new(function))?;
        }
        Ok(())
    }

    fn attach_virtio(&mut self, backend: Box<dyn VirtioBackend>) -> OmniResult<()> {
        let mut backend = backend;
        let msi: Arc<dyn MsiSender> = Arc::new(KvmMsiSender {
            vm: Arc::clone(&self.vm),
        });
        let mut bus = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        let bdf = bus.next_bdf().ok_or_else(|| {
            OmniError::InvalidConfig("no free PCIe root port for virtio endpoint".into())
        })?;
        let mem: Arc<dyn GuestMem> = if self.iommu_wraps_virtio {
            match &self.iommu_map {
                Some(map) => {
                    backend = Box::new(AccessPlatformBackend { inner: backend });
                    let endpoint = viot_endpoint(bdf, self.viot_start_bus);
                    Arc::new(IovaGuestMem::with_endpoint(
                        self.mem.clone(),
                        Arc::clone(map),
                        endpoint,
                    ))
                }
                None => self.mem.clone(),
            }
        } else {
            self.mem.clone()
        };
        let mut device = VirtioPci::new(bdf, backend, mem, msi);
        // A root port's function index maps 1:1 to its secondary bus; the
        // DSDT routes that function's INTA to ROOT_PORT_GSI_BASE + function.
        device.set_interrupt_line(ROOT_PORT_GSI_BASE.wrapping_add(bdf.0 - 1));
        bus.add_device(Box::new(device))?;
        Ok(())
    }

    /// Attach a virtio-net device whose backend drops all traffic.
    pub fn add_virtio_net(&mut self) -> OmniResult<()> {
        self.add_virtio_net_with_backend(NetBackendKind::Null)
    }

    /// Attach a virtio-net device with the selected packet backend.
    pub fn add_virtio_net_with_backend(&mut self, kind: NetBackendKind) -> OmniResult<()> {
        if kind.needs_kick() {
            install_stop_signal();
        }
        let kicker: Arc<dyn RxKicker> = self.rx.clone();
        let net = VirtioNet::with_kind([0x52, 0x54, 0x00, 0x12, 0x34, 0x56], kind, kicker)?;
        self.attach_virtio(Box::new(net))
    }

    /// Treat a write to `port` as a guest exit (a minimal debug-exit device).
    pub fn set_io_exit_port(&mut self, port: u16) {
        self.io_exit_port = Some(port);
    }

    /// Return from `run` when the guest writes `port`, without halting.
    ///
    /// This gives the caller a synchronization point to inject an interrupt
    /// while the vCPU is outside `KVM_RUN`, then call `run` again.
    pub fn set_stop_io_port(&mut self, port: u16) {
        self.stop_io_port = Some(port);
    }

    /// Whether the in-kernel PIT was created (requires an irqchip).
    pub fn pit_available(&self) -> bool {
        self.pit
    }

    /// Enable the local APIC through `IA32_APIC_BASE`.
    pub fn enable_lapic(&self) -> OmniResult<()> {
        if !self.irqchip {
            return Err(OmniError::NotSupported("x86 in-kernel irqchip"));
        }
        const IA32_APIC_BASE: u32 = 0x1b;
        // APIC base 0xFEE00000, global enable, BSP.
        const APIC_BASE_ENABLED: u64 = 0xfee0_0900;
        let msrs = Msrs::from_entries(&[kvm_msr_entry {
            index: IA32_APIC_BASE,
            reserved: 0,
            data: APIC_BASE_ENABLED,
        }])
        .map_err(|e| OmniError::Internal(format!("build APIC MSR list: {e}")))?;
        let written = self
            .bsp()
            .set_msrs(&msrs)
            .map_err(|e| kvm_err("set IA32_APIC_BASE", e))?;
        if written != 1 {
            return Err(OmniError::Internal(format!(
                "KVM wrote {written} of 1 APIC MSR entries"
            )));
        }

        // APICBASE.EN alone is not enough: the LAPIC's SVR software-enable bit
        // (register 0xf0) must be set as well. `kvm_lapic_state.regs` is indexed
        // by the APIC register offset.
        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.apic_base = APIC_BASE_ENABLED;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set APIC base", e))?;

        let mut lapic = self
            .bsp()
            .get_lapic()
            .map_err(|e| kvm_err("get LAPIC state", e))?;
        let svr_offset = 0xf0;
        for (i, byte) in 0x1ffu32.to_le_bytes().iter().enumerate() {
            lapic.regs[svr_offset + i] = *byte as i8;
        }
        self.bsp()
            .set_lapic(&lapic)
            .map_err(|e| kvm_err("set LAPIC state", e))?;
        Ok(())
    }

    /// Inject an interrupt vector through `KVM_SIGNAL_MSI` (LAPIC required).
    pub fn inject_interrupt(&self, vector: u8) -> OmniResult<()> {
        if !self.irqchip {
            return Err(OmniError::NotSupported("x86 in-kernel irqchip"));
        }
        let msi = kvm_msi {
            address_lo: 0xfee0_0000,
            address_hi: 0,
            data: vector as u32,
            flags: 0,
            devid: 0,
            pad: [0; 12],
        };
        let _ret = self
            .vm
            .signal_msi(msi)
            .map_err(|e| kvm_err("signal MSI", e))?;
        // A positive return means the MSI was posted to the LAPIC but not yet
        // injected (KVM asks the caller to retry); the next KVM_RUN delivers
        // it, so there is nothing else to do here.
        Ok(())
    }

    /// Assert or deassert a GSI on the in-kernel interrupt controller.
    pub fn set_irq_line(&self, gsi: u32, level: bool) -> OmniResult<()> {
        if !self.irqchip {
            return Err(OmniError::NotSupported("x86 in-kernel irqchip"));
        }
        self.vm
            .set_irq_line(gsi, level)
            .map_err(|e| kvm_err("set IRQ line", e))
    }

    /// Read a 32-bit LAPIC register by APIC register offset (debug helper).
    pub fn lapic_register(&self, offset: usize) -> OmniResult<u32> {
        if !self.irqchip {
            return Err(OmniError::NotSupported("x86 in-kernel irqchip"));
        }
        let lapic = self
            .bsp()
            .get_lapic()
            .map_err(|e| kvm_err("get LAPIC state", e))?;
        if offset + 4 > lapic.regs.len() {
            return Err(OmniError::InvalidConfig(format!(
                "LAPIC register offset {offset:#x} is out of range"
            )));
        }
        let mut bytes = [0u8; 4];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = lapic.regs[offset + i] as u8;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    /// Current guest RFLAGS (debug helper).
    pub fn rflags(&self) -> OmniResult<u64> {
        self.bsp()
            .get_regs()
            .map(|regs| regs.rflags)
            .map_err(|e| kvm_err("get general registers", e))
    }

    /// Current APIC base from the vCPU segment state (debug helper).
    pub fn apic_base(&self) -> OmniResult<u64> {
        self.bsp()
            .get_sregs()
            .map(|sregs| sregs.apic_base)
            .map_err(|e| kvm_err("get segment registers", e))
    }

    /// Reset the vCPU into its configured mode at `entry` with `stack`.
    fn reset_hart(&mut self) -> OmniResult<()> {
        self.halted = false;
        self.reset_requested = false;
        self.budgeted_exec = false;
        self.budget_debt_ns = 0;
        self.uart()?.reset();
        self.console_written = 0;
        self.console_filter = ConsoleFilter::new();
        self.acpi_enabled.store(false, Ordering::Relaxed);
        self.pm_start = Instant::now();
        if self.firmware_mem.is_some() {
            return self.reset_firmware();
        }
        match self.mode {
            CpuMode::Real16 => self.reset_real16(),
            CpuMode::Protected32 => self.reset_protected32(),
            CpuMode::Long64 => self.reset_long64(),
        }
    }

    /// Put the vCPU into the architectural x86 reset state.
    ///
    /// Firmware starts in real mode with CS:IP = f000:fff0 and the reset-time
    /// control-register values, not at a flat payload entry.
    fn reset_firmware(&mut self) -> OmniResult<()> {
        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.cs = kvm_segment {
            base: 0xffff_0000,
            limit: 0xffff,
            selector: 0xf000,
            type_: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        };
        sregs.ds = real_mode_segment(0x3);
        sregs.es = real_mode_segment(0x3);
        sregs.fs = real_mode_segment(0x3);
        sregs.gs = real_mode_segment(0x3);
        sregs.ss = real_mode_segment(0x3);
        sregs.cr0 = 0x6000_0010;
        sregs.cr3 = 0;
        sregs.cr4 = 0;
        sregs.efer = 0;
        sregs.cr8 = 0;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;

        let mut regs = self
            .bsp()
            .get_regs()
            .map_err(|e| kvm_err("get general registers", e))?;
        regs.rax = 0;
        regs.rbx = 0;
        regs.rcx = 0;
        regs.rdx = 0;
        regs.rsi = 0;
        regs.rdi = 0;
        regs.rbp = 0;
        regs.rsp = 0;
        regs.r8 = 0;
        regs.r9 = 0;
        regs.r10 = 0;
        regs.r11 = 0;
        regs.r12 = 0;
        regs.r13 = 0;
        regs.r14 = 0;
        regs.r15 = 0;
        regs.rip = 0xfff0;
        regs.rflags = 0x2;
        self.bsp()
            .set_regs(&regs)
            .map_err(|e| kvm_err("set general registers", e))
    }

    /// Put the vCPU into 16-bit real mode at `entry` with `stack`.
    fn reset_real16(&mut self) -> OmniResult<()> {
        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.cs = real_mode_segment(0xb);
        sregs.ds = real_mode_segment(0x3);
        sregs.es = real_mode_segment(0x3);
        sregs.fs = real_mode_segment(0x3);
        sregs.gs = real_mode_segment(0x3);
        sregs.ss = real_mode_segment(0x3);
        sregs.cr0 &= !1; // clear CR0.PE
        sregs.cr0 &= !(1 << 31); // clear CR0.PG
        sregs.cr4 = 0;
        sregs.efer = 0;
        sregs.cr3 = 0;
        sregs.cr8 = 0;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;
        self.set_flat_regs()
    }

    /// Put the vCPU into 32-bit protected mode with flat segments.
    fn reset_protected32(&mut self) -> OmniResult<()> {
        // GDT: null, 32-bit code (selector 0x08), 32-bit data (selector 0x10).
        let mut gdt = [0u8; 24];
        gdt[8..16].copy_from_slice(&gdt_entry(0x9b, 0xc, 0x000f_ffff).to_le_bytes());
        gdt[16..24].copy_from_slice(&gdt_entry(0x93, 0xc, 0x000f_ffff).to_le_bytes());
        self.mem.write(GDT_ADDR, &gdt)?;

        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.cs = protected_mode_segment(0x8, 0xb);
        sregs.ds = protected_mode_segment(0x10, 0x3);
        sregs.es = protected_mode_segment(0x10, 0x3);
        sregs.fs = protected_mode_segment(0x10, 0x3);
        sregs.gs = protected_mode_segment(0x10, 0x3);
        sregs.ss = protected_mode_segment(0x10, 0x3);
        sregs.gdt.base = GDT_ADDR;
        sregs.gdt.limit = 0x17;
        sregs.cr0 |= 1; // set CR0.PE
        sregs.cr0 &= !(1 << 31); // clear CR0.PG
        sregs.cr4 = 0;
        sregs.efer = 0;
        sregs.cr3 = 0;
        sregs.cr8 = 0;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;
        self.set_flat_regs()
    }

    /// Put the vCPU into 64-bit long mode with an identity-mapped first GiB.
    fn reset_long64(&mut self) -> OmniResult<()> {
        let memory_size = self.mem.size() as u64;
        if memory_size > (1 << 30) {
            return Err(OmniError::InvalidConfig(
                "x86 long mode currently identity-maps at most 1 GiB".into(),
            ));
        }
        let table_base = long_mode_reserved_start(self.mem.size());
        if table_base < 4 * PAGE_SIZE as u64 {
            return Err(OmniError::InvalidConfig(format!(
                "guest memory ({memory_size} bytes) is too small for long-mode page tables"
            )));
        }
        let pdpt = table_base + PAGE_SIZE as u64;
        let pd = table_base + 2 * PAGE_SIZE as u64;

        let mut tables = vec![0u8; LONG_MODE_PAGE_TABLES_SIZE as usize];
        let put = |tables: &mut [u8], offset: usize, value: u64| {
            tables[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        };
        // PML4[0] -> PDPT; PDPT[0] -> PD; PD[i] -> i * 2 MiB (2 MiB pages).
        put(&mut tables, 0, pdpt | 0x3);
        put(&mut tables, PAGE_SIZE, pd | 0x3);
        for i in 0..512usize {
            put(
                &mut tables,
                2 * PAGE_SIZE + i * 8,
                (i as u64 * 0x20_0000) | 0x83,
            );
        }
        self.mem.write(table_base, &tables)?;

        // GDT: null, 64-bit code (selector 0x08), 32-bit data (selector 0x10).
        let mut gdt = [0u8; 24];
        gdt[8..16].copy_from_slice(&gdt_entry(0x9b, 0xa, 0x000f_ffff).to_le_bytes());
        gdt[16..24].copy_from_slice(&gdt_entry(0x93, 0xc, 0x000f_ffff).to_le_bytes());
        self.mem.write(GDT_ADDR, &gdt)?;

        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.cs = long_mode_segment(0x8, 0xb, true);
        sregs.ds = long_mode_segment(0x10, 0x3, false);
        sregs.es = long_mode_segment(0x10, 0x3, false);
        sregs.fs = long_mode_segment(0x10, 0x3, false);
        sregs.gs = long_mode_segment(0x10, 0x3, false);
        sregs.ss = long_mode_segment(0x10, 0x3, false);
        sregs.gdt.base = GDT_ADDR;
        sregs.gdt.limit = 0x17;
        sregs.cr3 = table_base;
        sregs.cr4 = 0x20; // CR4.PAE
        sregs.cr0 |= 1; // set CR0.PE
        sregs.cr0 |= 1 << 31; // set CR0.PG
        sregs.efer = 0x100 | 0x400; // EFER.LME | EFER.LMA
        sregs.cr8 = 0;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;
        self.set_flat_regs()
    }

    fn set_flat_regs(&mut self) -> OmniResult<()> {
        let mut regs = self
            .bsp()
            .get_regs()
            .map_err(|e| kvm_err("get general registers", e))?;
        regs.rip = self.entry;
        regs.rsp = self.stack;
        regs.rflags = 0x2;
        self.bsp()
            .set_regs(&regs)
            .map_err(|e| kvm_err("set general registers", e))?;
        Ok(())
    }

    /// Run until the guest halts (or an unsupported exit is encountered).
    ///
    /// Returns the number of KVM exits handled.
    pub fn run(&mut self) -> OmniResult<u64> {
        if self.halted {
            return Ok(0);
        }
        if self.vcpus.len() != 1 {
            return Err(OmniError::NotSupported(
                "use run_smp for a multi-vCPU x86 VM",
            ));
        }
        let _rx_guard = self.rx.register();
        let mut exits = 0u64;
        loop {
            exits += 1;
            if self.max_exits != 0 && exits > self.max_exits {
                self.dump_io_ports();
                if self.debug_io {
                    if let Ok(regs) = self.bsp().get_regs() {
                        eprintln!(
                            "x86 max-exits rip={:#x} rflags={:#x}",
                            regs.rip, regs.rflags
                        );
                        if let Some(fw) = self.firmware_mem.as_ref() {
                            let base = FIRMWARE_TOP - fw.size() as u64;
                            if regs.rip >= base && regs.rip < FIRMWARE_TOP {
                                if let Ok(bytes) = fw.read(regs.rip - base, 16) {
                                    eprintln!("x86 firmware bytes at rip: {bytes:02x?}");
                                }
                            }
                        }
                        let start = regs.rip.saturating_sub(16);
                        if let Ok(bytes) = self.mem.read(start, 48) {
                            eprintln!("x86 DRAM @ {start:#x}: {bytes:02x?}");
                        }
                        eprintln!("x86 rsp={:#x}", regs.rsp);
                        if let Ok(stack) = self.mem.read(regs.rsp, 48) {
                            eprintln!("x86 stack @ {:#x}: {stack:02x?}", regs.rsp);
                            let ret = u64::from_le_bytes(stack[..8].try_into().unwrap_or_default());
                            eprintln!("x86 return address: {ret:#x}");
                            let start = ret.saturating_sub(24);
                            if let Ok(code) = self.mem.read(start, 64) {
                                eprintln!("x86 caller @ {start:#x}: {code:02x?}");
                            }
                        }
                    }
                    if let Ok(sregs) = self.bsp().get_sregs() {
                        eprintln!(
                            "x86 max-exits cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x} cs={:#x} base={:#x} l={}",
                            sregs.cr0,
                            sregs.cr3,
                            sregs.cr4,
                            sregs.efer,
                            sregs.cs.selector,
                            sregs.cs.base,
                            sregs.cs.l
                        );
                    }
                }
                return Err(OmniError::Timeout(format!(
                    "x86 vCPU exceeded {} exits without halting",
                    self.max_exits
                )));
            }
            if self.rx.take_pending() {
                self.poll_virtio_rx()?;
            }
            let exit = match self.bsp().run() {
                Ok(exit) => exit,
                Err(error) if matches!(error.errno(), libc::EAGAIN | libc::EINTR) => {
                    if self.rx.take_pending() {
                        self.poll_virtio_rx()?;
                    }
                    continue;
                }
                Err(error) => return Err(kvm_err("KVM_RUN", error)),
            };
            match exit {
                VcpuExit::IoOut(port, data) => {
                    self.note_io(port, true);
                    let pci_handled = {
                        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
                        pci.io_write(port, data)
                    };
                    if pci_handled {
                        continue;
                    }
                    if (COM1_PORT..=COM1_PORT + 7).contains(&port) {
                        let offset = (port - COM1_PORT) as u8;
                        {
                            let mut uart = self.uart()?;
                            for &byte in data {
                                uart.write(offset, byte);
                            }
                        }
                        self.update_uart_irq()?;
                        self.flush_console();
                    } else if self
                        .fw_cfg
                        .lock()
                        .map(|mut fw_cfg| fw_cfg.write(port, data))
                        .unwrap_or(false)
                    {
                        // handled by fw_cfg
                    } else if port == 0x402 {
                        // QEMU debug console used by firmware DEBUG builds.
                        for &byte in data {
                            eprint!("{}", byte as char);
                        }
                    } else if cmos_write(&self.cmos, port, data) {
                        // handled by the CMOS model
                    } else {
                        let mut bytes = [0u8; 4];
                        let len = data.len().min(bytes.len());
                        bytes[..len].copy_from_slice(&data[..len]);
                        if self.pm_write(port, u32::from_le_bytes(bytes)) {
                            self.halted = true;
                            self.flush_console();
                            if self.console {
                                let _ = std::io::stdout().flush();
                            }
                            return Ok(exits);
                        }
                    }
                    if self.stop_io_port == Some(port) {
                        return Ok(exits);
                    }
                    if self.io_exit_port == Some(port) {
                        self.halted = true;
                        if self.console {
                            let _ = std::io::stdout().flush();
                        }
                        return Ok(exits);
                    }
                }
                VcpuExit::IoIn(port, data) => {
                    self.note_io(port, false);
                    let pci_handled = {
                        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
                        pci.io_read(port, data)
                    };
                    if pci_handled {
                        continue;
                    }
                    if (COM1_PORT..=COM1_PORT + 7).contains(&port) {
                        let offset = (port - COM1_PORT) as u8;
                        {
                            let mut uart = self.uart()?;
                            for byte in data.iter_mut() {
                                *byte = uart.read(offset);
                            }
                        }
                        self.update_uart_irq()?;
                    } else if self
                        .fw_cfg
                        .lock()
                        .map(|mut fw_cfg| fw_cfg.read(port, data))
                        .unwrap_or(false)
                    {
                        // handled by fw_cfg
                    } else if !cmos_read(&self.cmos, port, data) && !self.pm_read(port, data) {
                        data.fill(0);
                    }
                }
                VcpuExit::MmioRead(addr, data) => self.mmio_read(addr, data)?,
                VcpuExit::MmioWrite(addr, data) => self.mmio_write(addr, data)?,
                VcpuExit::Hlt => {
                    self.halted = true;
                    if self.console {
                        let _ = std::io::stdout().flush();
                    }
                    return Ok(exits);
                }
                VcpuExit::Shutdown => {
                    self.halted = true;
                    return Err(OmniError::Internal(
                        "x86 vCPU shutdown (triple fault?)".into(),
                    ));
                }
                VcpuExit::FailEntry(reason, cpu) => {
                    return Err(OmniError::Internal(format!(
                        "x86 vCPU entry failed: reason={reason:#x} cpu={cpu}"
                    )));
                }
                VcpuExit::Intr => {}
                other => {
                    return Err(OmniError::Internal(format!(
                        "unhandled x86 KVM exit: {other:?}"
                    )));
                }
            }
        }
    }

    /// Run an SMP VM with one host thread per vCPU until it halts, stops,
    /// errors, or `timeout` elapses.
    ///
    /// `on_output` receives UART output as it is produced; output already
    /// delivered by an earlier call is not repeated (the cursor is kept in
    /// `console_written`). Returning `false` stops the VM. The vCPU threads
    /// are joined before this returns, so the `KvmCpu` remains usable (for
    /// example to inspect `output()`).
    pub fn run_smp(
        &mut self,
        timeout: Duration,
        on_output: &mut dyn FnMut(&[u8]) -> bool,
    ) -> OmniResult<()> {
        if self.vcpus.is_empty() {
            return Err(OmniError::Internal("x86 VM has no vCPUs".into()));
        }
        install_stop_signal();
        let shared = Arc::new(SmpShared {
            vm: Arc::clone(&self.vm),
            uart: Arc::clone(&self.uart),
            cmos: Arc::clone(&self.cmos),
            fw_cfg: Arc::clone(&self.fw_cfg),
            bus: self.bus.clone(),
            pci: Arc::clone(&self.pci),
            rx: Arc::clone(&self.rx),
            irqchip: self.irqchip,
            io_exit_port: self.io_exit_port,
            acpi_enabled: Arc::clone(&self.acpi_enabled),
            pm_start: self.pm_start,
            stop: AtomicBool::new(false),
            halted: AtomicBool::new(false),
            reset: AtomicBool::new(false),
            error: Mutex::new(None),
            threads: Mutex::new(vec![0; self.vcpus.len()]),
        });

        let vcpus = std::mem::take(&mut self.vcpus);
        let threads: Vec<_> = vcpus
            .into_iter()
            .enumerate()
            .map(|(index, vcpu)| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || run_vcpu_thread(shared, vcpu, index))
            })
            .collect();

        let deadline = Instant::now() + timeout;
        // Drain soon enough that short scheduler quanta are not stretched.
        let poll = Duration::from_millis(5)
            .min(timeout / 8)
            .max(Duration::from_micros(100));
        let mut written = self.console_written;
        let mut result = Ok(());
        loop {
            std::thread::sleep(poll);
            let chunk = match shared.uart.lock() {
                Ok(uart) => {
                    let output = uart.output();
                    (output.len() > written).then(|| output[written..].to_vec())
                }
                Err(_) => None,
            };
            if let Some(chunk) = chunk {
                written += chunk.len();
                if !on_output(&chunk) {
                    break;
                }
            }
            if let Ok(error) = shared.error.lock() {
                if let Some(message) = error.as_ref() {
                    result = Err(OmniError::Internal(message.clone()));
                    break;
                }
            }
            if shared.stop.load(Ordering::Relaxed) || shared.halted.load(Ordering::Relaxed) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
        }

        shared.stop.store(true, Ordering::Relaxed);
        if let Ok(threads) = shared.threads.lock() {
            for &tid in threads.iter() {
                if tid != 0 {
                    // SAFETY: `tid` is the live pthread_t of a vCPU thread.
                    // SIGUSR1 makes a blocked KVM_RUN return EINTR.
                    unsafe { libc::pthread_kill(tid, libc::SIGUSR1) };
                }
            }
        }

        let mut restored = Vec::with_capacity(threads.len());
        for thread in threads {
            match thread.join() {
                Ok(vcpu) => restored.push(vcpu),
                Err(_) => {
                    result = Err(OmniError::Internal("x86 vCPU thread panicked".into()));
                }
            }
        }
        self.vcpus = restored;
        self.halted = shared.halted.load(Ordering::Relaxed);
        self.reset_requested = shared.reset.load(Ordering::Relaxed);

        let final_chunk = match shared.uart.lock() {
            Ok(uart) => {
                let output = uart.output();
                (output.len() > written).then(|| output[written..].to_vec())
            }
            Err(_) => None,
        };
        if let Some(chunk) = final_chunk {
            written += chunk.len();
            on_output(&chunk);
        }
        self.console_written = written;
        result
    }

    /// Number of vCPUs in this VM.
    pub fn vcpu_count(&self) -> usize {
        self.vcpus.len()
    }

    /// Guest RAM size in bytes.
    pub fn memory_size(&self) -> usize {
        self.mem.size()
    }

    /// Set up the vCPU for the Linux bzImage 32-bit boot protocol.
    ///
    /// The kernel is entered in 32-bit protected mode with paging disabled,
    /// using the protocol-mandated `__BOOT_CS` (0x10) / `__BOOT_DS` (0x18)
    /// selectors, with `%esi` pointing at `boot_params`.
    pub fn boot_bzimage(&mut self, boot_params: u64, entry: u64) -> OmniResult<()> {
        // GDT: null, reserved, 32-bit code (0x10), 32-bit data (0x18).
        let mut gdt = [0u8; 32];
        gdt[16..24].copy_from_slice(&gdt_entry(0x9b, 0xc, 0x000f_ffff).to_le_bytes());
        gdt[24..32].copy_from_slice(&gdt_entry(0x93, 0xc, 0x000f_ffff).to_le_bytes());
        self.mem.write(GDT_ADDR, &gdt)?;

        let mut sregs = self
            .bsp()
            .get_sregs()
            .map_err(|e| kvm_err("get segment registers", e))?;
        sregs.cs = protected_mode_segment(0x10, 0xb);
        sregs.ds = protected_mode_segment(0x18, 0x3);
        sregs.es = protected_mode_segment(0x18, 0x3);
        sregs.fs = protected_mode_segment(0x18, 0x3);
        sregs.gs = protected_mode_segment(0x18, 0x3);
        sregs.ss = protected_mode_segment(0x18, 0x3);
        sregs.gdt.base = GDT_ADDR;
        sregs.gdt.limit = 0x1f;
        sregs.cr0 |= 1; // set CR0.PE
        sregs.cr0 &= !(1 << 31); // clear CR0.PG
        sregs.cr4 = 0;
        sregs.efer = 0;
        sregs.cr3 = 0;
        sregs.cr8 = 0;
        self.bsp()
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;

        let mut regs = self
            .bsp()
            .get_regs()
            .map_err(|e| kvm_err("get general registers", e))?;
        regs.rip = entry;
        regs.rsi = boot_params;
        regs.rbp = 0;
        regs.rdi = 0;
        regs.rbx = 0;
        regs.rsp = 0;
        regs.rflags = 0x2; // interrupts disabled
        self.bsp()
            .set_regs(&regs)
            .map_err(|e| kvm_err("set general registers", e))?;

        self.halted = false;
        self.budgeted_exec = true;
        self.budget_debt_ns = 0;
        self.uart()?.reset();
        self.console_written = 0;
        self.console_filter = ConsoleFilter::new();
        self.acpi_enabled.store(false, Ordering::Relaxed);
        self.pm_start = Instant::now();
        Ok(())
    }

    /// Bytes written to COM1 so far.
    pub fn output(&self) -> Vec<u8> {
        self.uart
            .lock()
            .map(|uart| uart.output().to_vec())
            .unwrap_or_default()
    }

    fn poll_virtio_rx(&self) -> OmniResult<()> {
        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        pci.poll_rx();
        Ok(())
    }

    fn mmio_read(&self, addr: u64, data: &mut [u8]) -> OmniResult<()> {
        {
            let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
            if pci.mmio_read(addr, data) {
                return Ok(());
            }
        }
        let bus = self.bus.as_ref().ok_or(OmniError::AddressNotMapped(addr))?;
        let size = mmio_size(data.len()).ok_or(OmniError::InvalidAccessSize(data.len() as u8))?;
        let value = bus.read(addr, size, MMIO_INITIATOR)?;
        data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
        Ok(())
    }

    fn mmio_write(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
        {
            let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
            if pci.mmio_write(addr, data) {
                return Ok(());
            }
        }
        let bus = self.bus.as_ref().ok_or(OmniError::AddressNotMapped(addr))?;
        let size = mmio_size(data.len()).ok_or(OmniError::InvalidAccessSize(data.len() as u8))?;
        let mut bytes = [0u8; 8];
        bytes[..data.len()].copy_from_slice(data);
        bus.write(addr, size, u64::from_le_bytes(bytes), MMIO_INITIATOR)
    }

    /// Whether the guest halted.
    pub fn halted(&self) -> bool {
        self.halted
    }

    /// Whether the guest asked for a reset (reboot) instead of a poweroff.
    pub fn reset_requested(&self) -> bool {
        self.reset_requested
    }

    /// Override the exit guard (mainly for tests).
    pub fn set_max_exits(&mut self, max_exits: u64) {
        self.max_exits = max_exits;
    }

    /// Feed host stdin into the COM1 receive path (firmware console input).
    ///
    /// This is opt-in because bzImage guests use the virtio-console for
    /// stdin; two readers would split the input stream.
    pub fn spawn_serial_input(&mut self) {
        if self.serial_input {
            return;
        }
        self.serial_input = true;
        let uart = Arc::clone(&self.uart);
        let vm = Arc::clone(&self.vm);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stdin = std::io::stdin();
            let mut buffer = [0u8; 64];
            loop {
                match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let assert = {
                            let mut uart = uart.lock().unwrap_or_else(|error| error.into_inner());
                            for &byte in &buffer[..count] {
                                uart.push_rx(byte);
                            }
                            uart.irq_asserted()
                        };
                        if assert {
                            let _ = vm.set_irq_line(COM1_IRQ, true);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
    }

    /// Mirror COM1 output to stdout as the guest runs.
    pub fn set_console(&mut self, enabled: bool) {
        self.console = enabled;
        if enabled {
            self.console_written = self.uart.lock().map(|u| u.output().len()).unwrap_or(0);
        }
    }

    /// Handle the ACPI SMI_CMD and PM block ports.
    ///
    /// Returns true when the guest asked to power off or reset.
    fn pm_write(&mut self, port: u16, value: u32) -> bool {
        if std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
            eprintln!("pm write port={port:#x} value={value:#x}");
        }
        if port == 0xb2 {
            match value as u8 {
                0xf1 => self.acpi_enabled.store(true, Ordering::Relaxed),
                0xf0 => self.acpi_enabled.store(false, Ordering::Relaxed),
                _ => {}
            }
            return false;
        }
        let shutdown = shutdown_requested(port, value);
        if shutdown {
            self.reset_requested = is_reset(port, value);
        }
        if shutdown && std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
            eprintln!("x86 guest shutdown requested via port {port:#x}");
        }
        shutdown
    }

    fn pm_read(&self, port: u16, data: &mut [u8]) -> bool {
        let value: u32 = match port {
            0x600 => 0,                                                    // PM1 status
            0x604 => u32::from(self.acpi_enabled.load(Ordering::Relaxed)), // SCI_EN
            0x608 => {
                let ticks =
                    self.pm_start.elapsed().as_nanos().saturating_mul(3_579_545) / 1_000_000_000;
                ticks as u32
            }
            0xb2 | 0x601..=0x603 | 0x605..=0x607 | 0x609..=0x60f => 0,
            _ => return false,
        };
        let bytes = value.to_le_bytes();
        if std::env::var_os("RHETSIM_X86_DEBUG").is_some() {
            eprintln!(
                "pm read port={port:#x} value={value:#x} enabled={}",
                self.acpi_enabled.load(Ordering::Relaxed)
            );
        }
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(index).copied().unwrap_or(0);
        }
        true
    }

    /// Push new UART output to stdout when console mode is enabled.
    fn flush_console(&mut self) {
        if !self.console {
            return;
        }
        let uart = match self.uart.lock() {
            Ok(uart) => uart,
            Err(_) => return,
        };
        let output = uart.output();
        if output.len() > self.console_written {
            let filtered = self.console_filter.filter(&output[self.console_written..]);
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(&filtered);
            let _ = stdout.flush();
            self.console_written = output.len();
        }
    }

    /// Inject a COM1 interrupt as an edge pulse.
    ///
    /// Holding IRQ4 high until the guest acknowledges it caused a
    /// timing-dependent early-boot hang (the level could be asserted before
    /// the PIC/IDT were ready). A short assert/deassert pulse is closer to an
    /// ISA edge-triggered line and cannot leave a stuck level behind.
    fn update_uart_irq(&mut self) -> OmniResult<()> {
        if !self.irqchip {
            return Ok(());
        }
        let asserted = match self.uart.lock() {
            Ok(uart) => uart.irq_asserted(),
            Err(_) => return Err(OmniError::Internal("UART lock poisoned".into())),
        };
        if !asserted {
            return Ok(());
        }
        self.vm
            .set_irq_line(COM1_IRQ, true)
            .map_err(|e| kvm_err("set UART IRQ line", e))?;
        self.vm
            .set_irq_line(COM1_IRQ, false)
            .map_err(|e| kvm_err("clear UART IRQ line", e))?;
        Ok(())
    }
}

impl Unit for KvmCpu {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "rhetsim-cpu-x86"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.reset_hart()
    }

    fn reset_requested(&self) -> bool {
        KvmCpu::reset_requested(self)
    }

    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }

    fn run_gate(&self) -> Option<Arc<dyn RunGate>> {
        self.riscv_soc_gate
            .clone()
            .map(|gate| gate as Arc<dyn RunGate>)
    }
}

impl ExecutionBackend for KvmCpu {
    fn exec(&mut self, budget_ns: u64) -> OmniResult<u64> {
        if self.halted || budget_ns == 0 {
            return Ok(0);
        }
        // A bzImage guest never halts, and an SMP VM needs one host thread per
        // vCPU. Both run for the scheduler's budget and resume on the next
        // call; the vCPU state survives the stop/join cycle. Small scheduler
        // quanta are accumulated so the guest gets uninterrupted slices: the
        // kernel's early timer probing fails if it is stopped every few ms.
        if self.budgeted_exec || self.vcpus.len() > 1 {
            const MIN_SLICE_NS: u64 = 100_000_000;
            const MAX_SLICE_NS: u64 = 1_000_000_000;
            self.budget_debt_ns = self.budget_debt_ns.saturating_add(budget_ns);
            if self.budget_debt_ns < MIN_SLICE_NS {
                return Ok(budget_ns);
            }
            let slice_ns = self.budget_debt_ns.min(MAX_SLICE_NS);
            self.budget_debt_ns -= slice_ns;
            let console = self.console;
            let mut filter = std::mem::take(&mut self.console_filter);
            let result = self.run_smp(Duration::from_nanos(slice_ns), &mut |chunk| {
                if console {
                    let filtered = filter.filter(chunk);
                    let mut stdout = std::io::stdout();
                    let _ = stdout.write_all(&filtered);
                    let _ = stdout.flush();
                }
                true
            });
            self.console_filter = filter;
            result?;
            return Ok(budget_ns);
        }
        // KVM executes in real time; the virtual-time budget is advisory for
        // flat payloads, which run until they halt.
        self.run()?;
        Ok(budget_ns)
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.reset_hart()
    }

    fn save_state(&self) -> OmniResult<Vec<u8>> {
        Err(OmniError::NotSupported("x86 kvm snapshot"))
    }

    fn load_state(&mut self, _data: &[u8]) -> OmniResult<()> {
        Err(OmniError::NotSupported("x86 kvm snapshot"))
    }

    fn backend_name(&self) -> &'static str {
        "kvm"
    }
}

struct AccessPlatformBackend {
    inner: Box<dyn VirtioBackend>,
}

impl VirtioBackend for AccessPlatformBackend {
    fn device_type(&self) -> u16 {
        self.inner.device_type()
    }

    fn class_code(&self) -> u32 {
        self.inner.class_code()
    }

    fn features(&self) -> u64 {
        self.inner.features() | VIRTIO_F_ACCESS_PLATFORM
    }

    fn num_queues(&self) -> u16 {
        self.inner.num_queues()
    }

    fn config_read(&self, offset: u64) -> u8 {
        self.inner.config_read(offset)
    }

    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        self.inner.handle(queue, chain, mem)
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

struct InnerVirtioBlk {
    service: Arc<VirtioService>,
    fallback: VirtioBlk,
    iova_map: Option<Arc<IovaMap>>,
}

impl InnerVirtioBlk {
    fn new(
        service: Arc<VirtioService>,
        fallback: VirtioBlk,
        iova_map: Option<Arc<IovaMap>>,
    ) -> Self {
        Self {
            service,
            fallback,
            iova_map,
        }
    }
}

impl VirtioBackend for InnerVirtioBlk {
    fn device_type(&self) -> u16 {
        self.fallback.device_type()
    }

    fn class_code(&self) -> u32 {
        self.fallback.class_code()
    }

    fn features(&self) -> u64 {
        self.fallback.features()
    }

    fn num_queues(&self) -> u16 {
        self.fallback.num_queues()
    }

    fn config_read(&self, offset: u64) -> u8 {
        self.fallback.config_read(offset)
    }

    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        if !self.service.ready() {
            return self.fallback.handle(queue, chain, mem);
        }
        let descs: Vec<VirtioChainDesc> = chain
            .iter()
            .map(|desc| {
                let addr = match &self.iova_map {
                    Some(map) => map
                        .translate(desc.addr, u64::from(desc.len))
                        .ok_or(OmniError::AddressNotMapped(desc.addr))?,
                    None => desc.addr,
                };
                Ok(VirtioChainDesc {
                    addr,
                    len: desc.len,
                    flags: u32::from(desc.flags),
                })
            })
            .collect::<OmniResult<Vec<_>>>()?;
        self.service.submit(queue, &descs).map(Some)
    }

    fn reset(&mut self) {
        self.fallback.reset();
    }
}

struct SramDisk {
    mem: Arc<Dram>,
    sectors: u64,
}

impl SramDisk {
    fn new(mem: Arc<Dram>) -> Self {
        let sectors = mem.size() / SECTOR_SIZE as u64;
        Self { mem, sectors }
    }
}

impl BlockDevice for SramDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> OmniResult<()> {
        self.mem.read_bulk(offset, buf)
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> OmniResult<()> {
        self.mem.write_bulk(offset, data)
    }

    fn flush(&mut self) -> OmniResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sram_disk_roundtrip() {
        let mem = Arc::new(Dram::with_base("test-sram", 4096, 0x9400_0000));
        let mut disk = SramDisk::new(mem);
        assert_eq!(disk.sector_count(), 8);
        disk.write_at(512, b"endpoint").unwrap();
        let mut data = [0u8; 8];
        disk.read_at(512, &mut data).unwrap();
        assert_eq!(&data, b"endpoint");
        disk.flush().unwrap();
    }
}
