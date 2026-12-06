//! Opt-in MTTCG (multi-threaded guest-hart execution) configuration.
//!
//! M0 only validates and exposes the CLI/environment knobs; the free-running
//! runner is added in M1 and must leave the default sequential path untouched.

use crate::{
    IDLE_BATCH_JUMP, IDLE_BATCH_ROUNDS, IDLE_HORIZON_TICKS, IDLE_SLICE_TICKS, INIT_OK_MARKER,
    TIMEBASE_HZ,
};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::time::{ClockDomain, TimelineHandle};
use rhetsim_core::wake::WakeHook;
use rhetsim_cpu_riscv::{csr, AtomicMonitor, RiscvCpu};
use rhetsim_intc_clint::Clint;
use rhetsim_intc_plic::Plic;
use rhetsim_io_uart::Uart;
use std::any::Any;
use std::env;
use std::io::Write as IoWrite;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Instructions a hart executes between scheduling bookkeeping updates.
pub const DEFAULT_SLICE: u64 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MttcgMode {
    /// All guest accesses go through the locked MemBus/Dram path.
    Safe,
    /// QEMU-style direct-DRAM fast path with host atomics/fences (x86-64).
    Fast,
}

impl MttcgMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MttcgMode::Safe => "safe",
            MttcgMode::Fast => "fast",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MttcgClock {
    /// Virtual time advances by the sum of retired instructions across harts.
    Aggregate,
    /// Virtual time advances by the per-slice retired count divided by the
    /// number of running harts. Gives the shared timer roughly one tick per
    /// instruction of an average hart instead of scaling with the hart count,
    /// while staying monotonic for harts that fall behind.
    Div,
}

impl MttcgClock {
    pub fn as_str(self) -> &'static str {
        match self {
            MttcgClock::Aggregate => "aggregate",
            MttcgClock::Div => "div",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MttcgConfig {
    pub enabled: bool,
    pub mode: Option<MttcgMode>,
    pub clock: MttcgClock,
    pub slice: u64,
}

impl MttcgConfig {
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let enabled = args.iter().any(|arg| arg == "--mttcg")
            || env::var("RHETSIM_MTTCG")
                .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

        let mode_text = crate::parse_str_opt(args, "--mttcg-mode")
            .or_else(|| env::var("RHETSIM_MTTCG_MODE").ok());
        let mode = match mode_text.as_deref() {
            None => None,
            Some("safe") => Some(MttcgMode::Safe),
            Some("fast") => Some(MttcgMode::Fast),
            Some(other) => {
                return Err(format!(
                    "invalid MTTCG mode '{other}' (expected safe or fast)"
                ))
            }
        };

        let slice = match parse_slice(args)? {
            Some(slice) => slice,
            None => env::var("RHETSIM_MTTCG_SLICE")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(DEFAULT_SLICE),
        }
        .max(1);

        let clock_text = crate::parse_str_opt(args, "--mttcg-clock")
            .or_else(|| env::var("RHETSIM_MTTCG_CLOCK").ok());
        let clock = match clock_text.as_deref() {
            None | Some("div") => MttcgClock::Div,
            Some("aggregate") => MttcgClock::Aggregate,
            Some(other) => {
                return Err(format!(
                    "invalid MTTCG clock '{other}' (expected div or aggregate)"
                ))
            }
        };

        Ok(Self {
            enabled,
            mode,
            clock,
            slice,
        })
    }

    /// Fast mode needs the JIT (the direct-DRAM fast path lives in generated
    /// code) and is validated on x86-64 only.
    pub fn effective_mode(&self, jit_enabled: bool) -> MttcgMode {
        match self.mode {
            Some(mode) => mode,
            None if cfg!(target_arch = "x86_64") && jit_enabled => MttcgMode::Fast,
            None => MttcgMode::Safe,
        }
    }
}

fn parse_slice(args: &[String]) -> Result<Option<u64>, String> {
    match args.windows(2).find(|w| w[0] == "--mttcg-slice") {
        None => Ok(None),
        Some(w) => w[1]
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("invalid --mttcg-slice '{}'", w[1])),
    }
}

