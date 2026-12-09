//! Manifest-mode x86 KVM unit construction.
//!
//! `[[units]] kind = "rhetsim-cpu-x86"` accepts either a flat payload or a
//! Linux bzImage in `config.payload` (or `config.kernel`). bzImages use the
//! 32-bit boot protocol with the in-kernel irqchip/PIT and ACPI; `config.vcpus`
//! selects SMP.

use crate::bzimage::{BzImage, BzImageOptions};
use crate::{CpuMode, InnerOsBundle, KvmCpu};
use crate::{DEBUG_EXIT_PORT, DEFAULT_BZIMAGE_CMDLINE, DEFAULT_BZIMAGE_MEMORY};
use rhetsim_component::ComponentBuildCtx;
use rhetsim_core::backend::execution::BackendKind;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::function_reset::{FunctionResetLookup, FunctionResetSink};
use rhetsim_core::time::TimelineHandle;
use rhetsim_core::unit::Unit;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::info;

/// The fields of a manifest unit that x86 construction needs.
struct UnitSpec<'a> {
    id: String,
    config: &'a serde_json::Value,
    backend: BackendKind,
}

/// Whether one x86 unit configuration boots Linux (a firmware image or a
/// bzImage).
///
/// The CLI uses this to pick scheduler defaults suitable for a Linux boot
/// (a bzImage needs seconds of guest time, not the flat-payload defaults).
pub fn config_boots_linux(config: &serde_json::Value, manifest_dir: &Path) -> bool {
    if config_str(config, &["firmware", "ovmf", "ovmf_fd"]).is_some() {
        return true;
    }
    let Some(path) = config_str(config, &["payload", "kernel"]) else {
        return false;
    };
    let mut header = [0u8; 0x210];
    std::fs::File::open(resolve(manifest_dir, path))
        .and_then(|mut file| file.read_exact(&mut header))
        .map(|()| BzImage::is_bzimage(&header))
        .unwrap_or(false)
}

/// Build one `rhetsim-cpu-x86` unit from a component build context.
pub fn create(ctx: &ComponentBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    let desc = UnitSpec {
        id: ctx.id.to_string(),
        config: ctx.config,
        backend: ctx.backend,
    };
    create_impl(
        &desc,
        ctx.manifest_dir,
        ctx.mem_bus.clone(),
        ctx.function_reset.clone(),
        ctx.timeline.as_ref(),
    )
    .map_err(OmniError::InvalidConfig)
}

fn create_impl(
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
    bus: Option<Arc<MemBus>>,
    function_reset: Option<Arc<dyn FunctionResetLookup>>,
    timeline: Option<&TimelineHandle>,
) -> Result<Box<dyn Unit>, String> {
    if desc.backend != BackendKind::Kvm {
        return Err(format!("x86 CPU '{}' requires backend = \"kvm\"", desc.id));
    }
    if !KvmCpu::available() {
        return Err(format!("x86 CPU '{}': /dev/kvm is not available", desc.id));
    }
    if let Some(path) = config_str(desc.config, &["firmware", "ovmf", "ovmf_fd"]) {
        return create_firmware(desc, manifest_dir, bus, path, function_reset, timeline);
    }
    let image_path = config_str(desc.config, &["payload", "kernel"]).ok_or_else(|| {
        format!(
            "x86 CPU '{}' requires config.payload (flat image or bzImage)",
            desc.id
        )
    })?;
    let image_path = resolve(manifest_dir, image_path);
    let image = std::fs::read(&image_path)
        .map_err(|error| format!("read x86 payload '{}': {error}", image_path.display()))?;

    if BzImage::is_bzimage(&image) {
        create_bzimage(desc, manifest_dir, bus, &image, function_reset, timeline)
    } else {
        create_flat(desc, bus, &image, function_reset, timeline)
    }
}

