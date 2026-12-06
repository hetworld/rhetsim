//! Deterministic K230 end-to-end AI2D -> KPU pipeline performance report.
//!
//! The individual stage reports describe the two pure-performance devices in
//! isolation. This report composes them for the official single-inference
//! pipeline (AI2D preprocessing, then the KPU model): it accounts both stages
//! at the balanced and accurate fidelity levels, sums their durations in
//! stage order, and derives an integer milli-FPS from the pipeline latency.
//!
//! All fields are integers, booleans or ASCII strings; there are no
//! timestamps or absolute paths. The digest is FNV-1a64 over the compact
//! canonical JSON (sorted keys, `,`/`:` separators) with the `digest` field
//! omitted, matching the existing K230 performance reports.

use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_perf_ai2d::timing::{Ai2dTiming, Ai2dTimingBreakdown};
use rhetsim_perf_kpu::timing::{KpuTiming, KpuTimingBreakdown};
use std::path::Path;

/// Report inputs captured at the end of a dual-performance boot.
pub struct Inputs<'a> {
    pub label: &'a str,
    pub kpu_config: &'a serde_json::Value,
    pub ai2d_config: &'a serde_json::Value,
    pub kpu: &'a rhetsim_perf_kpu::PerfSnapshot,
    pub ai2d: &'a rhetsim_perf_ai2d::PerfSnapshot,
}

/// Values written to the report; the CLI logs the same numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub ai2d_jobs: u64,
    pub kpu_jobs: u64,
    pub ai2d_failed_jobs: u64,
    pub kpu_failed_jobs: u64,
    pub ai2d_pending: bool,
    pub kpu_pending: bool,
    pub balanced_ai2d_ns: u64,
    pub balanced_kpu_ns: u64,
    pub balanced_ns: u64,
    pub balanced_fps_milli: u64,
    pub accurate_ai2d_ns: u64,
    pub accurate_kpu_ns: u64,
    pub accurate_ns: u64,
    pub accurate_fps_milli: u64,
}

/// Write `k230-pipeline-perf.json` / `.md` and return the values written.
pub fn write_report(dir: &Path, inputs: &Inputs<'_>) -> std::io::Result<Summary> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("k230-pipeline-perf.json"), build_json(inputs))?;
    std::fs::write(dir.join("k230-pipeline-perf.md"), build_markdown(inputs))?;
    Ok(summarize(inputs))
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
    serde_json::to_string_pretty(&payload).expect("serialize k230 pipeline perf report")
}

/// Build the human-readable Markdown report.
pub fn build_markdown(inputs: &Inputs<'_>) -> String {
    let report = Report::new(inputs);
    let digest = digest_of(&report.payload());
    report.markdown(digest)
}

/// The report's numeric summary (used for the boot log).
pub fn summarize(inputs: &Inputs<'_>) -> Summary {
    let report = Report::new(inputs);
    Summary {
        ai2d_jobs: inputs.ai2d.jobs,
        kpu_jobs: inputs.kpu.jobs,
        ai2d_failed_jobs: inputs.ai2d.failed_jobs,
        kpu_failed_jobs: inputs.kpu.failed_jobs,
        ai2d_pending: inputs.ai2d.pending,
        kpu_pending: inputs.kpu.pending,
        balanced_ai2d_ns: report.ai2d_balanced_bd.duration_ns,
        balanced_kpu_ns: report.kpu_balanced_bd.duration_ns,
        balanced_ns: report.balanced_ns(),
        balanced_fps_milli: report.balanced_fps_milli(),
        accurate_ai2d_ns: report.ai2d_accurate_bd.duration_ns,
        accurate_kpu_ns: report.kpu_accurate_bd.duration_ns,
        accurate_ns: report.accurate_ns(),
        accurate_fps_milli: report.accurate_fps_milli(),
    }
}

/// FNV-1a 64-bit digest.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn digest_of(payload: &serde_json::Value) -> u64 {
    let canonical = serde_json::to_string(payload).expect("serialize canonical pipeline payload");
    fnv1a64(canonical.as_bytes())
}