// ── Free-running runtime ─────────────────────────────────────

const HART_RUNNING: u8 = 0;
const HART_PARKED: u8 = 1;
const HART_HALTED: u8 = 2;

/// Per-hart state published to the idle manager. The worker owns the CPU and
/// updates these after every slice; the main thread only reads them.
struct HartStatus {
    state: AtomicU8,
    pc: AtomicU64,
    priv_mode: AtomicU8,
    mie: AtomicU64,
    sstc_active: AtomicBool,
    stimecmp: AtomicU64,
    wake_deadline: AtomicU64,
    steps: AtomicU64,
}

impl HartStatus {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(HART_RUNNING),
            pc: AtomicU64::new(0),
            priv_mode: AtomicU8::new(0),
            mie: AtomicU64::new(0),
            sstc_active: AtomicBool::new(false),
            stimecmp: AtomicU64::new(u64::MAX),
            wake_deadline: AtomicU64::new(u64::MAX),
            steps: AtomicU64::new(0),
        }
    }

    fn publish(&self, cpu: &RiscvCpu, hart: usize, clint: &Clint, parked: bool) {
        let file = cpu.csr();
        self.mie.store(file.mie, Ordering::Relaxed);
        self.sstc_active.store(file.sstc_active, Ordering::Relaxed);
        self.stimecmp.store(file.stimecmp, Ordering::Relaxed);
        self.wake_deadline
            .store(wake_deadline(cpu, hart, clint), Ordering::Relaxed);
        self.pc.store(cpu.pc(), Ordering::Relaxed);
        self.priv_mode.store(cpu.priv_mode(), Ordering::Relaxed);
        self.steps.store(cpu.insn_count(), Ordering::Relaxed);
        let state = if cpu.is_halted() {
            HART_HALTED
        } else if parked {
            HART_PARKED
        } else {
            HART_RUNNING
        };
        self.state.store(state, Ordering::Release);
    }
}

/// Earliest enabled timer deadline for a parked hart, or `u64::MAX`.
fn wake_deadline(cpu: &RiscvCpu, hart: usize, clint: &Clint) -> u64 {
    let file = cpu.csr();
    let now = cpu.time();
    let mut deadline = u64::MAX;
    if file.mie & csr::MIP_MTIP != 0 {
        deadline = deadline.min(clint.mtimecmp(hart));
    }
    if file.sstc_active && file.mie & csr::MIP_STIP != 0 {
        deadline = deadline.min(file.stimecmp);
    }
    if deadline != u64::MAX && deadline > now.saturating_add(IDLE_HORIZON_TICKS) {
        deadline = u64::MAX;
    }
    deadline
}

struct HubState {
    parked: Vec<bool>,
    deadlines: Vec<u64>,
    force_resume: Vec<bool>,
    min_deadline: u64,
}

impl HubState {
    fn recompute_min(&mut self) {
        self.min_deadline = self
            .parked
            .iter()
            .zip(self.deadlines.iter())
            .filter(|(parked, _)| **parked)
            .map(|(_, deadline)| *deadline)
            .min()
            .unwrap_or(u64::MAX);
    }
}

fn all_parked_locked(state: &HubState, statuses: &[Arc<HartStatus>]) -> bool {
    for (hart, status) in statuses.iter().enumerate() {
        if status.state.load(Ordering::Acquire) == HART_HALTED {
            continue;
        }
        if !state.parked[hart] {
            return false;
        }
    }
    true
}

enum ParkResult {
    Woke,
    Stop,
    Failed,
    ForceResume,
}

/// Park/unpark rendezvous between the hart workers and the idle manager.
///
/// The hub mutex never nests a device lock: workers compute their deadlines
/// (CLINT/CSR reads) before calling `park`, and the idle manager only reads
/// atomics while holding it.
struct WakeHub {
    clock: Arc<AtomicU64>,
    clock_mode: MttcgClock,
    active_harts: AtomicU32,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    state: Mutex<HubState>,
    cv: Condvar,
}

