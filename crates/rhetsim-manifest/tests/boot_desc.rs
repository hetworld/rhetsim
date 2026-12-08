//! F1.9.1a — per-domain boot assets in the expanded v2 manifest.

use rhetsim_component::registry::DomainPath;
use rhetsim_manifest::loader::load_document_from_str;
use rhetsim_manifest::{DomainView, ManifestDocument};

fn load_expanded(text: &str) -> rhetsim_manifest::ExpandedManifest {
    let loaded = load_document_from_str(text).expect("expanded manifest");
    match loaded.document {
        ManifestDocument::Expanded(expanded) => expanded,
        ManifestDocument::Author(_) => panic!("expected expanded manifest"),
    }
}

#[test]
fn domain_boot_roundtrips_through_toml() {
    let text = r#"
schema_version = 2
name = "domain-boot"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
firmware_addr = 0x80000000

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[domains.boot]
firmware = "dpu.fw"
firmware_addr = 0x90000000
"#;
    let expanded = load_expanded(text);
    assert_eq!(
        expanded
            .root()
            .and_then(|root| root.boot.as_ref())
            .and_then(|boot| boot.firmware.as_deref()),
        Some("root.fw")
    );
    assert_eq!(
        expanded.domains[1]
            .boot
            .as_ref()
            .and_then(|boot| boot.firmware.as_deref()),
        Some("dpu.fw")
    );

    let serialized = expanded.to_toml().expect("serialize");
    assert!(serialized.contains("[domains.boot]"));
    let reloaded = load_expanded(&serialized);
    assert_eq!(reloaded.domains.len(), 2);
    assert_eq!(
        reloaded.domains[0]
            .boot
            .as_ref()
            .and_then(|boot| boot.firmware.as_deref()),
        Some("root.fw")
    );
    assert_eq!(
        reloaded.domains[1]
            .boot
            .as_ref()
            .and_then(|boot| boot.firmware.as_deref()),
        Some("dpu.fw")
    );
}

#[test]
fn top_level_and_root_domain_boot_conflict() {
    let text = r#"
schema_version = 2
name = "double-boot"
[boot]
firmware = "top.fw"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
"#;
    let error = load_document_from_str(text).expect_err("two boot authorities");
    assert!(
        error.to_string().contains("top-level") || error.to_string().contains("one place"),
        "{error}"
    );
}

#[test]
fn boot_desc_unknown_fields_are_rejected() {
    let text = r#"
schema_version = 2
name = "bogus-boot"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
frimware_addr = 0x80000000
"#;
    let error = load_document_from_str(text).expect_err("unknown boot key");
    assert!(
        error.to_string().contains("unknown field") || error.to_string().contains("frimware"),
        "{error}"
    );
}

#[test]
fn address_only_boot_hints_are_allowed() {
    let text = r#"
schema_version = 2
name = "addr-hint"
[[domains]]
id = "root"

[domains.boot]
firmware_addr = 0x80000000
"#;
    let expanded = load_expanded(text);
    let boot = expanded
        .root()
        .and_then(|root| root.boot.as_ref())
        .expect("root domain boot");
    assert_eq!(boot.firmware, None);
    assert_eq!(boot.firmware_addr, Some(0x8000_0000));
}

#[test]
fn non_root_domains_never_inherit_top_level_boot() {
    let text = r#"
schema_version = 2
name = "no-inherit"
[boot]
firmware = "top.fw"
[[domains]]
id = "root"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"
"#;
    let expanded = load_expanded(text);
    let root = DomainView::root(&expanded).expect("root view");
    assert_eq!(
        root.boot().and_then(|boot| boot.firmware.as_deref()),
        Some("top.fw")
    );
    let child = DomainView::at(&expanded, &DomainPath::new("dpu0")).expect("child view");
    assert!(child.boot().is_none());
}

#[test]
fn root_manifest_carries_effective_root_boot() {
    let text = r#"
schema_version = 2
name = "root-manifest"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
"#;
    let expanded = load_expanded(text);
    let flat = expanded.root_manifest().expect("root manifest");
    assert_eq!(flat.boot.firmware.as_deref(), Some("root.fw"));
}

#[test]
fn sequence_and_empty_domain_boot_produce_warnings() {
    let text = r#"
schema_version = 2
name = "warnings"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
sequence = [{ op = "wait", unit = "uart0" }]

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[domains.boot]
"#;
    let loaded = load_document_from_str(text).expect("manifest");
    let warnings = loaded.report.warnings.join("\n");
    assert!(warnings.contains("sequence"), "{warnings}");
    assert!(warnings.contains("boot description is empty"), "{warnings}");
}
