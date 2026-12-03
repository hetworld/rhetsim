# platforms/

`reference/` contains the **built-in reference platforms**: the canonical
platform descriptions used by the simulator defaults, tests, documentation and
examples. They are not production or vendor platforms. User and vendor
platforms belong in a dev-platform instance or in external configuration; they
may reference or copy these files, or provide their own.

## Layout

```text
reference/
├── embedded/     rv64imac / U74 / C908 reference platforms and kernel config
├── server/       server-class platforms (RV64GC Ubuntu, aarch64 virt)
├── hetero/       heterogeneous compositions (CPU + accelerator)
└── topology/     layered Machine / Board / SoC compositions
```

`embedded/` holds the flat 2-hart `riscv-virt`, `riscv-virt-u74`,
`riscv-virt-c908`, `riscv-virt-c908-full` manifests with their DTS/DTB, plus
`riscv-soc.toml` and the `linux-rv64imac.config` kernel configuration.
`server/` holds `riscv-virt-advanced` (RV64GC, Ubuntu server image) and
`aarch64-virt.toml`.

## Layered topology

`topology/` is the authoring form for physical machines. Each machine has a
self-contained directory:

```text
topology/<machine>/
├── machine.toml   # the physical host: boot, DTB, selects a board
├── board.toml     # the motherboard: DRAM, external devices, SoC socket
└── soc.toml       # the chip: CPUs, interrupt controllers, chip address map
```

The semantic hierarchy is **machine ⊃ board ⊃ soc**: a machine contains a
board, and the board contains its SoC. `machine.toml` selects `board.toml`;
`board.toml` selects `soc.toml`. The loader merges the three layers into the
flat `Manifest` the simulator consumes.

Built-in reference boards are deliberately **per machine**, not shared: an
embedded board is designed around its SoC, and a generic "socket" board hides
real differences (DRAM size, external devices, address windows). Reusing a
board across machines is a user-side choice: a user platform may point several
machines at the same board file, but the in-tree reference set does not.

The flat `embedded/*.toml` and `server/*.toml` manifests remain the
compatibility fixtures and the runtime inputs used by existing instances.
The layered machines must resolve to the same flat content; the topology tests
compare them.

## Paths

A machine's `[boot] dtb` is relative to its own directory, so it points into
the class directory:

```toml
# topology/riscv-virt/machine.toml
[boot]
dtb = "../../embedded/riscv-virt.dtb"

# topology/riscv-virt-advanced/machine.toml
[boot]
dtb = "../../server/riscv-virt-advanced.dtb"
```
