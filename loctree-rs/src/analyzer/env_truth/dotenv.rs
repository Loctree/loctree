//! `.env*` and `.envrc` declaration sensor.
//!
//! Hand-rolled minimal parser — supports `KEY=value`, `export KEY=value`,
//! single/double-quoted values, line comments (`#`), and continuation
//! across multiple sources via `value_hash`. Reference: dotenv RFC at
//! https://hexdocs.pm/dotenvy/dotenv-file-format.html — we deliberately
//! ignore variable expansion because we never resolve runtime values.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::io::{BufRead, BufReader};
use std::path::Path;

use super::io_helpers::{hash_value, mtime_info, relativize};
use super::precedence::refine_dotenv_rank;
use super::types::{EnvSource, EnvSourceKind, ValuePresence};

/// The only exception to private source reads. Only dotenv declarations
/// may cross this boundary, never file contents or right-hand sides.
/// Compose can reference arbitrary paths, so check both names and the root.
pub(super) fn parse_dotenv_file(
    path: &Path,
    root: &Path,
    base_rank: u8,
    is_envrc: bool,
) -> Vec<(String, EnvSource)> {
    let Some(input) = declaration_input(root, path) else {
        return Vec::new();
    };
    let Ok(file) = std::fs::File::open(input.as_path()) else {
        return Vec::new();
    };
    let rel = relativize(path, root);
    let (mtime, age) = mtime_info(path);
    let mtime_str = mtime.unwrap_or_default();
    let mut out = Vec::new();
    let mut lines = BufReader::new(file).lines().enumerate();
    while let Some((idx, line)) = lines.next() {
        let Ok(mut line) = line else {
            return Vec::new();
        };
        // Consume a logical assignment before looking for another key. Even
        // malformed or unterminated values must not turn into declarations.
        if !line.trim_start().starts_with('#')
            && let Some((_, rhs)) = line.split_once('=')
        {
            let rhs = rhs.trim_start();
            let quote = rhs
                .chars()
                .next()
                .filter(|ch| matches!(ch, '"' | '\'' | '`'));
            let mut continued = match quote {
                Some(q) => !has_closing_quote(&rhs[1..], q),
                None => line_continues(rhs),
            };
            while continued {
                let Some((_, next)) = lines.next() else { break };
                let Ok(next) = next else { return Vec::new() };
                continued = match quote {
                    Some(q) => !has_closing_quote(&next, q),
                    None => line_continues(&next),
                };
                line.push('\n');
                line.push_str(&next);
            }
        }
        let Some((name, presence)) = parse_line(&line) else {
            continue;
        };
        let kind = if is_envrc {
            EnvSourceKind::EnvRc
        } else {
            EnvSourceKind::DotEnv
        };
        let rank = if is_envrc {
            base_rank
        } else {
            refine_dotenv_rank(base_rank, &rel)
        };
        out.push((
            name,
            EnvSource {
                kind,
                path: rel.clone(),
                line: Some((idx + 1) as u32),
                mtime: mtime_str.clone(),
                mtime_age_days: age,
                git_age_days: None,
                value_present: presence,
                precedence_rank: rank,
            },
        ));
    }
    out
}

/// Keep credentials and key files outside the exception even when
/// supplied by a Compose env_file directive or hidden behind a symlink.
pub(super) fn declaration_input(
    root: &Path,
    path: &Path,
) -> Option<crate::fs_utils::SanitizedPath> {
    let input = crate::fs_utils::SanitizedPath::within(root, path).ok()?;
    (allowed_input(path) && allowed_input(input.as_path()) && input.as_path().is_file())
        .then_some(input)
}

fn allowed_input(path: &Path) -> bool {
    crate::fs_utils::private_source_kind(path) != Some(crate::fs_utils::PrivateSource::Credential)
}

fn has_closing_quote(line: &str, quote: char) -> bool {
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == quote {
            return true;
        }
        if ch == '\\' {
            chars.next();
        }
    }
    false
}

fn line_continues(line: &str) -> bool {
    line.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

fn parse_line(line: &str) -> Option<(String, ValuePresence)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut rest = trimmed;
    // direnv `export KEY=value`, dotenv allows it too.
    if let Some(stripped) = rest.strip_prefix("export ") {
        rest = stripped.trim_start();
    }
    let eq_idx = rest.find('=')?;
    let name = rest[..eq_idx].trim().to_string();
    if name.is_empty() || !is_valid_env_name(&name) {
        return None;
    }
    let value_raw = rest[eq_idx + 1..].trim();
    let value = strip_quotes(value_raw);
    let presence = if value.is_empty() {
        ValuePresence::Empty
    } else {
        ValuePresence::Plain {
            value_hash: hash_value(value),
        }
    };
    Some((name, presence))
}

fn is_valid_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn strip_quotes(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    // Strip trailing inline comment for unquoted values: `KEY=val # comment`.
    if let Some(idx) = value.find(" #") {
        return value[..idx].trim();
    }
    value
}

/// `.envrc` support is a thin wrapper around `parse_dotenv_file` — direnv
/// shell scripts can be arbitrarily complex, but the common pattern
/// (`export KEY=value`) is the only one we audit.
pub fn parse_envrc_file(path: &Path, root: &Path, base_rank: u8) -> Vec<(String, EnvSource)> {
    parse_dotenv_file(path, root, base_rank, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn parses_simple_keys() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let path = root.join(".env");
        fs::write(
            &path,
            "# header comment\nFOO=bar\nBAZ=\"quoted value\"\nexport BIN=binary\n\n",
        )
        .unwrap();
        let out = parse_dotenv_file(&path, root, 30, false);
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["FOO", "BAZ", "BIN"]);
        // BAZ value is hashed, not literal.
        let baz_value = match &out[1].1.value_present {
            ValuePresence::Plain { value_hash } => value_hash.clone(),
            other => panic!("expected Plain, got {:?}", other),
        };
        assert_eq!(baz_value, hash_value("quoted value"));
    }

    #[test]
    fn skips_invalid_names() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".env");
        fs::write(&path, "1BAD=x\nGOOD=y\n=missing\n").unwrap();
        let out = parse_dotenv_file(&path, tmp.path(), 30, false);
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["GOOD"]);
    }

    #[test]
    fn empty_value_marked_as_empty() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".env");
        fs::write(&path, "EMPTY=\n").unwrap();
        let out = parse_dotenv_file(&path, tmp.path(), 30, false);
        assert!(matches!(out[0].1.value_present, ValuePresence::Empty));
    }

    #[test]
    fn example_files_get_lower_rank() {
        let tmp = TempDir::new().unwrap();
        let prod = tmp.path().join(".env.production");
        fs::write(&prod, "X=1\n").unwrap();
        let example = tmp.path().join(".env.example");
        fs::write(&example, "X=2\n").unwrap();
        let prod_out = parse_dotenv_file(&prod, tmp.path(), 30, false);
        let ex_out = parse_dotenv_file(&example, tmp.path(), 30, false);
        assert!(prod_out[0].1.precedence_rank > ex_out[0].1.precedence_rank);
    }
}
