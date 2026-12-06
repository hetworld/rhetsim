//! Deterministic K230 AI2D L1 performance report.
//!
//! The report is generated from the pure-performance device's accumulated
//! work ([`crate::device::PerfSnapshot`]). The two timed fidelity levels are
//! computed from the same counters, so one boot yields balanced/accurate
//! rows.
//!
//! All fields are integers, booleans or ASCII strings; there are no
//! timestamps or absolute paths. The digest is FNV-1a64 over the compact
//! canonical JSON (sorted keys, `,`/`:` separators) with the `digest` field
//! omitted, matching the platform scripts' canonicalization.

use crate::device::PerfSnapshot;
use crate::timing::{Ai2dTiming, Ai2dTimingBreakdown};
use crate::work::Ai2dWork;
use rhetsim_core::backend::timing::FidelityLevel;
use std::path::Path;

/// Report inputs captured at the end of a boot.
pub struct Inputs<'a> {
    pub label: &'a str,
    pub config: &'a serde_json::Value,
    pub snapshot: &'a PerfSnapshot,
}

/// Build the report and write `k230-ai2d-perf.json` / `k230-ai2d-perf.md`.
pub fn write_report(dir: &Path, inputs: &Inputs<'_>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("k230-ai2d-perf.json"), build_json(inputs))?;
    std::fs::write(dir.join("k230-ai2d-perf.md"), build_markdown(inputs))?;
    Ok(())
}

/// Build the deterministic JSON report (including the digest).
pub fn build_json(inputs: &Inputs<'_>) -> String {
    let report = Report::new(inputs);
    let mut payload = report.payload();
    let digest = digest_of(&payload);
    payload
        .as_object_mut()
        .expect("report payload is an object")
        .insert(
            "digest".to_string(),
            serde_json::Value::String(format!("fnv1a64:{digest:016x}")),
        );
    serde_json::to_string_pretty(&payload).expect("serialize k230 ai2d perf report")
}

/// Build the human-readable Markdown report.
pub fn build_markdown(inputs: &Inputs<'_>) -> String {
    let report = Report::new(inputs);
    let digest = digest_of(&report.payload());
    report.markdown(digest)
}

/// FNV-1a 64-bit digest.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn digest_of(payload: &serde_json::Value) -> u64 {
    let canonical = serde_json::to_string(payload).expect("serialize canonical ai2d payload");
    fnv1a64(canonical.as_bytes())
}

fn timing_with_config(level: FidelityLevel, config: &serde_json::Value) -> Ai2dTiming {
    Ai2dTiming::for_fidelity(level)
        .expect("timed fidelity level")
        .with_config(config)
}

struct Report<'a> {
    label: &'a str,
    snapshot: &'a PerfSnapshot,
    work: Ai2dWork,
    balanced: Ai2dTiming,
    accurate: Ai2dTiming,
    balanced_breakdown: Ai2dTimingBreakdown,
    accurate_breakdown: Ai2dTimingBreakdown,
}

impl<'a> Report<'a> {
    fn new(inputs: &Inputs<'a>) -> Self {
        let balanced = timing_with_config(FidelityLevel::Loose, inputs.config);
        let accurate = timing_with_config(FidelityLevel::Approximate, inputs.config);
        let work = inputs.snapshot.work;
        Self {
            label: inputs.label,
            snapshot: inputs.snapshot,
            work,
            balanced,
            accurate,
            balanced_breakdown: balanced.account(&work),
            accurate_breakdown: accurate.account(&work),
        }
    }

    fn payload(&self) -> serde_json::Value {
        serde_json::json!({
            "report": "rhetsim-k230-ai2d-perf",
            "schema": 1,
            "label": self.label,
            "workload": self.label,
            "levels": ["fast", "balanced", "accurate"],
            "assumptions": [
                "Jobs complete at the modeled deadline; the boot loop advances CLINT time and raises the AI2D level IRQ 191, and the device does not write the resized output.",
                "Work counters come from the shared decoded register window and equal the functional model's executed row/pixel/byte counts.",
                "The AI2D model processes two output pixels per cycle at an assumed 800 MHz and is bound by the internal line-buffer bandwidth.",
                "Each tile pays a fixed 100 ns DMA latency and 200 ns trigger/decode overhead; queued tiles execute serially, one at a time.",
                "DDR is the CanMV-K230 LPDDR3 part, modeled as 8 bytes/ns.",
            ],
            "verification": {
                "source": "performance",
                "jobs": self.snapshot.jobs,
                "failed_jobs": self.snapshot.failed_jobs,
            },
            "models": {
                "ai2d": {
                    "fast": serde_json::Value::Null,
                    "balanced": timing_json(&self.balanced),
                    "accurate": timing_json(&self.accurate),
                }
            },
            "ai2d": {
                "metrics": metrics_json(&self.work, self.snapshot.failed_jobs),
                "timing": {
                    "fast": serde_json::Value::Null,
                    "balanced": breakdown_json(&self.balanced_breakdown),
                    "accurate": breakdown_json(&self.accurate_breakdown),
                },
            },
            "dram": {
                "standard": "LPDDR3",
                "model_ddr_bytes_per_ns": self.balanced.ddr_bytes_per_ns,
                "assumed_latency_ns": self.balanced.dma_latency_ns,
            },
        })
    }

