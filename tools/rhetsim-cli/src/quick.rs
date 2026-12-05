//! QEMU-style quick mode: flags → flat manifest → generated DTB → boot.
//!
//! This is a preset layer over the same manifest/FDT/boot path used by
//! manifest mode. `-machine` selects a board, `-cpu/-m/-smp` override the
//! preset, and the DTB is generated from the resulting manifest unless the
//! user supplies one with `-dtb`.

use rhetsim_cpu_riscv::RiscvCpuType;
use rhetsim_dtb::{DtbBuilder, DtbOptions, RiscvProfileSource};
use rhetsim_fdt::{ChosenPatch, Fdt};
use rhetsim_manifest::dtb::count_cpu_nodes;
use rhetsim_manifest::manifest::{BootDesc, BusDesc, Manifest, MemTargetDesc, UnitDesc};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DRAM_BASE: u64 = 0x8000_0000;
const CLINT_BASE: u64 = 0x0200_0000;
const PLIC_BASE: u64 = 0x0c00_0000;
const UART_BASE: u64 = 0x1000_0000;
const CLINT_SIZE: u64 = 0x1_0000;
const PLIC_SIZE: u64 = 0x400_0000;
const UART_SIZE: u64 = 0x100;
const DEFAULT_BOOTARGS: &str = "earlycon=sbi console=ttyS0 printk.time=1";

#[derive(Debug, Clone)]
pub struct QuickConfig {
    pub machine: String,
    pub cpu: Option<String>,
    pub memory: u64,
    pub smp: usize,
    /// Optional socket count for a generated `/cpus/cpu-map`; `None` keeps
    /// the flat topology (no cpu-map node).
    pub sockets: Option<usize>,
    pub firmware: Option<String>,
    pub kernel: Option<String>,
    pub initrd: Option<String>,
    pub dtb: Option<String>,
    pub append: Option<String>,
    /// Disk images attached through virtio-mmio block devices.
    pub virtio_blk: Vec<String>,
    pub nographic: bool,
    pub dtb_out: Option<String>,
    pub print_manifest: bool,
    pub print_dtb: bool,
    /// OpenSBI/Linux boot bundle for the inner RISC-V SoC (`--riscv-soc`).
    pub inner_os: Option<String>,
    /// File for the inner SoC UART; stdout when omitted.
    pub inner_uart_log: Option<String>,
    /// FIFO for host keyboard input to the inner SoC UART.
    pub inner_uart_input: Option<String>,
    /// Attach the endpoint's virtio-blk function.
    pub riscv_soc_virtio_blk: bool,
    /// Use the inner OpenSBI/Linux service for virtio-blk.
    pub riscv_soc_virtio_inner: bool,
    /// Attach a virtio-iommu and route endpoint DMA through IOVA translation.
    pub riscv_soc_iommu: bool,
    /// Put the endpoint on the host Linux vDPA subsystem (implies the inner
    /// service and virtio-iommu).
    pub riscv_soc_vdpa: bool,
}

impl Default for QuickConfig {
    fn default() -> Self {
        Self {
            machine: "virt".to_string(),
            cpu: None,
            memory: 64 * 1024 * 1024,
            smp: 2,
            sockets: None,
            firmware: None,
            kernel: None,
            initrd: None,
            dtb: None,
            append: None,
            virtio_blk: Vec::new(),
            nographic: false,
            dtb_out: None,
            print_manifest: false,
            print_dtb: false,
            inner_os: None,
            inner_uart_log: None,
            inner_uart_input: None,
            riscv_soc_virtio_blk: false,
            riscv_soc_virtio_inner: false,
            riscv_soc_iommu: false,
            riscv_soc_vdpa: false,
        }
    }
}

