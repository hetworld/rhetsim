//! rhetsim-cli — load manifest, instantiate platform, run simulation

mod boot;
mod cli;
mod composition;

pub(crate) use boot::plan::{boot_plan, BootPlan};
pub(crate) use boot::root::boot_riscv_linux;
pub(crate) use composition::builder::build_platform;
pub(crate) use composition::catalog::catalog_and_registry;
pub(crate) use report::listing::{
    print_boot_plan, print_boundaries, print_domains, print_power, print_scopes,
};
mod mttcg;
mod options_generated {
    include!(concat!(env!("OUT_DIR"), "/options_generated.rs"));
}
mod profiles;
mod quick;
mod report;
#[cfg(target_arch = "x86_64")]
mod x86;

use cli::args::ParsedArgs;
use rhetsim_bus_pci::PciHost;
use rhetsim_component::{Clock, ExecutionBinding, ScopeId};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::backend::timing::{FidelityLevel, TimingKind};
use rhetsim_core::bus::irq_bus::IrqRouter;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::bus::timing_coordinator::{SharedTimingModel, TimingCoordinator};
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker};
use rhetsim_core::diag::{trace as trace_cat, TraceCategory};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::host::{ConsoleIo, HostMemory};
use rhetsim_core::irq::{IrqLine, IrqSink, MsiDesc, MsiSender};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemAttrs, MemTarget};
use rhetsim_core::mem_handle::UnitMemTarget;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitId};
use rhetsim_cpu_riscv::{csr, RiscvCpuType, RiscvIrqLine};
use rhetsim_fdt::{ChosenPatch, Fdt, Node, Property};
use rhetsim_intc_clint::{Clint, ClintLine};
use rhetsim_intc_plic::PlicContextLine;
use rhetsim_manifest::manifest::Manifest;
use rhetsim_manifest::{
    BootBoundaryView, Boundary, BoundarySideId, BoundaryState, DomainView, ExpandedUnit,
    FidelityRequest, ManifestDocument,
};
use rhetsim_misc_sifive_test::{ResetRequest, SiFiveTest, SIFIVE_TEST_BASE, SIFIVE_TEST_SIZE};
use rhetsim_runtime::scheduler::Scheduler;
use rhetsim_virtio::{NullKicker, VirtioBackend, VirtioMmio, VirtioPci, VIRTIO_MMIO_SIZE};
use rhetsim_virtio_blk::VirtioBlk;
use rhetsim_virtio_net::{NetBackendKind, VirtioNet};
use std::io::{Read as IoRead, Write as IoWrite};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// QEMU virt maps UART0 to PLIC source 10.
const UART_PLIC_IRQ: u32 = 10;
/// CLINT timebase of the reference platforms (DTB `timebase-frequency`).
const TIMEBASE_HZ: u64 = 10_000_000;
/// Relocated SiFive test finisher for platforms whose memory map owns
/// 0x100000 (the K230 maps its IPCM shared window inside DRAM there).
const SIFIVE_TEST_BASE_ALT: u64 = 0x9120_0000;

/// Convert CLINT mtime ticks to simulated nanoseconds.
pub(crate) fn clint_ticks_to_ns(ticks: u64) -> u64 {
    ticks.saturating_mul(1_000_000_000 / TIMEBASE_HZ)
}
/// Interactive idle advances virtual time in 10 ms slices for input latency.
const IDLE_SLICE_TICKS: u64 = TIMEBASE_HZ / 100;
/// Batch idle jumps at most this much virtual time per iteration.
const IDLE_BATCH_JUMP: u64 = TIMEBASE_HZ;
/// Timer deadlines further out than one hour are treated as "no timer".
const IDLE_HORIZON_TICKS: u64 = 3600 * TIMEBASE_HZ;
/// Safety bound on consecutive capped batch fast-forwards.
const IDLE_BATCH_ROUNDS: u64 = 10_000;
/// Marker printed by the initramfs /init.
const INIT_OK_MARKER: &[u8] = b"RHETSIM_INIT_OK";
use goblin::elf::program_header::PT_LOAD;
use goblin::elf::Elf;
use tracing::{debug, error, info, trace, warn};

struct LoadedImage {
    entry: Option<u64>,
}

fn load_image(
    cpu: &mut rhetsim_cpu_riscv::RiscvCpu,
    data: &[u8],
    default_addr: u64,
    dram_base: u64,
    label: &str,
) -> LoadedImage {
    if data.len() >= 4 && &data[..4] == b"\x7fELF" {
        load_elf(cpu, data, dram_base, label)
    } else {
        let offset = default_addr - dram_base;
        cpu.load_binary(data, offset);
        info!(target: "loader", "  {label:<10} {:>8} bytes -> 0x{:08X} (raw binary)", data.len(), default_addr);
        trace!(target: trace_cat::LOADER, label = %label, addr = format_args!("0x{:08X}", default_addr), size = data.len(), "load raw");
        LoadedImage { entry: None }
    }
}

fn load_elf(
    cpu: &mut rhetsim_cpu_riscv::RiscvCpu,
    data: &[u8],
    dram_base: u64,
    label: &str,
) -> LoadedImage {
    let elf = Elf::parse(data).unwrap_or_else(|e| {
        error!(target: "loader", "Failed to parse {label} ELF: {e}");
        std::process::exit(1);
    });
    let mut total_loaded = 0usize;
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for phdr in &elf.program_headers {
        if phdr.p_type != PT_LOAD || phdr.p_filesz == 0 {
            continue;
        }
        let file_off = phdr.p_offset as usize;
        let file_end = file_off + phdr.p_filesz as usize;
        if file_end > data.len() {
            error!(target: "loader", "{label} ELF: PT_LOAD segment exceeds file size");
            std::process::exit(1);
        }
        let seg_data = &data[file_off..file_end];
        let vaddr = phdr.p_vaddr;
        let offset = vaddr - dram_base;
        cpu.load_binary(seg_data, offset);
        trace!(
            target: trace_cat::LOADER,
            label = %label,
            vaddr = format_args!("0x{:08X}", vaddr),
            filesz = phdr.p_filesz,
            memsz = phdr.p_memsz,
            "load segment"
        );
        total_loaded += seg_data.len();
        lo = lo.min(vaddr);
        hi = hi.max(vaddr + phdr.p_memsz);
    }
    info!(target: "loader", "  {label:<10} {:>8} bytes -> 0x{:08X}..0x{:08X} (ELF, entry 0x{:X})",
        total_loaded, lo, hi, elf.entry);
    LoadedImage {
        entry: Some(elf.entry),
    }
}

fn print_usage() {
    options_generated::print_usage();
}

