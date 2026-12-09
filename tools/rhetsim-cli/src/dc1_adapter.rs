//! F1.12 DC-1 adapter: fold an authored v2 host/DPU domain description back
//! into the existing `riscv_soc*` attach configuration.
//!
//! The adapter is deliberately one-way: the manifest stays the contract
//! (domains, `pcie_function` boundary, Local scope), while the x86 PCI host
//! keeps owning config space, BARs, MSI-X and DMA internally. Folding happens
//! on a clone used only by the runtime builder, so `--print-expanded` still
//! shows the authored document.

use rhetsim_component::registry::DomainPath;
use rhetsim_component::{BoundaryKind, ExecutionBinding};
use rhetsim_core::unit::UnitId;
use rhetsim_manifest::{ExpandedManifest, ManifestDocument};
use serde_json::json;

/// Adapter-owned unit kind used by the DC-1 child domain.
const ADAPTER_KIND: &str = "rhetsim-accel-dpu";
/// Host CPU unit kind.
const HOST_KIND: &str = "rhetsim-cpu-x86";

/// Runtime binding produced by folding a DC-1 manifest.
#[derive(Debug, Clone)]
pub(crate) struct Dc1Binding {
    /// Adapter-owned child domain.
    pub(crate) dpu: DomainPath,
    /// Declared `pcie_function` boundary id.
    pub(crate) boundary_id: String,
    /// Root x86 CPU unit that carries the attached endpoint.
    pub(crate) host_unit: UnitId,
}

/// Fold `document` into the runtime form and return the DC-1 binding, if the
/// document describes the DC-1 topology. Documents without a
/// `pcie_function` boundary are returned unchanged.
pub(crate) fn fold(
    document: &ManifestDocument,
) -> Result<(ManifestDocument, Option<Dc1Binding>), String> {
    let ManifestDocument::Expanded(expanded) = document else {
        return Ok((document.clone(), None));
    };
    let (folded, binding) = fold_expanded(expanded)?;
    Ok((ManifestDocument::Expanded(folded), binding))
}