/// RISC-V SoC endpoint options shared by bzImage and firmware boots.
struct RiscvSocOptions {
    enabled: bool,
    virtio_inner: bool,
    virtio_blk: bool,
    iommu: bool,
    inner_os: Option<String>,
    inner_uart_log: Option<String>,
    inner_uart_input: Option<String>,
    firmware: Option<String>,
    vf_net: Option<crate::NetBackendKind>,
    flr_boundary: Option<String>,
}

fn parse_riscv_soc(desc: &UnitSpec<'_>) -> Result<RiscvSocOptions, String> {
    let enabled = config_bool(desc.config, &["riscv_soc"]).unwrap_or(false);
    let vdpa = config_bool(desc.config, &["riscv_soc_vdpa"]).unwrap_or(false);
    let virtio_inner =
        config_bool(desc.config, &["riscv_soc_virtio_inner"]).unwrap_or(false) || vdpa;
    let virtio_blk =
        config_bool(desc.config, &["riscv_soc_virtio_blk"]).unwrap_or(false) || virtio_inner;
    let iommu = config_bool(desc.config, &["riscv_soc_iommu"]).unwrap_or(false) || vdpa;
    let inner_os = config_str(desc.config, &["riscv_soc_inner_os"]).map(str::to_string);
    let inner_uart_log = config_str(desc.config, &["riscv_soc_inner_uart_log"]).map(str::to_string);
    let inner_uart_input =
        config_str(desc.config, &["riscv_soc_inner_uart_input"]).map(str::to_string);
    let firmware = config_str(desc.config, &["riscv_soc_firmware"]).map(str::to_string);
    let flr_boundary = config_str(desc.config, &["riscv_soc_flr_boundary"]).map(str::to_string);
    let vf_net = config_str(desc.config, &["riscv_soc_vf_net"])
        .map(|value| {
            crate::NetBackendKind::parse(value).ok_or_else(|| {
                format!(
                    "x86 CPU '{}': invalid riscv_soc_vf_net '{value}' (null, loopback, user/slirp, tap, socket-*)",
                    desc.id
                )
            })
        })
        .transpose()?;
    if !enabled
        && (inner_os.is_some()
            || inner_uart_log.is_some()
            || firmware.is_some()
            || virtio_blk
            || virtio_inner
            || iommu
            || vdpa
            || vf_net.is_some()
            || flr_boundary.is_some())
    {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_inner_os/riscv_soc_inner_uart_log/riscv_soc_firmware/riscv_soc_virtio_blk/riscv_soc_virtio_inner/riscv_soc_iommu/riscv_soc_vdpa/riscv_soc_vf_net/riscv_soc_flr_boundary require riscv_soc = true",
            desc.id
        ));
    }
    if virtio_inner && inner_os.is_none() {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_virtio_inner requires riscv_soc_inner_os",
            desc.id
        ));
    }
    if vdpa && inner_os.is_none() {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_vdpa requires riscv_soc_inner_os",
            desc.id
        ));
    }
    if inner_uart_input.is_some() && inner_os.is_none() {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_inner_uart_input requires riscv_soc_inner_os",
            desc.id
        ));
    }
    if inner_uart_log.is_some() && inner_os.is_none() {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_inner_uart_log requires riscv_soc_inner_os",
            desc.id
        ));
    }
    if iommu && !virtio_blk {
        return Err(format!(
            "x86 CPU '{}': riscv_soc_iommu requires riscv_soc_virtio_blk or riscv_soc_virtio_inner",
            desc.id
        ));
    }
    Ok(RiscvSocOptions {
        enabled,
        virtio_inner,
        virtio_blk,
        iommu,
        inner_os,
        inner_uart_log,
        inner_uart_input,
        firmware,
        vf_net,
        flr_boundary,
    })
}

