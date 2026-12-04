# Component taxonomy

Components are grouped by their stable architectural role, not by the
transport they happen to use.

| Directory | Role |
|---|---|
| `cpu/` | Instruction-set execution engines (RISC-V, ARM, x86, mock). |
| `bus/` | Concrete interconnect models: PCI/PCIe configuration space, BARs, MSI/MSI-X. |
| `virtio/` | Transport-independent virtio framework: split virtqueues, feature/status handling, virtio-pci transport. Device backends live in their class directories. |
| `net/` | Network devices (virtio-net today, e1000/nvme-style additions later). |
| `storage/` | Block devices and disk image formats (virtio-blk today, NVMe/SCSI later). |
| `char/` | Character devices: virtio-console and virtio-rng backends; the legacy MMIO console device also lives here. |
| `memory/` | RAM/ROM models. |
| `intc/` | Interrupt controllers (CLINT, PLIC, GICv3). |
| `cache/` | Cache models. |
| `accel/` | GPU/accelerator models (DPU planned). |
| `io/` | MMIO I/O controllers and simple peripherals (UART, DMA, mailbox). |
| `misc/` | Platform-specific test helpers (SiFive test finisher). |

## Layering

```text
rhetsim-core
  ├─ MemTarget / GuestMem
  └─ IrqSink / MsiSender
        ↑
rhetsim-bus-pci
        ↑
rhetsim-virtio            (virtqueue + virtio-pci transport)
        ↑
rhetsim-virtio-net / rhetsim-virtio-blk /
rhetsim-virtio-console / rhetsim-virtio-rng
        ↑
rhetsim-cpu-x86           (KVM glue: PIO/MMIO routing, MSI sender,
                           guest-memory adapter)
```

Rules of thumb:

- A bus model belongs in `bus/`; virtio is a device/transport family, not a
  bus, and must not be placed under `bus/`.
- A device backend belongs in its class directory (`net/`, `storage/`,
  `char/`), but shared virtio queue/feature/transport code stays in
  `virtio/`.
- Disk image formats (memory, raw, qcow2 and the COW overlay) live in
  `storage/rhetsim-disk-image`; block device models such as virtio-blk (and
  future virtio-scsi/NVMe) depend on it instead of owning the format code.
- CPU crates may host a device only as temporary glue; reusable device
  models live in component crates with no KVM dependency.
- Add a new category only when its architectural role is durable; do not
  create empty directories.

`rhetsim-io-pcie` and `rhetsim-io-virtio` were moved to
`bus/rhetsim-bus-pci` and `virtio/rhetsim-virtio`, keeping their existing
ECAM and virtio-console APIs available.