/// Whether the manifest declares an x86 unit that boots Linux.
#[cfg(target_arch = "x86_64")]
fn manifest_has_bzimage(units: &[rhetsim_manifest::UnitDesc], manifest_dir: &Path) -> bool {
    units.iter().any(|unit| {
        unit.kind == "rhetsim-cpu-x86"
            && rhetsim_cpu_x86::config_boots_linux(&unit.config, manifest_dir)
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let diag = match cli::logging::init(&args) {
        Ok(diag) => diag,
        Err(e) => {
            eprintln!("rhetsim-cli: {e}");
            std::process::exit(2);
        }
    };

    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }

    let parsed = match ParsedArgs::parse(&args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("rhetsim-cli: {error}");
            std::process::exit(2);
        }
    };

    if parsed.flag("--list-units") {
        let (catalog, registry) = match catalog_and_registry() {
            Ok(value) => value,
            Err(error) => {
                eprintln!("rhetsim-cli: {error}");
                std::process::exit(1);
            }
        };
        if parsed.flag("--json") {
            let include_schema = parsed.flag("--schema");
            let mut descriptors = catalog.descriptors();
            if !include_schema {
                for descriptor in &mut descriptors {
                    descriptor.schema = None;
                }
            }
            match serde_json::to_string_pretty(&descriptors) {
                Ok(json) => println!("{json}"),
                Err(error) => {
                    eprintln!("rhetsim-cli: serialize descriptors: {error}");
                    std::process::exit(1);
                }
            }
            return;
        }
        let mut kinds = std::collections::BTreeMap::new();
        for kind in catalog.known_kinds() {
            let detail = catalog
                .get(kind)
                .map(|class| {
                    let levels = class
                        .fidelities
                        .iter()
                        .map(|level| level.name())
                        .collect::<Vec<_>>()
                        .join(",");
                    let models = class
                        .models
                        .iter()
                        .map(|model| format!("{}@{}", model.name, model.fidelity.name()))
                        .collect::<Vec<_>>()
                        .join(",");
                    if models.is_empty() {
                        format!("[{levels}]")
                    } else {
                        format!("[{levels}]  models=[{models}]")
                    }
                })
                .unwrap_or_default();
            kinds.insert(kind.to_string(), detail);
        }
        for kind in registry.known_kinds() {
            kinds.entry(kind.to_string()).or_insert_with(|| {
                let levels = registry
                    .describe(kind)
                    .map(|desc| {
                        desc.fidelity
                            .iter()
                            .map(|level| level.name())
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                format!("[{levels}]")
            });
        }
        println!("Available unit kinds:");
        for (kind, detail) in kinds {
            println!("  {kind}  {detail}");
        }
        return;
    }

    if parsed.flag("--print-models") {
        let (catalog, _registry) = match catalog_and_registry() {
            Ok(value) => value,
            Err(error) => {
                eprintln!("rhetsim-cli: {error}");
                std::process::exit(1);
            }
        };
        if parsed.flag("--json") {
            let families: Vec<_> = catalog
                .known_kinds()
                .into_iter()
                .filter_map(|kind| catalog.get(kind))
                .map(|class| {
                    serde_json::json!({
                        "kind": &class.kind,
                        "category": &class.category,
                        "fidelities": &class.fidelities,
                        "models": &class.models,
                    })
                })
                .collect();
            match serde_json::to_string_pretty(&families) {
                Ok(json) => println!("{json}"),
                Err(error) => {
                    eprintln!("rhetsim-cli: serialize models: {error}");
                    std::process::exit(1);
                }
            }
            return;
        }
        for kind in catalog.known_kinds() {
            let Some(class) = catalog.get(kind) else {
                continue;
            };
            if class.models.is_empty() {
                continue;
            }
            println!("{kind}:");
            for model in &class.models {
                let metrics = model
                    .metrics
                    .iter()
                    .map(|metric| metric.name)
                    .collect::<Vec<_>>()
                    .join(",");
                println!(
                    "  {}@{}  guarantees={}  metrics={}",
                    model.name,
                    model.fidelity.name(),
                    model_guarantees_text(&model.guarantees),
                    metrics
                );
            }
        }
        return;
    }

    match args[1].as_str() {
        "--help" | "-h" => {
            print_usage();
            return;
        }
        flag if quick::is_quick_flag(flag) => {
            quick::run(&parsed, &diag);
            return;
        }
        _ => {}
    }

    let Some(manifest_path) = parsed.positionals().first() else {
        eprintln!("rhetsim-cli: missing manifest path");
        print_usage();
        std::process::exit(1);
    };
    let manifest_path = Path::new(manifest_path);
    let manifest_dir = manifest_path.parent().unwrap_or(Path::new("."));

    let mut loaded = match rhetsim_manifest::loader::load_document_from_file(manifest_path) {
        Ok(document) => document,
        Err(e) => {
            error!(target: "cli", "Error loading manifest: {e}");
            std::process::exit(1);
        }
    };
    let checker_mode = match parsed.str("--checker") {
        Some(raw) => match parse_checker(&raw) {
            Some(mode) => mode,
            None => {
                error!(
                    target: "cli",
                    "unknown checker mode '{raw}' (expected off, warn or fail)"
                );
                std::process::exit(2);
            }
        },
        None => CheckerMode::Off,
    };

    if let Some(raw) = parsed.str("--fidelity") {
        let Some(request) = parse_fidelity(&raw) else {
            error!(
                target: "cli",
                "unknown fidelity '{raw}' (expected fast, balanced, accurate or a level name)"
            );
            std::process::exit(2);
        };
        apply_fidelity_override(&mut loaded.document, request);
    }

    if let Some(raw) = parsed.str("--fidelity-for") {
        let Some(pairs) = parse_fidelity_for(&raw) else {
            error!(
                target: "cli",
                "invalid --fidelity-for '{raw}' (expected kind=level[,kind=level])"
            );
            std::process::exit(2);
        };
        apply_fidelity_for(&mut loaded.document, &pairs);
    }

    let mut fidelity_warnings = Vec::new();

    // The KPU has two implementations behind the same MMIO contract. A build
    // or instance can pin one in the manifest; the flag is the deprecated
    // test/experiment override and maps onto a per-kind fidelity.
    if let Some(model) = parsed.str("--k230-kpu-model") {
        if model != "functional" && model != "performance" {
            error!(
                target: "cli",
                "unknown --k230-kpu-model '{model}' (expected functional or performance)"
            );
            std::process::exit(2);
        }
        apply_kind_model_override(
            &mut loaded.document,
            "rhetsim-accel-kpu",
            &model,
            &mut fidelity_warnings,
        );
    }

    // The AI2D has the same two-implementation contract as the KPU.
    if let Some(model) = parsed.str("--k230-ai2d-model") {
        if model != "functional" && model != "performance" {
            error!(
                target: "cli",
                "unknown --k230-ai2d-model '{model}' (expected functional or performance)"
            );
            std::process::exit(2);
        }
        apply_kind_model_override(
            &mut loaded.document,
            "rhetsim-accel-ai2d",
            &model,
            &mut fidelity_warnings,
        );
    }

    if let Err(error) = rhetsim_manifest::fidelity::normalize_legacy_fidelity(
        &mut loaded.document,
        &mut fidelity_warnings,
    ) {
        error!(target: "cli", "Error normalizing fidelity: {error}");
        std::process::exit(1);
    }
    for warning in fidelity_warnings {
        warn!(target: "fidelity", "{}", warning);
    }

    if parsed.flag("--list-domains") {
        if parsed.flag("--list-scopes")
            || parsed.flag("--list-boundaries")
            || parsed.flag("--list-power")
            || parsed.flag("--flatten")
            || parsed.flag("--manifest-out")
            || parsed.flag("--print-expanded")
            || parsed.flag("--print-boot-plan")
        {
            eprintln!(
                "rhetsim-cli: --list-domains cannot be combined with \
                 --list-scopes/--list-boundaries/--list-power/--print-expanded/--print-boot-plan/--flatten/--manifest-out"
            );
            std::process::exit(2);
        }
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let plans = match expanded.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                error!(target: "cli", "Invalid domain tree: {error}");
                std::process::exit(1);
            }
        };
        let (catalog, _) = match catalog_and_registry() {
            Ok(value) => value,
            Err(error) => {
                error!(target: "cli", "{error}");
                std::process::exit(1);
            }
        };
        let scope_plan = match rhetsim_manifest::plan_scopes(&expanded, &catalog) {
            Ok(plan) => plan,
            Err(error) => {
                error!(target: "cli", "Invalid execution scopes: {error}");
                std::process::exit(1);
            }
        };
        print_domains(&expanded, &plans, &scope_plan);
        return;
    }

    if parsed.flag("--list-scopes") {
        if parsed.flag("--list-domains")
            || parsed.flag("--list-boundaries")
            || parsed.flag("--list-power")
            || parsed.flag("--flatten")
            || parsed.flag("--manifest-out")
            || parsed.flag("--print-expanded")
            || parsed.flag("--print-boot-plan")
        {
            eprintln!(
                "rhetsim-cli: --list-scopes cannot be combined with \
                 --list-domains/--list-boundaries/--list-power/--print-expanded/--print-boot-plan/--flatten/--manifest-out"
            );
            std::process::exit(2);
        }
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let plans = match expanded.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                error!(target: "cli", "Invalid domain tree: {error}");
                std::process::exit(1);
            }
        };
        let (catalog, _) = match catalog_and_registry() {
            Ok(value) => value,
            Err(error) => {
                error!(target: "cli", "{error}");
                std::process::exit(1);
            }
        };
        let scope_plan = match rhetsim_manifest::plan_scopes(&expanded, &catalog) {
            Ok(plan) => plan,
            Err(error) => {
                error!(target: "cli", "Invalid execution scopes: {error}");
                std::process::exit(1);
            }
        };
        print_scopes(&expanded, &plans, &scope_plan);
        return;
    }

    if parsed.flag("--list-boundaries") {
        if parsed.flag("--list-domains")
            || parsed.flag("--list-scopes")
            || parsed.flag("--list-power")
            || parsed.flag("--flatten")
            || parsed.flag("--manifest-out")
            || parsed.flag("--print-expanded")
            || parsed.flag("--print-boot-plan")
        {
            eprintln!(
                "rhetsim-cli: --list-boundaries cannot be combined with \
                 --list-domains/--list-scopes/--list-power/--print-expanded/--print-boot-plan/--flatten/--manifest-out"
            );
            std::process::exit(2);
        }
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let plans = match expanded.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                error!(target: "cli", "Invalid domain tree: {error}");
                std::process::exit(1);
            }
        };
        print_boundaries(&expanded, &plans);
        return;
    }

    if parsed.flag("--list-power") {
        if parsed.flag("--list-domains")
            || parsed.flag("--list-scopes")
            || parsed.flag("--list-boundaries")
            || parsed.flag("--flatten")
            || parsed.flag("--manifest-out")
            || parsed.flag("--print-expanded")
            || parsed.flag("--print-boot-plan")
        {
            eprintln!(
                "rhetsim-cli: --list-power cannot be combined with \
                 --list-domains/--list-scopes/--list-boundaries/--print-expanded/--print-boot-plan/--flatten/--manifest-out"
            );
            std::process::exit(2);
        }
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let plans = match expanded.domain_plan() {
            Ok(plans) => plans,
            Err(error) => {
                error!(target: "cli", "Invalid domain tree: {error}");
                std::process::exit(1);
            }
        };
        let (catalog, _) = match catalog_and_registry() {
            Ok(value) => value,
            Err(error) => {
                error!(target: "cli", "{error}");
                std::process::exit(1);
            }
        };
        let scope_plan = match rhetsim_manifest::plan_scopes(&expanded, &catalog) {
            Ok(plan) => plan,
            Err(error) => {
                error!(target: "cli", "Invalid execution scopes: {error}");
                std::process::exit(1);
            }
        };
        print_power(&expanded, &plans, &scope_plan);
        return;
    }

    if parsed.flag("--print-boot-plan") {
        if parsed.flag("--list-domains")
            || parsed.flag("--list-scopes")
            || parsed.flag("--list-boundaries")
            || parsed.flag("--list-power")
            || parsed.flag("--flatten")
            || parsed.flag("--manifest-out")
            || parsed.flag("--print-expanded")
        {
            eprintln!(
                "rhetsim-cli: --print-boot-plan cannot be combined with \
                 --list-domains/--list-scopes/--list-boundaries/--list-power/--print-expanded/--flatten/--manifest-out"
            );
            std::process::exit(2);
        }
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let plan = match rhetsim_manifest::plan_boot_assets(&expanded, manifest_dir) {
            Ok(plan) => plan,
            Err(error) => {
                error!(target: "cli", "Error planning boot assets: {error}");
                std::process::exit(1);
            }
        };
        let steps = expanded
            .root_boot()
            .map(|boot| boot.sequence.as_slice())
            .unwrap_or(&[]);
        print_boot_plan(&plan, &expanded.name, steps);
        return;
    }

    // A layered machine resolves to the flat manifest the rest of the
    // simulator consumes. `--flatten` exposes that result for tooling and
    // for instances that stage a single flat file.
    if parsed.flag("--flatten") || parsed.flag("--manifest-out") {
        let Some(manifest) = flat_manifest(&loaded.document) else {
            std::process::exit(1);
        };
        let text = match rhetsim_manifest::loader::to_toml(&manifest) {
            Ok(text) => text,
            Err(e) => {
                error!(target: "cli", "Error flattening manifest: {e}");
                std::process::exit(1);
            }
        };
        match parsed.str_all("--manifest-out").into_iter().next() {
            Some(path) => {
                if let Err(e) = std::fs::write(&path, text) {
                    error!(target: "cli", "Error writing {path}: {e}");
                    std::process::exit(1);
                }
            }
            None => print!("{text}"),
        }
        return;
    }

    if parsed.flag("--print-expanded") {
        let expanded = match expand_document(&loaded.document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let expanded = match expanded.canonicalized() {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Invalid domain tree: {error}");
                std::process::exit(1);
            }
        };
        let text = match expanded.to_toml() {
            Ok(text) => text,
            Err(error) => {
                error!(target: "cli", "Error serializing expanded manifest: {error}");
                std::process::exit(1);
            }
        };
        print!("{text}");
        return;
    }

    info!(target: "platform", "Platform: {}", loaded.document.name());
    match &loaded.document {
        ManifestDocument::Author(manifest) => {
            info!(target: "platform", "Units:    {}", manifest.units.len());
            info!(target: "platform", "Buses:    {}", manifest.buses.len());
        }
        ManifestDocument::Expanded(expanded) => {
            let units: usize = expanded
                .domains
                .iter()
                .map(|domain| domain.units.len())
                .sum();
            let buses: usize = expanded
                .domains
                .iter()
                .map(|domain| domain.buses.len())
                .sum();
            info!(target: "platform", "Domains:  {}", expanded.domains.len());
            info!(target: "platform", "Units:    {units}");
            info!(target: "platform", "Buses:    {buses}");
        }
    }

    let timeline_output = report::timeline::from_args(&parsed);

    // The EM-1 adapter folds the K230 soc/little/big description into the
    // single dual-core machine `boot_riscv_linux` boots. Preflight listings
    // above keep showing the authored document.
    let (document, em1) = match composition::adapters::em1::fold(manifest_dir, &loaded.document) {
        Ok(result) => result,
        Err(error) => {
            error!(target: "cli", "EM-1 adapter: {error}");
            std::process::exit(1);
        }
    };

    let has_boot = document.boot().is_some_and(|boot| boot.firmware.is_some())
        || parsed.str("--firmware").is_some();
    if has_boot {
        let expanded = match expand_document(&document) {
            Ok(expanded) => expanded,
            Err(error) => {
                error!(target: "cli", "Error expanding manifest: {error}");
                std::process::exit(1);
            }
        };
        let mut plan = match boot_plan(&expanded, manifest_dir) {
            Ok(plan) => plan,
            Err(error) => {
                error!(target: "cli", "{error}");
                std::process::exit(1);
            }
        };
        let interactive = !parsed.flag("--batch");
        let max_steps = if interactive {
            u64::MAX
        } else {
            parsed.num("--steps", 100_000_000u64)
        };
        boot_riscv_linux(
            &mut plan,
            manifest_dir,
            &parsed,
            max_steps,
            interactive,
            &diag,
            timeline_output.as_ref(),
            em1.as_ref(),
        );
        return;
    }

    // A bzImage boot needs seconds of guest time, unlike flat payloads.
    #[cfg(target_arch = "x86_64")]
    let bzimage_manifest = match &document {
        ManifestDocument::Author(manifest) => manifest_has_bzimage(&manifest.units, manifest_dir),
        ManifestDocument::Expanded(expanded) => expanded
            .root_manifest()
            .is_some_and(|manifest| manifest_has_bzimage(&manifest.units, manifest_dir)),
    };
    #[cfg(not(target_arch = "x86_64"))]
    let bzimage_manifest = false;
    let run_time = parsed.num(
        "--time",
        if bzimage_manifest {
            10_000_000_000
        } else {
            10_000
        },
    );
    let quantum = parsed.num(
        "--quantum",
        if bzimage_manifest {
            100_000_000
        } else {
            1_000_000
        },
    );

    let max_reboots = parsed.num("--max-reboots", 0);
    let mut reboots = 0u64;
    let mut sim_now = 0u64;
    loop {
        let mut built = match build_platform(
            &document,
            manifest_dir,
            checker_mode,
            timeline_output
                .as_ref()
                .map(|output| Arc::clone(&output.handle)),
        ) {
            Ok(r) => r,
            Err(e) => {
                error!(target: "cli", "Error building platform: {e}");
                std::process::exit(1);
            }
        };

        let always_on = built
            .platform
            .domains
            .iter()
            .filter(|domain| built.platform.is_always_on(&domain.path))
            .count();
        info!(
            target: "sched",
            "Power: {} domains, {} always_on, {} grants",
            built.platform.domains.len(),
            always_on,
            built.platform.power_grants().len()
        );

        if built.exec_units.is_empty() {
            info!(target: "sched", "No executable units found. Nothing to simulate.");
            return;
        }

        let mut scheduler = Scheduler::new(quantum);
        if let Some(output) = &timeline_output {
            scheduler.attach_timeline(Arc::clone(&output.handle));
        }
        for scope in &mut built.scopes {
            scheduler.add_scope(scope.id);
            for unit in &scope.units {
                scheduler.add_unit_in_scope(scope.id, Arc::clone(unit));
            }
            for bus in std::mem::take(&mut scope.sync_buses) {
                scheduler.attach_sync_bus_in_scope(scope.id, bus);
            }
        }
        scheduler.set_now_ns(sim_now);

        let scope_ids: Vec<ScopeId> = built.scopes.iter().map(|scope| scope.id).collect();
        info!(target: "sched", "Execution scopes: {}", built.scopes.len());
        info!(
            target: "sched",
            "Boundaries: {}",
            built.platform.boundaries().len()
        );
        for scope in &built.scopes {
            info!(
                target: "sched",
                "  [scope {}] mode={} units={} buses={}",
                scope.id,
                scope.mode.name(),
                scope.exec_units,
                scope.sync_buses.len()
            );
        }
        for id in &scope_ids {
            if let Err(error) = built.platform.start_scope(*id) {
                error!(target: "sched", "{error}");
                std::process::exit(1);
            }
            if let Err(error) = scheduler.start_scope(*id) {
                error!(target: "sched", "{error}");
                std::process::exit(1);
            }
        }
        for (id, kind, _) in &built.exec_units {
            info!(target: "sched", "  [exec] {id} ({kind})");
        }

        info!(
            target: "sched",
            "Running simulation for {} ns (quantum={}ns, {} executable units)",
            run_time,
            quantum,
            built.exec_units.len()
        );

        let host_bridge = timeline_output
            .as_ref()
            .map(|_| rhetsim_core::time::HostTimeBridge::new(scheduler.now_ns()));

        match scheduler.run_default(run_time) {
            Ok(stats) => {
                info!(target: "sched", "Simulation complete:");
                info!(target: "sched", "  Quanta executed: {}", stats.quanta_executed);
                info!(target: "sched", "  Total ns elapsed: {}", stats.total_ns_elapsed);
                if let (Some(output), Some(bridge)) = (&timeline_output, &host_bridge) {
                    let (host_ns, sim_ns) = bridge.observe();
                    if let Ok(mut timeline) = output.handle.lock() {
                        let _ = timeline.record_observed_domain_sample(
                            sim_ns,
                            rhetsim_core::time::ClockDomain::KvmHost,
                            sim_ns,
                            "kvm.host_sample",
                            format!("host_elapsed_ns={host_ns} sim_ns={sim_ns}"),
                        );
                    }
                }
                report_checker(built.checker.as_ref());
            }
            Err(e) => {
                report_checker(built.checker.as_ref());
                error!(target: "sched", "Simulation error: {e}");
                if let Some(output) = &timeline_output {
                    report::timeline::finish(output);
                }
                std::process::exit(1);
            }
        }

        for id in &scope_ids {
            let _ = built.platform.stop_scope(*id);
            let _ = scheduler.stop_scope(*id);
        }
        let reset = built.exec_units.iter().any(|(_, _, unit)| {
            unit.lock()
                .map(|unit| unit.reset_requested())
                .unwrap_or(false)
        });
        sim_now = scheduler.now_ns();
        if !reset {
            break;
        }
        if reboots >= max_reboots {
            warn!(
                target: "sched",
                "guest reset requested but --max-reboots ({max_reboots}) is exhausted"
            );
            break;
        }
        reboots += 1;
        info!(
            target: "sched",
            "guest reset: rebooting ({reboots}/{max_reboots})"
        );
        report::timeline::record(
            timeline_output.as_ref(),
            scheduler.now_ns(),
            rhetsim_core::time::ClockDomain::Sim,
            "sched.reboot",
            format!("reboot={reboots}/{max_reboots}"),
        );
        drop(scheduler);
    }

    if let Some(output) = &timeline_output {
        report::timeline::finish(output);
    }
}