fn resolve_flr_sink(
    desc: &UnitSpec<'_>,
    options: &RiscvSocOptions,
    function_reset: Option<&Arc<dyn FunctionResetLookup>>,
) -> Result<Option<Arc<dyn FunctionResetSink>>, String> {
    let Some(id) = options.flr_boundary.as_deref() else {
        return Ok(None);
    };
    let lookup = function_reset.ok_or_else(|| {
        format!(
            "x86 CPU '{}': riscv_soc_flr_boundary '{id}' requires platform function-reset routing",
            desc.id
        )
    })?;
    lookup.function_reset(id).map(Some).ok_or_else(|| {
        format!(
            "x86 CPU '{}': riscv_soc_flr_boundary '{id}' is not a pcie_function boundary",
            desc.id
        )
    })
}

fn attach_riscv_soc(
    cpu: &mut KvmCpu,
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
    options: &RiscvSocOptions,
) -> Result<(), String> {
    if !options.enabled {
        return Ok(());
    }
    cpu.set_riscv_soc_vf_net(options.vf_net.clone());
    if let Some(path) = &options.inner_uart_input {
        cpu.set_riscv_inner_uart_input(Some(resolve(manifest_dir, path)));
    }
    let firmware_path = options
        .firmware
        .as_deref()
        .map(|path| resolve(manifest_dir, path))
        .or_else(|| std::env::var_os("RHETSIM_RISCV_SOC_FIRMWARE").map(PathBuf::from));
    if let Some(path) = firmware_path {
        let data = std::fs::read(&path).map_err(|error| {
            format!(
                "x86 CPU '{}': read RISC-V SoC firmware '{}': {error}",
                desc.id,
                path.display()
            )
        })?;
        cpu.set_riscv_soc_firmware(Some(Arc::new(data)));
    }
    if let Some(dir) = &options.inner_os {
        let dir = resolve(manifest_dir, dir);
        let bundle = Arc::new(InnerOsBundle::load(&dir).map_err(|error| {
            format!(
                "x86 CPU '{}': inner OS bundle '{}': {error}",
                desc.id,
                dir.display()
            )
        })?);
        let uart_log = options
            .inner_uart_log
            .as_deref()
            .map(|path| resolve(manifest_dir, path));
        if options.virtio_inner {
            cpu.add_riscv_soc_with_inner_os_and_virtio_inner(bundle, uart_log)
                .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
        } else if options.virtio_blk {
            cpu.add_riscv_soc_with_inner_os_and_virtio_blk(bundle, uart_log)
                .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
        } else {
            cpu.add_riscv_soc_with_inner_os(bundle, uart_log)
                .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
        }
    } else if options.virtio_blk {
        cpu.add_riscv_soc_with_virtio_blk()
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    } else {
        cpu.add_riscv_soc()
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    }
    Ok(())
}

