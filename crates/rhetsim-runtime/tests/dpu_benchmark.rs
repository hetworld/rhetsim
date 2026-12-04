//! D4 DPU PF/VF benchmark and isolation evidence.
//!
//! The benchmark drives a virtio-net SR-IOV VF through the device's
//! virtio-pci common configuration and split virtqueues, with a loopback
//! backend so every transmitted frame returns on the receive queue. This is
//! the same functional path the D3 guest scenario uses; the timing is
//! analytical (link rate, per-frame overhead, notify cost) so the report is
//! reproducible.
//!
//! The same report records per-VF IOMMU isolation and FLR evidence from D2:
//! a cross-VF DMA attempt is rejected by the checker, VF0's FLR clears only
//! its own domain and virtio state, and VF1 keeps working.
//!
//! Set `RHETSIM_DPU_BENCH_DIR` to choose the report directory; otherwise it
//! goes to `$CARGO_TARGET_TMPDIR/dpu-benchmark` (or the system temp dir).

use rhetsim_accel_riscv_soc::{
    RiscvSocDevice, RiscvSocOptions, VfNetConfig, DMA_INNER_BASE, DMA_OP_COPY_H2D,
};
use rhetsim_bus_pci::PciFunction;
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::checker::Violation;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::iommu::IommuPerms;
use rhetsim_core::irq::{MsiDesc, MsiSender};
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio_net::{NetBackendKind, NetTiming, NullKicker};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const PF_BDF: (u8, u8, u8) = (1, 0, 0);
const VF_BAR_BASE: u32 = 0xE200_0000;
const QUEUE_SIZE: u16 = 64;
const VF_WINDOW: u64 = 0x5_0000;
/// Leave the low 64 KiB unused: the split-virtqueue engine treats a zero
/// descriptor/avail/used address as "queue not configured".
const GUEST_SIZE: usize = (0x1_0000 + VF_WINDOW * 2) as usize;
const BATCHES: u32 = 8;

// Offsets inside one VF's guest-memory window.
const TX_DESC: u64 = 0x0000;
const TX_AVAIL: u64 = 0x0400;
const TX_USED: u64 = 0x0500;
const RX_DESC: u64 = 0x0800;
const RX_AVAIL: u64 = 0x0c00;
const RX_USED: u64 = 0x0d00;
const TX_DATA: u64 = 0x1000;
const RX_DATA: u64 = 0x2_1000;

const VIRTIO_NET_HDR_LEN: usize = 12;
const VIRTQ_DESC_F_WRITE: u16 = 2;

#[derive(Clone, Copy)]
struct Level {
    name: &'static str,
    fidelity: FidelityLevel,
}

const LEVELS: [Level; 3] = [
    Level {
        name: "fast",
        fidelity: FidelityLevel::Functional,
    },
    Level {
        name: "balanced",
        fidelity: FidelityLevel::Loose,
    },
    Level {
        name: "accurate",
        fidelity: FidelityLevel::Approximate,
    },
];

/// (frame bytes, descriptors in flight per batch)
const CASES: [(u32, u16); 12] = [
    (64, 1),
    (64, 8),
    (64, 32),
    (64, 64),
    (512, 1),
    (512, 8),
    (512, 32),
    (512, 64),
    (1514, 1),
    (1514, 8),
    (1514, 32),
    (1514, 64),
];

#[derive(Default)]
struct RecorderMsi {
    sent: Mutex<Vec<MsiDesc>>,
}

impl MsiSender for RecorderMsi {
    fn send_msi(&self, desc: &MsiDesc) -> OmniResult<()> {
        self.sent.lock().unwrap().push(*desc);
        Ok(())
    }
}

struct TestMem {
    data: Mutex<Vec<u8>>,
}

