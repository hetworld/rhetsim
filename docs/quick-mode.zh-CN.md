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

## 限制

- 预设复用参考 virt board 的设备图；`k230`、`visionfive2` 目前是 SoC 组合，
  还不是完整板级模型。
- `-smp` 不得超过客户内核的 `CONFIG_NR_CPUS`。rhetsim-dev-platform 的内核
  使用平台最大值（64），`scripts/build-smp-kernel.sh` 构建的共享基准内核也
  使用同样的上限，因此 1–64 hart 都无需重建内核。
- 快速模式覆盖 DRAM、CLINT、PLIC、UART；PCIe、virtio、复位/电源总线和异构
  拓扑请使用 manifest 模式。

## 实现位置

- `crates/rhetsim-fdt` — 通用 FDT 树、解析、序列化、DTS 打印和 `/chosen`
  patch。
- `crates/rhetsim-platform/src/dtb.rs` — `DtbBuilder` 把 `Manifest` 映射成
  FDT 树。
- `tools/rhetsim-cli/src/quick.rs` — 参数解析、预设、DTB 来源选择和外部 DTB
  校验。