fn create_bzimage(
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
    bus: Option<Arc<MemBus>>,
    image: &[u8],
    function_reset: Option<Arc<dyn FunctionResetLookup>>,
    timeline: Option<&TimelineHandle>,
) -> Result<Box<dyn Unit>, String> {
    for key in ["mode", "load_addr", "entry", "stack"] {
        if desc.config.get(key).is_some() {
            return Err(format!(
                "x86 CPU '{}': config.{key} is not applicable to bzImage boot",
                desc.id
            ));
        }
    }

    let vcpus = config_usize(desc.config, &["vcpus", "cpu_count", "smp"]).unwrap_or(1);
    if !(1..=64).contains(&vcpus) {
        return Err(format!(
            "x86 CPU '{}': vcpus must be between 1 and 64, got {vcpus}",
            desc.id
        ));
    }
    let memory =
        config_usize(desc.config, &["memory_size"]).unwrap_or(DEFAULT_BZIMAGE_MEMORY as usize);
    let cmdline =
        config_str(desc.config, &["cmdline", "append"]).unwrap_or(DEFAULT_BZIMAGE_CMDLINE);
    let initrd = match config_str(desc.config, &["initrd"]) {
        Some(path) => {
            let path = resolve(manifest_dir, path);
            let data = std::fs::read(&path)
                .map_err(|error| format!("read x86 initrd '{}': {error}", path.display()))?;
            Some(data)
        }
        None => None,
    };
    let acpi = config_bool(desc.config, &["acpi"]).unwrap_or(true);
    let riscv_soc = parse_riscv_soc(desc)?;
    let flr_sink = resolve_flr_sink(desc, &riscv_soc, function_reset.as_ref())?;
    let virtio_iommu = config_bool(desc.config, &["virtio_iommu"]).unwrap_or(false);
    if virtio_iommu && riscv_soc.iommu {
        return Err(format!(
            "x86 CPU '{}': virtio_iommu and riscv_soc_iommu are mutually exclusive",
            desc.id
        ));
    }
    if virtio_iommu && !acpi {
        return Err(format!(
            "x86 CPU '{}': virtio_iommu requires acpi = true",
            desc.id
        ));
    }

    let bzimage =
        BzImage::parse(image).map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    let mut cpu = if vcpus > 1 {
        KvmCpu::new_with_irqchip_smp(&desc.id, memory, CpuMode::Protected32, vcpus)
    } else {
        KvmCpu::new_with_irqchip(&desc.id, memory, CpuMode::Protected32)
    }
    .map_err(|error| error.to_string())?;
    attach_timeline(&mut cpu, timeline);
    cpu.set_riscv_soc_flr_sink(flr_sink);
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);
    let viot_iommu_bdf = if riscv_soc.iommu {
        Some(
            cpu.add_virtio_iommu()
                .map_err(|error| format!("x86 CPU '{}': virtio-iommu: {error}", desc.id))?,
        )
    } else if virtio_iommu {
        // Attach the boot disks first: the firmware does not drive the
        // IOMMU, so they must stay outside the VIOT range.
        attach_virtio_disks(&mut cpu, desc, manifest_dir)?;
        Some(
            cpu.add_virtio_iommu_for_virtio()
                .map_err(|error| format!("x86 CPU '{}': virtio-iommu: {error}", desc.id))?,
        )
    } else {
        None
    };
    let boot = bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline,
                initrd: initrd.as_deref(),
                cpu_count: vcpus,
                acpi,
                viot_iommu_bdf,
            },
        )
        .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;

    if virtio_iommu {
        attach_virtio_rest(&mut cpu, desc)?;
    } else {
        attach_virtio_devices(&mut cpu, desc, manifest_dir)?;
    }
    attach_riscv_soc(&mut cpu, desc, manifest_dir, &riscv_soc)?;

    let console = config_bool(desc.config, &["console"]).unwrap_or(true);
    cpu.set_console(console);
    if console {
        cpu.spawn_serial_input();
    }
    if let Some(bus) = bus {
        cpu.set_bus(bus);
    }
    info!(
        target: "x86-kvm",
        "bzImage '{}': {} vCPU(s), {} MiB, entry {:#x}, acpi={}, initrd={}",
        desc.id,
        vcpus,
        memory / (1024 * 1024),
        boot.entry,
        acpi,
        boot.initrd
            .map(|(addr, size)| format!("{addr:#x}+{size:#x}"))
            .unwrap_or_else(|| "none".to_string())
    );
    Ok(Box::new(cpu))
}

/// Attach the virtio block disks and apply the I/O exit budget.
///
/// Disks are attached before any virtio-iommu so firmware boots (which do not
/// drive the IOMMU) keep the boot disk outside the VIOT range.
fn attach_virtio_disks(
    cpu: &mut KvmCpu,
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
) -> Result<(), String> {
    if let Some(value) = desc
        .config
        .get("max_exits")
        .and_then(|value| value.as_u64())
    {
        cpu.set_max_exits(value);
    }
    if let Some(paths) = config_str_list(desc.config, &["virtio_blk", "disk"])? {
        for path in paths {
            let path = resolve(manifest_dir, path);
            cpu.add_virtio_blk_file(&path)
                .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
        }
    }
    Ok(())
}

