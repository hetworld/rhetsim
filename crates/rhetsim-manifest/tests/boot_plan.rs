//! F1.9.1b — pure boot asset planning and active-child policy.

use rhetsim_component::registry::DomainPath;
use rhetsim_manifest::loader::load_document_from_str;
use rhetsim_manifest::{
    plan_boot_assets, BootAssetKind, BootDescSource, BootDomainRole, ManifestDocument,
};
use std::path::Path;

const ROOT_UNITS: &str = r#"
[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"

[[domains.units]]
id = "rv-core0"
kind = "rhetsim-cpu-riscv"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []
"#;

const CHILD_UNITS: &str = r#"
[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[domains.units.config]
base = 0x90000000
size_mb = 1

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"
[domains.units.config]
base = 0x94000000
num_harts = 1

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[domains.units.config]
base = 0x95000000
num_sources = 8
num_contexts = 2

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
[domains.units.config]
base = 0x96000000

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x90000000

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = ["cpu0"]
targets = [
  { unit = "dram0", base = 0x90000000, size = 1048576 },
  { unit = "clint0", base = 0x94000000, size = 65536 },
  { unit = "plic0", base = 0x95000000, size = 4194304 },
  { unit = "uart0", base = 0x96000000, size = 4096 },
]

[[domains.buses]]
kind = "irq"
id = "dpu-irq"
connections = [{ from = "uart0", to = "plic0", irq = 1 }]
"#;

fn parse(text: &str) -> rhetsim_manifest::ExpandedManifest {
    let loaded = load_document_from_str(text).expect("parse manifest");
    match loaded.document {
        ManifestDocument::Expanded(expanded) => expanded,
        ManifestDocument::Author(_) => panic!("expected expanded manifest"),
    }
}

fn load(prefix: &str, child: &str) -> rhetsim_manifest::ExpandedManifest {
    parse(&format!(
        r#"
schema_version = 2
name = "boot-plan"
{prefix}
[[domains]]
id = "root"
{ROOT_UNITS}
{child}
"#
    ))
}

fn active_child(execution: &str, boot: &str, units: &str) -> String {
    format!(
        r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = {execution}

{boot}
{units}
"#
    )
}

#[test]
fn root_assets_resolve_paths_and_default_addresses() {
    let expanded = load(
        r#"
[boot]
firmware = "fw.bin"
kernel = "Image"
dtb = "board.dtb"
initrd = "initramfs.cpio"
"#,
        "",
    );
    let plan = plan_boot_assets(&expanded, Path::new("/manifests")).expect("plan");
    let root = plan.domain(&DomainPath::root()).expect("root boot plan");
    assert_eq!(root.role, BootDomainRole::Root);
    assert_eq!(root.boot_source, Some(BootDescSource::TopLevel));
    assert!(root.runnable);
    assert_eq!(
        root.asset(BootAssetKind::Firmware)
            .and_then(|asset| asset.addr),
        Some(0x8000_0000)
    );
    assert_eq!(
        root.asset(BootAssetKind::Kernel)
            .and_then(|asset| asset.addr),
        Some(0x8020_0000)
    );
    assert_eq!(
        root.asset(BootAssetKind::Dtb).and_then(|asset| asset.addr),
        Some(0x8200_0000)
    );
    assert_eq!(
        root.asset(BootAssetKind::Initrd)
            .and_then(|asset| asset.addr),
        Some(0x8300_0000)
    );
    assert_eq!(
        root.asset(BootAssetKind::Firmware)
            .and_then(|asset| asset.resolved_path.as_deref()),
        Some(Path::new("/manifests/fw.bin"))
    );
}

#[test]
fn root_domain_boot_reports_domain_source() {
    let expanded = parse(&format!(
        r#"
schema_version = 2
name = "boot-plan"
[[domains]]
id = "root"

[domains.boot]
firmware = "root.fw"
{ROOT_UNITS}
"#
    ));
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let root = plan.domain(&DomainPath::root()).expect("root plan");
    assert_eq!(root.boot_source, Some(BootDescSource::Domain));
    assert!(root.runnable);
}

#[test]
fn complete_active_child_is_runnable() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child plan");
    assert_eq!(child.role, BootDomainRole::ActiveChild);
    assert!(child.runnable, "{:?}", child.reason);
    assert_eq!(
        child
            .asset(BootAssetKind::Firmware)
            .and_then(|asset| asset.addr),
        Some(0x9000_0000)
    );
}

#[test]
fn active_child_requires_local_scope() {
    let expanded = load(
        "",
        &active_child(
            r#""inherit""#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(!child.runnable);
    assert!(child
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("local execution scope"));
}

#[test]
fn active_child_supports_firmware_only() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
kernel = "Image"
firmware_addr = 0x90000000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(!child.runnable);
    assert!(child
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("firmware only"));
}

#[test]
fn passive_child_boot_assets_warn_and_are_not_runnable() {
    let expanded = load(
        "",
        &active_child(
            r#""passive""#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert_eq!(child.role, BootDomainRole::PassiveChild);
    assert!(!child.runnable);
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("Passive but declares boot assets")));
}

#[test]
fn address_only_hints_have_no_resolved_path() {
    let expanded = load(
        r#"
[boot]
firmware_addr = 0x80000000
"#,
        "",
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let root = plan.domain(&DomainPath::root()).expect("root");
    assert!(!root.runnable);
    let firmware = root.asset(BootAssetKind::Firmware).expect("hint");
    assert!(firmware.declared_path.is_none());
    assert!(firmware.resolved_path.is_none());
    assert_eq!(firmware.addr, Some(0x8000_0000));
}
