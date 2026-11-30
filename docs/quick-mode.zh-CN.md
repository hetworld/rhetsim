# 快速模式与 DTB 生成

`rhetsim-cli` 有两个入口，共用同一套 manifest、校验和启动路径：

- **Manifest 模式** — `rhetsim-cli <manifest.toml> [options]`，加载扁平
  manifest 或 SoC/Board/Machine 分层组合。
- **快速模式** — 用 QEMU 风格参数选择预设、覆盖配置、在内存中构建扁平
  manifest、生成匹配的 DTB 并启动。

## 用法

```bash
rhetsim-cli -machine virt -cpu rv64imac -m 64M -smp 2 \
  -bios fw_jump.bin -kernel Image -initrd initramfs.cpio \
  -append "console=ttyS0 earlycon=sbi" -nographic --steps 200000000
```

| 参数 | 含义 |
|---|---|
| `-machine <virt\|advanced\|k230\|visionfive2>` | 预设（默认 `virt`） |
| `-cpu <profile>` | CPU 配置档；覆盖预设 |
| `-m <size>` | DRAM 大小（`64M`、`128M`、`1G`…；默认 64M） |
| `-smp <n>[,sockets=<n>]` | hart 数量（默认 2）；`sockets=S` 生成 S 个 socket 的 cpu-map |
| `-bios`、`-firmware` | OpenSBI/固件镜像 |
| `-kernel`、`-initrd` | Linux 镜像和 initrd |
| `-dtb <path>` | 外部 DTB（默认生成） |
| `-append <args>` | 内核命令行 |
| `-nographic` | 非交互 UART 输出 |
| `--dtb-out <path>` | 写出生成（或 patch 后）的 DTB |
| `--print-dtb` | 打印 DTS 后退出 |
| `--print-manifest` | 打印扁平 manifest 后退出 |

已有的运行时参数（`--steps`、`--uart-log`、`--no-jit`、`--trace`、
`--log-level` 等）保持不变。

## 设备树来源

1. **生成（默认）** — `DtbBuilder` 从 manifest 合成 `/cpus`、`/memory`、
   `/soc`（CLINT、PLIC、UART）和 `/chosen`。`-cpu`、`-m`、`-smp` 修改的是
   manifest，因此设备树不会和硬件模型脱节。
2. **外部（`-dtb`）** — 原样加载。快速模式会与 manifest 对齐校验：CPU 数
   对 `-smp`、内存大小对 `-m`、使用 `-initrd` 时要求存在
   `/chosen/linux,initrd-start/end`。`-append` 会 patch
   `/chosen/bootargs`。
3. **内嵌在固件/内核** — 计划中。用 `FW_FDT_PATH` 构建的 OpenSBI，或带
   built-in/appended DTB 的内核，将优先于生成/外部设备树。

计划优先级：内嵌 > 外部 > 生成。

## 生成的节点

| 节点 | 来源 |
|---|---|
| `/cpus/cpu@N` | 每个 `rhetsim-cpu-riscv` 一个；`riscv,isa` 来自 CPU 配置档 |
| `/cpus/cpu-map` | CPU 单元声明 socket 时生成 socketN/cluster0/coreN；否则不生成 |
| `/memory@base` | `rhetsim-mem-dram` 的 base/size |
| `/soc/clint@base` | `rhetsim-intc-clint`，每 hart 的软件/定时器中断 |
| `/soc/interrupt-controller@base` | `rhetsim-intc-plic`，M/S context |
| `/soc/serial@base` | `rhetsim-io-uart`，IRQ 10 |
| `/chosen` | bootargs、stdout-path、initrd 占位 |

`--print-dtb` 查看生成的 DTS；`--dtb-out` 写出 DTB，配合
`--print-manifest` 输出的扁平 manifest 即可在 manifest 模式下启动。

## CPU socket 分组

manifest 模式下，`rhetsim-cpu-riscv` 单元可以在 `[units.config]` 里声明
`socket = <id>`。要求所有 CPU 都声明或者都不声明，id 从 0 开始连续。声明后
`DtbBuilder` 会生成标准的 `/cpus/cpu-map`：

- 多 socket → `cpu-map/socketN/cluster0/coreN`，每个 core 的 `cpu` 属性指向
  对应 `cpu@N` 的 phandle；
