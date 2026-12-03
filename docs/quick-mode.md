# Quick Mode and DTB Generation

`rhetsim-cli` has two entry points over the same manifest, validation and boot
path:

- **Manifest mode** — `rhetsim-cli <manifest.toml> [options]` loads a flat
  manifest or a layered SoC/Board/Machine composition.
- **Quick mode** — QEMU-style flags select a preset, apply overrides, build a
  flat manifest in memory, generate a matching DTB and boot.

## Usage

```bash
rhetsim-cli -machine virt -cpu rv64imac -m 64M -smp 2 \
  -bios fw_jump.bin -kernel Image -initrd initramfs.cpio \
  -append "console=ttyS0 earlycon=sbi" -nographic --steps 200000000
```

| Flag | Meaning |
|---|---|
| `-machine <virt\|advanced\|k230\|visionfive2>` | preset (default `virt`) |
| `-cpu <profile>` | CPU profile; overrides the preset |
| `-m <size>` | DRAM size (`64M`, `128M`, `1G`, …; default 64M) |
| `-smp <n>[,sockets=<n>]` | hart count (default 2); `sockets=S` adds an S-socket cpu-map |
| `-bios`, `-firmware` | OpenSBI/firmware image |
| `-kernel`, `-initrd` | Linux image and initrd |
| `-dtb <path>` | external DTB (default: generated) |
| `-append <args>` | kernel command line |
| `-nographic` | non-interactive UART output |
| `--dtb-out <path>` | write the generated (or patched) DTB |
| `--print-dtb` | print the DTS and exit |
| `--print-manifest` | print the flat manifest and exit |

Existing runtime flags (`--steps`, `--uart-log`, `--no-jit`, `--trace`,
`--log-level`, …) are accepted unchanged.

## Device tree sources

1. **Generated (default)** — `DtbBuilder` synthesizes `/cpus`, `/memory`,
   `/soc` (CLINT, PLIC, UART) and `/chosen` from the manifest. `-cpu`, `-m` and
   `-smp` change the manifest, so the device tree stays in sync.
2. **External (`-dtb`)** — loaded as-is. Quick mode checks it against the
   manifest: CPU count vs `-smp`, memory size vs `-m`, and the presence of
   `/chosen/linux,initrd-start/end` when `-initrd` is used. `-append` patches
   `/chosen/bootargs`.
3. **Embedded in firmware/kernel** — planned. OpenSBI built with
   `FW_FDT_PATH`, or a kernel with a built-in/appended DTB, will be able to
   take precedence over generated/external trees.

Planned precedence: embedded > external > generated.

## Generated nodes

| Node | Source |
|---|---|
| `/cpus/cpu@N` | one per `rhetsim-cpu-riscv`; `riscv,isa` from the CPU profile |
| `/cpus/cpu-map` | socketN/cluster0/coreN per socket when the CPU units declare one; absent otherwise |
| `/memory@base` | `rhetsim-mem-dram` base/size |
| `/soc/clint@base` | `rhetsim-intc-clint`, per-hart software/timer interrupts |
| `/soc/interrupt-controller@base` | `rhetsim-intc-plic`, M/S contexts |
| `/soc/serial@base` | `rhetsim-io-uart`, IRQ 10 |
| `/chosen` | bootargs, stdout-path, initrd placeholders |

`--print-dtb` shows the generated DTS; `--dtb-out` writes the DTB so that the
printed manifest (`--print-manifest`) can be booted in manifest mode.

## CPU sockets

A `rhetsim-cpu-riscv` unit may declare `socket = <id>` in its `[units.config]`
(manifest mode). Either every CPU declares one or none does, and ids must be
contiguous from 0. When present, `DtbBuilder` adds a standard `/cpus/cpu-map`:

- multiple sockets → `cpu-map/socketN/cluster0/coreN`, with each core's `cpu`
  property pointing at its `cpu@N` phandle;
- a single socket → `cpu-map/cluster0/coreN`, the binding's canonical
  single-socket form;
