//! x86 KVM quick mode.
//!
//! `-machine x86-kvm` runs either a flat payload or a Linux bzImage on
//! `/dev/kvm` and writes the captured COM1 bytes to stdout (or `--uart-log`).
//! Flat payloads start in 16-bit real mode by default; `--mode protected32`
//! starts them in 32-bit protected mode with flat segments. bzImages use the
//! Linux 32-bit boot protocol and get an in-kernel irqchip + PIT.

use crate::quick::QuickConfig;
use rhetsim_cpu_x86::bzimage::{BzImage, BzImageOptions};
use rhetsim_cpu_x86::{ConsoleFilter, CpuMode, InnerOsBundle, KvmCpu, NetBackendKind, COM1_PORT};
use rhetsim_virtio_console::{spawn_stdin, ConsoleInput};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

pub(crate) const DEFAULT_BZIMAGE_CMDLINE: &str =
    "console=ttyS0 earlycon=uart8250,io,0x3f8,115200n8 nokaslr";
pub(crate) const DEFAULT_BZIMAGE_MEMORY: u64 = 512 * 1024 * 1024;
pub(crate) const DEBUG_EXIT_PORT: u16 = 0xf4;

pub(crate) fn run(config: &QuickConfig, args: &[String]) -> Result<(), String> {
    let timeline_output = crate::timeline::from_args(args);
    if let Some(output) = &timeline_output {
        crate::timeline::record(
            Some(output),
            0,
            rhetsim_core::time::ClockDomain::KvmHost,
            "kvm.start",
            format!(
                "machine=x86-kvm kernel={}",
                config.kernel.as_deref().unwrap_or("-")
            ),
        );
    }
    let bridge = rhetsim_core::time::HostTimeBridge::new(0);
    let result = run_inner(config, args);
    if let Some(output) = &timeline_output {
        let (host_ns, sim_ns) = bridge.observe();
        if let Ok(mut timeline) = output.handle.lock() {
            let _ = timeline.record_observed_domain_sample(
                sim_ns,
                rhetsim_core::time::ClockDomain::KvmHost,
                sim_ns,
                "kvm.stop",
                format!(
                    "host_elapsed_ns={host_ns} sim_ns={sim_ns} ok={}",
                    result.is_ok()
                ),
            );
        }
        crate::timeline::finish(output);
    }
    result
}

/// Attach the process-wide E2 timeline to a KVM CPU (and its inner SoC).
pub(crate) fn attach_timeline(cpu: &mut KvmCpu) {
    if let Some(handle) = crate::timeline::active() {
        cpu.set_timeline(handle);
    }
}

