//! F1.1 — document detection and v2 expanded manifest loading.

use rhetsim_manifest::loader::{load_document_from_file, load_document_from_str};
use rhetsim_manifest::ManifestDocument;
use std::path::PathBuf;

const V2_TOML: &str = r#"
schema_version = 2
name = "v2"
[[domains]]
id = "root"
"#;

const V2_JSON: &str = r#"{
  "schema_version": 2,
  "name": "v2",
  "domains": [{"id": "root"}]
}"#;

const AUTHOR_TOML: &str = r#"
name = "author"
[[units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;

fn temp_path(name: &str, extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "rhetsim-f1-{}-{name}.{extension}",
        std::process::id()
    ))
}

fn write_temp(name: &str, extension: &str, contents: &str) -> PathBuf {
    let path = temp_path(name, extension);
    std::fs::write(&path, contents).expect("write temp manifest");
    path
}

#[test]
fn detects_expanded_toml_from_string() {
    let loaded = load_document_from_str(V2_TOML).expect("v2 TOML");
    assert!(matches!(loaded.document, ManifestDocument::Expanded(_)));
}

#[test]
fn detects_expanded_json_from_string() {
    let loaded = load_document_from_str(V2_JSON).expect("v2 JSON");
    assert!(matches!(loaded.document, ManifestDocument::Expanded(_)));
}

#[test]
fn detects_flat_author_toml_and_json() {
    let loaded = load_document_from_str(AUTHOR_TOML).expect("author TOML");
    assert!(matches!(loaded.document, ManifestDocument::Author(_)));
    let loaded = load_document_from_str(r#"{"name":"author","units":[]}"#).expect("author JSON");
    assert!(matches!(loaded.document, ManifestDocument::Author(_)));
}

#[test]
fn layered_manifest_still_requires_a_path() {
    let error = load_document_from_str("name = \"layered\"\nboard = \"board.toml\"\n")
        .expect_err("layered string must be rejected");
    assert!(error.to_string().contains("must be loaded from a path"));
}

#[test]
fn expanded_file_loads_from_toml_and_json() {
    let toml = write_temp("expanded", "toml", V2_TOML);
    let loaded = load_document_from_file(&toml).expect("v2 TOML file");
    assert!(matches!(loaded.document, ManifestDocument::Expanded(_)));
    std::fs::remove_file(toml).ok();

    let json = write_temp("expanded", "json", V2_JSON);
    let loaded = load_document_from_file(&json).expect("v2 JSON file");
    assert!(matches!(loaded.document, ManifestDocument::Expanded(_)));
    std::fs::remove_file(json).ok();
}

#[test]
fn old_author_loader_rejects_expanded_documents() {
    let error =
        rhetsim_manifest::loader::load_from_str(V2_TOML).expect_err("old loader must reject v2");
    assert!(error.to_string().contains("load_document_from_str"));
}

#[test]
fn expanded_manifest_mixing_top_level_units_is_rejected() {
    let text = r#"
schema_version = 2
name = "mixed"
[[domains]]
id = "root"
[[units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;
    let error = load_document_from_str(text).expect_err("mixed document");
    assert!(error.to_string().contains("top level"));
}

#[test]
fn unknown_expanded_keys_are_rejected() {
    let text = r#"
schema_version = 2
name = "bogus"
bogus = 1
[[domains]]
id = "root"
"#;
    let error = load_document_from_str(text).expect_err("unknown key");
    assert!(error.to_string().contains("unknown field") || error.to_string().contains("bogus"));
}

#[test]
fn expanded_roundtrip_preserves_domains() {
    let text = r#"
schema_version = 2
name = "roundtrip"
[[domains]]
id = "root"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"
"#;
    let loaded = load_document_from_str(text).expect("v2");
    let ManifestDocument::Expanded(expanded) = loaded.document else {
        panic!("expected expanded document");
    };
    let serialized = expanded.to_toml().expect("serialize");
    let reloaded = load_document_from_str(&serialized).expect("reload");
    let ManifestDocument::Expanded(reloaded) = reloaded.document else {
        panic!("expected expanded document");
    };
    assert_eq!(reloaded.domains.len(), 2);
    assert_eq!(reloaded.domains[1].id, "dpu0");
    assert_eq!(reloaded.domains[1].parent.as_deref(), Some("root"));
}
