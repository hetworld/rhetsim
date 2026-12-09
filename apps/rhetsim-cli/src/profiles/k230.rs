//! CanMV-K230 machine profile: media/accelerator stop rules and reports.
//!
//! The device models are declared by the K230 board/SoC manifests and built by
//! the generic machine by unit kind. This module owns only the platform
//! policy: which console marker ends a workload, when the media chain counts
//! as complete, and the K230 performance reports.

use super::{AfterUart, BeforeExec, BootHooks, Finish, MachineProfile, Stop};
use crate::cli::args::ParsedArgs;
use std::path::Path;
use std::sync::atomic::Ordering;
use tracing::{error, info};

const DEFAULT_MEDIA_INIT_MARKER: &[u8] = b"as init process";
const DEFAULT_AI_DONE_MARKER: &[u8] = b"AI_DONE";
const DEFAULT_KPU_LABEL: &str = "k230";
const DEFAULT_AI2D_LABEL: &str = "k230-ai2d";
const DEFAULT_PIPELINE_LABEL: &str = "k230-pipeline";

/// K230 profile selected by `profile = "k230"`.
pub(crate) struct K230 {
    data: rhetsim_manifest::ProfileDesc,
}

impl K230 {
    pub(crate) fn new(data: rhetsim_manifest::ProfileDesc) -> Self {
        Self { data }
    }
}

impl MachineProfile for K230 {
    fn name(&self) -> &'static str {
        "k230"
    }

    fn aux_uart_id(&self) -> Option<&str> {
        self.data.console.aux_uart.as_deref().or(Some("uart3"))
    }

    fn local_core_view(&self, clint: &serde_json::Value, plic: &serde_json::Value) -> bool {
        crate::cfg_bool(clint, "local_core_view", false)
            || crate::cfg_bool(plic, "local_core_view", false)
    }

    fn hooks(&self, parsed: &ParsedArgs) -> Result<Box<dyn BootHooks>, String> {
        Ok(Box::new(K230Hooks::new(&self.data, parsed)?))
    }
}

struct PerfOptions {
    kpu_report: Option<String>,
    kpu_label: String,
    ai2d_report: Option<String>,
    ai2d_label: String,
    pipeline_report: Option<String>,
    pipeline_label: String,
    pipeline_frames: u64,
}

struct K230Hooks {
    media_frame_limit: Option<u64>,
    media_job_target: Option<u64>,
    media_kpu_baseline: Option<u64>,
    media_limit_steps: Option<u64>,
    media_chain_completed: bool,
    media_init_marker: Vec<u8>,
    ai_done_marker: Vec<u8>,
    ai_stop_at_done: bool,
    ai_done_seen: bool,
    aux_tail: Vec<u8>,
    perf: PerfOptions,
}

impl K230Hooks {
    fn new(data: &rhetsim_manifest::ProfileDesc, parsed: &ParsedArgs) -> Result<Self, String> {
        let media_frame_limit = parsed
            .str("--k230-media-frames")
            .and_then(|value| value.parse::<u64>().ok());
        let media_job_target = parsed
            .str("--k230-media-jobs")
            .and_then(|value| value.parse::<u64>().ok());
        let pipeline_frames = match parsed.str("--k230-pipeline-frames") {
            Some(value) => value.parse::<u64>().map_err(|_| {
                format!("--k230-pipeline-frames expects a positive integer, got '{value}'")
            })?,
            None => 1,
        };
        if pipeline_frames == 0 {
            return Err("--k230-pipeline-frames must be positive".to_string());
        }
        let ai_stop_at_done = parsed.flag("--k230-ai-stop-at-done");
        if ai_stop_at_done && parsed.str("--aux-uart-log").is_none() {
            return Err("--k230-ai-stop-at-done requires --aux-uart-log".to_string());
        }
        let media_init_marker = data
            .stop
            .media_init_marker
            .clone()
            .map(String::into_bytes)
            .unwrap_or_else(|| DEFAULT_MEDIA_INIT_MARKER.to_vec());
        let ai_done_marker = data
            .stop
            .ai_done_marker
            .clone()
            .map(String::into_bytes)
            .unwrap_or_else(|| DEFAULT_AI_DONE_MARKER.to_vec());
        let perf = PerfOptions {
            kpu_report: parsed.str("--k230-perf-report"),
            kpu_label: parsed
                .str("--k230-perf-label")
                .or_else(|| data.perf.kpu.clone())
                .unwrap_or_else(|| DEFAULT_KPU_LABEL.to_string()),
            ai2d_report: parsed.str("--k230-ai2d-perf-report"),
            ai2d_label: parsed
                .str("--k230-ai2d-perf-label")
                .or_else(|| data.perf.ai2d.clone())
                .unwrap_or_else(|| DEFAULT_AI2D_LABEL.to_string()),
            pipeline_report: parsed.str("--k230-pipeline-perf-report"),
            pipeline_label: parsed
                .str("--k230-pipeline-perf-label")
                .or_else(|| data.perf.pipeline.clone())
                .unwrap_or_else(|| DEFAULT_PIPELINE_LABEL.to_string()),
            pipeline_frames,
        };
        Ok(Self {
            media_frame_limit,
            media_job_target,
            media_kpu_baseline: None,
            media_limit_steps: None,
            media_chain_completed: false,
            media_init_marker,
            ai_done_marker,
            ai_stop_at_done,
            ai_done_seen: false,
            aux_tail: Vec::new(),
            perf,
        })
    }
}

