//! Run a raw GNNE program image with the Rust interpreter.
//!
//! This is a maintainer tool for K3.1 validation: it maps a flat RAM at
//! address 0, copies a gmodel-style image into it, runs the program between
//! `--start` and `--end`, and can dump the internal L2 or DDR afterwards.
//!
//! Usage:
//!   kpu-vm-run IMAGE --start ADDR [--end ADDR] [--steps N]
//!                    [--l2-image ADDR:PATH] [--dump-l2 ADDR:LEN:PATH]
//!                    [--dump-ddr ADDR:LEN:PATH]

use rhetsim_accel_kpu::isa::{self, FieldKind};
use rhetsim_accel_kpu::vm::Vm;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use std::env;
use std::fs;
use std::process::ExitCode;
use std::sync::RwLock;

/// Flat RAM used as the guest DDR image.
struct ImageRam {
    data: RwLock<Vec<u8>>,
}

impl ImageRam {
    fn new(size: usize) -> Self {
        Self {
            data: RwLock::new(vec![0u8; size]),
        }
    }
}

impl MemTarget for ImageRam {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        self.data.read().expect("image ram").len() as u64
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let data = self.data.read().expect("image ram");
        let start = offset as usize;
        let mut value = 0u64;
        for i in 0..size as usize {
            let byte = data
                .get(start + i)
                .copied()
                .ok_or(OmniError::AddressNotMapped(offset))?;
            value |= u64::from(byte) << (i * 8);
        }
        let mask = match size {
            MemAccessSize::U8 => 0xff,
            MemAccessSize::U16 => 0xffff,
            MemAccessSize::U32 => 0xffff_ffff,
            _ => u64::MAX,
        };
        Ok(value & mask)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let mut data = self.data.write().expect("image ram");
        let start = offset as usize;
        for i in 0..size as usize {
            let byte = data
                .get_mut(start + i)
                .ok_or(OmniError::AddressNotMapped(offset))?;
            *byte = (val >> (i * 8)) as u8;
        }
        Ok(())
    }
}

