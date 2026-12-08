//! Generate a flattened device tree from a platform manifest.
//!
//! The reference `riscv-virt` board is simple enough to synthesize from the
//! manifest: CPU nodes and their interrupt controllers, memory banks, CLINT,
//! PLIC and the 16550 UART. Addresses and sizes come from the manifest's
//! memory map so the generated tree cannot drift from the simulated hardware.

use rhetsim_fdt::{Fdt, Node, Property};
use rhetsim_manifest::manifest::{BusDesc, Manifest, UnitDesc};
use rhetsim_riscv_isa::RiscvCpuType;
use std::path::Path;
use thiserror::Error;

/// First virtio-mmio window; PLIC source 1 and up (the UART owns source 10).
const VIRTIO_MMIO_BASE: u64 = 0x1000_1000;
const VIRTIO_MMIO_SIZE: u64 = 0x1000;
/// QEMU virt SiFive test finisher; the syscon poweroff/reboot consumers point
/// their regmap at this node. OpenSBI's generic platform binds them for SBI
/// system reset, which Linux uses for poweroff and reboot.
const SIFIVE_TEST_BASE: u64 = 0x10_0000;
const SIFIVE_TEST_SIZE: u64 = 0x1000;
const SIFIVE_TEST_POWEROFF: u32 = 0x5555;
const SIFIVE_TEST_REBOOT: u32 = 0x7777;

#[derive(Debug, Error)]
pub enum DtbError {
    #[error("{0}")]
    Invalid(String),
    #[error("fdt: {0}")]
    Fdt(#[from] rhetsim_fdt::FdtError),
}

impl DtbError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

/// Resolve a `cpu_type` name to the ISA string its profile advertises.
pub trait CpuProfileSource {
    fn dts_isa(&self, cpu_type: &str) -> Option<&'static str>;
}

/// Profile source backed by the simulator's RISC-V CPU profiles.
pub struct RiscvProfileSource;

impl CpuProfileSource for RiscvProfileSource {
    fn dts_isa(&self, cpu_type: &str) -> Option<&'static str> {
        RiscvCpuType::parse(cpu_type)
            .ok()
            .map(|cpu| cpu.profile().dts_isa)
    }
}

#[derive(Debug, Clone)]
pub struct DtbOptions {
    pub model: String,
    pub compatible: String,
    pub bootargs: Option<String>,
    pub initrd: Option<(u64, u64)>,
    pub timebase_frequency: u32,
    pub uart_clock_frequency: u32,
    pub uart_irq: u32,
    /// Emit the SiFive test/poweroff/reboot syscon nodes (root platforms).
    pub include_test: bool,
    /// Placement hint for the caller; not encoded in the DTB.
    pub dtb_addr: Option<u64>,
}

impl Default for DtbOptions {
    fn default() -> Self {
        Self {
            model: "rhetsim,riscv-virt".to_string(),
            compatible: "riscv-virtio".to_string(),
            bootargs: None,
            initrd: None,
            timebase_frequency: 10_000_000,
            uart_clock_frequency: 3_686_400,
            uart_irq: 10,
            include_test: true,
            dtb_addr: None,
        }
    }
}

pub struct DtbBuilder<'a> {
    manifest: &'a Manifest,
    profiles: &'a dyn CpuProfileSource,
    options: DtbOptions,
}

impl<'a> DtbBuilder<'a> {
    pub fn new(
        manifest: &'a Manifest,
        profiles: &'a dyn CpuProfileSource,
    ) -> Result<Self, DtbError> {
        let builder = Self {
            manifest,
            profiles,
            options: DtbOptions::default(),
        };
        builder.collect_units()?;
        Ok(builder)
    }

    pub fn options(mut self, options: DtbOptions) -> Self {
        self.options = options;
        self
    }

    pub fn build(&self) -> Result<Vec<u8>, DtbError> {
        Ok(self.build_tree()?.to_bytes()?)
    }

    pub fn build_dts(&self) -> Result<String, DtbError> {
        Ok(self.build_tree()?.to_dts())
    }

