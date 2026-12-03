//! Layered SoC / Board / Machine composition tests.

use rhetsim_manifest::manifest::{BusDesc, Manifest};
use rhetsim_manifest::{load_from_file, load_from_file_with_report};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference(name: &str) -> PathBuf {
    repo_root().join("platforms/reference").join(name)
}

fn topology(name: &str) -> PathBuf {
    reference("topology").join(name).join("machine.toml")
}

fn unit_signature(unit: &rhetsim_manifest::UnitDesc) -> String {
    format!(
        "{}:{}:{:?}:{:?}:{}",
        unit.id, unit.kind, unit.backend, unit.timing, unit.config
    )
}

fn bus_signature(bus: &BusDesc) -> String {
    match bus {
        BusDesc::Mem {
            id,
            initiators,
            targets,
            ..
        } => {
            let mut initiators = initiators.clone();
            initiators.sort();
            let mut targets: Vec<String> = targets
                .iter()
                .map(|target| format!("{}@0x{:x}", target.unit, target.base))
                .collect();
            targets.sort();
            format!("mem:{id}:initiators={initiators:?}:targets={targets:?}")
        }
        other => format!("{other:?}"),
    }
}

fn unit_map(manifest: &Manifest) -> BTreeMap<String, String> {
    manifest
        .units
        .iter()
        .map(|unit| (unit.id.clone(), unit_signature(unit)))
        .collect()
}

fn bus_set(manifest: &Manifest) -> BTreeSet<String> {
    manifest.buses.iter().map(bus_signature).collect()
}

#[test]
fn all_reference_manifests_still_load() {
    let mut paths = manifest_files(&repo_root().join("platforms/reference"));
    paths.extend(manifest_files(&repo_root().join("tests/fixtures")));
    assert!(!paths.is_empty());
    for path in paths {
        load_from_file(&path).unwrap_or_else(|error| {
            panic!("{}: {error}", path.display());
        });
    }
}

