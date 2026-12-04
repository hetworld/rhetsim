//! N4 NPU benchmark and fidelity-consistency evidence.
//!
//! Runs three INT8 GEMMs (compute-bound, medium and memory-bound) plus a
//! softmax under the L0 functional model and the L2/L3 analytical models.
//! Every model must produce the same output as the scalar golden; the timed
//! models must reproduce the analytical latency breakdown exactly.
//!
//! The test writes a deterministic JSON + Markdown report. Set
//! `RHETSIM_NPU_BENCH_DIR` to choose the directory; otherwise the report goes
//! to `$CARGO_TARGET_TMPDIR/npu-benchmark` (or the system temp dir).

use rhetsim_accel_npu::desc::{dtype, opcode, Descriptor};
use rhetsim_accel_npu::timing::NpuTiming;
use rhetsim_accel_npu::{
    Npu, NpuMetrics, REG_CONTROL, REG_DOORBELL, REG_QUEUE_BASE_HI, REG_QUEUE_BASE_LO,
    REG_QUEUE_HEAD, REG_QUEUE_SIZE, REG_QUEUE_TAIL,
};
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_mem_dram::Dram;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

const NPU_BASE: u64 = 0x1000_1000;
const DRAM_SIZE: usize = 0x10_0000;
const QUEUE_BASE: u64 = 0x1000;
const QUEUE_SIZE: u32 = 128;
const INPUT_BASE: u64 = 0x4000;
const OUTPUT_BASE: u64 = 0x2_0000;
const QUEUE_DEPTH: u32 = 64;

#[derive(Clone, Copy)]
enum Op {
    Gemm { m: u32, n: u32, k: u32 },
    Softmax { n: u32 },
}

struct Case {
    name: &'static str,
    op: Op,
}

struct Level {
    name: &'static str,
    fidelity: FidelityLevel,
}

const CASES: [Case; 4] = [
    Case {
        name: "gemm-16x16x16",
        op: Op::Gemm {
            m: 16,
            n: 16,
            k: 16,
        },
    },
    Case {
        name: "gemm-64x64x64",
        op: Op::Gemm {
            m: 64,
            n: 64,
            k: 64,
        },
    },
    // K == 1 makes the three 256 KiB output bytes dominate the work.
    Case {
        name: "gemm-256x256x1-memory-bound",
        op: Op::Gemm {
            m: 256,
            n: 256,
            k: 1,
        },
    },
    Case {
        name: "softmax-256",
        op: Op::Softmax { n: 256 },
    },
];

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

#[derive(Clone)]
struct Row {
    case: &'static str,
    level: &'static str,
    checksum: u64,
    macs: u64,
    bytes: u64,
    compute_ns: u64,
    memory_ns: u64,
    overhead_ns: u64,
    stall_ns: u64,
    duration_ns: u64,
    total_duration_ns: u64,
}

impl Row {
    /// MACs (or equivalent operations) per nanosecond.
    fn modeled_gops(&self) -> f64 {
        if self.duration_ns == 0 {
            0.0
        } else {
            self.macs as f64 / self.duration_ns as f64
        }
    }
}

fn test_bus() -> Arc<MemBus> {
    let mut bus = MemBus::new("npu-bench");
    bus.map(
        Arc::new(Dram::with_base("dram0", DRAM_SIZE, 0)) as Arc<dyn MemTarget>,
        0,
        MemAttrs::rw(),
        None,
    )
    .expect("map dram");
    Arc::new(bus)
}

fn new_npu(level: &Level) -> (Arc<MemBus>, Npu) {
    let bus = test_bus();
    let npu = match NpuTiming::for_fidelity(level.fidelity) {
        Some(timing) => Npu::with_bus_and_timing("npu0", NPU_BASE, Arc::clone(&bus), timing),
        None => Npu::with_bus("npu0", NPU_BASE, Arc::clone(&bus)),
    };
    npu.write(REG_QUEUE_BASE_LO, MemAccessSize::U32, QUEUE_BASE)
        .expect("queue base lo");
    npu.write(REG_QUEUE_BASE_HI, MemAccessSize::U32, 0)
        .expect("queue base hi");
    npu.write(REG_QUEUE_SIZE, MemAccessSize::U32, u64::from(QUEUE_SIZE))
        .expect("queue size");
    npu.write(REG_CONTROL, MemAccessSize::U32, 1)
        .expect("enable");
    (bus, npu)
}

fn write_bytes(bus: &MemBus, addr: u64, data: &[u8]) {
    for (offset, byte) in data.iter().enumerate() {
        bus.write(addr + offset as u64, MemAccessSize::U8, u64::from(*byte), 0)
            .expect("write byte");
    }
}

fn write_descriptor(bus: &MemBus, descriptor: &Descriptor) {
    write_bytes(bus, QUEUE_BASE, &descriptor.encode());
}

