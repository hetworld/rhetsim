//! PCIe endpoint containing a four-hart bare-metal RISC-V SoC.
//!
//! The outer x86 guest sees a PCIe function with a 1 MiB 64-bit BAR:
//!
//! - BAR + 0x0000: control, DMA and inner-job queue registers;
//! - BAR + 0x0800: two MSI-X table entries, BAR + 0x0900: the PBA;
//! - BAR + 0x1000: a shared-memory window into the inner SoC's DRAM.
//!
//! The inner SoC is independent of the outer machine: four RV64 harts share
//! 16 MiB of DRAM at 0x8000_0000, the shared window lives at 0x8010_0000, a
//! doorbell page at 0x9100_0000 and a PLIC at 0x9200_0000. The bare-metal
//! firmware provided by the dev-platform publishes four hart slots and runs
//! one job worker per hart plus the legacy mailbox ring on hart 0:
//!
//! - queue 0-3 descriptors live in the shared window; hart h drains queue h;
//! - the host rings a queue through a BAR doorbell, which raises PLIC source
//!   h+1; hart 0 also handles the legacy request/completion ring through
//!   source 5 and echoes the host doorbell value;
//! - job completions and DMA completions share MSI-X vector 1.

use rhetsim_bus_pci::{PciConfig, PciFunction, MAX_VFS};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker, Violation};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::function_reset::FunctionResetSink;
use rhetsim_core::iommu::{DeviceId, DomainId, Iommu, IommuAccess, IommuPerms, IrqRemapTable};
use rhetsim_core::irq::{IrqLine, IrqSink, MsiDesc, MsiSender};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemAttrs, MemTarget};
use rhetsim_core::time::{ClockDomain, HostTimeBridge, TimelineHandle};
use rhetsim_core::unit::{RunGate, RunGatePhase};
use rhetsim_cpu_riscv::{AtomicMonitor, RiscvCpu, RiscvCpuType, RiscvIrqLine};
use rhetsim_fdt::{patch_chosen_bytes, ChosenPatch};
use rhetsim_intc_clint::{Clint, ClintLine};
use rhetsim_intc_plic::{Plic, PlicContextLine};
use rhetsim_io_uart::Uart;
use rhetsim_mem_dram::Dram;
use rhetsim_virtio::{BackendStats, VirtioPci};
use rhetsim_virtio_net::{NetBackendKind, NullKicker, RxKicker, VirtioNet};
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

mod dma;
mod hostmem;
mod msix;
mod regs;
mod virtio_service;

use dma::{DmaContext, DmaRegs};
use hostmem::HostMemWindow;
use regs::*;

pub use regs::{
    DEVICE_ID, DMA_INNER_BASE, DMA_OP_COPY_D2H, DMA_OP_COPY_H2D, HART_COUNT, INNER_OS_DRAM_SIZE,
    INNER_OS_DTB_ADDR, INNER_OS_FW_ADDR, INNER_OS_INITRD_ADDR, INNER_OS_KERNEL_ADDR, VENDOR_ID,
    VIRTIO_SRAM_BASE, VIRTIO_SRAM_SIZE,
};
pub use virtio_service::{VirtioChainDesc, VirtioService};

/// Files in an inner OS bundle directory.
const INNER_OS_FW_FILE: &str = "fw_jump.bin";
const INNER_OS_KERNEL_FILE: &str = "Image";
const INNER_OS_DTB_FILE: &str = "inner.dtb";
const INNER_OS_INITRD_FILE: &str = "initramfs.cpio";

/// Inner OpenSBI/Linux boot artifacts.
///
/// The DTB is patched with the initrd range when the bundle is loaded so the
/// device only has to place the four images at their fixed addresses.
#[derive(Debug, Clone)]
pub struct InnerOsBundle {
    pub firmware: Vec<u8>,
    pub kernel: Vec<u8>,
    pub dtb: Vec<u8>,
    pub initrd: Vec<u8>,
}

impl InnerOsBundle {
    /// Read `fw_jump.bin`, `Image`, `inner.dtb` and `initramfs.cpio` from a
    /// bundle directory and patch `/chosen` with the initrd range.
    pub fn load(dir: &Path) -> OmniResult<Self> {
        let firmware = read_bundle_file(dir, INNER_OS_FW_FILE)?;
        let kernel = read_bundle_file(dir, INNER_OS_KERNEL_FILE)?;
        let dtb = read_bundle_file(dir, INNER_OS_DTB_FILE)?;
        let initrd = read_bundle_file(dir, INNER_OS_INITRD_FILE)?;
        let initrd_end = INNER_OS_INITRD_ADDR
            .checked_add(initrd.len() as u64)
            .ok_or_else(|| OmniError::InvalidConfig("inner OS initrd range overflows".into()))?;
        let dtb = patch_chosen_bytes(
            &dtb,
            &ChosenPatch {
                bootargs: None,
                initrd: Some((INNER_OS_INITRD_ADDR, initrd_end)),
            },
        )
        .map_err(|error| {
            OmniError::InvalidConfig(format!("patch inner OS DTB {}: {error}", dir.display()))
        })?;
        Ok(Self {
            firmware,
            kernel,
            dtb,
            initrd,
        })
    }
}

fn read_bundle_file(dir: &Path, name: &str) -> OmniResult<Vec<u8>> {
    let path = dir.join(name);
    std::fs::read(&path).map_err(|error| {
        OmniError::InvalidConfig(format!(
            "read inner OS bundle file '{}': {error}",
            path.display()
        ))
    })
}

/// Virtio-net packet backend for the SR-IOV VF data plane.
///
/// When set (and outer guest memory is available), each VF is a modern
/// virtio-pci network function with its own backend, so the in-tree
/// virtio-pci/virtio-net drivers bind to it.
pub struct VfNetConfig {
    pub kind: NetBackendKind,
    pub kicker: Arc<dyn RxKicker>,
}

impl VfNetConfig {
    pub fn new(kind: NetBackendKind, kicker: Arc<dyn RxKicker>) -> Self {
        Self { kind, kicker }
    }

    /// A configuration whose VFs accept no traffic (model tests).
    pub fn null() -> Self {
        Self::new(NetBackendKind::Null, Arc::new(NullKicker))
    }
}

impl Default for VfNetConfig {
    fn default() -> Self {
        Self::null()
    }
}

/// Execution gate for the inner SoC (F1.12 adapter contract).
///
/// The platform drives power state changes through [`RunGate`]; the inner
/// harts and CLINT ticker consult the phase and park while it is not
/// `Running`. A fresh device starts `Running`, preserving all pre-F1.12
/// behavior.
pub struct DpuRunGate {
    phase: AtomicU8,
    reset_epoch: AtomicU64,
    exec_slices: AtomicU64,
}

impl DpuRunGate {
    /// Create a running gate.
    pub fn new() -> Self {
        Self {
            phase: AtomicU8::new(0),
            reset_epoch: AtomicU64::new(0),
            exec_slices: AtomicU64::new(0),
        }
    }

    /// Record one completed hart execution slice.
    pub(crate) fn record_slice(&self) {
        self.exec_slices.fetch_add(1, Ordering::Relaxed);
    }
}

impl Default for DpuRunGate {
    fn default() -> Self {
        Self::new()
    }
}

impl RunGate for DpuRunGate {
    fn phase(&self) -> RunGatePhase {
        match self.phase.load(Ordering::Relaxed) {
            0 => RunGatePhase::Running,
            1 => RunGatePhase::Paused,
            _ => RunGatePhase::Quiesced,
        }
    }

    fn suspend(&self) {
        self.phase.store(1, Ordering::Relaxed);
    }

    fn resume(&self) {
        self.phase.store(0, Ordering::Relaxed);
    }

    fn quiesce(&self) {
        self.phase.store(2, Ordering::Relaxed);
    }

