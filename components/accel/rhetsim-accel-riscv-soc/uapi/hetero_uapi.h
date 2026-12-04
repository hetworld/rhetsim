/* SPDX-License-Identifier: GPL-2.0 */
/*
 * RhetSim heterogeneous RISC-V SoC PCIe endpoint UAPI.
 *
 * This header is shared by the guest kernel driver, its examples and the
 * user-space ABI assertions. It is the canonical source for the numeric UAPI
 * constants; the device model generates its Rust constants from this header
 * in components/accel/rhetsim-accel-riscv-soc/build.rs.
 *
 * The M1-M3 interface is frozen:
 *   - PCI IDs 1b36:5256 and BAR0 layout;
 *   - shared window at BAR + 0x1000 (0xff000 bytes);
 *   - request/completion rings at window offsets 0x40/0x240;
 *   - HETERO_SUBMIT nr 1 and its 48-byte request.
 * M4 adds the DMA register block, the whitelist, a second MSI-X vector and
 * the job/buffer ioctls without moving any of the old registers.
 */
#ifndef HETERO_UAPI_H
#define HETERO_UAPI_H

#include <linux/types.h>
#include <linux/ioctl.h>

#define HETERO_UAPI_VERSION	2

/*
 * Linux derives a VF's vendor ID from its PF (virtfn->vendor = PF vendor),
 * so the PF uses the virtio vendor ID to let the in-tree virtio-pci driver
 * bind to the virtio-net VFs (VF Device ID 0x1041). The PF's own device ID
 * (0x5256) is outside the modern virtio-pci range, so virtio-pci does not
 * claim the PF; hetero_pci matches vendor/device explicitly.
 */
#define HETERO_PCI_VENDOR_ID	0x1af4
#define HETERO_PCI_DEVICE_ID	0x5256

/* BAR0 layout. */
#define HETERO_BAR_SIZE		0x00100000u
#define HETERO_WINDOW_OFFSET	0x00001000u
#define HETERO_WINDOW_SIZE	0x000ff000u

/* Control registers. */
#define HETERO_REG_MAGIC	0x00
#define HETERO_REG_VERSION	0x04
#define HETERO_REG_DOORBELL	0x08
#define HETERO_REG_STATUS	0x0c
#define HETERO_REG_HART_COUNT	0x10
#define HETERO_REG_FEATURES	0x14

#define HETERO_MAGIC		0x52534f43u	/* "RSOC" */
#define HETERO_VERSION_M3	1
#define HETERO_VERSION_M4	2
#define HETERO_VERSION_M5	3

#define HETERO_FEATURE_WINDOW		(1u << 0)
#define HETERO_FEATURE_RING		(1u << 1)
#define HETERO_FEATURE_DMA		(1u << 2)
#define HETERO_FEATURE_WHITELIST	(1u << 3)
#define HETERO_FEATURE_DMA_MSIX		(1u << 4)
#define HETERO_FEATURE_INNER_INFO	(1u << 5)
#define HETERO_FEATURE_INNER_JOB	(1u << 6)
#define HETERO_FEATURE_SRIOV		(1u << 7)
#define HETERO_FEATURES_M4		0x0000003fu
#define HETERO_FEATURES_M5		0x000000ffu

/* Device status register bits. */
#define HETERO_DEVICE_STATUS_RUNNING	(1u << 0)
#define HETERO_DEVICE_STATUS_DONE	(1u << 1)

/* Shared-window ring (M3). */
#define HETERO_WIN_DONE		0x00	/* u64 "RSOD" when firmware is up */
#define HETERO_WIN_ECHO		0x08	/* u64 host doorbell echo */
#define HETERO_WIN_STATUS	0x0c
#define HETERO_WIN_HARTS	0x10	/* u64 per-hart ready slots */
#define HETERO_WIN_REQ_HEAD	0x30
#define HETERO_WIN_REQ_TAIL	0x34
#define HETERO_WIN_CMP_TAIL	0x3c
#define HETERO_WIN_REQ_RING	0x40
#define HETERO_WIN_CMP_RING	0x240
#define HETERO_WIN_REQ_ENTRY	32
#define HETERO_WIN_CMP_ENTRY	16
#define HETERO_WIN_RING_ENTRIES	16
#define HETERO_DONE_MAGIC	0x52534f44ull	/* "RSOD" */
#define HETERO_HART_COUNT	4

