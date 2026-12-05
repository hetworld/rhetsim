> [English](./README.md)

---

# RhetSim

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.78%2B-orange.svg)](./Cargo.toml)
[![CI](https://github.com/hetworld/rhetsim/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/hetworld/rhetsim/actions/workflows/ci.yml)

RhetSim 是一个用 Rust 编写的开源异构硬件仿真框架。通过声明式 Manifest 系统、可插拔执行后端以及 QEMU 兼容接口层，实现多 ISA 混合平台仿真。

## 核心特性

- **异构多 ISA** — 在同一平台中并行仿真 ARM、RISC-V、x86 处理器核心
- **声明式平台描述** — 用 JSON/TOML Manifest 文件定义完整硬件拓扑，替换组件无需修改代码
- **可插拔执行后端** — 当前提供 Functional 解释器、Cranelift JIT、可选 MTTCG 与 KVM 加速；Timing/RTL 协仿真接口在路线图中
- **八种总线类型** — Memory、IRQ、PCIe、Sync、Data、Reset、Power、Interconnect 总线均为一等公民
- **QEMU 风格接口** — 兼容 QEMU 命令行，并提供最小 QMP 生命周期服务；尚不能直接替换 libvirt/virt-manager
- **开放可扩展** — 组件 crate 自注册，新增硬件模型无需改动框架核心

## 当前状态

`dev` 分支由 [rhetsim-dev-platform](https://github.com/hetworld/rhetsim-dev-platform)
端到端验证：

- **RISC-V** — OpenSBI + Linux 在解释器或 JIT 下支持 1、2、4、8 hart 启动；
  4/8 hart 配置使用可选 MTTCG 与分频虚拟时钟。CPU 配置档覆盖
  `rhetsim-rv64imac`、`rhetsim-rv64-advanced`、SiFive U74 和玄铁 C908，
  并支持 SoC/Board/Machine 分层 manifest。
- **x86-64** — KVM 后端可启动 Linux bzImage 或扁平负载，带 ACPI、PCIe root
  complex 与现代 virtio-pci（blk、net、console、rng）、MSI-X/INTx、
  raw/qcow2 磁盘和 socket/TAP 网络。
- **异构 SoC** — PCIe endpoint（`1b36:5256`）内嵌 4-hart RISC-V SoC，可运行
  自带 OpenSBI/Linux，并通过内层 Linux 数据面提供 virtio-blk。virtio-iommu +
  ACPI VIOT 提供 IOVA 翻译，宿主 Linux 可通过 vDPA（`vp_vdpa` +
  `virtio_vdpa`）驱动该 function。内层 UART 接受宿主键盘输入。
- **GPGPU** — 功能级 SIMT 原型可通过 MMIO/VRAM 执行 RV64I kernel，并通过
  单元/运行时测试。PCIe 端到端集成和 GPU 软件栈尚未实现。

## 快速上手

**环境要求**

```bash
# Rust toolchain 1.78 或更高版本
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup update stable
```

**构建**

```bash
git clone https://github.com/openfuntech/rhetsim.git
cd rhetsim
cargo build --workspace
```

**启动 RISC-V Linux**

安装 RISC-V 交叉编译工具链：

```bash
# Ubuntu/Debian
sudo apt install gcc-riscv64-linux-gnu

# Arch Linux
sudo pacman -S riscv64-linux-gnu-gcc
```

编译 OpenSBI 固件：

```bash
git clone https://github.com/riscv-software-src/opensbi.git ../opensbi
cd ../opensbi
make CROSS_COMPILE=riscv64-linux-gnu- PLATFORM=generic FW_JUMP_ADDR=0x80200000
cd -
```

编译 Linux 内核（参考配置由 rhetsim-dev-platform 维护在
`env/configs/linux/rv64imac_defconfig`）：

```bash
git clone --depth 1 --branch v6.1 https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git ../linux-6.1
cd ../linux-6.1
cp /path/to/rhetsim-dev-platform/env/configs/linux/rv64imac_defconfig .config
make ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- -j$(nproc)
cd -
```

设备树文件（`riscv-virt*.dtb`）已包含在仓库中。

启动模拟器：

```bash
# 快速启动 — 默认使用 ../opensbi 和 ../linux-6.1
./run.sh

# 或显式指定路径
./run.sh --firmware /path/to/fw_jump.bin --kernel /path/to/Image

# 非交互批处理模式
./run.sh --batch --steps 100000000
```

也可以通过环境变量覆盖默认路径：

```bash
RHETSIM_FIRMWARE=/path/to/fw_jump.bin RHETSIM_KERNEL=/path/to/Image ./run.sh
```

**快速模式（QEMU 风格）**

最常见的“启动一个 Linux 镜像”场景可以直接用 QEMU 风格参数，CLI 会从 manifest 生成匹配的 DTB：

```bash
rhetsim-cli -machine virt -cpu rv64imac -m 64M -smp 2 \
  -bios fw_jump.bin -kernel Image -initrd initramfs.cpio \
  -append "console=ttyS0 earlycon=sbi" -nographic
```

- `-machine` 预设：`virt`（默认，`rhetsim-rv64imac`）、`advanced`、`k230`（C908）、
  `visionfive2`（U74）。
- `-cpu`、`-m`、`-smp` 覆盖预设；`-smp` 需要与内核的 `CONFIG_NR_CPUS` 一致
  （仓库提供的内核启动 2 个 hart）。
- DTB 由 manifest 生成。`--print-dtb` 查看 DTS，`--dtb-out <path>` 写出，
  `-dtb <path>` 使用外部 DTB；`-append` 会 patch 其 `/chosen/bootargs`。
- `--print-manifest` 输出扁平 TOML，便于过渡到 manifest/拓扑模式。
  Manifest 模式不变：`rhetsim-cli <manifest.toml> [options]`。

x86-64 客户机改用 KVM 后端：

```bash
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd initramfs.cpio \
  -m 512M -smp 2 --boot-timeout 30 \
  -append "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr" \
  -nographic
```

`-machine x86-kvm` 需要 x86_64 宿主机和 `/dev/kvm`；支持 Linux bzImage 以及
扁平 real/protected/long 模式负载，并建模 ACPI、PCIe root complex 和
virtio-pci 设备。详见 [docs/quick-mode.zh-CN.md](./docs/quick-mode.zh-CN.md)。

**CPU 配置档**

RISC-V CPU 单元通过平台 manifest 的 `cpu_type` 选择配置档：

| `cpu_type` | 扩展 | 用途 |
|---|---|---|
| `rhetsim-rv64imac`（默认） | I/M/A/C + S/U + Zicsr/Zifencei/Sstc | 稳定 Linux 档；匹配 `rv64imac` 内核与 lp64 软浮点用户态 |
| `rhetsim-rv64-advanced` | 全部已实现的标准扩展（含 F/D） | 完整标准档；随新扩展实现而增长 |
| `sifive-u74` | RV64GC + Zba/Zbb + Sscofpmf | SiFive U74 对齐 |
| `thead-c908` | RV64GC + B、CMO/vmem、Sstc、Sscofpmf | 玄铁 C908 基础档 |
| `thead-c908-full` | C908 + Smepmp + XThead 厂商扩展 | 玄铁 C908 完整档 |
| `thead-c908-v` | C908 完整档 + RVV 1.0（128 位） | K230 大核；向量子集，未支持编码 trap |

参考机器位于 `platforms/reference/embedded/`（`riscv-virt`、`k230`、
`canmv-k230`、`visionfive2`）和 `platforms/reference/server/`（`riscv-virt-advanced`）；每个
机器目录在 `soc/` 下保存对应的 SoC 配置档。
`rhetsim-rv64-advanced` 声明了 F/D，但参考内核配置设置 `CONFIG_FPU=n`；要运行
浮点代码，需在内核中启用 FPU 并使用 lp64d 用户态。

**分层拓扑**

扁平 manifest 继续可用，machine 目录也可以组合 board（board 内含 SoC）和
启动描述：

```toml
# platforms/reference/embedded/riscv-virt/machine.toml
name = "riscv-virt"
board = "board.toml"

[boot]
dtb = "soc/riscv-virt.dtb"
```

`board.toml` 通过 `soc = "soc/riscv-virt.toml"` 指定它包含的 SoC；加载器把
machine、board、SoC 三层合并成同一个扁平 manifest，并校验重复 ID、悬空总线
引用、地址重叠、SoC CPU 配置档以及 DTB 的 `riscv,isa`。参考机器位于
`platforms/reference/{embedded,server,hetero}/<machine>/`，每个机器有自己的
board 和 `soc/` 目录。可用 `rhetsim-cli <machine.toml> --flatten` 生成扁平
manifest。

**异构 RISC-V PCIe endpoint**

x86 KVM 机器可以挂载一个内嵌 4-hart RISC-V SoC 的 PCIe endpoint
（`1b36:5256`）。准备好内层 OS bundle 后，endpoint 内会启动
OpenSBI/Linux，并把 virtio-blk function 暴露给外层 x86 Linux：

```bash
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd rootfs.cpio \
  -m 512M -smp 2 --riscv-soc --inner-os /path/to/m5d-bundle \
  --riscv-soc-virtio-inner --riscv-soc-iommu \
  --inner-uart-log inner-uart.log --inner-uart-input inner-uart.in \
  -nographic
```

| 选项 | 说明 |
|------|------|
| `--riscv-soc` | 挂载带 4-hart RISC-V SoC 的异构 PCIe endpoint |
| `--inner-os <dir>` | 启动内层 OpenSBI/Linux bundle（`fw_jump.bin`、`Image`、`inner.dtb`、`initramfs.cpio`） |
| `--inner-uart-log <path>` | 内层 SoC UART 写入文件（默认 stdout） |
| `--inner-uart-input <fifo>` | 把宿主键盘字节送入内层 UART（需要 `--inner-os`） |
| `--riscv-soc-virtio-blk` | 挂载由 SoC SRAM 支撑的 endpoint virtio-blk function |
| `--riscv-soc-virtio-inner` | 由内层 Linux 服务执行 endpoint 块 I/O |
| `--riscv-soc-iommu` | 挂载 virtio-iommu + ACPI VIOT 并翻译 endpoint DMA |
| `--riscv-soc-vdpa` | 把 endpoint 交给宿主 Linux vDPA（隐含 inner + iommu） |

当 `--inner-uart-input` 指向宿主写入的 FIFO 时，内层控制台可直接交互；
`--inner-uart-log` 同步其输出。manifest 模式使用对应的 `riscv_soc`、
`riscv_soc_inner_os`、`riscv_soc_inner_uart_log`、
`riscv_soc_inner_uart_input`、`riscv_soc_virtio_blk`、
`riscv_soc_virtio_inner`、`riscv_soc_iommu` 和 `riscv_soc_vdpa` 键。
约束与 vDPA 配置见 [docs/quick-mode.zh-CN.md](./docs/quick-mode.zh-CN.md)。

CLI 选项：

| 选项 | 说明 |
|------|------|
| `--batch` | 非交互模式（UART 输出到 stdout） |
| `--steps <n>` | 批处理模式下最大指令步数（默认 100000000） |
| `--firmware <path>` | 覆盖固件路径 |
| `--kernel <path>` | 覆盖内核镜像路径 |
| `--dtb <path>` | 覆盖设备树路径 |
| `--uart-log <path>` | UART 输出写入文件，而不是 stdout |
| `--log-level <level>` | 模拟器日志级别：`error`、`warn`、`info`（默认）、`debug`、`trace` |
| `--log-file <path>` | 模拟器日志写入文件（默认 stderr） |
| `--trace <items>` | 执行 trace 分类：`exec,cpu,jit,int,plic,clint,uart,loader,all` |
| `--trace-file <path>` | 执行 trace 写入文件（默认 stderr） |
| `--list-units` | 列出可用的硬件单元类型 |

ELF 和 raw binary 格式自动检测。ELF 文件按 PT_LOAD 段加载，入口点自动提取。

### 输出通道

输出分为三条独立通道，与 QEMU 的模型一致：

| 通道 | 内容 | 去向 |
|------|------|------|
| Guest 控制台 | OpenSBI / Linux 的 UART 输出 | stdout，或 `--uart-log <path>` |
| 模拟器日志 | Boot layout、进度、警告、错误 | stderr，或 `--log-file <path>` |
| 执行 trace | 指令、trap、PLIC/CLINT/UART 事件 | 默认关闭；`--trace` + `--trace-file` |

```bash
# 指令 trace 写文件，Linux 控制台仍然留在终端
./run.sh --batch --trace exec,int --trace-file trace.log

# 更详细的模拟器日志
./run.sh --log-level debug
```

`--trace exec` 和 `--trace cpu` 会关闭 JIT，让每条指令都经过解释器，保证逐指令 trace，但速度会明显变慢；只想观察 JIT basic block 时用 `--trace jit`。

## 文档

完整文档位于 [`docs/`](./docs/INDEX.zh-CN.md)，每份文档均提供中英文版本。

| # | 主题 | 中文版 | 英文版 |
|---|------|--------|--------|
| 01 | 架构设计 | [01-architecture.zh-CN.md](./docs/01-architecture.zh-CN.md) | [EN](./docs/01-architecture.md) |
| 02 | 接口规范 | [02-interface-spec.zh-CN.md](./docs/02-interface-spec.zh-CN.md) | [EN](./docs/02-interface-spec.md) |
| 03 | 组件开发指南 | [03-component-dev-guide.zh-CN.md](./docs/03-component-dev-guide.zh-CN.md) | [EN](./docs/03-component-dev-guide.md) |
| 04 | 应用场景手册 | [04-use-case-handbook.zh-CN.md](./docs/04-use-case-handbook.zh-CN.md) | [EN](./docs/04-use-case-handbook.md) |
| 05 | 路线图 | [05-roadmap.zh-CN.md](./docs/05-roadmap.zh-CN.md) | [EN](./docs/05-roadmap.md) |
| 06 | 快速模式与 DTB 生成 | [quick-mode.zh-CN.md](./docs/quick-mode.zh-CN.md) | [EN](./docs/quick-mode.md) |

## 工程结构

```
rhetsim/
├── crates/                  # 框架核心（严格分层）
│   ├── rhetsim-core/        # L1+L2：trait 与抽象，零业务依赖
│   ├── rhetsim-manifest/    # L3：声明式平台描述与 Realizer
│   ├── rhetsim-runtime/     # 调度器、UnitThread、SimClock、BootSequencer
│   ├── rhetsim-dtb/         # 从平台 manifest 构建 DTB
│   ├── rhetsim-fdt/         # FDT 树、DTS 打印与 /chosen patch
│   ├── rhetsim-tcg/         # TCG 引擎：前后端 trait、TB cache、Cranelift RISC-V/ARM 前端
│   └── rhetsim-compat/      # L4：QEMU CLI 解析器与 QMP Server
├── components/              # 硬件组件库
│   ├── cpu/                 # ARM、RISC-V、x86 KVM、Mock
│   ├── intc/                # GICv3、PLIC、CLINT
│   ├── memory/              # DRAM、SRAM、GDDR
│   ├── bus/                 # PCIe host bridge / ECAM
│   ├── io/                  # UART、DMA、Mailbox
│   ├── virtio/              # virtio 传输层
│   ├── char/ net/ storage/  # virtio-console/rng、virtio-net/blk、磁盘镜像
│   ├── cache/ misc/         # 缓存模型、SiFive test finisher
│   └── accel/               # GPGPU、异构 RISC-V SoC
├── platforms/                # 参考机器（embedded/server/hetero）
├── tools/                   # 产品入口：rhetsim-cli、rhetsim-dbg（GDB stub）
└── docs/                    # 技术文档
```

这里的 `tools/` 是模拟器产品入口；dev-platform 仓库的 `tools/` 则是可选的
维护工具。

## 参与贡献

> 🚧 贡献指南建设中，详见 [CONTRIBUTING.md](./CONTRIBUTING.md)。

欢迎提交 issue、参与讨论和发起 pull request。项目遵循标准 Rust 规范，通过 `cargo fmt`、`cargo clippy` 和 `cargo deny` 强制执行。

## 开源协议

RhetSim 采用 [Apache License 2.0](./LICENSE) 开源协议。