// ── Boot path: firmware + kernel direct execution ─────────────

enum IdleOutcome {
    /// At least one parked hart woke on a pending interrupt.
    Woke,
    /// Virtual time advanced but the next deadline is still ahead.
    Continue,
    /// No enabled wake source exists; WFI must behave as a NOP.
    NoSource,
}

/// Earliest enabled timer deadline across the parked harts. `Some(0)` means a
/// timer is already due; deadlines beyond [`IDLE_HORIZON_TICKS`] are ignored.
pub(crate) fn next_idle_delta(
    clint: &Clint,
    cpus: &[rhetsim_cpu_riscv::RiscvCpu],
    device_deadline: Option<u64>,
) -> Option<u64> {
    let mtime = clint.mtime();
    let mut best: Option<u64> = None;
    for (hart, cpu) in cpus.iter().enumerate() {
        if cpu.is_halted() {
            continue;
        }
        let mie = cpu.csr().mie;
        if mie & csr::MIP_MTIP != 0 {
            let deadline = clint.mtimecmp(hart);
            if deadline <= mtime {
                return Some(0);
            }
            let delta = deadline - mtime;
            if delta <= IDLE_HORIZON_TICKS {
                best = Some(best.map_or(delta, |b| b.min(delta)));
            }
        }
        if cpu.csr().sstc_active && mie & csr::MIP_STIP != 0 {
            let now = cpu.time();
            let deadline = cpu.csr().stimecmp;
            if deadline <= now {
                return Some(0);
            }
            let delta = deadline - now;
            if delta <= IDLE_HORIZON_TICKS {
                best = Some(best.map_or(delta, |b| b.min(delta)));
            }
        }
    }
    if let Some(deadline) = device_deadline {
        if deadline <= mtime {
            return Some(0);
        }
        let delta = deadline - mtime;
        best = Some(best.map_or(delta, |b| b.min(delta)));
    }
    best
}

/// Advance virtual time while every non-halted hart is parked in WFI.
///
/// Batch runs jump straight to the next timer deadline (or a capped slice).
/// Interactive runs pace the jump to real time in 10 ms slices and sleep
/// between them, so the host stops spinning while the guest idles and typed
/// input is still polled regularly.
fn idle_wait(
    clint: &Clint,
    cpus: &mut [rhetsim_cpu_riscv::RiscvCpu],
    interactive: bool,
    device_deadline: Option<u64>,
) -> IdleOutcome {
    if cpus
        .iter_mut()
        .any(|cpu| !cpu.is_halted() && cpu.wake_from_wfi())
    {
        return IdleOutcome::Woke;
    }

    let delta = next_idle_delta(clint, cpus, device_deadline);
    let advance = match delta {
        Some(delta) if delta > 0 => delta.min(if interactive {
            IDLE_SLICE_TICKS
        } else {
            IDLE_BATCH_JUMP
        }),
        // No timer: keep the guest clock and input polling moving.
        None if interactive => IDLE_SLICE_TICKS,
        _ => 0,
    };

    if advance > 0 {
        if interactive {
            let seconds = advance as f64 / TIMEBASE_HZ as f64;
            std::thread::sleep(Duration::from_secs_f64(seconds));
        }
        clint.tick(advance);
        for cpu in cpus.iter_mut() {
            if !cpu.is_halted() {
                cpu.advance_idle_time(advance);
            }
        }
        if cpus
            .iter_mut()
            .any(|cpu| !cpu.is_halted() && cpu.wake_from_wfi())
        {
            return IdleOutcome::Woke;
        }
    }

    match delta {
        Some(delta) if delta > advance => IdleOutcome::Continue,
        None if interactive => IdleOutcome::Continue,
        _ => IdleOutcome::NoSource,
    }
}

/// First virtio-mmio window and PLIC source used by `--virtio-blk`.
const VIRTIO_MMIO_FIRST_BASE: u64 = 0x1000_1000;
/// UART0 occupies PLIC source 10; virtio-mmio devices start at source 1.
const VIRTIO_MMIO_FIRST_IRQ: u32 = 1;
/// Fixed MAC for the RISC-V virtio-net NIC (QEMU's 52:54:00 prefix).
const VIRTIO_NET_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// MAC for the optional virtio-pci NIC.
const VIRTIO_PCI_NET_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x57];

/// QEMU-virt PCIe host bridge layout: ECAM at 0x3000_0000 (16 buses) and a
/// 1 GiB 32-bit memory window at 0x4000_0000.
const PCI_ECAM_BASE: u64 = 0x3000_0000;
const PCI_ECAM_SIZE: u64 = 0x0100_0000;
const PCI_MMIO_BASE: u64 = 0x4000_0000;
const PCI_MMIO_SIZE: u64 = 0x4000_0000;
/// First PLIC source used for the root ports' INTA#..INTD# lines. Each used
/// root port reserves four consecutive sources.
const PCI_INTX_IRQ_BASE: u32 = 32;
const PCI_INTX_LINES_PER_PORT: u32 = 4;
/// Root ports are 00:04.0, 00:08.0, ... as created by `PciHost::next_bdf`.
const PCI_ROOT_PORT_FIRST_DEV: u32 = 4;
const PCI_ROOT_PORT_STRIDE: u32 = 4;
/// PCIe functions attached to the host bridge.
enum PciDeviceSpec {
    Blk { disk: String },
    Net { kind: NetBackendKind },
}

/// Device-tree description of the QEMU-virt PCIe host bridge.
#[derive(Clone, Copy)]
struct PciDtSpec {
    ecam_base: u64,
    ecam_size: u64,
    mmio_base: u64,
    mmio_size: u64,
    /// Number of used root ports; one function per port.
    devices: u32,
}

impl PciDtSpec {
    fn qemu_virt(devices: u32) -> Self {
        Self {
            ecam_base: PCI_ECAM_BASE,
            ecam_size: PCI_ECAM_SIZE,
            mmio_base: PCI_MMIO_BASE,
            mmio_size: PCI_MMIO_SIZE,
            devices,
        }
    }
}

fn mem_access_bytes(size: MemAccessSize) -> OmniResult<usize> {
    match size {
        MemAccessSize::U8 => Ok(1),
        MemAccessSize::U16 => Ok(2),
        MemAccessSize::U32 => Ok(4),
        MemAccessSize::U64 => Ok(8),
        MemAccessSize::U128 => Err(OmniError::InvalidAccessSize(16)),
    }
}

/// ECAM (MMCONFIG) window backed by the PCI host bridge.
struct PciEcamTarget {
    pci: Arc<Mutex<PciHost>>,
    base: u64,
    size: u64,
}

impl MemTarget for PciEcamTarget {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let len = mem_access_bytes(size)?;
        let mut data = [0u8; 8];
        let addr = self.base + offset;
        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        if !pci.ecam_read(addr, &mut data[..len]) {
            return Err(OmniError::AddressNotMapped(addr));
        }
        Ok(u64::from_le_bytes(data))
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        let len = mem_access_bytes(size)?;
        let bytes = value.to_le_bytes();
        let addr = self.base + offset;
        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        if !pci.ecam_write(addr, &bytes[..len]) {
            return Err(OmniError::AddressNotMapped(addr));
        }
        Ok(())
    }
}

/// PCI memory window that routes BAR accesses to the attached functions.
struct PciMmioTarget {
    pci: Arc<Mutex<PciHost>>,
    base: u64,
    size: u64,
}

impl MemTarget for PciMmioTarget {
    fn target_id(&self) -> u32 {
        0
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let len = mem_access_bytes(size)?;
        let mut data = [0u8; 8];
        let addr = self.base + offset;
        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        if !pci.mmio_read(addr, &mut data[..len]) {
            return Err(OmniError::AddressNotMapped(addr));
        }
        Ok(u64::from_le_bytes(data))
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        let len = mem_access_bytes(size)?;
        let bytes = value.to_le_bytes();
        let addr = self.base + offset;
        let mut pci = self.pci.lock().map_err(|_| PciHost::lock_error())?;
        if !pci.mmio_write(addr, &bytes[..len]) {
            return Err(OmniError::AddressNotMapped(addr));
        }
        Ok(())
    }
}

/// No MSI controller is described on the RISC-V platform, so the guest uses
/// the root port's INTx line; MSI-X sends (if ever attempted) are dropped.
struct NullMsiSender;

impl MsiSender for NullMsiSender {
    fn send_msi(&self, _desc: &MsiDesc) -> OmniResult<()> {
        Ok(())
    }
}

struct VirtioBlkSpec {
    disk: String,
    base: u64,
    irq: u32,
    size: u64,
}

/// Collect virtio-mmio block devices declared by manifest units.
fn manifest_virtio_blk_specs(view: &DomainView<'_>, manifest_dir: &Path) -> Vec<VirtioBlkSpec> {
    let mut specs = Vec::new();
    for unit in view.units_of_kind("rhetsim-io-virtio-blk") {
        let Some(disk) = unit.config.get("disk").and_then(|value| value.as_str()) else {
            warn!(target: "platform", "virtio-blk unit '{}' has no disk path", unit.id);
            continue;
        };
        let index = specs.len() as u64;
        let base = unit
            .config
            .get("base")
            .and_then(|value| value.as_u64())
            .unwrap_or(VIRTIO_MMIO_FIRST_BASE + index * VIRTIO_MMIO_SIZE);
        let irq = unit
            .config
            .get("irq")
            .and_then(|value| value.as_u64())
            .unwrap_or(u64::from(VIRTIO_MMIO_FIRST_IRQ) + index) as u32;
        let size = unit
            .config
            .get("size")
            .and_then(|value| value.as_u64())
            .unwrap_or(VIRTIO_MMIO_SIZE);
        specs.push(VirtioBlkSpec {
            disk: resolve_disk(disk, manifest_dir),
            base,
            irq,
            size,
        });
    }
    specs
}

/// Collect virtio-mmio block devices from `--virtio-blk` flags.
fn cli_virtio_blk_specs(parsed: &ParsedArgs, manifest_dir: &Path) -> Vec<VirtioBlkSpec> {
    parsed
        .str_all("--virtio-blk")
        .iter()
        .enumerate()
        .map(|(index, disk)| VirtioBlkSpec {
            disk: resolve_disk(disk, manifest_dir),
            base: VIRTIO_MMIO_FIRST_BASE + index as u64 * VIRTIO_MMIO_SIZE,
            irq: VIRTIO_MMIO_FIRST_IRQ + index as u32,
            size: VIRTIO_MMIO_SIZE,
        })
        .collect()
}

fn resolve_disk(path: &str, manifest_dir: &Path) -> String {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_string_lossy().into_owned()
    } else {
        manifest_dir.join(path).to_string_lossy().into_owned()
    }
}

/// Parse a `--memory` override for manifest-mode boots.
fn memory_override_size(parsed: &ParsedArgs) -> Option<u64> {
    let value = parsed.str("-m")?;
    match quick::parse_size(&value) {
        Ok(size) if size > 0 => Some(size),
        _ => {
            error!(target: "boot", "invalid memory size '{value}'");
            std::process::exit(2);
        }
    }
}

/// Patch `/chosen`, the memory size, virtio-mmio nodes and the reset finisher
/// into a DTB.
struct BoundaryDtSpec<'a> {
    base: u64,
    size: u64,
    irq: Option<u32>,
    boundary_id: &'a str,
    side: &'a str,
}

