> [English](./05-roadmap.md)

---

# RhetSim — 路线图

本文档记录项目级别的实现路线图。每个 Phase 是一个独立可交付的阶段，包含明确的准入条件、目标、验收标准与能力边界。

## 状态说明

| 标记 | 含义 |
|------|------|
| 已完成 | 已在 `dev` 分支实现并通过对应验收测试 |
| 部分完成 | 已有功能原型或子集，但阶段目标尚未完全达成 |
| 进行中 | 在 `dev` 分支开发中 |
| 计划中 | 尚未开始 |

> 分支说明：`dev` 是当前开发主线，`main` 仍停留在初始工程骨架；阶段性成果在稳定后统一合入 `main`。下文状态以 `dev` 为准。
>
> **状态（2026-12-01）。** Phase 0–1、3、5、6、6.5、6.6 与 6.8 已在 `dev`
> 完成。Phase 2 与 4 为部分完成：GPGPU 只是功能级 SIMT 原型，尚无 PCIe
> 端到端通路或 GPU 软件栈。Phase 6.7 仍在进行：x86 virtio-pci rootfs 路径
> 已完成，RISC-V virtio-mmio 与 RTC/syscon 关机待完成。JIT/SMP 性能优化与
> 下一阶段 SDK/验证平台工作并行；Phase 7–9 仍为计划中。

## 已完成阶段

### Phase 0：工程骨架（已完成）

**目标：** 核心 trait 定型；两个异构 Unit 在同一 Platform 中实例化。

**交付件：**
- `rhetsim-core`：Unit、Bus（MemBus/IrqBus/ResetBus 等）、Backend、MemTarget trait
- `rhetsim-runtime`：调度器、启动流程、时钟、Unit 线程
- `rhetsim-manifest`：加载器、验证器、展开器、实例化管线
- MockCPU + 端到端集成测试

**验收：** MockCPU + 端到端集成测试通过。

### Phase 1：RV64I 功能解释器（已完成）

**目标：** 最小可运行的 RISC-V 仿真，含内存和 UART。

**交付件：**
- `rhetsim-cpu-riscv`：RV64I 基础整数 ISA 解释器（译码 + 执行）
- `rhetsim-mem-dram`：DRAM 组件（Vec 后端，MemTarget）
- `rhetsim-mem-sram`：SRAM 组件
- `rhetsim-io-uart`：UART 组件
- `hello_riscv` 集成测试

**验收：** `hello_riscv` 在参考平台上输出预期字符串。

### Phase 2：异构 CPU+GPGPU 平台（部分完成）

**目标：** CPU 和 GPGPU 共享 MemBus；GPGPU 可接收命令并访问 VRAM。

**交付件：**
- `rhetsim-accel-gpgpu`：CmdProcessor、VramController、复合 Unit ✓
- MemBus `visible_to` 过滤，实现每发起者地址空间隔离 ✓
- `hetero_cpu_gpgpu` 运行时测试 ✓
- 参考平台清单（`platforms/reference/`）

**状态：** 部分完成。功能级 GPGPU 单元、VRAM 与命令接口已经存在，但仍只是
原型。PCIe GPGPU 场景仍是忽略状态的 TODO 桩
（`tests/integration/scenario02_pcie_gpgpu.rs`），也没有 GPU 驱动/运行时或
软件栈。

**能力边界：** 功能级原型（RV64I SIMT 子集、向量加/乘与 MMIO 命令分发）；
不含周期时序、完整 GPU ISA、内存层级、PCIe 端到端通路或 GPU 软件栈。

### Phase 3：中断子系统 & RISC-V 补全（已完成）

**目标：** CPU 能响应中断；RISC-V 支持更广泛的真实程序。

**交付件：**
- `rhetsim-intc-clint`：CLINT 实现（mtime/mtimecmp、每 hart 的 MSIP）
- `rhetsim-intc-plic`：PLIC 实现（优先级、pending、enable、claim/complete）
- RISC-V CPU：CSR 基础设施（mstatus、mie、mip、mtvec、mcause、mepc、mtval）
- RISC-V CPU：陷阱交付（执行循环中的中断检查、向量化入口）
- RV64M 扩展：MUL、MULH、MULHSU、MULHU、DIV、DIVU、REM、REMU（含 W 变体）
- RV64A 扩展：LR.W/D、SC.W/D、AMO{SWAP,ADD,AND,OR,XOR,MIN,MAX,MINU,MAXU}.W/D
- RV64C 压缩指令译码（解释器与 JIT）
- Sstc（`stimecmp`）计时器支持（Linux 启动路径使用）
- 端到端测试：定时器中断触发 → 陷阱处理程序执行 → 返回用户代码

