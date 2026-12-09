//! Machine-profile schema and layered-profile propagation tests.

use rhetsim_manifest::{load_from_file, load_from_str, Expander};
use std::path::{Path, PathBuf};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rhetsim-profile-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_layered(dir: &Path, profile_lines: &str) {
    std::fs::write(
        dir.join("soc.toml"),
        r#"
name = "test-soc"

[[units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[units.config]
size_mb = 1
"#,
    )
    .expect("soc");
    std::fs::write(dir.join("board.toml"), "name = \"test-board\"\n").expect("board");
    std::fs::write(
        dir.join("machine.toml"),
        format!(
            r#"
name = "test-machine"
board = "board.toml"
soc = "soc.toml"
{profile_lines}
"#
        ),
    )
    .expect("machine");
}

#[test]
fn layered_machine_embeds_profile_data() {
    let dir = temp_dir("embedded");
    write_layered(
        &dir,
        "profile = \"k230\"\nprofile_file = \"profile.toml\"\n",
    );
    std::fs::write(
        dir.join("profile.toml"),
        r#"
name = "k230"
handler = "k230"

[console]
aux_uart = "uart3"

[stop]
media_init_marker = "as init process"
ai_done_marker = "AI_DONE"

[perf]
kpu = "k230"
"#,
    )
    .expect("profile");

    let manifest = load_from_file(&dir.join("machine.toml")).expect("load machine");
    let profile = manifest.profile.as_ref().expect("profile");
    assert_eq!(profile.name, "k230");
    assert_eq!(profile.handler_name(), "k230");
    assert_eq!(profile.console.aux_uart.as_deref(), Some("uart3"));
    assert_eq!(
        profile.stop.media_init_marker.as_deref(),
        Some("as init process")
    );
    assert_eq!(profile.perf.kpu.as_deref(), Some("k230"));

    let expanded = Expander::new().expand(&manifest).expect("expand");
    let expanded_profile = expanded.profile.as_ref().expect("expanded profile");
    assert_eq!(expanded_profile.console.aux_uart.as_deref(), Some("uart3"));

    let root = expanded.root_manifest().expect("root manifest");
    assert_eq!(
        root.profile
            .as_ref()
            .and_then(|profile| profile.console.aux_uart.as_deref()),
        Some("uart3")
    );

    let text = rhetsim_manifest::loader::to_toml(&manifest).expect("serialize");
    assert!(text.contains("[profile]"), "{text}");
    assert!(text.contains("aux_uart = \"uart3\""), "{text}");
    let round_tripped = load_from_str(&text).expect("round trip");
    assert_eq!(
        round_tripped
            .profile
            .and_then(|profile| profile.console.aux_uart)
            .as_deref(),
        Some("uart3")
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn profile_selector_without_file_uses_defaults() {
    let dir = temp_dir("selector");
    write_layered(&dir, "profile = \"k230\"\n");
    let manifest = load_from_file(&dir.join("machine.toml")).expect("load machine");
    let profile = manifest.profile.expect("profile");
    assert_eq!(profile.name, "k230");
    assert_eq!(profile.handler_name(), "k230");
    assert!(profile.console.aux_uart.is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn profile_file_name_must_match_selector() {
    let dir = temp_dir("mismatch");
    write_layered(
        &dir,
        "profile = \"k230\"\nprofile_file = \"profile.toml\"\n",
    );
    std::fs::write(dir.join("profile.toml"), "name = \"other\"\n").expect("profile");
    let error = load_from_file(&dir.join("machine.toml")).expect_err("mismatch");
    assert!(
        error.to_string().contains("profile file names 'other'"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn profile_file_requires_a_selector() {
    let dir = temp_dir("no-selector");
    write_layered(&dir, "profile_file = \"profile.toml\"\n");
    std::fs::write(dir.join("profile.toml"), "name = \"k230\"\n").expect("profile");
    let error = load_from_file(&dir.join("machine.toml")).expect_err("no selector");
    assert!(
        error
            .to_string()
            .contains("profile_file requires a profile name"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
