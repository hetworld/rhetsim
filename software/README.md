# software/

Guest and bare-metal software for the machines that RhetSim models. This is
not part of the simulator: none of it is linked into `rhetsim-cli`. The
simulator consumes these artifacts as inputs or resources, and the dev-platform
builds/stages them for guests.

- `hetero/firmware/` — the bare-metal RISC-V SoC firmware embedded as a
  resource by the endpoint device model.
- `hetero/guest/` — the x86 guest PCI driver, UAPI header, examples and ABI
  assertions for the heterogeneous endpoint.

The UAPI header is the shared contract: the endpoint's `build.rs` generates
its Rust constants from `hetero/guest/hetero_uapi.h`. Keep simulator code
(`crates/`, `components/`, `platforms/`) and this software tree separate.
