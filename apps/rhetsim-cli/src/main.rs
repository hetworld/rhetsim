//! rhetsim-cli — load manifest, instantiate platform, run simulation

mod args;
mod boot;
mod composition;
mod logging;
mod mttcg;
mod options_generated {
    include!(concat!(env!("OUT_DIR"), "/options_generated.rs"));
}
mod quick;
mod report;
#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
mod x86_manifest;

use args::ParsedArgs;
use rhetsim_bus_pci::PciHost;
use rhetsim_component::{Clock, ExecutionBinding, ExecutionScopeKind, ScopeId};
use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::backend::timing::{FidelityLevel, TimingKind};
use rhetsim_core::bus::irq_bus::IrqRouter;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::bus::sync_bus::SyncBus;
use rhetsim_core::bus::timing_coordinator::{SharedTimingModel, TimingCoordinator};
use rhetsim_core::checker::{Checker, CheckerMode, MemChecker};
use rhetsim_core::diag::{trace as trace_cat, TraceCategory};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::host::{ConsoleIo, HostMemory};
use rhetsim_core::irq::{IrqLine, IrqSink, MsiDesc, MsiSender};
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemAttrs, MemTarget};
use rhetsim_core::mem_handle::UnitMemTarget;
use rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use rhetsim_cpu_riscv::{csr, RiscvCpuType, RiscvIrqLine};
use rhetsim_fdt::{ChosenPatch, Fdt, Node, Property};
use rhetsim_intc_clint::{Clint, ClintLine};
use rhetsim_intc_plic::PlicContextLine;
use rhetsim_manifest::manifest::Manifest;
use rhetsim_manifest::{
    BootBoundaryView, Boundary, BoundarySideId, BoundaryState, ChildDomains, ComponentDesc,
    ComponentRegistry, DomainView, ExpandedManifest, ExpandedUnit, FidelityRequest,
    ManifestDocument, Realizer, UnitBuildCtx,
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
/// Linux prints this once it execs the init process; the media-chain stop
/// keeps the little core running at least this far so the batch boot counts
/// as a success and the media smoke test sees a real kernel boot.
const K230_MEDIA_INIT_MARKER: &[u8] = b"as init process";
/// The AI harness prints this once after all requested inferences complete.
const K230_AI_DONE_MARKER: &[u8] = b"AI_DONE";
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let diag = match logging::init(&args) {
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
        ManifestDocument::Author(manifest) => {
            crate::x86_manifest::manifest_has_bzimage(&manifest.units, manifest_dir)
        }
        ManifestDocument::Expanded(expanded) => expanded.root_manifest().is_some_and(|manifest| {
            crate::x86_manifest::manifest_has_bzimage(&manifest.units, manifest_dir)
        }),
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
        let mut built = match build_platform(&document, manifest_dir, checker_mode) {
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
        trace_sink: None,
    };
    let built = factory(&ctx).map_err(|error| error.to_string())?;
    let host = built
        .host
        .ok_or_else(|| "DRAM class did not provide HostMemory".to_string())?;
    Ok((built.target, host))
}

/// Root plus the passive child domains a boot will realize but not execute.
pub(crate) struct BootPlan<'a> {
    pub(crate) root: DomainView<'a>,
    pub(crate) child_views: Vec<DomainView<'a>>,
    pub(crate) children: ChildDomains,
    pub(crate) boot_assets: rhetsim_manifest::BootAssetPlan,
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
pub(crate) fn boot_plan<'a>(
    expanded: &'a ExpandedManifest,
    manifest_dir: &Path,
) -> Result<BootPlan<'a>, String> {
    if expanded.domains.is_empty() {
        return Err("expanded manifest has no domains".to_string());
    }

    let plans = expanded
        .domain_plan()
        .map_err(|error| format!("invalid domain tree: {error}"))?;
    let root =
        DomainView::root(expanded).map_err(|error| format!("invalid domain tree: {error}"))?;
    if !expanded.boundaries.is_empty() {
        let mem_buses = root
            .buses()
            .iter()
            .filter(|bus| matches!(bus, rhetsim_manifest::BusDesc::Mem { .. }))
            .count();
        if mem_buses != 1 {
            return Err(
                "boundaries on the boot path require exactly one root memory bus".to_string(),
            );
        }
    }

    for kind in [
        "rhetsim-mem-dram",
        "rhetsim-intc-clint",
        "rhetsim-intc-plic",
    ] {
        if root.first_of_kind(kind).is_none() {
            return Err(format!("boot requires a {kind} unit"));
        }
    }
    if root.units_of_kind("rhetsim-cpu-riscv").next().is_none() {
        return Err("boot requires at least one rhetsim-cpu-riscv unit".to_string());
    }

    let boot_assets = rhetsim_manifest::plan_boot_assets(expanded, manifest_dir)
        .map_err(|error| format!("invalid boot assets: {error}"))?;

    let child_plans: Vec<&rhetsim_manifest::DomainPlan<'_>> =
        plans.iter().filter(|plan| !plan.path.is_root()).collect();
    let mut booted = Vec::new();
    for plan in &child_plans {
        if plan.execution == ExecutionBinding::Passive {
            continue;
        }
        let child = boot_assets.domain(&plan.path).ok_or_else(|| {
            format!(
                "child domain '{}' is missing from the boot asset plan",
                plan.path.as_str()
            )
        })?;
        if !child.runnable {
            return Err(format!(
                "child domain '{}': {}",
                plan.path.as_str(),
                child.reason.as_deref().unwrap_or("not bootable")
            ));
        }
        booted.push(plan.path.clone());
    }

    let mut child_views = Vec::with_capacity(child_plans.len());
    for plan in &child_plans {
        child_views.push(
            DomainView::at(expanded, &plan.path)
                .map_err(|error| format!("invalid domain tree: {error}"))?,
        );
    }

    let mut children = if child_views.is_empty() {
        ChildDomains::default()
    } else {
        let (catalog, registry) = catalog_and_registry()?;
        let realizer = Realizer::with_catalog_and_registry(Arc::new(catalog), registry)
            .with_clock(Clock::manual());
        realizer
            .realize_child_domains_for_boot(expanded, manifest_dir, &booted)
            .map_err(|error| error.to_string())?
    };

    for path in &booted {
        let child = children
            .boot_domains
            .iter()
            .find(|child| &child.path == path)
            .ok_or_else(|| {
                format!(
                    "child domain '{}': boot runtime was not reserved",
                    path.as_str()
                )
            })?;
        let scope_id = child.execution.scope.ok_or_else(|| {
            format!(
                "active child domain '{}' must own a dedicated execution scope; \
                 use execution = {{ local = \"deterministic\" }}",
                path.as_str()
            )
        })?;
        let scope = children.scope(scope_id).ok_or_else(|| {
            format!(
                "child domain '{}': execution scope {scope_id} is missing",
                path.as_str()
            )
        })?;
        if scope.domains().len() != 1 || &scope.domains()[0] != path {
            return Err(format!(
                "active child domain '{}' must own a dedicated execution scope; \
                 use execution = {{ local = \"deterministic\" }}",
                path.as_str()
            ));
        }
    }

    children
        .warnings
        .extend(boot_assets.warnings.iter().cloned());

    Ok(BootPlan {
        root,
        child_views,
        children,
        boot_assets,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn boot_riscv_linux(
    plan: &mut BootPlan<'_>,
    manifest_dir: &Path,
    parsed: &ParsedArgs,
    max_steps: u64,
    interactive: bool,
    diag: &logging::Options,
    timeline_output: Option<&report::timeline::TimelineOutput>,
    em1: Option<&composition::adapters::em1::Em1Binding>,
) {
    let root_views = prepare_boundary_views(std::mem::take(&mut plan.children.root_views));
    let mut boundaries = std::mem::take(&mut plan.children.boundaries);
    let mut power = std::mem::take(&mut plan.children.power);
    let mut child_scopes = std::mem::take(&mut plan.children.scopes);
    let mut boot_domains = std::mem::take(&mut plan.children.boot_domains);

    let view = &plan.root;
    info!(
        target: "boot",
        "boot asset plan: {} domain(s)",
        plan.boot_assets.domains.len()
    );
    if !boundaries.is_empty() {
        info!(
            target: "boot",
            "boundaries: {} ({} root side views)",
            boundaries.len(),
            root_views.len()
        );
        for boundary in &boundaries {
            info!(
                target: "boot",
                "  {} kind={} state={} sides={}",
                boundary.id(),
                boundary.kind().name(),
                boundary.state().name(),
                boundary.sides().len()
            );
        }
    }
    let mut always_on = usize::from(power.is_always_on(&rhetsim_component::DomainPath::root()));
    for child in &plan.child_views {
        always_on += usize::from(power.is_always_on(child.path()));
    }
    info!(
        target: "boot",
        "Power: {} grants, {} always_on",
        power.grants().len(),
        always_on
    );
    let passive_children: Vec<_> = plan
        .child_views
        .iter()
        .filter(|child| {
            !boot_domains
                .iter()
                .any(|booted| &booted.path == child.path())
        })
        .collect();
    if !passive_children.is_empty() {
        info!(
            target: "boot",
            "passive child domains: {} (realized, not executed)",
            passive_children.len()
        );
        for child in passive_children {
            info!(
                target: "boot",
                "  {}  units={}  boot=passive",
                child.path().as_str(),
                child.units().len()
            );
        }
    }
    if !boot_domains.is_empty() {
        info!(
            target: "boot",
            "active child domains: {} (executed in dedicated scopes)",
            boot_domains.len()
        );
        for child in &boot_domains {
            info!(
                target: "boot",
                "  {}  scope={}",
                child.path.as_str(),
                child.execution.scope.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string())
            );
        }
    }
    for warning in &plan.children.warnings {
        warn!(target: "boot", "child domain warning: {warning}");
    }

    let boot = view.boot().cloned().unwrap_or_default();
    let mem_dumps = parse_mem_dumps(parsed);
    let mem_bin_dumps = parse_mem_bin_dumps(parsed);
    let mttcg = match mttcg::MttcgConfig::from_args(parsed) {
        Ok(config) => config,
        Err(err) => {
            error!(target: "boot", "{err}");
            std::process::exit(2);
        }
    };

    let fw_path = resolve_path(parsed, "--firmware", boot.firmware.as_deref(), manifest_dir);
    let kernel_path = resolve_path(parsed, "--kernel", boot.kernel.as_deref(), manifest_dir);
    let initrd_path = resolve_opt_path(parsed, "--initrd", boot.initrd.as_deref(), manifest_dir);
    let dtb_path = resolve_path(parsed, "--dtb", boot.dtb.as_deref(), manifest_dir);

    let fw_data = read_required(&fw_path, "firmware");
    let kernel_data = read_required(&kernel_path, "kernel");
    let mut dtb_data = read_required(&dtb_path, "DTB");
    // Scripted console timing and timed memory dumps are specified in guest
    // milliseconds; the guest converts mtime to time with the DTB timebase.
    let timebase_hz = Fdt::parse(&dtb_data)
        .ok()
        .and_then(|fdt| {
            fdt.find("/cpus")
                .and_then(|cpus| cpus.cells("timebase-frequency"))
                .and_then(|cells| cells.first().copied())
        })
        .filter(|hz| *hz != 0)
        .map(u64::from)
        .unwrap_or(TIMEBASE_HZ);
    let initrd_data = initrd_path.as_deref().map(|p| read_required(p, "initrd"));

    // F1.9.2: active child domains boot bare-metal firmware alongside the
    // root Linux boot. Assets are read once, before the reboot loop.
    let child_uart_log_dir = parsed.str("--child-uart-log").map(std::path::PathBuf::from);
    if let Some(dir) = &child_uart_log_dir {
        if let Err(error) = std::fs::create_dir_all(dir) {
            error!(
                target: "boot",
                "cannot create --child-uart-log dir '{}': {error}",
                dir.display()
            );
            std::process::exit(1);
        }
    }
    let mut active_children = Vec::with_capacity(boot_domains.len());
    let mut child_logs: Vec<Option<std::fs::File>> = Vec::with_capacity(boot_domains.len());
    for domain in &mut boot_domains {
        let child_view = match plan
            .child_views
            .iter()
            .find(|child| child.path() == &domain.path)
        {
            Some(child) => child.clone(),
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no domain view",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let boot = match child_view.boot() {
            Some(boot) => boot.clone(),
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no boot description",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let Some(boot_plan) = plan.boot_assets.domain(&domain.path) else {
            error!(
                target: "boot",
                "active child '{}' is missing from the boot asset plan",
                domain.path.as_str()
            );
            std::process::exit(1);
        };
        let assets = match boot::child::resolve_child_boot_assets(&child_view, boot_plan) {
            Ok(assets) => assets,
            Err(error) => {
                error!(
                    target: "boot",
                    "active child '{}': {error}",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let scope = match domain.execution.scope {
            Some(scope) => scope,
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no execution scope",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let views = prepare_boundary_views(std::mem::take(&mut domain.boundary_views));
        if let Some(dir) = &child_uart_log_dir {
            let name = domain.path.as_str().replace('.', "_");
            let path = dir.join(format!("{name}.log"));
            match std::fs::File::create(&path) {
                Ok(file) => {
                    child_logs.push(Some(file));
                    info!(
                        target: "boot",
                        "child {} UART log: {}",
                        domain.path.as_str(),
                        path.display()
                    );
                }
                Err(error) => {
                    error!(
                        target: "boot",
                        "cannot create child UART log '{}': {error}",
                        path.display()
                    );
                    std::process::exit(1);
                }
            }
        } else {
            child_logs.push(None);
        }
        active_children.push(ActiveChildSpec {
            path: domain.path.clone(),
            view: child_view,
            boot,
            scope,
            assets,
            views,
        });
    }
    let memory_size = memory_override_size(parsed);
    // Quick mode materializes `--virtio-blk` into manifest units; prefer the
    // manifest so a quick-mode boot does not attach every disk twice.
    let mut devices = manifest_virtio_blk_specs(view, manifest_dir);
    if devices.is_empty() {
        devices = cli_virtio_blk_specs(parsed, manifest_dir);
    }
    let net_backend = parsed.str("--net-backend");
    let net_kind = if parsed.flag("--virtio-net") {
        let spec = net_backend.as_deref().unwrap_or("user");
        match NetBackendKind::parse(spec) {
            Some(kind) => Some(kind),
            None => {
                error!(
                    target: "boot",
                    "unknown --net-backend '{spec}' (expected null, loopback, user/slirp, \
                     socket-connect:HOST:PORT, socket-listen:HOST:PORT or tap[:NAME])"
                );
                std::process::exit(2);
            }
        }
    } else {
        if net_backend.is_some() {
            error!(target: "boot", "--net-backend requires --virtio-net");
            std::process::exit(2);
        }
        None
    };
    let pci_net_kind = if parsed.flag("--pci-virtio-net") {
        let spec = parsed
            .str("--pci-net-backend")
            .or_else(|| net_backend.clone())
            .unwrap_or_else(|| "user".to_string());
        match NetBackendKind::parse(&spec) {
            Some(kind) => Some(kind),
            None => {
                error!(
                    target: "boot",
                    "unknown --pci-net-backend '{spec}' (expected null, loopback, user/slirp, \
                     socket-connect:HOST:PORT, socket-listen:HOST:PORT or tap[:NAME])"
                );
                std::process::exit(2);
            }
        }
    } else {
        if parsed.str("--pci-net-backend").is_some() {
            error!(target: "boot", "--pci-net-backend requires --pci-virtio-net");
            std::process::exit(2);
        }
        None
    };
    // Block disks first, then the NIC; each function gets its own root port.
    let mut pci_devices: Vec<PciDeviceSpec> = Vec::new();
    for disk in parsed.str_all("--pci-virtio-blk") {
        pci_devices.push(PciDeviceSpec::Blk {
            disk: resolve_disk(&disk, manifest_dir),
        });
    }
    if let Some(kind) = pci_net_kind.clone() {
        pci_devices.push(PciDeviceSpec::Net { kind });
    }
    let pci_spec = if pci_devices.is_empty() {
        None
    } else {
        Some(PciDtSpec::qemu_virt(pci_devices.len() as u32))
    };
    // Place the NIC after the block devices in the virtio-mmio window.
    let mut net_base = VIRTIO_MMIO_FIRST_BASE;
    let mut net_irq = VIRTIO_MMIO_FIRST_IRQ;
    for device in &devices {
        net_base = net_base.max(device.base + device.size);
        net_irq = net_irq.max(device.irq + 1);
    }
    let bootargs = parsed
        .str("--append")
        .or_else(|| parsed.str("-append"))
        .or_else(|| boot.append.clone());

    let dram_desc = view
        .first_of_kind("rhetsim-mem-dram")
        .expect("boot_view guarantees a DRAM unit");
    let clint_desc = view
        .first_of_kind("rhetsim-intc-clint")
        .expect("boot_view guarantees a CLINT unit");
    let plic_desc = view
        .first_of_kind("rhetsim-intc-plic")
        .expect("boot_view guarantees a PLIC unit");
    let npu_desc = view.first_of_kind("rhetsim-accel-npu");
    let cpu_descs: Vec<&ExpandedUnit> = view.units_of_kind("rhetsim-cpu-riscv").collect();
    if cpu_descs.is_empty() {
        error!(target: "boot", "boot requires at least one rhetsim-cpu-riscv unit");
        std::process::exit(1);
    }
    let num_harts = cpu_descs.len();
    // Optional big-core firmware: the extra harts boot their own image (K230:
    // big-core OpenSBI with an RT-Smart payload) instead of the little-core
    // OpenSBI payload. The big-core image uses its embedded FW_FDT. An EM-1
    // manifest supplies the image through its `big` domain boot description;
    // an explicit --big-core-firmware still wins. Resolve it before the DTB
    // hart check so the manifest-supplied image is accounted for.
    if let Some(binding) = em1 {
        info!(
            target: "boot",
            "EM-1 adapter: little={} big={} boundary={} big-core-firmware={} @ 0x{:08X}",
            binding.little,
            binding.big,
            binding.boundary_id,
            binding.big_firmware.display(),
            binding.big_addr
        );
    }
    let big_core_fw_path = parsed
        .str("--big-core-firmware")
        .or_else(|| em1.map(|binding| binding.big_firmware.display().to_string()));
    let dtb_harts = match rhetsim_manifest::dtb::count_cpu_nodes_bytes(&dtb_data) {
        Ok(count) => Some(count),
        Err(err) => {
            warn!(target: "boot", "could not count CPUs in the DTB: {err}");
            None
        }
    };
    if let Some(dtb_harts) = dtb_harts {
        if dtb_harts < num_harts {
            // A big-core firmware boots its own hart(s) with an embedded FDT;
            // the little-core DTB then describes only the Linux CPUs.
            if big_core_fw_path.is_some() {
                info!(
                    target: "boot",
                    "DTB describes {dtb_harts} CPUs; the other {} hart(s) run the big-core firmware",
                    num_harts - dtb_harts
                );
            } else {
                error!(
                    target: "boot",
                    "DTB describes {dtb_harts} CPUs but the manifest has {num_harts} harts; \
                     regenerate the DTB with `rhetsim-cli -machine ... -smp {num_harts} --dtb-out <file>` \
                     or fix the manifest"
                );
                std::process::exit(1);
            }
        }
        if dtb_harts > num_harts {
            warn!(
                target: "boot",
                "DTB describes {dtb_harts} CPUs but the manifest has only {num_harts} harts; \
                 the guest may try to start missing harts"
            );
        }
    }

    let dram_size = memory_size.map(|size| size as usize).unwrap_or_else(|| {
        cfg_usize(
            &dram_desc.config,
            "size",
            cfg_usize(&dram_desc.config, "size_mb", 64) * 1024 * 1024,
        )
    });
    let dram_base = cfg_u64(&dram_desc.config, "base", 0x8000_0000);
    let clint_harts = cfg_usize(&clint_desc.config, "num_harts", num_harts).max(num_harts);
    let clint_base = cfg_u64(&clint_desc.config, "base", 0x0200_0000);
    let plic_base = cfg_u64(&plic_desc.config, "base", 0x0c00_0000);
    let plic_sources = cfg_usize(&plic_desc.config, "num_sources", 64);
    let plic_contexts =
        cfg_usize(&plic_desc.config, "num_contexts", num_harts * 2).max(num_harts * 2);
    // The K230 PLIC auto-completes a claim read: the vendor RT-Smart handler
    // claims in a loop and never writes the completion register.
    let plic_auto_complete = cfg_bool(&plic_desc.config, "auto_complete_claims", false);
    // The K230's two core subsystems have separate hart-id namespaces: each
    // sees local hart 0 and its own M/S CLINT/PLIC view. That arrangement only
    // holds when the extra hart runs its own firmware; a standard multi-hart
    // cluster booting one OpenSBI image keeps distinct hartids 0..N-1.
    let local_core_view = big_core_fw_path.is_some()
        && (cfg_bool(&clint_desc.config, "local_core_view", false)
            || cfg_bool(&plic_desc.config, "local_core_view", false));
    let big_core_addr = if parsed.flag("--big-core-addr") {
        parsed.addr("--big-core-addr", 0x0020_0000u64)
    } else if let Some(binding) = em1 {
        binding.big_addr
    } else {
        0x0020_0000u64
    };
    let big_core_data = big_core_fw_path
        .as_deref()
        .map(|path| match std::fs::read(path) {
            Ok(data) => data,
            Err(error) => {
                error!(target: "loader", "Failed to read big-core firmware '{path}': {error}");
                std::process::exit(1);
            }
        });
    // Optional media-chain stop hook: stop after N VSE frames once the model
    // has run, so the media test does not need the full loop budget.
    let media_frame_limit = parsed
        .str("--k230-media-frames")
        .and_then(|value| value.parse::<u64>().ok());
    let media_job_target = parsed
        .str("--k230-media-jobs")
        .and_then(|value| value.parse::<u64>().ok());
    let k230_perf_report = parsed.str("--k230-perf-report");
    let k230_perf_label = parsed
        .str("--k230-perf-label")
        .unwrap_or_else(|| "k230".to_string());
    let k230_ai2d_perf_report = parsed.str("--k230-ai2d-perf-report");
    let k230_ai2d_perf_label = parsed
        .str("--k230-ai2d-perf-label")
        .unwrap_or_else(|| "k230-ai2d".to_string());
    let k230_pipeline_perf_report = parsed.str("--k230-pipeline-perf-report");
    let k230_pipeline_perf_label = parsed
        .str("--k230-pipeline-perf-label")
        .unwrap_or_else(|| "k230-pipeline".to_string());
    let k230_pipeline_frames = parsed
        .str("--k230-pipeline-frames")
        .map(|value| {
            value.parse::<u64>().unwrap_or_else(|_| {
                error!(
                    target: "boot",
                    "--k230-pipeline-frames expects a positive integer, got '{value}'"
                );
                std::process::exit(1);
            })
        })
        .unwrap_or(1);
    if k230_pipeline_frames == 0 {
        error!(target: "boot", "--k230-pipeline-frames must be positive");
        std::process::exit(1);
    }
    let k230_ai_stop_at_done = parsed.flag("--k230-ai-stop-at-done");
    if k230_ai_stop_at_done && parsed.str("--aux-uart-log").is_none() {
        error!(target: "boot", "--k230-ai-stop-at-done requires --aux-uart-log");
        std::process::exit(1);
    }
    if big_core_data.is_some() && num_harts < 2 {
        error!(target: "boot", "big-core firmware requires at least two harts");
        std::process::exit(1);
    }

    let fw_addr = boot.firmware_addr.unwrap_or(dram_base);
    let kernel_addr = parsed.addr_checked(
        "--kernel-addr",
        boot.kernel_addr.unwrap_or(dram_base + 0x0020_0000),
    );
    let dtb_addr = parsed.addr_checked(
        "--dtb-addr",
        boot.dtb_addr.unwrap_or(dram_base + 0x0200_0000),
    );
    let initrd_addr = parsed.addr_checked(
        "--initrd-addr",
        boot.initrd_addr.unwrap_or(dram_base + 0x0300_0000),
    );

    let initrd_range = if let Some(data) = initrd_data.as_ref() {
        let initrd_end = match initrd_addr.checked_add(data.len() as u64) {
            Some(v) => v,
            None => {
                error!(target: "boot", "initrd address overflow");
                std::process::exit(1);
            }
        };
        if initrd_addr < dram_base || initrd_end > dram_base + dram_size as u64 {
            error!(target: "boot",
                "initrd 0x{:08X}..0x{:08X} does not fit DRAM 0x{:08X}..0x{:08X}",
                initrd_addr, initrd_end, dram_base, dram_base + dram_size as u64);
            std::process::exit(1);
        }
        info!(target: "boot", "  Initrd  @ 0x{:08X}  ({} bytes)", initrd_addr, data.len());
        Some((initrd_addr, initrd_end))
    } else {
        None
    };
    let mut virtio_nodes: Vec<(u64, u64, u32)> = devices
        .iter()
        .map(|device| (device.base, device.size, device.irq))
        .collect();
    if net_kind.is_some() {
        virtio_nodes.push((net_base, VIRTIO_MMIO_SIZE, net_irq));
    }
    // The finisher normally lives at the QEMU virt address. Platforms whose
    // memory map owns that window (the K230 IPCM sits inside DRAM at
    // 0x100000) get a relocated syscon node and MMIO window instead.
    let test_base = if !view.targets_overlap(SIFIVE_TEST_BASE, SIFIVE_TEST_SIZE) {
        SIFIVE_TEST_BASE
    } else if !view.targets_overlap(SIFIVE_TEST_BASE_ALT, SIFIVE_TEST_SIZE) {
        SIFIVE_TEST_BASE_ALT
    } else {
        0
    };
    let boundary_dt: Vec<BoundaryDtSpec<'_>> = root_views
        .iter()
        .map(|view| BoundaryDtSpec {
            base: view.window_base,
            size: view.window_size,
            irq: view.irq,
            boundary_id: &view.boundary_id,
            side: view.side.name(),
        })
        .collect();
    match patch_boot_dtb(
        &dtb_data,
        bootargs.as_deref(),
        initrd_range,
        memory_size,
        &virtio_nodes,
        &boundary_dt,
        pci_spec.as_ref(),
        (test_base != 0).then_some(test_base),
    ) {
        Ok(patched) => dtb_data = patched,
        Err(err) => {
            error!(target: "boot", "failed to patch DTB: {err}");
            std::process::exit(1);
        }
    }

    info!(target: "boot", "Boot layout:");
    info!(target: "boot", "  DRAM    @ 0x{:08X}  ({} MiB)", dram_base, dram_size / (1024 * 1024));
    info!(target: "boot", "  CLINT   @ 0x{:08X}  ({} harts)", clint_base, clint_harts);
    info!(target: "boot", "  PLIC    @ 0x{:08X}  ({} sources, {} contexts)", plic_base, plic_sources, plic_contexts);
    match dtb_harts {
        Some(dtb_harts) => info!(target: "boot", "  HARTs   {} (DTB {})", num_harts, dtb_harts),
        None => info!(target: "boot", "  HARTs   {}", num_harts),
    }
    info!(target: "boot", "  TEST    @ 0x{:08X}  ({})", test_base,
    if test_base == 0 {
        "not mapped: a platform target owns both windows"
    } else if test_base == SIFIVE_TEST_BASE {
        "poweroff/reboot"
    } else {
        "poweroff/reboot (relocated syscon)"
    });
    if net_kind.is_some() {
        info!(target: "boot", "  NET     @ 0x{:08X}  (IRQ {})", net_base, net_irq);
    }
    if pci_spec.is_some() {
        info!(
            target: "boot",
            "  PCIe    @ 0x{:08X}  (ECAM), MMIO @ 0x{:08X}  (IRQ {})",
            PCI_ECAM_BASE, PCI_MMIO_BASE, PCI_INTX_IRQ_BASE
        );
    }

    let max_reboots = parsed.num("--max-reboots", 0);

    // MTTCG policy is static across reboots; the per-boot mode is recomputed
    // once the DRAM buffer exists.
    let jit_disabled = diag.trace_enabled(TraceCategory::Exec)
        || diag.trace_enabled(TraceCategory::Cpu)
        || parsed.flag("--no-jit");
    let mttcg_active = mttcg.enabled
        && num_harts > 1
        && active_children.is_empty()
        && parsed.str("--aux-uart-log").is_none()
        && parsed.str("--uart-input").is_none()
        && parsed.str("--aux-uart-input").is_none()
        && parsed.str_all("--uart-input-at").is_empty()
        && parsed.str_all("--aux-uart-input-at").is_empty()
        && !diag.trace_enabled(TraceCategory::Exec)
        && !diag.trace_enabled(TraceCategory::Cpu);
    if mttcg.enabled && !active_children.is_empty() {
        warn!(
            target: "boot",
            "active child domains force the sequential boot loop; MTTCG disabled"
        );
    }
    if mttcg.enabled && !mttcg_active {
        warn!(
            target: "boot",
            "MTTCG requires at least two harts, no exec/cpu trace, no --aux-uart-log \
             and no scripted UART input; using the sequential loop"
        );
    }

    // K230 UARTs use the DesignWare APB register layout (reg-shift=2,
    // reg-io-width=4); plain 16550 units keep the byte-spaced default.
    let uart_shift = view.unit_config_u64("uart0", "reg_shift", 0) as u32;
    let boot_uart = match build_boot_uart(
        view.unit("uart0"),
        "uart0",
        uart_shift,
        &rhetsim_component::DomainPath::root(),
        manifest_dir,
    ) {
        Ok(uart) => uart,
        Err(err) => {
            error!(target: "boot", "failed to build UART0: {err}");
            std::process::exit(1);
        }
    };
    let uart = Arc::clone(&boot_uart.console);
    let uart_base = view.target_base("uart0").unwrap_or(0x1000_0000);
    // Manifest boots may place UART0 on a non-QEMU PLIC source (the K230 uses
    // source 16). Use the manifest's IRQ connection and fall back to the QEMU
    // virt source 10 only when the topology does not declare one.
    let uart_irq = view.irq_number("uart0").unwrap_or(UART_PLIC_IRQ);

    // Guest console: a data path, separate from simulator logs. In batch mode
    // stream UART bytes as they are produced (stdout or --uart-log file);
    // interactive mode writes them straight to the terminal from the device.
    let uart_log_path = parsed.str("--uart-log");
    let mut console_out: Option<Box<dyn IoWrite>> = if interactive {
        None
    } else if let Some(path) = uart_log_path.as_deref() {
        match std::fs::File::create(path) {
            Ok(file) => Some(Box::new(file)),
            Err(e) => {
                error!(target: "console", "Failed to create UART log '{path}': {e}");
                std::process::exit(1);
            }
        }
    } else {
        Some(Box::new(std::io::stdout()))
    };

    // Optional second UART (the K230 big-core console lives on uart3). Its
    // output is drained to a separate file; the console path owns uart0.
    let aux_uart_id = parsed
        .str("--aux-uart")
        .unwrap_or_else(|| "uart3".to_string());
    let aux_uart_log_path = parsed.str("--aux-uart-log");
    let mut aux_console_out: Option<Box<dyn IoWrite>> = match aux_uart_log_path.as_deref() {
        Some(path) => match std::fs::File::create(path) {
            Ok(file) => Some(Box::new(file)),
            Err(e) => {
                error!(target: "console", "Failed to create aux UART log '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    // Batch-mode scripted input: push the file bytes into a UART's receive
    // FIFO once virtual time reaches the requested delay. Used to drive guest
    // consoles without an interactive stdin.
    let read_input = |path: &str| match std::fs::read(path) {
        Ok(data) => data,
        Err(e) => {
            error!(target: "console", "Failed to read UART input '{path}': {e}");
            std::process::exit(1);
        }
    };
    let uart_input = parsed.str("--uart-input").map(|path| read_input(&path));
    let aux_uart_input = parsed.str("--aux-uart-input").map(|path| read_input(&path));
    let aux_uart_input_fifo = parsed.str("--aux-uart-input-fifo");
    if aux_uart_input_fifo.is_some() && aux_console_out.is_none() {
        error!(
            target: "console",
            "--aux-uart-input-fifo requires --aux-uart-log (the aux UART is only \
             instantiated when its output is captured)"
        );
        std::process::exit(2);
    }
    let uart_input_at = parsed
        .num("--uart-input-delay-ms", 0)
        .saturating_mul(timebase_hz / 1000);
    let aux_input_at = parsed
        .num("--aux-uart-input-delay-ms", 0)
        .saturating_mul(timebase_hz / 1000);
    // Extra timed chunks: a login prompt flushes pending console input when it
    // hands the tty to the shell, so login and commands must arrive separately.
    let timed_uart_inputs = parse_timed_uart_inputs(parsed, "--uart-input-at", timebase_hz);
    let timed_aux_inputs = parse_timed_uart_inputs(parsed, "--aux-uart-input-at", timebase_hz);
    let child_paths: Vec<rhetsim_component::DomainPath> = active_children
        .iter()
        .map(|child| child.path.clone())
        .collect();
    let child_uart_inputs = match parse_child_uart_inputs(parsed, timebase_hz, &child_paths) {
        Ok(specs) => specs
            .into_iter()
            .map(|spec| {
                let data = read_input(&spec.path.to_string_lossy());
                (spec.child, spec.at_ticks, data)
            })
            .collect::<Vec<_>>(),
        Err(error) => {
            error!(target: "console", "{error}");
            std::process::exit(2);
        }
    };
    let child_stop_markers = match parse_child_stop_markers(parsed, &child_paths) {
        Ok(markers) => markers,
        Err(error) => {
            error!(target: "console", "{error}");
            std::process::exit(2);
        }
    };
    let dump_at_ticks = parsed.str("--dump-mem-at-ms").map(|value| {
        let millis: u64 = value.trim().parse().unwrap_or_else(|_| {
            error!(target: "boot", "invalid --dump-mem-at-ms '{value}'");
            std::process::exit(2);
        });
        millis.saturating_mul(timebase_hz / 1000)
    });

    let _raw_guard = if interactive {
        info!(target: "boot", "Booting interactive (Ctrl-A X to quit)...");
        uart.set_console(true);
        Some(RawTermGuard::enter())
    } else {
        None
    };

    // The stdin reader outlives individual boots. Ctrl-A X raises the current
    // boot's stop flag, so a rebooted guest keeps its console.
    let stop_slot: Arc<Mutex<Arc<AtomicBool>>> =
        Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let stdin_thread = if interactive {
        let uart_ref = uart.clone();
        let slot_ref = stop_slot.clone();
        Some(std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 64];
            let mut ctrl_a = false;
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if ctrl_a {
                                ctrl_a = false;
                                if b == b'x' || b == b'X' {
                                    if let Ok(stop) = slot_ref.lock() {
                                        stop.store(true, Ordering::Relaxed);
                                    }
                                    return;
                                }
                                uart_ref.push_input(&[0x01, b]);
                                continue;
                            }
                            if b == 0x01 {
                                ctrl_a = true;
                                continue;
                            }
                            uart_ref.push_input(&[b]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }))
    } else {
        None
    };

    // Live keyboard input for the auxiliary UART. The reader opens a FIFO and
    // pushes bytes into whichever aux UART the current boot instantiated; the
    // slot is replaced on every reboot.
    let aux_uart_slot: Arc<Mutex<Option<Arc<dyn ConsoleIo>>>> = Arc::new(Mutex::new(None));
    let _aux_input_thread = match aux_uart_input_fifo {
        Some(path) => {
            if !require_fifo(&path, "--aux-uart-input-fifo") {
                std::process::exit(2);
            }
            let slot = Arc::clone(&aux_uart_slot);
            Some(std::thread::spawn(move || aux_uart_fifo_loop(&path, slot)))
        }
        None => None,
    };

    let mut all_output = Vec::new();
    let mut steps_total = 0u64;
    let mut idle_ticks_total = 0u64;
    let mut reboots = 0u64;
    let mut poweroff = false;
    let mut guest_failure = false;
    let mut reset_exhausted = false;
    // A media-target run (--k230-media-jobs) ends when the modelled capture
    // loop completes its pinned workload, which is before Linux reaches its
    // init process; the media chain is that run's success criterion.
    let mut media_chain_completed = false;
    // With --child-stop-marker the run succeeds only when every configured
    // child marker was reached; root termination is not the success signal.
    let mut child_stop_completed = false;
    // Always overwritten after the first boot; the loop runs at least once.
    #[allow(unused_assignments)]
    let mut exit_time_ns = 0u64;
    // A reboot recreates the devices, including CLINT time. Offset the
    // timeline so the unified clock stays monotonic across reboots.
    let mut timeline_base_ns = 0u64;

    report::timeline::record(
        timeline_output,
        0,
        rhetsim_core::time::ClockDomain::Sim,
        "boot.start",
        format!(
            "manifest={} max_steps={} harts={}",
            view.name(),
            max_steps,
            num_harts
        ),
    );
    // Always overwritten after the first boot; the loop runs at least once.
    #[allow(unused_assignments)]
    let mut last_pc = fw_addr;
    #[allow(unused_assignments)]
    let mut last_mode = 0u8;
    #[allow(unused_assignments)]
    let mut last_halted = false;

    // Keep the last boot's DRAM for --dump-mem at exit.
    #[allow(unused_assignments)]
    let mut dump_dram: Option<Arc<dyn HostMemory>> = None;
    #[allow(unused_assignments)]
    let mut dump_base = 0u64;

    loop {
        if let Err(error) = reset_boot_boundaries(&mut boundaries) {
            error!(target: "boot", "{error}");
            std::process::exit(1);
        }
        boot::power::publish_power_states(&mut boundaries, &power);
        let boot_stop = Arc::new(AtomicBool::new(false));
        if interactive {
            if let Ok(mut slot) = stop_slot.lock() {
                *slot = boot_stop.clone();
            }
        }
        let finisher = Arc::new(SiFiveTest::with_stop(boot_stop.clone()));

        let (dram_target, dram_host) = match build_boot_dram(
            dram_desc,
            dram_size,
            dram_base,
            &rhetsim_component::DomainPath::root(),
            manifest_dir,
        ) {
            Ok(value) => value,
            Err(error) => {
                error!(target: "boot", "cannot build DRAM: {error}");
                std::process::exit(1);
            }
        };
        dump_dram = Some(Arc::clone(&dram_host));
        dump_base = dram_base;
        let clint = Arc::new(rhetsim_intc_clint::Clint::new(
            &clint_desc.id,
            clint_harts,
            clint_base,
        ));
        clint.set_local_core_view(local_core_view);
        let plic = Arc::new(rhetsim_intc_plic::Plic::new(
            &plic_desc.id,
            plic_sources,
            plic_contexts,
            plic_base,
        ));
        plic.set_auto_complete_claims(plic_auto_complete);
        plic.set_local_core_view(local_core_view);
        let mut bus = MemBus::new("sys-bus");
        bus.map(Arc::clone(&dram_target), dram_base, MemAttrs::rw(), None)
            .unwrap();
        bus.map(
            clint.clone() as Arc<dyn MemTarget>,
            clint_base,
            MemAttrs::rw(),
            None,
        )
        .unwrap();
        bus.map(
            plic.clone() as Arc<dyn MemTarget>,
            plic_base,
            MemAttrs::rw(),
            None,
        )
        .unwrap();
        bus.map(boot_uart.target.clone(), uart_base, MemAttrs::rw(), None)
            .unwrap();

        // Second UART for the big-core console (K230 uart3). It is only
        // instantiated when its output is captured, so single-console boots
        // keep the same device set.
        let aux_uart: Option<Arc<dyn ConsoleIo>> = if aux_console_out.is_some() {
            let shift = view.unit_config_u64(&aux_uart_id, "reg_shift", 0) as u32;
            let base = view.target_base(&aux_uart_id).unwrap_or(0x9140_3000);
            let aux = match build_boot_uart(
                view.unit(&aux_uart_id),
                &aux_uart_id,
                shift,
                &rhetsim_component::DomainPath::root(),
                manifest_dir,
            ) {
                Ok(uart) => uart,
                Err(err) => {
                    error!(target: "boot", "failed to build {}: {err}", aux_uart_id);
                    std::process::exit(1);
                }
            };
            if let Some(irq) = view.irq_number(&aux_uart_id) {
                if let Err(err) = aux.realize_irq(plic.clone() as Arc<dyn IrqSink>, irq) {
                    error!(target: "boot", "failed to realize {}: {err}", aux_uart_id);
                    std::process::exit(1);
                }
            }
            bus.map(aux.target.clone(), base, MemAttrs::rw(), None)
                .unwrap();
            info!(target: "boot", "  AUX UART @ 0x{:08X}  ({})", base, aux_uart_id);
            if let Ok(mut slot) = aux_uart_slot.lock() {
                *slot = Some(Arc::clone(&aux.console));
            }
            Some(Arc::clone(&aux.console))
        } else {
            None
        };

        // Optional SDHCI host. The SD card is backed by an in-memory copy of
        // the image passed with --sd-image (guest writes do not reach the
        // file); without the flag the slot is empty.
        if let Some(desc) = view.first_of_kind("rhetsim-io-sdhci") {
            let sd_base = view.target_base(&desc.id).unwrap_or(0x9158_0000);
            let sd_irq = view.irq_number(&desc.id).unwrap_or(142);
            let disk: Option<Box<dyn rhetsim_disk_image::BlockDevice>> =
                match parsed.str("--sd-image") {
                    Some(path) => match std::fs::read(&path) {
                        Ok(data) => Some(Box::new(rhetsim_disk_image::MemoryDisk::new(data))),
                        Err(error) => {
                            error!(target: "loader", "Failed to read SD image '{path}': {error}");
                            std::process::exit(1);
                        }
                    },
                    None => None,
                };
            let sdhci = Arc::new(rhetsim_io_sdhci::Sdhci::new(&desc.id, sd_base, disk));
            sdhci.set_irq_line(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, sd_irq));
            bus.map(
                sdhci.clone() as Arc<dyn MemTarget>,
                sd_base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  SDHCI   @ 0x{:08X}  (IRQ {})", sd_base, sd_irq);
        }

        // ISP register file. Built before the I2C controllers so the OV5647
        // stream-enable write can be used as the synthetic frame clock.
        let mut isp_unit = None;
        if let Some(desc) = view.first_of_kind("rhetsim-io-k230-isp") {
            let base = view.target_base(&desc.id).unwrap_or(0x9000_0000);
            let isp = Arc::new(rhetsim_io_k230_media::K230Isp::new(&desc.id, base));
            isp.set_initiator(cfg_u64(&desc.config, "initiator_id", 5) as u32);
            for (port, default_irq) in [("mi", 127u32), ("fe", 128), ("irq", 129)] {
                let irq = view
                    .irq_number_for_port(&desc.id, port)
                    .unwrap_or(default_irq);
                isp.attach_irq_port(port, IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
            }
            bus.map(
                isp.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  ISP     @ 0x{:08X}  (IRQ 127..129)", base);
            isp_unit = Some(isp);
        }

        // DesignWare I2C controllers with their attached register-file
        // slaves (the media path probes OV5647 on i2c3 and LT9611 on i2c4).
        for desc in view.units_of_kind("rhetsim-io-i2c-dw") {
            let base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0x9140_5000);
            let i2c = build_i2c(&desc.id, &desc.config, base, isp_unit.as_ref());
            if let Some(irq) = view.irq_number(&desc.id) {
                i2c.set_irq_line(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
            }
            let i2c = Arc::new(i2c);
            bus.map(
                i2c.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  I2C     @ 0x{:08X}  ({})", base, desc.id);
        }

        // GPIO banks and the CMU/RMU/SYSCTL window used by the media path.
        for desc in view.units_of_kind("rhetsim-io-gpio-k230") {
            let base = view.target_base(&desc.id).unwrap_or(0x9140_B000);
            let gpio = Arc::new(rhetsim_misc_k230::K230Gpio::new(&desc.id, base));
            bus.map(
                gpio.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  GPIO    @ 0x{:08X}  ({})", base, desc.id);
        }
        if let Some(desc) = view.first_of_kind("rhetsim-misc-k230-sysctl") {
            let base = view.target_base(&desc.id).unwrap_or(0x9110_0000);
            let sysctl = Arc::new(rhetsim_misc_k230::K230Sysctl::new(&desc.id, base));
            bus.map(
                sysctl.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  SYSCTL  @ 0x{:08X}", base);
        }

        // Optional K230 mailbox / IPCM doorbell. Four interrupt groups map to
        // PLIC sources 109..112; both cores share each group's line.
        if let Some(desc) = view.first_of_kind("rhetsim-io-mailbox") {
            let base = view.target_base(&desc.id).unwrap_or(0x9110_4000);
            let mailbox = Arc::new(rhetsim_io_mailbox::Mailbox::new(&desc.id, base));
            for group in 0..rhetsim_io_mailbox::MAILBOX_GROUPS {
                let port = format!("irq{group}");
                let irq = view
                    .irq_number_for_port(&desc.id, &port)
                    .unwrap_or(109 + group as u32);
                mailbox.set_irq_line(group, IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
            }
            bus.map(
                mailbox.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(
                target: "boot",
                "  MAILBOX @ 0x{:08X}  (IRQ 109..112)",
                base
            );
        }

        // K230 TRNG. The model existed but the boot path never mapped it, so
        // the kernel's hwrng read zeroes through the unmapped window.
        if let Some(desc) = view.first_of_kind("rhetsim-io-rng") {
            let base = view.target_base(&desc.id).unwrap_or(0x9121_3000);
            let rng = Arc::new(rhetsim_io_rng::Rng::new(&desc.id, base));
            bus.map(rng as Arc<dyn MemTarget>, base, MemAttrs::rw(), None)
                .unwrap();
            info!(target: "boot", "  RNG     @ 0x{:08X}", base);
        }

        // K230 register windows with no modelled behaviour (VO, PDMA, timers,
        // WDT/tsensor, PUF/RSA, NOC, ADC, USB). Mapping them completes the
        // boot path's address map and keeps the unmapped-MMIO trace quiet;
        // the default reads as zero, matching the previous unmapped behaviour.
        for desc in view.units_of_kind("rhetsim-misc-k230-regs") {
            let base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0);
            let size = cfg_u64(&desc.config, "size", 0x1000);
            let readback = cfg_bool(&desc.config, "readback", false);
            let regs = Arc::new(rhetsim_misc_k230::K230Regs::new(
                &desc.id, base, size, readback,
            ));
            bus.map(regs as Arc<dyn MemTarget>, base, MemAttrs::rw(), None)
                .unwrap();
            info!(target: "boot", "  REGS    @ 0x{:08X}  ({})", base, desc.id);
        }

        let mut npu_unit: Option<BootNpu> = None;
        if let Some(desc) = npu_desc {
            let npu_base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0x1000_1000);
            let npu_irq = view.irq_number(&desc.id).unwrap_or(11);
            let npu = match build_boot_npu(desc, npu_base, npu_irq, manifest_dir) {
                Ok(npu) => npu,
                Err(err) => {
                    error!(target: "boot", "failed to build NPU: {err}");
                    std::process::exit(1);
                }
            };
            bus.map(npu.target.clone(), npu_base, MemAttrs::rw(), None)
                .unwrap();
            info!(
                target: "boot",
                "  NPU     @ 0x{:08X}  (IRQ {})",
                npu_base, npu_irq
            );
            npu_unit = Some(npu);
        }

        // K230 KPU L2 and shared SRAM windows. The nncase runtime and the
        // KPU use these as work memory; they are mapped like DRAM so guest
        // `/dev/mem` mappings and device DMA both resolve.
        for desc in view.units_of_kind("rhetsim-mem-sram") {
            let base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0);
            let size = cfg_usize(&desc.config, "size", 4096);
            let sram = Arc::new(rhetsim_mem_sram::Sram::with_base(&desc.id, size, base));
            bus.map(sram as Arc<dyn MemTarget>, base, MemAttrs::rw(), None)
                .unwrap();
            info!(
                target: "boot",
                "  SRAM    @ 0x{:08X}  ({} KiB)",
                base,
                size / 1024
            );
        }

        // K230 KPU and AI2D. Both are programmed through /dev/mem MMIO; the
        // vendor kernel drivers only poll and acknowledge interrupts. Timed
        // devices share one platform clock; the timing coordinator advances it
        // with the CLINT time base.
        let ns_per_tick = 1_000_000_000 / TIMEBASE_HZ;
        let device_clock = Clock::manual();
        let mut kpu_unit: Option<KpuUnit> = None;
        let mut kpu_config = serde_json::Value::Null;
        if let Some(desc) = view.first_of_kind("rhetsim-accel-kpu") {
            kpu_config = desc.config.clone();
            let base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0x8040_0000);
            let irq = view.irq_number(&desc.id).unwrap_or(189);
            let fidelity = match boot_unit_fidelity(desc) {
                Ok(level) => level,
                Err(error) => {
                    error!(target: "boot", "KPU fidelity: {error}");
                    std::process::exit(1);
                }
            };
            match fidelity {
                FidelityLevel::Functional => {
                    let mut kpu = rhetsim_accel_kpu::Kpu::new(&desc.id, base);
                    kpu.set_initiator(cfg_u64(&desc.config, "initiator_id", 2) as u32);
                    kpu.attach_irq(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
                    let kpu = Arc::new(kpu);
                    bus.map(
                        kpu.clone() as Arc<dyn MemTarget>,
                        base,
                        MemAttrs::rw(),
                        None,
                    )
                    .unwrap();
                    kpu_unit = Some(KpuUnit::Functional(kpu));
                }
                level => {
                    let timing = rhetsim_perf_kpu::timing::KpuTiming::for_fidelity(level)
                        .expect("timed fidelity level")
                        .with_config(&desc.config);
                    let mut kpu = rhetsim_perf_kpu::KpuPerf::with_clock(
                        &desc.id,
                        base,
                        timing,
                        device_clock.clone(),
                        ns_per_tick,
                        TimingKind::Loose,
                    );
                    kpu.set_initiator(cfg_u64(&desc.config, "initiator_id", 2) as u32);
                    kpu.attach_irq(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
                    let kpu = Arc::new(kpu);
                    bus.map(
                        kpu.clone() as Arc<dyn MemTarget>,
                        base,
                        MemAttrs::rw(),
                        None,
                    )
                    .unwrap();
                    kpu_unit = Some(KpuUnit::Performance(kpu));
                }
            }
            info!(
                target: "boot",
                "  KPU     @ 0x{:08X}  (IRQ {}, model={})",
                base,
                irq,
                kpu_unit.as_ref().map(|kpu| kpu.model_name()).unwrap_or("none")
            );
        }

        let mut ai2d_unit: Option<Ai2dUnit> = None;
        let mut ai2d_config = serde_json::Value::Null;
        if let Some(desc) = view.first_of_kind("rhetsim-accel-ai2d") {
            ai2d_config = desc.config.clone();
            let base = view
                .target_base(&desc.id)
                .or_else(|| desc.config.get("base").and_then(|value| value.as_u64()))
                .unwrap_or(0x8040_0C00);
            let irq = view.irq_number(&desc.id).unwrap_or(191);
            let fidelity = match boot_unit_fidelity(desc) {
                Ok(level) => level,
                Err(error) => {
                    error!(target: "boot", "AI2D fidelity: {error}");
                    std::process::exit(1);
                }
            };
            match fidelity {
                FidelityLevel::Functional => {
                    let mut ai2d = rhetsim_accel_ai2d::Ai2d::new(&desc.id, base);
                    ai2d.set_initiator(cfg_u64(&desc.config, "initiator_id", 3) as u32);
                    ai2d.attach_irq(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
                    let ai2d = Arc::new(ai2d);
                    bus.map(
                        ai2d.clone() as Arc<dyn MemTarget>,
                        base,
                        MemAttrs::rw(),
                        None,
                    )
                    .unwrap();
                    ai2d_unit = Some(Ai2dUnit::Functional(ai2d));
                }
                level => {
                    let timing = rhetsim_perf_ai2d::Ai2dTiming::for_fidelity(level)
                        .expect("timed fidelity level")
                        .with_config(&desc.config);
                    let mut ai2d = rhetsim_perf_ai2d::Ai2dPerf::with_clock(
                        &desc.id,
                        base,
                        timing,
                        device_clock.clone(),
                        ns_per_tick,
                        TimingKind::Loose,
                    );
                    ai2d.set_initiator(cfg_u64(&desc.config, "initiator_id", 3) as u32);
                    ai2d.attach_irq(IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
                    let ai2d = Arc::new(ai2d);
                    bus.map(
                        ai2d.clone() as Arc<dyn MemTarget>,
                        base,
                        MemAttrs::rw(),
                        None,
                    )
                    .unwrap();
                    ai2d_unit = Some(Ai2dUnit::Performance(ai2d));
                }
            }
            info!(
                target: "boot",
                "  AI2D    @ 0x{:08X}  (IRQ {}, model={})",
                base,
                irq,
                ai2d_unit
                    .as_ref()
                    .map(|ai2d| ai2d.model_name())
                    .unwrap_or("none")
            );
        }

        let timing = TimingCoordinator::new("boot-timing");
        if let Some(kpu) = &kpu_unit {
            if let Err(error) = kpu.add_timing(&timing) {
                error!(target: "boot", "cannot register KPU timing: {error}");
                std::process::exit(1);
            }
        }
        if let Some(ai2d) = &ai2d_unit {
            if let Err(error) = ai2d.add_timing(&timing) {
                error!(target: "boot", "cannot register AI2D timing: {error}");
                std::process::exit(1);
            }
        }
        let advance_devices = |now_tick: u64| -> bool {
            match timing.advance_ticks(now_tick, ns_per_tick) {
                Ok(advance) => advance.events > 0,
                Err(error) => {
                    error!(target: "boot", "timing advance failed: {error}");
                    std::process::exit(1);
                }
            }
        };
        let next_device_tick = || timing.next_event_ns().map(|ns| ns.div_ceil(ns_per_tick));

        // Media pipeline: CSI/VI and ISP register files plus the DeWarp/VSE
        // frame writer. The VSE injects deterministic frames into the VB
        // buffers programmed by the kernel and raises IRQ 204.
        if let Some(desc) = view.first_of_kind("rhetsim-io-k230-csi") {
            let base = view.target_base(&desc.id).unwrap_or(0x9000_9000);
            let csi = Arc::new(rhetsim_io_k230_media::K230Csi::new(&desc.id, base));
            bus.map(
                csi.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  CSI     @ 0x{:08X}", base);
        }
        let mut vse_unit = None;
        if let Some(desc) = view.first_of_kind("rhetsim-io-k230-vse") {
            let base = view.target_base(&desc.id).unwrap_or(0x9000_8000);
            let vse = Arc::new(rhetsim_io_k230_media::K230Vse::new(&desc.id, base));
            vse.set_initiator(cfg_u64(&desc.config, "initiator_id", 4) as u32);
            for (port, default_irq) in [("dwe", 130u32), ("irq", 204)] {
                let irq = view
                    .irq_number_for_port(&desc.id, port)
                    .unwrap_or(default_irq);
                vse.attach_irq_port(port, IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq));
            }
            bus.map(
                vse.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  VSE     @ 0x{:08X}  (IRQ 204)", base);
            vse_unit = Some(vse);
        }
        if let Some(desc) = view.first_of_kind("rhetsim-io-k230-dsi") {
            let base = view.target_base(&desc.id).unwrap_or(0x9085_0000);
            let dsi = Arc::new(rhetsim_io_k230_media::K230Dsi::new(&desc.id, base));
            bus.map(
                dsi.clone() as Arc<dyn MemTarget>,
                base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(target: "boot", "  DSI     @ 0x{:08X}", base);
        }

        // The finisher inherits the QEMU virt address, which some boards use
        // for real devices (the K230 vendor IPCM shared zone lives at
        // 0x100000). Platforms that own that window get the relocated syscon
        // window selected above.
        if test_base != 0 {
            bus.map(
                finisher.clone() as Arc<dyn MemTarget>,
                test_base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
        }

        for device in &devices {
            let backend = match VirtioBlk::from_path(Path::new(&device.disk)) {
                Ok(backend) => backend,
                Err(err) => {
                    error!(
                        target: "boot",
                        "cannot open virtio-blk disk '{}': {err}", device.disk
                    );
                    std::process::exit(1);
                }
            };
            let guest_mem: Arc<dyn GuestMem> = Arc::new(DramGuestMem::new(
                Arc::clone(&dram_host),
                dram_base,
                dram_size as u64,
            ));
            let irq = IrqLine::new(plic.clone() as Arc<dyn IrqSink>, device.irq);
            let mmio = Arc::new(VirtioMmio::new(
                device.base,
                device.size,
                Box::new(backend),
                guest_mem,
                irq,
            ));
            bus.map(
                mmio as Arc<dyn MemTarget>,
                device.base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            info!(
                target: "boot",
                "  virtio-blk @ 0x{:08X} (IRQ {}) <- {}",
                device.base, device.irq, device.disk
            );
        }

        let mut net_mmios: Vec<Arc<VirtioMmio>> = Vec::new();
        if let Some(kind) = net_kind.clone() {
            let backend = match VirtioNet::with_kind(VIRTIO_NET_MAC, kind, Arc::new(NullKicker)) {
                Ok(backend) => backend,
                Err(err) => {
                    error!(target: "boot", "cannot create virtio-net backend: {err}");
                    std::process::exit(1);
                }
            };
            let guest_mem: Arc<dyn GuestMem> = Arc::new(DramGuestMem::new(
                Arc::clone(&dram_host),
                dram_base,
                dram_size as u64,
            ));
            let irq = IrqLine::new(plic.clone() as Arc<dyn IrqSink>, net_irq);
            let mmio = Arc::new(VirtioMmio::new(
                net_base,
                VIRTIO_MMIO_SIZE,
                Box::new(backend),
                guest_mem,
                irq,
            ));
            bus.map(
                mmio.clone() as Arc<dyn MemTarget>,
                net_base,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            net_mmios.push(mmio);
            info!(target: "boot", "  virtio-net @ 0x{:08X} (IRQ {})", net_base, net_irq);
        }

        let mut pci_host: Option<Arc<Mutex<PciHost>>> = None;
        if !pci_devices.is_empty() {
            let pci = Arc::new(Mutex::new(PciHost::with_ecam_base(PCI_ECAM_BASE)));
            for (index, spec) in pci_devices.iter().enumerate() {
                let bdf = match pci.lock() {
                    Ok(mut host) => match host.next_bdf() {
                        Some(bdf) => bdf,
                        None => {
                            error!(target: "boot", "no free PCIe root port");
                            std::process::exit(1);
                        }
                    },
                    Err(_) => {
                        error!(target: "boot", "PCI host bridge lock poisoned");
                        std::process::exit(1);
                    }
                };
                let guest_mem: Arc<dyn GuestMem> = Arc::new(DramGuestMem::new(
                    Arc::clone(&dram_host),
                    dram_base,
                    dram_size as u64,
                ));
                let irq_base = PCI_INTX_IRQ_BASE + index as u32 * PCI_INTX_LINES_PER_PORT;
                let irq = IrqLine::new(plic.clone() as Arc<dyn IrqSink>, irq_base);
                let (label, backend): (&str, Box<dyn VirtioBackend>) = match spec {
                    PciDeviceSpec::Blk { disk } => {
                        let blk = match VirtioBlk::from_path(Path::new(disk)) {
                            Ok(blk) => blk,
                            Err(err) => {
                                error!(
                                    target: "boot",
                                    "cannot open PCIe virtio-blk disk '{disk}': {err}"
                                );
                                std::process::exit(1);
                            }
                        };
                        ("virtio-blk", Box::new(blk))
                    }
                    PciDeviceSpec::Net { kind } => {
                        let net = match VirtioNet::with_kind(
                            VIRTIO_PCI_NET_MAC,
                            kind.clone(),
                            Arc::new(NullKicker),
                        ) {
                            Ok(net) => net,
                            Err(err) => {
                                error!(
                                    target: "boot",
                                    "cannot create PCIe virtio-net backend: {err}"
                                );
                                std::process::exit(1);
                            }
                        };
                        ("virtio-net", Box::new(net))
                    }
                };
                let mut device = VirtioPci::new(bdf, backend, guest_mem, Arc::new(NullMsiSender));
                device.set_intx_line(irq);
                match pci.lock() {
                    Ok(mut host) => {
                        if let Err(err) = host.add_device(Box::new(device)) {
                            error!(target: "boot", "cannot attach PCIe {label}: {err}");
                            std::process::exit(1);
                        }
                    }
                    Err(_) => {
                        error!(target: "boot", "PCI host bridge lock poisoned");
                        std::process::exit(1);
                    }
                }
                info!(
                    target: "boot",
                    "  pci {label} @ {:02x}:{:02x}.{} (INTx IRQ {})",
                    bdf.0, bdf.1, bdf.2, irq_base
                );
            }
            bus.map(
                Arc::new(PciEcamTarget {
                    pci: pci.clone(),
                    base: PCI_ECAM_BASE,
                    size: PCI_ECAM_SIZE,
                }) as Arc<dyn MemTarget>,
                PCI_ECAM_BASE,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            bus.map(
                Arc::new(PciMmioTarget {
                    pci: pci.clone(),
                    base: PCI_MMIO_BASE,
                    size: PCI_MMIO_SIZE,
                }) as Arc<dyn MemTarget>,
                PCI_MMIO_BASE,
                MemAttrs::rw(),
                None,
            )
            .unwrap();
            pci_host = Some(pci);
        }
        if let Err(error) = install_root_boundary_views(
            &root_views,
            &mut bus,
            Arc::clone(&plic),
            &plic_desc.id,
            dram_base,
            dram_size as u64,
        ) {
            error!(target: "boot", "{error}");
            std::process::exit(1);
        }
        if let Err(error) = arm_boot_boundaries(&mut boundaries) {
            error!(target: "boot", "{error}");
            std::process::exit(1);
        }
        let mut child_machines = match boot::power::prepare_boot_children(
            &active_children,
            &mut child_scopes,
            &power,
            manifest_dir,
            !jit_disabled,
            reboots > 0,
        ) {
            Ok(machines) => machines,
            Err(error) => {
                error!(target: "boot", "{error}");
                std::process::exit(1);
            }
        };
        if !boot.sequence.is_empty() {
            let mut backend = boot::sequence::CliBootBackend {
                children: &active_children,
                machines: &mut child_machines,
                scopes: &mut child_scopes,
                power: &mut power,
                boundaries: &mut boundaries,
                logs: &mut child_logs,
                console_out: &mut console_out,
                all_output: &mut all_output,
                manifest_dir,
                jit: !jit_disabled,
                root_released: false,
            };
            if let Err(error) = rhetsim_runtime::BootSequencer::run(&mut backend, &boot.sequence) {
                error!(target: "boot", "boot sequence: {error}");
                std::process::exit(1);
            }
            info!(
                target: "boot",
                "boot sequence: {} step(s) complete (root_released={})",
                boot.sequence.len(),
                backend.root_released
            );
        }
        let bus = Arc::new(bus);
        if let Some(npu) = &npu_unit {
            if let Err(err) = realize_boot_unit(
                &npu.unit,
                Some(Arc::clone(&bus)),
                Some((plic.clone() as Arc<dyn IrqSink>, npu.irq)),
            ) {
                error!(target: "boot", "failed to realize NPU: {err}");
                std::process::exit(1);
            }
        }
        if let Some(kpu) = &kpu_unit {
            kpu.set_bus(Arc::clone(&bus));
        }
        if let Some(ai2d) = &ai2d_unit {
            ai2d.set_bus(Arc::clone(&bus));
        }
        if let Some(vse) = &vse_unit {
            vse.set_bus(Arc::clone(&bus));
            if let Some(limit) = media_frame_limit {
                vse.set_frame_limit(limit);
            }
        }
        if let Some(isp) = &isp_unit {
            isp.set_bus(Arc::clone(&bus));
            if let Some(limit) = media_frame_limit {
                isp.set_frame_limit(limit);
            }
        }

        // The UART IRQ comes from the manifest (QEMU virt uses source 10; the
        // K230 uses source 16). Per hart, PLIC context 2*hart is the M-mode
        // output (MEIP) and 2*hart+1 is the S-mode output (SEIP).
        if let Err(err) = boot_uart.realize_irq(plic.clone() as Arc<dyn IrqSink>, uart_irq) {
            error!(target: "boot", "failed to realize UART0: {err}");
            std::process::exit(1);
        }

        let mut cpus: Vec<rhetsim_cpu_riscv::RiscvCpu> = Vec::with_capacity(num_harts);
        for (hart, desc) in cpu_descs.iter().enumerate() {
            let hart_mem_base = cfg_u64(&desc.config, "mem_base", dram_base);
            let cpu_type = match cfg_riscv_cpu_type(&desc.config) {
                Ok(cpu_type) => cpu_type,
                Err(err) => {
                    error!(target: "boot", "{}", err);
                    std::process::exit(1);
                }
            };
            let mut cpu = rhetsim_cpu_riscv::RiscvCpu::with_bus_type(
                &desc.id,
                bus.clone(),
                hart_mem_base,
                cpu_type,
            );
            let time_clint = clint.clone();
            cpu.set_time_source(Arc::new(move || time_clint.mtime()));
            cpu.set_hartid(if local_core_view { 0 } else { hart as u64 });
            cpu.set_initiator(hart as u32);
            cpu.set_irq_line(
                RiscvIrqLine::MTimer,
                Arc::new(ClintLine::new(clint.clone(), hart, true)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::MSoft,
                Arc::new(ClintLine::new(clint.clone(), hart, false)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::MExt,
                Arc::new(PlicContextLine::new(plic.clone(), hart * 2)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::SExt,
                Arc::new(PlicContextLine::new(plic.clone(), hart * 2 + 1)),
            );
            // K230-style supervisor CLINT windows (sip/stimecmp). On other
            // platforms the compare registers stay at their reset value and
            // the lines never assert.
            cpu.set_irq_line(
                RiscvIrqLine::SSoft,
                Arc::new(ClintLine::new_supervisor_soft(clint.clone(), hart)),
            );
            cpu.set_irq_line(
                RiscvIrqLine::STimer,
                Arc::new(ClintLine::new_supervisor_timer(clint.clone(), hart)),
            );
            cpus.push(cpu);
        }

        // Per-instruction trace must not run through cached JIT basic blocks.
        if diag.trace_enabled(TraceCategory::Exec) || diag.trace_enabled(TraceCategory::Cpu) {
            info!(target: "boot", "instruction trace enabled; JIT disabled");
            for cpu in &mut cpus {
                cpu.set_jit_enabled(false);
            }
        }
        if parsed.flag("--no-jit") {
            info!(target: "boot", "JIT disabled by --no-jit");
            for cpu in &mut cpus {
                cpu.set_jit_enabled(false);
            }
        }

        let mut mttcg_mode = if mttcg_active {
            mttcg.effective_mode(!jit_disabled)
        } else {
            mttcg::MttcgMode::Safe
        };
        if mttcg_active && mttcg_mode == mttcg::MttcgMode::Fast && !cfg!(target_arch = "x86_64") {
            warn!(
                target: "boot",
                "MTTCG fast mode is only validated on x86-64; using safe mode"
            );
            mttcg_mode = mttcg::MttcgMode::Safe;
        }

        // Firmware, kernel and DTB are shared in DRAM; load them through hart 0.
        let fw_result = load_image(&mut cpus[0], &fw_data, fw_addr, dram_base, "Firmware");
        let _kernel_result =
            load_image(&mut cpus[0], &kernel_data, kernel_addr, dram_base, "Kernel");
        cpus[0].load_binary(&dtb_data, dtb_addr - dram_base);
        info!(target: "loader", "  DTB       {:>8} bytes -> 0x{:08X} (raw)", dtb_data.len(), dtb_addr);
        trace!(target: trace_cat::LOADER, addr = format_args!("0x{:08X}", dtb_addr), size = dtb_data.len(), "load dtb raw");

        if let Some(data) = initrd_data.as_ref() {
            cpus[0].load_binary(data, initrd_addr - dram_base);
            info!(target: "loader", "  Initrd    {:>8} bytes -> 0x{:08X} (raw)", data.len(), initrd_addr);
            trace!(target: trace_cat::LOADER, addr = format_args!("0x{:08X}", initrd_addr), size = data.len(), "load initrd raw");
        }

        let entry_pc = fw_result.entry.unwrap_or(fw_addr);

        // Big-core firmware (K230 RT-Smart): loaded next to the little-core
        // image and started on the harts the little-core DTB does not cover.
        let big_entry = if let Some(data) = big_core_data.as_deref() {
            let loaded = load_image(&mut cpus[0], data, big_core_addr, dram_base, "Big core");
            loaded.entry.unwrap_or(big_core_addr)
        } else {
            0
        };

        // MTTCG safe mode routes every guest access through the locked bus, so
        // the direct-DRAM fast path is disabled there. Fast mode uses a raw
        // shared DRAM buffer plus the direct pointer.
        if mttcg_active && mttcg_mode == mttcg::MttcgMode::Fast {
            match dram_host.enable_mttcg_raw() {
                Some(dm) => info!(
                    target: "boot",
                    "MTTCG fast mode: raw DRAM at 0x{:08X} ({} MiB)",
                    dm.base(),
                    dm.size() / (1024 * 1024)
                ),
                None => {
                    warn!(
                        target: "boot",
                        "DRAM buffer is not 8-byte aligned; falling back to MTTCG safe mode"
                    );
                    mttcg_mode = mttcg::MttcgMode::Safe;
                }
            }
        }
        let use_direct_dram = !mttcg_active || mttcg_mode == mttcg::MttcgMode::Fast;
        let direct_dram = if use_direct_dram {
            Some(dram_host.host_info())
        } else {
            None
        };
        for (hart, cpu) in cpus.iter_mut().enumerate() {
            if let Some((dram_ptr, dram_host_base, dram_sz)) = direct_dram {
                cpu.set_dram_direct(dram_ptr, dram_host_base, dram_sz);
            }
            cpu.set_reg(10, if local_core_view { 0 } else { hart as u64 }); // a0 = hartid
            if hart > 0 && big_core_data.is_some() {
                // The big-core image carries its own FW_FDT; a1 is unused.
                cpu.set_reg(11, 0);
                cpu.set_pc(big_entry);
            } else {
                cpu.set_reg(11, dtb_addr); // a1 = DTB
                cpu.set_pc(entry_pc);
            }
        }
        info!(target: "boot", "  Entry PC  0x{:08X} ({} harts)", entry_pc, num_harts);
        if big_core_data.is_some() {
            info!(
                target: "boot",
                "  Big core  0x{:08X} (harts 1..{})",
                big_entry, num_harts
            );
        }

        if !interactive {
            if reboots == 0 {
                info!(target: "boot", "Booting... (max {} steps)", max_steps);
            } else {
                info!(target: "boot", "Rebooting... (max {} steps)", max_steps);
            }
        }

        let mut boot_steps = 0u64;
        let mut boot_idle_ticks = 0u64;

        if mttcg_active {
            let mut boot_output = Vec::new();
            let poll_net = || {
                for net in &net_mmios {
                    net.poll_rx();
                }
                if let Some(pci) = &pci_host {
                    if let Ok(mut host) = pci.lock() {
                        host.poll_rx();
                    }
                }
            };
            let poll_io: Option<&dyn Fn()> = if net_mmios.is_empty() && pci_host.is_none() {
                None
            } else {
                Some(&poll_net)
            };
            let device_poll = || {
                advance_devices(clint.mtime());
            };
            let device_next = || next_device_tick();
            let stats = match mttcg::run_mttcg_boot(
                &mut cpus,
                clint.clone(),
                plic.clone(),
                uart.clone(),
                boot_stop.clone(),
                max_steps,
                interactive,
                &mttcg,
                mttcg_mode,
                &mut console_out,
                &mut boot_output,
                poll_io,
                Some(&device_poll),
                Some(&device_next),
                timeline_output.map(|output| Arc::clone(&output.handle)),
            ) {
                Ok(stats) => stats,
                Err(err) => {
                    error!(target: "boot", "MTTCG failed: {err}");
                    std::process::exit(1);
                }
            };
            all_output.extend_from_slice(&boot_output);
            boot_steps = stats.steps;
            boot_idle_ticks = stats.idle_ticks;
        } else {
            let batch = 10_000u64;
            let mut idle_rounds = 0u64;
            let mut next_progress = 10_000_000u64;
            let mut idle_batches = 0u32;
            let output_base = all_output.len();
            let mut last_uart_len = all_output.len();
            let mut uart_input_sent = false;
            let mut aux_input_sent = false;
            let mut timed_uart_sent = vec![false; timed_uart_inputs.len()];
            let mut timed_aux_sent = vec![false; timed_aux_inputs.len()];
            let mut dump_done = false;
            let mut media_kpu_baseline: Option<u64> = None;
            let mut media_limit_steps: Option<u64> = None;
            let mut aux_tail: Vec<u8> = Vec::new();
            let mut ai_done_seen = false;
            let mut child_input_sent = vec![false; child_uart_inputs.len()];
            let mut child_marker_seen = vec![false; child_stop_markers.len()];
            let mut child_tails: Vec<Vec<u8>> = vec![Vec::new(); child_machines.len()];
            let child_tail_len = child_stop_markers
                .iter()
                .map(|(_, marker)| marker.len())
                .max()
                .unwrap_or(0)
                .max(64);

            while cpus.iter().any(|c| !c.is_halted())
                && boot_steps < max_steps
                && !boot_stop.load(Ordering::Relaxed)
            {
                boot::power::service_power_requests(
                    &mut boundaries,
                    &mut power,
                    &active_children,
                    &mut child_machines,
                    &mut child_scopes,
                    manifest_dir,
                    !jit_disabled,
                );
                // Complete any modeled acceleration job whose deadline has
                // arrived before the stop hook reads jobs().
                if advance_devices(clint.mtime()) {
                    for cpu in cpus.iter_mut() {
                        if !cpu.is_halted() {
                            let _ = cpu.wake_from_wfi();
                        }
                    }
                }
                // Media-chain stop hook: once the modelled frame sources have
                // produced the requested number of frames, wait for the demo's
                // inference to finish, then stop. The demo runs model.run() and
                // only then calls kd_mpi_vicap_dump_release, so reaching the
                // pinned kmodel's KPU job count is a deterministic completion
                // signal; it stops the run before the demo's 1000 ms dump
                // timeout. With an explicit job target the media chain defines
                // the end of the run; without one, keep the legacy behaviour
                // of also waiting for the Linux init marker.
                if let Some(limit) = media_frame_limit {
                    let media_frames = vse_unit.as_ref().map(|vse| vse.frames()).unwrap_or(0)
                        + isp_unit.as_ref().map(|isp| isp.frames()).unwrap_or(0);
                    let linux_ready = all_output
                        .windows(K230_MEDIA_INIT_MARKER.len())
                        .any(|window| window == K230_MEDIA_INIT_MARKER);
                    if media_frames >= limit {
                        let jobs = kpu_unit.as_ref().map(|kpu| kpu.jobs()).unwrap_or(0);
                        if media_kpu_baseline.is_none() {
                            media_kpu_baseline = Some(jobs);
                            media_limit_steps = Some(boot_steps);
                        }
                        let stopped = boot_stop.load(Ordering::Relaxed);
                        let jobs_done = match media_job_target {
                            Some(target) => jobs >= target,
                            None => jobs > media_kpu_baseline.unwrap_or(0) && linux_ready,
                        };
                        if !stopped && jobs_done {
                            media_chain_completed = media_job_target.is_some();
                            info!(
                                target: "boot",
                                "k230-media: frame limit reached: frames={} kpu_jobs={}",
                                media_frames, jobs
                            );
                            boot_stop.store(true, Ordering::Relaxed);
                        }
                        if !stopped {
                            if let Some(seen) = media_limit_steps {
                                if boot_steps.saturating_sub(seen) > 1_000_000_000 {
                                    info!(
                                        target: "boot",
                                        "k230-media: frame limit reached without a KPU completion: frames={} kpu_jobs={}",
                                        media_frames, jobs
                                    );
                                    boot_stop.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }

                // Scripted UART input becomes visible once virtual time passes
                // the requested delay; the bytes stay queued in the UART RX FIFO
                // until the guest reads them.
                let now = clint.mtime();
                if let Some(bytes) = uart_input.as_deref() {
                    if !uart_input_sent && now >= uart_input_at {
                        uart.push_input(bytes);
                        uart_input_sent = true;
                    }
                }
                if let Some(bytes) = aux_uart_input.as_deref() {
                    if !aux_input_sent && now >= aux_input_at {
                        if let Some(aux) = aux_uart.as_ref() {
                            aux.push_input(bytes);
                        }
                        aux_input_sent = true;
                    }
                }
                for (index, (at, bytes)) in timed_uart_inputs.iter().enumerate() {
                    if !timed_uart_sent[index] && now >= *at {
                        uart.push_input(bytes);
                        timed_uart_sent[index] = true;
                    }
                }
                if let Some(aux) = aux_uart.as_ref() {
                    for (index, (at, bytes)) in timed_aux_inputs.iter().enumerate() {
                        if !timed_aux_sent[index] && now >= *at {
                            aux.push_input(bytes);
                            timed_aux_sent[index] = true;
                        }
                    }
                }
                for (index, (child, at, bytes)) in child_uart_inputs.iter().enumerate() {
                    if child_input_sent[index] || now < *at {
                        continue;
                    }
                    let Some(machine) = child_machines
                        .get_mut(*child)
                        .and_then(|machine| machine.as_mut())
                    else {
                        // A powered-off child keeps the chunk pending until On.
                        continue;
                    };
                    machine.uart.console.push_input(bytes);
                    child_input_sent[index] = true;
                }
                if !dump_done {
                    if let Some(at) = dump_at_ticks {
                        if now >= at {
                            if let Some(dram) = dump_dram.as_ref() {
                                dump_guest_memory(dram.as_ref(), dump_base, &mem_dumps);
                                dump_guest_memory_bin(dram.as_ref(), dump_base, &mem_bin_dumps);
                            }
                            dump_done = true;
                        }
                    }
                }
                // Parked harts must not execute the guest idle loop. When every
                // non-halted hart is parked, advance virtual time to the next timer
                // deadline (paced to real time interactively) or wait for input.
                let root_idle = cpus
                    .iter()
                    .all(|c| c.is_halted() || c.is_waiting_for_interrupt());
                let child_idle = child_machines.iter().all(|machine| match machine {
                    None => true,
                    Some(machine) => {
                        !child_scope_runs(&child_scopes, machine.scope) || machine.is_idle()
                    }
                });
                let all_idle = root_idle && child_idle;
                let mut tick_time = true;
                if all_idle {
                    let mtime_before = clint.mtime();
                    let mut idle_deadline = next_device_tick();
                    for machine in child_machines.iter().flatten() {
                        if !child_scope_runs(&child_scopes, machine.scope) {
                            continue;
                        }
                        if let Some(delta) = machine.next_timer_delta() {
                            let deadline = mtime_before.saturating_add(delta);
                            idle_deadline = Some(
                                idle_deadline.map_or(deadline, |current| current.min(deadline)),
                            );
                        }
                    }
                    // Do not jump past a pending child UART input in batch mode.
                    for (index, (child, at, _)) in child_uart_inputs.iter().enumerate() {
                        if child_input_sent[index] || *at <= mtime_before {
                            continue;
                        }
                        if child_machines
                            .get(*child)
                            .is_none_or(|machine| machine.is_none())
                        {
                            continue;
                        }
                        idle_deadline = Some(idle_deadline.map_or(*at, |current| current.min(*at)));
                    }
                    let outcome = idle_wait(&clint, &mut cpus, interactive, idle_deadline);
                    let mtime_after = clint.mtime();
                    let idle_delta = mtime_after - mtime_before;
                    for machine in child_machines.iter_mut().flatten() {
                        machine.tick(idle_delta);
                        machine.wake_idle_harts(idle_delta);
                    }
                    if advance_devices(mtime_after) {
                        for cpu in cpus.iter_mut() {
                            if !cpu.is_halted() {
                                let _ = cpu.wake_from_wfi();
                            }
                        }
                    }
                    boot_idle_ticks += mtime_after - mtime_before;
                    if mtime_after > mtime_before {
                        report::timeline::record(
                            timeline_output,
                            timeline_base_ns.saturating_add(clint_ticks_to_ns(mtime_after)),
                            rhetsim_core::time::ClockDomain::Sim,
                            "boot.idle_advance",
                            format!(
                                "from_ns={} to_ns={} ticks={}",
                                clint_ticks_to_ns(mtime_before),
                                clint_ticks_to_ns(mtime_after),
                                mtime_after - mtime_before
                            ),
                        );
                    }
                    match outcome {
                        IdleOutcome::Woke => {
                            // When idle_wait advanced time to the wake event, do not
                            // tick again or a newly armed timer deadline could be
                            // skipped into the past. A wake from an interrupt that
                            // was already pending (mtime unchanged) must still let
                            // virtual time advance: a parked hart that cannot take
                            // the interrupt would otherwise freeze the clock.
                            tick_time = mtime_after == mtime_before;
                        }
                        IdleOutcome::Continue => {
                            idle_rounds += 1;
                            if !interactive && idle_rounds > IDLE_BATCH_ROUNDS {
                                warn!(target: "boot", "all harts idle with no reachable timer; stopping");
                                break;
                            }
                            continue;
                        }
                        IdleOutcome::NoSource => {
                            // WFI is architecturally allowed to be a NOP.
                            for cpu in cpus.iter_mut() {
                                cpu.resume_from_wfi();
                            }
                        }
                    }
                }

                let mut step = batch;
                if tick_time {
                    if let Some(deadline) = next_device_tick() {
                        let now = clint.mtime();
                        step = step.min(deadline.saturating_sub(now).max(1));
                    }
                    clint.tick(step);
                    if advance_devices(clint.mtime()) {
                        for cpu in cpus.iter_mut() {
                            if !cpu.is_halted() {
                                let _ = cpu.wake_from_wfi();
                            }
                        }
                    }
                    for cpu in cpus.iter_mut() {
                        if !cpu.is_halted() && cpu.is_waiting_for_interrupt() {
                            // Time passes for a parked hart; its timer may now fire.
                            cpu.advance_idle_time(step);
                            cpu.wake_from_wfi();
                        }
                    }
                    for machine in child_machines.iter_mut().flatten() {
                        machine.tick(step);
                        machine.wake_idle_harts(step);
                    }
                }

                let mut iter_steps = 0u64;
                for cpu in cpus.iter_mut() {
                    if cpu.is_halted() || cpu.is_waiting_for_interrupt() {
                        continue;
                    }
                    iter_steps += cpu.exec(step).unwrap();
                }
                for machine in child_machines.iter_mut().flatten() {
                    if !child_scope_runs(&child_scopes, machine.scope) {
                        continue;
                    }
                    match machine.exec(step) {
                        Ok(retired) => iter_steps += retired,
                        Err(error) => {
                            error!(target: "boot", "{error}");
                            std::process::exit(1);
                        }
                    }
                    machine.log_halt_if_needed();
                }
                boot_steps += iter_steps;
                idle_rounds = 0;

                for net in &net_mmios {
                    net.poll_rx();
                }
                if let Some(pci) = &pci_host {
                    if let Ok(mut host) = pci.lock() {
                        host.poll_rx();
                    }
                }

                if !interactive {
                    let out = uart.take_output();
                    if !out.is_empty() {
                        if let Some(writer) = console_out.as_mut() {
                            writer.write_all(&out).unwrap_or_else(|e| {
                                error!(target: "console", "Failed to write UART output: {e}");
                                std::process::exit(1);
                            });
                            let _ = writer.flush();
                        }
                        all_output.extend_from_slice(&out);
                    }
                }
                if let (Some(aux), Some(writer)) = (aux_uart.as_ref(), aux_console_out.as_mut()) {
                    let out = aux.take_output();
                    if !out.is_empty() {
                        writer.write_all(&out).unwrap_or_else(|e| {
                            error!(target: "console", "Failed to write aux UART output: {e}");
                            std::process::exit(1);
                        });
                        let _ = writer.flush();
                        aux_tail.extend_from_slice(&out);
                        // Latch the marker before trimming: the harness may be
                        // followed by more than the tail window within one
                        // drained chunk.
                        if aux_tail
                            .windows(K230_AI_DONE_MARKER.len())
                            .any(|window| window == K230_AI_DONE_MARKER)
                        {
                            ai_done_seen = true;
                        }
                        if aux_tail.len() > 64 {
                            let excess = aux_tail.len() - 64;
                            aux_tail.drain(..excess);
                        }
                    }
                }
                for (index, machine) in child_machines.iter_mut().enumerate() {
                    let Some(machine) = machine.as_mut() else {
                        continue;
                    };
                    let out = machine.drain_uart();
                    if out.is_empty() {
                        continue;
                    }
                    if let Some(Some(file)) = child_logs.get_mut(index) {
                        file.write_all(&out).unwrap_or_else(|error| {
                            error!(
                                target: "console",
                                "Failed to write child UART output: {error}"
                            );
                            std::process::exit(1);
                        });
                        let _ = file.flush();
                    }
                    if child_stop_markers.is_empty() {
                        continue;
                    }
                    let tail = &mut child_tails[index];
                    tail.extend_from_slice(&out);
                    for (marker_index, (child, marker)) in child_stop_markers.iter().enumerate() {
                        if *child != index || child_marker_seen[marker_index] {
                            continue;
                        }
                        if tail_has_marker_line(tail, marker) {
                            child_marker_seen[marker_index] = true;
                            info!(
                                target: "boot",
                                "child '{}' marker '{}' reached",
                                machine.path.as_str(),
                                String::from_utf8_lossy(marker)
                            );
                        }
                    }
                    if tail.len() > child_tail_len {
                        let excess = tail.len() - child_tail_len;
                        tail.drain(..excess);
                    }
                }
                if !child_stop_markers.is_empty()
                    && !child_stop_completed
                    && child_marker_seen.iter().all(|seen| *seen)
                {
                    child_stop_completed = true;
                    info!(
                        target: "boot",
                        "child stop marker(s) reached; stopping (steps={boot_steps})"
                    );
                    boot_stop.store(true, Ordering::Relaxed);
                }
                if k230_ai_stop_at_done && !boot_stop.load(Ordering::Relaxed) {
                    let ai_done = ai_done_seen;
                    let linux_ready = all_output
                        .windows(K230_MEDIA_INIT_MARKER.len())
                        .any(|window| window == K230_MEDIA_INIT_MARKER);
                    let devices_idle = timing.next_event_ns().is_none();
                    if ai_done && linux_ready && devices_idle {
                        info!(
                            target: "boot",
                            "k230-ai: done marker reached; stopping (steps={})",
                            boot_steps
                        );
                        boot_stop.store(true, Ordering::Relaxed);
                    }
                }
                if !interactive
                    && child_stop_markers.is_empty()
                    && !parsed.flag("--no-init-early-stop")
                    && all_output[output_base..]
                        .windows(INIT_OK_MARKER.len())
                        .any(|w| w == INIT_OK_MARKER)
                {
                    info!(target: "boot", "initramfs /init reached; stopping early");
                    break;
                }

                if !interactive {
                    if boot_steps >= next_progress {
                        let cpu0 = &mut cpus[0];
                        cpu0.sync_interrupts();
                        debug!(target: "boot", steps = boot_steps, harts = num_harts,
                    pc = format_args!("0x{:X}", cpu0.pc()),
                    mode = cpu0.priv_mode(), uart_bytes = all_output.len(),
                    mip = format_args!("0x{:X}", cpu0.csr().mip),
                    mie = format_args!("0x{:X}", cpu0.csr().mie),
                    mideleg = format_args!("0x{:X}", cpu0.csr().mideleg),
                    mcause = format_args!("0x{:X}", cpu0.csr().mcause),
                    mtime = clint.mtime(),
                    time = cpu0.time(),
                    sstc = cpu0.csr().sstc_active,
                    stimecmp = format_args!("0x{:X}", cpu0.csr().stimecmp),
                    timer_pending = clint.timer_pending(0),
                    "progress");
                        for (hart, cpu) in cpus.iter().enumerate().skip(1) {
                            debug!(target: "boot", hart,
                            pc = format_args!("0x{:X}", cpu.pc()),
                            mode = cpu.priv_mode(),
                            mip = format_args!("0x{:X}", cpu.csr().mip),
                            "hart state");
                        }
                        next_progress += 10_000_000;
                    }

                    // Only treat an M-mode hart as idle when it is actually
                    // parked in WFI. OpenSBI can spend a long time scanning a
                    // large FDT in M-mode without producing console output.
                    if num_harts == 1
                        && all_output.len() > 1000
                        && cpus[0].priv_mode() == csr::PRV_M
                        && cpus[0].is_waiting_for_interrupt()
                        && all_output.len() == last_uart_len
                    {
                        idle_batches += 1;
                        if idle_batches > 100 {
                            warn!(target: "boot", "CPU idle in M-mode for 100 idle polls, stopping.");
                            break;
                        }
                    } else {
                        idle_batches = 0;
                    }
                    last_uart_len = all_output.len();
                }
            }
        }

        if vse_unit.is_some() || isp_unit.is_some() {
            let jobs = kpu_unit.as_ref().map(|kpu| kpu.jobs()).unwrap_or(0);
            let frames = vse_unit.as_ref().map(|vse| vse.frames()).unwrap_or(0)
                + isp_unit.as_ref().map(|isp| isp.frames()).unwrap_or(0);
            let first_sum = if let Some(isp) = isp_unit.as_ref() {
                isp.first_checksum()
            } else {
                vse_unit
                    .as_ref()
                    .map(|vse| vse.first_checksum())
                    .unwrap_or(0)
            };
            info!(
                target: "boot",
                "k230-media: summary frames={} kpu_jobs={} first_sum=0x{:08x}",
                frames, jobs, first_sum
            );
        }
        if let Some(kpu) = kpu_unit.as_ref() {
            info!(
                target: "boot",
                "k230-kpu: model={} jobs={} failed_jobs={} kpu_steps={} last_duration_ns={}",
                kpu.model_name(),
                kpu.jobs(),
                kpu.failed_jobs(),
                kpu.kpu_steps(),
                kpu.snapshot()
                    .map(|snapshot| snapshot.last_duration_ns)
                    .unwrap_or(0)
            );
        }
        if let Some(report_dir) = k230_perf_report.as_deref() {
            match kpu_unit.as_ref().and_then(|kpu| kpu.snapshot()) {
                Some(snapshot) => {
                    let analysis = rhetsim_perf_kpu::Analysis {
                        work: snapshot.work,
                        functional_steps: 0,
                        replay_steps: snapshot.replay_steps,
                        jobs: snapshot.jobs as usize,
                    };
                    let inputs = rhetsim_perf_kpu::report::Inputs {
                        label: &k230_perf_label,
                        config: &kpu_config,
                        analysis: &analysis,
                        source: rhetsim_perf_kpu::report::ReportSource::Performance,
                        failed_jobs: snapshot.failed_jobs,
                    };
                    if let Err(error) =
                        rhetsim_perf_kpu::report::write_report(Path::new(report_dir), &inputs)
                    {
                        error!(
                            target: "boot",
                            "failed to write the K230 perf report: {error}"
                        );
                    }
                }
                None => error!(
                    target: "boot",
                    "--k230-perf-report requires the performance KPU model"
                ),
            }
        }
        if let Some(ai2d) = ai2d_unit.as_ref() {
            let work = ai2d.work();
            info!(
                target: "boot",
                "k230-ai2d: model={} jobs={} failed_jobs={} output_pixels={} pad_pixels={} taps={} src_bytes={} dst_bytes={} dma_reads={} dma_writes={} last_duration_ns={}",
                ai2d.model_name(),
                ai2d.jobs(),
                ai2d.failed_jobs(),
                work.output_pixels,
                work.pad_pixels,
                work.taps,
                work.src_bytes,
                work.dst_bytes,
                work.dma_reads,
                work.dma_writes,
                ai2d.last_duration_ns()
            );
        }
        if let Some(report_dir) = k230_ai2d_perf_report.as_deref() {
            match ai2d_unit.as_ref().and_then(|ai2d| ai2d.snapshot()) {
                Some(snapshot) => {
                    let inputs = rhetsim_perf_ai2d::report::Inputs {
                        label: &k230_ai2d_perf_label,
                        config: &ai2d_config,
                        snapshot: &snapshot,
                    };
                    if let Err(error) =
                        rhetsim_perf_ai2d::report::write_report(Path::new(report_dir), &inputs)
                    {
                        error!(
                            target: "boot",
                            "failed to write the K230 AI2D perf report: {error}"
                        );
                    }
                }
                None => error!(
                    target: "boot",
                    "--k230-ai2d-perf-report requires the performance AI2D model"
                ),
            }
        }
        if let Some(report_dir) = k230_pipeline_perf_report.as_deref() {
            match (
                kpu_unit.as_ref().and_then(|kpu| kpu.snapshot()),
                ai2d_unit.as_ref().and_then(|ai2d| ai2d.snapshot()),
            ) {
                (Some(kpu), Some(ai2d)) => {
                    let inputs = report::pipeline::Inputs {
                        label: &k230_pipeline_perf_label,
                        frames: k230_pipeline_frames,
                        kpu_config: &kpu_config,
                        ai2d_config: &ai2d_config,
                        kpu: &kpu,
                        ai2d: &ai2d,
                    };
                    match report::pipeline::write_report(Path::new(report_dir), &inputs) {
                        Ok(summary) => info!(
                            target: "boot",
                            "k230-pipeline: model=performance frames={} ai2d_jobs={} kpu_jobs={} balanced_ns={} accurate_ns={} balanced_fps_milli={} accurate_fps_milli={} balanced_overlapped_ns={} accurate_overlapped_ns={}",
                            summary.frames,
                            summary.ai2d_jobs,
                            summary.kpu_jobs,
                            summary.balanced_ns,
                            summary.accurate_ns,
                            summary.balanced_fps_milli,
                            summary.accurate_fps_milli,
                            summary.balanced_overlapped_ns,
                            summary.accurate_overlapped_ns
                        ),
                        Err(error) => error!(
                            target: "boot",
                            "failed to write the K230 pipeline perf report: {error}"
                        ),
                    }
                }
                (kpu, ai2d) => error!(
                    target: "boot",
                    "--k230-pipeline-perf-report requires both performance devices (kpu={}, ai2d={})",
                    if kpu.is_some() { "performance" } else { "functional/missing" },
                    if ai2d.is_some() { "performance" } else { "functional/missing" }
                ),
            }
        }
        steps_total += boot_steps;
        idle_ticks_total += boot_idle_ticks;

        let request = finisher.take_request();
        last_pc = cpus[0].pc();
        last_mode = cpus[0].priv_mode();
        last_halted = cpus.iter().all(|c| c.is_halted());

        match request {
            Some(ResetRequest::PowerOff) => {
                info!(target: "boot", "guest poweroff requested");
                poweroff = true;
                exit_time_ns = timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime()));
                report::timeline::record(
                    timeline_output,
                    exit_time_ns,
                    rhetsim_core::time::ClockDomain::Sim,
                    "boot.poweroff",
                    format!("steps={boot_steps}"),
                );
                break;
            }
            Some(ResetRequest::Failure) => {
                error!(target: "boot", "guest reported failure via the SiFive test finisher");
                guest_failure = true;
                exit_time_ns = timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime()));
                report::timeline::record(
                    timeline_output,
                    exit_time_ns,
                    rhetsim_core::time::ClockDomain::Sim,
                    "boot.failure",
                    format!("steps={boot_steps}"),
                );
                break;
            }
            Some(ResetRequest::Reset) => {
                if reboots >= max_reboots {
                    warn!(target: "boot", "guest reset requested but --max-reboots ({max_reboots}) is exhausted");
                    reset_exhausted = true;
                    exit_time_ns =
                        timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime()));
                    report::timeline::record(
                        timeline_output,
                        exit_time_ns,
                        rhetsim_core::time::ClockDomain::Sim,
                        "boot.reset_exhausted",
                        format!("reboots={reboots} max_reboots={max_reboots}"),
                    );
                    break;
                }
                reboots += 1;
                info!(target: "boot", "guest reset: rebooting ({reboots}/{max_reboots})");
                report::timeline::record(
                    timeline_output,
                    timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime())),
                    rhetsim_core::time::ClockDomain::Sim,
                    "boot.reboot",
                    format!("reboot={reboots}/{max_reboots}"),
                );
                timeline_base_ns =
                    timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime()));
                continue;
            }
            None => {
                exit_time_ns = timeline_base_ns.saturating_add(clint_ticks_to_ns(clint.mtime()));
                break;
            }
        }
    }

    if dump_at_ticks.is_none() {
        if let Some(dram) = dump_dram.as_ref() {
            dump_guest_memory(dram.as_ref(), dump_base, &mem_dumps);
        }
    }
    if let Some(dram) = dump_dram.as_ref() {
        dump_guest_memory_bin(dram.as_ref(), dump_base, &mem_bin_dumps);
    }

    report::timeline::record(
        timeline_output,
        exit_time_ns,
        rhetsim_core::time::ClockDomain::Sim,
        "boot.exit",
        format!(
            "steps={steps_total} idle_ticks={idle_ticks_total} poweroff={poweroff} \
             failure={guest_failure} reset_exhausted={reset_exhausted}"
        ),
    );
    if let Some(output) = timeline_output {
        report::timeline::finish(output);
    }

    drop(_raw_guard);
    drop(stdin_thread);

    if interactive {
        info!(target: "boot", "Exited ({} steps, {} harts, {} idle ticks)", steps_total, num_harts, idle_ticks_total);
        if guest_failure {
            std::process::exit(1);
        }
    } else {
        if let Some(mut writer) = console_out.take() {
            let _ = writer.flush();
        }
        if let Some(path) = uart_log_path.as_deref() {
            info!(target: "console", "UART output written to {} ({} bytes)", path, all_output.len());
        }

        info!(target: "boot", steps = steps_total, harts = num_harts,
            idle_ticks = idle_ticks_total,
            halted = last_halted,
            pc = format_args!("0x{:X}", last_pc), mode = last_mode,
            "simulation finished");

        if guest_failure {
            std::process::exit(1);
        }
        if !child_stop_markers.is_empty() {
            if child_stop_completed {
                info!(target: "boot", "Boot SUCCESS: child stop marker(s) reached");
                return;
            }
            warn!(
                target: "boot",
                "Boot INCOMPLETE: child stop markers were not reached ({} bytes output in {} steps)",
                all_output.len(),
                steps_total
            );
            std::process::exit(1);
        }
        if poweroff {
            info!(target: "boot", "Boot SUCCESS: guest powered off");
            return;
        }
        if reset_exhausted {
            return;
        }

        let output_str = String::from_utf8_lossy(&all_output);
        // The kernel prints "Run <init> as init process" once it execs the
        // configured init; a distribution boot with init=/bin/bash is as much
        // a success as the platform initramfs' /init. A media-target run stops
        // at the pinned capture-loop workload instead, before init.
        if output_str.contains("as init process") {
            info!(target: "boot", "Boot SUCCESS: Linux started its init process");
        } else if media_chain_completed {
            info!(
                target: "boot",
                "Boot SUCCESS: media chain completed before the Linux init process"
            );
        } else {
            warn!(target: "boot", "Boot INCOMPLETE: Linux never started an init process ({} bytes output in {} steps)",
                all_output.len(), steps_total);
            std::process::exit(1);
        }
    }
}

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

/// 组件注册表：CLI 是组合根，把具体组件接入通用 Realizer。
fn component_registry() -> ComponentRegistry {
    let version = env!("CARGO_PKG_VERSION");
    let mut registry = ComponentRegistry::new();

    // SRAM is a catalog class (`rhetsim-mem-sram`); GDDR still comes from the
    // legacy memory factory until it has one.
    let desc = ComponentDesc::new("rhetsim-mem-gddr", version, UnitCaps::ADDRESSABLE);
    registry.register_memory(desc, Box::new(create_mem_target));

    for kind in [
        "rhetsim-cpu-riscv",
        "rhetsim-cpu-arm",
        "rhetsim-cpu-x86",
        "rhetsim-cpu-mock",
    ] {
        let desc = ComponentDesc::new(kind, version, UnitCaps::EXECUTABLE);
        registry.register_unit(desc, Box::new(create_unit));
    }

    for kind in [
        "rhetsim-io-i2c-dw",
        "rhetsim-io-gpio-k230",
        "rhetsim-misc-k230-sysctl",
        "rhetsim-misc-k230-regs",
        "rhetsim-io-k230-csi",
        "rhetsim-io-k230-isp",
        "rhetsim-io-k230-vse",
        "rhetsim-io-k230-dsi",
        "rhetsim-intc-clint",
        "rhetsim-intc-gicv3",
    ] {
        let caps = if kind == "rhetsim-intc-gicv3" {
            UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SINK
        } else if matches!(
            kind,
            "rhetsim-io-i2c-dw" | "rhetsim-io-k230-isp" | "rhetsim-io-k230-vse"
        ) {
            UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
        } else {
            UnitCaps::ADDRESSABLE
        };
        let desc = ComponentDesc::new(kind, version, caps);
        registry.register_unit(desc, Box::new(create_unit));
    }

    registry
}

type UnitArc = Arc<Mutex<Box<dyn Unit>>>;

struct BuiltScope {
    id: ScopeId,
    mode: ExecutionScopeKind,
    units: Vec<UnitArc>,
    sync_buses: Vec<SyncBus>,
    exec_units: usize,
}

struct BuiltPlatform {
    platform: rhetsim_manifest::Platform,
    exec_units: Vec<(String, String, UnitArc)>,
    scopes: Vec<BuiltScope>,
    checker: Option<Arc<MemChecker>>,
}

fn catalog_and_registry(
) -> Result<(rhetsim_component::ComponentCatalog, Arc<ComponentRegistry>), String> {
    let registry = Arc::new(component_registry());
    let mut catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    rhetsim_manifest::extend_catalog_from_registry(&mut catalog, Arc::clone(&registry))
        .map_err(|error| error.to_string())?;
    Ok((catalog, registry))
}

fn binding_label(binding: ExecutionBinding) -> String {
    match binding {
        ExecutionBinding::Inherit => "inherit".to_string(),
        ExecutionBinding::Passive => "passive".to_string(),
        ExecutionBinding::Local(kind) => format!("local({})", kind.name()),
    }
}

fn boot_role(plan: &rhetsim_manifest::DomainPlan<'_>) -> &'static str {
    if plan.path.is_root() {
        "root"
    } else if plan.execution == ExecutionBinding::Passive {
        "passive"
    } else {
        "active"
    }
}

fn print_domains(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!("Domains ({}) for '{}':", plans.len(), expanded.name);
    for plan in plans {
        let depth = if plan.path.is_root() {
            0
        } else {
            plan.path.as_str().split('.').count()
        };
        let parent = plan
            .parent
            .as_ref()
            .map(|path| path.as_str())
            .unwrap_or("-");
        let declared = binding_label(plan.domain.execution);
        let effective = binding_label(plan.execution);
        let execution = if declared == effective {
            declared
        } else {
            format!("{declared} (effective {effective})")
        };
        let scope = match scope_plan.domain_scope(&plan.path) {
            Some(id) => format!(
                "{id} {}",
                scope_plan
                    .scope(id)
                    .map(|scope| scope.mode().name())
                    .unwrap_or("-")
            ),
            None => "-".to_string(),
        };
        println!(
            "{}{}  parent={}  execution={}  units={}  buses={}  boot={}  scope={}",
            "  ".repeat(depth),
            plan.path.as_str(),
            parent,
            execution,
            plan.domain.units.len(),
            plan.domain.buses.len(),
            boot_role(plan),
            scope
        );
    }
}

fn print_scopes(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!(
        "Execution scopes ({}) for '{}':",
        scope_plan.scopes().len(),
        expanded.name
    );
    for scope in scope_plan.scopes() {
        let domains = if scope.domains().is_empty() {
            "-".to_string()
        } else {
            scope
                .domains()
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut units = 0usize;
        let mut buses = 0usize;
        for plan in plans {
            for unit in &plan.domain.units {
                let id = plan.path.qualify(&unit.id);
                if scope_plan.unit_scope(&id) == Some(scope.id()) {
                    units += 1;
                }
            }
            if scope_plan.domain_scope(&plan.path) == Some(scope.id()) {
                buses += plan
                    .domain
                    .buses
                    .iter()
                    .filter(|bus| matches!(bus, rhetsim_manifest::BusDesc::Sync { .. }))
                    .count();
            }
        }
        println!(
            "  [{}] mode={} origin={} state={} domains={} units={} buses={}",
            scope.id(),
            scope.mode().name(),
            scope.origin().label(),
            scope.state().name(),
            domains,
            units,
            buses
        );
    }
    for warning in scope_plan.warnings() {
        println!("  warning: {warning}");
    }
}

fn print_boundaries(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
) {
    println!(
        "Boundaries ({}) for '{}':",
        expanded.boundaries.len(),
        expanded.name
    );
    for boundary in &expanded.boundaries {
        let caps = boundary.capabilities();
        let mut details = Vec::new();
        if caps.contains(rhetsim_component::BoundaryCapabilities::FUNCTION_RESET) {
            details.push("flr".to_string());
        }
        if !boundary.dma_ports.is_empty() {
            details.push(format!("dma_ports={}", boundary.dma_ports.len()));
        }
        if boundary.translation.is_some() {
            details.push("translation".to_string());
        }
        if let Some(irq) = &boundary.irq_domain {
            details.push(format!(
                "irq_domain(intid_base={},vectors={})",
                irq.intid_base, irq.vectors
            ));
        }
        if boundary.security.is_some() {
            details.push("security".to_string());
        }
        if boundary.fabric.is_some() {
            details.push("fabric".to_string());
        }
        let declarative = if boundary.declarative {
            "  declarative=true"
        } else {
            ""
        };
        let details = if details.is_empty() {
            String::new()
        } else {
            format!("  details={}", details.join(","))
        };
        println!(
            "  {}  kind={}  owner={}  sync={}  state=declared  caps={}{declarative}{details}",
            boundary.id,
            boundary.kind.name(),
            boundary.owner.name(),
            boundary.sync.name(),
            caps.names().join(",")
        );
        let viewless = matches!(
            boundary.kind,
            rhetsim_component::BoundaryKind::FabricPort
                | rhetsim_component::BoundaryKind::TranslationDomain
                | rhetsim_component::BoundaryKind::IrqDomain
                | rhetsim_component::BoundaryKind::SecurityDomain
        );
        for (index, side) in boundary.sides.iter().enumerate() {
            let side_name = if index == 0 { "a" } else { "b" };
            let view = if viewless {
                "-".to_string()
            } else {
                boundary.view_id(side)
            };
            let bus = boundary_side_bus(plans, &side.domain, side.bus.as_deref());
            let irq = match (side.irq, side.irq_sink.as_deref()) {
                (Some(line), Some(sink)) => format!("{line}->{sink}"),
                (Some(line), None) => format!("{line}->-"),
                _ => "-".to_string(),
            };
            // Declarative and viewless boundaries own no side window:
            // pcie_function keeps its PCI data paths in the adapter, a
            // declarative channel keeps the vendor IPCM data path in the
            // machine, and fabric/translation/IRQ/security boundaries are
            // metadata-only routing objects.
            let window = if boundary.kind == rhetsim_component::BoundaryKind::PcieFunction
                || boundary.declarative
                || viewless
            {
                "-".to_string()
            } else {
                format!("0x{:x}+0x{:x}", side.window_base, side.window_size)
            };
            println!(
                "    side {side_name}  domain={}  view={view}  bus={bus}  window={window}  irq={irq}",
                side.domain
            );
        }
    }
}

fn print_power(
    expanded: &rhetsim_manifest::ExpandedManifest,
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    scope_plan: &rhetsim_manifest::ScopePlan,
) {
    println!("Power domains ({}) for '{}':", plans.len(), expanded.name);
    for plan in plans {
        let scope = scope_plan
            .domain_scope(&plan.path)
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".to_string());
        let initial = plan.domain.initial_power.name();
        println!(
            "  {}  always_on={}  scope={scope}  initial={initial}",
            plan.path.as_str(),
            plan.domain.always_on
        );
    }
    println!("Power grants ({}):", expanded.power_grants.len());
    for grant in &expanded.power_grants {
        let actions = grant
            .actions
            .iter()
            .map(|action| action.name())
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "  {} side {} -> {}  actions={actions}",
            grant.boundary,
            grant.side.name(),
            grant.target
        );
    }
    let steps = expanded
        .root_boot()
        .map(|boot| boot.sequence.as_slice())
        .unwrap_or(&[]);
    print_boot_sequence(steps);
}

fn print_boot_sequence(steps: &[rhetsim_core::unit::BootStep]) {
    println!("Boot sequence ({} step(s)):", steps.len());
    for (index, step) in steps.iter().enumerate() {
        use rhetsim_core::unit::BootStep;
        let text = match step {
            BootStep::PowerOn { domain } => format!("power_on {domain}"),
            BootStep::PowerOff { domain } => format!("power_off {domain}"),
            BootStep::Reset { domain } => format!("reset {domain}"),
            BootStep::LoadFirmware { domain } => format!("load_firmware {domain}"),
            BootStep::WaitReady {
                domain,
                boundary,
                side,
                register,
                value,
                timeout_steps,
            } => format!(
                "wait_ready {domain} boundary={boundary} side={} register={register} value={value:#x} timeout={timeout_steps}",
                side.name()
            ),
            BootStep::Release { domain } => format!("release {domain}"),
            BootStep::Delay { steps } => format!("delay {steps}"),
        };
        println!("  {index}  {text}");
    }
}

fn print_boot_plan(
    plan: &rhetsim_manifest::BootAssetPlan,
    name: &str,
    steps: &[rhetsim_core::unit::BootStep],
) {
    println!("Boot asset plan for '{name}':");
    for domain in &plan.domains {
        let source = domain
            .boot_source
            .map(|source| source.name())
            .unwrap_or("-");
        println!(
            "  {}  role={}  execution={}  boot={source}  runnable={}",
            domain.path.as_str(),
            domain.role.name(),
            execution_binding_name(domain.execution),
            if domain.runnable { "yes" } else { "no" }
        );
        if let Some(reason) = &domain.reason {
            println!("    reason: {reason}");
        }
        for asset in &domain.assets {
            match (&asset.declared_path, &asset.resolved_path) {
                (Some(declared), Some(resolved)) => println!(
                    "    {}  manifest=\"{declared}\"  path=\"{}\"  addr=0x{:x}",
                    asset.kind.name(),
                    resolved.display(),
                    asset.addr.unwrap_or(0)
                ),
                _ => println!(
                    "    {}  addr=0x{:x} (address-only hint)",
                    asset.kind.name(),
                    asset.addr.unwrap_or(0)
                ),
            }
        }
        if domain.dtb_generated {
            println!("    dtb  generated from the domain view");
        }
    }
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
    print_boot_sequence(steps);
}

fn execution_binding_name(binding: rhetsim_component::ExecutionBinding) -> String {
    match binding {
        rhetsim_component::ExecutionBinding::Inherit => "inherit".to_string(),
        rhetsim_component::ExecutionBinding::Passive => "passive".to_string(),
        rhetsim_component::ExecutionBinding::Local(kind) => {
            format!("local({})", kind.name())
        }
    }
}

fn boundary_side_bus(
    plans: &[rhetsim_manifest::DomainPlan<'_>],
    domain: &str,
    bus: Option<&str>,
) -> String {
    if let Some(bus) = bus {
        return bus.to_string();
    }
    let Some(plan) = plans.iter().find(|plan| plan.domain.id == domain) else {
        return "-".to_string();
    };
    let buses: Vec<&str> = plan
        .domain
        .buses
        .iter()
        .filter_map(|bus| match bus {
            rhetsim_manifest::BusDesc::Mem { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    if buses.len() == 1 {
        buses[0].to_string()
    } else {
        "-".to_string()
    }
}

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

fn build_platform(
    document: &ManifestDocument,
    manifest_dir: &Path,
    checker_mode: CheckerMode,
) -> Result<BuiltPlatform, String> {
    let (catalog, registry) = catalog_and_registry()?;
    let realizer = Realizer::with_catalog_and_registry(Arc::new(catalog), registry)
        .with_clock(Clock::manual());
    let (document, dc1) = composition::adapters::dc1::fold(document)?;
    let mut platform = match &document {
        ManifestDocument::Author(manifest) => realizer.realize_with_dir(manifest, manifest_dir),
        ManifestDocument::Expanded(expanded) => match &dc1 {
            Some(binding) => realizer.realize_expanded_reserved(
                expanded,
                manifest_dir,
                std::slice::from_ref(&binding.dpu),
            ),
            None => realizer.realize_expanded(expanded, manifest_dir),
        },
    }
    .map_err(|error| error.to_string())?;

    if let Some(binding) = &dc1 {
        let host = platform.unit(&binding.host_unit).ok_or_else(|| {
            format!(
                "DC-1 host unit '{}' is missing after realization",
                binding.host_unit
            )
        })?;
        let gate = {
            let guard = host
                .lock()
                .map_err(|_| "unit registry mutex poisoned".to_string())?;
            guard.run_gate()
        };
        let gate = gate.ok_or_else(|| {
            format!(
                "DC-1 host unit '{}' has no attached RiscvSoc execution gate",
                binding.host_unit
            )
        })?;
        if platform.boundary(&binding.boundary_id).is_none() {
            return Err(format!(
                "DC-1 boundary '{}' was not realized",
                binding.boundary_id
            ));
        }
        platform.bind_domain_run_gate(binding.dpu.clone(), gate);
        info!(
            target: "platform",
            "DC-1 adapter: domain '{}' bound to boundary '{}'",
            binding.dpu.as_str(),
            binding.boundary_id
        );
    }

    let checker = if checker_mode == CheckerMode::Off {
        None
    } else {
        Some(Arc::new(MemChecker::new(checker_mode)))
    };
    if let Some(checker) = &checker {
        for domain in &mut platform.domains {
            for bus in domain.buses.mem_buses.values() {
                bus.set_checker(Arc::clone(checker) as Arc<dyn Checker>);
            }
        }
    }

    for warning in &platform.warnings {
        warn!(target: "platform", "{warning}");
    }
    for (id, actual) in &platform.fidelity {
        let requested = platform
            .requested_fidelity
            .get(id)
            .and_then(|request| *request)
            .map(FidelityRequest::name)
            .unwrap_or("default");
        info!(
            target: "platform",
            "fidelity {id}: requested={requested} actual={}",
            actual.name()
        );
    }

    let mut exec_units = Vec::new();
    for unit in platform.executable_units() {
        let guard = unit
            .lock()
            .map_err(|_| "unit registry mutex poisoned".to_string())?;
        let id = guard.id().as_str().to_string();
        let kind = guard.kind().to_string();
        drop(guard);
        exec_units.push((id, kind, Arc::clone(&unit)));
    }

    let component_scopes: std::collections::BTreeMap<rhetsim_core::unit::UnitId, Option<ScopeId>> =
        platform
            .domains
            .iter()
            .flat_map(|domain| domain.components.iter())
            .map(|component| (component.id.clone(), component.execution.scope))
            .collect();
    let mut scopes: std::collections::BTreeMap<ScopeId, BuiltScope> = platform
        .scopes
        .iter()
        .map(|scope| {
            (
                scope.id(),
                BuiltScope {
                    id: scope.id(),
                    mode: scope.mode(),
                    units: Vec::new(),
                    sync_buses: Vec::new(),
                    exec_units: 0,
                },
            )
        })
        .collect();

    for domain in &mut platform.domains {
        let domain_scope = domain.execution.scope;
        let mut sync_buses: Vec<SyncBus> = std::mem::take(&mut domain.buses.sync_buses)
            .into_values()
            .collect();
        sync_buses.sort_by(|left, right| left.id.cmp(&right.id));
        if let Some(scope) = domain_scope {
            if let Some(group) = scopes.get_mut(&scope) {
                group.sync_buses.extend(sync_buses);
            }
        }
        for unit in domain.units.inner().all_units() {
            let (id, executable) = {
                let guard = unit
                    .lock()
                    .map_err(|_| "unit registry mutex poisoned".to_string())?;
                (
                    guard.id().clone(),
                    guard.caps().contains(UnitCaps::EXECUTABLE),
                )
            };
            let scope = component_scopes
                .get(&id)
                .copied()
                .flatten()
                .or(domain_scope);
            let Some(scope) = scope else {
                if executable {
                    return Err(format!("executable unit '{}' has no execution scope", id));
                }
                continue;
            };
            let group = scopes.get_mut(&scope).ok_or_else(|| {
                format!("executable unit '{}' references missing scope {scope}", id)
            })?;
            group.units.push(unit);
            if executable {
                group.exec_units += 1;
            }
        }
    }

    let scopes: Vec<BuiltScope> = scopes.into_values().collect();
    Ok(BuiltPlatform {
        platform,
        exec_units,
        scopes,
        checker,
    })
}

fn create_mem_target(ctx: &UnitBuildCtx<'_>) -> OmniResult<Arc<dyn MemTarget>> {
    let desc = ctx.desc;
    match desc.kind.as_str() {
        "rhetsim-mem-sram" => {
            let size = cfg_usize(&desc.config, "size", 4096);
            let base = cfg_u64(&desc.config, "base", 0);
            Ok(Arc::new(rhetsim_mem_sram::Sram::with_base(
                &desc.id, size, base,
            )))
        }
        "rhetsim-mem-gddr" => {
            let size = cfg_usize(
                &desc.config,
                "size",
                cfg_usize(&desc.config, "size_mb", 64) * 1024 * 1024,
            );
            let base = cfg_u64(&desc.config, "base", 0);
            Ok(Arc::new(rhetsim_mem_gddr::Gddr::with_base(
                &desc.id, size, base,
            )))
        }
        other => Err(OmniError::InvalidConfig(format!(
            "'{other}' is not a registered memory kind"
        ))),
    }
}

fn create_unit(ctx: &UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    let desc = ctx.desc;
    let bus = ctx.mem_bus.clone();
    let manifest_dir = ctx.manifest_dir;

    match desc.kind.as_str() {
        "rhetsim-cpu-riscv" => {
            let mem_base = cfg_u64(&desc.config, "mem_base", 0x8000_0000);
            let cpu_type = cfg_riscv_cpu_type(&desc.config).map_err(OmniError::InvalidConfig)?;
            if let Some(bus) = bus {
                Ok(Box::new(rhetsim_cpu_riscv::RiscvCpu::with_bus_type(
                    &desc.id, bus, mem_base, cpu_type,
                )))
            } else {
                let mem_size = cfg_usize(&desc.config, "mem_size", 64 * 1024);
                Ok(Box::new(rhetsim_cpu_riscv::RiscvCpu::new_with_type(
                    &desc.id, mem_size, mem_base, cpu_type,
                )))
            }
        }
        "rhetsim-cpu-arm" => {
            let mem_base = cfg_u64(&desc.config, "mem_base", 0);
            if let Some(bus) = bus {
                Ok(Box::new(rhetsim_cpu_arm::cpu::ArmCpu::with_bus(
                    &desc.id, bus, mem_base,
                )))
            } else {
                Err(OmniError::InvalidConfig(format!(
                    "ARM CPU '{}' requires a MemBus (no flat-memory mode)",
                    desc.id
                )))
            }
        }
        #[cfg(target_arch = "x86_64")]
        "rhetsim-cpu-x86" => {
            crate::x86_manifest::create(desc, manifest_dir, bus, ctx.function_reset.clone())
                .map_err(OmniError::InvalidConfig)
        }
        #[cfg(not(target_arch = "x86_64"))]
        "rhetsim-cpu-x86" => Err(OmniError::InvalidConfig(format!(
            "x86 CPU '{}': KVM execution is only supported on x86_64 hosts",
            desc.id
        ))),
        "rhetsim-cpu-mock" => Ok(Box::new(rhetsim_cpu_mock::MockCpu::new(&desc.id))),
        "rhetsim-io-i2c-dw" => {
            let base = cfg_u64(&desc.config, "base", 0x9140_5000);
            Ok(Box::new(build_i2c(&desc.id, &desc.config, base, None)))
        }
        "rhetsim-io-gpio-k230" => {
            let base = cfg_u64(&desc.config, "base", 0x9140_B000);
            Ok(Box::new(rhetsim_misc_k230::K230Gpio::new(&desc.id, base)))
        }
        "rhetsim-misc-k230-sysctl" => {
            let base = cfg_u64(&desc.config, "base", 0x9110_0000);
            Ok(Box::new(rhetsim_misc_k230::K230Sysctl::new(&desc.id, base)))
        }
        "rhetsim-misc-k230-regs" => {
            let base = cfg_u64(&desc.config, "base", 0);
            let size = cfg_u64(&desc.config, "size", 0x1000);
            let readback = cfg_bool(&desc.config, "readback", false);
            Ok(Box::new(rhetsim_misc_k230::K230Regs::new(
                &desc.id, base, size, readback,
            )))
        }
        "rhetsim-io-k230-csi" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_9000);
            Ok(Box::new(rhetsim_io_k230_media::K230Csi::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-k230-isp" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_0000);
            Ok(Box::new(rhetsim_io_k230_media::K230Isp::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-k230-vse" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_8000);
            let vse = rhetsim_io_k230_media::K230Vse::new(&desc.id, base);
            vse.set_initiator(cfg_u64(&desc.config, "initiator_id", 4) as u32);
            Ok(Box::new(vse))
        }
        "rhetsim-io-k230-dsi" => {
            let base = cfg_u64(&desc.config, "base", 0x9085_0000);
            Ok(Box::new(rhetsim_io_k230_media::K230Dsi::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-sdhci" => {
            let base = cfg_u64(&desc.config, "base", 0x9158_0000);
            Ok(Box::new(rhetsim_io_sdhci::Sdhci::new(&desc.id, base, None)))
        }
        "rhetsim-io-rng" => {
            let base = cfg_u64(&desc.config, "base", 0x9121_3000);
            Ok(Box::new(rhetsim_io_rng::Rng::new(&desc.id, base)))
        }
        "rhetsim-io-mailbox" => {
            let base = cfg_u64(&desc.config, "base", 0x9110_4000);
            Ok(Box::new(rhetsim_io_mailbox::Mailbox::new(&desc.id, base)))
        }
        "rhetsim-intc-clint" => {
            let num_harts = cfg_usize(&desc.config, "num_harts", 1);
            let base = cfg_u64(&desc.config, "base", 0x0200_0000);
            let clint = rhetsim_intc_clint::Clint::new(&desc.id, num_harts, base);
            clint.set_local_core_view(cfg_bool(&desc.config, "local_core_view", false));
            Ok(Box::new(clint))
        }
        "rhetsim-intc-gicv3" => {
            let num_cpus = cfg_usize(&desc.config, "num_cpus", 1);
            let num_spis = cfg_usize(&desc.config, "num_irqs", 64);
            let base = cfg_u64(&desc.config, "base", 0x0800_0000);
            Ok(Box::new(rhetsim_intc_gicv3::Gicv3::new(
                &desc.id, num_cpus, num_spis, base,
            )))
        }
        other => Err(OmniError::InvalidConfig(format!(
            "unsupported unit kind '{other}'"
        ))),
    }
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
fn build_i2c(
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

fn cfg_bool(config: &serde_json::Value, key: &str, default: bool) -> bool {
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
        let parsed = super::args::ParsedArgs::parse(&args(&[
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
        let parsed = super::args::ParsedArgs::parse(&args(&[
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
        let parsed = super::args::ParsedArgs::parse(&args(&[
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
            let parsed = super::args::ParsedArgs::parse(&args(&[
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
        let parsed = super::args::ParsedArgs::parse(&args(&[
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
            let parsed = super::args::ParsedArgs::parse(&args(&[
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
        let parsed = super::args::ParsedArgs::parse(&args(&[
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
        let error = super::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--bogus"]))
            .expect_err("unknown option accepted");
        assert!(error.contains("--bogus"), "{error}");
        let error = super::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--kernel"]))
            .expect_err("missing value accepted");
        assert!(error.contains("--kernel"), "{error}");
        let error = super::args::ParsedArgs::parse(&args(&["rhetsim-cli", "--no-jit=true"]))
            .expect_err("flag value accepted");
        assert!(error.contains("--no-jit"), "{error}");
    }
}

#[cfg(test)]
mod boot_plan_tests {
    use super::*;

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
            ExecutionScopeKind::Deterministic,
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
        let built = build_platform(&loaded.document, Path::new(""), CheckerMode::Off)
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