impl TestMem {
    fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; size]),
        })
    }

    fn write(&self, addr: u64, bytes: &[u8]) {
        let start = addr as usize;
        self.data.lock().unwrap()[start..start + bytes.len()].copy_from_slice(bytes);
    }

    fn write_u16(&self, addr: u64, value: u16) {
        self.write(addr, &value.to_le_bytes());
    }

    fn read_u16(&self, addr: u64) -> u16 {
        let start = addr as usize;
        let data = self.data.lock().unwrap();
        u16::from_le_bytes([data[start], data[start + 1]])
    }
}

impl GuestMem for TestMem {
    fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        let start = usize::try_from(addr)
            .map_err(|_| OmniError::Internal("guest address overflow".into()))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| OmniError::InvalidConfig("guest read overflow".into()))?;
        self.data
            .lock()
            .unwrap()
            .get(start..end)
            .map(|slice| slice.to_vec())
            .ok_or(OmniError::AddressNotMapped(addr))
    }

    fn write_guest(&self, addr: u64, bytes: &[u8]) -> OmniResult<()> {
        let start = usize::try_from(addr)
            .map_err(|_| OmniError::Internal("guest address overflow".into()))?;
        let end = start
            .checked_add(bytes.len())
            .ok_or_else(|| OmniError::InvalidConfig("guest write overflow".into()))?;
        let mut data = self.data.lock().unwrap();
        let slice = data
            .get_mut(start..end)
            .ok_or(OmniError::AddressNotMapped(addr))?;
        slice.copy_from_slice(bytes);
        Ok(())
    }
}

fn loop_firmware() -> Arc<Vec<u8>> {
    // A one-instruction `j .` loop keeps the inner harts alive.
    Arc::new(vec![0x6f, 0x00, 0x00, 0x00])
}

struct VfDriver {
    device: RiscvSocDevice,
    mem: Arc<TestMem>,
    vf: usize,
    window: u64,
    tx_avail_idx: u16,
    rx_avail_idx: u16,
}

impl VfDriver {
    fn new(vf: usize) -> Self {
        let mem = TestMem::new(GUEST_SIZE);
        let mut device = RiscvSocDevice::new_with_options(
            PF_BDF,
            Arc::new(RecorderMsi::default()),
            RiscvSocOptions {
                guest_mem: Some(Arc::clone(&mem) as Arc<dyn GuestMem>),
                guest_size: GUEST_SIZE as u64,
                firmware: Some(loop_firmware()),
                sriov_vfs: 2,
                vf_net: Some(VfNetConfig::new(
                    NetBackendKind::Loopback,
                    Arc::new(NullKicker),
                )),
                ..RiscvSocOptions::default()
            },
        )
        .expect("create SoC");
        device.config_write(0x110, 2, 2); // NumVFs
        device.config_write(0x108, 2, 1); // VF Enable
        device.config_write(0x124, 4, VF_BAR_BASE); // VF BAR0 aperture

        let mut driver = Self {
            device,
            mem,
            vf,
            window: 0x1_0000 + vf as u64 * VF_WINDOW,
            tx_avail_idx: 0,
            rx_avail_idx: 0,
        };
        driver.negotiate();
        driver.setup_queue(0, RX_DESC, RX_AVAIL, RX_USED);
        driver.setup_queue(1, TX_DESC, TX_AVAIL, TX_USED);
        driver
    }

    fn write_common(&mut self, offset: u64, data: &[u8]) {
        assert!(
            self.device.sriov_vf_mmio_write(self.vf, offset, data),
            "VF {} common write at {offset:#x}",
            self.vf
        );
    }