**验收：** 定时器 / PLIC / UART 中断端到端测试通过；Linux 启动中 `/proc/interrupts` 计数增长。

**能力边界：** 本阶段尚未实现 F/D 浮点扩展（Phase 6.6 已补上）；DTS 与内核配置已对齐 C 扩展（见 Phase 6.5）。

### Phase 4：GPGPU 计算通路（部分完成）

**目标：** GPGPU 能实际执行 CPU 分发的计算 kernel。

**交付件：**
- SIMT hart 阵列（路线 A，`sm.rs`）：RISC-V hart 阵列 SIMT 执行 ✓
- Warp 调度：round-robin ✓
- `rhetsim-mem-gddr`：GDDR 内存后端 ✓（功能级，时序参数未使用）
- `rhetsim-bus-pci`：PCIe root complex/ECAM 与 BAR/配置空间基础 ✓
- 端到端测试：CPU 分发 kernel → GPGPU 执行 → 结果写回共享内存 ✓（MemBus 运行时测试）
- [ ] PCIe GPGPU 端到端场景（当前为 TODO 桩）
- [ ] GPU 驱动/运行时/软件栈（CUDA/OpenCL 或等价物）
- [ ] 真实 GPU ISA、内存层级与分支发散/时序模型

**状态：** 部分完成。kernel 分发与 SIMT 执行在 `gpgpu_kernel_dispatch`
运行时测试中通过 MemBus 验证，但 PCIe 场景尚未实现，也没有可用的 GPU
软件栈。

**能力边界：** 当前 GPGPU 是 RV64I 子集的功能级原型；PCIe 是基础
TLP/BAR/ECAM 通路，不含完整协议栈或设备枚举。

### Phase 5：ARM & 多 ISA 异构（已完成）

**目标：** 第二个真实 CPU 架构；三体异构平台可运行。

**交付件：**
- `rhetsim-cpu-arm`：AArch64 解释器（核心整数子集，参照 RV64I 实现模式）✓
- 端到端测试：ARM 主机 + RISC-V 协处理器共享 MemBus ✓
- `rhetsim-intc-gicv3`：GICv3 中断控制器（Distributor、Redistributor、CPU 接口）✓
- AArch64 CPU ↔ GICv3 对接（ICC 系统寄存器、IRQ 异常向量化、ERET）✓
- 端到端测试：ARM CPU + GICv3 中断驱动程序 ✓
- `rhetsim-io-dma`：DMA 控制器，支持跨设备批量内存搬运 ✓
- 端到端测试：ARM + RISC-V + GPGPU 同平台运行 ✓（MemBus 运行时测试；GPGPU 为原型）

**能力边界：** AArch64 为核心整数子集；GICv3 覆盖最小中断通路；不含 EL2/EL3 虚拟化扩展。GPGPU 仍为 Phase 4 的功能级原型。

### Phase 6：生态 & 可用性（已完成）

**目标：** 用户可通过 CLI 加载 manifest、运行仿真、进行基础调试。

**交付件：**
- `rhetsim-cli`：功能化 CLI（加载 manifest → 实例化平台 → 运行）✓
- `rhetsim-compat` QMP 服务器：最小 VM 生命周期子集（query-status、quit、stop、cont）✓
- `rhetsim-io-virtio`：VirtIO 控制台设备（UART 的标准化替代）✓
- `rhetsim-dbg`：基础调试器（单步、寄存器/内存 dump、断点）✓

**能力边界：** VirtIO 仅实现 console；QMP 仅生命周期子集；调试器为基础功能。

## 已完成阶段（续）

### Phase 6.5：Linux 系统软件 bring-up（已完成）

**目标：** 在 RhetSim 上稳定启动真实系统软件，并提供可交互的串口 shell。

**交付件：**
- OpenSBI（`fw_jump`）+ Linux 6.1 双 hart SMP 启动至内嵌 initramfs ✓
- PLIC/UART 中断、Sstc 计时器、per-hart CLINT/PLIC 上下文 ✓
- 内核 printk 时间戳（`printk.time=1`）✓
- 基于 BusyBox 的根文件系统（rv64ima 软浮点静态构建）✓
- `/init` 交互式 shell（ash）与基础命令集 ✓
- JIT 数据访问缺页异常交付（用户态按需分页 / A 位处理）✓
- 内核配置 ↔ DTS 扩展声明一致性修复（C 扩展）✓

