//! BAR0 register and protocol constants shared by the device, MSI-X and DMA
//! modules. This file mirrors `tools/guest-drivers/hetero/hetero_uapi.h`.
//! Some offsets are consumed by tests or the C header and stay here as the
//! single source of truth.

#![allow(dead_code)]

pub const VENDOR_ID: u16 = 0x1b36;
pub const DEVICE_ID: u16 = 0x5256;
pub const HART_COUNT: usize = 4;

pub(crate) const CLASS_CODE: u32 = 0x000b_4000; // co-processor
pub(crate) const BAR_SIZE: u32 = 0x10_0000; // 1 MiB
pub(crate) const WINDOW_OFFSET: u64 = 0x1000;
pub(crate) const SHARED_WINDOW_SIZE: u64 = BAR_SIZE as u64 - WINDOW_OFFSET;

pub const INNER_DRAM_BASE: u64 = 0x8000_0000;
pub(crate) const INNER_DRAM_SIZE: usize = 16 * 1024 * 1024;
/// The OpenSBI/Linux mode needs room for the firmware, kernel, DTB and initrd.
pub const INNER_OS_DRAM_SIZE: usize = 64 * 1024 * 1024;
/// OpenSBI `fw_jump` load address (built with `FW_JUMP_ADDR=0x80200000`).
pub const INNER_OS_FW_ADDR: u64 = INNER_DRAM_BASE;
/// The Linux `Image` is jumped to at the fixed OpenSBI payload address.
pub const INNER_OS_KERNEL_ADDR: u64 = INNER_DRAM_BASE + 0x20_0000;
/// OpenSBI's generic `FW_JUMP_FDT_OFFSET` relocation target.
pub const INNER_OS_DTB_ADDR: u64 = INNER_DRAM_BASE + 0x220_0000;
pub const INNER_OS_INITRD_ADDR: u64 = INNER_DRAM_BASE + 0x300_0000;
pub(crate) const SHARED_WINDOW_BASE: u64 = INNER_DRAM_BASE + 0x10_0000;
pub(crate) const SHARED_DRAM_OFFSET: u64 = SHARED_WINDOW_BASE - INNER_DRAM_BASE;
pub(crate) const DOORBELL_BASE: u64 = 0x9100_0000;
pub(crate) const DOORBELL_SIZE: u64 = 0x1000;

/// Inner CLINT used by OpenSBI for IPIs and timers.
pub(crate) const CLINT_BASE: u64 = 0x9000_0000;
/// Inner UART used by OpenSBI and the Linux console.
pub(crate) const UART_BASE: u64 = 0x9300_0000;
pub(crate) const UART_PLIC_IRQ: u32 = 10;

/// Endpoint-local SRAM backing the virtio-blk function.
pub const VIRTIO_SRAM_BASE: u64 = 0x9400_0000;
pub const VIRTIO_SRAM_SIZE: usize = 16 * 1024 * 1024;

/// Outer guest RAM mapped into the inner SoC for the vDPA-style service.
pub const HOST_WINDOW_BASE: u64 = 0x9800_0000;
/// Shared-window offsets used by the M5-D host/inner command protocol.
pub const M5D_CMD_OFFSET: u64 = 0xc0000;
pub const M5D_CMP_OFFSET: u64 = 0xc1000;
pub const M5D_READY_OFFSET: u64 = 0xc2000;
pub const M5D_MAX_DESCS: usize = 16;
pub const M5D_READY_MAGIC: u64 = 0x4d35_4452; // "M5DR"
pub const M5D_VERSION: u32 = 1;

/// Inner PLIC used for queue/legacy doorbell wakeups and the OS UART.
pub(crate) const PLIC_BASE: u64 = 0x9200_0000;
pub(crate) const PLIC_SIZE: u64 = 0x40_0000;
pub(crate) const PLIC_SOURCES: usize = 64;
pub(crate) const PLIC_CONTEXTS: usize = 8;
pub(crate) const PLIC_QUEUE_SOURCE: u32 = 1;
pub(crate) const PLIC_LEGACY_SOURCE: u32 = 5;

/// Inner doorbell-page offsets used by the firmware.
pub(crate) const INNER_DOORBELL_RING_MSI: u64 = 0x00;
pub(crate) const INNER_DOORBELL_COMPLETION_MSI: u64 = 0x04;
pub(crate) const INNER_DOORBELL_HOST_VALUE: u64 = 0x08;
pub(crate) const INNER_DOORBELL_QUEUE_ACK: u64 = 0x20;
pub(crate) const INNER_DOORBELL_LEGACY_ACK: u64 = 0x30;