fn submit(npu: &Npu) {
    npu.write(REG_QUEUE_TAIL, MemAccessSize::U32, 1)
        .expect("tail");
    npu.write(REG_DOORBELL, MemAccessSize::U32, 1)
        .expect("doorbell");
    assert_eq!(
        npu.read(REG_QUEUE_HEAD, MemAccessSize::U32).expect("head") as u32,
        1,
        "descriptor was not consumed"
    );
}

/// Deterministic INT8 input in [-125, 125].
fn int8_value(index: u64) -> i8 {
    (((index * 37 + 11) % 251) as i32 - 125) as i8
}

fn gemm_inputs(m: u32, n: u32, k: u32) -> (Vec<i8>, Vec<i8>) {
    let a_len = u64::from(m) * u64::from(k);
    let b_len = u64::from(k) * u64::from(n);
    let a = (0..a_len).map(int8_value).collect();
    let b = (a_len..a_len + b_len).map(int8_value).collect();
    (a, b)
}

fn golden_gemm(m: u32, n: u32, k: u32, a: &[i8], b: &[i8]) -> Vec<u32> {
    let mut output = Vec::with_capacity((m * n) as usize);
    for i in 0..m as usize {
        for j in 0..n as usize {
            let mut acc = 0i32;
            for kk in 0..k as usize {
                acc += i32::from(a[i * k as usize + kk]) * i32::from(b[kk * n as usize + j]);
            }
            output.push(acc as u32);
        }
    }
    output
}

fn run_gemm(level: &Level, case: &Case, m: u32, n: u32, k: u32) -> Row {
    let (bus, npu) = new_npu(level);
    let (a, b) = gemm_inputs(m, n, k);
    let mut input = Vec::with_capacity(a.len() + b.len());
    for value in a.iter().chain(b.iter()) {
        input.push(*value as u8);
    }
    write_bytes(&bus, INPUT_BASE, &input);
    write_descriptor(
        &bus,
        &Descriptor {
            opcode: opcode::GEMM_INT8,
            input_addr: INPUT_BASE,
            input_len: input.len() as u64,
            output_addr: OUTPUT_BASE,
            output_len: u64::from(m) * u64::from(n) * 4,
            m,
            n,
            k,
            dtype: dtype::INT8,
            ..Descriptor::default()
        },
    );
    submit(&npu);

    let golden = golden_gemm(m, n, k, &a, &b);
    let mut checksum = 0u64;
    for (index, expected) in golden.iter().enumerate() {
        let actual = bus
            .read(OUTPUT_BASE + index as u64 * 4, MemAccessSize::U32, 0)
            .expect("read C") as u32;
        assert_eq!(actual, *expected, "{} C[{index}]", case.name);
        checksum = checksum.wrapping_add(u64::from(actual));
    }
    row_from_case(level, case, checksum, &npu)
}

fn run_softmax(level: &Level, case: &Case, n: u32) -> Row {
    let (bus, npu) = new_npu(level);
    // Exact integer values keep the input and checksum reproducible everywhere.
    let values: Vec<f32> = (0..n).map(|index| (index % 17) as f32 - 8.0).collect();
    let mut input = Vec::with_capacity(values.len() * 4);
    for value in &values {
        input.extend_from_slice(&value.to_le_bytes());
    }
    write_bytes(&bus, INPUT_BASE, &input);
    write_descriptor(
        &bus,
        &Descriptor {
            opcode: opcode::SOFTMAX,
            input_addr: INPUT_BASE,
            input_len: input.len() as u64,
            output_addr: OUTPUT_BASE,
            output_len: input.len() as u64,
            n,
            dtype: dtype::FP32,
            ..Descriptor::default()
        },
    );
    submit(&npu);

    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = values.iter().map(|value| (value - max).exp()).collect();
    let sum: f32 = exps.iter().sum();
    let mut checksum = 0u64;
    for (index, value) in exps.iter().enumerate() {
        let expected = value / sum;
        let bits = bus
            .read(OUTPUT_BASE + index as u64 * 4, MemAccessSize::U32, 0)
            .expect("read softmax") as u32;
        let actual = f32::from_bits(bits);
        assert!(
            (actual - expected).abs() < 1e-6,
            "{} softmax[{index}] = {actual}, expected {expected}",
            case.name
        );
        checksum = checksum.wrapping_add(u64::from(bits));
    }
    row_from_case(level, case, checksum, &npu)
}

