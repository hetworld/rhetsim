//! P1 checker v1 evidence: memory, IOMMU/IRQ, timing and DMA rules.
//!
//! Each area exercises the rules in warn mode (record and continue) or fail
//! mode (record and reject). The test writes a deterministic JSON + Markdown
//! report; set `RHETSIM_CHECKER_BENCH_DIR` to choose the directory, otherwise
//! it goes to `$CARGO_TARGET_TMPDIR/checker-v1` (or the system temp dir).
//!
//! The same report feeds the P1 evidence gate together with the N4 NPU and D4
//! DPU benchmark reports.

use rhetsim_accel_riscv_soc::{RiscvSocDevice, RiscvSocOptions, DMA_INNER_BASE, DMA_OP_COPY_H2D};
use rhetsim_bus_pci::PciFunction;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker, Violation, ViolationSummary};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::iommu::{DeviceId, DomainId, Iommu, IommuAccess, IommuPerms};
use rhetsim_core::irq::{MsiDesc, MsiSender};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemAttrs, MemTarget};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// DMA MMIO offsets (see hetero_uapi.h).
const DMA_HOST_ADDR: u64 = 0x110;
const DMA_INNER_ADDR: u64 = 0x118;
const DMA_LEN: u64 = 0x120;
const DMA_OP: u64 = 0x124;
const DMA_CTRL: u64 = 0x128;
const DMA_STATUS: u64 = 0x12c;
const DMA_INNER_SIZE_OFFSET: u64 = 0x148;
const WHITELIST: u64 = 0x200;
const DMA_CTRL_START: u32 = 1;
const DMA_STATUS_DONE: u32 = 1 << 1;
const DMA_STATUS_ERROR: u32 = 1 << 2;
const STATUS_EINVAL: u32 = 1;
const STATUS_EOPNOTSUPP: u32 = 2;
const STATUS_ENOREG: u32 = 3;
const STATUS_ERANGE: u32 = 4;
const STATUS_EIO: u32 = 5;
const STATUS_ENODEV: u32 = 6;

struct Case {
    area: &'static str,
    rule: &'static str,
    mode: &'static str,
    enforced: bool,
    count: usize,
}

fn count_rule(violations: &[Violation], rule: &str) -> usize {
    violations.iter().filter(|v| v.rule == rule).count()
}

fn push_case(
    cases: &mut Vec<Case>,
    violations: &[Violation],
    before: usize,
    area: &'static str,
    rule: &'static str,
    mode: &'static str,
    enforced: bool,
) {
    let count = count_rule(violations, rule).saturating_sub(before);
    assert!(count >= 1, "{area}/{rule} was not recorded");
    cases.push(Case {
        area,
        rule,
        mode,
        enforced,
        count,
    });
}

// ── MemBus rules ──────────────────────────────────────────────────────

struct TestRam {
    base: u64,
    size: u64,
}

impl MemTarget for TestRam {
    fn target_id(&self) -> u32 {
        7
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, _offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        Ok(0)
    }

    fn write(&self, _offset: u64, _size: MemAccessSize, _val: u64) -> OmniResult<()> {
        Ok(())
    }
}

fn memory_bus(checker: Arc<MemChecker>) -> MemBus {
    let mut bus = MemBus::new("checker-v1-mem");
    bus.map(
        Arc::new(TestRam {
            base: 0x1000,
            size: 0x102,
        }) as Arc<dyn MemTarget>,
        0x1000,
        MemAttrs::rw(),
        None,
    )
    .expect("map rw");
    bus.map(
        Arc::new(TestRam {
            base: 0x2000,
            size: 0x100,
        }) as Arc<dyn MemTarget>,
        0x2000,
        MemAttrs::ro(),
        None,
    )
    .expect("map ro");
    bus.set_checker(checker);
    bus
}

fn memory_cases(cases: &mut Vec<Case>, recorded: &mut Vec<Violation>) {
    let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
    let bus = memory_bus(checker.clone());
    let _ = bus.read(0x3000, MemAccessSize::U32, 1);
    push_case(
        cases,
        &checker.violations(),
        0,
        "mem_bus",
        "unmapped",
        "warn",
        false,
    );
    let _ = bus.read(0x1001, MemAccessSize::U32, 1);
    push_case(
        cases,
        &checker.violations(),
        0,
        "mem_bus",
        "misaligned",
        "warn",
        false,
    );
    let _ = bus.read(0x1100, MemAccessSize::U32, 1);
    push_case(
        cases,
        &checker.violations(),
        0,
        "mem_bus",
        "out_of_bounds",
        "warn",
        false,
    );
    let _ = bus.write(0x2000, MemAccessSize::U32, 1, 1);
    push_case(
        cases,
        &checker.violations(),
        0,
        "mem_bus",
        "read_only",
        "warn",
        false,
    );
    recorded.extend(checker.violations());

    // Fail mode records the violation and rejects the access.
    let checker = Arc::new(MemChecker::new(CheckerMode::Fail));
    let bus = memory_bus(checker.clone());
    let error = bus
        .read(0x3000, MemAccessSize::U32, 2)
        .expect_err("fail mode must reject");
    assert!(
        matches!(error, OmniError::CheckerViolation(_)),
        "expected CheckerViolation, got {error:?}"
    );
    push_case(
        cases,
        &checker.violations(),
        0,
        "mem_bus",
        "unmapped",
        "fail",
        true,
    );
    recorded.extend(checker.violations());
}

