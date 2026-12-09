//! Fidelity resolution against a component's supported set.
//!
//! Explicit level names are strict: requesting a level the component does not
//! declare is an error. Presets (`fast`, `balanced`, `accurate`) are
//! preferences: they resolve to the nearest supported level at or below the
//! requested rank and record a warning, so a platform-wide `--fidelity` can be
//! applied to functional-only peripherals without failing the whole run.

use crate::loader::ManifestDocument;
use crate::manifest::FidelityRequest;
use rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_core::error::{OmniError, OmniResult};
use serde_json::Value;

/// Kinds that historically selected a model through `config.model`.
pub const LEGACY_MODEL_KINDS: &[&str] = &["rhetsim-accel-kpu", "rhetsim-accel-ai2d"];

/// Map the deprecated `config.model` / `config.timing_profile` selectors onto
/// a fidelity request.
///
/// Only the K230 KPU/AI2D kinds are covered; other kinds return `Ok(None)`.
/// Unknown values are configuration errors, preserving the old exit behavior.
pub fn legacy_fidelity_request(
    id: &str,
    kind: &str,
    config: &Value,
    warnings: &mut Vec<String>,
) -> OmniResult<Option<FidelityRequest>> {
    if !LEGACY_MODEL_KINDS.contains(&kind) {
        return Ok(None);
    }
    let model = config.get("model").and_then(Value::as_str);
    let profile = config.get("timing_profile").and_then(Value::as_str);
    let profile_request = match profile {
        None | Some("balanced") | Some("loose") | Some("analytical") => FidelityRequest::Balanced,
        Some("accurate") | Some("approximate") => FidelityRequest::Accurate,
        Some(other) => {
            return Err(OmniError::InvalidConfig(format!(
                "unit '{}' has unknown timing_profile '{}' (expected balanced or accurate)",
                id, other
            )));
        }
    };
    let request = match model {
        Some("functional") => FidelityRequest::Functional,
        Some("performance") => profile_request,
        None => {
            if profile.is_none() {
                return Ok(None);
            }
            profile_request
        }
        Some(other) => {
            return Err(OmniError::InvalidConfig(format!(
                "unit '{}' has unknown model '{}' (expected functional or performance)",
                id, other
            )));
        }
    };
    warnings.push(format!(
        "unit '{}': deprecated model/timing_profile selector mapped to fidelity '{}'; set `fidelity` instead",
        id,
        request.name()
    ));
    Ok(Some(request))
}

fn normalize_fields(
    id: &str,
    kind: &str,
    config: &Value,
    fidelity: &mut Option<FidelityRequest>,
    warnings: &mut Vec<String>,
) -> OmniResult<()> {
    if fidelity.is_some() {
        return Ok(());
    }
    if let Some(request) = legacy_fidelity_request(id, kind, config, warnings)? {
        *fidelity = Some(request);
    }
    Ok(())
}

