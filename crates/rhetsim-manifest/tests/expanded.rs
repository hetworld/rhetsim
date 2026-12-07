//! Expanded manifest v2 tests: root wrapping, count/ref rewrite, rejection.

use rhetsim_manifest::manifest::{BusDesc, CountSpec, UnitDesc};
use rhetsim_manifest::{load_from_file, load_from_str, ExpandedManifest, Expander};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn machine_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in
        std::fs::read_dir(dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
    {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(machine_files(&path));
        } else if path.file_name().and_then(|name| name.to_str()) == Some("machine.toml") {
            files.push(path);
        }
    }
    files
}

#[test]
fn root_domain_wraps_flat_manifest() {
    let manifest = load_from_str(
        r#"
name = "flat"
[[units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#,
    )
    .expect("manifest");
    let expanded = Expander::new().expand(&manifest).expect("expand");
    assert_eq!(expanded.schema_version, 2);
    assert_eq!(expanded.domains.len(), 1);
    let root = &expanded.domains[0];
    assert_eq!(root.id, "root");
    assert!(root.parent.is_none());
    assert_eq!(root.units.len(), 1);
    assert_eq!(root.units[0].id, "uart0");
    assert_eq!(root.units[0].kind, "rhetsim-io-uart");
}

#[test]
fn count_expands_ids_and_list_references() {
    let manifest = load_from_str(
        r#"
name = "count"
[[units]]
id = "dev"
kind = "rhetsim-io-uart"
count = 2
[[units]]
id = "cpu"
kind = "rhetsim-cpu-mock"
[[buses]]
kind = "data"
id = "data0"
producers = ["dev"]
consumers = ["cpu"]
"#,
    )
    .expect("manifest");
    let expanded = Expander::new().expand(&manifest).expect("expand");
    let root = &expanded.domains[0];
    let ids: Vec<&str> = root.units.iter().map(|unit| unit.id.as_str()).collect();
    assert_eq!(ids, vec!["dev[0]", "dev[1]", "cpu"]);
    match &root.buses[0] {
        BusDesc::Data {
            producers,
            consumers,
            ..
        } => {
            assert_eq!(producers, &vec!["dev[0]".to_string(), "dev[1]".to_string()]);
            assert_eq!(consumers, &vec!["cpu".to_string()]);
        }
        other => panic!("unexpected bus: {other:?}"),
    }
}

#[test]
fn ambiguous_singular_reference_is_rejected() {
    let manifest = load_from_str(
        r#"
name = "ambiguous"
[[units]]
id = "dev"
kind = "rhetsim-io-uart"
count = 2
[[units]]
id = "plic"
kind = "rhetsim-intc-plic"
[[buses]]
kind = "irq"
id = "irq0"
connections = [{ from = "dev", to = "plic", irq = 1 }]
"#,
    )
    .expect("manifest");
    let error = Expander::new()
        .expand(&manifest)
        .expect_err("ambiguous singular reference accepted");
    assert!(error.to_string().contains("ambiguous"), "{error}");
}

#[test]
fn templates_and_sub_units_are_rejected() {
    let mut manifest = load_from_str(
        r#"
name = "unsupported"
[[units]]
id = "u"
kind = "rhetsim-io-uart"
"#,
    )
    .expect("manifest");
    manifest.templates.push(manifest.units[0].clone());
    assert!(Expander::new().expand(&manifest).is_err());

    let mut manifest = load_from_str(
        r#"
name = "unsupported"
[[units]]
id = "u"
kind = "rhetsim-io-uart"
"#,
    )
    .expect("manifest");
    let child = UnitDesc {
        id: "child".to_string(),
        kind: "rhetsim-io-uart".to_string(),
        template: None,
        backend: Default::default(),
        timing: Default::default(),
        fidelity: None,
        config: serde_json::Value::Null,
        sub_units: Vec::new(),
        count: None,
        execution: None,
        depends_on: Vec::new(),
    };
    manifest.units[0].sub_units.push(child);
    assert!(Expander::new().expand(&manifest).is_err());
}

#[test]
fn expanded_manifest_roundtrips_toml() {
    let manifest = load_from_str(
        r#"
name = "roundtrip"
[[units]]
id = "dev"
kind = "rhetsim-io-uart"
count = 2
"#,
    )
    .expect("manifest");
    let expanded = Expander::new().expand(&manifest).expect("expand");
    let text = expanded.to_toml().expect("to toml");
    let parsed: ExpandedManifest = toml::from_str(&text).expect("from toml");
    assert_eq!(parsed.schema_version, 2);
    assert_eq!(parsed.domains[0].units.len(), 2);
    assert_eq!(parsed.domains[0].units[1].id, "dev[1]");
}

#[test]
fn all_reference_machines_expand() {
    let paths = machine_files(&repo_root().join("platforms/reference"));
    assert!(!paths.is_empty());
    for path in paths {
        let manifest =
            load_from_file(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let expanded = Expander::new()
            .expand(&manifest)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(expanded.schema_version, 2, "{}", path.display());
        assert_eq!(expanded.domains.len(), 1, "{}", path.display());
        assert_eq!(expanded.domains[0].id, "root", "{}", path.display());
        assert_eq!(
            expanded.domains[0].units.len(),
            manifest.units.len(),
            "{}",
            path.display()
        );
    }
}

#[test]
fn count_fixed_zero_produces_no_units() {
    let manifest = load_from_str(
        r#"
name = "empty"
[[units]]
id = "dev"
kind = "rhetsim-io-uart"
count = 0
"#,
    )
    .expect("manifest");
    let expanded = Expander::new().expand(&manifest).expect("expand");
    assert!(expanded.domains[0].units.is_empty());
}

#[test]
fn range_count_expands_from_offset() {
    let mut manifest = load_from_str(
        r#"
name = "range"
[[units]]
id = "dev"
kind = "rhetsim-io-uart"
"#,
    )
    .expect("manifest");
    manifest.units[0].count = Some(CountSpec::Range { from: 2, to: 4 });
    let expanded = Expander::new().expand(&manifest).expect("expand");
    let ids: Vec<&str> = expanded.domains[0]
        .units
        .iter()
        .map(|unit| unit.id.as_str())
        .collect();
    assert_eq!(ids, vec!["dev[2]", "dev[3]", "dev[4]"]);
}
