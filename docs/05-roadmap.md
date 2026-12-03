> [中文版](./05-roadmap.zh-CN.md)

---

# RhetSim — Roadmap

This document tracks the project-level implementation roadmap. Each Phase is a self-contained deliverable with explicit entry criteria, goals, acceptance tests, and capability boundaries.

## Status Legend

| Symbol | Meaning |
|--------|---------|
| Done | Implemented on `dev` and passes its acceptance tests |
| Partial | A functional prototype or subset exists; the full phase goal is not met |
| Active | In progress on `dev` |
| Planned | Not yet started |

> Branch note: `dev` is the current development line; `main` still holds the initial workspace skeleton. Stable milestones are merged back into `main` periodically. Status below reflects `dev`.
>
> **Status (2026-12-01).** Phases 0–1, 3, 5, 6, 6.5, 6.6 and 6.8 are complete on
> `dev`. Phases 2 and 4 are partial: the GPGPU is a functional SIMT prototype
> with no PCIe end-to-end path or GPU software stack. Phase 6.7 is active: the
> x86 virtio-pci rootfs path is done, while RISC-V virtio-mmio and RTC/syscon
> poweroff remain. JIT/SMP performance work continues alongside the next
> SDK/verification-platform workstream; Phases 7–9 remain planned.

## Completed Phases

### Phase 0: Workspace Compiles (Done)

**Goal:** Core traits finalized; two heterogeneous Units instantiated in the same Platform.

**Deliverables:**
- `rhetsim-core`: Unit, Bus (MemBus/IrqBus/ResetBus/etc.), Backend, MemTarget traits
- `rhetsim-runtime`: scheduler, boot, clock, unit_thread
- `rhetsim-manifest`: loader, validator, expander, realizer pipeline
- MockCPU + end-to-end integration test

**Acceptance:** MockCPU + end-to-end integration test passes.

### Phase 1: RV64I Functional Interpreter (Done)

**Goal:** Minimal runnable RISC-V simulation with memory and UART.

**Deliverables:**
- `rhetsim-cpu-riscv`: RV64I base integer ISA interpreter (decode + execute)
- `rhetsim-mem-dram`: DRAM component (Vec-backed, MemTarget)
- `rhetsim-mem-sram`: SRAM component
- `rhetsim-io-uart`: UART component
- `hello_riscv` integration test

**Acceptance:** `hello_riscv` prints the expected output on the reference platform.

### Phase 2: Heterogeneous CPU+GPGPU Platform (Partial)

**Goal:** CPU and GPGPU share a MemBus; GPGPU can receive commands and access VRAM.

**Deliverables:**
- `rhetsim-accel-gpgpu`: CmdProcessor, VramController, composite Unit ✓
- MemBus `visible_to` filtering for per-initiator address space isolation ✓
- `hetero_cpu_gpgpu` runtime test ✓
- Reference platform manifests (`platforms/reference/`)

**Status:** Partial. The functional GPGPU unit, VRAM and command interface exist,
but this is a prototype. The PCIe GPGPU scenario is still an ignored TODO stub
(`tests/integration/scenario02_pcie_gpgpu.rs`), and there is no GPU
driver/runtime or software stack.

**Capability boundary:** Functional prototype (RV64I SIMT subset, vector add/mul
and MMIO command dispatch); no cycle timing, full GPU ISA, memory hierarchy,
PCIe end-to-end path or GPU software stack.

### Phase 3: Interrupt Subsystem & RISC-V Completion (Done)

**Goal:** CPU can respond to interrupts; RISC-V supports a broader set of real-world binaries.

**Deliverables:**
- `rhetsim-intc-clint`: CLINT implementation (mtime/mtimecmp, MSIP per hart)
- `rhetsim-intc-plic`: PLIC implementation (priority, pending, enable, claim/complete)
- RISC-V CPU: CSR infrastructure (mstatus, mie, mip, mtvec, mcause, mepc, mtval)
- RISC-V CPU: trap delivery (interrupt check in exec loop, vectored entry)
- RV64M extension: MUL, MULH, MULHSU, MULHU, DIV, DIVU, REM, REMU (+ W variants)
- RV64A extension: LR.W/D, SC.W/D, AMO{SWAP,ADD,AND,OR,XOR,MIN,MAX,MINU,MAXU}.W/D
- RV64C compressed instruction decoding (interpreter and JIT)
- Sstc (`stimecmp`) timer support (used by the Linux boot path)
- End-to-end test: timer interrupt fires, trap handler executes, returns to user code

