# Integration tests

All workspace integration tests live in this package (`rhetsim-tests`); unit
tests stay inline in each crate's `src` (`#[cfg(test)]`).

```text
tests/
├── support/      shared helpers (repo root, CLI binary locator)
├── manifest/     manifest/expander/validator/realizer tests
├── runtime/      platform/runtime/boot tests
├── fdt/          device-tree tests
├── cli/          CLI end-to-end tests
└── components/   component/ISA/conformance tests
```

## Run

```bash
cargo test -p rhetsim-tests                 # all integration tests
cargo test -p rhetsim-tests --test manifest-profile
cargo test --workspace                      # unit + integration
./run.sh test sim                           # platform wrapper (sets assets)
```

Test target names are the relative path with `/` replaced by `-`, for example
`manifest-cross_cutting`, `runtime-boot_sequence`,
`components-cpu-riscv-isa_compliance`, `cli-x86_kvm`.

## Notes

- `cargo test -p <crate>` runs only that crate's unit tests; integration tests
  are in this package.
- CLI tests locate the binary through `support::cli_bin()`: `RHETSIM_CLI_BIN`,
  otherwise a fresh `cargo build -p rhetsim-cli` in the active target dir.
- `cli-x86_kvm`'s RISC-V SoC test needs
  `RHETSIM_RISCV_SOC_FIRMWARE`; `./run.sh test sim` exports the platform
  firmware automatically.
- x86/KVM component tests use the package's default `kvm` feature and only
  compile on x86_64.