    fn read_common(&mut self, offset: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0u8; len];
        assert!(
            self.device.sriov_vf_mmio_read(self.vf, offset, &mut data),
            "VF {} common read at {offset:#x}",
            self.vf
        );
        data
    }

    fn write_u16_common(&mut self, offset: u64, value: u16) {
        self.write_common(offset, &value.to_le_bytes());
    }

    fn write_u32_common(&mut self, offset: u64, value: u32) {
        self.write_common(offset, &value.to_le_bytes());
    }

    fn write_u64_common(&mut self, offset: u64, value: u64) {
        self.write_common(offset, &value.to_le_bytes());
    }

    fn read_u32_common(&mut self, offset: u64) -> u32 {
        let bytes = self.read_common(offset, 4);
        u32::from_le_bytes(bytes.try_into().unwrap())
    }

    fn negotiate(&mut self) {
        // Device features: MAC (bit 5) and VIRTIO_F_VERSION_1 (bit 32).
        self.write_u32_common(0x00, 0);
        let low = self.read_u32_common(0x04);
        self.write_u32_common(0x00, 1);
        let high = self.read_u32_common(0x04);
        assert_eq!(low & (1 << 5), 1 << 5, "VIRTIO_NET_F_MAC offered");
        assert_eq!(high & 1, 1, "VIRTIO_F_VERSION_1 offered");

        self.write_u32_common(0x08, 0);
        self.write_u32_common(0x0c, 1 << 5);
        self.write_u32_common(0x08, 1);
        self.write_u32_common(0x0c, 1);

        self.write_common(0x14, &[0x0f]); // ACK | DRIVER | FEATURES | DRIVER_OK
        assert_eq!(self.read_common(0x14, 1)[0], 0x0f);
    }

    fn setup_queue(&mut self, queue: u16, desc: u64, avail: u64, used: u64) {
        self.write_u16_common(0x16, queue);
        self.write_u16_common(0x18, QUEUE_SIZE);
        self.write_u16_common(0x1a, 0xffff); // VIRTIO_MSI_NO_VECTOR
        self.write_common(0x1c, &[1]);
        self.write_u64_common(0x20, self.window + desc);
        self.write_u64_common(0x28, self.window + avail);
        self.write_u64_common(0x30, self.window + used);
    }

    fn write_desc(&self, table: u64, index: u16, addr: u64, len: u32, flags: u16) {
        let mut entry = [0u8; 16];
        entry[0..8].copy_from_slice(&addr.to_le_bytes());
        entry[8..12].copy_from_slice(&len.to_le_bytes());
        entry[12..14].copy_from_slice(&flags.to_le_bytes());
        self.mem
            .write(self.window + table + u64::from(index) * 16, &entry);
    }

    /// Enqueue one batch of `depth` TX frames and `depth` RX buffers, kick the
    /// TX queue, and return the stats deltas.
    fn run_batch(&mut self, frame_len: u32, depth: u16) -> (u64, u64, u64, u64) {
        let before = self.device.vf_net_stats(self.vf).expect("VF net stats");
        let packet_len = VIRTIO_NET_HDR_LEN + frame_len as usize;
        let mut packet = vec![0u8; packet_len];
        for i in 0..depth {
            let packet_addr = self.window + TX_DATA + u64::from(i) * 2048;
            for (index, byte) in packet[VIRTIO_NET_HDR_LEN..].iter_mut().enumerate() {
                *byte = (u32::from(i) * 31 + index as u32) as u8;
            }
            self.mem.write(packet_addr, &packet);
            self.write_desc(TX_DESC, i, packet_addr, packet_len as u32, 0);
            self.write_desc(
                RX_DESC,
                i,
                self.window + RX_DATA + u64::from(i) * 2048,
                2048,
                VIRTQ_DESC_F_WRITE,
            );

            let tx_slot =
                self.window + TX_AVAIL + 4 + u64::from((self.tx_avail_idx + i) % QUEUE_SIZE) * 2;
            let rx_slot =
                self.window + RX_AVAIL + 4 + u64::from((self.rx_avail_idx + i) % QUEUE_SIZE) * 2;
            self.mem.write_u16(tx_slot, i);
            self.mem.write_u16(rx_slot, i);
        }
        self.tx_avail_idx = self.tx_avail_idx.wrapping_add(depth);
        self.rx_avail_idx = self.rx_avail_idx.wrapping_add(depth);
        self.mem
            .write_u16(self.window + TX_AVAIL + 2, self.tx_avail_idx);
        self.mem
            .write_u16(self.window + RX_AVAIL + 2, self.rx_avail_idx);

        // Kick the TX queue (queue 1, notify offset 0x1000 + queue * 4).
        assert!(self
            .device
            .sriov_vf_mmio_write(self.vf, 0x1004, &1u16.to_le_bytes()));

        assert_eq!(
            self.mem.read_u16(self.window + TX_USED + 2),
            self.tx_avail_idx,
            "TX used ring"
        );
        assert_eq!(
            self.mem.read_u16(self.window + RX_USED + 2),
            self.rx_avail_idx,
            "RX used ring"
        );

        let after = self.device.vf_net_stats(self.vf).expect("VF net stats");
        (
            after.frames_tx - before.frames_tx,
            after.bytes_tx - before.bytes_tx,
            after.frames_rx - before.frames_rx,
            after.bytes_rx - before.bytes_rx,
        )
    }

    /// Run one case and return `(frames, bytes, tx_frames, rx_frames)`.
    fn run_case(&mut self, frame_len: u32, depth: u16) -> (u64, u64) {
        let mut frames_tx = 0;
        let mut bytes_tx = 0;
        let mut frames_rx = 0;
        let mut bytes_rx = 0;
        for _ in 0..BATCHES {
            let (tx_frames, tx_bytes, rx_frames, rx_bytes) = self.run_batch(frame_len, depth);
            assert_eq!(tx_frames, u64::from(depth));
            assert_eq!(tx_bytes, u64::from(depth) * u64::from(frame_len));
            assert_eq!(rx_frames, u64::from(depth));
            assert_eq!(rx_bytes, u64::from(depth) * u64::from(frame_len));
            frames_tx += tx_frames;
            bytes_tx += tx_bytes;
            frames_rx += rx_frames;
            bytes_rx += rx_bytes;
        }
        assert_eq!(frames_tx, frames_rx);
        assert_eq!(bytes_tx, bytes_rx);
        (frames_tx + frames_rx, bytes_tx + bytes_rx)
    }
}