/* DMA register block. */
#define HETERO_REG_DMA_ID		0x100
#define HETERO_REG_DMA_VERSION		0x104
#define HETERO_REG_DMA_CAPS		0x108
#define HETERO_REG_DMA_HOST_ADDR	0x110
#define HETERO_REG_DMA_INNER_ADDR	0x118
#define HETERO_REG_DMA_LEN		0x120
#define HETERO_REG_DMA_OP		0x124
#define HETERO_REG_DMA_CTRL		0x128
#define HETERO_REG_DMA_STATUS		0x12c
#define HETERO_REG_DMA_SEQ		0x130
#define HETERO_REG_DMA_XFERRED		0x134
#define HETERO_REG_DMA_ERR_ADDR		0x138
#define HETERO_REG_DMA_INNER_BASE	0x140
#define HETERO_REG_DMA_INNER_SIZE	0x148

#define HETERO_DMA_ID			0x444d4131u	/* "DMA1" */
#define HETERO_DMA_VERSION		1
#define HETERO_DMA_CAPS_HAS_READ	(1u << 0)
#define HETERO_DMA_CAPS_HAS_WRITE	(1u << 1)
#define HETERO_DMA_CAPS_FLAGS_SHIFT	8
#define HETERO_DMA_CAPS_FLAG_ABSOLUTE_INNER	(1u << 0)
#define HETERO_DMA_CAPS_FLAG_WHITELIST		(1u << 1)
#define HETERO_DMA_CAPS_FLAG_COMPLETION_MSIX	(1u << 2)
#define HETERO_DMA_CAPS_FLAG_ASYNC		(1u << 3)
#define HETERO_DMA_CAPS_MAX_IN_FLIGHT_SHIFT	16
#define HETERO_DMA_CAPS_INNER_SIZE_SHIFT	32

#define HETERO_DMA_OP_COPY_H2D	0
#define HETERO_DMA_OP_COPY_D2H	1

#define HETERO_DMA_CTRL_START	(1u << 0)	/* W1, reads as 0 */
#define HETERO_DMA_CTRL_IRQ_EN	(1u << 1)

#define HETERO_DMA_STATUS_BUSY	(1u << 0)
#define HETERO_DMA_STATUS_DONE	(1u << 1)
#define HETERO_DMA_STATUS_ERROR	(1u << 2)
#define HETERO_DMA_STATUS_CODE_SHIFT	16
#define HETERO_DMA_STATUS_CODE(s)	(((s) >> HETERO_DMA_STATUS_CODE_SHIFT) & 0xffu)

/* Inner job queue block (M5). */
#define HETERO_REG_JOB_ID		0x150
#define HETERO_REG_JOB_VERSION		0x154
#define HETERO_REG_JOB_CAPS		0x158
#define HETERO_REG_JOB_QUEUE_BASE	0x160
#define HETERO_REG_JOB_QUEUE_SIZE	0x168
#define HETERO_REG_JOB_QUEUE_COUNT	0x16c
#define HETERO_REG_JOB_DOORBELL		0x170

#define HETERO_JOB_ID			0x4a4f4231u	/* "JOB1" */
#define HETERO_JOB_VERSION		1
#define HETERO_JOB_CAP_CHECKSUM64	(1u << 0)
#define HETERO_JOB_CAP_COPY64		(1u << 1)
#define HETERO_JOB_QUEUES		4
#define HETERO_JOB_QUEUE_ENTRIES	16
#define HETERO_JOB_DESC_BYTES		64
#define HETERO_JOB_CMP_BYTES		32
#define HETERO_JOB_QUEUE_STRIDE		0x800
#define HETERO_JOB_QUEUE_SIZE		(HETERO_JOB_QUEUES * HETERO_JOB_QUEUE_STRIDE)
#define HETERO_WIN_JOB_QUEUES		0x00080000u
#define HETERO_JOB_QUEUE_TAIL		0x00
#define HETERO_JOB_QUEUE_HEAD		0x04
#define HETERO_JOB_QUEUE_CMP_TAIL	0x08
#define HETERO_JOB_QUEUE_DESC		0x40
#define HETERO_JOB_QUEUE_CMP		0x440
#define HETERO_JOB_OP_CHECKSUM64	1
#define HETERO_JOB_OP_COPY64		2
#define HETERO_JOB_MAX_BATCH		16