fn kpu_timing(level: FidelityLevel, config: &serde_json::Value) -> KpuTiming {
    KpuTiming::for_fidelity(level)
        .expect("timed fidelity level")
        .with_config(config)
}

fn ai2d_timing(level: FidelityLevel, config: &serde_json::Value) -> Ai2dTiming {
    Ai2dTiming::for_fidelity(level)
        .expect("timed fidelity level")
        .with_config(config)
}

/// Integer milli-FPS from a pipeline latency, matching `KpuTiming::calibrate`.
fn fps_milli(duration_ns: u64) -> u64 {
    1_000_000_000_000u64 / duration_ns.max(1)
}

struct Report<'a> {
    label: &'a str,
    ai2d: &'a rhetsim_perf_ai2d::PerfSnapshot,
    kpu: &'a rhetsim_perf_kpu::PerfSnapshot,
    ai2d_balanced: Ai2dTiming,
    ai2d_accurate: Ai2dTiming,
    kpu_balanced: KpuTiming,
    kpu_accurate: KpuTiming,
    ai2d_balanced_bd: Ai2dTimingBreakdown,
    ai2d_accurate_bd: Ai2dTimingBreakdown,
    kpu_balanced_bd: KpuTimingBreakdown,
    kpu_accurate_bd: KpuTimingBreakdown,
}

impl<'a> Report<'a> {
    fn new(inputs: &Inputs<'a>) -> Self {
        let ai2d_balanced = ai2d_timing(FidelityLevel::Loose, inputs.ai2d_config);
        let ai2d_accurate = ai2d_timing(FidelityLevel::Approximate, inputs.ai2d_config);
        let kpu_balanced = kpu_timing(FidelityLevel::Loose, inputs.kpu_config);
        let kpu_accurate = kpu_timing(FidelityLevel::Approximate, inputs.kpu_config);
        Self {
            label: inputs.label,
            ai2d: inputs.ai2d,
            kpu: inputs.kpu,
            ai2d_balanced_bd: ai2d_balanced.account(&inputs.ai2d.work),
            ai2d_accurate_bd: ai2d_accurate.account(&inputs.ai2d.work),
            kpu_balanced_bd: kpu_balanced.account(&inputs.kpu.work),
            kpu_accurate_bd: kpu_accurate.account(&inputs.kpu.work),
            ai2d_balanced,
            ai2d_accurate,
            kpu_balanced,
            kpu_accurate,
        }
    }

    fn balanced_ns(&self) -> u64 {
        self.ai2d_balanced_bd
            .duration_ns
            .saturating_add(self.kpu_balanced_bd.duration_ns)
    }

    fn accurate_ns(&self) -> u64 {
        self.ai2d_accurate_bd
            .duration_ns
            .saturating_add(self.kpu_accurate_bd.duration_ns)
    }

    fn balanced_fps_milli(&self) -> u64 {
        fps_milli(self.balanced_ns())
    }

    fn accurate_fps_milli(&self) -> u64 {
        fps_milli(self.accurate_ns())
    }

