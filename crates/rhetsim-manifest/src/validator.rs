//! Validator — static manifest validation.
//!
//! Flat manifests are checked for duplicate ids, dangling bus/IRQ references
//! and overlapping memory maps. Layered manifests additionally check that the
//! CPU profile declared by the SoC matches every CPU unit, and that the ISA it
//! declares matches the `riscv,isa` property of the board DTB (or DTS).

use crate::dtb;
use crate::expander::Expander;
use crate::layers::ResolvedLayers;
use crate::manifest::{BusDesc, Manifest, UnitDesc};
use rhetsim_core::error::OmniResult;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Default)]
pub struct ValidationReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

pub struct Validator;

impl Default for Validator {
    fn default() -> Self {
        Self::new()
    }
}

impl Validator {
    pub fn new() -> Self {
        Self
    }

    pub fn validate(&self, manifest: &Manifest) -> OmniResult<ValidationReport> {
        let mut report = ValidationReport::default();

        if manifest.name.is_empty() {
            report.errors.push("manifest.name is empty".into());
        }
        if manifest.units.is_empty() {
            report.warnings.push("manifest.units is empty".into());
        }

        self.check_duplicates(manifest, &mut report)?;
        let ids = unit_ids(manifest);
        let templates: HashSet<&str> = manifest
            .templates
            .iter()
            .map(|unit| unit.id.as_str())
            .collect();
        self.check_references(manifest, &ids, &templates, &mut report);
        self.check_addresses(manifest, &mut report);

        Ok(report)
    }

    /// Validate a layered composition: the structural checks plus SoC profile
    /// and DTB ISA consistency.
    pub fn validate_layered(&self, resolved: &ResolvedLayers) -> OmniResult<ValidationReport> {
        let mut report = self.validate(&resolved.manifest)?;
        self.check_layer_consistency(resolved, &mut report);
        Ok(report)
    }

    fn check_duplicates(
        &self,
        manifest: &Manifest,
        report: &mut ValidationReport,
    ) -> OmniResult<()> {
        let expanded = Expander::new().expand(manifest)?;
        let mut unit_seen = HashSet::new();
        for unit in &expanded.units {
            if !unit_seen.insert(unit.id.clone()) {
                report
                    .errors
                    .push(format!("duplicate unit id '{}'", unit.id));
            }
        }

        let mut sub_seen = HashSet::new();
        for unit in &manifest.units {
            for child in &unit.sub_units {
                check_sub_unit_ids(child, &unit.id, &mut sub_seen, report);
            }
        }

        let mut bus_seen = HashSet::new();
        for bus in &manifest.buses {
            if !bus_seen.insert(bus.id().to_string()) {
                report
                    .errors
                    .push(format!("duplicate bus id '{}'", bus.id()));
            }
        }

        let mut template_seen = HashSet::new();
        for template in &manifest.templates {
            if !template_seen.insert(template.id.clone()) {
                report
                    .errors
                    .push(format!("duplicate template id '{}'", template.id));
            }
        }
        Ok(())
    }