struct Row {
    frame_bytes: u32,
    queue_depth: u16,
    level: &'static str,
    batches: u32,
    frames: u64,
    bytes: u64,
    notify_ns: u64,
    wire_ns: u64,
    overhead_ns: u64,
    data_ns: u64,
    duration_ns: u64,
    batch_latency_ns: u64,
    frame_latency_ns: u64,
    bandwidth_bps: u64,
}

fn row(level: &Level, frame_bytes: u32, queue_depth: u16, frames: u64, bytes: u64) -> Row {
    match NetTiming::for_fidelity(level.fidelity) {
        Some(timing) => {
            let notify_ns = u64::from(BATCHES) * timing.notify_overhead_ns;
            let wire_ns = timing.wire_ns(bytes);
            let overhead_ns = frames * timing.per_frame_overhead_ns;
            let data_ns = if timing.overlap {
                wire_ns.max(overhead_ns)
            } else {
                wire_ns + overhead_ns
            };
            let duration_ns = notify_ns + data_ns;
            Row {
                frame_bytes,
                queue_depth,
                level: level.name,
                batches: BATCHES,
                frames,
                bytes,
                notify_ns,
                wire_ns,
                overhead_ns,
                data_ns,
                duration_ns,
                batch_latency_ns: duration_ns / u64::from(BATCHES),
                frame_latency_ns: duration_ns / frames,
                bandwidth_bps: bytes.saturating_mul(8) * 1_000_000_000 / duration_ns,
            }
        }
        None => Row {
            frame_bytes,
            queue_depth,
            level: level.name,
            batches: BATCHES,
            frames,
            bytes,
            notify_ns: 0,
            wire_ns: 0,
            overhead_ns: 0,
            data_ns: 0,
            duration_ns: 0,
            batch_latency_ns: 0,
            frame_latency_ns: 0,
            bandwidth_bps: 0,
        },
    }
}

struct Isolation {
    vf0_bdf: (u8, u8, u8),
    vf0_dma_ok: bool,
    vf1_dma_ok: bool,
    cross_vf_rejected: bool,
    vf0_status_before_flr: u8,
    vf1_status_before_flr: u8,
    vf0_status_after_flr: u8,
    vf1_status_after_flr: u8,
    vf0_dma_after_flr: bool,
    vf1_dma_after_flr: bool,
    violations: Vec<Violation>,
    expected_violations: usize,
    unexplained_violations: usize,
}