    pub fn build_tree(&self) -> Result<Fdt, DtbError> {
        let units = self.collect_units()?;
        let cpu_count = units.cpus.len();
        let cpu_isas = self.cpu_isas(&units.cpus)?;
        let cpu_sockets = self.cpu_sockets(&units.cpus)?;

        let mut next_phandle = 1u32;
        let mut alloc_phandle = || {
            let phandle = next_phandle;
            next_phandle = next_phandle
                .checked_add(1)
                .ok_or_else(|| DtbError::invalid("phandle overflow"))?;
            Ok::<u32, DtbError>(phandle)
        };
        let plic_phandle = alloc_phandle()?;
        // CPU phandles only exist when a cpu-map references the CPU nodes.
        let cpu_phandles = match &cpu_sockets {
            Some(_) => {
                let mut phandles = Vec::with_capacity(cpu_count);
                for _ in 0..cpu_count {
                    phandles.push(alloc_phandle()?);
                }
                Some(phandles)
            }
            None => None,
        };
        let mut cpu_intc_phandles = Vec::with_capacity(cpu_count);
        for _ in 0..cpu_count {
            cpu_intc_phandles.push(alloc_phandle()?);
        }

        let mut root = Node::new("");
        root.set_property(Property::cells("#address-cells", &[2]));
        root.set_property(Property::cells("#size-cells", &[2]));
        root.set_property(Property::string("compatible", &self.options.compatible));
        root.set_property(Property::string("model", &self.options.model));

        let uart_base = unit_base(self.manifest, units.uart, 0x1000_0000);
        let mut chosen = Node::new("chosen");
        if let Some(bootargs) = &self.options.bootargs {
            chosen.set_property(Property::string("bootargs", bootargs));
        }
        chosen.set_property(Property::string(
            "stdout-path",
            &format!("/soc/serial@{uart_base:x}"),
        ));
        let (initrd_start, initrd_end) = self.options.initrd.unwrap_or((0, 0));
        chosen.set_property(Property::cells(
            "linux,initrd-start",
            &u64_cells(initrd_start),
        ));
        chosen.set_property(Property::cells("linux,initrd-end", &u64_cells(initrd_end)));
        root.add_child(chosen);

        let mut cpus = Node::new("cpus");
        cpus.set_property(Property::cells("#address-cells", &[1]));
        cpus.set_property(Property::cells("#size-cells", &[0]));
        cpus.set_property(Property::cells(
            "timebase-frequency",
            &[self.options.timebase_frequency],
        ));
        for (index, _cpu) in units.cpus.iter().enumerate() {
            let mut node = Node::new(format!("cpu@{index}"));
            node.set_property(Property::string("device_type", "cpu"));
            node.set_property(Property::cells("reg", &[index as u32]));
            node.set_property(Property::string("status", "okay"));
            node.set_property(Property::string("compatible", "riscv"));
            node.set_property(Property::string("riscv,isa", cpu_isas[index]));
            node.set_property(Property::string("mmu-type", "riscv,sv39"));
            if let Some(phandles) = &cpu_phandles {
                node.set_property(Property::cells("phandle", &[phandles[index]]));
            }

            let mut intc = Node::new("interrupt-controller");
            intc.set_property(Property::cells("#address-cells", &[0]));
            intc.set_property(Property::cells("#interrupt-cells", &[1]));
            intc.set_property(Property::empty("interrupt-controller"));
            intc.set_property(Property::string("compatible", "riscv,cpu-intc"));
            intc.set_property(Property::cells("phandle", &[cpu_intc_phandles[index]]));
            node.add_child(intc);

            cpus.add_child(node);
        }
        if let (Some(sockets), Some(phandles)) = (&cpu_sockets, &cpu_phandles) {
            cpus.add_child(build_cpu_map(sockets, phandles));
        }
        root.add_child(cpus);

        for dram in &units.drams {
            let base = unit_base(self.manifest, dram, 0x8000_0000);
            let size = unit_size(self.manifest, dram, 64 * 1024 * 1024);
            if size == 0 {
                return Err(DtbError::invalid(format!(
                    "memory unit '{}' has zero size",
                    dram.id
                )));
            }
            let mut node = Node::new(format!("memory@{base:x}"));
            node.set_property(Property::string("device_type", "memory"));
            node.set_property(Property::cells("reg", &reg_cells(base, size)));
            root.add_child(node);
        }

        let clint_base = unit_base(self.manifest, units.clint, 0x0200_0000);
        let clint_size = unit_size(self.manifest, units.clint, 0x1_0000);
        let plic_base = unit_base(self.manifest, units.plic, 0x0c00_0000);
        let plic_size = unit_size(self.manifest, units.plic, 0x400_0000);
        let uart_size = unit_size(self.manifest, units.uart, 0x100);
        let plic_ndev = u32::try_from(config_u64(&units.plic.config, "num_sources").unwrap_or(64))
            .map_err(|_| DtbError::invalid("PLIC num_sources does not fit u32"))?;

        if let Some(harts) = config_u64(&units.clint.config, "num_harts") {
            let needed = cpu_count as u64;
            if harts < needed {
                return Err(DtbError::invalid(format!(
                    "CLINT num_harts {harts} is smaller than the {needed} CPU units"
                )));
            }
        }
        if let Some(contexts) = config_u64(&units.plic.config, "num_contexts") {
            let needed = (cpu_count as u64) * 2;
            if contexts < needed {
                return Err(DtbError::invalid(format!(
                    "PLIC num_contexts {contexts} is smaller than 2 x {cpu_count} harts"
                )));
            }
        }

        let mut soc = Node::new("soc");
        soc.set_property(Property::cells("#address-cells", &[2]));
        soc.set_property(Property::cells("#size-cells", &[2]));
        soc.set_property(Property::string("compatible", "simple-bus"));
        soc.set_property(Property::empty("ranges"));

        let mut clint = Node::new(format!("clint@{clint_base:x}"));
        clint.set_property(Property::string("compatible", "riscv,clint0"));
        clint.set_property(Property::cells("reg", &reg_cells(clint_base, clint_size)));
        let mut clint_irqs = Vec::with_capacity(cpu_count * 4);
        for phandle in &cpu_intc_phandles {
            clint_irqs.extend_from_slice(&[*phandle, 3, *phandle, 7]);
        }
        clint.set_property(Property::cells("interrupts-extended", &clint_irqs));
        soc.add_child(clint);

        let mut plic = Node::new(format!("interrupt-controller@{plic_base:x}"));
        plic.set_property(Property::string("compatible", "riscv,plic0"));
        plic.set_property(Property::cells("reg", &reg_cells(plic_base, plic_size)));
        plic.set_property(Property::empty("interrupt-controller"));
        plic.set_property(Property::cells("#address-cells", &[0]));
        plic.set_property(Property::cells("#interrupt-cells", &[1]));
        plic.set_property(Property::cells("riscv,ndev", &[plic_ndev]));
        plic.set_property(Property::cells("phandle", &[plic_phandle]));
        let mut plic_irqs = Vec::with_capacity(cpu_count * 4);
        for phandle in &cpu_intc_phandles {
            plic_irqs.extend_from_slice(&[*phandle, 11, *phandle, 9]);
        }
        plic.set_property(Property::cells("interrupts-extended", &plic_irqs));
        soc.add_child(plic);

        let mut uart = Node::new(format!("serial@{uart_base:x}"));
        uart.set_property(Property::string("compatible", "ns16550a"));
        uart.set_property(Property::cells("reg", &reg_cells(uart_base, uart_size)));
        uart.set_property(Property::cells(
            "clock-frequency",
            &[self.options.uart_clock_frequency],
        ));
        uart.set_property(Property::cells("interrupt-parent", &[plic_phandle]));
        uart.set_property(Property::cells("interrupts", &[self.options.uart_irq]));
        uart.set_property(Property::cells("reg-shift", &[0]));
        uart.set_property(Property::cells("reg-io-width", &[1]));
        soc.add_child(uart);

        for (index, device) in units.virtio_blks.iter().enumerate() {
            let default_base = VIRTIO_MMIO_BASE + index as u64 * VIRTIO_MMIO_SIZE;
            let base = unit_base(self.manifest, device, default_base);
            let size = unit_size(self.manifest, device, VIRTIO_MMIO_SIZE);
            let irq = config_u64(&device.config, "irq").unwrap_or(1 + index as u64) as u32;
            let mut virtio = Node::new(format!("virtio_mmio@{base:x}"));
            virtio.set_property(Property::strings("compatible", &["virtio,mmio"]));
            virtio.set_property(Property::cells("reg", &reg_cells(base, size)));
            virtio.set_property(Property::cells("interrupt-parent", &[plic_phandle]));
            virtio.set_property(Property::cells("interrupts", &[irq]));
            soc.add_child(virtio);
        }

        root.add_child(soc);

        if self.options.include_test {
            let test_phandle = alloc_phandle()?;
            let mut test = Node::new(format!("test@{SIFIVE_TEST_BASE:x}"));
            test.set_property(Property::strings(
                "compatible",
                &["sifive,test1", "sifive,test0", "syscon"],
            ));
            test.set_property(Property::cells(
                "reg",
                &reg_cells(SIFIVE_TEST_BASE, SIFIVE_TEST_SIZE),
            ));
            test.set_property(Property::cells("phandle", &[test_phandle]));
            root.add_child(test);

            let mut poweroff = Node::new("poweroff");
            poweroff.set_property(Property::string("compatible", "syscon-poweroff"));
            poweroff.set_property(Property::cells("regmap", &[test_phandle]));
            poweroff.set_property(Property::cells("offset", &[0]));
            poweroff.set_property(Property::cells("value", &[SIFIVE_TEST_POWEROFF]));
            root.add_child(poweroff);

            let mut reboot = Node::new("reboot");
            reboot.set_property(Property::string("compatible", "syscon-reboot"));
            reboot.set_property(Property::cells("regmap", &[test_phandle]));
            reboot.set_property(Property::cells("offset", &[0]));
            reboot.set_property(Property::cells("value", &[SIFIVE_TEST_REBOOT]));
            root.add_child(reboot);
        }

        Ok(Fdt { root })
    }

