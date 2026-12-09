//! Component conformance harness.
//!
//! A component test builds a [`Conformance`] from its class factory, supplies
//! a representative configuration and optional MMIO/IRQ/DMA cases, then calls
//! [`Conformance::run`] (or `run` + `assert_ok`). The harness automatically
//! checks metadata, typed configuration, realize, reset, fidelity selection,
//! multi-instance behavior and unrealize, and writes deterministic evidence
//! when `RHETSIM_CONFORMANCE_DIR` is set.

use crate::platform::TestPlatform;
use crate::report::ConformanceReport;
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::unit::UnitCaps;
use rhetsim_component::ComponentClass;
use serde_json::Value;

type CaseFn = Box<dyn Fn(&TestPlatform) -> Result<(), String>>;

/// Conformance suite for one component class.
pub struct Conformance {
    class: ComponentClass,
    config: Value,
    cases: Vec<(String, CaseFn)>,
}

impl Conformance {
    /// Start a suite for `class`.
    pub fn new(class: ComponentClass) -> Self {
        Self {
            class,
            config: Value::Null,
            cases: Vec::new(),
        }
    }

    /// Set the representative configuration.
    pub fn config(mut self, config: Value) -> Self {
        self.config = config;
        self
    }

    /// Add a component-specific case (MMIO, IRQ, DMA, ...).
    pub fn case(
        mut self,
        name: &str,
        case: impl Fn(&TestPlatform) -> Result<(), String> + 'static,
    ) -> Self {
        self.cases.push((name.to_string(), Box::new(case)));
        self
    }

    /// Run every automatic and component-specific case.
    pub fn run(self) -> ConformanceReport {
        let mut report = ConformanceReport::new(self.class.kind.clone());
        report.add("metadata", check_metadata(&self.class));
        report.add("models", check_models(&self.class));
        report.add("config", check_config(&self.class, &self.config));

        match TestPlatform::new(
            &self.class,
            self.config.clone(),
            self.class.default_fidelity(),
            1,
        ) {
            Ok(platform) => {
                report.add("realize", check_realize(&self.class, &platform));
                for (name, case) in &self.cases {
                    report.add(name, case(&platform));
                }
                report.add("reset", platform.reset().map_err(|error| error.to_string()));
                report.add(
                    "unrealize",
                    platform.unrealize().map_err(|error| error.to_string()),
                );
            }
            Err(error) => {
                report.add("realize", Err(error));
                for (name, _) in &self.cases {
                    report.add(name, Err("skipped: realize failed".to_string()));
                }
                report.add("reset", Err("skipped: realize failed".to_string()));
                report.add("unrealize", Err("skipped: realize failed".to_string()));
            }
        }

        report.add("fidelity", check_fidelity(&self.class, &self.config));
        report.add(
            "multi_instance",
            check_multi_instance(&self.class, &self.config),
        );
        let _ = report.write();
        report
    }
}

fn check_metadata(class: &ComponentClass) -> Result<(), String> {
    if class.kind.is_empty() {
        return Err("kind is empty".to_string());
    }
    if class.version.is_empty() {
        return Err("version is empty".to_string());
    }
    if class.fidelities.is_empty() {
        return Err("no fidelity levels declared".to_string());
    }
    if !class.fidelities.contains(&class.default_fidelity()) {
        return Err("default fidelity is not declared".to_string());
    }
    if let Some(schema) = &class.schema_json {
        if !schema.is_object() {
            return Err("config schema is not an object".to_string());
        }
    }
    Ok(())
}

fn check_models(class: &ComponentClass) -> Result<(), String> {
    let mut levels = Vec::new();
    for model in &class.models {
        if model.name.is_empty() {
            return Err("model name is empty".to_string());
        }
        if !class.fidelities.contains(&model.fidelity) {
            return Err(format!(
                "model '{}' uses undeclared fidelity '{}'",
                model.name,
                model.fidelity.name()
            ));
        }
        if levels.contains(&model.fidelity) {
            return Err(format!(
                "duplicate model for fidelity '{}'",
                model.fidelity.name()
            ));
        }
        levels.push(model.fidelity);
    }
    if !class.models.is_empty() {
        for level in &class.fidelities {
            if !levels.contains(level) {
                return Err(format!(
                    "models do not cover declared fidelity '{}'",
                    level.name()
                ));
            }
        }
    }
    for level in class.model_factories.keys() {
        if !class.fidelities.contains(level) {
            return Err(format!(
                "model factory uses undeclared fidelity '{}'",
                level.name()
            ));
        }
    }
    Ok(())
}

fn check_config(class: &ComponentClass, config: &Value) -> Result<(), String> {
    let empty = Value::Object(serde_json::Map::new());
    let config = if config.is_null() { &empty } else { config };
    (class.validate_config)(config).map_err(|error| format!("config rejected: {error}"))?;
    if let Some(schema) = &class.schema_json {
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            let mut unknown = config.as_object().cloned().unwrap_or_default();
            unknown.insert("conformance_unknown".to_string(), Value::from(1));
            if (class.validate_config)(&Value::Object(unknown)).is_ok() {
                return Err("unknown config field was accepted".to_string());
            }
        }
    }
    Ok(())
}

fn check_realize(class: &ComponentClass, platform: &TestPlatform) -> Result<(), String> {
    let unit = platform
        .unit(platform.dut_id().as_str())
        .ok_or_else(|| "DUT was not realized".to_string())?;
    let guard = unit.lock().map_err(|_| "DUT mutex poisoned".to_string())?;
    if guard.kind() != class.kind {
        return Err(format!(
            "unit kind '{}' does not match class kind '{}'",
            guard.kind(),
            class.kind
        ));
    }
    if class.caps.contains(UnitCaps::ADDRESSABLE) && guard.as_mem_target().is_none() {
        return Err("ADDRESSABLE class did not expose a MemTarget".to_string());
    }
    Ok(())
}

fn check_fidelity(class: &ComponentClass, config: &Value) -> Result<(), String> {
    for level in &class.fidelities {
        let platform = TestPlatform::new(class, config.clone(), *level, 1)
            .map_err(|error| format!("fidelity {}: {error}", level.name()))?;
        let actual = platform.fidelity(platform.dut_id());
        if actual != Some(*level) {
            return Err(format!(
                "requested {} but resolved {:?}",
                level.name(),
                actual
            ));
        }
    }
    let all = [
        FidelityLevel::Functional,
        FidelityLevel::Analytical,
        FidelityLevel::Loose,
        FidelityLevel::Approximate,
        FidelityLevel::CycleAccurate,
    ];
    if let Some(level) = all.iter().find(|level| !class.fidelities.contains(level)) {
        if TestPlatform::new(class, config.clone(), *level, 1).is_ok() {
            return Err(format!("undeclared fidelity {} was accepted", level.name()));
        }
    }
    Ok(())
}

fn check_multi_instance(class: &ComponentClass, config: &Value) -> Result<(), String> {
    if class.singleton {
        return match TestPlatform::new(class, config.clone(), class.default_fidelity(), 2) {
            Ok(_) => Err("singleton class realized twice in one domain".to_string()),
            Err(_) => Ok(()),
        };
    }
    let platform = TestPlatform::new(class, config.clone(), class.default_fidelity(), 2)
        .map_err(|error| format!("multi-instance realize: {error}"))?;
    if platform.dut_ids().len() != 2 {
        return Err("expected two DUT instances".to_string());
    }
    if platform.unit("dev0").is_none() || platform.unit("dev1").is_none() {
        return Err("multi-instance units are missing".to_string());
    }
    Ok(())
}
