//! SoC / Board / Machine composition.
//!
//! A machine names one board; the board names the SoC it contains. The loader
//! merges the three layers and the machine's boot description into the same
//! flat [`Manifest`] the rest of the simulator already consumes: there are no
//! runtime topology objects, and a flat manifest keeps working unchanged.
//!
//! A machine may also name the SoC directly (`soc = ...` in the machine file)
//! for older two-layer compositions; naming a SoC in both the machine and the
//! board is an error.
//!
//! Layer files use the flat schema minus `[boot]`; the machine owns firmware,
//! kernel, initrd, DTB and bootargs. SoC and board layers may both contribute
//! units and buses. A bus with the same id in both layers is merged field by
//! field (for example the SoC contributes the initiators and interrupt
//! controllers, while the board maps DRAM and external devices into it).

use crate::manifest::{BootDesc, BusDesc, Manifest, UnitDesc};
use crate::profile::ProfileDesc;
use rhetsim_core::error::{OmniError, OmniResult};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// A machine composes one board (which contains its SoC) and owns the boot
/// assets. Older two-layer machines may name the SoC directly instead.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineDef {
    pub name: String,
    #[serde(default)]
    pub soc: Option<PathBuf>,
    pub board: PathBuf,
    #[serde(default)]
    pub boot: BootDesc,
    /// Machine-profile selector (for example `"k230"`). The profile selects a
    /// code handler in the simulator.
    #[serde(default)]
    pub profile: Option<String>,
    /// Declarative profile file, resolved against the machine file. Embedded
    /// into the flat manifest so `--flatten` stays self-contained.
    #[serde(default)]
    pub profile_file: Option<PathBuf>,
}

/// One declarative layer: chip (SoC) or board.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerDef {
    pub name: String,
    /// SoC contained by this board layer (relative to the board file).
    #[serde(default)]
    pub soc: Option<PathBuf>,
    /// ISA string the layer expects the board DTB to advertise.
    #[serde(default)]
    pub isa: Option<String>,
    /// Default CPU profile for units that do not declare their own
    /// `cpu_type`. Individual CPUs may override it.
    #[serde(default)]
    pub cpu_profile: Option<String>,
    /// Board device-tree source (relative to the layer file). Optional.
    #[serde(default)]
    pub dts: Option<String>,
    #[serde(default)]
    pub templates: Vec<UnitDesc>,
    #[serde(default)]
    pub units: Vec<UnitDesc>,
    #[serde(default)]
    pub buses: Vec<BusDesc>,
}

/// Layers loaded from disk plus the flat manifest they resolve to.
pub struct ResolvedLayers {
    pub manifest: Manifest,
    pub soc: LayerDef,
    pub board: LayerDef,
    pub machine: MachineDef,
    /// Merged ISA declaration from the SoC and board layers.
    pub isa: Option<String>,
    /// Default CPU profile for units without an explicit `cpu_type`; the
    /// merged value is materialized into each CPU unit during `merge`.
    pub cpu_profile: Option<String>,
    /// Directory of the machine file; `boot.dtb` is resolved against it.
    pub base_dir: PathBuf,
    /// Directory of the board layer file; `dts` is resolved against it.
    pub board_dir: PathBuf,
}

/// True when a parsed TOML document is a machine composition rather than a
/// flat manifest.
pub fn is_layered_toml(value: &toml::Value) -> bool {
    value.get("soc").is_some() || value.get("board").is_some()
}