#[allow(clippy::too_many_arguments)]
fn patch_boot_dtb(
    data: &[u8],
    bootargs: Option<&str>,
    initrd: Option<(u64, u64)>,
    memory_size: Option<u64>,
    virtio_nodes: &[(u64, u64, u32)],
    boundary_nodes: &[BoundaryDtSpec<'_>],
    pci: Option<&PciDtSpec>,
    reset_mmio: Option<u64>,
) -> Result<Vec<u8>, String> {
    let mut fdt = Fdt::parse(data).map_err(|error| error.to_string())?;
    fdt.patch_chosen(&ChosenPatch {
        bootargs: bootargs.map(str::to_string),
        initrd,
    })
    .map_err(|error| error.to_string())?;
    if let Some(size) = memory_size {
        let node = find_node_with_device_type(&mut fdt.root, "memory")
            .ok_or_else(|| "DTB has no memory node".to_string())?;
        let base = node
            .cells("reg")
            .and_then(|cells| match cells.as_slice() {
                [high, low, ..] => Some((u64::from(*high) << 32) | u64::from(*low)),
                _ => None,
            })
            .ok_or_else(|| "memory node has no usable reg property".to_string())?;
        node.set_property(Property::cells("reg", &address_size_cells(base, size)));
    }
    if let Some(base) = reset_mmio {
        if let Some(node) = find_test_node(&mut fdt.root) {
            node.name = format!("test@{base:x}");
            node.set_property(Property::cells(
                "reg",
                &address_size_cells(base, SIFIVE_TEST_SIZE),
            ));
        }
    }
    if !virtio_nodes.is_empty() {
        let plic = plic_phandle(&fdt.root).ok_or_else(|| "DTB has no PLIC phandle".to_string())?;
        let nodes: Vec<Node> = virtio_nodes
            .iter()
            .map(|(base, size, irq)| {
                let mut node = Node::new(format!("virtio_mmio@{base:x}"));
                node.set_property(Property::strings("compatible", &["virtio,mmio"]));
                node.set_property(Property::cells("reg", &address_size_cells(*base, *size)));
                node.set_property(Property::cells("interrupt-parent", &[plic]));
                node.set_property(Property::cells("interrupts", &[*irq]));
                node
            })
            .collect();
        let parent = match fdt
            .root
            .children
            .iter()
            .position(|child| child.name == "soc")
        {
            Some(index) => &mut fdt.root.children[index],
            None => &mut fdt.root,
        };
        for node in nodes {
            // Generated DTBs already carry the nodes; only add missing ones.
            if parent.child(&node.name).is_none() {
                parent.add_child(node);
            }
        }
    }
    if !boundary_nodes.is_empty() {
        let plic = if boundary_nodes.iter().any(|node| node.irq.is_some()) {
            Some(plic_phandle(&fdt.root).ok_or_else(|| "DTB has no PLIC phandle".to_string())?)
        } else {
            None
        };
        let nodes: Vec<Node> = boundary_nodes
            .iter()
            .map(|spec| {
                let mut node = Node::new(format!("channel@{:x}", spec.base));
                node.set_property(Property::strings(
                    "compatible",
                    &["rhetsim,boundary-channel"],
                ));
                node.set_property(Property::cells(
                    "reg",
                    &address_size_cells(spec.base, spec.size),
                ));
                if let (Some(irq), Some(plic)) = (spec.irq, plic) {
                    node.set_property(Property::cells("interrupt-parent", &[plic]));
                    node.set_property(Property::cells("interrupts", &[irq]));
                }
                node.set_property(Property::string("rhetsim,boundary-id", spec.boundary_id));
                node.set_property(Property::string("rhetsim,side", spec.side));
                node.set_property(Property::string("status", "okay"));
                node
            })
            .collect();
        let parent = match fdt
            .root
            .children
            .iter()
            .position(|child| child.name == "soc")
        {
            Some(index) => &mut fdt.root.children[index],
            None => &mut fdt.root,
        };
        for node in nodes {
            if parent.child(&node.name).is_none() {
                parent.add_child(node);
            }
        }
    }
    if let Some(pci) = pci {
        let plic = plic_phandle(&fdt.root).ok_or_else(|| "DTB has no PLIC phandle".to_string())?;
        let mut node = Node::new(format!("pci@{:x}", pci.ecam_base));
        node.set_property(Property::strings("compatible", &["pci-host-ecam-generic"]));
        node.set_property(Property::string("device_type", "pci"));
        node.set_property(Property::cells("#address-cells", &[3]));
        node.set_property(Property::cells("#size-cells", &[2]));
        node.set_property(Property::cells("#interrupt-cells", &[1]));
        node.set_property(Property::cells(
            "reg",
            &address_size_cells(pci.ecam_base, pci.ecam_size),
        ));
        let last_bus = (pci.ecam_size / 0x10_0000).saturating_sub(1) as u32;
        node.set_property(Property::cells("bus-range", &[0, last_bus]));
        // One 32-bit memory window mapped 1:1 into CPU physical space.
        node.set_property(Property::cells(
            "ranges",
            &[
                0x0200_0000,
                (pci.mmio_base >> 32) as u32,
                pci.mmio_base as u32,
                (pci.mmio_base >> 32) as u32,
                pci.mmio_base as u32,
                (pci.mmio_size >> 32) as u32,
                pci.mmio_size as u32,
            ],
        ));
        node.set_property(Property::cells("interrupt-map-mask", &[0xffff, 0, 0, 7]));
        let mut map = Vec::with_capacity(pci.devices as usize * 4 * 6);
        for port in 0..pci.devices {
            let devfn = (PCI_ROOT_PORT_FIRST_DEV + port * PCI_ROOT_PORT_STRIDE) << 11;
            let irq_base = PCI_INTX_IRQ_BASE + port * PCI_INTX_LINES_PER_PORT;
            for pin in 1..=4u32 {
                map.extend_from_slice(&[devfn, 0, 0, pin, plic, irq_base + pin - 1]);
            }
        }
        node.set_property(Property::cells("interrupt-map", &map));
        if fdt.root.child(&node.name).is_none() {
            fdt.root.add_child(node);
        }
    }
    fdt.to_bytes().map_err(|error| error.to_string())
}

fn address_size_cells(base: u64, size: u64) -> Vec<u32> {
    vec![
        (base >> 32) as u32,
        base as u32,
        (size >> 32) as u32,
        size as u32,
    ]
}

fn find_node_with_device_type<'a>(node: &'a mut Node, kind: &str) -> Option<&'a mut Node> {
    if node.string("device_type") == Some(kind) {
        return Some(node);
    }
    for child in &mut node.children {
        if let Some(found) = find_node_with_device_type(child, kind) {
            return Some(found);
        }
    }
    None
}

/// Find the SiFive test finisher node (the syscon used by poweroff/reboot).
fn find_test_node(node: &mut Node) -> Option<&mut Node> {
    if node.name.starts_with("test@") {
        return Some(node);
    }
    for child in &mut node.children {
        if let Some(found) = find_test_node(child) {
            return Some(found);
        }
    }
    None
}

fn plic_phandle(node: &Node) -> Option<u32> {
    if let Some(compatible) = node.property("compatible") {
        let is_plic = compatible
            .as_strings()
            .is_some_and(|values| values.contains(&"riscv,plic0"))
            || compatible.as_str() == Some("riscv,plic0");
        if is_plic {
            return node
                .cells("phandle")
                .and_then(|cells| cells.first().copied());
        }
    }
    node.children.iter().find_map(plic_phandle)
}

/// [`GuestMem`] view over a DRAM host memory object for device DMA.
struct DramGuestMem {
    dram: Arc<dyn HostMemory>,
    base: u64,
    size: u64,
}

impl DramGuestMem {
    fn new(dram: Arc<dyn HostMemory>, base: u64, size: u64) -> Self {
        Self { dram, base, size }
    }

    fn check(&self, addr: u64, len: usize) -> OmniResult<()> {
        let end = addr
            .checked_add(len as u64)
            .ok_or(OmniError::AddressNotMapped(addr))?;
        let limit = self
            .base
            .checked_add(self.size)
            .ok_or(OmniError::AddressNotMapped(addr))?;
        if addr < self.base || end > limit {
            return Err(OmniError::AddressNotMapped(addr));
        }
        Ok(())
    }
}

impl GuestMem for DramGuestMem {
    fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
        self.check(addr, len)?;
        let mut out = vec![0u8; len];
        self.dram.read_bytes(addr - self.base, &mut out)?;
        Ok(out)
    }

    fn write_guest(&self, addr: u64, data: &[u8]) -> OmniResult<()> {
        self.check(addr, data.len())?;
        self.dram.write_bytes(addr - self.base, data)
    }
}
/// The selected KPU implementation. Both variants own the same MMIO window
/// and register contract; only the performance device defers completion.
enum KpuUnit {
    Functional(Arc<rhetsim_accel_kpu::Kpu>),
    Performance(Arc<rhetsim_perf_kpu::KpuPerf>),
}

impl KpuUnit {
    fn metrics(&self) -> Vec<rhetsim_core::metrics::MetricSample> {
        match self {
            KpuUnit::Functional(kpu) => {
                rhetsim_core::metrics::MetricsSource::sample_metrics(kpu.as_ref())
            }
            KpuUnit::Performance(kpu) => {
                rhetsim_core::metrics::MetricsSource::sample_metrics(kpu.as_ref())
            }
        }
    }

    fn metric(&self, name: &str) -> u64 {
        rhetsim_core::metrics::sample(&self.metrics(), name).unwrap_or(0)
    }

    fn jobs(&self) -> u64 {
        self.metric("jobs")
    }

    fn failed_jobs(&self) -> u64 {
        self.metric("failed_jobs")
    }

    fn kpu_steps(&self) -> u64 {
        self.metric("kpu_steps")
    }

    fn model_name(&self) -> &'static str {
        match self {
            KpuUnit::Functional(_) => "functional",
            KpuUnit::Performance(_) => "performance",
        }
    }

    fn add_timing(&self, timing: &TimingCoordinator) -> rhetsim_core::error::OmniResult<()> {
        match self {
            KpuUnit::Functional(_) => Ok(()),
            KpuUnit::Performance(kpu) => timing.add_model(
                kpu.id().clone(),
                kpu.kind(),
                Arc::clone(kpu) as Arc<dyn SharedTimingModel>,
            ),
        }
    }

    fn set_bus(&self, bus: Arc<MemBus>) {
        match self {
            KpuUnit::Functional(kpu) => kpu.set_bus(bus),
            KpuUnit::Performance(kpu) => kpu.set_bus(bus),
        }
    }

    fn pending(&self) -> bool {
        match self {
            KpuUnit::Functional(_) => false,
            KpuUnit::Performance(kpu) => kpu.next_event_tick().is_some(),
        }
    }

    fn snapshot(&self) -> Option<rhetsim_perf_kpu::PerfSnapshot> {
        match self {
            KpuUnit::Functional(_) => None,
            KpuUnit::Performance(_) => {
                let mut snapshot =
                    rhetsim_perf_kpu::PerfSnapshot::from_metric_samples(&self.metrics())?;
                snapshot.pending = self.pending();
                Some(snapshot)
            }
        }
    }
}

/// The selected AI2D implementation. Both variants own the same MMIO window
/// and register contract; only the performance device defers completion.
enum Ai2dUnit {
    Functional(Arc<rhetsim_accel_ai2d::Ai2d>),
    Performance(Arc<rhetsim_perf_ai2d::Ai2dPerf>),
}

impl Ai2dUnit {
    fn metrics(&self) -> Vec<rhetsim_core::metrics::MetricSample> {
        match self {
            Ai2dUnit::Functional(ai2d) => {
                rhetsim_core::metrics::MetricsSource::sample_metrics(ai2d.as_ref())
            }
            Ai2dUnit::Performance(ai2d) => {
                rhetsim_core::metrics::MetricsSource::sample_metrics(ai2d.as_ref())
            }
        }
    }

    fn metric(&self, name: &str) -> u64 {
        rhetsim_core::metrics::sample(&self.metrics(), name).unwrap_or(0)
    }

    fn jobs(&self) -> u64 {
        self.metric("jobs")
    }

    fn failed_jobs(&self) -> u64 {
        self.metric("failed_jobs")
    }

    fn work(&self) -> rhetsim_accel_ai2d::Ai2dWork {
        rhetsim_accel_ai2d::Ai2dWork {
            jobs: self.metric("jobs"),
            output_pixels: self.metric("output_pixels"),
            pad_pixels: self.metric("pad_pixels"),
            taps: self.metric("taps"),
            src_bytes: self.metric("src_bytes"),
            dst_bytes: self.metric("dst_bytes"),
            dma_reads: self.metric("dma_reads"),
            dma_writes: self.metric("dma_writes"),
        }
    }

    fn model_name(&self) -> &'static str {
        match self {
            Ai2dUnit::Functional(_) => "functional",
            Ai2dUnit::Performance(_) => "performance",
        }
    }

    fn add_timing(&self, timing: &TimingCoordinator) -> rhetsim_core::error::OmniResult<()> {
        match self {
            Ai2dUnit::Functional(_) => Ok(()),
            Ai2dUnit::Performance(ai2d) => timing.add_model(
                ai2d.id().clone(),
                ai2d.kind(),
                Arc::clone(ai2d) as Arc<dyn SharedTimingModel>,
            ),
        }
    }

    fn set_bus(&self, bus: Arc<MemBus>) {
        match self {
            Ai2dUnit::Functional(ai2d) => ai2d.set_bus(bus),
            Ai2dUnit::Performance(ai2d) => ai2d.set_bus(bus),
        }
    }

    fn pending(&self) -> bool {
        match self {
            Ai2dUnit::Functional(_) => false,
            Ai2dUnit::Performance(ai2d) => ai2d.snapshot().pending,
        }
    }

    fn snapshot(&self) -> Option<rhetsim_perf_ai2d::PerfSnapshot> {
        match self {
            Ai2dUnit::Functional(_) => None,
            Ai2dUnit::Performance(_) => {
                let mut snapshot =
                    rhetsim_perf_ai2d::PerfSnapshot::from_metric_samples(&self.metrics())?;
                snapshot.pending = self.pending();
                Some(snapshot)
            }
        }
    }

    fn last_duration_ns(&self) -> u64 {
        self.metric("last_duration_ns")
    }
}

pub(crate) type BootDram = (Arc<dyn MemTarget>, Arc<dyn HostMemory>);

/// Boot-owned UART unit built through the component catalog.
pub(crate) struct BootUart {
    pub(crate) unit: Arc<Mutex<Box<dyn Unit>>>,
    pub(crate) console: Arc<dyn ConsoleIo>,
    pub(crate) target: Arc<dyn MemTarget>,
}

impl BootUart {
    pub(crate) fn realize_irq(&self, sink: Arc<dyn IrqSink>, irq: u32) -> Result<(), String> {
        realize_boot_unit(&self.unit, None, Some((sink, irq)))
    }
}

/// Boot-owned NPU unit built through the component catalog.
struct BootNpu {
    unit: Arc<Mutex<Box<dyn Unit>>>,
    target: Arc<dyn MemTarget>,
    irq: u32,
}

