//! F1.1 — CLI domain document handling.

#[path = "../support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rhetsim-cli-domains-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn fixture(name: &str, contents: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = temp_dir().join(format!("{name}-{id}.toml"));
    std::fs::write(&path, contents).expect("write fixture");
    path
}

fn run(args: &[&str]) -> Output {
    Command::new(support::cli_bin())
        .args(args)
        .output()
        .expect("run rhetsim-cli")
}

const TWO_DOMAINS: &str = r#"
schema_version = 2
name = "two-domains"

[[domains]]
id = "root"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "host_driven" }

[[domains]]
id = "dpu1"
parent = "root"
execution = "passive"
"#;

const UNORDERED: &str = r#"
schema_version = 2
name = "unordered"

[[domains]]
id = "dpu0"
parent = "root"

[[domains]]
id = "root"
"#;

const SINGLE_ROOT: &str = r#"
schema_version = 2
name = "single-root"

[[domains]]
id = "root"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;

const MULTI_BOOT: &str = r#"
schema_version = 2
name = "multi-boot"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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

[[domains]]
id = "dpu0"
parent = "root"
"#;

const PASSIVE_CHILD_BOOT: &str = r#"
schema_version = 2
name = "passive-child-boot"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#;

const PASSIVE_EXEC_CHILD_BOOT: &str = r#"
schema_version = 2
name = "passive-exec-child-boot"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
"#;

const ACTIVE_CHILD_BOOT: &str = r#"
schema_version = 2
name = "active-child-boot"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "child.bin"
firmware_addr = 0x90000000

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

const DC1_TOPOLOGY: &str = r#"
schema_version = 2
name = "dc1"

[[domains]]
id = "root"
execution = { local = "host_driven" }

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
[domains.units.config]
firmware = "/img/OVMF.fd"

[[domains]]
id = "dpu"
parent = "root"
execution = { local = "free_running" }

[[domains.units]]
id = "soc0"
kind = "rhetsim-accel-dpu"
[domains.units.config]
inner_os = "../inner-os/m5d"
inner_uart_log = "logs/inner-uart.log"
virtio_inner = true

[[boundaries]]
id = "dpu-pf"
kind = "pcie_function"
owner = "composite"

[[boundaries.sides]]
domain = "root"
view = "cpu0"

[[boundaries.sides]]
domain = "dpu"
view = "soc0"
"#;

const BOUNDARY_DOMAINS: &str = r#"
schema_version = 2
name = "boundary-domains"

[[domains]]
id = "root"

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "plic1"
kind = "rhetsim-intc-plic"

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = []
targets = []

[[boundaries]]
id = "mbox0"
kind = "channel"

[[boundaries.sides]]
domain = "root"
window_base = 0x10000000
irq = 1
irq_sink = "plic0"

[[boundaries.sides]]
domain = "dpu0"
window_base = 0x0
irq = 2
irq_sink = "plic1"
"#;

const BOUNDARY_BOOT: &str = r#"
schema_version = 2
name = "boundary-boot"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"
always_on = true

[[domains.units]]
id = "plic1"
kind = "rhetsim-intc-plic"

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = []
targets = []

[[boundaries]]
id = "mbox0"
kind = "channel"

[[boundaries.sides]]
domain = "root"
window_base = 0x10000000
irq = 1
irq_sink = "plic0"

[[boundaries.sides]]
domain = "dpu0"
window_base = 0x0
irq = 2
irq_sink = "plic1"

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["on", "reset"]
"#;

const POWER_DOMAINS: &str = r#"
schema_version = 2
name = "power-domains"

[[domains]]
id = "root"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }
always_on = true

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = []
targets = []

[[boundaries]]
id = "mbox0"
kind = "channel"

[[boundaries.sides]]
domain = "root"
window_base = 0x10000000

[[boundaries.sides]]
domain = "dpu0"
window_base = 0x0

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["on", "reset"]
"#;

#[test]
fn list_domains_prints_v2_tree() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--list-domains"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Domains (3) for 'two-domains'"), "{stdout}");
    assert!(stdout.contains("root  parent=-"), "{stdout}");
    assert!(stdout.contains("boot=root"), "{stdout}");
    assert!(
        stdout.contains("dpu0  parent=root  execution=local(host_driven)"),
        "{stdout}"
    );
    assert!(stdout.contains("boot=active"), "{stdout}");
    assert!(
        stdout.contains("dpu1  parent=root  execution=passive"),
        "{stdout}"
    );
    assert!(stdout.contains("boot=passive"), "{stdout}");
}

