//! CLI/environment adapter for the runtime MTTCG engine.
//!
//! The engine itself lives in `rhetsim-runtime::mttcg`; this module parses the
//! CLI/environment knobs, adapts `RiscvCpu` to [`MttcgHart`], and wires the
//! CLINT/PLIC/UART to [`MttcgPlatform`].

use crate::cli::args::ParsedArgs;
use crate::{
    IDLE_BATCH_JUMP, IDLE_BATCH_ROUNDS, IDLE_HORIZON_TICKS, IDLE_SLICE_TICKS, INIT_OK_MARKER,
    TIMEBASE_HZ,
};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::host::ConsoleIo;
use rhetsim_core::time::TimelineHandle;
use rhetsim_core::wake::WakeHook;
use rhetsim_cpu_riscv::{csr, AtomicMonitor, RiscvCpu};
use rhetsim_intc_clint::Clint;
use rhetsim_intc_plic::Plic;
use rhetsim_runtime::mttcg::{run_mttcg_boot as run_engine, MttcgHart, MttcgPlatform, MttcgTuning};
use std::env;
use std::io::Write as IoWrite;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

pub(crate) use rhetsim_runtime::mttcg::{
    MttcgClock, MttcgConfig, MttcgMode, MttcgStats, DEFAULT_SLICE,
};

/// Parse the MTTCG CLI/environment knobs into runtime configuration.
pub(crate) fn config_from_args(parsed: &ParsedArgs) -> Result<MttcgConfig, String> {
    let enabled = parsed.flag("--mttcg")
        || env::var("RHETSIM_MTTCG")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

    let mode_text = parsed
        .str("--mttcg-mode")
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

    let slice = match parsed.str("--mttcg-slice") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| format!("invalid --mttcg-slice '{value}'"))?,
        None => env::var("RHETSIM_MTTCG_SLICE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_SLICE),
    }
    .max(1);

    let clock_text = parsed
        .str("--mttcg-clock")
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

    Ok(MttcgConfig {
        enabled,
        mode,
        clock,
        slice,
    })
}

/// One `RiscvCpu` and the timer view its worker needs.
struct RiscvMttcgHart {
    cpu: RiscvCpu,
    clint: Arc<Clint>,
    hart: usize,
    monitor: Arc<AtomicMonitor>,
}

impl MttcgHart for RiscvMttcgHart {
    fn exec(&mut self, slice: u64) -> Result<u64, String> {
        self.cpu.exec(slice).map_err(|error| error.to_string())
    }

    fn is_halted(&self) -> bool {
        self.cpu.is_halted()
    }

    fn is_waiting_for_interrupt(&self) -> bool {
        self.cpu.is_waiting_for_interrupt()
    }

    fn sync_interrupts(&mut self) {
        self.cpu.sync_interrupts();
    }

    fn wake_from_wfi(&mut self) -> bool {
        self.cpu.wake_from_wfi()
    }

    fn resume_from_wfi(&mut self) {
        self.cpu.resume_from_wfi();
    }

    fn insn_count(&self) -> u64 {
        self.cpu.insn_count()
    }

    fn pc(&self) -> u64 {
        self.cpu.pc()
    }

    fn wake_deadline(&self, horizon: u64) -> u64 {
        let file = self.cpu.csr();
        let now = self.cpu.time();
        let mut deadline = u64::MAX;
        if file.mie & csr::MIP_MTIP != 0 {
            deadline = deadline.min(self.clint.mtimecmp(self.hart));
        }
        if file.sstc_active && file.mie & csr::MIP_STIP != 0 {
            deadline = deadline.min(file.stimecmp);
        }
        if deadline != u64::MAX && deadline > now.saturating_add(horizon) {
            deadline = u64::MAX;
        }
        deadline
    }

    fn enable_mttcg(&mut self, clock: Arc<AtomicU64>, fence_epoch: Arc<AtomicU64>) {
        self.cpu
            .enable_mttcg(clock, fence_epoch, self.monitor.clone());
    }
}

/// The concrete timer/interrupt/console set of a RISC-V boot.
struct CliMttcgPlatform {
    num_harts: usize,
    clint: Arc<Clint>,
    plic: Arc<Plic>,
    uart: Arc<dyn ConsoleIo>,
}

impl MttcgPlatform for CliMttcgPlatform {
    fn num_harts(&self) -> usize {
        self.num_harts
    }

    fn shared_clock(&self) -> Arc<AtomicU64> {
        self.clint.shared_clock()
    }

    fn mtime(&self) -> u64 {
        self.clint.mtime()
    }

    fn tick(&self, steps: u64) {
        self.clint.tick(steps);
    }

    fn set_wake_hook(&self, hook: Option<WakeHook>) {
        self.clint.set_wake_hook(hook.clone());
        self.plic.set_wake_hook(hook.clone());
        self.uart.set_wake_hook(hook);
    }

    fn set_smp_claim(&self, enabled: bool) {
        self.plic.set_smp_claim(enabled);
    }

    fn take_uart_output(&self) -> Vec<u8> {
        self.uart.take_output()
    }
}

/// Run the runtime MTTCG engine over the CLI's RISC-V hart/device set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_mttcg_boot(
    cpus: &mut Vec<RiscvCpu>,
    clint: Arc<Clint>,
    plic: Arc<Plic>,
    uart: Arc<dyn ConsoleIo>,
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
    let platform = Arc::new(CliMttcgPlatform {
        num_harts: cpus.len(),
        clint: clint.clone(),
        plic,
        uart,
    });
    let monitor = Arc::new(AtomicMonitor::new());
    let harts = std::mem::take(cpus)
        .into_iter()
        .enumerate()
        .map(|(hart, cpu)| RiscvMttcgHart {
            cpu,
            clint: clint.clone(),
            hart,
            monitor: monitor.clone(),
        })
        .collect();
    let tuning = MttcgTuning {
        timebase_hz: TIMEBASE_HZ,
        idle_slice_ticks: IDLE_SLICE_TICKS,
        idle_batch_jump: IDLE_BATCH_JUMP,
        idle_horizon_ticks: IDLE_HORIZON_TICKS,
        idle_batch_rounds: IDLE_BATCH_ROUNDS,
        init_marker: INIT_OK_MARKER.to_vec(),
        early_stop_on_init: true,
    };
    let (restored, result) = run_engine(
        harts,
        platform,
        stop,
        max_steps,
        interactive,
        config,
        mode,
        &tuning,
        console_out,
        all_output,
        poll_io,
        device_poll,
        device_next_event,
        timeline,
    );
    *cpus = restored.into_iter().map(|hart| hart.cpu).collect();
    result
}