fn run_inner(config: &QuickConfig, args: &[String]) -> Result<(), String> {
    if config.print_manifest || config.print_dtb || config.dtb_out.is_some() {
        return Err("x86-kvm mode does not generate manifests or DTBs".to_string());
    }
    if config.firmware.is_some() {
        return Err("x86-kvm mode does not use -bios/-firmware".to_string());
    }
    if config.dtb.is_some() {
        return Err("x86-kvm mode does not use -dtb".to_string());
    }
    if config.sockets.is_some() {
        return Err("x86-kvm mode does not support sockets yet".to_string());
    }
    if let Some(cpu) = &config.cpu {
        info!(target: "x86-kvm", "ignoring -cpu {cpu}; KVM exposes the host CPU");
    }

    let smp_given = args.iter().any(|arg| {
        arg == "-smp" || arg == "--smp" || arg.starts_with("-smp=") || arg.starts_with("--smp=")
    });
    let harts = if smp_given { config.smp } else { 1 };

    let kernel = config
        .kernel
        .as_ref()
        .ok_or_else(|| "x86-kvm requires -kernel <flat payload|bzImage>".to_string())?;
    let payload =
        std::fs::read(kernel).map_err(|error| format!("read payload '{kernel}': {error}"))?;

    if !KvmCpu::available() {
        return Err("/dev/kvm is not available".to_string());
    }

    let memory_given = args.iter().any(|arg| {
        arg == "-m" || arg == "--memory" || arg.starts_with("-m=") || arg.starts_with("--memory=")
    });
    let memory_u64 = if BzImage::is_bzimage(&payload) && !memory_given {
        DEFAULT_BZIMAGE_MEMORY
    } else {
        config.memory
    };
    let memory = usize::try_from(memory_u64)
        .map_err(|_| format!("guest memory size {memory_u64} does not fit host usize"))?;

    if BzImage::is_bzimage(&payload) {
        return run_bzimage(config, args, &payload, memory, harts);
    }

    if config.initrd.is_some() {
        return Err("x86-kvm flat payloads do not support -initrd".to_string());
    }
    if config.inner_os.is_some() {
        return Err("--inner-os requires a bzImage payload".to_string());
    }
    if config.inner_uart_log.is_some() {
        return Err("--inner-uart-log requires --inner-os".to_string());
    }
    if config.inner_uart_input.is_some() {
        return Err("--inner-uart-input requires --inner-os and a bzImage".to_string());
    }
    if config.riscv_soc_virtio_blk {
        return Err("--riscv-soc-virtio-blk requires --riscv-soc and a bzImage".to_string());
    }
    if config.riscv_soc_virtio_inner {
        return Err(
            "--riscv-soc-virtio-inner requires --riscv-soc, --inner-os and a bzImage".to_string(),
        );
    }
    if config.riscv_soc_iommu {
        return Err("--riscv-soc-iommu requires --riscv-soc, virtio-blk and a bzImage".to_string());
    }
    if config.riscv_soc_vdpa {
        return Err("--riscv-soc-vdpa requires --riscv-soc, --inner-os and a bzImage".to_string());
    }
    if harts != 1 {
        return Err(format!(
            "x86-kvm flat payloads support one vCPU (got -smp {harts}); -smp applies to bzImage boot"
        ));
    }
    if let Some(append) = &config.append {
        info!(target: "x86-kvm", "ignoring -append for a flat payload: {append}");
    }

    let mode = parse_mode(args)?;
    let load_addr = parse_addr(args, "--load-addr", 0x1000)?;
    let entry = parse_addr(args, "--entry", load_addr)?;
    let stack = parse_addr(args, "--stack", 0x8000)?;
    let max_exits = crate::parse_opt(args, "--max-exits", 1_000_000);

    let load_end = load_addr
        .checked_add(payload.len() as u64)
        .ok_or_else(|| "payload load range overflows".to_string())?;
    if entry as usize >= memory || stack as usize >= memory {
        return Err(format!(
            "entry/stack lie outside the {memory}-byte guest memory"
        ));
    }
    match mode {
        CpuMode::Real16 => {
            if load_addr >= 0x1_0000 || entry >= 0x1_0000 || stack >= 0x1_0000 {
                return Err("x86-kvm real-mode addresses must stay below 0x10000".to_string());
            }
            if load_end > 0x1_0000 {
                return Err(format!(
                    "payload ({load_addr:#x}..{load_end:#x}) does not fit the 64 KiB real-mode window"
                ));
            }
        }
        CpuMode::Protected32 => {
            if load_addr >= 0x1_0000_0000 || entry >= 0x1_0000_0000 || stack >= 0x1_0000_0000 {
                return Err("x86-kvm protected32 addresses must fit in 32 bits".to_string());
            }
            if load_end > memory as u64 {
                return Err(format!(
                    "payload ({load_addr:#x}..{load_end:#x}) exceeds the {memory}-byte guest memory"
                ));
            }
            if load_addr < rhetsim_cpu_x86::GDT_ADDR + rhetsim_cpu_x86::GDT_SIZE
                && load_end > rhetsim_cpu_x86::GDT_ADDR
            {
                return Err(format!(
                    "payload overlaps the protected-mode GDT at {:#x}",
                    rhetsim_cpu_x86::GDT_ADDR
                ));
            }
        }
        CpuMode::Long64 => {
            if memory as u64 > 1 << 30 {
                return Err("x86-kvm long64 identity map supports at most 1 GiB".to_string());
            }
            let reserved = rhetsim_cpu_x86::long_mode_reserved_start(memory);
            if load_addr >= reserved || entry >= reserved || stack >= reserved {
                return Err(format!(
                    "x86-kvm long64 addresses must stay below {reserved:#x}; the top of guest memory holds the page tables"
                ));
            }
            if load_end > reserved {
                return Err(format!(
                    "payload ({load_addr:#x}..{load_end:#x}) overlaps the long-mode page tables at {reserved:#x}"
                ));
            }
            if load_addr < rhetsim_cpu_x86::GDT_ADDR + rhetsim_cpu_x86::GDT_SIZE
                && load_end > rhetsim_cpu_x86::GDT_ADDR
            {
                return Err(format!(
                    "payload overlaps the long-mode GDT at {:#x}",
                    rhetsim_cpu_x86::GDT_ADDR
                ));
            }
        }
    }

    let mut cpu = KvmCpu::new_with_mode("cpu0", memory, mode).map_err(|error| error.to_string())?;
    attach_timeline(&mut cpu);
    cpu.load(load_addr, &payload)
        .map_err(|error| error.to_string())?;
    cpu.set_entry(entry, stack)
        .map_err(|error| error.to_string())?;
    cpu.set_max_exits(max_exits);

    info!(
        target: "x86-kvm",
        "Running {} bytes in {:?} at {:#x}, entry {:#x}, stack {:#x}, memory {} MiB",
        payload.len(),
        mode,
        load_addr,
        entry,
        stack,
        memory / (1024 * 1024)
    );
    let exits = cpu.run().map_err(|error| error.to_string())?;
    let output = cpu.output();
    write_output(args, &output)?;

    info!(
        target: "x86-kvm",
        "x86 vCPU halted after {} exits ({} bytes of COM1 output)",
        exits,
        output.len()
    );
    Ok(())
}