impl WakeHub {
    fn new(
        num_harts: usize,
        clock: Arc<AtomicU64>,
        clock_mode: MttcgClock,
        stop: Arc<AtomicBool>,
        failed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            clock,
            clock_mode,
            active_harts: AtomicU32::new(1),
            stop,
            failed,
            state: Mutex::new(HubState {
                parked: vec![false; num_harts],
                deadlines: vec![u64::MAX; num_harts],
                force_resume: vec![false; num_harts],
                min_deadline: u64::MAX,
            }),
            cv: Condvar::new(),
        }
    }

    fn set_active_harts(&self, active: usize) {
        self.active_harts
            .store(active.max(1) as u32, Ordering::Relaxed);
    }

    fn active_harts(&self) -> u64 {
        u64::from(self.active_harts.load(Ordering::Relaxed).max(1))
    }

    fn notify(&self) {
        // Hold the mutex while notifying; waiters use the same mutex for their
        // predicate check, which rules out a lost wakeup.
        let _state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    fn min_deadline(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.min_deadline
    }

    /// (all non-halted harts parked, earliest parked deadline)
    fn snapshot(&self, statuses: &[Arc<HartStatus>]) -> (bool, u64) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (all_parked_locked(&state, statuses), state.min_deadline)
    }

    /// Advance the shared clock only if every non-halted hart is still parked.
    /// The check and the increment happen under the hub lock, so a hart cannot
    /// unpark and start running between them.
    fn idle_advance(&self, advance: u64, statuses: &[Arc<HartStatus>]) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !all_parked_locked(&state, statuses) {
            return false;
        }
        self.clock.fetch_add(advance, Ordering::Release);
        self.cv.notify_all();
        true
    }

    fn park(&self, hart: usize, deadline: u64) -> ParkResult {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.parked[hart] = true;
        state.deadlines[hart] = deadline;
        state.recompute_min();
        let result = if self.stop.load(Ordering::Acquire) {
            ParkResult::Stop
        } else if self.failed.load(Ordering::Acquire) {
            ParkResult::Failed
        } else if state.force_resume[hart] {
            state.force_resume[hart] = false;
            ParkResult::ForceResume
        } else if deadline != u64::MAX && self.clock.load(Ordering::Acquire) >= deadline {
            ParkResult::Woke
        } else {
            let (guard, _) = match self.cv.wait_timeout(state, Duration::from_millis(5)) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = guard;
            // Any notification or the safety timeout is a wake hint; the
            // caller re-polls its interrupt lines and re-parks if needed.
            ParkResult::Woke
        };
        state.parked[hart] = false;
        state.deadlines[hart] = u64::MAX;
        state.recompute_min();
        result
    }

    fn force_resume_all(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for hart in 0..state.parked.len() {
            if state.parked[hart] {
                state.force_resume[hart] = true;
            }
        }
        self.cv.notify_all();
    }
}

