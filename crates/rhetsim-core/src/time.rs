//! Unified virtual time, clock domains and the deterministic timeline (E2).
//!
//! E2 has three goals:
//!
//! * one monotonic time axis per clock domain (simulation, MTTCG, KVM host,
//!   inner DPU/SoC);
//! * explicit host→simulation mappings so a host-driven backend (KVM) can be
//!   placed on the same axis without using wall-clock time for ordering;
//! * a deterministic event timeline with causal links, so event order and
//!   cause/effect can be recorded, replayed and compared.
//!
//! Ordering rule: the timeline is ordered by insertion sequence, and the
//! recorded `time_ns` never depends on the wall clock. Host observations are
//! stored with `observed = true` and are excluded from the canonical digest;
//! replaying the same input must therefore produce the same digest.

use crate::error::{OmniError, OmniResult};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A clock domain that contributes events to the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClockDomain {
    /// Outer simulation scheduler and SyncBus.
    Sim,
    /// MTTCG free-running hart clock (CLINT ticks driven by retirement).
    Mttcg,
    /// Host monotonic clock mapped onto an emulated/KVM guest.
    KvmHost,
    /// Inner DPU/SoC simulation clock.
    Inner,
}

impl ClockDomain {
    /// Stable name used in JSONL timelines and reports.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sim => "sim",
            Self::Mttcg => "mttcg",
            Self::KvmHost => "kvm_host",
            Self::Inner => "inner",
        }
    }
}

/// A monotonic virtual clock in nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VirtualClock {
    now_ns: u64,
}

impl VirtualClock {
    /// A clock starting at zero.
    pub const fn new() -> Self {
        Self { now_ns: 0 }
    }

    /// A clock starting at `now_ns`.
    pub const fn at(now_ns: u64) -> Self {
        Self { now_ns }
    }

    /// Current virtual time.
    pub const fn now_ns(&self) -> u64 {
        self.now_ns
    }

    /// Advance by `delta_ns`, returning the new time.
    pub fn advance_by(&mut self, delta_ns: u64) -> u64 {
        self.now_ns = self.now_ns.saturating_add(delta_ns);
        self.now_ns
    }

    /// Advance to an absolute time; refuses to move backwards.
    pub fn advance_to(&mut self, now_ns: u64) -> OmniResult<u64> {
        if now_ns < self.now_ns {
            return Err(OmniError::Internal(format!(
                "virtual clock would move backwards: {} -> {} ns",
                self.now_ns, now_ns
            )));
        }
        let delta = now_ns - self.now_ns;
        self.now_ns = now_ns;
        Ok(delta)
    }

    /// Time elapsed since `start_ns`.
    pub fn elapsed_since(&self, start_ns: u64) -> u64 {
        self.now_ns.saturating_sub(start_ns)
    }
}

/// Maps host monotonic time onto a simulated time axis.
///
/// The bridge captures a host `Instant` and a simulated origin. `sim_now_ns`
/// is `sim_origin_ns + elapsed_host_ns * scale`. Host time is an observation
/// of how a host-driven backend (KVM) maps onto the simulation; it never
/// orders events by itself.
#[derive(Debug, Clone)]
pub struct HostTimeBridge {
    origin: Instant,
    sim_origin_ns: u64,
    scale_num: u64,
    scale_den: u64,
}

impl HostTimeBridge {
    /// Capture a bridge at `sim_origin_ns` with a 1:1 scale.
    pub fn new(sim_origin_ns: u64) -> Self {
        Self::with_scale(sim_origin_ns, 1, 1)
    }

    /// Capture a bridge with an explicit `sim_ns / host_ns` scale.
    pub fn with_scale(sim_origin_ns: u64, scale_num: u64, scale_den: u64) -> Self {
        let scale_den = if scale_den == 0 { 1 } else { scale_den };
        Self {
            origin: Instant::now(),
            sim_origin_ns,
            scale_num,
            scale_den,
        }
    }

    /// Host nanoseconds elapsed since the bridge was captured.
    pub fn host_elapsed_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Simulated time for the current host instant.
    pub fn sim_now_ns(&self) -> u64 {
        self.sim_time_for(self.host_elapsed_ns())
    }

    /// Map an explicit host elapsed value onto the simulated axis.
    pub fn sim_time_for(&self, host_elapsed_ns: u64) -> u64 {
        let scaled =
            (u128::from(host_elapsed_ns) * u128::from(self.scale_num)) / u128::from(self.scale_den);
        self.sim_origin_ns
            .saturating_add(u64::try_from(scaled).unwrap_or(u64::MAX))
    }