- 单 socket → `cpu-map/cluster0/coreN`（binding 约定的单 socket 形式）；
- 完全没有 `socket` → 不生成 `cpu-map`，Linux 保持扁平 fallback 拓扑。

Linux 会把该层级映射为 `physical_package_id`（socket）、`cluster_id` 和
`core_id`；设备树 binding 没有 die 层级。快速模式用
`-smp <n>,sockets=<n>` 暴露同样的布局（n 必须能被 sockets 整除），并按连续
区间把 CPU 分配到 socket。目前只建模 socket 分组，`cores=` 和 `threads=`
会被拒绝。manifest 模式显式传入 `-dtb` 时使用该设备树；要带上 cpu-map 需要
用同一 manifest 重新生成 DTB（`--dtb-out`）。

## x86 KVM 模式

`-machine x86-kvm` 在 `/dev/kvm` 上运行 x86 客户机（仅 x86_64 宿主机）。
`-kernel` 既接受扁平镜像，也接受 Linux bzImage；bzImage 走 32 位启动协议，
使用内核内 irqchip/PIT 和最小 ACPI 表。

```bash
# 2 vCPU Linux bzImage，带 ACPI 和 initramfs
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd initramfs.cpio \
  -m 512M -smp 2 --boot-timeout 30 \
  -append "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr" \
  -nographic

# 扁平实模式负载
rhetsim-cli -machine x86-kvm -kernel payload.bin --mode real16 -nographic
```

- 扁平负载：`--mode real16|protected32|long64`、`--load-addr`、`--entry`、
  `--stack`。
- bzImage：`-smp 1..64`、`-initrd`、`-append`；默认启用 ACPI，通过内核内
  irqchip 和 PIT 启动。
- `--boot-timeout <秒>` 限制 SMP 启动时长（默认 120s）；通过 ACPI S5 关机的
  客户机会提前结束。
- `--max-reboots <n>` 在 ACPI reset 时重建 VM 并最多重启 N 次（默认 0 表示
  结束运行）；console 输入队列和 UART 日志跨重启保留，磁盘镜像会重新打开。
- `--virtio-blk <镜像>` 通过现代 virtio-pci 挂载 raw 或 qcow2 磁盘镜像；
  可重复该参数挂载多块磁盘。raw 镜像就地写入（非空、大小为 512 字节的整数倍）；qcow2 镜像以只读方式打开，
  客户机写入进入同目录的 `<镜像>.cow` 覆盖层，可跨多次运行保留。ext4 rootfs
  镜像可无需 initrd 直接启动：`-append "... root=/dev/vda rw rootwait
  rootfstype=ext4 init=/init"`。`--virtio-net` 挂载 virtio-net 网卡。
  `--net-backend null`（默认）丢弃全部报文，`loopback` 把发送的帧回送到 RX
  队列，`socket-connect:HOST:PORT` / `socket-listen:HOST:PORT` 通过 TCP 交换
  32 位长度前缀的以太网帧，`tap[:NAME]` 使用 Linux TAP 设备（需要
  `CAP_NET_ADMIN`）。
- `--virtio-console` 挂载单端口 virtio-console（`/dev/hvc0`），客户机输出
  镜像到 stdout，宿主 stdin 投递到接收队列，`console=hvc0` 可直接交互。`--virtio-rng` 挂载
  基于 `/dev/urandom` 的 virtio-rng 设备；客户机需要内建或加载 virtio-rng
  驱动才能看到 `/dev/hwrng`。
- `--uart-log` 把 COM1 输出写入文件；`--max-exits` 用于扁平负载的退出上限。

manifest 模式使用 `rhetsim-cpu-x86` 单元：

```toml
[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 536870912
payload = "vmlinuz"        # 别名：kernel；也可放扁平镜像
initrd = "initramfs.cpio"
cmdline = "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr"
vcpus = 2
acpi = true
virtio_blk = ["disk.img"]  # 别名：disk；字符串或 raw/qcow2 镜像数组
virtio_net = true          # 别名：net；字符串 "loopback" 可直接选择后端
net_backend = "loopback"   # null、loopback、socket-* 或 tap[:NAME]
virtio_console = true      # 单端口 hvc0，stdin/stdout
virtio_rng = true          # 基于 /dev/urandom 的 virtio-rng
console = true
```

