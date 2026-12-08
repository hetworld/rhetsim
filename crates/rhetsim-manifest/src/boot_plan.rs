//! Pure boot asset planning for expanded v2 manifests (F1.9.1b).
//!
//! Planning resolves manifest-relative paths and DRAM-relative addresses but
//! never reads an asset or builds a unit, so every policy error is reported
//! before the boot path touches the filesystem.

use crate::expanded::{DomainPlan, ExpandedManifest};
use crate::manifest::{BootAssetKind, BootDesc, BusDesc};
use crate::view::DomainView;
use rhetsim_component::registry::DomainPath;
use rhetsim_component::ExecutionBinding;
use rhetsim_core::error::OmniResult;
use std::path::{Path, PathBuf};

/// Default DRAM base when a domain does not configure one.
pub const DEFAULT_DRAM_BASE: u64 = 0x8000_0000;
/// Default DRAM size when a domain does not configure one.
pub const DEFAULT_DRAM_SIZE: u64 = 64 * 1024 * 1024;
/// Default firmware load offset from the DRAM base.
pub const DEFAULT_FIRMWARE_OFFSET: u64 = 0;
/// Default kernel load offset from the DRAM base.
pub const DEFAULT_KERNEL_OFFSET: u64 = 0x0020_0000;
/// Default DTB load offset from the DRAM base.
pub const DEFAULT_DTB_OFFSET: u64 = 0x0200_0000;
/// Default initrd load offset from the DRAM base.
pub const DEFAULT_INITRD_OFFSET: u64 = 0x0300_0000;

/// Role of a domain in the boot asset plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootDomainRole {
    /// The root domain driven by the Linux boot path.
    Root,
    /// A non-root domain with its own execution scope and boot assets.
    ActiveChild,
    /// A non-root domain realized but not executed.
    PassiveChild,
}

impl BootDomainRole {
    /// Stable CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::ActiveChild => "active",
            Self::PassiveChild => "passive",
        }
    }
}

/// Where a domain's effective boot description came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootDescSource {
    /// The top-level `[boot]` table.
    TopLevel,
    /// The domain's own `[domains.boot]` table.
    Domain,
}

impl BootDescSource {
    /// Stable CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Self::TopLevel => "top-level",
            Self::Domain => "domain",
        }
    }
}

/// One boot asset resolved for planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainBootAsset {
    /// Asset kind.
    pub kind: BootAssetKind,
    /// Path as written in the manifest.
    pub declared_path: Option<String>,
    /// Manifest-directory-relative path resolved for the boot path.
    pub resolved_path: Option<PathBuf>,
    /// Explicit or DRAM-relative load address.
    pub addr: Option<u64>,
}

/// Boot plan for one domain.
#[derive(Debug, Clone)]
pub struct DomainBootPlan {
    /// Domain path.
    pub path: DomainPath,
    /// Parent domain path; `None` for the root.
    pub parent: Option<DomainPath>,
    /// Boot role.
    pub role: BootDomainRole,
    /// Declared execution binding.
    pub execution: ExecutionBinding,
    /// Source of the effective boot description.
    pub boot_source: Option<BootDescSource>,
    /// Declared assets in firmware/kernel/initrd/dtb order.
    pub assets: Vec<DomainBootAsset>,
    /// Whether the child DTB is generated from the domain view.
    pub dtb_generated: bool,
    /// Whether this milestone can boot/execute the domain.
    pub runnable: bool,
    /// Why the domain is not runnable.
    pub reason: Option<String>,
}

impl DomainBootPlan {
    /// Find one asset by kind.
    pub fn asset(&self, kind: BootAssetKind) -> Option<&DomainBootAsset> {
        self.assets.iter().find(|asset| asset.kind == kind)
    }
}

/// Platform-wide boot asset plan.
#[derive(Debug, Clone, Default)]
pub struct BootAssetPlan {
    /// Per-domain plans in canonical domain order.
    pub domains: Vec<DomainBootPlan>,
    /// Non-fatal planning warnings.
    pub warnings: Vec<String>,
}

impl BootAssetPlan {
    /// Look up a domain plan.
    pub fn domain(&self, path: &DomainPath) -> Option<&DomainBootPlan> {
        self.domains.iter().find(|domain| &domain.path == path)
    }
}