fn set_vf_status(device: &mut RiscvSocDevice, vf: usize, status: u8) {
    assert!(device.sriov_vf_mmio_write(vf, 0x14, &[status]));
}

fn vf_status(device: &mut RiscvSocDevice, vf: usize) -> u8 {
    let mut status = [0u8; 1];
    assert!(device.sriov_vf_mmio_read(vf, 0x14, &mut status));
    status[0]
}

fn isolation_evidence() -> Isolation {
    let mem = TestMem::new(0x1_0000);
    let mut device = RiscvSocDevice::new_with_options(
        PF_BDF,
        Arc::new(RecorderMsi::default()),
        RiscvSocOptions {
            guest_mem: Some(Arc::clone(&mem) as Arc<dyn GuestMem>),
            guest_size: 0x1_0000,
            firmware: Some(loop_firmware()),
            sriov_vfs: 2,
            vf_net: Some(VfNetConfig::null()),
            ..RiscvSocOptions::default()
        },
    )
    .expect("create isolation SoC");
    device.config_write(0x110, 2, 2);
    device.config_write(0x108, 2, 1);
    let vf0_bdf = device.sriov_vf_bdf(0).expect("VF0 visible");
    let vf0_id = (u32::from(vf0_bdf.0) << 8) | (u32::from(vf0_bdf.1) << 3) | u32::from(vf0_bdf.2);

    device
        .program_vf_mapping(0, 0x1000, 0x2000, 0x8000, IommuPerms::rw())
        .expect("VF0 mapping");
    device
        .program_vf_mapping(1, 0x2000, 0x3000, 0x9000, IommuPerms::rw())
        .expect("VF1 mapping");
    let inner0 = DMA_INNER_BASE + 0x1_0000;
    let inner1 = DMA_INNER_BASE + 0x2_0000;
    let vf0_dma_ok = device
        .submit_vf_dma(0, 0x1000, inner0, 16, DMA_OP_COPY_H2D)
        .is_ok();
    let vf1_dma_ok = device
        .submit_vf_dma(1, 0x2000, inner1, 16, DMA_OP_COPY_H2D)
        .is_ok();
    // VF0 tries to use VF1's IOVA: the checker must reject it.
    let cross_vf_rejected = device
        .submit_vf_dma(0, 0x2000, inner0, 16, DMA_OP_COPY_H2D)
        .is_err();

    set_vf_status(&mut device, 0, 0x0f);
    set_vf_status(&mut device, 1, 0x0f);
    let vf0_status_before_flr = vf_status(&mut device, 0);
    let vf1_status_before_flr = vf_status(&mut device, 1);

    // VF0 FLR: PCIe Device Control bit 15 at 0xa8.
    device.sriov_vf_config_write(0, 0xa8, 2, 0x8000);
    let vf0_status_after_flr = vf_status(&mut device, 0);
    let vf1_status_after_flr = vf_status(&mut device, 1);

    let vf0_dma_after_flr = device
        .submit_vf_dma(0, 0x1000, inner0, 16, DMA_OP_COPY_H2D)
        .is_ok();
    let vf1_dma_after_flr = device
        .submit_vf_dma(1, 0x2000, inner1, 16, DMA_OP_COPY_H2D)
        .is_ok();

    let violations = device.vf_iommu_violations();
    let expected = violations
        .iter()
        .filter(|violation| violation.rule == "iommu_unmapped" && violation.initiator == vf0_id)
        .count();
    let unexplained = violations.len() - expected;

    Isolation {
        vf0_bdf,
        vf0_dma_ok,
        vf1_dma_ok,
        cross_vf_rejected,
        vf0_status_before_flr,
        vf1_status_before_flr,
        vf0_status_after_flr,
        vf1_status_after_flr,
        vf0_dma_after_flr,
        vf1_dma_after_flr,
        violations,
        expected_violations: expected,
        unexplained_violations: unexplained,
    }
}