// ── IOMMU and interrupt remap rules ──────────────────────────────────

fn iommu_cases(cases: &mut Vec<Case>, recorded: &mut Vec<Violation>) {
    let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
    let iommu = Iommu::with_checker(checker.clone());
    let device = DeviceId(0x104);

    assert!(iommu
        .translate(device, 0x1000, 4, IommuAccess::Read)
        .is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "iommu",
        "iommu_no_domain",
        "warn",
        false,
    );

    iommu.attach(device, DomainId(1));
    iommu
        .map(DomainId(1), 0x1000, 0x2000, 0x8000, IommuPerms::rw())
        .expect("rw map");
    iommu
        .map(DomainId(1), 0x2000, 0x3000, 0x9000, IommuPerms::ro())
        .expect("ro map");

    assert!(iommu
        .translate(device, 0x3000, 4, IommuAccess::Read)
        .is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "iommu",
        "iommu_unmapped",
        "warn",
        false,
    );

    assert!(iommu
        .translate(device, 0x2000, 4, IommuAccess::Write)
        .is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "iommu",
        "iommu_permission",
        "warn",
        false,
    );

    assert!(iommu.lookup_irq(device, 0).is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "iommu",
        "iommu_irq_unmapped",
        "warn",
        false,
    );

    iommu
        .program_irq(
            device,
            0,
            MsiDesc {
                addr: 0xFEE0_0000,
                data: 0x41,
                vector: 0,
            },
        )
        .expect("program irq");
    iommu.mask_irq(device, 0, true).expect("mask irq");
    assert!(iommu.lookup_irq(device, 0).is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "iommu",
        "iommu_irq_masked",
        "warn",
        false,
    );

    // The remapped interrupt is delivered once unmasked.
    iommu.mask_irq(device, 0, false).expect("unmask irq");
    let desc = iommu.lookup_irq(device, 0).expect("irq lookup");
    assert_eq!(desc.data, 0x41);
    recorded.extend(checker.violations());
}

// ── Timing rules ─────────────────────────────────────────────────────

fn timing_cases(cases: &mut Vec<Case>, recorded: &mut Vec<Violation>) {
    let checker = Arc::new(MemChecker::new(CheckerMode::Warn));
    let mut bus = SyncBus::new("checker-v1-timing", 100);
    bus.set_checker(checker.clone());
    bus.advance_to(100).expect("forward");
    assert!(bus.advance_to(50).is_err());
    push_case(
        cases,
        &checker.violations(),
        0,
        "timing",
        "timing_backwards",
        "warn",
        false,
    );
    recorded.extend(checker.violations());
}

// ── DMA rules ────────────────────────────────────────────────────────

struct TestMem {
    data: Mutex<Vec<u8>>,
}

impl TestMem {
    fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; size]),
        })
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

/// A guest memory whose reads always fail, to exercise the copy-error rule.
struct FaultyMem;

impl GuestMem for FaultyMem {
    fn read_guest(&self, addr: u64, _len: usize) -> OmniResult<Vec<u8>> {
        Err(OmniError::AddressNotMapped(addr))
    }

    fn write_guest(&self, _addr: u64, _bytes: &[u8]) -> OmniResult<()> {
        Ok(())
    }
}

struct NoMsi;

impl MsiSender for NoMsi {
    fn send_msi(&self, _desc: &MsiDesc) -> OmniResult<()> {
        Ok(())
    }
}

fn loop_firmware() -> Arc<Vec<u8>> {
    Arc::new(vec![0x6f, 0x00, 0x00, 0x00])
}

fn soc(mem: Option<Arc<dyn GuestMem>>, size: u64) -> RiscvSocDevice {
    RiscvSocDevice::new_with_options(
        (1, 0, 0),
        Arc::new(NoMsi),
        RiscvSocOptions {
            guest_mem: mem,
            guest_size: size,
            firmware: Some(loop_firmware()),
            sriov_vfs: 0,
            ..RiscvSocOptions::default()
        },
    )
    .expect("create SoC")
}