pub(crate) const MAGIC: u32 = 0x5253_4f43; // "RSOC"
pub(crate) const VERSION: u32 = 3;
pub(crate) const DONE_MAGIC: u64 = 0x5253_4f44; // "RSOD"
pub(crate) const FEATURES_INNER_JOB: u32 = 1 << 6;
pub(crate) const HOST_DOORBELL_OFFSET: u64 = 0x08;
pub(crate) const REQ_HEAD_OFFSET: u64 = 0x30;
pub(crate) const REQ_TAIL_OFFSET: u64 = 0x34;
pub(crate) const CMP_TAIL_OFFSET: u64 = 0x3c;
pub(crate) const REQ_RING_OFFSET: u64 = 0x40;
pub(crate) const CMP_RING_OFFSET: u64 = 0x240;
pub(crate) const REQ_ENTRY_BYTES: u64 = 32;
pub(crate) const CMP_ENTRY_BYTES: u64 = 16;
pub(crate) const STATUS_OFFSET: u64 = 0x0c;
pub(crate) const HART_COUNT_OFFSET: u64 = 0x10;
pub(crate) const FEATURES_OFFSET: u64 = 0x14;
pub(crate) const FEATURES: u32 = 0x3f | FEATURES_INNER_JOB;

pub(crate) const MSIX_TABLE_OFFSET: u64 = 0x800;
pub(crate) const MSIX_PBA_OFFSET: u64 = 0x900;
pub(crate) const MSIX_VECTORS: usize = 2;
pub(crate) const MSIX_TABLE_BYTES: usize = MSIX_VECTORS * 16;
/// MSI-X Message Control: table size minus one, in the low 11 bits.
pub(crate) const MSIX_TABLE_SIZE_FIELD: u16 = (MSIX_VECTORS as u16) - 1;

// ── DMA register block ─────────────────────────────────────────────────

pub(crate) const DMA_ID_OFFSET: u64 = 0x100;
pub(crate) const DMA_VERSION_OFFSET: u64 = 0x104;
pub(crate) const DMA_CAPS_OFFSET: u64 = 0x108;
pub(crate) const DMA_HOST_ADDR_OFFSET: u64 = 0x110;
pub(crate) const DMA_INNER_ADDR_OFFSET: u64 = 0x118;
pub(crate) const DMA_LEN_OFFSET: u64 = 0x120;
pub(crate) const DMA_OP_OFFSET: u64 = 0x124;
pub(crate) const DMA_CTRL_OFFSET: u64 = 0x128;
pub(crate) const DMA_STATUS_OFFSET: u64 = 0x12c;
pub(crate) const DMA_SEQ_OFFSET: u64 = 0x130;
pub(crate) const DMA_XFERRED_OFFSET: u64 = 0x134;
pub(crate) const DMA_ERR_ADDR_OFFSET: u64 = 0x138;
pub(crate) const DMA_INNER_BASE_OFFSET: u64 = 0x140;
pub(crate) const DMA_INNER_SIZE_OFFSET: u64 = 0x148;
pub(crate) const DMA_REG_END: u64 = 0x150;

pub(crate) const DMA_ID: u32 = 0x444d_4131; // "DMA1"
pub(crate) const DMA_VERSION: u32 = 1;
pub(crate) const DMA_HAS_READ: u32 = 0x1;
pub(crate) const DMA_HAS_WRITE: u32 = 0x2;
pub(crate) const DMA_FLAG_ABSOLUTE_INNER: u32 = 0x1;
pub(crate) const DMA_FLAG_WHITELIST: u32 = 0x2;
pub(crate) const DMA_FLAG_COMPLETION_MSIX: u32 = 0x4;
pub(crate) const DMA_FLAG_ASYNC: u32 = 0x8;
pub(crate) const DMA_MAX_IN_FLIGHT: u32 = 1;

/// DMA-safe inner range starts at the shared window; firmware code and the
/// four per-hart stacks live in the low 1 MiB.
pub(crate) const DMA_INNER_BASE: u64 = SHARED_WINDOW_BASE;
pub(crate) const DMA_INNER_SIZE: u32 = (INNER_DRAM_SIZE as u64 - SHARED_DRAM_OFFSET) as u32; // 15 MiB
/// In OpenSBI/Linux mode only the shared window is DMA-safe: the rest of the
/// 64 MiB DRAM holds the OS images.
pub(crate) const INNER_OS_DMA_INNER_SIZE: u32 = SHARED_WINDOW_SIZE as u32;
pub(crate) const DMA_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) const fn dma_caps(inner_size: u32) -> u64 {
    (DMA_HAS_READ | DMA_HAS_WRITE) as u64
        | (((DMA_FLAG_ABSOLUTE_INNER
            | DMA_FLAG_WHITELIST
            | DMA_FLAG_COMPLETION_MSIX
            | DMA_FLAG_ASYNC) as u64)
            << 8)
        | ((DMA_MAX_IN_FLIGHT as u64) << 16)
        | ((inner_size as u64) << 32)
}

pub(crate) const DMA_CAPS: u64 = dma_caps(DMA_INNER_SIZE);