    fn request_reset(&self) {
        self.reset_epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn reset_epoch(&self) -> u64 {
        self.reset_epoch.load(Ordering::Relaxed)
    }

    fn exec_slices(&self) -> u64 {
        self.exec_slices.load(Ordering::Relaxed)
    }
}

/// Options for the endpoint. DMA is enabled when guest memory is supplied.
pub struct RiscvSocOptions {
    pub guest_mem: Option<Arc<dyn GuestMem>>,
    pub guest_size: u64,
    /// Bare-metal firmware image loaded at the start of inner DRAM. Required
    /// when `inner_os` is absent; the dev-platform supplies it from its
    /// software tree.
    pub firmware: Option<Arc<Vec<u8>>>,
    /// Opt into the OpenSBI/Linux inner boot. `None` keeps the M5-A
    /// bare-metal dataplane.
    pub inner_os: Option<Arc<InnerOsBundle>>,
    /// Where to write the inner UART. `None` mirrors it to stdout.
    pub inner_uart_log: Option<PathBuf>,
    /// FIFO for host keyboard input to the inner UART. `None` is output-only.
    pub inner_uart_input: Option<PathBuf>,
    /// Map outer guest RAM into the inner SoC and run the M5-D service.
    pub inner_virtio: bool,
    /// Number of SR-IOV VFs advertised by the PF (0–4, default 1).
    pub sriov_vfs: u16,
    /// Virtio-net VF data plane. `None` keeps the generic SR-IOV VF
    /// personality (config space only).
    pub vf_net: Option<VfNetConfig>,
    /// Platform-visible execution gate. `None` creates a running gate.
    pub run_gate: Option<Arc<DpuRunGate>>,
    /// Optional function-reset routing owned by a `pcie_function` boundary.
    pub flr_sink: Option<Arc<dyn FunctionResetSink>>,
}

impl Default for RiscvSocOptions {
    fn default() -> Self {
        Self {
            guest_mem: None,
            guest_size: 0,
            firmware: default_firmware(),
            inner_os: None,
            inner_uart_log: None,
            inner_uart_input: None,
            inner_virtio: false,
            sriov_vfs: 1,
            vf_net: None,
            run_gate: None,
            flr_sink: None,
        }
    }
}

#[cfg(test)]
fn default_firmware() -> Option<Arc<Vec<u8>>> {
    // A one-instruction `j .` loop keeps the harts alive for MMIO-only tests.
    Some(Arc::new(vec![0x6f, 0x00, 0x00, 0x00]))
}

#[cfg(not(test))]
fn default_firmware() -> Option<Arc<Vec<u8>>> {
    None
}

/// Per-hart runtime shared with the four inner hart threads.
struct HartContext {
    bus: Arc<MemBus>,
    plic: Arc<Plic>,
    clint: Arc<Clint>,
    stop: Arc<AtomicBool>,
    clock: Arc<AtomicU64>,
    fence_epoch: Arc<AtomicU64>,
    monitor: Arc<AtomicMonitor>,
    os_mode: bool,
    gate: Arc<DpuRunGate>,
}

pub(crate) struct State {
    pub(crate) config: PciConfig,
    pub(crate) host_doorbell: u32,
    pub(crate) msix_table: [u8; MSIX_TABLE_BYTES],
    pub(crate) msix_pending: u16,
    pub(crate) msi: Arc<dyn MsiSender>,
    pub(crate) dma: DmaRegs,
    pub(crate) whitelist: [u8; WHITELIST_BYTES],
    /// PCI bus/device/function id used as the interrupt remap device id.
    pub(crate) device_id: u32,
    /// Host-side MSI-X remap table (E3); empty means "use the guest table".
    pub(crate) irq_remap: IrqRemapTable,
    /// Last PF/VF mailbox status and response (D1).
    pub(crate) mbox_status: u32,
    pub(crate) mbox_rx: u32,
    /// Per-VF IOMMU domains and their checker (D2).
    pub(crate) vf_iommu: Iommu,
    pub(crate) vf_checker: Arc<MemChecker>,
    /// DMA rule violations (checker v1); the DMA still returns status codes.
    pub(crate) dma_checker: Arc<MemChecker>,
    /// Device id each VF index is currently attached to, if any.
    pub(crate) vf_attached: [Option<u32>; MAX_VFS],
    /// Per-VF virtio-net functions (D3); `None` for generic VFs.
    pub(crate) vf_virtio: [Option<VirtioPci>; MAX_VFS],
}

/// A PCIe endpoint that embeds the four-hart RISC-V SoC.
pub struct RiscvSocDevice {
    bdf: (u8, u8, u8),
    state: Arc<Mutex<State>>,
    dram: Arc<Dram>,
    virtio_sram: Arc<Dram>,
    virtio_service: Option<Arc<VirtioService>>,
    plic: Arc<Plic>,
    clint: Arc<Clint>,
    stop: Arc<AtomicBool>,
    dma: Arc<DmaContext>,
    workers: Vec<JoinHandle<()>>,
    host_bridge: HostTimeBridge,
    timeline: Option<TimelineHandle>,
    run_gate: Arc<DpuRunGate>,
    flr_sink: Option<Arc<dyn FunctionResetSink>>,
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
        config.enable_flr(0x50)?;
        let RiscvSocOptions {
            guest_mem,
            guest_size,
            firmware,
            inner_os,
            inner_uart_log,
            inner_uart_input,
            inner_virtio,
            sriov_vfs,
            vf_net,
            run_gate,
            flr_sink,
        } = options;
        // VFs become modern virtio-net functions when a backend and outer
        // guest memory are available; otherwise they keep the generic
        // config-space-only personality.
        let vf_virtio_active = vf_net.is_some() && guest_mem.is_some();
        let vf_device_id = if vf_virtio_active {
            VIRTIO_NET_VF_DEVICE_ID
        } else {
            VF_DEVICE_ID
        };
        if sriov_vfs > 0 {
            // Function 1 is the virtio-blk function, so place VF0 at
            // function 2 and stride by two.
            config.enable_sriov_with_layout(bdf, sriov_vfs, vf_device_id, VF_BAR0_SIZE, 2, 2)?;
        }
        let mut vf_virtio: [Option<VirtioPci>; MAX_VFS] = std::array::from_fn(|_| None);
        if let (Some(vf_net), Some(mem)) = (vf_net.as_ref(), guest_mem.as_ref()) {
            for (index, slot) in vf_virtio.iter_mut().enumerate() {
                let Some(vf_bdf) = config.sriov_vf_layout_bdf(index) else {
                    break;
                };
                // Locally administered MAC, one per VF.
                let mac = [0x52, 0x54, 0x00, 0x01, 0x00, (index + 1) as u8];
                let net =
                    VirtioNet::with_kind(mac, vf_net.kind.clone(), Arc::clone(&vf_net.kicker))?;
                *slot = Some(VirtioPci::new(
                    vf_bdf,
                    Box::new(net),
                    Arc::clone(mem),
                    Arc::clone(&msi),
                ));
            }
        }
        let os_mode = inner_os.is_some();
        let aperture_guest = if inner_virtio {
            Some(guest_mem.clone().ok_or_else(|| {
                OmniError::InvalidConfig("inner virtio service requires outer guest memory".into())
            })?)
        } else {
            None
        };
        let dram_size = if os_mode {
            INNER_OS_DRAM_SIZE
        } else {
            INNER_DRAM_SIZE
        };
        let dma_inner_size = if os_mode {
            INNER_OS_DMA_INNER_SIZE
        } else {
            DMA_INNER_SIZE
        };
        let vf_checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        let checker: Arc<dyn Checker> = Arc::clone(&vf_checker) as Arc<dyn Checker>;
        let dma_checker = Arc::new(MemChecker::new(CheckerMode::Warn));
        let state = Arc::new(Mutex::new(State {
            config,
            host_doorbell: 0,
            msix_table: [0u8; MSIX_TABLE_BYTES],
            msix_pending: 0,
            msi,
            dma: DmaRegs {
                inner_size: dma_inner_size,
                ..DmaRegs::default()
            },
            whitelist: [0u8; WHITELIST_BYTES],
            device_id: (u32::from(bdf.0) << 8) | (u32::from(bdf.1) << 3) | u32::from(bdf.2),
            irq_remap: IrqRemapTable::with_checker(Arc::clone(&checker)),
            mbox_status: 0,
            mbox_rx: 0,
            vf_iommu: Iommu::with_checker(checker),
            vf_checker,
            dma_checker,
            vf_attached: [None; MAX_VFS],
            vf_virtio,
        }));
        let dram = Arc::new(Dram::with_base(
            "riscv-soc-dram",
            dram_size,
            INNER_DRAM_BASE,
        ));
        if let Some(bundle) = inner_os.as_deref() {
            load_inner_os_images(&dram, bundle)?;
        } else {
            let firmware = firmware.ok_or_else(|| {
                OmniError::InvalidConfig(
                    "bare-metal RISC-V SoC endpoint requires firmware (set RHETSIM_RISCV_SOC_FIRMWARE or pass --riscv-soc-firmware)"
                        .into(),
                )
            })?;
            dram.write_bulk(0, firmware.as_slice())?;
        }
        let virtio_sram = Arc::new(Dram::with_base(
            "riscv-soc-virtio-sram",
            VIRTIO_SRAM_SIZE,
            VIRTIO_SRAM_BASE,
        ));
        let virtio_service = if inner_virtio {
            Some(Arc::new(VirtioService::new(
                Arc::clone(&dram),
                SHARED_DRAM_OFFSET,
            )))
        } else {
            None
        };

        let plic = Arc::new(Plic::new(
            "riscv-soc-plic",
            PLIC_SOURCES,
            PLIC_CONTEXTS,
            PLIC_BASE,
        ));
        let clint = Arc::new(Clint::new("riscv-soc-clint", HART_COUNT, CLINT_BASE));
        let uart = Arc::new(Uart::new("riscv-soc-uart"));
        uart.set_irq_line(IrqLine::new(
            Arc::clone(&plic) as Arc<dyn IrqSink>,
            UART_PLIC_IRQ,
        ));
        let mut bus = MemBus::new("riscv-soc-bus");
        bus.map(
            Arc::clone(&dram) as Arc<dyn MemTarget>,
            INNER_DRAM_BASE,
            MemAttrs::rw(),
            None,
        )?;
        bus.map(
            Arc::clone(&plic) as Arc<dyn MemTarget>,
            PLIC_BASE,
            MemAttrs::rw(),
            None,
        )?;
        bus.map(
            Arc::clone(&clint) as Arc<dyn MemTarget>,
            CLINT_BASE,
            MemAttrs::rw(),
            None,
        )?;
        bus.map(
            Arc::clone(&uart) as Arc<dyn MemTarget>,
            UART_BASE,
            MemAttrs::rw(),
            None,
        )?;
        bus.map(
            Arc::clone(&virtio_sram) as Arc<dyn MemTarget>,
            VIRTIO_SRAM_BASE,
            MemAttrs::rw(),
            None,
        )?;
        if let Some(guest) = aperture_guest {
            bus.map(
                Arc::new(HostMemWindow::new(guest, guest_size)) as Arc<dyn MemTarget>,
                HOST_WINDOW_BASE,
                MemAttrs::rw(),
                None,
            )?;
        }
        bus.map(
            Arc::new(DoorbellTarget {
                state: Arc::clone(&state),
                plic: Arc::clone(&plic),
            }) as Arc<dyn MemTarget>,
            DOORBELL_BASE,
            MemAttrs::rw(),
            None,
        )?;
        let bus = Arc::new(bus);

        // Create the UART sink before any worker threads start: a failing
        // path must return an error without leaking the DMA/ticker threads.
        let uart_sink: Option<Box<dyn Write + Send>> = if os_mode {
            Some(match inner_uart_log {
                Some(path) => Box::new(File::create(&path).map_err(|error| {
                    OmniError::InvalidConfig(format!(
                        "create inner UART log '{}': {error}",
                        path.display()
                    ))
                })?),
                None => Box::new(std::io::stdout()),
            })
        } else {
            None
        };

        let stop = Arc::new(AtomicBool::new(false));
        let dma = DmaContext::new(
            Arc::clone(&state),
            Arc::clone(&dram),
            guest_mem,
            guest_size,
            Arc::clone(&stop),
        );
        let run_gate = run_gate.unwrap_or_else(|| Arc::new(DpuRunGate::new()));
        let mut workers = Vec::with_capacity(HART_COUNT + 3);
        workers.push(dma.spawn());
        plic.set_smp_claim(os_mode);

