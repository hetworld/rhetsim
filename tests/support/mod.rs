//! Shared helpers for the workspace integration tests.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Repository root (the workspace containing this test package).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tests package is inside the workspace")
        .to_path_buf()
}

/// Path to the `rhetsim-cli` binary, building it on demand when needed.
///
/// `CARGO_BIN_EXE_<name>` is only defined for integration tests of the
/// package that owns the binary. The root test package spans the workspace,
/// so it builds the binary itself. This also avoids running a stale binary
/// from a shared `CARGO_TARGET_DIR`. Set `RHETSIM_CLI_BIN` to take ownership
/// of the binary and skip the build.
pub fn cli_bin() -> PathBuf {
    if let Ok(path) = std::env::var("RHETSIM_CLI_BIN") {
        return PathBuf::from(path);
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("target"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "-p", "rhetsim-cli", "--bin", "rhetsim-cli"])
        .current_dir(repo_root())
        .status()
        .expect("invoke cargo to build rhetsim-cli");
    assert!(status.success(), "cargo build -p rhetsim-cli failed");
    let candidate = target_dir.join("debug").join("rhetsim-cli");
    assert!(
        candidate.is_file(),
        "rhetsim-cli was not produced at {}",
        candidate.display()
    );
    candidate
}
