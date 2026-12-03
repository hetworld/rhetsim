//! Generate Rust UAPI constants from the guest-driver C header.
//!
//! `tools/guest-drivers/hetero/hetero_uapi.h` is the canonical ABI definition.
//! The device model only needs the numeric `#define` values, so parse those
//! (including simple references to other defines) and emit typed Rust
//! constants into `OUT_DIR`. Struct layouts and ioctls stay in the header.

use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let header = manifest.join("../../../tools/guest-drivers/hetero/hetero_uapi.h");
    println!("cargo:rerun-if-changed={}", header.display());

    let source = fs::read_to_string(&header)
        .unwrap_or_else(|error| panic!("read {}: {error}", header.display()));
    let defines = collect_defines(&strip_block_comments(&source));

    let mut resolved = HashMap::new();
    for name in defines.keys() {
        let mut stack = Vec::new();
        if let Ok(value) = resolve(name, &defines, &mut resolved, &mut stack) {
            resolved.insert(name.clone(), value);
        }
    }

    let mut names: Vec<_> = resolved.keys().cloned().collect();
    names.sort();
    let mut output = String::new();
    output.push_str("// @generated from tools/guest-drivers/hetero/hetero_uapi.h; do not edit.\n");
    for name in names {
        let value = resolved[&name];
        writeln!(output, "pub const {name}: u64 = {value:#x};").unwrap();
    }

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("uapi_consts.rs");
    fs::write(&out, output).unwrap_or_else(|error| panic!("write {}: {error}", out.display()));
}

fn strip_block_comments(source: &str) -> String {
    let mut result = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_block = false;
    while let Some(ch) = chars.next() {
        if in_block {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            in_block = true;
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'/') {
            for next in chars.by_ref() {
                if next == '\n' {
                    result.push('\n');
                    break;
                }
            }
            continue;
        }
        result.push(ch);
    }
    result
}

fn collect_defines(source: &str) -> HashMap<String, String> {
    let mut defines = HashMap::new();
    for line in source.lines() {
        let Some(rest) = line.trim().strip_prefix("#define ") else {
            continue;
        };
        let mut parts = rest.trim().splitn(2, char::is_whitespace);
        let Some(name) = parts.next() else {
            continue;
        };
        if !name.starts_with("HETERO_") || name.contains('(') {
            continue;
        }
        let Some(value) = parts.next() else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        defines.insert(name.to_string(), value.to_string());
    }
    defines
}

fn resolve(
    name: &str,
    defines: &HashMap<String, String>,
    cache: &mut HashMap<String, u64>,
    stack: &mut Vec<String>,
) -> Result<u64, ()> {
    if let Some(value) = cache.get(name) {
        return Ok(*value);
    }
    if stack.iter().any(|entry| entry == name) {
        return Err(());
    }
    let expression = defines.get(name).ok_or(())?;
    stack.push(name.to_string());
    let mut parser = Parser {
        tokens: tokenize(expression),
        position: 0,
        defines,
        cache,
        stack,
    };
    let value = parser.parse_expression()?;
    if parser.position != parser.tokens.len() {
        stack.pop();
        return Err(());
    }
    stack.pop();
    cache.insert(name.to_string(), value);
    Ok(value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Number(u64),
    Ident(String),
    ShiftLeft,
    ShiftRight,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Pipe,
    Amp,
    Caret,
    Tilde,
    Open,
    Close,
}

fn tokenize(expression: &str) -> Vec<Token> {
    let bytes = expression.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let ch = bytes[index] as char;
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch.is_ascii_digit() {
            let start = index;
            if ch == '0' && index + 1 < bytes.len() && matches!(bytes[index + 1], b'x' | b'X') {
                index += 2;
                while index < bytes.len() && (bytes[index] as char).is_ascii_hexdigit() {
                    index += 1;
                }
            } else {
                while index < bytes.len() && (bytes[index] as char).is_ascii_digit() {
                    index += 1;
                }
            }
            let text = &expression[start..index];
            while index < bytes.len() && matches!(bytes[index], b'u' | b'U' | b'l' | b'L') {
                index += 1;
            }
            let value =
                if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                    u64::from_str_radix(hex, 16)
                } else {
                    text.parse()
                };
            if let Ok(value) = value {
                tokens.push(Token::Number(value));
            }
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = index;
            while index < bytes.len()
                && ((bytes[index] as char).is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            tokens.push(Token::Ident(expression[start..index].to_string()));
            continue;
        }
        let token = match ch {
            '<' if bytes.get(index + 1) == Some(&b'<') => {
                index += 1;
                Token::ShiftLeft
            }
            '>' if bytes.get(index + 1) == Some(&b'>') => {
                index += 1;
                Token::ShiftRight
            }
            '+' => Token::Plus,
            '-' => Token::Minus,
            '*' => Token::Star,
            '/' => Token::Slash,
            '%' => Token::Percent,
            '|' => Token::Pipe,
            '&' => Token::Amp,
            '^' => Token::Caret,
            '~' => Token::Tilde,
            '(' => Token::Open,
            ')' => Token::Close,
            _ => return Vec::new(),
        };
        tokens.push(token);
        index += 1;
    }
    tokens
}

