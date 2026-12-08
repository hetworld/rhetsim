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
use rhetsim_core::host::ConsoleIo;
use rhetsim_core::irq::IrqSink;
use rhetsim_core::mem::{MemAttrs, MemTarget};
use rhetsim_core::mem_handle::UnitMemTarget;
use rhetsim_cpu_riscv::{RiscvCpu, RiscvIrqLine};
use rhetsim_intc_clint::{Clint, ClintLine};
use rhetsim_intc_plic::{Plic, PlicContextLine};
use rhetsim_manifest::{BootDesc, DomainView};
use std::path::Path;
use std::sync::Arc;

/// One bare-metal active child machine.
#[allow(dead_code)] // Wired into the Linux boot loop by F1.9.2b.
pub(crate) struct ChildMachine {
    /// Child domain path.
    pub(crate) path: DomainPath,
    /// Scope that gates execution.
    pub(crate) scope: ScopeId,
    /// Child hart(s); exactly one in F1.9.
    pub(crate) cpus: Vec<RiscvCpu>,
    /// Child CLINT.
    pub(crate) clint: Arc<Clint>,
    /// Child PLIC.
    pub(crate) plic: Arc<Plic>,
    /// Child console UART.
    pub(crate) uart: BootUart,
    /// Child memory bus.
    pub(crate) bus: Arc<MemBus>,
    /// Retired instructions since this machine was built.
    pub(crate) steps: u64,
    dram_base: u64,
    dram_size: u64,
    halted_logged: bool,
}

#[allow(dead_code)] // Wired into the Linux boot loop by F1.9.2b.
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
        let cpu_desc = view
            .first_of_kind("rhetsim-cpu-riscv")
            .ok_or_else(|| format!("child '{}' has no CPU", path.as_str()))?;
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

        let (dram_target, _dram_host) = build_boot_dram(
            dram_desc,
            dram_size as usize,
            dram_base,
            &path,
            manifest_dir,
        )?;
        let uart_shift = cfg_u64(&uart_desc.config, "reg_shift", 0) as u32;
        let uart = build_boot_uart(&uart_desc.id, uart_shift, &path, manifest_dir)?;

        let clint = Arc::new(Clint::new(
            path.qualify(&clint_desc.id).as_str(),
            1,
            clint_base,
        ));
        let plic_sources = cfg_usize(&plic_desc.config, "num_sources", 64);
        let plic_contexts = cfg_usize(&plic_desc.config, "num_contexts", 2).max(2);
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

        let cpu_type = cfg_riscv_cpu_type(&cpu_desc.config)?;
        let mem_base = cfg_u64(&cpu_desc.config, "mem_base", dram_base);
        let bus = Arc::new(bus);
        let mut cpu = RiscvCpu::with_bus_type(
            path.qualify(&cpu_desc.id).as_str(),
            Arc::clone(&bus),
            mem_base,
            cpu_type,
        );
        let time_clint = Arc::clone(&clint);
        cpu.set_time_source(Arc::new(move || time_clint.mtime()));
        cpu.set_hartid(0);
        cpu.set_initiator(0);
        cpu.set_irq_line(
            RiscvIrqLine::MTimer,
            Arc::new(ClintLine::new(Arc::clone(&clint), 0, true)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::MSoft,
            Arc::new(ClintLine::new(Arc::clone(&clint), 0, false)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::MExt,
            Arc::new(PlicContextLine::new(Arc::clone(&plic), 0)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::SExt,
            Arc::new(PlicContextLine::new(Arc::clone(&plic), 1)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::SSoft,
            Arc::new(ClintLine::new_supervisor_soft(Arc::clone(&clint), 0)),
        );
        cpu.set_irq_line(
            RiscvIrqLine::STimer,
            Arc::new(ClintLine::new_supervisor_timer(Arc::clone(&clint), 0)),
        );
        if !jit {
            cpu.set_jit_enabled(false);
        }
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
            cpus: vec![cpu],
            clint,
            plic,
            uart,
            bus,
            steps: 0,
            dram_base,
            dram_size,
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
                let seg = &data[phdr.p_offset as usize..file_end];
                self.cpus[0].load_binary(seg, vaddr - self.dram_base);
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
            self.cpus[0].load_binary(data, load_addr - self.dram_base);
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

    /// Console handle for interactive mirroring.
    pub(crate) fn console(&self) -> Arc<dyn ConsoleIo> {
        Arc::clone(&self.uart.console)
    }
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

    fn child_view() -> (rhetsim_manifest::ExpandedManifest, DomainPath) {
        let text = r#"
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
"#;
        let loaded = load_document_from_str(text).expect("manifest");
        let ManifestDocument::Expanded(expanded) = loaded.document else {
            panic!("expected expanded manifest");
        };
        (expanded, DomainPath::new("dpu0"))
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
        let _ = machine.console();
        let _ = &machine.bus;
        let _ = &machine.plic;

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
}