fn write_u32(device: &mut RiscvSocDevice, offset: u64, value: u32) {
    assert!(device.mmio_write(offset, &value.to_le_bytes()));
}

fn write_u64(device: &mut RiscvSocDevice, offset: u64, value: u64) {
    assert!(device.mmio_write(offset, &value.to_le_bytes()));
}

fn read_u32(device: &mut RiscvSocDevice, offset: u64) -> u32 {
    let mut bytes = [0u8; 4];
    assert!(device.mmio_read(offset, &mut bytes));
    u32::from_le_bytes(bytes)
}

fn dma_start(device: &mut RiscvSocDevice, host: u64, inner: u64, len: u32, op: u32) {
    write_u64(device, DMA_HOST_ADDR, host);
    write_u64(device, DMA_INNER_ADDR, inner);
    write_u32(device, DMA_LEN, len);
    write_u32(device, DMA_OP, op);
    write_u32(device, DMA_CTRL, DMA_CTRL_START);
}

fn wait_status(device: &mut RiscvSocDevice, want_done: bool) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = read_u32(device, DMA_STATUS);
        let done = status & DMA_STATUS_DONE != 0;
        let error = status & DMA_STATUS_ERROR != 0;
        if (want_done && done) || (!want_done && error) || Instant::now() > deadline {
            return status;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn dma_cases(cases: &mut Vec<Case>, recorded: &mut Vec<Violation>) {
    let mem = TestMem::new(0x1_0000);
    let mut device = soc(Some(Arc::clone(&mem) as Arc<dyn GuestMem>), 0x1_0000);
    let good_inner = DMA_INNER_BASE + 0x2000;

    // Rejected by validation.
    let failures = [
        ("dma_len_zero", STATUS_EINVAL, 0, good_inner, 0, 0),
        ("dma_bad_op", STATUS_EOPNOTSUPP, 0, good_inner, 16, 2),
        (
            "dma_host_out_of_bounds",
            STATUS_ERANGE,
            0xFFF8,
            good_inner,
            16,
            0,
        ),
        ("dma_not_whitelisted", STATUS_ENOREG, 0, good_inner, 16, 0),
    ];
    for (rule, code, host, inner, len, op) in failures {
        let before = count_rule(&device.dma_violations(), rule);
        dma_start(&mut device, host, inner, len, op);
        let status = read_u32(&mut device, DMA_STATUS);
        assert_eq!(status, DMA_STATUS_ERROR | (code << 16), "{rule}");
        push_case(
            cases,
            &device.dma_violations(),
            before,
            "dma",
            rule,
            "warn",
            false,
        );
    }

    // Whitelist the guest and reject an inner address outside the window.
    write_u64(&mut device, WHITELIST, 0);
    write_u64(&mut device, WHITELIST + 8, 0x1_0000);
    write_u32(&mut device, WHITELIST + 16, 0b111);
    let inner_size = u64::from(read_u32(&mut device, DMA_INNER_SIZE_OFFSET));
    let before = count_rule(&device.dma_violations(), "dma_inner_out_of_bounds");
    dma_start(
        &mut device,
        0,
        DMA_INNER_BASE + inner_size,
        16,
        DMA_OP_COPY_H2D,
    );
    assert_eq!(
        read_u32(&mut device, DMA_STATUS),
        DMA_STATUS_ERROR | (STATUS_ERANGE << 16)
    );
    push_case(
        cases,
        &device.dma_violations(),
        before,
        "dma",
        "dma_inner_out_of_bounds",
        "warn",
        false,
    );

    // A valid H2D transfer completes without a new violation.
    let before_valid = device.dma_violations().len();
    dma_start(&mut device, 0x1000, good_inner, 16, DMA_OP_COPY_H2D);
    let status = wait_status(&mut device, true);
    assert_eq!(status, DMA_STATUS_DONE, "valid DMA");
    assert_eq!(device.dma_violations().len(), before_valid);
    recorded.extend(device.dma_violations());

    // A faulty guest read fails the copy and records dma_copy_error.
    let faulty = Arc::new(FaultyMem);
    let mut faulty_device = soc(Some(faulty as Arc<dyn GuestMem>), 0x1_0000);
    write_u64(&mut faulty_device, WHITELIST, 0);
    write_u64(&mut faulty_device, WHITELIST + 8, 0x1_0000);
    write_u32(&mut faulty_device, WHITELIST + 16, 0b111);
    let before = count_rule(&faulty_device.dma_violations(), "dma_copy_error");
    dma_start(&mut faulty_device, 0, good_inner, 16, DMA_OP_COPY_H2D);
    let status = wait_status(&mut faulty_device, false);
    assert_eq!(
        (status >> 16) & 0xff,
        STATUS_EIO,
        "faulty DMA status {status:#x}"
    );
    push_case(
        cases,
        &faulty_device.dma_violations(),
        before,
        "dma",
        "dma_copy_error",
        "warn",
        false,
    );
    recorded.extend(faulty_device.dma_violations());

    // No guest memory: ENODEV and dma_no_guest.
    let mut no_guest = soc(None, 0);
    let before = count_rule(&no_guest.dma_violations(), "dma_no_guest");
    dma_start(&mut no_guest, 0, good_inner, 16, DMA_OP_COPY_H2D);
    assert_eq!(
        read_u32(&mut no_guest, DMA_STATUS),
        DMA_STATUS_ERROR | (STATUS_ENODEV << 16)
    );
    push_case(
        cases,
        &no_guest.dma_violations(),
        before,
        "dma",
        "dma_no_guest",
        "warn",
        false,
    );
    recorded.extend(no_guest.dma_violations());
}

// ── Report ───────────────────────────────────────────────────────────

fn build_cases() -> (Vec<Case>, Vec<Violation>) {
    let mut cases = Vec::new();
    let mut recorded = Vec::new();
    memory_cases(&mut cases, &mut recorded);
    iommu_cases(&mut cases, &mut recorded);
    timing_cases(&mut cases, &mut recorded);
    dma_cases(&mut cases, &mut recorded);
    (cases, recorded)
}

fn report_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RHETSIM_CHECKER_BENCH_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_TMPDIR") {
        return PathBuf::from(dir).join("checker-v1");
    }
    std::env::temp_dir().join("rhetsim-checker-v1")
}

