//! Decode the K230 (`k230` module) instruction stream of a kmodel v7 file.
//!
//! Usage: kpu-disasm <model.kmodel> [--all] [--function N]
//!
//! Prints a module/function summary, decodes every function's `.text` slice
//! with the GNNE instruction table, and exits non-zero on an unknown opcode or
//! a function slice that does not end on an instruction boundary.

use rhetsim_accel_kpu::isa::{decode, FieldKind};
use std::env;
use std::fs;
use std::process::ExitCode;

const MODEL_HEADER: usize = 32;
const MODULE_HEADER: usize = 40;
const SECTION_HEADER: usize = 56;

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + 8)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

struct Function {
    id: usize,
    parameters: u32,
    entry: u64,
    text_size: u64,
}

struct Module {
    kind: String,
    version: u32,
    sections: u32,
    functions: Vec<Function>,
    offset: usize,
    size: u64,
}

fn read_module(data: &[u8], offset: usize) -> Option<Module> {
    let kind = data.get(offset..offset + 16)?;
    let kind = String::from_utf8_lossy(&kind[..16])
        .trim_end_matches('\0')
        .to_string();
    let version = u32_at(data, offset + 16)?;
    let sections = u32_at(data, offset + 20)?;
    let function_count = u32_at(data, offset + 24)? as usize;
    let size = u64_at(data, offset + 32)?;
    let mut func_offset = offset + MODULE_HEADER;
    let mut functions = Vec::with_capacity(function_count);
    for id in 0..function_count {
        let parameters = u32_at(data, func_offset)?;
        let entry = u64_at(data, func_offset + 8)?;
        let text_size = u64_at(data, func_offset + 16)?;
        let func_size = u64_at(data, func_offset + 24)?;
        functions.push(Function {
            id,
            parameters,
            entry,
            text_size,
        });
        func_offset = func_offset.checked_add(usize::try_from(func_size).ok()?)?;
    }
    Some(Module {
        kind,
        version,
        sections,
        functions,
        offset,
        size,
    })
}

/// Find a module section body: sections are `[56-byte header][body]` records.
fn module_section<'a>(data: &'a [u8], module: &Module, name: &str) -> Option<&'a [u8]> {
    let mut offset = module.offset + MODULE_HEADER;
    for func in &module.functions {
        // Function blocks are contiguous; recompute the block size.
        let size = u64_at(data, offset + 24)?;
        offset = offset.checked_add(usize::try_from(size).ok()?)?;
        let _ = func;
    }
    for _ in 0..module.sections {
        let section_name = data.get(offset..offset + 16)?;
        let section_name = String::from_utf8_lossy(&section_name[..16])
            .trim_end_matches('\0')
            .to_string();
        let size = u64_at(data, offset + 24)?;
        let body_start = u64_at(data, offset + 32)?;
        let body_size = u64_at(data, offset + 40)?;
        if section_name == name {
            let body = offset
                .checked_add(SECTION_HEADER)?
                .checked_add(usize::try_from(body_start).ok()?)?;
            return data.get(body..body + usize::try_from(body_size).ok()?);
        }
        offset = offset.checked_add(usize::try_from(size).ok()?)?;
    }
    None
}

fn format_fields(insn: &rhetsim_accel_kpu::isa::Decoded) -> String {
    let mut out = String::new();
    for (index, field) in insn.def.fields.iter().enumerate() {
        if index >= insn.count as usize {
            break;
        }
        let value = insn.values[index];
        if !out.is_empty() {
            out.push(' ');
        }
        match field.kind {
            FieldKind::GpReg => out.push_str(&format!("{}={}", field.name, gp_name(value))),
            FieldKind::ShapeReg => out.push_str(&format!("{}={}", field.name, shape_name(value))),
            FieldKind::Enum(_) => out.push_str(&format!("{}={}", field.name, value)),
            FieldKind::Imm => out.push_str(&format!("{}={}", field.name, value)),
        }
    }
    out
}

fn gp_name(value: u32) -> String {
    match value {
        0..=31 => format!("x{value}"),
        32 => "invalid".to_string(),
        _ => format!("x?{value}"),
    }
}

fn shape_name(value: u32) -> String {
    if value < 8 {
        format!("ss{value}")
    } else {
        format!("ss?{value}")
    }
}

struct Summary {
    instructions: usize,
    unknown: usize,
    bad_boundary: usize,
}

