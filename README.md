> [中文版](./README.zh-CN.md)

---

# RHetSim

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](./Cargo.toml)
[![Build Status](https://img.shields.io/badge/build-pending-lightgrey.svg)](#)

RHetSim is an open-source heterogeneous hardware simulation framework written in Rust. It enables mixed-ISA platform simulation through a declarative Manifest system, pluggable execution backends, and a QEMU-compatible interface layer.

## Features

- **Heterogeneous multi-ISA** — Simulate ARM, RISC-V, and x86 cores side by side in a single platform
- **Declarative platform description** — Define complete hardware topologies in JSON/TOML Manifest files; no code changes required to swap components
- **Pluggable execution backends** — Switch between Functional, Timing, RTL co-simulation, and KVM acceleration per component
- **Eight bus types** — Memory, IRQ, PCIe, Sync, Data, Reset, Power, and Interconnect buses as first-class citizens
- **QEMU-compatible interface** — Drop-in replacement via CLI and QMP protocol; works with libvirt and virt-manager out of the box
- **Open and extensible** — Component crates self-register; adding a new hardware model requires no changes to the framework core

## Getting Started

**Prerequisites**

```bash
# Rust toolchain 1.78 or later
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup update stable
```

**Build**

```bash
git clone https://github.com/openfuntech/rhetsim.git
cd rhetsim
cargo build --workspace
```

**Boot Linux on RISC-V**

Install the RISC-V cross-compilation toolchain:

```bash
# Ubuntu/Debian
sudo apt install gcc-riscv64-linux-gnu

# Arch Linux
sudo pacman -S riscv64-linux-gnu-gcc
```

Build OpenSBI firmware:

```bash
git clone https://github.com/riscv-software-src/opensbi.git ../opensbi
cd ../opensbi
make CROSS_COMPILE=riscv64-linux-gnu- PLATFORM=generic FW_JUMP_ADDR=0x80200000
cd -
```

Build the Linux kernel (a minimal config is provided in the repo):

```bash
git clone --depth 1 --branch v6.1 https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git ../linux-6.1
cd ../linux-6.1
cp ../rhetsim/platforms/reference/server/linux-rv64imac.config .config
make ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- -j$(nproc)
cd -
```

The device tree blobs (`riscv-virt*.dtb`) are already included in the repo.

Start the simulator:

```bash
# Quick start — uses ../opensbi and ../linux-6.1 by default
./run.sh

# Or specify paths explicitly
./run.sh --firmware /path/to/fw_jump.bin --kernel /path/to/Image

# Non-interactive batch mode
./run.sh --batch --steps 100000000
```

You can also override default paths via environment variables:

```bash
RHETSIM_FIRMWARE=/path/to/fw_jump.bin RHETSIM_KERNEL=/path/to/Image ./run.sh
```

**Quick mode (QEMU-style)**

For the common "boot a Linux image" case, the CLI builds the platform from
QEMU-style flags and generates a matching DTB from the manifest:

```bash
rhetsim-cli -machine virt -cpu rv64imac -m 64M -smp 2 \
  -bios fw_jump.bin -kernel Image -initrd initramfs.cpio \
  -append "console=ttyS0 earlycon=sbi" -nographic
```

- `-machine` presets: `virt` (default, `rhetsim-rv64imac`), `advanced`,
  `k230` (C908) and `visionfive2` (U74).
- `-cpu`, `-m` and `-smp` override the preset. `-smp` must match the kernel's
  `CONFIG_NR_CPUS` (the provided kernel boots two harts).
- The DTB is generated from the resulting manifest. Use `--print-dtb` to inspect
  the DTS, `--dtb-out <path>` to write it, or `-dtb <path>` to boot a supplied
  DTB instead; `-append` patches its `/chosen/bootargs`.
- `--print-manifest` prints the flat TOML when you want to move to
  manifest/topology mode. Manifest mode is unchanged:
  `rhetsim-cli <manifest.toml> [options]`.

**CPU profiles**

RISC-V CPU units select a profile with `cpu_type` in the platform manifest:

| `cpu_type` | Extensions | Use |
|---|---|---|
| `rhetsim-rv64imac` (default) | I/M/A/C + S/U + Zicsr/Zifencei/Sstc | Stable Linux profile; matches the `rv64imac` kernel and lp64 soft-float userland |
| `rhetsim-rv64-advanced` | every implemented standard extension, including F/D | Complete standard profile; grows as new extensions are implemented |
| `sifive-u74` | RV64GC + Zba/Zbb + Sscofpmf | SiFive U74 alignment |
| `thead-c908` | RV64GC + B, CMO/vmem, Sstc, Sscofpmf | T-Head C908 base |
| `thead-c908-full` | C908 + Smepmp + XThead vendor extensions | T-Head C908 full |

Reference platforms for every profile live in
`platforms/reference/server/riscv-virt-*.{toml,dts,dtb}`.
`rhetsim-rv64-advanced` advertises F/D, but the provided
`linux-rv64imac.config` sets `CONFIG_FPU=n`; enable FPU in the kernel and use an
lp64d userland to run floating-point code.

**Layered topology**

Flat manifests keep working, and a machine file can instead compose a SoC layer
with a board layer:

```toml
name = "riscv-virt"
soc = "../soc/riscv-virt-soc.toml"
board = "../board/riscv-virt-board.toml"

[boot]
dtb = "../../riscv-virt.dtb"
```

The loader merges both layers into the same flat manifest and validates
duplicate ids, dangling bus references, overlapping memory maps, the SoC CPU
profile and the DTB `riscv,isa` string. Reference compositions (`riscv-virt`,
`advanced`, `k230`, `visionfive2`) live in
`platforms/reference/server/topology/`.

CLI options:

| Option | Description |
|--------|-------------|
| `--batch` | Non-interactive mode (UART output goes to stdout) |
| `--steps <n>` | Max instruction steps in batch mode (default: 100000000) |
| `--firmware <path>` | Override firmware binary path |
| `--kernel <path>` | Override kernel image path |
| `--dtb <path>` | Override device tree blob path |
| `--uart-log <path>` | Write UART output to a file instead of stdout |
| `--log-level <level>` | Simulator log level: `error`, `warn`, `info` (default), `debug`, `trace` |
| `--log-file <path>` | Write simulator logs to a file (default: stderr) |
| `--trace <items>` | Execution trace categories: `exec,cpu,jit,int,plic,clint,uart,loader,all` |
| `--trace-file <path>` | Write execution trace to a file (default: stderr) |
| `--list-units` | List available hardware unit kinds |

Both ELF and raw binary formats are auto-detected. ELF files are loaded by their PT_LOAD segments with the entry point extracted automatically.

### Output channels

Output is split into three independent channels, similar to QEMU:

| Channel | Content | Destination |
|---------|---------|-------------|
| Guest console | OpenSBI / Linux UART output | stdout, or `--uart-log <path>` |
| Simulator log | Boot layout, progress, warnings, errors | stderr, or `--log-file <path>` |
| Execution trace | Instructions, traps, PLIC/CLINT/UART events | off by default; `--trace` + `--trace-file` |

```bash
# Instruction trace to a file while the Linux console stays on the terminal
./run.sh --batch --trace exec,int --trace-file trace.log

# Verbose simulator log
./run.sh --log-level debug
```

`--trace exec` and `--trace cpu` disable the JIT so every instruction retires through the interpreter; this is accurate but slow. Use `--trace jit` to observe JIT basic-block execution instead.

## Documentation

Full documentation is maintained in [`docs/`](./docs/INDEX.md). Each document is available in English and Chinese.

| # | Topic | English | Chinese |
|---|-------|---------|---------|
| 01 | Architecture Design | [01-architecture.md](./docs/01-architecture.md) | [zh-CN](./docs/01-architecture.zh-CN.md) |
| 02 | Interface Specification | [02-interface-spec.md](./docs/02-interface-spec.md) | [zh-CN](./docs/02-interface-spec.zh-CN.md) |
| 03 | Component Development Guide | [03-component-dev-guide.md](./docs/03-component-dev-guide.md) | [zh-CN](./docs/03-component-dev-guide.zh-CN.md) |
| 04 | Use Case Handbook | [04-use-case-handbook.md](./docs/04-use-case-handbook.md) | [zh-CN](./docs/04-use-case-handbook.zh-CN.md) |

## Project Structure

```
rhetsim/
├── crates/                  # Framework core (strictly layered)
│   ├── rhetsim-core/        # L1+L2: traits and abstractions, zero business deps
│   ├── rhetsim-manifest/    # L3: declarative platform description and realizer
│   ├── rhetsim-runtime/     # Scheduler, UnitThread, SimClock, BootSequencer
│   ├── rhetsim-tcg/         # TCG execution engine (ARM / RISC-V / x86 frontends)
│   └── rhetsim-compat/      # L4: QEMU CLI parser and QMP server
├── components/              # Hardware component library
│   ├── cpu/                 # ARM Cortex-A, RISC-V, x86, Mock
│   ├── intc/                # GICv3, PLIC, CLINT
│   ├── memory/              # DRAM, SRAM, GDDR
│   ├── io/                  # UART, PCIe, DMA, Mailbox, VirtIO
│   └── accel/               # GPGPU, DPU
├── platforms/                # Pre-built platform profiles (TOML/JSON)
├── tools/                   # rhetsim-cli, rhetsim-dbg (GDB stub)
├── tests/                   # Integration and system tests (16 scenarios)
└── docs/                    # Technical documentation
```

## Contributing

> 🚧 Contributing guidelines are coming soon. See [CONTRIBUTING.md](./CONTRIBUTING.md) for the current placeholder.

We welcome issues, discussions, and pull requests. The project follows standard Rust conventions enforced by `cargo fmt`, `cargo clippy`, and `cargo deny`.

## License

RhetSim is licensed under the [Apache License 2.0](./LICENSE).