    fn collect_units(&self) -> Result<PlatformUnits<'a>, DtbError> {
        let units = &self.manifest.units;
        let cpus: Vec<&UnitDesc> = units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .collect();
        if cpus.is_empty() {
            return Err(DtbError::invalid("manifest has no rhetsim-cpu-riscv units"));
        }
        let drams: Vec<&UnitDesc> = units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-mem-dram")
            .collect();
        if drams.is_empty() {
            return Err(DtbError::invalid("manifest has no rhetsim-mem-dram unit"));
        }
        let clint = units
            .iter()
            .find(|unit| unit.kind == "rhetsim-intc-clint")
            .ok_or_else(|| DtbError::invalid("manifest has no rhetsim-intc-clint unit"))?;
        let plic = units
            .iter()
            .find(|unit| unit.kind == "rhetsim-intc-plic")
            .ok_or_else(|| DtbError::invalid("manifest has no rhetsim-intc-plic unit"))?;
        let uart = units
            .iter()
            .find(|unit| unit.kind == "rhetsim-io-uart")
            .ok_or_else(|| DtbError::invalid("manifest has no rhetsim-io-uart unit"))?;
        let virtio_blks = units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-io-virtio-blk")
            .collect();

        Ok(PlatformUnits {
            cpus,
            drams,
            clint,
            plic,
            uart,
            virtio_blks,
        })
    }

    fn cpu_isas(&self, cpus: &[&UnitDesc]) -> Result<Vec<&'static str>, DtbError> {
        let mut isas = Vec::with_capacity(cpus.len());
        for cpu in cpus {
            let cpu_type = cpu
                .config
                .get("cpu_type")
                .and_then(|value| value.as_str())
                .ok_or_else(|| {
                    DtbError::invalid(format!("CPU unit '{}' has no cpu_type", cpu.id))
                })?;
            let isa = self.profiles.dts_isa(cpu_type).ok_or_else(|| {
                DtbError::invalid(format!(
                    "unit '{}' uses unknown CPU profile '{cpu_type}'",
                    cpu.id
                ))
            })?;
            isas.push(isa);
        }
        if isas.is_empty() {
            return Err(DtbError::invalid("manifest has no CPU profiles"));
        }
        Ok(isas)
    }

    /// Read the optional per-CPU `socket` config key.
    ///
    /// Returns one socket id per CPU in manifest order, or `None` when no CPU
    /// declares one. A partial declaration is rejected so the generated
    /// `cpu-map` always covers every hart; ids must be contiguous from 0
    /// because the device-tree binding names the nodes `socket0..socketN`.
    fn cpu_sockets(&self, cpus: &[&UnitDesc]) -> Result<Option<Vec<u32>>, DtbError> {
        let mut sockets = Vec::with_capacity(cpus.len());
        let mut unassigned = Vec::new();
        for cpu in cpus {
            match cpu.config.get("socket") {
                None | Some(serde_json::Value::Null) => {
                    sockets.push(None);
                    unassigned.push(cpu.id.as_str());
                }
                Some(value) => {
                    let socket = value.as_u64().ok_or_else(|| {
                        DtbError::invalid(format!(
                            "CPU unit '{}' has a 'socket' value that is not an unsigned integer",
                            cpu.id
                        ))
                    })?;
                    let socket = u32::try_from(socket).map_err(|_| {
                        DtbError::invalid(format!(
                            "CPU unit '{}' has a 'socket' value that does not fit u32",
                            cpu.id
                        ))
                    })?;
                    sockets.push(Some(socket));
                }
            }
        }
        if unassigned.len() == cpus.len() {
            return Ok(None);
        }
        if let Some(id) = unassigned.first() {
            return Err(DtbError::invalid(format!(
                "CPU unit '{id}' has no 'socket' but other CPUs declare one; \
                 set 'socket' on every CPU or on none"
            )));
        }
        let sockets: Vec<u32> = sockets.into_iter().flatten().collect();
        let socket_count = sockets
            .iter()
            .copied()
            .max()
            .map_or(0, |max| max as usize + 1);
        if socket_count > cpus.len() {
            return Err(DtbError::invalid(format!(
                "CPU socket ids imply {socket_count} sockets but there are only {} CPUs",
                cpus.len()
            )));
        }
        let mut seen = vec![false; socket_count];
        for socket in &sockets {
            seen[*socket as usize] = true;
        }
        if let Some(gap) = seen.iter().position(|seen| !seen) {
            return Err(DtbError::invalid(format!(
                "CPU sockets must be numbered contiguously from 0; socket {gap} has no CPU"
            )));
        }
        Ok(Some(sockets))
    }
}

