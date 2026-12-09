# EM-2 reference topology — SoC + MCU

Structural v2 reference for the embedded multi-OS topology. It is
validated and listed by `rhetsim-cli`, not booted as a full machine in A5.

- `root` is the SoC domain (RISC-V application CPU, NPU, SRAM, DRAM).
- `mcu` is a RISC-V child that starts `initial_power = "off"`; the root
  sequence powers it on and waits for `mbox0` DATA0 = `0x4d435520` (`MCU `).
- `noc0` is a FabricPort with structural route windows and a QoS declaration
  (no arbitration is executed).
- `mpu0` is a TranslationDomain test double with an identity DMA port
  (`mcu.dma0`, stream 3) targeting the root memory bus.

Inspect it with:

```bash
rhetsim-cli platforms/reference/embedded/em2-mcu-soc/manifest.toml --print-expanded
rhetsim-cli platforms/reference/embedded/em2-mcu-soc/manifest.toml --list-domains
rhetsim-cli platforms/reference/embedded/em2-mcu-soc/manifest.toml --list-boundaries
rhetsim-cli platforms/reference/embedded/em2-mcu-soc/manifest.toml --list-power
```