/// Realize a boot-owned unit with a local IRQ router and optional DMA bus.
pub(crate) fn realize_boot_unit(
    unit: &Arc<Mutex<Box<dyn Unit>>>,
    mem_bus: Option<Arc<MemBus>>,
    irq: Option<(Arc<dyn IrqSink>, u32)>,
) -> Result<(), String> {
    let id = {
        let guard = unit
            .lock()
            .map_err(|_| "boot unit mutex poisoned".to_string())?;
        guard.id().clone()
    };
    let mut irq_router = IrqRouter::new();
    if let Some((sink, irq_num)) = irq {
        irq_router.register_line(&id, "irq", IrqLine::new(sink, irq_num));
    }
    let registry = rhetsim_core::registry::UnitRegistry::new();
    let mut ctx = RealizeCtx {
        mem_space: None,
        mem_bus,
        dma_ports: None,
        irq_router: &mut irq_router,
        registry: &registry,
    };
    let mut guard = unit
        .lock()
        .map_err(|_| "boot unit mutex poisoned".to_string())?;
    guard.realize(&mut ctx).map_err(|error| error.to_string())
}

/// Resolve a boot unit's fidelity against its component class.
fn boot_fidelity(
    desc: &ExpandedUnit,
    class: &rhetsim_component::class::ComponentClass,
) -> Result<FidelityLevel, String> {
    let mut warnings = Vec::new();
    let level = rhetsim_manifest::fidelity::resolve_fidelity(
        &desc.id,
        &desc.kind,
        desc.fidelity,
        &class.fidelities,
        &mut warnings,
    )
    .map_err(|error| error.to_string())?;
    for warning in warnings {
        warn!(target: "fidelity", "{}", warning);
    }
    Ok(level)
}

/// Resolve a boot unit's fidelity using the built-in catalog.
fn boot_unit_fidelity(desc: &ExpandedUnit) -> Result<FidelityLevel, String> {
    let catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    let class = catalog
        .get(&desc.kind)
        .ok_or_else(|| format!("component kind '{}' is not registered", desc.kind))?;
    boot_fidelity(desc, class)
}

/// Build a boot UART through the component catalog.
fn build_boot_uart(
    desc: Option<&ExpandedUnit>,
    id: &str,
    shift: u32,
    domain: &rhetsim_component::DomainPath,
    manifest_dir: &Path,
) -> Result<BootUart, String> {
    let catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    let class = catalog
        .get("rhetsim-io-uart")
        .ok_or_else(|| "UART class is not registered".to_string())?;
    let fidelity = match desc {
        Some(desc) => boot_fidelity(desc, class)?,
        None => FidelityLevel::Functional,
    };
    let rhetsim_component::ComponentFactory::Unit(factory) = class.factory_for(fidelity) else {
        return Err("rhetsim-io-uart is not a unit class".to_string());
    };
    let unit_id = UnitId::new(id);
    let config = serde_json::json!({ "reg_shift": shift });
    let ctx = rhetsim_component::ComponentBuildCtx {
        id: &unit_id,
        domain,
        kind: "rhetsim-io-uart",
        config: &config,
        backend: Default::default(),
        timing: Default::default(),
        fidelity,
        manifest_dir,
        mem_bus: None,
        function_reset: None,
        clock: None,
        timeline: crate::report::timeline::active(),
        trace_sink: None,
    };
    let unit = factory(&ctx).map_err(|error| error.to_string())?;
    let console = unit
        .console_io()
        .ok_or_else(|| format!("UART '{id}' did not expose ConsoleIo"))?;
    let unit = Arc::new(Mutex::new(unit));
    let target: Arc<dyn MemTarget> = Arc::new(UnitMemTarget::new(Arc::clone(&unit)));
    Ok(BootUart {
        unit,
        console,
        target,
    })
}

/// Build the boot NPU through the component catalog.
fn build_boot_npu(
    desc: &ExpandedUnit,
    base: u64,
    irq: u32,
    manifest_dir: &Path,
) -> Result<BootNpu, String> {
    let mut desc = desc.clone();
    if !desc.config.is_object() {
        desc.config = serde_json::json!({});
    }
    desc.config["base"] = serde_json::json!(base);

    let catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    let class = catalog
        .get("rhetsim-accel-npu")
        .ok_or_else(|| "NPU class is not registered".to_string())?;
    let fidelity = boot_fidelity(&desc, class)?;
    let rhetsim_component::ComponentFactory::Unit(factory) = class.factory_for(fidelity) else {
        return Err("rhetsim-accel-npu is not a unit class".to_string());
    };
    let unit_id = UnitId::new(desc.id.clone());
    let domain = rhetsim_component::DomainPath::root();
    let ctx = rhetsim_component::ComponentBuildCtx {
        id: &unit_id,
        domain: &domain,
        kind: &desc.kind,
        config: &desc.config,
        backend: desc.backend,
        timing: desc.timing,
        fidelity,
        manifest_dir,
        mem_bus: None,
        function_reset: None,
        clock: None,
        timeline: crate::report::timeline::active(),
        trace_sink: None,
    };
    let unit = factory(&ctx).map_err(|error| error.to_string())?;
    let unit = Arc::new(Mutex::new(unit));
    let target: Arc<dyn MemTarget> = Arc::new(UnitMemTarget::new(Arc::clone(&unit)));
    Ok(BootNpu { unit, target, irq })
}

/// Build the boot DRAM through the component catalog.
fn build_boot_dram(
    desc: &ExpandedUnit,
    size: usize,
    base: u64,
    domain: &rhetsim_component::DomainPath,
    manifest_dir: &Path,
) -> Result<BootDram, String> {
    let mut desc = desc.clone();
    if !desc.config.is_object() {
        desc.config = serde_json::json!({});
    }
    desc.config["size"] = serde_json::json!(size as u64);
    desc.config["base"] = serde_json::json!(base);

    let catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    let class = catalog
        .get("rhetsim-mem-dram")
        .ok_or_else(|| "DRAM class is not registered".to_string())?;
    let fidelity = boot_fidelity(&desc, class)?;
    let rhetsim_component::ComponentFactory::Memory(factory) = class.factory_for(fidelity) else {
        return Err("rhetsim-mem-dram is not a memory class".to_string());
    };
    let id = rhetsim_core::unit::UnitId::new(desc.id.clone());
    let ctx = rhetsim_component::ComponentBuildCtx {
        id: &id,
        domain,
        kind: &desc.kind,
        config: &desc.config,
        backend: desc.backend,
        timing: desc.timing,
        fidelity,
        manifest_dir,
        mem_bus: None,
        function_reset: None,
        clock: None,
        timeline: crate::report::timeline::active(),
        trace_sink: None,
    };
    let built = factory(&ctx).map_err(|error| error.to_string())?;
    let host = built
        .host
        .ok_or_else(|| "DRAM class did not provide HostMemory".to_string())?;
    Ok((built.target, host))
}

/// An active child domain prepared once before the reboot loop.
pub(crate) struct ActiveChildSpec<'a> {
    pub(crate) path: rhetsim_component::DomainPath,
    pub(crate) view: DomainView<'a>,
    pub(crate) boot: rhetsim_manifest::BootDesc,
    pub(crate) scope: ScopeId,
    pub(crate) assets: boot::child::ChildBootAssets,
    pub(crate) views: Vec<BootBoundaryViewHandle>,
}

/// Root- or child-side boundary view prepared for a boot machine.
pub(crate) struct BootBoundaryViewHandle {
    pub(crate) boundary_id: String,
    pub(crate) side: BoundarySideId,
    pub(crate) view_id: UnitId,
    #[allow(dead_code)] // Read by ChildMachine when active children execute (F1.9.2b).
    pub(crate) bus: String,
    pub(crate) window_base: u64,
    pub(crate) window_size: u64,
    pub(crate) irq: Option<u32>,
    pub(crate) irq_sink: Option<UnitId>,
    pub(crate) unit: Arc<Mutex<Box<dyn Unit>>>,
}

pub(crate) fn prepare_boundary_views(views: Vec<BootBoundaryView>) -> Vec<BootBoundaryViewHandle> {
    views
        .into_iter()
        .map(|view| BootBoundaryViewHandle {
            boundary_id: view.boundary_id,
            side: view.side,
            view_id: view.view_id,
            bus: view.bus,
            window_base: view.window_base,
            window_size: view.window_size,
            irq: view.irq,
            irq_sink: view.irq_sink,
            unit: Arc::new(Mutex::new(
                view.unit.expect("boundary view unit is present"),
            )),
        })
        .collect()
}

fn install_root_boundary_views(
    views: &[BootBoundaryViewHandle],
    bus: &mut MemBus,
    plic: Arc<rhetsim_intc_plic::Plic>,
    plic_id: &str,
    dram_base: u64,
    dram_size: u64,
) -> Result<(), String> {
    let dram_end = dram_base.saturating_add(dram_size);
    for view in views {
        let end = view
            .window_base
            .checked_add(view.window_size)
            .ok_or_else(|| format!("boundary view '{}' window overflows u64", view.view_id))?;
        if view.window_base < dram_end && dram_base < end {
            return Err(format!(
                "boundary view '{}' window [0x{:x}..0x{end:x}) overlaps DRAM",
                view.view_id, view.window_base
            ));
        }
        let irq = match (view.irq, view.irq_sink.as_ref()) {
            (Some(line), Some(sink)) => {
                if sink.as_str() != plic_id {
                    return Err(format!(
                        "boundary view '{}': irq sink '{}' must be the boot PLIC '{}'",
                        view.view_id, sink, plic_id
                    ));
                }
                Some((Arc::clone(&plic) as Arc<dyn IrqSink>, line))
            }
            (Some(_), None) => {
                return Err(format!(
                    "boundary view '{}' has an IRQ line but no sink",
                    view.view_id
                ));
            }
            _ => None,
        };
        realize_boot_unit(&view.unit, None, irq)?;
        let target: Arc<dyn MemTarget> = Arc::new(UnitMemTarget::new(Arc::clone(&view.unit)));
        bus.map(target, view.window_base, MemAttrs::rw(), None)
            .map_err(|error| {
                format!(
                    "boundary view '{}': map at 0x{:x}: {error}",
                    view.view_id, view.window_base
                )
            })?;
    }
    Ok(())
}

fn reset_boot_boundaries(boundaries: &mut [Box<dyn Boundary>]) -> Result<(), String> {
    for boundary in boundaries {
        boundary
            .reset()
            .map_err(|error| format!("boundary '{}': {error}", boundary.id()))?;
    }
    Ok(())
}

fn arm_boot_boundaries(boundaries: &mut [Box<dyn Boundary>]) -> Result<(), String> {
    for boundary in boundaries {
        if boundary.state() == BoundaryState::Created {
            boundary
                .arm()
                .map_err(|error| format!("boundary '{}': {error}", boundary.id()))?;
        }
    }
    Ok(())
}

/// Whether the child's dedicated scope is currently executing.
fn child_scope_runs(scopes: &[rhetsim_component::ExecutionScope], id: ScopeId) -> bool {
    scopes
        .iter()
        .find(|scope| scope.id() == id)
        .is_some_and(|scope| scope.is_running())
}

/// Validate an expanded document for multi-domain boot and realize passive
/// child domains. Runs before any firmware/kernel/DTB/initrd read.
fn resolve_opt_path(
    parsed: &ParsedArgs,
    flag: &str,
    manifest_val: Option<&str>,
    manifest_dir: &Path,
) -> Option<String> {
    if let Some(cli_val) = parsed.str(flag) {
        return Some(cli_val);
    }
    manifest_val.map(|name| manifest_dir.join(name).to_string_lossy().into_owned())
}

fn resolve_path(
    parsed: &ParsedArgs,
    flag: &str,
    manifest_val: Option<&str>,
    manifest_dir: &Path,
) -> String {
    if let Some(cli_val) = parsed.str(flag) {
        return cli_val;
    }
    let name = manifest_val.unwrap_or_else(|| {
        error!(target: "boot", "Missing {flag} in manifest [boot] section and no {flag} CLI override");
        std::process::exit(1);
    });
    let p = manifest_dir.join(name);
    p.to_string_lossy().into_owned()
}

fn read_required(path: &str, label: &str) -> Vec<u8> {
    match std::fs::read(path) {
        Ok(data) => data,
        Err(e) => {
            error!(target: "loader", "Failed to read {label} at '{path}': {e}");
            std::process::exit(1);
        }
    }
}

// ── Generic scheduler path ────────────────────────────────────

/// Parse repeatable `--dump-mem ADDR:LEN` options; values are hexadecimal and
/// may carry a `0x` prefix.
fn parse_mem_dumps(parsed: &ParsedArgs) -> Vec<(u64, usize)> {
    parsed
        .str_all("--dump-mem")
        .iter()
        .map(|spec| parse_mem_dump_spec(spec))
        .collect()
}

/// Parse repeatable `--dump-mem-bin ADDR:LEN:PATH` options; the path names a
/// file that receives the raw guest DRAM bytes at exit.
fn parse_mem_bin_dumps(parsed: &ParsedArgs) -> Vec<(u64, usize, String)> {
    parsed
        .str_all("--dump-mem-bin")
        .into_iter()
        .map(|spec| {
            let mut parts = spec.splitn(3, ':');
            let (Some(addr), Some(len), Some(path)) = (parts.next(), parts.next(), parts.next())
            else {
                error!(target: "boot", "invalid --dump-mem-bin '{spec}' (want ADDR:LEN:PATH)");
                std::process::exit(2);
            };
            let (addr, len) = parse_mem_dump_spec(&format!("{addr}:{len}"));
            (addr, len, path.to_string())
        })
        .collect()
}