impl BootHooks for K230Hooks {
    fn begin_boot(&mut self) {
        self.media_kpu_baseline = None;
        self.media_limit_steps = None;
        self.ai_done_seen = false;
        self.aux_tail.clear();
    }

    fn frame_limit(&self) -> Option<u64> {
        self.media_frame_limit
    }

    fn before_exec(&mut self, ctx: &mut BeforeExec<'_>) -> Option<Stop> {
        let limit = self.media_frame_limit?;
        if ctx.frames < limit {
            return None;
        }
        let jobs = ctx.kpu_jobs;
        if self.media_kpu_baseline.is_none() {
            self.media_kpu_baseline = Some(jobs);
            self.media_limit_steps = Some(ctx.steps);
        }
        if ctx.stop.load(Ordering::Relaxed) {
            return None;
        }
        let linux_ready = contains(ctx.output, &self.media_init_marker);
        let jobs_done = match self.media_job_target {
            Some(target) => jobs >= target,
            None => jobs > self.media_kpu_baseline.unwrap_or(0) && linux_ready,
        };
        if jobs_done {
            self.media_chain_completed = self.media_job_target.is_some();
            return Some(Stop {
                message: format!(
                    "k230-media: frame limit reached: frames={} kpu_jobs={}",
                    ctx.frames, jobs
                ),
            });
        }
        if let Some(seen) = self.media_limit_steps {
            if ctx.steps.saturating_sub(seen) > 1_000_000_000 {
                return Some(Stop {
                    message: format!(
                        "k230-media: frame limit reached without a KPU completion: \
                         frames={} kpu_jobs={}",
                        ctx.frames, jobs
                    ),
                });
            }
        }
        None
    }

    fn after_uart(&mut self, ctx: &mut AfterUart<'_>) -> Option<Stop> {
        if !self.ai_stop_at_done {
            return None;
        }
        if !ctx.aux_output.is_empty() {
            self.aux_tail.extend_from_slice(ctx.aux_output);
            if contains(&self.aux_tail, &self.ai_done_marker) {
                self.ai_done_seen = true;
            }
            let keep = 64.max(self.ai_done_marker.len().saturating_sub(1));
            if self.aux_tail.len() > keep {
                let excess = self.aux_tail.len() - keep;
                self.aux_tail.drain(..excess);
            }
        }
        if self.ai_done_seen
            && !ctx.stop.load(Ordering::Relaxed)
            && ctx.devices_idle
            && contains(ctx.output, &self.media_init_marker)
        {
            return Some(Stop {
                message: format!(
                    "k230-ai: done marker reached; stopping (steps={})",
                    ctx.steps
                ),
            });
        }
        None
    }

