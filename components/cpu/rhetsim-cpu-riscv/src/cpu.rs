//! RiscvCpu — RV64IMAC interpreter with M/S privilege modes and Sv39 MMU

use crate::csr::{self, CsrFile};
use crate::decode::{decode, decode_compressed, Instruction};
use crate::fp;
use crate::jit::{FastTlbEntry, HelperContext, JitCpuState, JitEngine, FAST_TLB_SIZE};
use crate::mmu;
use crate::pmp;
use crate::profile::RiscvCpuType;
use crate::rvv_census;
use crate::smp::AtomicMonitor;
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::diag::trace as trace_cat;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::IrqLineSource;
use rhetsim_core::mem::{access_mask, apply_atomic_op, AtomicOp, MemAccessSize};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

enum MemBackend {
    Flat {
        memory: Vec<u8>,
        uart_output: Vec<u8>,
        uart_addr: u64,
    },
    Bus {
        bus: Arc<MemBus>,
    },
}

/// Opt-in MTTCG context. Present only when the hart runs under a free-running
/// runtime with a shared clock.
struct MttcgContext {
    /// CLINT `mtime` atomic; the `time` CSR and Sstc read it.
    clock: Arc<AtomicU64>,
    /// Bumped by every FENCE.I; remote changes invalidate this hart's JIT the
    /// next time it polls interrupts.
    fence_epoch: Arc<AtomicU64>,
    last_fence_epoch: u64,
    /// Serializes AMO/LR/SC across harts.
    monitor: Arc<AtomicMonitor>,
}

/// Size of a vector register group in registers, as an exact rational.
///
/// The vector ISA derives an operand's EMUL from its element width (EEW),
/// the configured SEW and LMUL: `EMUL = (EEW/SEW) * LMUL`. All widths and
/// LMULs are powers of two, so the fraction is exact. Fractional EMULs
/// occupy part of one register; Spike models them as `max(1, EMUL)` for
/// stepping and treats alignment as vacuous.
#[derive(Clone, Copy)]
struct Emul {
    num: u64,
    den: u64,
}

impl Emul {
    fn new(eew: u64, vsew: u64, lmul_num: u64, lmul_den: u64) -> Self {
        Self {
            num: eew * lmul_num,
            den: vsew * lmul_den,
        }
    }

    /// Register count used for group stepping and overlap intervals.
    fn regs(self) -> u64 {
        if self.num >= self.den {
            self.num / self.den
        } else {
            1
        }
    }

    /// RVV requires 1/8 <= EMUL <= 8.
    fn legal(self) -> bool {
        self.num * 8 >= self.den && self.num <= 8 * self.den
    }

    /// Group-base alignment: only integer EMULs constrain the register
    /// number; fractional groups may start at any register.
    fn aligned(self, base: u8) -> bool {
        self.num < self.den || u64::from(base) % (self.num / self.den) == 0
    }
}

/// Spike's `is_overlapped`: register-group intervals [start, start+size).
fn groups_overlap(a_start: u64, a_size: u64, b_start: u64, b_size: u64) -> bool {
    let a_size = a_size.max(1);
    let b_size = b_size.max(1);
    let a_end = a_start + a_size;
    let b_end = b_start + b_size;
    a_end.max(b_end) - a_start.min(b_start) < a_size + b_size
}

/// Alignment for a group of `regs` whole registers (whole-register moves).
fn reg_group_aligned(base: u8, regs: u64) -> bool {
    regs <= 1 || u64::from(base) % regs == 0
}

/// Spike's `is_overlapped_widen`, used when a narrow source is widened into
/// a destination group of twice the size.
fn groups_overlap_widen(a_start: u64, a_size: u64, b_start: u64, b_size: u64) -> bool {
    let a_size = a_size.max(1);
    let b_size = b_size.max(1);
    let a_end = a_start + a_size;
    let b_end = b_start + b_size;
    if a_start < b_start
        && groups_overlap(a_start, a_size, b_start, b_size)
        && !groups_overlap(a_start, a_size, b_start + b_size, b_size)
    {
        return false;
    }
    a_end.max(b_end) - a_start.min(b_start) < a_size + b_size
}

/// RISC-V 本地中断输入线。
///
/// 这些线由平台层连接到 CLINT/PLIC，CPU 在每次检查中断前轮询并同步到
/// `mip` 对应位。未连接的线保持原有行为（测试里可以直接写 `mip`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiscvIrqLine {
    /// Machine software interrupt (CLINT MSIP)
    MSoft = 0,
    /// Machine timer interrupt (CLINT MTIP)
    MTimer = 1,
    /// Machine external interrupt (PLIC M-mode context)
    MExt = 2,
    /// Supervisor external interrupt (PLIC S-mode context)
    SExt = 3,
    /// Supervisor software interrupt (CLINT `sip` window, K230)
    SSoft = 4,
    /// Supervisor timer interrupt (CLINT `stimecmp` window, K230)
    STimer = 5,
}

const IRQ_LINE_COUNT: usize = 6;

fn priv_name(mode: u8) -> &'static str {
    match mode {
        0 => "U",
        1 => "S",
        3 => "M",
        _ => "?",
    }
}

fn amo_op(funct5: u8) -> AtomicOp {
    match funct5 {
        0x01 => AtomicOp::Swap,
        0x00 => AtomicOp::Add,
        0x04 => AtomicOp::Xor,
        0x0C => AtomicOp::And,
        0x08 => AtomicOp::Or,
        0x10 => AtomicOp::Min,
        0x14 => AtomicOp::Max,
        0x18 => AtomicOp::MinU,
        0x1C => AtomicOp::MaxU,
        _ => AtomicOp::Add,
    }
}

pub struct RiscvCpu {
    id: UnitId,
    cpu_type: RiscvCpuType,
    regs: [u64; 32],
    fregs: [u64; 32],
    pc: u64,
    halted: bool,
    mem_base: u64,
    insn_count: u64,
    /// Bus initiator id for this hart (distinct from `mhartid`). Platforms
    /// with per-core local CLINT/PLIC views route MMIO by this id.
    initiator: u32,
    /// The hart is parked after executing WFI until an interrupt is pending.
    wfi: bool,
    /// Set by a WFI execution so `exec` can stop at the WFI boundary; the
    /// guest must not run past it before an interrupt is delivered.
    wfi_pulse: bool,
    /// Virtual time accumulated while parked; the `time` CSR is
    /// `insn_count + idle_time`, so idle time advances clocks without
    /// retiring instructions (and without incrementing `minstret`).
    idle_time: u64,
    /// Shared virtual clock (the CLINT mtime) overriding the per-hart
    /// instruction counter, so every hart observes the same `time` value.
    time_source: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    backend: MemBackend,
    mttcg: Option<MttcgContext>,
    csr: CsrFile,
    reservation: Option<u64>,
    priv_mode: u8,
    insn_size: u64,
    jit: Option<JitEngine>,
    tlb: mmu::Tlb,
    read_fast_tlb: Box<[FastTlbEntry; FAST_TLB_SIZE]>,
    write_fast_tlb: Box<[FastTlbEntry; FAST_TLB_SIZE]>,
    dram_host_ptr: Option<(*mut u8, u64, u64)>,
    /// Page fault raised by a JIT data-access helper, delivered on block exit.
    jit_fault: Option<(u64, u64)>,
    /// The current instruction wrote `minstret`; suppress its own increment.
    suppress_instret: bool,
    // Diagnostic counters, printed when RHETSIM_JIT_STATS is set.
    slow_loads: u64,
    slow_stores: u64,
    sfence_count: u64,
    satp_writes: u64,
    irq_lines: [Option<Arc<dyn IrqLineSource>>; IRQ_LINE_COUNT],
    /// `mip.STIP`/`mip.SSIP` were raised by the platform supervisor lines and
    /// must be cleared when the line deasserts (M-mode software latches the
    /// same bits for SBI timer injection and must keep working).
    stip_line_owned: bool,
    ssip_line_owned: bool,
    /// Vector register file: 32 registers of VLEN bits (128-bit = 2×u64).
    vregs: [[u64; 2]; 32],
    /// Raw instruction of the current step, used as `stval`/`mtval` on
    /// illegal-instruction traps. The RT-Smart trap handler decodes it to
    /// enable the vector unit lazily and retry the instruction.
    cur_raw: u32,
}

unsafe impl Send for RiscvCpu {}
unsafe impl Sync for RiscvCpu {}

impl RiscvCpu {
    pub fn new(id: &str, mem_size: usize, mem_base: u64) -> Self {
        Self::new_with_type(id, mem_size, mem_base, RiscvCpuType::default())
    }

    pub fn new_with_type(id: &str, mem_size: usize, mem_base: u64, cpu_type: RiscvCpuType) -> Self {
        Self {
            id: UnitId::new(id),
            cpu_type,
            regs: [0; 32],
            fregs: [0; 32],
            pc: mem_base,
            halted: false,
            mem_base,
            insn_count: 0,
            initiator: 0,
            wfi: false,
            wfi_pulse: false,
            idle_time: 0,
            time_source: None,
            backend: MemBackend::Flat {
                memory: vec![0u8; mem_size],
                uart_output: Vec::new(),
                uart_addr: 0,
            },
            mttcg: None,
            csr: CsrFile::new_with_type(0, cpu_type),
            reservation: None,
            priv_mode: csr::PRV_M,
            insn_size: 4,
            jit: Some(JitEngine::new_for(cpu_type)),
            tlb: mmu::Tlb::new(),
            read_fast_tlb: Box::new([FastTlbEntry::invalid(); FAST_TLB_SIZE]),
            write_fast_tlb: Box::new([FastTlbEntry::invalid(); FAST_TLB_SIZE]),
            dram_host_ptr: None,
            jit_fault: None,
            suppress_instret: false,
            slow_loads: 0,
            slow_stores: 0,
            sfence_count: 0,
            satp_writes: 0,
            irq_lines: std::array::from_fn(|_| None),
            stip_line_owned: false,
            ssip_line_owned: false,
            vregs: [[0; 2]; 32],
            cur_raw: 0,
        }
    }

    pub fn with_bus(id: &str, bus: Arc<MemBus>, mem_base: u64) -> Self {
        Self::with_bus_type(id, bus, mem_base, RiscvCpuType::default())
    }

    pub fn with_bus_type(
        id: &str,
        bus: Arc<MemBus>,
        mem_base: u64,
        cpu_type: RiscvCpuType,
    ) -> Self {
        Self {
            id: UnitId::new(id),
            cpu_type,
            regs: [0; 32],
            fregs: [0; 32],
            pc: mem_base,
            halted: false,
            mem_base,
            insn_count: 0,
            initiator: 0,
            wfi: false,
            wfi_pulse: false,
            idle_time: 0,
            time_source: None,
            backend: MemBackend::Bus { bus },
            mttcg: None,
            csr: CsrFile::new_with_type(0, cpu_type),
            reservation: None,
            priv_mode: csr::PRV_M,
            insn_size: 4,
            jit: Some(JitEngine::new_for(cpu_type)),
            tlb: mmu::Tlb::new(),
            read_fast_tlb: Box::new([FastTlbEntry::invalid(); FAST_TLB_SIZE]),
            write_fast_tlb: Box::new([FastTlbEntry::invalid(); FAST_TLB_SIZE]),
            dram_host_ptr: None,
            jit_fault: None,
            suppress_instret: false,
            slow_loads: 0,
            slow_stores: 0,
            sfence_count: 0,
            satp_writes: 0,
            irq_lines: std::array::from_fn(|_| None),
            stip_line_owned: false,
            ssip_line_owned: false,
            vregs: [[0; 2]; 32],
            cur_raw: 0,
        }
    }

    pub fn cpu_type(&self) -> RiscvCpuType {
        self.cpu_type
    }

    pub fn load_binary(&mut self, data: &[u8], offset: u64) {
        match &mut self.backend {
            MemBackend::Flat { memory, .. } => {
                let start = offset as usize;
                let end = start + data.len();
                if end <= memory.len() {
                    memory[start..end].copy_from_slice(data);
                }
            }
            MemBackend::Bus { bus } => {
                let addr = self.mem_base + offset;
                for (i, &byte) in data.iter().enumerate() {
                    let _ = bus.write(addr + i as u64, MemAccessSize::U8, byte as u64, 0);
                }
            }
        }
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
    }

    /// Set the hart ID reported by the `mhartid` CSR. Must be called before
    /// the CPU starts (OpenSBI and Linux use it to identify the hart).
    pub fn set_hartid(&mut self, hartid: u64) {
        self.csr.mhartid = hartid;
    }

    /// Set the bus initiator id used for this hart's memory accesses.
    pub fn set_initiator(&mut self, initiator: u32) {
        self.initiator = initiator;
    }

    /// Enable or disable the JIT. Trace consumers that need instruction
    /// granularity (`exec` / `cpu`) disable it so every instruction retires
    /// through the interpreter.
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        if enabled {
            if self.jit.is_none() {
                let mut jit = JitEngine::new_for(self.cpu_type);
                if self.mttcg.is_some() {
                    jit.set_mttcg(true);
                }
                self.jit = Some(jit);
            }
        } else {
            self.jit = None;
        }
    }

    /// Enable opt-in MTTCG on this hart. Must be called before the hart starts
    /// executing so generated blocks use the MTTCG fence semantics.
    pub fn enable_mttcg(
        &mut self,
        clock: Arc<AtomicU64>,
        fence_epoch: Arc<AtomicU64>,
        monitor: Arc<AtomicMonitor>,
    ) {
        let last_fence_epoch = fence_epoch.load(Ordering::Acquire);
        self.mttcg = Some(MttcgContext {
            clock,
            fence_epoch,
            last_fence_epoch,
            monitor,
        });
        if let Some(jit) = self.jit.as_mut() {
            jit.set_mttcg(true);
        }
    }

    pub fn is_mttcg(&self) -> bool {
        self.mttcg.is_some()
    }

    pub fn jit_enabled(&self) -> bool {
        self.jit.is_some()
    }

    /// Set the JIT tiering threshold. `1` compiles on the first execution;
    /// larger values interpret cold blocks until they are hot.
    pub fn set_jit_hot_threshold(&mut self, threshold: u32) {
        if let Some(jit) = self.jit.as_mut() {
            jit.set_hot_threshold(threshold);
        }
    }

    pub fn set_uart_addr(&mut self, addr: u64) {
        if let MemBackend::Flat { uart_addr, .. } = &mut self.backend {
            *uart_addr = addr;
        }
    }

    pub fn uart_output(&self) -> &[u8] {
        match &self.backend {
            MemBackend::Flat { uart_output, .. } => uart_output,
            MemBackend::Bus { .. } => &[],
        }
    }

    pub fn pc(&self) -> u64 {
        self.pc
    }
    pub fn reg(&self, idx: usize) -> u64 {
        self.regs[idx]
    }

    /// Floating-point register bit pattern (NaN-boxed for single precision).
    pub fn freg(&self, idx: usize) -> u64 {
        self.fregs[idx]
    }

    /// Read guest physical memory. Intended for tests and diagnostics; normal
    /// data access goes through the MMU and the bus.
    pub fn read_phys(&self, addr: u64, size: usize) -> u64 {
        self.phys_read(addr, size)
    }

    /// JIT counters `(compiled blocks, executions, invalidations, fallbacks)`
    /// when the JIT is enabled.
    pub fn jit_stats(&self) -> Option<(u64, u64, u64, u64)> {
        self.jit.as_ref().map(|jit| {
            let (compiles, executions, invalidations) = jit.stats();
            (compiles, executions, invalidations, jit.fallback_count())
        })
    }
    pub fn set_reg(&mut self, idx: usize, val: u64) {
        if idx != 0 && idx < 32 {
            self.regs[idx] = val;
        }
    }
    pub fn is_halted(&self) -> bool {
        self.halted
    }
    pub fn insn_count(&self) -> u64 {
        self.insn_count
    }

    /// Virtual time observed by the `time` CSR and the Sstc comparator.
    pub fn time(&self) -> u64 {
        if let Some(ctx) = &self.mttcg {
            return ctx.clock.load(Ordering::Acquire);
        }
        if let Some(source) = &self.time_source {
            return source();
        }
        self.insn_count.saturating_add(self.idle_time)
    }

    /// Use a shared clock (the CLINT mtime) for `time` and Sstc deadlines.
    pub fn set_time_source(&mut self, source: Arc<dyn Fn() -> u64 + Send + Sync>) {
        self.time_source = Some(source);
    }

    /// Whether the hart executed WFI and is waiting for an interrupt.
    pub fn is_waiting_for_interrupt(&self) -> bool {
        self.wfi
    }

    /// Advance virtual time for a hart that is parked in WFI. No instructions
    /// retire and `minstret` does not change.
    pub fn advance_idle_time(&mut self, ticks: u64) {
        self.idle_time = self.idle_time.saturating_add(ticks);
    }

    /// Poll the interrupt lines; if a locally enabled interrupt is pending,
    /// leave WFI. Returns whether the hart was waiting and is now awake.
    pub fn wake_from_wfi(&mut self) -> bool {
        if !self.wfi {
            return false;
        }
        self.sync_irq_lines();
        if self.csr.mip & self.csr.mie != 0 {
            self.wfi = false;
            true
        } else {
            false
        }
    }

    /// Poll the interrupt lines into `mip` without leaving WFI.
    pub fn sync_interrupts(&mut self) {
        self.sync_irq_lines();
    }

    /// Leave WFI without a pending interrupt. WFI is architecturally allowed
    /// to be a NOP, so a runtime with no wake source resumes the hart.
    pub fn resume_from_wfi(&mut self) {
        self.wfi = false;
    }

    /// Drop local translated code after a FENCE.I and publish the change so
    /// other harts invalidate their caches at the next interrupt poll.
    fn fence_i(&mut self) {
        if let Some(ctx) = &mut self.mttcg {
            let next = ctx
                .fence_epoch
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            ctx.last_fence_epoch = next;
        }
        if let Some(jit) = self.jit.as_mut() {
            jit.invalidate_all();
        }
    }

    /// A remote FENCE.I bumps the shared epoch; drop this hart's cached blocks
    /// when the epoch changed since the last interrupt poll.
    fn maybe_invalidate_remote_code(&mut self) {
        let current = match &self.mttcg {
            Some(ctx) => ctx.fence_epoch.load(Ordering::Acquire),
            None => return,
        };
        let stale = match &self.mttcg {
            Some(ctx) => current != ctx.last_fence_epoch,
            None => false,
        };
        if !stale {
            return;
        }
        if let Some(ctx) = &mut self.mttcg {
            ctx.last_fence_epoch = current;
        }
        if let Some(jit) = self.jit.as_mut() {
            jit.invalidate_all();
        }
    }

    pub fn csr(&self) -> &CsrFile {
        &self.csr
    }
    pub fn csr_mut(&mut self) -> &mut CsrFile {
        &mut self.csr
    }
    pub fn priv_mode(&self) -> u8 {
        self.priv_mode
    }
    pub fn set_priv_mode(&mut self, mode: u8) {
        self.enter_priv(mode);
    }

    /// Switch privilege level; translation caches are mode-sensitive.
    fn enter_priv(&mut self, mode: u8) {
        if mode != self.priv_mode {
            self.priv_mode = mode;
            self.tlb.flush();
            self.flush_fast_tlb();
        }
    }

    pub fn set_dram_direct(&mut self, ptr: *mut u8, base: u64, size: u64) {
        self.dram_host_ptr = Some((ptr, base, size));
    }

    /// 连接一条本地中断输入线。未连接的线不参与 `mip` 同步。
    pub fn set_irq_line(&mut self, line: RiscvIrqLine, src: Arc<dyn IrqLineSource>) {
        self.irq_lines[line as usize] = Some(src);
    }

    fn sync_irq_lines(&mut self) {
        let msoft = self.irq_lines[RiscvIrqLine::MSoft as usize]
            .as_ref()
            .map(|l| l.is_asserted());
        let mtimer = self.irq_lines[RiscvIrqLine::MTimer as usize]
            .as_ref()
            .map(|l| l.is_asserted());
        let mext = self.irq_lines[RiscvIrqLine::MExt as usize]
            .as_ref()
            .map(|l| l.is_asserted());
        let sext = self.irq_lines[RiscvIrqLine::SExt as usize]
            .as_ref()
            .map(|l| l.is_asserted());
        let ssoft = self.irq_lines[RiscvIrqLine::SSoft as usize]
            .as_ref()
            .map(|l| l.is_asserted());
        let stimer = self.irq_lines[RiscvIrqLine::STimer as usize]
            .as_ref()
            .map(|l| l.is_asserted());

        Self::apply_mip_bit(&mut self.csr.mip, csr::MIP_MSIP, msoft);
        Self::apply_mip_bit(&mut self.csr.mip, csr::MIP_MTIP, mtimer);
        Self::apply_mip_bit(&mut self.csr.mip, csr::MIP_MEIP, mext);
        Self::apply_mip_bit(&mut self.csr.mip, csr::MIP_SEIP, sext);

        // Supervisor lines from the K230 CLINT extension (`sip`/`stimecmp`
        // windows). Unlike the M-mode bits above, these share mip bits with
        // M-mode software latches (OpenSBI injects STIP for SBI timers), so
        // only clear a bit that this line itself raised.
        if let Some(asserted) = ssoft {
            if asserted {
                self.csr.mip |= csr::MIP_SSIP;
                self.ssip_line_owned = true;
            } else if self.ssip_line_owned {
                self.csr.mip &= !csr::MIP_SSIP;
                self.ssip_line_owned = false;
            }
        }

        // Sstc: stimecmp is compared against the time CSR (we model time
        // as insn_count). OpenSBI uses this path when it detects SSTC,
        // instead of programming the CLINT and injecting STIP in software.
        if self.csr.sstc_active {
            let stip = self.time() >= self.csr.stimecmp;
            Self::apply_mip_bit(&mut self.csr.mip, csr::MIP_STIP, Some(stip));
        } else if let Some(asserted) = stimer {
            if asserted {
                self.csr.mip |= csr::MIP_STIP;
                self.stip_line_owned = true;
            } else if self.stip_line_owned {
                self.csr.mip &= !csr::MIP_STIP;
                self.stip_line_owned = false;
            }
        }
    }

    fn apply_mip_bit(mip: &mut u64, bit: u64, state: Option<bool>) {
        match state {
            Some(true) => *mip |= bit,
            Some(false) => *mip &= !bit,
            None => {}
        }
    }

    fn flush_fast_tlb(&mut self) {
        for e in self.read_fast_tlb.iter_mut() {
            e.tag = u64::MAX;
        }
        for e in self.write_fast_tlb.iter_mut() {
            e.tag = u64::MAX;
        }
    }

    // ── Physical memory access (no MMU translation) ───────────

    fn phys_read(&self, addr: u64, size: usize) -> u64 {
        match &self.backend {
            MemBackend::Flat {
                memory, uart_addr, ..
            } => {
                if *uart_addr != 0 && addr == *uart_addr + 5 {
                    return 0x60;
                }
                let mem_end = self.mem_base + memory.len() as u64;
                if addr >= self.mem_base && addr < mem_end {
                    let off = (addr - self.mem_base) as usize;
                    let end = (off + size).min(memory.len());
                    let mut val = 0u64;
                    for i in 0..(end - off) {
                        val |= (memory[off + i] as u64) << (i * 8);
                    }
                    val
                } else {
                    0
                }
            }
            MemBackend::Bus { bus } => {
                let access_size = match size {
                    1 => MemAccessSize::U8,
                    2 => MemAccessSize::U16,
                    4 => MemAccessSize::U32,
                    8 => MemAccessSize::U64,
                    _ => MemAccessSize::U8,
                };
                match bus.read(addr, access_size, self.initiator) {
                    Ok(value) => value,
                    Err(_) => {
                        tracing::trace!(
                            target: trace_cat::MMIO,
                            addr = format_args!("0x{addr:X}"),
                            size,
                            "unmapped read"
                        );
                        0
                    }
                }
            }
        }
    }

    fn phys_write(&mut self, addr: u64, size: usize, val: u64) {
        match &mut self.backend {
            MemBackend::Flat {
                memory,
                uart_output,
                uart_addr,
            } => {
                if *uart_addr != 0 && addr == *uart_addr {
                    uart_output.push(val as u8);
                    return;
                }
                let mem_end = self.mem_base + memory.len() as u64;
                if addr >= self.mem_base && addr < mem_end {
                    let off = (addr - self.mem_base) as usize;
                    let end = (off + size).min(memory.len());
                    for i in 0..(end - off) {
                        memory[off + i] = (val >> (i * 8)) as u8;
                    }
                }
            }
            MemBackend::Bus { bus } => {
                let access_size = match size {
                    1 => MemAccessSize::U8,
                    2 => MemAccessSize::U16,
                    4 => MemAccessSize::U32,
                    8 => MemAccessSize::U64,
                    _ => MemAccessSize::U8,
                };
                if bus.write(addr, access_size, val, self.initiator).is_err() {
                    tracing::trace!(
                        target: trace_cat::MMIO,
                        addr = format_args!("0x{addr:X}"),
                        size,
                        val = format_args!("0x{val:X}"),
                        "unmapped write"
                    );
                }
            }
        }
    }

    // ── Atomic physical memory access (MTTCG AMO/LR/SC) ───────

    fn phys_atomic_load(&self, addr: u64, size: MemAccessSize) -> u64 {
        match &self.backend {
            MemBackend::Flat { .. } => self.phys_read(addr, size as usize),
            MemBackend::Bus { bus } => bus.atomic_load(addr, size, self.initiator).unwrap_or(0),
        }
    }

    fn phys_atomic_rmw(&mut self, addr: u64, size: MemAccessSize, op: AtomicOp, src: u64) -> u64 {
        if let MemBackend::Bus { bus } = &self.backend {
            return bus
                .atomic_rmw(addr, size, op, src, self.initiator)
                .unwrap_or(0);
        }
        let old = self.phys_read(addr, size as usize);
        let new = apply_atomic_op(old, src, size, op);
        self.phys_write(addr, size as usize, new);
        old
    }

    fn phys_atomic_cas(&mut self, addr: u64, size: MemAccessSize, expected: u64, new: u64) -> u64 {
        if let MemBackend::Bus { bus } = &self.backend {
            return bus
                .atomic_cas(addr, size, expected, new, self.initiator)
                .unwrap_or(0);
        }
        let old = self.phys_read(addr, size as usize);
        if old == (expected & access_mask(size)) {
            self.phys_write(addr, size as usize, new);
        }
        old
    }

    // ── Virtual → Physical translation ────────────────────────

    /// Privilege level used for a data access. `mstatus.MPRV` makes M-mode
    /// perform loads and stores as the mode recorded in `MPP`.
    fn effective_priv(&self, access: mmu::AccessType) -> u8 {
        if !matches!(access, mmu::AccessType::Fetch)
            && self.priv_mode == csr::PRV_M
            && self.csr.mstatus & csr::MSTATUS_MPRV != 0
        {
            ((self.csr.mstatus & csr::MSTATUS_MPP_MASK) >> 11) as u8
        } else {
            self.priv_mode
        }
    }

    /// Implementation-specific PTE attribute bits (T-Head C908 uses 59-63).
    fn pte_attr_mask(&self) -> u64 {
        match self.cpu_type {
            RiscvCpuType::THeadC908 | RiscvCpuType::THeadC908Full | RiscvCpuType::THeadC908V => {
                0x1F << 59
            }
            _ => 0,
        }
    }

    fn translate_walk(
        &self,
        va: u64,
        access: mmu::AccessType,
        priv_mode: u8,
    ) -> Result<u64, mmu::PageFault> {
        mmu::translate_sv39(
            va,
            self.csr.satp,
            access,
            priv_mode,
            self.csr.mstatus,
            self.pte_attr_mask(),
            &|addr| self.phys_read(addr, 8),
        )
    }

    /// Translate a virtual address and enforce PMP on the resulting
    /// physical range.
    fn translate(
        &mut self,
        va: u64,
        access: mmu::AccessType,
        size: u64,
    ) -> Result<u64, mmu::PageFault> {
        let priv_mode = self.effective_priv(access);
        let mode = (self.csr.satp >> 60) & 0xF;
        let pa = if mode == 0 || priv_mode == csr::PRV_M {
            va
        } else if let Some(pa) = self.tlb.lookup(va, access) {
            pa
        } else {
            let pa = self.translate_walk(va, access, priv_mode)?;
            self.tlb.fill(va, pa, access);
            pa
        };
        if !pmp::check(&self.csr, priv_mode, pa, size, access) {
            return Err(mmu::PageFault::access_fault(access, va));
        }
        Ok(pa)
    }

    // ── Trap handling ─────────────────────────────────────────

    fn take_trap(&mut self, cause: u64, tval: u64) {
        // Any trap wakes a hart parked in WFI.
        self.wfi = false;
        let delegated = self.priv_mode <= csr::PRV_S && self.csr.is_delegated(cause);

        let is_interrupt = cause & (1u64 << 63) != 0;
        let kind = if is_interrupt {
            "interrupt"
        } else {
            "exception"
        };
        let to = if delegated { "S" } else { "M" };
        tracing::trace!(
            target: trace_cat::INT,
            step = self.insn_count,
            hart = self.csr.mhartid,
            kind = %kind,
            cause = format_args!("0x{:X}", cause),
            epc = format_args!("0x{:X}", self.pc),
            tval = format_args!("0x{:X}", tval),
            from = %priv_name(self.priv_mode),
            to = %to,
            "trap"
        );

        if delegated {
            let target = self.csr.trap_enter_s(self.pc, cause, tval, self.priv_mode);
            if target == 0 {
                self.halted = true;
            } else {
                self.pc = target;
                self.enter_priv(csr::PRV_S);
            }
        } else {
            let target = self.csr.trap_enter_m(self.pc, cause, tval, self.priv_mode);
            if target == 0 {
                self.halted = true;
            } else {
                self.pc = target;
                self.enter_priv(csr::PRV_M);
            }
        }
    }

    fn check_interrupt(&mut self) -> bool {
        self.sync_irq_lines();
        if let Some(cause) = self.csr.pending_interrupt(self.priv_mode) {
            self.take_trap(csr::MCAUSE_INTERRUPT | cause, 0);
            true
        } else {
            false
        }
    }

    fn trace_trap_return(&self, kind: &str, target: u64, mode: u8) {
        tracing::trace!(
            target: trace_cat::INT,
            hart = self.csr.mhartid,
            kind = %kind,
            target = format_args!("0x{:X}", target),
            from = %priv_name(self.priv_mode),
            to = %priv_name(mode),
            "trap return"
        );
    }

    // ── JIT helpers ────────────────────────────────────────────

    fn fill_fast_tlb(
        tlb: &mut [FastTlbEntry; FAST_TLB_SIZE],
        va: u64,
        pa: u64,
        dram: Option<(*mut u8, u64, u64)>,
    ) {
        if let Some((host_ptr, base, dram_size)) = dram {
            if pa >= base && pa < base + dram_size {
                let va_page = va >> 12;
                let idx = (va_page as usize) & (FAST_TLB_SIZE - 1);
                let addend = (host_ptr as u64)
                    .wrapping_sub(base)
                    .wrapping_add(pa & !0xFFF)
                    .wrapping_sub(va & !0xFFF);
                tlb[idx] = FastTlbEntry {
                    tag: va_page,
                    addend,
                };
            }
        }
    }

    fn jit_load(cpu_ptr: *mut u8, va: u64, size: usize, fault_out: *mut u64) -> u64 {
        let cpu = unsafe { &mut *(cpu_ptr as *mut RiscvCpu) };
        cpu.slow_loads += 1;
        let pa = match cpu.translate(va, mmu::AccessType::Load, size as u64) {
            Ok(pa) => pa,
            Err(f) => {
                cpu.jit_fault = Some((f.cause, f.tval));
                unsafe {
                    *fault_out = 1;
                }
                return 0;
            }
        };
        Self::fill_fast_tlb(&mut cpu.read_fast_tlb, va, pa, cpu.dram_host_ptr);
        cpu.phys_read(pa, size)
    }

    fn jit_store(cpu_ptr: *mut u8, va: u64, size: usize, val: u64, fault_out: *mut u64) -> u64 {
        let cpu = unsafe { &mut *(cpu_ptr as *mut RiscvCpu) };
        cpu.slow_stores += 1;
        let pa = match cpu.translate(va, mmu::AccessType::Store, size as u64) {
            Ok(pa) => pa,
            Err(f) => {
                cpu.jit_fault = Some((f.cause, f.tval));
                unsafe {
                    *fault_out = 1;
                }
                return 1;
            }
        };
        Self::fill_fast_tlb(&mut cpu.write_fast_tlb, va, pa, cpu.dram_host_ptr);
        cpu.phys_write(pa, size, val);
        0
    }

    fn jit_cbo_zero(cpu_ptr: *mut u8, base: u64, fault_out: *mut u64) -> u64 {
        let cpu = unsafe { &mut *(cpu_ptr as *mut RiscvCpu) };
        let base = base & !0x3F;
        for offset in (0..64).step_by(8) {
            let va = base + offset;
            let pa = match cpu.translate(va, mmu::AccessType::Store, 8) {
                Ok(pa) => pa,
                Err(f) => {
                    cpu.jit_fault = Some((f.cause, f.tval));
                    unsafe {
                        *fault_out = 1;
                    }
                    return 1;
                }
            };
            cpu.phys_write(pa, 8, 0);
        }
        0
    }

    fn jit_step(&mut self) -> bool {
        let jit = match self.jit.as_mut() {
            Some(j) => j as *mut JitEngine,
            None => return false,
        };

        if self.dram_host_ptr.is_none() {
            if let MemBackend::Flat { memory, .. } = &self.backend {
                self.dram_host_ptr = Some((
                    memory.as_ptr() as *mut u8,
                    self.mem_base,
                    memory.len() as u64,
                ));
            }
        }

        let mut state = JitCpuState {
            regs: self.regs,
            pc: self.pc,
            exit_reason: 0,
            exit_pc: 0,
            _pad: 0,
            insn_count: 0,
            raw_insn: 0,
            fregs: self.fregs.as_mut_ptr(),
            fcsr: self.csr.fcsr as u64,
            fp_dirty: 0,
            fs: self.csr.mstatus & csr::MSTATUS_FS_MASK,
        };

        let self_ptr = self as *mut RiscvCpu as *mut u8;
        let read_tlb_ptr = self.read_fast_tlb.as_mut_ptr();
        let write_tlb_ptr = self.write_fast_tlb.as_mut_ptr();
        let mut helper_ctx = HelperContext {
            cpu_ptr: self_ptr,
            load_fn: Self::jit_load,
            store_fn: Self::jit_store,
            read_tlb: read_tlb_ptr,
            write_tlb: write_tlb_ptr,
            fault: 0,
            cbo_zero_fn: Self::jit_cbo_zero,
        };
        self.jit_fault = None;

        let priv_mode = self.priv_mode;
        let satp = self.csr.satp;

        let fetch_fn = |pc: u64| -> Result<u64, (u64, u64)> {
            let cpu = unsafe { &mut *(self_ptr as *mut RiscvCpu) };
            let pa = match cpu.translate(pc, mmu::AccessType::Fetch, 2) {
                Ok(pa) => pa,
                Err(fault) => return Err((fault.cause, fault.tval)),
            };
            let lo = cpu.phys_read(pa, 2) as u16;
            if lo & 0x3 != 0x3 {
                Ok(lo as u64)
            } else {
                // A 32-bit instruction crossing a page boundary needs its own
                // translation for the second halfword; physical pages are not
                // guaranteed to be contiguous.
                let hi_pa = if pc & 0xfff == 0xffe {
                    match cpu.translate(pc + 2, mmu::AccessType::Fetch, 2) {
                        Ok(hi_pa) => hi_pa,
                        Err(fault) => return Err((fault.cause, fault.tval)),
                    }
                } else {
                    pa + 2
                };
                let mode = cpu.effective_priv(mmu::AccessType::Fetch);
                if !pmp::check(&cpu.csr, mode, pa, 2, mmu::AccessType::Fetch)
                    || !pmp::check(&cpu.csr, mode, hi_pa, 2, mmu::AccessType::Fetch)
                {
                    return Err((1, pc));
                }
                let hi = cpu.phys_read(hi_pa, 2) as u16;
                Ok(((hi as u64) << 16) | lo as u64)
            }
        };

        let jit = unsafe { &mut *jit };
        let ok = jit.execute(&mut state, &mut helper_ctx, priv_mode, satp, &fetch_fn);
        if !ok {
            return false;
        }

        // FP registers were updated in place through `state.fregs`; the
        // control/status register travels by value.
        self.csr.fcsr = state.fcsr as u32;
        if state.fp_dirty != 0 {
            self.csr.mstatus |= csr::MSTATUS_FS_DIRTY;
            // Translation blocks leave round-to-nearest set per operation; a
            // stray host flag (from min/max/compare) must not leak.
            fp::reset_host();
        }
        self.regs = state.regs;
        self.regs[0] = 0;
        self.insn_count += state.insn_count;

        match state.exit_reason {
            3 => {
                // BLOCK_END: normal exit, pc already set
                self.pc = state.pc;
            }
            1 => {
                // ECALL
                self.pc = state.exit_pc;
                let cause = match self.priv_mode {
                    0 => 8,
                    1 => 9,
                    3 => 11,
                    _ => 8,
                };
                self.take_trap(cause, 0);
            }
            2 => {
                // TRAP (unknown instruction): re-fetch the encoding so the
                // illegal-instruction trap reports mtval the same way the
                // interpreter does.
                self.pc = state.exit_pc;
                if let Some(raw) = self.fetch_raw_insn() {
                    self.cur_raw = raw;
                }
                self.illegal_insn();
            }
            4 => {
                // CSR — fall back to interpreter for this instruction
                self.pc = state.exit_pc;
                self.step_one_interp();
            }
            5 => {
                // MRET
                self.pc = state.exit_pc;
                self.insn_count += 1;
                if self.priv_mode != csr::PRV_M {
                    self.cur_raw = state.raw_insn as u32;
                    self.illegal_insn();
                } else {
                    let (pc, mode) = self.csr.mret();
                    self.trace_trap_return("mret", pc, mode);
                    self.pc = pc;
                    self.enter_priv(mode);
                }
            }
            6 => {
                // SRET
                self.pc = state.exit_pc;
                self.insn_count += 1;
                if self.priv_mode < csr::PRV_S
                    || (self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TSR != 0)
                {
                    self.cur_raw = state.raw_insn as u32;
                    self.illegal_insn();
                } else {
                    let (pc, mode) = self.csr.sret();
                    self.trace_trap_return("sret", pc, mode);
                    self.pc = pc;
                    self.enter_priv(mode);
                }
            }
            7 => {
                // WFI
                self.pc = state.exit_pc;
                self.insn_count += 1;
                if self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TW != 0 {
                    self.cur_raw = state.raw_insn as u32;
                    self.illegal_insn();
                } else {
                    self.wfi = true;
                    self.wfi_pulse = true;
                    self.pc += 4; // WFI is always 4 bytes
                }
            }
            8 => {
                // SFENCE — flush translation caches only. Translated blocks do
                // not embed translations (they use the runtime TLB), so the
                // native code stays valid; instruction-memory changes are
                // handled by FENCE.I instead.
                self.pc = state.exit_pc;
                self.insn_count += 1;
                if self.priv_mode < csr::PRV_S
                    || (self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TVM != 0)
                {
                    self.cur_raw = state.raw_insn as u32;
                    self.illegal_insn();
                } else {
                    self.pc += 4;
                    self.sfence_count += 1;
                    self.tlb.flush();
                    self.flush_fast_tlb();
                }
            }
            9 => {
                // AMO — fall back to interpreter
                self.pc = state.exit_pc;
                self.step_one_interp();
            }
            10 => {
                // FENCE.I
                self.pc = state.exit_pc;
                self.pc += 4;
                self.insn_count += 1;
                self.fence_i();
            }
            11 => {
                // EBREAK
                self.pc = state.exit_pc;
                self.take_trap(3, self.pc);
            }
            12 => {
                // JIT data-access fault: re-deliver the pending page fault
                // (epc is the faulting instruction, set by the block exit).
                self.pc = state.exit_pc;
                if let Some((cause, tval)) = self.jit_fault.take() {
                    self.take_trap(cause, tval);
                }
            }
            13 => {
                // FENCE — emitted as an exit only in MTTCG mode so the guest
                // barrier becomes a host SeqCst fence.
                self.pc = state.exit_pc;
                self.insn_count += 1;
                self.pc += 4;
                std::sync::atomic::fence(Ordering::SeqCst);
            }
            _ => {
                self.pc = state.pc;
            }
        }

        true
    }

    /// Re-fetch the instruction word at `self.pc` without taking traps.
    /// Used when translated code exits with an illegal-instruction trap so
    /// `mtval` carries the faulting encoding exactly as the interpreter does.
    fn fetch_raw_insn(&mut self) -> Option<u32> {
        let pa = self.translate(self.pc, mmu::AccessType::Fetch, 2).ok()?;
        let half = self.phys_read(pa, 2) as u16;
        if half & 0x3 != 0x3 {
            return Some(half as u32);
        }
        let hi_pa = if self.pc & 0xfff == 0xffe {
            self.translate(self.pc + 2, mmu::AccessType::Fetch, 2)
                .ok()?
        } else {
            pa + 2
        };
        Some(((self.phys_read(hi_pa, 2) as u32) << 16) | half as u32)
    }

    fn step_one_interp(&mut self) {
        let fetch_pa = match self.translate(self.pc, mmu::AccessType::Fetch, 2) {
            Ok(pa) => pa,
            Err(fault) => {
                self.take_trap(fault.cause, fault.tval);
                return;
            }
        };

        let half = self.phys_read(fetch_pa, 2) as u16;

        let (raw_insn, insn) = if half & 0x3 != 0x3 {
            if !self.cpu_type.has_compressed() {
                self.cur_raw = half as u32;
                self.illegal_insn();
                return;
            }
            self.insn_size = 2;
            (half as u32, decode_compressed(half))
        } else {
            self.insn_size = 4;
            let mode = self.effective_priv(mmu::AccessType::Fetch);
            // A 32-bit instruction crossing a page boundary needs its own
            // translation for the second halfword; physical pages are not
            // guaranteed to be contiguous.
            let hi_pa = if self.pc & 0xfff == 0xffe {
                match self.translate(self.pc + 2, mmu::AccessType::Fetch, 2) {
                    Ok(pa) => pa,
                    Err(fault) => {
                        self.take_trap(fault.cause, fault.tval);
                        return;
                    }
                }
            } else {
                fetch_pa + 2
            };
            if !pmp::check(&self.csr, mode, fetch_pa, 2, mmu::AccessType::Fetch)
                || !pmp::check(&self.csr, mode, hi_pa, 2, mmu::AccessType::Fetch)
            {
                self.take_trap(1, self.pc);
                return;
            }
            let raw = (self.phys_read(hi_pa, 2) as u32) << 16 | half as u32;
            (raw, decode(raw))
        };

        self.cur_raw = raw_insn;
        tracing::trace!(
            target: trace_cat::EXEC,
            step = self.insn_count,
            hart = self.csr.mhartid,
            pc = format_args!("0x{:08X}", self.pc),
            priv = %priv_name(self.priv_mode),
            insn = format_args!("0x{:08X}", raw_insn),
            decoded = ?insn,
            "exec"
        );

        self.execute(insn);
        self.regs[0] = 0;
        self.insn_count += 1;

        if tracing::enabled!(target: trace_cat::CPU, tracing::Level::TRACE) {
            use std::fmt::Write as _;
            let mut regs = String::with_capacity(32 * 18);
            for (idx, value) in self.regs.iter().enumerate().skip(1) {
                if idx > 1 {
                    regs.push(' ');
                }
                let _ = write!(regs, "x{idx}=0x{value:016X}");
            }
            tracing::trace!(
                target: trace_cat::CPU,
                step = self.insn_count,
                hart = self.csr.mhartid,
                pc = format_args!("0x{:08X}", self.pc),
                priv = %priv_name(self.priv_mode),
                regs = %regs,
                "cpu"
            );
        }
    }

    // ── Execute ───────────────────────────────────────────────

    fn set_rd(&mut self, rd: u8, val: u64) {
        if rd != 0 {
            self.regs[rd as usize] = val;
        }
    }

    /// FP instructions and the fflags/frm/fcsr CSRs are illegal while
    /// `mstatus.FS` is Off.
    fn require_fp(&mut self) -> bool {
        if self.csr.mstatus & csr::MSTATUS_FS_MASK == 0 {
            self.illegal_insn();
            false
        } else {
            true
        }
    }

    /// Illegal-instruction trap carrying the faulting instruction bits in
    /// `stval`/`mtval` (required by the RT-Smart lazy vector-enable handler).
    fn illegal_insn(&mut self) {
        let raw = self.cur_raw;
        // A vector trap while VS is Off is the kernel's lazy-enable signal,
        // not a coverage gap; the retry (with VS on) is the one that counts.
        if matches!(raw & 0x7f, 0x07 | 0x27 | 0x57) && self.csr.mstatus & csr::MSTATUS_VS_MASK != 0
        {
            rvv_census::record_trap(raw, self.pc);
        }
        self.take_trap(2, raw as u64);
    }

    /// Vector instructions are illegal unless the CPU profile implements V
    /// and `mstatus.VS` is On. The kernel sets VS to Initial and retries
    /// after seeing the trap.
    fn require_vector(&mut self) -> bool {
        if !self.cpu_type.has_vector() || self.csr.mstatus & csr::MSTATUS_VS_MASK == 0 {
            self.illegal_insn();
            false
        } else {
            true
        }
    }

    /// Mark the vector state dirty whenever an instruction modifies it.
    fn mark_vector_dirty(&mut self) {
        self.csr.mstatus = (self.csr.mstatus & !csr::MSTATUS_VS_MASK) | csr::MSTATUS_VS_DIRTY;
    }

    // ── Floating-point helpers ────────────────────────────────

    #[cfg(test)]
    fn fp32(&self, r: u8) -> f32 {
        f32::from_bits(self.fregs[r as usize] as u32)
    }

    #[cfg(test)]
    fn fp64(&self, r: u8) -> f64 {
        f64::from_bits(self.fregs[r as usize])
    }

    fn set_fp32(&mut self, r: u8, value: f32) {
        self.fregs[r as usize] = 0xFFFF_FFFF_0000_0000 | value.to_bits() as u64;
    }

    fn set_fp32_bits(&mut self, r: u8, bits: u32) {
        self.fregs[r as usize] = 0xFFFF_FFFF_0000_0000 | bits as u64;
    }

    fn set_fp64(&mut self, r: u8, value: f64) {
        self.fregs[r as usize] = value.to_bits();
    }

    fn mark_fp_dirty(&mut self) {
        self.csr.mstatus |= csr::MSTATUS_FS_DIRTY;
    }

    /// Current vector fixed-point rounding mode (VCSR.vxrm).
    fn vxrm(&self) -> u8 {
        ((self.csr.vcsr >> 1) & 3) as u8
    }

    /// Sticky fixed-point saturation flag (VCSR.vxsat).
    fn set_vxsat(&mut self) {
        self.csr.vcsr |= 1;
    }

    /// Apply the VXRM rounding increment before an unsigned right shift.
    fn round_u128(value: u128, shift: u32, vxrm: u8) -> u128 {
        if shift == 0 {
            return value;
        }
        let lsb = 1u128 << shift;
        let half = lsb >> 1;
        match vxrm {
            0 => value.wrapping_add(half), // RNU
            1 => {
                // RNE: round up on a tie only when the kept LSB is odd.
                if value & half != 0 && (value & (half - 1) != 0 || value & lsb != 0) {
                    value.wrapping_add(lsb)
                } else {
                    value
                }
            }
            2 => value, // RDN
            _ => {
                // ROD: jam the shifted-out bits into the kept LSB.
                if value & (lsb - 1) != 0 {
                    value | lsb
                } else {
                    value
                }
            }
        }
    }

    /// Signed variant of [`Self::round_u128`], operating on the two's
    /// complement bit pattern like Spike's `INT_ROUNDING`.
    fn round_i128(value: i128, shift: u32, vxrm: u8) -> i128 {
        Self::round_u128(value as u128, shift, vxrm) as i128
    }

    fn execute_fp_load(&mut self, width: u8, rd: u8, rs1: u8, offset: i64) {
        let va = self.regs[rs1 as usize].wrapping_add(offset as u64);
        let pa = match self.translate(va, mmu::AccessType::Load, width as u64) {
            Ok(pa) => pa,
            Err(fault) => {
                self.take_trap(fault.cause, fault.tval);
                return;
            }
        };
        if width == 4 {
            self.set_fp32_bits(rd, self.phys_read(pa, 4) as u32);
        } else {
            self.fregs[rd as usize] = self.phys_read(pa, 8);
        }
        self.mark_fp_dirty();
        self.pc += self.insn_size;
    }

    fn execute_fp_store(&mut self, width: u8, rs1: u8, rs2: u8, offset: i64) {
        let va = self.regs[rs1 as usize].wrapping_add(offset as u64);
        let pa = match self.translate(va, mmu::AccessType::Store, width as u64) {
            Ok(pa) => pa,
            Err(fault) => {
                self.take_trap(fault.cause, fault.tval);
                return;
            }
        };
        let value = if width == 4 {
            self.fregs[rs2 as usize] & 0xFFFF_FFFF
        } else {
            self.fregs[rs2 as usize]
        };
        self.phys_write(pa, width as usize, value);
        self.mark_fp_dirty();
        self.pc += self.insn_size;
    }

    fn frm(&self) -> u8 {
        ((self.csr.fcsr >> 5) & 0x7) as u8
    }

    fn add_fflags(&mut self, flags: u32) {
        if flags != 0 {
            self.csr.fcsr |= flags;
        }
    }

    fn fp_binary(&mut self, is_double: bool, rm: u8, rd: u8, rs1: u8, rs2: u8, op: u8) {
        let frm = self.frm();
        fp::begin(rm, frm);
        if is_double {
            let a = f64::from_bits(self.fregs[rs1 as usize]);
            let b = f64::from_bits(self.fregs[rs2 as usize]);
            let value = match op {
                0 => a + b,
                1 => a - b,
                2 => a * b,
                _ => a / b,
            };
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::canonical_f64(value).to_bits();
        } else {
            let a = fp::single_value(self.fregs[rs1 as usize]);
            let b = fp::single_value(self.fregs[rs2 as usize]);
            let value = match op {
                0 => a + b,
                1 => a - b,
                2 => a * b,
                _ => a / b,
            };
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::nan_box(fp::canonical_f32(value).to_bits());
        }
    }

    fn fp_sqrt(&mut self, is_double: bool, rm: u8, rd: u8, rs1: u8) {
        let frm = self.frm();
        fp::begin(rm, frm);
        if is_double {
            let a = f64::from_bits(self.fregs[rs1 as usize]);
            let value = a.sqrt();
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::canonical_f64(value).to_bits();
        } else {
            let a = fp::single_value(self.fregs[rs1 as usize]);
            let value = a.sqrt();
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::nan_box(fp::canonical_f32(value).to_bits());
        }
    }

    /// RISC-V FMIN/FMAX semantics: a single NaN operand is ignored, two NaN
    /// operands produce the canonical NaN, and two zeros keep the sign the
    /// instruction requires.
    fn fp_minmax(a: f64, b: f64, take_max: bool) -> f64 {
        if a.is_nan() && b.is_nan() {
            return f64::from_bits(0x7FF8_0000_0000_0000);
        }
        if a.is_nan() {
            return b;
        }
        if b.is_nan() {
            return a;
        }
        if a == 0.0 && b == 0.0 {
            return if take_max { 0.0 } else { -0.0 };
        }
        if take_max {
            a.max(b)
        } else {
            a.min(b)
        }
    }

    fn fp_class(bits: u64, double: bool) -> u64 {
        let (sign, exp, frac, qnan) = if double {
            (
                bits >> 63,
                (bits >> 52) & 0x7FF,
                bits & 0x000F_FFFF_FFFF_FFFF,
                1u64 << 51,
            )
        } else {
            (
                (bits >> 31) & 1,
                (bits >> 23) & 0xFF,
                bits & 0x007F_FFFF,
                1u64 << 22,
            )
        };
        let negative = sign != 0;
        if exp == if double { 0x7FF } else { 0xFF } {
            return if frac == 0 {
                if negative {
                    1 << 0
                } else {
                    1 << 7
                }
            } else if frac & qnan != 0 {
                1 << 9
            } else {
                1 << 8
            };
        }
        if exp == 0 {
            if frac == 0 {
                if negative {
                    1 << 3
                } else {
                    1 << 4
                }
            } else if negative {
                1 << 2
            } else {
                1 << 5
            }
        } else if negative {
            1 << 1
        } else {
            1 << 6
        }
    }

    fn execute_fp_op(&mut self, funct7: u8, funct3: u8, rd: u8, rs1: u8, rs2: u8) {
        let is_double = funct7 & 1 != 0;
        match funct7 {
            0x00 | 0x01 => self.fp_binary(is_double, funct3, rd, rs1, rs2, 0),
            0x04 | 0x05 => self.fp_binary(is_double, funct3, rd, rs1, rs2, 1),
            0x08 | 0x09 => self.fp_binary(is_double, funct3, rd, rs1, rs2, 2),
            0x0C | 0x0D => self.fp_binary(is_double, funct3, rd, rs1, rs2, 3),
            0x2C | 0x2D => self.fp_sqrt(is_double, funct3, rd, rs1),
            0x10 | 0x11 => {
                let (a, b, sign_mask) = if is_double {
                    (
                        self.fregs[rs1 as usize],
                        self.fregs[rs2 as usize],
                        1u64 << 63,
                    )
                } else {
                    (
                        fp::single_bits(self.fregs[rs1 as usize]) as u64,
                        fp::single_bits(self.fregs[rs2 as usize]) as u64,
                        1u64 << 31,
                    )
                };
                let sign = match funct3 {
                    0 => b & sign_mask,
                    1 => (!b) & sign_mask,
                    _ => (a ^ b) & sign_mask,
                };
                let out = (a & !sign_mask) | sign;
                if is_double {
                    self.fregs[rd as usize] = out;
                } else {
                    self.set_fp32_bits(rd, out as u32);
                }
            }
            0x14 | 0x15 => {
                let take_max = funct3 != 0;
                if is_double {
                    if fp::is_snan_f64(self.fregs[rs1 as usize])
                        || fp::is_snan_f64(self.fregs[rs2 as usize])
                    {
                        self.add_fflags(fp::FFLAG_NV);
                    }
                    let a = f64::from_bits(self.fregs[rs1 as usize]);
                    let b = f64::from_bits(self.fregs[rs2 as usize]);
                    self.set_fp64(rd, Self::fp_minmax(a, b, take_max));
                } else {
                    let a_bits = fp::single_bits(self.fregs[rs1 as usize]);
                    let b_bits = fp::single_bits(self.fregs[rs2 as usize]);
                    if fp::is_snan_f32(a_bits) || fp::is_snan_f32(b_bits) {
                        self.add_fflags(fp::FFLAG_NV);
                    }
                    let a = f32::from_bits(a_bits);
                    let b = f32::from_bits(b_bits);
                    self.set_fp32(rd, Self::fp_minmax(a as f64, b as f64, take_max) as f32);
                }
            }
            0x20 => {
                let (bits, flags) =
                    fp::fcvt_fmt(self.fregs[rs1 as usize], true, false, funct3, self.frm());
                self.add_fflags(flags);
                self.fregs[rd as usize] = bits;
            }
            0x21 => {
                let (bits, flags) =
                    fp::fcvt_fmt(self.fregs[rs1 as usize], false, true, funct3, self.frm());
                self.add_fflags(flags);
                self.fregs[rd as usize] = bits;
            }
            0x50 | 0x51 => {
                let (a_nan, b_nan, a_snan, b_snan, result) = if is_double {
                    let a_bits = self.fregs[rs1 as usize];
                    let b_bits = self.fregs[rs2 as usize];
                    let a = f64::from_bits(a_bits);
                    let b = f64::from_bits(b_bits);
                    (
                        a.is_nan(),
                        b.is_nan(),
                        fp::is_snan_f64(a_bits),
                        fp::is_snan_f64(b_bits),
                        match funct3 {
                            2 => a == b,
                            1 => a < b,
                            _ => a <= b,
                        },
                    )
                } else {
                    let a_bits = fp::single_bits(self.fregs[rs1 as usize]);
                    let b_bits = fp::single_bits(self.fregs[rs2 as usize]);
                    let a = f32::from_bits(a_bits);
                    let b = f32::from_bits(b_bits);
                    (
                        a.is_nan(),
                        b.is_nan(),
                        fp::is_snan_f32(a_bits),
                        fp::is_snan_f32(b_bits),
                        match funct3 {
                            2 => a == b,
                            1 => a < b,
                            _ => a <= b,
                        },
                    )
                };
                let invalid = if funct3 == 2 {
                    a_snan || b_snan
                } else {
                    a_nan || b_nan
                };
                if invalid {
                    self.add_fflags(fp::FFLAG_NV);
                }
                self.set_rd(rd, result as u64);
            }
            0x60 | 0x61 => {
                let value = if is_double {
                    f64::from_bits(self.fregs[rs1 as usize])
                } else {
                    fp::single_value(self.fregs[rs1 as usize]) as f64
                };
                let (result, flags) = fp::fcvt_to_int(value, rs2, funct3, self.frm());
                self.add_fflags(flags);
                self.set_rd(rd, result);
            }
            0x68 | 0x69 => {
                let (bits, flags) =
                    fp::fcvt_from_int(self.regs[rs1 as usize], rs2, is_double, funct3, self.frm());
                self.add_fflags(flags);
                self.fregs[rd as usize] = bits;
            }
            0x70 => {
                if funct3 == 1 {
                    let bits = fp::single_bits(self.fregs[rs1 as usize]) as u64;
                    self.set_rd(rd, Self::fp_class(bits, false));
                } else {
                    let val = self.fregs[rs1 as usize] as u32 as i32 as i64 as u64;
                    self.set_rd(rd, val);
                }
            }
            0x71 => {
                if funct3 == 1 {
                    self.set_rd(rd, Self::fp_class(self.fregs[rs1 as usize], true));
                } else {
                    self.set_rd(rd, self.fregs[rs1 as usize]);
                }
            }
            0x78 => self.set_fp32_bits(rd, self.regs[rs1 as usize] as u32),
            0x79 => self.fregs[rd as usize] = self.regs[rs1 as usize],
            _ => {
                self.illegal_insn();
                return;
            }
        }
        self.mark_fp_dirty();
        self.pc += self.insn_size;
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_fp_fma(
        &mut self,
        opcode: u8,
        funct7: u8,
        rm: u8,
        rd: u8,
        rs1: u8,
        rs2: u8,
        rs3: u8,
    ) {
        let is_double = funct7 & 1 != 0;
        let frm = self.frm();
        fp::begin(rm, frm);
        if is_double {
            let a = f64::from_bits(self.fregs[rs1 as usize]);
            let b = f64::from_bits(self.fregs[rs2 as usize]);
            let c = f64::from_bits(self.fregs[rs3 as usize]);
            let value = match opcode {
                0x43 => fp::fma_f64(a, b, c),
                0x47 => fp::fma_f64(a, b, -c),
                0x4B => fp::fma_f64(-a, b, c),
                _ => fp::fma_f64(-a, b, -c),
            };
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::canonical_f64(value).to_bits();
        } else {
            let a = fp::single_value(self.fregs[rs1 as usize]);
            let b = fp::single_value(self.fregs[rs2 as usize]);
            let c = fp::single_value(self.fregs[rs3 as usize]);
            let value = match opcode {
                0x43 => fp::fma_f32(a, b, c),
                0x47 => fp::fma_f32(a, b, -c),
                0x4B => fp::fma_f32(-a, b, c),
                _ => fp::fma_f32(-a, b, -c),
            };
            let flags = fp::end();
            self.add_fflags(flags);
            self.fregs[rd as usize] = fp::nan_box(fp::canonical_f32(value).to_bits());
        }
        self.mark_fp_dirty();
        self.pc += self.insn_size;
    }

    fn execute_cbo(&mut self, op: u8, rs1: u8) {
        match op {
            0..=2 => {}
            4 => {
                let base = self.regs[rs1 as usize] & !0x3F;
                for offset in (0..64).step_by(8) {
                    let va = base + offset;
                    let pa = match self.translate(va, mmu::AccessType::Store, 8) {
                        Ok(pa) => pa,
                        Err(fault) => {
                            self.take_trap(fault.cause, fault.tval);
                            return;
                        }
                    };
                    self.phys_write(pa, 8, 0);
                }
            }
            _ => {
                self.illegal_insn();
                return;
            }
        }
        self.pc += self.insn_size;
    }

    // ── T-Head XThead vendor instructions ─────────────────────

    /// Execute one T-Head XThead instruction (opcode `0x0B`).
    fn execute_thead(&mut self, raw: u32) {
        let f3 = ((raw >> 12) & 0x7) as u8;
        let rd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let hi6 = (raw >> 26) & 0x3F;

        match f3 {
            0 => {
                // XTheadCmo cache maintenance is a no-op for this model.
                if rd == 0 && (raw >> 25) & 0x7F <= 1 {
                    self.pc += self.insn_size;
                } else {
                    self.illegal_insn();
                }
            }
            1 => self.execute_thead_alu(raw, rd, rs1, rs2, hi6),
            2 | 3 => self.execute_thead_extract(raw, rd, rs1, f3 == 2),
            4 | 5 => self.execute_thead_mem(raw, rd, rs1, rs2, f3 == 4),
            6 | 7 => self.execute_thead_fmem(raw, rd, rs1, rs2, f3 == 6),
            _ => self.take_trap(2, 0),
        }
    }

    /// XTheadBa/Bb/Bs/CondMov/Fmv/Mac register operations.
    fn execute_thead_alu(&mut self, raw: u32, rd: u8, rs1: u8, rs2: u8, hi6: u32) {
        let dst = rd as usize;
        let src1 = self.regs[rs1 as usize];
        let src2 = self.regs[rs2 as usize];
        let acc = self.regs[dst];

        match hi6 {
            // th.srri (rotate right) and th.tst (bit test).
            0b000100 => {
                let shamt = (raw >> 20) & 0x3F;
                self.set_rd(rd, src1.rotate_right(shamt));
            }
            // th.srriw: 32-bit rotate right, sign-extended (the XTheadBb
            // alternate encoding of roriw). bit25 is part of its funct7 and
            // must be clear; a set bit is not a valid instruction.
            0b000101 if (raw >> 25) & 1 == 0 => {
                let shamt = (raw >> 20) & 0x1F;
                let value = (src1 as u32).rotate_right(shamt) as i32 as i64 as u64;
                self.set_rd(rd, value);
            }
            0b100010 => {
                let shamt = (raw >> 20) & 0x3F;
                self.set_rd(rd, (src1 >> shamt) & 1);
            }
            _ => {
                let funct7 = ((raw >> 25) & 0x7F) as u8;
                // These encodings fix the rs2 field to zero.
                if rs2 != 0 && matches!(funct7, 0x40..=0x43 | 0x48 | 0x50 | 0x60) {
                    self.illegal_insn();
                    return;
                }
                match funct7 {
                    0x00 => self.set_rd(rd, src1.wrapping_add(src2)),
                    0x01..=0x03 => {
                        // th.addsl{1,2,3}: shift is applied to rs2.
                        self.set_rd(rd, src1.wrapping_add(src2 << funct7));
                    }
                    0x40 => {
                        // th.tstnbz: inverted orc.b.
                        let mut out = 0u64;
                        for byte in 0..8 {
                            if (src1 >> (byte * 8)) & 0xFF == 0 {
                                out |= 0xFF << (byte * 8);
                            }
                        }
                        self.set_rd(rd, out);
                    }
                    0x41 => self.set_rd(rd, src1.swap_bytes()),
                    0x42 => self.set_rd(rd, (!src1).leading_zeros() as u64),
                    0x43 => self.set_rd(rd, src1.leading_zeros() as u64),
                    0x48 => {
                        let v = (src1 as u32).swap_bytes();
                        self.set_rd(rd, v as i32 as i64 as u64);
                    }
                    0x50 => {
                        // th.fmv.hw.x: f[rd][63:32] = rs1[31:0].
                        self.fregs[dst] =
                            (self.fregs[dst] & 0xFFFF_FFFF) | ((src1 & 0xFFFF_FFFF) << 32);
                        self.mark_fp_dirty();
                    }
                    0x60 => {
                        // th.fmv.x.hw: rd = f[rs1][63:32].
                        self.set_rd(rd, (self.fregs[rs1 as usize] >> 32) & 0xFFFF_FFFF);
                    }
                    0x10 => self.set_rd(rd, acc.wrapping_add(src1.wrapping_mul(src2))),
                    0x11 => self.set_rd(rd, acc.wrapping_sub(src1.wrapping_mul(src2))),
                    0x12 => {
                        let v = (acc as u32).wrapping_add(src1.wrapping_mul(src2) as u32);
                        self.set_rd(rd, v as i32 as i64 as u64);
                    }
                    0x13 => {
                        let v = (acc as u32).wrapping_sub(src1.wrapping_mul(src2) as u32);
                        self.set_rd(rd, v as i32 as i64 as u64);
                    }
                    0x14 => {
                        let p = (src1 as i16 as i32).wrapping_mul(src2 as i16 as i32);
                        let v = (acc as u32).wrapping_add(p as u32);
                        self.set_rd(rd, v as i32 as i64 as u64);
                    }
                    0x15 => {
                        let p = (src1 as i16 as i32).wrapping_mul(src2 as i16 as i32);
                        let v = (acc as u32).wrapping_sub(p as u32);
                        self.set_rd(rd, v as i32 as i64 as u64);
                    }
                    0x20 => {
                        // th.mveqz
                        if src2 == 0 {
                            self.set_rd(rd, src1);
                        }
                    }
                    0x21 => {
                        // th.mvnez
                        if src2 != 0 {
                            self.set_rd(rd, src1);
                        }
                    }
                    _ => {
                        self.illegal_insn();
                        return;
                    }
                }
            }
        }
        self.pc += self.insn_size;
    }

    /// th.ext / th.extu bitfield extraction.
    fn execute_thead_extract(&mut self, raw: u32, rd: u8, rs1: u8, signed: bool) {
        let msb = (raw >> 26) & 0x3F;
        let lsb = (raw >> 20) & 0x3F;
        if lsb <= msb {
            let width = msb - lsb + 1;
            let mask = if width == 64 {
                u64::MAX
            } else {
                (1u64 << width) - 1
            };
            let mut val = (self.regs[rs1 as usize] >> lsb) & mask;
            if signed && val & (1u64 << (width - 1)) != 0 {
                val |= !mask;
            }
            self.set_rd(rd, val);
        }
        self.pc += self.insn_size;
    }

    fn thead_load_val(&mut self, va: u64, size: u64, signed: bool) -> Option<u64> {
        let pa = match self.translate(va, mmu::AccessType::Load, size) {
            Ok(pa) => pa,
            Err(fault) => {
                self.take_trap(fault.cause, fault.tval);
                return None;
            }
        };
        Some(match (size, signed) {
            (1, true) => self.phys_read(pa, 1) as i8 as i64 as u64,
            (1, false) => self.phys_read(pa, 1) & 0xFF,
            (2, true) => self.phys_read(pa, 2) as i16 as i64 as u64,
            (2, false) => self.phys_read(pa, 2) & 0xFFFF,
            (4, true) => self.phys_read(pa, 4) as i32 as i64 as u64,
            (4, false) => self.phys_read(pa, 4) & 0xFFFF_FFFF,
            _ => self.phys_read(pa, 8),
        })
    }

    fn thead_store_val(&mut self, va: u64, size: u64, val: u64) -> bool {
        let pa = match self.translate(va, mmu::AccessType::Store, size) {
            Ok(pa) => pa,
            Err(fault) => {
                self.take_trap(fault.cause, fault.tval);
                return false;
            }
        };
        self.phys_write(pa, size as usize, val);
        true
    }

    /// XTheadMemIdx / XTheadMemPair memory operations.
    fn execute_thead_mem(&mut self, raw: u32, rd: u8, rs1: u8, rs2: u8, load: bool) {
        let hi5 = (raw >> 27) & 0x1F;
        let imm2 = (raw >> 25) & 0x3;
        let imm5 = ((((raw >> 20) & 0x1F) << 27) as i32 >> 27) as i64;
        let inc_imm = (imm5 as u64) << imm2;
        let base = self.regs[rs1 as usize];

        // Increment forms (th.ldia/ldib, th.sdia/sdib, ...).
        let inc = match hi5 {
            0x0F | 0x0D => Some((8, true)),
            0x0B | 0x09 => Some((4, true)),
            0x1B | 0x19 => Some((4, false)),
            0x07 | 0x05 => Some((2, true)),
            0x17 | 0x15 => Some((2, false)),
            0x03 | 0x01 => Some((1, true)),
            0x13 | 0x11 => Some((1, false)),
            _ => None,
        };
        if let Some((size, signed)) = inc {
            if load {
                if rs1 == rd {
                    self.illegal_insn();
                    return;
                }
                let preinc = hi5 & 0x2 == 0;
                let va = base.wrapping_add(if preinc { inc_imm } else { 0 });
                let Some(val) = self.thead_load_val(va, size, signed) else {
                    return;
                };
                self.regs[rs1 as usize] = base.wrapping_add(inc_imm);
                self.set_rd(rd, val);
            } else {
                if !matches!(hi5, 0x0F | 0x0D | 0x0B | 0x09 | 0x07 | 0x05 | 0x03 | 0x01) {
                    self.illegal_insn();
                    return;
                }
                let preinc = hi5 & 0x2 == 0;
                let va = base.wrapping_add(if preinc { inc_imm } else { 0 });
                let val = self.regs[rd as usize];
                if !self.thead_store_val(va, size, val) {
                    return;
                }
                self.regs[rs1 as usize] = base.wrapping_add(inc_imm);
            }
            self.pc += self.insn_size;
            return;
        }

        // Indexed forms (th.lrd/..., th.lurd/..., th.srd/..., th.surd/...).
        let idx = match hi5 {
            0x0C => Some((8, true, false)),
            0x08 => Some((4, true, false)),
            0x18 => Some((4, false, false)),
            0x04 => Some((2, true, false)),
            0x14 => Some((2, false, false)),
            0x00 => Some((1, true, false)),
            0x10 => Some((1, false, false)),
            0x0E => Some((8, true, true)),
            0x0A => Some((4, true, true)),
            0x1A => Some((4, false, true)),
            0x06 => Some((2, true, true)),
            0x16 => Some((2, false, true)),
            0x02 => Some((1, true, true)),
            0x12 => Some((1, false, true)),
            _ => None,
        };
        if let Some((size, signed, zext_offs)) = idx {
            if !load && !matches!(hi5, 0x0C | 0x08 | 0x04 | 0x00 | 0x0E | 0x0A | 0x06 | 0x02) {
                self.illegal_insn();
                return;
            }
            let offset = if zext_offs {
                self.regs[rs2 as usize] & 0xFFFF_FFFF
            } else {
                self.regs[rs2 as usize]
            };
            let va = base.wrapping_add(offset << imm2);
            if load {
                let Some(val) = self.thead_load_val(va, size, signed) else {
                    return;
                };
                self.set_rd(rd, val);
            } else {
                let val = self.regs[rd as usize];
                if !self.thead_store_val(va, size, val) {
                    return;
                }
            }
            self.pc += self.insn_size;
            return;
        }

        // Pair forms (th.ldd/lwd/lwud/sdd/swd). rd2 lives in bits 24:20.
        let pair_ok = if load {
            matches!(hi5, 0x1F | 0x1C | 0x1E)
        } else {
            matches!(hi5, 0x1F | 0x1C)
        };
        if !pair_ok {
            self.illegal_insn();
            return;
        }
        let (size, signed, shamt) = match hi5 {
            0x1F => (8u64, false, 4u32),
            0x1E => (4, false, 3),
            _ => (4, true, 3),
        };
        if load && (rs1 == rd || rs1 == rs2 || rd == rs2) {
            self.illegal_insn();
            return;
        }
        let imm = (imm2 as u64) << shamt;
        let va1 = base.wrapping_add(imm);
        let va2 = va1.wrapping_add(size);
        if load {
            let Some(v1) = self.thead_load_val(va1, size, signed) else {
                return;
            };
            let Some(v2) = self.thead_load_val(va2, size, signed) else {
                return;
            };
            self.set_rd(rd, v1);
            self.set_rd(rs2, v2);
        } else {
            let v1 = self.regs[rd as usize];
            let v2 = self.regs[rs2 as usize];
            if !self.thead_store_val(va1, size, v1) {
                return;
            }
            if !self.thead_store_val(va2, size, v2) {
                return;
            }
        }
        self.pc += self.insn_size;
    }

    /// XTheadFMemIdx floating-point indexed loads and stores.
    fn execute_thead_fmem(&mut self, raw: u32, rd: u8, rs1: u8, rs2: u8, load: bool) {
        let hi5 = (raw >> 27) & 0x1F;
        let imm2 = (raw >> 25) & 0x3;
        let (size, zext_offs) = match hi5 {
            0x0C => (8u64, false),
            0x08 => (4, false),
            0x0E => (8, true),
            0x0A => (4, true),
            _ => {
                self.illegal_insn();
                return;
            }
        };
        let offset = if zext_offs {
            self.regs[rs2 as usize] & 0xFFFF_FFFF
        } else {
            self.regs[rs2 as usize]
        };
        let va = self.regs[rs1 as usize].wrapping_add(offset << imm2);
        if load {
            let pa = match self.translate(va, mmu::AccessType::Load, size) {
                Ok(pa) => pa,
                Err(fault) => {
                    self.take_trap(fault.cause, fault.tval);
                    return;
                }
            };
            if size == 4 {
                self.set_fp32_bits(rd, self.phys_read(pa, 4) as u32);
            } else {
                self.fregs[rd as usize] = self.phys_read(pa, 8);
            }
            self.mark_fp_dirty();
        } else {
            let pa = match self.translate(va, mmu::AccessType::Store, size) {
                Ok(pa) => pa,
                Err(fault) => {
                    self.take_trap(fault.cause, fault.tval);
                    return;
                }
            };
            let val = if size == 4 {
                self.fregs[rd as usize] & 0xFFFF_FFFF
            } else {
                self.fregs[rd as usize]
            };
            self.phys_write(pa, size as usize, val);
        }
        self.pc += self.insn_size;
    }

    fn execute_bitmanip(&mut self, opcode: u8, funct7: u8, funct3: u8, rd: u8, rs1: u8, rs2: u8) {
        let a = self.regs[rs1 as usize];
        let b = self.regs[rs2 as usize];
        let value = match (opcode, funct7, funct3) {
            (0x33, 0x10, 2) => a.wrapping_shl(1).wrapping_add(b),
            (0x33, 0x10, 4) => a.wrapping_shl(2).wrapping_add(b),
            (0x33, 0x10, 6) => a.wrapping_shl(3).wrapping_add(b),
            (0x33, 0x20, 4) => !(a ^ b),
            (0x33, 0x20, 6) => a | !b,
            (0x33, 0x20, 7) => a & !b,
            (0x33, 0x05, 1) => Self::clmul(a, b).0,
            (0x33, 0x05, 2) => {
                let (lo, hi) = Self::clmul(a, b);
                (lo >> 63) | (hi << 1)
            }
            (0x33, 0x05, 3) => Self::clmul(a, b).1,
            (0x33, 0x05, 4) => (a as i64).min(b as i64) as u64,
            (0x33, 0x05, 5) => a.min(b),
            (0x33, 0x05, 6) => (a as i64).max(b as i64) as u64,
            (0x33, 0x05, 7) => a.max(b),
            (0x33, 0x14, 1) => a | (1u64 << (b & 63)),
            (0x33, 0x24, 1) => a & !(1u64 << (b & 63)),
            (0x33, 0x24, 5) => (a >> (b & 63)) & 1,
            (0x33, 0x34, 1) => a ^ (1u64 << (b & 63)),
            (0x33, 0x30, 1) => a.rotate_left((b & 63) as u32),
            (0x33, 0x30, 5) => a.rotate_right((b & 63) as u32),
            (0x3B, 0x04, 0) => (a as u32 as u64).wrapping_add(b),
            (0x3B, 0x04, 4) => a & 0xFFFF,
            (0x3B, 0x10, 2) => (a as u32 as u64).wrapping_shl(1).wrapping_add(b),
            (0x3B, 0x10, 4) => (a as u32 as u64).wrapping_shl(2).wrapping_add(b),
            (0x3B, 0x10, 6) => (a as u32 as u64).wrapping_shl(3).wrapping_add(b),
            (0x3B, 0x30, 1) => (a as u32).rotate_left((b & 31) as u32) as i32 as i64 as u64,
            (0x3B, 0x30, 5) => (a as u32).rotate_right((b & 31) as u32) as i32 as i64 as u64,
            _ => {
                self.illegal_insn();
                return;
            }
        };
        self.set_rd(rd, value);
        self.pc += self.insn_size;
    }

    fn clmul(a: u64, b: u64) -> (u64, u64) {
        let mut lo = 0u64;
        let mut hi = 0u64;
        for i in 0..64 {
            if (b >> i) & 1 != 0 {
                lo ^= a << i;
                if i != 0 {
                    hi ^= a >> (64 - i);
                }
            }
        }
        (lo, hi)
    }

    fn execute_bitmanip_imm(&mut self, opcode: u8, funct3: u8, rd: u8, rs1: u8, funct12: u16) {
        let a = self.regs[rs1 as usize];
        let value = if opcode == 0x13 && funct3 == 5 {
            match funct12 {
                0x6B8 => a.swap_bytes(),
                0x287 => {
                    let mut out = 0u64;
                    for (i, byte) in a.to_le_bytes().iter().enumerate() {
                        if *byte != 0 {
                            out |= 0xFFu64 << (i * 8);
                        }
                    }
                    out
                }
                f if (0x600..0x640).contains(&f) => a.rotate_right((f & 0x3F) as u32),
                f if (0x480..0x4C0).contains(&f) => (a >> (f & 0x3F)) & 1,
                _ => {
                    self.illegal_insn();
                    return;
                }
            }
        } else if opcode == 0x1B && funct3 == 1 {
            match funct12 {
                0x600 => (a as u32).leading_zeros() as u64,
                0x601 => (a as u32).trailing_zeros() as u64,
                0x602 => (a as u32).count_ones() as u64,
                f if f >> 5 == 0x04 || f >> 5 == 0x05 => (a as u32 as u64) << (f & 0x3F),
                _ => {
                    self.illegal_insn();
                    return;
                }
            }
        } else if opcode == 0x1B && funct3 == 5 {
            if !(0x600..0x640).contains(&funct12) {
                self.illegal_insn();
                return;
            }
            (a as u32).rotate_right((funct12 & 0x1F) as u32) as i32 as i64 as u64
        } else if opcode == 0x13 && funct3 == 1 {
            match funct12 {
                0x600 => a.leading_zeros() as u64,
                0x601 => a.trailing_zeros() as u64,
                0x602 => a.count_ones() as u64,
                0x604 => a as i8 as i64 as u64,
                0x605 => a as i16 as i64 as u64,
                f if (0x280..0x2C0).contains(&f) => a | (1u64 << (f & 0x3F)),
                f if (0x480..0x4C0).contains(&f) => a & !(1u64 << (f & 0x3F)),
                f if (0x680..0x6C0).contains(&f) => a ^ (1u64 << (f & 0x3F)),
                _ => {
                    self.illegal_insn();
                    return;
                }
            }
        } else {
            self.illegal_insn();
            return;
        };
        self.set_rd(rd, value);
        self.pc += self.insn_size;
    }

    // ── Vector extension (RVV 1.0 subset, VLEN = 128) ─────────

    /// Bytes per vector register.
    const VREG_BYTES: u64 = csr::VLEN_BITS / 8;

    fn vreg_read_byte(&self, reg: u8, byte: usize) -> u8 {
        let r = (reg as usize) % 32;
        let word = byte / 8;
        if word < 2 {
            ((self.vregs[r][word] >> ((byte % 8) * 8)) & 0xFF) as u8
        } else {
            0
        }
    }

    fn vreg_write_byte(&mut self, reg: u8, byte: usize, val: u8) {
        let r = (reg as usize) % 32;
        let word = byte / 8;
        if word < 2 {
            let shift = (byte % 8) * 8;
            self.vregs[r][word] =
                (self.vregs[r][word] & !(0xFFu64 << shift)) | ((val as u64) << shift);
        }
    }

    /// Read element `idx` of the vector register group starting at `base`.
    fn vreg_read_elem(&self, base: u8, idx: u64, sew: u64) -> u64 {
        self.vreg_read_elem_at(base, idx * sew, sew)
    }

    /// Read `width` bytes at `byte_off` relative to the vector register
    /// `base`. The offset may cross register boundaries; legal groups never
    /// wrap past v31, but the register index keeps the `% 32` safety net.
    fn vreg_read_elem_at(&self, base: u8, byte_off: u64, width: u64) -> u64 {
        let mut val = 0u64;
        for i in 0..width {
            let off = byte_off + i;
            let reg = ((u64::from(base) + off / Self::VREG_BYTES) % 32) as u8;
            let byte = (off % Self::VREG_BYTES) as usize;
            val |= u64::from(self.vreg_read_byte(reg, byte)) << (i * 8);
        }
        val
    }

    fn vreg_write_elem(&mut self, base: u8, idx: u64, sew: u64, val: u64) {
        self.vreg_write_elem_at(base, idx * sew, sew, val);
    }

    fn vreg_write_elem_at(&mut self, base: u8, byte_off: u64, width: u64, val: u64) {
        for i in 0..width {
            let off = byte_off + i;
            let reg = ((u64::from(base) + off / Self::VREG_BYTES) % 32) as u8;
            let byte = (off % Self::VREG_BYTES) as usize;
            self.vreg_write_byte(reg, byte, (val >> (i * 8)) as u8);
        }
    }

    /// Mask bit `i` (v0 bit vector layout).
    fn vmask_bit(&self, i: u64) -> bool {
        (self.vreg_read_byte(0, (i / 8) as usize) >> (i % 8)) & 1 != 0
    }

    /// Bit `i` of an arbitrary vector register used as a mask (bit i of the
    /// register's byte image, not element i; element layout never applies).
    fn vreg_mask_bit(&self, reg: u8, i: u64) -> bool {
        (self.vreg_read_byte(reg, (i / 8) as usize) >> (i % 8)) & 1 != 0
    }

    fn vmask_set(&mut self, reg: u8, i: u64) {
        let byte = (i / 8) as usize;
        let bit = 1u8 << (i % 8);
        let old = self.vreg_read_byte(reg, byte);
        self.vreg_write_byte(reg, byte, old | bit);
    }

    fn vmask_clear(&mut self, reg: u8, i: u64) {
        let byte = (i / 8) as usize;
        let bit = 1u8 << (i % 8);
        let old = self.vreg_read_byte(reg, byte);
        self.vreg_write_byte(reg, byte, old & !bit);
    }

    /// Current (sew bytes, lmul, vlmax) derived from the vtype CSR, or None
    /// when the configuration is illegal.
    /// `(sew_bytes, lmul_num, lmul_den, vlmax)`; fractional LMUL (mf2/mf4/
    /// mf8) is used by libstdc++'s vectorised locale tables.
    fn vector_config(&self) -> Option<(u64, u64, u64, u64)> {
        let vt = self.csr.vtype;
        if vt & (1u64 << 63) != 0 || (vt >> 8) != 0 {
            return None;
        }
        // vta/vma (bits 6/7) are accepted but deliberately not decoded:
        // an agnostic destination may be left undisturbed, and every loop
        // here writes only lanes in [vstart, vl) that pass the mask. The
        // policy is pinned by test_vector_vta_vma_policy.
        let (lmul_num, lmul_den) = match vt & 7 {
            0 => (1, 1),
            1 => (2, 1),
            2 => (4, 1),
            3 => (8, 1),
            5 => (1, 8),
            6 => (1, 4),
            7 => (1, 2),
            _ => return None,
        };
        let sew = match (vt >> 3) & 7 {
            0 => 1,
            1 => 2,
            2 => 4,
            3 => 8,
            _ => return None,
        };
        let vlmax = (csr::VLEN_BITS / (sew * 8)) * lmul_num / lmul_den;
        Some((sew, lmul_num, lmul_den, vlmax))
    }

    fn vector_set_vl(&mut self, raw: u32) -> bool {
        let rd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let (vtype, avl) = if raw & 0x8000_0000 == 0 {
            // vsetvli rd, rs1, vtypei
            (
                ((raw >> 20) & 0x7FF) as u64,
                if rs1 != 0 {
                    self.regs[rs1 as usize]
                } else {
                    u64::MAX
                },
            )
        } else if raw & 0x4000_0000 != 0 {
            // vsetivli rd, uimm, vtypei: bits 29:20 hold the 10-bit vtype
            // immediate and the rs1 field holds the AVL immediate.
            (((raw >> 20) & 0x3FF) as u64, rs1 as u64)
        } else {
            // vsetvl rd, rs1, rs2
            (
                self.regs[rs2 as usize],
                if rs1 != 0 {
                    self.regs[rs1 as usize]
                } else {
                    u64::MAX
                },
            )
        };
        let vtype = vtype & !(1u64 << 63);
        let (lmul_num, lmul_den) = match vtype & 7 {
            0 => (1, 1),
            1 => (2, 1),
            2 => (4, 1),
            3 => (8, 1),
            5 => (1, 8),
            6 => (1, 4),
            7 => (1, 2),
            _ => (0, 1),
        };
        let legal = lmul_num != 0 && ((vtype >> 3) & 7) <= 3 && (vtype >> 8) == 0;
        if legal {
            self.csr.vtype = vtype;
            let sew = 1u64 << ((vtype >> 3) & 7);
            let vlmax = (csr::VLEN_BITS / (sew * 8)) * lmul_num / lmul_den;
            self.csr.vl = avl.min(vlmax);
        } else {
            self.csr.vtype = 1u64 << 63;
            self.csr.vl = 0;
        }
        self.csr.vstart = 0;
        let vl = self.csr.vl;
        self.set_rd(rd, vl);
        self.mark_vector_dirty();
        self.pc += self.insn_size;
        true
    }

    /// True when the vector load/store encoding is implemented.
    ///
    /// Called before any lane work so `vl == 0` and fully masked vectors
    /// cannot silently execute an unsupported form. Reserved fields and
    /// unknown unit-stride `sumop` values are rejected here and must trap.
    /// Indexed forms (mop 1/3) now include segments; their encoded width is
    /// the index EEW, not the data width (see `vector_load_store`).
    #[allow(clippy::too_many_arguments)]
    fn ls_encoding_supported(
        funct3: u8,
        mop: u32,
        sumop: u32,
        vm: u32,
        nf: u32,
        mew: u32,
        store: bool,
        vd: u8,
    ) -> bool {
        if mew != 0 || !matches!(funct3, 0 | 5 | 6 | 7) {
            return false;
        }
        // Spike's VI_CHECK_LOAD require_vm: a masked load must not write v0.
        if !store && vm == 0 && vd == 0 {
            return false;
        }
        match mop {
            0 => match sumop {
                0x00 => true,
                // Fault-only-first is a load form; stores have no equivalent.
                0x10 => !store,
                // Whole-register moves transfer one or more whole registers
                // and ignore LMUL; mask moves (vlm/vsm) are e8-only.
                0x08 => vm == 1 && matches!(nf, 0 | 1 | 3 | 7),
                0x0B => funct3 == 0 && vm == 1 && nf == 0,
                _ => false,
            },
            // Strided forms; nf > 0 is a strided segment.
            2 => true,
            // Indexed (unordered/ordered) forms, optionally segmented.
            1 | 3 => true,
            _ => false,
        }
    }

    /// Vector memory access: load into or store from element `idx` of the
    /// register group based at `vreg`, using `width` bytes.
    fn vector_mem_access(
        &mut self,
        va: u64,
        width: u64,
        vreg: u8,
        idx: u64,
        store: bool,
    ) -> Result<(), mmu::PageFault> {
        if store {
            let val = self.vreg_read_elem(vreg, idx, width);
            self.translate(va, mmu::AccessType::Store, width)
                .map(|pa| self.phys_write(pa, width as usize, val))
        } else {
            self.translate(va, mmu::AccessType::Load, width).map(|pa| {
                let val = self.phys_read(pa, width as usize);
                self.vreg_write_elem(vreg, idx, width, val);
            })
        }
    }

    /// True when the vector ALU encoding is implemented.
    ///
    /// Unlike the old per-lane `_ =>` trap, this rejects every unsupported
    /// operand class and selector before the loop, so an unknown encoding
    /// always traps regardless of `vl` or the mask.
    fn alu_encoding_supported(funct3: u8, funct6: u32, vm: u32, rs1: u8) -> bool {
        match funct6 {
            // Integer add and reductions; vredand has no elementwise form.
            0x00 => matches!(funct3, 0 | 2 | 3 | 4),
            0x01 => funct3 == 2,
            0x02 => matches!(funct3, 0 | 2 | 4),
            0x03 => matches!(funct3, 2..=4),
            0x04..=0x07 => matches!(funct3, 0 | 2 | 3 | 4),
            // vaaddu shares the vand/vor/vxor group but has no logic form;
            // funct3 2/6 select the fixed-point average forms.
            0x08 => matches!(funct3, 2 | 6),
            0x09..=0x0B => matches!(funct3, 0 | 2 | 3 | 4 | 6),
            // vmv.x.s/vcpop/vfirst (vs1 selector) and vmv.s.x.
            0x10 => match funct3 {
                2 => vm == 1 && matches!(rs1, 0 | 16 | 17),
                6 => vm == 1,
                _ => false,
            },
            // vrgather.vv/vx/vi (maskable); vrgatherei16.vv is funct3 0 on
            // 0x0E. All slide forms are maskable.
            0x0C => matches!(funct3, 0 | 3 | 4),
            0x0E => matches!(funct3, 0 | 3 | 4 | 6),
            0x0F => matches!(funct3, 3 | 4 | 6),
            // vid.v and viota.m.
            0x14 => funct3 == 2 && ((rs1 == 17 && vm == 1) || rs1 == 16),
            // Widening zero/sign extension; vs1 selects factor and sign.
            0x12 => funct3 == 2 && vm == 1 && matches!(rs1, 2..=7),
            // vmerge.vv/vx/vi (vm=0) and vmv.v.v/vx/vi (vm=1).
            0x17 => matches!(funct3, 0 | 3 | 4),
            // Mask logic (vm=1) and integer comparisons.
            0x18..=0x1F => match funct3 {
                2 => vm == 1,
                0 | 3 | 4 => true,
                _ => false,
            },
            // Integer division/remainder (vv/vx).
            0x20..=0x23 => matches!(funct3, 2 | 6),
            // vmulhu/vmulhsu are OPMVV/OPMVX only. vsll shares funct6 0x25
            // with vmul, and supports vv/vi/vx in addition to the multiply
            // forms. funct6 0x27 also holds vmvNr.v with funct3 3 and the
            // N-1 selector in vs1.
            0x24 | 0x26 => matches!(funct3, 2 | 6),
            0x25 => matches!(funct3, 0 | 2 | 3 | 4 | 6),
            0x27 => {
                matches!(funct3, 2 | 6) || (funct3 == 3 && vm == 1 && matches!(rs1, 0 | 1 | 3 | 7))
            }
            0x28 | 0x29 => matches!(funct3, 0 | 3 | 4),
            // vssrl/vssra (vv/vx/vi).
            0x2A | 0x2B => matches!(funct3, 0 | 3 | 4),
            // vnsrl/vnsra/vnclipu/vnclip (.wv/.wx/.wi). vncvt.x.x.w is the
            // vnsrl.wx alias with vs1=0 and needs no special case.
            0x2C..=0x2F => matches!(funct3, 0 | 3 | 4),
            // Widening integer add/sub/mul/macc (vv/vx and .wv/.wx).
            // vwmaccus has only the .vx form (0x3E funct3=6); 0x39 is
            // reserved; 0x3A is vwmulsu (signed vs2 x unsigned vs1).
            0x30..=0x38 | 0x3A..=0x3D | 0x3F => matches!(funct3, 2 | 6),
            0x3E => funct3 == 6,
            0x39 => false,
            _ => false,
        }
    }

    /// True when the vector floating-point encoding is implemented.
    ///
    /// Checked before any lane work, so a reserved selector or a missing
    /// operand form traps even with `vl == 0` or a fully cleared mask.
    fn fp_alu_encoding_supported(funct3: u8, funct6: u32, vm: u32, rs1: u8, vs2: u8) -> bool {
        match funct6 {
            // vfadd/vfsub/vfmin/vfmax/vfsgnj{,n,x}/vfdiv/vfmul (vv/vf).
            0x00 | 0x02 | 0x04 | 0x06 | 0x08 | 0x09 | 0x0A | 0x20 | 0x24 => {
                matches!(funct3, 1 | 5)
            }
            // vfrdiv/vfrsub and the FP slide-one forms are .vf only.
            0x21 | 0x27 | 0x0E | 0x0F => funct3 == 5,
            // vfredusum/vfredosum/vfredmin/vfredmax (vv only).
            0x01 | 0x03 | 0x05 | 0x07 => funct3 == 1,
            // vfmv.f.s (vs1=0) and vfmv.s.f (vs2=0) are unmasked moves.
            0x10 => {
                vm == 1
                    && match funct3 {
                        1 => rs1 == 0,
                        5 => vs2 == 0,
                        _ => false,
                    }
            }
            // vfmerge.vfm (vm=0) and vfmv.v.f (vm=1, vs2=0).
            0x17 => funct3 == 5 && (vm == 0 || vs2 == 0),
            // vfsqrt/vfrec7/vfrsqrt7/vfclass (vs1 is the unary selector).
            0x13 => funct3 == 1 && vm == 1 && matches!(rs1, 0 | 4 | 5 | 16),
            // vfcvt/vfwcvt/vfncvt (vs1 is the conversion selector; the
            // SEW-dependent legality table is checked in vector_fp_convert).
            0x12 => funct3 == 1,
            // FP compares; vmfgt/vmfge have no .vv form.
            0x18 | 0x19 | 0x1B | 0x1C => matches!(funct3, 1 | 5),
            0x1D | 0x1F => funct3 == 5,
            // vfmadd/vfnmadd/vfmsub/vfnmsub/vfmacc/vfnmacc/vfmsac/vfnmsac.
            0x28..=0x2F => matches!(funct3, 1 | 5),
            // Widening FP add/sub/mul/macc and the wide reductions. The
            // integer widening forms share these funct6 values with
            // funct3 2/6 and are dispatched before this gate.
            0x30 | 0x32 | 0x34 | 0x36 | 0x38 | 0x3C..=0x3F => matches!(funct3, 1 | 5),
            0x31 | 0x33 => funct3 == 1,
            _ => false,
        }
    }

    /// `vfclass` result bits (bit 0 = -inf ... bit 9 = qNaN).
    fn fp_classify(bits: u64, width: u64) -> u64 {
        let exp_bits = if width == 32 { 8 } else { 11 };
        let mant_bits = width - 1 - exp_bits;
        let sign = bits >> (width - 1) & 1 != 0;
        let exp = (bits >> mant_bits) & ((1u64 << exp_bits) - 1);
        let mant = bits & ((1u64 << mant_bits) - 1);
        if exp == 0 {
            if mant == 0 {
                if sign {
                    1 << 3 // -0
                } else {
                    1 << 4 // +0
                }
            } else if sign {
                1 << 2 // negative subnormal
            } else {
                1 << 5 // positive subnormal
            }
        } else if exp == (1u64 << exp_bits) - 1 {
            if mant == 0 {
                if sign {
                    1 << 0 // -inf
                } else {
                    1 << 7 // +inf
                }
            } else if mant & (1u64 << (mant_bits - 1)) == 0 {
                1 << 8 // signaling NaN
            } else {
                1 << 9 // quiet NaN
            }
        } else if sign {
            1 << 1 // negative normal
        } else {
            1 << 6 // positive normal
        }
    }

    /// RISC-V FMIN/FMAX semantics: one NaN operand returns the other
    /// operand, two NaNs return canonical NaN, and the signed zero of the
    /// chosen sign wins. Invalid is raised only for signaling NaNs.
    fn fp_minmax_f32(a_bits: u32, b_bits: u32, max: bool) -> (u32, u32) {
        let mut flags = 0;
        if fp::is_snan_f32(a_bits) || fp::is_snan_f32(b_bits) {
            flags |= fp::FFLAG_NV;
        }
        let result = if fp::is_nan_f32(a_bits) && fp::is_nan_f32(b_bits) {
            fp::CANONICAL_F32
        } else if fp::is_nan_f32(a_bits) {
            b_bits
        } else if fp::is_nan_f32(b_bits) {
            a_bits
        } else {
            let a = f32::from_bits(a_bits);
            let b = f32::from_bits(b_bits);
            if a == 0.0 && b == 0.0 {
                let negative = a_bits & 0x8000_0000 != 0;
                let other_negative = b_bits & 0x8000_0000 != 0;
                if max {
                    if negative && other_negative {
                        0x8000_0000
                    } else {
                        0
                    }
                } else if negative || other_negative {
                    0x8000_0000
                } else {
                    0
                }
            } else if (max && a < b) || (!max && a > b) {
                b_bits
            } else {
                a_bits
            }
        };
        (result, flags)
    }

    fn fp_minmax_f64(a_bits: u64, b_bits: u64, max: bool) -> (u64, u32) {
        let mut flags = 0;
        if fp::is_snan_f64(a_bits) || fp::is_snan_f64(b_bits) {
            flags |= fp::FFLAG_NV;
        }
        let result = if fp::is_nan_f64(a_bits) && fp::is_nan_f64(b_bits) {
            fp::CANONICAL_F64
        } else if fp::is_nan_f64(a_bits) {
            b_bits
        } else if fp::is_nan_f64(b_bits) {
            a_bits
        } else {
            let a = f64::from_bits(a_bits);
            let b = f64::from_bits(b_bits);
            if a == 0.0 && b == 0.0 {
                let negative = a_bits & 0x8000_0000_0000_0000 != 0;
                let other_negative = b_bits & 0x8000_0000_0000_0000 != 0;
                if max {
                    if negative && other_negative {
                        0x8000_0000_0000_0000
                    } else {
                        0
                    }
                } else if negative || other_negative {
                    0x8000_0000_0000_0000
                } else {
                    0
                }
            } else if (max && a < b) || (!max && a > b) {
                b_bits
            } else {
                a_bits
            }
        };
        (result, flags)
    }

    /// Execute a vector load/store instruction.
    ///
    /// The encoded width has different meanings by form:
    /// * unit-stride/strided (mop 0/2): the data EEW, so the data group has
    ///   EMUL = (EEW/SEW) * LMUL;
    /// * indexed (mop 1/3): the index EEW; the data EEW is the vtype SEW, so
    ///   the index group has EMUL = (EEW/SEW) * LMUL and the data group has
    ///   EMUL = LMUL.
    ///
    /// Segment field f starts at register `vd + f * max(1, EMUL)`; a
    /// fractional LMUL still consumes one whole register per field. Operand
    /// groups are range/alignment checked before the first element so
    /// `vl == 0` cannot hide a reserved form.
    fn vector_load_store(&mut self, raw: u32, funct3: u8, vd: u8, rs1: u8, store: bool) -> bool {
        let mew = (raw >> 28) & 1;
        let mop = (raw >> 26) & 3;
        let vm = (raw >> 25) & 1;
        let sumop = (raw >> 20) & 0x1F;
        let nf = (raw >> 29) & 7;
        if !Self::ls_encoding_supported(funct3, mop, sumop, vm, nf, mew, store, vd) {
            self.illegal_insn();
            return false;
        }
        let eew = match funct3 {
            0 => 1u64,
            5 => 2,
            6 => 4,
            7 => 8,
            _ => {
                self.illegal_insn();
                return false;
            }
        };
        let (vsew, lmul_num, lmul_den, _) = match self.vector_config() {
            Some(cfg) => cfg,
            None => {
                self.illegal_insn();
                return false;
            }
        };
        let indexed = matches!(mop, 1 | 3);
        let data_width = if indexed { vsew } else { eew };
        let data_emul = Emul::new(data_width, vsew, lmul_num, lmul_den);
        let lmul_emul = Emul::new(vsew, vsew, lmul_num, lmul_den);
        let fields = u64::from(nf) + 1;
        let base = self.regs[rs1 as usize];

        if mop == 0 && (sumop == 0x08 || sumop == 0x0B) {
            // Whole-register moves transfer NREG whole registers and ignore
            // LMUL/SEW; mask moves (vlm/vsm) move one register. Both require
            // an unmasked encoding (checked by the gate).
            if sumop == 0x0B {
                // Known divergence: Spike transfers ceil(vl/8) bytes for a
                // mask move; this model keeps the whole 16-byte register.
                let bytes = Self::VREG_BYTES as usize;
                let start = self.csr.vstart.min(bytes as u64) as usize;
                for i in start..bytes {
                    let reg = ((vd as u64 + (i as u64 / Self::VREG_BYTES)) % 32) as u8;
                    let byte = (i as u64 % Self::VREG_BYTES) as usize;
                    let va = base.wrapping_add(i as u64);
                    let result = if store {
                        let val = self.vreg_read_byte(reg, byte);
                        self.translate(va, mmu::AccessType::Store, 1)
                            .map(|pa| self.phys_write(pa, 1, val as u64))
                    } else {
                        self.translate(va, mmu::AccessType::Load, 1).map(|pa| {
                            let val = self.phys_read(pa, 1);
                            self.vreg_write_byte(reg, byte, val as u8);
                        })
                    };
                    if let Err(fault) = result {
                        self.csr.vstart = i as u64;
                        self.take_trap(fault.cause, fault.tval);
                        return false;
                    }
                }
                self.csr.vstart = 0;
            } else {
                let registers = fields;
                if !reg_group_aligned(vd, registers) || u64::from(vd) + registers > 32 {
                    self.illegal_insn();
                    return false;
                }
                let elem_bytes = Self::VREG_BYTES * registers;
                let elems = elem_bytes / eew;
                let start = self.csr.vstart.min(elems);
                for e in start..elems {
                    let byte_off = e * eew;
                    let va = base.wrapping_add(byte_off);
                    let result = if store {
                        let val = self.vreg_read_elem_at(vd, byte_off, eew);
                        self.translate(va, mmu::AccessType::Store, eew)
                            .map(|pa| self.phys_write(pa, eew as usize, val))
                    } else {
                        self.translate(va, mmu::AccessType::Load, eew).map(|pa| {
                            let val = self.phys_read(pa, eew as usize);
                            self.vreg_write_elem_at(vd, byte_off, eew, val);
                        })
                    };
                    if let Err(fault) = result {
                        self.csr.vstart = e;
                        self.take_trap(fault.cause, fault.tval);
                        return false;
                    }
                }
                self.csr.vstart = 0;
            }
        } else if mop == 0 && (sumop == 0x00 || (sumop == 0x10 && !store)) {
            // Unit-stride, optionally a segment load/store (`vlseg*`/`vsseg*`)
            // and optionally fault-only-first (`vle*ff.v`).
            if !data_emul.legal() || !data_emul.aligned(vd) {
                self.illegal_insn();
                return false;
            }
            let step = data_emul.regs();
            let span = fields * step;
            if span > 8 || u64::from(vd) + span > 32 {
                self.illegal_insn();
                return false;
            }
            let ff = sumop == 0x10;
            let group = eew * fields;
            let vl = self.csr.vl;
            let start = self.csr.vstart.min(vl);
            let mut loaded = vl;
            'segments: for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                for f in 0..fields {
                    let va = base.wrapping_add(i.wrapping_mul(group).wrapping_add(f * eew));
                    let reg = vd + (f * step) as u8;
                    let result = self.vector_mem_access(va, eew, reg, i, store);
                    if let Err(fault) = result {
                        if ff {
                            if i == 0 {
                                // A fault on the first element is a real
                                // exception; later faults only reduce vl.
                                self.csr.vstart = 0;
                                self.take_trap(fault.cause, fault.tval);
                                return false;
                            }
                            loaded = i;
                            break 'segments;
                        }
                        self.csr.vstart = i;
                        self.take_trap(fault.cause, fault.tval);
                        return false;
                    }
                }
            }
            if ff {
                self.csr.vl = loaded;
            }
            self.csr.vstart = 0;
        } else if mop == 2 {
            // Strided (optionally segmented): address = base + i * stride
            // + f * EEW; field f lives at vd + f * max(1, EMUL).
            if !data_emul.legal() || !data_emul.aligned(vd) {
                self.illegal_insn();
                return false;
            }
            let step = data_emul.regs();
            let span = fields * step;
            if span > 8 || u64::from(vd) + span > 32 {
                self.illegal_insn();
                return false;
            }
            let stride = self.regs[sumop as usize];
            let vl = self.csr.vl;
            let start = self.csr.vstart.min(vl);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                for f in 0..fields {
                    let reg = vd + (f * step) as u8;
                    let va = base
                        .wrapping_add(i.wrapping_mul(stride))
                        .wrapping_add(f * eew);
                    let result = self.vector_mem_access(va, eew, reg, i, store);
                    if let Err(fault) = result {
                        self.csr.vstart = i;
                        self.take_trap(fault.cause, fault.tval);
                        return false;
                    }
                }
            }
            self.csr.vstart = 0;
        } else {
            // Indexed (unordered or ordered), optionally segmented. The
            // encoded width is the index EEW; the data uses the vtype SEW.
            let index_emul = Emul::new(eew, vsew, lmul_num, lmul_den);
            if !index_emul.legal() || !index_emul.aligned(sumop as u8) || !lmul_emul.aligned(vd) {
                self.illegal_insn();
                return false;
            }
            let step = lmul_emul.regs();
            let span = fields * step;
            if span > 8 || u64::from(vd) + span > 32 {
                self.illegal_insn();
                return false;
            }
            if !store {
                // Spike's VI_CHECK_LD_INDEX overlap rules; a multi-field
                // segment may never overlap the index group.
                let a = lmul_emul.regs();
                let b = index_emul.regs();
                let index_reg = u64::from(sumop as u8);
                for f in 0..fields {
                    let seg_vd = u64::from(vd) + f * step;
                    if eew > vsew {
                        if seg_vd != index_reg && groups_overlap(seg_vd, a, index_reg, b) {
                            self.illegal_insn();
                            return false;
                        }
                    } else if eew < vsew {
                        let hit = if index_emul.num < index_emul.den {
                            groups_overlap(seg_vd, a, index_reg, b)
                        } else {
                            groups_overlap_widen(seg_vd, a, index_reg, b)
                        };
                        if hit {
                            self.illegal_insn();
                            return false;
                        }
                    }
                    if fields >= 2 && groups_overlap(seg_vd, a, index_reg, b) {
                        self.illegal_insn();
                        return false;
                    }
                }
            }
            let index_reg = sumop as u8;
            let vl = self.csr.vl;
            let start = self.csr.vstart.min(vl);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let index = self.vreg_read_elem(index_reg, i, eew);
                for f in 0..fields {
                    let va = base.wrapping_add(index).wrapping_add(f * data_width);
                    let reg = vd + (f * step) as u8;
                    let result = self.vector_mem_access(va, data_width, reg, i, store);
                    if let Err(fault) = result {
                        self.csr.vstart = i;
                        self.take_trap(fault.cause, fault.tval);
                        return false;
                    }
                }
            }
            self.csr.vstart = 0;
        }
        self.mark_vector_dirty();
        self.pc += self.insn_size;
        true
    }

    fn vector_alu(&mut self, raw: u32, funct3: u8, vd: u8, vs2: u8, rs1: u8) -> bool {
        let (sew, lmul_num, lmul_den, vlmax) = match self.vector_config() {
            Some(cfg) => cfg,
            None => {
                self.illegal_insn();
                return false;
            }
        };
        // Vector ALU instructions cannot be restarted: only loads and stores
        // support a non-zero vstart. This matches Spike's
        // require_vector(true) for ALU, including the FP forms.
        if self.csr.vstart != 0 {
            self.illegal_insn();
            return false;
        }
        let funct6 = (raw >> 26) & 0x3F;
        let vm = (raw >> 25) & 1;
        // OPFVV/OPFVF have their own decoder, encoding gate and SEW rules.
        if matches!(funct3, 1 | 5) {
            return self.vector_fp(raw, funct3, vd, vs2, rs1, sew, lmul_num, lmul_den);
        }
        if !Self::alu_encoding_supported(funct3, funct6, vm, rs1) {
            self.illegal_insn();
            return false;
        }
        // Same-width operands use EMUL = LMUL; gather/slide alignment checks
        // below rely on this group size.
        let lmul_emul = Emul::new(sew, sew, lmul_num, lmul_den);
        let lmul_regs = lmul_emul.regs();
        let vl = self.csr.vl;
        let start = self.csr.vstart.min(vl);
        let bits = sew * 8;
        let mask = if bits >= 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let sign = 1u64 << (bits - 1);
        let sext = |v: u64| -> i64 {
            let v = v & mask;
            if v & sign != 0 {
                (v | !mask) as i64
            } else {
                v as i64
            }
        };
        let shamt_mask = bits - 1;

        // Operand modes: OPIVV 000, OPIVX 100, OPIVI 011, OPMVV 010, OPMVX 110.
        let scalar_imm = funct3 == 3;
        let scalar_op = funct3 == 4 || funct3 == 6;
        // 5-bit signed immediate for VI forms.
        let imm5 = ((((raw >> 15) & 0x1F) as i64) << 59) >> 59;
        let xval = if scalar_imm {
            imm5 as u64
        } else if scalar_op {
            self.regs[rs1 as usize]
        } else {
            0
        };

        // OPMVV/OPMVX funct6 0x10: vmv.x.s / vcpop.m / vfirst.m / vmv.s.x.
        // For OPMVV (funct3 2), the vs1 field selects the reduction:
        // 0 = vmv.x.s, 16 = vcpop.m, 17 = vfirst.m.
        if funct6 == 0x10 && (funct3 == 2 || funct3 == 6) {
            if funct3 == 6 {
                // vmv.s.x vd, rs1
                self.vreg_write_elem(vd, 0, sew, xval);
            } else {
                match rs1 {
                    0 => {
                        // vmv.x.s rd, vs2
                        let val = self.vreg_read_elem(vs2, 0, sew);
                        let val = if bits < 64 {
                            let s = sext(val);
                            s as u64
                        } else {
                            val
                        };
                        self.set_rd(vd, val);
                    }
                    16 => {
                        // vcpop.m rd, vs2
                        let count = (start..vl).filter(|&i| self.vreg_mask_bit(vs2, i)).count();
                        self.set_rd(vd, count as u64);
                    }
                    17 => {
                        // vfirst.m rd, vs2
                        let first = (start..vl).find(|&i| self.vreg_mask_bit(vs2, i));
                        self.set_rd(vd, first.unwrap_or(u64::MAX));
                    }
                    _ => {
                        self.illegal_insn();
                        return false;
                    }
                }
            }
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // OPMVV mask-register logic (funct6 0x18..=0x1F): operands and result
        // are mask bit vectors, not element vectors.
        if funct3 == 2 && (0x18..=0x1F).contains(&funct6) {
            if vm == 0 {
                self.illegal_insn();
                return false;
            }
            for i in start..vl {
                let a = self.vreg_mask_bit(vs2, i);
                let b = self.vreg_mask_bit(rs1, i);
                let r = match funct6 {
                    0x18 => a && !b,   // vmandn.mm
                    0x19 => a && b,    // vmand.mm
                    0x1A => a || b,    // vmor.mm
                    0x1B => a != b,    // vmxor.mm
                    0x1C => a || !b,   // vmorn.mm
                    0x1D => !(a && b), // vmnand.mm
                    0x1E => !(a || b), // vmnor.mm
                    _ => a == b,       // vmxnor.mm
                };
                if r {
                    self.vmask_set(vd, i);
                } else {
                    self.vmask_clear(vd, i);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vmv1r.v .. vmv8r.v: whole-register group move; the vs1 field
        // encodes N-1 (0/1/3/7 for 1/2/4/8 registers).
        if funct3 == 3 && funct6 == 0x27 {
            let registers = rs1 as u64 + 1;
            if !matches!(registers, 1 | 2 | 4 | 8) {
                self.illegal_insn();
                return false;
            }
            for k in 0..registers {
                let src = ((vs2 as u64 + k) % 32) as u8;
                let dst = ((vd as u64 + k) % 32) as u8;
                for b in 0..Self::VREG_BYTES as usize {
                    let value = self.vreg_read_byte(src, b);
                    self.vreg_write_byte(dst, b, value);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Fixed-point averaging (vaaddu/vaadd/vasubu/vasub): the operands
        // are widened to 128 bits, rounded by VXRM at shift 1 and shifted
        // back; the low SEW bits of the 128-bit result are written, exactly
        // as Spike's INT_ROUNDING implementation does.
        if (0x08..=0x0B).contains(&funct6) && matches!(funct3, 2 | 6) {
            let unsigned = matches!(funct6, 0x08 | 0x0A);
            let subtract = matches!(funct6, 0x0A | 0x0B);
            let vxrm = self.vxrm();
            let to_bits = |value: u64| -> u128 {
                if unsigned {
                    u128::from(value & mask)
                } else {
                    sext(value) as i128 as u128
                }
            };
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let a = to_bits(self.vreg_read_elem(vs2, i, sew));
                let b = if funct3 == 6 {
                    to_bits(self.regs[rs1 as usize])
                } else {
                    to_bits(self.vreg_read_elem(rs1, i, sew))
                };
                let sum = if subtract {
                    a.wrapping_sub(b)
                } else {
                    a.wrapping_add(b)
                };
                let result = (Self::round_u128(sum, 1, vxrm) >> 1) as u64;
                self.vreg_write_elem(vd, i, sew, result & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Fixed-point scaling shifts (vssrl/vssra): right shift with VXRM
        // rounding. The shift amount is masked to log2(SEW) bits for
        // vv/vx/vi forms, and the immediate is the zero-extended 5-bit field.
        if matches!(funct6, 0x2A | 0x2B) && matches!(funct3, 0 | 3 | 4) {
            let signed = funct6 == 0x2B;
            let vxrm = self.vxrm();
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let shift_raw = if funct3 == 0 {
                    self.vreg_read_elem(rs1, i, sew)
                } else if funct3 == 4 {
                    self.regs[rs1 as usize]
                } else {
                    u64::from((raw >> 15) & 0x1F)
                };
                let shift = (shift_raw & shamt_mask) as u32;
                let value = self.vreg_read_elem(vs2, i, sew);
                let result = if signed {
                    (Self::round_i128(sext(value) as i128, shift, vxrm) >> shift) as u64
                } else {
                    (Self::round_u128((value & mask) as u128, shift, vxrm) >> shift) as u64
                };
                self.vreg_write_elem(vd, i, sew, result & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Narrowing shifts and clips (vnsrl/vnsra/vnclipu/vnclip). The
        // 2*SEW-bit source is read at EEW=2*SEW; with ELEN=64 that caps SEW
        // at 32, and the EMUL=2*LMUL group must stay within 8 registers.
        // vnsrl/vnsra truncate; vnclip/u round by VXRM and saturate, setting
        // VXSAT. vncvt.x.x.w is the vnsrl.wx alias with vs1=0.
        if (0x2C..=0x2F).contains(&funct6) && matches!(funct3, 0 | 3 | 4) {
            let wide = sew * 2;
            let wide_bits = bits * 2;
            if wide_bits > 64 || lmul_num * 2 > lmul_den * 8 {
                self.illegal_insn();
                return false;
            }
            let wide_mask = if wide_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << wide_bits) - 1
            };
            let wide_shamt = wide_bits - 1;
            let vxrm = self.vxrm();
            let signed_clip = funct6 == 0x2F;
            let unsigned_clip = funct6 == 0x2E;
            let arithmetic = funct6 == 0x2D || funct6 == 0x2F;
            let ext_wide = |value: u64| -> i128 {
                let value = value & wide_mask;
                if wide_bits >= 64 {
                    i128::from(value as i64)
                } else if value & (1u64 << (wide_bits - 1)) != 0 {
                    i128::from((value | !wide_mask) as i64)
                } else {
                    i128::from(value)
                }
            };
            let signed_max = (1i128 << (bits - 1)) - 1;
            let signed_min = -(1i128 << (bits - 1));
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let shift_raw = if funct3 == 0 {
                    self.vreg_read_elem(rs1, i, sew)
                } else if funct3 == 4 {
                    self.regs[rs1 as usize]
                } else {
                    u64::from((raw >> 15) & 0x1F)
                };
                let shift = (shift_raw & wide_shamt) as u32;
                let src = self.vreg_read_elem(vs2, i, wide) & wide_mask;
                let result = if signed_clip {
                    let rounded = Self::round_i128(ext_wide(src), shift, vxrm) >> shift;
                    if rounded > signed_max {
                        self.set_vxsat();
                        signed_max as u64
                    } else if rounded < signed_min {
                        self.set_vxsat();
                        signed_min as u64
                    } else {
                        rounded as u64
                    }
                } else if unsigned_clip {
                    let rounded = Self::round_u128(u128::from(src), shift, vxrm) >> shift;
                    if rounded > u128::from(mask) {
                        self.set_vxsat();
                        mask
                    } else {
                        rounded as u64
                    }
                } else if arithmetic {
                    (ext_wide(src) >> shift) as u64
                } else {
                    src >> shift
                };
                self.vreg_write_elem(vd, i, sew, result & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Widening zero/sign extension (vf2/vf4/vf8): the source EEW is
        // SEW/factor and the destination keeps SEW.
        if funct6 == 0x12 && funct3 == 2 {
            let (factor, signed) = match rs1 {
                2 => (8u64, false),
                3 => (8, true),
                4 => (4, false),
                5 => (4, true),
                6 => (2, false),
                _ => (2, true),
            };
            let src_bits = bits / factor;
            if src_bits < 8 {
                self.illegal_insn();
                return false;
            }
            let src_mask = (1u64 << src_bits) - 1;
            let src_sign = 1u64 << (src_bits - 1);
            for i in start..vl {
                if vm != 0 || self.vmask_bit(i) {
                    let raw = self.vreg_read_elem(vs2, i, sew / factor) & src_mask;
                    let value = if signed && raw & src_sign != 0 {
                        raw | !src_mask
                    } else {
                        raw
                    };
                    self.vreg_write_elem(vd, i, sew, value & mask);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vrgather.vv/vx/vi: vd[i] = vs2[index], zero outside VLMAX. The
        // destination may not overlap the data or (for .vv) the index
        // group; masked-off lanes stay undisturbed.
        if funct6 == 0x0C {
            if (vm == 0 && vd == 0)
                || !lmul_emul.aligned(vd)
                || !lmul_emul.aligned(vs2)
                || vd == vs2
            {
                self.illegal_insn();
                return false;
            }
            if funct3 == 0 && (vd == rs1 || !lmul_emul.aligned(rs1)) {
                self.illegal_insn();
                return false;
            }
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let index = if funct3 == 0 {
                    self.vreg_read_elem(rs1, i, sew)
                } else if funct3 == 4 {
                    self.regs[rs1 as usize]
                } else {
                    u64::from((raw >> 15) & 0x1F)
                };
                let value = if index < vlmax {
                    self.vreg_read_elem(vs2, index, sew)
                } else {
                    0
                };
                self.vreg_write_elem(vd, i, sew, value & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vrgatherei16.vv: the index is always 16 bits, independent of SEW.
        // Its index group has EMUL = (16/SEW)*LMUL and must not overlap the
        // destination group.
        if funct6 == 0x0E && funct3 == 0 {
            let index_emul = Emul::new(2, sew, lmul_num, lmul_den);
            if !index_emul.legal()
                || (vm == 0 && vd == 0)
                || vd == vs2
                || !lmul_emul.aligned(vd)
                || !lmul_emul.aligned(vs2)
                || !index_emul.aligned(rs1)
                || groups_overlap(u64::from(vd), lmul_regs, u64::from(rs1), index_emul.regs())
            {
                self.illegal_insn();
                return false;
            }
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let index = self.vreg_read_elem(rs1, i, 2);
                let value = if index < vlmax {
                    self.vreg_read_elem(vs2, index, sew)
                } else {
                    0
                };
                self.vreg_write_elem(vd, i, sew, value & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vslide1up.vx / vslide1down.vx: the scalar enters at the boundary,
        // truncated to SEW. slide1up requires distinct vd/vs2 groups;
        // slide1down may alias. Masked-off lanes stay undisturbed.
        if (funct6 == 0x0E || funct6 == 0x0F) && funct3 == 6 {
            if (vm == 0 && vd == 0)
                || !lmul_emul.aligned(vd)
                || !lmul_emul.aligned(vs2)
                || (funct6 == 0x0E && vd == vs2)
            {
                self.illegal_insn();
                return false;
            }
            let scalar = self.regs[rs1 as usize] & mask;
            if funct6 == 0x0E {
                for i in (start..vl).rev() {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    let value = if i == 0 {
                        scalar
                    } else {
                        self.vreg_read_elem(vs2, i - 1, sew)
                    };
                    self.vreg_write_elem(vd, i, sew, value & mask);
                }
            } else {
                for i in start..vl {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    let value = if i + 1 == vl {
                        scalar
                    } else {
                        self.vreg_read_elem(vs2, i + 1, sew)
                    };
                    self.vreg_write_elem(vd, i, sew, value & mask);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vslideup/vslidedown: slideup requires distinct vd/vs2 groups,
        // slidedown may alias. Masked-off lanes stay undisturbed.
        if funct6 == 0x0E || funct6 == 0x0F {
            if (vm == 0 && vd == 0)
                || !lmul_emul.aligned(vd)
                || !lmul_emul.aligned(vs2)
                || (funct6 == 0x0E && vd == vs2)
            {
                self.illegal_insn();
                return false;
            }
            let offset = if funct3 == 4 {
                self.regs[rs1 as usize]
            } else {
                u64::from((raw >> 15) & 0x1F)
            };
            if funct6 == 0x0E {
                // High to low keeps the source reads ahead of a shallow
                // sliding window; active lanes below the offset are kept.
                for i in (start..vl).rev() {
                    if (vm == 0 && !self.vmask_bit(i)) || i < offset {
                        continue;
                    }
                    let src = i - offset;
                    if src < vlmax {
                        let value = self.vreg_read_elem(vs2, src, sew);
                        self.vreg_write_elem(vd, i, sew, value & mask);
                    }
                }
            } else {
                for i in start..vl {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    let src = i + offset;
                    let value = if src < vlmax {
                        self.vreg_read_elem(vs2, src, sew)
                    } else {
                        0
                    };
                    self.vreg_write_elem(vd, i, sew, value & mask);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // viota.m: exclusive prefix sum of the vs2 mask bits.
        if funct6 == 0x14 && funct3 == 2 && rs1 == 16 {
            let mut sum = 0u64;
            for i in 0..vl {
                let bit = self.vreg_mask_bit(vs2, i);
                if i >= start && (vm != 0 || self.vmask_bit(i)) {
                    self.vreg_write_elem(vd, i, sew, sum & mask);
                }
                if bit {
                    sum = sum.wrapping_add(1);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vid.v vd: vd[i] = i (the element index).
        if funct3 == 2 && funct6 == 0x14 && rs1 == 17 {
            for i in start..vl {
                if vm != 0 || self.vmask_bit(i) {
                    self.vreg_write_elem(vd, i, sew, i & mask);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // OPMVV/OPMVX integer reductions (vredsum/vredand/.../vredmax):
        // vd[0] = vs1[0] op vs2[0..vl]; only element 0 of vd is written.
        if funct3 == 2 && funct6 <= 0x07 {
            let mut acc = self.vreg_read_elem(rs1, 0, sew);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let v = self.vreg_read_elem(vs2, i, sew);
                acc = match funct6 {
                    0x00 => acc.wrapping_add(v),
                    0x01 => acc & v,
                    0x02 => acc | v,
                    0x03 => acc ^ v,
                    0x04 => {
                        if (acc & mask) <= (v & mask) {
                            acc
                        } else {
                            v
                        }
                    }
                    0x05 => {
                        if sext(acc) <= sext(v) {
                            acc
                        } else {
                            v
                        }
                    }
                    0x06 => {
                        if (acc & mask) >= (v & mask) {
                            acc
                        } else {
                            v
                        }
                    }
                    _ => {
                        if sext(acc) >= sext(v) {
                            acc
                        } else {
                            v
                        }
                    }
                } & mask;
            }
            self.vreg_write_elem(vd, 0, sew, acc & mask);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // OPMVV/OPMVX integer multiply (vmul.vv/vx).
        if (funct3 == 2 || funct3 == 6) && funct6 == 0x25 {
            for i in start..vl {
                let active = vm != 0 || self.vmask_bit(i);
                let a = self.vreg_read_elem(vs2, i, sew);
                let b = if funct3 == 6 {
                    self.regs[rs1 as usize]
                } else {
                    self.vreg_read_elem(rs1, i, sew)
                };
                if active {
                    self.vreg_write_elem(vd, i, sew, a.wrapping_mul(b) & mask);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // High multiply (vmulhu/vmulhsu/vmulh): the upper SEW bits of the
        // 2*SEW-bit product. The operands are extended into a 128-bit
        // two's complement value, multiplied modulo 2^128 and shifted
        // logically, which reproduces the reference model's int128 product.
        if matches!(funct6, 0x24 | 0x26 | 0x27) && matches!(funct3, 2 | 6) {
            let (a_signed, b_signed) = match funct6 {
                0x24 => (false, false), // vmulhu
                0x26 => (true, false),  // vmulhsu
                _ => (true, true),      // vmulh
            };
            let to_bits = |value: u64, signed: bool| -> u128 {
                if signed {
                    sext(value) as i128 as u128
                } else {
                    u128::from(value & mask)
                }
            };
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let a = to_bits(self.vreg_read_elem(vs2, i, sew), a_signed);
                let b = if funct3 == 6 {
                    to_bits(self.regs[rs1 as usize], b_signed)
                } else {
                    to_bits(self.vreg_read_elem(rs1, i, sew), b_signed)
                };
                let result = (a.wrapping_mul(b) >> bits) as u64;
                self.vreg_write_elem(vd, i, sew, result & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Integer division and remainder (vv/vx), following the scalar
        // RISC-V corner cases: division by zero yields all ones, remainder
        // by zero returns the dividend, and INT_MIN / -1 overflows to
        // INT_MIN (remainder 0).
        if (0x20..=0x23).contains(&funct6) && (funct3 == 2 || funct3 == 6) {
            let signed_min: i64 = if bits == 64 {
                i64::MIN
            } else {
                -(1i64 << (bits - 1))
            };
            for i in start..vl {
                let active = vm != 0 || self.vmask_bit(i);
                if !active {
                    continue;
                }
                let a = self.vreg_read_elem(vs2, i, sew);
                let b = if funct3 == 6 {
                    self.regs[rs1 as usize]
                } else {
                    self.vreg_read_elem(rs1, i, sew)
                };
                let result = match funct6 {
                    0x20 => (a & mask).checked_div(b & mask).unwrap_or(mask),
                    0x21 => {
                        let a = sext(a);
                        let b = sext(b);
                        if a == signed_min && b == -1 {
                            signed_min as u64
                        } else {
                            a.checked_div(b).map(|value| value as u64).unwrap_or(mask)
                        }
                    }
                    0x22 => (a & mask).checked_rem(b & mask).unwrap_or(a & mask),
                    _ => {
                        let a = sext(a);
                        let b = sext(b);
                        if a == signed_min && b == -1 {
                            0
                        } else {
                            a.checked_rem(b)
                                .map(|value| value as u64)
                                .unwrap_or(a as u64)
                        }
                    }
                };
                self.vreg_write_elem(vd, i, sew, result & mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Widening integer add/sub/multiply and multiply-accumulate. The
        // destination element is 2*SEW; results wider than 64 bits (SEW=64)
        // are reserved because ELEN=64 (EEW=2*SEW must not exceed ELEN).
        if (0x30..=0x38).contains(&funct6) || (0x3A..=0x3F).contains(&funct6) {
            let wide = sew * 2;
            let wide_bits = bits * 2;
            if wide_bits > 64 {
                self.illegal_insn();
                return false;
            }
            // Widening uses EMUL = 2*LMUL; RVV requires EMUL <= 8.
            if lmul_num * 2 > lmul_den * 8 {
                self.illegal_insn();
                return false;
            }
            let wide_mask = if wide_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << wide_bits) - 1
            };
            let ext = |value: u64, source_bits: u64, signed: bool| -> u64 {
                let m = (1u64 << source_bits) - 1;
                let v = value & m;
                if signed && v & (1u64 << (source_bits - 1)) != 0 {
                    (v | !m) & wide_mask
                } else {
                    v
                }
            };
            let (a_signed, b_signed) = match funct6 {
                0x30 | 0x32 | 0x34 | 0x36 | 0x38 | 0x3C => (false, false),
                // vwmulsu: signed vs2 x unsigned vs1.
                0x3A => (true, false),
                // vwmaccus: signed vs2 x unsigned vs1 (only .vx exists).
                0x3E => (true, false),
                // vwmaccsu: unsigned vs2 x signed vs1.
                0x3F => (false, true),
                _ => (true, true),
            };
            let wide_b = (0x34..=0x37).contains(&funct6);
            let sub = matches!(funct6, 0x32 | 0x33 | 0x36 | 0x37);
            let mul = funct6 >= 0x38;
            let acc = funct6 >= 0x3C;
            for i in start..vl {
                let active = vm != 0 || self.vmask_bit(i);
                if !active {
                    continue;
                }
                // For .wv/.wx the first source (vs2) is the wide operand and
                // vs1/rs1 is the narrow one; other forms read both at SEW.
                let a = if wide_b {
                    self.vreg_read_elem(vs2, i, wide) & wide_mask
                } else {
                    ext(self.vreg_read_elem(vs2, i, sew), bits, a_signed)
                };
                let b = if funct3 == 6 {
                    ext(self.regs[rs1 as usize], bits, b_signed)
                } else {
                    ext(self.vreg_read_elem(rs1, i, sew), bits, b_signed)
                };
                let mut result = if mul {
                    a.wrapping_mul(b)
                } else if sub {
                    a.wrapping_sub(b)
                } else {
                    a.wrapping_add(b)
                };
                if acc {
                    result = result.wrapping_add(self.vreg_read_elem(vd, i, wide));
                }
                self.vreg_write_elem(vd, i, wide, result & wide_mask);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Integer comparisons: OPIVV/OPIVX/OPIVI only (funct3 2/6 are mask
        // logic / integer multiply forms, handled above or below).
        let is_compare = (0x18..=0x1F).contains(&funct6) && !matches!(funct3, 2 | 6);
        for i in start..vl {
            let active = vm != 0 || self.vmask_bit(i);
            let a = self.vreg_read_elem(vs2, i, sew);
            let b = if scalar_imm {
                imm5 as u64
            } else if scalar_op {
                xval
            } else {
                self.vreg_read_elem(rs1, i, sew)
            };
            // vmerge.vv*/vx*/vi* (vm=0) or vmv.v.* (vm=1).
            if funct6 == 0x17 {
                let val = if vm == 0 && !active { a } else { b };
                self.vreg_write_elem(vd, i, sew, val & mask);
                continue;
            }
            // Comparison results are mask bits, not element values.
            if is_compare {
                if !active {
                    continue;
                }
                let taken = match funct6 {
                    0x18 => (a & mask) == (b & mask),
                    0x19 => (a & mask) != (b & mask),
                    0x1A => (a & mask) < (b & mask),
                    0x1B => sext(a) < sext(b),
                    0x1C => (a & mask) <= (b & mask),
                    0x1D => sext(a) <= sext(b),
                    0x1E => (a & mask) > (b & mask),
                    _ => sext(a) > sext(b),
                };
                if taken {
                    self.vmask_set(vd, i);
                } else {
                    self.vmask_clear(vd, i);
                }
                continue;
            }
            if !active {
                continue;
            }
            // Shift-immediate forms use a zero-extended 5-bit amount
            // (zimm5), unlike the sign-extended simm5 of other VI ops.
            let shift_b = if scalar_imm {
                u64::from((raw >> 15) & 0x1F)
            } else {
                b
            };
            let result = match funct6 {
                0x00 => a.wrapping_add(b),
                0x02 => a.wrapping_sub(b),
                0x03 => b.wrapping_sub(a),
                0x04 => {
                    if (a & mask) <= (b & mask) {
                        a
                    } else {
                        b
                    }
                }
                0x05 => {
                    if sext(a) <= sext(b) {
                        a
                    } else {
                        b
                    }
                }
                0x06 => {
                    if (a & mask) >= (b & mask) {
                        a
                    } else {
                        b
                    }
                }
                0x07 => {
                    if sext(a) >= sext(b) {
                        a
                    } else {
                        b
                    }
                }
                0x09 => a & b,
                0x0A => a | b,
                0x0B => a ^ b,
                0x25 => a.wrapping_shl((shift_b & shamt_mask) as u32),
                0x28 => (a & mask).wrapping_shr((shift_b & shamt_mask) as u32),
                0x29 => sext(a).wrapping_shr((shift_b & shamt_mask) as u32) as u64,
                _ => {
                    self.illegal_insn();
                    return false;
                }
            };
            self.vreg_write_elem(vd, i, sew, result & mask);
        }
        self.csr.vstart = 0;
        self.mark_vector_dirty();
        self.pc += self.insn_size;
        true
    }

    /// Vector floating-point ALU (OPFVV/OPFVF, funct3 1/5).
    ///
    /// Only SEW=32/64 is modelled; FP16/bf16 are outside the K230 profile
    /// and stay reserved. Arithmetic runs under the dynamic `frm` with one
    /// host rounding-mode/fenv bracket per instruction, and inactive lanes
    /// are not executed, so they cannot raise flags.
    #[allow(clippy::too_many_arguments)]
    fn vector_fp(
        &mut self,
        raw: u32,
        funct3: u8,
        vd: u8,
        vs2: u8,
        rs1: u8,
        sew: u64,
        lmul_num: u64,
        lmul_den: u64,
    ) -> bool {
        let funct6 = (raw >> 26) & 0x3F;
        let vm = (raw >> 25) & 1;
        if !Self::fp_alu_encoding_supported(funct3, funct6, vm, rs1, vs2) {
            self.illegal_insn();
            return false;
        }
        if !self.require_fp() {
            return false;
        }
        if !matches!(sew, 4 | 8) {
            self.illegal_insn();
            return false;
        }
        if funct6 == 0x12 {
            return self.vector_fp_convert(rs1, vd, vs2, vm, sew, lmul_num, lmul_den);
        }
        if (0x30..=0x3F).contains(&funct6) {
            return self.vector_fp_widen(funct6, funct3, vd, vs2, rs1, vm, sew, lmul_num, lmul_den);
        }
        let double = sew == 8;
        let vl = self.csr.vl;
        let start = self.csr.vstart.min(vl);
        let frm = self.frm();
        let scalar = self.fregs[rs1 as usize];

        // vfmv.f.s / vfmv.s.f: moves between an integer and an FP register;
        // the scalar-width conversion is NaN-boxing, never rounding.
        if funct6 == 0x10 {
            if funct3 == 1 {
                let bits = self.vreg_read_elem(vs2, 0, sew);
                let value = if double {
                    bits
                } else {
                    fp::nan_box(bits as u32)
                };
                self.set_rd(vd, value);
            } else if start < vl {
                let bits = if double {
                    scalar
                } else {
                    u64::from(fp::single_bits(scalar))
                };
                self.vreg_write_elem(vd, 0, sew, bits);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfmerge.vfm picks the scalar into masked lanes and vs2 elsewhere;
        // vfmv.v.f broadcasts the scalar to every element.
        if funct6 == 0x17 {
            let scalar_bits = if double {
                scalar
            } else {
                u64::from(fp::single_bits(scalar))
            };
            for i in start..vl {
                let value = if vm == 0 && !self.vmask_bit(i) {
                    self.vreg_read_elem(vs2, i, sew)
                } else {
                    scalar_bits
                };
                self.vreg_write_elem(vd, i, sew, value);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfslide1up.vf / vfslide1down.vf: a one-element shift with the
        // scalar entering at the boundary. slide1up requires distinct
        // vd/vs2 groups; masked-off lanes stay undisturbed.
        if funct6 == 0x0E || funct6 == 0x0F {
            let lmul_emul = Emul::new(sew, sew, lmul_num, lmul_den);
            if (vm == 0 && vd == 0)
                || !lmul_emul.aligned(vd)
                || !lmul_emul.aligned(vs2)
                || (funct6 == 0x0E && vd == vs2)
            {
                self.illegal_insn();
                return false;
            }
            let scalar_bits = if double {
                scalar
            } else {
                u64::from(fp::single_bits(scalar))
            };
            if funct6 == 0x0E {
                for i in (start..vl).rev() {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    let value = if i == 0 {
                        scalar_bits
                    } else {
                        self.vreg_read_elem(vs2, i - 1, sew)
                    };
                    self.vreg_write_elem(vd, i, sew, value);
                }
            } else {
                for i in start..vl {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    let value = if i + 1 == vl {
                        scalar_bits
                    } else {
                        self.vreg_read_elem(vs2, i + 1, sew)
                    };
                    self.vreg_write_elem(vd, i, sew, value);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfrec7.v / vfrsqrt7.v: 7-bit reciprocal estimates. These use the
        // dynamic rounding mode only to pick the boundary result for
        // subnormal inputs.
        if funct6 == 0x13 && (rs1 == 4 || rs1 == 5) {
            let mut flags = 0;
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let bits = self.vreg_read_elem(vs2, i, sew);
                let (result, raised) = if rs1 == 4 {
                    if double {
                        fp::recip7_f64(bits, frm)
                    } else {
                        let (result, raised) = fp::recip7_f32(bits as u32, frm);
                        (u64::from(result), raised)
                    }
                } else if double {
                    fp::rsqrt7_f64(bits, frm)
                } else {
                    let (result, raised) = fp::rsqrt7_f32(bits as u32, frm);
                    (u64::from(result), raised)
                };
                flags |= raised;
                self.vreg_write_elem(vd, i, sew, result);
            }
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfclass.v: classify each element into an integer bit mask.
        if funct6 == 0x13 && rs1 == 16 {
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let bits = self.vreg_read_elem(vs2, i, sew);
                let class = Self::fp_classify(bits, sew * 8);
                self.vreg_write_elem(vd, i, sew, class);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfsqrt.v (selector 0; vfrec7/vfrsqrt7 stay reserved for now).
        if funct6 == 0x13 && rs1 == 0 {
            fp::begin(7, frm);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                if double {
                    let value = f64::from_bits(self.vreg_read_elem(vs2, i, sew));
                    let result = fp::canonical_f64(value.sqrt());
                    self.vreg_write_elem(vd, i, sew, result.to_bits());
                } else {
                    let value = f32::from_bits(self.vreg_read_elem(vs2, i, sew) as u32);
                    let result = fp::canonical_f32(value.sqrt());
                    self.vreg_write_elem(vd, i, sew, u64::from(result.to_bits()));
                }
            }
            let flags = fp::end();
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // FP compares write mask bits; inactive lanes leave the destination
        // bit untouched. vmfeq/vmfne raise invalid only for sNaNs, the
        // ordering compares for any NaN.
        if matches!(funct6, 0x18 | 0x19 | 0x1B | 0x1C | 0x1D | 0x1F) {
            let mut flags = 0;
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let (taken, any_nan, signaling) = if double {
                    let a_bits = self.vreg_read_elem(vs2, i, sew);
                    let b_bits = if funct3 == 5 {
                        scalar
                    } else {
                        self.vreg_read_elem(rs1, i, sew)
                    };
                    let a = f64::from_bits(a_bits);
                    let b = f64::from_bits(b_bits);
                    (
                        match funct6 {
                            0x18 => a == b,
                            0x19 => a <= b,
                            0x1B => a < b,
                            0x1C => a != b,
                            0x1D => a > b,
                            _ => a >= b,
                        },
                        fp::is_nan_f64(a_bits) || fp::is_nan_f64(b_bits),
                        fp::is_snan_f64(a_bits) || fp::is_snan_f64(b_bits),
                    )
                } else {
                    let a_bits = self.vreg_read_elem(vs2, i, sew) as u32;
                    let b_bits = if funct3 == 5 {
                        fp::single_bits(scalar)
                    } else {
                        self.vreg_read_elem(rs1, i, sew) as u32
                    };
                    let a = f32::from_bits(a_bits);
                    let b = f32::from_bits(b_bits);
                    (
                        match funct6 {
                            0x18 => a == b,
                            0x19 => a <= b,
                            0x1B => a < b,
                            0x1C => a != b,
                            0x1D => a > b,
                            _ => a >= b,
                        },
                        fp::is_nan_f32(a_bits) || fp::is_nan_f32(b_bits),
                        fp::is_snan_f32(a_bits) || fp::is_snan_f32(b_bits),
                    )
                };
                if matches!(funct6, 0x18 | 0x1C) {
                    if signaling {
                        flags |= fp::FFLAG_NV;
                    }
                } else if any_nan {
                    flags |= fp::FFLAG_NV;
                }
                if taken {
                    self.vmask_set(vd, i);
                } else {
                    self.vmask_clear(vd, i);
                }
            }
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Elementwise arithmetic: vfadd/vfsub/vfrsub/vfmul/vfdiv/vfrdiv.
        if matches!(funct6, 0x00 | 0x02 | 0x20 | 0x21 | 0x24 | 0x27) {
            fp::begin(7, frm);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                if double {
                    let a = f64::from_bits(self.vreg_read_elem(vs2, i, sew));
                    let b = if funct3 == 5 {
                        f64::from_bits(scalar)
                    } else {
                        f64::from_bits(self.vreg_read_elem(rs1, i, sew))
                    };
                    let result = match funct6 {
                        0x00 => a + b,
                        0x02 => a - b,
                        0x20 => a / b,
                        0x21 => b / a,
                        0x24 => a * b,
                        _ => b - a,
                    };
                    let result = fp::canonical_f64(result);
                    self.vreg_write_elem(vd, i, sew, result.to_bits());
                } else {
                    let a = f32::from_bits(self.vreg_read_elem(vs2, i, sew) as u32);
                    let b = if funct3 == 5 {
                        fp::single_value(scalar)
                    } else {
                        f32::from_bits(self.vreg_read_elem(rs1, i, sew) as u32)
                    };
                    let result = match funct6 {
                        0x00 => a + b,
                        0x02 => a - b,
                        0x20 => a / b,
                        0x21 => b / a,
                        0x24 => a * b,
                        _ => b - a,
                    };
                    let result = fp::canonical_f32(result);
                    self.vreg_write_elem(vd, i, sew, u64::from(result.to_bits()));
                }
            }
            let flags = fp::end();
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfmin/vfmax with RISC-V NaN and signed-zero rules.
        if funct6 == 0x04 || funct6 == 0x06 {
            let max = funct6 == 0x06;
            let mut flags = 0;
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                if double {
                    let a = self.vreg_read_elem(vs2, i, sew);
                    let b = if funct3 == 5 {
                        scalar
                    } else {
                        self.vreg_read_elem(rs1, i, sew)
                    };
                    let (result, raised) = Self::fp_minmax_f64(a, b, max);
                    flags |= raised;
                    self.vreg_write_elem(vd, i, sew, result);
                } else {
                    let a = self.vreg_read_elem(vs2, i, sew) as u32;
                    let b = if funct3 == 5 {
                        fp::single_bits(scalar)
                    } else {
                        self.vreg_read_elem(rs1, i, sew) as u32
                    };
                    let (result, raised) = Self::fp_minmax_f32(a, b, max);
                    flags |= raised;
                    self.vreg_write_elem(vd, i, sew, u64::from(result));
                }
            }
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfsgnj/vfsgnjn/vfsgnjx: bitwise sign injection, no flags.
        if matches!(funct6, 0x08..=0x0A) {
            let sign_bit = if double { 1u64 << 63 } else { 1u64 << 31 };
            let data_mask = !sign_bit;
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                let a = self.vreg_read_elem(vs2, i, sew);
                let b = if funct3 == 5 {
                    if double {
                        scalar
                    } else {
                        u64::from(fp::single_bits(scalar))
                    }
                } else {
                    self.vreg_read_elem(rs1, i, sew)
                };
                let sign = match funct6 {
                    0x08 => b & sign_bit,
                    0x09 => !b & sign_bit,
                    _ => (a ^ b) & sign_bit,
                };
                self.vreg_write_elem(vd, i, sew, (a & data_mask) | sign);
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // Fused multiply-add family. The product operands are vs2/vs1 for
        // the accumulate forms and vd/vs1 for the add forms; the addend is
        // the other source (or vd), matching the RVV 1.0 operand order.
        if (0x28..=0x2F).contains(&funct6) {
            fp::begin(7, frm);
            for i in start..vl {
                if vm == 0 && !self.vmask_bit(i) {
                    continue;
                }
                if double {
                    let addend = if funct6 <= 0x2B {
                        f64::from_bits(self.vreg_read_elem(vs2, i, sew))
                    } else {
                        f64::from_bits(self.vreg_read_elem(vd, i, sew))
                    };
                    let product = if funct6 <= 0x2B {
                        f64::from_bits(self.vreg_read_elem(vd, i, sew))
                    } else {
                        f64::from_bits(self.vreg_read_elem(vs2, i, sew))
                    };
                    let factor = if funct3 == 5 {
                        f64::from_bits(scalar)
                    } else {
                        f64::from_bits(self.vreg_read_elem(rs1, i, sew))
                    };
                    let negate = matches!(funct6, 0x29 | 0x2B | 0x2D | 0x2F);
                    let subtract = matches!(funct6, 0x29 | 0x2A | 0x2D | 0x2E);
                    let result = if negate {
                        if subtract {
                            fp::fma_f64(-product, factor, -addend)
                        } else {
                            fp::fma_f64(-product, factor, addend)
                        }
                    } else if subtract {
                        fp::fma_f64(product, factor, -addend)
                    } else {
                        fp::fma_f64(product, factor, addend)
                    };
                    let result = fp::canonical_f64(result);
                    self.vreg_write_elem(vd, i, sew, result.to_bits());
                } else {
                    let addend = if funct6 <= 0x2B {
                        f32::from_bits(self.vreg_read_elem(vs2, i, sew) as u32)
                    } else {
                        f32::from_bits(self.vreg_read_elem(vd, i, sew) as u32)
                    };
                    let product = if funct6 <= 0x2B {
                        f32::from_bits(self.vreg_read_elem(vd, i, sew) as u32)
                    } else {
                        f32::from_bits(self.vreg_read_elem(vs2, i, sew) as u32)
                    };
                    let factor = if funct3 == 5 {
                        fp::single_value(scalar)
                    } else {
                        f32::from_bits(self.vreg_read_elem(rs1, i, sew) as u32)
                    };
                    let negate = matches!(funct6, 0x29 | 0x2B | 0x2D | 0x2F);
                    let subtract = matches!(funct6, 0x29 | 0x2A | 0x2D | 0x2E);
                    let result = if negate {
                        if subtract {
                            fp::fma_f32(-product, factor, -addend)
                        } else {
                            fp::fma_f32(-product, factor, addend)
                        }
                    } else if subtract {
                        fp::fma_f32(product, factor, -addend)
                    } else {
                        fp::fma_f32(product, factor, addend)
                    };
                    let result = fp::canonical_f32(result);
                    self.vreg_write_elem(vd, i, sew, u64::from(result.to_bits()));
                }
            }
            let flags = fp::end();
            self.add_fflags(flags);
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // vfredusum/vfredosum/vfredmin/vfredmax. vd[0] is written only when
        // vl > 0; with no active lane a sum canonicalizes a NaN accumulator,
        // while min/max copy it through unchanged.
        if matches!(funct6, 0x01 | 0x03 | 0x05 | 0x07) {
            if vl > 0 {
                let acc_bits = self.vreg_read_elem(rs1, 0, sew);
                let mut active = false;
                if funct6 == 0x01 || funct6 == 0x03 {
                    fp::begin(7, frm);
                    if double {
                        let mut acc = f64::from_bits(acc_bits);
                        for i in 0..vl {
                            if vm == 0 && !self.vmask_bit(i) {
                                continue;
                            }
                            active = true;
                            let lane = f64::from_bits(self.vreg_read_elem(vs2, i, sew));
                            acc = fp::canonical_f64(acc + lane);
                        }
                        if active {
                            self.vreg_write_elem(vd, 0, sew, acc.to_bits());
                        }
                    } else {
                        let mut acc = f32::from_bits(acc_bits as u32);
                        for i in 0..vl {
                            if vm == 0 && !self.vmask_bit(i) {
                                continue;
                            }
                            active = true;
                            let lane = f32::from_bits(self.vreg_read_elem(vs2, i, sew) as u32);
                            acc = fp::canonical_f32(acc + lane);
                        }
                        if active {
                            self.vreg_write_elem(vd, 0, sew, u64::from(acc.to_bits()));
                        }
                    }
                    let flags = fp::end();
                    self.add_fflags(flags);
                    if !active {
                        // Canonicalize a NaN accumulator and flag an sNaN.
                        let (nan, snan) = if double {
                            (fp::is_nan_f64(acc_bits), fp::is_snan_f64(acc_bits))
                        } else {
                            (
                                fp::is_nan_f32(acc_bits as u32),
                                fp::is_snan_f32(acc_bits as u32),
                            )
                        };
                        if nan {
                            if snan {
                                self.add_fflags(fp::FFLAG_NV);
                            }
                            let canonical = if double {
                                fp::CANONICAL_F64
                            } else {
                                u64::from(fp::CANONICAL_F32)
                            };
                            self.vreg_write_elem(vd, 0, sew, canonical);
                        } else {
                            self.vreg_write_elem(vd, 0, sew, acc_bits);
                        }
                    }
                } else {
                    let max = funct6 == 0x07;
                    let mut flags = 0;
                    let mut acc = acc_bits;
                    for i in 0..vl {
                        if vm == 0 && !self.vmask_bit(i) {
                            continue;
                        }
                        active = true;
                        let lane = self.vreg_read_elem(vs2, i, sew);
                        let (result, raised) = if double {
                            Self::fp_minmax_f64(acc, lane, max)
                        } else {
                            let (r, f) = Self::fp_minmax_f32(acc as u32, lane as u32, max);
                            (u64::from(r), f)
                        };
                        flags |= raised;
                        acc = result;
                    }
                    self.add_fflags(flags);
                    if active {
                        self.vreg_write_elem(vd, 0, sew, acc);
                    } else {
                        self.vreg_write_elem(vd, 0, sew, acc_bits);
                    }
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        self.illegal_insn();
        false
    }

    /// vfcvt/vfwcvt/vfncvt: OPFVV funct6 0x12 with the conversion selector
    /// in vs1. Integer results saturate with invalid on NaN/out-of-range and
    /// raise inexact only for in-range values; float results use canonical
    /// NaNs and the dynamic rounding mode unless the form says `.rtz`/`.rod`.
    #[allow(clippy::too_many_arguments)]
    fn vector_fp_convert(
        &mut self,
        selector: u8,
        vd: u8,
        vs2: u8,
        vm: u32,
        sew: u64,
        lmul_num: u64,
        lmul_den: u64,
    ) -> bool {
        // vfcvt converts within SEW. vfwcvt reads SEW and writes 2*SEW;
        // vfncvt reads 2*SEW and writes SEW. With ELEN=64 and no FP16
        // vector support only SEW=32 is legal for the last two groups.
        let (src_sew, dst_sew) = match selector {
            0 | 1 | 2 | 3 | 6 | 7 => (sew, sew),
            8 | 9 | 10 | 11 | 12 | 14 | 15 => (4, 8),
            16..=23 => (8, 4),
            _ => {
                self.illegal_insn();
                return false;
            }
        };
        if src_sew != dst_sew && (sew != 4 || lmul_num * 2 > lmul_den * 8) {
            self.illegal_insn();
            return false;
        }
        let vl = self.csr.vl;
        let start = self.csr.vstart.min(vl);
        let frm = self.frm();
        let width = (src_sew * 8) as u32;
        let src_double = src_sew == 8;
        let dst_double = dst_sew == 8;
        let mut flags = 0;
        for i in start..vl {
            if vm == 0 && !self.vmask_bit(i) {
                continue;
            }
            let src = self.vreg_read_elem(vs2, i, src_sew);
            let src_float = if src_double {
                f64::from_bits(src)
            } else {
                f64::from(f32::from_bits(src as u32))
            };
            let (result, raised) = match selector {
                // vfcvt.xu.f / vfcvt.x.f.
                0 | 1 => fp::fcvt_to_int_width(src_float, width, selector == 1, 7, frm),
                // vfcvt.f.xu / vfcvt.f.x.
                2 | 3 => fp::fcvt_from_int_width(src, width, selector == 3, dst_double, 7, frm),
                // vfcvt.rtz.xu.f / vfcvt.rtz.x.f.
                6 | 7 => fp::fcvt_to_int_width(src_float, width, selector == 7, 1, frm),
                // vfwcvt.xu.f / vfwcvt.x.f: f32 -> 64-bit integer.
                8 | 9 => fp::fcvt_to_int_width(src_float, 64, selector == 9, 7, frm),
                // vfwcvt.f.xu / vfwcvt.f.x: 32-bit integer -> f64.
                10 | 11 => fp::fcvt_from_int_width(src, 32, selector == 11, true, 7, frm),
                // vfwcvt.f.f: exact widening with canonical NaN.
                12 => fp::f32_to_f64_bits(src as u32),
                // vfwcvt.rtz.xu.f / vfwcvt.rtz.x.f.
                14 | 15 => fp::fcvt_to_int_width(src_float, 64, selector == 15, 1, frm),
                // vfncvt.xu.f / vfncvt.x.f: f64 -> 32-bit integer.
                16 | 17 => fp::fcvt_to_int_width(src_float, 32, selector == 17, 7, frm),
                // vfncvt.f.xu / vfncvt.f.x: 64-bit integer -> f32.
                18 | 19 => fp::fcvt_from_int_width(src, 64, selector == 19, false, 7, frm),
                // vfncvt.f.f with the dynamic rounding mode.
                20 => {
                    let (result, raised) = fp::f64_to_f32_round(src, fp::effective_rm(7, frm));
                    (u64::from(result), raised)
                }
                // vfncvt.rod.f.f: round-to-odd.
                21 => {
                    let (result, raised) = fp::f64_to_f32_round(src, 5);
                    (u64::from(result), raised)
                }
                // vfncvt.rtz.xu.f / vfncvt.rtz.x.f.
                _ => fp::fcvt_to_int_width(src_float, 32, selector == 23, 1, frm),
            };
            flags |= raised;
            self.vreg_write_elem(vd, i, dst_sew, result);
        }
        self.add_fflags(flags);
        self.csr.vstart = 0;
        self.mark_vector_dirty();
        self.mark_fp_dirty();
        self.pc += self.insn_size;
        true
    }

    /// Widening FP add/sub/mul/macc and the wide reductions. Sources are
    /// f32 (SEW=32), destinations and accumulators are f64. With ELEN=64 a
    /// wider source would need EEW=128, so SEW=64 stays reserved.
    #[allow(clippy::too_many_arguments)]
    fn vector_fp_widen(
        &mut self,
        funct6: u32,
        funct3: u8,
        vd: u8,
        vs2: u8,
        rs1: u8,
        vm: u32,
        sew: u64,
        lmul_num: u64,
        lmul_den: u64,
    ) -> bool {
        if sew != 4 || lmul_num * 2 > lmul_den * 8 {
            self.illegal_insn();
            return false;
        }
        let wide = 8u64;
        let vl = self.csr.vl;
        let start = self.csr.vstart.min(vl);
        let frm = self.frm();
        let scalar = self.fregs[rs1 as usize];

        // vfwredusum.vs / vfwredosum.vs: acc is vs1[0] at 2*SEW, lanes are
        // f32 widened to f64.
        if funct6 == 0x31 || funct6 == 0x33 {
            if vl > 0 {
                let acc_bits = self.vreg_read_elem(rs1, 0, wide);
                let mut acc = f64::from_bits(acc_bits);
                let mut active = false;
                let mut flags = 0;
                fp::begin(7, frm);
                for i in 0..vl {
                    if vm == 0 && !self.vmask_bit(i) {
                        continue;
                    }
                    active = true;
                    let (lane, raised) =
                        fp::f32_to_f64_bits(self.vreg_read_elem(vs2, i, sew) as u32);
                    flags |= raised;
                    acc = fp::canonical_f64(acc + f64::from_bits(lane));
                }
                let host = fp::end();
                self.add_fflags(flags | host);
                if active {
                    self.vreg_write_elem(vd, 0, wide, acc.to_bits());
                } else if fp::is_nan_f64(acc_bits) {
                    if fp::is_snan_f64(acc_bits) {
                        self.add_fflags(fp::FFLAG_NV);
                    }
                    self.vreg_write_elem(vd, 0, wide, fp::CANONICAL_F64);
                } else {
                    self.vreg_write_elem(vd, 0, wide, acc_bits);
                }
            }
            self.csr.vstart = 0;
            self.mark_vector_dirty();
            self.mark_fp_dirty();
            self.pc += self.insn_size;
            return true;
        }

        // .wv/.wf read vs2 at 2*SEW; the other forms widen vs2 and vs1/rs1
        // from f32. The macc forms accumulate in vd with one f64 rounding.
        let wide_vs2 = funct6 == 0x34 || funct6 == 0x36;
        let mul = funct6 == 0x38;
        let fused = funct6 >= 0x3C;
        let negate = funct6 == 0x3D || funct6 == 0x3F;
        let subtract = funct6 == 0x3D || funct6 == 0x3E;
        let sub = funct6 == 0x32 || funct6 == 0x36;
        let mut flags = 0;
        fp::begin(7, frm);
        for i in start..vl {
            if vm == 0 && !self.vmask_bit(i) {
                continue;
            }
            let (a, raised_a) = if wide_vs2 {
                (f64::from_bits(self.vreg_read_elem(vs2, i, wide)), 0)
            } else {
                let (bits, raised) = fp::f32_to_f64_bits(self.vreg_read_elem(vs2, i, sew) as u32);
                (f64::from_bits(bits), raised)
            };
            flags |= raised_a;
            let (b, raised_b) = if funct3 == 5 {
                fp::f32_to_f64_bits(fp::single_bits(scalar))
            } else {
                fp::f32_to_f64_bits(self.vreg_read_elem(rs1, i, sew) as u32)
            };
            flags |= raised_b;
            let b = f64::from_bits(b);
            let result = if fused {
                let addend = f64::from_bits(self.vreg_read_elem(vd, i, wide));
                if negate {
                    if subtract {
                        fp::fma_f64(-a, b, -addend)
                    } else {
                        fp::fma_f64(-a, b, addend)
                    }
                } else if subtract {
                    fp::fma_f64(a, b, -addend)
                } else {
                    fp::fma_f64(a, b, addend)
                }
            } else if mul {
                a * b
            } else if sub {
                a - b
            } else {
                a + b
            };
            let result = fp::canonical_f64(result);
            self.vreg_write_elem(vd, i, wide, result.to_bits());
        }
        let host = fp::end();
        self.add_fflags(flags | host);
        self.csr.vstart = 0;
        self.mark_vector_dirty();
        self.mark_fp_dirty();
        self.pc += self.insn_size;
        true
    }

    fn execute_vector(&mut self, raw: u32) {
        if !self.require_vector() {
            return;
        }
        rvv_census::record_hit(raw, self.pc);
        let opcode = raw & 0x7F;
        let funct3 = ((raw >> 12) & 7) as u8;
        let vd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let vs2 = ((raw >> 20) & 0x1F) as u8;
        match opcode {
            0x07 => {
                self.vector_load_store(raw, funct3, vd, rs1, false);
            }
            0x27 => {
                self.vector_load_store(raw, funct3, vd, rs1, true);
            }
            0x57 => match funct3 {
                7 => {
                    self.vector_set_vl(raw);
                }
                _ => {
                    self.vector_alu(raw, funct3, vd, vs2, rs1);
                }
            },
            _ => self.illegal_insn(),
        }
    }

    fn execute(&mut self, insn: Instruction) {
        match insn {
            Instruction::Lui { rd, imm } => {
                self.set_rd(rd, imm as u64);
                self.pc += self.insn_size;
            }
            Instruction::Auipc { rd, imm } => {
                self.set_rd(rd, self.pc.wrapping_add(imm as u64));
                self.pc += self.insn_size;
            }
            Instruction::Jal { rd, offset } => {
                self.set_rd(rd, self.pc + self.insn_size);
                self.pc = self.pc.wrapping_add(offset as u64);
            }
            Instruction::Jalr { rd, rs1, offset } => {
                let target = (self.regs[rs1 as usize].wrapping_add(offset as u64)) & !1;
                self.set_rd(rd, self.pc + self.insn_size);
                self.pc = target;
            }
            Instruction::Branch {
                funct3,
                rs1,
                rs2,
                offset,
            } => {
                let a = self.regs[rs1 as usize];
                let b = self.regs[rs2 as usize];
                let taken = match funct3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i64) < (b as i64),
                    5 => (a as i64) >= (b as i64),
                    6 => a < b,
                    7 => a >= b,
                    _ => false,
                };
                if taken {
                    self.pc = self.pc.wrapping_add(offset as u64);
                } else {
                    self.pc += self.insn_size;
                }
            }
            Instruction::Load {
                funct3,
                rd,
                rs1,
                offset,
            } => {
                let va = self.regs[rs1 as usize].wrapping_add(offset as u64);
                let size = match funct3 {
                    0 | 4 => 1,
                    1 | 5 => 2,
                    2 | 6 => 4,
                    _ => 8,
                };
                let pa = match self.translate(va, mmu::AccessType::Load, size) {
                    Ok(pa) => pa,
                    Err(fault) => {
                        self.take_trap(fault.cause, fault.tval);
                        return;
                    }
                };
                let val = match funct3 {
                    0 => self.phys_read(pa, 1) as i8 as i64 as u64,
                    1 => self.phys_read(pa, 2) as i16 as i64 as u64,
                    2 => self.phys_read(pa, 4) as i32 as i64 as u64,
                    3 => self.phys_read(pa, 8),
                    4 => self.phys_read(pa, 1),
                    5 => self.phys_read(pa, 2),
                    6 => self.phys_read(pa, 4),
                    _ => 0,
                };
                self.set_rd(rd, val);
                self.pc += self.insn_size;
            }
            Instruction::Store {
                funct3,
                rs1,
                rs2,
                offset,
            } => {
                let va = self.regs[rs1 as usize].wrapping_add(offset as u64);
                let size = match funct3 {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    _ => 8,
                };
                let pa = match self.translate(va, mmu::AccessType::Store, size) {
                    Ok(pa) => pa,
                    Err(fault) => {
                        self.take_trap(fault.cause, fault.tval);
                        return;
                    }
                };
                let val = self.regs[rs2 as usize];
                match funct3 {
                    0 => self.phys_write(pa, 1, val),
                    1 => self.phys_write(pa, 2, val),
                    2 => self.phys_write(pa, 4, val),
                    3 => self.phys_write(pa, 8, val),
                    _ => {}
                }
                self.pc += self.insn_size;
            }
            Instruction::FpLoad {
                width,
                rd,
                rs1,
                offset,
            } => {
                if self.require_fp() {
                    self.execute_fp_load(width, rd, rs1, offset);
                }
            }
            Instruction::FpStore {
                width,
                rs1,
                rs2,
                offset,
            } => {
                if self.require_fp() {
                    self.execute_fp_store(width, rs1, rs2, offset);
                }
            }
            Instruction::FpOp {
                funct7,
                funct3,
                rd,
                rs1,
                rs2,
            } => {
                if self.require_fp() {
                    self.execute_fp_op(funct7, funct3, rd, rs1, rs2);
                }
            }
            Instruction::FpFma {
                opcode,
                funct7,
                rm,
                rd,
                rs1,
                rs2,
                rs3,
            } => {
                if self.require_fp() {
                    self.execute_fp_fma(opcode, funct7, rm, rd, rs1, rs2, rs3);
                }
            }
            Instruction::Bitmanip {
                opcode,
                funct7,
                funct3,
                rd,
                rs1,
                rs2,
            } => self.execute_bitmanip(opcode, funct7, funct3, rd, rs1, rs2),
            Instruction::BitmanipImm {
                opcode,
                funct3,
                rd,
                rs1,
                funct12,
            } => self.execute_bitmanip_imm(opcode, funct3, rd, rs1, funct12),
            Instruction::Cbo { op, rs1 } => self.execute_cbo(op, rs1),
            Instruction::TheadSync => {
                self.pc += self.insn_size;
            }
            Instruction::Thead { raw } => self.execute_thead(raw),
            Instruction::OpImm {
                funct3,
                rd,
                rs1,
                imm,
                funct7,
            } => {
                let src = self.regs[rs1 as usize];
                let shamt = (imm as u64) & 0x3F;
                let val = match funct3 {
                    0 => src.wrapping_add(imm as u64),
                    1 => src << shamt,
                    2 => ((src as i64) < imm) as u64,
                    3 => (src < (imm as u64)) as u64,
                    4 => src ^ (imm as u64),
                    5 => {
                        if funct7 & 0x20 != 0 {
                            ((src as i64) >> shamt) as u64
                        } else {
                            src >> shamt
                        }
                    }
                    6 => src | (imm as u64),
                    7 => src & (imm as u64),
                    _ => 0,
                };
                self.set_rd(rd, val);
                self.pc += self.insn_size;
            }
            Instruction::Op {
                funct3,
                funct7,
                rd,
                rs1,
                rs2,
            } => {
                let a = self.regs[rs1 as usize];
                let b = self.regs[rs2 as usize];
                let val = if funct7 == 0x01 {
                    self.exec_m(funct3, a, b)
                } else {
                    match (funct3, funct7) {
                        (0, 0x00) => a.wrapping_add(b),
                        (0, 0x20) => a.wrapping_sub(b),
                        (1, 0x00) => a << (b & 0x3F),
                        (2, 0x00) => ((a as i64) < (b as i64)) as u64,
                        (3, 0x00) => (a < b) as u64,
                        (4, 0x00) => a ^ b,
                        (5, 0x00) => a >> (b & 0x3F),
                        (5, 0x20) => ((a as i64) >> (b & 0x3F)) as u64,
                        (6, 0x00) => a | b,
                        (7, 0x00) => a & b,
                        _ => 0,
                    }
                };
                self.set_rd(rd, val);
                self.pc += self.insn_size;
            }
            Instruction::OpImm32 {
                funct3,
                rd,
                rs1,
                imm,
                funct7,
            } => {
                let src = self.regs[rs1 as usize] as u32;
                let shamt = (imm as u32) & 0x1F;
                let val = match funct3 {
                    0 => src.wrapping_add(imm as u32),
                    1 => src << shamt,
                    5 => {
                        if funct7 & 0x20 != 0 {
                            ((src as i32) >> shamt) as u32
                        } else {
                            src >> shamt
                        }
                    }
                    _ => 0,
                };
                self.set_rd(rd, val as i32 as i64 as u64);
                self.pc += self.insn_size;
            }
            Instruction::Op32 {
                funct3,
                funct7,
                rd,
                rs1,
                rs2,
            } => {
                let a = self.regs[rs1 as usize] as u32;
                let b = self.regs[rs2 as usize] as u32;
                let val = if funct7 == 0x01 {
                    self.exec_m32(funct3, a, b)
                } else {
                    match (funct3, funct7) {
                        (0, 0x00) => a.wrapping_add(b),
                        (0, 0x20) => a.wrapping_sub(b),
                        (1, 0x00) => a << (b & 0x1F),
                        (5, 0x00) => a >> (b & 0x1F),
                        (5, 0x20) => ((a as i32) >> (b & 0x1F)) as u32,
                        _ => 0,
                    }
                };
                self.set_rd(rd, val as i32 as i64 as u64);
                self.pc += self.insn_size;
            }
            Instruction::Csr {
                funct3,
                rd,
                rs1,
                csr,
            } => {
                let csr_priv = ((csr >> 8) & 0x3) as u8;
                if csr_priv > self.priv_mode {
                    self.illegal_insn();
                    return;
                }
                // Vector CSRs are inaccessible without an implemented V
                // extension, or while mstatus.VS is Off; the RT-Smart handler
                // enables VS and retries the access.
                if csr::is_vector_csr(csr)
                    && (!self.csr.vector_present() || self.csr.mstatus & csr::MSTATUS_VS_MASK == 0)
                {
                    self.illegal_insn();
                    return;
                }
                if matches!(csr, csr::FFLAGS | csr::FRM | csr::FCSR) && !self.require_fp() {
                    return;
                }
                if csr == csr::SATP
                    && self.priv_mode == csr::PRV_S
                    && self.csr.mstatus & csr::MSTATUS_TVM != 0
                {
                    self.illegal_insn();
                    return;
                }
                let writes = match funct3 {
                    1 | 5 => true,
                    2 | 3 | 6 | 7 => rs1 != 0,
                    _ => false,
                };
                // CSR addresses with bits [11:10] == 11 are read-only; a
                // writing instruction targeting one is illegal.
                if writes && (csr >> 10) & 0x3 == 0x3 {
                    self.illegal_insn();
                    return;
                }
                let old = match self.csr.read(csr, self.time()) {
                    Some(v) => v,
                    None => {
                        // Unsupported CSR: illegal instruction.
                        self.illegal_insn();
                        return;
                    }
                };
                let src = self.regs[rs1 as usize];
                match funct3 {
                    1 => {
                        self.set_rd(rd, old);
                        self.csr.write(csr, src);
                    }
                    2 => {
                        self.set_rd(rd, old);
                        if rs1 != 0 {
                            self.csr.write(csr, old | src);
                        }
                    }
                    3 => {
                        self.set_rd(rd, old);
                        if rs1 != 0 {
                            self.csr.write(csr, old & !src);
                        }
                    }
                    5 => {
                        self.set_rd(rd, old);
                        self.csr.write(csr, rs1 as u64);
                    }
                    6 => {
                        self.set_rd(rd, old);
                        if rs1 != 0 {
                            self.csr.write(csr, old | rs1 as u64);
                        }
                    }
                    7 => {
                        self.set_rd(rd, old);
                        if rs1 != 0 {
                            self.csr.write(csr, old & !(rs1 as u64));
                        }
                    }
                    _ => {}
                }
                let wrote = match funct3 {
                    1 | 5 => true,
                    2 | 3 | 6 | 7 => rs1 != 0,
                    _ => false,
                };
                if wrote && csr == csr::MINSTRET {
                    self.suppress_instret = true;
                }
                match csr {
                    csr::SATP => {
                        self.satp_writes += 1;
                        self.tlb.flush();
                        self.flush_fast_tlb();
                    }
                    csr::MSTATUS => {
                        // MPRV/MPP change the translation and PMP context of
                        // subsequent data accesses.
                        if (old ^ self.csr.mstatus) & (csr::MSTATUS_MPRV | csr::MSTATUS_MPP_MASK)
                            != 0
                        {
                            self.tlb.flush();
                            self.flush_fast_tlb();
                        }
                    }
                    csr::PMPCFG0 | csr::PMPCFG2 | csr::MSECCFG | 0x3B0..=0x3BF => {
                        self.tlb.flush();
                        self.flush_fast_tlb();
                        if let Some(jit) = self.jit.as_mut() {
                            jit.invalidate_all();
                        }
                    }
                    _ => {}
                }
                self.pc += self.insn_size;
                // Enabling interrupts must be visible at the next instruction
                // boundary. The exec loop polls every 1024 instructions, but
                // the Linux idle loop is much shorter: `csrsi sstatus,2`
                // directly followed by its next WFI would otherwise never see
                // a pending timer interrupt.
                if wrote
                    && matches!(
                        csr,
                        csr::MSTATUS | csr::SSTATUS | csr::MIE | csr::SIE | csr::MIP | csr::SIP
                    )
                {
                    self.check_interrupt();
                }
            }
            Instruction::Mret => {
                if self.priv_mode != csr::PRV_M {
                    self.illegal_insn();
                    return;
                }
                let (pc, mode) = self.csr.mret();
                self.trace_trap_return("mret", pc, mode);
                self.pc = pc;
                self.enter_priv(mode);
            }
            Instruction::Sret => {
                if self.priv_mode < csr::PRV_S
                    || (self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TSR != 0)
                {
                    self.illegal_insn();
                    return;
                }
                let (pc, mode) = self.csr.sret();
                self.trace_trap_return("sret", pc, mode);
                self.pc = pc;
                self.enter_priv(mode);
            }
            Instruction::Wfi => {
                if self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TW != 0 {
                    self.illegal_insn();
                    return;
                }
                self.wfi = true;
                self.wfi_pulse = true;
                self.pc += self.insn_size;
            }
            Instruction::SfenceVma { .. } => {
                if self.priv_mode < csr::PRV_S
                    || (self.priv_mode == csr::PRV_S && self.csr.mstatus & csr::MSTATUS_TVM != 0)
                {
                    self.illegal_insn();
                    return;
                }
                self.tlb.flush();
                self.flush_fast_tlb();
                self.pc += self.insn_size;
            }
            Instruction::Amo {
                funct5,
                aq: _,
                rl: _,
                funct3,
                rd,
                rs1,
                rs2,
            } => {
                let va = self.regs[rs1 as usize];
                let access = if funct5 == 0x02 {
                    mmu::AccessType::Load
                } else {
                    mmu::AccessType::Store
                };
                let size = if funct3 == 2 { 4 } else { 8 };
                let pa = match self.translate(va, access, size) {
                    Ok(pa) => pa,
                    Err(fault) => {
                        self.take_trap(fault.cause, fault.tval);
                        return;
                    }
                };
                self.exec_amo(funct5, funct3, rd, rs2, pa);
                self.pc += self.insn_size;
            }
            Instruction::Ecall => {
                let cause = match self.priv_mode {
                    0 => 8,
                    1 => 9,
                    3 => 11,
                    _ => 8,
                };
                self.take_trap(cause, 0);
            }
            Instruction::Ebreak => {
                self.take_trap(3, self.pc);
            }
            Instruction::Fence => {
                if self.mttcg.is_some() {
                    std::sync::atomic::fence(Ordering::SeqCst);
                }
                self.pc += self.insn_size;
            }
            Instruction::FenceI => {
                // The sequential path keeps the historical behavior: FENCE.I
                // executed by the interpreter does not flush the JIT cache
                // (compiled FENCE.I exits still do). MTTCG needs the flush and
                // the shared epoch so remote harts drop stale blocks.
                if self.mttcg.is_some() {
                    self.fence_i();
                }
                self.pc += self.insn_size;
            }
            Instruction::Vector { raw } => {
                self.execute_vector(raw);
            }
            Instruction::Unknown(_) => {
                self.illegal_insn();
            }
        }
    }

    fn exec_m(&self, funct3: u8, a: u64, b: u64) -> u64 {
        match funct3 {
            0 => a.wrapping_mul(b),
            1 => ((a as i64 as i128).wrapping_mul(b as i64 as i128) >> 64) as u64,
            2 => {
                let sa = a as i64 as i128;
                let ub = b as u128 as i128;
                (sa.wrapping_mul(ub) >> 64) as u64
            }
            3 => ((a as u128).wrapping_mul(b as u128) >> 64) as u64,
            4 => {
                let sa = a as i64;
                let sb = b as i64;
                if sb == 0 {
                    u64::MAX
                } else if sa == i64::MIN && sb == -1 {
                    sa as u64
                } else {
                    sa.wrapping_div(sb) as u64
                }
            }
            5 => a.checked_div(b).unwrap_or(u64::MAX),
            6 => {
                let sa = a as i64;
                let sb = b as i64;
                if sb == 0 {
                    a
                } else if sa == i64::MIN && sb == -1 {
                    0
                } else {
                    sa.wrapping_rem(sb) as u64
                }
            }
            7 => {
                if b == 0 {
                    a
                } else {
                    a % b
                }
            }
            _ => 0,
        }
    }

    fn exec_m32(&self, funct3: u8, a: u32, b: u32) -> u32 {
        match funct3 {
            0 => a.wrapping_mul(b),
            4 => {
                let sa = a as i32;
                let sb = b as i32;
                if sb == 0 {
                    u32::MAX
                } else if sa == i32::MIN && sb == -1 {
                    sa as u32
                } else {
                    sa.wrapping_div(sb) as u32
                }
            }
            5 => a.checked_div(b).unwrap_or(u32::MAX),
            6 => {
                let sa = a as i32;
                let sb = b as i32;
                if sb == 0 {
                    a
                } else if sa == i32::MIN && sb == -1 {
                    0
                } else {
                    sa.wrapping_rem(sb) as u32
                }
            }
            7 => {
                if b == 0 {
                    a
                } else {
                    a % b
                }
            }
            _ => 0,
        }
    }

    fn exec_amo(&mut self, funct5: u8, funct3: u8, rd: u8, rs2: u8, pa: u64) {
        let src2 = self.regs[rs2 as usize];
        let is_word = funct3 == 2;

        if let Some(monitor) = self.mttcg.as_ref().map(|ctx| Arc::clone(&ctx.monitor)) {
            let size = if is_word {
                MemAccessSize::U32
            } else {
                MemAccessSize::U64
            };
            let hart = self.csr.mhartid;
            match funct5 {
                0x02 => {
                    // LR: load and register a reservation.
                    let raw = self.phys_atomic_load(pa, size);
                    let val = if is_word {
                        raw as i32 as i64 as u64
                    } else {
                        raw
                    };
                    monitor.lock().reserve(hart, pa, size as u8, raw);
                    self.set_rd(rd, val);
                }
                0x03 => {
                    // SC: succeed only if the reservation is still valid and
                    // the compare-exchange matches the value loaded by LR.
                    let mut state = monitor.lock();
                    let success = match state.check_reservation(hart, pa, size as u8) {
                        Some(expected) => {
                            let old = self.phys_atomic_cas(pa, size, expected, src2);
                            if old == expected {
                                state.sc_done();
                                true
                            } else {
                                false
                            }
                        }
                        None => false,
                    };
                    state.clear(hart);
                    drop(state);
                    self.set_rd(rd, if success { 0 } else { 1 });
                }
                _ => {
                    let op = amo_op(funct5);
                    let mut state = monitor.lock();
                    let raw_old = self.phys_atomic_rmw(pa, size, op, src2);
                    state.amo_done();
                    drop(state);
                    let old = if is_word {
                        raw_old as i32 as i64 as u64
                    } else {
                        raw_old
                    };
                    self.set_rd(rd, old);
                }
            }
            self.reservation = None;
            return;
        }

        match funct5 {
            0x02 => {
                // LR
                let val = if is_word {
                    self.phys_read(pa, 4) as i32 as i64 as u64
                } else {
                    self.phys_read(pa, 8)
                };
                self.set_rd(rd, val);
                self.reservation = Some(pa);
            }
            0x03 => {
                // SC
                if self.reservation == Some(pa) {
                    if is_word {
                        self.phys_write(pa, 4, src2);
                    } else {
                        self.phys_write(pa, 8, src2);
                    }
                    self.set_rd(rd, 0);
                } else {
                    self.set_rd(rd, 1);
                }
                self.reservation = None;
            }
            _ => {
                let (old, new_val) = if is_word {
                    let old = self.phys_read(pa, 4) as i32 as i64 as u64;
                    let s2 = src2 as i32;
                    let o = old as i32;
                    let nv = match funct5 {
                        0x01 => src2 as u32,
                        0x00 => o.wrapping_add(s2) as u32,
                        0x04 => (old as u32) ^ (src2 as u32),
                        0x0C => (old as u32) & (src2 as u32),
                        0x08 => (old as u32) | (src2 as u32),
                        0x10 => o.min(s2) as u32,
                        0x14 => o.max(s2) as u32,
                        0x18 => (old as u32).min(src2 as u32),
                        0x1C => (old as u32).max(src2 as u32),
                        _ => old as u32,
                    };
                    (old, nv as i32 as i64 as u64)
                } else {
                    let old = self.phys_read(pa, 8);
                    let nv = match funct5 {
                        0x01 => src2,
                        0x00 => (old as i64).wrapping_add(src2 as i64) as u64,
                        0x04 => old ^ src2,
                        0x0C => old & src2,
                        0x08 => old | src2,
                        0x10 => (old as i64).min(src2 as i64) as u64,
                        0x14 => (old as i64).max(src2 as i64) as u64,
                        0x18 => old.min(src2),
                        0x1C => old.max(src2),
                        _ => old,
                    };
                    (old, nv)
                };
                if is_word {
                    self.phys_write(pa, 4, new_val);
                } else {
                    self.phys_write(pa, 8, new_val);
                }
                self.set_rd(rd, old);
            }
        }
    }
}

impl Drop for RiscvCpu {
    fn drop(&mut self) {
        if std::env::var_os("RHETSIM_JIT_STATS").is_none() {
            return;
        }
        let (compiles, executions, invalidations) =
            self.jit.as_ref().map(|j| j.stats()).unwrap_or((0, 0, 0));
        let compile_ns = self
            .jit
            .as_ref()
            .map(|jit| jit.compile_time_ns())
            .unwrap_or(0);
        let (fast_hits, fast_misses) = self
            .jit
            .as_ref()
            .map(|jit| jit.cache_stats())
            .unwrap_or((0, 0));
        let hot_threshold = self
            .jit
            .as_ref()
            .map(|jit| jit.hot_threshold())
            .unwrap_or(0);
        let tier_skips = self.jit.as_ref().map(|jit| jit.tier_skips()).unwrap_or(0);
        eprintln!(
            "jit-stats hart={} execs={} compiles={} invalidations={} \
             compile_ms={:.1} avg_compile_us={:.1} fast_hits={} fast_misses={} \
             hot={} tier_skips={} slow_loads={} slow_stores={} sfence={} satp={}",
            self.csr.mhartid,
            executions,
            compiles,
            invalidations,
            compile_ns as f64 / 1_000_000.0,
            compile_ns as f64 / compiles.max(1) as f64 / 1_000.0,
            fast_hits,
            fast_misses,
            hot_threshold,
            tier_skips,
            self.slow_loads,
            self.slow_stores,
            self.sfence_count,
            self.satp_writes
        );
    }
}

impl Unit for RiscvCpu {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "riscv-rv64-core"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::EXECUTABLE
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.regs = [0; 32];
        self.pc = self.mem_base;
        self.halted = false;
        self.insn_count = 0;
        self.wfi = false;
        self.wfi_pulse = false;
        self.idle_time = 0;
        self.csr.reset();
        self.reservation = None;
        self.priv_mode = csr::PRV_M;
        self.insn_size = 4;
        self.vregs = [[0; 2]; 32];
        self.cur_raw = 0;
        if let MemBackend::Flat { uart_output, .. } = &mut self.backend {
            uart_output.clear();
        }
        self.tlb.flush();
        self.flush_fast_tlb();
        self.jit_fault = None;
        self.suppress_instret = false;
        self.slow_loads = 0;
        self.slow_stores = 0;
        self.sfence_count = 0;
        self.satp_writes = 0;
        if let Some(jit) = self.jit.as_mut() {
            jit.invalidate_all();
        }
        Ok(())
    }

    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }
}

impl ExecutionBackend for RiscvCpu {
    fn exec(&mut self, budget_ns: u64) -> OmniResult<u64> {
        let mut executed = 0u64;
        // Irq-line syncing is not free; a block only runs a handful of
        // instructions, so poll every 1024 instructions instead of per block.
        let mut next_irq_check = 0u64;
        while executed < budget_ns && !self.halted {
            if executed >= next_irq_check {
                self.maybe_invalidate_remote_code();
                self.check_interrupt();
                if self.halted {
                    break;
                }
                next_irq_check = executed + 1024;
            }

            let before = self.insn_count;
            let enter_pc = self.pc;
            let enter_priv = self.priv_mode;
            self.wfi_pulse = false;
            let used_jit = self.jit_step();
            if !used_jit {
                self.step_one_interp();
            }
            let ran = self.insn_count - before;
            // A write to minstret suppresses that instruction's own increment.
            let minstret_ran = if self.suppress_instret {
                self.suppress_instret = false;
                ran.saturating_sub(1)
            } else {
                ran
            };
            self.csr.advance_counters_split(ran, minstret_ran);
            if used_jit {
                tracing::trace!(
                    target: trace_cat::JIT,
                    hart = self.csr.mhartid,
                    pc = format_args!("0x{:08X}", enter_pc),
                    priv = %priv_name(enter_priv),
                    insns = ran,
                    next_pc = format_args!("0x{:08X}", self.pc),
                    "block"
                );
            }
            executed += ran.max(1);
            // Stop at the WFI boundary: the guest must not execute past WFI
            // (and disable interrupts again) before the wake event is taken.
            if self.wfi_pulse {
                break;
            }
        }
        Ok(executed)
    }

    fn reset(&mut self) -> OmniResult<()> {
        Unit::reset(self)
    }

    fn save_state(&self) -> OmniResult<Vec<u8>> {
        let csr_data = self.csr.save();
        let mut state = Vec::with_capacity(32 * 8 + 8 + 1 + 1 + csr_data.len() + 32 * 8);
        for r in &self.regs {
            state.extend_from_slice(&r.to_le_bytes());
        }
        state.extend_from_slice(&self.pc.to_le_bytes());
        state.push(self.halted as u8);
        state.push(self.priv_mode);
        state.extend_from_slice(&csr_data);
        for r in &self.fregs {
            state.extend_from_slice(&r.to_le_bytes());
        }
        Ok(state)
    }

    fn load_state(&mut self, data: &[u8]) -> OmniResult<()> {
        let min_size = 32 * 8 + 8 + 1;
        if data.len() < min_size {
            return Err(OmniError::SnapshotError("riscv state too short".into()));
        }
        for (i, reg) in self.regs.iter_mut().enumerate() {
            let off = i * 8;
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&data[off..off + 8]);
            *reg = u64::from_le_bytes(buf);
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&data[256..264]);
        self.pc = u64::from_le_bytes(buf);
        self.halted = data[264] != 0;
        if data.len() > 265 {
            self.priv_mode = data[265];
        }
        let csr_offset = 266;
        if data.len() >= csr_offset + CsrFile::state_size() {
            self.csr.load(&data[csr_offset..]);
        } else if data.len() >= min_size + 1 + 8 * 8 {
            // Legacy format
            self.csr.load(&data[min_size + 1..]);
        }

        let fp_offset = csr_offset + CsrFile::state_size();
        if data.len() >= fp_offset + 32 * 8 {
            for (i, reg) in self.fregs.iter_mut().enumerate() {
                let off = fp_offset + i * 8;
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&data[off..off + 8]);
                *reg = u64::from_le_bytes(buf);
            }
        }
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "rv64imac-interp"
    }
}

#[cfg(test)]
mod tests {
    // Instruction encodings are written with explicit zero fields for clarity.
    #![allow(clippy::identity_op)]

    use super::*;

    fn cpu_with(insns: &[u32]) -> RiscvCpu {
        cpu_with_type(insns, RiscvCpuType::default())
    }

    fn cpu_with_type(insns: &[u32], cpu_type: RiscvCpuType) -> RiscvCpu {
        let mut cpu = RiscvCpu::new_with_type("test", 4096, 0x8000_0000, cpu_type);
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu
    }

    /// Vector tests run on the C908-with-V profile; the execution gate
    /// rejects vector instructions on profiles without V.
    fn vector_cpu(insns: &[u32]) -> RiscvCpu {
        cpu_with_type(insns, RiscvCpuType::THeadC908V)
    }

    fn vector_alu_word(funct6: u32, funct3: u32, vm: u32, vs2: u32, vs1: u32) -> u32 {
        vector_alu_word_rd(funct6, funct3, vm, 11, vs2, vs1)
    }

    fn vector_alu_word_rd(funct6: u32, funct3: u32, vm: u32, vd: u32, vs2: u32, vs1: u32) -> u32 {
        (funct6 << 26) | (vm << 25) | (vs2 << 20) | (vs1 << 15) | (funct3 << 12) | (vd << 7) | 0x57
    }

    fn vector_mem_word(
        opcode: u32,
        funct3: u32,
        mop: u32,
        vm: u32,
        field: u32,
        nf: u32,
        rs1: u32,
    ) -> u32 {
        vector_mem_word_vd(opcode, funct3, mop, vm, field, nf, rs1, 8)
    }

    #[allow(clippy::too_many_arguments)]
    fn vector_mem_word_vd(
        opcode: u32,
        funct3: u32,
        mop: u32,
        vm: u32,
        field: u32,
        nf: u32,
        rs1: u32,
        vd: u32,
    ) -> u32 {
        (nf << 29)
            | (mop << 26)
            | (vm << 25)
            | (field << 20)
            | (rs1 << 15)
            | (funct3 << 12)
            | (vd << 7)
            | opcode
    }

    /// Run `insns` on a V-capable CPU and require the last one to trap with
    /// the instruction word in `mtval`.
    fn expect_vector_trap(insns: &[u32]) {
        let mut cpu = vector_cpu(insns);
        enable_vector(&mut cpu);
        cpu.exec(insns.len() as u64).unwrap();
        let raw = *insns.last().expect("at least one instruction");
        assert_eq!(cpu.csr().mcause, 2, "{raw:08x}");
        assert_eq!(cpu.csr().mtval, u64::from(raw), "{raw:08x}");
    }

    fn fp_op(funct7: u32, funct3: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x53
    }

    fn fp_fma(opcode: u32, funct7: u32, rd: u32, rs1: u32, rs2: u32, rs3: u32) -> u32 {
        (rs3 << 27) | (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (rd << 7) | opcode
    }

    fn bm_op(opcode: u32, funct7: u32, funct3: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    fn bm_imm(opcode: u32, funct3: u32, rd: u32, rs1: u32, funct12: u32) -> u32 {
        (funct12 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    #[test]
    fn test_addi() {
        let mut cpu = cpu_with(&[
            0x02A00093, // ADDI x1, x0, 42
            0x00000073, // ECALL
        ]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 42);
        assert!(cpu.is_halted());
    }

    #[test]
    fn test_add_sub() {
        let mut cpu = cpu_with(&[
            0x00A00093, // ADDI x1, x0, 10
            0x01400113, // ADDI x2, x0, 20
            0x002081B3, // ADD x3, x1, x2
            0x40208233, // SUB x4, x1, x2
            0x00000073, // ECALL
        ]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(3), 30);
        assert_eq!(cpu.reg(4) as i64, -10);
    }

    #[test]
    fn test_lui() {
        let mut cpu = cpu_with(&[
            0x123450B7, // LUI x1, 0x12345
            0x00000073, // ECALL
        ]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 0x12345000);
    }

    #[test]
    fn test_store_load() {
        let mut cpu = RiscvCpu::new("test", 8192, 0);
        let insns: Vec<u32> = vec![
            0x02A00093, // ADDI x1, x0, 42
            0x10000113, // ADDI x2, x0, 256
            0x00112023, // SW x1, 0(x2)
            0x00012183, // LW x3, 0(x2)
            0x00000073, // ECALL
        ];
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 42);
        assert_eq!(cpu.reg(3), 42);
    }

    #[test]
    fn test_branch_taken() {
        let mut cpu = cpu_with(&[0x00A00093, 0x00A00113, 0x00208463, 0x06400093, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 10);
    }

    #[test]
    fn test_branch_not_taken() {
        let mut cpu = cpu_with(&[0x00A00093, 0x01400113, 0x00208463, 0x06400093, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 100);
    }

    #[test]
    fn test_jal() {
        let mut cpu = cpu_with(&[0x008000EF, 0x06400093, 0x00000073]);
        let base = cpu.pc();
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), base + 4);
    }

    #[test]
    fn test_uart_output() {
        let uart_addr = 0x1000_0000u64;
        let mut cpu = RiscvCpu::new("test", 4096, 0x8000_0000);
        cpu.set_uart_addr(uart_addr);
        let insns: Vec<u32> = vec![0x10000137, 0x04800093, 0x00110023, 0x00000073];
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.exec(10).unwrap();
        assert_eq!(cpu.uart_output(), b"H");
    }

    #[test]
    fn test_save_load_state() {
        let mut cpu = cpu_with(&[0x02A00093, 0x00000073]);
        cpu.exec(10).unwrap();
        let state = cpu.save_state().unwrap();
        let mut cpu2 = RiscvCpu::new("test2", 4096, 0x8000_0000);
        cpu2.load_state(&state).unwrap();
        assert_eq!(cpu2.reg(1), 42);
        assert!(cpu2.is_halted());
    }

    #[test]
    fn test_loop_countdown() {
        let mut cpu = cpu_with(&[0x00500093, 0xFFF08093, 0xFE009EE3, 0x00000073]);
        cpu.exec(100).unwrap();
        assert_eq!(cpu.reg(1), 0);
        assert!(cpu.is_halted());
    }

    #[test]
    fn test_x0_always_zero() {
        let mut cpu = cpu_with(&[0x02A00013, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(0), 0);
    }

    #[test]
    fn test_bus_backed_read_write() {
        use rhetsim_core::mem::MemAttrs;

        let dram = Arc::new(rhetsim_mem_dram::Dram::with_base("dram0", 64 * 1024, 0));
        let mut bus = MemBus::new("sys-bus");
        bus.map(
            dram.clone() as Arc<dyn rhetsim_core::mem::MemTarget>,
            0,
            MemAttrs::rw(),
            None,
        )
        .unwrap();
        let bus = Arc::new(bus);

        let mut cpu = RiscvCpu::with_bus("rv-core0", bus.clone(), 0);
        let insns: Vec<u32> = vec![0x06300093, 0x10000113, 0x00112023, 0x00012183, 0x00000073];
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 99);
        assert_eq!(cpu.reg(3), 99);
        assert!(cpu.is_halted());
        let val = bus.read(0x100, MemAccessSize::U32, 0).unwrap();
        assert_eq!(val, 99);
    }

    #[test]
    fn test_csrrw() {
        let csrrw = (0x340 << 20) | (2 << 15) | (1 << 12) | (1 << 7) | 0x73;
        let mut cpu = cpu_with(&[0x06400113, csrrw, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(1), 0);
        assert_eq!(cpu.csr().mscratch, 100);
    }

    #[test]
    fn test_csrrs_mie() {
        let csrrs = (0x304 << 20) | (1 << 15) | (2 << 12) | (2 << 7) | 0x73;
        let mut cpu = cpu_with(&[0x08000093, csrrs, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.csr().mie, 128);
    }

    #[test]
    fn test_mul() {
        let mul = (0x01 << 25) | (2 << 20) | (1 << 15) | (0 << 12) | (3 << 7) | 0x33;
        let mut cpu = cpu_with(&[0x00700093, 0x00600113, mul, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(3), 42);
    }

    #[test]
    fn test_div() {
        let div = (0x01 << 25) | (2 << 20) | (1 << 15) | (4 << 12) | (3 << 7) | 0x33;
        let mut cpu = cpu_with(&[0x02A00093, 0x00700113, div, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(3), 6);
    }

    #[test]
    fn test_div_by_zero() {
        let div = (0x01 << 25) | (2 << 20) | (1 << 15) | (4 << 12) | (3 << 7) | 0x33;
        let mut cpu = cpu_with(&[0x02A00093, 0x00000113, div, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(3), u64::MAX);
    }

    #[test]
    fn test_rem() {
        let rem = (0x01 << 25) | (2 << 20) | (1 << 15) | (6 << 12) | (3 << 7) | 0x33;
        let mut cpu = cpu_with(&[0x02B00093, 0x00700113, rem, 0x00000073]);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(3), 1);
    }

    #[test]
    fn test_lr_sc_w() {
        let mut cpu = RiscvCpu::new("test", 8192, 0);
        let sw = (0 << 25) | (1 << 20) | (2 << 15) | (2 << 12) | (0 << 7) | 0x23;
        let lr_w = (0x02 << 27) | (0 << 20) | (2 << 15) | (2 << 12) | (3 << 7) | 0x2F;
        let sc_w = (0x03 << 27) | (4 << 20) | (2 << 15) | (2 << 12) | (5 << 7) | 0x2F;
        let lw_x6 = (0 << 20) | (2 << 15) | (2 << 12) | (6 << 7) | 0x03;
        let insns: Vec<u32> = vec![
            0x02A00093, 0x10000113, sw, lr_w, 0x06300213, sc_w, lw_x6, 0x00000073,
        ];
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(20).unwrap();
        assert_eq!(cpu.reg(3), 42);
        assert_eq!(cpu.reg(5), 0);
        assert_eq!(cpu.reg(6), 99);
    }

    #[test]
    fn test_amoadd_w() {
        let mut cpu = RiscvCpu::new("test", 8192, 0);
        let sw = (0 << 25) | (1 << 20) | (2 << 15) | (2 << 12) | (0 << 7) | 0x23;
        let amoadd_w = (0x00 << 27) | (4 << 20) | (2 << 15) | (2 << 12) | (3 << 7) | 0x2F;
        let lw_x5 = (0 << 20) | (2 << 15) | (2 << 12) | (5 << 7) | 0x03;
        let insns: Vec<u32> = vec![
            0x00A00093, 0x10000113, sw, 0x00500213, amoadd_w, lw_x5, 0x00000073,
        ];
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(20).unwrap();
        assert_eq!(cpu.reg(3), 10);
        assert_eq!(cpu.reg(5), 15);
    }

    #[test]
    fn test_trap_delivery_and_mret() {
        let mut cpu = RiscvCpu::new("test", 8192, 0);
        let csrrw_mtvec = (0x305 << 20) | (1 << 15) | (1 << 12) | (0 << 7) | 0x73;
        let csrrs_mie = (0x304 << 20) | (2 << 15) | (2 << 12) | (0 << 7) | 0x73;
        let csrrs_mstatus = (0x300 << 20) | (3 << 15) | (2 << 12) | (0 << 7) | 0x73;
        let main_code: Vec<u32> = vec![
            0x10000093,
            csrrw_mtvec,
            0x08000113,
            csrrs_mie,
            0x00800193,
            csrrs_mstatus,
            0x02A00593,
            0x00000073,
        ];
        for (i, insn) in main_code.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        let mret = 0x30200073u32;
        let csrrc_mie = (0x304u32 << 20) | (9 << 15) | (3 << 12) | (0 << 7) | 0x73;
        let handler: Vec<u32> = vec![0x00100513, 0x08000493, csrrc_mie, mret];
        for (i, insn) in handler.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (0x100 + i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(6).unwrap();
        assert!(!cpu.is_halted());
        cpu.csr_mut().mip |= csr::MIP_MTIP;
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(10), 1);
        assert_eq!(cpu.reg(11), 42);
    }

    // ── Privilege mode tests ──────────────────────────────────

    #[test]
    fn test_m_to_s_mode_transition() {
        // M-mode code: set mepc, set MPP=S, MRET → enter S-mode
        // S-mode code: set x10 = 1, ECALL → back to M-mode
        // M-mode handler: set x11 = 1, halt
        let mut cpu = RiscvCpu::new("test", 0x10000, 0);
        // PMP default-denies S/U accesses without a matching entry, so
        // cover the whole address space like firmware would.
        cpu.csr_mut().pmpaddr[0] = pmp::PMPADDR_MASK;
        cpu.csr_mut().pmpcfg[0] = 0x1F; // NAPOT | R | W | X

        // mepc = 0x200 (S-mode entry)
        let csrrw_mepc = (0x341u32 << 20) | (1 << 15) | (1 << 12) | (0 << 7) | 0x73;
        // mstatus: set MPP to S-mode (01 << 11) and MIE
        let csrrw_mstatus = (0x300u32 << 20) | (2 << 15) | (1 << 12) | (0 << 7) | 0x73;
        // mtvec = 0x100 (M-mode trap handler)
        let csrrw_mtvec = (0x305u32 << 20) | (3 << 15) | (1 << 12) | (0 << 7) | 0x73;
        let mret = 0x30200073u32;

        let m_code: Vec<u32> = vec![
            0x20000093, // ADDI x1, x0, 0x200 (S-mode entry)
            csrrw_mepc, // CSRRW x0, mepc, x1
            0x00800113, // ADDI x2, x0, 0x008 (MIE bit)
            // MPP = S-mode (1 << 11 = 0x800)
            0x00001137,    // LUI x2, 0x1
            0x80010113,    // ADDI x2, x2, -0x800 → x2 = 0x800
            csrrw_mstatus, // CSRRW x0, mstatus, x2
            0x10000193,    // ADDI x3, x0, 0x100 (handler)
            csrrw_mtvec,   // CSRRW x0, mtvec, x3
            mret,          // MRET → S-mode at 0x200
        ];
        for (i, insn) in m_code.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }

        // S-mode code at 0x200
        let s_code: Vec<u32> = vec![
            0x00100513, // ADDI x10, x0, 1
            0x00000073, // ECALL → trap to M-mode (cause 9)
        ];
        for (i, insn) in s_code.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (0x200 + i * 4) as u64);
        }

        // M-mode trap handler at 0x100. The handler spins after setting the
        // marker so the CPU stops on the exec budget with mcause intact.
        let handler: Vec<u32> = vec![
            0x00100593, // ADDI x11, x0, 1
            0x0000006F, // JAL x0, 0 (self-loop)
        ];
        for (i, insn) in handler.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (0x100 + i * 4) as u64);
        }

        cpu.set_pc(0);
        cpu.exec(50).unwrap();

        assert_eq!(cpu.reg(10), 1); // S-mode executed
        assert_eq!(cpu.reg(11), 1); // M-mode handler executed
        assert_eq!(cpu.csr().mcause, 9); // ecall from S-mode
    }

    // ── XThead vendor instructions ─────────────────────────────

    fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
        ((imm as u32 & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    }

    fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
        let imm = imm as u32 & 0xFFF;
        ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((imm & 0x1F) << 7) | 0x23
    }

    fn th_r(funct7: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x0B
    }

    fn th_ext_raw(funct3: u32, rd: u32, rs1: u32, msb: u32, lsb: u32) -> u32 {
        (msb << 26) | (lsb << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x0B
    }

    fn th_inc(funct3: u32, hi5: u32, rd: u32, rs1: u32, imm5: i32, imm2: u32) -> u32 {
        (hi5 << 27)
            | ((imm2 & 0x3) << 25)
            | ((imm5 as u32 & 0x1F) << 20)
            | (rs1 << 15)
            | (funct3 << 12)
            | (rd << 7)
            | 0x0B
    }

    fn th_idx(funct3: u32, hi5: u32, rd: u32, rs1: u32, rs2: u32, imm2: u32) -> u32 {
        (hi5 << 27)
            | ((imm2 & 0x3) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (funct3 << 12)
            | (rd << 7)
            | 0x0B
    }

    fn th_pair(funct3: u32, hi5: u32, rd1: u32, rs: u32, rd2: u32, sh2: u32) -> u32 {
        (hi5 << 27)
            | ((sh2 & 0x3) << 25)
            | (rd2 << 20)
            | (rs << 15)
            | (funct3 << 12)
            | (rd1 << 7)
            | 0x0B
    }

    fn run_thead(insns: &[u32], setup: impl FnOnce(&mut RiscvCpu)) -> RiscvCpu {
        let mut cpu = RiscvCpu::new("thead", 8192, 0);
        setup(&mut cpu);
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        cpu.exec(64).unwrap();
        cpu
    }

    #[test]
    fn test_thead_addsl_and_condmov() {
        let cpu = run_thead(
            &[
                addi(1, 0, 5),
                addi(2, 0, 3),
                th_r(0x01, 3, 1, 2), // th.addsl1
                addi(4, 0, 0),
                th_r(0x20, 4, 1, 4), // th.mveqz (rs2 == 0)
                th_r(0x21, 4, 2, 1), // th.mvnez (rs2 != 0)
                0x00000073,
            ],
            |_| {},
        );
        assert_eq!(cpu.reg(3), 11);
        assert_eq!(cpu.reg(4), 3);
    }

    #[test]
    fn test_thead_srriw() {
        let cpu = run_thead(
            &[
                0x800000B7,          // LUI x1, 0x80000
                addi(1, 1, 1),       // x1 = 0x8000_0001
                th_r(0x0A, 1, 1, 1), // th.srriw x1, x1, 1
                0x12345137,          // LUI x2, 0x12345
                addi(2, 2, 0x678),   // x2 = 0x1234_5678
                th_r(0x0A, 2, 2, 8), // th.srriw x2, x2, 8
                0x1503130B,          // the official rootfs th.srriw x6, x6, 16
                0x00000073,          // ecall
            ],
            |cpu| {
                cpu.regs[6] = 0x1234_5678;
            },
        );
        assert_eq!(cpu.reg(1), 0xFFFF_FFFF_C000_0000);
        assert_eq!(cpu.reg(2), 0x7812_3456);
        assert_eq!(cpu.reg(6), 0x5678_1234);
    }

    #[test]
    fn test_thead_extract() {
        let cpu = run_thead(
            &[
                0x123450B7,                 // LUI x1, 0x12345
                addi(1, 1, 0x6F8),          // x1 = 0x1234_56F8
                th_ext_raw(2, 2, 1, 7, 0),  // th.ext  x2, x1, 7, 0
                th_ext_raw(3, 3, 1, 7, 0),  // th.extu x3, x1, 7, 0
                th_ext_raw(2, 4, 1, 15, 8), // th.ext  x4, x1, 15, 8
                0x00000073,
            ],
            |_| {},
        );
        assert_eq!(cpu.reg(2), u64::MAX - 7); // 0xF8 sign-extended
        assert_eq!(cpu.reg(3), 0xF8);
        assert_eq!(cpu.reg(4), 0x56);
    }

    #[test]
    fn test_thead_mac() {
        let cpu = run_thead(
            &[
                addi(1, 0, 3),
                addi(2, 0, 4),
                addi(3, 0, 10),
                th_r(0x10, 3, 1, 2), // th.mula: 10 + 12
                th_r(0x11, 3, 1, 2), // th.muls: 22 - 12
                addi(4, 0, 1),
                th_r(0x12, 4, 1, 2), // th.mulaw: 1 + 12
                0x00000073,
            ],
            |_| {},
        );
        assert_eq!(cpu.reg(3), 10);
        assert_eq!(cpu.reg(4), 13);
    }

    #[test]
    fn test_thead_fmv_and_rev() {
        let cpu = run_thead(
            &[
                th_r(0x60, 1, 3, 0), // th.fmv.x.hw x1, f3
                addi(2, 0, 0x7AB),
                th_r(0x50, 3, 2, 0), // th.fmv.hw.x f3, x2
                addi(4, 0, 0),
                th_r(0x41, 5, 1, 0), // th.rev x5, x1
                0x00000073,
            ],
            |cpu| cpu.fregs[3] = 0x1234_5678_9ABC_DEF0,
        );
        assert_eq!(cpu.reg(1), 0x1234_5678);
        assert_eq!(cpu.fregs[3], 0x0000_07AB_9ABC_DEF0);
        assert_eq!(cpu.reg(5), 0x78563412_00000000);
    }

    #[test]
    fn test_thead_meminc() {
        let cpu = run_thead(
            &[
                sd(3, 1, 0),                 // SD x3, 0(x1)
                th_inc(4, 0x0F, 2, 1, 8, 0), // th.ldia x2, 8(x1)
                0x00000073,
            ],
            |cpu| {
                cpu.set_reg(1, 0x100);
                cpu.set_reg(3, 0x1122_3344_5566_7788);
            },
        );
        assert_eq!(cpu.reg(2), 0x1122_3344_5566_7788);
        assert_eq!(cpu.reg(1), 0x108);
    }

    #[test]
    fn test_thead_memidx() {
        let cpu = run_thead(
            &[
                th_idx(5, 0x0C, 3, 1, 2, 1), // th.srd x3, (x2 << 1)(x1)
                th_idx(4, 0x0C, 4, 1, 2, 1), // th.lrd x4, (x2 << 1)(x1)
                0x00000073,
            ],
            |cpu| {
                cpu.set_reg(1, 0x100);
                cpu.set_reg(2, 4);
                cpu.set_reg(3, 0xDEAD_BEEF_CAFE_1234);
            },
        );
        assert_eq!(cpu.reg(4), 0xDEAD_BEEF_CAFE_1234);
    }

    #[test]
    fn test_thead_mempair() {
        let cpu = run_thead(
            &[
                th_pair(5, 0x1F, 2, 1, 3, 1), // th.sdd x2, x3, 16(x1)
                th_pair(4, 0x1F, 2, 1, 3, 1), // th.ldd x2, x3, 16(x1)
                0x00000073,
            ],
            |cpu| {
                cpu.set_reg(1, 0x100);
                cpu.set_reg(2, 0x1111_2222_3333_4444);
                cpu.set_reg(3, 0x5555_6666_7777_8888);
            },
        );
        assert_eq!(cpu.reg(2), 0x1111_2222_3333_4444);
        assert_eq!(cpu.reg(3), 0x5555_6666_7777_8888);
    }

    #[test]
    fn test_thead_fmemidx() {
        let cpu = run_thead(
            &[
                th_idx(7, 0x08, 3, 1, 2, 2), // th.fsrw f3, (x2 << 2)(x1)
                th_idx(6, 0x08, 4, 1, 2, 2), // th.flrw f4, (x2 << 2)(x1)
                0x00000073,
            ],
            |cpu| {
                cpu.set_reg(1, 0x100);
                cpu.set_reg(2, 4);
                cpu.fregs[3] = 0xFFFF_FFFF_1122_3344;
            },
        );
        assert_eq!(cpu.fregs[4], 0xFFFF_FFFF_1122_3344);
    }

    #[test]
    fn test_thead_cmo_is_nop() {
        let cpu = run_thead(
            &[
                0x0010000B, // th.dcache.call
                addi(1, 0, 7),
                0x00000073,
            ],
            |_| {},
        );
        assert_eq!(cpu.reg(1), 7);
    }

    #[test]
    fn test_pmp_denies_s_mode_load() {
        let mut cpu = RiscvCpu::new("pmp", 0x10000, 0);
        // 4 KiB NAPOT RW region at 0x1000 for S/U.
        cpu.csr_mut().pmpaddr[0] = (0x1000 >> 2) | (4096 / 8 - 1);
        cpu.csr_mut().pmpcfg[0] = 0x1F;
        let code = [
            addi(1, 0, 0x200), // x1 = 0x200 (outside the PMP region)
            0x0000A103,        // LW x2, 0(x1) → load access fault
            0x00000073,
        ];
        for (i, insn) in code.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (0x1000 + i * 4) as u64);
        }
        cpu.set_pc(0x1000);
        cpu.set_priv_mode(csr::PRV_S);
        cpu.exec(16).unwrap();
        assert!(cpu.is_halted());
        assert_eq!(cpu.csr().mcause, 5);
        assert_eq!(cpu.csr().mtval, 0x200);
    }

    // ── JIT / interpreter parity ───────────────────────────────

    fn run_jit_parity_program(insns: &[u32], jit_enabled: bool) -> RiscvCpu {
        run_jit_parity_program_setup(insns, jit_enabled, |_| {})
    }

    fn run_jit_parity_program_setup(
        insns: &[u32],
        jit_enabled: bool,
        setup: impl FnOnce(&mut RiscvCpu),
    ) -> RiscvCpu {
        let mut cpu = RiscvCpu::new("parity", 8192, 0);
        cpu.set_jit_enabled(jit_enabled);
        // Keep the parity tests exercising compilation.
        cpu.set_jit_hot_threshold(1);
        for (i, insn) in insns.iter().enumerate() {
            cpu.load_binary(&insn.to_le_bytes(), (i * 4) as u64);
        }
        cpu.set_pc(0);
        setup(&mut cpu);
        cpu.exec(100_000).unwrap();
        cpu
    }

    fn assert_jit_parity(jit_cpu: &RiscvCpu, interp_cpu: &RiscvCpu) {
        for i in 0..32 {
            assert_eq!(jit_cpu.reg(i), interp_cpu.reg(i), "x{i} differs");
            assert_eq!(jit_cpu.fregs[i], interp_cpu.fregs[i], "f{i} differs");
        }
        assert_eq!(jit_cpu.pc(), interp_cpu.pc(), "pc differs");
        assert_eq!(
            jit_cpu.is_halted(),
            interp_cpu.is_halted(),
            "halted differs"
        );
        assert_eq!(
            jit_cpu.csr().mscratch,
            interp_cpu.csr().mscratch,
            "mscratch differs"
        );
        assert_eq!(jit_cpu.csr().mie, interp_cpu.csr().mie, "mie differs");
        assert_eq!(jit_cpu.csr().fcsr, interp_cpu.csr().fcsr, "fcsr differs");
        assert_eq!(
            jit_cpu.csr().mstatus & csr::MSTATUS_FS_MASK,
            interp_cpu.csr().mstatus & csr::MSTATUS_FS_MASK,
            "mstatus.FS differs"
        );
    }

    fn assert_jit_lowered(cpu: &RiscvCpu) {
        let jit = cpu.jit.as_ref().expect("JIT engine");
        assert_eq!(jit.fallback_count(), 0, "JIT fell back to the interpreter");
        assert!(jit.stats().0 > 0, "JIT compiled no blocks");
    }

    #[test]
    fn jit_interpreter_parity_loop_mem() {
        let insns = [
            0x1000_0113, // addi x2, x0, 0x100
            0x02A0_0193, // addi x3, x0, 42
            0x0031_2023, // sw   x3, 0(x2)
            0x0001_2203, // lw   x4, 0(x2)
            0x3E80_0093, // addi x1, x0, 1000
            0xFFF0_8093, // addi x1, x1, -1
            0xFE00_9EE3, // bne  x1, x0, -4
            0x0012_0293, // addi x5, x4, 1
            0x0000_0073, // ecall
        ];
        let jit_cpu = run_jit_parity_program(&insns, true);
        let interp_cpu = run_jit_parity_program(&insns, false);

        assert_eq!(jit_cpu.reg(1), 0);
        assert_eq!(jit_cpu.reg(2), 0x100);
        assert_eq!(jit_cpu.reg(3), 42);
        assert_eq!(jit_cpu.reg(4), 42);
        assert_eq!(jit_cpu.reg(5), 43);
        assert!(jit_cpu.is_halted());

        let (_, compiles, _) = jit_cpu.jit.as_ref().expect("JIT engine").stats();
        assert!(
            compiles > 0,
            "JIT compiled no blocks; parity test did not exercise JIT"
        );

        assert_jit_parity(&jit_cpu, &interp_cpu);
    }

    #[test]
    fn jit_interpreter_parity_jal() {
        let insns = [
            0x0080_00EF, // jal  x1, +8
            0x0010_0113, // addi x2, x0, 1 (skipped)
            0x0020_0193, // addi x3, x0, 2
            0x0000_0073, // ecall
        ];
        let jit_cpu = run_jit_parity_program(&insns, true);
        let interp_cpu = run_jit_parity_program(&insns, false);

        assert_eq!(jit_cpu.reg(1), 4);
        assert_eq!(jit_cpu.reg(2), 0);
        assert_eq!(jit_cpu.reg(3), 2);

        assert_jit_parity(&jit_cpu, &interp_cpu);
    }

    #[test]
    fn jit_interpreter_parity_csr() {
        let csrrw = (0x340u32 << 20) | (2 << 15) | (1 << 12) | (1 << 7) | 0x73;
        let insns = [
            0x0640_0113, // addi x2, x0, 100
            csrrw,       // csrrw x1, mscratch, x2
            0x0000_0073, // ecall
        ];
        let jit_cpu = run_jit_parity_program(&insns, true);
        let interp_cpu = run_jit_parity_program(&insns, false);

        assert_eq!(jit_cpu.reg(1), 0);
        assert_eq!(jit_cpu.csr().mscratch, 100);

        assert_jit_parity(&jit_cpu, &interp_cpu);
    }

    #[test]
    fn fp_double_arithmetic() {
        let mut cpu = cpu_with(&[
            fp_op(0x01, 0, 3, 1, 2), // FADD.D f3, f1, f2
            fp_op(0x09, 0, 4, 3, 2), // FMUL.D f4, f3, f2
            0x0000_0073,             // ECALL
        ]);
        cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
        cpu.set_fp64(1, 1.5);
        cpu.set_fp64(2, 2.25);
        cpu.exec(10).unwrap();

        assert_eq!(cpu.fp64(3), 3.75);
        assert_eq!(cpu.fp64(4), 8.4375);
        assert_ne!(cpu.csr().mstatus & csr::MSTATUS_FS_MASK, 0);
    }

    #[test]
    fn fp_convert_and_classify() {
        let mut cpu = cpu_with(&[
            0x02A0_0093,             // ADDI x1, x0, 42
            fp_op(0x69, 0, 2, 1, 0), // FCVT.D.W f2, x1
            fp_op(0x71, 1, 3, 2, 0), // FCLASS.D x3, f2
            0x0000_0073,             // ECALL
        ]);
        cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
        cpu.exec(10).unwrap();

        assert_eq!(cpu.fp64(2), 42.0);
        assert_eq!(cpu.reg(3), 1 << 6); // positive normal
    }

    #[test]
    fn fp_fused_multiply_add() {
        let mut cpu = cpu_with(&[
            fp_fma(0x43, 0x01, 3, 1, 2, 4), // FMADD.D f3, f1, f2, f4
            0x0000_0073,
        ]);
        cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
        cpu.set_fp64(1, 2.0);
        cpu.set_fp64(2, 3.0);
        cpu.set_fp64(4, 4.0);
        cpu.exec(10).unwrap();

        assert_eq!(cpu.fp64(3), 10.0);
    }

    #[test]
    fn bitmanip_zba_zbb() {
        let mut cpu = cpu_with(&[
            0x00A0_0093,                   // ADDI x1, x0, 10
            0x0140_0113,                   // ADDI x2, x0, 20
            bm_op(0x33, 0x10, 2, 3, 1, 2), // SH1ADD x3, x1, x2
            bm_op(0x33, 0x20, 7, 4, 1, 2), // ANDN x4, x1, x2
            bm_op(0x33, 0x05, 4, 5, 1, 2), // MIN x5, x1, x2
            bm_imm(0x13, 1, 6, 1, 0x600),  // CLZ x6, x1
            bm_imm(0x13, 5, 7, 1, 0x601),  // RORI x7, x1, 1
            0x0000_0073,                   // ECALL
        ]);
        cpu.exec(20).unwrap();

        assert_eq!(cpu.reg(3), 40);
        assert_eq!(cpu.reg(4), 10);
        assert_eq!(cpu.reg(5), 10);
        assert_eq!(cpu.reg(6), 60);
        assert_eq!(cpu.reg(7), 5);
    }

    #[test]
    fn bitmanip_word_ops() {
        let mut cpu = cpu_with(&[
            bm_op(0x3B, 0x04, 0, 3, 1, 2), // ADD.UW x3, x1, x2
            bm_imm(0x1B, 1, 4, 1, 0x600),  // CLZW x4, x1
            0x0000_0073,
        ]);
        cpu.set_reg(1, 0xFFFF_FFFF_0000_0001);
        cpu.set_reg(2, 2);
        cpu.exec(10).unwrap();

        assert_eq!(cpu.reg(3), 3);
        assert_eq!(cpu.reg(4), 31);
    }

    #[test]
    fn bitmanip_zbc_zbs() {
        let mut cpu = cpu_with(&[
            0x0030_0093,                      // ADDI x1, x0, 3
            0x0050_0113,                      // ADDI x2, x0, 5
            bm_op(0x33, 0x05, 1, 3, 1, 2),    // CLMUL x3, x1, x2
            bm_op(0x33, 0x14, 1, 4, 0, 2),    // BSET x4, x0, x2
            bm_op(0x33, 0x24, 1, 5, 4, 2),    // BCLR x5, x4, x2
            bm_op(0x33, 0x34, 1, 6, 4, 2),    // BINV x6, x4, x2
            bm_op(0x33, 0x24, 5, 7, 4, 2),    // BEXT x7, x4, x2
            bm_imm(0x13, 1, 8, 0, 0x280 | 7), // BSETI x8, x0, 7
            bm_imm(0x13, 5, 9, 8, 0x480 | 7), // BEXTI x9, x8, 7
            0x0000_0073,
        ]);
        cpu.exec(20).unwrap();

        assert_eq!(cpu.reg(3), 0xF); // 0b11 * 0b101 without carries
        assert_eq!(cpu.reg(4), 1 << 5);
        assert_eq!(cpu.reg(5), 0);
        assert_eq!(cpu.reg(6), 0); // BINV toggles the bit set by BSET
        assert_eq!(cpu.reg(7), 1);
        assert_eq!(cpu.reg(8), 1 << 7);
        assert_eq!(cpu.reg(9), 1);
    }

    #[test]
    fn thead_sync_is_a_noop() {
        let mut cpu = cpu_with(&[0x0180_000B, 0x0000_0073]);
        cpu.exec(10).unwrap();
        assert!(cpu.is_halted());
    }

    #[test]
    fn compressed_instruction_traps_without_c_extension() {
        let mut cpu = RiscvCpu::new_with_type("test", 4096, 0, RiscvCpuType::RhetSimRv64Ima);
        cpu.load_binary(&0x0001u16.to_le_bytes(), 0); // C.NOP
        cpu.set_pc(0);
        cpu.set_jit_enabled(false);
        cpu.exec(1).unwrap();

        assert_eq!(cpu.csr().mcause, 2); // illegal instruction
        assert_eq!(cpu.csr().misa & (1 << 2), 0); // C is not advertised
    }

    #[test]
    fn compressed_fp_load_store_execute() {
        let mut cpu = RiscvCpu::new_with_type("test", 4096, 0, RiscvCpuType::RhetSimRv64Advanced);
        cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
        cpu.set_fp64(8, -42.5);

        // addi x9, x0, 0x100 ; c.fsd f8, 0(x9) ; c.fld f9, 0(x9) ; ecall
        let insns: [u8; 12] = [
            0x93, 0x04, 0x00, 0x10, // addi x9, x0, 0x100
            0x80, 0xA0, // c.fsd f8, 0(x9)
            0x84, 0x20, // c.fld f9, 0(x9)
            0x73, 0x00, 0x00, 0x00, // ecall
        ];
        cpu.load_binary(&insns, 0);
        cpu.set_pc(0);
        cpu.set_jit_enabled(false);
        cpu.exec(10).unwrap();

        assert_eq!(cpu.fp64(9), -42.5);
    }

    #[test]
    fn compressed_fp_load_store_sp_execute() {
        let mut cpu = RiscvCpu::new_with_type("test", 4096, 0, RiscvCpuType::RhetSimRv64Advanced);
        cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
        cpu.set_reg(2, 0x200); // sp
        cpu.set_fp64(8, 3.25);

        // c.fsdsp f8, 0(sp) ; c.fldsp f9, 0(sp) ; ecall
        let insns: [u8; 8] = [
            0x22, 0xA0, // c.fsdsp f8, 0(sp)
            0x82, 0x24, // c.fldsp f9, 0(sp)
            0x73, 0x00, 0x00, 0x00, // ecall
        ];
        cpu.load_binary(&insns, 0);
        cpu.set_pc(0);
        cpu.set_jit_enabled(false);
        cpu.exec(10).unwrap();

        assert_eq!(cpu.fp64(9), 3.25);
    }

    // ── JIT lowering parity: F/D, bitmanip and CMO ─────────────

    fn fp_load(funct3: u32, rd: u32, rs1: u32, offset: i32) -> u32 {
        ((offset as u32) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x07
    }

    fn fp_store(funct3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
        let off = offset as u32;
        ((off >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | ((off & 0x1F) << 7) | 0x27
    }

    fn cbo(op: u32, rs1: u32) -> u32 {
        (op << 20) | (rs1 << 15) | (2 << 12) | 0x0F
    }

    #[test]
    fn jit_interpreter_parity_fp_arith() {
        let insns = [
            fp_op(0x01, 0, 3, 1, 2),    // fadd.d f3, f1, f2
            fp_op(0x05, 0, 4, 3, 2),    // fsub.d f4, f3, f2
            fp_op(0x09, 0, 5, 4, 2),    // fmul.d f5, f4, f2
            fp_op(0x0D, 0, 6, 5, 2),    // fdiv.d f6, f5, f2
            fp_op(0x0D, 0, 7, 6, 0),    // fdiv.d f7, f6, f0 (DZ)
            fp_op(0x0D, 0, 26, 0, 0),   // fdiv.d f26, f0, f0 (NV)
            fp_op(0x2D, 0, 8, 6, 0),    // fsqrt.d f8, f6
            fp_op(0x2D, 0, 28, 27, 0),  // fsqrt.d f28, f27 (negative, NV)
            fp_op(0x15, 1, 9, 1, 2),    // fmax.d f9, f1, f2
            fp_op(0x15, 0, 10, 1, 2),   // fmin.d f10, f1, f2
            fp_op(0x15, 1, 21, 21, 22), // fmax.d f21, NaN, NaN
            fp_op(0x15, 0, 25, 23, 24), // fmin.d f25, 1.0, NaN
            fp_op(0x11, 0, 11, 1, 2),   // fsgnj.d f11, f1, f2
            fp_op(0x11, 1, 12, 1, 2),   // fsgnjn.d f12, f1, f2
            fp_op(0x11, 2, 13, 1, 2),   // fsgnjx.d f13, f1, f2
            fp_op(0x51, 2, 14, 1, 2),   // feq.d x14, f1, f2
            fp_op(0x51, 1, 15, 1, 2),   // flt.d x15, f1, f2
            fp_op(0x51, 0, 16, 1, 2),   // fle.d x16, f1, f2
            fp_op(0x21, 0, 19, 18, 0),  // fcvt.d.s f19, f18
            fp_op(0x20, 0, 20, 19, 0),  // fcvt.s.d f20, f19
            0x0000_0073,                // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
            cpu.set_fp64(1, 1.5);
            cpu.set_fp64(2, 2.75);
            cpu.set_fp64(21, f64::NAN);
            cpu.set_fp64(22, f64::NAN);
            cpu.set_fp64(23, 1.0);
            cpu.set_fp64(24, f64::NAN);
            cpu.set_fp64(27, -4.0);
            cpu.set_fp32(18, -2.5);
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.fp64(3), 4.25);
        assert_eq!(jit_cpu.fp64(9), 2.75);
        assert_eq!(jit_cpu.fp64(10), 1.5);
        assert_eq!(jit_cpu.reg(14), 0);
        assert_eq!(jit_cpu.reg(15), 1);
        assert_eq!(jit_cpu.reg(16), 1);
        assert_eq!(jit_cpu.fp64(19), -2.5);
        assert_eq!(jit_cpu.fp32(20), -2.5);
        assert_eq!(jit_cpu.fp64(21).to_bits(), 0x7FF8_0000_0000_0000);
        assert_eq!(jit_cpu.fp64(25), 1.0);
        assert!(jit_cpu.fp64(7).is_infinite());
        assert!(jit_cpu.fp64(26).is_nan());
        assert!(jit_cpu.fp64(28).is_nan());
        assert_ne!(jit_cpu.csr().fcsr & (1 << 3), 0, "DZ flag missing");
        assert_ne!(jit_cpu.csr().fcsr & (1 << 4), 0, "NV flag missing");
    }

    #[test]
    fn jit_interpreter_parity_fp_convert() {
        let insns = [
            0xFF60_0093,               // addi x1, x0, -10
            fp_op(0x69, 0, 2, 1, 0),   // fcvt.d.w f2, x1
            fp_op(0x68, 0, 3, 1, 0),   // fcvt.s.w f3, x1
            fp_op(0x61, 0, 4, 2, 0),   // fcvt.w.d x4, f2
            fp_op(0x61, 0, 5, 2, 1),   // fcvt.wu.d x5, f2
            fp_op(0x61, 0, 6, 2, 2),   // fcvt.l.d x6, f2
            fp_op(0x61, 0, 7, 2, 3),   // fcvt.lu.d x7, f2
            fp_op(0x71, 0, 8, 2, 0),   // fmv.x.d x8, f2
            fp_op(0x71, 1, 9, 2, 0),   // fclass.d x9, f2
            fp_op(0x79, 0, 10, 8, 0),  // fmv.d.x f10, x8
            fp_op(0x70, 1, 11, 3, 0),  // fclass.s x11, f3
            fp_op(0x70, 0, 12, 3, 0),  // fmv.x.w x12, f3
            fp_op(0x78, 0, 13, 1, 0),  // fmv.w.x f13, x1
            fp_op(0x61, 0, 14, 21, 0), // fcvt.w.d x14, f21 (NaN)
            fp_op(0x71, 1, 15, 21, 0), // fclass.d x15, f21
            fp_op(0x61, 0, 16, 20, 0), // fcvt.w.d 3e9 (saturate)
            fp_op(0x61, 0, 17, 20, 1), // fcvt.wu.d 3e9 (saturate)
            fp_op(0x61, 0, 18, 23, 2), // fcvt.l.d 1e300 (saturate)
            fp_op(0x61, 0, 19, 23, 3), // fcvt.lu.d 1e300 (saturate)
            fp_op(0x61, 0, 24, 22, 1), // fcvt.wu.d 5e9 (saturate)
            0x0000_0073,               // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
            cpu.set_fp64(21, f64::NAN);
            cpu.set_fp64(20, 3.0e9);
            cpu.set_fp64(22, 5.0e9);
            cpu.set_fp64(23, 1.0e300);
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.fp64(2), -10.0);
        assert_eq!(jit_cpu.fp32(3), -10.0);
        assert_eq!(jit_cpu.reg(4) as i64, -10);
        assert_eq!(jit_cpu.reg(5), 0);
        assert_eq!(jit_cpu.reg(6) as i64, -10);
        assert_eq!(jit_cpu.reg(7), 0);
        assert_eq!(jit_cpu.reg(8), (-10.0f64).to_bits());
        assert_eq!(jit_cpu.reg(9), 1 << 1); // negative normal
        assert_eq!(jit_cpu.fp64(10).to_bits(), (-10.0f64).to_bits());
        assert_eq!(jit_cpu.reg(11), 1 << 1);
        assert_eq!(jit_cpu.reg(12), 0xFFFF_FFFF_C120_0000);
        assert_eq!(jit_cpu.fregs[13], 0xFFFF_FFFF_FFFF_FFF6);
        assert_eq!(jit_cpu.reg(14), i32::MAX as u64);
        assert_eq!(jit_cpu.reg(15), 1 << 9); // quiet NaN
        assert_eq!(jit_cpu.reg(16), i32::MAX as u64);
        assert_eq!(jit_cpu.reg(17), 0xFFFF_FFFF_B2D0_5E00);
        assert_eq!(jit_cpu.reg(18), i64::MAX as u64);
        assert_eq!(jit_cpu.reg(19), u64::MAX);
        assert_eq!(jit_cpu.reg(24), u64::MAX);
        assert_ne!(jit_cpu.csr().fcsr & (1 << 4), 0, "NV flag missing");
    }

    #[test]
    fn negative_load_offset() {
        // ld a5, -1970(a5); ecall
        let mut cpu = cpu_with(&[0x84E7_B783, 0x0000_0073]);
        cpu.load_binary(&0x1122_3344_5566_7788u64.to_le_bytes(), 0x100);
        cpu.set_reg(15, 0x8000_0000 + 0x100 + 1970);
        cpu.set_pc(0x8000_0000);
        cpu.set_jit_enabled(false);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(15), 0x1122_3344_5566_7788);
    }

    #[test]
    fn jit_interpreter_parity_fp_mem() {
        let insns = [
            0x1000_0093,           // addi x1, x0, 0x100
            fp_store(3, 1, 2, 0),  // fsd f2, 0(x1)
            fp_load(3, 3, 1, 0),   // fld f3, 0(x1)
            fp_store(2, 1, 5, 8),  // fsw f5, 8(x1)
            fp_load(2, 4, 1, 8),   // flw f4, 8(x1)
            fp_store(3, 1, 6, 16), // fsd f6, 16(x1)
            fp_load(3, 7, 1, 16),  // fld f7, 16(x1)
            0x0000_B203,           // ld x4, 0(x1)
            0x0080_B183,           // ld x3, 8(x1)
            0x0000_0073,           // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
            cpu.set_fp64(2, -123.456);
            cpu.set_fp32(5, 3.5);
            cpu.set_fp64(6, 1.0e300);
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.fp64(3), -123.456);
        assert_eq!(jit_cpu.fp32(4), 3.5);
        assert_eq!(jit_cpu.fp64(7), 1.0e300);
        assert_eq!(jit_cpu.reg(4), (-123.456f64).to_bits());
        assert_eq!(jit_cpu.reg(3) as u32, 3.5f32.to_bits());
    }

    #[test]
    fn jit_interpreter_parity_fp_fma() {
        let insns = [
            fp_fma(0x43, 0x01, 3, 1, 2, 4),    // fmadd.d
            fp_fma(0x47, 0x01, 5, 1, 2, 4),    // fmsub.d
            fp_fma(0x4B, 0x01, 6, 1, 2, 4),    // fnmsub.d
            fp_fma(0x4F, 0x01, 7, 1, 2, 4),    // fnmadd.d
            fp_fma(0x43, 0x00, 8, 11, 12, 14), // fmadd.s
            0x0000_0073,                       // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.csr_mut().mstatus |= csr::MSTATUS_FS_DIRTY;
            cpu.set_fp64(1, 2.0);
            cpu.set_fp64(2, 3.0);
            cpu.set_fp64(4, 4.0);
            cpu.set_fp32(11, 2.0);
            cpu.set_fp32(12, 3.0);
            cpu.set_fp32(14, 4.0);
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.fp64(3), 10.0);
        assert_eq!(jit_cpu.fp64(5), 2.0);
        assert_eq!(jit_cpu.fp64(6), -2.0);
        assert_eq!(jit_cpu.fp64(7), -10.0);
        assert_eq!(jit_cpu.fp32(8), 10.0);
    }

    #[test]
    fn jit_interpreter_parity_bitmanip() {
        let insns = [
            bm_op(0x33, 0x10, 2, 10, 1, 2), // sh1add
            bm_op(0x33, 0x10, 4, 11, 1, 2), // sh2add
            bm_op(0x33, 0x10, 6, 12, 1, 2), // sh3add
            bm_op(0x33, 0x20, 4, 13, 1, 2), // xnor
            bm_op(0x33, 0x20, 6, 14, 1, 2), // orn
            bm_op(0x33, 0x20, 7, 15, 1, 2), // andn
            bm_op(0x33, 0x05, 4, 16, 1, 2), // min
            bm_op(0x33, 0x05, 5, 17, 1, 2), // minu
            bm_op(0x33, 0x05, 6, 18, 1, 2), // max
            bm_op(0x33, 0x05, 7, 19, 1, 2), // maxu
            bm_op(0x33, 0x14, 1, 20, 1, 2), // bset
            bm_op(0x33, 0x24, 1, 21, 1, 2), // bclr
            bm_op(0x33, 0x24, 5, 22, 1, 2), // bext
            bm_op(0x33, 0x34, 1, 23, 1, 2), // binv
            bm_op(0x33, 0x30, 1, 24, 1, 2), // rol
            bm_op(0x33, 0x30, 5, 25, 1, 2), // ror
            bm_op(0x33, 0x05, 1, 26, 1, 2), // clmul
            bm_op(0x33, 0x05, 2, 27, 1, 2), // clmulr
            bm_op(0x33, 0x05, 3, 28, 1, 2), // clmulh
            bm_op(0x3B, 0x04, 0, 29, 1, 2), // add.uw
            bm_op(0x3B, 0x04, 4, 30, 1, 2), // zext.h
            bm_op(0x3B, 0x10, 2, 31, 1, 2), // sh1add.uw
            bm_op(0x3B, 0x30, 1, 5, 1, 3),  // rolw
            bm_op(0x3B, 0x30, 5, 6, 1, 3),  // rorw
            bm_imm(0x13, 1, 7, 1, 0x600),   // clz
            bm_imm(0x13, 1, 8, 1, 0x601),   // ctz
            bm_imm(0x13, 1, 9, 1, 0x602),   // cpop
            bm_imm(0x13, 1, 10, 1, 0x604),  // sext.b
            bm_imm(0x13, 1, 11, 1, 0x605),  // sext.h
            bm_imm(0x13, 5, 12, 1, 0x6B8),  // rev8
            bm_imm(0x13, 5, 13, 1, 0x287),  // orc.b
            bm_imm(0x13, 5, 14, 1, 0x603),  // rori 3
            bm_imm(0x13, 5, 15, 1, 0x485),  // bexti 5
            bm_imm(0x13, 1, 16, 1, 0x282),  // bseti 2
            bm_imm(0x13, 1, 17, 1, 0x485),  // bclri 5
            bm_imm(0x13, 1, 18, 1, 0x683),  // binvi 3
            bm_imm(0x1B, 1, 19, 4, 0x600),  // clzw
            bm_imm(0x1B, 1, 20, 4, 0x601),  // ctzw
            bm_imm(0x1B, 1, 21, 4, 0x602),  // cpopw
            bm_imm(0x1B, 5, 22, 4, 0x603),  // roriw 3
            bm_imm(0x1B, 1, 23, 4, 0x087),  // slli.uw 7
            0x0000_0073,                    // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.set_reg(1, 0x0123_4567_89AB_CDEF);
            cpu.set_reg(2, 0xF0F0_0F0F_AAAA_5555);
            cpu.set_reg(3, 37);
            cpu.set_reg(4, 1);
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        let a = 0x0123_4567_89AB_CDEFu64;
        let b = 0xF0F0_0F0F_AAAA_5555u64;
        assert_eq!(jit_cpu.reg(24), a.rotate_left((b & 63) as u32));
        assert_eq!(jit_cpu.reg(25), a.rotate_right((b & 63) as u32));
        let (lo, hi) = RiscvCpu::clmul(a, b);
        assert_eq!(jit_cpu.reg(26), lo);
        assert_eq!(jit_cpu.reg(27), (lo >> 63) | (hi << 1));
        assert_eq!(jit_cpu.reg(28), hi);
        assert_eq!(jit_cpu.reg(12), a.swap_bytes());
        assert_eq!(jit_cpu.reg(19), 31); // clzw 1
        assert_eq!(jit_cpu.reg(20), 0); // ctzw 1
        assert_eq!(jit_cpu.reg(21), 1); // cpopw 1
        assert_eq!(jit_cpu.reg(22), 0x2000_0000); // roriw 3
        assert_eq!(jit_cpu.reg(23), 0x80); // slli.uw 7
        assert_eq!(jit_cpu.reg(29), (a as u32 as u64).wrapping_add(b));
        assert_eq!(jit_cpu.reg(30), a & 0xFFFF);
        assert_eq!(
            jit_cpu.reg(31),
            (a as u32 as u64).wrapping_shl(1).wrapping_add(b)
        );
    }

    #[test]
    fn jit_interpreter_parity_div_overflow() {
        let rtype = |opcode: u32, f3: u32, rd: u32, rs1: u32, rs2: u32| {
            (0x01u32 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opcode
        };
        let insns = [
            rtype(0x33, 4, 3, 1, 2), // div   x3, x1, x2  (MIN / -1)
            rtype(0x33, 6, 4, 1, 2), // rem   x4, x1, x2
            rtype(0x3B, 4, 5, 9, 2), // divw  x5, x9, x2  (MIN32 / -1)
            rtype(0x3B, 6, 6, 9, 2), // remw  x6, x9, x2
            rtype(0x33, 4, 7, 1, 0), // div   x7, x1, x0  (divide by zero)
            rtype(0x33, 6, 8, 1, 0), // rem   x8, x1, x0
            0x0000_0073,             // ecall
        ];
        let setup = |cpu: &mut RiscvCpu| {
            cpu.set_reg(1, i64::MIN as u64);
            cpu.set_reg(2, u64::MAX); // -1
            cpu.set_reg(9, 0xFFFF_FFFF_8000_0000); // i32::MIN, zero-extended
        };
        let jit_cpu = run_jit_parity_program_setup(&insns, true, setup);
        let interp_cpu = run_jit_parity_program_setup(&insns, false, setup);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.reg(3), i64::MIN as u64);
        assert_eq!(jit_cpu.reg(4), 0);
        assert_eq!(jit_cpu.reg(5), 0xFFFF_FFFF_8000_0000);
        assert_eq!(jit_cpu.reg(6), 0);
        assert_eq!(jit_cpu.reg(7), u64::MAX);
        assert_eq!(jit_cpu.reg(8), i64::MIN as u64);
    }

    #[test]
    fn jit_interpreter_parity_minstret_write() {
        let insns = [
            (0xB02u32 << 20) | (5 << 12) | 0x73, // csrwi minstret, 0
            (0xB02u32 << 20) | (2 << 12) | (10 << 7) | 0x73, // csrr a0, minstret
            0x0000_0073,                         // ecall
        ];
        let jit_cpu = run_jit_parity_program(&insns, true);
        let interp_cpu = run_jit_parity_program(&insns, false);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);
        assert_eq!(
            jit_cpu.reg(10),
            0,
            "minstret write must suppress its own increment"
        );
        assert_eq!(interp_cpu.reg(10), 0);
    }

    #[test]
    fn jit_interpreter_parity_cbo() {
        let insns = [
            0x1000_0093, // addi x1, x0, 0x100
            0x05A0_0113, // addi x2, x0, 0x5A
            0x0020_B023, // sd x2, 0(x1)
            cbo(4, 1),   // cbo.zero x1
            0x0000_B183, // ld x3, 0(x1)
            0x0380_B203, // ld x4, 56(x1)
            cbo(1, 1),   // cbo.clean (no-op)
            cbo(2, 1),   // cbo.flush (no-op)
            cbo(0, 1),   // cbo.inval (no-op)
            0x0000_0073, // ecall
        ];
        let jit_cpu = run_jit_parity_program(&insns, true);
        let interp_cpu = run_jit_parity_program(&insns, false);
        assert_jit_lowered(&jit_cpu);
        assert_jit_parity(&jit_cpu, &interp_cpu);

        assert_eq!(jit_cpu.reg(3), 0);
        assert_eq!(jit_cpu.reg(4), 0);
    }

    #[test]
    fn test_wfi_parks_until_enabled_interrupt() {
        let mut cpu = cpu_with(&[
            0x1050_0073, // wfi
            0x0010_0093, // addi x1, x0, 1
        ]);
        cpu.exec(1).unwrap();
        assert!(cpu.is_waiting_for_interrupt());
        assert_eq!(cpu.pc(), 0x8000_0004);

        // No enabled interrupt: stay parked.
        assert!(!cpu.wake_from_wfi());
        assert!(cpu.is_waiting_for_interrupt());

        // A locally enabled timer wakes the hart even with global MIE off.
        cpu.csr_mut().mie = csr::MIP_MTIP;
        cpu.csr_mut().mip = csr::MIP_MTIP;
        assert!(cpu.wake_from_wfi());
        assert!(!cpu.is_waiting_for_interrupt());

        cpu.exec(1).unwrap();
        assert_eq!(cpu.reg(1), 1);
    }

    #[test]
    fn test_exec_stops_at_wfi_boundary() {
        let mut cpu = cpu_with(&[
            0x1050_0073, // wfi
            0x0010_0093, // addi x1, x0, 1
        ]);
        let ran = cpu.exec(10).unwrap();
        assert_eq!(ran, 1);
        assert_eq!(cpu.reg(1), 0);
        assert!(cpu.is_waiting_for_interrupt());

        // A direct exec resumes past WFI (WFI may be a NOP for such callers).
        cpu.exec(1).unwrap();
        assert_eq!(cpu.reg(1), 1);
    }

    #[test]
    fn test_idle_time_advances_time_not_instret() {
        let mut cpu = cpu_with(&[0x1050_0073]); // wfi
        cpu.exec(1).unwrap();
        let retired = cpu.insn_count();
        let before = cpu.time();
        assert_eq!(before, retired);
        assert_eq!(cpu.csr().minstret, retired);

        cpu.advance_idle_time(1_000);
        assert_eq!(cpu.time(), before + 1_000);
        assert_eq!(cpu.insn_count(), retired);
        assert_eq!(cpu.csr().minstret, retired);
    }

    #[test]
    fn test_sstc_deadline_advances_while_idle() {
        let mut cpu = cpu_with(&[0x1050_0073]); // wfi
        cpu.exec(1).unwrap();
        let deadline = cpu.time() + 500;
        cpu.csr_mut().stimecmp = deadline;
        cpu.csr_mut().sstc_active = true;
        cpu.csr_mut().mie = csr::MIP_STIP;

        assert!(!cpu.wake_from_wfi());
        cpu.advance_idle_time(500);
        assert!(cpu.wake_from_wfi());
        assert_ne!(cpu.csr().mip & csr::MIP_STIP, 0);
    }

    #[test]
    fn test_wfi_traps_when_tw_set() {
        let mut cpu = cpu_with(&[0x1050_0073]); // wfi
        cpu.csr_mut().pmpaddr[0] = pmp::PMPADDR_MASK;
        cpu.csr_mut().pmpcfg[0] = 0x1F; // NAPOT | R | W | X
        cpu.csr_mut().mtvec = 0x8000_0100;
        cpu.csr_mut().mstatus |= csr::MSTATUS_TW;
        cpu.set_priv_mode(csr::PRV_S);

        cpu.exec(1).unwrap();
        assert!(!cpu.is_waiting_for_interrupt());
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mepc, 0x8000_0000);
        assert_eq!(cpu.pc(), 0x8000_0100);
    }

    fn enable_vector(cpu: &mut RiscvCpu) {
        cpu.csr_mut().mstatus |= csr::MSTATUS_VS_INITIAL;
    }

    #[test]
    fn test_vector_vsetvli_vmv_vse8() {
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x10008093, // addi x1, x1, 0x100
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x5e03b0d7, // vmv.v.i v1, 7
            0x020080a7, // vse8.v v1, (x1)
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(5), 16); // vl = VLMAX for e8/m1 at VLEN=128
        for i in 0..16 {
            assert_eq!(cpu.phys_read(0x8000_0100 + i, 1), 7);
        }
    }

    #[test]
    fn test_vector_load_add_store() {
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x00000117, // auipc x2, 0 (pc = base + 8)
            0x2f810113, // addi x2, x2, 0x2f8 -> base + 0x300
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x02008087, // vle8.v v1, (x1)
            0x00a00193, // addi x3, x0, 10
            0x0211c157, // vadd.vx v2, v1, x3
            0x02010127, // vse8.v v2, (x2)
            0x00000073, // ecall
        ]);
        cpu.load_binary(
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            0x200,
        );
        enable_vector(&mut cpu);
        cpu.exec(20).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0300 + i, 1), i + 11);
        }
    }

    #[test]
    fn test_vector_mask_logic_and_reductions() {
        let mut cpu = vector_cpu(&[
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x5e03b0d7, // vmv.v.i v1, 7
            0x66103157, // vmsne.vi v2, v1, 0  -> all ones
            0x6613b1d7, // vmsne.vi v3, v1, 7  -> all zeros
            0x6a21a257, // vmor.mm v4, v2, v3  -> all ones
            0x4248a557, // vfirst.m a0, v4      -> 0
            0x424825d7, // vcpop.m a1, v4       -> 16
            0x4238a657, // vfirst.m a2, v3      -> -1
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(20).unwrap();
        assert_eq!(cpu.reg(5), 16);
        assert_eq!(cpu.reg(10), 0);
        assert_eq!(cpu.reg(11), 16);
        assert_eq!(cpu.reg(12), u64::MAX);
    }

    #[test]
    fn test_vector_vmul_and_vredsum() {
        // OPMVV integer multiply and reduction (used by the nncase K230 CPU
        // kernels): vmul.vv multiplies element-wise; vredsum.vs writes
        // vd[0] = vs1[0] + sum(vs2[0..vl]).
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x00000117, // auipc x2, 0
            0x2f810113, // addi x2, x2, 0x2f8 -> x2 = base + 0x300
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x5e0130d7, // vmv.v.i v1, 2
            0x5e01b157, // vmv.v.i v2, 3
            0x5e02b1d7, // vmv.v.i v3, 5
            0x961122d7, // vmul.vv v5, v1, v2
            0x0211a357, // vredsum.vs v6, v1, v3
            0x020082a7, // vse8.v v5, (x1)
            0x10008093, // addi x1, x1, 0x100 -> 0x300
            0x02008327, // vse8.v v6, (x1)
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(20).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0200 + i, 1), 6);
        }
        // vs1[0] = 5, plus 16 elements of 2.
        assert_eq!(cpu.phys_read(0x8000_0300, 1), 37);
    }

    #[test]
    fn test_vector_vid() {
        // vid.v v1 with e8/m1 stores the element index 0..15.
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x5208a0d7, // vid.v v1
            0x020080a7, // vse8.v v1, (x1)
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(10).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0200 + i, 1), i);
        }
    }

    #[test]
    fn test_vector_vmv1r() {
        // vid.v v1; vmv1r.v v2, v1; store v2 -> 0..15.
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x5208a0d7, // vid.v v1
            0x9e103157, // vmv1r.v v2, v1
            0x02008127, // vse8.v v2, (x1)
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(10).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0200 + i, 1), i);
        }
    }

    #[test]
    fn test_vector_fractional_lmul_vncvt() {
        // The libstdc++ locale widen table: e64 vid, then an mf2 vncvt to
        // e32.  vl for e32/mf2 is 2, so two 64-bit elements narrow to two
        // 32-bit elements.
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x05807757, // vsetvli a4, zero, e64, m1, ta
            0x5208acd7, // vid.v v25
            0x9f903c57, // vmv1r.v v24, v25
            0x05707057, // vsetvli zero, zero, e32, mf2, ta
            0xb3804c57, // vncvt.x.x.w v24, v24
            0x0200ec27, // vse32.v v24, (x1)
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(10).unwrap();
        for i in 0..2u64 {
            let value = cpu.phys_read(0x8000_0200 + i * 4, 4);
            assert_eq!(value, i);
        }
    }

    #[test]
    fn test_vector_segment_load_store() {
        // Load two interleaved byte fields with vlseg2e8.v, scatter the fields
        // with vse8.v, and store them back interleaved with vsseg2e8.v.
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x30008093, // addi x1, x1, 0x300
            0x00000117, // auipc x2, 0
            0x37810113, // addi x2, x2, 0x378 -> x2 = 0x380
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x22008107, // vlseg2e8.v v2, (x1)
            0x22010127, // vsseg2e8.v v2, (x2)
            0x10008093, // addi x1, x1, 0x100 -> 0x400
            0x02008127, // vse8.v v2, (x1)
            0x08008093, // addi x1, x1, 0x80 -> 0x480
            0x020081a7, // vse8.v v3, (x1)
            0x00000073, // ecall
        ]);
        let data: Vec<u8> = (1..=32).collect();
        cpu.load_binary(&data, 0x300);
        enable_vector(&mut cpu);
        cpu.exec(20).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0300 + i, 1), i + 1);
            assert_eq!(cpu.phys_read(0x8000_0380 + i, 1), i + 1);
            assert_eq!(cpu.phys_read(0x8000_0400 + i, 1), 2 * i + 1);
            assert_eq!(cpu.phys_read(0x8000_0480 + i, 1), 2 * i + 2);
        }
    }

    #[test]
    fn test_vector_vsetvl_forms() {
        let mut cpu = vector_cpu(&[
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x00800593, // addi a1, zero, 8
            0x05000613, // addi a2, zero, 0x50 (e32, m1, ta, mu)
            0x80c5f557, // vsetvl a0, a1, a2
            0xc5027357, // vsetivli t1, 4, e32, m1, ta, mu
            0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.exec(10).unwrap();
        assert_eq!(cpu.reg(5), 16);
        assert_eq!(cpu.reg(10), 4); // vsetvl: min(AVL=8, VLMAX=4)
        assert_eq!(cpu.reg(6), 4); // vsetivli uimm=4
        assert_eq!(cpu.csr().vtype, 0x50);
        assert_eq!(cpu.csr().vl, 4);
    }

    #[test]
    fn test_vector_illegal_while_vs_off() {
        let mut cpu = vector_cpu(&[
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
        ]);
        cpu.csr_mut().mtvec = 0x8000_0100;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, 0x040072d7);
        assert_eq!(cpu.csr().mepc, 0x8000_0000);
        assert_eq!(cpu.pc(), 0x8000_0100);
    }

    #[test]
    fn test_vector_requires_v_profile() {
        // A non-V profile traps even when VS is forced on.
        for raw in [
            0x040072d7, // vsetvli t0, zero, e8, m1, ta, mu
            0x023100d7, // vadd.vv v1, v2, v3
        ] {
            let mut cpu = cpu_with(&[raw]);
            enable_vector(&mut cpu);
            cpu.exec(1).unwrap();
            assert_eq!(cpu.csr().mcause, 2, "{raw:08x}");
            assert_eq!(cpu.csr().mtval, u64::from(raw), "{raw:08x}");
        }
    }

    #[test]
    fn test_vector_csr_requires_v_profile() {
        let mut cpu = cpu_with(&[
            0xc20022f3, // csrr t0, vl
        ]);
        enable_vector(&mut cpu);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, 0xc20022f3);
    }

    #[test]
    fn test_non_vector_profile_ignores_vs_writes() {
        let mut cpu = cpu_with(&[]);
        assert_eq!(cpu.csr().misa & (1 << 21), 0);
        cpu.csr_mut().write(csr::MSTATUS, csr::MSTATUS_VS_INITIAL);
        assert_eq!(cpu.csr().mstatus & csr::MSTATUS_VS_MASK, 0);
        cpu.csr_mut().write(csr::SSTATUS, csr::MSTATUS_VS_INITIAL);
        assert_eq!(cpu.csr().mstatus & csr::MSTATUS_VS_MASK, 0);
    }

    #[test]
    fn test_vector_profile_accepts_vs_writes() {
        let mut cpu = vector_cpu(&[]);
        assert_ne!(cpu.csr().misa & (1 << 21), 0);
        cpu.csr_mut().write(csr::MSTATUS, csr::MSTATUS_VS_INITIAL);
        assert_eq!(
            cpu.csr().mstatus & csr::MSTATUS_VS_MASK,
            csr::MSTATUS_VS_INITIAL
        );
    }

    #[test]
    fn test_vector_rejects_reserved_operand_classes() {
        for raw in [
            vector_alu_word(0x02, 3, 1, 2, 3), // vsub.vi (does not exist)
            vector_alu_word(0x03, 0, 1, 2, 3), // vrsub.vv (does not exist)
            vector_alu_word(0x24, 3, 1, 2, 3), // vmulhu.vi (does not exist)
            vector_alu_word(0x28, 2, 1, 2, 3), // vsrl with an OPMVV funct3
            vector_alu_word(0x17, 6, 1, 2, 3), // vmerge with an OPMVX funct3
            vector_alu_word(0x21, 3, 1, 3, 4), // vdiv.vi (does not exist)
            vector_alu_word(0x39, 2, 1, 2, 3), // reserved (vwmulsu is 0x3a)
        ] {
            expect_vector_trap(&[raw]);
        }
    }

    #[test]
    fn test_vector_selector_fields_are_checked() {
        // Reserved vs1 selector for the 0x14 group.
        expect_vector_trap(&[vector_alu_word(0x14, 2, 1, 8, 15)]);
        // vid.v must be unmasked.
        expect_vector_trap(&[vector_alu_word(0x14, 2, 0, 8, 17)]);
        // vmvNr.v requires vm=1.
        expect_vector_trap(&[vector_alu_word(0x27, 3, 0, 1, 0)]);
        // Gathers may be masked but the destination may not alias the data
        // or (for .vv) the index register.
        expect_vector_trap(&[vector_alu_word(0x0C, 0, 1, 11, 4)]);
        expect_vector_trap(&[vector_alu_word(0x0C, 0, 0, 3, 11)]);
        // Slide forms are maskable but may not write v0; the up variants
        // may not alias vd and vs2.
        expect_vector_trap(&[vector_alu_word_rd(0x0E, 3, 0, 0, 3, 2)]);
        expect_vector_trap(&[vector_alu_word(0x0E, 3, 1, 11, 2)]);
        expect_vector_trap(&[vector_alu_word(0x0E, 6, 1, 11, 1)]);
        expect_vector_trap(&[vector_alu_word_rd(0x0E, 5, 0, 0, 2, 1)]);
    }

    #[test]
    fn test_vector_traps_unknown_encoding_with_vl_zero() {
        let unknown = vector_alu_word(0x39, 2, 1, 2, 3); // reserved encoding
        let insns = [
            0xc00072d7, // vsetivli t0, 0, e8, m1, ta, mu -> vl = 0
            unknown,
        ];
        let mut cpu = vector_cpu(&insns);
        enable_vector(&mut cpu);
        cpu.exec(2).unwrap();
        assert_eq!(cpu.csr().vl, 0);
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(unknown));
    }

    #[test]
    fn test_vector_supported_encoding_with_vl_zero() {
        let vid = vector_alu_word(0x14, 2, 1, 8, 17);
        let insns = [0xc00072d7, vid]; // vsetivli with AVL=0, then vid.v
        let mut cpu = vector_cpu(&insns);
        enable_vector(&mut cpu);
        cpu.exec(2).unwrap();
        assert_ne!(cpu.csr().mcause, 2);
        assert_eq!(cpu.pc(), 0x8000_0008);
    }

    #[test]
    fn test_vector_rejects_unsupported_load_store_forms() {
        // Whole-register store with vm=0.
        expect_vector_trap(&[vector_mem_word(0x27, 6, 0, 0, 0x08, 0, 5)]);
        // Indexed segment (nf != 0) is not modelled yet.
        expect_vector_trap(&[vector_mem_word(0x07, 6, 1, 0, 2, 1, 5)]);
        // Fault-only-first store (sumop 0x10 on a store).
        expect_vector_trap(&[vector_mem_word(0x27, 6, 0, 0, 0x10, 0, 5)]);
    }

    #[test]
    fn test_vector_rejects_invalid_whole_register_forms() {
        // nf must be 0/1/3/7.
        expect_vector_trap(&[vector_mem_word(0x07, 6, 0, 1, 0x08, 2, 5)]);
        // vlm/vsm are unmasked e8 forms.
        expect_vector_trap(&[vector_mem_word(0x07, 0, 0, 0, 0x0B, 0, 5)]);
        expect_vector_trap(&[vector_mem_word(0x07, 6, 0, 1, 0x0B, 0, 5)]);
    }

    #[test]
    fn test_vector_whole_register_moves_ignore_lmul() {
        // e64/m1 is set, but vl4re32/vs4r transfer four whole registers
        // (4 * 16 bytes) regardless of SEW/LMUL.
        let load = vector_mem_word(0x07, 6, 0, 1, 0x08, 3, 1); // vl4re32.v v8, (x1)
        let store = vector_mem_word(0x27, 6, 0, 1, 0x08, 3, 2); // vs4r.v v8, (x2)
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x00000117, // auipc x2, 0
            0x2f810113, // addi x2, x2, 0x2f8 -> base + 0x300
            0x05807757, // vsetvli a4, zero, e64, m1, ta
            load, store, 0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        for i in 0..64u64 {
            cpu.phys_write(0x8000_0200 + i, 1, (i * 7 + 1) & 0xff);
        }
        cpu.exec(8).unwrap();
        for i in 0..64u64 {
            assert_eq!(
                cpu.phys_read(0x8000_0300 + i, 1),
                (i * 7 + 1) & 0xff,
                "byte {i}"
            );
        }
        // The group spans v8..v11.
        assert_eq!(cpu.vreg_read_byte(8, 0), 1);
        assert_eq!(cpu.vreg_read_byte(11, 15), ((63 * 7 + 1) & 0xff) as u8);
    }

    #[test]
    fn test_vector_mask_register_moves() {
        let load = vector_mem_word(0x07, 0, 0, 1, 0x0B, 0, 1); // vlm.v v8, (x1)
        let store = vector_mem_word(0x27, 0, 0, 1, 0x0B, 0, 2); // vsm.v v8, (x2)
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x00000117, // auipc x2, 0
            0x2f810113, // addi x2, x2, 0x2f8 -> base + 0x300
            load, store, 0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        for i in 0..16u64 {
            cpu.phys_write(0x8000_0200 + i, 1, 0xA0 + i);
        }
        cpu.exec(7).unwrap();
        for i in 0..16u64 {
            assert_eq!(cpu.phys_read(0x8000_0300 + i, 1), 0xA0 + i, "byte {i}");
        }
        assert_eq!(cpu.vreg_read_byte(8, 0), 0xA0);
        assert_eq!(cpu.vreg_read_byte(8, 15), 0xAF);
    }

    #[test]
    fn test_vector_viota() {
        let mut cpu = vector_cpu(&[vector_alu_word(0x14, 2, 1, 2, 16)]); // viota.m v11, v2
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 8;
        for i in [1u64, 3, 5] {
            cpu.vmask_set(2, i);
        }
        cpu.exec(1).unwrap();
        for (i, expect) in [0u64, 0, 1, 1, 2, 2, 3, 3].iter().enumerate() {
            assert_eq!(cpu.vreg_read_elem(11, i as u64, 1), *expect, "i={i}");
        }
    }

    #[test]
    fn test_vector_vrgather() {
        let mut cpu = vector_cpu(&[vector_alu_word(0x0C, 0, 1, 3, 4)]); // vrgather.vv v11, v3, v4
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1 (VLMAX = 16)
        cpu.csr_mut().vl = 4;
        for (i, value) in [10u64, 20, 30, 40].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 1, *value);
        }
        for (i, index) in [0u64, 2, 16, 1].iter().enumerate() {
            cpu.vreg_write_elem(4, i as u64, 1, *index);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 10);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 30);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 0);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 20);
    }

    #[test]
    fn test_vector_vslide() {
        // vslidedown.vx v11, v3, x5 with offset 2.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0F, 4, 1, 3, 5)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        cpu.regs[5] = 2;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 3);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 4);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 0);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0);

        // vslideup.vx v11, v3, x5 leaves the low elements undisturbed.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 4, 1, 3, 5)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        cpu.regs[5] = 2;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 1, *value);
        }
        for i in 0..4u64 {
            cpu.vreg_write_elem(11, i, 1, 0xFF);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 0xFF);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xFF);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 1);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 2);
    }

    /// Run an OPMVV `vv` binary op on e8/m1 with vd=v11, vs2=v3, vs1=v4.
    fn run_vector_binary(funct6: u32, lhs: [u64; 4], rhs: [u64; 4]) -> [u64; 4] {
        let mut cpu = vector_cpu(&[vector_alu_word(funct6, 2, 1, 3, 4)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        for i in 0..4u64 {
            cpu.vreg_write_elem(3, i, 1, lhs[i as usize]);
            cpu.vreg_write_elem(4, i, 1, rhs[i as usize]);
        }
        cpu.exec(1).unwrap();
        [0, 1, 2, 3].map(|i| cpu.vreg_read_elem(11, i as u64, 1))
    }

    #[test]
    fn test_vector_div_rem() {
        // Unsigned division/remainder, including division by zero.
        assert_eq!(
            run_vector_binary(0x20, [100, 7, 255, 8], [7, 0, 1, 2]),
            [14, 255, 255, 4]
        );
        assert_eq!(
            run_vector_binary(0x22, [100, 7, 255, 8], [7, 0, 1, 3]),
            [2, 7, 0, 2]
        );
        // Signed division: INT_MIN / -1 overflows to INT_MIN, division by
        // zero gives -1, and the quotient truncates toward zero.
        assert_eq!(
            run_vector_binary(0x21, [0x80, 0xFD, 7, 0xF9], [0xFF, 2, 0, 2]),
            [0x80, 0xFF, 0xFF, 0xFD]
        );
        // Signed remainder follows the dividend; INT_MIN % -1 is 0.
        assert_eq!(
            run_vector_binary(0x23, [0x80, 7, 0xF9, 0xFB], [0xFF, 0, 2, 2]),
            [0, 7, 0xFF, 0xFF]
        );
    }

    #[test]
    fn test_vector_strided_segments() {
        let load = vector_mem_word(0x07, 0, 2, 1, 5, 1, 1); // vlsseg2e8.v v8, (x1), x5
        let store = vector_mem_word(0x27, 0, 2, 1, 5, 1, 2); // vssseg2e8.v v8, (x2), x5
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            0x00000117, // auipc x2, 0
            0x2f810113, // addi x2, x2, 0x2f8 -> base + 0x300
            load, store, 0x00000073, // ecall
        ]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[5] = 4;
        for i in 0..8u64 {
            cpu.phys_write(0x8000_0200 + i, 1, 10 + i);
        }
        cpu.exec(6).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 10);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 14);
        assert_eq!(cpu.vreg_read_elem(9, 0, 1), 11);
        assert_eq!(cpu.vreg_read_elem(9, 1, 1), 15);
        assert_eq!(cpu.phys_read(0x8000_0300, 1), 10);
        assert_eq!(cpu.phys_read(0x8000_0301, 1), 11);
        assert_eq!(cpu.phys_read(0x8000_0304, 1), 14);
        assert_eq!(cpu.phys_read(0x8000_0305, 1), 15);
    }

    #[test]
    fn test_vector_indexed_load_store() {
        // vluxei8.v v11, (x1), v3 with indices 0,2,4,6.
        let mut cpu = vector_cpu(&[
            0x00000097, // auipc x1, 0
            0x20008093, // addi x1, x1, 0x200
            vector_mem_word(0x07, 0, 1, 1, 3, 0, 1),
        ]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        for i in 0..64u64 {
            cpu.phys_write(0x8000_0200 + i, 1, (i * 3 + 1) & 0xff);
        }
        for (i, index) in [0u64, 2, 4, 6].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 1, *index);
        }
        cpu.exec(3).unwrap();
        for i in 0..4u64 {
            assert_eq!(
                cpu.vreg_read_elem(8, i, 1),
                (i * 2 * 3 + 1) & 0xff,
                "index {i}"
            );
        }

        // vsuxei16.v v11, (x2), v3.
        let mut cpu = vector_cpu(&[
            0x00000117, // auipc x2, 0
            0x30010113, // addi x2, x2, 0x300
            vector_mem_word(0x27, 5, 1, 1, 3, 0, 2),
        ]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08; // e16, m1
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(8, 0, 2, 0x1111);
        cpu.vreg_write_elem(8, 1, 2, 0x2222);
        cpu.vreg_write_elem(3, 0, 2, 0);
        cpu.vreg_write_elem(3, 1, 2, 4);
        cpu.exec(3).unwrap();
        assert_eq!(cpu.phys_read(0x8000_0300, 2), 0x1111);
        assert_eq!(cpu.phys_read(0x8000_0304, 2), 0x2222);
    }

    #[test]
    fn test_vector_widening_add_sub_mul() {
        // e8 -> e16; vd=v2, vs2=v4, vs1=v6.
        let run = |raw: u32| -> [u64; 2] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 2;
            cpu.vreg_write_elem(4, 0, 1, 0x80);
            cpu.vreg_write_elem(4, 1, 1, 0xFF);
            cpu.vreg_write_elem(6, 0, 1, 1);
            cpu.vreg_write_elem(6, 1, 1, 2);
            cpu.exec(1).unwrap();
            [cpu.vreg_read_elem(2, 0, 2), cpu.vreg_read_elem(2, 1, 2)]
        };
        assert_eq!(run(0xc2432157), [0x0081, 0x0101]); // vwaddu.vv
        assert_eq!(run(0xc6432157), [0xFF81, 0x0001]); // vwadd.vv
        assert_eq!(run(0xce432157), [0xFF7F, 0xFFFD]); // vwsub.vv
        assert_eq!(run(0xee432157), [0xFF80, 0xFFFE]); // vwmul.vv
    }

    #[test]
    fn test_vector_widening_accumulate() {
        let mut cpu = vector_cpu(&[0xf6456157]); // vwmacc.vx v2, a0, v4
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[10] = 3;
        cpu.vreg_write_elem(4, 0, 1, 2);
        cpu.vreg_write_elem(4, 1, 1, 0xFF);
        cpu.vreg_write_elem(2, 0, 2, 10);
        cpu.vreg_write_elem(2, 1, 2, 0);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(2, 0, 2), 16);
        assert_eq!(cpu.vreg_read_elem(2, 1, 2), 0xFFFD);
    }

    #[test]
    fn test_vector_widening_wv_operand_order() {
        // .wv reads vs2 at 2*SEW and vs1 at SEW; the old code had them
        // reversed and treated the wv add forms as subtractions.
        let run = |funct6: u32| -> [u64; 2] {
            let raw = vector_alu_word(funct6, 2, 1, 4, 6);
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 2;
            cpu.vreg_write_elem(4, 0, 2, 0x0100);
            cpu.vreg_write_elem(4, 1, 2, 0x00FF);
            cpu.vreg_write_elem(6, 0, 1, 0x20);
            cpu.vreg_write_elem(6, 1, 1, 0x02);
            cpu.exec(1).unwrap();
            [cpu.vreg_read_elem(11, 0, 2), cpu.vreg_read_elem(11, 1, 2)]
        };
        assert_eq!(run(0x34), [0x0120, 0x0101]); // vwaddu.wv
        assert_eq!(run(0x35), [0x0120, 0x0101]); // vwadd.wv
        assert_eq!(run(0x36), [0x00E0, 0x00FD]); // vwsubu.wv
    }

    #[test]
    fn test_vector_widening_mixed_sign() {
        // vwmaccsu.vv: unsigned vs2 x signed vs1.
        let raw = vector_alu_word(0x3F, 2, 1, 4, 6);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(4, 0, 1, 0xFF);
        cpu.vreg_write_elem(6, 0, 1, 0x02);
        cpu.vreg_write_elem(11, 0, 2, 10);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 2), 520);

        // vwmaccus.vx: signed vs2 x unsigned rs1.
        let raw = vector_alu_word(0x3E, 6, 1, 4, 10);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 1;
        cpu.regs[10] = 0xFF;
        cpu.vreg_write_elem(4, 0, 1, 0xFF);
        cpu.vreg_write_elem(11, 0, 2, 300);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 2), 45);

        // vwmaccus has no .vv form.
        expect_vector_trap(&[vector_alu_word(0x3E, 2, 1, 4, 6)]);
    }

    #[test]
    fn test_vector_widening_rejects_reserved_el_en() {
        // SEW=64 widening would need a 128-bit destination element (ELEN=64).
        let raw = vector_alu_word(0x30, 2, 1, 4, 6);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.csr_mut().vl = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // EMUL = 2*LMUL must not exceed 8.
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 3; // e8, m8
        cpu.csr_mut().vl = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_reduction_traps_on_vstart() {
        let raw = vector_alu_word(0x00, 2, 1, 4, 6); // vredsum.vs
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.csr_mut().vstart = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_zext_and_sext() {
        // e16 destination, e8 source: vzext.vf2 v1, v2.
        let mut cpu = vector_cpu(&[0x4a2320d7]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08; // e16, m1
        cpu.csr_mut().vl = 4;
        for (i, value) in [0x7Fu64, 0x80, 0xFF, 0x01].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(1, 0, 2), 0x007F);
        assert_eq!(cpu.vreg_read_elem(1, 1, 2), 0x0080);
        assert_eq!(cpu.vreg_read_elem(1, 2, 2), 0x00FF);

        // vsext.vf2 v3, v4.
        let mut cpu = vector_cpu(&[0x4a43a1d7]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08;
        cpu.csr_mut().vl = 4;
        for (i, value) in [0x7Fu64, 0x80, 0xFF, 0x01].iter().enumerate() {
            cpu.vreg_write_elem(4, i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(3, 0, 2), 0x007F);
        assert_eq!(cpu.vreg_read_elem(3, 1, 2), 0xFF80);
        assert_eq!(cpu.vreg_read_elem(3, 2, 2), 0xFFFF);
    }

    #[test]
    fn test_vector_rejects_invalid_vzext_forms() {
        // Reserved selector (vs1=1).
        expect_vector_trap(&[vector_alu_word(0x12, 2, 1, 2, 1)]);
        // vzext.vf2 with e8 has a 4-bit source element; reserved.
        let mut cpu = vector_cpu(&[0x4a2320d7]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, 0x4a2320d7);
    }

    #[test]
    fn test_vector_supported_loads_still_execute() {
        // vle32.v v0, (x1) with vl=0 touches no memory and must not trap.
        let mut cpu = vector_cpu(&[vector_mem_word(0x07, 6, 0, 0, 0, 0, 1)]);
        enable_vector(&mut cpu);
        cpu.exec(1).unwrap();
        assert_ne!(cpu.csr().mcause, 2);
    }

    // ── Vector floating-point ────────────────────────────────

    fn enable_fp_vector(cpu: &mut RiscvCpu) {
        cpu.csr_mut().mstatus |= csr::MSTATUS_VS_INITIAL | csr::MSTATUS_FS_INITIAL;
    }

    /// Fresh e32/m1 CPU with one vector FP instruction and FS enabled.
    fn fp32_cpu(raw: u32) -> RiscvCpu {
        let mut cpu = vector_cpu(&[raw]);
        enable_fp_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x10; // e32, m1 -> VLMAX 4
        cpu.csr_mut().vl = 4;
        cpu
    }

    fn write_f32_vec(cpu: &mut RiscvCpu, reg: u8, values: &[f32]) {
        for (i, value) in values.iter().enumerate() {
            cpu.vreg_write_elem(reg, i as u64, 4, u64::from(value.to_bits()));
        }
    }

    fn read_f32_vec(cpu: &RiscvCpu, reg: u8, lanes: u64) -> Vec<f32> {
        (0..lanes)
            .map(|i| f32::from_bits(cpu.vreg_read_elem(reg, i, 4) as u32))
            .collect()
    }

    #[test]
    fn test_vector_fp_requires_mstatus_fs() {
        let raw = vector_alu_word(0x00, 1, 1, 2, 3); // vfadd.vv
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu); // VS on, FS still Off
        cpu.csr_mut().vtype = 0x10;
        cpu.csr_mut().vl = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_fp_arithmetic() {
        let run = |raw: u32| -> Vec<f32> {
            let mut cpu = fp32_cpu(raw);
            write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
            write_f32_vec(&mut cpu, 3, &[4.0, 3.0, 2.0, 1.0]);
            cpu.exec(1).unwrap();
            read_f32_vec(&cpu, 11, 4)
        };
        assert_eq!(run(vector_alu_word(0x00, 1, 1, 2, 3)), vec![5.0; 4]); // vfadd.vv
        assert_eq!(
            run(vector_alu_word(0x02, 1, 1, 2, 3)),
            vec![-3.0, -1.0, 1.0, 3.0]
        ); // vfsub.vv
        assert_eq!(
            run(vector_alu_word(0x24, 1, 1, 2, 3)),
            vec![4.0, 6.0, 6.0, 4.0]
        ); // vfmul.vv
        assert_eq!(
            run(vector_alu_word(0x20, 1, 1, 2, 3)),
            vec![0.25, 2.0 / 3.0, 1.5, 4.0]
        ); // vfdiv.vv

        // .vf forms: vfrsub uses scalar - vs2, vfrdiv uses scalar / vs2.
        let mut cpu = fp32_cpu(vector_alu_word(0x27, 5, 1, 2, 1));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
        cpu.set_fp32(1, 10.0);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![9.0, 8.0, 7.0, 6.0]);

        let mut cpu = fp32_cpu(vector_alu_word(0x21, 5, 1, 2, 1));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 4.0, 5.0]);
        cpu.set_fp32(1, 20.0);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![20.0, 10.0, 5.0, 4.0]);
    }

    #[test]
    fn test_vector_fp_64bit_arithmetic() {
        let raw = vector_alu_word(0x24, 1, 1, 2, 3); // vfmul.vv e64
        let mut cpu = vector_cpu(&[raw]);
        enable_fp_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1 -> VLMAX 2
        cpu.csr_mut().vl = 2;
        for (i, value) in [1.5f64, -2.5].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 8, value.to_bits());
        }
        for (i, value) in [2.0f64, 4.0].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 8, value.to_bits());
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 3.0f64.to_bits());
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), (-10.0f64).to_bits());
    }

    #[test]
    fn test_vector_fp_minmax_nan_and_zero() {
        let canonical = u64::from(fp::CANONICAL_F32);
        let qnan = 0x7FC0_0000u32;
        let snan = 0x7F80_0001u32;
        let run = |raw: u32| -> (Vec<u32>, u32) {
            let mut cpu = fp32_cpu(raw);
            for (i, value) in [qnan, snan, (-0.0f32).to_bits(), 1.0f32.to_bits()]
                .iter()
                .enumerate()
            {
                cpu.vreg_write_elem(2, i as u64, 4, u64::from(*value));
            }
            for (i, value) in [2.0f32.to_bits(), 2.0f32.to_bits(), 0, qnan]
                .iter()
                .enumerate()
            {
                cpu.vreg_write_elem(3, i as u64, 4, u64::from(*value));
            }
            cpu.exec(1).unwrap();
            let lanes = (0..4)
                .map(|i| cpu.vreg_read_elem(11, i, 4) as u32)
                .collect();
            (lanes, cpu.csr().fcsr & fp::FFLAG_NV)
        };
        let (min, flags) = run(vector_alu_word(0x04, 1, 1, 2, 3)); // vfmin.vv
        assert_eq!(min[0], 2.0f32.to_bits());
        assert_eq!(min[1], 2.0f32.to_bits());
        assert_eq!(min[2], (-0.0f32).to_bits());
        assert_eq!(min[3], 1.0f32.to_bits());
        assert_eq!(flags, fp::FFLAG_NV);

        let (max, flags) = run(vector_alu_word(0x06, 1, 1, 2, 3)); // vfmax.vv
        assert_eq!(max[0], 2.0f32.to_bits());
        assert_eq!(max[1], 2.0f32.to_bits());
        assert_eq!(max[2], 0);
        assert_eq!(max[3], 1.0f32.to_bits());
        assert_eq!(flags, fp::FFLAG_NV);

        // Two NaNs produce the canonical NaN.
        let mut cpu = fp32_cpu(vector_alu_word(0x04, 1, 1, 2, 3));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 4, u64::from(qnan));
        cpu.vreg_write_elem(3, 0, 4, u64::from(qnan));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), canonical);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, 0);
    }

    #[test]
    fn test_vector_fp_sgnj() {
        let run = |funct6: u32| -> Vec<u32> {
            let mut cpu = fp32_cpu(vector_alu_word(funct6, 1, 1, 2, 3));
            write_f32_vec(&mut cpu, 2, &[-2.0, 2.0, -0.0, 3.0]);
            write_f32_vec(&mut cpu, 3, &[1.0, -1.0, 1.0, -1.0]);
            cpu.exec(1).unwrap();
            (0..4)
                .map(|i| cpu.vreg_read_elem(11, i, 4) as u32)
                .collect()
        };
        assert_eq!(
            run(0x08),
            [
                2.0f32.to_bits(),
                (-2.0f32).to_bits(),
                0,
                (-3.0f32).to_bits()
            ]
        ); // vfsgnj: sign from vs1
        assert_eq!(
            run(0x09),
            [
                (-2.0f32).to_bits(),
                2.0f32.to_bits(),
                (-0.0f32).to_bits(),
                3.0f32.to_bits()
            ]
        ); // vfsgnjn
        assert_eq!(
            run(0x0A),
            [
                (-2.0f32).to_bits(),
                (-2.0f32).to_bits(),
                (-0.0f32).to_bits(),
                (-3.0f32).to_bits()
            ]
        ); // vfsgnjx
    }

    #[test]
    fn test_vector_fp_sqrt_and_class() {
        // vfsqrt.v: sqrt(-1) yields the canonical NaN and raises NV.
        let mut cpu = fp32_cpu(vector_alu_word(0x13, 1, 1, 2, 0));
        write_f32_vec(&mut cpu, 2, &[4.0, -1.0, 0.0, -0.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from(2.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from(fp::CANONICAL_F32));
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), 0);
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), u64::from((-0.0f32).to_bits()));
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, fp::FFLAG_NV);

        // vfclass.v over each encoding class.
        let raw = vector_alu_word(0x13, 1, 1, 2, 16);
        let mut cpu = vector_cpu(&[raw]);
        enable_fp_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x11; // e32, m2 -> VLMAX 8
        cpu.csr_mut().vl = 8;
        let values: [u32; 8] = [
            0,
            0x8000_0000, // +0, -0
            0x7F80_0000,
            0xFF80_0000, // +inf, -inf
            0x7F80_0001,
            0x7FC0_0000, // sNaN, qNaN
            0x0000_0001,
            0x3F80_0000, // positive subnormal, 1.0
        ];
        for (i, value) in values.iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 4, u64::from(*value));
        }
        cpu.exec(1).unwrap();
        let expected = [
            1 << 4,
            1 << 3,
            1 << 7,
            1 << 0,
            1 << 8,
            1 << 9,
            1 << 5,
            1 << 6,
        ];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(cpu.vreg_read_elem(11, i as u64, 4), *want, "lane {i}");
        }
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, 0);
    }

    #[test]
    fn test_vector_fp_compares() {
        let run = |raw: u32| -> (Vec<bool>, u32) {
            let mut cpu = fp32_cpu(raw);
            write_f32_vec(&mut cpu, 2, &[2.0, f32::NAN, -0.0, 3.0]);
            cpu.set_fp32(1, 2.0);
            cpu.exec(1).unwrap();
            let bits = (0..4).map(|i| cpu.vreg_mask_bit(11, i)).collect();
            (bits, cpu.csr().fcsr & fp::FFLAG_NV)
        };
        let (eq, flags) = run(vector_alu_word(0x18, 5, 1, 2, 1));
        assert_eq!(eq, [true, false, false, false]);
        assert_eq!(flags, 0); // quiet NaN does not raise on vmfeq
        let (ne, flags) = run(vector_alu_word(0x1C, 5, 1, 2, 1));
        assert_eq!(ne, [false, true, true, true]);
        assert_eq!(flags, 0);
        let (le, flags) = run(vector_alu_word(0x19, 5, 1, 2, 1));
        assert_eq!(le, [true, false, true, false]);
        assert_eq!(flags, fp::FFLAG_NV);
        let (lt, flags) = run(vector_alu_word(0x1B, 5, 1, 2, 1));
        assert_eq!(lt, [false, false, true, false]);
        assert_eq!(flags, fp::FFLAG_NV);
        let (gt, flags) = run(vector_alu_word(0x1D, 5, 1, 2, 1));
        assert_eq!(gt, [false, false, false, true]);
        assert_eq!(flags, fp::FFLAG_NV);
        let (ge, flags) = run(vector_alu_word(0x1F, 5, 1, 2, 1));
        assert_eq!(ge, [true, false, false, true]);
        assert_eq!(flags, fp::FFLAG_NV);

        // A signaling NaN raises invalid even for vmfeq.
        let mut cpu = fp32_cpu(vector_alu_word(0x18, 5, 1, 2, 1));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 4, u64::from(0x7F80_0001u32));
        cpu.set_fp32(1, 2.0);
        cpu.exec(1).unwrap();
        assert!(!cpu.vreg_mask_bit(11, 0));
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, fp::FFLAG_NV);
    }

    #[test]
    fn test_vector_fp_moves_merge_and_slides() {
        // vfmv.f.s a1, v2: element 0 is NaN-boxed into the integer register.
        let mut cpu = fp32_cpu(vector_alu_word(0x10, 1, 1, 2, 0));
        cpu.csr_mut().vl = 1;
        write_f32_vec(&mut cpu, 2, &[1.5]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.reg(11), 0xFFFF_FFFF_3FC0_0000);

        // vfmv.s.f v11, f1 writes element 0 only.
        let mut cpu = fp32_cpu(vector_alu_word(0x10, 5, 1, 0, 1));
        cpu.vreg_write_elem(11, 1, 4, 0xDEAD);
        cpu.set_fp32(1, 2.5);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from(2.5f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 0xDEAD);

        // vfmv.v.f broadcasts, vfmerge picks by v0.
        let mut cpu = fp32_cpu(vector_alu_word(0x17, 5, 1, 0, 1));
        cpu.set_fp32(1, 2.5);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![2.5; 4]);

        let mut cpu = fp32_cpu(vector_alu_word(0x17, 5, 0, 2, 1));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
        cpu.set_fp32(1, 9.0);
        cpu.vmask_set(0, 0);
        cpu.vmask_set(0, 2);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![9.0, 2.0, 9.0, 4.0]);

        // vfslide1up/down with the scalar entering at the boundary.
        let mut cpu = fp32_cpu(vector_alu_word(0x0E, 5, 1, 2, 1));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
        cpu.set_fp32(1, 9.0);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![9.0, 1.0, 2.0, 3.0]);

        let mut cpu = fp32_cpu(vector_alu_word(0x0F, 5, 1, 2, 1));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
        cpu.set_fp32(1, 9.0);
        cpu.exec(1).unwrap();
        assert_eq!(read_f32_vec(&cpu, 11, 4), vec![2.0, 3.0, 4.0, 9.0]);
    }

    #[test]
    fn test_vector_fp_fma_operand_order() {
        // vd=5, vs2=2, scalar=3 distinguishes the madd (vd*vs1+vs2) and
        // macc (vs1*vs2+vd) families and the four sign combinations.
        let expected: [(u32, f32); 8] = [
            (0x28, 17.0),  // vfmadd:   5*3 + 2
            (0x29, -17.0), // vfnmadd: -(5*3) - 2
            (0x2A, 13.0),  // vfmsub:   5*3 - 2
            (0x2B, -13.0), // vfnmsub: -(5*3) + 2
            (0x2C, 11.0),  // vfmacc:   3*2 + 5
            (0x2D, -11.0), // vfnmacc: -(3*2) - 5
            (0x2E, 1.0),   // vfmsac:   3*2 - 5
            (0x2F, -1.0),  // vfnmsac: -(3*2) + 5
        ];
        for (funct6, want) in expected {
            let mut cpu = fp32_cpu(vector_alu_word(funct6, 5, 1, 2, 1));
            cpu.csr_mut().vl = 1;
            cpu.vreg_write_elem(11, 0, 4, u64::from(5.0f32.to_bits()));
            cpu.vreg_write_elem(2, 0, 4, u64::from(2.0f32.to_bits()));
            cpu.set_fp32(1, 3.0);
            cpu.exec(1).unwrap();
            assert_eq!(
                cpu.vreg_read_elem(11, 0, 4),
                u64::from(want.to_bits()),
                "funct6=0x{funct6:02x}"
            );
        }
    }

    #[test]
    fn test_vector_fp_reductions() {
        let run = |raw: u32, masked: bool| -> f32 {
            let mut cpu = fp32_cpu(raw);
            write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
            cpu.vreg_write_elem(3, 0, 4, u64::from(10.0f32.to_bits()));
            write_f32_vec(&mut cpu, 11, &[0.0; 4]);
            if masked {
                cpu.vmask_set(0, 0);
                cpu.vmask_set(0, 2);
            }
            cpu.exec(1).unwrap();
            f32::from_bits(cpu.vreg_read_elem(11, 0, 4) as u32)
        };
        assert_eq!(run(vector_alu_word(0x01, 1, 1, 2, 3), false), 20.0); // vfredusum
        assert_eq!(run(vector_alu_word(0x03, 1, 1, 2, 3), false), 20.0); // vfredosum
        assert_eq!(run(vector_alu_word(0x05, 1, 1, 2, 3), false), 1.0); // vfredmin
        assert_eq!(run(vector_alu_word(0x07, 1, 1, 2, 3), false), 10.0); // vfredmax
        assert_eq!(run(vector_alu_word(0x01, 1, 0, 2, 3), true), 14.0); // masked sum

        // vl=0 leaves vd[0] untouched.
        let raw = vector_alu_word(0x01, 1, 1, 2, 3);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vl = 0;
        cpu.vreg_write_elem(11, 0, 4, 0xDEAD_BEEF);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0xDEAD_BEEF);

        // An all-masked sum canonicalizes a NaN accumulator.
        let raw = vector_alu_word(0x01, 1, 0, 2, 3);
        let mut cpu = fp32_cpu(raw);
        cpu.vreg_write_elem(3, 0, 4, u64::from(0x7FC0_0000u32));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from(fp::CANONICAL_F32));

        // Reductions cannot be restarted from a non-zero vstart.
        let raw = vector_alu_word(0x01, 1, 1, 2, 3);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vstart = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_fp_reserved_encodings_trap() {
        // vfrec7.vf/vfrsqrt7 are deferred until the reciprocal tables land.
        expect_vector_trap(&[vector_alu_word(0x13, 1, 1, 2, 5)]);
        expect_vector_trap(&[vector_alu_word(0x13, 1, 1, 2, 4)]);
        // Unknown funct6 in the FP operand class.
        expect_vector_trap(&[vector_alu_word(0x14, 1, 1, 2, 0)]);
        // vfmv.f.s and vfmv.s.f are fixed unmasked forms.
        expect_vector_trap(&[vector_alu_word(0x10, 1, 0, 2, 0)]);
        expect_vector_trap(&[vector_alu_word(0x17, 5, 1, 2, 1)]);

        // FP16 is outside the profile: a legal vfadd encoding still traps
        // at SEW=16 (and at SEW=8) once FS is on.
        for vtype in [0u64, 0x08] {
            let raw = vector_alu_word(0x00, 1, 1, 2, 3);
            let mut cpu = fp32_cpu(raw);
            cpu.csr_mut().vtype = vtype;
            cpu.csr_mut().vl = 0;
            cpu.exec(1).unwrap();
            assert_eq!(cpu.csr().mcause, 2, "vtype={vtype}");
            assert_eq!(cpu.csr().mtval, u64::from(raw));
        }
    }

    // ── Vector FP conversions and widening ───────────────────

    fn write_f64_vec(cpu: &mut RiscvCpu, reg: u8, values: &[f64]) {
        for (i, value) in values.iter().enumerate() {
            cpu.vreg_write_elem(reg, i as u64, 8, value.to_bits());
        }
    }

    fn read_f64_vec(cpu: &RiscvCpu, reg: u8, lanes: u64) -> Vec<f64> {
        (0..lanes)
            .map(|i| f64::from_bits(cpu.vreg_read_elem(reg, i, 8)))
            .collect()
    }

    #[test]
    fn test_vector_fp_convert_same_width() {
        // vfcvt.x.f.v (selector 1) with RNE and saturation.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 1));
        cpu.csr_mut().vl = 4;
        write_f32_vec(&mut cpu, 2, &[2.5, -2.5, f32::NAN, 3.0e9]);
        cpu.exec(1).unwrap();
        let expect = [
            (2i64) as u64,
            u64::from((-2i32) as u32),
            i32::MAX as u64,
            i32::MAX as u64,
        ];
        for (i, want) in expect.iter().enumerate() {
            assert_eq!(cpu.vreg_read_elem(11, i as u64, 4), *want, "lane {i}");
        }
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, fp::FFLAG_NV);

        // vfcvt.xu.f.v: a negative fraction that rounds to -0 is inexact,
        // not invalid; -1.5 rounds to -2 and saturates.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 0));
        cpu.csr_mut().vl = 3;
        write_f32_vec(&mut cpu, 2, &[-0.5, -1.5, 4.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 0);
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), 4);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NX, fp::FFLAG_NX);

        // vfcvt.rtz.x.f.v truncates toward zero.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 7));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[2.9, -2.9]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from((-2i32) as u32));

        // vfcvt.f.x.v / vfcvt.f.xu.v.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 3));
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 4, (-3i64) as u64);
        cpu.vreg_write_elem(2, 1, 4, 7);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from((-3.0f32).to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from(7.0f32.to_bits()));

        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 2));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 4, u64::from(u32::MAX));
        cpu.exec(1).unwrap();
        assert_eq!(
            cpu.vreg_read_elem(11, 0, 4),
            u64::from(4_294_967_296.0f32.to_bits())
        );
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NX, fp::FFLAG_NX);

        // 64-bit conversions: i64 max -> f64 is imprecise by one.
        let mut cpu = vector_cpu(&[vector_alu_word(0x12, 1, 1, 2, 3)]);
        enable_fp_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, i64::MAX as u64);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 2f64.powi(63).to_bits());
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NX, fp::FFLAG_NX);
    }

    #[test]
    fn test_vector_fp_widening_conversions() {
        // vfwcvt.f.f.v: f32 -> f64, canonical NaNs and sNaN invalid.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 12));
        cpu.csr_mut().vl = 4;
        write_f32_vec(
            &mut cpu,
            2,
            &[1.5, -2.25, f32::NAN, f32::from_bits(0x7F80_0001)],
        );
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 1.5f64.to_bits());
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), (-2.25f64).to_bits());
        assert_eq!(cpu.vreg_read_elem(11, 2, 8), fp::CANONICAL_F64);
        assert_eq!(cpu.vreg_read_elem(11, 3, 8), fp::CANONICAL_F64);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, fp::FFLAG_NV);

        // vfwcvt.f.x.v: i32 -> f64.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 11));
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 4, (-3i64) as u64);
        cpu.vreg_write_elem(2, 1, 4, 7);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), (-3.0f64).to_bits());
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), 7.0f64.to_bits());

        // vfwcvt.x.f.v: f32 -> i64 with RNE, and the .rtz variant.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 9));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[2.5, -2.5]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), (-2i64) as u64);

        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 15));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[2.9, -2.9]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), (-2i64) as u64);

        // vfncvt.f.f.v honors the dynamic rounding mode; .rod ignores it.
        let inexact = 0x3FF0_0000_3000_0000u64; // 1 + 3*2^-24
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 20));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, inexact);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3F80_0002);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NX, fp::FFLAG_NX);

        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 20));
        cpu.csr_mut().vl = 1;
        cpu.csr_mut().fcsr = 1 << 5; // frm = RTZ
        cpu.vreg_write_elem(2, 0, 8, inexact);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3F80_0001);

        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 21));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, inexact);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3F80_0001);

        // vfncvt.x.f.v: f64 -> i32; vfncvt.f.x.v: i64 -> f32.
        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 17));
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 8, 2.5f64.to_bits());
        cpu.vreg_write_elem(2, 1, 8, (-2.5f64).to_bits());
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from((-2i32) as u32));

        let mut cpu = fp32_cpu(vector_alu_word(0x12, 1, 1, 2, 19));
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, 16_777_217);
        cpu.exec(1).unwrap();
        assert_eq!(
            cpu.vreg_read_elem(11, 0, 4),
            u64::from(16_777_216.0f32.to_bits())
        );
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NX, fp::FFLAG_NX);
    }

    #[test]
    fn test_vector_fp_widening_arithmetic() {
        // vfwadd.vv: f32 + f32 from vs2/vs1, f64 in vd.
        let mut cpu = fp32_cpu(vector_alu_word(0x30, 1, 1, 2, 3));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0]);
        write_f32_vec(&mut cpu, 3, &[3.0, 4.0]);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![4.0, 6.0]);

        // vfwadd.vf: the scalar is a widened f32.
        let mut cpu = fp32_cpu(vector_alu_word(0x30, 5, 1, 2, 1));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0]);
        cpu.set_fp32(1, 0.5);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![1.5, 2.5]);

        // vfwadd.wv: vs2 is already f64, vs1 is widened.
        let mut cpu = fp32_cpu(vector_alu_word(0x34, 1, 1, 2, 5));
        cpu.csr_mut().vl = 2;
        write_f64_vec(&mut cpu, 2, &[1.5, 2.5]);
        write_f32_vec(&mut cpu, 5, &[0.25, 0.5]);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![1.75, 3.0]);

        // vfwsub.vv and vfwmul.vv.
        let mut cpu = fp32_cpu(vector_alu_word(0x32, 1, 1, 2, 3));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0]);
        write_f32_vec(&mut cpu, 3, &[3.0, 4.0]);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![-2.0, -2.0]);

        let mut cpu = fp32_cpu(vector_alu_word(0x38, 1, 1, 2, 3));
        cpu.csr_mut().vl = 2;
        write_f32_vec(&mut cpu, 2, &[1.5, -2.0]);
        write_f32_vec(&mut cpu, 3, &[2.0, 4.0]);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![3.0, -8.0]);

        // vfwmacc.vv: vd = vs1*vs2 + vd, with the product exact in f64.
        let mut cpu = fp32_cpu(vector_alu_word(0x3C, 1, 1, 2, 3));
        cpu.csr_mut().vl = 2;
        write_f64_vec(&mut cpu, 11, &[5.0, -1.0]);
        write_f32_vec(&mut cpu, 2, &[2.0, 2.0]);
        write_f32_vec(&mut cpu, 3, &[3.0, 3.0]);
        cpu.exec(1).unwrap();
        assert_eq!(read_f64_vec(&cpu, 11, 2), vec![11.0, 5.0]);

        // vfwmsac.vv / vfwnmsac.vv sign forms.
        let mut cpu = fp32_cpu(vector_alu_word(0x3E, 1, 1, 2, 3));
        cpu.csr_mut().vl = 1;
        write_f64_vec(&mut cpu, 11, &[5.0]);
        write_f32_vec(&mut cpu, 2, &[2.0]);
        write_f32_vec(&mut cpu, 3, &[3.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 1.0f64.to_bits());

        let mut cpu = fp32_cpu(vector_alu_word(0x3F, 1, 1, 2, 3));
        cpu.csr_mut().vl = 1;
        write_f64_vec(&mut cpu, 11, &[5.0]);
        write_f32_vec(&mut cpu, 2, &[2.0]);
        write_f32_vec(&mut cpu, 3, &[3.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), (-1.0f64).to_bits());

        // vfwredusum: acc is vs1[0] at 64 bits, lanes widened from f32.
        let mut cpu = fp32_cpu(vector_alu_word(0x31, 1, 1, 2, 3));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
        cpu.vreg_write_elem(3, 0, 8, 10.0f64.to_bits());
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 20.0f64.to_bits());
    }

    #[test]
    fn test_vector_fp_reciprocal_estimates() {
        // vfrec7.v with 1.0, 2.0, -2.0 and +0.
        let mut cpu = fp32_cpu(vector_alu_word(0x13, 1, 1, 2, 4));
        write_f32_vec(&mut cpu, 2, &[1.0, 2.0, -2.0, 0.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3F7F_0000);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 0x3EFF_0000);
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), 0xBEFF_0000);
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), 0x7F80_0000);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_DZ, fp::FFLAG_DZ);

        // vfrsqrt7.v with 1.0, 4.0, -1.0 and +0.
        let mut cpu = fp32_cpu(vector_alu_word(0x13, 1, 1, 2, 5));
        write_f32_vec(&mut cpu, 2, &[1.0, 4.0, -1.0, 0.0]);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3F7F_0000);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 0x3EFF_0000);
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), u64::from(fp::CANONICAL_F32));
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), 0x7F80_0000);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_NV, fp::FFLAG_NV);
        assert_eq!(cpu.csr().fcsr & fp::FFLAG_DZ, fp::FFLAG_DZ);

        // e64 vfrec7.
        let mut cpu = vector_cpu(&[vector_alu_word(0x13, 1, 1, 2, 4)]);
        enable_fp_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18;
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, 1.0f64.to_bits());
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 0x3FEF_E000_0000_0000);
    }

    #[test]
    fn test_vector_fp_conversion_reserved_forms() {
        // Selectors 4/5 are not conversions and selector 13 is bf16.
        expect_vector_trap(&[vector_alu_word(0x12, 1, 1, 2, 4)]);
        expect_vector_trap(&[vector_alu_word(0x12, 1, 1, 2, 5)]);
        expect_vector_trap(&[vector_alu_word(0x12, 1, 1, 2, 13)]);
        expect_vector_trap(&[vector_alu_word(0x12, 1, 1, 2, 24)]);

        // Widening/narrowing needs SEW=32: e16 and e64 are reserved.
        for vtype in [0x08u64, 0x18] {
            let raw = vector_alu_word(0x12, 1, 1, 2, 12);
            let mut cpu = fp32_cpu(raw);
            cpu.csr_mut().vtype = vtype;
            cpu.exec(1).unwrap();
            assert_eq!(cpu.csr().mcause, 2, "vtype={vtype}");
            assert_eq!(cpu.csr().mtval, u64::from(raw));
        }

        // EMUL must stay <= 8: e32/m8 widening would need EMUL=16.
        let raw = vector_alu_word(0x12, 1, 1, 2, 12);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vtype = 0x13; // e32, m8
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Widening arithmetic is likewise reserved at SEW=64.
        let raw = vector_alu_word(0x30, 1, 1, 2, 3);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // The wide reductions cannot restart from vstart != 0.
        let raw = vector_alu_word(0x31, 1, 1, 2, 3);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vstart = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    // ── Fixed-point averaging, scaling and narrowing ─────────

    #[test]
    fn test_vector_fixed_point_averaging() {
        let run = |raw: u32, vxrm: u64, a: [u64; 2], b: [u64; 2]| -> [u64; 2] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 2;
            cpu.csr_mut().vcsr = vxrm << 1;
            for (i, (left, right)) in a.iter().zip(b.iter()).enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *left);
                cpu.vreg_write_elem(3, i as u64, 1, *right);
            }
            cpu.regs[1] = b[0];
            cpu.exec(1).unwrap();
            [cpu.vreg_read_elem(11, 0, 1), cpu.vreg_read_elem(11, 1, 1)]
        };
        // vaaddu.vv: 0xFF + 0 and 0x01 + 0.
        let vaaddu = vector_alu_word(0x08, 2, 1, 2, 3);
        assert_eq!(run(vaaddu, 0, [0xFF, 1], [0, 0]), [0x80, 1]); // RNU
        assert_eq!(run(vaaddu, 1, [0xFF, 1], [0, 0]), [0x80, 0]); // RNE
        assert_eq!(run(vaaddu, 2, [0xFF, 1], [0, 0]), [0x7F, 0]); // RDN
        assert_eq!(run(vaaddu, 3, [0xFF, 1], [0, 0]), [0x7F, 1]); // ROD
                                                                  // .vx form reads the scalar at SEW width.
        assert_eq!(
            run(vector_alu_word(0x08, 6, 1, 2, 1), 0, [0xFF, 0xFF], [0, 0]),
            [0x80, 0x80]
        );

        // vaadd.vv: -1 + 0 and 1 + 0.
        let vaadd = vector_alu_word(0x09, 2, 1, 2, 3);
        assert_eq!(run(vaadd, 0, [0xFF, 1], [0, 0]), [0, 1]);
        assert_eq!(run(vaadd, 1, [0xFF, 1], [0, 0]), [0, 0]);
        assert_eq!(run(vaadd, 2, [0xFF, 1], [0, 0]), [0xFF, 0]);
        assert_eq!(run(vaadd, 3, [0xFF, 1], [0, 0]), [0xFF, 1]);

        // vasubu.vv: 0 - 1 and 1 - 0.
        let vasubu = vector_alu_word(0x0A, 2, 1, 2, 3);
        assert_eq!(run(vasubu, 0, [0, 1], [1, 0]), [0, 1]);
        assert_eq!(run(vasubu, 1, [0, 1], [1, 0]), [0, 0]);
        assert_eq!(run(vasubu, 2, [0, 1], [1, 0]), [0xFF, 0]);
        assert_eq!(run(vasubu, 3, [0, 1], [1, 0]), [0xFF, 1]);

        // vasub.vv: -128 - 0 averages to -64 under every mode.
        let vasub = vector_alu_word(0x0B, 2, 1, 2, 3);
        assert_eq!(run(vasub, 0, [0x80, 1], [0, 0]), [0xC0, 1]);
        assert_eq!(run(vasub, 1, [0x80, 1], [0, 0]), [0xC0, 0]);
        assert_eq!(run(vasub, 2, [0x80, 1], [0, 0]), [0xC0, 0]);
        assert_eq!(run(vasub, 3, [0x80, 1], [0, 0]), [0xC0, 1]);
    }

    #[test]
    fn test_vector_fixed_point_scaling_shifts() {
        let run = |raw: u32, vxrm: u64, values: [u64; 2], scalar_shift: u64| -> [u64; 2] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 2;
            cpu.csr_mut().vcsr = vxrm << 1;
            for (i, value) in values.iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
                cpu.vreg_write_elem(3, i as u64, 1, scalar_shift);
            }
            cpu.regs[1] = scalar_shift;
            cpu.exec(1).unwrap();
            [cpu.vreg_read_elem(11, 0, 1), cpu.vreg_read_elem(11, 1, 1)]
        };
        let vssrl_vx = vector_alu_word(0x2A, 4, 1, 2, 1);
        assert_eq!(run(vssrl_vx, 0, [3, 0xFB], 1), [2, 126]); // RNU
        assert_eq!(run(vssrl_vx, 1, [3, 0xFB], 1), [2, 126]); // RNE
        assert_eq!(run(vssrl_vx, 2, [3, 0xFB], 1), [1, 125]); // RDN
        assert_eq!(run(vssrl_vx, 3, [3, 0xFB], 1), [1, 125]); // ROD
                                                              // The shift is masked to log2(SEW): 9 acts as 1.
        assert_eq!(run(vssrl_vx, 0, [3, 0xFB], 9), [2, 126]);

        let vssra_vx = vector_alu_word(0x2B, 4, 1, 2, 1);
        assert_eq!(run(vssra_vx, 0, [3, 0xFB], 1), [2, 0xFE]); // RNU
        assert_eq!(run(vssra_vx, 1, [3, 0xFB], 1), [2, 0xFE]); // RNE
        assert_eq!(run(vssra_vx, 2, [3, 0xFB], 1), [1, 0xFD]); // RDN
        assert_eq!(run(vssra_vx, 3, [3, 0xFB], 1), [1, 0xFD]); // ROD

        // vv reads the shift from vs1; vi uses the zero-extended 5-bit field.
        let vssrl_vv = vector_alu_word(0x2A, 0, 1, 2, 3);
        assert_eq!(run(vssrl_vv, 0, [3, 0xFB], 1), [2, 126]);
        let vssrl_vi = vector_alu_word(0x2A, 3, 1, 2, 31);
        assert_eq!(run(vssrl_vi, 0, [0xFF, 0xFF], 0), [2, 2]); // shift 31 & 7
        assert_eq!(run(vssrl_vi, 2, [0xFF, 0xFF], 0), [1, 1]);
    }

    #[test]
    fn test_vector_narrowing_shifts() {
        let run = |raw: u32, values: [u64; 2]| -> [u64; 2] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8 destination
            cpu.csr_mut().vl = 2;
            for (i, value) in values.iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 2, *value);
            }
            cpu.exec(1).unwrap();
            [cpu.vreg_read_elem(11, 0, 1), cpu.vreg_read_elem(11, 1, 1)]
        };
        // vnsrl/vnsra.vi shift 15: the logical/arithmetic difference only
        // shows once the shift exceeds the destination width.
        let vnsrl_vi = vector_alu_word(0x2C, 3, 1, 2, 15);
        assert_eq!(run(vnsrl_vi, [0x8000, 0x1234]), [1, 0]);
        let vnsra_vi = vector_alu_word(0x2D, 3, 1, 2, 15);
        assert_eq!(run(vnsra_vi, [0x8000, 0x1234]), [0xFF, 0]);

        // .vv and .vx shift sources.
        let mut cpu = vector_cpu(&[vector_alu_word(0x2C, 0, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 2, 0x8000);
        cpu.vreg_write_elem(2, 1, 2, 0x1234);
        cpu.vreg_write_elem(3, 0, 1, 15);
        cpu.vreg_write_elem(3, 1, 1, 15);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 1);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0);

        let mut cpu = vector_cpu(&[vector_alu_word(0x2D, 4, 1, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 15;
        cpu.vreg_write_elem(2, 0, 2, 0x8000);
        cpu.vreg_write_elem(2, 1, 2, 0x1234);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 0xFF);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0);

        // vncvt.x.x.w is vnsrl.wx with vs1=0 (shift 0) at SEW=32.
        let mut cpu = vector_cpu(&[vector_alu_word(0x2C, 4, 1, 2, 0)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x10; // e32
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 8, 0xFFFF_FFFF_0000_0007);
        cpu.vreg_write_elem(2, 1, 8, 0x0000_0001_0000_0002);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 7);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 2);
    }

    #[test]
    fn test_vector_narrowing_clip() {
        let run = |raw: u32, vxrm: u64, values: [u64; 2]| -> ([u64; 2], bool) {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8 destination
            cpu.csr_mut().vl = 2;
            cpu.csr_mut().vcsr = vxrm << 1;
            for (i, value) in values.iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 2, *value);
            }
            cpu.exec(1).unwrap();
            (
                [cpu.vreg_read_elem(11, 0, 1), cpu.vreg_read_elem(11, 1, 1)],
                cpu.csr().vcsr & 1 != 0,
            )
        };
        // vnclip.vi shift 0 saturates both directions and sets VXSAT.
        let vnclip_vi0 = vector_alu_word(0x2F, 3, 1, 2, 0);
        let (result, sat) = run(vnclip_vi0, 0, [0x1234, 0xEDCC]);
        assert_eq!(result, [0x7F, 0x80]);
        assert!(sat);
        let (result, sat) = run(vnclip_vi0, 0, [0x0010, 0x00F0]);
        assert_eq!(result, [0x10, 0x7F]);
        assert!(sat);

        // vnclip.vi shift 1: 255 rounds to 128 under RNU/RNE and saturates;
        // RDN/ROD stay at 127 without setting VXSAT.
        let vnclip_vi1 = vector_alu_word(0x2F, 3, 1, 2, 1);
        for (vxrm, expect, expect_sat) in [
            (0, [0x7F, 0x01], true),
            (1, [0x7F, 0x00], true),
            (2, [0x7F, 0x00], false),
            (3, [0x7F, 0x01], false),
        ] {
            let (result, sat) = run(vnclip_vi1, vxrm, [0x00FF, 0x0001]);
            assert_eq!(result, expect, "vxrm={vxrm}");
            assert_eq!(sat, expect_sat, "vxrm={vxrm}");
        }

        // vnclipu.vi shift 1: 511 rounds to 256 under RNU and saturates.
        let vnclipu_vi1 = vector_alu_word(0x2E, 3, 1, 2, 1);
        for (vxrm, want) in [(0, [0xFF, 0x01]), (2, [0xFF, 0x01])] {
            let (result, _) = run(vnclipu_vi1, vxrm, [0x01FF, 0x0002]);
            assert_eq!(result, want, "vxrm={vxrm}");
        }
        let (_, sat) = run(vnclipu_vi1, 0, [0x01FF, 0x0002]);
        assert!(sat);
        let (_, sat) = run(vnclipu_vi1, 2, [0x01FF, 0x0002]);
        assert!(!sat);
        let (result, sat) = run(vnclipu_vi1, 0, [0x1234, 0x0000]);
        assert_eq!(result, [0xFF, 0]);
        assert!(sat);
    }

    #[test]
    fn test_vector_narrowing_reserved_forms() {
        // SEW=64 would read 128-bit sources; ELEN=64 forbids it.
        let raw = vector_alu_word(0x2C, 3, 1, 2, 0);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e32/m8 would need EMUL=16 for the narrow source group.
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x13; // e32, m8
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    // ── Widening mixed multiply, high multiply and slide-one ──

    #[test]
    fn test_vector_vwmulsu() {
        // vwmulsu.vv: signed vs2 x unsigned vs1, widened to 2*SEW.
        let mut cpu = vector_cpu(&[vector_alu_word(0x3A, 2, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 1, 0xFF); // -1
        cpu.vreg_write_elem(2, 1, 1, 0x80); // -128
        cpu.vreg_write_elem(3, 0, 1, 0xFF); // 255
        cpu.vreg_write_elem(3, 1, 1, 0x02);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 2), 0xFF01); // -255
        assert_eq!(cpu.vreg_read_elem(11, 1, 2), 0xFF00); // -256

        // .vx: the scalar is unsigned at SEW width.
        let mut cpu = vector_cpu(&[vector_alu_word(0x3A, 6, 1, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0xFF;
        cpu.vreg_write_elem(2, 0, 1, 0xFF);
        cpu.vreg_write_elem(2, 1, 1, 0x80);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 2), 0xFF01);
        assert_eq!(cpu.vreg_read_elem(11, 1, 2), 0x8080); // -32640
    }

    #[test]
    fn test_vector_high_multiply() {
        let run = |raw: u32| -> [u64; 3] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 3;
            for (i, value) in [0xFFu64, 0x80, 0x12].iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
            }
            for (i, value) in [0xFFu64, 0x80, 0x34].iter().enumerate() {
                cpu.vreg_write_elem(3, i as u64, 1, *value);
            }
            cpu.exec(1).unwrap();
            [0, 1, 2].map(|i| cpu.vreg_read_elem(11, i, 1))
        };
        assert_eq!(run(vector_alu_word(0x24, 2, 1, 2, 3)), [0xFE, 0x40, 0x03]); // vmulhu
        assert_eq!(run(vector_alu_word(0x27, 2, 1, 2, 3)), [0x00, 0x40, 0x03]); // vmulh
        assert_eq!(run(vector_alu_word(0x26, 2, 1, 2, 3)), [0xFF, 0xC0, 0x03]); // vmulhsu

        // .vx forms with rs1 = 0xFF.
        let run_vx = |raw: u32| -> [u64; 3] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0;
            cpu.csr_mut().vl = 3;
            cpu.regs[1] = 0xFF;
            for (i, value) in [0xFFu64, 0x80, 0x12].iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
            }
            cpu.exec(1).unwrap();
            [0, 1, 2].map(|i| cpu.vreg_read_elem(11, i, 1))
        };
        assert_eq!(
            run_vx(vector_alu_word(0x24, 6, 1, 2, 1)),
            [0xFE, 0x7F, 0x11]
        );
        assert_eq!(
            run_vx(vector_alu_word(0x27, 6, 1, 2, 1)),
            [0x00, 0x00, 0xFF]
        );
        assert_eq!(
            run_vx(vector_alu_word(0x26, 6, 1, 2, 1)),
            [0xFF, 0x80, 0x11]
        );

        // SEW=64 uses a 128-bit intermediate product.
        let run64 = |raw: u32, a: u64, b: u64| -> u64 {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0x18; // e64, m1
            cpu.csr_mut().vl = 1;
            cpu.vreg_write_elem(2, 0, 8, a);
            cpu.vreg_write_elem(3, 0, 8, b);
            cpu.exec(1).unwrap();
            cpu.vreg_read_elem(11, 0, 8)
        };
        assert_eq!(
            run64(
                vector_alu_word(0x27, 2, 1, 2, 3),
                i64::MIN as u64,
                i64::MIN as u64
            ),
            1u64 << 62
        );
        assert_eq!(
            run64(vector_alu_word(0x24, 2, 1, 2, 3), u64::MAX, u64::MAX),
            u64::MAX - 1
        );
        assert_eq!(
            run64(vector_alu_word(0x26, 2, 1, 2, 3), u64::MAX, 2),
            u64::MAX
        );
    }

    #[test]
    fn test_vector_integer_slide_one() {
        let run = |raw: u32| -> [u64; 4] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 4;
            cpu.regs[1] = 9;
            for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
            }
            cpu.exec(1).unwrap();
            [0, 1, 2, 3].map(|i| cpu.vreg_read_elem(11, i, 1))
        };
        assert_eq!(
            run(vector_alu_word(0x0E, 6, 1, 2, 1)),
            [9, 1, 2, 3] // vslide1up.vx
        );
        assert_eq!(
            run(vector_alu_word(0x0F, 6, 1, 2, 1)),
            [2, 3, 4, 9] // vslide1down.vx
        );

        // The scalar is truncated to SEW (0x1FF -> 0xFF for e8), and e32
        // uses the low 32 bits.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0F, 6, 1, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        cpu.regs[1] = 0x1FF;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xFF);

        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 6, 1, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x10; // e32, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x1_0000_0007;
        cpu.vreg_write_elem(2, 0, 4, 10);
        cpu.vreg_write_elem(2, 1, 4, 20);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 7);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 10);
    }

    // ── Vector memory group addressing (K4.4 tail) ───────────

    #[test]
    fn test_vector_whole_register_alignment_and_vstart() {
        // vl2re32.v v8, (x1): nf=1 -> two 16-byte registers.
        let mut cpu = vector_cpu(&[vector_mem_word(0x07, 6, 0, 1, 0x08, 1, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e32
        cpu.regs[1] = 0x8000_0200;
        for i in 0..32u64 {
            cpu.phys_write(0x8000_0200 + i, 1, 0xA0 + i);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_byte(8, 0), 0xA0);
        assert_eq!(cpu.vreg_read_byte(9, 15), 0xBF);

        // vstart counts EEW elements, not bytes: skip the first 4 bytes.
        let mut cpu = vector_cpu(&[vector_mem_word(0x07, 6, 0, 1, 0x08, 1, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vstart = 1;
        cpu.regs[1] = 0x8000_0200;
        for i in 0..32u64 {
            cpu.phys_write(0x8000_0200 + i, 1, 0xA0 + i);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_byte(8, 0), 0);
        assert_eq!(cpu.vreg_read_byte(8, 4), 0xA4);

        // An unaligned vd for a two-register group traps.
        let raw = vector_mem_word_vd(0x07, 6, 0, 1, 0x08, 1, 1, 9);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // vd=24 with NREG=8 ends exactly at v31.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 0, 1, 0x08, 7, 1, 24)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.phys_write(0x8000_0200, 1, 0x5A);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_byte(24, 0), 0x5A);
    }

    #[test]
    fn test_vector_mixed_width_load_store() {
        // e8 vtype + vle32.v v4: data EMUL=4, vd must be 4-aligned.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 6, 0, 1, 0, 0, 1, 4)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        cpu.regs[1] = 0x8000_0200;
        for i in 0..4u64 {
            cpu.phys_write(0x8000_0200 + i * 4, 4, 0x1122_3300 + i);
        }
        cpu.exec(1).unwrap();
        for i in 0..4u64 {
            assert_eq!(cpu.vreg_read_elem(4, i, 4), 0x1122_3300 + i);
        }

        // vd=5 is unaligned for EMUL=4.
        let raw = vector_mem_word_vd(0x07, 6, 0, 1, 0, 0, 1, 5);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e8/m1 + vlseg2e32.v v8: EMUL=4, fields at v8 and v12.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 6, 0, 1, 0, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        for i in 0..2u64 {
            for f in 0..2u64 {
                cpu.phys_write(0x8000_0200 + i * 8 + f * 4, 4, 0x100 + i * 2 + f);
            }
        }
        cpu.exec(1).unwrap();
        for i in 0..2u64 {
            assert_eq!(cpu.vreg_read_elem(8, i, 4), 0x100 + i * 2);
            assert_eq!(cpu.vreg_read_elem(12, i, 4), 0x101 + i * 2);
        }

        // e8/m2 + vlseg2e32: EMUL=8, fields=2 -> span 16 > 8.
        let raw = vector_mem_word_vd(0x07, 6, 0, 1, 0, 1, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e8/m8 + vle64: EMUL=64 exceeds the 8-register cap.
        let raw = vector_mem_word_vd(0x07, 7, 0, 1, 0, 0, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x03; // e8, m8
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e64/mf2 + vle8: EMUL=1/16 is below the architectural minimum.
        let raw = vector_mem_word_vd(0x07, 0, 0, 1, 0, 0, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x1F; // e64, mf2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_fractional_lmul_segment_fields() {
        // e32/mf2 + vlseg2e8: EMUL=1/8 but each field still occupies one
        // whole register (vd and vd+1), not the same register.
        let mut cpu = vector_cpu(&[vector_mem_word(0x07, 0, 0, 1, 0, 1, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x17; // e32, mf2
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        for (i, value) in [0x11u64, 0x21, 0x12, 0x22].iter().enumerate() {
            cpu.phys_write(0x8000_0200 + i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 0x11);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 0x12);
        assert_eq!(cpu.vreg_read_elem(9, 0, 1), 0x21);
        assert_eq!(cpu.vreg_read_elem(9, 1, 1), 0x22);
    }

    #[test]
    fn test_vector_indexed_width_and_emul() {
        // e16 data with 8-bit indices.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 3, 0, 1, 11)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08; // e16, m1
        cpu.csr_mut().vl = 4;
        cpu.regs[1] = 0x8000_0200;
        for i in 0..4u64 {
            cpu.vreg_write_elem(3, i, 1, i * 2);
            cpu.phys_write(0x8000_0200 + i * 2, 2, 0x5000 + i);
        }
        cpu.exec(1).unwrap();
        for i in 0..4u64 {
            assert_eq!(cpu.vreg_read_elem(11, i, 2), 0x5000 + i);
        }

        // e8 data with 32-bit indices: index EMUL=4, vs2 must be aligned.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 6, 1, 1, 4, 0, 1, 11)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        cpu.regs[1] = 0x8000_0200;
        for i in 0..4u64 {
            cpu.vreg_write_elem(4, i, 4, i);
            cpu.phys_write(0x8000_0200 + i, 1, 0x60 + i);
        }
        cpu.exec(1).unwrap();
        for i in 0..4u64 {
            assert_eq!(cpu.vreg_read_elem(11, i, 1), 0x60 + i);
        }

        // e64 data with 32-bit indices.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 6, 1, 1, 4, 0, 1, 11)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(4, 0, 4, 0);
        cpu.vreg_write_elem(4, 1, 4, 8);
        cpu.phys_write(0x8000_0200, 8, 0x1122_3344_5566_7788);
        cpu.phys_write(0x8000_0208, 8, 0x99AA_BBCC_DDEE_FF00);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 0x1122_3344_5566_7788);
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), 0x99AA_BBCC_DDEE_FF00);

        // Index EMUL > 8: e8/m2 + vluxei64.
        let raw = vector_mem_word_vd(0x07, 7, 1, 1, 4, 0, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Index EMUL < 1/8: e64/mf2 + vluxei8.
        let raw = vector_mem_word_vd(0x07, 0, 1, 1, 8, 0, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x1F; // e64, mf2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Misaligned index group: e8/m1 + vluxei32 requires vs2 % 4 == 0.
        let raw = vector_mem_word_vd(0x07, 6, 1, 1, 3, 0, 1, 11);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Misaligned data group: e8/m2 + vluxei8 with vd=9.
        let raw = vector_mem_word_vd(0x07, 0, 1, 1, 4, 0, 1, 9);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Single-field overlap when the index EEW is narrower than SEW.
        let raw = vector_mem_word_vd(0x07, 0, 1, 1, 11, 0, 1, 11);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08; // e16
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_indexed_segments() {
        // vluxseg2ei8.v v8, (x1), v3: 8-bit indices, two 8-bit data fields.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 3, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(3, 0, 1, 0);
        cpu.vreg_write_elem(3, 1, 1, 4);
        for (addr, value) in [(0u64, 0x11u64), (1, 0x21), (4, 0x12), (5, 0x22)] {
            cpu.phys_write(0x8000_0200 + addr, 1, value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 0x11);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 0x12);
        assert_eq!(cpu.vreg_read_elem(9, 0, 1), 0x21);
        assert_eq!(cpu.vreg_read_elem(9, 1, 1), 0x22);

        // vsuxseg2ei8.v v8, (x1), v3.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x27, 0, 1, 1, 3, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(3, 0, 1, 0);
        cpu.vreg_write_elem(3, 1, 1, 4);
        cpu.vreg_write_elem(8, 0, 1, 0x33);
        cpu.vreg_write_elem(8, 1, 1, 0x44);
        cpu.vreg_write_elem(9, 0, 1, 0x55);
        cpu.vreg_write_elem(9, 1, 1, 0x66);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.phys_read(0x8000_0200, 1), 0x33);
        assert_eq!(cpu.phys_read(0x8000_0201, 1), 0x55);
        assert_eq!(cpu.phys_read(0x8000_0204, 1), 0x44);
        assert_eq!(cpu.phys_read(0x8000_0205, 1), 0x66);

        // e16 data with 8-bit indices: data width comes from vtype SEW.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 3, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x08; // e16, m1
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(3, 0, 1, 0);
        cpu.vreg_write_elem(3, 1, 1, 4);
        for (addr, value) in [(0u64, 0x1111u64), (2, 0x2222), (4, 0x3333), (6, 0x4444)] {
            cpu.phys_write(0x8000_0200 + addr, 2, value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 2), 0x1111);
        assert_eq!(cpu.vreg_read_elem(8, 1, 2), 0x3333);
        assert_eq!(cpu.vreg_read_elem(9, 0, 2), 0x2222);
        assert_eq!(cpu.vreg_read_elem(9, 1, 2), 0x4444);

        // e8/m2: field step is LMUL, so fields live at v8 and v10.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 4, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(4, 0, 1, 0);
        cpu.vreg_write_elem(4, 1, 1, 4);
        for (addr, value) in [(0u64, 0x11u64), (1, 0x21), (4, 0x12), (5, 0x22)] {
            cpu.phys_write(0x8000_0200 + addr, 1, value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 0x11);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 0x12);
        assert_eq!(cpu.vreg_read_elem(10, 0, 1), 0x21);
        assert_eq!(cpu.vreg_read_elem(10, 1, 1), 0x22);

        // e32/mf2: fractional data group but one whole register per field.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 4, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x17; // e32, mf2
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(4, 0, 1, 0);
        cpu.vreg_write_elem(4, 1, 1, 8);
        for (addr, value) in [(0u64, 0xA0u64), (4, 0xA1), (8, 0xA2), (12, 0xA3)] {
            cpu.phys_write(0x8000_0200 + addr, 4, value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 4), 0xA0);
        assert_eq!(cpu.vreg_read_elem(8, 1, 4), 0xA2);
        assert_eq!(cpu.vreg_read_elem(9, 0, 4), 0xA1);
        assert_eq!(cpu.vreg_read_elem(9, 1, 4), 0xA3);

        // Masked load: only lane 0 is active.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 0, 3, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(3, 0, 1, 0);
        cpu.vreg_write_elem(3, 1, 1, 4);
        cpu.phys_write(0x8000_0200, 1, 0x77);
        cpu.phys_write(0x8000_0201, 1, 0x78);
        cpu.vreg_write_elem(8, 0, 1, 0xEE);
        cpu.vreg_write_elem(8, 1, 1, 0xEE);
        cpu.vreg_write_elem(9, 0, 1, 0xEE);
        cpu.vreg_write_elem(9, 1, 1, 0xEE);
        cpu.vmask_set(0, 0);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 0x77);
        assert_eq!(cpu.vreg_read_elem(9, 0, 1), 0x78);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(9, 1, 1), 0xEE);

        // vstart restarts at element 1.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 1, 1, 3, 1, 1, 8)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 2;
        cpu.csr_mut().vstart = 1;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(3, 0, 1, 0);
        cpu.vreg_write_elem(3, 1, 1, 4);
        cpu.phys_write(0x8000_0200, 1, 0x91);
        cpu.phys_write(0x8000_0204, 1, 0x92);
        cpu.phys_write(0x8000_0205, 1, 0x93);
        cpu.vreg_write_elem(8, 0, 1, 0xEE);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(8, 1, 1), 0x92);
        assert_eq!(cpu.vreg_read_elem(9, 1, 1), 0x93);
    }

    #[test]
    fn test_vector_indexed_segment_checks() {
        // Multi-field load with destination/index overlap: vd=vs2=v8, m2.
        let raw = vector_mem_word_vd(0x07, 0, 1, 1, 8, 1, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e8/m4 with three fields needs 12 registers, over the cap of 8.
        let raw = vector_mem_word_vd(0x07, 0, 1, 1, 4, 2, 1, 8);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x02; // e8, m4
        cpu.csr_mut().vl = 0;
        cpu.regs[1] = 0x8000_0200;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // A masked indexed store may use v0 as its data source.
        let mut cpu = vector_cpu(&[vector_mem_word_vd(0x27, 0, 1, 0, 4, 1, 1, 0)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 1;
        cpu.regs[1] = 0x8000_0200;
        cpu.vreg_write_elem(4, 0, 1, 0);
        cpu.vreg_write_elem(0, 0, 1, 0x01); // mask bit 0 set and field 0 data
        cpu.vreg_write_elem(1, 0, 1, 0x22);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.phys_read(0x8000_0200, 1), 0x01);
        assert_eq!(cpu.phys_read(0x8000_0201, 1), 0x22);
    }

    #[test]
    fn test_vector_masked_gather() {
        let setup = |raw: u32| -> RiscvCpu {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 4;
            for (i, value) in [10u64, 20, 30, 40].iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
                cpu.vreg_write_elem(11, i as u64, 1, 0xEE);
            }
            for (i, value) in [3u64, 0, 1, 2].iter().enumerate() {
                cpu.vreg_write_elem(3, i as u64, 1, *value);
            }
            cpu.vmask_set(0, 0);
            cpu.vmask_set(0, 2);
            cpu
        };
        // vrgather.vv: active lanes 0 and 2 are permuted, others untouched.
        let mut cpu = setup(vector_alu_word(0x0C, 0, 0, 2, 3));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 40);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 20);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // vrgather.vx with scalar index 2.
        let mut cpu = setup(vector_alu_word(0x0C, 4, 0, 2, 1));
        cpu.regs[1] = 2;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 30);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 30);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // vrgather.vi with immediate index 1.
        let mut cpu = setup(vector_alu_word(0x0C, 3, 0, 2, 1));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 20);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 20);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
    }

    #[test]
    fn test_vector_vrgatherei16() {
        // e8/m1: index EMUL=2, so vs1 must be even.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 0, 1, 2, 4)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        for (i, value) in [10u64, 20, 30, 40].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
        }
        for (i, value) in [3u16, 1, 16, 0].iter().enumerate() {
            cpu.vreg_write_elem(4, i as u64, 2, u64::from(*value));
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 40);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 20);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 0); // index >= VLMAX
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 10);

        // e32/m1: index EMUL=1/2; the 16-bit indices are packed in v3.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 0, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x10; // e32, m1
        cpu.csr_mut().vl = 4;
        for (i, value) in [0x1111_1111u64, 0x2222_2222, 0x3333_3333, 0x4444_4444]
            .iter()
            .enumerate()
        {
            cpu.vreg_write_elem(2, i as u64, 4, *value);
        }
        for (i, value) in [2u16, 0, 4, 1].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 2, u64::from(*value));
        }
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), 0x3333_3333);
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), 0x1111_1111);
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), 0);
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), 0x2222_2222);

        // e64/m1: index EMUL=1/4; VLMAX=2.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 0, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.csr_mut().vl = 2;
        cpu.vreg_write_elem(2, 0, 8, 0xAAAA_AAAA_AAAA_AAAA);
        cpu.vreg_write_elem(2, 1, 8, 0xBBBB_BBBB_BBBB_BBBB);
        cpu.vreg_write_elem(3, 0, 2, 1);
        cpu.vreg_write_elem(3, 1, 2, 0);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 0xBBBB_BBBB_BBBB_BBBB);
        assert_eq!(cpu.vreg_read_elem(11, 1, 8), 0xAAAA_AAAA_AAAA_AAAA);

        // e8/m2: data group EMUL=2, index EMUL=4; vd must be even and the
        // index group must be 4-aligned.
        let mut cpu = vector_cpu(&[vector_alu_word_rd(0x0E, 0, 0, 12, 2, 4)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 4;
        for (i, value) in [50u64, 60, 70, 80].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
            cpu.vreg_write_elem(12, i as u64, 1, 0xEE);
        }
        for (i, value) in [1u16, 2, 3, 0].iter().enumerate() {
            cpu.vreg_write_elem(4, i as u64, 2, u64::from(*value));
        }
        cpu.vmask_set(0, 1);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(12, 0, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(12, 1, 1), 70);
        assert_eq!(cpu.vreg_read_elem(12, 2, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(12, 3, 1), 0xEE);

        // e64/mf2: index EMUL=1/8 is the fractional minimum and remains legal.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 0, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x1F; // e64, mf2
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, 0x1234_5678_9ABC_DEF0);
        cpu.vreg_write_elem(3, 0, 2, 0);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 0x1234_5678_9ABC_DEF0);
    }

    #[test]
    fn test_vector_vrgatherei16_checks() {
        // Index EMUL > 8: e8/m8 gives 16.
        let raw = vector_alu_word_rd(0x0E, 0, 1, 8, 2, 4);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x03; // e8, m8
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Misaligned index group: e8/m1 index EMUL=2 with vs1=3.
        let raw = vector_alu_word(0x0E, 0, 1, 2, 3);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Misaligned destination: e8/m2 with vd=11.
        let raw = vector_alu_word_rd(0x0E, 0, 1, 11, 2, 4);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01;
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // rd == vs2.
        let raw = vector_alu_word(0x0E, 0, 1, 11, 4);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Destination/index group overlap: vd=v11, index group v10-v11.
        let raw = vector_alu_word(0x0E, 0, 1, 2, 10);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // Masked form may not write v0.
        let raw = vector_alu_word_rd(0x0E, 0, 0, 0, 2, 4);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_masked_slides() {
        let setup = |raw: u32| -> RiscvCpu {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0; // e8, m1
            cpu.csr_mut().vl = 4;
            for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
                cpu.vreg_write_elem(2, i as u64, 1, *value);
                cpu.vreg_write_elem(11, i as u64, 1, 0xEE);
            }
            cpu.vmask_set(0, 0);
            cpu.vmask_set(0, 2);
            cpu
        };
        // vslide1up.vx: lane 0 gets the scalar, lane 2 shifts in vs2[1].
        let mut cpu = setup(vector_alu_word(0x0E, 6, 0, 2, 1));
        cpu.regs[1] = 9;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 9);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 2);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // vslide1down.vx: lane 0 = vs2[1], lane 2 = vs2[3].
        let mut cpu = setup(vector_alu_word(0x0F, 6, 0, 2, 1));
        cpu.regs[1] = 9;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 4);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // The slide1down scalar only lands on an active last lane.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0F, 6, 0, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
            cpu.vreg_write_elem(11, i as u64, 1, 0xEE);
        }
        cpu.regs[1] = 9;
        cpu.vmask_set(0, 3);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 9);

        // vslideup.vi offset 1: active lane 0 is below the offset and kept,
        // active lane 2 shifts in vs2[1].
        let mut cpu = setup(vector_alu_word(0x0E, 3, 0, 2, 1));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 2);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // vslidedown.vi offset 1.
        let mut cpu = setup(vector_alu_word(0x0F, 3, 0, 2, 1));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 0xEE);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 4);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0xEE);

        // slidedown may alias vd and vs2; slideup may not.
        let mut cpu = vector_cpu(&[vector_alu_word(0x0F, 4, 1, 11, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(11, i as u64, 1, *value);
        }
        cpu.regs[1] = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 1), 2);
        assert_eq!(cpu.vreg_read_elem(11, 1, 1), 3);
        assert_eq!(cpu.vreg_read_elem(11, 2, 1), 4);
        assert_eq!(cpu.vreg_read_elem(11, 3, 1), 0);

        for raw in [
            vector_alu_word(0x0E, 3, 1, 11, 1), // slideup vd == vs2
            vector_alu_word(0x0E, 6, 1, 11, 1), // slide1up vd == vs2
        ] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0;
            cpu.csr_mut().vl = 0;
            cpu.exec(1).unwrap();
            assert_eq!(cpu.csr().mcause, 2);
            assert_eq!(cpu.csr().mtval, u64::from(raw));
        }

        // e8/m2 with an odd vd is misaligned for the group.
        let raw = vector_alu_word_rd(0x0E, 3, 1, 11, 2, 1);
        let mut cpu = vector_cpu(&[raw]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x01; // e8, m2
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_masked_fp_slides() {
        let setup = |raw: u32| -> RiscvCpu {
            let mut cpu = fp32_cpu(raw);
            write_f32_vec(&mut cpu, 2, &[1.0, 2.0, 3.0, 4.0]);
            write_f32_vec(&mut cpu, 11, &[9.0; 4]);
            cpu.set_fp32(1, 7.0);
            cpu.vmask_set(0, 0);
            cpu.vmask_set(0, 2);
            cpu
        };
        // vfslide1up.vf: lane 0 gets the scalar, lane 2 shifts in vs2[1].
        let mut cpu = setup(vector_alu_word(0x0E, 5, 0, 2, 1));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from(7.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from(9.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), u64::from(2.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), u64::from(9.0f32.to_bits()));

        // vfslide1down.vf.
        let mut cpu = setup(vector_alu_word(0x0F, 5, 0, 2, 1));
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 4), u64::from(2.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 1, 4), u64::from(9.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 2, 4), u64::from(4.0f32.to_bits()));
        assert_eq!(cpu.vreg_read_elem(11, 3, 4), u64::from(9.0f32.to_bits()));

        // vfslide1up requires distinct vd/vs2 groups.
        let raw = vector_alu_word(0x0E, 5, 1, 11, 1);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // A masked FP slide may not write v0.
        let raw = vector_alu_word_rd(0x0E, 5, 0, 0, 2, 1);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));

        // e32/m2 with an odd vd is misaligned for the group.
        let raw = vector_alu_word_rd(0x0E, 5, 1, 11, 2, 1);
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vtype = 0x11; // e32, m2
        cpu.csr_mut().vl = 0;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_alu_traps_on_nonzero_vstart() {
        for raw in [
            vector_alu_word(0x00, 0, 1, 2, 3), // vadd.vv
            vector_alu_word(0x0C, 0, 1, 2, 3), // vrgather.vv
            vector_alu_word(0x0E, 0, 1, 2, 4), // vrgatherei16.vv
            vector_alu_word(0x0E, 3, 1, 2, 1), // vslideup.vi
        ] {
            let mut cpu = vector_cpu(&[raw]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = 0;
            cpu.csr_mut().vl = 4;
            cpu.csr_mut().vstart = 1;
            cpu.exec(1).unwrap();
            assert_eq!(cpu.csr().mcause, 2, "{raw:08x}");
            assert_eq!(cpu.csr().mtval, u64::from(raw));
        }

        // The check also covers the FP ALU path.
        let raw = vector_alu_word(0x0E, 5, 1, 2, 1); // vfslide1up.vf
        let mut cpu = fp32_cpu(raw);
        cpu.csr_mut().vstart = 1;
        cpu.exec(1).unwrap();
        assert_eq!(cpu.csr().mcause, 2);
        assert_eq!(cpu.csr().mtval, u64::from(raw));
    }

    #[test]
    fn test_vector_vta_vma_policy() {
        // Agnostic (vta/vma=1) permits undisturbed; this model always keeps
        // tail lanes and masked-off lanes unchanged. Pin all four bit
        // combinations with sentinel pre-fills.
        for policy in [0x00u64, 0x40, 0x80, 0xC0] {
            // Masked vadd.vv with vl=8 (< VLMAX=16) and mask 0x55.
            let mut cpu = vector_cpu(&[vector_alu_word(0x00, 0, 0, 2, 3)]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = policy; // e8, m1 plus the ta/ma bits
            cpu.csr_mut().vl = 8;
            for i in 0..16u64 {
                cpu.vreg_write_elem(11, i, 1, 0xEE);
                cpu.vreg_write_elem(2, i, 1, i);
                cpu.vreg_write_elem(3, i, 1, 0x10);
            }
            for bit in [0u64, 2, 4, 6] {
                cpu.vmask_set(0, bit);
            }
            cpu.exec(1).unwrap();
            for i in 0..16u64 {
                let expected = if matches!(i, 0 | 2 | 4 | 6) {
                    i + 0x10
                } else {
                    0xEE
                };
                assert_eq!(
                    cpu.vreg_read_elem(11, i, 1),
                    expected,
                    "policy={policy:#x} lane={i}"
                );
            }
            assert_eq!(cpu.csr().vtype & 0xC0, policy);

            // Masked vle8.v: only active lanes load.
            let mut cpu = vector_cpu(&[vector_mem_word_vd(0x07, 0, 0, 0, 0, 0, 1, 8)]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = policy;
            cpu.csr_mut().vl = 8;
            cpu.regs[1] = 0x8000_0200;
            for i in 0..8u64 {
                cpu.phys_write(0x8000_0200 + i, 1, 0x30 + i);
            }
            for i in 0..16u64 {
                cpu.vreg_write_elem(8, i, 1, 0xEE);
            }
            for bit in [0u64, 2, 4, 6] {
                cpu.vmask_set(0, bit);
            }
            cpu.exec(1).unwrap();
            for i in 0..16u64 {
                let expected = if matches!(i, 0 | 2 | 4 | 6) {
                    0x30 + i
                } else {
                    0xEE
                };
                assert_eq!(
                    cpu.vreg_read_elem(8, i, 1),
                    expected,
                    "policy={policy:#x} lane={i}"
                );
            }

            // Masked vslideup.vi offset 1.
            let mut cpu = vector_cpu(&[vector_alu_word(0x0E, 3, 0, 2, 1)]);
            enable_vector(&mut cpu);
            cpu.csr_mut().vtype = policy;
            cpu.csr_mut().vl = 8;
            for i in 0..16u64 {
                cpu.vreg_write_elem(11, i, 1, 0xEE);
                cpu.vreg_write_elem(2, i, 1, i);
            }
            for bit in [0u64, 2, 4, 6] {
                cpu.vmask_set(0, bit);
            }
            cpu.exec(1).unwrap();
            for i in 0..16u64 {
                let expected = match i {
                    0 => 0xEE, // active but below the slide offset
                    2 => 1,
                    4 => 3,
                    6 => 5,
                    _ => 0xEE,
                };
                assert_eq!(
                    cpu.vreg_read_elem(11, i, 1),
                    expected,
                    "policy={policy:#x} lane={i}"
                );
            }
        }
    }

    #[test]
    fn test_vector_shift_left_and_zimm5() {
        // vsll.vv/vx/vi share funct6 0x25 with vmul.
        let mut cpu = vector_cpu(&[vector_alu_word(0x25, 0, 1, 2, 3)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0; // e8, m1
        cpu.csr_mut().vl = 4;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
        }
        for (i, value) in [1u64, 1, 2, 2].iter().enumerate() {
            cpu.vreg_write_elem(3, i as u64, 1, *value);
        }
        cpu.exec(1).unwrap();
        assert_eq!(
            [0, 1, 2, 3].map(|i| cpu.vreg_read_elem(11, i, 1)),
            [2, 4, 12, 16]
        );

        let mut cpu = vector_cpu(&[vector_alu_word(0x25, 4, 1, 2, 1)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0;
        cpu.csr_mut().vl = 4;
        for (i, value) in [1u64, 2, 3, 4].iter().enumerate() {
            cpu.vreg_write_elem(2, i as u64, 1, *value);
        }
        cpu.regs[1] = 3;
        cpu.exec(1).unwrap();
        assert_eq!(
            [0, 1, 2, 3].map(|i| cpu.vreg_read_elem(11, i, 1)),
            [8, 16, 24, 32]
        );

        // Shift-immediate amounts are zimm5 (zero-extended); with SEW=64 a
        // sign-extended 23 would shift by 55. This is the exact word the
        // official rootfs executes.
        let mut cpu = vector_cpu(&[0x968BB457]); // vsll.vi v8, v8, 23
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18; // e64, m1
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(8, 0, 8, 1);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(8, 0, 8), 1 << 23);

        let mut cpu = vector_cpu(&[vector_alu_word(0x28, 3, 1, 2, 23)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18;
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, 1 << 40);
        cpu.exec(1).unwrap();
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), 1 << 17);

        let mut cpu = vector_cpu(&[vector_alu_word(0x29, 3, 1, 2, 23)]);
        enable_vector(&mut cpu);
        cpu.csr_mut().vtype = 0x18;
        cpu.csr_mut().vl = 1;
        cpu.vreg_write_elem(2, 0, 8, 0x8000_0000_0000_0000);
        cpu.exec(1).unwrap();
        let expected = ((0x8000_0000_0000_0000u64 as i64) >> 23) as u64;
        assert_eq!(cpu.vreg_read_elem(11, 0, 8), expected);
    }
}