/// One `--child-uart-input-at` chunk resolved to an active child index.
#[derive(Debug)]
struct ChildUartInputSpec {
    child: usize,
    at_ticks: u64,
    path: std::path::PathBuf,
}

/// Resolve a child domain name to its active-child index.
fn child_index(children: &[rhetsim_component::DomainPath], domain: &str) -> Option<usize> {
    children.iter().position(|path| path.as_str() == domain)
}

/// Parse repeatable `--child-uart-input-at DOMAIN:MS:PATH` chunks. Input files
/// are read by the caller so parse errors stay separate from read errors.
fn parse_child_uart_inputs(
    parsed: &ParsedArgs,
    timebase_hz: u64,
    children: &[rhetsim_component::DomainPath],
) -> Result<Vec<ChildUartInputSpec>, String> {
    let mut specs = Vec::new();
    for spec in parsed.str_all("--child-uart-input-at") {
        let mut parts = spec.splitn(3, ':');
        let (Some(domain), Some(millis), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!(
                "invalid --child-uart-input-at '{spec}' (want DOMAIN:MS:PATH)"
            ));
        };
        let child = child_index(children, domain).ok_or_else(|| {
            format!("--child-uart-input-at: '{domain}' is not an active child domain")
        })?;
        let millis: u64 = millis.trim().parse().map_err(|_| {
            format!("invalid child input delay '{millis}' in --child-uart-input-at")
        })?;
        specs.push(ChildUartInputSpec {
            child,
            at_ticks: millis.saturating_mul(timebase_hz / 1000),
            path: std::path::PathBuf::from(path),
        });
    }
    Ok(specs)
}

/// Parse repeatable `--child-stop-marker DOMAIN:MARKER` options. A marker must
/// match a complete child UART output line.
fn parse_child_stop_markers(
    parsed: &ParsedArgs,
    children: &[rhetsim_component::DomainPath],
) -> Result<Vec<(usize, Vec<u8>)>, String> {
    let mut markers = Vec::new();
    for spec in parsed.str_all("--child-stop-marker") {
        let Some((domain, marker)) = spec.split_once(':') else {
            return Err(format!(
                "invalid --child-stop-marker '{spec}' (want DOMAIN:MARKER)"
            ));
        };
        if marker.is_empty() {
            return Err(format!("--child-stop-marker '{spec}' has an empty marker"));
        }
        let child = child_index(children, domain).ok_or_else(|| {
            format!("--child-stop-marker: '{domain}' is not an active child domain")
        })?;
        markers.push((child, marker.as_bytes().to_vec()));
    }
    Ok(markers)
}

/// Whether the tail contains `marker` as a complete line (ignoring `\r`).
fn tail_has_marker_line(tail: &[u8], marker: &[u8]) -> bool {
    tail.split(|byte| *byte == b'\n')
        .any(|line| line.strip_suffix(b"\r".as_slice()).unwrap_or(line) == marker)
}

/// Parse repeatable `--uart-input-at MS:PATH` chunks; `MS` is guest time in
/// milliseconds.
fn parse_timed_uart_inputs(
    parsed: &ParsedArgs,
    flag: &str,
    timebase_hz: u64,
) -> Vec<(u64, Vec<u8>)> {
    parsed
        .str_all(flag)
        .into_iter()
        .map(|spec| {
            let Some((delay, path)) = spec.split_once(':') else {
                error!(target: "console", "invalid {flag} '{spec}' (want MS:PATH)");
                std::process::exit(2);
            };
            let millis: u64 = delay.trim().parse().unwrap_or_else(|_| {
                error!(target: "console", "invalid delay '{delay}' in {flag}");
                std::process::exit(2);
            });
            let data = match std::fs::read(path) {
                Ok(data) => data,
                Err(e) => {
                    error!(target: "console", "Failed to read UART input '{path}': {e}");
                    std::process::exit(1);
                }
            };
            (millis.saturating_mul(timebase_hz / 1000), data)
        })
        .collect()
}

/// Require `path` to be an existing FIFO; print a clear error otherwise.
fn require_fifo(path: &str, flag: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::metadata(path) {
        Ok(meta) if meta.file_type().is_fifo() => true,
        Ok(_) => {
            error!(target: "console", "{flag} '{path}' is not a FIFO (create it with mkfifo)");
            false
        }
        Err(error) => {
            error!(target: "console", "{flag} '{path}': {error}");
            false
        }
    }
}

