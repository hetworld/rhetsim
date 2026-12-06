//! Generate the rhetsim-cli option table and help text from options.toml.
//!
//! options.toml is the single source of truth for option names, aliases,
//! argument kinds, mode selection and help sections. The runtime keeps its
//! typed parse calls in phase 1; this build script generates the OPTIONS
//! table, the --help text, quick-mode detection and unknown-option checks.

use std::collections::HashSet;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

fn string(value: &toml::Value, key: &str, default: &str) -> String {
    value
        .get(key)
        .and_then(toml::Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn bool(value: &toml::Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

fn strings(value: &toml::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Escape a string for a Rust literal.
fn rust_str(value: &str) -> String {
    format!("{value:?}")
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let options_path = manifest.join("options.toml");
    println!("cargo:rerun-if-changed={}", options_path.display());
    let source = fs::read_to_string(&options_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", options_path.display()));
    let doc: toml::Value = toml::from_str(&source)
        .unwrap_or_else(|error| panic!("parse {}: {error}", options_path.display()));

    let options = doc
        .get("option")
        .and_then(toml::Value::as_array)
        .expect("options.toml needs [[option]] entries");
    let usage = strings(&doc["usage"], "lines");
    let static_sections = doc
        .get("static_section")
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut seen = HashSet::new();
    let mut out = String::new();
    out.push_str("// @generated from options.toml; do not edit.\n");
    out.push_str("pub struct OptDef {\n");
    out.push_str("    pub name: &'static str,\n");
    out.push_str("    pub aliases: &'static [&'static str],\n");
    out.push_str("    pub arg: &'static str,\n");
    out.push_str("    pub takes_value: bool,\n");
    out.push_str("    pub selects_quick: bool,\n");
    out.push_str("    pub help: &'static str,\n");
    out.push_str("    pub help_section: &'static str,\n");
    out.push_str("}\n\n");
    out.push_str("pub const OPTIONS: &[OptDef] = &[\n");
    for option in options {
        let name = string(option, "name", "");
        assert!(!name.is_empty(), "option without a name");
        for alias in strings(option, "aliases") {
            assert!(
                seen.insert(alias.clone()),
                "duplicate option name or alias {alias}"
            );
        }
        assert!(seen.insert(name.clone()), "duplicate option name {name}");
        let aliases = strings(option, "aliases");
        let aliases = aliases
            .iter()
            .map(|alias| rust_str(alias))
            .collect::<Vec<_>>()
            .join(", ");
        let arg = string(option, "arg", "");
        writeln!(
            out,
            "    OptDef {{ name: {}, aliases: &[{}], arg: {}, takes_value: {}, \
             selects_quick: {}, help: {}, help_section: {} }},",
            rust_str(&name),
            aliases,
            rust_str(&arg),
            !arg.is_empty(),
            bool(option, "selects_quick"),
            rust_str(&string(option, "help", "")),
            rust_str(&string(option, "help_section", "")),
        )
        .unwrap();
    }
    out.push_str("];\n\n");

    // Usage preamble and generated option sections.
    out.push_str("pub fn usage_text() -> String {\n");
    out.push_str("    let mut out = String::new();\n");
    for line in &usage {
        if line.is_empty() {
            out.push_str("    out.push('\\n');\n");
        } else {
            writeln!(out, "    out.push_str({});", rust_str(&format!("{line}\n"))).unwrap();
        }
    }
    out.push_str(
        "    let mut sections: Vec<(&str, Vec<usize>)> = Vec::new();\n\
         \x20   for (index, option) in OPTIONS.iter().enumerate() {\n\
         \x20       if option.help_section.is_empty() {\n\
         \x20           continue;\n\
         \x20       }\n\
         \x20       if let Some(section) = sections\n\
         \x20           .iter_mut()\n\
         \x20           .find(|section| section.0 == option.help_section)\n\
         \x20       {\n\
         \x20           section.1.push(index);\n\
         \x20       } else {\n\
         \x20           sections.push((option.help_section, vec![index]));\n\
         \x20       }\n\
         \x20   }\n\
         \x20   for (title, indexes) in sections {\n\
         \x20       let width = indexes\n\
         \x20           .iter()\n\
         \x20           .map(|index| option_label(&OPTIONS[*index]).len())\n\
         \x20           .max()\n\
         \x20           .unwrap_or(0);\n\
         \x20       out.push_str(title);\n\
         \x20       out.push_str(\":\\n\");\n\
         \x20       for index in indexes {\n\
         \x20           let option = &OPTIONS[index];\n\
         \x20           if option.help.is_empty() {\n\
         \x20               continue;\n\
         \x20           }\n\
         \x20           out.push_str(&format!(\"  {:<width$}  {}\\n\", option_label(option), option.help));\n\
         \x20       }\n\
         \x20       out.push('\\n');\n\
         \x20   }\n",
    );
    for section in &static_sections {
        let title = string(section, "title", "");
        let lines = strings(section, "lines");
        writeln!(
            out,
            "    out.push_str({});",
            rust_str(&format!("{title}:\n"))
        )
        .unwrap();
        for line in lines {
            writeln!(out, "    out.push_str({});", rust_str(&format!("{line}\n"))).unwrap();
        }
        out.push_str("    out.push('\\n');\n");
    }
    out.push_str("    out\n");
    out.push_str("}\n\n");

    out.push_str(
        "pub fn print_usage() {\n\
         \x20   eprint!(\"{}\", usage_text());\n\
         }\n\n\
         fn find_option(name: &str) -> Option<&'static OptDef> {\n\
         \x20   OPTIONS\n\
         \x20       .iter()\n\
         \x20       .find(|option| option.name == name || option.aliases.contains(&name))\n\
         }\n\n\
         fn option_label(option: &OptDef) -> String {\n\
         \x20   if option.arg.is_empty() {\n\
         \x20       option.name.to_string()\n\
         \x20   } else {\n\
         \x20       format!(\"{} {}\", option.name, option.arg)\n\
         \x20   }\n\
         }\n\n\
         pub fn is_quick_flag(arg: &str) -> bool {\n\
         \x20   OPTIONS\n\
         \x20       .iter()\n\
         \x20       .any(|option| option.selects_quick && (option.name == arg || option.aliases.contains(&arg)))\n\
         }\n\n\
         pub fn validate_args(args: &[String]) -> Result<(), String> {\n\
         \x20   let mut skip_next = false;\n\
         \x20   for arg in args.iter().skip(1) {\n\
         \x20       if skip_next {\n\
         \x20           skip_next = false;\n\
         \x20           continue;\n\
         \x20       }\n\
         \x20       if arg == \"--\" {\n\
         \x20           break;\n\
         \x20       }\n\
         \x20       if !arg.starts_with('-') || arg == \"-\" {\n\
         \x20           continue;\n\
         \x20       }\n\
         \x20       let (name, inline) = match arg.split_once('=') {\n\
         \x20           Some((name, _)) => (name, true),\n\
         \x20           None => (arg.as_str(), false),\n\
         \x20       };\n\
         \x20       let Some(option) = find_option(name) else {\n\
         \x20           return Err(format!(\"unknown option '{name}' (try --help)\"));\n\
         \x20       };\n\
         \x20       if option.takes_value && !inline {\n\
         \x20           skip_next = true;\n\
         \x20       }\n\
         \x20   }\n\
         \x20   Ok(())\n\
         }\n",
    );

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap()).join("options_generated.rs");
    fs::write(&out_path, out).unwrap();
}
