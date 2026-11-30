//! KVM-backed x86 CPU unit.
//!
//! This is the first real x86 execution path in rhetsim: instead of an
//! interpreter, guest code runs on the host's hardware virtualization engine.
//! The initial version is deliberately small:
//!
//! * one vCPU, started in 16-bit real mode;
//! * one guest-memory slot backed by a page-aligned host buffer;
//! * port I/O exits are routed back to the host (COM1 is captured);
//! * MMIO is acknowledged but not routed to a bus yet, and interrupts are not
//!   delivered.
//!
//! The real-mode entry point matches where an x86 boot loader starts, so the
//! same lifecycle can grow into the Linux bzImage boot path later.

use kvm_bindings::{kvm_segment, kvm_userspace_memory_region, KVM_MAX_CPUID_ENTRIES};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io::Write as IoWrite;

/// Host page size used for the KVM memory slot.
pub const PAGE_SIZE: usize = 4096;
/// Default real-mode load address.
pub const DEFAULT_ENTRY: u64 = 0x1000;
/// Default real-mode stack pointer (inside the first 64 KiB).
pub const DEFAULT_STACK: u64 = 0x8000;
/// COM1 data port captured by this backend.
pub const COM1_PORT: u16 = 0x3f8;

/// VMX requires a three-page TSS area outside guest RAM.
const TSS_ADDR: usize = 0xfffb_d000;
/// VMX identity-map page, also outside guest RAM.
const IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;
/// Guard against a payload that never halts or keeps trapping.
const MAX_EXITS: u64 = 1_000_000;

fn kvm_err(context: &str, err: impl std::fmt::Display) -> OmniError {
    OmniError::Internal(format!("kvm: {context}: {err}"))
}

/// Page-aligned, zeroed guest RAM backing one KVM memory slot.
struct GuestMemory {
    /// Stored as `usize` so the owner can be `Send + Sync` without a manual
    /// unsafe impl; the allocation itself is still owned and freed in `Drop`.
    ptr: usize,
    size: usize,
    layout: Layout,
}

impl GuestMemory {
    fn new(size: usize) -> OmniResult<Self> {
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

    fn size(&self) -> usize {
        self.size
    }

    fn write(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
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
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: the pointer and layout come from the matching `alloc_zeroed`.
        unsafe { dealloc(self.ptr as *mut u8, self.layout) };
    }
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

/// A KVM x86 vCPU.
pub struct KvmCpu {
    id: UnitId,
    /// Kept alive so the VM outlives the vCPU fd; dropped before `mem`.
    _vm: VmFd,
    vcpu: VcpuFd,
    /// Declared last so guest memory is released after the VM and vCPU.
    mem: GuestMemory,
    entry: u64,
    stack: u64,
    halted: bool,
    output: Vec<u8>,
    max_exits: u64,
    /// Mirror COM1 bytes to stdout while the guest runs (CLI manifest mode).
    console: bool,
}

impl KvmCpu {
    /// Whether `/dev/kvm` can be opened on this host.
    pub fn available() -> bool {
        Kvm::new().is_ok()
    }

    /// Create a vCPU with `memory_size` bytes of guest RAM at physical 0.
    pub fn new(id: &str, memory_size: usize) -> OmniResult<Self> {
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

        let vcpu = vm.create_vcpu(0).map_err(|e| kvm_err("create vCPU", e))?;
        let cpuid = kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(|e| kvm_err("get supported CPUID", e))?;
        vcpu.set_cpuid2(&cpuid)
            .map_err(|e| kvm_err("set CPUID", e))?;

        let mut cpu = Self {
            id: UnitId::new(id),
            _vm: vm,
            vcpu,
            mem,
            entry: DEFAULT_ENTRY,
            stack: DEFAULT_STACK,
            halted: false,
            output: Vec::new(),
            max_exits: MAX_EXITS,
            console: false,
        };
        cpu.reset_hart()?;
        Ok(cpu)
    }

    /// Load bytes into guest physical memory.
    pub fn load(&mut self, addr: u64, data: &[u8]) -> OmniResult<()> {
        self.mem.write(addr, data)
    }

    /// Set the real-mode entry and stack pointers and reset the vCPU to them.
    pub fn set_entry(&mut self, entry: u64, stack: u64) -> OmniResult<()> {
        self.entry = entry;
        self.stack = stack;
        self.reset_hart()
    }

    /// Put the vCPU into 16-bit real mode at `entry` with `stack`.
    fn reset_hart(&mut self) -> OmniResult<()> {
        let mut sregs = self
            .vcpu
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
        self.vcpu
            .set_sregs(&sregs)
            .map_err(|e| kvm_err("set segment registers", e))?;

        let mut regs = self
            .vcpu
            .get_regs()
            .map_err(|e| kvm_err("get general registers", e))?;
        regs.rip = self.entry;
        regs.rsp = self.stack;
        regs.rflags = 0x2;
        self.vcpu
            .set_regs(&regs)
            .map_err(|e| kvm_err("set general registers", e))?;

        self.halted = false;
        self.output.clear();
        Ok(())
    }

    /// Run until the guest halts (or an unsupported exit is encountered).
    ///
    /// Returns the number of KVM exits handled.
    pub fn run(&mut self) -> OmniResult<u64> {
        if self.halted {
            return Ok(0);
        }
        let mut exits = 0u64;
        loop {
            exits += 1;
            if exits > self.max_exits {
                return Err(OmniError::Timeout(format!(
                    "x86 vCPU exceeded {} exits without halting",
                    self.max_exits
                )));
            }
            let exit = self.vcpu.run().map_err(|e| kvm_err("KVM_RUN", e))?;
            match exit {
                VcpuExit::IoOut(port, data) => {
                    if port == COM1_PORT {
                        self.output.extend_from_slice(data);
                        if self.console {
                            let _ = std::io::stdout().write_all(data);
                        }
                    }
                }
                VcpuExit::IoIn(port, data) => {
                    // Report "transmitter empty" for the COM1 line-status
                    // register; everything else reads as zero for now.
                    data.fill(if port == COM1_PORT + 5 { 0x60 } else { 0 });
                }
                VcpuExit::MmioRead(_addr, data) => data.fill(0),
                VcpuExit::MmioWrite(_addr, _data) => {}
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

    /// Bytes written to COM1 so far.
    pub fn output(&self) -> &[u8] {
        &self.output
    }

    /// Whether the guest halted.
    pub fn halted(&self) -> bool {
        self.halted
    }

    /// Override the exit guard (mainly for tests).
    pub fn set_max_exits(&mut self, max_exits: u64) {
        self.max_exits = max_exits;
    }

    /// Mirror COM1 output to stdout as the guest runs.
    pub fn set_console(&mut self, enabled: bool) {
        self.console = enabled;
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

    fn execution_backend(&mut self) -> Option<&mut dyn ExecutionBackend> {
        Some(self)
    }
}

impl ExecutionBackend for KvmCpu {
    fn exec(&mut self, budget_ns: u64) -> OmniResult<u64> {
        if self.halted {
            return Ok(0);
        }
        // KVM executes in real time; the virtual-time budget is advisory until
        // the scheduler integration lands. Run until the guest halts.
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