相对路径按 manifest 所在目录解析。含 bzImage 的 manifest 默认使用
`--time 10s --quantum 100ms`，让调度器给客户机连续的运行时间片。
`mode/load_addr/entry/stack` 只适用于扁平负载，`vcpus` 只适用于 bzImage。

当前模型覆盖 COM1（16550 + IRQ4）、内核内 PIC/IOAPIC/LAPIC 和 PIT、ACPI
PM timer/SMI_CMD、S5 关机以及 FADT 复位寄存器（0xCF9）。PCI host bridge
使用传统 0xCF8/0xCFC 配置机制和 MCFG/ECAM 窗口，挂载带 64 位 BAR 的现代
virtio-pci（MSI-X）设备：基于宿主
文件的 virtio-blk（raw 镜像就地持久化，或 qcow2 只读基镜像 + 持久化
`<镜像>.cow` 覆盖层，均支持 VIRTIO_BLK_F_FLUSH）；支持 12 字节 virtio-net
头、TX 聚合和 RX 投递的 virtio-net；TX 输出镜像到 stdout、接收宿主 stdin 的
单端口 virtio-console；以及基于 `/dev/urandom` 的 virtio-rng。网卡后端按设备选择：
`null` 丢弃报文，`loopback` 把发送帧回送到 RX 队列，`socket-*` 通过 TCP 交换长度
前缀帧，`tap[:NAME]` 桥接到 Linux TAP 接口（接口需外部配置，创建需要
`CAP_NET_ADMIN`）。socket/TAP 读线程会唤醒 vCPU，客户机空闲时也能收到 RX
报文。MSI-X 被禁用时（例如 `pci=nomsi`），virtio 设备通过 INTA# 和 ACPI
`_PRT` 回退到 INTx，设备 1–4 分别路由到 GSI 17–20。raw 镜像就地读写、
qcow2 覆盖层会持久化，`/dev/vda` 上的 ext4 rootfs
写入可跨多次运行保留。没有 PCI 热插拔或 HPET；qcow2
v2/v3 镜像（含压缩 cluster）必须未加密且不依赖 backing file。使用
`--max-reboots N` 时 ACPI reset 会重建 VM 并重新引导（最多 N 次），否则结束
本次运行。`/dev/kvm` 不可用时 x86 KVM 测试会自动跳过。

## 限制

- 预设复用参考 virt board 的设备图；`k230`、`visionfive2` 目前是 SoC 组合，
  还不是完整板级模型。
- `-smp` 不得超过客户内核的 `CONFIG_NR_CPUS`。rhetsim-dev-platform 的内核
  使用平台最大值（64），`scripts/build-smp-kernel.sh` 构建的共享基准内核也
  使用同样的上限，因此 1–64 hart 都无需重建内核。
- 快速模式覆盖 DRAM、CLINT、PLIC、UART；PCIe、virtio、复位/电源总线和异构
  拓扑请使用 manifest 模式。
- x86 KVM 需要宿主机 `/dev/kvm`；当前建模 COM1、传统 PIC/IOAPIC/PIT、ACPI
  以及 CF8/CFC + MCFG/ECAM PCI host bridge、64 位 BAR 和 MSI-X virtio
  设备（INTx 经 `_PRT` 回退），不支持热插拔或 HPET。raw 或 qcow2 ext4 镜像可作为 rootfs，qcow2 写入进入
  `<镜像>.cow` 覆盖层。ACPI reset 后可用 `--max-reboots N` 重建 VM 并重新
  引导（默认 0 表示结束运行）；manifest 模式仍会结束运行。
  virtio-net 支持 null、loopback、TCP socket 和 TAP 后端；TAP 需要
  `CAP_NET_ADMIN`，socket 后端没有认证，也不支持 QEMU vnet 头。
  `/dev/hwrng` 需要客户内核加载 virtio-rng 驱动。

## 实现位置

- `crates/rhetsim-fdt` — 通用 FDT 树、解析、序列化、DTS 打印和 `/chosen`
  patch。
- `crates/rhetsim-platform/src/dtb.rs` — `DtbBuilder` 把 `Manifest` 映射成
  FDT 树。
- `tools/rhetsim-cli/src/quick.rs` — 参数解析、预设、DTB 来源选择和外部 DTB
  校验。
