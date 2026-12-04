//! `--timeline <path>` / `--seed <n>`: build, attach and flush E2 timelines.
//!
//! A timeline is opt-in. It records simulated-time events from the scheduler,
//! SyncBus, MTTCG clock, KVM host mapping and the inner SoC bridge. Host-clock
//! observations are marked non-canonical; the canonical digest only covers
//! deterministic simulated-time events, so the same input and seed replay to
//! the same digest.

use rhetsim_core::time::{ClockDomain, Timeline, TimelineHandle};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tracing::{info, warn};

/// Process-wide active timeline so deeply constructed units (KVM, inner SoC)
/// can attach to the recorder without threading a handle through every layer.
static ACTIVE: OnceLock<TimelineHandle> = OnceLock::new();

pub(crate) struct TimelineOutput {
    pub handle: TimelineHandle,
    pub path: PathBuf,
}

/// The active timeline handle, if `--timeline` was requested.
pub(crate) fn active() -> Option<TimelineHandle> {
    ACTIVE.get().cloned()
}

/// Build a timeline when `--timeline <path>` is given.
pub(crate) fn from_args(args: &[String]) -> Option<TimelineOutput> {
    let path = crate::parse_str_opt(args, "--timeline")?;
    let seed = crate::parse_opt(args, "--seed", 0);
    let handle = Timeline::handle(seed);
    let _ = ACTIVE.set(Arc::clone(&handle));
    Some(TimelineOutput {
        handle,
        path: PathBuf::from(path),
    })
}

/// Record one canonical simulated-time event when a timeline is attached.
pub(crate) fn record(
    output: Option<&TimelineOutput>,
    time_ns: u64,
    domain: ClockDomain,
    kind: &str,
    detail: impl Into<String>,
) {
    if let Some(output) = output {
        if let Ok(mut timeline) = output.handle.lock() {
            timeline.record(time_ns, domain, kind, detail.into());
        }
    }
}

/// Write the JSONL timeline and log its summary.
pub(crate) fn finish(output: &TimelineOutput) {
    let timeline = match output.handle.lock() {
        Ok(timeline) => timeline,
        Err(_) => {
            warn!(target: "timeline", "timeline lock poisoned; not written");
            return;
        }
    };
    if let Some(parent) = output.path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                warn!(
                    target: "timeline",
                    "could not create timeline directory '{}': {error}",
                    parent.display()
                );
                return;
            }
        }
    }
    match timeline.write_jsonl(&output.path) {
        Ok(()) => {
            let summary = timeline.summary();
            info!(
                target: "timeline",
                "timeline: {} events ({} observed) -> {} (seed={}, digest={:016x}, \
                 span={}..{} ns)",
                summary.events,
                summary.observed,
                output.path.display(),
                timeline.seed(),
                summary.digest,
                summary.start_ns,
                summary.end_ns
            );
        }
        Err(error) => warn!(
            target: "timeline",
            "failed to write timeline '{}': {error}",
            output.path.display()
        ),
    }
}