fn build_rows(isolation: &Isolation) -> Vec<Row> {
    let mut drivers: Vec<(&Level, VfDriver)> = LEVELS
        .iter()
        .map(|level| (level, VfDriver::new(0)))
        .collect();
    let mut rows = Vec::new();
    for (frame_bytes, queue_depth) in CASES {
        let mut counters = Vec::new();
        for (level, driver) in drivers.iter_mut() {
            let (frames, bytes) = driver.run_case(frame_bytes, queue_depth);
            assert_eq!(frames, u64::from(queue_depth) * u64::from(BATCHES) * 2);
            assert_eq!(bytes, frames * u64::from(frame_bytes));
            counters.push((frames, bytes));
            rows.push(row(level, frame_bytes, queue_depth, frames, bytes));
        }
        // The functional result must not depend on the timing model.
        assert!(
            counters.windows(2).all(|pair| pair[0] == pair[1]),
            "case {frame_bytes}/{queue_depth} counters differ across models: {counters:?}"
        );
    }
    // The serial model is never faster than the overlapped one.
    for (frame_bytes, queue_depth) in CASES {
        let balanced = rows
            .iter()
            .find(|row| {
                row.level == "balanced"
                    && row.frame_bytes == frame_bytes
                    && row.queue_depth == queue_depth
            })
            .expect("balanced row");
        let accurate = rows
            .iter()
            .find(|row| {
                row.level == "accurate"
                    && row.frame_bytes == frame_bytes
                    && row.queue_depth == queue_depth
            })
            .expect("accurate row");
        assert!(accurate.duration_ns >= balanced.duration_ns);
        assert!(balanced.duration_ns > 0);
        assert!(balanced.bandwidth_bps > 0);
    }

    // Sanity-check the evidence used in the report.
    assert!(isolation.vf0_dma_ok);
    assert!(isolation.vf1_dma_ok);
    assert!(isolation.cross_vf_rejected);
    assert_eq!(isolation.vf0_status_before_flr, 0x0f);
    assert_eq!(isolation.vf1_status_before_flr, 0x0f);
    assert_eq!(isolation.vf0_status_after_flr, 0, "FLR must reset VF0");
    assert_eq!(isolation.vf1_status_after_flr, 0x0f, "VF1 must survive FLR");
    assert!(
        !isolation.vf0_dma_after_flr,
        "FLR must clear the VF0 domain"
    );
    assert!(isolation.vf1_dma_after_flr, "VF1 DMA must survive");
    assert_eq!(isolation.unexplained_violations, 0);
    assert!(isolation.expected_violations >= 1);
    rows
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn build_json(rows: &[Row], isolation: &Isolation) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"benchmark\": \"rhetsim-dpu-d4\",\n");
    out.push_str("  \"schema\": 1,\n");
    let _ = writeln!(out, "  \"queue_size\": {QUEUE_SIZE},");
    let _ = writeln!(out, "  \"batches_per_case\": {BATCHES},");
    out.push_str("  \"assumptions\": [\n");
    out.push_str("    \"each VF has a dedicated 10 Gb/s link shared by TX and RX\",\n");
    out.push_str("    \"120 ns descriptor/header/backend overhead per frame\",\n");
    out.push_str("    \"500 ns notify/MMIO kick per batch\",\n");
    out.push_str(
        "    \"balanced overlaps wire time with per-frame overhead; accurate serializes them\",\n",
    );
    out.push_str("    \"loopback returns every TX frame on the RX queue (same bytes)\",\n");
    out.push_str("    \"functional (fast) performs the data movement with no timing model\"\n");
    out.push_str("  ],\n");
    out.push_str("  \"models\": {\n");
    for (index, level) in LEVELS.iter().enumerate() {
        let comma = if index + 1 < LEVELS.len() { "," } else { "" };
        match NetTiming::for_fidelity(level.fidelity) {
            Some(timing) => {
                let _ = writeln!(
                    out,
                    "    \"{}\": {{\"link_rate_bps\": {}, \"per_frame_overhead_ns\": {}, \
                     \"notify_overhead_ns\": {}, \"overlap\": {}}}{}",
                    level.name,
                    timing.link_rate_bps,
                    timing.per_frame_overhead_ns,
                    timing.notify_overhead_ns,
                    timing.overlap,
                    comma
                );
            }
            None => {
                let _ = writeln!(out, "    \"{}\": null{}", level.name, comma);
            }
        }
    }
    out.push_str("  },\n");
    out.push_str("  \"cases\": [\n");
    for (index, row) in rows.iter().enumerate() {
        let comma = if index + 1 < rows.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    {{\"frame_bytes\": {}, \"queue_depth\": {}, \"level\": \"{}\", \
             \"batches\": {}, \"frames\": {}, \"bytes\": {}, \"notify_ns\": {}, \
             \"wire_ns\": {}, \"overhead_ns\": {}, \"data_ns\": {}, \
             \"duration_ns\": {}, \"batch_latency_ns\": {}, \"frame_latency_ns\": {}, \
             \"bandwidth_bps\": {}}}{}",
            row.frame_bytes,
            row.queue_depth,
            row.level,
            row.batches,
            row.frames,
            row.bytes,
            row.notify_ns,
            row.wire_ns,
            row.overhead_ns,
            row.data_ns,
            row.duration_ns,
            row.batch_latency_ns,
            row.frame_latency_ns,
            row.bandwidth_bps,
            comma
        );
    }
    out.push_str("  ],\n");
    out.push_str("  \"isolation\": {\n");
    let _ = writeln!(
        out,
        "    \"vf0_bdf\": \"{:02x}:{:02x}.{}\",",
        isolation.vf0_bdf.0, isolation.vf0_bdf.1, isolation.vf0_bdf.2
    );
    let _ = writeln!(out, "    \"vf0_dma_ok\": {},", isolation.vf0_dma_ok);
    let _ = writeln!(out, "    \"vf1_dma_ok\": {},", isolation.vf1_dma_ok);
    let _ = writeln!(
        out,
        "    \"cross_vf_rejected\": {},",
        isolation.cross_vf_rejected
    );
    let _ = writeln!(
        out,
        "    \"vf0_status_before_flr\": {},",
        isolation.vf0_status_before_flr
    );
    let _ = writeln!(
        out,
        "    \"vf1_status_before_flr\": {},",
        isolation.vf1_status_before_flr
    );
    let _ = writeln!(
        out,
        "    \"vf0_status_after_flr\": {},",
        isolation.vf0_status_after_flr
    );
    let _ = writeln!(
        out,
        "    \"vf1_status_after_flr\": {},",
        isolation.vf1_status_after_flr
    );
    let _ = writeln!(
        out,
        "    \"vf0_dma_after_flr\": {},",
        isolation.vf0_dma_after_flr
    );
    let _ = writeln!(
        out,
        "    \"vf1_dma_after_flr\": {},",
        isolation.vf1_dma_after_flr
    );
    let _ = writeln!(
        out,
        "    \"expected_violations\": {},",
        isolation.expected_violations
    );
    let _ = writeln!(
        out,
        "    \"unexplained_violations\": {},",
        isolation.unexplained_violations
    );
    out.push_str("    \"violations\": [\n");
    for (index, violation) in isolation.violations.iter().enumerate() {
        let comma = if index + 1 < isolation.violations.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "      {{\"rule\": \"{}\", \"initiator\": {}, \"addr\": {}, \"size\": {}, \
             \"kind\": \"{:?}\", \"detail\": \"{}\"}}{}",
            violation.rule,
            violation.initiator,
            violation.addr,
            violation.size as u32,
            violation.kind,
            json_escape(&violation.detail),
            comma
        );
    }
    out.push_str("    ]\n");
    out.push_str("  }\n");
    out.push_str("}\n");
    out
}

