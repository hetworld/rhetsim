//! A5.4 — typed boot sequence validation.

use rhetsim_manifest::load_document_from_str;

const BASE: &str = r#"
schema_version = 2
name = "boot-sequence"

[[domains]]
id = "root"
initial_power = "off"

[[domains.buses]]
kind = "mem"
id = "root-sys"
initiators = []
targets = []

[domains.boot]
firmware = "root.bin"
sequence = [
  { step = "power_on", domain = "scp" },
  { step = "wait_ready", domain = "scp", boundary = "mhu0", side = "b", register = 0, value = 0x53435021, timeout_steps = 100 },
  { step = "release", domain = "root" },
]

[[domains]]
id = "scp"
parent = "root"
execution = { local = "deterministic" }
initial_power = "on"

[[domains.buses]]
kind = "mem"
id = "scp-sys"
initiators = []
targets = []

[[boundaries]]
id = "mhu0"
kind = "channel"
owner = "platform"
declarative = false

[[boundaries.sides]]
domain = "root"
view = "mhu0"
window_base = 0x40000000
window_size = 0x1000

[[boundaries.sides]]
domain = "scp"
view = "mhu0"
window_base = 0x40000000
window_size = 0x1000
"#;

fn errors(text: &str) -> String {
    match load_document_from_str(text) {
        Ok(_) => String::new(),
        Err(error) => error.to_string(),
    }
}

#[test]
fn valid_sequence_passes() {
    let loaded = load_document_from_str(BASE).expect("valid manifest");
    assert!(
        !loaded
            .report
            .warnings
            .iter()
            .any(|warning| warning.contains("only the root sequence")),
        "{:?}",
        loaded.report.warnings
    );
}

#[test]
fn root_off_requires_a_release_step() {
    let text = BASE.replace(
        r#"  { step = "release", domain = "root" },"#,
        r#"  { step = "delay", steps = 1 },"#,
    );
    assert!(
        errors(&text).contains("never releases it"),
        "{}",
        errors(&text)
    );
}

#[test]
fn always_on_domain_cannot_start_off() {
    let text = BASE
        .replace(
            "id = \"scp\"\nparent = \"root\"",
            "id = \"scp\"\nparent = \"root\"\nalways_on = true",
        )
        .replace("initial_power = \"on\"", "initial_power = \"off\"");
    assert!(
        errors(&text).contains("always_on cannot start"),
        "{}",
        errors(&text)
    );
}

#[test]
fn wait_ready_rejects_declarative_channels() {
    let text = BASE.replace("declarative = false", "declarative = true");
    assert!(
        errors(&text).contains("cannot poll declarative channel"),
        "{}",
        errors(&text)
    );
}

#[test]
fn wait_ready_side_must_belong_to_the_domain() {
    let text = BASE.replace(r#"side = "b", register = 0"#, r#"side = "a", register = 0"#);
    assert!(
        errors(&text).contains("belongs to domain 'root'"),
        "{}",
        errors(&text)
    );
}

#[test]
fn wait_ready_checks_the_register_window_and_timeout() {
    let text = BASE.replace(
        "register = 0, value = 0x53435021, timeout_steps = 100",
        "register = 9, value = 0x53435021, timeout_steps = 0",
    );
    assert!(
        errors(&text).contains("outside the channel DATA window"),
        "{}",
        errors(&text)
    );
    assert!(
        errors(&text).contains("timeout_steps must be non-zero"),
        "{}",
        errors(&text)
    );
}

#[test]
fn wake_channel_must_exist_and_be_a_channel() {
    let text = BASE.replace(
        "initial_power = \"on\"\n\n[[domains.buses]]",
        "initial_power = \"on\"\nwake = [{ channel = \"missing\" }]\n\n[[domains.buses]]",
    );
    assert!(
        errors(&text).contains("wake channel 'missing' does not exist"),
        "{}",
        errors(&text)
    );
}
