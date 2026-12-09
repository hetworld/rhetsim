//! Machine-profile policy: the platform-specific seam of the boot machine.
//!
//! The generic boot machine owns device assembly and the execution loop. A
//! profile contributes only platform policy: console defaults, local-core
//! view semantics, completion stop hooks and report labels. Data comes from
//! the manifest's embedded [`ProfileDesc`]; this module selects the code
//! handler by name.

use crate::cli::args::ParsedArgs;
use crate::{Ai2dUnit, KpuUnit};
use rhetsim_manifest::ProfileDesc;
use serde_json::Value;
use std::sync::atomic::AtomicBool;

pub(crate) mod generic;
pub(crate) mod k230;

/// Platform policy selected by a machine profile.
pub(crate) trait MachineProfile: Sync {
    /// Stable profile name for logs.
    fn name(&self) -> &'static str;

    /// Unit id used when `--aux-uart-log` is passed without `--aux-uart`.
    fn aux_uart_id(&self) -> Option<&str> {
        None
    }

    /// Whether every hart shares one local hart-id namespace (K230 cores).
    fn local_core_view(&self, _clint: &Value, _plic: &Value) -> bool {
        false
    }

    /// Per-boot hooks implementing platform stop conditions and reports.
    fn hooks(&self, parsed: &ParsedArgs) -> Result<Box<dyn BootHooks>, String> {
        let _ = parsed;
        Ok(Box::new(generic::NoHooks))
    }
}

/// Per-boot platform hooks.
pub(crate) trait BootHooks {
    /// Reset per-boot state before a (re)boot starts.
    fn begin_boot(&mut self) {}

    /// Media frame limit that device models should stop at, if any.
    fn frame_limit(&self) -> Option<u64> {
        None
    }

    /// Called before each CPU batch, after device time has advanced.
    fn before_exec(&mut self, _ctx: &mut BeforeExec<'_>) -> Option<Stop> {
        None
    }

    /// Called after the auxiliary console was drained.
    fn after_uart(&mut self, _ctx: &mut AfterUart<'_>) -> Option<Stop> {
        None
    }

    /// End-of-run summaries and report files.
    fn finish(&mut self, _ctx: &Finish<'_>) {}

    /// Success without the Linux init marker, with the reason to log.
    fn completed_without_init(&self) -> Option<&'static str> {
        None
    }
}

/// A platform hook asking the boot loop to stop.
pub(crate) struct Stop {
    pub(crate) message: String,
}

/// State visible to [`BootHooks::before_exec`].
pub(crate) struct BeforeExec<'a> {
    pub(crate) steps: u64,
    pub(crate) frames: u64,
    pub(crate) kpu_jobs: u64,
    pub(crate) output: &'a [u8],
    pub(crate) stop: &'a AtomicBool,
}

/// State visible to [`BootHooks::after_uart`].
pub(crate) struct AfterUart<'a> {
    pub(crate) steps: u64,
    pub(crate) output: &'a [u8],
    pub(crate) aux_output: &'a [u8],
    pub(crate) devices_idle: bool,
    pub(crate) stop: &'a AtomicBool,
}

/// Media devices attached to the root machine.
pub(crate) struct MediaStats {
    pub(crate) frames: u64,
    pub(crate) kpu_jobs: u64,
    pub(crate) first_checksum: u32,
}

/// End-of-run device state exposed to [`BootHooks::finish`].
pub(crate) struct Finish<'a> {
    pub(crate) kpu: Option<&'a KpuUnit>,
    pub(crate) kpu_config: &'a Value,
    pub(crate) ai2d: Option<&'a Ai2dUnit>,
    pub(crate) ai2d_config: &'a Value,
    pub(crate) media: Option<MediaStats>,
}

/// Select the code handler for a manifest profile.
pub(crate) fn resolve(data: Option<&ProfileDesc>) -> Result<Box<dyn MachineProfile>, String> {
    let Some(data) = data else {
        return Ok(Box::new(generic::Generic));
    };
    let handler = data.handler_name();
    match handler {
        "generic" => Ok(Box::new(generic::Generic)),
        "k230" => Ok(Box::new(k230::K230::new(data.clone()))),
        other => Err(format!(
            "unknown machine profile '{other}' (known handlers: generic, k230)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::{ProfileConsoleDesc, ProfileDesc};

    #[test]
    fn resolves_generic_without_profile_data() {
        let profile = resolve(None).expect("generic");
        assert_eq!(profile.name(), "generic");
        assert!(profile.aux_uart_id().is_none());
    }

    #[test]
    fn resolves_k230_handler_and_console_default() {
        let data = ProfileDesc {
            name: "k230".to_string(),
            handler: Some("k230".to_string()),
            console: ProfileConsoleDesc {
                aux_uart: Some("uart3".to_string()),
            },
            ..ProfileDesc::default()
        };
        let profile = resolve(Some(&data)).expect("k230");
        assert_eq!(profile.name(), "k230");
        assert_eq!(profile.aux_uart_id(), Some("uart3"));
        assert!(profile.local_core_view(
            &serde_json::json!({"local_core_view": true}),
            &serde_json::json!({})
        ));
    }

    #[test]
    fn rejects_unknown_handler() {
        let data = ProfileDesc {
            name: "custom".to_string(),
            handler: Some("missing".to_string()),
            ..ProfileDesc::default()
        };
        let Err(error) = resolve(Some(&data)) else {
            panic!("unknown handler resolved");
        };
        assert!(
            error.contains("unknown machine profile 'missing'"),
            "{error}"
        );
    }
}