/// Push host bytes from an auxiliary-UART FIFO into the current boot's UART.
/// The FIFO is opened non-blocking so startup does not wait for a writer.
fn aux_uart_fifo_loop(path: &str, slot: Arc<Mutex<Option<Arc<dyn ConsoleIo>>>>) {
    let Ok(c_path) = std::ffi::CString::new(path) else {
        error!(target: "console", "aux UART FIFO path contains a NUL byte");
        return;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        error!(
            target: "console",
            "Failed to open aux UART FIFO '{path}': {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut buf = [0u8; 256];
    loop {
        match file.read(&mut buf) {
            Ok(0) => std::thread::sleep(Duration::from_millis(10)),
            Ok(n) => {
                let uart = slot.lock().ok().and_then(|slot| slot.clone());
                if let Some(uart) = uart {
                    uart.push_input(&buf[..n]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                warn!(target: "console", "aux UART FIFO '{path}' read failed: {error}");
                break;
            }
        }
    }
}

fn parse_mem_dump_spec(spec: &str) -> (u64, usize) {
    let Some((addr, len)) = spec.split_once(':') else {
        error!(target: "boot", "invalid --dump-mem '{spec}' (want ADDR:LEN)");
        std::process::exit(2);
    };
    let parse = |value: &str| -> u64 {
        let value = value.trim();
        let digits = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .unwrap_or(value);
        match u64::from_str_radix(digits, 16) {
            Ok(parsed) => parsed,
            Err(_) => {
                error!(target: "boot", "invalid hex value '{value}' in --dump-mem");
                std::process::exit(2);
            }
        }
    };
    (parse(addr), parse(len) as usize)
}

/// Hex-dump guest memory ranges through the DRAM unit at exit.
fn dump_guest_memory(dram: &dyn HostMemory, base: u64, ranges: &[(u64, usize)]) {
    for &(addr, len) in ranges {
        let Some(offset) = addr.checked_sub(base) else {
            warn!(target: "boot", "dump range 0x{addr:X} is below DRAM base 0x{base:X}");
            continue;
        };
        let mut buf = vec![0u8; len];
        if let Err(err) = dram.read_bytes(offset, &mut buf) {
            warn!(target: "boot", "dump of 0x{addr:X}+0x{len:X} failed: {err}");
            continue;
        }
        info!(
            target: "boot",
            "memory dump 0x{:X}..0x{:X}:", addr, addr + len as u64
        );
        for (line, chunk) in buf.chunks(16).enumerate() {
            let mut hex = String::with_capacity(chunk.len() * 3);
            for byte in chunk {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x} ");
            }
            info!(
                target: "boot",
                "  {:08X}: {}", addr + (line * 16) as u64, hex.trim_end()
            );
        }
    }
}

/// Write raw guest DRAM ranges to files at exit.
fn dump_guest_memory_bin(dram: &dyn HostMemory, base: u64, ranges: &[(u64, usize, String)]) {
    for (addr, len, path) in ranges {
        let Some(offset) = addr.checked_sub(base) else {
            warn!(target: "boot", "binary dump range 0x{addr:X} is below DRAM base 0x{base:X}");
            continue;
        };
        let mut buf = vec![0u8; *len];
        if let Err(err) = dram.read_bytes(offset, &mut buf) {
            warn!(target: "boot", "binary dump of 0x{addr:X}+0x{len:X} failed: {err}");
            continue;
        }
        match std::fs::write(path, &buf) {
            Ok(()) => info!(
                target: "boot",
                "binary memory dump 0x{:X}..0x{:X} -> {}", addr, addr + *len as u64, path
            ),
            Err(err) => warn!(target: "boot", "writing binary dump '{path}' failed: {err}"),
        }
    }
}

pub(crate) type UnitArc = Arc<Mutex<Box<dyn Unit>>>;

fn flat_manifest(document: &ManifestDocument) -> Option<Manifest> {
    match document {
        ManifestDocument::Author(manifest) => Some(manifest.clone()),
        ManifestDocument::Expanded(expanded) => {
            if expanded.domains.len() != 1 {
                error!(
                    target: "cli",
                    "--flatten requires a single-domain manifest; '{}' has {} domains; \
                     use --print-expanded or --list-domains",
                    expanded.name,
                    expanded.domains.len()
                );
                return None;
            }
            if expanded
                .root()
                .is_some_and(|root| root.execution != ExecutionBinding::Inherit)
            {
                eprintln!(
                    "rhetsim-cli: warning: --flatten drops the root domain execution binding"
                );
            }
            expanded.root_manifest()
        }
    }
}

fn apply_fidelity_override(document: &mut ManifestDocument, request: FidelityRequest) {
    match document {
        ManifestDocument::Author(manifest) => {
            for unit in &mut manifest.units {
                unit.fidelity = Some(request);
            }
            for template in &mut manifest.templates {
                template.fidelity = Some(request);
            }
        }
        ManifestDocument::Expanded(expanded) => {
            for domain in &mut expanded.domains {
                for unit in &mut domain.units {
                    unit.fidelity = Some(request);
                }
            }
        }
    }
}

fn apply_fidelity_for(document: &mut ManifestDocument, pairs: &[(String, FidelityRequest)]) {
    let request_for = |kind: &str| {
        pairs
            .iter()
            .find(|(pair_kind, _)| pair_kind == kind)
            .map(|(_, request)| *request)
    };
    match document {
        ManifestDocument::Author(manifest) => {
            for unit in &mut manifest.units {
                if let Some(request) = request_for(&unit.kind) {
                    unit.fidelity = Some(request);
                }
            }
            for template in &mut manifest.templates {
                if let Some(request) = request_for(&template.kind) {
                    template.fidelity = Some(request);
                }
            }
        }
        ManifestDocument::Expanded(expanded) => {
            for domain in &mut expanded.domains {
                for unit in &mut domain.units {
                    if let Some(request) = request_for(&unit.kind) {
                        unit.fidelity = Some(request);
                    }
                }
            }
        }
    }
}

fn apply_kind_model_override(
    document: &mut ManifestDocument,
    kind: &str,
    model: &str,
    warnings: &mut Vec<String>,
) {
    let mut apply = |id: &str,
                     unit_kind: &str,
                     config: &mut serde_json::Value,
                     fidelity: &mut Option<FidelityRequest>| {
        if unit_kind != kind {
            return;
        }
        if !config.is_object() {
            *config = serde_json::json!({});
        }
        config["model"] = serde_json::Value::String(model.to_string());
        let profile = config
            .get("timing_profile")
            .and_then(|value| value.as_str());
        let request = match model {
            "functional" => FidelityRequest::Functional,
            _ => match profile {
                Some("accurate") | Some("approximate") => FidelityRequest::Accurate,
                _ => FidelityRequest::Balanced,
            },
        };
        *fidelity = Some(request);
        warnings.push(format!(
            "unit '{}': deprecated --k230-*-model mapped to fidelity '{}'; use --fidelity-for instead",
            id,
            request.name()
        ));
    };
    match document {
        ManifestDocument::Author(manifest) => {
            for unit in &mut manifest.units {
                apply(&unit.id, &unit.kind, &mut unit.config, &mut unit.fidelity);
            }
            for template in &mut manifest.templates {
                apply(
                    &template.id,
                    &template.kind,
                    &mut template.config,
                    &mut template.fidelity,
                );
            }
        }
        ManifestDocument::Expanded(expanded) => {
            for domain in &mut expanded.domains {
                for unit in &mut domain.units {
                    apply(&unit.id, &unit.kind, &mut unit.config, &mut unit.fidelity);
                }
            }
        }
    }
}

fn expand_document(
    document: &ManifestDocument,
) -> Result<rhetsim_manifest::ExpandedManifest, String> {
    let (catalog, _) = catalog_and_registry()?;
    document
        .to_expanded_with_catalog(&catalog)
        .map_err(|error| error.to_string())
}

fn report_checker(checker: Option<&Arc<MemChecker>>) {
    let Some(checker) = checker else {
        return;
    };
    let violations = checker.violations();
    if violations.is_empty() {
        info!(target: "checker", "no access violations");
        return;
    }
    warn!(
        target: "checker",
        "{} access violation(s)",
        violations.len()
    );
    for violation in violations.iter().take(20) {
        warn!(target: "checker", "{violation}");
    }
    if violations.len() > 20 {
        warn!(
            target: "checker",
            "{} more violation(s) suppressed",
            violations.len() - 20
        );
    }
}

fn parse_checker(value: &str) -> Option<CheckerMode> {
    match value {
        "off" => Some(CheckerMode::Off),
        "warn" => Some(CheckerMode::Warn),
        "fail" => Some(CheckerMode::Fail),
        _ => None,
    }
}

fn parse_fidelity(value: &str) -> Option<FidelityRequest> {
    match value {
        "fast" => Some(FidelityRequest::Fast),
        "balanced" => Some(FidelityRequest::Balanced),
        "accurate" => Some(FidelityRequest::Accurate),
        "functional" => Some(FidelityRequest::Functional),
        "analytical" => Some(FidelityRequest::Analytical),
        "loose" => Some(FidelityRequest::Loose),
        "approximate" => Some(FidelityRequest::Approximate),
        "cycle_accurate" => Some(FidelityRequest::CycleAccurate),
        _ => None,
    }
}

/// Parse `kind=level[,kind=level]` into per-kind fidelity overrides.
fn parse_fidelity_for(value: &str) -> Option<Vec<(String, FidelityRequest)>> {
    let mut pairs = Vec::new();
    for entry in value.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (kind, level) = entry.split_once('=')?;
        let kind = kind.trim();
        if kind.is_empty() {
            return None;
        }
        pairs.push((kind.to_string(), parse_fidelity(level.trim())?));
    }
    if pairs.is_empty() {
        None
    } else {
        Some(pairs)
    }
}

pub(crate) fn cfg_riscv_cpu_type(config: &serde_json::Value) -> Result<RiscvCpuType, String> {
    let name = config
        .get("cpu_type")
        .and_then(|v| v.as_str())
        .or_else(|| config.get("isa").and_then(|v| v.as_str()))
        .unwrap_or_else(|| RiscvCpuType::default().name());
    let cpu_type = RiscvCpuType::parse(name)?;
    cpu_type.ensure_implemented()?;
    Ok(cpu_type)
}

/// Build a DesignWare I2C controller with the slaves named in its config.
pub(crate) fn build_i2c(
    id: &str,
    config: &serde_json::Value,
    base: u64,
    isp: Option<&Arc<rhetsim_io_k230_media::K230Isp>>,
) -> rhetsim_io_i2c_dw::DwI2c {
    let mut i2c = rhetsim_io_i2c_dw::DwI2c::new(id, base);
    if let Some(devices) = config.get("devices").and_then(|value| value.as_array()) {
        for device in devices {
            let address = device
                .get("address")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as u8;
            match device
                .get("model")
                .and_then(|value| value.as_str())
                .unwrap_or("")
            {
                "ov5647" => match isp {
                    Some(isp) => {
                        let isp = isp.clone();
                        let hook: rhetsim_io_i2c_dw::StreamHook =
                            Arc::new(move |enabled| isp.sensor_stream(enabled));
                        i2c.attach_device(
                            address,
                            Box::new(rhetsim_io_i2c_dw::ov5647_with_hook(address, hook)),
                        );
                    }
                    None => {
                        i2c.attach_device(address, Box::new(rhetsim_io_i2c_dw::ov5647(address)));
                    }
                },
                "lt9611" => {
                    i2c.attach_device(address, Box::new(rhetsim_io_i2c_dw::lt9611(address)))
                }
                other => warn!(
                    target: "boot",
                    "i2c {}: unknown device model '{}'", id, other
                ),
            }
        }
    }
    i2c
}

pub(crate) fn cfg_u64(config: &serde_json::Value, key: &str, default: u64) -> u64 {
    config.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}

pub(crate) fn cfg_bool(config: &serde_json::Value, key: &str, default: bool) -> bool {
    config.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn model_guarantees_text(guarantees: &rhetsim_component::class::ModelGuarantees) -> String {
    let mut flags = Vec::new();
    if guarantees.io_contract {
        flags.push("io");
    }
    if guarantees.preserves_invariant_metrics {
        flags.push("invariant");
    }
    if guarantees.latency_modeled {
        flags.push("latency");
    }
    if guarantees.deferred_completion {
        flags.push("deferred");
    }
    if guarantees.deterministic {
        flags.push("deterministic");
    }
    flags.join(",")
}

#[allow(dead_code)]
fn cfg_str<'a>(config: &'a serde_json::Value, key: &str, default: &'a str) -> &'a str {
    config.get(key).and_then(|v| v.as_str()).unwrap_or(default)
}

pub(crate) fn cfg_usize(config: &serde_json::Value, key: &str, default: usize) -> usize {
    config
        .get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(default)
}

// ── Raw terminal mode ─────────────────────────────────────────

struct RawTermGuard {
    orig: libc::termios,
}

impl RawTermGuard {
    fn enter() -> Self {
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            libc::tcgetattr(libc::STDIN_FILENO, &mut orig);
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            // Keep output newline translation: cfmakeraw() clears OPOST, which
            // would make every simulator log and guest "\n" continue at the
            // previous column instead of returning to the left margin.
            raw.c_oflag |= libc::OPOST | libc::ONLCR;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            Self { orig }
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.orig);
        }
    }
}

#[cfg(test)]
mod options_tests {
    use super::options_generated;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn usage_lists_sections_and_options() {
        let text = options_generated::usage_text();
        assert!(text.starts_with("Usage:"));
        for needle in [
            "Manifest options:",
            "Quick mode:",
            "--k230-kpu-model <model>",
            "-machine <virt|advanced|k230|visionfive2>",
            "--list-units",
            "--print-expanded",
            "--list-domains",
            "--list-scopes",
            "--child-uart-input-at <domain>:<ms>:<path>",
            "--child-stop-marker <domain>:<marker>",
        ] {
            assert!(text.contains(needle), "usage is missing {needle:?}");
        }
    }

    #[test]
    fn unknown_options_are_rejected() {
        let error = options_generated::validate_args(&args(&["rhetsim-cli", "--bogus"]))
            .expect_err("unknown option accepted");
        assert!(error.contains("--bogus"), "{error}");
        let error =
            options_generated::validate_args(&args(&["rhetsim-cli", "--kernel=Image", "-x"]))
                .expect_err("unknown short option accepted");
        assert!(error.contains("-x"), "{error}");
    }

    #[test]
    fn known_manifest_and_quick_options_are_accepted() {
        for command in [
            &[
                "rhetsim-cli",
                "manifest.toml",
                "--kernel",
                "Image",
                "--initrd",
                "initramfs.cpio",
                "--no-jit",
                "--uart-log",
                "uart.log",
            ][..],
            &[
                "rhetsim-cli",
                "-machine",
                "virt",
                "-cpu",
                "rv64imac",
                "-m",
                "64M",
                "-smp",
                "2",
                "-kernel",
                "Image",
                "-nographic",
                "--time",
                "1000",
            ][..],
            &[
                "rhetsim-cli",
                "--k230-kpu-model",
                "performance",
                "--k230-pipeline-frames",
                "3",
                "--dump-mem-bin",
                "0x14000000:0x1000:/tmp/out.bin",
            ][..],
        ] {
            options_generated::validate_args(&args(command)).expect("known options rejected");
        }
    }

    #[test]
    fn quick_detection_comes_from_the_generated_table() {
        for flag in ["-machine", "--machine", "-m", "--memory", "--max-reboots"] {
            assert!(
                options_generated::is_quick_flag(flag),
                "{flag} should select quick mode"
            );
        }
        for flag in ["--steps", "--k230-kpu-model", "--bogus"] {
            assert!(
                !options_generated::is_quick_flag(flag),
                "{flag} should not select quick mode"
            );
        }
    }

    #[test]
    fn parsed_args_use_first_occurrence_and_aliases() {
        let parsed = super::cli::args::ParsedArgs::parse(&args(&[
            "rhetsim-cli",
            "manifest.toml",
            "--kernel",
            "first",
            "-kernel",
            "second",
            "--no-jit",
        ]))
        .expect("parse");
        assert_eq!(parsed.str("--kernel").as_deref(), Some("first"));
        assert!(parsed.flag("--no-jit"));
        assert_eq!(
            parsed.positionals().first().map(String::as_str),
            Some("manifest.toml")
        );
    }

    #[test]
    fn parsed_args_support_inline_and_repeatable_values() {
        let parsed = super::cli::args::ParsedArgs::parse(&args(&[
            "rhetsim-cli",
            "--manifest-out=a.toml",
            "--manifest-out",
            "b.toml",
            "--virtio-blk",
            "disk.raw",
        ]))
        .expect("parse");
        assert_eq!(parsed.str_all("--manifest-out"), vec!["a.toml", "b.toml"]);
        assert_eq!(parsed.str("--manifest-out").as_deref(), Some("a.toml"));
        assert_eq!(parsed.str_last("--manifest-out").as_deref(), Some("b.toml"));
        assert_eq!(parsed.str_all("--virtio-blk"), vec!["disk.raw"]);
    }

    #[test]
    fn child_input_specs_resolve_domains_and_times() {
        let parsed = super::cli::args::ParsedArgs::parse(&args(&[
            "rhetsim-cli",
            "--child-uart-input-at",
            "dpu0:1500:/tmp/a:b.txt",
            "--child-uart-input-at=dpu1:2500:/tmp/c.txt",
        ]))
        .expect("parse");
        let children = vec![
            rhetsim_component::DomainPath::new("dpu0"),
            rhetsim_component::DomainPath::new("dpu1"),
        ];
        let specs = super::parse_child_uart_inputs(&parsed, 10_000_000, &children)
            .expect("child input specs");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].child, 0);
        assert_eq!(specs[0].at_ticks, 15_000_000);
        assert_eq!(specs[0].path, std::path::PathBuf::from("/tmp/a:b.txt"));
        assert_eq!(specs[1].child, 1);
        assert_eq!(specs[1].at_ticks, 25_000_000);
    }

    #[test]
    fn child_input_specs_reject_bad_specs() {
        let children = vec![rhetsim_component::DomainPath::new("dpu0")];
        for (spec, needle) in [
            ("dpu0:not-a-number:/tmp/x", "invalid child input delay"),
            ("dpu0:/tmp/x", "want DOMAIN:MS:PATH"),
            ("ghost:100:/tmp/x", "not an active child"),
        ] {
            let parsed = super::cli::args::ParsedArgs::parse(&args(&[
                "rhetsim-cli",
                "--child-uart-input-at",
                spec,
            ]))
            .expect("parse");
            let error = super::parse_child_uart_inputs(&parsed, 10_000_000, &children)
                .expect_err("bad child input accepted");
            assert!(error.contains(needle), "{error}");
        }
    }

    #[test]
    fn child_stop_markers_parse_and_validate() {
        let children = vec![rhetsim_component::DomainPath::new("dpu0")];
        let parsed = super::cli::args::ParsedArgs::parse(&args(&[
            "rhetsim-cli",
            "--child-stop-marker",
            "dpu0:CHILD:OK",
        ]))
        .expect("parse");
        let markers = super::parse_child_stop_markers(&parsed, &children).expect("markers");
        assert_eq!(markers, vec![(0, b"CHILD:OK".to_vec())]);
        for (spec, needle) in [
            ("dpu0:", "empty marker"),
            ("dpu0", "want DOMAIN:MARKER"),
            ("ghost:MARK", "not an active child"),
        ] {
            let parsed = super::cli::args::ParsedArgs::parse(&args(&[
                "rhetsim-cli",
                "--child-stop-marker",
                spec,
            ]))
            .expect("parse");
            let error = super::parse_child_stop_markers(&parsed, &children)
                .expect_err("bad stop marker accepted");
            assert!(error.contains(needle), "{error}");
        }
    }

    #[test]
    fn marker_matching_requires_a_complete_line() {
        assert!(!super::tail_has_marker_line(
            b"~ # echo CHILD_OK\r\n",
            b"CHILD_OK"
        ));
        assert!(super::tail_has_marker_line(
            b"boot\r\nCHILD_OK\r\n",
            b"CHILD_OK"
        ));
        assert!(super::tail_has_marker_line(b"CHILD_OK", b"CHILD_OK"));
        assert!(!super::tail_has_marker_line(b"CHILD_O", b"CHILD_OK"));
    }

    #[test]
    fn parsed_args_parse_numbers_and_addresses() {
        let parsed = super::cli::args::ParsedArgs::parse(&args(&[
            "rhetsim-cli",
            "--steps=5",
            "--big-core-addr",
            "0x200000",
            "--kernel-addr",
            "4096",
        ]))
        .expect("parse");
        assert_eq!(parsed.num("--steps", 1), 5);
        assert_eq!(parsed.num("--time", 10), 10);
        assert_eq!(parsed.addr("--big-core-addr", 0), 0x20_0000);
        assert_eq!(parsed.addr_checked("--kernel-addr", 0), 4096);
        assert_eq!(parsed.addr_checked("--dtb-addr", 7), 7);
    }

    #[test]
    fn parsed_args_reject_unknown_missing_and_flag_values() {
        let error = super::cli::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--bogus"]))
            .expect_err("unknown option accepted");
        assert!(error.contains("--bogus"), "{error}");
        let error = super::cli::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--kernel"]))
            .expect_err("missing value accepted");
        assert!(error.contains("--kernel"), "{error}");
        let error = super::cli::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--no-jit=true"]))
            .expect_err("flag value accepted");
        assert!(error.contains("--no-jit"), "{error}");
    }
}

#[cfg(test)]
mod boot_plan_tests {
    use super::*;
    use rhetsim_manifest::ExpandedManifest;