**验收标准：**
- batch 模式输出包含 `Run /init as init process` 与 `RHETSIM_INIT_OK`，进程退出码 0
- `/proc/interrupts` 中 PLIC `ttyS0` 与 `riscv-timer` 计数在 1 秒休眠后增长
- 交互模式可执行 `ls`/`cat` 等命令，`Ctrl-A X` 正常退出

**后续：** F/D 浮点用户态与 virtio-blk rootfs 由 Phase 6.6 / 6.7 覆盖。

### Phase 6.6：ISA 完整性 & 合规（已完成）

**目标：** 让模拟器的 ISA 能力真实、完整、可验证。

**交付件：**
- RV64F/D 浮点扩展进入解释器与 JIT，含 CSR、`mstatus.FS` 与 IEEE 异常标志/舍入 ✓
- DTS 如实声明 C/F/D；内核配置与 CPU 配置档保持对齐 ✓
- riscv-tests p-test 在解释器与 JIT 下运行（`./run.sh test isa`）：171/171 通过 ✓
- Spike 指令级 difftest（`./run.sh test difftest`）：167/171 一致，4 个实现定义差异已记录为跳过 ✓
- 随机 JIT/解释器 difftest 与 Svnapot 页测试 ✓

**验收：** 已达成。riscv-arch-test 接入与 QEMU 交叉验证仍待补充。

**能力边界：** 向量扩展（V）不在本阶段范围；RMM ties 与非 RNE int→FP 舍入仍为近似。

### Phase 6.8：x86 KVM 与异构 PCIe SoC（已完成）

该阶段与 RISC-V 系统软件阶段是并行的独立方向，列在这里是因为它与
Phase 6.5/6.6 同在 `dev` 主线上。M5-A–E2 属于异构 SoC 任务序列，与 M5
拓扑里程碑是两回事。

**目标：** 在 KVM 上运行完整 x86-64 系统软件，并建模一个可启动自有 RISC-V
软件的加速器类 PCIe endpoint。

**交付件：**
- x86 KVM 后端：Linux bzImage 与扁平负载、ACPI、PIC/IOAPIC/LAPIC/PIT、
  CF8/CFC + MCFG/ECAM PCIe root complex、现代 virtio-pci
  （blk/net/console/rng）、MSI-X 与 INTx `_PRT` 回退、raw/qcow2 磁盘与 COW
  覆盖层、null/loopback/socket/TAP 网络后端、ACPI S5/reset、1–64 vCPU ✓
- CPU 配置档与 SoC/Board/Machine 分层 manifest（M1–M5）✓
- 异构 PCIe endpoint `1b36:5256`：4-hart RISC-V SoC、DMA 引擎与白名单、
  PLIC 作业队列、请求/完成环及客户机驱动 UAPI（M5-A）✓
- 内层 OpenSBI/Linux 启动（M5-B）、endpoint virtio-blk function
  `1af4:1042`（M5-C）与内层 Linux virtio 数据面服务（M5-D）✓
- virtio-iommu PCI function、ACPI VIOT 与 `VIRTIO_F_ACCESS_PLATFORM`，
  为 endpoint 队列/描述符提供 IOVA 翻译（M5-E1）✓
- 宿主 Linux vDPA 路径：`vp_vdpa` + `virtio_vdpa` + `virtio_blk` →
  `/dev/vdb`（M5-E2）✓
- 宿主 FIFO 驱动内层 UART 键盘输入 ✓
- 可选 MTTCG 4/8-hart SMP（分频虚拟时钟），以及 JIT 快速 TLB、WFI
  fast-forward 与 TB cache 合并 ✓
- dev-platform `x86-hetero-soc` 实例：一次构建支持 `virtio`、`inner`、
  `vdpa` 与 `shell` 场景；tmux 左右分屏显示外层 x86 控制台与内层 RISC-V
  UART ✓

**验收：** 已达成。x86 smoke 的 quick 与 manifest 模式均通过；endpoint
场景的 `/dev/vdb` 数据匹配、IOMMU group 与内层 `M5D_SERVICE_*` 标记均通过。

**能力边界：** 不含 SR-IOV、virtio-net vDPA、PCI 热插拔或完整 IOMMU
（SMMU）建模；内层 SoC 为功能级，不是周期精确模型。

## 进行中阶段

### Phase 6.7：设备模型 & 根文件系统（进行中）

**目标：** 支撑真实 rootfs、正常关机与基础网络。