fn row_from_case(level: &Level, case: &Case, checksum: u64, npu: &Npu) -> Row {
    let metrics = npu.metrics();
    match NpuTiming::for_fidelity(level.fidelity) {
        Some(timing) => {
            let expected = match case.op {
                Op::Gemm { m, n, k } => timing.gemm(m, n, k),
                Op::Softmax { n } => timing.softmax(n),
            };
            assert_eq!(
                metrics.last, expected,
                "{} {} metrics do not match the analytical model",
                case.name, level.name
            );
            assert_eq!(
                metrics.last.duration_ns,
                timing.core_ns(&metrics.last) + metrics.last.overhead_ns + metrics.last.stall_ns
            );
            assert_eq!(metrics.descriptors, 1);
        }
        None => assert_eq!(
            metrics,
            NpuMetrics::default(),
            "{} {} functional model must not report timing",
            case.name,
            level.name
        ),
    }
    Row {
        case: case.name,
        level: level.name,
        checksum,
        macs: metrics.last.macs,
        bytes: metrics.last.bytes,
        compute_ns: metrics.last.compute_ns,
        memory_ns: metrics.last.memory_ns,
        overhead_ns: metrics.last.overhead_ns,
        stall_ns: metrics.last.stall_ns,
        duration_ns: metrics.last.duration_ns,
        total_duration_ns: metrics.total_duration_ns,
    }
}

fn run_case(level: &Level, case: &Case) -> Row {
    match case.op {
        Op::Gemm { m, n, k } => run_gemm(level, case, m, n, k),
        Op::Softmax { n } => run_softmax(level, case, n),
    }
}

fn build_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for case in &CASES {
        let mut checksum = None;
        let mut previous_duration = None;
        for level in &LEVELS {
            let row = run_case(level, case);
            // The same case must compute the same bits under every model.
            match checksum {
                None => checksum = Some(row.checksum),
                Some(expected) => assert_eq!(
                    row.checksum, expected,
                    "{} result differs under {}",
                    case.name, level.name
                ),
            }
            // L3 serializes compute and memory, so it is never faster than L2.
            if let (Some(previous), "accurate") = (previous_duration, level.name) {
                assert!(
                    row.duration_ns >= previous,
                    "{} accurate is faster than balanced",
                    case.name
                );
            }
            previous_duration = Some(row.duration_ns);
            rows.push(row);
        }
    }
    rows
}

fn timing_parameters(level: &Level) -> Option<NpuTiming> {
    NpuTiming::for_fidelity(level.fidelity)
}

