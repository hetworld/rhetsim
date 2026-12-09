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
use rhetsim_component::rhetsim_core::metrics::sample as sample_metric;
use rhetsim_component::rhetsim_core::unit::UnitCaps;
use rhetsim_component::{ComponentClass, MetricUnit};
use serde_json::Value;

type CaseFn = Box<dyn Fn(&TestPlatform) -> Result<(), String>>;
type CrossModelFn = Box<dyn Fn(FidelityLevel, &TestPlatform) -> Result<(), String>>;

/// Conformance suite for one component class.
pub struct Conformance {
    class: ComponentClass,
    config: Value,
    cases: Vec<(String, CaseFn)>,
    cross_models: Vec<(String, CrossModelFn)>,
}

impl Conformance {
    /// Start a suite for `class`.
    pub fn new(class: ComponentClass) -> Self {
        Self {
            class,
            config: Value::Null,
            cases: Vec::new(),
            cross_models: Vec::new(),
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

    /// Add a model-family case.
    ///
    /// The exercise runs once per declared fidelity and must leave the device
    /// idle while preserving the workload (advance timing for deferred
    /// models). The harness then compares every invariant metric across the
    /// realized models and checks the declared latency guarantee.
    pub fn cross_model(
        mut self,
        name: &str,
        exercise: impl Fn(FidelityLevel, &TestPlatform) -> Result<(), String> + 'static,
    ) -> Self {
        self.cross_models
            .push((name.to_string(), Box::new(exercise)));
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
        for (name, exercise) in &self.cross_models {
            report.add(
                name,
                check_cross_model(&self.class, &self.config, exercise.as_ref()),
            );
        }
        let _ = report.write();
        report
    }
}

fn check_cross_model(
    class: &ComponentClass,
    config: &Value,
    exercise: &dyn Fn(FidelityLevel, &TestPlatform) -> Result<(), String>,
) -> Result<(), String> {
    let mut reference: Option<(FidelityLevel, Vec<(&'static str, u64)>)> = None;
    for level in &class.fidelities {
        let platform = TestPlatform::new(class, config.clone(), *level, 1)
            .map_err(|error| format!("{}: {error}", level.name()))?;
        exercise(*level, &platform).map_err(|error| format!("{}: {error}", level.name()))?;
        let unit = platform
            .unit(platform.dut_id().as_str())
            .ok_or_else(|| format!("{}: DUT was not realized", level.name()))?;
        let guard = unit
            .lock()
            .map_err(|_| format!("{}: DUT mutex poisoned", level.name()))?;
        let source = guard.metrics_source().ok_or_else(|| {
            format!(
                "{}: realized unit does not expose MetricsSource",
                level.name()
            )
        })?;
        let descs = source.metric_descs();
        let samples = source.sample_metrics();
        if let Some(model) = class.model_for(*level) {
            for metric in model.metrics.iter().filter(|metric| metric.invariant) {
                let Some(desc) = descs.iter().find(|desc| desc.name == metric.name) else {
                    return Err(format!(
                        "{}: model metric '{}' is not exposed by the unit",
                        level.name(),
                        metric.name
                    ));
                };
                if desc.unit != metric.unit || desc.kind != metric.kind {
                    return Err(format!(
                        "{}: model metric '{}' has a different definition",
                        level.name(),
                        metric.name
                    ));
                }
            }
            if model.guarantees.latency_modeled {
                let has_latency = samples.iter().any(|sample| {
                    sample.value > 0
                        && descs.iter().any(|desc| {
                            desc.name == sample.name && desc.unit == MetricUnit::Nanoseconds
                        })
                });
                if !has_latency {
                    return Err(format!(
                        "{}: model declares modeled latency but no nanosecond metric is non-zero (advance time in the exercise)",
                        level.name()
                    ));
                }
            }
        }
        let invariants: Vec<(&'static str, u64)> = descs
            .iter()
            .filter(|desc| desc.invariant)
            .map(|desc| (desc.name, sample_metric(&samples, desc.name).unwrap_or(0)))
            .collect();
        match &reference {
            None => reference = Some((*level, invariants)),
            Some((reference_level, reference_values)) => {
                for (name, value) in reference_values.iter() {
                    let Some((_, level_value)) =
                        invariants.iter().find(|(level_name, _)| level_name == name)
                    else {
                        return Err(format!(
                            "{}: invariant metric '{}' is missing (present at {})",
                            level.name(),
                            name,
                            reference_level.name()
                        ));
                    };
                    if value != level_value {
                        return Err(format!(
                            "invariant metric '{}' differs: {}={} {}={}",
                            name,
                            reference_level.name(),
                            value,
                            level.name(),
                            level_value
                        ));
                    }
                }
            }
        }
    }
    Ok(())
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
