//! F1.13 EM-1 adapter: fold an authored `soc`/`little`/`big` domain
//! description back into the K230 dual-core boot.
//!
//! The K230 is one RISC-V machine with a shared DRAM, CLINT and PLIC: its
//! little core runs Linux and its big core runs RT-Smart, and the vendor
//! IPCM/mailbox is the only cross-core data path. The authored v2 manifest
//! expresses that as root (`soc`) plus `little` and `big` execution domains
//! joined by a declarative channel; the runtime cannot execute them as
//! independent machines because they share the machine's devices.
//!
//! The adapter therefore folds at runtime:
//!
//! - root takes over the little domain's boot assets (the folded manifest is
//!   the one `boot_riscv_linux` sees);
//! - little/big lose their boot descriptions and become passive execution
//!   domains (the authored document still shows their Local scopes);
//! - the declarative channel and its power grant stay in place and are
//!   realized by the normal boundary/power path;
//! - the big-core firmware is carried by [`Em1Binding`] because
//!   `boot_riscv_linux` loads it outside the manifest command line.
//!
//! Folding happens on a clone used only by the runtime, so
//! `--print-expanded`, `--list-domains`, `--list-boundaries` and
//! `--list-power` keep describing the authored topology.

use rhetsim_component::{BoundaryKind, BoundarySideId, ExecutionBinding};
use rhetsim_manifest::{ExpandedManifest, ManifestDocument};
use std::path::{Path, PathBuf};

/// Root domain id required by the expanded schema.
const ROOT: &str = "root";
/// Little-core (Linux) execution domain.
const LITTLE: &str = "little";
/// Big-core (RT-Smart) execution domain.
const BIG: &str = "big";
/// Root CPU kind that makes this a K230-shaped machine.
const CPU_KIND: &str = "rhetsim-cpu-riscv";

/// Runtime binding produced by folding an EM-1 manifest.
#[derive(Debug, Clone)]
pub(crate) struct Em1Binding {
    /// Little-core execution domain.
    pub(crate) little: String,
    /// Big-core execution domain.
    pub(crate) big: String,
    /// Declared declarative channel id.
    pub(crate) boundary_id: String,
    /// Big-core firmware path resolved against the manifest directory.
    pub(crate) big_firmware: PathBuf,
    /// Big-core firmware load/entry address.
    pub(crate) big_addr: u64,
}

/// Fold `document` into the K230 runtime form and return the EM-1 binding.
///
/// Documents without a declarative channel between `little` and `big` are
/// returned unchanged; once that marker is present the rest of the EM-1
/// shape is required, so a partially authored document fails loudly instead
/// of silently booting the wrong topology.
pub(crate) fn fold(
    manifest_dir: &Path,
    document: &ManifestDocument,
) -> Result<(ManifestDocument, Option<Em1Binding>), String> {
    let ManifestDocument::Expanded(expanded) = document else {
        return Ok((document.clone(), None));
    };
    let (folded, binding) = fold_expanded(manifest_dir, expanded)?;
    Ok((ManifestDocument::Expanded(folded), binding))
}

/// A declared channel that carries only the relationship, lifecycle and
/// power state (F1.13 declarative channel).
fn is_declarative(boundary: &rhetsim_manifest::BoundaryDesc) -> bool {
    boundary.kind == BoundaryKind::Channel && boundary.declarative
}