    fn check_references(
        &self,
        manifest: &Manifest,
        ids: &HashSet<String>,
        templates: &HashSet<&str>,
        report: &mut ValidationReport,
    ) {
        for unit in &manifest.units {
            check_unit_references(unit, ids, templates, report);
        }

        for bus in &manifest.buses {
            match bus {
                BusDesc::Mem {
                    id,
                    initiators,
                    targets,
                    ..
                } => {
                    for initiator in initiators {
                        if !ids.contains(initiator) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown initiator '{initiator}'"
                            ));
                        }
                    }
                    for target in targets {
                        if !ids.contains(&target.unit) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown target unit '{}'",
                                target.unit
                            ));
                        }
                    }
                }
                BusDesc::Irq { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "from", &connection.from, ids, report);
                        check_signal_ref(id, "to", &connection.to, ids, report);
                    }
                }
                BusDesc::Data {
                    id,
                    producers,
                    consumers,
                } => {
                    for producer in producers {
                        if !ids.contains(producer) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown producer '{producer}'"
                            ));
                        }
                    }
                    for consumer in consumers {
                        if !ids.contains(consumer) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown consumer '{consumer}'"
                            ));
                        }
                    }
                }
                BusDesc::Sync {
                    id, participants, ..
                } => {
                    for participant in participants {
                        if !ids.contains(participant) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown participant '{participant}'"
                            ));
                        }
                    }
                }
                BusDesc::Pcie {
                    id,
                    root_complex,
                    endpoints,
                } => {
                    if !ids.contains(root_complex) {
                        report.errors.push(format!(
                            "bus '{id}' references unknown root complex '{root_complex}'"
                        ));
                    }
                    for endpoint in endpoints {
                        if !ids.contains(&endpoint.unit) {
                            report.errors.push(format!(
                                "bus '{id}' references unknown endpoint unit '{}'",
                                endpoint.unit
                            ));
                        }
                    }
                }
                BusDesc::Reset { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "from", &connection.from, ids, report);
                        check_signal_ref(id, "to", &connection.to, ids, report);
                    }
                }
                BusDesc::Power { id, connections } => {
                    for connection in connections {
                        check_signal_ref(id, "controller", &connection.controller, ids, report);
                        check_signal_ref(id, "target", &connection.target, ids, report);
                    }
                }
                BusDesc::Interconnect { id, nodes, .. } => {
                    for node in nodes {
                        if !ids.contains(node) {
                            report
                                .errors
                                .push(format!("bus '{id}' references unknown node '{node}'"));
                        }
                    }
                }
            }
        }
    }

    fn check_addresses(&self, manifest: &Manifest, report: &mut ValidationReport) {
        let units: HashMap<&str, &UnitDesc> = manifest
            .units
            .iter()
            .map(|unit| (unit.id.as_str(), unit))
            .collect();

        for bus in &manifest.buses {
            let BusDesc::Mem {
                id,
                overlap,
                targets,
                ..
            } = bus
            else {
                continue;
            };
            if *overlap {
                continue;
            }

            let mut ranges: Vec<(u64, u64, &str)> = Vec::new();
            for target in targets {
                let size = target.size.or_else(|| {
                    units
                        .get(target.unit.as_str())
                        .and_then(|unit| unit_size(unit))
                });
                let Some(size) = size else {
                    report.warnings.push(format!(
                        "bus '{id}': address range for target '{}' is unknown; overlap not checked",
                        target.unit
                    ));
                    continue;
                };
                let Some(end) = target.base.checked_add(size) else {
                    report.errors.push(format!(
                        "bus '{id}': target '{}' address overflows u64",
                        target.unit
                    ));
                    continue;
                };
                ranges.push((target.base, end, target.unit.as_str()));
            }

            ranges.sort_by_key(|range| range.0);
            for pair in ranges.windows(2) {
                let (start_a, end_a, unit_a) = pair[0];
                let (start_b, _, unit_b) = pair[1];
                if end_a > start_b {
                    report.errors.push(format!(
                        "bus '{id}': targets '{unit_a}' [0x{start_a:x}..0x{end_a:x}) and \
                         '{unit_b}' [0x{start_b:x}..) overlap"
                    ));
                }
            }
        }
    }

    fn check_layer_consistency(&self, resolved: &ResolvedLayers, report: &mut ValidationReport) {
        if let Some(profile) = &resolved.cpu_profile {
            for unit in &resolved.manifest.units {
                if unit.kind != "rhetsim-cpu-riscv" {
                    continue;
                }
                match unit.config.get("cpu_type").and_then(|value| value.as_str()) {
                    Some(cpu_type) if cpu_type != profile => report.errors.push(format!(
                        "unit '{}' uses cpu_type '{cpu_type}' but the SoC declares '{profile}'",
                        unit.id
                    )),
                    None => report.warnings.push(format!(
                        "unit '{}' does not declare cpu_type; cannot verify profile '{profile}'",
                        unit.id
                    )),
                    _ => {}
                }
            }
        }

        let Some(declared) = &resolved.isa else {
            report.warnings.push(
                "layered manifest does not declare a SoC ISA; DTB consistency not checked".into(),
            );
            return;
        };
        let actual = match board_isa(resolved) {
            Ok(Some(values)) => values,
            Ok(None) => {
                report
                    .warnings
                    .push("no board DTB or DTS is available; ISA consistency not checked".into());
                return;
            }
            Err(error) => {
                report.errors.push(error);
                return;
            }
        };
        let actual = match normalize_isa_list(&actual) {
            Ok(set) => set,
            Err(error) => {
                report.errors.push(error);
                return;
            }
        };
        let declared = normalize_isa(declared);
        let missing: BTreeSet<_> = declared.difference(&actual).cloned().collect();
        let extra: BTreeSet<_> = actual.difference(&declared).cloned().collect();
        if !missing.is_empty() || !extra.is_empty() {
            report.errors.push(format!(
                "SoC ISA does not match the board DTB: declared [{}], DTB [{}] (missing: [{}], extra: [{}])",
                join(&declared),
                join(&actual),
                join(&missing),
                join(&extra)
            ));
        }
    }
}