struct PlatformUnits<'a> {
    cpus: Vec<&'a UnitDesc>,
    drams: Vec<&'a UnitDesc>,
    clint: &'a UnitDesc,
    plic: &'a UnitDesc,
    uart: &'a UnitDesc,
    virtio_blks: Vec<&'a UnitDesc>,
}

fn config_u64(config: &serde_json::Value, key: &str) -> Option<u64> {
    config.get(key).and_then(|value| value.as_u64())
}

fn mem_target(manifest: &Manifest, unit_id: &str) -> Option<(u64, Option<u64>)> {
    for bus in &manifest.buses {
        if let BusDesc::Mem { targets, .. } = bus {
            for target in targets {
                if target.unit == unit_id {
                    return Some((target.base, target.size));
                }
            }
        }
    }
    None
}

fn unit_base(manifest: &Manifest, unit: &UnitDesc, default: u64) -> u64 {
    mem_target(manifest, &unit.id)
        .map(|(base, _)| base)
        .or_else(|| config_u64(&unit.config, "base"))
        .unwrap_or(default)
}

fn unit_size(manifest: &Manifest, unit: &UnitDesc, default: u64) -> u64 {
    let target_size = mem_target(manifest, &unit.id).and_then(|(_, size)| size);
    let config_size = match unit.kind.as_str() {
        "rhetsim-mem-dram" | "rhetsim-mem-sram" | "rhetsim-mem-gddr" => {
            config_u64(&unit.config, "size").or_else(|| {
                config_u64(&unit.config, "size_mb")
                    .and_then(|size_mb| size_mb.checked_mul(1024 * 1024))
            })
        }
        _ => None,
    };
    target_size.or(config_size).unwrap_or(default)
}

