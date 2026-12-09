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

fn child_units_smp(num_harts: u64, num_contexts: u64, cpu1_mem_base: u64) -> String {
    format!(
        r#"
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
num_harts = {num_harts}

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[domains.units.config]
base = 0x95000000
num_sources = 8
num_contexts = {num_contexts}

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

[[domains.units]]
id = "cpu1"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x{cpu1_mem_base:x}

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = ["cpu0", "cpu1"]
targets = [
  {{ unit = "dram0", base = 0x90000000, size = 1048576 }},
  {{ unit = "clint0", base = 0x94000000, size = 65536 }},
  {{ unit = "plic0", base = 0x95000000, size = 4194304 }},
  {{ unit = "uart0", base = 0x96000000, size = 4096 }},
]

[[domains.buses]]
kind = "irq"
id = "dpu-irq"
connections = [{{ from = "uart0", to = "plic0", irq = 1 }}]
"#
    )
}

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
fn active_child_accepts_kernel_and_initrd() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
kernel = "Image"
initrd = "initramfs.cpio"
append = "console=ttyS0"
firmware_addr = 0x90000000
kernel_addr = 0x90080000
dtb_addr = 0x900C0000
initrd_addr = 0x900E0000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(child.runnable, "{:?}", child.reason);
    assert!(child.dtb_generated);
    assert!(child.asset(BootAssetKind::Kernel).is_some());
    assert!(child.asset(BootAssetKind::Initrd).is_some());
    let dtb = child.asset(BootAssetKind::Dtb).expect("dtb placement");
    assert!(dtb.declared_path.is_none());
    assert_eq!(dtb.addr, Some(0x900C_0000));
}

#[test]
fn active_child_accepts_explicit_dtb() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
kernel = "Image"
dtb = "child.dtb"
firmware_addr = 0x90000000
kernel_addr = 0x90080000
dtb_addr = 0x900C0000
"#,
            CHILD_UNITS,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(child.runnable, "{:?}", child.reason);
    assert!(!child.dtb_generated);
    assert!(child.asset(BootAssetKind::Dtb).is_some());
}

#[test]
fn active_child_kernel_requires_firmware() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
kernel = "Image"
kernel_addr = 0x90080000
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
        .contains("firmware path"));
}

#[test]
fn active_child_initrd_requires_kernel() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
initrd = "initramfs.cpio"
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
        .contains("initrd requires a kernel"));
}

#[test]
fn active_child_asset_outside_dram_is_rejected() {
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
kernel = "Image"
firmware_addr = 0x90000000
kernel_addr = 0x91000000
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
        .contains("outside child DRAM"));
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

#[test]
fn active_child_accepts_multiple_cpus() {
    let units = child_units_smp(2, 4, 0x90000000);
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
kernel = "Image"
firmware_addr = 0x90000000
kernel_addr = 0x90080000
dtb_addr = 0x900C0000
"#,
            &units,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(child.runnable, "{:?}", child.reason);
    assert!(child.dtb_generated);
}

#[test]
fn active_child_rejects_too_few_clint_harts() {
    let units = child_units_smp(1, 4, 0x90000000);
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            &units,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(!child.runnable);
    assert!(child
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("CLINT num_harts 1 is smaller than the 2 CPU units"));
}

#[test]
fn active_child_rejects_too_few_plic_contexts() {
    let units = child_units_smp(2, 2, 0x90000000);
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            &units,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(!child.runnable);
    assert!(child
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("PLIC num_contexts 2 is smaller than 2 x 2 harts"));
}

#[test]
fn active_child_rejects_mixed_cpu_mem_bases() {
    let units = child_units_smp(2, 4, 0x91000000);
    let expanded = load(
        "",
        &active_child(
            r#"{ local = "deterministic" }"#,
            r#"
[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000
"#,
            &units,
        ),
    );
    let plan = plan_boot_assets(&expanded, Path::new(".")).expect("plan");
    let child = plan.domain(&DomainPath::new("dpu0")).expect("child");
    assert!(!child.runnable);
    assert!(child
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("mem_base 0x91000000 differs"));
}
