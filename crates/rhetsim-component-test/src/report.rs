//! Conformance report with deterministic JSON/Markdown evidence.

use std::path::{Path, PathBuf};

/// One case result.
#[derive(Debug, Clone)]
pub struct CaseResult {
    /// Case name.
    pub name: String,
    /// Whether the case passed.
    pub ok: bool,
    /// Failure detail, empty on success.
    pub detail: String,
}

/// Conformance results for one component kind.
#[derive(Debug, Clone)]
pub struct ConformanceReport {
    /// Component kind.
    pub kind: String,
    /// Case results in execution order.
    pub cases: Vec<CaseResult>,
}

impl ConformanceReport {
    /// Start an empty report.
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            cases: Vec::new(),
        }
    }

    /// Record one case.
    pub fn add(&mut self, name: &str, result: Result<(), String>) {
        let (ok, detail) = match result {
            Ok(()) => (true, String::new()),
            Err(detail) => (false, detail),
        };
        self.cases.push(CaseResult {
            name: name.to_string(),
            ok,
            detail,
        });
    }

    /// Whether every case passed.
    pub fn passed(&self) -> bool {
        self.cases.iter().all(|case| case.ok)
    }

    /// One-line summary.
    pub fn summary(&self) -> String {
        let passed = self.cases.iter().filter(|case| case.ok).count();
        format!(
            "conformance {}: {}/{} passed",
            self.kind,
            passed,
            self.cases.len()
        )
    }

    /// Panic with the failure list when the report is not clean.
    pub fn assert_ok(self) {
        if self.passed() {
            return;
        }
        let failures: Vec<String> = self
            .cases
            .iter()
            .filter(|case| !case.ok)
            .map(|case| format!("{}: {}", case.name, case.detail))
            .collect();
        panic!("conformance {} failed:\n{}", self.kind, failures.join("\n"));
    }

    /// Write JSON/Markdown evidence when `RHETSIM_CONFORMANCE_DIR` is set.
    pub fn write(&self) -> Option<PathBuf> {
        let dir = std::env::var_os("RHETSIM_CONFORMANCE_DIR")?;
        let dir = Path::new(&dir);
        if let Err(error) = std::fs::create_dir_all(dir) {
            eprintln!("conformance: cannot create {}: {error}", dir.display());
            return None;
        }
        let json = self.to_json();
        let json_path = dir.join(format!("{}-conformance.json", self.kind));
        let md_path = dir.join(format!("{}-conformance.md", self.kind));
        if let Err(error) = std::fs::write(&json_path, json) {
            eprintln!("conformance: cannot write {}: {error}", json_path.display());
            return None;
        }
        let md = self.to_markdown();
        if let Err(error) = std::fs::write(&md_path, md) {
            eprintln!("conformance: cannot write {}: {error}", md_path.display());
            return None;
        }
        Some(json_path)
    }

    /// Canonical JSON with a deterministic digest.
    pub fn to_json(&self) -> String {
        let cases: Vec<serde_json::Value> = self
            .cases
            .iter()
            .map(|case| {
                serde_json::json!({
                    "name": case.name,
                    "ok": case.ok,
                    "detail": case.detail,
                })
            })
            .collect();
        let mut payload = serde_json::json!({
            "kind": self.kind,
            "passed": self.passed(),
            "cases": cases,
        });
        let canonical = serde_json::to_string(&payload).expect("canonical json");
        let mut digest = 0xCBF29CE484222325u64;
        for byte in canonical.as_bytes() {
            digest ^= u64::from(*byte);
            digest = digest.wrapping_mul(0x100000001B3);
        }
        payload["digest"] = serde_json::Value::String(format!("fnv1a64:{digest:016x}"));
        serde_json::to_string_pretty(&payload).expect("report json") + "\n"
    }

    /// Markdown evidence.
    pub fn to_markdown(&self) -> String {
        let mut lines = vec![
            format!("# Conformance: {}", self.kind),
            String::new(),
            format!(
                "- result: **{}**",
                if self.passed() { "passed" } else { "failed" }
            ),
            String::new(),
            "| Case | Result | Detail |".to_string(),
            "|---|---|---|".to_string(),
        ];
        for case in &self.cases {
            lines.push(format!(
                "| `{}` | {} | {} |",
                case.name,
                if case.ok { "passed" } else { "failed" },
                case.detail.replace('|', "\\|")
            ));
        }
        lines.push(String::new());
        lines.join("\n")
    }
}
