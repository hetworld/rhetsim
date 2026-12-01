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

## Inner job dataplane (M5)

The device exposes four inner queues, one per hart, at shared-window offset
`0x80000` (stride `0x800`, 16 descriptors of 64 bytes and 16 completions of
32 bytes each). The region ends at `0x82000`; DMA rejects any inner range
overlapping it or the legacy metadata page at `0x1000`. Use higher offsets
for job data (the example stages 1 MiB at inner offset `0x100000`).

`HETERO_GET_JOB_INFO` (nr 11) returns the queue base/size, queue count, ring
entry count, operation caps and the shared completion vector (vector 1).

`HETERO_INNER_SUBMIT` (nr 9) takes `struct hetero_inner_job`; offsets are
relative to `inner_base`:

```c
job->op = HETERO_JOB_OP_CHECKSUM64;  /* or HETERO_JOB_OP_COPY64 */
job->queue = 0;                      /* 0..3, one hart each */
job->src_off = 0x100000;
job->dst_off = 0;                    /* COPY64 destination */
job->len = 256 * 1024;               /* multiple of 8 */
ioctl(fd, HETERO_INNER_SUBMIT, job);
```

The driver writes the descriptor, publishes the queue tail, rings the queue
doorbell and waits for the completion tail (vector 1 wake plus a 5 s polling
fallback). It fills `result`, `status`, `worker` (the actual hart id) and
`seq`. `HETERO_INNER_SUBMIT_BATCH` (nr 10) takes up to 16 jobs; a batch that
spreads one job per queue runs on all four harts and rings the shared
completion vector once per drained queue.

CHECKSUM64 sums the u64 words in `[src_off, src_off+len)`. COPY64 copies
inner-to-inner (memmove semantics). Both require 8-byte-aligned offsets/len
and ranges inside the DMA-safe area; invalid descriptors still complete with
`HETERO_STATUS_EINVAL`/`ERANGE`/`EOPNOTSUPP`, so the queue keeps moving. The
firmware polls the inner PLIC pending word and lowers each source after
acking; it does not use claim/complete.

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
./hetero-test inner   # 4-queue batch checksum + COPY64 + D2H compare
```

Markers are stable and used by `scripts/tests/x86-smoke.sh`:
`HETERO_GET_VERSION_OK`, `HETERO_BUFFER_ALLOC_OK`, `HETERO_DMA_H2D_OK`,
`HETERO_DMA_D2H_OK`, `HETERO_DMA_MATCH`, `HETERO_DMA_STATUS=0`,
`HETERO_DMA_MSIX_OK`, `HETERO_BATCH_OK`, `HETERO_GET_JOB_INFO_OK`,
`HETERO_INNER_H2D_OK`, `HETERO_INNER_BATCH_OK`, `HETERO_INNER_CHECKSUM_OK`,
`HETERO_INNER_WORKERS=0xf`, `HETERO_INNER_SUBMIT_OK`,
`HETERO_INNER_COPY_OK`, `HETERO_INNER_MATCH`, `HETERO_INNER_STATUS=0`,
`HETERO_INNER_MSIX_OK`, plus the M3 markers.

## Limits

- One in-flight DMA job and one ring/inner batch at a time (driver mutex;
  the DMA engine has one slot). A batch can run up to four inner jobs in
  parallel, one per hart queue.
- DMA and inner-job completions share MSI-X vector 1; the handler wakes both
  wait queues and each path rechecks its own SEQ/completion tail.
- No address translation, ATS, SR-IOV or VFIO. The whitelist is a guard rail.
- `/dev/hetero` is exclusive. Hot-unbinding the PCI function while it is open
  or mapped is not supported; reboot the VM to reset the endpoint.
- The inner DMA area excludes the first 1 MiB of the SoC DRAM (firmware and
  stack), the legacy metadata page at inner offset 0, and the job queue
  region at `0x80000..0x82000`. Start DMA above those ranges.
- The shared-window mmap exposes the queue metadata to user space; only the
  exclusive `/dev/hetero` owner is expected to touch it.