/// Attach the virtio console, RNG and network devices.
fn attach_virtio_rest(cpu: &mut KvmCpu, desc: &UnitSpec<'_>) -> Result<(), String> {
    if config_bool(desc.config, &["virtio_console"]).unwrap_or(false) {
        cpu.add_virtio_console()
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    }
    if config_bool(desc.config, &["virtio_rng"]).unwrap_or(false) {
        cpu.add_virtio_rng()
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    }
    let net_setting = config_str(desc.config, &["virtio_net"]);
    let net_enabled =
        config_bool(desc.config, &["virtio_net", "net"]).unwrap_or(false) || net_setting.is_some();
    if net_enabled {
        let backend = config_str(desc.config, &["net_backend"])
            .or_else(|| net_setting.filter(|value| *value != "true"))
            .unwrap_or("null");
        let kind = crate::NetBackendKind::parse(backend).ok_or_else(|| {
            format!(
                "x86 CPU '{}': unknown net backend '{backend}' (expected null, loopback, user, \
                 socket-connect:HOST:PORT, socket-listen:HOST:PORT or tap[:NAME])",
                desc.id
            )
        })?;
        cpu.add_virtio_net_with_backend(kind)
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    } else if config_str(desc.config, &["net_backend"]).is_some() {
        return Err(format!(
            "x86 CPU '{}': config.net_backend requires config.virtio_net",
            desc.id
        ));
    }
    Ok(())
}

/// Attach the virtio devices shared by bzImage and firmware boots.
fn attach_virtio_devices(
    cpu: &mut KvmCpu,
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
) -> Result<(), String> {
    attach_virtio_disks(cpu, desc, manifest_dir)?;
    attach_virtio_rest(cpu, desc)
}

/// Build a VM that starts at the x86 reset vector with a firmware flash image.
fn create_firmware(
    desc: &UnitSpec<'_>,
    manifest_dir: &Path,
    bus: Option<Arc<MemBus>>,
    path: &str,
    function_reset: Option<Arc<dyn FunctionResetLookup>>,
    timeline: Option<&TimelineHandle>,
) -> Result<Box<dyn Unit>, String> {
    let vcpus = config_usize(desc.config, &["vcpus", "cpu_count", "smp"]).unwrap_or(1);
    if !(1..=64).contains(&vcpus) {
        return Err(format!(
            "x86 CPU '{}': vcpus must be between 1 and 64, got {vcpus}",
            desc.id
        ));
    }
    let memory =
        config_usize(desc.config, &["memory_size"]).unwrap_or(DEFAULT_BZIMAGE_MEMORY as usize);
    let path = resolve(manifest_dir, path);
    let firmware = std::fs::read(&path).map_err(|error| {
        format!(
            "x86 CPU '{}': read firmware '{}': {error}",
            desc.id,
            path.display()
        )
    })?;
    let virtio_iommu = config_bool(desc.config, &["virtio_iommu"]).unwrap_or(false);
    let riscv_soc = parse_riscv_soc(desc)?;
    let flr_sink = resolve_flr_sink(desc, &riscv_soc, function_reset.as_ref())?;
    if virtio_iommu && riscv_soc.iommu {
        return Err(format!(
            "x86 CPU '{}': virtio_iommu and riscv_soc_iommu are mutually exclusive",
            desc.id
        ));
    }
    let mut cpu = KvmCpu::new_with_irqchip_firmware(&desc.id, memory, vcpus, &firmware)
        .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    attach_timeline(&mut cpu, timeline);
    cpu.set_riscv_soc_flr_sink(flr_sink);
    if virtio_iommu {
        // The boot disk must stay outside the IOMMU: OVMF does not drive it.
        attach_virtio_disks(&mut cpu, desc, manifest_dir)?;
        let bdf = cpu
            .add_virtio_iommu_for_virtio()
            .map_err(|error| format!("x86 CPU '{}': virtio-iommu: {error}", desc.id))?;
        // Republish the fw_cfg ACPI tables now that the VIOT entry has a BDF.
        cpu.enable_fw_cfg(vcpus, Some(bdf))
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
        attach_virtio_rest(&mut cpu, desc)?;
    } else {
        attach_virtio_devices(&mut cpu, desc, manifest_dir)?;
    }
    if riscv_soc.iommu {
        let bdf = cpu
            .add_virtio_iommu()
            .map_err(|error| format!("x86 CPU '{}': virtio-iommu: {error}", desc.id))?;
        cpu.enable_fw_cfg(vcpus, Some(bdf))
            .map_err(|error| format!("x86 CPU '{}': {error}", desc.id))?;
    }
    attach_riscv_soc(&mut cpu, desc, manifest_dir, &riscv_soc)?;
    let console = config_bool(desc.config, &["console"]).unwrap_or(true);
    cpu.set_console(console);
    if console {
        cpu.spawn_serial_input();
    }
    if let Some(bus) = bus {
        cpu.set_bus(bus);
    }
    info!(
        target: "x86-kvm",
        "firmware '{}': {} vCPU(s), {} MiB, reset vector, image {} bytes",
        desc.id,
        vcpus,
        memory / (1024 * 1024),
        firmware.len()
    );
    Ok(Box::new(cpu))
}