fn disassemble(
    text: &[u8],
    function: &Function,
    print: bool,
    summary: &mut Summary,
) -> Result<(), String> {
    let start = usize::try_from(function.entry)
        .map_err(|_| format!("function {} entry out of range", function.id))?;
    let end = start
        .checked_add(
            usize::try_from(function.text_size)
                .map_err(|_| format!("function {} size out of range", function.id))?,
        )
        .ok_or_else(|| format!("function {} range overflow", function.id))?;
    if end > text.len() {
        return Err(format!(
            "function {} range {start:#x}..{end:#x} exceeds .text ({:#x})",
            function.id,
            text.len()
        ));
    }
    let mut offset = start;
    while offset < end {
        match decode(text, offset) {
            Some((insn, used)) => {
                summary.instructions += 1;
                if print {
                    println!(
                        "f{:02}:{:06x}  {:<6} {}",
                        function.id,
                        offset - start,
                        insn.mnemonic(),
                        format_fields(&insn)
                    );
                }
                offset += used;
                if offset > end {
                    summary.bad_boundary += 1;
                    return Err(format!(
                        "function {} instruction at {:#x} crosses its text end",
                        function.id,
                        offset - start - used
                    ));
                }
            }
            None => {
                summary.unknown += 1;
                let raw = u32_at(text, offset).unwrap_or(0);
                if print {
                    println!(
                        "f{:02}:{:06x}  UNKNOWN opcode={:#04x} raw={:#010x}",
                        function.id,
                        offset - start,
                        raw & 0x7f,
                        raw
                    );
                }
                offset += 2;
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut path = None;
    let mut print_all = false;
    let mut only_function = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--all" => print_all = true,
            "--function" => {
                index += 1;
                only_function = args.get(index).and_then(|v| v.parse::<usize>().ok());
                if only_function.is_none() {
                    eprintln!("kpu-disasm: --function needs a number");
                    return ExitCode::FAILURE;
                }
            }
            arg if arg.starts_with('-') => {
                eprintln!("kpu-disasm: unknown option {arg}");
                return ExitCode::FAILURE;
            }
            arg => {
                if path.is_some() {
                    eprintln!("kpu-disasm: unexpected argument {arg}");
                    return ExitCode::FAILURE;
                }
                path = Some(arg.to_string());
            }
        }
        index += 1;
    }
    let Some(path) = path else {
        eprintln!("usage: kpu-disasm <model.kmodel> [--all] [--function N]");
        return ExitCode::FAILURE;
    };
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("kpu-disasm: cannot read {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let identifier = u32_at(&data, 0).unwrap_or(0);
    let version = u32_at(&data, 4).unwrap_or(0);
    let module_count = u32_at(&data, 16).unwrap_or(0);
    if identifier != u32::from_le_bytes(*b"LDMK") || version != 7 {
        eprintln!("kpu-disasm: not a kmodel v7 file (id={identifier:#x} version={version})");
        return ExitCode::FAILURE;
    }
    let mut offset = MODEL_HEADER;
    let mut k230 = None;
    for _ in 0..module_count {
        let Some(module) = read_module(&data, offset) else {
            eprintln!("kpu-disasm: truncated module header at {offset:#x}");
            return ExitCode::FAILURE;
        };
        println!(
            "module {} off={offset:#x} size={} version={} sections={} functions={}",
            module.kind,
            module.size,
            module.version,
            module.sections,
            module.functions.len()
        );
        let module_size = module.size;
        if module.kind == "k230" && k230.is_none() {
            k230 = Some(module);
        }
        offset = match offset.checked_add(usize::try_from(module_size).unwrap_or(0)) {
            Some(next) => next,
            None => break,
        };
    }
    let Some(module) = k230 else {
        eprintln!("kpu-disasm: no k230 module in {path}");
        return ExitCode::FAILURE;
    };
    let Some(text) = module_section(&data, &module, ".text") else {
        eprintln!("kpu-disasm: k230 module has no .text section");
        return ExitCode::FAILURE;
    };
    println!("k230 .text {} bytes", text.len());
    let mut summary = Summary {
        instructions: 0,
        unknown: 0,
        bad_boundary: 0,
    };
    let mut failed = false;
    for function in &module.functions {
        if let Some(only) = only_function {
            if function.id != only {
                continue;
            }
        }
        println!(
            "function {} params={} entry={:#x} text={:#x}",
            function.id, function.parameters, function.entry, function.text_size
        );
        let start = summary.instructions;
        if let Err(message) = disassemble(text, function, print_all, &mut summary) {
            eprintln!("kpu-disasm: {message}");
            failed = true;
        }
        println!("  decoded {} instructions", summary.instructions - start);
    }
    println!(
        "summary: instructions={} unknown={} bad_boundary={}",
        summary.instructions, summary.unknown, summary.bad_boundary
    );
    if failed || summary.unknown != 0 || summary.bad_boundary != 0 {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