**Acceptance:** Timer / PLIC / UART interrupt end-to-end tests pass; `/proc/interrupts` counters increase during Linux boot.

**Capability boundary:** At this phase F/D floating-point extensions were not implemented (Phase 6.6 added them); the DTS and kernel config agree on the C extension (see Phase 6.5).

### Phase 4: GPGPU Compute Path (Partial)

**Goal:** GPGPU can actually execute compute kernels dispatched by CPU.

**Deliverables:**
- SIMT hart array (Route A, `sm.rs`): RISC-V hart array for SM SIMT execution ✓
- Warp scheduling: round-robin across warps ✓
- `rhetsim-mem-gddr`: GDDR memory backing for VRAM ✓ (functional, timing parameters unused)
- `rhetsim-bus-pci`: PCIe root complex/ECAM and BAR/config-space basics ✓
- End-to-end test: CPU dispatches kernel → GPGPU executes → results in shared memory ✓ (MemBus runtime test)
- [ ] PCIe GPGPU end-to-end scenario (currently a TODO stub)
- [ ] GPU driver/runtime/software stack (CUDA/OpenCL or equivalent)
- [ ] Real GPU ISA, memory hierarchy and divergence/timing model

**Status:** Partial. Kernel dispatch and SIMT execution work in the
`gpgpu_kernel_dispatch` runtime test over MemBus, but the PCIe scenario is not
implemented and there is no usable GPU software stack.

**Capability boundary:** The current GPGPU is a functional prototype with an
RV64I subset; PCIe is a basic TLP/BAR/ECAM path, not a full protocol stack or
device enumeration.

### Phase 5: ARM & Multi-ISA Heterogeneous (Done)

**Goal:** Second real CPU architecture; three-way heterogeneous platform runs.

**Deliverables:**
- `rhetsim-cpu-arm`: AArch64 interpreter (core integer subset, following RV64I pattern) ✓
- End-to-end test: ARM host + RISC-V coprocessor on shared MemBus ✓
- `rhetsim-intc-gicv3`: GICv3 interrupt controller (Distributor, Redistributor, CPU interface) ✓
- AArch64 CPU ↔ GICv3 wiring (ICC system registers, IRQ exception vectoring, ERET) ✓
- End-to-end test: ARM CPU + GICv3 interrupt-driven program ✓
- `rhetsim-io-dma`: DMA controller for cross-device bulk memory transfer ✓
- End-to-end test: ARM + RISC-V + GPGPU on a single platform ✓ (MemBus runtime test; GPGPU prototype)

**Capability boundary:** AArch64 is a core integer subset; GICv3 covers the minimal interrupt path; no EL2/EL3 virtualization extensions. The GPGPU remains the Phase 4 functional prototype.

### Phase 6: Ecosystem & Usability (Done)

**Goal:** Users can load manifests via CLI, run simulations, and perform basic debugging.

**Deliverables:**
- `rhetsim-cli`: functional CLI (load manifest → instantiate platform → run) ✓
- `rhetsim-compat` QMP server: minimal VM lifecycle subset (query-status, quit, stop, cont) ✓
- `rhetsim-io-virtio`: VirtIO console device (standardized alternative to bare UART) ✓
- `rhetsim-dbg`: basic debugger (single-step, register/memory dump, breakpoints) ✓

**Capability boundary:** VirtIO implements console only; QMP covers a lifecycle subset; debugger is basic.

## Completed Phases (continued)

### Phase 6.5: Linux System-Software Bring-up (Done)

**Goal:** Boot real system software reliably on RhetSim and provide an interactive serial shell.

**Deliverables:**
- OpenSBI (`fw_jump`) + Linux 6.1 2-hart SMP boot to embedded initramfs ✓
- PLIC/UART interrupts, Sstc timer, per-hart CLINT/PLIC contexts ✓
- Kernel printk timestamps (`printk.time=1`) ✓
- BusyBox-based root filesystem (rv64ima soft-float static build) ✓
- `/init` interactive shell (ash) and basic command set ✓
- JIT data-access page-fault delivery (userspace demand paging / A-bit handling) ✓
- Align kernel config and DTS extension declarations (C extension) ✓

