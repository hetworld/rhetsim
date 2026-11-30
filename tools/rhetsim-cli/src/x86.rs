//! x86 KVM quick mode.
//!
//! `-machine x86-kvm` runs a flat payload on `/dev/kvm` and writes the
//! captured COM1 bytes to stdout (or `--uart-log`). The payload starts in
//! 16-bit real mode by default; `--mode protected32` starts it in 32-bit
//! protected mode with flat segments. This is the first user-facing x86
//! execution path; manifest mode builds the same `KvmCpu` from a
//! `rhetsim-cpu-x86` unit with `backend = "kvm"`.

use crate::quick::QuickConfig;
use rhetsim_cpu_x86::{CpuMode, KvmCpu};
use std::io::Write as IoWrite;
use tracing::info;

pub(crate) fn run(config: &QuickConfig, args: &[String]) -> Result<(), String> {
    if config.print_manifest || config.print_dtb || config.dtb_out.is_some() {
        return Err("x86-kvm mode does not generate manifests or DTBs".to_string());
    }
    if config.firmware.is_some() {
        return Err("x86-kvm mode does not use -bios/-firmware".to_string());
    }
    if config.initrd.is_some() {
        return Err("x86-kvm mode does not support -initrd yet".to_string());
    }
    if config.dtb.is_some() {
        return Err("x86-kvm mode does not use -dtb".to_string());
    }
    if config.sockets.is_some() {
        return Err("x86-kvm mode does not support sockets yet".to_string());
    }
    if let Some(append) = &config.append {
        info!(target: "x86-kvm", "ignoring -append in x86 KVM mode: {append}");
    }
    if let Some(cpu) = &config.cpu {
        info!(target: "x86-kvm", "ignoring -cpu {cpu}; KVM exposes the host CPU");
    }

    let smp_given = args.iter().any(|arg| {
        arg == "-smp" || arg == "--smp" || arg.starts_with("-smp=") || arg.starts_with("--smp=")
    });
    let harts = if smp_given { config.smp } else { 1 };
    if harts != 1 {
        return Err(format!(
            "x86-kvm currently supports one vCPU (got -smp {harts})"
        ));
    }

    let kernel = config
        .kernel
        .as_ref()
        .ok_or_else(|| "x86-kvm requires -kernel <flat payload>".to_string())?;
    let payload =
        std::fs::read(kernel).map_err(|error| format!("read payload '{kernel}': {error}"))?;

    let mode = parse_mode(args)?;
    let load_addr = parse_addr(args, "--load-addr", 0x1000)?;
    let entry = parse_addr(args, "--entry", load_addr)?;
    let stack = parse_addr(args, "--stack", 0x8000)?;
    let max_exits = crate::parse_opt(args, "--max-exits", 1_000_000);

    let load_end = load_addr
        .checked_add(payload.len() as u64)
        .ok_or_else(|| "payload load range overflows".to_string())?;
    if !KvmCpu::available() {
        return Err("/dev/kvm is not available".to_string());
    }
    let memory = usize::try_from(config.memory).map_err(|_| {
        format!(
            "guest memory size {} does not fit host usize",
            config.memory
        )
    })?;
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

    if let Some(path) = crate::parse_str_opt(args, "--uart-log") {
        std::fs::write(&path, output)
            .map_err(|error| format!("write UART log '{path}': {error}"))?;
    } else {
        let mut stdout = std::io::stdout();
        stdout
            .write_all(output)
            .map_err(|error| format!("write stdout: {error}"))?;
        stdout
            .flush()
            .map_err(|error| format!("flush stdout: {error}"))?;
    }

    info!(
        target: "x86-kvm",
        "x86 vCPU halted after {} exits ({} bytes of COM1 output)",
        exits,
        output.len()
    );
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