        if os_mode {
            let tick_clint = Arc::clone(&clint);
            let tick_stop = Arc::clone(&stop);
            let tick_gate = Arc::clone(&run_gate);
            workers.push(thread::spawn(move || {
                while !tick_stop.load(Ordering::Relaxed) {
                    if tick_gate.phase() == RunGatePhase::Running {
                        tick_clint.tick(10_000);
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }));
            if let Some(sink) = uart_sink {
                let drain_uart = Arc::clone(&uart);
                let drain_stop = Arc::clone(&stop);
                workers.push(thread::spawn(move || {
                    uart_drain_loop(drain_uart, sink, drain_stop);
                }));
            }
            if let Some(input) = inner_uart_input {
                let input_uart = Arc::clone(&uart);
                let input_stop = Arc::clone(&stop);
                workers.push(thread::spawn(move || {
                    uart_input_loop(input_uart, input, input_stop);
                }));
            }
        }

        let clock = if os_mode {
            clint.shared_clock()
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let fence_epoch = Arc::new(AtomicU64::new(0));
        let monitor = Arc::new(AtomicMonitor::new());
        let context = Arc::new(HartContext {
            bus,
            plic,
            clint,
            stop,
            clock,
            fence_epoch,
            monitor,
            os_mode,
            gate: Arc::clone(&run_gate),
        });
        for hart in 0..HART_COUNT {
            let context = Arc::clone(&context);
            workers.push(thread::spawn(move || hart_loop(context, hart)));
        }
        Ok(Self {
            bdf,
            state,
            dram,
            virtio_sram,
            virtio_service,
            plic: context.plic.clone(),
            clint: context.clint.clone(),
            stop: context.stop.clone(),
            dma,
            workers,
            host_bridge: HostTimeBridge::new(0),
            timeline: None,
            run_gate,
            flr_sink,
        })
    }

    /// Platform-visible execution gate for this endpoint.
    pub fn run_gate(&self) -> Arc<DpuRunGate> {
        Arc::clone(&self.run_gate)
    }

    /// Inner SoC timebase in Hz (matches the inner device tree).
    pub const INNER_TIMEBASE_HZ: u64 = 10_000_000;

    /// Current inner SoC time in nanoseconds.
    pub fn inner_time_ns(&self) -> u64 {
        self.clint
            .mtime()
            .saturating_mul(1_000_000_000 / Self::INNER_TIMEBASE_HZ)
    }

    /// Attach the E2 timeline; inner/outer bridge samples are then recorded.
    pub fn attach_timeline(&mut self, timeline: Option<TimelineHandle>) {
        self.timeline = timeline;
    }

    /// PCI bus/device/function id used as the interrupt remap device id.
    pub fn device_id(&self) -> u32 {
        self.state.lock().map(|state| state.device_id).unwrap_or(0)
    }

    /// Program a host-side MSI-X remap entry for this function.
    ///
    /// Once any entry exists, the remap table is authoritative for the
    /// function: masks and missing vectors do not fall back to the guest
    /// MSI-X table.
    pub fn program_irq_remap(&self, vector: u32, desc: MsiDesc) -> OmniResult<()> {
        if vector as usize >= MSIX_VECTORS {
            return Err(OmniError::InvalidConfig(format!(
                "MSI-X vector {vector} is out of range (max {})",
                MSIX_VECTORS - 1
            )));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        state
            .irq_remap
            .program(DeviceId(state.device_id), vector, desc)
    }

    /// Look up the programmed remap entry (diagnostics/tests).
    pub fn irq_remap(&self, vector: u32) -> OmniResult<MsiDesc> {
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        state.irq_remap.lookup(DeviceId(state.device_id), vector)
    }

    /// Inject one MSI-X vector from the host side (diagnostics/fault tests).
    pub fn raise_msi_vector(&self, vector: u32) -> OmniResult<()> {
        if vector as usize >= MSIX_VECTORS {
            return Err(OmniError::InvalidConfig(format!(
                "MSI-X vector {vector} is out of range (max {})",
                MSIX_VECTORS - 1
            )));
        }
        msix::queue_msi(&self.state, vector as usize);
        Ok(())
    }

    /// Function-level reset (FLR): invalidate this function's interrupt
    /// remaps and pending MSI-X bits.
    pub fn reset_function(&self) -> OmniResult<()> {
        let device = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
            state.irq_remap.invalidate_device(DeviceId(state.device_id));
            state.msix_pending = 0;
            state.mbox_status = 0;
            state.mbox_rx = 0;
            // A PF FLR resets its VFs as well.
            for vf in 0..MAX_VFS {
                reset_vf_locked(&mut state, vf);
            }
            state.device_id
        };
        if let Some(timeline) = &self.timeline {
            if let Ok(mut timeline) = timeline.lock() {
                timeline.record_observed(
                    self.host_bridge.sim_now_ns(),
                    ClockDomain::KvmHost,
                    "soc.flr",
                    format!("device={device}"),
                );
            }
        }
        Ok(())
    }

    /// FLR for one VF: detach its IOMMU domain and invalidate only its IRQs.
    pub fn reset_vf(&self, vf: usize) -> OmniResult<()> {
        let device = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
            reset_vf_locked(&mut state, vf)
        };
        if let Some(device) = device {
            if let Some(timeline) = &self.timeline {
                if let Ok(mut timeline) = timeline.lock() {
                    timeline.record_observed(
                        self.host_bridge.sim_now_ns(),
                        ClockDomain::KvmHost,
                        "soc.vf_flr",
                        format!("vf={vf} device={device:#x}"),
                    );
                }
            }
        }
        Ok(())
    }

    /// Program a mapping in a VF's private IOMMU domain.
    pub fn program_vf_mapping(
        &self,
        vf: usize,
        iova_start: u64,
        iova_end: u64,
        pa_start: u64,
        perms: IommuPerms,
    ) -> OmniResult<()> {
        let device = self.ensure_vf_attached(vf)?;
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        state
            .vf_iommu
            .map(DomainId(device), iova_start, iova_end, pa_start, perms)
    }

    /// Run a DMA copy whose host address is an IOVA in the VF's domain.
    ///
    /// The IOMMU translation is default-deny and reports violations to the
    /// per-VF checker; the inner address must still be inside the DMA window.
    pub fn submit_vf_dma(
        &self,
        vf: usize,
        host_iova: u64,
        inner_addr: u64,
        len: u32,
        op: u32,
    ) -> OmniResult<()> {
        let device = self.ensure_vf_attached(vf)?;
        let access = if op == DMA_OP_COPY_D2H {
            IommuAccess::Write
        } else {
            IommuAccess::Read
        };
        let pa = {
            let state = self
                .state
                .lock()
                .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
            state
                .vf_iommu
                .translate(DeviceId(device), host_iova, u64::from(len), access)?
        };
        self.dma
            .copy_translated(pa, inner_addr, len, op)
            .map_err(|code| {
                OmniError::Internal(format!("VF {vf} DMA failed with status code {code}"))
            })
    }

    /// Program a host-side MSI-X remap entry for a VF.
    pub fn program_vf_irq(&self, vf: usize, vector: u32, desc: MsiDesc) -> OmniResult<()> {
        if vector as usize >= MSIX_VECTORS {
            return Err(OmniError::InvalidConfig(format!(
                "MSI-X vector {vector} is out of range (max {})",
                MSIX_VECTORS - 1
            )));
        }
        let device = self.ensure_vf_attached(vf)?;
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        state.irq_remap.program(DeviceId(device), vector, desc)
    }

    /// Look up a VF's remapped interrupt.
    pub fn vf_irq(&self, vf: usize, vector: u32) -> OmniResult<MsiDesc> {
        let device = self.vf_device_id(vf)?;
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        state.irq_remap.lookup(DeviceId(device), vector)
    }

    /// Inject a VF interrupt through its remap entry.
    pub fn raise_vf_msi(&self, vf: usize, vector: u32) -> OmniResult<()> {
        let device = self.vf_device_id(vf)?;
        let (sender, desc) = {
            let state = self
                .state
                .lock()
                .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
            let desc = state.irq_remap.lookup(DeviceId(device), vector)?;
            (Arc::clone(&state.msi), desc)
        };
        sender.send_msi(&desc)
    }

    /// Checker violations recorded by the per-VF IOMMU.
    pub fn vf_iommu_violations(&self) -> Vec<Violation> {
        self.state
            .lock()
            .map(|state| state.vf_checker.violations())
            .unwrap_or_default()
    }

    /// Virtio-net data-plane counters for an enabled VF (D4 benchmarks).
    pub fn vf_net_stats(&self, vf: usize) -> Option<BackendStats> {
        let state = self.state.lock().ok()?;
        state.vf_virtio.get(vf)?.as_ref()?.backend_stats()
    }

    /// DMA rule violations recorded by the endpoint's checker (checker v1).
    pub fn dma_violations(&self) -> Vec<Violation> {
        self.state
            .lock()
            .map(|state| state.dma_checker.violations())
            .unwrap_or_default()
    }

    /// Device id of an enabled VF (`(bus << 8) | (dev << 3) | fn`).
    fn vf_device_id(&self, vf: usize) -> OmniResult<u32> {
        let state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        let bdf = state
            .config
            .sriov_vf_bdf(vf)
            .ok_or_else(|| OmniError::InvalidConfig(format!("SR-IOV VF {vf} is not enabled")))?;
        Ok(bdf_device_id(bdf))
    }

    /// Attach an enabled VF to its private IOMMU domain (default deny).
    fn ensure_vf_attached(&self, vf: usize) -> OmniResult<u32> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| OmniError::Internal("riscv-soc state poisoned".into()))?;
        let bdf = state
            .config
            .sriov_vf_bdf(vf)
            .ok_or_else(|| OmniError::InvalidConfig(format!("SR-IOV VF {vf} is not enabled")))?;
        let device = bdf_device_id(bdf);
        if state.vf_attached[vf] != Some(device) {
            if let Some(old) = state.vf_attached[vf].take() {
                state.vf_iommu.detach(DeviceId(old));
            }
            state.vf_iommu.attach(DeviceId(device), DomainId(device));
            state.vf_attached[vf] = Some(device);
        }
        Ok(device)
    }