/* D1: SR-IOV PF/VF mailbox (PF writes a command addressed to a VF). */
#define HETERO_REG_MBOX_CMD	0x180
#define HETERO_REG_MBOX_STATUS	0x184
#define HETERO_REG_MBOX_RX	0x188

#define HETERO_MBOX_OP_PING	0
#define HETERO_MBOX_OP_QUERY	1
#define HETERO_MBOX_OP_RESET	2

#define HETERO_MBOX_STATUS_ACK	(1u << 0)
#define HETERO_MBOX_STATUS_ERROR	(1u << 1)

#define HETERO_MBOX_VF_SHIFT		8
#define HETERO_MBOX_PAYLOAD_SHIFT	16

/* DMA must not overwrite this metadata/queue region. */
#define HETERO_RESERVED_HEAD_BYTES	0x1000

/* IOMMU-lite whitelist: 64 slots of 24 bytes. */
#define HETERO_REG_WHITELIST		0x200
#define HETERO_WHITELIST_SLOTS		64
#define HETERO_WHITELIST_ENTRY		24
#define HETERO_WHITELIST_BYTES		(HETERO_WHITELIST_SLOTS * HETERO_WHITELIST_ENTRY)
#define HETERO_WL_VALID			(1u << 0)
#define HETERO_WL_HOST_READ		(1u << 1)	/* H2D source */
#define HETERO_WL_HOST_WRITE		(1u << 2)	/* D2H destination */

/* MSI-X: vector 0 ring/doorbell, vector 1 DMA/job completion. */
#define HETERO_MSIX_TABLE_OFFSET	0x800
#define HETERO_MSIX_PBA_OFFSET		0x900
#define HETERO_MSIX_VECTORS		2
#define HETERO_MSIX_RING_VECTOR		0
#define HETERO_MSIX_DMA_VECTOR		1
#define HETERO_MSIX_COMPLETION_VECTOR	HETERO_MSIX_DMA_VECTOR

/* Device/UAPI status codes returned in jobs and the legacy request. */
#define HETERO_STATUS_OK		0
#define HETERO_STATUS_EINVAL		1
#define HETERO_STATUS_EOPNOTSUPP	2
#define HETERO_STATUS_ENOREG		3
#define HETERO_STATUS_ERANGE		4
#define HETERO_STATUS_EIO		5
#define HETERO_STATUS_ENODEV		6

#define HETERO_IOC_MAGIC	'H'

/* Legacy M3 request: 48 bytes, ioctl nr 1. Keep this layout frozen. */
struct hetero_req {
	__u64 op;
	__u64 a;
	__u64 b;
	__u64 c;
	__u64 result;
	__u64 status;
};

/* Device/features returned by HETERO_GET_VERSION. */
struct hetero_version {
	__u32 uapi_version;
	__u32 device_version;
	__u32 features;
	__u32 whitelist_slots;
	__u64 inner_base;
	__u64 inner_size;
	__u32 msix_vectors;
	__u32 reserved;
};

/*
 * Driver-allocated coherent buffer. On ALLOC, size is input and the other
 * fields are output. The buffer is registered read/write in the whitelist;
 * mmap() it with mmap_offset to access the same bytes as the device.
 * FREE takes id; the mapping may stay alive until close.
 */
struct hetero_buffer {
	__u64 id;
	__u64 size;
	__u64 dma_addr;
	__u64 mmap_offset;
};

/*
 * Optional user-page registration (M4 experimental only). The driver pins
 * pages, accepts physically contiguous ranges, and returns id; otherwise it
 * returns -EOPNOTSUPP. This is not used by the M4 smoke test.
 */