#[test]
fn list_domains_reports_dc1_host_and_device() {
    let path = fixture("dc1", DC1_TOPOLOGY);
    let output = run(&[path.to_str().expect("path"), "--list-domains"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Domains (2) for 'dc1'"), "{stdout}");
    assert!(stdout.contains("root  parent=-"), "{stdout}");
    assert!(stdout.contains("execution=local(host_driven)"), "{stdout}");
    assert!(
        stdout.contains("dpu  parent=root  execution=local(free_running)"),
        "{stdout}"
    );
}

#[test]
fn list_boundaries_reports_pcie_function() {
    let path = fixture("dc1", DC1_TOPOLOGY);
    let output = run(&[path.to_str().expect("path"), "--list-boundaries"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("dpu-pf  kind=pcie_function  owner=composite"),
        "{stdout}"
    );
    assert!(
        stdout.contains("side a  domain=root  view=cpu0"),
        "{stdout}"
    );
    assert!(stdout.contains("side b  domain=dpu  view=soc0"), "{stdout}");
}

#[test]
fn list_domains_expands_author_machine() {
    let machine = repo_root().join("platforms/reference/embedded/riscv-virt/machine.toml");
    let output = run(&[machine.to_str().expect("machine"), "--list-domains"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Domains (1) for 'riscv-virt'"), "{stdout}");
    assert!(stdout.contains("root  parent=-"), "{stdout}");
    assert!(stdout.contains("boot=root"), "{stdout}");
}

#[test]
fn print_boot_plan_reports_root_and_active_child() {
    let path = fixture("active-child-boot", ACTIVE_CHILD_BOOT);
    let output = run(&[path.to_str().expect("path"), "--print-boot-plan"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Boot asset plan for 'active-child-boot'"),
        "{stdout}"
    );
    assert!(stdout.contains("root  role=root"), "{stdout}");
    assert!(
        stdout.contains(
            "dpu0  role=active  execution=local(deterministic)  boot=domain  runnable=yes"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("manifest=\"child.bin\""), "{stdout}");
    assert!(stdout.contains("addr=0x90000000"), "{stdout}");
}

fn two_hart_child_manifest() -> String {
    ACTIVE_CHILD_BOOT
        .replace("num_harts = 1", "num_harts = 2")
        .replace("num_contexts = 2", "num_contexts = 4")
        .replace(
            "initiators = [\"cpu0\"]",
            "initiators = [\"cpu0\", \"cpu1\"]",
        )
        .replace(
            "[[domains.buses]]\nkind = \"mem\"",
            "[[domains.units]]\nid = \"cpu1\"\nkind = \"rhetsim-cpu-riscv\"\n\
             [domains.units.config]\nmem_base = 0x90000000\n\n\
             [[domains.buses]]\nkind = \"mem\"",
        )
}

#[test]
fn print_boot_plan_reports_two_hart_active_child() {
    let manifest = two_hart_child_manifest();
    let path = fixture("active-child-boot-smp", &manifest);
    let output = run(&[path.to_str().expect("path"), "--print-boot-plan"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains(
            "dpu0  role=active  execution=local(deterministic)  boot=domain  runnable=yes"
        ),
        "{stdout}"
    );
}

#[test]
fn print_boot_plan_marks_undersized_clint_not_runnable() {
    let manifest = two_hart_child_manifest().replace("num_harts = 2", "num_harts = 1");
    let path = fixture("active-child-boot-smp-clint", &manifest);
    let output = run(&[path.to_str().expect("path"), "--print-boot-plan"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("runnable=no"), "{stdout}");
    assert!(
        stdout.contains("CLINT num_harts 1 is smaller than the 2 CPU units"),
        "{stdout}"
    );
}

#[test]
fn print_boot_plan_rejects_conflicting_flags() {
    let path = fixture("active-child-boot", ACTIVE_CHILD_BOOT);
    let output = run(&[
        path.to_str().expect("path"),
        "--print-boot-plan",
        "--list-domains",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot be combined"), "{stderr}");
}

#[test]
fn active_child_boot_reaches_asset_loading() {
    let path = fixture("active-child-boot", ACTIVE_CHILD_BOOT);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(!stderr.contains("not implemented until F1.9.2"), "{stderr}");
    assert!(stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn print_expanded_canonicalizes_v2_order() {
    let path = fixture("unordered", UNORDERED);
    let output = run(&[path.to_str().expect("path"), "--print-expanded"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let root = stdout.find("id = \"root\"").expect("root domain");
    let child = stdout.find("id = \"dpu0\"").expect("child domain");
    assert!(root < child, "root must print before child:\n{stdout}");
}

#[test]
fn flatten_rejects_multi_domain_v2() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--flatten"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("single-domain"), "{stderr}");
}

#[test]
fn flatten_single_domain_v2() {
    let path = fixture("single-root", SINGLE_ROOT);
    let output = run(&[path.to_str().expect("path"), "--flatten"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("name = \"single-root\""), "{stdout}");
    assert!(!stdout.contains("[[domains]]"), "{stdout}");
}

#[test]
fn active_child_without_boot_reports_policy_before_assets() {
    let path = fixture("multi-boot", MULTI_BOOT);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("child domain 'dpu0'")
            && stderr.contains("requires a local execution scope"),
        "{stderr}"
    );
    assert!(!stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn passive_child_boot_reaches_asset_loading() {
    let path = fixture("passive-child-boot", PASSIVE_CHILD_BOOT);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(!stderr.contains("not Passive"), "{stderr}");
    assert!(
        !stderr.contains("Passive but contains executable unit"),
        "{stderr}"
    );
    assert!(stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn passive_child_with_executable_unit_fails_before_assets() {
    let path = fixture("passive-exec-child-boot", PASSIVE_EXEC_CHILD_BOOT);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("is Passive but contains executable unit"),
        "{stderr}"
    );
    assert!(!stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn list_domains_rejects_conflicting_output_flags() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[
        path.to_str().expect("path"),
        "--list-domains",
        "--print-expanded",
    ]);
    assert_eq!(output.status.code(), Some(2));
}

const BOOT_NO_UNITS: &str = r#"
schema_version = 2
name = "boot-no-units"

[boot]
firmware = "missing.bin"

[[domains]]
id = "root"
"#;

const BOOT_MISSING_ASSETS: &str = r#"
schema_version = 2
name = "boot-missing-assets"

[boot]
firmware = "missing.bin"
kernel = "missing.bin"
dtb = "missing.bin"

[[domains]]
id = "root"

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
"#;

#[test]
fn single_domain_boot_preflights_required_units_before_assets() {
    let path = fixture("boot-no-units", BOOT_NO_UNITS);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("boot requires a rhetsim-mem-dram unit"),
        "{stderr}"
    );
    assert!(!stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn single_domain_boot_reaches_asset_loading_after_preflight() {
    let path = fixture("boot-missing-assets", BOOT_MISSING_ASSETS);
    let output = run(&[path.to_str().expect("path"), "--batch"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        !stderr.contains("boot requires a rhetsim-mem-dram unit"),
        "{stderr}"
    );
    assert!(stderr.contains("Failed to read firmware"), "{stderr}");
}

#[test]
fn list_domains_prints_scope_binding() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--list-domains"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("scope=0 deterministic"), "{stdout}");
    assert!(stdout.contains("scope=1 host_driven"), "{stdout}");
    assert!(stdout.contains("scope=-"), "{stdout}");
}

#[test]
fn list_scopes_prints_domain_scopes() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--list-scopes"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Execution scopes (2) for 'two-domains'"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "[0] mode=deterministic origin=domain:root state=created domains=root units=1 buses=0"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "[1] mode=host_driven origin=domain:dpu0 state=created domains=dpu0 units=0 buses=0"
        ),
        "{stdout}"
    );
}

const COMPONENT_SCOPE: &str = r#"
schema_version = 2
name = "component-scope"

[[domains]]
id = "root"

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-mock"
execution = { local = "deterministic" }
"#;

#[test]
fn list_scopes_prints_component_scope() {
    let path = fixture("component-scope", COMPONENT_SCOPE);
    let output = run(&[path.to_str().expect("path"), "--list-scopes"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Execution scopes (2) for 'component-scope'"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "[1] mode=deterministic origin=component:cpu0 state=created domains=- units=1 buses=0"
        ),
        "{stdout}"
    );
}

#[test]
fn list_scopes_rejects_conflicting_flags() {
    let path = fixture("two-domains", TWO_DOMAINS);
    let output = run(&[
        path.to_str().expect("path"),
        "--list-scopes",
        "--list-domains",
    ]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn list_boundaries_prints_declared_boundary() {
    let path = fixture("boundary-domains", BOUNDARY_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--list-boundaries"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Boundaries (1) for 'boundary-domains'"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "mbox0  kind=channel  owner=platform  sync=synchronous  state=declared  caps=address_window,irq_route,shared_state,sync,power_control"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "side a  domain=root  view=mbox0  bus=sys-bus  window=0x10000000+0x1000  irq=1->plic0"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "side b  domain=dpu0  view=mbox0  bus=dpu-bus  window=0x0+0x1000  irq=2->plic1"
        ),
        "{stdout}"
    );
}

#[test]
fn print_expanded_includes_boundaries() {
    let path = fixture("boundary-domains", BOUNDARY_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--print-expanded"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("[[boundaries]]"), "{stdout}");
    assert!(stdout.contains("kind = \"channel\""), "{stdout}");
    assert!(stdout.contains("[[boundaries.sides]]"), "{stdout}");
    assert!(stdout.contains("irq_sink = \"plic0\""), "{stdout}");
}

#[test]
fn list_boundaries_rejects_conflicting_flags() {
    let path = fixture("boundary-domains", BOUNDARY_DOMAINS);
    let output = run(&[
        path.to_str().expect("path"),
        "--list-boundaries",
        "--list-scopes",
    ]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn boot_wires_boundaries_before_assets() {
    let path = fixture("boundary-boot", BOUNDARY_BOOT);
    let output = run(&[path.to_str().expect("path")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("boundaries: 1 (1 root side views)"),
        "{stderr}"
    );
    assert!(stderr.contains("Power: 1 grants, 1 always_on"), "{stderr}");
    assert!(stderr.contains("Failed to read firmware"), "{stderr}");
    assert!(
        !stderr.contains("boundaries require the generic platform path"),
        "{stderr}"
    );
}

#[test]
fn list_power_prints_domains_and_grants() {
    let path = fixture("power-domains", POWER_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--list-power"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Power domains (2) for 'power-domains'"),
        "{stdout}"
    );
    assert!(
        stdout.contains("root  always_on=false  scope=0  initial=on"),
        "{stdout}"
    );
    assert!(
        stdout.contains("dpu0  always_on=true  scope=1  initial=on"),
        "{stdout}"
    );
    assert!(stdout.contains("Power grants (1):"), "{stdout}");
    assert!(
        stdout.contains("mbox0 side a -> dpu0  actions=on,reset"),
        "{stdout}"
    );
}

#[test]
fn print_expanded_includes_power_grants() {
    let path = fixture("power-domains", POWER_DOMAINS);
    let output = run(&[path.to_str().expect("path"), "--print-expanded"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("always_on = true"), "{stdout}");
    assert!(stdout.contains("[[power_grants]]"), "{stdout}");
    assert!(stdout.contains("side = \"a\""), "{stdout}");
    assert!(stdout.contains("actions = [\"on\", \"reset\"]"), "{stdout}");
}

#[test]
fn list_power_rejects_conflicting_flags() {
    let path = fixture("power-domains", POWER_DOMAINS);
    let output = run(&[
        path.to_str().expect("path"),
        "--list-power",
        "--list-scopes",
    ]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn list_units_json_reports_descriptors_and_schema() {
    let output = run(&["--list-units", "--json", "--schema"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let text = String::from_utf8_lossy(&output.stdout);
    let descriptors: serde_json::Value = serde_json::from_str(&text).expect("json descriptors");
    let descriptors = descriptors.as_array().expect("descriptor array");
    let uart = descriptors
        .iter()
        .find(|descriptor| descriptor["kind"] == "rhetsim-io-uart")
        .expect("UART descriptor");
    assert_eq!(uart["source"], "builtin");
    assert_eq!(uart["category"], "io");
    assert!(uart["schema"]["properties"]["reg_shift"].is_object());
    let plic = descriptors
        .iter()
        .find(|descriptor| descriptor["kind"] == "rhetsim-intc-plic")
        .expect("PLIC descriptor");
    assert_eq!(plic["source"], "builtin");
    assert!(plic["registers"]["arrays"].is_array());
    assert!(descriptors.iter().any(|descriptor| {
        descriptor["kind"] == "rhetsim-intc-clint" && descriptor["source"] == "legacy"
    }));
    let kpu = descriptors
        .iter()
        .find(|descriptor| descriptor["kind"] == "rhetsim-accel-kpu")
        .expect("KPU descriptor");
    let models = kpu["models"].as_array().expect("KPU models");
    assert_eq!(models.len(), 4);
    let loose = models
        .iter()
        .find(|model| model["fidelity"] == "loose")
        .expect("loose KPU model");
    assert_eq!(loose["guarantees"]["deferred_completion"], true);
    assert!(loose["metrics"]
        .as_array()
        .expect("KPU metrics")
        .iter()
        .any(|metric| metric["name"] == "kpu_steps" && metric["invariant"] == true));
}

#[test]
fn legacy_kpu_model_normalizes_to_fidelity_and_warns() {
    let path = fixture(
        "legacy-kpu-model",
        r#"
name = "legacy-kpu"
[[units]]
id = "kpu0"
kind = "rhetsim-accel-kpu"
[units.config]
model = "performance"
"#,
    );
    let output = run(&[path.to_str().expect("path"), "--print-expanded"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("fidelity = \"balanced\""),
        "expanded manifest should carry the derived fidelity:\n{stdout}"
    );
    assert!(
        stderr.contains("deprecated") && stderr.contains("fidelity"),
        "expected a deprecation warning, got:\n{stderr}"
    );
}

#[test]
fn fidelity_for_overrides_a_unit_kind() {
    let path = fixture(
        "fidelity-for",
        r#"
name = "fidelity-for"
[[units]]
id = "kpu0"
kind = "rhetsim-accel-kpu"
fidelity = "functional"
[[units]]
id = "ai2d0"
kind = "rhetsim-accel-ai2d"
fidelity = "functional"
"#,
    );
    let output = run(&[
        path.to_str().expect("path"),
        "--print-expanded",
        "--fidelity-for",
        "rhetsim-accel-kpu=approximate",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("fidelity = \"approximate\""),
        "KPU should take the per-kind override:\n{stdout}"
    );
    assert!(
        stdout.contains("fidelity = \"functional\""),
        "AI2D should keep its manifest fidelity:\n{stdout}"
    );
}

#[test]
fn print_models_reports_families_guarantees_and_metrics() {
    let output = run(&["--print-models", "--json"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let text = String::from_utf8_lossy(&output.stdout);
    let families: serde_json::Value = serde_json::from_str(&text).expect("json families");
    let families = families.as_array().expect("family array");
    let ai2d = families
        .iter()
        .find(|family| family["kind"] == "rhetsim-accel-ai2d")
        .expect("AI2D family");
    let models = ai2d["models"].as_array().expect("AI2D models");
    assert_eq!(models.len(), 4);
    let functional = models
        .iter()
        .find(|model| model["fidelity"] == "functional")
        .expect("functional AI2D model");
    assert_eq!(functional["guarantees"]["latency_modeled"], false);
    let accurate = models
        .iter()
        .find(|model| model["fidelity"] == "approximate")
        .expect("accurate AI2D model");
    assert_eq!(accurate["guarantees"]["deferred_completion"], true);
    assert!(accurate["metrics"]
        .as_array()
        .expect("AI2D metrics")
        .iter()
        .any(|metric| metric["name"] == "output_pixels" && metric["invariant"] == true));
}

const COMPOSITE_NPU: &str = r#"
schema_version = 2
name = "composite-npu"

[[domains]]
id = "root"

[[domains.units]]
id = "accel0"
kind = "rhetsim-misc-composite-npu"
"#;

#[test]
fn print_expanded_expands_composites() {
    let path = fixture("composite-npu", COMPOSITE_NPU);
    let output = run(&[path.to_str().expect("path"), "--print-expanded"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("id = \"accel0\""), "{stdout}");
    assert!(stdout.contains("parent = \"root\""), "{stdout}");
    assert!(stdout.contains("kind = \"rhetsim-accel-npu\""), "{stdout}");
    assert!(stdout.contains("kind = \"rhetsim-mem-sram\""), "{stdout}");
    assert!(stdout.contains("accel0.pf"), "{stdout}");
    assert!(stdout.contains("accel0.mbox"), "{stdout}");
}