pub(crate) const DMA_CTRL_START: u32 = 0x1;
pub(crate) const DMA_CTRL_IRQ_EN: u32 = 0x2;
pub(crate) const DMA_STATUS_BUSY: u32 = 0x1;
pub(crate) const DMA_STATUS_DONE: u32 = 0x2;
pub(crate) const DMA_STATUS_ERROR: u32 = 0x4;
pub(crate) const DMA_STATUS_CODE_SHIFT: u32 = 16;

pub(crate) const DMA_OP_COPY_H2D: u32 = 0;
pub(crate) const DMA_OP_COPY_D2H: u32 = 1;

// ── Inner job queue block ──────────────────────────────────────────────

pub(crate) const JOB_ID_OFFSET: u64 = 0x150;
pub(crate) const JOB_VERSION_OFFSET: u64 = 0x154;
pub(crate) const JOB_CAPS_OFFSET: u64 = 0x158;
pub(crate) const JOB_QUEUE_BASE_OFFSET: u64 = 0x160;
pub(crate) const JOB_QUEUE_SIZE_OFFSET: u64 = 0x168;
pub(crate) const JOB_QUEUE_COUNT_OFFSET: u64 = 0x16c;
pub(crate) const JOB_DOORBELL_OFFSET: u64 = 0x170;
pub(crate) const JOB_REG_END: u64 = 0x180;

pub(crate) const JOB_ID: u32 = 0x4a4f_4231; // "JOB1"
pub(crate) const JOB_VERSION: u32 = 1;
pub(crate) const JOB_OP_CHECKSUM64: u32 = 1;
pub(crate) const JOB_OP_COPY64: u32 = 2;
pub(crate) const JOB_CAP_CHECKSUM64: u32 = 1 << 0;
pub(crate) const JOB_CAP_COPY64: u32 = 1 << 1;

pub(crate) const JOB_QUEUE_OFFSET: u64 = 0x8_0000;
pub(crate) const JOB_QUEUE_STRIDE: u64 = 0x800;
pub(crate) const JOB_QUEUE_COUNT: usize = 4;
pub(crate) const JOB_QUEUE_ENTRIES: u32 = 16;
pub(crate) const JOB_DESC_BYTES: u64 = 64;
pub(crate) const JOB_CMP_BYTES: u64 = 32;
pub(crate) const JOB_QUEUE_BYTES: u64 = JOB_QUEUE_STRIDE * JOB_QUEUE_COUNT as u64;
pub(crate) const JOB_QUEUE_BASE: u64 = SHARED_WINDOW_BASE + JOB_QUEUE_OFFSET;
pub(crate) const JOB_QUEUE_END: u64 = JOB_QUEUE_BASE + JOB_QUEUE_BYTES;
pub(crate) const JOB_QUEUE_TAIL_OFFSET: u64 = 0x00;
pub(crate) const JOB_QUEUE_HEAD_OFFSET: u64 = 0x04;
pub(crate) const JOB_QUEUE_CMP_TAIL_OFFSET: u64 = 0x08;
pub(crate) const JOB_QUEUE_DESC_OFFSET: u64 = 0x40;
pub(crate) const JOB_QUEUE_CMP_OFFSET: u64 = 0x440;

/// DMA and COPY destinations must not overlap these metadata pages.
pub(crate) const RESERVED_HEAD_END: u64 = SHARED_WINDOW_BASE + 0x1000;

pub(crate) const JOB_CAPS: u64 = (JOB_CAP_CHECKSUM64 | JOB_CAP_COPY64) as u64
    | ((JOB_QUEUE_COUNT as u64) << 8)
    | ((JOB_QUEUE_ENTRIES as u64) << 16)
    | (JOB_DESC_BYTES << 24);

pub(crate) const WHITELIST_OFFSET: u64 = 0x200;
pub(crate) const WHITELIST_SLOTS: usize = 64;
pub(crate) const WHITELIST_ENTRY_BYTES: u64 = 24;
pub(crate) const WHITELIST_BYTES: usize = WHITELIST_SLOTS * WHITELIST_ENTRY_BYTES as usize;
pub(crate) const WHITELIST_END: u64 = WHITELIST_OFFSET + WHITELIST_BYTES as u64;

pub(crate) const WL_VALID: u32 = 0x1;
pub(crate) const WL_HOST_READ: u32 = 0x2;
pub(crate) const WL_HOST_WRITE: u32 = 0x4;

// UAPI/device status codes.
pub(crate) const STATUS_OK: u32 = 0;
pub(crate) const STATUS_EINVAL: u32 = 1;
pub(crate) const STATUS_EOPNOTSUPP: u32 = 2;
pub(crate) const STATUS_ENOREG: u32 = 3;
pub(crate) const STATUS_ERANGE: u32 = 4;
pub(crate) const STATUS_EIO: u32 = 5;
pub(crate) const STATUS_ENODEV: u32 = 6;

pub(crate) fn status_value(code: u32) -> u32 {
    DMA_STATUS_ERROR | (code << DMA_STATUS_CODE_SHIFT)
}

pub(crate) fn status_code(status: u32) -> u32 {
    (status >> DMA_STATUS_CODE_SHIFT) & 0xff
}