struct Parser<'a> {
    tokens: Vec<Token>,
    position: usize,
    defines: &'a HashMap<String, String>,
    cache: &'a mut HashMap<String, u64>,
    stack: &'a mut Vec<String>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    fn parse_expression(&mut self) -> Result<u64, ()> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_xor()?;
        while self.peek() == Some(&Token::Pipe) {
            self.next();
            value |= self.parse_xor()?;
        }
        Ok(value)
    }

    fn parse_xor(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_and()?;
        while self.peek() == Some(&Token::Caret) {
            self.next();
            value ^= self.parse_and()?;
        }
        Ok(value)
    }

    fn parse_and(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_shift()?;
        while self.peek() == Some(&Token::Amp) {
            self.next();
            value &= self.parse_shift()?;
        }
        Ok(value)
    }

    fn parse_shift(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_add()?;
        loop {
            match self.peek() {
                Some(Token::ShiftLeft) => {
                    self.next();
                    value = value.wrapping_shl(self.parse_add()? as u32);
                }
                Some(Token::ShiftRight) => {
                    self.next();
                    value = value.wrapping_shr(self.parse_add()? as u32);
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_add(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_mul()?;
        loop {
            match self.peek() {
                Some(Token::Plus) => {
                    self.next();
                    value = value.wrapping_add(self.parse_mul()?);
                }
                Some(Token::Minus) => {
                    self.next();
                    value = value.wrapping_sub(self.parse_mul()?);
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_mul(&mut self) -> Result<u64, ()> {
        let mut value = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(Token::Star) => {
                    self.next();
                    value = value.wrapping_mul(self.parse_unary()?);
                }
                Some(Token::Slash) => {
                    self.next();
                    let divisor = self.parse_unary()?;
                    if divisor == 0 {
                        return Err(());
                    }
                    value /= divisor;
                }
                Some(Token::Percent) => {
                    self.next();
                    let divisor = self.parse_unary()?;
                    if divisor == 0 {
                        return Err(());
                    }
                    value %= divisor;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_unary(&mut self) -> Result<u64, ()> {
        match self.peek() {
            Some(Token::Tilde) => {
                self.next();
                Ok(!self.parse_unary()?)
            }
            Some(Token::Minus) => {
                self.next();
                Ok(self.parse_unary()?.wrapping_neg())
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<u64, ()> {
        match self.next() {
            Some(Token::Number(value)) => Ok(value),
            Some(Token::Ident(name)) => {
                if let Some(value) = self.cache.get(&name) {
                    return Ok(*value);
                }
                resolve(&name, self.defines, self.cache, self.stack)
            }
            Some(Token::Open) => {
                let value = self.parse_expression()?;
                if self.next() != Some(Token::Close) {
                    return Err(());
                }
                Ok(value)
            }
            _ => Err(()),
        }
    }
}
