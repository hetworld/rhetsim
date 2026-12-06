//! Table-driven CLI argument parsing.
//!
//! `options_generated::OPTIONS` (from options.toml) defines the names,
//! aliases and whether an option takes a value. `ParsedArgs` turns argv into
//! canonical-name occurrences; accessors keep the first-occurrence semantics
//! of the previous `parse_*` helpers while also accepting `--flag=value`.

use crate::options_generated::{self, OptDef};

#[derive(Debug, Default, Clone)]
pub struct ParsedArgs {
    /// (canonical name, value); flags store `None`.
    entries: Vec<(&'static str, Option<String>)>,
    positionals: Vec<String>,
}

fn def(name: &str) -> Option<&'static OptDef> {
    options_generated::OPTIONS
        .iter()
        .find(|option| option.name == name || option.aliases.contains(&name))
}

impl ParsedArgs {
    /// Parse argv, rejecting unknown options and missing values.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        options_generated::validate_args(args)?;
        let mut parsed = Self::default();
        let mut index = 1;
        while index < args.len() {
            let arg = &args[index];
            if arg == "--" {
                parsed.positionals.extend(args[index + 1..].iter().cloned());
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                parsed.positionals.push(arg.clone());
                index += 1;
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (arg.as_str(), None),
            };
            let option = def(name).ok_or_else(|| format!("unknown option '{name}'"))?;
            let value = if option.takes_value {
                match inline {
                    Some(value) => Some(value),
                    None => {
                        index += 1;
                        Some(
                            args.get(index)
                                .cloned()
                                .ok_or_else(|| format!("{} requires a value", option.name))?,
                        )
                    }
                }
            } else {
                if inline.is_some() {
                    return Err(format!("{} does not take a value", option.name));
                }
                None
            };
            parsed.entries.push((option.name, value));
            index += 1;
        }
        Ok(parsed)
    }

    pub fn positionals(&self) -> &[String] {
        &self.positionals
    }

    /// Whether the option appeared at least once.
    pub fn flag(&self, name: &str) -> bool {
        let Some(option) = def(name) else {
            return false;
        };
        self.entries.iter().any(|(key, _)| *key == option.name)
    }

    /// First value of `name` (first-occurrence semantics).
    pub fn str(&self, name: &str) -> Option<String> {
        let option = def(name)?;
        self.entries
            .iter()
            .find(|(key, _)| *key == option.name)
            .and_then(|(_, value)| value.clone())
    }

    /// Last value of `name` (last-occurrence semantics).
    pub fn str_last(&self, name: &str) -> Option<String> {
        let option = def(name)?;
        self.entries
            .iter()
            .rev()
            .find(|(key, _)| *key == option.name)
            .and_then(|(_, value)| value.clone())
    }

    /// Every value of a repeatable option, in order.
    pub fn str_all(&self, name: &str) -> Vec<String> {
        let Some(option) = def(name) else {
            return Vec::new();
        };
        self.entries
            .iter()
            .filter(|(key, _)| *key == option.name)
            .filter_map(|(_, value)| value.clone())
            .collect()
    }

    /// First value parsed as an unsigned integer, or `default`.
    pub fn num(&self, name: &str, default: u64) -> u64 {
        self.str(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    }

    /// First value parsed as hex (0x...) or decimal, or `default`.
    pub fn addr(&self, name: &str, default: u64) -> u64 {
        self.str(name)
            .and_then(|value| parse_addr_value(&value))
            .unwrap_or(default)
    }

    /// First value parsed as an address; invalid values are fatal like the
    /// previous `parse_addr` helper.
    pub fn addr_checked(&self, name: &str, default: u64) -> u64 {
        let Some(value) = self.str(name) else {
            return default;
        };
        match parse_addr_value(&value) {
            Some(addr) => addr,
            None => {
                tracing::error!(target: "boot", "invalid address '{value}' for {name}");
                std::process::exit(2);
            }
        }
    }
}

fn parse_addr_value(value: &str) -> Option<u64> {
    let value = value.trim();
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .or_else(|| value.parse().ok())
}