pub fn load_layered(path: &Path) -> OmniResult<ResolvedLayers> {
    let text = std::fs::read_to_string(path)?;
    let machine: MachineDef = toml::from_str(&text)
        .map_err(|e| OmniError::InvalidConfig(format!("{}: {e}", path.display())))?;

    let base_dir = parent_dir(path);
    let board_path = resolve(&base_dir, &machine.board);
    let board = load_layer(&board_path)?;
    let board_dir = parent_dir(&board_path);
    let soc_path = match (&machine.soc, &board.soc) {
        (Some(path), None) => resolve(&base_dir, path),
        (None, Some(path)) => resolve(&board_dir, path),
        (Some(_), Some(_)) => {
            return Err(OmniError::InvalidConfig(format!(
                "{}: the machine and its board both name a SoC; keep one",
                path.display()
            )))
        }
        (None, None) => {
            return Err(OmniError::InvalidConfig(format!(
                "{}: neither the machine nor its board names a SoC",
                path.display()
            )))
        }
    };
    let soc = load_layer(&soc_path)?;

    let isa = merged_declaration("isa", &soc.isa, &board.isa)?;
    let cpu_profile = merged_declaration("cpu_profile", &soc.cpu_profile, &board.cpu_profile)?;
    let mut manifest = merge(&machine, &soc, &board, cpu_profile.as_deref())?;
    manifest.profile = load_profile(&machine, &base_dir)?;

    Ok(ResolvedLayers {
        manifest,
        soc,
        board,
        machine,
        isa,
        cpu_profile,
        base_dir,
        board_dir,
    })
}

fn load_layer(path: &Path) -> OmniResult<LayerDef> {
    let text = std::fs::read_to_string(path)?;
    toml::from_str(&text).map_err(|e| OmniError::InvalidConfig(format!("{}: {e}", path.display())))
}

fn parent_dir(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new(".")).to_path_buf()
}

