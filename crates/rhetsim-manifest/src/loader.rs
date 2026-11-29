//! Loader — manifest parsing, layered composition and validation.

use crate::layers;
use crate::manifest::Manifest;
use crate::validator::{ValidationReport, Validator};
use rhetsim_core::error::{OmniError, OmniResult};
use std::path::Path;

/// Load a flat manifest or resolve a layered machine composition.
pub fn load_from_file(path: &Path) -> OmniResult<Manifest> {
    load_from_file_with_report(path).map(|(manifest, _)| manifest)
}

/// Like [`load_from_file`], but also returns validation warnings.
pub fn load_from_file_with_report(path: &Path) -> OmniResult<(Manifest, ValidationReport)> {
    let content = std::fs::read_to_string(path)?;
    let validator = Validator::new();
    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => {
            let manifest = from_json(&content)?;
            let report = validator.validate(&manifest)?;
            ensure_valid(report, manifest)
        }
        Some("toml") | None => {
            let value: toml::Value =
                toml::from_str(&content).map_err(|e| OmniError::InvalidConfig(e.to_string()))?;
            if layers::is_layered_toml(&value) {
                let resolved = layers::load_layered(path)?;
                let report = validator.validate_layered(&resolved)?;
                ensure_valid(report, resolved.manifest)
            } else {
                let manifest: Manifest = toml::from_str(&content)
                    .map_err(|e| OmniError::InvalidConfig(e.to_string()))?;
                let report = validator.validate(&manifest)?;
                ensure_valid(report, manifest)
            }
        }
        Some(ext) => Err(OmniError::InvalidConfig(format!(
            "unsupported manifest format: .{ext}"
        ))),
    }
}

/// Parse an in-memory flat manifest. Layered compositions reference files and
/// therefore require [`load_from_file`].
pub fn load_from_str(s: &str) -> OmniResult<Manifest> {
    if let Ok(value) = toml::from_str::<toml::Value>(s) {
        if layers::is_layered_toml(&value) {
            return Err(OmniError::InvalidConfig(
                "layered manifests reference files and must be loaded from a path".into(),
            ));
        }
    }
    from_toml(s).or_else(|_| from_json(s))
}

pub fn from_json(s: &str) -> OmniResult<Manifest> {
    serde_json::from_str(s).map_err(|e| OmniError::InvalidConfig(e.to_string()))
}

pub fn to_json(m: &Manifest) -> OmniResult<String> {
    serde_json::to_string_pretty(m).map_err(|e| OmniError::InvalidConfig(e.to_string()))
}

pub fn from_toml(s: &str) -> OmniResult<Manifest> {
    toml::from_str(s).map_err(|e| OmniError::InvalidConfig(e.to_string()))
}

pub fn to_toml(m: &Manifest) -> OmniResult<String> {
    toml::to_string(m).map_err(|e| OmniError::InvalidConfig(e.to_string()))
}

fn ensure_valid(
    report: ValidationReport,
    manifest: Manifest,
) -> OmniResult<(Manifest, ValidationReport)> {
    if report.is_ok() {
        Ok((manifest, report))
    } else {
        Err(OmniError::InvalidConfig(report.errors.join("; ")))
    }
}
