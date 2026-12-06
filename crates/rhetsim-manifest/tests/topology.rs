//! Layered SoC / Board / Machine composition tests.

use rhetsim_manifest::dtb::{Fdt, Node, Property};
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

fn machine(name: &str) -> PathBuf {
    let path = match name {
        "riscv-virt" => "embedded/riscv-virt/machine.toml",
        "k230" => "embedded/c908-full/machine.toml",
        "visionfive2" => "embedded/visionfive2/machine.toml",
        "riscv-virt-advanced" => "server/riscv-virt-advanced/machine.toml",
        "arm-riscv-gpgpu" => "hetero/arm-riscv-gpgpu/machine.toml",
        "canmv-k230" => "embedded/canmv-k230/machine.toml",
        other => panic!("unknown reference machine: {other}"),
    };
    reference(path)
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
fn all_reference_machines_still_load() {
    let mut paths = machine_files(&repo_root().join("platforms/reference"));
    paths.extend(flat_manifest_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"),
    ));
    assert!(!paths.is_empty());
    for path in paths {
        load_from_file(&path).unwrap_or_else(|error| {
            panic!("{}: {error}", path.display());
        });
    }
}

#[test]
fn machine_dtbs_exist_under_their_soc_directory() {
    for name in [
        "riscv-virt",
        "k230",
        "canmv-k230",
        "visionfive2",
        "riscv-virt-advanced",
        "arm-riscv-gpgpu",
    ] {
        let path = machine(name);
        let manifest =
            load_from_file(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let Some(dtb) = manifest.boot.dtb else {
            continue;
        };
        let dtb = path.parent().expect("machine dir").join(&dtb);
        assert!(
            dtb.is_file(),
            "{}: missing DTB {}",
            path.display(),
            dtb.display()
        );
        assert!(
            dtb.starts_with(reference(name_dir(name)).join("soc")),
            "{name}: DTB should live under soc/, got {}",
            dtb.display()
        );
    }
}

fn name_dir(name: &str) -> &'static str {
    match name {
        "riscv-virt" => "embedded/riscv-virt",
        "k230" => "embedded/c908-full",
        "canmv-k230" => "embedded/canmv-k230",
        "visionfive2" => "embedded/visionfive2",
        "riscv-virt-advanced" => "server/riscv-virt-advanced",
        "arm-riscv-gpgpu" => "hetero/arm-riscv-gpgpu",
        other => panic!("unknown reference machine: {other}"),
    }
}

fn machine_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(machine_files(&path));
        } else if path.file_name().and_then(|name| name.to_str()) == Some("machine.toml") {
            files.push(path);
        }
    }
    files
}