**已完成：**
- x86 KVM：virtio-pci blk 上的 ext4 rootfs（raw 或带持久 COW 覆盖层的
  qcow2）、ACPI S5 关机/reset、virtio-net/console/rng ✓
- x86 smoke 覆盖 quick/manifest 启动与 qcow2 COW 基镜像校验 ✓

**待完成：**
- RISC-V virtio-mmio block（以及可选的 virtio-net），用于非 initramfs rootfs
- RISC-V virt 机器的 RTC 与 syscon poweroff/reboot
- OpenSBI/Linux 构建缓存与启动回归（golden log）的 CI

**验收：** x86 路径已达成；RISC-V ext4 rootfs 与正常关机仍待完成。

**能力边界：** 不含完整 PCIe 设备生态。

## 计划阶段

### Phase 7：性能建模（计划中）

**目标：** 从功能仿真进入时序仿真。

**准入：** Phase 6.6 合规测试与 difftest 基线完成（功能正确性可证）。

**交付件：**
- TimingBackend 实现 + LooseTiming 模式
- SyncBus 时序协调（多 Unit 时钟同步）
- `rhetsim-cache`：L1/L2 缓存层级（当前为占位实现），可配置替换策略与延迟
- DDR 控制器时序模型（bank conflict、refresh、tCAS/tRCD/tRP）

**非目标：** 周期精确的 CPU 流水线模型（另行评估）。现有 Cranelift JIT 与
MTTCG 是功能执行路径，不是时序模型。

### Phase 8：JIT/TCG & RTL 协仿真（计划中）

**目标：** 动态二进制翻译管线 + RTL 验证桥。

**前置决策（已确定）：** 现有 Cranelift JIT 已迁入
`rhetsim-tcg/src/frontends/riscv/`，作为第一个 TCG 前端；Cranelift 路径与
可选 MTTCG 仍是生产执行路径。自研 TCG IR 管线、更多前端和 RTL 桥仍按计划
推进。

**交付件：**
- `rhetsim-tcg`：前后端 trait、TB cache/分层编译与 Cranelift RISC-V 前端
  （已迁入）；自研 IR、优化 pass 和更多前端仍计划中
- x86-64 Host Backend（JIT 到宿主机）
- ARM 前端核心整数子集（已落地并接入 `rhetsim-cpu-arm`，未覆盖指令回退
  解释器），含裸机解释器/JIT 启动一致性测试；完整 ARM 及其余 RISC-V/ARM 的
  TCG 管线覆盖仍计划中
- RtlBackend 接口 + FPGA bridge driver
- 混合精度协仿真（功能级 + 周期精确）

**能力边界：** 混合精度协仿真为实验特性。

### Phase 9：安全扩展（计划中）

**目标：** 机密计算 / TrustZone 建模。

**前置决策：** 是否纳入 RISC-V H 扩展 / CoVE 路线。

**交付件：**
- ARM EL2/EL3 TCG 前端
- MemSecurity 检查层（地址空间隔离）
- ARM CCA RMM 建模
- AMD SEV-SNP PSP 建模

---

## 依赖关系

```text
Phase 6.5 (系统软件) ─────┐
Phase 6.6 (ISA/合规) ─────┤
Phase 6.7 (设备/rootfs) ──┼── Phase 7 (性能建模) ── Phase 8 (TCG/RTL) ── Phase 9 (安全)
Phase 6.8 (x86 KVM/异构 SoC)┘
```

Phase 6.6 是 Phase 7 的准入条件且已完成；Phase 6.7 正在收尾 RISC-V 设备模型。
SDK/验证平台是开发计划中的下一项工作。Phase 8 开始前需完成 JIT 路线决策。

## 里程碑 ↔ Phase 对照

原架构文档（01-architecture.md §5.1）定义了 M0–M6 里程碑。Phase 计划是基于实际实现进展的细化：

| 原始里程碑 | 对应 Phase |
|---|---|
| M0 架构 | Phase 0 |
| M1 功能仿真 | Phase 1 + Phase 3 + Phase 5 |
| M2 生态集成 | Phase 6 + Phase 6.5 + Phase 6.8 |
| M3 异构平台 | Phase 2 + Phase 4 + Phase 6.8 |
| M4 性能仿真 | Phase 7 |
| M5 RTL 协仿真 | Phase 8 |
| M6 安全扩展 | Phase 9 |

> Phase 6.6 / 6.7 / 6.8 为原 M0–M6 之外新增的 ISA 正确性、系统可用性与硬件虚拟化阶段，不直接对应原始里程碑。