fn u64_cells(value: u64) -> [u32; 2] {
    [(value >> 32) as u32, value as u32]
}

fn reg_cells(base: u64, size: u64) -> Vec<u32> {
    let base = u64_cells(base);
    let size = u64_cells(size);
    vec![base[0], base[1], size[0], size[1]]
}

/// Build the `/cpus/cpu-map` node for socket-level grouping.
///
/// Multi-socket trees use the binding's `socketN/clusterN/coreN` hierarchy;
/// a single socket puts `cluster0` directly under `cpu-map`, the canonical
/// single-socket form. Each hart is modelled as one core.
fn build_cpu_map(sockets: &[u32], cpu_phandles: &[u32]) -> Node {
    let socket_count = sockets
        .iter()
        .copied()
        .max()
        .map_or(0, |max| max as usize + 1);
    let multi_socket = socket_count > 1;
    let mut cpu_map = Node::new("cpu-map");
    for socket in 0..socket_count {
        let mut cluster = Node::new("cluster0");
        let mut core_id = 0u32;
        for (cpu, socket_id) in sockets.iter().enumerate() {
            if *socket_id as usize != socket {
                continue;
            }
            let mut core = Node::new(format!("core{core_id}"));
            core.set_property(Property::cells("cpu", &[cpu_phandles[cpu]]));
            cluster.add_child(core);
            core_id += 1;
        }
        if multi_socket {
            let mut socket_node = Node::new(format!("socket{socket}"));
            socket_node.add_child(cluster);
            cpu_map.add_child(socket_node);
        } else {
            cpu_map.add_child(cluster);
        }
    }
    cpu_map
}