fn check_sub_unit_ids(
    unit: &UnitDesc,
    prefix: &str,
    seen: &mut HashSet<String>,
    report: &mut ValidationReport,
) {
    let path = format!("{prefix}.{}", unit.id);
    if !seen.insert(path.clone()) {
        report
            .errors
            .push(format!("duplicate sub-unit id '{path}'"));
    }
    for child in &unit.sub_units {
        check_sub_unit_ids(child, &path, seen, report);
    }
}

fn check_unit_references(
    unit: &UnitDesc,
    ids: &HashSet<String>,
    templates: &HashSet<&str>,
    report: &mut ValidationReport,
) {
    for dependency in &unit.depends_on {
        if !ids.contains(dependency) {
            report.errors.push(format!(
                "unit '{}' depends on unknown unit '{dependency}'",
                unit.id
            ));
        }
    }
    if let Some(template) = &unit.template {
        if !templates.contains(template.as_str()) {
            report.errors.push(format!(
                "unit '{}' references unknown template '{template}'",
                unit.id
            ));
        }
    }
    for child in &unit.sub_units {
        check_unit_references(child, ids, templates, report);
    }
}

fn check_signal_ref(
    bus: &str,
    field: &str,
    reference: &str,
    ids: &HashSet<String>,
    report: &mut ValidationReport,
) {
    if !reference_exists(reference, ids) {
        report.errors.push(format!(
            "bus '{bus}' references unknown unit '{reference}' in {field}"
        ));
    }
}

/// Accept plain unit ids, dotted paths and signal suffixes such as
/// `soc.uart.tx` or `host.pcie-rc.perst#`.
fn reference_exists(reference: &str, ids: &HashSet<String>) -> bool {
    if ids.contains(reference) {
        return true;
    }
    let trimmed = reference.trim_end_matches('#');
    if ids.contains(trimmed) {
        return true;
    }

    let mut prefix = String::new();
    for part in reference.split(['.', '#']) {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(part);
        if ids.contains(&prefix) {
            return true;
        }
    }

    reference
        .split(['.', '#'])
        .next_back()
        .map(|leaf| ids.contains(leaf))
        .unwrap_or(false)
}

fn unit_ids(manifest: &Manifest) -> HashSet<String> {
    let mut ids = HashSet::new();
    collect_unit_ids(&manifest.units, "", &mut ids);
    if let Ok(expanded) = Expander::new().expand(manifest) {
        for unit in &expanded.units {
            ids.insert(unit.id.clone());
        }
    }
    ids
}

fn collect_unit_ids(units: &[UnitDesc], prefix: &str, ids: &mut HashSet<String>) {
    for unit in units {
        let path = if prefix.is_empty() {
            unit.id.clone()
        } else {
            format!("{prefix}.{}", unit.id)
        };
        ids.insert(path.clone());
        ids.insert(unit.id.clone());
        collect_unit_ids(&unit.sub_units, &path, ids);
    }
}

fn unit_size(unit: &UnitDesc) -> Option<u64> {
    match unit.kind.as_str() {
        "rhetsim-mem-dram" | "rhetsim-mem-sram" | "rhetsim-mem-gddr" => {
            if let Some(size) = unit.config.get("size").and_then(|value| value.as_u64()) {
                Some(size)
            } else {
                unit.config
                    .get("size_mb")
                    .and_then(|value| value.as_u64())
                    .and_then(|mb| mb.checked_mul(1024 * 1024))
            }
        }
        _ => None,
    }
}

fn board_isa(resolved: &ResolvedLayers) -> Result<Option<Vec<String>>, String> {
    if let Some(dtb) = &resolved.machine.boot.dtb {
        let path = resolved.base_dir.join(dtb);
        return dtb::read_cpu_isa_file(&path).map(Some);
    }
    if let Some(dts) = &resolved.board.dts {
        let path = resolved.board_dir.join(dts);
        return read_dts_isa(&path).map(Some);
    }
    Ok(None)
}