fn fold_expanded(
    manifest_dir: &Path,
    expanded: &ExpandedManifest,
) -> Result<(ExpandedManifest, Option<Em1Binding>), String> {
    let declarative: Vec<_> = expanded
        .boundaries
        .iter()
        .filter(|boundary| is_declarative(boundary))
        .collect();
    let pairs: Vec<_> = declarative
        .iter()
        .copied()
        .filter(|boundary| {
            let domains: Vec<&str> = boundary
                .sides
                .iter()
                .map(|side| side.domain.as_str())
                .collect();
            domains == [LITTLE, BIG] || domains == [BIG, LITTLE]
        })
        .collect();
    if pairs.is_empty() {
        return Ok((expanded.clone(), None));
    }
    if pairs.len() > 1 {
        return Err(
            "EM-1 manifest declares more than one declarative channel between 'little' and 'big'"
                .to_string(),
        );
    }
    let boundary = pairs[0];
    let [side_a, side_b] = boundary.sides.as_slice() else {
        return Err(format!(
            "EM-1 boundary '{}' must declare exactly two sides",
            boundary.id
        ));
    };
    if side_a.domain != LITTLE || side_b.domain != BIG {
        return Err(format!(
            "EM-1 boundary '{}' requires side a = 'little' and side b = 'big'",
            boundary.id
        ));
    }

    let root = expanded
        .domains
        .iter()
        .find(|domain| domain.parent.is_none())
        .ok_or_else(|| "EM-1 manifest has no root domain".to_string())?;
    if root.id != ROOT {
        return Err(format!(
            "EM-1 root domain must be '{ROOT}', found '{}'",
            root.id
        ));
    }
    if !expanded.boot.is_empty() || root.boot.is_some() {
        return Err(
            "EM-1 requires the boot assets to live on 'little'; remove the top-level [boot] and root [domains.boot] tables"
                .to_string(),
        );
    }
    if !root.units.iter().any(|unit| unit.kind == CPU_KIND) {
        return Err(format!(
            "EM-1 root domain '{ROOT}' requires a {CPU_KIND} unit"
        ));
    }

    let little = em1_domain(expanded, LITTLE)?;
    let big = em1_domain(expanded, BIG)?;
    for domain in [little, big] {
        if !matches!(&domain.execution, ExecutionBinding::Local(_)) {
            return Err(format!(
                "EM-1 domain '{}' requires execution = {{ local = \"...\" }}",
                domain.id
            ));
        }
        if !domain.units.is_empty() {
            return Err(format!(
                "EM-1 domain '{}' is an execution domain and must not contain units; the machine's units live in '{ROOT}'",
                domain.id
            ));
        }
    }

    let little_boot = little
        .boot
        .clone()
        .ok_or_else(|| "EM-1 domain 'little' requires [domains.boot]".to_string())?;
    for (name, value) in [
        ("firmware", little_boot.firmware.as_ref()),
        ("kernel", little_boot.kernel.as_ref()),
        ("dtb", little_boot.dtb.as_ref()),
    ] {
        if value.is_none() {
            return Err(format!("EM-1 domain 'little' boot requires '{name}'"));
        }
    }
    let big_boot = big
        .boot
        .clone()
        .ok_or_else(|| "EM-1 domain 'big' requires [domains.boot]".to_string())?;
    let big_firmware = big_boot
        .firmware
        .clone()
        .ok_or_else(|| "EM-1 domain 'big' boot requires 'firmware'".to_string())?;
    let big_addr = big_boot.firmware_addr.ok_or_else(|| {
        "EM-1 domain 'big' boot requires 'firmware_addr' (the big-core load address)".to_string()
    })?;

    if !expanded.power_grants.iter().any(|grant| {
        grant.boundary == boundary.id && grant.side == BoundarySideId::A && grant.target == BIG
    }) {
        return Err(format!(
            "EM-1 requires a power grant on boundary '{}' side a targeting '{BIG}'",
            boundary.id
        ));
    }

    let big_firmware = {
        let path = PathBuf::from(big_firmware);
        if path.is_absolute() {
            path
        } else {
            manifest_dir.join(path)
        }
    };

    let mut folded = expanded.clone();
    let root = folded
        .domains
        .iter_mut()
        .find(|domain| domain.parent.is_none())
        .expect("root domain was checked above");
    root.boot = Some(little_boot);
    for id in [LITTLE, BIG] {
        let domain = folded
            .domains
            .iter_mut()
            .find(|domain| domain.id == id)
            .expect("EM-1 domain was checked above");
        domain.boot = None;
        domain.execution = ExecutionBinding::Passive;
    }

    let binding = Em1Binding {
        little: LITTLE.to_string(),
        big: BIG.to_string(),
        boundary_id: boundary.id.clone(),
        big_firmware,
        big_addr,
    };
    Ok((folded, Some(binding)))
}

