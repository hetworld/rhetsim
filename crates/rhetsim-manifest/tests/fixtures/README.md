# Test fixtures

These files are minimal, self-contained manifests used by the crate tests. They are not reference platforms: the canonical, bootable platform
descriptions live under `platforms/reference/` (machine directories with
`machine.toml`, `board.toml` and `soc/`).

Fixtures intentionally stay small so a test can assert every unit and bus.
When a fixture and a reference machine describe the same concept, keep the
fixture focused on the behavior under test rather than mirroring the full
platform. Fixtures live with the crate that owns the test; `minimal.toml` is
in `rhetsim-runtime/tests/fixtures/`.