fn read_dts_isa(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut values = Vec::new();
    for line in text.lines() {
        let Some(index) = line.find("riscv,isa") else {
            continue;
        };
        let rest = line[index + "riscv,isa".len()..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        if let Some(end) = rest.find('"') {
            values.push(rest[..end].to_string());
        }
    }
    if values.is_empty() {
        Err(format!("{}: no riscv,isa property", path.display()))
    } else {
        Ok(values)
    }
}

fn normalize_isa_list(values: &[String]) -> Result<BTreeSet<String>, String> {
    let mut distinct = BTreeSet::new();
    for value in values {
        distinct.insert(normalize_isa(value));
    }
    if distinct.len() > 1 {
        return Err(format!(
            "board DTB advertises different ISA strings across CPUs: [{}]",
            distinct.iter().map(join).collect::<Vec<_>>().join(" | ")
        ));
    }
    Ok(distinct.into_iter().next().unwrap_or_default())
}

fn normalize_isa(isa: &str) -> BTreeSet<String> {
    let mut extensions = BTreeSet::new();
    for (index, raw) in isa
        .trim()
        .to_ascii_lowercase()
        .split('_')
        .filter(|token| !token.is_empty())
        .enumerate()
    {
        let token = raw
            .strip_prefix("rv32")
            .or_else(|| raw.strip_prefix("rv64"))
            .unwrap_or(raw);
        if index == 0 {
            for letter in token.chars() {
                match letter {
                    'g' => {
                        for extension in ["i", "m", "a", "f", "d", "zicsr", "zifencei"] {
                            extensions.insert(extension.to_string());
                        }
                    }
                    'b' => {
                        for extension in ["zba", "zbb", "zbs"] {
                            extensions.insert(extension.to_string());
                        }
                    }
                    other => {
                        extensions.insert(other.to_string());
                    }
                }
            }
        } else {
            extensions.insert(token.to_string());
        }
    }
    extensions
}

fn join(values: &BTreeSet<String>) -> String {
    values.iter().cloned().collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::from_toml;

    fn validate(toml: &str) -> ValidationReport {
        Validator::new()
            .validate(&from_toml(toml).expect("parse manifest"))
            .expect("validate")
    }

    #[test]
    fn rejects_duplicate_units_and_buses() {
        let report = validate(
            r#"
            name = "dupes"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[buses]]
            kind = "data"
            id = "data0"
            producers = []
            consumers = []
            [[buses]]
            kind = "data"
            id = "data0"
            producers = []
            consumers = []
            "#,
        );
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("duplicate unit id")));
        assert!(report.errors.iter().any(|e| e.contains("duplicate bus id")));
    }

    #[test]
    fn rejects_dangling_bus_references() {
        let report = validate(
            r#"
            name = "dangling"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0", "cpu9"]
            [[buses.targets]]
            unit = "dram9"
            base = 0x80000000
            "#,
        );
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("unknown initiator 'cpu9'")));
        assert!(report
            .errors
            .iter()
            .any(|e| e.contains("unknown target unit 'dram9'")));
    }

    #[test]
    fn accepts_signal_suffix_references() {
        let report = validate(
            r#"
            name = "signals"
            [[units]]
            id = "soc"
            kind = "mock-cpu"
            [[units]]
            id = "gpgpu0"
            kind = "rhetsim-accel-gpgpu"
            [[buses]]
            kind = "reset"
            id = "reset0"
            [[buses.connections]]
            from = "soc.reset_ctrl.perst#"
            to = "gpgpu0.reset_in"
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn rejects_overlapping_memory_targets() {
        let report = validate(
            r#"
            name = "overlap"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x80001000
            "#,
        );
        assert!(report.errors.iter().any(|e| e.contains("overlap")));
    }

    #[test]
    fn allows_adjacent_memory_targets() {
        let report = validate(
            r#"
            name = "adjacent"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x84000000
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn overlap_bus_allows_aliases() {
        let report = validate(
            r#"
            name = "aliases"
            [[units]]
            id = "cpu0"
            kind = "mock-cpu"
            [[units]]
            id = "dram0"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[units]]
            id = "dram1"
            kind = "rhetsim-mem-dram"
            [units.config]
            size_mb = 64
            [[buses]]
            kind = "mem"
            id = "sys-bus"
            overlap = true
            initiators = ["cpu0"]
            [[buses.targets]]
            unit = "dram0"
            base = 0x80000000
            [[buses.targets]]
            unit = "dram1"
            base = 0x80000000
            "#,
        );
        assert!(report.is_ok(), "{:?}", report.errors);
    }

    #[test]
    fn normalizes_g_and_b_aliases() {
        let g = normalize_isa("rv64gc");
        for extension in ["i", "m", "a", "f", "d", "c", "zicsr", "zifencei"] {
            assert!(g.contains(extension), "{extension}");
        }
        let b = normalize_isa("rv64imacb");
        for extension in ["zba", "zbb", "zbs"] {
            assert!(b.contains(extension), "{extension}");
        }
    }

    #[test]
    fn dts_isa_reader_skips_extensions_property() {
        let dir = std::env::temp_dir().join(format!("rhetsim-dts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("board.dts");
        std::fs::write(
            &path,
            r#"
            cpu@0 {
                riscv,isa = "rv64imac";
                riscv,isa-extensions = "i", "m", "a", "c";
            };
            "#,
        )
        .expect("write dts");
        let values = read_dts_isa(&path).expect("parse dts");
        assert_eq!(values, vec!["rv64imac".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