    fn finish(&mut self, ctx: &Finish<'_>) {
        if let Some(media) = ctx.media.as_ref() {
            info!(
                target: "boot",
                "k230-media: summary frames={} kpu_jobs={} first_sum=0x{:08x}",
                media.frames, media.kpu_jobs, media.first_checksum
            );
        }
        if let Some(kpu) = ctx.kpu {
            info!(
                target: "boot",
                "k230-kpu: model={} jobs={} failed_jobs={} kpu_steps={} last_duration_ns={}",
                kpu.model_name(),
                kpu.jobs(),
                kpu.failed_jobs(),
                kpu.kpu_steps(),
                kpu.snapshot()
                    .map(|snapshot| snapshot.last_duration_ns)
                    .unwrap_or(0)
            );
        }
        if let Some(report_dir) = self.perf.kpu_report.as_deref() {
            match ctx.kpu.and_then(|kpu| kpu.snapshot()) {
                Some(snapshot) => {
                    let analysis = rhetsim_perf_kpu::Analysis {
                        work: snapshot.work,
                        functional_steps: 0,
                        replay_steps: snapshot.replay_steps,
                        jobs: snapshot.jobs as usize,
                    };
                    let inputs = rhetsim_perf_kpu::report::Inputs {
                        label: &self.perf.kpu_label,
                        config: ctx.kpu_config,
                        analysis: &analysis,
                        source: rhetsim_perf_kpu::report::ReportSource::Performance,
                        failed_jobs: snapshot.failed_jobs,
                    };
                    if let Err(error) =
                        rhetsim_perf_kpu::report::write_report(Path::new(report_dir), &inputs)
                    {
                        error!(
                            target: "boot",
                            "failed to write the K230 perf report: {error}"
                        );
                    }
                }
                None => error!(
                    target: "boot",
                    "--k230-perf-report requires the performance KPU model"
                ),
            }
        }
        if let Some(ai2d) = ctx.ai2d {
            let work = ai2d.work();
            info!(
                target: "boot",
                "k230-ai2d: model={} jobs={} failed_jobs={} output_pixels={} pad_pixels={} taps={} src_bytes={} dst_bytes={} dma_reads={} dma_writes={} last_duration_ns={}",
                ai2d.model_name(),
                ai2d.jobs(),
                ai2d.failed_jobs(),
                work.output_pixels,
                work.pad_pixels,
                work.taps,
                work.src_bytes,
                work.dst_bytes,
                work.dma_reads,
                work.dma_writes,
                ai2d.last_duration_ns()
            );
        }
        if let Some(report_dir) = self.perf.ai2d_report.as_deref() {
            match ctx.ai2d.and_then(|ai2d| ai2d.snapshot()) {
                Some(snapshot) => {
                    let inputs = rhetsim_perf_ai2d::report::Inputs {
                        label: &self.perf.ai2d_label,
                        config: ctx.ai2d_config,
                        snapshot: &snapshot,
                    };
                    if let Err(error) =
                        rhetsim_perf_ai2d::report::write_report(Path::new(report_dir), &inputs)
                    {
                        error!(
                            target: "boot",
                            "failed to write the K230 AI2D perf report: {error}"
                        );
                    }
                }
                None => error!(
                    target: "boot",
                    "--k230-ai2d-perf-report requires the performance AI2D model"
                ),
            }
        }
        if let Some(report_dir) = self.perf.pipeline_report.as_deref() {
            match (
                ctx.kpu.and_then(|kpu| kpu.snapshot()),
                ctx.ai2d.and_then(|ai2d| ai2d.snapshot()),
            ) {
                (Some(kpu), Some(ai2d)) => {
                    let inputs = crate::report::pipeline::Inputs {
                        label: &self.perf.pipeline_label,
                        frames: self.perf.pipeline_frames,
                        kpu_config: ctx.kpu_config,
                        ai2d_config: ctx.ai2d_config,
                        kpu: &kpu,
                        ai2d: &ai2d,
                    };
                    match crate::report::pipeline::write_report(Path::new(report_dir), &inputs) {
                        Ok(summary) => info!(
                            target: "boot",
                            "k230-pipeline: model=performance frames={} ai2d_jobs={} kpu_jobs={} balanced_ns={} accurate_ns={} balanced_fps_milli={} accurate_fps_milli={} balanced_overlapped_ns={} accurate_overlapped_ns={}",
                            summary.frames,
                            summary.ai2d_jobs,
                            summary.kpu_jobs,
                            summary.balanced_ns,
                            summary.accurate_ns,
                            summary.balanced_fps_milli,
                            summary.accurate_fps_milli,
                            summary.balanced_overlapped_ns,
                            summary.accurate_overlapped_ns
                        ),
                        Err(error) => error!(
                            target: "boot",
                            "failed to write the K230 pipeline perf report: {error}"
                        ),
                    }
                }
                (kpu, ai2d) => error!(
                    target: "boot",
                    "--k230-pipeline-perf-report requires both performance devices (kpu={}, ai2d={})",
                    if kpu.is_some() { "performance" } else { "functional/missing" },
                    if ai2d.is_some() { "performance" } else { "functional/missing" }
                ),
            }
        }
    }

    fn completed_without_init(&self) -> Option<&'static str> {
        self.media_chain_completed
            .then_some("media chain completed before the Linux init process")
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::ProfileDesc;

    fn args(extra: &[&str]) -> ParsedArgs {
        let mut argv = vec!["rhetsim-cli".to_string()];
        argv.extend(extra.iter().map(|value| value.to_string()));
        ParsedArgs::parse(&argv).expect("parse args")
    }

    fn profile() -> ProfileDesc {
        ProfileDesc {
            name: "k230".to_string(),
            ..ProfileDesc::default()
        }
    }

    #[test]
    fn ai_stop_requires_an_aux_console() {
        let result = K230Hooks::new(&profile(), &args(&["--k230-ai-stop-at-done"]));
        let Err(error) = result else {
            panic!("ai stop without aux log accepted");
        };
        assert!(error.contains("requires --aux-uart-log"), "{error}");
    }

    #[test]
    fn pipeline_frames_must_be_positive() {
        let result = K230Hooks::new(&profile(), &args(&["--k230-pipeline-frames", "0"]));
        let Err(error) = result else {
            panic!("zero pipeline frames accepted");
        };
        assert!(error.contains("must be positive"), "{error}");
    }

    #[test]
    fn frame_limit_and_labels_come_from_args_or_profile() {
        let hooks =
            K230Hooks::new(&profile(), &args(&["--k230-media-frames", "3"])).expect("hooks");
        assert_eq!(hooks.frame_limit(), Some(3));
        assert_eq!(hooks.perf.kpu_label, DEFAULT_KPU_LABEL);
    }
}