    fn markdown(&self, digest: u64) -> String {
        let b = &self.balanced_breakdown;
        let a = &self.accurate_breakdown;
        format!(
            "# RhetSim K230 AI2D L1 performance report\n\
             \n\
             - label: `{}`\n\
             - source: `performance`\n\
             - jobs: {} (failed {})\n\
             - digest: `fnv1a64:{digest:016x}`\n\
             \n\
             ## Work\n\
             \n\
             | Metric | Value |\n\
             |---|---:|\n\
             | content pixels | {} |\n\
             | pad pixels | {} |\n\
             | total pixels | {} |\n\
             | bilinear taps | {} |\n\
             | source bytes | {} |\n\
             | destination bytes | {} |\n\
             | total bytes | {} |\n\
             | DMA reads | {} |\n\
             | DMA writes | {} |\n\
             | DMA transactions | {} |\n\
             \n\
             ## Timing\n\
             \n\
             | Level | compute ns | memory ns | core ns | overhead ns | duration ns |\n\
             |---|---:|---:|---:|---:|---:|\n\
             | balanced | {} | {} | {} | {} | {} |\n\
             | accurate | {} | {} | {} | {} | {} |\n\
             \n\
             ## Assumptions\n\
             \n\
             - {} Hz, {} pixels/cycle, line buffer {} bytes/ns.\n\
             - DDR {} bytes/ns, {} ns DMA latency, {} ns tile overhead.\n\
             - balanced overlaps compute and memory; accurate serializes them.\n\
             - The performance device raises IRQ 191 at the deadline and writes no output tiles.\n",
            self.label,
            b.jobs,
            self.snapshot.failed_jobs,
            b.output_pixels,
            b.pad_pixels,
            b.output_pixels.saturating_add(b.pad_pixels),
            b.taps,
            b.src_bytes,
            b.dst_bytes,
            b.src_bytes.saturating_add(b.dst_bytes),
            b.jobs,
            b.jobs,
            b.jobs,
            b.compute_ns,
            b.memory_ns,
            b.core_ns,
            b.overhead_ns,
            b.duration_ns,
            a.compute_ns,
            a.memory_ns,
            a.core_ns,
            a.overhead_ns,
            a.duration_ns,
            self.balanced.clock_hz,
            self.balanced.pixels_per_cycle,
            self.balanced.sram_bytes_per_ns,
            self.balanced.ddr_bytes_per_ns,
            self.balanced.dma_latency_ns,
            self.balanced.tile_overhead_ns,
        )
    }
}

fn metrics_json(work: &Ai2dWork, failed_jobs: u64) -> serde_json::Value {
    serde_json::json!({
        "jobs": work.jobs,
        "output_pixels": work.output_pixels,
        "pad_pixels": work.pad_pixels,
        "total_pixels": work.pixels(),
        "taps": work.taps,
        "src_bytes": work.src_bytes,
        "dst_bytes": work.dst_bytes,
        "total_bytes": work.bytes(),
        "dma_reads": work.dma_reads,
        "dma_writes": work.dma_writes,
        "dma_ops": work.dma_ops(),
        "failed_jobs": failed_jobs,
    })
}

fn timing_json(timing: &Ai2dTiming) -> serde_json::Value {
    serde_json::json!({
        "clock_hz": timing.clock_hz,
        "pixels_per_cycle": timing.pixels_per_cycle,
        "sram_bytes_per_ns": timing.sram_bytes_per_ns,
        "ddr_bytes_per_ns": timing.ddr_bytes_per_ns,
        "dma_latency_ns": timing.dma_latency_ns,
        "tile_overhead_ns": timing.tile_overhead_ns,
        "overlap": timing.overlap,
    })
}