/// Plan boot assets and active-child policy without performing I/O.
pub fn plan_boot_assets(
    expanded: &ExpandedManifest,
    manifest_dir: &Path,
) -> OmniResult<BootAssetPlan> {
    expanded.check_boot_selection()?;
    let plans = expanded.domain_plan()?;
    let root_boot = expanded.root_boot();
    let mut warnings = Vec::new();
    let mut domains = Vec::new();
    let mut root_runnable = false;

    for plan in &plans {
        let view = DomainView::at(expanded, &plan.path)?;
        let (dram_base, dram_size) = domain_dram(&view);
        let (boot, source) = effective_boot(plan, root_boot);
        let assets = boot
            .map(|boot| plan_assets(boot, dram_base, manifest_dir))
            .unwrap_or_default();
        let role = if plan.path.is_root() {
            BootDomainRole::Root
        } else if plan.execution == ExecutionBinding::Passive {
            BootDomainRole::PassiveChild
        } else {
            BootDomainRole::ActiveChild
        };
        let (runnable, reason) = match role {
            BootDomainRole::Root => {
                let runnable = boot
                    .and_then(|boot| boot.firmware.as_deref())
                    .is_some_and(|path| !path.is_empty());
                let reason = (!runnable).then(|| {
                    "no firmware asset; pass --firmware or declare [domains.boot] firmware"
                        .to_string()
                });
                (runnable, reason)
            }
            BootDomainRole::PassiveChild => {
                if boot.is_some_and(|boot| !boot.is_empty()) {
                    warnings.push(format!(
                        "child '{}' is Passive but declares boot assets; they are ignored on the boot path",
                        plan.path.as_str()
                    ));
                }
                (
                    false,
                    Some("passive child domains are not executed".to_string()),
                )
            }
            BootDomainRole::ActiveChild => {
                let reason = active_child_reason(plan, &plans, &view, boot, dram_base, dram_size);
                (reason.is_none(), reason)
            }
        };
        if role == BootDomainRole::Root {
            root_runnable = runnable;
        }
        domains.push(DomainBootPlan {
            path: plan.path.clone(),
            parent: plan.parent.clone(),
            role,
            execution: plan.execution,
            boot_source: source,
            assets,
            dtb_generated: role == BootDomainRole::ActiveChild
                && boot.is_some_and(|boot| boot.kernel.is_some() && boot.dtb.is_none()),
            runnable,
            reason,
        });
    }

    if !root_runnable {
        for domain in &domains {
            if !domain.path.is_root() && !domain.assets.is_empty() {
                warnings.push(format!(
                    "child '{}' declares boot assets but the root domain is not bootable; the boot path will not run",
                    domain.path.as_str()
                ));
            }
        }
    }

    Ok(BootAssetPlan { domains, warnings })
}

fn effective_boot<'a>(
    plan: &'a DomainPlan<'a>,
    root_boot: Option<&'a BootDesc>,
) -> (Option<&'a BootDesc>, Option<BootDescSource>) {
    if plan.path.is_root() {
        match root_boot {
            Some(boot) => (
                Some(boot),
                Some(if plan.domain.boot.is_some() {
                    BootDescSource::Domain
                } else {
                    BootDescSource::TopLevel
                }),
            ),
            None => (None, None),
        }
    } else {
        (
            plan.domain.boot.as_ref(),
            plan.domain.boot.as_ref().map(|_| BootDescSource::Domain),
        )
    }
}

fn plan_assets(boot: &BootDesc, dram_base: u64, manifest_dir: &Path) -> Vec<DomainBootAsset> {
    boot.assets()
        .into_iter()
        .filter(|asset| asset.path.is_some() || asset.addr.is_some())
        .map(|asset| {
            let resolved_path = asset.path.map(|path| resolve_path(manifest_dir, path));
            let addr = Some(
                asset
                    .addr
                    .unwrap_or_else(|| dram_base.saturating_add(default_offset(asset.kind))),
            );
            DomainBootAsset {
                kind: asset.kind,
                declared_path: asset.path.map(str::to_string),
                resolved_path,
                addr,
            }
        })
        .collect()
}

fn resolve_path(manifest_dir: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        manifest_dir.join(candidate)
    }
}

