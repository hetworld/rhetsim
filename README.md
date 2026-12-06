> [中文版](./README.zh-CN.md)

---

# RHetSim

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.78%2B-orange.svg)](./Cargo.toml)
[![CI](https://github.com/hetworld/rhetsim/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/hetworld/rhetsim/actions/workflows/ci.yml)

RHetSim is an open-source heterogeneous hardware simulation framework written in Rust. It enables mixed-ISA platform simulation through a declarative Manifest system, pluggable execution backends, and a QEMU-compatible interface layer.

## Features

- **Heterogeneous multi-ISA** — Simulate ARM, RISC-V, and x86 cores side by side in a single platform
- **Declarative platform description** — Define complete hardware topologies in JSON/TOML Manifest files; no code changes required to swap components
- **Pluggable execution backends** — Functional interpreter, Cranelift JIT, opt-in MTTCG and KVM acceleration today; Timing and RTL co-simulation interfaces are on the roadmap
- **Eight bus types** — Memory, IRQ, PCIe, Sync, Data, Reset, Power, and Interconnect buses as first-class citizens
- **QEMU-style interface** — QEMU-compatible command line plus a minimal QMP lifecycle server; not yet a drop-in libvirt/virt-manager replacement
- **Open and extensible** — Component crates self-register; adding a new hardware model requires no changes to the framework core

## Current status

The `dev` line is exercised end to end by
[rhetsim-dev-platform](https://github.com/hetworld/rhetsim-dev-platform):

- **RISC-V** — OpenSBI + Linux boots with 1, 2, 4 or 8 harts on the interpreter
  or JIT; 4/8-hart configurations use opt-in MTTCG with a divided virtual
  clock. CPU profiles cover `rhetsim-rv64imac`, `rhetsim-rv64-advanced`,
  SiFive U74 and T-Head C908, and layered SoC/Board/Machine manifests are
  supported.
- **x86-64** — The KVM backend boots a Linux bzImage or flat payload with ACPI,
  a PCIe root complex and modern virtio-pci (blk, net, console, rng), MSI-X/INTx,
  raw/qcow2 disks and socket/TAP networking.
- **Heterogeneous SoC** — A PCIe endpoint (`1b36:5256`) embeds a 4-hart RISC-V
  SoC that can boot its own OpenSBI/Linux and serve virtio-blk through an inner
  Linux dataplane. virtio-iommu + ACPI VIOT provide IOVA translation, and host
  Linux can drive the function through the vDPA subsystem (`vp_vdpa` +
  `virtio_vdpa`). The inner UART accepts host keyboard input.
- **GPGPU** — A functional SIMT prototype executes RV64I kernels over MMIO/VRAM
  and passes its unit/runtime tests. PCIe end-to-end integration and a GPU
  software stack are not implemented.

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

Build the Linux kernel (the reference config is maintained by the
rhetsim-dev-platform checkout at `env/configs/linux/rv64imac_defconfig`):

```bash
git clone --depth 1 --branch v6.1 https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git ../linux-6.1
cd ../linux-6.1
cp /path/to/rhetsim-dev-platform/env/configs/linux/rv64imac_defconfig .config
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

x86-64 guests use the KVM backend instead:

```bash
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd initramfs.cpio \
  -m 512M -smp 2 --boot-timeout 30 \
  -append "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr" \
  -nographic
```

`-machine x86-kvm` requires an x86_64 host with `/dev/kvm`; it boots Linux
bzImages or flat real/protected/long-mode payloads and models ACPI, a PCIe root
complex and virtio-pci devices. See [docs/quick-mode.md](./docs/quick-mode.md).

**CPU profiles**

RISC-V CPU units select a profile with `cpu_type` in the platform manifest:

| `cpu_type` | Extensions | Use |
|---|---|---|
| `rhetsim-rv64imac` (default) | I/M/A/C + S/U + Zicsr/Zifencei/Sstc | Stable Linux profile; matches the `rv64imac` kernel and lp64 soft-float userland |
| `rhetsim-rv64-advanced` | every implemented standard extension, including F/D | Complete standard profile; grows as new extensions are implemented |
| `sifive-u74` | RV64GC + Zba/Zbb + Sscofpmf | SiFive U74 alignment |
| `thead-c908` | RV64GC + B, CMO/vmem, Sstc, Sscofpmf | T-Head C908 base |
| `thead-c908-full` | C908 + Smepmp + XThead vendor extensions | T-Head C908 full |
| `thead-c908-v` | C908 full + RVV 1.0 (128-bit) | K230 big core; partial vector subset, unsupported encodings trap |

Reference machines live under `platforms/reference/embedded/` (`riscv-virt`,
`k230`, `canmv-k230`, `visionfive2`) and `platforms/reference/server/`
(`riscv-virt-advanced`); each machine directory keeps its SoC profile under
`soc/`. `rhetsim-rv64-advanced` advertises F/D, but the reference kernel
config sets `CONFIG_FPU=n`; enable FPU in the kernel and use an lp64d userland
to run floating-point code.

**Layered topology**

Flat manifests keep working, and a machine directory can instead compose a
board (which contains its SoC) with a boot description:

```toml
# platforms/reference/embedded/riscv-virt/machine.toml
name = "riscv-virt"
board = "board.toml"

[boot]
dtb = "soc/riscv-virt.dtb"
```

`board.toml` names the SoC it contains (`soc = "soc/riscv-virt.toml"`); the
loader merges machine, board and SoC into the same flat manifest and validates
duplicate ids, dangling bus references, overlapping memory maps, the SoC CPU
profile and the DTB `riscv,isa` string. Reference machines live in
`platforms/reference/{embedded,server,hetero}/<machine>/`; each has its own
board and `soc/` directory. Generate a flat manifest from a machine with
`rhetsim-cli <machine.toml> --flatten`.

**Heterogeneous RISC-V PCIe endpoint**

The x86 KVM machine can attach a PCIe endpoint (`1b36:5256`) containing a
4-hart RISC-V SoC. With a prepared inner OS bundle it boots OpenSBI/Linux
inside the endpoint and exposes a virtio-blk function to the outer x86 Linux:

```bash
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd rootfs.cpio \
  -m 512M -smp 2 --riscv-soc --inner-os /path/to/m5d-bundle \
  --riscv-soc-virtio-inner --riscv-soc-iommu \
  --inner-uart-log inner-uart.log --inner-uart-input inner-uart.in \
  -nographic
```

| Flag | Meaning |
|---|---|
| `--riscv-soc` | Attach the heterogeneous PCIe endpoint with a 4-hart RISC-V SoC |
| `--inner-os <dir>` | Boot the inner OpenSBI/Linux bundle (`fw_jump.bin`, `Image`, `inner.dtb`, `initramfs.cpio`) |
| `--inner-uart-log <path>` | Write the inner SoC UART to a file (default: stdout) |
| `--inner-uart-input <fifo>` | Feed host keyboard bytes to the inner UART (needs `--inner-os`) |
| `--riscv-soc-virtio-blk` | Attach the endpoint virtio-blk function backed by SoC SRAM |
| `--riscv-soc-virtio-inner` | Run endpoint block I/O through the inner Linux service |
| `--riscv-soc-iommu` | Attach virtio-iommu + ACPI VIOT and translate endpoint DMA |
| `--riscv-soc-vdpa` | Hand the endpoint to host Linux vDPA (implies inner + iommu) |

The inner console is interactive when `--inner-uart-input` points at a FIFO the
host writes; `--inner-uart-log` mirrors its output. Manifest mode uses the
matching `riscv_soc`, `riscv_soc_inner_os`, `riscv_soc_inner_uart_log`,
`riscv_soc_inner_uart_input`, `riscv_soc_virtio_blk`, `riscv_soc_virtio_inner`,
`riscv_soc_iommu` and `riscv_soc_vdpa` keys. See
[docs/quick-mode.md](./docs/quick-mode.md) for constraints and the vDPA setup.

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
| 05 | Roadmap | [05-roadmap.md](./docs/05-roadmap.md) | [zh-CN](./docs/05-roadmap.zh-CN.md) |
| 06 | Quick Mode and DTB Generation | [quick-mode.md](./docs/quick-mode.md) | [zh-CN](./docs/quick-mode.zh-CN.md) |

## Project Structure

```
rhetsim/
├── crates/                  # Framework core (strictly layered)
│   ├── rhetsim-core/        # L1+L2: traits and abstractions, zero business deps
│   ├── rhetsim-manifest/    # L3: declarative platform description and realizer
│   ├── rhetsim-runtime/     # Scheduler, UnitThread, SimClock, BootSequencer
│   ├── rhetsim-dtb/         # DTB builder from platform manifests
│   ├── rhetsim-fdt/         # FDT tree, DTS printer and /chosen patcher
│   ├── rhetsim-tcg/         # TCG engine: frontend/backend traits, TB cache, Cranelift RISC-V/ARM frontends
│   └── rhetsim-compat/      # L4: QEMU CLI parser and QMP server
├── components/              # Hardware component library
│   ├── cpu/                 # ARM, RISC-V, x86 KVM, Mock
│   ├── intc/                # GICv3, PLIC, CLINT
│   ├── memory/              # DRAM, SRAM, GDDR
│   ├── bus/                 # PCIe host bridge / ECAM
│   ├── io/                  # UART, DMA, Mailbox
│   ├── virtio/              # virtio transport
│   ├── char/ net/ storage/  # virtio-console/rng, virtio-net/blk, disk images
│   ├── cache/ misc/         # cache model, SiFive test finisher
│   └── accel/               # GPGPU, heterogeneous RISC-V SoC
├── platforms/                # Reference machines (embedded/server/hetero)
├── tools/                   # product entry points: rhetsim-cli, rhetsim-dbg (GDB stub)
└── docs/                    # Technical documentation
```

Here `tools/` holds the simulator's product entry points; the dev-platform
repository's `tools/` is optional maintainer tooling instead.

## Contributing

> 🚧 Contributing guidelines are coming soon. See [CONTRIBUTING.md](./CONTRIBUTING.md) for the current placeholder.

We welcome issues, discussions, and pull requests. The project follows standard Rust conventions enforced by `cargo fmt`, `cargo clippy`, and `cargo deny`.

## License

RhetSim is licensed under the [Apache License 2.0](./LICENSE).

Copyright 2026 OpenFunTech. RhetSim is developed in the
[HetWorld Community](https://github.com/hetworld); see [NOTICE](./NOTICE).