/// Convenience for callers that have a DTB file rather than bytes.
pub fn read_dtb(path: &Path) -> Result<Fdt, DtbError> {
    let data = std::fs::read(path)
        .map_err(|error| DtbError::invalid(format!("read {}: {error}", path.display())))?;
    Ok(Fdt::parse(&data)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::load_from_file;
    use std::path::PathBuf;

    fn reference(path: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../platforms/reference")
            .join(path)
    }

    fn build(path: &str) -> Fdt {
        let manifest = load_from_file(&reference(path)).expect("load manifest");
        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("build DTB");
        Fdt::parse(&bytes).expect("parse generated DTB")
    }

    #[test]
    fn builds_riscv_virt_tree() {
        let fdt = build("embedded/riscv-virt/machine.toml");
        assert_eq!(
            fdt.find("/cpus/cpu@0").expect("cpu0").string("riscv,isa"),
            Some("rv64imac")
        );
        assert_eq!(
            fdt.find("/memory@80000000").expect("memory").cells("reg"),
            Some(vec![0, 0x8000_0000, 0, 0x0400_0000])
        );
        let plic = fdt.find("/soc/interrupt-controller@c000000").expect("plic");
        assert_eq!(plic.cells("riscv,ndev"), Some(vec![64]));
        let serial = fdt.find("/soc/serial@10000000").expect("serial");
        let plic_phandle = plic.cells("phandle").expect("plic phandle")[0];
        assert_eq!(serial.cells("interrupt-parent"), Some(vec![plic_phandle]));
    }

    #[test]
    fn include_test_false_omits_syscon_nodes() {
        let manifest =
            load_from_file(&reference("embedded/riscv-virt/machine.toml")).expect("load manifest");
        let default = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("default DTB");
        let default = Fdt::parse(&default).expect("parse default");
        assert!(default.find("/test@100000").is_some());

        let options = DtbOptions {
            include_test: false,
            ..DtbOptions::default()
        };
        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .options(options)
            .build()
            .expect("child DTB");
        let fdt = Fdt::parse(&bytes).expect("parse child DTB");
        assert!(fdt.find("/cpus/cpu@0").is_some());
        assert!(fdt.find("/test@100000").is_none());
        assert!(fdt.find("/poweroff").is_none());
        assert!(fdt.find("/reboot").is_none());
    }

    #[test]
    fn emits_virtio_mmio_nodes() {
        let mut manifest =
            load_from_file(&reference("server/riscv-virt-advanced/machine.toml")).expect("load");
        manifest.units.push(UnitDesc {
            id: "virtio-blk0".to_string(),
            kind: "rhetsim-io-virtio-blk".to_string(),
            template: None,
            backend: Default::default(),
            timing: Default::default(),
            fidelity: None,
            config: serde_json::json!({
                "disk": "disk.img",
                "base": 0x1000_1000u64,
                "irq": 1,
            }),
            sub_units: Vec::new(),
            count: None,
            execution: None,
            depends_on: Vec::new(),
        });
        for bus in &mut manifest.buses {
            if let BusDesc::Mem { targets, .. } = bus {
                targets.push(rhetsim_manifest::manifest::MemTargetDesc {
                    unit: "virtio-blk0".to_string(),
                    base: 0x1000_1000,
                    size: Some(0x1000),
                    visible_to: None,
                });
            }
        }
        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("build DTB");
        let fdt = Fdt::parse(&bytes).expect("parse");
        let node = fdt
            .find("/soc/virtio_mmio@10001000")
            .expect("virtio-mmio node");
        assert_eq!(
            node.property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["virtio,mmio"])
        );
        assert_eq!(node.cells("reg"), Some(vec![0, 0x1000_1000, 0, 0x1000]));
        assert_eq!(node.cells("interrupts"), Some(vec![1]));
        let plic = fdt.find("/soc/interrupt-controller@c000000").expect("plic");
        let phandle = plic.cells("phandle").expect("plic phandle")[0];
        assert_eq!(node.cells("interrupt-parent"), Some(vec![phandle]));
    }

    #[test]
    fn emits_syscon_reset_nodes() {
        let fdt = build("server/riscv-virt-advanced/machine.toml");
        let test = fdt.find("/test@100000").expect("test finisher node");
        assert_eq!(
            test.property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["sifive,test1", "sifive,test0", "syscon"])
        );
        assert_eq!(test.cells("reg"), Some(vec![0, 0x10_0000, 0, 0x1000]));
        let phandle = test.cells("phandle").expect("test phandle")[0];

        let poweroff = fdt.find("/poweroff").expect("poweroff node");
        assert_eq!(
            poweroff
                .property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["syscon-poweroff"])
        );
        assert_eq!(poweroff.cells("regmap"), Some(vec![phandle]));
        assert_eq!(poweroff.cells("offset"), Some(vec![0]));
        assert_eq!(poweroff.cells("value"), Some(vec![0x5555]));

        let reboot = fdt.find("/reboot").expect("reboot node");
        assert_eq!(
            reboot
                .property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["syscon-reboot"])
        );
        assert_eq!(reboot.cells("regmap"), Some(vec![phandle]));
        assert_eq!(reboot.cells("offset"), Some(vec![0]));
        assert_eq!(reboot.cells("value"), Some(vec![0x7777]));
    }

    #[test]
    fn builds_every_profile() {
        for (path, prefix) in [
            ("server/riscv-virt-advanced/machine.toml", "rv64imafdc"),
            ("embedded/visionfive2/machine.toml", "rv64gc"),
            ("embedded/c908-full/machine.toml", "rv64imafdc"),
        ] {
            let fdt = build(path);
            let isa = fdt
                .find("/cpus/cpu@0")
                .expect("cpu0")
                .string("riscv,isa")
                .expect("isa");
            assert!(isa.starts_with(prefix), "{path}: {isa}");
        }
    }

    #[test]
    fn builds_per_hart_isa_from_profiles() {
        let mut manifest =
            load_from_file(&reference("embedded/c908-full/machine.toml")).expect("load");
        let mut cpus: Vec<&mut UnitDesc> = manifest
            .units
            .iter_mut()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .collect();
        assert_eq!(cpus.len(), 2);
        cpus[1].config["cpu_type"] = serde_json::Value::String("thead-c908-v".to_string());

        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("build DTB");
        let fdt = Fdt::parse(&bytes).expect("parse");
        let cpu0 = fdt
            .find("/cpus/cpu@0")
            .expect("cpu0")
            .string("riscv,isa")
            .expect("isa0");
        let cpu1 = fdt
            .find("/cpus/cpu@1")
            .expect("cpu1")
            .string("riscv,isa")
            .expect("isa1");
        assert!(cpu0.starts_with("rv64imafdc_"), "{cpu0}");
        assert!(cpu1.starts_with("rv64imafdcv_"), "{cpu1}");
        assert_ne!(cpu0, cpu1);
    }

    #[test]
    fn roundtrips_generated_tree() {
        let manifest =
            load_from_file(&reference("embedded/riscv-virt/machine.toml")).expect("load");
        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("build");
        let parsed = Fdt::parse(&bytes).expect("parse");
        let again = parsed.to_bytes().expect("serialize");
        let parsed_again = Fdt::parse(&again).expect("parse again");
        assert_eq!(parsed, parsed_again);
        assert!(parsed.to_dts().contains("riscv,isa = \"rv64imac\""));
    }

    #[test]
    fn patches_chosen_on_generated_tree() {
        let manifest =
            load_from_file(&reference("embedded/riscv-virt/machine.toml")).expect("load");
        let mut fdt = Fdt::parse(
            &DtbBuilder::new(&manifest, &RiscvProfileSource)
                .expect("builder")
                .build()
                .expect("build"),
        )
        .expect("parse");
        fdt.patch_chosen(&rhetsim_fdt::ChosenPatch {
            bootargs: Some("console=ttyS0".into()),
            initrd: Some((0x8100_0000, 0x8100_1000)),
        })
        .expect("patch");
        let chosen = fdt.find("/chosen").expect("chosen");
        assert_eq!(chosen.string("bootargs"), Some("console=ttyS0"));
        assert_eq!(
            chosen.cells("linux,initrd-start"),
            Some(vec![0, 0x8100_0000])
        );
    }

    /// Reference manifest with the CPU units replaced by `sockets.len()`
    /// socket-assigned harts; CLINT/PLIC are widened to match.
    fn socketed_manifest(sockets: &[u32]) -> Manifest {
        let mut manifest =
            load_from_file(&reference("embedded/riscv-virt/machine.toml")).expect("load manifest");
        let cpu_template = manifest
            .units
            .iter()
            .find(|unit| unit.kind == "rhetsim-cpu-riscv")
            .expect("cpu template")
            .clone();
        manifest
            .units
            .retain(|unit| unit.kind != "rhetsim-cpu-riscv");
        for (index, socket) in sockets.iter().enumerate() {
            let mut cpu = cpu_template.clone();
            cpu.id = format!("rv-core{index}");
            cpu.config["socket"] = serde_json::json!(*socket);
            manifest.units.push(cpu);
        }
        let cpu_count = sockets.len() as u64;
        for unit in &mut manifest.units {
            match unit.kind.as_str() {
                "rhetsim-intc-clint" => unit.config["num_harts"] = serde_json::json!(cpu_count),
                "rhetsim-intc-plic" => {
                    unit.config["num_contexts"] = serde_json::json!(cpu_count * 2)
                }
                _ => {}
            }
        }
        manifest
    }

    fn build_with_sockets(sockets: &[u32]) -> Fdt {
        let manifest = socketed_manifest(sockets);
        let bytes = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect("build DTB");
        Fdt::parse(&bytes).expect("parse generated DTB")
    }

    fn build_error(manifest: &Manifest) -> String {
        DtbBuilder::new(manifest, &RiscvProfileSource)
            .expect("builder")
            .build()
            .expect_err("expected DTB error")
            .to_string()
    }

    #[test]
    fn rejects_undersized_clint_for_multiple_cpus() {
        let mut manifest = socketed_manifest(&[0, 0]);
        for unit in &mut manifest.units {
            if unit.kind == "rhetsim-intc-clint" {
                unit.config["num_harts"] = serde_json::json!(1);
            }
        }
        let error = build_error(&manifest);
        assert!(
            error.contains("CLINT num_harts 1 is smaller than the 2 CPU units"),
            "{error}"
        );
    }

    #[test]
    fn rejects_undersized_plic_for_multiple_cpus() {
        let mut manifest = socketed_manifest(&[0, 0]);
        for unit in &mut manifest.units {
            if unit.kind == "rhetsim-intc-plic" {
                unit.config["num_contexts"] = serde_json::json!(2);
            }
        }
        let error = build_error(&manifest);
        assert!(
            error.contains("PLIC num_contexts 2 is smaller than 2 x 2 harts"),
            "{error}"
        );
    }

    #[test]
    fn builds_multi_socket_cpu_map() {
        let fdt = build_with_sockets(&[0, 0, 1, 1]);
        for path in [
            "/cpus/cpu-map/socket0/cluster0/core0",
            "/cpus/cpu-map/socket0/cluster0/core1",
            "/cpus/cpu-map/socket1/cluster0/core0",
            "/cpus/cpu-map/socket1/cluster0/core1",
        ] {
            assert!(fdt.find(path).is_some(), "missing {path}");
        }
        // Core ids restart per socket and the socket nodes replace the
        // single-socket cluster directly under cpu-map.
        assert!(fdt.find("/cpus/cpu-map/socket0/cluster0/core2").is_none());
        assert!(fdt.find("/cpus/cpu-map/cluster0").is_none());

        let cpu0_phandle = fdt
            .find("/cpus/cpu@0")
            .expect("cpu0")
            .cells("phandle")
            .expect("cpu0 phandle")[0];
        assert_eq!(
            fdt.find("/cpus/cpu-map/socket0/cluster0/core0")
                .expect("socket0 core0")
                .cells("cpu"),
            Some(vec![cpu0_phandle])
        );
        let cpu2_phandle = fdt
            .find("/cpus/cpu@2")
            .expect("cpu2")
            .cells("phandle")
            .expect("cpu2 phandle")[0];
        assert_eq!(
            fdt.find("/cpus/cpu-map/socket1/cluster0/core0")
                .expect("socket1 core0")
                .cells("cpu"),
            Some(vec![cpu2_phandle])
        );
    }

    #[test]
    fn single_socket_puts_cluster_under_cpu_map() {
        let fdt = build_with_sockets(&[0, 0]);
        assert!(fdt.find("/cpus/cpu-map/cluster0/core0").is_some());
        assert!(fdt.find("/cpus/cpu-map/cluster0/core1").is_some());
        assert!(fdt.find("/cpus/cpu-map/socket0").is_none());
    }

    #[test]
    fn manifest_has_no_cpu_map() {
        let fdt = build("embedded/riscv-virt/machine.toml");
        assert!(fdt.find("/cpus/cpu-map").is_none());
        assert!(fdt
            .find("/cpus/cpu@0")
            .expect("cpu0")
            .cells("phandle")
            .is_none());
    }

    #[test]
    fn rejects_partial_socket_assignment() {
        let mut manifest = socketed_manifest(&[0, 0]);
        let cpu = manifest
            .units
            .iter_mut()
            .find(|unit| unit.id == "rv-core1")
            .expect("rv-core1");
        cpu.config
            .as_object_mut()
            .expect("cpu config object")
            .remove("socket");
        let error = build_error(&manifest);
        assert!(error.contains("rv-core1"), "{error}");
        assert!(error.contains("has no 'socket'"), "{error}");
    }

    #[test]
    fn rejects_non_contiguous_socket_ids() {
        let error = build_error(&socketed_manifest(&[0, 2, 0, 2]));
        assert!(error.contains("contiguously"), "{error}");
        assert!(error.contains("socket 1"), "{error}");
    }

    #[test]
    fn rejects_non_integer_socket_id() {
        let mut manifest = socketed_manifest(&[0, 0]);
        let cpu = manifest
            .units
            .iter_mut()
            .find(|unit| unit.id == "rv-core0")
            .expect("rv-core0");
        cpu.config["socket"] = serde_json::json!("zero");
        let error = build_error(&manifest);
        assert!(error.contains("unsigned integer"), "{error}");
    }
}