fn build_json(cases: &[Case], violations: &[Violation]) -> String {
    let summary = ViolationSummary::from_violations(violations);
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"benchmark\": \"rhetsim-p1-checker-v1\",\n");
    out.push_str("  \"schema\": 1,\n");
    out.push_str("  \"cases\": [\n");
    for (index, case) in cases.iter().enumerate() {
        let comma = if index + 1 < cases.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    {{\"area\": \"{}\", \"rule\": \"{}\", \"mode\": \"{}\", \
             \"enforced\": {}, \"count\": {}}}{}",
            case.area, case.rule, case.mode, case.enforced, case.count, comma
        );
    }
    out.push_str("  ],\n");
    out.push_str("  \"summary\": {\n");
    let _ = writeln!(out, "    \"cases\": {},", cases.len());
    let _ = writeln!(out, "    \"recorded\": {},", summary.total);
    out.push_str("    \"by_rule\": [\n");
    for (index, (rule, count)) in summary.by_rule.iter().enumerate() {
        let comma = if index + 1 < summary.by_rule.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "      {{\"rule\": \"{rule}\", \"count\": {count}}}{comma}"
        );
    }
    out.push_str("    ]\n");
    out.push_str("  }\n");
    out.push_str("}\n");
    out
}

fn build_markdown(cases: &[Case], violations: &[Violation]) -> String {
    let summary = ViolationSummary::from_violations(violations);
    let mut out = String::new();
    out.push_str("# RhetSim P1 checker v1 evidence\n\n");
    out.push_str("Memory, IOMMU/interrupt, timing and DMA rules exercised in warn\n");
    out.push_str("and fail modes. Every case must record at least one violation;\n");
    out.push_str("fail-mode cases must also reject the access.\n\n");
    out.push_str("| Area | Rule | Mode | Enforced | Recorded |\n");
    out.push_str("|---|---|---|---:|---:|\n");
    for case in cases {
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} |",
            case.area, case.rule, case.mode, case.enforced, case.count
        );
    }
    out.push_str("\n## Rule summary\n\n");
    let _ = writeln!(out, "Total recorded: **{}**\n", summary.total);
    out.push_str("| Rule | Count |\n|---|---:|\n");
    for (rule, count) in &summary.by_rule {
        let _ = writeln!(out, "| `{rule}` | {count} |");
    }
    out
}

#[test]
fn checker_v1() {
    let (cases, violations) = build_cases();
    for case in &cases {
        assert!(case.count >= 1, "{} / {}", case.area, case.rule);
        if case.mode == "fail" {
            assert!(case.enforced, "fail mode must be enforced");
        }
    }

    let json = build_json(&cases, &violations);
    let markdown = build_markdown(&cases, &violations);
    let dir = report_dir();
    std::fs::create_dir_all(&dir).expect("create report dir");
    std::fs::write(dir.join("checker-v1.json"), &json).expect("write JSON");
    std::fs::write(dir.join("checker-v1.md"), &markdown).expect("write Markdown");
    eprintln!(
        "P1 checker v1 report: {}",
        dir.join("checker-v1.md").display()
    );
}