impl QuickConfig {
    pub fn machine_name(&self) -> Result<&'static str, String> {
        match self.machine.as_str() {
            "virt" | "riscv-virt" => Ok("riscv-virt"),
            "advanced" => Ok("riscv-virt-advanced"),
            "k230" => Ok("k230"),
            "visionfive2" => Ok("visionfive2"),
            other => Err(format!(
                "unknown machine '{other}' (expected virt, advanced, k230 or visionfive2)"
            )),
        }
    }

    pub fn cpu_profile(&self) -> Result<String, String> {
        let requested = match &self.cpu {
            Some(cpu) => cpu.as_str(),
            None => match self.machine.as_str() {
                "virt" | "riscv-virt" => "rhetsim-rv64imac",
                "advanced" => "rhetsim-rv64-advanced",
                "k230" => "thead-c908",
                "visionfive2" => "sifive-u74",
                other => {
                    return Err(format!(
                        "unknown machine '{other}' (expected virt, advanced, k230 or visionfive2)"
                    ))
                }
            },
        };
        let alias = match requested {
            "rv64imac" | "imac" => "rhetsim-rv64imac",
            "rv64-advanced" | "advanced" => "rhetsim-rv64-advanced",
            "u74" => "sifive-u74",
            "c908" => "thead-c908",
            "c908-full" => "thead-c908-full",
            "c908-v" => "thead-c908-v",
            other => other,
        };
        let cpu = RiscvCpuType::parse(alias)
            .map_err(|error| format!("unknown CPU profile '{requested}': {error}"))?;
        cpu.ensure_implemented()
            .map_err(|error| format!("CPU profile '{requested}': {error}"))?;
        Ok(cpu.name().to_string())
    }
}

/// Flags that select quick mode when they are the first argument.
pub fn is_quick_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-machine"
            | "--machine"
            | "-cpu"
            | "--cpu"
            | "-m"
            | "--memory"
            | "-smp"
            | "--smp"
            | "-bios"
            | "--bios"
            | "-firmware"
            | "--firmware"
            | "-kernel"
            | "--kernel"
            | "-initrd"
            | "--initrd"
            | "-dtb"
            | "--dtb"
            | "-append"
            | "--append"
            | "-nographic"
            | "--nographic"
            | "--virtio-console"
            | "--virtio-rng"
            | "--max-reboots"
            | "--riscv-soc"
            | "--inner-os"
            | "--inner-uart-log"
            | "--inner-uart-input"
            | "--riscv-soc-virtio-blk"
            | "--riscv-soc-virtio-inner"
            | "--riscv-soc-iommu"
            | "--riscv-soc-vdpa"
    )
}

pub fn parse(args: &[String]) -> Result<QuickConfig, String> {
    let mut config = QuickConfig::default();
    let mut index = 1;
    while index < args.len() {
        let (flag, inline) = match args[index].split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (args[index].as_str(), None),
        };

        match flag {
            "-machine" | "--machine" => {
                config.machine = take_value(args, &mut index, inline, flag)?;
            }
            "-cpu" | "--cpu" => {
                config.cpu = Some(take_value(args, &mut index, inline, flag)?);
            }
            "-m" | "--memory" => {
                let value = take_value(args, &mut index, inline, flag)?;
                config.memory = parse_size(&value)?;
            }
            "-smp" | "--smp" => {
                let value = take_value(args, &mut index, inline, flag)?;
                let (smp, sockets) = parse_smp(&value)?;
                config.smp = smp;
                config.sockets = sockets;
            }
            "-bios" | "--bios" | "-firmware" | "--firmware" => {
                config.firmware = Some(take_value(args, &mut index, inline, flag)?);
            }
            "-kernel" | "--kernel" => {
                config.kernel = Some(take_value(args, &mut index, inline, flag)?);
            }
            "-initrd" | "--initrd" => {
                config.initrd = Some(take_value(args, &mut index, inline, flag)?);
            }
            "-dtb" | "--dtb" => {
                config.dtb = Some(take_value(args, &mut index, inline, flag)?);
            }
            "-append" | "--append" => {
                config.append = Some(take_value(args, &mut index, inline, flag)?);
            }
            "--virtio-blk" => {
                config
                    .virtio_blk
                    .push(take_value(args, &mut index, inline, flag)?);
            }
            "-nographic" | "--nographic" => {
                config.nographic = true;
            }
            "--dtb-out" => {
                config.dtb_out = Some(take_value(args, &mut index, inline, flag)?);
            }
            "--print-manifest" => {
                config.print_manifest = true;
            }
            "--print-dtb" => {
                config.print_dtb = true;
            }
            "--inner-os" => {
                config.inner_os = Some(take_value(args, &mut index, inline, flag)?);
            }
            "--inner-uart-log" => {
                config.inner_uart_log = Some(take_value(args, &mut index, inline, flag)?);
            }
            "--inner-uart-input" => {
                config.inner_uart_input = Some(take_value(args, &mut index, inline, flag)?);
            }
            "--riscv-soc-virtio-blk" => {
                config.riscv_soc_virtio_blk = true;
            }
            "--riscv-soc-virtio-inner" => {
                config.riscv_soc_virtio_inner = true;
            }
            "--riscv-soc-iommu" => {
                config.riscv_soc_iommu = true;
            }
            "--riscv-soc-vdpa" => {
                config.riscv_soc_vdpa = true;
            }
            "--batch" | "--no-jit" | "--mttcg" | "--virtio-net" | "--pci-virtio-net"
            | "--virtio-console" | "--virtio-rng" | "--riscv-soc" => {}
            "--steps" | "--initrd-addr" | "--kernel-addr" | "--dtb-addr" | "--uart-log"
            | "--log-level" | "--log-file" | "--trace" | "--trace-file" | "--time"
            | "--quantum" | "--mttcg-mode" | "--mttcg-clock" | "--mttcg-slice" | "--load-addr"
            | "--entry" | "--stack" | "--max-exits" | "--mode" | "--boot-timeout"
            | "--net-backend" | "--pci-net-backend" | "--pci-virtio-blk" | "--max-reboots"
            | "--timeline" | "--seed" => {
                if inline.is_none() {
                    index += 1;
                }
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown quick-mode option '{other}'"));
            }
            other => {
                return Err(format!("unexpected argument '{other}' in quick mode"));
            }
        }
        index += 1;
    }
    Ok(config)
}

