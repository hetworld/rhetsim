//! Boot-time machine for an active child domain (F1.9.2a).
//!
//! The generic Realizer hands child CPUs back as `Box<dyn Unit>`, which has no
//! PC/image/time API. The boot path therefore builds the small fixed child
//! machine directly from the child `DomainView`, mirroring the root boot
//! machine. Boundary side views stay boxed and are installed through the
//! object-safe `Unit` APIs.

use crate::{
    build_boot_dram, build_boot_uart, cfg_riscv_cpu_type, cfg_u64, cfg_usize, next_idle_delta,
    realize_boot_unit, BootBoundaryViewHandle, BootUart,
};
use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;
use rhetsim_component::registry::DomainPath;
use rhetsim_component::ScopeId;
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::irq::IrqSink;
use rhetsim_core::mem::{MemAttrs, MemTarget};
use rhetsim_core::mem_handle::UnitMemTarget;
use rhetsim_cpu_riscv::{RiscvCpu, RiscvIrqLine};
use rhetsim_dtb::{DtbBuilder, DtbOptions, RiscvProfileSource};
use rhetsim_fdt::{patch_chosen_bytes, ChosenPatch, Fdt};
use rhetsim_intc_clint::{Clint, ClintLine};
use rhetsim_intc_plic::{Plic, PlicContextLine};
use rhetsim_manifest::boot_plan::domain_dram;
use rhetsim_manifest::{BootAssetKind, BootDesc, DomainBootPlan, DomainView};
use std::path::Path;
use std::sync::Arc;
use tracing::info;

/// Boot assets of one active child, read/generated once before the reboot loop.
pub(crate) struct ChildBootAssets {
    pub(crate) firmware: Vec<u8>,
    pub(crate) firmware_addr: u64,
    pub(crate) kernel: Option<Vec<u8>>,
    pub(crate) kernel_addr: Option<u64>,
    pub(crate) dtb: Vec<u8>,
    pub(crate) dtb_addr: u64,
    pub(crate) dtb_generated: bool,
    pub(crate) initrd: Option<Vec<u8>>,
    pub(crate) initrd_addr: Option<u64>,
}

impl ChildBootAssets {
    /// Bare-metal child: firmware only, `a1 = 0`.
    #[allow(dead_code)] // Used by unit tests; production assets come from the plan.
    pub(crate) fn bare_metal(firmware: Vec<u8>, firmware_addr: u64) -> Self {
        Self {
            firmware,
            firmware_addr,
            kernel: None,
            kernel_addr: None,
            dtb: Vec::new(),
            dtb_addr: 0,
            dtb_generated: false,
            initrd: None,
            initrd_addr: None,
        }
    }
}

/// One bare-metal active child machine.
pub(crate) struct ChildMachine {
    /// Child domain path.
    pub(crate) path: DomainPath,
    /// Scope that gates execution.
    pub(crate) scope: ScopeId,
    /// Child harts, one per CPU unit in declaration order.
    pub(crate) cpus: Vec<RiscvCpu>,
    /// Child CLINT.
    pub(crate) clint: Arc<Clint>,
    /// Child console UART.
    pub(crate) uart: BootUart,
    /// Retired instructions since this machine was built.
    pub(crate) steps: u64,
    dram_base: u64,
    dram_size: u64,
    mem_base: u64,
    halted_logged: bool,
}