fn parse_u32(text: &str) -> Option<u32> {
    if let Some(hex) = text.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

fn parse_dump(text: &str) -> Option<(u32, usize, String)> {
    let mut parts = text.splitn(3, ':');
    let addr = parse_u32(parts.next()?)?;
    let len = parts.next()?.parse().ok()?;
    let path = parts.next()?.to_string();
    Some((addr, len, path))
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut image = None;
    let mut start = None;
    let mut end = None;
    let mut steps = 2_000_000u64;
    let mut l2_dump = None;
    let mut ddr_dump = None;
    let mut psum_dump = None;
    let mut l2_image = None;
    let mut disasm = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--disasm" => disasm = true,
            "--start" => {
                index += 1;
                start = args.get(index).and_then(|v| parse_u32(v));
                if start.is_none() {
                    eprintln!("kpu-vm-run: --start needs an address");
                    return ExitCode::FAILURE;
                }
            }
            "--end" => {
                index += 1;
                end = args.get(index).and_then(|v| parse_u32(v));
                if end.is_none() {
                    eprintln!("kpu-vm-run: --end needs an address");
                    return ExitCode::FAILURE;
                }
            }
            "--steps" => {
                index += 1;
                steps = match args.get(index).and_then(|v| v.parse().ok()) {
                    Some(value) => value,
                    None => {
                        eprintln!("kpu-vm-run: --steps needs a number");
                        return ExitCode::FAILURE;
                    }
                };
            }
            "--dump-l2" => {
                index += 1;
                l2_dump = args.get(index).and_then(|v| parse_dump(v));
                if l2_dump.is_none() {
                    eprintln!("kpu-vm-run: --dump-l2 needs ADDR:LEN:PATH");
                    return ExitCode::FAILURE;
                }
            }
            "--l2-image" => {
                index += 1;
                let Some(spec) = args.get(index) else {
                    eprintln!("kpu-vm-run: --l2-image needs ADDR:PATH");
                    return ExitCode::FAILURE;
                };
                let mut parts = spec.splitn(2, ':');
                let addr = parts.next().and_then(parse_u32);
                let path = parts.next().map(str::to_string);
                match (addr, path) {
                    (Some(addr), Some(path)) => l2_image = Some((addr, path)),
                    _ => {
                        eprintln!("kpu-vm-run: --l2-image needs ADDR:PATH");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--dump-ddr" => {
                index += 1;
                ddr_dump = args.get(index).and_then(|v| parse_dump(v));
                if ddr_dump.is_none() {
                    eprintln!("kpu-vm-run: --dump-ddr needs ADDR:LEN:PATH");
                    return ExitCode::FAILURE;
                }
            }
            "--dump-psum" => {
                index += 1;
                psum_dump = args.get(index).map(|v| v.to_string());
                if psum_dump.is_none() {
                    eprintln!("kpu-vm-run: --dump-psum needs PATH");
                    return ExitCode::FAILURE;
                }
            }
            arg if arg.starts_with('-') => {
                eprintln!("kpu-vm-run: unknown option {arg}");
                return ExitCode::FAILURE;
            }
            arg => {
                if image.is_some() {
                    eprintln!("kpu-vm-run: unexpected argument {arg}");
                    return ExitCode::FAILURE;
                }
                image = Some(arg.to_string());
            }
        }
        index += 1;
    }
    let Some(image) = image else {
        eprintln!(
            "usage: kpu-vm-run IMAGE --start ADDR [--end ADDR] [--steps N] \
             [--l2-image ADDR:PATH] [--dump-l2 ADDR:LEN:PATH] \
             [--dump-ddr ADDR:LEN:PATH] [--dump-psum PATH]"
        );
        return ExitCode::FAILURE;
    };
    let Some(start) = start else {
        eprintln!("kpu-vm-run: --start is required");
        return ExitCode::FAILURE;
    };
    let bytes = match fs::read(&image) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("kpu-vm-run: cannot read {image}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let end = end.unwrap_or_else(|| (bytes.len() as u32).saturating_sub(1));
    let ram_size = 16 << 20;
    let mut bus = MemBus::new("kpu-vm");
    let ram = std::sync::Arc::new(ImageRam::new(ram_size));
    bus.map(ram, 0, MemAttrs::rw(), None)
        .expect("map image ram");
    bus.write_bytes(0, &bytes, 2).expect("image");
    if disasm {
        let mut offset = start as usize;
        let limit = end as usize + 1;
        while offset < limit && offset < bytes.len() {
            match isa::decode(&bytes, offset) {
                Some((insn, used)) => {
                    let mut text = String::new();
                    for (index, field) in insn.def.fields.iter().enumerate() {
                        if index >= insn.count as usize {
                            break;
                        }
                        if !text.is_empty() {
                            text.push(' ');
                        }
                        let value = insn.values[index];
                        let shown = match field.kind {
                            FieldKind::GpReg => format!("x{value}"),
                            FieldKind::ShapeReg => format!("ss{value}"),
                            _ => format!("{value}"),
                        };
                        text.push_str(&format!("{}={}", field.name, shown));
                    }
                    println!("{offset:08x}  {:<20} {text}", insn.mnemonic());
                    offset += used;
                    if insn.mnemonic() == "END" {
                        break;
                    }
                }
                None => {
                    println!("{offset:08x}  UNKNOWN");
                    break;
                }
            }
        }
        return ExitCode::SUCCESS;
    }
    let mut vm = Vm::new(&bus, 2);
    if let Some((addr, path)) = l2_image {
        match fs::read(&path) {
            Ok(bytes) => vm.l2_write(addr, &bytes).expect("load L2 image"),
            Err(error) => {
                eprintln!("kpu-vm-run: cannot read {path}: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    let result = vm.run(start, end, steps);
    match &result {
        Ok(stop) => println!(
            "stop: {stop:?} (steps {}, pc {:#010x})",
            stop.steps(),
            stop.pc()
        ),
        Err(fault) => println!("fault: {fault}"),
    }
    if let Some((addr, len, path)) = l2_dump {
        match vm.l2_read(addr, len) {
            Ok(data) => {
                fs::write(&path, data).expect("write L2 dump");
                println!("L2 {addr:#010x}+{len} -> {path}");
            }
            Err(fault) => {
                eprintln!("kpu-vm-run: L2 dump failed: {fault}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some((addr, len, path)) = ddr_dump {
        match bus.read_bytes(u64::from(addr), len, 2) {
            Ok(data) => {
                fs::write(&path, data).expect("write DDR dump");
                println!("DDR {addr:#010x}+{len} -> {path}");
            }
            Err(error) => {
                eprintln!("kpu-vm-run: DDR dump failed: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(path) = psum_dump {
        let mut data = Vec::with_capacity(vm.psum().len() * 4);
        for value in vm.psum() {
            data.extend_from_slice(&value.to_le_bytes());
        }
        fs::write(&path, data).expect("write psum dump");
        println!("psum {} values -> {path}", vm.psum().len());
    }
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