- no `socket` keys → no `cpu-map`, and Linux keeps its flat fallback topology.

Linux maps this hierarchy to `physical_package_id` (socket), `cluster_id` and
`core_id`; the device-tree binding has no die level. Quick mode exposes the same
layout with `-smp <n>,sockets=<n>` (n must be divisible by sockets) and assigns
CPUs to sockets contiguously. Only socket grouping is modelled today: `cores=`
and `threads=` are rejected. A manifest-mode boot that passes an external
`-dtb` keeps that tree; regenerate the DTB (`--dtb-out`) to pick up the
cpu-map.

## x86 KVM mode

`-machine x86-kvm` runs x86 guests on `/dev/kvm` (x86_64 host only). The
`-kernel` argument accepts a flat payload or a Linux bzImage; bzImages use the
32-bit boot protocol, an in-kernel irqchip/PIT and minimal ACPI tables.

```bash
# 2-vCPU Linux bzImage with ACPI and an initramfs
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd initramfs.cpio \
  -m 512M -smp 2 --boot-timeout 30 \
  -append "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr" \
  -nographic

# Flat real-mode payload
rhetsim-cli -machine x86-kvm -kernel payload.bin --mode real16 -nographic
```

- Flat payloads: `--mode real16|protected32|long64`, `--load-addr`, `--entry`,
  `--stack`.
- bzImages: `-smp 1..64`, `-initrd`, `-append`; ACPI is on by default and the
  kernel boots through the in-kernel irqchip and PIT.
- `--boot-timeout <s>` bounds an SMP boot (default 120 s); a guest that powers
  off through ACPI S5 stops earlier.
- `--max-reboots <n>` rebuilds the VM and reboots the guest up to N times on
  an ACPI reset (the default 0 ends the run). The console stdin queue and the
  UART log survive the reboot; disk images are reopened.
- `--virtio-blk <image>` attaches a raw or qcow2 disk image through a modern
  virtio-pci block device; repeat the flag to attach several disks. Raw
  images are written in place (non-empty, a
  multiple of 512 bytes); qcow2 images are opened read-only and guest writes
  go to a sibling `<image>.cow` overlay that persists across runs. An ext4
  rootfs image can boot without an initrd:
  `-append "... root=/dev/vda rw rootwait rootfstype=ext4 init=/init"`.
  `--virtio-net` attaches a virtio-net NIC.
  `--net-backend null` (default) drops all traffic; `loopback` feeds
  transmitted frames back into the RX queue; `socket-connect:HOST:PORT` and
  `socket-listen:HOST:PORT` exchange 32-bit length-prefixed Ethernet frames
  over TCP; `tap[:NAME]` uses a Linux TAP device (requires `CAP_NET_ADMIN`).
- `--virtio-console` attaches a single-port virtio-console (`/dev/hvc0`);
  guest output is mirrored to stdout and host stdin is delivered to the
  receive queue, so `console=hvc0` is interactive. `--virtio-rng` attaches a virtio-rng device
  backed by `/dev/urandom`; the guest needs its virtio-rng driver (built in or
  loaded as a module) to expose `/dev/hwrng`.
- `--uart-log` captures COM1 instead of stdout; `--max-exits` guards flat
  payloads.

Manifest mode uses a `rhetsim-cpu-x86` unit:

```toml
[[units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
backend = "kvm"

[units.config]
memory_size = 536870912
payload = "vmlinuz"        # alias: kernel; flat images also accepted
initrd = "initramfs.cpio"
cmdline = "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr"
vcpus = 2
acpi = true
virtio_blk = ["disk.img"]  # alias: disk; string or array of raw/qcow2 images
virtio_net = true          # alias: net; string "loopback" selects the backend
net_backend = "loopback"   # null, loopback, socket-*, or tap[:NAME]
virtio_console = true      # single-port hvc0, stdin/stdout
virtio_rng = true          # /dev/urandom-backed virtio-rng
console = true
```