fn em1_domain<'a>(
    expanded: &'a ExpandedManifest,
    id: &str,
) -> Result<&'a rhetsim_manifest::DomainDesc, String> {
    let domain = expanded
        .domains
        .iter()
        .find(|domain| domain.id == id)
        .ok_or_else(|| format!("EM-1 manifest has no '{id}' domain"))?;
    if domain.parent.as_deref() != Some(ROOT) {
        return Err(format!(
            "EM-1 domain '{id}' must be a direct child of '{ROOT}'"
        ));
    }
    Ok(domain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::loader::load_document_from_str;

    const EM1: &str = r#"
schema_version = 2
name = "em1"

[[domains]]
id = "root"

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-riscv"

[[domains]]
id = "little"
parent = "root"
execution = { local = "deterministic" }

[domains.boot]
firmware = "fw_jump.bin"
firmware_addr = 0x0
kernel = "Image"
kernel_addr = 0x200000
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

    fn expanded(text: &str) -> ManifestDocument {
        load_document_from_str(text)
            .expect("parse manifest")
            .document
    }

    fn folded(text: &str) -> (ExpandedManifest, Em1Binding) {
        let (document, binding) =
            fold(Path::new("/instances/k230/bin"), &expanded(text)).expect("fold");
        let ManifestDocument::Expanded(expanded) = document else {
            panic!("expected expanded manifest");
        };
        (expanded, binding.expect("EM-1 binding"))
    }

    fn domain<'a>(expanded: &'a ExpandedManifest, id: &str) -> &'a rhetsim_manifest::DomainDesc {
        expanded
            .domains
            .iter()
            .find(|domain| domain.id == id)
            .unwrap_or_else(|| panic!("missing domain {id}"))
    }

    #[test]
    fn folds_little_boot_into_root_and_clears_execution_domains() {
        let (expanded, binding) = folded(EM1);
        assert_eq!(binding.little, "little");
        assert_eq!(binding.big, "big");
        assert_eq!(binding.boundary_id, "ipcm0");
        assert_eq!(binding.big_addr, 0x200000);
        assert_eq!(
            binding.big_firmware,
            PathBuf::from("/instances/k230/bin/big-core-fw_payload.bin")
        );

        let root = domain(&expanded, "root");
        let boot = root.boot.as_ref().expect("root boot from little");
        assert_eq!(boot.firmware.as_deref(), Some("fw_jump.bin"));
        assert_eq!(boot.kernel.as_deref(), Some("Image"));
        assert_eq!(boot.dtb.as_deref(), Some("k230.dtb"));
        assert!(expanded.boot.is_empty());

        for id in ["little", "big"] {
            let domain = domain(&expanded, id);
            assert!(domain.boot.is_none());
            assert_eq!(domain.execution, ExecutionBinding::Passive);
        }
        // The authored channel and grant survive the fold.
        assert_eq!(expanded.boundaries.len(), 1);
        assert!(expanded.boundaries[0].declarative);
        assert_eq!(expanded.power_grants.len(), 1);
    }

    #[test]
    fn keeps_absolute_big_firmware_paths() {
        let text = EM1.replace(
            "firmware = \"big-core-fw_payload.bin\"",
            "firmware = \"/opt/k230/big-core-fw_payload.bin\"",
        );
        let (_, binding) = folded(&text);
        assert_eq!(
            binding.big_firmware,
            PathBuf::from("/opt/k230/big-core-fw_payload.bin")
        );
    }

    #[test]
    fn plain_documents_are_returned_unchanged() {
        let text = r#"
schema_version = 2
name = "plain"

[[domains]]
id = "root"
"#;
        let (document, binding) = fold(Path::new("."), &expanded(text)).expect("fold plain");
        assert!(binding.is_none());
        let ManifestDocument::Expanded(document) = document else {
            panic!("expected expanded");
        };
        assert_eq!(document.name, "plain");
    }

    #[test]
    fn rejects_little_boot_on_the_root_authority() {
        let text = EM1.replace(
            "[[domains]]\nid = \"root\"",
            "[[domains]]\nid = \"root\"\n\n[domains.boot]\nfirmware = \"root.bin\"",
        );
        let error = fold(Path::new("."), &expanded(&text)).expect_err("dual boot");
        assert!(error.contains("remove the top-level [boot]"), "{error}");
    }

    #[test]
    fn rejects_missing_little_boot_assets() {
        let text = EM1.replace("kernel = \"Image\"\n", "");
        let error = fold(Path::new("."), &expanded(&text)).expect_err("missing kernel");
        assert!(error.contains("little' boot requires 'kernel'"), "{error}");
    }

    #[test]
    fn rejects_execution_domains_with_units() {
        let text = EM1.replace(
            "[[domains]]\nid = \"big\"\nparent = \"root\"\nexecution = { local = \"deterministic\" }",
            "[[domains]]\nid = \"big\"\nparent = \"root\"\nexecution = { local = \"deterministic\" }\n\n[[domains.units]]\nid = \"uart9\"\nkind = \"rhetsim-io-uart\"",
        );
        let error = fold(Path::new("."), &expanded(&text)).expect_err("units");
        assert!(error.contains("must not contain units"), "{error}");
    }

    #[test]
    fn rejects_missing_power_grant() {
        let text = EM1.replace(
            "[[power_grants]]\nboundary = \"ipcm0\"\nside = \"a\"\ntarget = \"big\"\nactions = [\"off\", \"on\"]",
            "",
        );
        let error = fold(Path::new("."), &expanded(&text)).expect_err("grant");
        assert!(error.contains("requires a power grant"), "{error}");
    }

    #[test]
    fn rejects_unknown_big_firmware_address() {
        let text = EM1.replace(
            "firmware_addr = 0x200000\n\n[[boundaries]]",
            "\n[[boundaries]]",
        );
        let error = fold(Path::new("."), &expanded(&text)).expect_err("address");
        assert!(error.contains("firmware_addr"), "{error}");
    }
}