fn run_bzimage(
    config: &QuickConfig,
    args: &[String],
    payload: &[u8],
    memory: usize,
    cpu_count: usize,
) -> Result<(), String> {
    for flag in ["--mode", "--load-addr", "--entry", "--stack"] {
        if args
            .iter()
            .any(|arg| arg == flag || arg.starts_with(&format!("{flag}=")))
        {
            return Err(format!("{flag} is not applicable to bzImage boot"));
        }
    }

    let initrd = match &config.initrd {
        Some(path) => {
            Some(std::fs::read(path).map_err(|error| format!("read initrd '{path}': {error}"))?)
        }
        None => None,
    };
    let cmdline = config
        .append
        .clone()
        .unwrap_or_else(|| DEFAULT_BZIMAGE_CMDLINE.to_string());
    let max_reboots = crate::parse_opt(args, "--max-reboots", 0);
    let virtio_vdpa = config.riscv_soc_vdpa;
    if virtio_vdpa && !args.iter().any(|arg| arg == "--riscv-soc") {
        return Err("--riscv-soc-vdpa requires --riscv-soc".to_string());
    }
    if virtio_vdpa && config.inner_os.is_none() {
        return Err("--riscv-soc-vdpa requires --inner-os".to_string());
    }
    let virtio_inner = config.riscv_soc_virtio_inner || virtio_vdpa;
    let virtio_blk = config.riscv_soc_virtio_blk || virtio_inner;
    let virtio_iommu = config.riscv_soc_iommu || virtio_vdpa;
    if virtio_blk && !args.iter().any(|arg| arg == "--riscv-soc") {
        return Err("--riscv-soc-virtio-blk requires --riscv-soc".to_string());
    }
    if virtio_inner && config.inner_os.is_none() {
        return Err("--riscv-soc-virtio-inner requires --inner-os".to_string());
    }
    if virtio_iommu && !virtio_blk {
        return Err(
            "--riscv-soc-iommu requires --riscv-soc-virtio-blk or --riscv-soc-virtio-inner"
                .to_string(),
        );
    }
    let inner_os = match config.inner_os.as_deref() {
        Some(dir) => {
            if !args.iter().any(|arg| arg == "--riscv-soc") {
                return Err("--inner-os requires --riscv-soc".to_string());
            }
            Some(Arc::new(
                InnerOsBundle::load(std::path::Path::new(dir))
                    .map_err(|error| error.to_string())?,
            ))
        }
        None => None,
    };
    let inner_uart_log = match config.inner_uart_log.as_deref() {
        Some(_) if inner_os.is_none() => {
            return Err("--inner-uart-log requires --inner-os".to_string())
        }
        path => path.map(PathBuf::from),
    };
    if config.inner_uart_input.is_some() && inner_os.is_none() {
        return Err("--inner-uart-input requires --inner-os".to_string());
    }

    // Keep one stdin reader across guest reboots; only the vCPU kicker changes.
    let (console_input, _stdin_thread) = if args.iter().any(|arg| arg == "--virtio-console") {
        let input = Arc::new(ConsoleInput::new());
        let thread = spawn_stdin(Arc::clone(&input));
        (Some(input), Some(thread))
    } else {
        (None, None)
    };

    let mut sink: Box<dyn IoWrite> = match crate::parse_str_opt(args, "--uart-log") {
        Some(path) => Box::new(
            std::fs::File::create(&path)
                .map_err(|error| format!("create UART log '{path}': {error}"))?,
        ),
        None => Box::new(std::io::stdout()),
    };

    let mut reboots = 0u64;
    loop {
        let mut cpu = build_bzimage_cpu(
            payload,
            memory,
            cpu_count,
            initrd.as_deref(),
            &cmdline,
            args,
            console_input.as_ref(),
            inner_os.as_ref(),
            inner_uart_log.as_deref(),
            virtio_blk,
            virtio_inner,
            virtio_iommu,
        )?;
        let reset = if cpu_count > 1 || crate::parse_str_opt(args, "--boot-timeout").is_some() {
            stream_output_smp(&mut cpu, args, sink.as_mut())?
        } else {
            stream_output(&mut cpu, sink.as_mut())?
        };
        if !reset {
            break;
        }
        if reboots >= max_reboots {
            info!(
                target: "x86-kvm",
                "guest reset requested but --max-reboots ({max_reboots}) is exhausted"
            );
            break;
        }
        reboots += 1;
        info!(target: "x86-kvm", "guest reset: rebooting ({reboots}/{max_reboots})");
        drop(cpu);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_bzimage_cpu(
    payload: &[u8],
    memory: usize,
    cpu_count: usize,
    initrd: Option<&[u8]>,
    cmdline: &str,
    args: &[String],
    console_input: Option<&Arc<ConsoleInput>>,
    inner_os: Option<&Arc<InnerOsBundle>>,
    inner_uart_log: Option<&std::path::Path>,
    virtio_blk: bool,
    virtio_inner: bool,
    virtio_iommu: bool,
) -> Result<KvmCpu, String> {
    let bzimage = BzImage::parse(payload).map_err(|error| error.to_string())?;
    let mut cpu = if cpu_count > 1 {
        KvmCpu::new_with_irqchip_smp("cpu0", memory, CpuMode::Protected32, cpu_count)
    } else {
        KvmCpu::new_with_irqchip("cpu0", memory, CpuMode::Protected32)
    }
    .map_err(|error| error.to_string())?;
    attach_timeline(&mut cpu);
    cpu.set_max_exits(crate::parse_opt(args, "--max-exits", 0));
    cpu.set_io_exit_port(DEBUG_EXIT_PORT);
    let viot_iommu_bdf = if virtio_iommu {
        Some(
            cpu.add_virtio_iommu()
                .map_err(|error| format!("virtio-iommu: {error}"))?,
        )
    } else {
        None
    };
    let boot = bzimage
        .load(
            &mut cpu,
            &BzImageOptions {
                cmdline,
                initrd,
                cpu_count,
                acpi: true,
                viot_iommu_bdf,
            },
        )
        .map_err(|error| error.to_string())?;

    for path in crate::parse_str_all(args, "--virtio-blk") {
        cpu.add_virtio_blk_file(std::path::Path::new(&path))
            .map_err(|error| format!("virtio-blk image '{path}': {error}"))?;
    }
    if args.iter().any(|arg| arg == "--virtio-console") {
        match console_input {
            Some(input) => cpu
                .add_virtio_console_with_input(Arc::clone(input))
                .map_err(|error| error.to_string())?,
            None => cpu
                .add_virtio_console()
                .map_err(|error| error.to_string())?,
        }
    }
    if args.iter().any(|arg| arg == "--virtio-rng") {
        cpu.add_virtio_rng().map_err(|error| error.to_string())?;
    }
    let net_backend = crate::parse_str_opt(args, "--net-backend");
    if args.iter().any(|arg| arg == "--virtio-net") {
        let kind = match net_backend.as_deref() {
            None => NetBackendKind::Null,
            Some(value) => NetBackendKind::parse(value).ok_or_else(|| {
                format!(
                    "unknown --net-backend '{value}' (expected null, loopback, \
                     user/slirp, socket-connect:HOST:PORT, socket-listen:HOST:PORT or tap[:NAME])"
                )
            })?,
        };
        cpu.add_virtio_net_with_backend(kind)
            .map_err(|error| error.to_string())?;
    } else if net_backend.is_some() {
        return Err("--net-backend requires --virtio-net".to_string());
    }
    if let Some(path) = crate::parse_str_opt(args, "--inner-uart-input") {
        cpu.set_riscv_inner_uart_input(Some(PathBuf::from(path)));
    }
    let firmware_flag = crate::parse_str_opt(args, "--riscv-soc-firmware");
    if firmware_flag.is_some() && !args.iter().any(|arg| arg == "--riscv-soc") {
        return Err("--riscv-soc-firmware requires --riscv-soc".to_string());
    }
    if args.iter().any(|arg| arg == "--riscv-soc") {
        let firmware_path =
            firmware_flag.or_else(|| std::env::var("RHETSIM_RISCV_SOC_FIRMWARE").ok());
        if let Some(path) = firmware_path {
            let data = std::fs::read(&path)
                .map_err(|error| format!("read RISC-V SoC firmware '{path}': {error}"))?;
            cpu.set_riscv_soc_firmware(Some(Arc::new(data)));
        }
        match (inner_os, virtio_blk, virtio_inner) {
            (Some(bundle), true, true) => cpu
                .add_riscv_soc_with_inner_os_and_virtio_inner(
                    Arc::clone(bundle),
                    inner_uart_log.map(PathBuf::from),
                )
                .map_err(|error| error.to_string())?,
            (Some(bundle), true, false) => cpu
                .add_riscv_soc_with_inner_os_and_virtio_blk(
                    Arc::clone(bundle),
                    inner_uart_log.map(PathBuf::from),
                )
                .map_err(|error| error.to_string())?,
            (Some(bundle), false, _) => cpu
                .add_riscv_soc_with_inner_os(Arc::clone(bundle), inner_uart_log.map(PathBuf::from))
                .map_err(|error| error.to_string())?,
            (None, true, _) => cpu
                .add_riscv_soc_with_virtio_blk()
                .map_err(|error| error.to_string())?,
            (None, false, _) => cpu.add_riscv_soc().map_err(|error| error.to_string())?,
        }
    }

    info!(
        target: "x86-kvm",
        "Booting bzImage at {:#x} (boot_params {:#x}, {} vCPU(s), memory {} MiB, initrd {})",
        boot.entry,
        boot.boot_params,
        cpu_count,
        memory / (1024 * 1024),
        boot.initrd
            .map(|(addr, size)| format!("{addr:#x}+{size:#x}"))
            .unwrap_or_else(|| "none".to_string())
    );
    Ok(cpu)
}

/// Stream COM1 output until the guest halts; returns whether it asked for a
/// reset (reboot).
///
/// The vCPU stops at every COM1 write so the CLI can drain the console while
/// the guest boots; with an in-kernel irqchip an idle guest can still block
/// inside `KVM_RUN`, so batch runs are expected to be bounded externally.
fn stream_output(cpu: &mut KvmCpu, sink: &mut dyn IoWrite) -> Result<bool, String> {
    cpu.set_stop_io_port(COM1_PORT);
    let mut written = 0usize;
    let mut filter = ConsoleFilter::new();
    loop {
        let result = cpu.run();
        let output = cpu.output();
        if output.len() > written {
            let filtered = filter.filter(&output[written..]);
            sink.write_all(&filtered)
                .map_err(|error| format!("write UART output: {error}"))?;
            sink.flush()
                .map_err(|error| format!("flush UART output: {error}"))?;
            written = output.len();
        }
        if let Err(error) = result {
            return Err(error.to_string());
        }
        if cpu.halted() {
            return Ok(cpu.reset_requested());
        }
    }
}

/// Stream COM1 output from an SMP boot until the guest stops or times out.
///
/// Every vCPU runs on its own host thread; the deadline (default 120 s, set
/// with `--boot-timeout <seconds>`) bounds the boot because an idle guest
/// parks in `KVM_RUN` rather than returning `KVM_EXIT_HLT`. Returns whether
/// the guest asked for a reset (reboot).
fn stream_output_smp(
    cpu: &mut KvmCpu,
    args: &[String],
    sink: &mut dyn IoWrite,
) -> Result<bool, String> {
    let seconds = crate::parse_opt(args, "--boot-timeout", 120).max(1);
    let mut write_error = None;
    let mut filter = ConsoleFilter::new();
    let result = cpu.run_smp(Duration::from_secs(seconds), &mut |chunk| {
        let filtered = filter.filter(chunk);
        match sink.write_all(&filtered).and_then(|()| sink.flush()) {
            Ok(()) => true,
            Err(error) => {
                write_error = Some(format!("write UART output: {error}"));
                false
            }
        }
    });
    if let Some(error) = write_error {
        return Err(error);
    }
    result.map_err(|error| error.to_string())?;
    if !cpu.halted() {
        info!(
            target: "x86-kvm",
            "SMP boot stopped after {seconds}s (guest did not halt)"
        );
    }
    Ok(cpu.reset_requested())
}

fn write_output(args: &[String], output: &[u8]) -> Result<(), String> {
    let mut filter = ConsoleFilter::new();
    let filtered = filter.filter(output);
    if let Some(path) = crate::parse_str_opt(args, "--uart-log") {
        std::fs::write(&path, &filtered)
            .map_err(|error| format!("write UART log '{path}': {error}"))?;
    } else {
        let mut stdout = std::io::stdout();
        stdout
            .write_all(&filtered)
            .map_err(|error| format!("write stdout: {error}"))?;
        stdout
            .flush()
            .map_err(|error| format!("flush stdout: {error}"))?;
    }
    Ok(())
}

fn parse_mode(args: &[String]) -> Result<CpuMode, String> {
    let value = if let Some(value) = args.iter().find_map(|arg| arg.strip_prefix("--mode=")) {
        value
    } else if let Some(position) = args.iter().position(|arg| arg == "--mode") {
        args.get(position + 1)
            .map(String::as_str)
            .ok_or_else(|| "--mode requires a value".to_string())?
    } else {
        return Ok(CpuMode::Real16);
    };

    match value {
        "real16" | "real" => Ok(CpuMode::Real16),
        "protected32" | "prot32" | "p32" => Ok(CpuMode::Protected32),
        "long64" | "long" | "lm64" => Ok(CpuMode::Long64),
        other => Err(format!(
            "unknown x86 mode '{other}' (expected real16, protected32 or long64)"
        )),
    }
}

fn parse_addr(args: &[String], flag: &str, default: u64) -> Result<u64, String> {
    let prefix = format!("{flag}=");
    let value = if let Some(value) = args.iter().find_map(|arg| arg.strip_prefix(&prefix)) {
        value
    } else if let Some(position) = args.iter().position(|arg| arg == flag) {
        args.get(position + 1)
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} requires a value"))?
    } else {
        return Ok(default);
    };

    let parsed = match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => value.parse::<u64>(),
    };
    parsed.map_err(|_| format!("{flag}: invalid address '{value}'"))
}
