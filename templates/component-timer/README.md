# Component Kit template: memory-mapped timer

This crate is the external-author starting point for the RhetSim Component
Kit (RCK). It is an independent workspace: it depends only on
`rhetsim-component` at runtime, plus `rhetsim-component-test` and
`rhetsim-manifest` as dev-dependencies for the conformance and manifest
tests. No simulator core or CLI changes are involved.

## What it shows

- `#[derive(ComponentConfig)]` with a draft-07 schema and `serde` defaults.
- `regs!` / `RegisterBank` for MMIO storage with access policies.
- `IrqOutput::resolve` for the named `irq` source port.
- `Clock` and `Trace` handles from `ComponentBuildCtx`.
- `register_component!` without a direct `linkme` dependency.
- `tests/conformance.rs` covering realize/MMIO/IRQ/reset/fidelity/multi-instance.
- `tests/manifest.rs` realizing the shipped `component-timer` kind from a
  one-unit manifest.

## Build and test

```bash
cargo fmt --manifest-path templates/component-timer/Cargo.toml -- --check
cargo test --manifest-path templates/component-timer/Cargo.toml
```

To start a new component, copy this directory, rename the package and the
canonical kind (`component-timer`), and keep the conformance suite. The CLI
does not yet discover out-of-tree kinds dynamically; loading an external
crate into `rhetsim-cli` is the A7 dynamic-plugin work. The conformance and
manifest tests exercise the same realizer path the CLI uses.