fn build_json(rows: &[Row]) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"benchmark\": \"rhetsim-npu-n4\",\n");
    out.push_str("  \"schema\": 1,\n");
    let _ = writeln!(out, "  \"queue_depth\": {QUEUE_DEPTH},");
    out.push_str("  \"assumptions\": [\n");
    out.push_str("    \"INT8 MAC array issues macs_per_cycle at clock_hz\",\n");
    out.push_str("    \"compute is bounded by MAC issue and internal SRAM bandwidth\",\n");
    out.push_str("    \"memory is DMA latency plus DMA bandwidth\",\n");
    out.push_str("    \"balanced overlaps compute and memory; accurate serializes them\",\n");
    out.push_str("    \"one fixed start/completion overhead per descriptor\"\n");
    out.push_str("  ],\n");
    out.push_str("  \"models\": {\n");
    for (index, level) in LEVELS.iter().enumerate() {
        let comma = if index + 1 < LEVELS.len() { "," } else { "" };
        match timing_parameters(level) {
            Some(timing) => {
                let _ = writeln!(
                    out,
                    "    \"{}\": {{\"clock_hz\": {}, \"macs_per_cycle\": {}, \
                     \"sram_bytes_per_ns\": {}, \"dma_bytes_per_ns\": {}, \
                     \"dma_latency_ns\": {}, \"queue_overhead_ns\": {}, \
                     \"queue_depth\": {}, \"overlap\": {}}}{}",
                    level.name,
                    timing.clock_hz,
                    timing.macs_per_cycle,
                    timing.sram_bytes_per_ns,
                    timing.dma_bytes_per_ns,
                    timing.dma_latency_ns,
                    timing.queue_overhead_ns,
                    timing.queue_depth,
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
            "    {{\"case\": \"{}\", \"level\": \"{}\", \"checksum\": {}, \
             \"macs\": {}, \"bytes\": {}, \"compute_ns\": {}, \"memory_ns\": {}, \
             \"overhead_ns\": {}, \"stall_ns\": {}, \"duration_ns\": {}, \
             \"total_duration_ns\": {}, \"modeled_gops\": {:.6}}}{}",
            row.case,
            row.level,
            row.checksum,
            row.macs,
            row.bytes,
            row.compute_ns,
            row.memory_ns,
            row.overhead_ns,
            row.stall_ns,
            row.duration_ns,
            row.total_duration_ns,
            row.modeled_gops(),
            comma
        );
    }
    out.push_str("  ]\n");
    out.push_str("}\n");
    out
}

fn build_markdown(rows: &[Row]) -> String {
    let mut out = String::new();
    out.push_str("# RhetSim NPU N4 benchmark\n\n");
    out.push_str(
        "Deterministic benchmark of the `rhetsim-accel-npu` analytical timing \
         model. The same fixed workload runs under L0 (fast), L2 (balanced) and \
         L3 (accurate); all models must produce identical results, and the \
         modeled latency is decomposed into compute, memory, overhead and \
         queue-backpressure components.\n\n",
    );
    out.push_str("## Model assumptions\n\n");
    for line in [
        "INT8 MAC array issues `macs_per_cycle` at `clock_hz`.",
        "Compute time is the larger of MAC issue time and SRAM bandwidth time.",
        "Memory time is DMA latency plus DMA transfer time.",
        "Balanced overlaps compute and memory; accurate serializes them.",
        "Each descriptor pays one fixed start/completion overhead.",
        "Queue backpressure adds one DMA latency at/after `queue_depth`.",
    ] {
        let _ = writeln!(out, "- {line}");
    }
    out.push_str("\n## Parameters\n\n");
    out.push_str(
        "| model | clock | MACs/cycle | SRAM B/ns | DMA B/ns | DMA latency | \
         overhead | queue depth | overlap |\n",
    );
    out.push_str("|---|---|---|---|---|---|---|---|---|\n");
    for level in &LEVELS {
        match timing_parameters(level) {
            Some(timing) => {
                let _ = writeln!(
                    out,
                    "| {} | {} Hz | {} | {} | {} | {} ns | {} ns | {} | {} |",
                    level.name,
                    timing.clock_hz,
                    timing.macs_per_cycle,
                    timing.sram_bytes_per_ns,
                    timing.dma_bytes_per_ns,
                    timing.dma_latency_ns,
                    timing.queue_overhead_ns,
                    timing.queue_depth,
                    timing.overlap
                );
            }
            None => {
                let _ = writeln!(out, "| {} | - | - | - | - | - | - | - | - |", level.name);
            }
        }
    }
    out.push_str("\n## Results\n\n");
    out.push_str(
        "| case | model | MACs | bytes | compute ns | memory ns | overhead ns | \
         stall ns | duration ns | modeled GOP/s |\n",
    );
    out.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for row in rows {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.3} |",
            row.case,
            row.level,
            row.macs,
            row.bytes,
            row.compute_ns,
            row.memory_ns,
            row.overhead_ns,
            row.stall_ns,
            row.duration_ns,
            row.modeled_gops()
        );
    }
    out.push_str("\n## Decomposition\n\n");
    out.push_str(
        "`duration_ns = core_ns + overhead_ns + stall_ns`, where `core_ns` is \
         `max(compute_ns, memory_ns)` for balanced and \
         `compute_ns + memory_ns` for accurate. `total_duration_ns` is the \
         device counter (`REG_TOTAL_DURATION_*`).\n\n",
    );
    out.push_str("## Reproduction\n\n");
    out.push_str(
        "```bash\ncargo test -p rhetsim-runtime --test npu_benchmark -- --nocapture\n```\n",
    );
    out
}

fn report_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RHETSIM_NPU_BENCH_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_TMPDIR") {
        return PathBuf::from(dir).join("npu-benchmark");
    }
    std::env::temp_dir().join("rhetsim-npu-benchmark")
}

#[test]
fn npu_benchmark_reports_fidelity_consistency() {
    let rows = build_rows();
    let json = build_json(&rows);
    let markdown = build_markdown(&rows);

    // A second, independent run must produce byte-identical evidence.
    let second_rows = build_rows();
    assert_eq!(
        json,
        build_json(&second_rows),
        "JSON report is not deterministic"
    );
    assert_eq!(
        markdown,
        build_markdown(&second_rows),
        "Markdown report is not deterministic"
    );

    let dir = report_dir();
    std::fs::create_dir_all(&dir).expect("create report dir");
    let json_path = dir.join("npu-benchmark.json");
    let markdown_path = dir.join("npu-benchmark.md");
    std::fs::write(&json_path, &json).expect("write JSON report");
    std::fs::write(&markdown_path, &markdown).expect("write Markdown report");

    eprintln!(
        "N4 benchmark: {} rows, report={}, markdown={}",
        rows.len(),
        json_path.display(),
        markdown_path.display()
    );
    for row in &rows {
        if row.duration_ns > 0 {
            eprintln!(
                "  {:<30} {:<9} compute={:>6} ns memory={:>6} ns overhead={:>4} ns \
                 duration={:>7} ns ({:.3} GOP/s)",
                row.case,
                row.level,
                row.compute_ns,
                row.memory_ns,
                row.overhead_ns,
                row.duration_ns,
                row.modeled_gops()
            );
        }
    }
}
