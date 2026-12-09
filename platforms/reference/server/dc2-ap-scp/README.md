# DC-2 reference topology — Arm AP + RISC-V SCP

Structural v2 reference for the heterogeneous server topology. It is
validated and listed by `rhetsim-cli`, not booted as a full machine in A5.

- `root` is the Arm AP domain (Arm CPU, GICv3, DRAM). It starts `initial_power = "off"`.
- `scp` is a RISC-V child that boots first (`always_on`, `initial_power = "on"`)
  and signals readiness through `mhu0` DATA0 = `0x53435021` (`SCP!`).
- The root boot sequence is `power_on scp → wait_ready mhu0 → release root`.
- `smmu0` is a TranslationDomain test double with a boundary-owned DMA port
  (`scp.dma0`) using stream 7.
- `its0` is an IrqDomain test double; `its`/`vgic` are declarations only.
- `accel0` is a composite NPU: expansion creates the `accel0` child domain
  (NPU + SRAM) and the composite-owned `accel0.pf` / `accel0.mbox` boundaries.

Inspect it with:

```bash
rhetsim-cli platforms/reference/server/dc2-ap-scp/manifest.toml --print-expanded
rhetsim-cli platforms/reference/server/dc2-ap-scp/manifest.toml --list-domains
rhetsim-cli platforms/reference/server/dc2-ap-scp/manifest.toml --list-boundaries
rhetsim-cli platforms/reference/server/dc2-ap-scp/manifest.toml --list-power
```