**Acceptance:**
- Batch mode output contains `Run /init as init process` and `RHETSIM_INIT_OK`, process exit code 0
- PLIC `ttyS0` and `riscv-timer` counters in `/proc/interrupts` grow after a 1-second sleep
- Interactive mode runs `ls`/`cat`, and `Ctrl-A X` exits cleanly

**Follow-ups:** F/D floating-point userspace and virtio-blk rootfs are covered by Phase 6.6 / 6.7.

### Phase 6.6: ISA Completeness & Compliance (Done)

**Goal:** Make the simulator's ISA capability truthful, complete, and verifiable.

**Deliverables:**
- RV64F/D floating-point extensions in the interpreter and JIT, including CSRs, `mstatus.FS` and IEEE flags/rounding ✓
- DTS declares C/F/D; kernel config and CPU-profile selection stay aligned ✓
- riscv-tests p-tests run under interpreter and JIT (`./run.sh test isa`): 171/171 pass ✓
- Spike instruction-level difftest (`./run.sh test difftest`): 167/171 match, with four documented implementation-defined skips ✓
- Randomised JIT/interpreter difftest and a Svnapot page test ✓

**Acceptance:** Met. `riscv-arch-test` integration and a QEMU cross-check remain follow-ups.

**Capability boundary:** Vector (V) is out of scope; RMM ties and non-RNE int→FP rounding remain approximated.

### Phase 6.8: x86 KVM and Heterogeneous PCIe SoC (Done)

This is a separate track from the RISC-V system-software phases; it is listed
here because it shares the same `dev` line. The M5-A–E2 labels are the
heterogeneous-SoC task series and are distinct from the M5 topology milestone.

**Goal:** Run full x86-64 system software on KVM and model an accelerator-class
PCIe endpoint that boots its own RISC-V software.

**Deliverables:**
- x86 KVM backend: Linux bzImage and flat payloads, ACPI, PIC/IOAPIC/LAPIC/PIT,
  a PCIe root complex with CF8/CFC plus MCFG/ECAM, modern virtio-pci
  (blk/net/console/rng), MSI-X with INTx `_PRT` fallback, raw/qcow2 disks with
  COW overlays, null/loopback/socket/TAP net backends, ACPI S5/reset, 1–64
  vCPUs ✓
- CPU profiles plus layered SoC/Board/Machine manifests (M1–M5) ✓
- Heterogeneous PCIe endpoint `1b36:5256` with a 4-hart RISC-V SoC, DMA engine
  and whitelist, PLIC job queues, request/completion rings and a guest-driver
  UAPI (M5-A) ✓
- Inner OpenSBI/Linux boot (M5-B), endpoint virtio-blk function `1af4:1042`
  (M5-C) and an inner Linux virtio dataplane service (M5-D) ✓
- virtio-iommu PCI function, ACPI VIOT and `VIRTIO_F_ACCESS_PLATFORM` with IOVA
  translation for endpoint queues and descriptors (M5-E1) ✓
- Host Linux vDPA path: `vp_vdpa` + `virtio_vdpa` + `virtio_blk` → `/dev/vdb`
  (M5-E2) ✓
- Inner UART keyboard input from a host FIFO ✓
- Opt-in MTTCG 4/8-hart SMP with a divided virtual clock, plus the JIT fast TLB,
  WFI fast-forward and TB-cache merge on the performance track ✓
- Dev-platform `x86-hetero-soc` instance: one build serves the `virtio`,
  `inner`, `vdpa` and `shell` scenarios, with a tmux split between the outer x86
  console and the inner RISC-V UART ✓

**Acceptance:** Met. The x86 smoke passes in quick and manifest modes; the
endpoint scenarios pass with `/dev/vdb` data match, IOMMU groups and inner
`M5D_SERVICE_*` markers.

**Capability boundary:** No SR-IOV, virtio-net vDPA, PCI hotplug or full
IOMMU (SMMU) modelling; the inner SoC is functional, not cycle-accurate.

## Active Phase

### Phase 6.7: Device Models & Root Filesystem (Active)

**Goal:** Support a real rootfs, graceful shutdown, and basic networking.

**Done:**
- x86 KVM: ext4 rootfs on virtio-pci blk (raw or qcow2 with a persisted COW
  overlay), ACPI S5 poweroff/reset, virtio-net/console/rng ✓