    /// Sample the inner clock against the host-driven outer clock.
    ///
    /// The observation is recorded on the E2 timeline (when attached) as a
    /// non-canonical host observation. Inner time must be monotonic.
    pub fn sample_time_bridge(&self, tag: &str) -> OmniResult<u64> {
        let outer_ns = self.host_bridge.sim_now_ns();
        let inner_ns = self.inner_time_ns();
        if let Some(timeline) = &self.timeline {
            let mut timeline = timeline
                .lock()
                .map_err(|_| OmniError::Internal("inner SoC timeline lock poisoned".to_string()))?;
            timeline.record_observed_domain_sample(
                outer_ns,
                ClockDomain::Inner,
                inner_ns,
                "inner.sample",
                format!("tag={tag} outer_ns={outer_ns} inner_ns={inner_ns}"),
            )?;
        }
        Ok(inner_ns)
    }

    /// Endpoint-local SRAM used by an attached virtio-blk function.
    pub fn virtio_sram(&self) -> Arc<Dram> {
        Arc::clone(&self.virtio_sram)
    }

    /// Host-side command channel for the inner Linux virtio service.
    pub fn virtio_service(&self) -> Option<Arc<VirtioService>> {
        self.virtio_service.as_ref().map(Arc::clone)
    }

    /// Mark function 0 as part of a multifunction PCIe device.
    pub fn set_multifunction(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.config.set_multifunction();
        }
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
                at if (JOB_ID_OFFSET..JOB_VERSION_OFFSET).contains(&at) => {
                    JOB_ID.to_le_bytes()[(at - JOB_ID_OFFSET) as usize]
                }
                at if (JOB_VERSION_OFFSET..JOB_CAPS_OFFSET).contains(&at) => {
                    JOB_VERSION.to_le_bytes()[(at - JOB_VERSION_OFFSET) as usize]
                }
                at if (JOB_CAPS_OFFSET..JOB_QUEUE_BASE_OFFSET).contains(&at) => {
                    JOB_CAPS.to_le_bytes()[(at - JOB_CAPS_OFFSET) as usize]
                }
                at if (JOB_QUEUE_BASE_OFFSET..JOB_QUEUE_SIZE_OFFSET).contains(&at) => {
                    JOB_QUEUE_BASE.to_le_bytes()[(at - JOB_QUEUE_BASE_OFFSET) as usize]
                }
                at if (JOB_QUEUE_SIZE_OFFSET..JOB_QUEUE_COUNT_OFFSET).contains(&at) => {
                    (JOB_QUEUE_BYTES as u32).to_le_bytes()[(at - JOB_QUEUE_SIZE_OFFSET) as usize]
                }
                at if (JOB_QUEUE_COUNT_OFFSET..JOB_DOORBELL_OFFSET).contains(&at) => {
                    (JOB_QUEUE_COUNT as u32).to_le_bytes()[(at - JOB_QUEUE_COUNT_OFFSET) as usize]
                }
                at if (WHITELIST_OFFSET..WHITELIST_END).contains(&at) => {
                    state.whitelist[(at - WHITELIST_OFFSET) as usize]
                }
                at if (MBOX_STATUS_OFFSET..MBOX_RX_OFFSET).contains(&at) => {
                    state.mbox_status.to_le_bytes()[(at - MBOX_STATUS_OFFSET) as usize]
                }
                at if (MBOX_RX_OFFSET..MBOX_RX_OFFSET + 4).contains(&at) => {
                    state.mbox_rx.to_le_bytes()[(at - MBOX_RX_OFFSET) as usize]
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
        if (JOB_DOORBELL_OFFSET..JOB_REG_END).contains(&offset) {
            self.raise_job_doorbells(offset, data);
            return;
        }
        let mut start_dma = false;
        let mut raise_legacy = false;
        let mut flush = false;
        if let Ok(mut state) = self.state.lock() {
            if offset == HOST_DOORBELL_OFFSET && data.len() >= 4 {
                state.host_doorbell = u32::from_le_bytes(data[..4].try_into().unwrap());
                raise_legacy = true;
            } else if (DMA_ID_OFFSET..DMA_REG_END).contains(&offset) {
                start_dma = state.dma.write_bytes(offset, data);
            } else if offset >= WHITELIST_OFFSET && offset + data.len() as u64 <= WHITELIST_END {
                let start = (offset - WHITELIST_OFFSET) as usize;
                state.whitelist[start..start + data.len()].copy_from_slice(data);
            } else if offset == MBOX_CMD_OFFSET && data.len() >= 4 {
                let command = u32::from_le_bytes(data[..4].try_into().unwrap());
                let op = command & 0xff;
                let vf = ((command >> MBOX_VF_SHIFT) & 0xf) as usize;
                let payload = command >> MBOX_PAYLOAD_SHIFT;
                let vfs = state.config.sriov_enabled_vfs() as usize;
                let (status, response) = if vf >= vfs {
                    (MBOX_STATUS_ERROR, 0)
                } else {
                    match op {
                        MBOX_OP_PING => (MBOX_STATUS_ACK, payload),
                        MBOX_OP_QUERY => (
                            MBOX_STATUS_ACK,
                            state.config.sriov_num_vfs() as u32 | ((vfs as u32) << 8),
                        ),
                        MBOX_OP_RESET => {
                            state.config.sriov_vf_flr(vf);
                            reset_vf_locked(&mut state, vf);
                            (MBOX_STATUS_ACK, 0)
                        }
                        _ => (MBOX_STATUS_ERROR, 0),
                    }
                };
                state.mbox_status = status;
                state.mbox_rx = response;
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
            let _ = self.sample_time_bridge("dma_start");
        }
        if raise_legacy {
            let _ = self.plic.raise(PLIC_LEGACY_SOURCE);
            let _ = self.sample_time_bridge("host_doorbell");
        }
        if flush {
            msix::flush_pending(&self.state);
        }
    }

    /// A 4-byte write of 1 raises one queue source. The guest driver uses
    /// this after publishing the queue tail; other sizes/values are ignored.
    fn raise_job_doorbells(&self, offset: u64, data: &[u8]) {
        let mut index = 0usize;
        while index + 4 <= data.len() {
            let at = offset + index as u64;
            if at.is_multiple_of(4)
                && (JOB_DOORBELL_OFFSET..JOB_REG_END).contains(&at)
                && at + 4 <= JOB_REG_END
            {
                let value = u32::from_le_bytes(data[index..index + 4].try_into().unwrap());
                let queue = ((at - JOB_DOORBELL_OFFSET) / 4) as usize;
                if value != 0 && queue < JOB_QUEUE_COUNT {
                    let _ = self.plic.raise(PLIC_QUEUE_SOURCE + queue as u32);
                }
            }
            index += 4;
        }
    }
}

fn bdf_device_id((bus, device, function): (u8, u8, u8)) -> u32 {
    (u32::from(bus) << 8) | (u32::from(device) << 3) | u32::from(function)
}

/// Reset a VF's IOMMU domain and interrupt remaps while `State` is locked.
fn reset_vf_locked(state: &mut State, vf: usize) -> Option<u32> {
    if vf >= MAX_VFS {
        return None;
    }
    if let Some(Some(virtio)) = state.vf_virtio.get_mut(vf) {
        virtio.reset_vf();
    }
    let device = state.vf_attached[vf]
        .take()
        .or_else(|| state.config.sriov_vf_bdf(vf).map(bdf_device_id));
    if let Some(device) = device {
        // Each VF owns a private domain; FLR clears its mappings and detaches
        // the device instead of leaving stale translations behind.
        state.vf_iommu.reset_domain(DomainId(device));
        state.irq_remap.invalidate_device(DeviceId(device));
    }
    device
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
        let mut flr = false;
        if let Ok(mut state) = self.state.lock() {
            state.config.write(offset, size, value);
            flr = state.config.take_flr();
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
        if flr {
            let _ = self.reset_function();
            if let Some(sink) = &self.flr_sink {
                let _ = sink.reset_function();
            }
        }
    }

    fn bar0(&self) -> Option<(u64, u64)> {
        let state = self.state.lock().ok()?;
        let base = state.config.bar0_base();
        (base != 0).then_some((base, u64::from(BAR_SIZE)))
    }

    fn sriov_vf_bdf(&self, index: usize) -> Option<(u8, u8, u8)> {
        self.state.lock().ok()?.config.sriov_vf_bdf(index)
    }

    fn sriov_vf_config_read(&mut self, index: usize, offset: usize, size: usize) -> u32 {
        let Ok(mut state) = self.state.lock() else {
            return 0xffff_ffff;
        };
        if let Some(Some(virtio)) = state.vf_virtio.get_mut(index) {
            return virtio.config_read(offset, size);
        }
        state.config.sriov_vf_config_read(index, offset, size)
    }

    fn sriov_vf_config_write(&mut self, index: usize, offset: usize, size: usize, value: u32) {
        let mut flr = false;
        if let Ok(mut state) = self.state.lock() {
            if let Some(Some(virtio)) = state.vf_virtio.get_mut(index) {
                virtio.config_write(offset, size, value);
                // The VF's PCIe capability is at 0xa0; a write of bit 15 to
                // the Device Control register (0xa8) is an FLR. The bit is
                // self-clearing.
                if offset <= 0xa9 && offset + size > 0xa8 {
                    let control = virtio.config_read(0xa8, 2);
                    if control & 0x8000 != 0 {
                        virtio.config_write(0xa8, 2, control & !0x8000);
                        flr = true;
                    }
                }
            } else if state
                .config
                .sriov_vf_config_write(index, offset, size, value)
            {
                flr = true;
            }
        }
        if flr {
            let _ = self.reset_vf(index);
        }
    }

    fn sriov_vf_bar0(&self, index: usize) -> Option<(u64, u64)> {
        self.state.lock().ok()?.config.sriov_vf_bar0_aperture(index)
    }

    fn sriov_vf_mmio_read(&mut self, index: usize, offset: u64, data: &mut [u8]) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        match state.vf_virtio.get_mut(index) {
            Some(Some(virtio)) => virtio.mmio_read(offset, data),
            _ => false,
        }
    }

