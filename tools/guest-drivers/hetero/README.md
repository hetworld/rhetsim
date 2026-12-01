# Heterogeneous RISC-V SoC guest driver

`/dev/hetero` drives the RhetSim PCIe endpoint (`1b36:5256`) that embeds a
four-hart bare-metal RV64 SoC. The package is part of the rhetsim tree so the
UAPI and the device model stay in lockstep:

```text
hetero_uapi.h          BAR/ring/DMA/whitelist/ioctl ABI
hetero_pci.c           out-of-tree PCI driver (hetero_pci.ko)
examples/hetero-test.c statically linked guest example
tests/uapi_assert.c    compile-time ABI checks
Makefile
```

## Building

The dev-platform script copies this directory to a content-addressed cache and
builds there. Never build in `repos/` or an instance worktree:

```text
scripts/build-hetero-driver.sh --example-only
scripts/build-hetero-driver.sh
```

The first form builds `hetero-test` and `uapi_assert` only. The second also
builds `hetero_pci.ko` with the guest kernel headers. `HETERO_CC` and `KDIR`
override the compiler and kernel build directory; `--allow-missing-headers`
downgrades a missing header tree to a skip (the default is fail-fast).

Manual build from a copy of this directory:

```text
make KDIR=/lib/modules/$(uname -r)/build
```

## Loading

```text
insmod hetero_pci.ko
ls -l /dev/hetero
```

The endpoint needs MSI-X. The driver requests two vectors (vector 0: ring and
doorbell, vector 1: DMA completion). If the device only offers one vector it
falls back to one and DMA completion is polled. A device without the M4
features still supports the M3 ring and window interfaces; the DMA/buffer
ioctls return `-EOPNOTSUPP`.

The device starts its firmware when the VM boots; `/dev/hetero` is also
available through a PCI endpoint.

## Legacy ring (M3, frozen)

`HETERO_SUBMIT` (ioctl nr 1) takes `struct hetero_req` (48 bytes) and executes
the firmware mailbox op:

- `op == 1`: `result = a + b`
- `op == 2`: sum `b` u64 words at shared-window byte offset `a`

`mmap(fd, ..., 0x1000, ..., 0)` maps the 0xff000-byte shared window at BAR +
0x1000. `HETERO_SUBMIT_BATCH` (nr 8) submits up to 16 requests with one
doorbell and one completion wait.

## Coherent buffers and jobs (M4)

`HETERO_GET_VERSION` reports the device version, feature bits, the DMA-safe
inner base/size and the MSI-X vector count.

`HETERO_BUFFER_ALLOC` allocates a `dma_alloc_coherent` buffer (maximum 8 live
buffers, 16 MiB each, page-aligned) and registers its whole range in the
endpoint whitelist as read/write. The returned `mmap_offset` maps the same
coherent bytes into user space:

```c
struct hetero_buffer buf = { .size = 128 * 1024 };
ioctl(fd, HETERO_BUFFER_ALLOC, &buf);
void *p = mmap(NULL, buf.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
               buf.mmap_offset);
```

`HETERO_DMA_SUBMIT` (alias `HETERO_JOB_SUBMIT`) takes `struct hetero_job`.
M4 supports only `COPY_H2D` and `COPY_D2H`; offsets are relative to the
buffer for the host side and relative to `inner_base` for the inner side:

```c
/* buffer -> inner_base + 0x10000 */
job.op = HETERO_JOB_OP_COPY_H2D;
job.src_id = buf.id;
job.src_off = 0;
job.dst_off = 0x10000;
job.len = buf.size;

/* inner_base + 0x10000 -> buffer */
job.op = HETERO_JOB_OP_COPY_D2H;
job.src_off = 0x10000;
job.dst_id = buf.id;
job.dst_off = 0;
job.len = buf.size;
```

The ioctl waits for the completion interrupt (or polls with a 5 s timeout) and
fills `status`, `xferred`, `err_addr` and `seq`. `status == 0` means success;
otherwise it is a `HETERO_STATUS_*` code. `err_addr` is a guest physical
address for host-side errors and an inner absolute address otherwise.

`HETERO_BUFFER_FREE` invalidates the whitelist slot immediately and releases
the coherent allocation after all VMAs are closed.

`HETERO_DMA_REGISTER`/`UNREGISTER` are reserved for an optional physically
contiguous user-page path and currently return `-EOPNOTSUPP`; use buffers.

## Whitelist semantics

The whitelist is an allow-list, not a translating IOMMU. Each of the 64 slots
holds `{base, len, flags}`; a transfer is accepted only if the complete host
range lies inside one slot with the direction flag:

- H2D needs `HETERO_WL_HOST_READ`;
- D2H needs `HETERO_WL_HOST_WRITE`.

The device also bounds host ranges by guest RAM size and inner ranges by the
DMA-safe area (`inner_base .. inner_base + inner_size`, which excludes the
firmware code and stack).

## Example

```text
./hetero-test ring    # no driver needed; sysfs resource0 + shared ring
./hetero-test ioctl   # legacy ioctl + window mmap
./hetero-test dma     # alloc/mmap, H2D, D2H, compare
./hetero-test batch   # three ring requests in one batch
```

Markers are stable and used by `scripts/tests/x86-smoke.sh`:
`HETERO_GET_VERSION_OK`, `HETERO_BUFFER_ALLOC_OK`, `HETERO_DMA_H2D_OK`,
`HETERO_DMA_D2H_OK`, `HETERO_DMA_MATCH`, `HETERO_DMA_STATUS=0`,
`HETERO_DMA_MSIX_OK`, `HETERO_BATCH_OK`, plus the M3 markers.

## Limits

- One in-flight DMA job and one ring batch at a time (driver mutex; device has
  one job slot).
- No address translation, ATS, SR-IOV or VFIO. The whitelist is a guard rail.
- `/dev/hetero` is exclusive. Hot-unbinding the PCI function while it is open
  or mapped is not supported; reboot the VM to reset the endpoint.
- The inner DMA area excludes the first 1 MiB of the SoC DRAM (firmware and
  stack). The shared-window ring metadata lives at its start, so start DMA
  offsets above the ring area (the example uses 0x10000).