fn record_failure(
    failure: &Mutex<Option<String>>,
    failed: &AtomicBool,
    stop: &AtomicBool,
    hub: &WakeHub,
    msg: &str,
) {
    if let Ok(mut slot) = failure.lock() {
        if slot.is_none() {
            *slot = Some(msg.to_string());
        }
    }
    failed.store(true, Ordering::Release);
    stop.store(true, Ordering::Release);
    hub.notify();
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "hart thread panicked".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    mut cpu: RiscvCpu,
    hart: usize,
    slice: u64,
    clint: &Clint,
    status: &HartStatus,
    hub: &WakeHub,
    stop: &AtomicBool,
    failed: &AtomicBool,
    failure: &Mutex<Option<String>>,
) -> RiscvCpu {
    status.publish(&cpu, hart, clint, false);
    loop {
        if stop.load(Ordering::Acquire) || failed.load(Ordering::Acquire) {
            break;
        }
        if cpu.is_halted() {
            break;
        }
        if cpu.is_waiting_for_interrupt() {
            let deadline = wake_deadline(&cpu, hart, clint);
            status.publish(&cpu, hart, clint, true);
            match hub.park(hart, deadline) {
                ParkResult::Stop | ParkResult::Failed => break,
                ParkResult::ForceResume => cpu.resume_from_wfi(),
                ParkResult::Woke => {
                    cpu.sync_interrupts();
                    let _ = cpu.wake_from_wfi();
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            if cpu.is_waiting_for_interrupt() {
                continue;
            }
        }

        status.publish(&cpu, hart, clint, false);
        match cpu.exec(slice) {
            Ok(steps) => {
                // Work-driven virtual time. Aggregate adds every retired
                // instruction; div spreads each slice across the running harts
                // so the guest timer rate does not scale with the hart count.
                if steps > 0 {
                    match hub.clock_mode {
                        MttcgClock::Aggregate => clint.tick(steps),
                        MttcgClock::Div => clint.tick(steps / hub.active_harts()),
                    }
                }
            }
            Err(err) => {
                let msg = format!("hart {hart} execution error: {err}");
                record_failure(failure, failed, stop, hub, &msg);
                break;
            }
        }
        status.publish(&cpu, hart, clint, cpu.is_waiting_for_interrupt());
        if clint.mtime() >= hub.min_deadline() {
            hub.notify();
        }
    }
    status.publish(&cpu, hart, clint, cpu.is_waiting_for_interrupt());
    cpu
}

pub(crate) struct MttcgStats {
    pub steps: u64,
    pub idle_ticks: u64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_mttcg_boot(
    cpus: &mut Vec<RiscvCpu>,
    clint: Arc<Clint>,
    plic: Arc<Plic>,
    uart: Arc<Uart>,
    stop: Arc<AtomicBool>,
    max_steps: u64,
    interactive: bool,
    config: &MttcgConfig,
    mode: MttcgMode,
    console_out: &mut Option<Box<dyn IoWrite>>,
    all_output: &mut Vec<u8>,
    poll_io: Option<&dyn Fn()>,
    device_poll: Option<&dyn Fn()>,
    device_next_event: Option<&dyn Fn() -> Option<u64>>,
    timeline: Option<TimelineHandle>,
) -> Result<MttcgStats, String> {
    let num_harts = cpus.len();
    if num_harts < 2 {
        return Err("MTTCG requires at least two harts".to_string());
    }

    let clock = clint.shared_clock();
    let clock_mode = config.clock;
    let fence_epoch = Arc::new(AtomicU64::new(0));
    let monitor = Arc::new(AtomicMonitor::new());
    let failed = Arc::new(AtomicBool::new(false));
    let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let hub = Arc::new(WakeHub::new(
        num_harts,
        clock.clone(),
        clock_mode,
        stop.clone(),
        failed.clone(),
    ));
    let statuses: Vec<Arc<HartStatus>> = (0..num_harts)
        .map(|_| Arc::new(HartStatus::new()))
        .collect();

    for cpu in cpus.iter_mut() {
        cpu.enable_mttcg(clock.clone(), fence_epoch.clone(), monitor.clone());
    }

    plic.set_smp_claim(true);
    let hook: WakeHook = {
        let hub = hub.clone();
        Arc::new(move || hub.notify())
    };
    clint.set_wake_hook(Some(hook.clone()));
    plic.set_wake_hook(Some(hook.clone()));
    uart.set_wake_hook(Some(hook));

    info!(
        target: "boot",
        "MTTCG: {} free-running harts, mode={}, clock={}, slice={} instructions",
        num_harts,
        mode.as_str(),
        clock_mode.as_str(),
        config.slice
    );
    record_mttcg(
        &timeline,
        0,
        "mttcg.start",
        format!(
            "harts={} mode={} clock={} slice={}",
            num_harts,
            mode.as_str(),
            clock_mode.as_str(),
            config.slice
        ),
    );

    let cpu_vec = std::mem::take(cpus);
    let mut handles = Vec::with_capacity(num_harts);
    for (hart, cpu) in cpu_vec.into_iter().enumerate() {
        let clint = clint.clone();
        let status = statuses[hart].clone();
        let hub = hub.clone();
        let stop = stop.clone();
        let failed = failed.clone();
        let failure = failure.clone();
        let slice = config.slice;
        handles.push(std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                worker_loop(
                    cpu, hart, slice, &clint, &status, &hub, &stop, &failed, &failure,
                )
            }));
            match result {
                Ok(cpu) => (Some(cpu), None),
                Err(payload) => {
                    let msg = panic_message(payload);
                    record_failure(&failure, &failed, &stop, &hub, &msg);
                    (None, Some(msg))
                }
            }
        }));
    }

    let mut idle_ticks = 0u64;
    let mut no_source_rounds = 0u64;
    let mut next_progress = 10_000_000u64;
    let mut last_kick = Instant::now();
    let loop_result: Result<(), String> = (|| {
        loop {
            if stop.load(Ordering::Acquire) || failed.load(Ordering::Acquire) {
                break;
            }
            // Host-side device queues (virtio-net RX) are polled here because
            // the free-running harts have no CPU exits to hook.
            if let Some(poll) = poll_io {
                poll();
            }
            if let Some(poll) = device_poll {
                poll();
            }
            if statuses
                .iter()
                .all(|status| status.state.load(Ordering::Acquire) == HART_HALTED)
            {
                break;
            }
            let active = statuses
                .iter()
                .filter(|status| status.state.load(Ordering::Acquire) == HART_RUNNING)
                .count();
            hub.set_active_harts(active);
            let steps: u64 = statuses
                .iter()
                .map(|status| status.steps.load(Ordering::Relaxed))
                .sum();
            if !interactive && steps >= max_steps {
                break;
            }
            if steps >= next_progress {
                debug!(target: "boot", steps, harts = num_harts, "mttcg progress");
                for (hart, status) in statuses.iter().enumerate() {
                    debug!(target: "boot", hart,
                        pc = format_args!("0x{:X}", status.pc.load(Ordering::Relaxed)),
                        state = status.state.load(Ordering::Relaxed),
                        steps = status.steps.load(Ordering::Relaxed),
                        "mttcg hart");
                }
                while next_progress <= steps {
                    next_progress += 10_000_000;
                }
            }

            if !interactive {
                let out = uart.take_output();
                if !out.is_empty() {
                    if let Some(writer) = console_out.as_mut() {
                        writer
                            .write_all(&out)
                            .map_err(|e| format!("failed to write UART output: {e}"))?;
                        let _ = writer.flush();
                    }
                    all_output.extend_from_slice(&out);
                }
                if all_output
                    .windows(INIT_OK_MARKER.len())
                    .any(|window| window == INIT_OK_MARKER)
                {
                    info!(target: "boot", "initramfs /init reached; stopping early");
                    break;
                }
            }

            let (all_parked, hub_deadline) = hub.snapshot(&statuses);
            let device_deadline = device_next_event
                .and_then(|next| next())
                .unwrap_or(u64::MAX);
            let min_deadline = hub_deadline.min(device_deadline);
            if all_parked {
                if min_deadline == u64::MAX {
                    if interactive {
                        let advance = IDLE_SLICE_TICKS;
                        std::thread::sleep(Duration::from_secs_f64(
                            advance as f64 / TIMEBASE_HZ as f64,
                        ));
                        if hub.idle_advance(advance, &statuses) {
                            idle_ticks += advance;
                            let now = clock.load(Ordering::Acquire);
                            record_mttcg_observed(
                                &timeline,
                                crate::clint_ticks_to_ns(now),
                                "mttcg.idle_advance",
                                format!("advance_ticks={advance} clock={now}"),
                            );
                        }
                        if let Some(poll) = device_poll {
                            poll();
                        }
                    } else {
                        hub.force_resume_all();
                        no_source_rounds += 1;
                        if no_source_rounds > IDLE_BATCH_ROUNDS {
                            warn!(
                                target: "boot",
                                "all harts parked with no reachable timer; stopping"
                            );
                            break;
                        }
                        std::thread::sleep(Duration::from_micros(200));
                    }
                } else {
                    no_source_rounds = 0;
                    let now = clock.load(Ordering::Acquire);
                    if min_deadline <= now {
                        hub.notify();
                        std::thread::sleep(Duration::from_micros(200));
                    } else {
                        let cap = if interactive {
                            IDLE_SLICE_TICKS
                        } else {
                            IDLE_BATCH_JUMP
                        };
                        let advance = (min_deadline - now).min(cap);
                        if interactive {
                            std::thread::sleep(Duration::from_secs_f64(
                                advance as f64 / TIMEBASE_HZ as f64,
                            ));
                        }
                        if hub.idle_advance(advance, &statuses) {
                            idle_ticks += advance;
                            let now = clock.load(Ordering::Acquire);
                            record_mttcg_observed(
                                &timeline,
                                crate::clint_ticks_to_ns(now),
                                "mttcg.idle_advance",
                                format!("advance_ticks={advance} clock={now}"),
                            );
                        }
                        if let Some(poll) = device_poll {
                            poll();
                        }
                    }
                }
            } else {
                no_source_rounds = 0;
                // Running harts drive the clock. Wake parked harts
                // periodically so external PLIC/UART interrupts are polled
                // even if a device hook was missed.
                if last_kick.elapsed() >= Duration::from_millis(1) {
                    hub.notify();
                    last_kick = Instant::now();
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        Ok(())
    })();

    stop.store(true, Ordering::Release);
    hub.notify();

    let mut restored = Vec::with_capacity(num_harts);
    let mut worker_error: Option<String> = None;
    for handle in handles {
        match handle.join() {
            Ok((Some(cpu), _)) => restored.push(cpu),
            Ok((None, msg)) => {
                if worker_error.is_none() {
                    worker_error = msg;
                }
            }
            Err(_) => {
                if worker_error.is_none() {
                    worker_error = Some("hart thread panicked".to_string());
                }
            }
        }
    }
    *cpus = restored;

    clint.set_wake_hook(None);
    plic.set_wake_hook(None);
    uart.set_wake_hook(None);
    plic.set_smp_claim(false);

    if let Err(error) = &loop_result {
        let now = clock.load(Ordering::Acquire);
        record_mttcg_observed(
            &timeline,
            crate::clint_ticks_to_ns(now),
            "mttcg.error",
            format!("error={error} clock={now}"),
        );
    }
    loop_result?;
    if let Some(msg) = worker_error {
        return Err(msg);
    }
    if let Some(msg) = failure.lock().ok().and_then(|slot| slot.clone()) {
        return Err(msg);
    }

    let steps = statuses
        .iter()
        .map(|status| status.steps.load(Ordering::Relaxed))
        .sum();
    let final_clock = clock.load(Ordering::Acquire);
    record_mttcg_observed(
        &timeline,
        crate::clint_ticks_to_ns(final_clock),
        "mttcg.stop",
        format!("steps={steps} idle_ticks={idle_ticks} clock={final_clock}"),
    );
    Ok(MttcgStats { steps, idle_ticks })
}

fn record_mttcg(timeline: &Option<TimelineHandle>, time_ns: u64, kind: &str, detail: String) {
    if let Some(timeline) = timeline {
        if let Ok(mut timeline) = timeline.lock() {
            timeline.record(time_ns, ClockDomain::Mttcg, kind, detail);
        }
    }
}

fn record_mttcg_observed(
    timeline: &Option<TimelineHandle>,
    time_ns: u64,
    kind: &str,
    detail: String,
) {
    if let Some(timeline) = timeline {
        if let Ok(mut timeline) = timeline.lock() {
            timeline.record_observed(time_ns, ClockDomain::Mttcg, kind, detail);
        }
    }
}