impl ChildMachine {
    /// Build the fixed child machine: CPU, DRAM, CLINT, PLIC, UART and the
    /// domain's child-side boundary views.
    pub(crate) fn build(
        view: &DomainView<'_>,
        boot: &BootDesc,
        views: &[BootBoundaryViewHandle],
        scope: ScopeId,
        manifest_dir: &Path,
        jit: bool,
    ) -> Result<Self, String> {
        let path = view.path().clone();
        let cpu_descs: Vec<_> = view.units_of_kind("rhetsim-cpu-riscv").collect();
        if cpu_descs.is_empty() {
            return Err(format!("child '{}' has no CPU", path.as_str()));
        }
        let hart_count = cpu_descs.len();
        let dram_desc = view
            .first_of_kind("rhetsim-mem-dram")
            .ok_or_else(|| format!("child '{}' has no DRAM", path.as_str()))?;
        let clint_desc = view
            .first_of_kind("rhetsim-intc-clint")
            .ok_or_else(|| format!("child '{}' has no CLINT", path.as_str()))?;
        let plic_desc = view
            .first_of_kind("rhetsim-intc-plic")
            .ok_or_else(|| format!("child '{}' has no PLIC", path.as_str()))?;
        let uart_desc = view
            .first_of_kind("rhetsim-io-uart")
            .ok_or_else(|| format!("child '{}' has no UART", path.as_str()))?;

        let dram_base = cfg_u64(&dram_desc.config, "base", 0x8000_0000);
        let dram_size = dram_desc
            .config
            .get("size")
            .and_then(|value| value.as_u64())
            .or_else(|| {
                dram_desc
                    .config
                    .get("size_mb")
                    .and_then(|value| value.as_u64())
                    .map(|mb| mb.saturating_mul(1024 * 1024))
            })
            .unwrap_or(64 * 1024 * 1024);
        let clint_base = view
            .target_base(&clint_desc.id)
            .unwrap_or_else(|| cfg_u64(&clint_desc.config, "base", 0x0200_0000));
        let plic_base = view
            .target_base(&plic_desc.id)
            .unwrap_or_else(|| cfg_u64(&plic_desc.config, "base", 0x0c00_0000));
        let uart_base = view
            .target_base(&uart_desc.id)
            .unwrap_or_else(|| cfg_u64(&uart_desc.config, "base", 0x1000_0000));
        let bus_id = view
            .buses()
            .iter()
            .find_map(|bus| match bus {
                rhetsim_manifest::BusDesc::Mem { id, .. } => Some(id.clone()),
                _ => None,
            })
            .ok_or_else(|| format!("child '{}' has no memory bus", path.as_str()))?;

        let (dram_target, dram_host) = build_boot_dram(
            dram_desc,
            dram_size as usize,
            dram_base,
            &path,
            manifest_dir,
        )?;
        let uart_shift = cfg_u64(&uart_desc.config, "reg_shift", 0) as u32;
        let uart = build_boot_uart(
            Some(uart_desc),
            &uart_desc.id,
            uart_shift,
            &path,
            manifest_dir,
        )?;

        let clint_harts = cfg_usize(&clint_desc.config, "num_harts", hart_count).max(hart_count);
        let clint = Arc::new(Clint::new(
            path.qualify(&clint_desc.id).as_str(),
            clint_harts,
            clint_base,
        ));
        let plic_sources = cfg_usize(&plic_desc.config, "num_sources", 64);
        let plic_contexts =
            cfg_usize(&plic_desc.config, "num_contexts", hart_count * 2).max(hart_count * 2);
        let plic = Arc::new(Plic::new(
            path.qualify(&plic_desc.id).as_str(),
            plic_sources,
            plic_contexts,
            plic_base,
        ));

        let mut bus = MemBus::new(&bus_id);
        bus.map(Arc::clone(&dram_target), dram_base, MemAttrs::rw(), None)
            .map_err(|error| format!("child DRAM map: {error}"))?;
        bus.map(
            Arc::clone(&clint) as Arc<dyn MemTarget>,
            clint_base,
            MemAttrs::rw(),
            None,
        )
        .map_err(|error| format!("child CLINT map: {error}"))?;
        bus.map(
            Arc::clone(&plic) as Arc<dyn MemTarget>,
            plic_base,
            MemAttrs::rw(),
            None,
        )
        .map_err(|error| format!("child PLIC map: {error}"))?;
        bus.map(uart.target.clone(), uart_base, MemAttrs::rw(), None)
            .map_err(|error| format!("child UART map: {error}"))?;

        if let Some(irq) = view.irq_number(&uart_desc.id) {
            uart.realize_irq(Arc::clone(&plic) as Arc<dyn IrqSink>, irq)?;
        }

        let forbidden = [
            (dram_base, dram_size),
            (
                clint_base,
                view.target_window(&clint_desc.id).unwrap_or(0x1000),
            ),
            (
                plic_base,
                view.target_window(&plic_desc.id).unwrap_or(0x1000),
            ),
            (
                uart_base,
                view.target_window(&uart_desc.id).unwrap_or(0x1000),
            ),
        ];
        let plic_id = path.qualify(&plic_desc.id);
        for handle in views {
            if handle.bus != bus_id {
                return Err(format!(
                    "child '{}' boundary view '{}' targets bus '{}' but the child has '{}'",
                    path.as_str(),
                    handle.view_id,
                    handle.bus,
                    bus_id
                ));
            }
            let end = handle
                .window_base
                .checked_add(handle.window_size)
                .ok_or_else(|| {
                    format!(
                        "child '{}' boundary view '{}' window overflows u64",
                        path.as_str(),
                        handle.view_id
                    )
                })?;
            for (base, size) in forbidden {
                let device_end = base.saturating_add(size);
                if handle.window_base < device_end && base < end {
                    return Err(format!(
                        "child '{}' boundary view '{}' window [0x{:x}..0x{end:x}) overlaps [0x{base:x}..0x{device_end:x})",
                        path.as_str(),
                        handle.view_id,
                        handle.window_base
                    ));
                }
            }
            let irq = match (handle.irq, handle.irq_sink.as_ref()) {
                (Some(line), Some(sink)) => {
                    if sink != &plic_id {
                        return Err(format!(
                            "child '{}' boundary view '{}': irq sink '{}' must be '{}'",
                            path.as_str(),
                            handle.view_id,
                            sink,
                            plic_id
                        ));
                    }
                    Some((Arc::clone(&plic) as Arc<dyn IrqSink>, line))
                }
                (Some(_), None) => {
                    return Err(format!(
                        "child '{}' boundary view '{}' has an IRQ line but no sink",
                        path.as_str(),
                        handle.view_id
                    ));
                }
                _ => None,
            };
            realize_boot_unit(&handle.unit, None, irq)?;
            let target: Arc<dyn MemTarget> = Arc::new(UnitMemTarget::new(Arc::clone(&handle.unit)));
            bus.map(target, handle.window_base, MemAttrs::rw(), None)
                .map_err(|error| {
                    format!(
                        "child '{}' boundary view '{}' map: {error}",
                        path.as_str(),
                        handle.view_id
                    )
                })?;
        }

        let bus = Arc::new(bus);
        let (dram_ptr, host_base, host_size) = dram_host.host_info();
        let mut cpus = Vec::with_capacity(hart_count);
        let mut shared_mem_base = None;
        for (hart, desc) in cpu_descs.iter().enumerate() {
            let cpu_type = cfg_riscv_cpu_type(&desc.config)?;
            let hart_mem_base = cfg_u64(&desc.config, "mem_base", dram_base);
            match shared_mem_base {
                None => shared_mem_base = Some(hart_mem_base),
                Some(existing) if existing != hart_mem_base => {
                    return Err(format!(
                        "child '{}': CPU '{}' mem_base 0x{hart_mem_base:x} differs from the first CPU mem_base 0x{existing:x}",
                        path.as_str(),
                        desc.id
                    ));
                }
                Some(_) => {}
            }
            let mut cpu = RiscvCpu::with_bus_type(
                path.qualify(&desc.id).as_str(),
                Arc::clone(&bus),
                hart_mem_base,
                cpu_type,
            );
            let time_clint = Arc::clone(&clint);
            cpu.set_time_source(Arc::new(move || time_clint.mtime()));
            cpu.set_hartid(hart as u64);
            cpu.set_initiator(hart as u32);
            cpu.set_irq_line(
                RiscvIrqLine::MTimer,
                Arc::new(ClintLine::new(Arc::clone(&clint), hart, true)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::MSoft,
                Arc::new(ClintLine::new(Arc::clone(&clint), hart, false)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::MExt,
                Arc::new(PlicContextLine::new(Arc::clone(&plic), hart * 2)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::SExt,
                Arc::new(PlicContextLine::new(Arc::clone(&plic), hart * 2 + 1)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::SSoft,
                Arc::new(ClintLine::new_supervisor_soft(Arc::clone(&clint), hart)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::STimer,
                Arc::new(ClintLine::new_supervisor_timer(Arc::clone(&clint), hart)),
            );
            if !jit {
                cpu.set_jit_enabled(false);
            }
            cpu.set_dram_direct(dram_ptr, host_base, host_size);
            cpus.push(cpu);
        }
        let mem_base = shared_mem_base.expect("at least one CPU was checked above");
        // Prove the BootDesc is the asset authority for this machine even when
        // the caller pre-resolved the path.
        if boot.firmware.is_none() {
            return Err(format!(
                "child '{}' boot has no firmware path",
                path.as_str()
            ));
        }

        Ok(Self {
            path,
            scope,
            cpus,
            clint,
            uart,
            steps: 0,
            dram_base,
            dram_size,
            mem_base,
            halted_logged: false,
        })
    }

    /// Load raw or ELF firmware into child DRAM and set the entry PC/registers.
    pub(crate) fn load_firmware(&mut self, data: &[u8], addr: Option<u64>) -> Result<u64, String> {
        let entry = if data.len() >= 4 && &data[..4] == b"\x7fELF" {
            let elf = Elf::parse(data).map_err(|error| {
                format!(
                    "child '{}': failed to parse firmware ELF: {error}",
                    self.path.as_str()
                )
            })?;
            for phdr in &elf.program_headers {
                if phdr.p_type != PT_LOAD || phdr.p_filesz == 0 {
                    continue;
                }
                let file_end = (phdr.p_offset as usize)
                    .checked_add(phdr.p_filesz as usize)
                    .ok_or_else(|| "child ELF segment offset overflows".to_string())?;
                if file_end > data.len() {
                    return Err(format!(
                        "child '{}': ELF PT_LOAD segment exceeds file size",
                        self.path.as_str()
                    ));
                }
                let vaddr = phdr.p_vaddr;
                let seg_end = vaddr
                    .checked_add(phdr.p_memsz)
                    .ok_or_else(|| "child ELF segment address overflows".to_string())?;
                if vaddr < self.dram_base || seg_end > self.dram_base.saturating_add(self.dram_size)
                {
                    return Err(format!(
                        "child '{}': ELF segment [0x{vaddr:x}..0x{seg_end:x}) is outside child DRAM",
                        self.path.as_str()
                    ));
                }
                let offset = vaddr.checked_sub(self.mem_base).ok_or_else(|| {
                    format!(
                        "child '{}': ELF segment 0x{vaddr:x} is below CPU mem_base 0x{:x}",
                        self.path.as_str(),
                        self.mem_base
                    )
                })?;
                let seg = &data[phdr.p_offset as usize..file_end];
                self.cpus[0].load_binary(seg, offset);
            }
            elf.entry
        } else {
            let load_addr = addr.unwrap_or(self.dram_base);
            let end = load_addr
                .checked_add(data.len() as u64)
                .ok_or_else(|| "child firmware address overflows".to_string())?;
            if load_addr < self.dram_base || end > self.dram_base.saturating_add(self.dram_size) {
                return Err(format!(
                    "child '{}': firmware [0x{load_addr:x}..0x{end:x}) is outside child DRAM",
                    self.path.as_str()
                ));
            }
            let offset = load_addr.checked_sub(self.mem_base).ok_or_else(|| {
                format!(
                    "child '{}': firmware 0x{load_addr:x} is below CPU mem_base 0x{:x}",
                    self.path.as_str(),
                    self.mem_base
                )
            })?;
            self.cpus[0].load_binary(data, offset);
            load_addr
        };
        if entry < self.dram_base || entry >= self.dram_base.saturating_add(self.dram_size) {
            return Err(format!(
                "child '{}': entry 0x{entry:x} is outside child DRAM",
                self.path.as_str()
            ));
        }
        self.cpus[0].set_reg(10, 0); // a0 = hartid
        self.cpus[0].set_reg(11, 0); // a1 = DTB (deferred)
        self.cpus[0].set_pc(entry);
        Ok(entry)
    }

    fn checked_range(&self, addr: u64, len: usize, label: &str) -> Result<(u64, u64), String> {
        let end = addr
            .checked_add(len as u64)
            .ok_or_else(|| format!("child '{}': {label} address overflows", self.path.as_str()))?;
        let dram_end = self.dram_base.saturating_add(self.dram_size);
        if addr < self.dram_base || end > dram_end {
            return Err(format!(
                "child '{}': {label} [0x{addr:x}..0x{end:x}) is outside child DRAM 0x{:x}..0x{dram_end:x}",
                self.path.as_str(),
                self.dram_base
            ));
        }
        if addr < self.mem_base {
            return Err(format!(
                "child '{}': {label} 0x{addr:x} is below CPU mem_base 0x{:x}",
                self.path.as_str(),
                self.mem_base
            ));
        }
        Ok((addr, end))
    }

    fn load_raw_at(&mut self, data: &[u8], addr: u64, label: &str) -> Result<(), String> {
        if data.is_empty() {
            return Err(format!("child '{}': {label} is empty", self.path.as_str()));
        }
        self.checked_range(addr, data.len(), label)?;
        self.cpus[0].load_binary(data, addr - self.mem_base);
        Ok(())
    }

    fn load_dtb_at(&mut self, data: &[u8], addr: u64) -> Result<(), String> {
        if data.len() < 40 || &data[..4] != b"\xd0\x0d\xfe\xed" {
            return Err(format!(
                "child '{}': child DTB has an invalid header",
                self.path.as_str()
            ));
        }
        let totalsize = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        if totalsize < 40 || totalsize > data.len() {
            return Err(format!(
                "child '{}': child DTB totalsize {totalsize} exceeds {} bytes",
                self.path.as_str(),
                data.len()
            ));
        }
        self.load_raw_at(data, addr, "DTB")
    }

    fn check_asset_ranges(&self, assets: &ChildBootAssets) -> Result<(), String> {
        let (start, end) =
            self.checked_range(assets.firmware_addr, assets.firmware.len(), "firmware")?;
        let mut ranges = vec![("firmware", start, end)];
        if let (Some(kernel), Some(addr)) = (&assets.kernel, assets.kernel_addr) {
            let (start, end) = self.checked_range(addr, kernel.len(), "kernel")?;
            ranges.push(("kernel", start, end));
        }
        if !assets.dtb.is_empty() {
            let (start, end) = self.checked_range(assets.dtb_addr, assets.dtb.len(), "DTB")?;
            ranges.push(("DTB", start, end));
        }
        if let (Some(initrd), Some(addr)) = (&assets.initrd, assets.initrd_addr) {
            let (start, end) = self.checked_range(addr, initrd.len(), "initrd")?;
            ranges.push(("initrd", start, end));
        }
        for (index, (label_a, start_a, end_a)) in ranges.iter().enumerate() {
            for (label_b, start_b, end_b) in ranges.iter().skip(index + 1) {
                if start_a < end_b && start_b < end_a {
                    return Err(format!(
                        "child '{}': {label_a} and {label_b} ranges overlap",
                        self.path.as_str()
                    ));
                }
            }
        }

        // Stock fw_jump copies the FDT to firmware_addr + 0x2200000 and pads
        // it with 4 KiB; keep that landing zone clear unless the DTB is
        // already placed there.
        if !assets.dtb.is_empty() {
            let landing = assets.firmware_addr.saturating_add(0x0220_0000);
            if assets.dtb_addr != landing {
                let landing_end = landing.saturating_add(assets.dtb.len() as u64 + 0x1000);
                for (label, start, end) in &ranges {
                    if *label == "DTB" {
                        continue;
                    }
                    if *start < landing_end && landing < *end {
                        return Err(format!(
                            "child '{}': {label} overlaps the OpenSBI FDT landing zone 0x{landing:x}..0x{landing_end:x}",
                            self.path.as_str()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn boot_harts(&mut self, entry: u64, dtb_addr: u64) {
        for (hart, cpu) in self.cpus.iter_mut().enumerate() {
            cpu.set_reg(10, hart as u64);
            cpu.set_reg(11, dtb_addr);
            cpu.set_pc(entry);
        }
    }

    fn load_linux(&mut self, assets: &ChildBootAssets) -> Result<u64, String> {
        self.check_asset_ranges(assets)?;
        let entry = self.load_firmware(&assets.firmware, Some(assets.firmware_addr))?;
        if let (Some(kernel), Some(addr)) = (&assets.kernel, assets.kernel_addr) {
            self.load_raw_at(kernel, addr, "kernel")?;
        }
        self.load_dtb_at(&assets.dtb, assets.dtb_addr)?;
        if let (Some(initrd), Some(addr)) = (&assets.initrd, assets.initrd_addr) {
            self.load_raw_at(initrd, addr, "initrd")?;
        }
        self.boot_harts(entry, assets.dtb_addr);
        Ok(entry)
    }

    /// Load the child's boot assets. Linux children go through OpenSBI with
    /// `a1 = DTB`; bare-metal children keep `a1 = 0`.
    pub(crate) fn boot(&mut self, assets: &ChildBootAssets) -> Result<u64, String> {
        if assets.kernel.is_some() {
            self.load_linux(assets)
        } else {
            let entry = self.load_firmware(&assets.firmware, Some(assets.firmware_addr))?;
            self.boot_harts(entry, 0);
            Ok(entry)
        }
    }

    /// Advance the child CLINT.
    pub(crate) fn tick(&mut self, ticks: u64) {
        self.clint.tick(ticks);
    }

    /// Account virtual time for parked harts and let pending IRQs wake them.
    pub(crate) fn wake_idle_harts(&mut self, ticks: u64) {
        for cpu in &mut self.cpus {
            if !cpu.is_halted() && cpu.is_waiting_for_interrupt() {
                cpu.advance_idle_time(ticks);
                cpu.wake_from_wfi();
            }
        }
    }

    /// Execute up to `budget` instructions across child harts.
    pub(crate) fn exec(&mut self, budget: u64) -> Result<u64, String> {
        let mut retired = 0u64;
        for cpu in &mut self.cpus {
            if cpu.is_halted() || cpu.is_waiting_for_interrupt() {
                continue;
            }
            retired += cpu.exec(budget).map_err(|error| error.to_string())?;
        }
        self.steps = self.steps.saturating_add(retired);
        Ok(retired)
    }

    /// Earliest child timer deadline relative to the child CLINT.
    pub(crate) fn next_timer_delta(&self) -> Option<u64> {
        next_idle_delta(&self.clint, &self.cpus, None)
    }

    /// Drain child UART output.
    pub(crate) fn drain_uart(&mut self) -> Vec<u8> {
        self.uart.console.take_output()
    }

    /// Whether every child hart is halted or parked in WFI.
    pub(crate) fn is_idle(&self) -> bool {
        self.cpus
            .iter()
            .all(|cpu| cpu.is_halted() || cpu.is_waiting_for_interrupt())
    }

    /// Whether every child hart is halted.
    pub(crate) fn all_halted(&self) -> bool {
        self.cpus.iter().all(RiscvCpu::is_halted)
    }

    /// Log one halted line per boot when the child stops.
    pub(crate) fn log_halt_if_needed(&mut self) {
        if !self.halted_logged && self.all_halted() {
            self.halted_logged = true;
            tracing::info!(
                target: "boot",
                "child {} halted (steps={})",
                self.path.as_str(),
                self.steps
            );
        }
    }
}

/// Prepare the child DTB: patch an explicit blob or generate one from the
/// child `DomainView`.
pub(crate) fn prepare_child_dtb(
    view: &DomainView<'_>,
    explicit: Option<&[u8]>,
    bootargs: &str,
    initrd: Option<(u64, u64)>,
    dtb_addr: u64,
) -> Result<Vec<u8>, String> {
    let cpus = view.units_of_kind("rhetsim-cpu-riscv").count();
    if let Some(data) = explicit {
        let nodes = rhetsim_manifest::dtb::count_cpu_nodes_bytes(data)
            .map_err(|error| format!("child DTB: {error}"))?;
        if nodes != cpus {
            return Err(format!(
                "child DTB has {nodes} CPU node(s) but the domain has {cpus}"
            ));
        }
        return patch_chosen_bytes(
            data,
            &ChosenPatch {
                bootargs: Some(bootargs.to_string()),
                initrd: Some(initrd.unwrap_or((0, 0))),
            },
        )
        .map_err(|error| format!("child DTB: {error}"));
    }

    let mut manifest = view.to_manifest();
    for unit in &mut manifest.units {
        if unit.kind != "rhetsim-cpu-riscv" {
            continue;
        }
        if !unit.config.is_object() {
            unit.config = serde_json::json!({});
        }
        let config = unit
            .config
            .as_object_mut()
            .expect("config was normalized above");
        if !config.contains_key("cpu_type") && !config.contains_key("isa") {
            config.insert(
                "cpu_type".to_string(),
                serde_json::Value::String("rhetsim-rv64imac".to_string()),
            );
        }
    }
    let uart = view
        .first_of_kind("rhetsim-io-uart")
        .ok_or_else(|| "child DTB generation requires a UART".to_string())?;
    let options = DtbOptions {
        model: "rhetsim,riscv-virt".to_string(),
        compatible: "riscv-virtio".to_string(),
        bootargs: Some(bootargs.to_string()),
        initrd,
        uart_irq: view.irq_number(&uart.id).unwrap_or(10),
        include_test: false,
        dtb_addr: Some(dtb_addr),
        ..DtbOptions::default()
    };
    let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
        .map_err(|error| format!("child DTB: {error}"))?
        .options(options)
        .build()
        .map_err(|error| format!("child DTB: {error}"))?;
    Fdt::parse(&bytes).map_err(|error| format!("child DTB: {error}"))?;
    Ok(bytes)
}

fn child_asset_path(
    plan: &DomainBootPlan,
    kind: BootAssetKind,
) -> Result<std::path::PathBuf, String> {
    plan.asset(kind)
        .and_then(|asset| asset.resolved_path.clone())
        .ok_or_else(|| format!("child {} asset has no path", kind.name()))
}

fn child_asset_addr(plan: &DomainBootPlan, kind: BootAssetKind, default: u64) -> u64 {
    plan.asset(kind)
        .and_then(|asset| asset.addr)
        .unwrap_or(default)
}

fn read_child_asset(plan: &DomainBootPlan, kind: BootAssetKind) -> Result<Vec<u8>, String> {
    let path = child_asset_path(plan, kind)?;
    std::fs::read(&path).map_err(|error| {
        format!(
            "Failed to read child {} '{}': {error}",
            kind.name(),
            path.display()
        )
    })
}

/// Resolve firmware/kernel/DTB/initrd bytes and addresses for one active
/// child. Files are read once, before the reboot loop.
pub(crate) fn resolve_child_boot_assets(
    view: &DomainView<'_>,
    plan: &DomainBootPlan,
) -> Result<ChildBootAssets, String> {
    let boot = view
        .boot()
        .ok_or_else(|| format!("child '{}' has no boot description", view.path().as_str()))?;
    let (dram_base, _dram_size) = domain_dram(view);

    let firmware_addr = child_asset_addr(plan, BootAssetKind::Firmware, dram_base);
    let firmware = read_child_asset(plan, BootAssetKind::Firmware)?;
    info!(
        target: "loader",
        "  child '{}' firmware {} bytes -> 0x{:08X}",
        view.path().as_str(),
        firmware.len(),
        firmware_addr
    );

    let kernel_addr = boot
        .kernel
        .as_ref()
        .map(|_| child_asset_addr(plan, BootAssetKind::Kernel, dram_base + 0x0020_0000));
    let kernel = boot
        .kernel
        .as_ref()
        .map(|_| read_child_asset(plan, BootAssetKind::Kernel))
        .transpose()?;
    if let (Some(kernel), Some(addr)) = (&kernel, kernel_addr) {
        info!(
            target: "loader",
            "  child '{}' kernel {} bytes -> 0x{:08X}",
            view.path().as_str(),
            kernel.len(),
            addr
        );
    }

    let initrd_addr = boot
        .initrd
        .as_ref()
        .map(|_| child_asset_addr(plan, BootAssetKind::Initrd, dram_base + 0x0300_0000));
    let initrd = boot
        .initrd
        .as_ref()
        .map(|_| read_child_asset(plan, BootAssetKind::Initrd))
        .transpose()?;
    let initrd_range = match (&initrd, initrd_addr) {
        (Some(initrd), Some(addr)) => {
            let end = addr.checked_add(initrd.len() as u64).ok_or_else(|| {
                format!("child '{}': initrd address overflows", view.path().as_str())
            })?;
            info!(
                target: "loader",
                "  child '{}' initrd {} bytes -> 0x{:08X}..0x{:08X}",
                view.path().as_str(),
                initrd.len(),
                addr,
                end
            );
            Some((addr, end))
        }
        _ => None,
    };

    let dtb_addr = child_asset_addr(plan, BootAssetKind::Dtb, dram_base + 0x0200_0000);
    let explicit_dtb = boot
        .dtb
        .as_ref()
        .map(|_| read_child_asset(plan, BootAssetKind::Dtb))
        .transpose()?;
    let dtb_generated = kernel.is_some() && explicit_dtb.is_none();
    let dtb = if kernel.is_some() {
        let bootargs = boot
            .append
            .clone()
            .filter(|append| !append.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "earlycon=sbi console=ttyS0 printk.time=1 rhetsim.domain={}",
                    view.path().as_str()
                )
            });
        let dtb = prepare_child_dtb(
            view,
            explicit_dtb.as_deref(),
            &bootargs,
            initrd_range,
            dtb_addr,
        )?;
        info!(
            target: "loader",
            "  child '{}' DTB {} bytes -> 0x{:08X} ({})",
            view.path().as_str(),
            dtb.len(),
            dtb_addr,
            if dtb_generated { "generated" } else { "manifest" }
        );
        dtb
    } else {
        Vec::new()
    };

    Ok(ChildBootAssets {
        firmware,
        firmware_addr,
        kernel,
        kernel_addr,
        dtb,
        dtb_addr,
        dtb_generated,
        initrd,
        initrd_addr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::loader::load_document_from_str;
    use rhetsim_manifest::ManifestDocument;

    fn hello_program() -> Vec<u8> {
        let mut program: Vec<u32> = Vec::new();
        program.push(0x1000_05B7); // LUI a1, 0x10000000
        for &ch in b"Hello from RhetSim!\n" {
            program.push(((ch as u32) << 20) | 0x0000_0513); // ADDI a0, x0, ch
            program.push(0x00A5_8023); // SB a0, 0(a1)
        }
        program.push(0x0000_0073); // ECALL
        program.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn child_view_with(cpus: usize) -> (rhetsim_manifest::ExpandedManifest, DomainPath) {
        let mut text = String::from(
            r#"
schema_version = 2
name = "child-machine"

[[domains]]
id = "root"

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "child.bin"

[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[domains.units.config]
base = 0x90000000
size_mb = 1

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"
[domains.units.config]
base = 0x94000000
num_harts = 1

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[domains.units.config]
base = 0x95000000
num_sources = 8
num_contexts = 2

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
[domains.units.config]
base = 0x10000000

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x90000000

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = ["cpu0"]
targets = [
  { unit = "dram0", base = 0x90000000, size = 1048576 },
  { unit = "clint0", base = 0x94000000, size = 65536 },
  { unit = "plic0", base = 0x95000000, size = 4194304 },
  { unit = "uart0", base = 0x10000000, size = 4096 },
]
"#,
        );
        if cpus > 1 {
            let extra_cpus: String = (1..cpus)
                .map(|hart| {
                    format!(
                        r#"
[[domains.units]]
id = "cpu{hart}"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x90000000
"#
                    )
                })
                .collect();
            text = text.replace(
                "[[domains.buses]]\nkind = \"mem\"",
                &format!("{extra_cpus}\n[[domains.buses]]\nkind = \"mem\""),
            );
            let initiators = (0..cpus)
                .map(|hart| format!("\"cpu{hart}\""))
                .collect::<Vec<_>>()
                .join(", ");
            text = text.replace(
                "initiators = [\"cpu0\"]",
                &format!("initiators = [{initiators}]"),
            );
            text = text.replace("num_harts = 1", &format!("num_harts = {cpus}"));
            text = text.replace("num_contexts = 2", &format!("num_contexts = {}", cpus * 2));
        }
        let loaded = load_document_from_str(&text).expect("manifest");
        let ManifestDocument::Expanded(expanded) = loaded.document else {
            panic!("expected expanded manifest");
        };
        (expanded, DomainPath::new("dpu0"))
    }

    fn child_view() -> (rhetsim_manifest::ExpandedManifest, DomainPath) {
        child_view_with(1)
    }

    #[test]
    fn builds_loads_and_runs_bare_metal_child() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 7, Path::new("."), true).expect("child machine");
        assert_eq!(machine.scope, 7);
        assert_eq!(machine.path.as_str(), "dpu0");

        let program = hello_program();
        let entry = machine
            .load_firmware(&program, Some(0x9000_0000))
            .expect("load firmware");
        assert_eq!(entry, 0x9000_0000);

        let retired = machine.exec(10_000).expect("exec");
        assert_eq!(retired, 42);
        assert!(machine.all_halted());
        machine.log_halt_if_needed();
        assert_eq!(machine.drain_uart(), b"Hello from RhetSim!\n");

        machine.tick(10);
        machine.wake_idle_harts(10);
        let _ = machine.next_timer_delta();
    }

    #[test]
    fn firmware_outside_child_dram_is_rejected() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true).expect("child machine");
        let error = machine
            .load_firmware(&[0x13, 0, 0, 0], Some(0x1000_0000))
            .expect_err("outside DRAM");
        assert!(error.contains("outside child DRAM"), "{error}");
    }

    #[test]
    fn generated_child_dtb_has_linux_layout() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let dtb = prepare_child_dtb(
            &view,
            None,
            "console=ttyS0 rhetsim.domain=dpu0",
            Some((0x900E_0000, 0x900E_0010)),
            0x900C_0000,
        )
        .expect("generated DTB");
        let fdt = Fdt::parse(&dtb).expect("parse DTB");
        assert_eq!(
            fdt.find("/cpus/cpu@0")
                .and_then(|cpu| cpu.string("riscv,isa")),
            Some("rv64imac")
        );
        assert_eq!(
            fdt.find("/memory@90000000")
                .and_then(|node| node.cells("reg")),
            Some(vec![0, 0x9000_0000, 0, 0x0010_0000])
        );
        let serial = fdt.find("/soc/serial@10000000").expect("serial");
        assert_eq!(serial.cells("interrupts"), Some(vec![10]));
        let chosen = fdt.find("/chosen").expect("chosen");
        assert_eq!(
            chosen.string("bootargs"),
            Some("console=ttyS0 rhetsim.domain=dpu0")
        );
        assert_eq!(
            chosen.cells("linux,initrd-start"),
            Some(vec![0, 0x900E_0000])
        );
        assert_eq!(chosen.cells("linux,initrd-end"), Some(vec![0, 0x900E_0010]));
        assert!(fdt.find("/test@100000").is_none());
        assert!(fdt.find("/poweroff").is_none());
    }

    #[test]
    fn linux_load_sets_a1_and_pc() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let dtb = prepare_child_dtb(
            &view,
            None,
            "console=ttyS0",
            Some((0x900E_0000, 0x900E_0010)),
            0x900C_0000,
        )
        .expect("generated DTB");
        let assets = ChildBootAssets {
            firmware: hello_program(),
            firmware_addr: 0x9000_0000,
            kernel: Some(vec![0x13, 0, 0, 0]),
            kernel_addr: Some(0x9008_0000),
            dtb,
            dtb_addr: 0x900C_0000,
            dtb_generated: true,
            initrd: Some(vec![1, 2, 3, 4]),
            initrd_addr: Some(0x900E_0000),
        };
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true).expect("machine");
        let entry = machine.boot(&assets).expect("boot assets");
        assert_eq!(entry, 0x9000_0000);
        assert_eq!(machine.cpus[0].pc(), 0x9000_0000);
        assert_eq!(machine.cpus[0].reg(10), 0);
        assert_eq!(machine.cpus[0].reg(11), 0x900C_0000);
    }

    #[test]
    fn boots_a_two_hart_bare_metal_child() {
        let (expanded, path) = child_view_with(2);
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true).expect("machine");
        assert_eq!(machine.cpus.len(), 2);
        let assets = ChildBootAssets::bare_metal(hello_program(), 0x9000_0000);
        let entry = machine.boot(&assets).expect("boot assets");
        assert_eq!(entry, 0x9000_0000);
        for (hart, cpu) in machine.cpus.iter().enumerate() {
            assert_eq!(cpu.pc(), 0x9000_0000);
            assert_eq!(cpu.reg(10), hart as u64);
            assert_eq!(cpu.reg(11), 0);
        }
        let retired = machine.exec(10_000).expect("exec");
        assert_eq!(retired, 84);
        assert!(machine.all_halted());
        assert_eq!(
            machine.drain_uart(),
            b"Hello from RhetSim!\nHello from RhetSim!\n"
        );
        machine.tick(10);
        machine.wake_idle_harts(10);
        let _ = machine.next_timer_delta();
    }

    #[test]
    fn linux_boot_sets_dtb_and_hartid_per_hart() {
        let (expanded, path) = child_view_with(2);
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let dtb = prepare_child_dtb(&view, None, "console=ttyS0", None, 0x900C_0000)
            .expect("generated DTB");
        let assets = ChildBootAssets {
            firmware: hello_program(),
            firmware_addr: 0x9000_0000,
            kernel: Some(vec![0x13, 0, 0, 0]),
            kernel_addr: Some(0x9008_0000),
            dtb,
            dtb_addr: 0x900C_0000,
            dtb_generated: true,
            initrd: None,
            initrd_addr: None,
        };
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true).expect("machine");
        assert_eq!(machine.cpus.len(), 2);
        let entry = machine.boot(&assets).expect("boot assets");
        for (hart, cpu) in machine.cpus.iter().enumerate() {
            assert_eq!(cpu.pc(), entry);
            assert_eq!(cpu.reg(10), hart as u64);
            assert_eq!(cpu.reg(11), 0x900C_0000);
        }
    }

    #[test]
    fn mixed_cpu_mem_bases_are_rejected_by_build() {
        let (mut expanded, path) = child_view_with(2);
        for domain in &mut expanded.domains {
            if domain.id != "dpu0" {
                continue;
            }
            for unit in &mut domain.units {
                if unit.id == "cpu1" {
                    unit.config["mem_base"] = serde_json::json!(0x9100_0000u64);
                }
            }
        }
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let error = match ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true) {
            Ok(_) => panic!("mixed CPU mem_base was accepted"),
            Err(error) => error,
        };
        assert!(
            error.contains("differs from the first CPU mem_base"),
            "{error}"
        );
    }

    #[test]
    fn linux_assets_outside_dram_are_rejected() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let boot = view.boot().expect("child boot").clone();
        let dtb = prepare_child_dtb(
            &view,
            None,
            "console=ttyS0",
            Some((0x900E_0000, 0x900E_0010)),
            0x900C_0000,
        )
        .expect("generated DTB");
        let assets = ChildBootAssets {
            firmware: hello_program(),
            firmware_addr: 0x9000_0000,
            kernel: Some(vec![0x13, 0, 0, 0]),
            kernel_addr: Some(0x9100_0000),
            dtb,
            dtb_addr: 0x900C_0000,
            dtb_generated: true,
            initrd: None,
            initrd_addr: None,
        };
        let mut machine =
            ChildMachine::build(&view, &boot, &[], 0, Path::new("."), true).expect("machine");
        let error = machine.boot(&assets).expect_err("outside DRAM");
        assert!(error.contains("outside child DRAM"), "{error}");
    }

    #[test]
    fn explicit_child_dtb_cpu_count_is_checked() {
        let (expanded, path) = child_view();
        let view = DomainView::at(&expanded, &path).expect("child view");
        let mut manifest = view.to_manifest();
        let cpu = manifest
            .units
            .iter()
            .find(|unit| unit.kind == "rhetsim-cpu-riscv")
            .expect("cpu")
            .clone();
        let mut cpu1 = cpu.clone();
        cpu1.id = "cpu1".to_string();
        manifest.units.push(cpu1);
        for unit in &mut manifest.units {
            if unit.kind == "rhetsim-cpu-riscv" && !unit.config.is_object() {
                unit.config = serde_json::json!({});
            }
            if unit.kind == "rhetsim-cpu-riscv" {
                unit.config["cpu_type"] = serde_json::json!("rhetsim-rv64imac");
            }
            if unit.kind == "rhetsim-intc-clint" {
                unit.config["num_harts"] = serde_json::json!(2);
            }
            if unit.kind == "rhetsim-intc-plic" {
                unit.config["num_contexts"] = serde_json::json!(4);
            }
        }
        let two_hart = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("two-hart DTB");
        let error = prepare_child_dtb(&view, Some(&two_hart), "console=ttyS0", None, 0x900C_0000)
            .expect_err("CPU count mismatch");
        assert!(error.contains("2 CPU node"), "{error}");
    }
}