fn build_markdown(rows: &[Row], isolation: &Isolation) -> String {
    let mut out = String::new();
    out.push_str("# RhetSim D4 DPU PF/VF benchmark\n\n");
    out.push_str("Analytical virtio-net VF data plane (loopback), plus per-VF IOMMU\n");
    out.push_str("isolation and FLR evidence. No wall-clock time is used, so the\n");
    out.push_str("numbers are reproducible.\n\n");
    out.push_str("## Assumptions\n\n");
    out.push_str("- Each VF has a dedicated 10 Gb/s link shared by TX and RX.\n");
    out.push_str("- 120 ns descriptor/header/backend overhead per frame.\n");
    out.push_str("- 500 ns notify/MMIO kick per batch.\n");
    out.push_str(
        "- `balanced` overlaps wire time with per-frame overhead; `accurate` serializes them.\n",
    );
    out.push_str("- Loopback returns every TX frame on the RX queue (same bytes).\n");
    out.push_str("- `fast` performs the data movement with no timing model.\n\n");
    out.push_str("## Queue depth, latency and bandwidth\n\n");
    out.push_str("| Frame | Depth | Model | Batches | Frames | Bytes | Duration (ns) | Batch latency (ns) | Frame latency (ns) | Bandwidth (Gbps) |\n");
    out.push_str("|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for row in rows {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.3} |",
            row.frame_bytes,
            row.queue_depth,
            row.level,
            row.batches,
            row.frames,
            row.bytes,
            row.duration_ns,
            row.batch_latency_ns,
            row.frame_latency_ns,
            row.bandwidth_bps as f64 / 1e9
        );
    }
    out.push_str(
        "\n`fast` rows report zero time because the functional model moves the data\n\
         without a timing model; their frame/byte counters must match the timed\n\
         levels.\n\n",
    );
    out.push_str("## Per-VF isolation and FLR evidence\n\n");
    let _ = writeln!(
        out,
        "- VF0 `{:02x}:{:02x}.{}` and VF1 DMA with their own IOVAs: **pass**",
        isolation.vf0_bdf.0, isolation.vf0_bdf.1, isolation.vf0_bdf.2
    );
    let _ = writeln!(
        out,
        "- VF0 using VF1's IOVA rejected by the checker: **{}**",
        isolation.cross_vf_rejected
    );
    let _ = writeln!(
        out,
        "- VF0 FLR: status {} -> {}; VF1 status {} -> {}",
        isolation.vf0_status_before_flr,
        isolation.vf0_status_after_flr,
        isolation.vf1_status_before_flr,
        isolation.vf1_status_after_flr
    );
    let _ = writeln!(
        out,
        "- After FLR: VF0 DMA usable = {}, VF1 DMA usable = {}",
        isolation.vf0_dma_after_flr, isolation.vf1_dma_after_flr
    );
    let _ = writeln!(
        out,
        "- Checker violations: {} expected, {} unexplained",
        isolation.expected_violations, isolation.unexplained_violations
    );
    for violation in &isolation.violations {
        let _ = writeln!(
            out,
            "  - `{}` initiator {}: {}",
            violation.rule, violation.initiator, violation.detail
        );
    }
    out
}

fn report_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RHETSIM_DPU_BENCH_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_TMPDIR") {
        return PathBuf::from(dir).join("dpu-benchmark");
    }
    std::env::temp_dir().join("rhetsim-dpu-benchmark")
}

#[test]
fn dpu_benchmark() {
    let isolation = isolation_evidence();
    let rows = build_rows(&isolation);
    let json = build_json(&rows, &isolation);
    let markdown = build_markdown(&rows, &isolation);

    let dir = report_dir();
    std::fs::create_dir_all(&dir).expect("create report dir");
    std::fs::write(dir.join("dpu-benchmark.json"), &json).expect("write JSON");
    std::fs::write(dir.join("dpu-benchmark.md"), &markdown).expect("write Markdown");
    eprintln!(
        "D4 DPU benchmark report: {}",
        dir.join("dpu-benchmark.md").display()
    );
}