fn resolve(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn merged_declaration(
    field: &str,
    soc: &Option<String>,
    board: &Option<String>,
) -> OmniResult<Option<String>> {
    match (soc, board) {
        (Some(a), Some(b)) if a != b => Err(OmniError::InvalidConfig(format!(
            "SoC and board layers disagree on '{field}': '{a}' vs '{b}'"
        ))),
        (Some(a), _) => Ok(Some(a.clone())),
        (_, Some(b)) => Ok(Some(b.clone())),
        _ => Ok(None),
    }
}

fn merge(
    machine: &MachineDef,
    soc: &LayerDef,
    board: &LayerDef,
    cpu_profile: Option<&str>,
) -> OmniResult<Manifest> {
    let mut buses = soc.buses.clone();
    for bus in &board.buses {
        merge_bus(&mut buses, bus)?;
    }

    let mut templates: Vec<UnitDesc> = soc
        .templates
        .iter()
        .chain(board.templates.iter())
        .cloned()
        .collect();
    let mut units: Vec<UnitDesc> = soc
        .units
        .iter()
        .chain(board.units.iter())
        .cloned()
        .collect();
    if let Some(profile) = cpu_profile {
        materialize_cpu_profile(&mut templates, profile);
        materialize_cpu_profile(&mut units, profile);
    }

    Ok(Manifest {
        name: machine.name.clone(),
        templates,
        units,
        buses,
        boot: machine.boot.clone(),
        profile: None,
    })
}

/// Resolve the machine's profile selector and optional profile file.
fn load_profile(machine: &MachineDef, base_dir: &Path) -> OmniResult<Option<ProfileDesc>> {
    let Some(name) = &machine.profile else {
        if machine.profile_file.is_some() {
            return Err(OmniError::InvalidConfig(format!(
                "machine '{}': profile_file requires a profile name",
                machine.name
            )));
        }
        return Ok(None);
    };
    let Some(path) = &machine.profile_file else {
        return Ok(Some(ProfileDesc {
            name: name.clone(),
            ..ProfileDesc::default()
        }));
    };
    let path = resolve(base_dir, path);
    let text = std::fs::read_to_string(&path)?;
    let profile: ProfileDesc = toml::from_str(&text)
        .map_err(|e| OmniError::InvalidConfig(format!("{}: {e}", path.display())))?;
    if &profile.name != name {
        return Err(OmniError::InvalidConfig(format!(
            "{}: profile file names '{}' but machine '{}' selects '{name}'",
            path.display(),
            profile.name,
            machine.name
        )));
    }
    Ok(Some(profile))
}

/// Give every CPU unit without an explicit profile the layer default.
///
/// The flat manifest cannot carry `cpu_profile`, and the boot path reads
/// `cpu_type` from each unit's config, so the default must be materialized
/// here or a CPU relying on it would silently fall back to `rv64imac`.
fn materialize_cpu_profile(units: &mut [UnitDesc], profile: &str) {
    for unit in units {
        if unit.kind != "rhetsim-cpu-riscv" {
            continue;
        }
        if unit
            .config
            .get("cpu_type")
            .and_then(|value| value.as_str())
            .is_some()
            || unit
                .config
                .get("isa")
                .and_then(|value| value.as_str())
                .is_some()
        {
            continue;
        }
        if unit.config.is_null() {
            unit.config = serde_json::json!({ "cpu_type": profile });
            continue;
        }
        if let Some(config) = unit.config.as_object_mut() {
            config.insert(
                "cpu_type".to_string(),
                serde_json::Value::String(profile.to_string()),
            );
        }
    }
}

fn merge_bus(buses: &mut Vec<BusDesc>, incoming: &BusDesc) -> OmniResult<()> {
    let Some(index) = buses.iter().position(|bus| bus.id() == incoming.id()) else {
        buses.push(incoming.clone());
        return Ok(());
    };

    match (&mut buses[index], incoming) {
        (
            BusDesc::Mem {
                initiators,
                overlap,
                targets,
                ..
            },
            BusDesc::Mem {
                initiators: new_initiators,
                overlap: new_overlap,
                targets: new_targets,
                ..
            },
        ) => {
            union(initiators, new_initiators);
            *overlap = *overlap || *new_overlap;
            targets.extend(new_targets.iter().cloned());
        }
        (
            BusDesc::Irq { connections, .. },
            BusDesc::Irq {
                connections: new_connections,
                ..
            },
        ) => connections.extend(new_connections.iter().cloned()),
        (
            BusDesc::Reset { connections, .. },
            BusDesc::Reset {
                connections: new_connections,
                ..
            },
        ) => connections.extend(new_connections.iter().cloned()),
        (
            BusDesc::Power { connections, .. },
            BusDesc::Power {
                connections: new_connections,
                ..
            },
        ) => connections.extend(new_connections.iter().cloned()),
        (
            BusDesc::Data {
                producers,
                consumers,
                ..
            },
            BusDesc::Data {
                producers: new_producers,
                consumers: new_consumers,
                ..
            },
        ) => {
            union(producers, new_producers);
            union(consumers, new_consumers);
        }
        (
            BusDesc::Sync {
                participants,
                time_quantum_ns,
                ..
            },
            BusDesc::Sync {
                participants: new_participants,
                time_quantum_ns: new_quantum,
                ..
            },
        ) => {
            union(participants, new_participants);
            *time_quantum_ns = (*time_quantum_ns).max(*new_quantum);
        }
        (
            BusDesc::Pcie {
                root_complex,
                endpoints,
                ..
            },
            BusDesc::Pcie {
                root_complex: new_root,
                endpoints: new_endpoints,
                ..
            },
        ) => {
            if root_complex != new_root {
                return Err(OmniError::InvalidConfig(format!(
                    "bus '{}' has conflicting PCIe root complexes: '{root_complex}' vs '{new_root}'",
                    incoming.id()
                )));
            }
            endpoints.extend(new_endpoints.iter().cloned());
        }
        (
            BusDesc::Interconnect {
                addr_mode, nodes, ..
            },
            BusDesc::Interconnect {
                addr_mode: new_mode,
                nodes: new_nodes,
                ..
            },
        ) => {
            if addr_mode != new_mode {
                return Err(OmniError::InvalidConfig(format!(
                    "bus '{}' has conflicting interconnect address modes: '{addr_mode}' vs '{new_mode}'",
                    incoming.id()
                )));
            }
            union(nodes, new_nodes);
        }
        (existing, _) => {
            return Err(OmniError::InvalidConfig(format!(
                "bus '{}' is declared as both '{}' and '{}'",
                incoming.id(),
                existing.kind_name(),
                incoming.kind_name()
            )))
        }
    }
    Ok(())
}

fn union(values: &mut Vec<String>, new_values: &[String]) {
    for value in new_values {
        if !values.contains(value) {
            values.push(value.clone());
        }
    }
}