fn breakdown_json(breakdown: &Ai2dTimingBreakdown) -> serde_json::Value {
    serde_json::json!({
        "jobs": breakdown.jobs,
        "output_pixels": breakdown.output_pixels,
        "pad_pixels": breakdown.pad_pixels,
        "taps": breakdown.taps,
        "src_bytes": breakdown.src_bytes,
        "dst_bytes": breakdown.dst_bytes,
        "px_ns": breakdown.px_ns,
        "sram_ns": breakdown.sram_ns,
        "compute_ns": breakdown.compute_ns,
        "transfer_ns": breakdown.transfer_ns,
        "memory_ns": breakdown.memory_ns,
        "core_ns": breakdown.core_ns,
        "overhead_ns": breakdown.overhead_ns,
        "stall_ns": breakdown.stall_ns,
        "duration_ns": breakdown.duration_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> PerfSnapshot {
        PerfSnapshot {
            work: Ai2dWork {
                jobs: 15,
                output_pixels: 172_800,
                pad_pixels: 134_400,
                taps: 691_200,
                src_bytes: 277_560,
                dst_bytes: 307_200,
                dma_reads: 1_620,
                dma_writes: 1_350,
            },
            jobs: 15,
            failed_jobs: 0,
            last_duration_ns: 111_000,
            pending: false,
        }
    }

    fn inputs<'a>(snapshot: &'a PerfSnapshot, config: &'a serde_json::Value) -> Inputs<'a> {
        Inputs {
            label: "ai-full",
            config,
            snapshot,
        }
    }

    #[test]
    fn report_is_deterministic_and_digested() {
        let snapshot = snapshot();
        let config = serde_json::json!({});
        let first = build_json(&inputs(&snapshot, &config));
        let second = build_json(&inputs(&snapshot, &config));
        assert_eq!(first, second);
        let payload: serde_json::Value = serde_json::from_str(&first).expect("json");
        let digest = payload
            .get("digest")
            .and_then(|value| value.as_str())
            .expect("digest");
        let mut unsigned = payload.clone();
        unsigned.as_object_mut().unwrap().remove("digest");
        assert_eq!(digest, format!("fnv1a64:{:016x}", digest_of(&unsigned)));
        assert_eq!(payload["report"], "rhetsim-k230-ai2d-perf");
        assert_eq!(payload["schema"], 1);
        assert!(payload["models"]["ai2d"]["fast"].is_null());
    }

    #[test]
    fn metrics_and_timing_identities_hold() {
        let snapshot = snapshot();
        let config = serde_json::json!({});
        let payload: serde_json::Value =
            serde_json::from_str(&build_json(&inputs(&snapshot, &config))).expect("json");
        let metrics = &payload["ai2d"]["metrics"];
        assert_eq!(metrics["taps"], 691_200u64);
        assert_eq!(
            metrics["dst_bytes"].as_u64().unwrap(),
            metrics["output_pixels"].as_u64().unwrap() + metrics["pad_pixels"].as_u64().unwrap()
        );
        assert_eq!(
            metrics["total_bytes"].as_u64().unwrap(),
            metrics["src_bytes"].as_u64().unwrap() + metrics["dst_bytes"].as_u64().unwrap()
        );
        let balanced = &payload["ai2d"]["timing"]["balanced"];
        assert_eq!(balanced["duration_ns"], 111_000u64);
        assert_eq!(
            balanced["duration_ns"].as_u64().unwrap(),
            balanced["core_ns"].as_u64().unwrap()
                + balanced["overhead_ns"].as_u64().unwrap()
                + balanced["stall_ns"].as_u64().unwrap()
        );
        let accurate = &payload["ai2d"]["timing"]["accurate"];
        assert!(
            accurate["duration_ns"].as_u64().unwrap() > balanced["duration_ns"].as_u64().unwrap()
        );
        assert_eq!(payload["verification"]["source"], "performance");
        assert!(payload["verification"].get("functional_steps").is_none());
        assert!(payload["verification"].get("match").is_none());
    }

    #[test]
    fn config_overrides_reach_both_levels() {
        let snapshot = snapshot();
        let config = serde_json::json!({ "clock_hz": 1_000_000_000u64 });
        let payload: serde_json::Value =
            serde_json::from_str(&build_json(&inputs(&snapshot, &config))).expect("json");
        assert_eq!(
            payload["models"]["ai2d"]["balanced"]["clock_hz"],
            1_000_000_000u64
        );
        assert_eq!(
            payload["models"]["ai2d"]["accurate"]["clock_hz"],
            1_000_000_000u64
        );
    }

    #[test]
    fn markdown_covers_the_sections() {
        let snapshot = snapshot();
        let config = serde_json::json!({});
        let markdown = build_markdown(&inputs(&snapshot, &config));
        for text in [
            "# RhetSim K230 AI2D L1 performance report",
            "## Work",
            "## Timing",
            "## Assumptions",
            "balanced",
            "accurate",
            "IRQ 191",
        ] {
            assert!(markdown.contains(text), "missing {text}");
        }
    }
}