struct hetero_dma_region {
	__u64 dma_addr;
	__u64 size;
	__u32 flags;
	__u32 id;
};

#define HETERO_DMA_REGION_READ		(1u << 0)
#define HETERO_DMA_REGION_WRITE		(1u << 1)
#define HETERO_DMA_REGION_CONTIGUOUS	(1u << 2)

/*
 * Generic M4 job. Only COPY_H2D/COPY_D2H are implemented.
 *
 * COPY_H2D: src_id is a host buffer, src_off is an offset inside it;
 *           dst_off is relative to the inner DMA base.
 * COPY_D2H: src_off is relative to the inner DMA base; dst_id is a host
 *           buffer, dst_off is an offset inside it.
 *
 * status/xferred/err_addr/seq are device results. status is a
 * HETERO_STATUS_* code (0 is success); err_addr is a guest physical address
 * for host-side errors and an inner absolute address otherwise.
 */
struct hetero_job {
	__u32 op;
	__u32 flags;
	__u32 src_id;
	__u32 dst_id;
	__u64 src_off;
	__u64 dst_off;
	__u64 len;
	__u64 cookie;
	__u64 status;
	__u64 xferred;
	__u64 err_addr;
	__u32 seq;
	__u32 reserved;
};

#define HETERO_JOB_OP_COPY_H2D	0
#define HETERO_JOB_OP_COPY_D2H	1

/* Legacy ring batch: up to all 16 ring entries, one doorbell. */
struct hetero_batch {
	__u32 count;
	__u32 reserved;
	__u64 cookie;
	struct hetero_req reqs[HETERO_WIN_RING_ENTRIES];
};

/* M5 inner job engine. Queue offsets are relative to inner_base. */
struct hetero_job_info {
	__u32 uapi_version;
	__u32 job_version;
	__u32 queues;
	__u32 ring_entries;
	__u64 queue_base;
	__u64 queue_size;
	__u64 caps;
	__u32 completion_vector;
	__u32 reserved;
};

struct hetero_inner_job {
	__u64 src_off;
	__u64 dst_off;
	__u64 len;
	__u64 cookie;
	__u64 result;
	__u32 op;
	__u32 flags;
	__u32 queue;
	__u32 status;
	__u32 worker;
	__u32 seq;
	__u64 reserved;
};

struct hetero_inner_batch {
	__u32 count;
	__u32 reserved;
	__u64 cookie;
	struct hetero_inner_job jobs[HETERO_JOB_MAX_BATCH];
};

#define HETERO_SUBMIT		_IOWR(HETERO_IOC_MAGIC, 1, struct hetero_req)
#define HETERO_GET_VERSION	_IOWR(HETERO_IOC_MAGIC, 2, struct hetero_version)
#define HETERO_BUFFER_ALLOC	_IOWR(HETERO_IOC_MAGIC, 3, struct hetero_buffer)
#define HETERO_BUFFER_FREE	_IOW(HETERO_IOC_MAGIC, 4, struct hetero_buffer)
#define HETERO_DMA_REGISTER	_IOWR(HETERO_IOC_MAGIC, 5, struct hetero_dma_region)
#define HETERO_DMA_UNREGISTER	_IOW(HETERO_IOC_MAGIC, 6, struct hetero_dma_region)
#define HETERO_DMA_SUBMIT	_IOWR(HETERO_IOC_MAGIC, 7, struct hetero_job)
#define HETERO_JOB_SUBMIT	HETERO_DMA_SUBMIT
#define HETERO_SUBMIT_BATCH	_IOWR(HETERO_IOC_MAGIC, 8, struct hetero_batch)
#define HETERO_INNER_SUBMIT	_IOWR(HETERO_IOC_MAGIC, 9, struct hetero_inner_job)
#define HETERO_INNER_SUBMIT_BATCH \
				_IOWR(HETERO_IOC_MAGIC, 10, struct hetero_inner_batch)
#define HETERO_GET_JOB_INFO	_IOWR(HETERO_IOC_MAGIC, 11, struct hetero_job_info)

#endif /* HETERO_UAPI_H */