fn fold_expanded(
    expanded: &ExpandedManifest,
) -> Result<(ExpandedManifest, Option<Dc1Binding>), String> {
    let pcie: Vec<_> = expanded
        .boundaries
        .iter()
        .filter(|boundary| boundary.kind == BoundaryKind::PcieFunction)
        .collect();
    if pcie.is_empty() {
        return Ok((expanded.clone(), None));
    }
    if pcie.len() > 1 {
        return Err("DC-1 manifest declares more than one pcie_function boundary".to_string());
    }
    let boundary = pcie[0];
    if !boundary.owner.is_composite() {
        return Err(format!(
            "DC-1 boundary '{}' requires owner = \"composite\"",
            boundary.id
        ));
    }
    let [side_a, side_b] = boundary.sides.as_slice() else {
        return Err(format!(
            "DC-1 boundary '{}' must declare exactly two sides",
            boundary.id
        ));
    };
    if side_a.domain != "root" || side_b.domain == "root" {
        return Err(format!(
            "DC-1 boundary '{}' requires side a = root and side b = a child domain",
            boundary.id
        ));
    }
    let dpu_id = side_b.domain.clone();

    let root = expanded
        .domains
        .iter()
        .find(|domain| domain.id == "root")
        .ok_or_else(|| "DC-1 manifest has no root domain".to_string())?;
    let dpu = expanded
        .domains
        .iter()
        .find(|domain| domain.id == dpu_id)
        .ok_or_else(|| format!("boundary '{}' names unknown domain '{dpu_id}'", boundary.id))?;
    let has_host = root.units.iter().any(|unit| unit.kind == HOST_KIND);
    let has_adapter = dpu.units.iter().any(|unit| unit.kind == ADAPTER_KIND);
    match (has_host, has_adapter) {
        (false, false) => {
            // A heterogeneous boundary that is not the DC-1 host/DPU pair
            // (for example a DC-2 AP/composite topology) keeps its authored
            // form; the generic realizer owns it.
            return Ok((expanded.clone(), None));
        }
        (false, true) => {
            return Err(format!(
                "domain '{dpu_id}' contains a {ADAPTER_KIND} unit but the root domain has no \
                 {HOST_KIND} unit; remove the pcie_function boundary or add the x86 host"
            ));
        }
        (true, false) => {
            return Err(format!(
                "the root domain contains a {HOST_KIND} unit but child domain '{dpu_id}' has no \
                 {ADAPTER_KIND} unit; remove the pcie_function boundary or add the DPU adapter"
            ));
        }
        (true, true) => {}
    }
    let hosts: Vec<_> = root
        .units
        .iter()
        .filter(|unit| unit.kind == HOST_KIND)
        .collect();
    let host = match hosts.as_slice() {
        [host] => *host,
        _ => {
            return Err(
                "DC-1 requires exactly one rhetsim-cpu-x86 unit in the root domain".to_string(),
            );
        }
    };
    if host.config.get("riscv_soc").is_some() {
        return Err(format!(
            "DC-1 host unit '{}' already declares riscv_soc; remove the inline DPU config",
            host.id
        ));
    }

    if dpu.parent.as_deref() != Some("root") {
        return Err(format!(
            "DC-1 domain '{dpu_id}' must be a direct child of root"
        ));
    }
    if !matches!(dpu.execution, ExecutionBinding::Local(_)) {
        return Err(format!(
            "DC-1 domain '{dpu_id}' requires execution = {{ local = \"...\" }}"
        ));
    }
    let adapters: Vec<_> = dpu
        .units
        .iter()
        .filter(|unit| unit.kind == ADAPTER_KIND)
        .collect();
    let adapter = match adapters.as_slice() {
        [adapter] => *adapter,
        _ => {
            return Err(format!(
                "DC-1 domain '{dpu_id}' requires exactly one {ADAPTER_KIND} unit"
            ));
        }
    };
    let config = adapter
        .config
        .as_object()
        .ok_or_else(|| format!("DC-1 adapter unit '{}' requires a config table", adapter.id))?;
    const MAPPING: [(&str, &str); 9] = [
        ("inner_os", "riscv_soc_inner_os"),
        ("inner_uart_log", "riscv_soc_inner_uart_log"),
        ("inner_uart_input", "riscv_soc_inner_uart_input"),
        ("firmware", "riscv_soc_firmware"),
        ("virtio_inner", "riscv_soc_virtio_inner"),
        ("virtio_blk", "riscv_soc_virtio_blk"),
        ("iommu", "riscv_soc_iommu"),
        ("vdpa", "riscv_soc_vdpa"),
        ("vf_net", "riscv_soc_vf_net"),
    ];
    for key in config.keys() {
        if !MAPPING.iter().any(|(source, _)| source == key) {
            return Err(format!(
                "DC-1 adapter unit '{}' has unknown config key '{key}'",
                adapter.id
            ));
        }
    }

    let mut folded = expanded.clone();
    let root = folded
        .domains
        .iter_mut()
        .find(|domain| domain.id == "root")
        .expect("root domain was checked above");
    let host = root
        .units
        .iter_mut()
        .find(|unit| unit.id == host.id)
        .expect("host unit was checked above");
    if !host.config.is_object() {
        host.config = json!({});
    }
    let host_config = host
        .config
        .as_object_mut()
        .expect("host config was normalized above");
    host_config.insert("riscv_soc".to_string(), json!(true));
    host_config.insert("riscv_soc_flr_boundary".to_string(), json!(boundary.id));
    for (source, target) in MAPPING {
        if let Some(value) = config.get(source) {
            host_config.insert(target.to_string(), value.clone());
        }
    }

    let binding = Dc1Binding {
        dpu: DomainPath::new(dpu_id),
        boundary_id: boundary.id.clone(),
        host_unit: UnitId::new(host.id.clone()),
    };
    Ok((folded, Some(binding)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_manifest::loader::load_document_from_str;

    const DC1: &str = r#"
schema_version = 2
name = "dc1"

[[domains]]
id = "root"
execution = { local = "host_driven" }

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-x86"
[domains.units.config]
firmware = "/img/OVMF.fd"

[[domains]]
id = "dpu"
parent = "root"
execution = { local = "free_running" }

[[domains.units]]
id = "soc0"
kind = "rhetsim-accel-dpu"
[domains.units.config]
inner_os = "../inner-os/m5d"
inner_uart_log = "logs/inner-uart.log"
inner_uart_input = "run/inner-uart.in"
virtio_inner = true
virtio_blk = true

[[boundaries]]
id = "dpu-pf"
kind = "pcie_function"
owner = "composite"

[[boundaries.sides]]
domain = "root"
view = "cpu0"

[[boundaries.sides]]
domain = "dpu"
view = "soc0"
"#;

    fn expanded(text: &str) -> ManifestDocument {
        load_document_from_str(text)
            .expect("parse manifest")
            .document
    }

    fn host_config(document: &ManifestDocument) -> &serde_json::Value {
        let ManifestDocument::Expanded(expanded) = document else {
            panic!("expected expanded manifest");
        };
        &expanded
            .domains
            .iter()
            .find(|domain| domain.id == "root")
            .expect("root")
            .units
            .iter()
            .find(|unit| unit.id == "cpu0")
            .expect("cpu0")
            .config
    }

    #[test]
    fn folds_adapter_config_into_the_host_unit() {
        let authored = expanded(DC1);
        let (folded, binding) = fold(&authored).expect("fold");
        let binding = binding.expect("DC-1 binding");
        assert_eq!(binding.dpu.as_str(), "dpu");
        assert_eq!(binding.boundary_id, "dpu-pf");
        assert_eq!(binding.host_unit.as_str(), "cpu0");

        let config = host_config(&folded);
        assert_eq!(config["riscv_soc"], json!(true));
        assert_eq!(config["riscv_soc_inner_os"], json!("../inner-os/m5d"));
        assert_eq!(
            config["riscv_soc_inner_uart_log"],
            json!("logs/inner-uart.log")
        );
        assert_eq!(
            config["riscv_soc_inner_uart_input"],
            json!("run/inner-uart.in")
        );
        assert_eq!(config["riscv_soc_virtio_inner"], json!(true));
        assert_eq!(config["riscv_soc_virtio_blk"], json!(true));
        assert_eq!(config["riscv_soc_flr_boundary"], json!("dpu-pf"));
        assert!(host_config(&authored).get("riscv_soc").is_none());
    }

    #[test]
    fn rejects_unknown_adapter_config_keys() {
        let text = DC1.replace("virtio_blk = true", "virtio_blk = true\nbogus = 1");
        let error = fold(&expanded(&text)).expect_err("unknown key");
        assert!(error.contains("unknown config key 'bogus'"), "{error}");
    }

    #[test]
    fn rejects_inline_riscv_soc_on_the_host_unit() {
        let text = DC1.replace(
            "firmware = \"/img/OVMF.fd\"",
            "firmware = \"/img/OVMF.fd\"\nriscv_soc = true",
        );
        let error = fold(&expanded(&text)).expect_err("inline riscv_soc");
        assert!(error.contains("already declares riscv_soc"), "{error}");
    }

    const DC2_ARM: &str = r#"
schema_version = 2
name = "dc2"

[[domains]]
id = "root"
execution = { local = "host_driven" }

[[domains.units]]
id = "cpu0"
kind = "rhetsim-cpu-arm"

[[domains]]
id = "accel0"
parent = "root"
execution = { local = "free_running" }

[[domains.units]]
id = "npu0"
kind = "rhetsim-accel-npu"

[[boundaries]]
id = "accel0.pf"
kind = "pcie_function"
owner = "composite"

[[boundaries.sides]]
domain = "root"
view = "cpu0"

[[boundaries.sides]]
domain = "accel0"
view = "npu0"
"#;

    #[test]
    fn non_dc1_pcie_function_is_returned_unchanged() {
        let authored = expanded(DC2_ARM);
        let (folded, binding) = fold(&authored).expect("fold");
        assert!(binding.is_none(), "DC-2 ARM is not the DC-1 topology");
        assert!(host_config(&folded).get("riscv_soc").is_none());
    }

    #[test]
    fn pcie_function_with_only_a_host_reports_an_actionable_error() {
        let text = DC1.replace(
            "kind = \"rhetsim-accel-dpu\"",
            "kind = \"rhetsim-accel-npu\"",
        );
        let error = fold(&expanded(&text)).expect_err("half a DC-1 topology");
        assert!(error.contains("has no"), "{error}");
        assert!(error.contains("rhetsim-accel-dpu"), "{error}");
    }

    #[test]
    fn pcie_function_with_only_an_adapter_reports_an_actionable_error() {
        let text = DC2_ARM.replace(
            "kind = \"rhetsim-accel-npu\"",
            "kind = \"rhetsim-accel-dpu\"",
        );
        let error = fold(&expanded(&text)).expect_err("half a DC-1 topology");
        assert!(error.contains("no rhetsim-cpu-x86"), "{error}");
    }

    #[test]
    fn plain_v2_documents_are_returned_unchanged() {
        let text = r#"
schema_version = 2
name = "plain"

[[domains]]
id = "root"
"#;
        let (folded, binding) = fold(&expanded(text)).expect("fold");
        assert!(binding.is_none());
        let ManifestDocument::Expanded(folded) = folded else {
            panic!("expected expanded");
        };
        assert_eq!(folded.name, "plain");
        assert_eq!(folded.domains.len(), 1);
    }
}