    /// Observe the current host instant: `(host_elapsed_ns, sim_ns)`.
    pub fn observe(&self) -> (u64, u64) {
        let host = self.host_elapsed_ns();
        (host, self.sim_time_for(host))
    }
}

/// Identifies one timeline event.
pub type EventId = u64;

/// One recorded event on the unified timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineEvent {
    /// Monotonic event id, starting at 1.
    pub id: EventId,
    /// Global observation time on the simulation axis (ns).
    pub time_ns: u64,
    /// The domain-local clock value at the observation (ns).
    pub domain_time_ns: u64,
    /// Clock domain that produced the event.
    pub domain: ClockDomain,
    /// Event kind (stable identifier, for example `scheduler.advance`).
    pub kind: String,
    /// The event that directly caused this one, if known.
    pub cause: Option<EventId>,
    /// Human-readable detail.
    pub detail: String,
    /// Host-clock-derived observation; excluded from the canonical digest.
    pub observed: bool,
}

impl TimelineEvent {
    /// Canonical line used for replay digests (excludes observed events).
    fn canonical_line(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.id,
            self.time_ns,
            self.domain_time_ns,
            self.domain.name(),
            self.kind,
            self.cause
                .map(|cause| cause.to_string())
                .unwrap_or_else(|| "-".to_string()),
            self.detail
        )
    }
}

/// Aggregate timeline information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineSummary {
    /// Total events, including observations.
    pub events: usize,
    /// Host-clock-derived observations.
    pub observed: usize,
    /// Canonical events (events - observed).
    pub canonical: usize,
    /// First event time (ns).
    pub start_ns: u64,
    /// Last event time (ns).
    pub end_ns: u64,
    /// FNV-1a digest over the seed and canonical events.
    pub digest: u64,
}