Relative paths resolve against the manifest directory. bzImage manifests
default to `--time 10s --quantum 100ms`, so the scheduler hands the guest
uninterrupted execution slices. `mode/load_addr/entry/stack` are flat-payload
only; `vcpus` is bzImage-only.

The model covers COM1 (16550 with IRQ4), the in-kernel PIC/IOAPIC/LAPIC and
PIT, the ACPI PM timer/SMI_CMD, S5 poweroff and the FADT reset register
(0xCF9). A PCI host bridge with the legacy 0xCF8/0xCFC configuration mechanism
and an MCFG/ECAM window hosts modern virtio-pci devices (MSI-X) with 64-bit
BARs: virtio-blk over a raw image file
(persistent writes) or a qcow2 image (read-only base, persisted `<image>.cow`
overlay), both with `VIRTIO_BLK_F_FLUSH`; a virtio-net NIC with a 12-byte
virtio-net header, TX gathering and RX delivery; a single-port virtio-console
that mirrors TX to stdout and receives host stdin; and a virtio-rng device
filled from `/dev/urandom`. The net backend is selected
per device: `null` drops traffic, `loopback` returns transmitted frames to the
RX queue, the `socket-*` modes exchange length-prefixed frames over TCP, and
`tap[:NAME]` bridges to a Linux TAP interface (the interface must be configured
externally and creating it requires `CAP_NET_ADMIN`). Socket and TAP readers
wake the vCPU so RX packets are delivered while the guest is idle. When MSI-X
is disabled (for example with `pci=nomsi`), virtio functions fall back to
INTA# through the ACPI `_PRT`, which routes devices 1-4 to GSIs 17-20. Raw
images are accessed in place and qcow2 overlays are persisted, so an ext4
rootfs on
`/dev/vda` keeps its writes across runs. There is no PCI hotplug or HPET;
qcow2 v2/v3 images (including compressed clusters) must be unencrypted and
self-contained (no backing files). With `--max-reboots N` an ACPI reset
rebuilds the VM and boots the image again (up to N times); otherwise the
reset ends the run. x86 KVM tests skip when `/dev/kvm` is
unavailable.

## Heterogeneous RISC-V SoC endpoint

Quick mode can attach the accelerator-class PCIe endpoint (`1b36:5256`) to the
x86 KVM machine. The endpoint contains a 4-hart RISC-V SoC; `--riscv-soc` alone
exposes its bare-metal job interface and loads the platform firmware image
(`--riscv-soc-firmware` or `RHETSIM_RISCV_SOC_FIRMWARE`), while `--inner-os
<dir>` boots OpenSBI and Linux inside it from a bundle containing
`fw_jump.bin`, `Image`, `inner.dtb` and `initramfs.cpio`.

```bash
rhetsim-cli -machine x86-kvm -kernel vmlinuz -initrd rootfs.cpio \
  -m 512M -smp 2 --riscv-soc --inner-os /path/to/m5d-bundle \
  --riscv-soc-virtio-inner --riscv-soc-iommu \
  --inner-uart-log inner-uart.log --inner-uart-input inner-uart.in \
  -nographic
```

| Flag | Meaning |
|---|---|
| `--riscv-soc` | Attach the PCIe endpoint with a 4-hart RISC-V SoC |
| `--riscv-soc-firmware <path>` | Bare-metal inner SoC firmware (default: `$RHETSIM_RISCV_SOC_FIRMWARE`) |
| `--inner-os <dir>` | Boot the inner OpenSBI/Linux bundle (needs a bzImage payload) |
| `--inner-uart-log <path>` | Write the inner SoC UART to a file (default: stdout) |
| `--inner-uart-input <fifo>` | Feed host keyboard bytes to the inner UART (needs `--inner-os`) |
| `--riscv-soc-virtio-blk` | Attach the endpoint virtio-blk function, backed by SoC SRAM |
| `--riscv-soc-virtio-inner` | Run endpoint block I/O through the inner Linux service (needs `--inner-os`) |
| `--riscv-soc-iommu` | Attach virtio-iommu + ACPI VIOT and translate endpoint DMA (needs a block backend) |
| `--riscv-soc-vdpa` | Hand the endpoint to host Linux vDPA (implies inner + iommu; needs `--inner-os`) |

