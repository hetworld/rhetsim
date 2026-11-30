//! Opt-in MTTCG (multi-threaded guest-hart execution) configuration.
//!
//! M0 only validates and exposes the CLI/environment knobs; the free-running
//! runner is added in M1 and must leave the default sequential path untouched.

use std::env;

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

#[derive(Clone, Copy, Debug)]
pub struct MttcgConfig {
    pub enabled: bool,
    pub mode: Option<MttcgMode>,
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

        Ok(Self {
            enabled,
            mode,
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