#[test]
fn flat_profile_manifests_use_their_profile_dtb() {
    for class in ["embedded", "server"] {
        for entry in std::fs::read_dir(reference(class)).expect("reference dir") {
            let path = entry.expect("entry").path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if path.extension().and_then(|ext| ext.to_str()) != Some("toml")
                || !name.starts_with("riscv-virt")
            {
                continue;
            }
            let manifest =
                load_from_file(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let dtb = manifest
                .boot
                .dtb
                .unwrap_or_else(|| panic!("{}: no boot.dtb", path.display()));
            assert_eq!(
                Path::new(&dtb).file_stem(),
                path.file_stem(),
                "{} should boot its own DTB, not {dtb}",
                path.display()
            );
        }
    }
}

fn manifest_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(manifest_files(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
            // board.toml / soc.toml are layer fragments, not manifests;
            // machine.toml and the flat class manifests are loadable.
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if name != "board.toml" && name != "soc.toml" {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn layered_riscv_virt_matches_flat_fixture() {
    let flat = load_from_file(&reference("embedded/riscv-virt.toml")).expect("load flat");
    let layered = load_from_file(&topology("riscv-virt")).expect("load layered");

    assert_eq!(flat.name, layered.name);
    assert_eq!(unit_map(&flat), unit_map(&layered));
    assert_eq!(bus_set(&flat), bus_set(&layered));
    assert_eq!(
        Path::new(flat.boot.dtb.as_deref().unwrap()).file_name(),
        Path::new(layered.boot.dtb.as_deref().unwrap()).file_name()
    );
}

#[test]
fn layered_advanced_matches_flat_fixture() {
    let flat = load_from_file(&reference("server/riscv-virt-advanced.toml")).expect("load flat");
    let layered = load_from_file(&topology("riscv-virt-advanced")).expect("load layered");

    assert_eq!(flat.name, layered.name);
    assert_eq!(unit_map(&flat), unit_map(&layered));
    assert_eq!(bus_set(&flat), bus_set(&layered));
    assert_eq!(
        Path::new(flat.boot.dtb.as_deref().unwrap()).file_name(),
        Path::new(layered.boot.dtb.as_deref().unwrap()).file_name()
    );
}

#[test]
fn named_soc_compositions_load() {
    for (machine, profile) in [
        ("riscv-virt-advanced", "rhetsim-rv64-advanced"),
        ("k230", "thead-c908"),
        ("visionfive2", "sifive-u74"),
    ] {
        let (manifest, report) = load_from_file_with_report(&topology(machine))
            .unwrap_or_else(|e| panic!("{machine}: {e}"));
        assert!(report.is_ok(), "{machine}: {:?}", report.errors);

        let cpu_types: Vec<&str> = manifest
            .units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .filter_map(|unit| unit.config.get("cpu_type").and_then(|value| value.as_str()))
            .collect();
        assert_eq!(cpu_types, vec![profile, profile], "{machine}");

        let mem = manifest
            .buses
            .iter()
            .find_map(|bus| match bus {
                BusDesc::Mem {
                    initiators,
                    targets,
                    ..
                } => Some((initiators, targets)),
                _ => None,
            })
            .expect("mem bus");
        assert_eq!(mem.0.len(), 2, "{machine}");
        let target_units: BTreeSet<&str> =
            mem.1.iter().map(|target| target.unit.as_str()).collect();
        assert!(target_units.contains("dram0"), "{machine}");
        assert!(target_units.contains("uart0"), "{machine}");
    }
}

#[test]
fn layered_manifest_rejects_isa_mismatch() {
    let dir = temp_dir("isa-mismatch");
    let dtb = reference("embedded/riscv-virt.dtb");
    write_layer_fixture(
        &dir,
        // The DTB advertises rv64imac, so this declaration must fail.
        "rv64imafdc_zicsr_zifencei",
        "rhetsim-rv64imac",
        "rhetsim-rv64imac",
        &dtb,
    );

    let error = load_from_file(&dir.join("machine.toml")).expect_err("ISA mismatch");
    assert!(
        format!("{error}").contains("SoC ISA does not match the board DTB"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn layered_manifest_rejects_cpu_profile_mismatch() {
    let dir = temp_dir("profile-mismatch");
    let dtb = reference("embedded/riscv-virt.dtb");
    write_layer_fixture(&dir, "rv64imac", "sifive-u74", "rhetsim-rv64imac", &dtb);

    let error = load_from_file(&dir.join("machine.toml")).expect_err("profile mismatch");
    assert!(
        format!("{error}").contains("cpu_type 'rhetsim-rv64imac'"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn layered_manifest_rejects_duplicate_unit_across_layers() {
    let dir = temp_dir("duplicate-unit");
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("soc.toml"),
        r#"
        name = "dup-soc"
        [[units]]
        id = "dram0"
        kind = "rhetsim-mem-dram"
        "#,
    )
    .expect("soc");
    std::fs::write(
        dir.join("board.toml"),
        r#"
        name = "dup-board"
        [[units]]
        id = "dram0"
        kind = "rhetsim-mem-dram"
        "#,
    )
    .expect("board");
    std::fs::write(
        dir.join("machine.toml"),
        r#"
        name = "dup"
        soc = "soc.toml"
        board = "board.toml"
        "#,
    )
    .expect("machine");

    let error = load_from_file(&dir.join("machine.toml")).expect_err("duplicate");
    assert!(
        format!("{error}").contains("duplicate unit id 'dram0'"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rhetsim-topology-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_layer_fixture(dir: &Path, isa: &str, cpu_profile: &str, cpu_type: &str, dtb: &Path) {
    std::fs::write(
        dir.join("soc.toml"),
        format!(
            r#"
name = "test-soc"
isa = "{isa}"
cpu_profile = "{cpu_profile}"

[[units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
[units.config]
cpu_type = "{cpu_type}"
"#
        ),
    )
    .expect("soc");
    std::fs::write(
        dir.join("board.toml"),
        r#"
name = "test-board"
"#,
    )
    .expect("board");
    std::fs::write(
        dir.join("machine.toml"),
        format!(
            r#"
name = "test-machine"
soc = "soc.toml"
board = "board.toml"

[boot]
dtb = "{}"
"#,
            dtb.display()
        ),
    )
    .expect("machine");
}