fn take_value(
    args: &[String],
    index: &mut usize,
    inline: Option<String>,
    flag: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_smp(value: &str) -> Result<(usize, Option<usize>), String> {
    let mut parts = value.split(',');
    let first = parts.next().unwrap_or_default();
    let (cpus, mut sockets) = match first.split_once('=') {
        Some(("cpus", count)) => (count, None),
        Some((key, _)) => {
            return Err(format!(
                "unsupported -smp key '{key}' (expected cpus or sockets)"
            ))
        }
        None => (first, None),
    };
    let smp: usize = cpus
        .parse()
        .map_err(|_| format!("invalid -smp value '{value}'"))?;
    for part in parts {
        let (key, raw) = part
            .split_once('=')
            .ok_or_else(|| format!("invalid -smp option '{part}' (expected key=value)"))?;
        match key {
            "sockets" => {
                let count: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid -smp sockets value '{raw}'"))?;
                if count == 0 {
                    return Err("-smp sockets must be at least 1".to_string());
                }
                if sockets.replace(count).is_some() {
                    return Err("-smp sockets specified more than once".to_string());
                }
            }
            other => {
                return Err(format!(
                    "unsupported -smp option '{other}' (only sockets is supported)"
                ))
            }
        }
    }
    if !(1..=64).contains(&smp) {
        return Err(format!("-smp must be between 1 and 64, got {smp}"));
    }
    if let Some(sockets) = sockets {
        if sockets > smp {
            return Err(format!("-smp sockets={sockets} exceeds the {smp} CPUs"));
        }
        if !smp.is_multiple_of(sockets) {
            return Err(format!("-smp {smp} is not divisible by sockets={sockets}"));
        }
    }
    Ok((smp, sockets))
}

pub(crate) fn parse_size(value: &str) -> Result<u64, String> {
    let mut text = value.trim().to_ascii_lowercase();
    if text.is_empty() {
        return Err("-m requires a size".to_string());
    }
    if text.ends_with('b') {
        text.pop();
    }
    let multiplier = match text.as_bytes().last().copied() {
        Some(b'k') => {
            text.pop();
            1024
        }
        Some(b'm') => {
            text.pop();
            1024 * 1024
        }
        Some(b'g') => {
            text.pop();
            1024 * 1024 * 1024
        }
        _ => 1,
    };
    let number: u64 = text
        .parse()
        .map_err(|_| format!("invalid memory size '{value}'"))?;
    number
        .checked_mul(multiplier)
        .filter(|size| *size > 0)
        .ok_or_else(|| format!("invalid memory size '{value}'"))
}

pub fn build_manifest(config: &QuickConfig) -> Result<Manifest, String> {
    let profile = config.cpu_profile()?;
    let machine = config.machine_name()?;
    let plic_contexts = config
        .smp
        .checked_mul(2)
        .ok_or_else(|| "-smp is too large".to_string())?;

    let mut units = vec![
        unit(
            "dram0",
            "rhetsim-mem-dram",
            json!({ "size": config.memory, "base": DRAM_BASE }),
        ),
        unit(
            "clint0",
            "rhetsim-intc-clint",
            json!({ "num_harts": config.smp, "base": CLINT_BASE }),
        ),
        unit(
            "plic0",
            "rhetsim-intc-plic",
            json!({
                "num_sources": 64,
                "num_contexts": plic_contexts,
                "base": PLIC_BASE,
            }),
        ),
        unit("uart0", "rhetsim-io-uart", json!({})),
    ];

    let mut initiators = Vec::with_capacity(config.smp);
    let cores_per_socket = match config.sockets {
        Some(sockets) if sockets > 0 && config.smp.is_multiple_of(sockets) => {
            Some(config.smp / sockets)
        }
        Some(_) => {
            return Err("-smp sockets must be non-zero and divide the hart count".to_string())
        }
        None => None,
    };
    for index in 0..config.smp {
        let id = format!("rv-core{index}");
        let mut cpu_config = json!({ "mem_base": DRAM_BASE, "cpu_type": profile });
        if let Some(cores_per_socket) = cores_per_socket {
            cpu_config["socket"] = json!(index / cores_per_socket);
        }
        units.push(unit(&id, "rhetsim-cpu-riscv", cpu_config));
        initiators.push(id);
    }

    let mut targets = vec![
        target("dram0", DRAM_BASE, config.memory),
        target("clint0", CLINT_BASE, CLINT_SIZE),
        target("plic0", PLIC_BASE, PLIC_SIZE),
        target("uart0", UART_BASE, UART_SIZE),
    ];
    for (index, disk) in config.virtio_blk.iter().enumerate() {
        let id = format!("virtio-blk{index}");
        let base = crate::VIRTIO_MMIO_FIRST_BASE + index as u64 * rhetsim_virtio::VIRTIO_MMIO_SIZE;
        units.push(unit(
            &id,
            "rhetsim-io-virtio-blk",
            json!({
                "disk": disk,
                "base": base,
                "irq": crate::VIRTIO_MMIO_FIRST_IRQ + index as u32,
            }),
        ));
        targets.push(target(&id, base, rhetsim_virtio::VIRTIO_MMIO_SIZE));
    }

    let buses = vec![BusDesc::Mem {
        id: "sys-bus".to_string(),
        overlap: false,
        initiators,
        targets,
    }];

    Ok(Manifest {
        name: machine.to_string(),
        templates: Vec::new(),
        units,
        buses,
        boot: BootDesc {
            firmware: config.firmware.clone(),
            kernel: config.kernel.clone(),
            initrd: config.initrd.clone(),
            dtb: None,
            append: config.append.clone(),
            ..BootDesc::default()
        },
    })
}

fn unit(id: &str, kind: &str, config: serde_json::Value) -> UnitDesc {
    UnitDesc {
        id: id.to_string(),
        kind: kind.to_string(),
        template: None,
        backend: Default::default(),
        timing: Default::default(),
        fidelity: None,
        config,
        sub_units: Vec::new(),
        count: None,
        depends_on: Vec::new(),
    }
}

fn target(unit: &str, base: u64, size: u64) -> MemTargetDesc {
    MemTargetDesc {
        unit: unit.to_string(),
        base,
        size: Some(size),
        visible_to: None,
    }
}

fn validate_external_dtb(
    manifest: &Manifest,
    fdt: &Fdt,
    config: &QuickConfig,
) -> Result<(), String> {
    let cpus = count_cpu_nodes(fdt);
    if cpus != config.smp {
        return Err(format!(
            "external DTB describes {cpus} CPUs but -smp is {}",
            config.smp
        ));
    }

    let expected = manifest_dram_size(manifest)?;
    let actual = fdt_memory_size(fdt)?;
    if actual != expected {
        return Err(format!(
            "external DTB memory is {} MiB but -m is {} MiB",
            actual / (1024 * 1024),
            expected / (1024 * 1024)
        ));
    }

    if config.initrd.is_some() {
        let chosen = fdt
            .find("/chosen")
            .ok_or_else(|| "external DTB has no /chosen node".to_string())?;
        if chosen.property("linux,initrd-start").is_none()
            || chosen.property("linux,initrd-end").is_none()
        {
            return Err(
                "external DTB lacks /chosen linux,initrd-start/end; rebuild it or omit -initrd"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn manifest_dram_size(manifest: &Manifest) -> Result<u64, String> {
    let drams: std::collections::HashSet<&str> = manifest
        .units
        .iter()
        .filter(|unit| unit.kind == "rhetsim-mem-dram")
        .map(|unit| unit.id.as_str())
        .collect();
    let mut total = 0u64;
    for bus in &manifest.buses {
        if let BusDesc::Mem { targets, .. } = bus {
            for target in targets {
                if drams.contains(target.unit.as_str()) {
                    let size = target
                        .size
                        .ok_or_else(|| format!("DRAM target '{}' has no size", target.unit))?;
                    total = total
                        .checked_add(size)
                        .ok_or_else(|| "DRAM size overflow".to_string())?;
                }
            }
        }
    }
    if total == 0 {
        return Err("manifest has no sized DRAM target".to_string());
    }
    Ok(total)
}

fn fdt_memory_size(fdt: &Fdt) -> Result<u64, String> {
    let address_cells = fdt
        .root
        .cells("#address-cells")
        .and_then(|cells| cells.first().copied())
        .unwrap_or(2) as usize;
    let size_cells = fdt
        .root
        .cells("#size-cells")
        .and_then(|cells| cells.first().copied())
        .unwrap_or(2) as usize;
    let stride = address_cells + size_cells;
    if stride == 0 {
        return Err("DTB declares zero address/size cells".to_string());
    }

    let mut total = 0u64;
    let mut found = false;
    for node in &fdt.root.children {
        if !node.name.starts_with("memory@") {
            continue;
        }
        let Some(reg) = node.cells("reg") else {
            continue;
        };
        for chunk in reg.chunks(stride) {
            if chunk.len() < stride {
                break;
            }
            let size = cells_to_u64(&chunk[address_cells..])?;
            total = total
                .checked_add(size)
                .ok_or_else(|| "DTB memory size overflow".to_string())?;
            found = true;
        }
    }
    if !found {
        return Err("external DTB has no /memory node".to_string());
    }
    Ok(total)
}

fn cells_to_u64(cells: &[u32]) -> Result<u64, String> {
    match cells.len() {
        1 => Ok(cells[0] as u64),
        2 => Ok(((cells[0] as u64) << 32) | cells[1] as u64),
        other => Err(format!("unsupported cell count {other}")),
    }
}

pub fn run(args: &[String], diag: &crate::logging::Options) {
    if let Err(error) = try_run(args, diag) {
        eprintln!("rhetsim-cli: {error}");
        std::process::exit(2);
    }
}

fn try_run(args: &[String], diag: &crate::logging::Options) -> Result<(), String> {
    let config = parse(args)?;
    #[cfg(target_arch = "x86_64")]
    {
        if config.machine == "x86-kvm" {
            return crate::x86::run(&config, args);
        }
    }
    let model = config.machine_name()?;
    let mut manifest = build_manifest(&config)?;
    let mut temp_dtb: Option<TempDtb> = None;
    let mut runtime_dtb = false;

    if let Some(path) = &config.dtb {
        let bytes = std::fs::read(path).map_err(|error| format!("read DTB '{path}': {error}"))?;
        let bytes = if let Some(append) = &config.append {
            rhetsim_fdt::patch_chosen_bytes(
                &bytes,
                &ChosenPatch {
                    bootargs: Some(append.clone()),
                    initrd: None,
                },
            )
            .map_err(|error| format!("patch DTB '{path}': {error}"))?
        } else {
            bytes
        };

        let fdt = Fdt::parse(&bytes).map_err(|error| format!("parse DTB '{path}': {error}"))?;
        if config.print_dtb {
            print!("{}", fdt.to_dts());
        }
        if !config.print_manifest && !config.print_dtb {
            validate_external_dtb(&manifest, &fdt, &config)?;
        }
        if let Some(out) = &config.dtb_out {
            std::fs::write(out, &bytes).map_err(|error| format!("write DTB '{out}': {error}"))?;
            manifest.boot.dtb = Some(out.clone());
        } else if config.append.is_some() {
            let temp = TempDtb::write(&bytes)?;
            manifest.boot.dtb = Some(temp.path().to_string_lossy().into_owned());
            temp_dtb = Some(temp);
            runtime_dtb = true;
        } else {
            manifest.boot.dtb = Some(path.clone());
        }
    } else {
        runtime_dtb = true;
        let options = DtbOptions {
            model: format!("rhetsim,{model}"),
            compatible: "riscv-virtio".to_string(),
            bootargs: Some(
                config
                    .append
                    .clone()
                    .unwrap_or_else(|| DEFAULT_BOOTARGS.to_string()),
            ),
            initrd: None,
            ..DtbOptions::default()
        };
        let builder = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .map_err(|error| format!("build DTB: {error}"))?
            .options(options);
        let tree = builder
            .build_tree()
            .map_err(|error| format!("build DTB: {error}"))?;
        let bytes = tree
            .to_bytes()
            .map_err(|error| format!("serialize DTB: {error}"))?;

        if config.print_dtb {
            print!("{}", tree.to_dts());
        }
        if let Some(out) = &config.dtb_out {
            std::fs::write(out, &bytes).map_err(|error| format!("write DTB '{out}': {error}"))?;
            manifest.boot.dtb = Some(out.clone());
        } else if !config.print_manifest && !config.print_dtb {
            let temp = TempDtb::write(&bytes)?;
            manifest.boot.dtb = Some(temp.path().to_string_lossy().into_owned());
            temp_dtb = Some(temp);
        } else {
            manifest.boot.dtb = Some("<generated>".to_string());
        }
    }

    if config.print_manifest {
        if config.dtb_out.is_none() && runtime_dtb {
            eprintln!("# note: boot.dtb is materialized at runtime; use --dtb-out to write it");
        }
        let toml = rhetsim_manifest::loader::to_toml(&manifest)
            .map_err(|error| format!("serialize manifest: {error}"))?;
        print!("{toml}");
    }
    if config.print_manifest || config.print_dtb {
        drop(temp_dtb);
        return Ok(());
    }

    if manifest.boot.firmware.is_none() {
        return Err("quick mode requires -bios/-firmware".to_string());
    }
    if manifest.boot.kernel.is_none() {
        return Err("quick mode requires -kernel".to_string());
    }

    let interactive = !config.nographic && !args.iter().any(|arg| arg == "--batch");
    let max_steps = if interactive {
        u64::MAX
    } else {
        crate::parse_opt(args, "--steps", 100_000_000)
    };
    let timeline_output = crate::timeline::from_args(args);
    crate::boot_riscv_linux(
        &manifest,
        Path::new("."),
        args,
        max_steps,
        interactive,
        diag,
        timeline_output.as_ref(),
    );
    drop(temp_dtb);
    Ok(())
}

struct TempDtb {
    path: PathBuf,
}

impl TempDtb {
    fn write(bytes: &[u8]) -> Result<Self, String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("rhetsim-quick-{}-{stamp}.dtb", std::process::id()));
        std::fs::write(&path, bytes)
            .map_err(|error| format!("write {}: {error}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDtb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("64M").unwrap(), 64 * 1024 * 1024);
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("65536K").unwrap(), 64 * 1024 * 1024);
        assert_eq!(parse_size("1048576").unwrap(), 1024 * 1024);
        assert!(parse_size("0").is_err());
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn parses_quick_flags() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "advanced".to_string(),
            "-m".to_string(),
            "128M".to_string(),
            "-smp=4".to_string(),
            "-kernel".to_string(),
            "Image".to_string(),
            "-bios".to_string(),
            "fw_jump.bin".to_string(),
            "-nographic".to_string(),
            "--dtb-out".to_string(),
            "out.dtb".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert_eq!(config.machine, "advanced");
        assert_eq!(config.memory, 128 * 1024 * 1024);
        assert_eq!(config.smp, 4);
        assert_eq!(config.kernel.as_deref(), Some("Image"));
        assert_eq!(config.firmware.as_deref(), Some("fw_jump.bin"));
        assert!(config.nographic);
        assert_eq!(config.dtb_out.as_deref(), Some("out.dtb"));
        assert_eq!(config.cpu_profile().unwrap(), "rhetsim-rv64-advanced");
    }

    #[test]
    fn parses_virtio_blk_flags() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "advanced".to_string(),
            "--virtio-blk".to_string(),
            "disk.img".to_string(),
            "--virtio-blk=other.qcow2".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert_eq!(config.virtio_blk, vec!["disk.img", "other.qcow2"]);
    }

    #[test]
    fn manifest_attaches_virtio_blk_units() {
        let config = QuickConfig {
            virtio_blk: vec!["disk.img".to_string()],
            memory: 512 * 1024 * 1024,
            ..QuickConfig::default()
        };
        let manifest = build_manifest(&config).expect("manifest");
        let unit = manifest
            .units
            .iter()
            .find(|unit| unit.kind == "rhetsim-io-virtio-blk")
            .expect("virtio-blk unit");
        assert_eq!(unit.config["disk"], "disk.img");
        assert_eq!(unit.config["irq"], 1);
        let target = manifest
            .buses
            .iter()
            .find_map(|bus| match bus {
                BusDesc::Mem { targets, .. } => {
                    targets.iter().find(|target| target.unit == unit.id)
                }
                _ => None,
            })
            .expect("bus target");
        assert_eq!(target.base, crate::VIRTIO_MMIO_FIRST_BASE);
    }

    #[test]
    fn parses_inner_os_flags() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "x86-kvm".to_string(),
            "-kernel".to_string(),
            "bzImage".to_string(),
            "--riscv-soc".to_string(),
            "--inner-os".to_string(),
            "bundle".to_string(),
            "--inner-uart-log=bundle.log".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert_eq!(config.inner_os.as_deref(), Some("bundle"));
        assert_eq!(config.inner_uart_log.as_deref(), Some("bundle.log"));
    }

    #[test]
    fn parses_riscv_soc_virtio_blk() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "x86-kvm".to_string(),
            "-kernel".to_string(),
            "bzImage".to_string(),
            "--riscv-soc".to_string(),
            "--riscv-soc-virtio-blk".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert!(config.riscv_soc_virtio_blk);
    }

    #[test]
    fn parses_inner_uart_input() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "x86-kvm".to_string(),
            "-kernel".to_string(),
            "bzImage".to_string(),
            "--riscv-soc".to_string(),
            "--inner-os".to_string(),
            "bundle".to_string(),
            "--inner-uart-input".to_string(),
            "run/inner-uart.in".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert_eq!(
            config.inner_uart_input.as_deref(),
            Some("run/inner-uart.in")
        );
    }

    #[test]
    fn parses_riscv_soc_vdpa() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "x86-kvm".to_string(),
            "-kernel".to_string(),
            "bzImage".to_string(),
            "--riscv-soc".to_string(),
            "--inner-os".to_string(),
            "bundle".to_string(),
            "--riscv-soc-vdpa".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert!(config.riscv_soc_vdpa);
    }

    #[test]
    fn parses_riscv_soc_virtio_inner() {
        let args = vec![
            "rhetsim-cli".to_string(),
            "-machine".to_string(),
            "x86-kvm".to_string(),
            "-kernel".to_string(),
            "bzImage".to_string(),
            "--riscv-soc".to_string(),
            "--inner-os".to_string(),
            "bundle".to_string(),
            "--riscv-soc-virtio-inner".to_string(),
        ];
        let config = parse(&args).expect("parse");
        assert!(config.riscv_soc_virtio_inner);
    }

    #[test]
    fn builds_default_manifest() {
        let config = QuickConfig::default();
        let manifest = build_manifest(&config).expect("build");
        assert_eq!(manifest.name, "riscv-virt");
        assert_eq!(
            manifest
                .units
                .iter()
                .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
                .count(),
            2
        );
        let mem = manifest
            .buses
            .iter()
            .find_map(|bus| match bus {
                BusDesc::Mem { targets, .. } => Some(targets),
                _ => None,
            })
            .expect("mem bus");
        assert_eq!(mem.len(), 4);
        assert_eq!(mem[0].size, Some(64 * 1024 * 1024));
    }

    #[test]
    fn validates_external_dtb_against_overrides() {
        let config = QuickConfig::default();
        let manifest = build_manifest(&config).expect("build");
        let tree = DtbBuilder::new(&manifest, &RiscvProfileSource)
            .expect("builder")
            .options(DtbOptions {
                model: "rhetsim,riscv-virt".to_string(),
                compatible: "riscv-virtio".to_string(),
                bootargs: Some(DEFAULT_BOOTARGS.to_string()),
                ..DtbOptions::default()
            })
            .build_tree()
            .expect("tree");
        validate_external_dtb(&manifest, &tree, &config).expect("matching DTB");

        let bad_memory = QuickConfig {
            memory: 128 * 1024 * 1024,
            ..QuickConfig::default()
        };
        assert!(validate_external_dtb(
            &build_manifest(&bad_memory).expect("manifest"),
            &tree,
            &bad_memory
        )
        .is_err());

        let bad_smp = QuickConfig {
            smp: 4,
            ..QuickConfig::default()
        };
        assert!(validate_external_dtb(
            &build_manifest(&bad_smp).expect("manifest"),
            &tree,
            &bad_smp
        )
        .is_err());
    }

    #[test]
    fn cpu_aliases_resolve() {
        for (alias, expected) in [
            ("rv64imac", "rhetsim-rv64imac"),
            ("advanced", "rhetsim-rv64-advanced"),
            ("u74", "sifive-u74"),
            ("c908", "thead-c908"),
            ("c908-full", "thead-c908-full"),
            ("c908-v", "thead-c908-v"),
        ] {
            let config = QuickConfig {
                cpu: Some(alias.to_string()),
                ..QuickConfig::default()
            };
            assert_eq!(config.cpu_profile().unwrap(), expected);
        }
    }

    #[test]
    fn parses_smp_with_sockets() {
        assert_eq!(parse_smp("4").unwrap(), (4, None));
        assert_eq!(parse_smp("cpus=4").unwrap(), (4, None));
        assert_eq!(parse_smp("4,sockets=2").unwrap(), (4, Some(2)));
        assert_eq!(parse_smp("cpus=4,sockets=2").unwrap(), (4, Some(2)));
        assert_eq!(parse_smp("4,sockets=1").unwrap(), (4, Some(1)));
        assert!(parse_smp("4,sockets=3").is_err());
        assert!(parse_smp("4,sockets=0").is_err());
        assert!(parse_smp("4,sockets=2,sockets=1").is_err());
        assert!(parse_smp("4,sockets=2,cores=2").is_err());
        assert!(parse_smp("4,bogus=2").is_err());
        assert!(parse_smp("0").is_err());
    }

    #[test]
    fn assigns_sockets_in_manifest() {
        let config = parse(&[
            "rhetsim-cli".to_string(),
            "-smp".to_string(),
            "4,sockets=2".to_string(),
        ])
        .expect("parse");
        assert_eq!(config.sockets, Some(2));
        let manifest = build_manifest(&config).expect("build");
        let cpu_sockets: Vec<u64> = manifest
            .units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .map(|unit| unit.config["socket"].as_u64().expect("socket"))
            .collect();
        assert_eq!(cpu_sockets, vec![0, 0, 1, 1]);
    }

    #[test]
    fn default_manifest_has_no_socket_config() {
        let manifest = build_manifest(&QuickConfig::default()).expect("build");
        assert!(manifest
            .units
            .iter()
            .filter(|unit| unit.kind == "rhetsim-cpu-riscv")
            .all(|unit| unit.config.get("socket").is_none()));
    }
}