fn default_offset(kind: BootAssetKind) -> u64 {
    match kind {
        BootAssetKind::Firmware => DEFAULT_FIRMWARE_OFFSET,
        BootAssetKind::Kernel => DEFAULT_KERNEL_OFFSET,
        BootAssetKind::Initrd => DEFAULT_INITRD_OFFSET,
        BootAssetKind::Dtb => DEFAULT_DTB_OFFSET,
    }
}

/// DRAM base and size for a domain.
pub fn domain_dram(view: &DomainView<'_>) -> (u64, u64) {
    let Some(dram) = view.first_of_kind("rhetsim-mem-dram") else {
        return (DEFAULT_DRAM_BASE, DEFAULT_DRAM_SIZE);
    };
    let base = dram
        .config
        .get("base")
        .and_then(|value| value.as_u64())
        .unwrap_or(DEFAULT_DRAM_BASE);
    let size = dram
        .config
        .get("size")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            dram.config
                .get("size_mb")
                .and_then(|value| value.as_u64())
                .map(|mb| mb.saturating_mul(1024 * 1024))
        })
        .unwrap_or(DEFAULT_DRAM_SIZE);
    (base, size)
}

fn active_child_reason(
    plan: &DomainPlan<'_>,
    plans: &[DomainPlan<'_>],
    view: &DomainView<'_>,
    boot: Option<&BootDesc>,
    dram_base: u64,
    dram_size: u64,
) -> Option<String> {
    if plan.parent.as_ref() != Some(&DomainPath::root()) {
        return Some("active child boot requires a direct child of the root domain".to_string());
    }
    if plans
        .iter()
        .any(|other| other.parent.as_ref() == Some(&plan.path))
    {
        return Some("active child boot does not support nested child domains".to_string());
    }
    if !matches!(plan.execution, ExecutionBinding::Local(_)) {
        return Some(
            "active child boot requires a local execution scope; use execution = { local = \"deterministic\" }"
                .to_string(),
        );
    }
    let Some(boot) = boot else {
        return Some("active child has no [domains.boot] firmware".to_string());
    };
    if boot.firmware.as_deref().is_none_or(str::is_empty) {
        return Some("active child boot requires a firmware path".to_string());
    }
    for (kind, path) in [
        ("kernel", &boot.kernel),
        ("initrd", &boot.initrd),
        ("dtb", &boot.dtb),
    ] {
        if path.as_deref().is_some_and(str::is_empty) {
            return Some(format!("active child {kind} path is empty"));
        }
    }
    if boot.kernel.is_none() {
        if boot.kernel_addr.is_some() {
            return Some("active child kernel_addr requires a kernel".to_string());
        }
        if boot.initrd.is_some() || boot.initrd_addr.is_some() {
            return Some("active child initrd requires a kernel".to_string());
        }
        if boot.append.is_some() {
            return Some("active child append requires a kernel".to_string());
        }
    } else if boot.initrd_addr.is_some() && boot.initrd.is_none() {
        return Some("active child initrd_addr requires an initrd".to_string());
    }

    let units = view.units();
    let mut cpu = 0usize;
    let mut dram = 0usize;
    let mut clint = 0usize;
    let mut plic = 0usize;
    let mut uart = 0usize;
    for unit in units {
        match unit.kind.as_str() {
            "rhetsim-cpu-riscv" => cpu += 1,
            "rhetsim-mem-dram" => dram += 1,
            "rhetsim-intc-clint" => clint += 1,
            "rhetsim-intc-plic" => plic += 1,
            "rhetsim-io-uart" => uart += 1,
            other => {
                return Some(format!(
                    "active child boot does not support unit kind '{other}'"
                ));
            }
        }
        if unit.execution.is_some() {
            return Some(format!(
                "active child unit '{}' must not override execution",
                unit.id
            ));
        }
    }
    if cpu == 0 || (dram, clint, plic, uart) != (1, 1, 1, 1) {
        return Some(format!(
            "active child boot requires at least one CPU and exactly one DRAM/CLINT/PLIC/UART unit (found {cpu}/{dram}/{clint}/{plic}/{uart})"
        ));
    }
    let mut cpu_mem_base = None;
    for unit in view.units_of_kind("rhetsim-cpu-riscv") {
        let mem_base = unit
            .config
            .get("mem_base")
            .and_then(|value| value.as_u64())
            .unwrap_or(dram_base);
        match cpu_mem_base {
            None => cpu_mem_base = Some(mem_base),
            Some(existing) if existing != mem_base => {
                return Some(format!(
                    "active child CPU '{}' mem_base 0x{mem_base:x} differs from the first CPU mem_base 0x{existing:x}",
                    unit.id
                ));
            }
            Some(_) => {}
        }
    }
    let clint_unit = view
        .first_of_kind("rhetsim-intc-clint")
        .expect("unit counts were checked above");
    let num_harts = clint_unit
        .config
        .get("num_harts")
        .and_then(|value| value.as_u64())
        .unwrap_or(1);
    if num_harts < cpu as u64 {
        return Some(format!(
            "active child CLINT num_harts {num_harts} is smaller than the {cpu} CPU units"
        ));
    }
    let plic_unit = view
        .first_of_kind("rhetsim-intc-plic")
        .expect("unit counts were checked above");
    let num_contexts = plic_unit
        .config
        .get("num_contexts")
        .and_then(|value| value.as_u64())
        .unwrap_or(2);
    if num_contexts < (cpu as u64) * 2 {
        return Some(format!(
            "active child PLIC num_contexts {num_contexts} is smaller than 2 x {cpu} harts"
        ));
    }
    let mem_buses = view
        .buses()
        .iter()
        .filter(|bus| matches!(bus, BusDesc::Mem { .. }))
        .count();
    if mem_buses != 1 {
        return Some(format!(
            "active child boot requires exactly one memory bus (found {mem_buses})"
        ));
    }
    if let Some(bus) = view
        .buses()
        .iter()
        .find(|bus| !matches!(bus, BusDesc::Mem { .. } | BusDesc::Irq { .. }))
    {
        return Some(format!(
            "active child boot supports only memory and IRQ buses; found '{}' ({})",
            bus.id(),
            bus.kind_name()
        ));
    }
    for kind in [
        "rhetsim-mem-dram",
        "rhetsim-intc-clint",
        "rhetsim-intc-plic",
        "rhetsim-io-uart",
    ] {
        let unit = view
            .first_of_kind(kind)
            .expect("unit counts were checked above");
        if view.target_base(&unit.id).is_none() {
            return Some(format!(
                "active child unit '{}' has no memory target in the child memory bus",
                unit.id
            ));
        }
    }

    if boot.kernel.is_some() {
        let uart = view
            .first_of_kind("rhetsim-io-uart")
            .expect("unit counts were checked above");
        let uart_irq = view.irq_number(&uart.id).unwrap_or(10) as u64;
        let plic = view
            .first_of_kind("rhetsim-intc-plic")
            .expect("unit counts were checked above");
        let sources = plic
            .config
            .get("num_sources")
            .and_then(|value| value.as_u64())
            .unwrap_or(64);
        if uart_irq >= sources {
            return Some(format!(
                "active child UART IRQ {uart_irq} is outside PLIC sources 1..{sources}"
            ));
        }
    }

    let dram_end = dram_base.saturating_add(dram_size);
    if dram_size == 0 {
        return Some("active child DRAM size must be positive".to_string());
    }
    let mut assets = vec![("firmware", boot.firmware_addr.unwrap_or(dram_base))];
    if boot.kernel.is_some() {
        assets.push((
            "kernel",
            boot.kernel_addr
                .unwrap_or(dram_base.saturating_add(DEFAULT_KERNEL_OFFSET)),
        ));
        assets.push((
            "dtb",
            boot.dtb_addr
                .unwrap_or(dram_base.saturating_add(DEFAULT_DTB_OFFSET)),
        ));
    }
    if boot.initrd.is_some() {
        assets.push((
            "initrd",
            boot.initrd_addr
                .unwrap_or(dram_base.saturating_add(DEFAULT_INITRD_OFFSET)),
        ));
    }
    for (kind, addr) in assets {
        if addr < dram_base || addr >= dram_end {
            return Some(format!(
                "child {kind} address 0x{addr:x} is outside child DRAM 0x{dram_base:x}..0x{dram_end:x}"
            ));
        }
    }
    None
}