The inner console becomes interactive when `--inner-uart-input` points at a FIFO
that the host writes: the simulator opens it non-blocking and pushes each byte
into the inner 16550 receive queue. `--inner-uart-log` mirrors the inner UART so
a host-side relay can display it while forwarding keyboard input.

The host vDPA flow is set up from the outer Linux guest: unbind the endpoint
function from `virtio-pci`, load `vdpa.ko`/`vp_vdpa.ko`/`virtio_vdpa.ko`, bind
`vp-vdpa`, run `vdpa dev add name blk0 mgmtdev pci/<bdf>`, and let
`virtio_vdpa` + `virtio_blk` create `/dev/vdb`. The outer rootfs must provide
those modules and the `vdpa` tool.

Manifest mode uses the corresponding `[units.config]` keys:

```toml
riscv_soc = true
riscv_soc_firmware = "hetero.bin"       # bare-metal firmware (or env fallback)
riscv_soc_inner_os = "m5d"              # bundle directory
riscv_soc_inner_uart_log = "inner.log"
riscv_soc_inner_uart_input = "inner.in"
riscv_soc_virtio_blk = true
riscv_soc_virtio_inner = true           # requires riscv_soc_inner_os
riscv_soc_iommu = true                  # requires a block backend
riscv_soc_vdpa = true                   # implies inner + iommu
```

## Limitations

- Presets use the reference virt board device map; `k230` and `visionfive2` are
  SoC compositions, not full board models yet.
- `-smp` must not exceed the guest kernel's `CONFIG_NR_CPUS`. The
  rhetsim-dev-platform kernels carry the platform maximum (64); its
  `scripts/build-smp-kernel.sh` builds the shared benchmark variant with the
  same budget, so any hart count up to 64 works.
- Manifest-mode boots now reject a DTB that describes fewer CPUs than the
  manifest harts (quick mode already requires an external DTB's CPU count to
  equal `-smp`); this prevents silently bringing up fewer Linux harts than the
  simulator runs.
- Quick mode covers DRAM, CLINT, PLIC and UART on the RISC-V presets; RISC-V
  PCIe and heterogeneous topologies use manifest mode. The x86 KVM machine
  exposes virtio-pci and the heterogeneous endpoint through the flags above.
- The heterogeneous endpoint is x86 KVM only and needs a prepared inner OS
  bundle; the vDPA flow additionally needs matching host modules and the `vdpa`
  tool in the outer rootfs.
- x86 KVM requires host `/dev/kvm`; it models COM1, the legacy PIC/IOAPIC/PIT,
  ACPI and a CF8/CFC + MCFG/ECAM PCI host bridge with 64-bit BARs and MSI-X
  virtio devices (INTx fallback through `_PRT`), but not hotplug or HPET. A
  raw or qcow2 ext4 image can be the root
  filesystem; qcow2 writes go to a `<image>.cow` overlay. ACPI resets reboot
  up to `--max-reboots N` times (default 0 ends the run); manifest mode still
  ends the run. virtio-net supports null,
  loopback, TCP socket and TAP backends; TAP needs `CAP_NET_ADMIN` and the
  socket backend has no authentication or QEMU vnet-header support.
  `/dev/hwrng` requires the guest kernel to load its virtio-rng driver.

## Implementation

- `crates/rhetsim-fdt` — generic FDT tree, parser, serializer, DTS printer and
  `/chosen` patcher.
- `crates/rhetsim-platform/src/dtb.rs` — `DtbBuilder` maps a `Manifest` to an
  FDT tree.
- `tools/rhetsim-cli/src/quick.rs` — flag parsing, presets, DTB source
  selection and external-DTB validation.
