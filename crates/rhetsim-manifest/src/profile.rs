//! Declarative machine-profile data.
//!
//! A machine selects a profile with `profile = "k230"` and may point at a
//! `profile_file` with the platform-specific values. The loader embeds the
//! parsed [`ProfileDesc`] into the flat manifest, so `--flatten` keeps the
//! staged `platform.toml` self-contained. The profile file is pure data: the
//! simulator picks a code handler by `handler` (falling back to `name`).

use serde::{Deserialize, Serialize};

/// Machine-profile data selected by a layered machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileDesc {
    /// Profile name; must match the machine's `profile` selector.
    pub name: String,
    /// Code handler name; defaults to `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    /// Console defaults.
    #[serde(default, skip_serializing_if = "ProfileConsoleDesc::is_empty")]
    pub console: ProfileConsoleDesc,
    /// Platform completion markers.
    #[serde(default, skip_serializing_if = "ProfileStopDesc::is_empty")]
    pub stop: ProfileStopDesc,
    /// Labels used by platform performance reports.
    #[serde(default, skip_serializing_if = "ProfilePerfDesc::is_empty")]
    pub perf: ProfilePerfDesc,
}

impl ProfileDesc {
    /// Handler selected by this profile.
    pub fn handler_name(&self) -> &str {
        self.handler.as_deref().unwrap_or(&self.name)
    }
}

/// Console defaults for a machine profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConsoleDesc {
    /// Unit id used when `--aux-uart-log` is passed without `--aux-uart`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aux_uart: Option<String>,
}

impl ProfileConsoleDesc {
    fn is_empty(&self) -> bool {
        self.aux_uart.is_none()
    }
}

/// Platform completion markers used by profile stop hooks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileStopDesc {
    /// Console marker that counts as "Linux started its init process".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_init_marker: Option<String>,
    /// Auxiliary-console marker that means the accelerated workload finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_done_marker: Option<String>,
}

impl ProfileStopDesc {
    fn is_empty(&self) -> bool {
        self.media_init_marker.is_none() && self.ai_done_marker.is_none()
    }
}

/// Report labels for a machine profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfilePerfDesc {
    /// KPU report label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kpu: Option<String>,
    /// AI2D report label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai2d: Option<String>,
    /// Combined pipeline report label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
}

impl ProfilePerfDesc {
    fn is_empty(&self) -> bool {
        self.kpu.is_none() && self.ai2d.is_none() && self.pipeline.is_none()
    }
}
