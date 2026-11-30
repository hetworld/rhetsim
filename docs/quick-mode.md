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
| `-smp <n>` | hart count (default 2) |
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
| `/memory@base` | `rhetsim-mem-dram` base/size |
| `/soc/clint@base` | `rhetsim-intc-clint`, per-hart software/timer interrupts |
| `/soc/interrupt-controller@base` | `rhetsim-intc-plic`, M/S contexts |
| `/soc/serial@base` | `rhetsim-io-uart`, IRQ 10 |
| `/chosen` | bootargs, stdout-path, initrd placeholders |

`--print-dtb` shows the generated DTS; `--dtb-out` writes the DTB so that the
printed manifest (`--print-manifest`) can be booted in manifest mode.

## Limitations

- Presets use the reference virt board device map; `k230` and `visionfive2` are
  SoC compositions, not full board models yet.
- `-smp` must not exceed the guest kernel's `CONFIG_NR_CPUS`; the stock
  dev-platform kernel boots two harts. `scripts/build-smp-kernel.sh` in
  rhetsim-dev-platform builds a shared `CONFIG_NR_CPUS=8` variant for the
  4/8-hart quick-mode boot tests and benchmark.
- Manifest-mode boots now reject a DTB that describes fewer CPUs than the
  manifest harts (quick mode already requires an external DTB's CPU count to
  equal `-smp`); this prevents silently bringing up fewer Linux harts than the
  simulator runs.
- Quick mode covers DRAM, CLINT, PLIC and UART. PCIe, virtio, reset/power buses
  and heterogeneous topologies use manifest mode.

## Implementation

- `crates/rhetsim-fdt` — generic FDT tree, parser, serializer, DTS printer and
  `/chosen` patcher.
- `crates/rhetsim-platform/src/dtb.rs` — `DtbBuilder` maps a `Manifest` to an
  FDT tree.
- `tools/rhetsim-cli/src/quick.rs` — flag parsing, presets, DTB source
  selection and external-DTB validation.