fn create_flat(
    desc: &UnitSpec<'_>,
    bus: Option<Arc<MemBus>>,
    image: &[u8],
    _function_reset: Option<Arc<dyn FunctionResetLookup>>,
    timeline: Option<&TimelineHandle>,
) -> Result<Box<dyn Unit>, String> {
    for key in ["initrd", "cmdline", "append"] {
        if desc.config.get(key).is_some() {
            return Err(format!(
                "x86 CPU '{}': config.{key} is only valid for a bzImage",
                desc.id
            ));
        }
    }
    let vcpus = config_usize(desc.config, &["vcpus", "cpu_count", "smp"]).unwrap_or(1);
    if vcpus != 1 {
        return Err(format!(
            "x86 CPU '{}': vcpus applies to bzImage boot; flat payloads run one vCPU",
            desc.id
        ));
    }

    let memory_size = config_usize(desc.config, &["memory_size"]).unwrap_or(16 * 1024 * 1024);
    let load_addr = config_u64(desc.config, "load_addr", 0x1000);
    let entry = config_u64(desc.config, "entry", load_addr);
    let stack = config_u64(desc.config, "stack", 0x8000);
    let mode = match desc.config.get("mode").and_then(|value| value.as_str()) {
        None | Some("real16") | Some("real") => CpuMode::Real16,
        Some("protected32") | Some("prot32") | Some("p32") => CpuMode::Protected32,
        Some("long64") | Some("long") | Some("lm64") => CpuMode::Long64,
        Some(other) => {
            return Err(format!(
                "x86 CPU '{}': unknown mode '{other}' (expected real16, protected32 or long64)",
                desc.id
            ))
        }
    };

    let load_end = load_addr
        .checked_add(image.len() as u64)
        .ok_or_else(|| format!("x86 CPU '{}': payload range overflows", desc.id))?;
    match mode {
        CpuMode::Real16 => {
            if load_addr >= 0x1_0000
                || entry >= 0x1_0000
                || stack >= 0x1_0000
                || load_end > 0x1_0000
            {
                return Err(format!(
                    "x86 CPU '{}': real-mode addresses must stay below 0x10000",
                    desc.id
                ));
            }
        }
        CpuMode::Protected32 => {
            if load_addr >= 0x1_0000_0000 || entry >= 0x1_0000_0000 || stack >= 0x1_0000_0000 {
                return Err(format!(
                    "x86 CPU '{}': protected32 addresses must fit in 32 bits",
                    desc.id
                ));
            }
            if load_end > memory_size as u64 {
                return Err(format!(
                    "x86 CPU '{}': payload exceeds guest memory",
                    desc.id
                ));
            }
            if load_addr < crate::GDT_ADDR + crate::GDT_SIZE && load_end > crate::GDT_ADDR {
                return Err(format!(
                    "x86 CPU '{}': payload overlaps the protected-mode GDT at {:#x}",
                    desc.id,
                    crate::GDT_ADDR
                ));
            }
        }
        CpuMode::Long64 => {
            if memory_size as u64 > 1 << 30 {
                return Err(format!(
                    "x86 CPU '{}': long64 identity map supports at most 1 GiB",
                    desc.id
                ));
            }
            let reserved = crate::long_mode_reserved_start(memory_size);
            if load_addr >= reserved || entry >= reserved || stack >= reserved {
                return Err(format!(
                    "x86 CPU '{}': addresses must stay below {reserved:#x}; the top of guest memory holds the long-mode page tables",
                    desc.id
                ));
            }
            if load_end > reserved {
                return Err(format!(
                    "x86 CPU '{}': payload overlaps the long-mode page tables at {reserved:#x}",
                    desc.id
                ));
            }
            if load_addr < crate::GDT_ADDR + crate::GDT_SIZE && load_end > crate::GDT_ADDR {
                return Err(format!(
                    "x86 CPU '{}': payload overlaps the long-mode GDT at {:#x}",
                    desc.id,
                    crate::GDT_ADDR
                ));
            }
        }
    }
    if entry as usize >= memory_size || stack as usize >= memory_size {
        return Err(format!(
            "x86 CPU '{}': entry/stack lie outside guest memory",
            desc.id
        ));
    }

    let mut cpu =
        KvmCpu::new_with_mode(&desc.id, memory_size, mode).map_err(|error| error.to_string())?;
    attach_timeline(&mut cpu, timeline);
    cpu.load(load_addr, image)
        .map_err(|error| error.to_string())?;
    cpu.set_entry(entry, stack)
        .map_err(|error| error.to_string())?;
    if let Some(bus) = bus {
        cpu.set_bus(bus);
    }
    let console = config_bool(desc.config, &["console"]).unwrap_or(true);
    cpu.set_console(console);
    Ok(Box::new(cpu))
}