    fn payload(&self) -> serde_json::Value {
        serde_json::json!({
            "report": "rhetsim-k230-pipeline-perf",
            "schema": 1,
            "label": self.label,
            "workload": self.label,
            "levels": ["fast", "balanced", "accurate"],
            "stage_order": ["ai2d", "kpu"],
            "assumptions": [
                "Stages run back-to-back for one inference: duration_ns = ai2d_ns + kpu_ns; steady-state overlap across frames is not modeled.",
                "The stage order is AI2D then KPU: every AI2D tile completes before the KPU jobs start.",
                "fps_milli is thousandths of a frame per second: floor(1_000_000_000_000 / max(duration_ns, 1)).",
                "Only a boot with both pure-performance devices produces this report; fast has no functional timing and is null.",
                "Stage timing parameters come from each unit's manifest config, with the same defaults and overrides as the individual stage reports.",
            ],
            "models": {
                "ai2d": {
                    "fast": serde_json::Value::Null,
                    "balanced": ai2d_params_json(&self.ai2d_balanced),
                    "accurate": ai2d_params_json(&self.ai2d_accurate),
                },
                "kpu": {
                    "fast": serde_json::Value::Null,
                    "balanced": kpu_params_json(&self.kpu_balanced),
                    "accurate": kpu_params_json(&self.kpu_accurate),
                },
            },
            "stages": {
                "ai2d": {
                    "jobs": self.ai2d.jobs,
                    "failed_jobs": self.ai2d.failed_jobs,
                    "timing": {
                        "fast": serde_json::Value::Null,
                        "balanced": ai2d_breakdown_json(&self.ai2d_balanced_bd),
                        "accurate": ai2d_breakdown_json(&self.ai2d_accurate_bd),
                    },
                },
                "kpu": {
                    "jobs": self.kpu.jobs,
                    "failed_jobs": self.kpu.failed_jobs,
                    "timing": {
                        "fast": serde_json::Value::Null,
                        "balanced": kpu_breakdown_json(&self.kpu_balanced_bd),
                        "accurate": kpu_breakdown_json(&self.kpu_accurate_bd),
                    },
                },
            },
            "pipeline": {
                "fast": serde_json::Value::Null,
                "balanced": pipeline_row_json(self.ai2d_balanced_bd.duration_ns, self.kpu_balanced_bd.duration_ns),
                "accurate": pipeline_row_json(self.ai2d_accurate_bd.duration_ns, self.kpu_accurate_bd.duration_ns),
            },
            "verification": {
                "source": "performance",
                "stages": {
                    "ai2d": {
                        "jobs": self.ai2d.jobs,
                        "failed_jobs": self.ai2d.failed_jobs,
                        "pending": self.ai2d.pending,
                    },
                    "kpu": {
                        "jobs": self.kpu.jobs,
                        "failed_jobs": self.kpu.failed_jobs,
                        "pending": self.kpu.pending,
                    },
                },
            },
        })
    }

    fn markdown(&self, digest: u64) -> String {
        let balanced = self.balanced_ns();
        let accurate = self.accurate_ns();
        format!(
            "# RhetSim K230 AI2D -> KPU pipeline performance report\n\
             \n\
             - label: `{}`\n\
             - source: `performance`\n\
             - stage order: `ai2d -> kpu`\n\
             - AI2D jobs: {} (failed {}, pending {})\n\
             - KPU jobs: {} (failed {}, pending {})\n\
             - digest: `fnv1a64:{digest:016x}`\n\
             \n\
             ## Pipeline\n\
             \n\
             | Level | AI2D ns | KPU ns | duration ns | fps_milli |\n\
             |---|---:|---:|---:|---:|\n\
             | balanced | {} | {} | {} | {} |\n\
             | accurate | {} | {} | {} | {} |\n\
             \n\
             ## Assumptions\n\
             \n\
             - One inference runs AI2D then the KPU; the latency is the sum of the two modeled stage durations.\n\
             - `fps_milli = 1_000_000_000_000 / max(duration_ns, 1)`.\n\
             - `fast` has no functional timing and is null; only the performance devices produce this report.\n",
            self.label,
            self.ai2d.jobs,
            self.ai2d.failed_jobs,
            self.ai2d.pending,
            self.kpu.jobs,
            self.kpu.failed_jobs,
            self.kpu.pending,
            self.ai2d_balanced_bd.duration_ns,
            self.kpu_balanced_bd.duration_ns,
            balanced,
            self.balanced_fps_milli(),
            self.ai2d_accurate_bd.duration_ns,
            self.kpu_accurate_bd.duration_ns,
            accurate,
            self.accurate_fps_milli(),
        )
    }
}

fn pipeline_row_json(ai2d_ns: u64, kpu_ns: u64) -> serde_json::Value {
    let duration_ns = ai2d_ns.saturating_add(kpu_ns);
    serde_json::json!({
        "ai2d_ns": ai2d_ns,
        "kpu_ns": kpu_ns,
        "duration_ns": duration_ns,
        "fps_milli": fps_milli(duration_ns),
    })
}