/// Fill in `fidelity` for units that still rely on deprecated selectors.
///
/// Explicit `fidelity` (from the manifest or CLI overrides) always wins; the
/// legacy keys are only consulted when `fidelity` is absent.
pub fn normalize_legacy_fidelity(
    document: &mut ManifestDocument,
    warnings: &mut Vec<String>,
) -> OmniResult<()> {
    match document {
        ManifestDocument::Author(manifest) => {
            for unit in &mut manifest.units {
                normalize_fields(
                    &unit.id,
                    &unit.kind,
                    &unit.config,
                    &mut unit.fidelity,
                    warnings,
                )?;
            }
            for template in &mut manifest.templates {
                normalize_fields(
                    &template.id,
                    &template.kind,
                    &template.config,
                    &mut template.fidelity,
                    warnings,
                )?;
            }
        }
        ManifestDocument::Expanded(expanded) => {
            for domain in &mut expanded.domains {
                for unit in &mut domain.units {
                    normalize_fields(
                        &unit.id,
                        &unit.kind,
                        &unit.config,
                        &mut unit.fidelity,
                        warnings,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn supported_names(supported: &[FidelityLevel]) -> String {
    supported
        .iter()
        .map(|level| level.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve a unit's requested fidelity against the component's supported set.
pub fn resolve_fidelity(
    id: &str,
    kind: &str,
    request: Option<FidelityRequest>,
    supported: &[FidelityLevel],
    warnings: &mut Vec<String>,
) -> OmniResult<FidelityLevel> {
    let Some(request) = request else {
        return Ok(supported
            .first()
            .copied()
            .unwrap_or(FidelityLevel::Functional));
    };
    let requested = request.level();
    if supported.contains(&requested) {
        return Ok(requested);
    }
    if request.is_preset() {
        let fallback = supported
            .iter()
            .copied()
            .filter(|level| *level <= requested)
            .max()
            .or_else(|| supported.first().copied())
            .unwrap_or(FidelityLevel::Functional);
        warnings.push(format!(
            "unit '{}' fidelity preset '{}' resolved to '{}' (component '{}' supports: {})",
            id,
            request.name(),
            fallback.name(),
            kind,
            supported_names(supported)
        ));
        return Ok(fallback);
    }
    Err(OmniError::InvalidConfig(format!(
        "unit '{}' requests fidelity '{}' ({}) but component '{}' supports: {}",
        id,
        request.name(),
        requested.name(),
        kind,
        supported_names(supported)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(
        request: FidelityRequest,
        supported: &[FidelityLevel],
    ) -> (OmniResult<FidelityLevel>, Vec<String>) {
        let mut warnings = Vec::new();
        let result = resolve_fidelity("u0", "kind", Some(request), supported, &mut warnings);
        (result, warnings)
    }

    #[test]
    fn explicit_level_must_be_supported() {
        let (result, warnings) = resolve(
            FidelityRequest::CycleAccurate,
            &[FidelityLevel::Functional, FidelityLevel::Loose],
        );
        assert!(result.is_err());
        assert!(warnings.is_empty());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("cycle_accurate"), "{message}");
        assert!(message.contains("functional, loose"), "{message}");
    }

    #[test]
    fn explicit_supported_level_wins() {
        let (result, warnings) = resolve(
            FidelityRequest::Loose,
            &[FidelityLevel::Functional, FidelityLevel::Loose],
        );
        assert_eq!(result.expect("resolve"), FidelityLevel::Loose);
        assert!(warnings.is_empty());
    }

    #[test]
    fn preset_degrades_to_nearest_supported_level() {
        let (result, warnings) = resolve(
            FidelityRequest::Balanced,
            &[FidelityLevel::Functional, FidelityLevel::Analytical],
        );
        assert_eq!(result.expect("resolve"), FidelityLevel::Analytical);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("balanced"), "{}", warnings[0]);
        assert!(warnings[0].contains("analytical"), "{}", warnings[0]);
    }

    #[test]
    fn preset_degrades_to_default_for_functional_only_components() {
        let (result, warnings) = resolve(FidelityRequest::Accurate, &[FidelityLevel::Functional]);
        assert_eq!(result.expect("resolve"), FidelityLevel::Functional);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("accurate"), "{}", warnings[0]);
    }

    #[test]
    fn preset_at_a_supported_level_does_not_warn() {
        let (result, warnings) = resolve(
            FidelityRequest::Accurate,
            &[FidelityLevel::Functional, FidelityLevel::Approximate],
        );
        assert_eq!(result.expect("resolve"), FidelityLevel::Approximate);
        assert!(warnings.is_empty());
    }

    #[test]
    fn absent_request_uses_the_class_default() {
        let mut warnings = Vec::new();
        let result = resolve_fidelity(
            "u0",
            "kind",
            None,
            &[FidelityLevel::Loose, FidelityLevel::Functional],
            &mut warnings,
        );
        assert_eq!(result.expect("resolve"), FidelityLevel::Loose);
        assert!(warnings.is_empty());
    }

    #[test]
    fn empty_support_falls_back_to_functional() {
        let mut warnings = Vec::new();
        let result = resolve_fidelity("u0", "kind", None, &[], &mut warnings);
        assert_eq!(result.expect("resolve"), FidelityLevel::Functional);
    }

    #[test]
    fn legacy_model_selectors_map_to_fidelity() {
        let mut warnings = Vec::new();
        let request = legacy_fidelity_request(
            "kpu0",
            "rhetsim-accel-kpu",
            &serde_json::json!({ "model": "performance", "timing_profile": "balanced" }),
            &mut warnings,
        )
        .expect("map")
        .expect("request");
        assert_eq!(request, FidelityRequest::Balanced);
        assert_eq!(warnings.len(), 1);

        let mut warnings = Vec::new();
        let request = legacy_fidelity_request(
            "ai2d0",
            "rhetsim-accel-ai2d",
            &serde_json::json!({ "model": "performance", "timing_profile": "accurate" }),
            &mut warnings,
        )
        .expect("map")
        .expect("request");
        assert_eq!(request, FidelityRequest::Accurate);

        let mut warnings = Vec::new();
        let request = legacy_fidelity_request(
            "kpu0",
            "rhetsim-accel-kpu",
            &serde_json::json!({ "model": "functional" }),
            &mut warnings,
        )
        .expect("map")
        .expect("request");
        assert_eq!(request, FidelityRequest::Functional);
    }

    #[test]
    fn legacy_selector_is_only_consulted_when_fidelity_is_absent() {
        let mut loaded = crate::loader::load_document_from_str(
            r#"
name = "legacy"
[[units]]
id = "kpu0"
kind = "rhetsim-accel-kpu"
fidelity = "functional"
[units.config]
model = "performance"
"#,
        )
        .expect("load");
        let mut warnings = Vec::new();
        normalize_legacy_fidelity(&mut loaded.document, &mut warnings).expect("normalize");
        match &loaded.document {
            ManifestDocument::Author(manifest) => {
                assert_eq!(
                    manifest.units[0].fidelity,
                    Some(FidelityRequest::Functional)
                );
            }
            ManifestDocument::Expanded(_) => panic!("expected author document"),
        }
        assert!(warnings.is_empty());
    }

    #[test]
    fn legacy_selector_fills_absent_fidelity() {
        let mut loaded = crate::loader::load_document_from_str(
            r#"
name = "legacy"
[[units]]
id = "kpu0"
kind = "rhetsim-accel-kpu"
[units.config]
model = "performance"
"#,
        )
        .expect("load");
        let mut warnings = Vec::new();
        normalize_legacy_fidelity(&mut loaded.document, &mut warnings).expect("normalize");
        match &loaded.document {
            ManifestDocument::Author(manifest) => {
                assert_eq!(manifest.units[0].fidelity, Some(FidelityRequest::Balanced));
            }
            ManifestDocument::Expanded(_) => panic!("expected author document"),
        }
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn unknown_legacy_selector_is_rejected() {
        let mut warnings = Vec::new();
        let error = legacy_fidelity_request(
            "kpu0",
            "rhetsim-accel-kpu",
            &serde_json::json!({ "model": "turbo" }),
            &mut warnings,
        )
        .expect_err("unknown model");
        assert!(format!("{error}").contains("unknown model"), "{error}");
    }

    #[test]
    fn non_legacy_kinds_are_ignored() {
        let mut warnings = Vec::new();
        let request = legacy_fidelity_request(
            "npu0",
            "rhetsim-accel-npu",
            &serde_json::json!({ "model": "performance" }),
            &mut warnings,
        )
        .expect("ignored");
        assert_eq!(request, None);
        assert!(warnings.is_empty());
    }
}