    fn sriov_vf_mmio_write(&mut self, index: usize, offset: u64, data: &[u8]) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        match state.vf_virtio.get_mut(index) {
            Some(Some(virtio)) => virtio.mmio_write(offset, data),
            _ => false,
        }
    }

    fn poll_rx(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            for virtio in state.vf_virtio.iter_mut().flatten() {
                virtio.poll_rx();
            }
        }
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
/// writes at +0/+4 ring the ring/completion MSI-X vectors, and queue/legacy
/// ack writes lower the corresponding PLIC source.
struct DoorbellTarget {
    state: Arc<Mutex<State>>,
    plic: Arc<Plic>,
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
        if offset == INNER_DOORBELL_HOST_VALUE {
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
        match offset {
            INNER_DOORBELL_RING_MSI => msix::queue_msi(&self.state, 0),
            INNER_DOORBELL_COMPLETION_MSI => msix::queue_msi(&self.state, 1),
            INNER_DOORBELL_LEGACY_ACK => {
                let _ = self.plic.lower(PLIC_LEGACY_SOURCE);
            }
            at if (INNER_DOORBELL_QUEUE_ACK
                ..INNER_DOORBELL_QUEUE_ACK + JOB_QUEUE_COUNT as u64 * 4)
                .contains(&at) =>
            {
                let queue = ((at - INNER_DOORBELL_QUEUE_ACK) / 4) as u32;
                let _ = self.plic.lower(PLIC_QUEUE_SOURCE + queue);
            }
            _ => {}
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

fn load_inner_os_images(dram: &Dram, bundle: &InnerOsBundle) -> OmniResult<()> {
    let images = [
        ("firmware", INNER_OS_FW_ADDR, bundle.firmware.as_slice()),
        ("kernel", INNER_OS_KERNEL_ADDR, bundle.kernel.as_slice()),
        ("DTB", INNER_OS_DTB_ADDR, bundle.dtb.as_slice()),
        ("initrd", INNER_OS_INITRD_ADDR, bundle.initrd.as_slice()),
    ];
    let dram_end = INNER_DRAM_BASE + INNER_OS_DRAM_SIZE as u64;
    let window_end = SHARED_WINDOW_BASE + SHARED_WINDOW_SIZE;
    for (name, addr, data) in images {
        if data.is_empty() {
            return Err(OmniError::InvalidConfig(format!(
                "inner OS {name} image is empty"
            )));
        }
        let end = addr.checked_add(data.len() as u64).ok_or_else(|| {
            OmniError::InvalidConfig(format!("inner OS {name} image range overflows"))
        })?;
        if addr < INNER_DRAM_BASE || end > dram_end {
            return Err(OmniError::InvalidConfig(format!(
                "inner OS {name} image {addr:#x}..{end:#x} is outside inner DRAM"
            )));
        }
        if ranges_overlap(addr, end, SHARED_WINDOW_BASE, window_end) {
            return Err(OmniError::InvalidConfig(format!(
                "inner OS {name} image overlaps the shared window"
            )));
        }
    }
    for (index, (first_name, first_addr, first)) in images.iter().enumerate() {
        let first_end = *first_addr + first.len() as u64;
        for (second_name, second_addr, second) in images.iter().skip(index + 1) {
            let second_end = *second_addr + second.len() as u64;
            if ranges_overlap(*first_addr, first_end, *second_addr, second_end) {
                return Err(OmniError::InvalidConfig(format!(
                    "inner OS images {first_name} and {second_name} overlap"
                )));
            }
        }
    }
    for (name, addr, data) in images {
        dram.write_bulk(addr - INNER_DRAM_BASE, data)
            .map_err(|error| {
                OmniError::Internal(format!("load inner OS {name} image into DRAM: {error}"))
            })?;
    }
    Ok(())
}

fn ranges_overlap(first_start: u64, first_end: u64, second_start: u64, second_end: u64) -> bool {
    first_start < second_end && second_start < first_end
}

/// Read host bytes from a FIFO and feed them to the inner UART. A FIFO opened
/// read-only with `O_NONBLOCK` succeeds before a writer exists; reads return 0
/// while no writer is connected, so the loop sleeps instead of spinning.
fn uart_input_loop(uart: Arc<Uart>, path: PathBuf, stop: Arc<AtomicBool>) {
    let path_bytes = path.as_os_str().as_bytes();
    let Ok(c_path) = CString::new(path_bytes) else {
        return;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return;
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut buf = [0u8; 256];
    while !stop.load(Ordering::Relaxed) {
        match file.read(&mut buf) {
            Ok(0) => thread::sleep(Duration::from_millis(10)),
            Ok(n) => uart.push_input(&buf[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn uart_drain_loop(uart: Arc<Uart>, mut sink: Box<dyn Write + Send>, stop: Arc<AtomicBool>) {
    loop {
        let data = uart.take_output();
        if !data.is_empty() {
            let _ = sink.write_all(&data);
            let _ = sink.flush();
        }
        if stop.load(Ordering::Relaxed) {
            let data = uart.take_output();
            if !data.is_empty() {
                let _ = sink.write_all(&data);
                let _ = sink.flush();
            }
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn inner_hart(context: &Arc<HartContext>, hart: usize) -> RiscvCpu {
    let mut cpu = RiscvCpu::with_bus_type(
        &format!("riscv-soc-hart{hart}"),
        Arc::clone(&context.bus),
        INNER_DRAM_BASE,
        RiscvCpuType::default(),
    );
    cpu.set_hartid(hart as u64);
    cpu.set_reg(10, hart as u64); // a0: hart ID
    if context.os_mode {
        cpu.set_reg(11, INNER_OS_DTB_ADDR); // a1: DTB for OpenSBI
    }
    cpu.set_pc(INNER_DRAM_BASE);
    cpu.set_irq_line(
        RiscvIrqLine::MExt,
        Arc::new(PlicContextLine::new(Arc::clone(&context.plic), hart * 2)),
    );
    if context.os_mode {
        cpu.set_irq_line(
            RiscvIrqLine::MTimer,
            Arc::new(ClintLine::new(Arc::clone(&context.clint), hart, true)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::MSoft,
            Arc::new(ClintLine::new(Arc::clone(&context.clint), hart, false)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::SExt,
            Arc::new(PlicContextLine::new(
                Arc::clone(&context.plic),
                hart * 2 + 1,
            )),
        );
        cpu.enable_mttcg(
            Arc::clone(&context.clock),
            Arc::clone(&context.fence_epoch),
            Arc::clone(&context.monitor),
        );
    }
    cpu
}

fn hart_loop(context: Arc<HartContext>, hart: usize) {
    let mut cpu = inner_hart(&context, hart);
    let mut reset_epoch = context.gate.reset_epoch();
    while !context.stop.load(Ordering::Relaxed) {
        if context.gate.phase() != RunGatePhase::Running {
            thread::sleep(Duration::from_micros(100));
            continue;
        }
        let epoch = context.gate.reset_epoch();
        if epoch != reset_epoch {
            reset_epoch = epoch;
            // Warm reset: rebuild the hart from the reset vector while the
            // inner DRAM/CLINT/UART state is retained (adapter-first F1.12).
            cpu = inner_hart(&context, hart);
            continue;
        }
        if cpu.is_halted() {
            thread::sleep(Duration::from_micros(100));
            continue;
        }
        if cpu.is_waiting_for_interrupt() && !cpu.wake_from_wfi() {
            thread::sleep(Duration::from_micros(50));
            continue;
        }
        if cpu.exec(1_000_000).is_err() {
            if std::env::var_os("RHETSIM_HETERO_DEBUG").is_some() {
                eprintln!("riscv-soc hart {hart} stopped at pc=0x{:x}", cpu.pc());
            }
            break;
        }
        context.gate.record_slice();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_bus_pci::PciHost;
    use rhetsim_core::irq::MsiDesc;
    use rhetsim_core::time::{ClockDomain, Timeline};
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

    fn platform_firmware() -> Option<Arc<Vec<u8>>> {
        let path = std::env::var_os("RHETSIM_RISCV_SOC_FIRMWARE")?;
        match std::fs::read(&path) {
            Ok(data) => Some(Arc::new(data)),
            Err(error) => {
                eprintln!(
                    "SKIP: cannot read RHETSIM_RISCV_SOC_FIRMWARE {}: {error}",
                    path.to_string_lossy()
                );
                None
            }
        }
    }

    fn skip_without_firmware(test: &str) -> bool {
        if platform_firmware().is_some() {
            return false;
        }
        eprintln!("SKIP {test}: set RHETSIM_RISCV_SOC_FIRMWARE to the platform firmware");
        true
    }

    #[test]
    fn inner_time_bridge_is_monotonic() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 9), recorder).expect("device");
        let timeline = Timeline::handle(0);
        device.attach_timeline(Some(Arc::clone(&timeline)));

        let mut previous = 0;
        for step in 1..=3 {
            device.clint.tick(10_000 * step);
            let inner = device.sample_time_bridge("test").expect("time sample");
            assert!(inner > previous, "inner time must advance");
            previous = inner;
        }

        let timeline = timeline.lock().expect("timeline");
        assert_eq!(timeline.len(), 3);
        assert!(timeline.domain_monotonic(ClockDomain::Inner));
        assert!(timeline.is_monotonic());
        assert!(timeline.events().iter().all(|event| event.observed));
    }

    #[test]
    fn irq_remap_overrides_the_guest_table_and_flr_invalidates_it() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 9), recorder.clone()).expect("device");
        program_msix(&mut device, 0, 0xFEE0_0000, 0xAA, false);
        enable_msix(&mut device);

        let remapped = MsiDesc {
            addr: 0xFEED_0000,
            data: 0xBB,
            vector: 0,
        };
        device
            .program_irq_remap(0, remapped)
            .expect("program remap");
        let entry = device.irq_remap(0).expect("lookup");
        assert_eq!(
            (entry.addr, entry.data, entry.vector),
            (remapped.addr, remapped.data, remapped.vector)
        );
        assert!(device
            .program_irq_remap(MSIX_VECTORS as u32, remapped)
            .is_err());

        device.raise_msi_vector(0).expect("raise remapped");
        {
            let sent = recorder.sent.lock().expect("sent");
            assert_eq!(sent.len(), 1);
            assert_eq!(
                (sent[0].addr, sent[0].data, sent[0].vector),
                (remapped.addr, remapped.data, remapped.vector)
            );
        }

        device.reset_function().expect("FLR");
        assert!(device.irq_remap(0).is_err());
        device.raise_msi_vector(0).expect("raise fallback");
        let sent = recorder.sent.lock().expect("sent");
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].addr, 0xFEE0_0000);
        assert_eq!(sent[1].data, 0xAA);
    }

    struct CountingSink {
        resets: std::sync::atomic::AtomicU32,
    }

    impl FunctionResetSink for CountingSink {
        fn reset_function(&self) -> OmniResult<()> {
            self.resets.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn guest_pf_flr_resets_the_function_and_signals_the_sink() {
        let recorder = Arc::new(Recorder::default());
        let sink = Arc::new(CountingSink {
            resets: std::sync::atomic::AtomicU32::new(0),
        });
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 9),
            recorder,
            RiscvSocOptions {
                flr_sink: Some(Arc::clone(&sink) as Arc<dyn FunctionResetSink>),
                ..RiscvSocOptions::default()
            },
        )
        .expect("device");
        assert_ne!(device.config_read(0x54, 4) & (1 << 28), 0, "FLR cap");
        device
            .program_irq_remap(
                0,
                MsiDesc {
                    addr: 0xFEED_0000,
                    data: 0xBB,
                    vector: 0,
                },
            )
            .expect("program remap");
        assert!(device.irq_remap(0).is_ok());

        device.config_write(0x58, 2, 0x8000);
        assert_eq!(device.config_read(0x58, 2) & 0x8000, 0, "self-clearing");
        assert_eq!(device.config_read(0x04, 2), 0, "command register resets");
        assert!(device.irq_remap(0).is_err(), "remap invalidated by FLR");
        assert_eq!(sink.resets.load(Ordering::SeqCst), 1);

        device.config_write(0x58, 2, 0x8000);
        assert_eq!(sink.resets.load(Ordering::SeqCst), 2, "latch re-arms");
    }

    #[test]
    fn sriov_vfs_flr_and_mailbox_round_trip() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 2), recorder).expect("device");

        // The PF advertises SR-IOV with one VF by default.
        assert_eq!(device.config_read(0x100, 4) & 0xffff, 0x0010);
        assert_eq!(device.config_read(0x10c, 2), 1); // InitialVFs
        assert_eq!(device.config_read(0x10e, 2), 1); // TotalVFs
        device.config_write(0x110, 2, 1); // NumVFs
        device.config_write(0x108, 2, 1); // VF Enable
        assert_eq!(device.sriov_vf_bdf(0), Some((1, 0, 4)));

        // VF config space: VF device ID and a writable command register.
        assert_eq!(
            device.sriov_vf_config_read(0, 0x02, 2),
            u32::from(VF_DEVICE_ID)
        );
        device.sriov_vf_config_write(0, 0x04, 2, 2);
        assert_eq!(device.sriov_vf_config_read(0, 0x04, 2), 2);

        // A VF FLR invalidates the VF's remap but not the PF's.
        let pf_irq = MsiDesc {
            addr: 0x1,
            data: 0x2,
            vector: 0,
        };
        let vf_irq = MsiDesc {
            addr: 0x3,
            data: 0x4,
            vector: 0,
        };
        device.program_irq_remap(0, pf_irq).expect("pf remap");
        device.program_vf_irq(0, 0, vf_irq).expect("vf remap");
        device.sriov_vf_config_write(0, 0x58, 2, 0x8000);
        assert!(device.vf_irq(0, 0).is_err());
        assert!(device.irq_remap(0).is_ok());
        assert_eq!(device.sriov_vf_config_read(0, 0x04, 2), 0);

        // PF/VF mailbox: PING echoes, QUERY reports the VF count, bad VF errors.
        let ping = (0x4242u32 << MBOX_PAYLOAD_SHIFT) | (0 << MBOX_VF_SHIFT) | MBOX_OP_PING;
        write_mmio(&mut device, MBOX_CMD_OFFSET, &ping.to_le_bytes());
        assert_eq!(read_u32(&mut device, MBOX_STATUS_OFFSET), MBOX_STATUS_ACK);
        assert_eq!(read_u32(&mut device, MBOX_RX_OFFSET), 0x4242);

        write_mmio(&mut device, MBOX_CMD_OFFSET, &MBOX_OP_QUERY.to_le_bytes());
        assert_eq!(read_u32(&mut device, MBOX_STATUS_OFFSET), MBOX_STATUS_ACK);
        assert_eq!(read_u32(&mut device, MBOX_RX_OFFSET), 1 | (1 << 8));

        let bad = (1u32 << MBOX_VF_SHIFT) | MBOX_OP_PING;
        write_mmio(&mut device, MBOX_CMD_OFFSET, &bad.to_le_bytes());
        assert_eq!(read_u32(&mut device, MBOX_STATUS_OFFSET), MBOX_STATUS_ERROR);

        // RESET clears the VF command register.
        device.sriov_vf_config_write(0, 0x04, 2, 2);
        write_mmio(&mut device, MBOX_CMD_OFFSET, &MBOX_OP_RESET.to_le_bytes());
        assert_eq!(read_u32(&mut device, MBOX_STATUS_OFFSET), MBOX_STATUS_ACK);
        assert_eq!(device.sriov_vf_config_read(0, 0x04, 2), 0);
    }

    #[test]
    fn virtio_net_vfs_expose_virtio_config_and_route_mmio() {
        let mut host = PciHost::new();
        let bdf = host.next_bdf().expect("root port");
        let recorder = Arc::new(Recorder::default());
        let guest = MockGuest::new(0x10000);
        let guest_mem: Arc<dyn GuestMem> = guest.clone();
        let mut device = RiscvSocDevice::new_with_options(
            bdf,
            recorder,
            RiscvSocOptions {
                guest_mem: Some(guest_mem),
                guest_size: 0x10000,
                sriov_vfs: 1,
                vf_net: Some(VfNetConfig::null()),
                ..RiscvSocOptions::default()
            },
        )
        .expect("device");
        device.config_write(0x110, 2, 1); // NumVFs
        device.config_write(0x108, 2, 1); // VF Enable
        assert_eq!(device.sriov_vf_bdf(0), Some((bdf.0, 0, 2)));

        // The VF delegates to its virtio-net configuration: 1af4:1041,
        // subsystem device 0x41 (type 1), MSI-X and PCIe capabilities.
        assert_eq!(device.sriov_vf_config_read(0, 0x00, 4), 0x1041_1af4);
        assert_eq!(device.sriov_vf_config_read(0, 0x2c, 4), 0x0041_1af4);
        assert_eq!(device.sriov_vf_config_read(0, 0x34, 1), 0x40);
        assert_eq!(device.sriov_vf_config_read(0, 0x40, 1), 0x11); // MSI-X
        assert_eq!(device.sriov_vf_config_read(0, 0xa0, 1), 0x10); // PCIe

        // Program the VF BAR aperture as the guest resource allocator does.
        let base = 0xE200_0000u32;
        device.config_write(0x124, 4, base);
        assert_eq!(
            device.sriov_vf_bar0(0),
            Some((u64::from(base), u64::from(VF_BAR0_SIZE)))
        );

        // Virtio common config through the VF aperture.
        let mut queues = [0u8; 2];
        assert!(device.sriov_vf_mmio_read(0, 0x12, &mut queues));
        assert_eq!(u16::from_le_bytes(queues), 2);
        assert!(device.sriov_vf_mmio_write(0, 0x14, &[1]));
        let mut status = [0u8; 1];
        assert!(device.sriov_vf_mmio_read(0, 0x14, &mut status));
        assert_eq!(status[0], 1);

        // FLR at the VF's PCIe Device Control (0xa8) resets device state and
        // self-clears the bit.
        device.sriov_vf_config_write(0, 0xa8, 2, 0x8000);
        assert_eq!(device.sriov_vf_config_read(0, 0xa8, 2) & 0x8000, 0);
        assert!(device.sriov_vf_mmio_read(0, 0x14, &mut status));
        assert_eq!(status[0], 0);

        // The host bridge routes the VF aperture to the virtio model.
        host.add_device(Box::new(device)).expect("add device");
        let mut value = [0u8; 2];
        assert!(host.mmio_read(u64::from(base) + 0x12, &mut value));
        assert_eq!(u16::from_le_bytes(value), 2);
        assert!(host.mmio_write(u64::from(base) + 0x14, &[2]));
        assert!(host.mmio_read(u64::from(base) + 0x14, &mut status));
        assert_eq!(status[0], 2);
    }

    #[test]
    fn per_vf_domains_isolate_dma() {
        let recorder = Arc::new(Recorder::default());
        let guest = MockGuest::new(0x10000);
        let guest_mem: Arc<dyn GuestMem> = guest.clone();
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 2),
            recorder,
            RiscvSocOptions {
                guest_mem: Some(guest_mem),
                guest_size: 0x10000,
                sriov_vfs: 2,
                ..RiscvSocOptions::default()
            },
        )
        .expect("device");
        device.config_write(0x110, 2, 2); // NumVFs
        device.config_write(0x108, 2, 1); // VF Enable
        device
            .program_vf_mapping(0, 0x1000, 0x2000, 0x8000, IommuPerms::rw())
            .expect("vf0 map");
        device
            .program_vf_mapping(1, 0x2000, 0x3000, 0x9000, IommuPerms::rw())
            .expect("vf1 map");

        guest.fill(0, |index| (index * 7 + 3) as u8);
        let inner0 = DMA_INNER_BASE + 0x10_0000;
        let inner1 = DMA_INNER_BASE + 0x20_0000;
        device
            .submit_vf_dma(0, 0x1000, inner0, 16, DMA_OP_COPY_H2D)
            .expect("vf0 dma");
        device
            .submit_vf_dma(1, 0x2000, inner1, 16, DMA_OP_COPY_H2D)
            .expect("vf1 dma");
        let mut buf = [0u8; 16];
        device
            .dram
            .read_bulk(inner0 - INNER_DRAM_BASE, &mut buf)
            .expect("read vf0 inner");
        assert_eq!(&buf[..], &guest.bytes(0x8000, 16)[..]);
        device
            .dram
            .read_bulk(inner1 - INNER_DRAM_BASE, &mut buf)
            .expect("read vf1 inner");
        assert_eq!(&buf[..], &guest.bytes(0x9000, 16)[..]);

        // VF0 cannot use VF1's IOVA; the checker records the violation.
        assert!(device
            .submit_vf_dma(0, 0x2000, inner0, 16, DMA_OP_COPY_H2D)
            .is_err());
        let violations = device.vf_iommu_violations();
        assert!(
            violations
                .iter()
                .any(|violation| violation.rule == "iommu_unmapped"
                    && violation.initiator == 0x104),
            "expected a VF0 IOMMU violation, got {violations:?}"
        );

        // VF0 FLR clears its private domain; VF1 keeps working.
        device.sriov_vf_config_write(0, 0x58, 2, 0x8000);
        assert!(device
            .submit_vf_dma(0, 0x1000, inner0, 16, DMA_OP_COPY_H2D)
            .is_err());
        device
            .submit_vf_dma(1, 0x2000, inner1, 16, DMA_OP_COPY_H2D)
            .expect("vf1 survives vf0 flr");
        let violations = device.vf_iommu_violations();
        assert!(
            violations
                .iter()
                .filter(|violation| violation.initiator == 0x104)
                .count()
                >= 2,
            "expected VF0 violations before and after FLR, got {violations:?}"
        );
    }

    #[test]
    fn vf_irq_remap_targets_the_right_vf_and_flr_is_per_vf() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 2),
            recorder.clone(),
            RiscvSocOptions {
                sriov_vfs: 2,
                ..RiscvSocOptions::default()
            },
        )
        .expect("device");
        device.config_write(0x110, 2, 2);
        device.config_write(0x108, 2, 1);
        let desc0 = MsiDesc {
            addr: 0x1000,
            data: 0xA0,
            vector: 0,
        };
        let desc1 = MsiDesc {
            addr: 0x2000,
            data: 0xB0,
            vector: 0,
        };
        device.program_vf_irq(0, 0, desc0).expect("vf0 irq");
        device.program_vf_irq(1, 0, desc1).expect("vf1 irq");
        device.raise_vf_msi(0, 0).expect("raise vf0");
        device.raise_vf_msi(1, 0).expect("raise vf1");
        {
            let sent = recorder.sent.lock().expect("sent");
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].data, 0xA0);
            assert_eq!(sent[1].data, 0xB0);
        }

        device.sriov_vf_config_write(0, 0x58, 2, 0x8000);
        assert!(device.vf_irq(0, 0).is_err());
        assert!(device.vf_irq(1, 0).is_ok());
        device.raise_vf_msi(1, 0).expect("raise vf1 after flr");
        assert_eq!(
            recorder.sent.lock().expect("sent").last().unwrap().data,
            0xB0
        );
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
        if skip_without_firmware("four_harts_run_and_echo_the_host_doorbell") {
            return;
        }
        let recorder = Arc::new(Recorder::default());
        let firmware = platform_firmware().unwrap();
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 0),
            recorder.clone(),
            RiscvSocOptions {
                firmware: Some(firmware),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();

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
    ) -> Option<RiscvSocDevice> {
        let firmware = platform_firmware()?;
        let guest_mem: Arc<dyn GuestMem> = guest.clone();
        Some(
            RiscvSocDevice::new_with_options(
                (1, 0, 1),
                recorder.clone(),
                RiscvSocOptions {
                    guest_mem: Some(guest_mem),
                    guest_size,
                    firmware: Some(firmware),
                    ..RiscvSocOptions::default()
                },
            )
            .unwrap(),
        )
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

    fn wait_for_done(device: &mut RiscvSocDevice) {
        wait_until(|| read_u64(device, WINDOW_OFFSET) == DONE_MAGIC);
    }

    fn queue_offset(queue: usize, field: u64) -> u64 {
        WINDOW_OFFSET + JOB_QUEUE_OFFSET + queue as u64 * JOB_QUEUE_STRIDE + field
    }

    #[allow(clippy::too_many_arguments)]
    fn write_queue_job(
        device: &mut RiscvSocDevice,
        queue: usize,
        slot: u32,
        op: u32,
        src: u64,
        dst: u64,
        len: u64,
        cookie: u64,
    ) {
        let base = queue_offset(
            queue,
            JOB_QUEUE_DESC_OFFSET + u64::from(slot & 15) * JOB_DESC_BYTES,
        );
        let words = [src, dst, len, cookie, u64::from(op), 0, 0, 0];
        for (index, word) in words.iter().enumerate() {
            write_mmio(device, base + index as u64 * 8, &word.to_le_bytes());
        }
    }

    fn publish_queue(device: &mut RiscvSocDevice, queue: usize, tail: u32) {
        write_mmio(
            device,
            queue_offset(queue, JOB_QUEUE_TAIL_OFFSET),
            &tail.to_le_bytes(),
        );
        write_mmio(
            device,
            JOB_DOORBELL_OFFSET + queue as u64 * 4,
            &1u32.to_le_bytes(),
        );
    }

    fn read_completion(
        device: &mut RiscvSocDevice,
        queue: usize,
        slot: u32,
    ) -> (u64, u64, u64, u32, u32) {
        let mut raw = [0u8; 32];
        assert!(device.mmio_read(
            queue_offset(
                queue,
                JOB_QUEUE_CMP_OFFSET + u64::from(slot & 15) * JOB_CMP_BYTES,
            ),
            &mut raw,
        ));
        let cookie = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let result = u64::from_le_bytes(raw[8..16].try_into().unwrap());
        let status = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        let packed = u64::from_le_bytes(raw[24..32].try_into().unwrap());
        (cookie, result, status, packed as u32, (packed >> 32) as u32)
    }

    fn wait_queue_completion(device: &mut RiscvSocDevice, queue: usize, target: u32) {
        wait_until(|| read_u32(device, queue_offset(queue, JOB_QUEUE_CMP_TAIL_OFFSET)) >= target);
    }

    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn sum_words(data: &[u8]) -> u64 {
        data.chunks_exact(8).fold(0u64, |sum, word| {
            sum.wrapping_add(u64::from_le_bytes(word.try_into().unwrap()))
        })
    }

    fn submit_inner(
        device: &mut RiscvSocDevice,
        queue: usize,
        op: u32,
        src: u64,
        dst: u64,
        len: u64,
        cookie: u64,
    ) -> (u64, u64, u64, u32, u32) {
        let tail = read_u32(device, queue_offset(queue, JOB_QUEUE_TAIL_OFFSET));
        let cmp = read_u32(device, queue_offset(queue, JOB_QUEUE_CMP_TAIL_OFFSET));
        write_queue_job(device, queue, tail, op, src, dst, len, cookie);
        publish_queue(device, queue, tail + 1);
        wait_queue_completion(device, queue, cmp + 1);
        read_completion(device, queue, cmp)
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
        assert_eq!(read_u32(&mut device, JOB_ID_OFFSET), JOB_ID);
        assert_eq!(read_u32(&mut device, JOB_VERSION_OFFSET), JOB_VERSION);
        assert_eq!(read_u64(&mut device, JOB_CAPS_OFFSET), JOB_CAPS);
        assert_eq!(read_u64(&mut device, JOB_QUEUE_BASE_OFFSET), JOB_QUEUE_BASE);
        assert_eq!(
            read_u32(&mut device, JOB_QUEUE_SIZE_OFFSET),
            JOB_QUEUE_BYTES as u32
        );
        assert_eq!(
            read_u32(&mut device, JOB_QUEUE_COUNT_OFFSET),
            JOB_QUEUE_COUNT as u32
        );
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
        let Some(mut device) = dma_device(&recorder, &guest, guest.len() as u64) else {
            return;
        };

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
        let Some(mut device) = dma_device(&recorder, &guest, 0x5_0000) else {
            return;
        };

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
            // Legacy metadata page.
            (0x1000, DMA_INNER_BASE, 16, DMA_OP_COPY_H2D, STATUS_ERANGE),
            // Inner job queue block.
            (
                0x1000,
                JOB_QUEUE_BASE,
                0x1000,
                DMA_OP_COPY_H2D,
                STATUS_ERANGE,
            ),
            (
                0x1000,
                JOB_QUEUE_BASE - 8,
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
        let Some(mut device) = dma_device(&recorder, &guest, guest.len() as u64) else {
            return;
        };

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

    #[test]
    fn inner_jobs_run_on_four_queues() {
        if skip_without_firmware("inner_jobs_run_on_four_queues") {
            return;
        }
        let recorder = Arc::new(Recorder::default());
        let firmware = platform_firmware().unwrap();
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 5),
            recorder.clone(),
            RiscvSocOptions {
                firmware: Some(firmware),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();
        wait_for_done(&mut device);

        program_msix(&mut device, 0, 0xFEE0_0000, 0x42, false);
        program_msix(&mut device, 1, 0xFEE0_1000, 0x43, false);
        enable_msix(&mut device);

        let len = 0x4000usize;
        let data: Vec<u8> = (0..len * HART_COUNT)
            .map(|index| (index.wrapping_mul(7) + 3) as u8)
            .collect();
        assert!(device.mmio_write(WINDOW_OFFSET + 0x1_0000, &data));

        for queue in 0..HART_COUNT {
            let src = DMA_INNER_BASE + 0x1_0000 + queue as u64 * len as u64;
            write_queue_job(
                &mut device,
                queue,
                0,
                JOB_OP_CHECKSUM64,
                src,
                0,
                len as u64,
                0x100 + queue as u64,
            );
            publish_queue(&mut device, queue, 1);
        }

        let mut workers = 0u32;
        for queue in 0..HART_COUNT {
            wait_queue_completion(&mut device, queue, 1);
            let (cookie, result, status, worker, seq) = read_completion(&mut device, queue, 0);
            assert_eq!(cookie, 0x100 + queue as u64);
            assert_eq!(status, u64::from(STATUS_OK));
            assert_eq!(result, sum_words(&data[queue * len..(queue + 1) * len]));
            assert_eq!(worker, queue as u32);
            assert_eq!(seq, 0);
            workers |= 1 << worker;
        }
        assert_eq!(workers, 0xf);
        wait_until(|| vector_count(&recorder, 1) >= 1);

        let copy_len = 0x1000u64;
        let copy_dst = DMA_INNER_BASE + 0x6_0000;
        let (_, _, status, worker, _) = submit_inner(
            &mut device,
            0,
            JOB_OP_COPY64,
            DMA_INNER_BASE + 0x1_0000,
            copy_dst,
            copy_len,
            0x200,
        );
        assert_eq!(status, u64::from(STATUS_OK));
        assert_eq!(worker, 0);

        let mut copied = vec![0u8; copy_len as usize];
        assert!(device.mmio_read(WINDOW_OFFSET + 0x6_0000, &mut copied));
        assert_eq!(copied, data[..copy_len as usize]);
    }

    #[test]
    fn endpoint_virtio_sram_and_multifunction_header() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new((1, 0, 11), recorder).unwrap();
        let sram = device.virtio_sram();
        assert_eq!(sram.base(), VIRTIO_SRAM_BASE);
        assert_eq!(sram.size(), VIRTIO_SRAM_SIZE as u64);
        sram.write_bulk(0x1000, b"virtio").unwrap();
        let mut data = [0u8; 6];
        sram.read_bulk(0x1000, &mut data).unwrap();
        assert_eq!(&data, b"virtio");

        assert_eq!(device.config_read(0x0e, 1) & 0x80, 0);
        device.set_multifunction();
        assert_eq!(device.config_read(0x0e, 1) & 0x80, 0x80);
    }

    fn tiny_inner_os_bundle() -> InnerOsBundle {
        InnerOsBundle {
            firmware: vec![0u8; 4],
            kernel: vec![0u8; 4],
            dtb: vec![0u8; 4],
            initrd: vec![0u8; 4],
        }
    }

    #[test]
    fn inner_os_uses_64m_and_limits_dma_to_the_shared_window() {
        let recorder = Arc::new(Recorder::default());
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 7),
            recorder,
            RiscvSocOptions {
                inner_os: Some(Arc::new(tiny_inner_os_bundle())),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();

        assert_eq!(
            device.dram.size(),
            INNER_OS_DRAM_SIZE as u64,
            "inner OS mode must use 64 MiB of DRAM"
        );
        assert_eq!(
            read_u32(&mut device, DMA_INNER_SIZE_OFFSET),
            INNER_OS_DMA_INNER_SIZE
        );
        assert_eq!(
            read_u64(&mut device, DMA_CAPS_OFFSET) >> 32,
            u64::from(INNER_OS_DMA_INNER_SIZE)
        );
        assert_eq!(read_u64(&mut device, DMA_INNER_BASE_OFFSET), DMA_INNER_BASE);
    }

    #[test]
    fn inner_os_rejects_images_that_overlap_or_do_not_fit() {
        let recorder: Arc<dyn MsiSender> = Arc::new(Recorder::default());
        let mut overlapping = tiny_inner_os_bundle();
        overlapping.firmware = vec![0u8; (INNER_OS_KERNEL_ADDR - INNER_OS_FW_ADDR + 4) as usize];
        let error = RiscvSocDevice::new_with_options(
            (1, 0, 8),
            Arc::clone(&recorder),
            RiscvSocOptions {
                inner_os: Some(Arc::new(overlapping)),
                ..RiscvSocOptions::default()
            },
        )
        .err()
        .expect("overlapping images must be rejected");
        assert!(format!("{error}").contains("overlap"));

        let mut empty = tiny_inner_os_bundle();
        empty.kernel.clear();
        let error = RiscvSocDevice::new_with_options(
            (1, 0, 9),
            recorder,
            RiscvSocOptions {
                inner_os: Some(Arc::new(empty)),
                ..RiscvSocOptions::default()
            },
        )
        .err()
        .expect("empty images must be rejected");
        assert!(format!("{error}").contains("empty"));
    }

    #[test]
    #[ignore = "requires RHETSIM_INNER_OS_DIR with a built inner OS bundle"]
    fn inner_os_boots_to_init() {
        let dir = std::env::var("RHETSIM_INNER_OS_DIR")
            .expect("set RHETSIM_INNER_OS_DIR to an inner OS bundle directory");
        let bundle = Arc::new(InnerOsBundle::load(std::path::Path::new(&dir)).unwrap());
        let log = std::env::temp_dir().join(format!(
            "rhetsim-inner-os-{}-{}.log",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&log);
        let _device = RiscvSocDevice::new_with_options(
            (1, 0, 10),
            Arc::new(Recorder::default()),
            RiscvSocOptions {
                inner_os: Some(bundle),
                inner_uart_log: Some(log.clone()),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let output = std::fs::read(&log).unwrap_or_default();
            if output
                .windows(b"RHETSIM_INIT_OK".len())
                .any(|window| window == b"RHETSIM_INIT_OK")
            {
                break;
            }
            if Instant::now() >= deadline {
                let text = String::from_utf8_lossy(&output);
                let tail: String = text.chars().rev().take(4000).collect::<String>();
                let tail: String = tail.chars().rev().collect();
                panic!("inner OS did not reach /init; last UART output:\n{tail}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    #[ignore = "requires RHETSIM_INNER_OS_DIR with an M5-D bundle"]
    fn m5d_service_ready() {
        let dir = std::env::var("RHETSIM_INNER_OS_DIR")
            .expect("set RHETSIM_INNER_OS_DIR to an M5-D bundle directory");
        let bundle = Arc::new(InnerOsBundle::load(std::path::Path::new(&dir)).unwrap());
        let log = std::env::temp_dir().join(format!(
            "rhetsim-m5d-{}-{}.log",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&log);
        let _device = RiscvSocDevice::new_with_options(
            (1, 0, 12),
            Arc::new(Recorder::default()),
            RiscvSocOptions {
                inner_os: Some(bundle),
                inner_uart_log: Some(log.clone()),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(180);
        let markers: [&[u8]; 2] = [b"RHETSIM_INIT_OK", b"M5D_SERVICE_READY"];
        loop {
            let output = std::fs::read(&log).unwrap_or_default();
            let ready = markers
                .iter()
                .all(|marker| output.windows(marker.len()).any(|window| window == *marker));
            if ready {
                break;
            }
            if Instant::now() >= deadline {
                let text = String::from_utf8_lossy(&output);
                let tail: String = text.chars().rev().take(4000).collect::<String>();
                let tail: String = tail.chars().rev().collect();
                panic!("M5-D service did not start; last UART output:\n{tail}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn inner_jobs_validate_descriptors() {
        if skip_without_firmware("inner_jobs_validate_descriptors") {
            return;
        }
        let recorder = Arc::new(Recorder::default());
        let firmware = platform_firmware().unwrap();
        let mut device = RiscvSocDevice::new_with_options(
            (1, 0, 6),
            recorder,
            RiscvSocOptions {
                firmware: Some(firmware),
                ..RiscvSocOptions::default()
            },
        )
        .unwrap();
        wait_for_done(&mut device);

        let safe = DMA_INNER_BASE + 0x1_0000;
        let cases = [
            (9, safe, 0, 0x1000, STATUS_EOPNOTSUPP),
            (JOB_OP_CHECKSUM64, safe, 0, 0, STATUS_EINVAL),
            (JOB_OP_CHECKSUM64, safe, 0, 4, STATUS_EINVAL),
            (
                JOB_OP_CHECKSUM64,
                DMA_INNER_BASE - 8,
                0,
                0x1000,
                STATUS_ERANGE,
            ),
            (JOB_OP_COPY64, safe, JOB_QUEUE_BASE, 0x1000, STATUS_ERANGE),
            (JOB_OP_COPY64, safe, JOB_QUEUE_BASE - 8, 16, STATUS_ERANGE),
        ];

        for (index, (op, src, dst, len, code)) in cases.iter().enumerate() {
            let (_, result, status, worker, seq) =
                submit_inner(&mut device, 0, *op, *src, *dst, *len, index as u64);
            assert_eq!(result, 0);
            assert_eq!(status, u64::from(*code), "case {index}");
            assert_eq!(worker, 0);
            assert_eq!(seq, index as u32);
        }

        let word = 0x1122_3344_5566_7788u64;
        write_mmio(&mut device, WINDOW_OFFSET + 0x1_0000, &word.to_le_bytes());
        let (_, result, status, _, _) =
            submit_inner(&mut device, 0, JOB_OP_CHECKSUM64, safe, 0, 8, 0x99);
        assert_eq!(status, u64::from(STATUS_OK));
        assert_eq!(result, word);
    }

    #[test]
    fn run_gate_tracks_phases_epochs_and_slices() {
        let gate = DpuRunGate::new();
        assert_eq!(gate.phase(), RunGatePhase::Running);
        gate.suspend();
        assert_eq!(gate.phase(), RunGatePhase::Paused);
        gate.resume();
        assert_eq!(gate.phase(), RunGatePhase::Running);
        gate.quiesce();
        assert_eq!(gate.phase(), RunGatePhase::Quiesced);

        let epoch = gate.reset_epoch();
        gate.request_reset();
        assert_eq!(gate.reset_epoch(), epoch + 1);

        assert_eq!(gate.exec_slices(), 0);
        gate.record_slice();
        assert_eq!(gate.exec_slices(), 1);
    }

    #[test]
    fn run_gate_pauses_and_resumes_inner_harts() {
        fn wait_for(timeout: Duration, condition: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if condition() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            condition()
        }

        let recorder = Arc::new(Recorder::default());
        let gate = Arc::new(DpuRunGate::new());
        let device = RiscvSocDevice::new_with_options(
            (1, 0, 9),
            recorder,
            RiscvSocOptions {
                run_gate: Some(Arc::clone(&gate)),
                ..RiscvSocOptions::default()
            },
        )
        .expect("device");
        assert!(
            wait_for(Duration::from_secs(5), || gate.exec_slices() > 0),
            "harts should run by default"
        );

        gate.suspend();
        thread::sleep(Duration::from_millis(300));
        let paused_a = gate.exec_slices();
        thread::sleep(Duration::from_millis(300));
        let paused_b = gate.exec_slices();
        assert_eq!(paused_a, paused_b, "paused harts must not retire slices");

        gate.resume();
        assert!(
            wait_for(Duration::from_secs(5), || gate.exec_slices() > paused_b),
            "resumed harts should keep retiring slices"
        );
        drop(device);
    }
}