fn attach_timeline(cpu: &mut KvmCpu, timeline: Option<&TimelineHandle>) {
    if let Some(timeline) = timeline {
        cpu.set_timeline(timeline.clone());
    }
}

fn resolve(manifest_dir: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        manifest_dir.join(path)
    }
}

fn config_str<'a>(config: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| config.get(*key).and_then(|value| value.as_str()))
}

/// Read a string or an array of strings, for repeatable disk lists.
fn config_str_list<'a>(
    config: &'a serde_json::Value,
    keys: &[&str],
) -> Result<Option<Vec<&'a str>>, String> {
    for key in keys {
        let Some(value) = config.get(*key) else {
            continue;
        };
        return match value {
            serde_json::Value::String(text) => Ok(Some(vec![text.as_str()])),
            serde_json::Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .ok_or_else(|| format!("config.{key} entries must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            _ => Err(format!(
                "config.{key} must be a string or an array of strings"
            )),
        };
    }
    Ok(None)
}

fn config_bool(config: &serde_json::Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| config.get(*key).and_then(|value| value.as_bool()))
}

fn config_usize(config: &serde_json::Value, keys: &[&str]) -> Option<usize> {
    keys.iter().find_map(|key| {
        config
            .get(*key)
            .and_then(|value| value.as_u64())
            .map(|value| value as usize)
    })
}

fn config_u64(config: &serde_json::Value, key: &str, default: u64) -> u64 {
    config
        .get(key)
        .and_then(|value| value.as_u64())
        .unwrap_or(default)
}