    const ROOT_UNITS: &str = r#"
[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"

[[domains.units]]
id = "rv-core0"
kind = "rhetsim-cpu-riscv"

[[domains.buses]]
kind = "mem"
id = "sys-bus"
initiators = []
targets = []
"#;

    fn manifest_of(child: &str) -> ExpandedManifest {
        let text = format!(
            r#"
schema_version = 2
name = "plan"

[[domains]]
id = "root"
{ROOT_UNITS}
{child}
"#
        );
        let loaded = rhetsim_manifest::load_document_from_str(&text).expect("parse manifest");
        let ManifestDocument::Expanded(expanded) = loaded.document else {
            panic!("expected expanded manifest");
        };
        expanded
    }

    fn plan_error(expanded: &ExpandedManifest) -> String {
        match boot_plan(expanded, Path::new("")) {
            Ok(_) => panic!("boot plan unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    #[test]
    fn single_domain_root_plan_has_no_children() {
        let expanded = manifest_of("");
        let plan = boot_plan(&expanded, Path::new("")).expect("single-domain plan");
        assert!(plan.root.path().is_root());
        assert!(plan.child_views.is_empty());
        assert!(plan.children.domains.is_empty());
    }

    #[test]
    fn passive_child_is_realized() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
"#,
        );
        let plan = boot_plan(&expanded, Path::new("")).expect("passive child plan");
        assert_eq!(plan.child_views.len(), 1);
        assert_eq!(plan.children.domains.len(), 1);
        assert_eq!(plan.children.domains[0].path.as_str(), "dpu0");
    }

    const EM1_DOMAINS: &str = r#"
[[domains]]
id = "little"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "fw_jump.bin"
firmware_addr = 0x80000000
kernel = "Image"
kernel_addr = 0x80200000
initrd = "initramfs.cpio"
dtb = "k230.dtb"

[[domains]]
id = "big"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "big-core-fw_payload.bin"
firmware_addr = 0x200000

[[boundaries]]
id = "ipcm0"
kind = "channel"
declarative = true

[[boundaries.sides]]
domain = "little"

[[boundaries.sides]]
domain = "big"

[[power_grants]]
boundary = "ipcm0"
side = "a"
target = "big"
actions = ["off", "on"]
"#;

    #[test]
    fn em1_fold_boots_root_from_little_and_keeps_passive_domains() {
        let text = format!(
            r#"
schema_version = 2
name = "em1"

[[domains]]
id = "root"
{ROOT_UNITS}
{EM1_DOMAINS}
"#
        );
        let loaded = rhetsim_manifest::load_document_from_str(&text).expect("parse manifest");
        let manifest_dir = Path::new("/instances/k230/bin");
        let (document, binding) =
            composition::adapters::em1::fold(manifest_dir, &loaded.document).expect("fold EM-1");
        let binding = binding.expect("EM-1 binding");
        assert_eq!(binding.little, "little");
        assert_eq!(binding.big, "big");
        assert_eq!(binding.boundary_id, "ipcm0");
        assert_eq!(binding.big_addr, 0x200000);
        assert_eq!(
            binding.big_firmware,
            manifest_dir.join("big-core-fw_payload.bin")
        );

        let ManifestDocument::Expanded(expanded) = document else {
            panic!("expected expanded manifest");
        };
        let plan = boot_plan(&expanded, manifest_dir).expect("EM-1 boot plan");
        let root_boot = plan.root.boot().expect("root boot from little");
        assert_eq!(root_boot.firmware.as_deref(), Some("fw_jump.bin"));
        assert_eq!(root_boot.kernel.as_deref(), Some("Image"));
        assert_eq!(root_boot.dtb.as_deref(), Some("k230.dtb"));
        assert!(plan.children.boot_domains.is_empty());
        assert_eq!(plan.child_views.len(), 2);
        assert!(plan.child_views.iter().all(|child| child.boot().is_none()));
        assert!(plan.children.root_views.is_empty());
        assert_eq!(plan.children.boundaries.len(), 1);
        let caps = plan.children.boundaries[0].capabilities();
        assert!(caps.contains(rhetsim_component::BoundaryCapabilities::SYNC));
        assert!(caps.contains(rhetsim_component::BoundaryCapabilities::POWER_CONTROL));
        assert!(!caps.contains(rhetsim_component::BoundaryCapabilities::ADDRESS_WINDOW));
        assert_eq!(plan.children.power.grants().len(), 1);
        let root_assets = plan
            .boot_assets
            .domain(&rhetsim_component::DomainPath::root())
            .expect("root assets");
        assert!(root_assets.runnable);
        let little_assets = plan
            .boot_assets
            .domain(&rhetsim_component::DomainPath::new("little"))
            .expect("little plan");
        assert_eq!(
            little_assets.role,
            rhetsim_manifest::BootDomainRole::PassiveChild
        );
        assert!(little_assets.assets.is_empty());
    }

    #[test]
    fn boundary_boot_retains_root_views_and_power() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"
always_on = true

[[domains.units]]
id = "plic1"
kind = "rhetsim-intc-plic"

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = []
targets = []

[[boundaries]]
id = "mbox0"
kind = "channel"

[[boundaries.sides]]
domain = "root"
window_base = 0x10000000
irq = 1
irq_sink = "plic0"

[[boundaries.sides]]
domain = "dpu0"
window_base = 0x0
irq = 2
irq_sink = "plic1"

[[power_grants]]
boundary = "mbox0"
side = "a"
target = "dpu0"
actions = ["on", "reset"]
"#,
        );
        let mut plan = boot_plan(&expanded, Path::new("")).expect("boundary boot plan");
        assert_eq!(plan.children.root_views.len(), 1);
        assert_eq!(plan.children.boundaries.len(), 1);
        assert_eq!(plan.children.power.grants().len(), 1);
        assert!(plan
            .children
            .power
            .is_always_on(&rhetsim_component::DomainPath::new("dpu0")));
        assert_eq!(plan.children.root_views[0].boundary_id, "mbox0");
        assert_eq!(plan.children.root_views[0].side, BoundarySideId::A);
        assert_eq!(plan.children.root_views[0].window_base, 0x1000_0000);
        assert_eq!(plan.children.root_views[0].irq, Some(1));
        assert_eq!(plan.children.boundaries[0].state(), BoundaryState::Created);

        let views = prepare_boundary_views(std::mem::take(&mut plan.children.root_views));
        let plic = Arc::new(rhetsim_intc_plic::Plic::new("plic0", 64, 2, 0x0C00_0000));
        let mut bus = MemBus::new("sys-bus");
        install_root_boundary_views(
            &views,
            &mut bus,
            Arc::clone(&plic),
            "plic0",
            0x8000_0000,
            0x1000_0000,
        )
        .expect("install root boundary views");
        assert_eq!(
            bus.read(0x1000_0000 + 0x2C, MemAccessSize::U32, 0)
                .expect("read channel id"),
            0x4348_4E4C
        );
        bus.write(0x1000_0000, MemAccessSize::U32, 0x1234_5678, 0)
            .expect("write boundary data");
        assert_eq!(
            bus.read(0x1000_0000, MemAccessSize::U32, 0)
                .expect("read boundary data"),
            0x1234_5678
        );
    }

    #[test]
    fn empty_passive_child_is_realized() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"
"#,
        );
        let plan = boot_plan(&expanded, Path::new("")).expect("empty passive child");
        assert_eq!(plan.children.domains.len(), 1);
        assert!(plan.children.domains[0].units.all_ids().is_empty());
    }

    #[test]
    fn active_child_without_boot_is_rejected() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "host_driven" }
"#,
        );
        let error = plan_error(&expanded);
        assert!(
            error.contains("child domain 'dpu0'") && error.contains("no [domains.boot] firmware"),
            "{error}"
        );
    }

    #[test]
    fn active_child_with_boot_assets_is_reserved() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "dpu.bin"
firmware_addr = 0x90000000

[[domains.units]]
id = "dram0"
kind = "rhetsim-mem-dram"
[domains.units.config]
base = 0x90000000
size_mb = 1

[[domains.units]]
id = "clint0"
kind = "rhetsim-intc-clint"
[domains.units.config]
base = 0x94000000
num_harts = 1

[[domains.units]]
id = "plic0"
kind = "rhetsim-intc-plic"
[domains.units.config]
base = 0x95000000
num_sources = 8
num_contexts = 2

[[domains.units]]
id = "uart0"
kind = "rhetsim-io-uart"
[domains.units.config]
base = 0x96000000

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
[domains.units.config]
mem_base = 0x90000000

[[domains.buses]]
kind = "mem"
id = "dpu-bus"
initiators = ["cpu0"]
targets = [
  { unit = "dram0", base = 0x90000000, size = 1048576 },
  { unit = "clint0", base = 0x94000000, size = 65536 },
  { unit = "plic0", base = 0x95000000, size = 4194304 },
  { unit = "uart0", base = 0x96000000, size = 4096 },
]

[[domains.buses]]
kind = "irq"
id = "dpu-irq"
connections = [{ from = "uart0", to = "plic0", irq = 1 }]
"#,
        );
        let plan = boot_plan(&expanded, Path::new("")).expect("active child plan");
        assert!(plan.children.domains.is_empty());
        assert_eq!(plan.children.boot_domains.len(), 1);
        let child = &plan.children.boot_domains[0];
        assert_eq!(child.path.as_str(), "dpu0");
        assert!(child.execution.scope.is_some());

        let child_plan = plan
            .boot_assets
            .domain(&rhetsim_component::DomainPath::new("dpu0"))
            .expect("child boot plan");
        assert!(child_plan.runnable, "{:?}", child_plan.reason);
        assert_eq!(
            child_plan
                .asset(rhetsim_manifest::BootAssetKind::Firmware)
                .and_then(|asset| asset.addr),
            Some(0x9000_0000)
        );
    }

    #[test]
    fn passive_child_with_executable_unit_is_rejected() {
        let expanded = manifest_of(
            r#"
[[domains]]
id = "dpu0"
parent = "root"
execution = "passive"

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"
"#,
        );
        let error = plan_error(&expanded);
        assert!(
            error.contains("is Passive but contains executable unit"),
            "{error}"
        );
    }

    #[test]
    fn child_scope_starts_then_restarts_across_reboots() {
        let mut scope = rhetsim_component::ExecutionScope::new(
            3,
            rhetsim_component::ExecutionScopeKind::Deterministic,
            rhetsim_component::ScopeOrigin::Domain(rhetsim_component::DomainPath::new("dpu0")),
        );
        assert!(!child_scope_runs(std::slice::from_ref(&scope), 3));
        boot::power::prepare_child_scope(
            &mut scope,
            rhetsim_component::DomainPowerState::On,
            false,
        )
        .expect("first start");
        assert!(child_scope_runs(std::slice::from_ref(&scope), 3));

        boot::power::prepare_child_scope(&mut scope, rhetsim_component::DomainPowerState::On, true)
            .expect("restart from running");
        assert!(child_scope_runs(std::slice::from_ref(&scope), 3));

        scope.stop().expect("stop");
        boot::power::prepare_child_scope(&mut scope, rhetsim_component::DomainPowerState::On, true)
            .expect("restart from stopped");
        assert!(child_scope_runs(std::slice::from_ref(&scope), 3));
    }

    #[test]
    fn root_preflight_runs_before_child_policy() {
        let text = r#"
schema_version = 2
name = "plan"

[[domains]]
id = "root"

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "host_driven" }
"#;
        let loaded = rhetsim_manifest::load_document_from_str(text).expect("parse manifest");
        let ManifestDocument::Expanded(expanded) = loaded.document else {
            panic!("expected expanded manifest");
        };
        let error = plan_error(&expanded);
        assert!(
            error.contains("boot requires a rhetsim-mem-dram unit"),
            "{error}"
        );
    }
}

#[cfg(test)]
mod built_platform_tests {
    use super::*;

    #[test]
    fn groups_executable_units_by_scope() {
        let text = r#"
schema_version = 2
name = "two-scope"

[[domains]]
id = "root"

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-mock"

[[domains]]
id = "dpu0"
parent = "root"
execution = { local = "deterministic" }

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-mock"
"#;
        let loaded = rhetsim_manifest::load_document_from_str(text).expect("parse manifest");
        let built = build_platform(&loaded.document, Path::new(""), CheckerMode::Off, None)
            .expect("build platform");

        assert_eq!(built.scopes.len(), 2);
        assert_eq!(built.scopes[0].id, 0);
        assert_eq!(built.scopes[0].exec_units, 1);
        assert_eq!(built.scopes[1].id, 1);
        assert_eq!(built.scopes[1].exec_units, 1);
        assert_eq!(built.platform.scopes().len(), 2);
        assert_eq!(built.exec_units.len(), 2);
    }
}

#[cfg(test)]
mod dtb_tests {
    use super::*;

    fn base_dtb() -> Vec<u8> {
        let mut plic = Node::new("plic@c000000");
        plic.set_property(Property::strings("compatible", &["riscv,plic0"]));
        plic.set_property(Property::cells("phandle", &[7]));
        let mut soc = Node::new("soc");
        soc.add_child(plic);
        let mut root = Node::new("");
        root.add_child(soc);
        Fdt { root }.to_bytes().expect("build base DTB")
    }

    #[test]
    fn boundary_boot_dtb_node_is_generated() {
        let base = Fdt::parse(&base_dtb()).expect("parse base");
        assert!(plic_phandle(&base.root).is_some());
        let specs = [BoundaryDtSpec {
            base: 0x3000_0000,
            size: 0x1000,
            irq: Some(5),
            boundary_id: "mbox0",
            side: "a",
        }];
        let patched = patch_boot_dtb(&base_dtb(), None, None, None, &[], &specs, None, None)
            .expect("patch DTB");
        let fdt = Fdt::parse(&patched).expect("parse patched DTB");
        let node = fdt.find("/soc/channel@30000000").expect("channel node");
        assert_eq!(
            node.property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["rhetsim,boundary-channel"])
        );
        assert_eq!(node.cells("reg"), Some(vec![0, 0x3000_0000, 0, 0x1000]));
        assert_eq!(node.cells("interrupt-parent"), Some(vec![7]));
        assert_eq!(node.cells("interrupts"), Some(vec![5]));
        assert_eq!(node.string("rhetsim,boundary-id"), Some("mbox0"));
        assert_eq!(node.string("rhetsim,side"), Some("a"));
        assert_eq!(node.string("status"), Some("okay"));
    }

    #[test]
    fn boundary_dtb_without_irq_omits_interrupts() {
        let specs = [BoundaryDtSpec {
            base: 0x3000_1000,
            size: 0x1000,
            irq: None,
            boundary_id: "mbox1",
            side: "b",
        }];
        let patched = patch_boot_dtb(&base_dtb(), None, None, None, &[], &specs, None, None)
            .expect("patch DTB");
        let fdt = Fdt::parse(&patched).expect("parse patched DTB");
        let node = fdt.find("/soc/channel@30001000").expect("channel node");
        assert_eq!(
            node.property("compatible")
                .and_then(|property| property.as_strings()),
            Some(vec!["rhetsim,boundary-channel"])
        );
        assert!(node.property("interrupt-parent").is_none());
        assert!(node.property("interrupts").is_none());
        assert_eq!(node.string("rhetsim,side"), Some("b"));
    }
}
