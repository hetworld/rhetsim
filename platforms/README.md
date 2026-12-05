# platforms/

`reference/` contains the **built-in reference platforms**: the canonical
platform descriptions used by the simulator defaults, tests, documentation and
examples. They are not production or vendor platforms. User and vendor
platforms belong in a dev-platform instance or in external configuration; they
may reference or copy these files, or provide their own.

## Layout

```text
reference/
├── embedded/                  # embedded-class machines
│   ├── riscv-virt/            # machine
│   │   ├── machine.toml
│   │   ├── board.toml
│   │   └── soc/
│   │       └── riscv-virt.{toml,dts,dtb}
│   ├── canmv-k230/            # K230 CanMV board (K1: Linux on CPU0)
│   │   ├── machine.toml
│   │   ├── board.toml
│   │   └── soc/
│   │       └── k230.{toml,dts,dtb}
│   ├── k230/
│   │   ├── machine.toml
│   │   ├── board.toml
│   │   └── soc/
│   │       └── c908-full.{toml,dts,dtb}
│   └── visionfive2/
│       ├── machine.toml
│       ├── board.toml
│       └── soc/
│           └── u74.{toml,dts,dtb}
├── server/                    # server-class machines
│   └── riscv-virt-advanced/
│       ├── machine.toml
│       ├── board.toml
│       └── soc/
│           └── riscv-virt-advanced.{toml,dts,dtb}
└── hetero/                    # heterogeneous class
    └── arm-riscv-gpgpu/       # machine
        ├── machine.toml
        ├── board.toml
        └── soc/
            └── arm-riscv-gpgpu.toml
```

The semantic hierarchy is **machine ⊃ board ⊃ soc**:

- `machine.toml` is the physical host: it selects the board and owns the boot
  description (firmware, kernel, initrd, DTB, bootargs).
- `board.toml` is the motherboard: DRAM, external devices and board-side
  address windows. It names the SoC it contains with `soc = "soc/<profile>.toml"`.
- `soc/<profile>.toml` is the chip: CPUs, interrupt controllers and the chip
  address map. The adjacent `.dts`/`.dtb` describe the same SoC profile.

`riscv-virt`, `k230`, `canmv-k230` and `visionfive2` are machine names;
`riscv-virt`, `c908-full`, `k230` and `u74` are the SoC profiles they contain.
`canmv-k230` is the K230 CanMV board with the real K230 map (DRAM at 0x0,
PLIC/CLINT above 4 GiB, UART0/UART3); K1 boots Linux on CPU0. `cpu_profile`
in the SoC layer is the default for CPUs without their own `cpu_type`; the
K230 big core overrides it with `thead-c908-v` (RVV), and each `cpu@N`
node's `riscv,isa` must stay within that CPU's profile. The `k230`
placeholder and visionfive2 profiles reuse the reference virt device map
until vendor board devices are modelled. A machine may contain
multiple SoC profile files under `soc/`, but the reference boards are
deliberately **per machine**, not shared: an embedded board is designed around
its SoC, and a generic "socket" board hides real differences. Reusing a board
across machines is a user-side choice.

## Flat manifests

The flat `Manifest` is a runtime format, not an authoring format. There are no
hand-written flat platform files in `reference/`; generate one from a machine
when a tool needs a single file:

```bash
rhetsim-cli platforms/reference/embedded/riscv-virt/machine.toml --flatten
rhetsim-cli platforms/reference/embedded/riscv-virt/machine.toml \
  --flatten --manifest-out /tmp/riscv-virt.toml
```

The layered machine can also be passed to the simulator directly; the loader
merges machine, board and SoC into the same flat manifest.

## Migration notes

The following files existed before the machine-directory layout and have no
replacement at the same path:

- `embedded/riscv-virt.toml`, `embedded/riscv-virt-u74.toml`,
  `embedded/riscv-virt-c908-full.toml` and `server/riscv-virt-advanced.toml`
  were hand-written flat manifests. Their content now lives in the machine,
  board and SoC layers; regenerate a flat form with `--flatten`.
- `embedded/riscv-virt-c908.{toml,dts,dtb}` (the non-full C908 profile) had no
  reference machine and was removed. `k230` uses the C908-full profile.
- `embedded/riscv-soc.toml` was an unused single-CPU example and was removed.
- `server/aarch64-virt.toml` was an unused standalone ARM manifest and was
  removed.
- `platforms/reference/.gitkeep` was removed; the directory is populated.
- `embedded/linux-rv64imac.config` was removed; the reference kernel config is
  maintained by rhetsim-dev-platform at `env/configs/linux/rv64imac_defconfig`.