- x86 smoke covers quick and manifest boots and qcow2 COW base-image checks ✓

**Remaining:**
- RISC-V virtio-mmio block (and optionally virtio-net) for a non-initramfs
  rootfs
- RTC and syscon poweroff/reboot for the RISC-V virt machine
- Golden-log CI for OpenSBI/Linux build caching and boot regression

**Acceptance:** The x86 path is met; RISC-V ext4 rootfs and clean poweroff
remain pending.

**Capability boundary:** Not a complete PCIe device ecosystem.

## Planned Phases

### Phase 7: Performance Modeling (Planned)

**Goal:** Transition from functional simulation to timing simulation.

**Entry criteria:** Phase 6.6 compliance tests and the difftest baseline are complete (functional correctness is demonstrable).

**Deliverables:**
- TimingBackend implementation + LooseTiming mode
- SyncBus timing coordination (multi-Unit clock synchronization)
- `rhetsim-cache`: L1/L2 cache hierarchy (currently a placeholder), configurable replacement policies and latencies
- DDR controller timing model (bank conflicts, refresh, tCAS/tRCD/tRP)

**Non-goals:** Cycle-accurate CPU pipeline modeling (to be evaluated separately). The existing Cranelift JIT and MTTCG are the functional execution path, not a timing model.

### Phase 8: JIT/TCG & RTL Co-simulation (Planned)

**Goal:** Dynamic binary translation pipeline + RTL verification bridge.

**Prerequisite decision (resolved):** the existing Cranelift JIT moved into
`rhetsim-tcg/src/frontends/riscv/` as the first TCG frontend; the Cranelift
path and opt-in MTTCG remain the production execution path. The custom TCG IR
pipeline, additional frontends and the RTL bridge remain planned.

**Deliverables:**
- `rhetsim-tcg`: frontend/backend traits, TB cache/tiering and the Cranelift
  RISC-V frontend (migrated); custom IR, optimizer passes and additional
  frontends planned
- x86-64 host backend (JIT to host machine)
- ARM frontend core integer subset (landed and wired into `rhetsim-cpu-arm`
  with interpreter fallback), including a bare-metal interpreter/JIT boot
  parity test; full ARM and further RISC-V/ARM coverage planned
- RtlBackend interface + FPGA bridge driver
- Mixed-precision co-simulation (functional + cycle-accurate)

**Capability boundary:** Mixed-precision co-simulation is experimental.

### Phase 9: Security Extensions (Planned)

**Goal:** Confidential computing and TrustZone modeling.

**Prerequisite decision:** Whether to include the RISC-V H extension / CoVE track.

**Deliverables:**
- ARM EL2/EL3 TCG frontend
- MemSecurity enforcement layer (address space isolation checks)
- ARM CCA RMM modeling
- AMD SEV-SNP PSP modeling

---

## Dependency Graph

```text
Phase 6.5 (system software) ─┐
Phase 6.6 (ISA/compliance) ──┤
Phase 6.7 (devices/rootfs) ──┼── Phase 7 (performance) ── Phase 8 (TCG/RTL) ── Phase 9 (security)
Phase 6.8 (x86 KVM/hetero SoC)┘
```

Phase 6.6 gates Phase 7 and is complete; Phase 6.7 is finishing the remaining
RISC-V device models. The SDK/verification-platform workstream is next on the
development plan. The JIT strategy decision must land before Phase 8 starts.

## Milestone ↔ Phase Mapping

The original architecture document (01-architecture.md §5.1) defined milestones M0–M6. The Phase plan above is a refinement based on actual implementation progress:

| Original Milestone | Covered By |
|---|---|
| M0 Architecture | Phase 0 |
| M1 Functional Simulation | Phase 1 + Phase 3 + Phase 5 |
| M2 Ecosystem Integration | Phase 6 + Phase 6.5 + Phase 6.8 |
| M3 Heterogeneous Platform | Phase 2 + Phase 4 + Phase 6.8 |
| M4 Performance Simulation | Phase 7 |
| M5 RTL Co-simulation | Phase 8 |
| M6 Security Extensions | Phase 9 |

> Phases 6.6 / 6.7 / 6.8 are new ISA-correctness, system-usability and
> hardware-virtualization phases beyond the original M0–M6 milestone set.