/// Deterministic, ordered event timeline.
#[derive(Debug)]
pub struct Timeline {
    seed: u64,
    next_id: EventId,
    events: Vec<TimelineEvent>,
    last_domain_time: std::collections::HashMap<&'static str, u64>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Timeline {
    /// Create a timeline with a replay seed.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            next_id: 1,
            events: Vec::new(),
            last_domain_time: std::collections::HashMap::new(),
        }
    }

    /// The replay seed recorded with this timeline.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// All events in insertion order.
    pub fn events(&self) -> &[TimelineEvent] {
        &self.events
    }

    /// Number of events, including observations.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether the timeline is empty.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Record a canonical event; the domain clock equals the event time.
    pub fn record(
        &mut self,
        time_ns: u64,
        domain: ClockDomain,
        kind: &str,
        detail: impl Into<String>,
    ) -> EventId {
        self.push(time_ns, time_ns, domain, kind, None, detail.into(), false)
    }

    /// Record a canonical event caused by `cause`.
    ///
    /// The cause must already exist and must not be later in time.
    pub fn record_caused(
        &mut self,
        cause: EventId,
        time_ns: u64,
        domain: ClockDomain,
        kind: &str,
        detail: impl Into<String>,
    ) -> OmniResult<EventId> {
        self.push_caused(cause, time_ns, time_ns, domain, kind, detail.into(), false)
    }

    /// Record a host-clock observation (excluded from the canonical digest).
    pub fn record_observed(
        &mut self,
        time_ns: u64,
        domain: ClockDomain,
        kind: &str,
        detail: impl Into<String>,
    ) -> EventId {
        self.push(time_ns, time_ns, domain, kind, None, detail.into(), true)
    }

    /// Record a canonical cross-domain sample at `domain_time_ns`.
    ///
    /// The domain's clock must not move backwards.
    pub fn record_domain_sample(
        &mut self,
        time_ns: u64,
        domain: ClockDomain,
        domain_time_ns: u64,
        kind: &str,
        detail: impl Into<String>,
    ) -> OmniResult<EventId> {
        self.push_sample(time_ns, domain, domain_time_ns, kind, detail.into(), false)
    }

    /// Record an observed cross-domain sample (excluded from the digest).
    pub fn record_observed_domain_sample(
        &mut self,
        time_ns: u64,
        domain: ClockDomain,
        domain_time_ns: u64,
        kind: &str,
        detail: impl Into<String>,
    ) -> OmniResult<EventId> {
        self.push_sample(time_ns, domain, domain_time_ns, kind, detail.into(), true)
    }

    /// Worst-case (true) if the recorded global times never move backwards.
    pub fn is_monotonic(&self) -> bool {
        self.events
            .windows(2)
            .all(|pair| pair[0].time_ns <= pair[1].time_ns)
    }

    /// Worst-case (true) if a domain's clock values never move backwards.
    pub fn domain_monotonic(&self, domain: ClockDomain) -> bool {
        let mut last = None;
        for event in self.events.iter().filter(|event| event.domain == domain) {
            if let Some(previous) = last {
                if event.domain_time_ns < previous {
                    return false;
                }
            }
            last = Some(event.domain_time_ns);
        }
        true
    }

    /// FNV-1a digest over the seed and canonical (non-observed) events.
    pub fn canonical_digest(&self) -> u64 {
        let mut hash = FNV_OFFSET;
        hash = fnv_mix(hash, &self.seed.to_le_bytes());
        for event in self.events.iter().filter(|event| !event.observed) {
            hash = fnv_mix(hash, event.canonical_line().as_bytes());
            hash = fnv_mix(hash, b"\n");
        }
        hash
    }

    /// Summary used by CLI logs and reports.
    pub fn summary(&self) -> TimelineSummary {
        let canonical = self.events.iter().filter(|event| !event.observed).count();
        TimelineSummary {
            events: self.events.len(),
            observed: self.events.len() - canonical,
            canonical,
            start_ns: self.events.first().map(|event| event.time_ns).unwrap_or(0),
            end_ns: self.events.last().map(|event| event.time_ns).unwrap_or(0),
            digest: self.canonical_digest(),
        }
    }

    /// Deterministic JSONL rendering, one event per line.
    pub fn to_jsonl(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{{\"timeline\":1,\"seed\":{},\"digest\":\"{:016x}\"}}",
            self.seed,
            self.canonical_digest()
        );
        for event in &self.events {
            let _ = writeln!(
                out,
                "{{\"id\":{},\"time_ns\":{},\"domain_time_ns\":{},\"domain\":\"{}\",\
                 \"kind\":\"{}\",\"cause\":{},\"observed\":{},\"detail\":\"{}\"}}",
                event.id,
                event.time_ns,
                event.domain_time_ns,
                event.domain.name(),
                json_escape(&event.kind),
                event
                    .cause
                    .map(|cause| cause.to_string())
                    .unwrap_or_else(|| "null".to_string()),
                event.observed,
                json_escape(&event.detail)
            );
        }
        out
    }

    /// Write the JSONL timeline to `path`.
    pub fn write_jsonl(&self, path: &Path) -> std::io::Result<()> {
        std::fs::write(path, self.to_jsonl())
    }

    /// A thread-safe timeline handle shared between units and the CLI.
    pub fn handle(seed: u64) -> TimelineHandle {
        Arc::new(Mutex::new(Self::new(seed)))
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        time_ns: u64,
        domain_time_ns: u64,
        domain: ClockDomain,
        kind: &str,
        cause: Option<EventId>,
        detail: String,
        observed: bool,
    ) -> EventId {
        let id = self.next_id;
        self.next_id += 1;
        self.last_domain_time
            .entry(domain.name())
            .and_modify(|last| *last = (*last).max(domain_time_ns))
            .or_insert(domain_time_ns);
        self.events.push(TimelineEvent {
            id,
            time_ns,
            domain_time_ns,
            domain,
            kind: kind.to_string(),
            cause,
            detail,
            observed,
        });
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn push_caused(
        &mut self,
        cause: EventId,
        time_ns: u64,
        domain_time_ns: u64,
        domain: ClockDomain,
        kind: &str,
        detail: String,
        observed: bool,
    ) -> OmniResult<EventId> {
        let Some(cause_event) = self.events.get(cause.saturating_sub(1) as usize) else {
            return Err(OmniError::Internal(format!(
                "timeline cause {cause} does not exist"
            )));
        };
        if cause_event.id != cause {
            return Err(OmniError::Internal(format!(
                "timeline cause {cause} does not match event {}",
                cause_event.id
            )));
        }
        if time_ns < cause_event.time_ns {
            return Err(OmniError::Internal(format!(
                "timeline event at {time_ns} ns precedes its cause {cause} at {} ns",
                cause_event.time_ns
            )));
        }
        Ok(self.push(
            time_ns,
            domain_time_ns,
            domain,
            kind,
            Some(cause),
            detail,
            observed,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn push_sample(
        &mut self,
        time_ns: u64,
        domain: ClockDomain,
        domain_time_ns: u64,
        kind: &str,
        detail: String,
        observed: bool,
    ) -> OmniResult<EventId> {
        if let Some(last) = self.last_domain_time.get(domain.name()) {
            if domain_time_ns < *last {
                return Err(OmniError::Internal(format!(
                    "clock domain '{}' moved backwards: {} -> {} ns",
                    domain.name(),
                    last,
                    domain_time_ns
                )));
            }
        }
        Ok(self.push(
            time_ns,
            domain_time_ns,
            domain,
            kind,
            None,
            detail,
            observed,
        ))
    }
}

/// Thread-safe timeline handle.
pub type TimelineHandle = Arc<Mutex<Timeline>>;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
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
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_clock_is_monotonic() {
        let mut clock = VirtualClock::new();
        assert_eq!(clock.advance_by(10), 10);
        assert_eq!(clock.advance_to(25).expect("forward"), 15);
        assert!(clock.advance_to(24).is_err());
        assert_eq!(clock.now_ns(), 25);
        assert_eq!(clock.elapsed_since(10), 15);
    }

    #[test]
    fn host_bridge_maps_with_scale() {
        let bridge = HostTimeBridge::with_scale(1_000, 2, 1);
        assert_eq!(bridge.sim_time_for(0), 1_000);
        assert_eq!(bridge.sim_time_for(50), 1_100);
        let (host, sim) = bridge.observe();
        assert!(sim >= host, "1:2 scale must map at least 1:1");
    }

    #[test]
    fn timeline_is_deterministic_and_orders_causes() {
        let mut timeline = Timeline::new(7);
        let start = timeline.record(0, ClockDomain::Sim, "run.start", "seed=7");
        let advance = timeline
            .record_caused(start, 10, ClockDomain::Sim, "run.advance", "to=10")
            .expect("causal advance");
        timeline
            .record_caused(advance, 20, ClockDomain::Sim, "run.event", "kind=x")
            .expect("causal event");
        timeline.record_observed(25, ClockDomain::KvmHost, "host.sample", "host=xx");

        let jsonl = timeline.to_jsonl();
        assert!(jsonl.contains("\"seed\":7"));
        assert!(jsonl.contains("\"cause\":"));
        assert!(jsonl.contains("\"observed\":true"));
        assert!(timeline.is_monotonic());

        let mut again = Timeline::new(7);
        let start2 = again.record(0, ClockDomain::Sim, "run.start", "seed=7");
        let advance2 = again
            .record_caused(start2, 10, ClockDomain::Sim, "run.advance", "to=10")
            .expect("causal advance");
        again
            .record_caused(advance2, 20, ClockDomain::Sim, "run.event", "kind=x")
            .expect("causal event");
        again.record_observed(25, ClockDomain::KvmHost, "host.sample", "host=xx");

        assert_eq!(jsonl, again.to_jsonl());
        assert_eq!(timeline.canonical_digest(), again.canonical_digest());
    }

    #[test]
    fn observed_events_do_not_change_the_digest() {
        let mut base = Timeline::new(3);
        base.record(0, ClockDomain::Sim, "run.start", "");
        let baseline = base.canonical_digest();

        let mut observed = Timeline::new(3);
        observed.record(0, ClockDomain::Sim, "run.start", "");
        observed.record_observed(5, ClockDomain::KvmHost, "host.sample", "x");
        assert_eq!(baseline, observed.canonical_digest());
        assert_ne!(baseline, Timeline::new(4).canonical_digest());
    }

    #[test]
    fn cross_domain_samples_must_be_monotonic() {
        let mut timeline = Timeline::new(0);
        timeline
            .record_domain_sample(0, ClockDomain::Inner, 100, "inner.sample", "")
            .expect("first sample");
        timeline
            .record_domain_sample(10, ClockDomain::Inner, 150, "inner.sample", "")
            .expect("forward sample");
        assert!(timeline
            .record_domain_sample(20, ClockDomain::Inner, 149, "inner.sample", "")
            .is_err());
        assert!(timeline.domain_monotonic(ClockDomain::Inner));
        assert!(timeline
            .record_caused(99, 30, ClockDomain::Sim, "bad.cause", "")
            .is_err());
    }

    #[test]
    fn global_time_order_is_checked() {
        let mut timeline = Timeline::new(0);
        timeline.record(10, ClockDomain::Sim, "a", "");
        timeline.record(5, ClockDomain::Sim, "b", "");
        assert!(!timeline.is_monotonic());
    }
}