fn flat_manifest_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(flat_manifest_files(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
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
fn flattened_manifests_reload() {
    for name in [
        "riscv-virt",
        "k230",
        "canmv-k230",
        "visionfive2",
        "riscv-virt-advanced",
        "arm-riscv-gpgpu",
    ] {
        let manifest = load_from_file(&machine(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let text = rhetsim_manifest::loader::to_toml(&manifest)
            .unwrap_or_else(|e| panic!("{name}: flatten: {e}"));
        let reloaded = rhetsim_manifest::loader::from_toml(&text)
            .unwrap_or_else(|e| panic!("{name}: reload: {e}"));
        assert_eq!(manifest.name, reloaded.name, "{name}");
        assert_eq!(unit_map(&manifest), unit_map(&reloaded), "{name}");
        assert_eq!(bus_set(&manifest), bus_set(&reloaded), "{name}");
    }
}

#[test]
fn named_soc_compositions_load() {
    for (name, profiles, initiators) in [
        (
            "riscv-virt-advanced",
            ["rhetsim-rv64-advanced", "rhetsim-rv64-advanced"],
            2,
        ),
        ("k230", ["thead-c908-full", "thead-c908-full"], 2),
        ("canmv-k230", ["thead-c908-full", "thead-c908-v"], 6),
        ("visionfive2", ["sifive-u74", "sifive-u74"], 2),
    ] {
        let (manifest, report) =
            load_from_file_with_report(&machine(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(report.is_ok(), "{name}: {:?}", report.errors);

        let cpu_types: Vec<&str> = manifest
            .units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .filter_map(|unit| unit.config.get("cpu_type").and_then(|value| value.as_str()))
            .collect();
        assert_eq!(cpu_types, profiles, "{name}");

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
        assert_eq!(mem.0.len(), initiators, "{name}");
        let target_units: BTreeSet<&str> =
            mem.1.iter().map(|target| target.unit.as_str()).collect();
        assert!(target_units.contains("dram0"), "{name}");
        assert!(target_units.contains("uart0"), "{name}");
    }
}

#[test]
fn layered_manifest_rejects_isa_mismatch() {
    let dir = temp_dir("isa-mismatch");
    let dtb = reference("embedded/riscv-virt/soc/riscv-virt.dtb");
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
fn layered_manifest_accepts_per_cpu_profiles() {
    let dir = temp_dir("hetero-profiles");
    let dtb = write_mixed_dtb(&dir, "hetero.dtb", &["rv64imac", "rv64imafdcv"]);
    write_hetero_layer_fixture(
        &dir,
        "rv64imac",
        "thead-c908-full",
        &["thead-c908-full", "thead-c908-v"],
        &dtb,
    );

    let (manifest, report) = load_from_file_with_report(&dir.join("machine.toml"))
        .unwrap_or_else(|error| panic!("heterogeneous profiles: {error}"));
    assert!(report.is_ok(), "{:?}", report.errors);
    let cpu_types: Vec<&str> = manifest
        .units
        .iter()
        .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
        .filter_map(|unit| unit.config.get("cpu_type").and_then(|value| value.as_str()))
        .collect();
    assert_eq!(cpu_types, vec!["thead-c908-full", "thead-c908-v"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn layered_manifest_rejects_dtb_over_claim() {
    let dir = temp_dir("profile-over-claim");
    let dtb = write_mixed_dtb(&dir, "over-claim.dtb", &["rv64imac", "rv64imafdcv"]);
    write_hetero_layer_fixture(
        &dir,
        "rv64imac",
        "thead-c908-full",
        &["thead-c908-full", "thead-c908-full"],
        &dtb,
    );

    let error = load_from_file(&dir.join("machine.toml")).expect_err("over-claim");
    let text = format!("{error}");
    assert!(
        text.contains("advertises extensions the profile does not declare"),
        "{text}"
    );
    assert!(text.contains("v"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn layered_manifest_rejects_unknown_cpu_profile() {
    let dir = temp_dir("unknown-profile");
    let dtb = write_mixed_dtb(&dir, "unknown.dtb", &["rv64imac"]);
    write_hetero_layer_fixture(&dir, "rv64imac", "rhetsim-rv64imac", &["not-a-cpu"], &dtb);

    let error = load_from_file(&dir.join("machine.toml")).expect_err("unknown profile");
    assert!(
        format!("{error}").contains("unknown RISC-V CPU type"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn layered_manifest_warns_when_dtb_has_fewer_harts() {
    let dir = temp_dir("fewer-harts");
    let dtb = write_mixed_dtb(&dir, "one-hart.dtb", &["rv64imac"]);
    write_hetero_layer_fixture(
        &dir,
        "rv64imac",
        "thead-c908-full",
        &["thead-c908-full", "thead-c908-v"],
        &dtb,
    );

    let (_, report) = load_from_file_with_report(&dir.join("machine.toml"))
        .unwrap_or_else(|error| panic!("fewer harts: {error}"));
    assert!(report.is_ok(), "{:?}", report.errors);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("has no board DTB node")),
        "{:?}",
        report.warnings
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

fn write_hetero_layer_fixture(
    dir: &Path,
    isa: &str,
    cpu_profile: &str,
    cpu_types: &[&str],
    dtb: &Path,
) {
    let mut units = String::new();
    for (index, cpu_type) in cpu_types.iter().enumerate() {
        units.push_str(&format!(
            r#"
[[units]]
id = "cpu{index}"
kind = "rhetsim-cpu-riscv"
[units.config]
cpu_type = "{cpu_type}"
"#
        ));
    }
    std::fs::write(
        dir.join("soc.toml"),
        format!(
            r#"
name = "test-soc"
isa = "{isa}"
cpu_profile = "{cpu_profile}"
{units}"#
        ),
    )
    .expect("soc");
    std::fs::write(dir.join("board.toml"), "name = \"test-board\"\n").expect("board");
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

fn write_mixed_dtb(dir: &Path, name: &str, isas: &[&str]) -> PathBuf {
    let mut root = Node::new("");
    let mut cpus = Node::new("cpus");
    for (index, isa) in isas.iter().enumerate() {
        let mut cpu = Node::new(format!("cpu@{index}"));
        cpu.set_property(Property::string("device_type", "cpu"));
        cpu.set_property(Property::cells("reg", &[index as u32]));
        cpu.set_property(Property::string("riscv,isa", isa));
        cpus.add_child(cpu);
    }
    root.add_child(cpus);
    let bytes = Fdt { root }.to_bytes().expect("serialize dtb");
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write dtb");
    path
}