fn ai2d_params_json(timing: &Ai2dTiming) -> serde_json::Value {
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

fn kpu_params_json(timing: &KpuTiming) -> serde_json::Value {
    serde_json::json!({
        "clock_hz": timing.clock_hz,
        "macs_per_cycle": timing.macs_per_cycle,
        "array_utilization_permille": timing.array_utilization_permille,
        "sram_bytes_per_ns": timing.sram_bytes_per_ns,
        "ddr_bytes_per_ns": timing.ddr_bytes_per_ns,
        "dma_latency_ns": timing.dma_latency_ns,
        "queue_overhead_ns": timing.queue_overhead_ns,
        "queue_depth": timing.queue_depth,
        "overlap": timing.overlap,
    })
}

fn ai2d_breakdown_json(breakdown: &Ai2dTimingBreakdown) -> serde_json::Value {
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

fn kpu_breakdown_json(breakdown: &KpuTimingBreakdown) -> serde_json::Value {
    serde_json::json!({
        "jobs": breakdown.jobs,
        "ops": breakdown.ops,
        "macs": breakdown.macs,
        "element_ops": breakdown.element_ops,
        "l2_bytes": breakdown.l2_bytes,
        "ddr_bytes": breakdown.ddr_bytes,
        "fetch_bytes": breakdown.fetch_bytes,
        "compute_ns": breakdown.compute_ns,
        "core_ns": breakdown.core_ns,
        "memory_ns": breakdown.memory_ns,
        "overhead_ns": breakdown.overhead_ns,
        "stall_ns": breakdown.stall_ns,
        "duration_ns": breakdown.duration_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_perf_ai2d::Ai2dWork;
    use rhetsim_perf_kpu::KpuWork;

    fn ai2d_work() -> Ai2dWork {
        Ai2dWork {
            jobs: 15,
            output_pixels: 172_800,
            pad_pixels: 134_400,
            taps: 691_200,
            src_bytes: 1_371_600,
            dst_bytes: 307_200,
            dma_reads: 5_400,
            dma_writes: 4_800,
        }
    }

    fn kpu_work() -> KpuWork {
        KpuWork {
            jobs: 31,
            instructions: 43_547,
            macs: 470_185_986,
            mfu_elements: 1_344_000,
            act0_elements: 3_301_136,
            l2_read_bytes: 561_295_084,
            l2_write_bytes: 162_012_104,
            ddr_read_bytes: 4_309_180,
            ddr_write_bytes: 2_153_600,
            fetch_bytes: 247_460,
            ..KpuWork::default()
        }
    }

    fn snapshots() -> (
        rhetsim_perf_kpu::PerfSnapshot,
        rhetsim_perf_ai2d::PerfSnapshot,
    ) {
        (
            rhetsim_perf_kpu::PerfSnapshot {
                work: kpu_work(),
                jobs: 31,
                failed_jobs: 0,
                replay_steps: 43_547,
                last_duration_ns: 0,
                pending: false,
            },
            rhetsim_perf_ai2d::PerfSnapshot {
                work: ai2d_work(),
                jobs: 15,
                failed_jobs: 0,
                last_duration_ns: 0,
                pending: false,
            },
        )
    }

    fn inputs<'a>(
        kpu: &'a rhetsim_perf_kpu::PerfSnapshot,
        ai2d: &'a rhetsim_perf_ai2d::PerfSnapshot,
        config: &'a serde_json::Value,
    ) -> Inputs<'a> {
        Inputs {
            label: "pipeline-full",
            kpu_config: config,
            ai2d_config: config,
            kpu,
            ai2d,
        }
    }

    #[test]
    fn k6_reference_numbers_are_reproduced() {
        let (kpu, ai2d) = snapshots();
        let config = serde_json::json!({});
        let summary = summarize(&inputs(&kpu, &ai2d, &config));
        assert_eq!(summary.balanced_ai2d_ns, 214_350);
        assert_eq!(summary.balanced_kpu_ns, 5_652_388);
        assert_eq!(summary.balanced_ns, 5_866_738);
        assert_eq!(summary.balanced_fps_milli, 170_452);
        assert_eq!(summary.accurate_ai2d_ns, 322_350);
        assert_eq!(summary.accurate_kpu_ns, 6_463_336);
        assert_eq!(summary.accurate_ns, 6_785_686);
        assert_eq!(summary.accurate_fps_milli, 147_369);
    }

    #[test]
    fn report_is_deterministic_and_digested() {
        let (kpu, ai2d) = snapshots();
        let config = serde_json::json!({});
        let first = build_json(&inputs(&kpu, &ai2d, &config));
        let second = build_json(&inputs(&kpu, &ai2d, &config));
        assert_eq!(first, second);
        let payload: serde_json::Value = serde_json::from_str(&first).expect("json");
        let digest = payload
            .get("digest")
            .and_then(|value| value.as_str())
            .expect("digest");
        let mut unsigned = payload.clone();
        unsigned.as_object_mut().unwrap().remove("digest");
        assert_eq!(digest, format!("fnv1a64:{:016x}", digest_of(&unsigned)));
        assert_eq!(payload["report"], "rhetsim-k230-pipeline-perf");
        assert_eq!(payload["schema"], 1);
        assert_eq!(payload["stage_order"], serde_json::json!(["ai2d", "kpu"]));
        assert!(payload["pipeline"]["fast"].is_null());
        assert!(payload["models"]["ai2d"]["fast"].is_null());
        assert!(payload["stages"]["kpu"]["timing"]["fast"].is_null());
    }

    #[test]
    fn pipeline_rows_match_the_stage_breakdowns() {
        let (kpu, ai2d) = snapshots();
        let config = serde_json::json!({});
        let payload: serde_json::Value =
            serde_json::from_str(&build_json(&inputs(&kpu, &ai2d, &config))).expect("json");
        for level in ["balanced", "accurate"] {
            let row = &payload["pipeline"][level];
            assert_eq!(
                row["ai2d_ns"].as_u64().unwrap(),
                payload["stages"]["ai2d"]["timing"][level]["duration_ns"]
                    .as_u64()
                    .unwrap()
            );
            assert_eq!(
                row["kpu_ns"].as_u64().unwrap(),
                payload["stages"]["kpu"]["timing"][level]["duration_ns"]
                    .as_u64()
                    .unwrap()
            );
            assert_eq!(
                row["duration_ns"].as_u64().unwrap(),
                row["ai2d_ns"].as_u64().unwrap() + row["kpu_ns"].as_u64().unwrap()
            );
            assert_eq!(
                row["fps_milli"].as_u64().unwrap(),
                1_000_000_000_000u64 / row["duration_ns"].as_u64().unwrap()
            );
        }
    }

    #[test]
    fn config_overrides_reach_both_stage_models() {
        let (kpu, ai2d) = snapshots();
        let config = serde_json::json!({ "clock_hz": 1_000_000_000u64 });
        let payload: serde_json::Value =
            serde_json::from_str(&build_json(&inputs(&kpu, &ai2d, &config))).expect("json");
        assert_eq!(
            payload["models"]["ai2d"]["balanced"]["clock_hz"],
            1_000_000_000u64
        );
        assert_eq!(
            payload["models"]["kpu"]["accurate"]["clock_hz"],
            1_000_000_000u64
        );
    }

    #[test]
    fn markdown_covers_the_sections() {
        let (kpu, ai2d) = snapshots();
        let config = serde_json::json!({});
        let markdown = build_markdown(&inputs(&kpu, &ai2d, &config));
        for text in [
            "# RhetSim K230 AI2D -> KPU pipeline performance report",
            "## Pipeline",
            "## Assumptions",
            "balanced",
            "accurate",
            "5866738",
        ] {
            assert!(markdown.contains(text), "missing {text}");
        }
    }
}
