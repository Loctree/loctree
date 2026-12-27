//! Shell, Makefile, Rust compile-time `env!()`/`option_env!()`, and `Info.plist`
//! environment extraction for `loct env-truth`.
//!
//! - Extracts `shell_env_read` from `scripts/*.sh` (`*.sh`, `*.bash`, `*.zsh`)
//!   while filtering out local/loop/assigned bash variables (`local`, `for`,
//!   `X=`, `_`, `ZIEL`, `WURZEL`, `AAB`).
//! - Connects Rust `env!()` / `option_env!()` + `Makefile` + `Info.plist` keys
//!   (e.g. `EXAMPLEAPP_PREBUILD_BETA_UNTIL`, `CSDeveloperSurface`).
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;
use walkdir::WalkDir;

use super::io_helpers::{hash_value, mtime_info, relativize};
use super::types::{EnvReadSite, EnvSource, EnvSourceKind, ValuePresence};

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    ".git",
    "dist",
    "build",
    ".next",
    ".turbo",
    "__pycache__",
    ".loctree",
];

const MAKE_BUILTINS: &[&str] = &[
    "SHELL",
    "CURDIR",
    "MAKEFILE_LIST",
    "MAKE",
    "MAKEFLAGS",
    "MAKECMDGOALS",
    "MAKELEVEL",
    "VPATH",
    "CC",
    "CXX",
    "AR",
    "LD",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "CARGO",
];

#[derive(Debug, Default)]
pub(crate) struct ShellBuildInventory {
    pub declarations: Vec<(String, EnvSource)>,
    pub reads: Vec<(String, EnvReadSite)>,
    pub files_scanned: usize,
}

static SHELL_LOCAL_DECL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:local|declare|typeset|readonly)\s+(?:-[A-Za-z]+\s+)*(?P<name>[A-Za-z_][A-Za-z0-9_]*)").unwrap()
});

static SHELL_FOR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*(?:for|select)\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\b").unwrap());

static SHELL_READ_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\bread\s+(?:-[A-Za-z]+\s+)*(?P<name>[A-Za-z_][A-Za-z0-9_]*)").unwrap()
});

static SHELL_ASSIGN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:export\s+)?(?P<name>[A-Za-z_][A-Za-z0-9_]*)=(?P<rhs>.*)$").unwrap()
});

static SHELL_BRACED_READ_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\{(?P<name>[A-Z][A-Z0-9_]*)(?P<op>[:\-=?+][^}]*)?\}").unwrap());

static SHELL_BARE_READ_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$(?P<name>[A-Z][A-Z0-9_]*)\b").unwrap());

static MAKE_ASSIGN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:export\s+)?(?P<name>[A-Z][A-Z0-9_]+)\s*(?::=|\?=|\+=|=)\s*(?P<val>.*)$")
        .unwrap()
});

static MAKE_VAR_REF_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$[\({](?P<name>[A-Z][A-Z0-9_]+)[\)}]").unwrap());

static PLIST_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"<key>\s*(?P<name>[A-Za-z][A-Za-z0-9_.-]*)\s*</key>").unwrap());

static PLIST_SUBST_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$[\({](?P<name>[A-Z][A-Z0-9_]+)[\)}]").unwrap());

/// Collect shell, Makefile, and Info.plist env reads & declarations.
pub(crate) fn collect_shell_build_env(
    roots: &[PathBuf],
    restricted_paths: &[PathBuf],
) -> ShellBuildInventory {
    let mut inv = ShellBuildInventory::default();
    let scan_root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));

    let mut shell_files: Vec<(String, String, Vec<String>, HashSet<String>)> = Vec::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()))
            })
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !restricted_paths.is_empty() && !matches_restriction(path, root, restricted_paths) {
                continue;
            }
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();

            if matches!(ext.as_str(), "sh" | "bash" | "zsh") {
                if let Ok(content) = crate::fs_utils::read_source_file(path) {
                    let rel = relativize(path, &scan_root);
                    inv.files_scanned += 1;
                    let sourced = crate::semantic::shell::extract_shell_source_targets(&content);
                    let own_locals = collect_own_shell_locals(&content);
                    shell_files.push((rel, content, sourced, own_locals));
                }
            } else if fname == "makefile" || fname == "gnumakefile" || ext == "mk" {
                if let Ok(content) = crate::fs_utils::read_source_file(path) {
                    let rel = relativize(path, &scan_root);
                    let (mtime, age) = mtime_info(path);
                    inv.files_scanned += 1;
                    parse_makefile(
                        &rel,
                        &content,
                        mtime.unwrap_or_default().as_str(),
                        age,
                        &mut inv,
                    );
                }
            } else if (fname == "info.plist" || ext == "plist")
                && let Ok(content) = crate::fs_utils::read_source_file(path)
            {
                let rel = relativize(path, &scan_root);
                let (mtime, age) = mtime_info(path);
                inv.files_scanned += 1;
                parse_info_plist(
                    &rel,
                    &content,
                    mtime.unwrap_or_default().as_str(),
                    age,
                    &mut inv,
                );
            }
        }
    }

    // Propagate shell assignments along `source`/`.` includes and sequential
    // sibling includes within a caller script (e.g. `_gemeinsam.sh` -> `_android.sh`).
    let mut effective_locals: std::collections::HashMap<String, HashSet<String>> = shell_files
        .iter()
        .map(|(rel, _, _, locals)| (rel.clone(), locals.clone()))
        .collect();
    for _ in 0..3 {
        let snap = effective_locals.clone();
        for (rel, _, sourced, own_locals) in &shell_files {
            let mut resolved_targets: Vec<String> = Vec::new();
            for directive in sourced {
                for (cand_rel, _, _, _) in &shell_files {
                    if cand_rel != rel
                        && crate::semantic::shell::path_matches_source_directive(
                            directive, cand_rel, rel,
                        )
                    {
                        resolved_targets.push(cand_rel.clone());
                    }
                }
            }
            if let Some(target_set) = effective_locals.get_mut(rel) {
                for tgt in &resolved_targets {
                    if let Some(vars) = snap.get(tgt) {
                        target_set.extend(vars.iter().cloned());
                    }
                }
            }
            let mut accumulated = own_locals.clone();
            for tgt in resolved_targets {
                if !accumulated.is_empty()
                    && let Some(sib_set) = effective_locals.get_mut(&tgt)
                {
                    sib_set.extend(accumulated.iter().cloned());
                }
                if let Some(vars) = snap.get(&tgt) {
                    accumulated.extend(vars.iter().cloned());
                }
            }
        }
    }
    for (rel, content, _, _) in &shell_files {
        let extra = effective_locals.get(rel).cloned().unwrap_or_default();
        collect_shell_script_reads_with_inherited(rel, content, &extra, &mut inv.reads);
    }

    inv
}

fn matches_restriction(path: &Path, root: &Path, restricted: &[PathBuf]) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    restricted
        .iter()
        .any(|r| rel.starts_with(r.to_string_lossy().as_ref()))
}

fn collect_own_shell_locals(content: &str) -> HashSet<String> {
    let mut locals = HashSet::new();
    for raw_line in content.lines() {
        let line = strip_single_quoted_segments(&strip_shell_comment(raw_line));
        for stmt in crate::semantic::shell::split_command_segments(&line) {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            for re in [&*SHELL_LOCAL_DECL_RE, &*SHELL_FOR_RE, &*SHELL_READ_RE] {
                if let Some(caps) = re.captures(trimmed)
                    && let Some(n) = caps.name("name")
                {
                    locals.insert(n.as_str().to_string());
                }
            }
            if let Some(caps) = SHELL_ASSIGN_RE.captures(trimmed)
                && let Some(name_m) = caps.name("name")
            {
                let name = name_m.as_str();
                let rhs = caps.name("rhs").map(|m| m.as_str()).unwrap_or("");
                let self_referencing =
                    rhs.contains(&format!("${name}")) || rhs.contains(&format!("${{{name}"));
                if !self_referencing {
                    locals.insert(name.to_string());
                }
            }
        }
    }
    locals
}

/// Extract external `shell_env_read` names from a shell script, filtering out
/// local, loop, positional, and script-assigned variables (`local`, `for`, `X=`,
/// `_`, `ZIEL`, `WURZEL`, `AAB`).
pub(crate) fn collect_shell_script_reads(
    rel: &str,
    content: &str,
    out: &mut Vec<(String, EnvReadSite)>,
) {
    collect_shell_script_reads_with_inherited(rel, content, &HashSet::new(), out);
}

fn collect_shell_script_reads_with_inherited(
    rel: &str,
    content: &str,
    inherited_locals: &HashSet<String>,
    out: &mut Vec<(String, EnvReadSite)>,
) {
    let mut local_vars: HashSet<String> = inherited_locals.clone();
    let mut external_reads: Vec<(String, u32)> = Vec::new();

    // First pass: collect explicit `local` / `for` / `read` declarations anywhere in file.
    for line in content.lines() {
        let stripped = strip_shell_comment(line);
        for stmt in crate::semantic::shell::split_command_segments(&stripped) {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            if let Some(caps) = SHELL_LOCAL_DECL_RE.captures(stmt)
                && let Some(n) = caps.name("name")
            {
                local_vars.insert(n.as_str().to_string());
            }
            if let Some(caps) = SHELL_FOR_RE.captures(stmt)
                && let Some(n) = caps.name("name")
            {
                local_vars.insert(n.as_str().to_string());
            }
            if let Some(caps) = SHELL_READ_RE.captures(stmt)
                && let Some(n) = caps.name("name")
            {
                local_vars.insert(n.as_str().to_string());
            }
        }
    }

    // Second pass: walk lines tracking local assignments vs external reads.
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        let line = strip_single_quoted_segments(&strip_shell_comment(raw_line));
        if line.trim().is_empty() {
            continue;
        }

        // Check reads in this line FIRST (on RHS of assignment or command).
        // Braced `${VAR:?}`, `${VAR:-...}`, `${VAR:=...}` always indicate an
        // external env contract even if later defaulted/reassigned locally.
        for caps in SHELL_BRACED_READ_RE.captures_iter(&line) {
            if let Some(name_m) = caps.name("name") {
                let name = name_m.as_str();
                let has_external_op = caps.name("op").is_some_and(|op| {
                    let s = op.as_str();
                    s.starts_with(":-")
                        || s.starts_with(":?")
                        || s.starts_with(":=")
                        || s.starts_with('-')
                        || s.starts_with('?')
                });
                if should_keep_shell_var(name, &local_vars, has_external_op) {
                    external_reads.push((name.to_string(), line_no));
                }
            }
        }

        // Bare `$VAR` reads outside braced expressions.
        let without_braced = SHELL_BRACED_READ_RE.replace_all(&line, " ");
        for caps in SHELL_BARE_READ_RE.captures_iter(&without_braced) {
            if let Some(name_m) = caps.name("name") {
                let name = name_m.as_str();
                if should_keep_shell_var(name, &local_vars, false) {
                    external_reads.push((name.to_string(), line_no));
                }
            }
        }

        // Record pure local assignments (`X=val`, `ZIEL=...`, `WURZEL=...`, `AAB=...`)
        // per command segment (`;`, `&&`, `||`) unless RHS reads `$X`/`${X}`.
        for stmt in crate::semantic::shell::split_command_segments(&line) {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(caps) = SHELL_ASSIGN_RE.captures(trimmed)
                && let Some(name_m) = caps.name("name")
            {
                let name = name_m.as_str();
                let rhs = caps.name("rhs").map(|m| m.as_str()).unwrap_or("");
                let self_referencing =
                    rhs.contains(&format!("${name}")) || rhs.contains(&format!("${{{name}"));
                if !self_referencing {
                    local_vars.insert(name.to_string());
                }
            }
        }
    }

    for (name, line_no) in external_reads {
        if local_vars.contains(&name) {
            // If `name` was assigned purely locally without self-referencing
            // external fallback, filter it out unless it also appeared as `${VAR:?}`
            // or `${VAR:-}` before any local assignment.
            let was_required_read = content.lines().any(|l| {
                l.contains(&format!("${{{name}:?")) || l.contains(&format!("${{{name}:-"))
            });
            if !was_required_read {
                continue;
            }
        }
        out.push((
            name,
            EnvReadSite {
                file: rel.to_string(),
                line: Some(line_no),
                symbol: Some("shell_env_read".to_string()),
                required_for: Vec::new(),
            },
        ));
    }
}

fn should_keep_shell_var(name: &str, local_vars: &HashSet<String>, has_external_op: bool) -> bool {
    if name == "_" || name.len() <= 1 {
        return false;
    }
    has_external_op || !local_vars.contains(name)
}

fn strip_shell_comment(line: &str) -> String {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_escape = false;
    for (idx, ch) in line.char_indices() {
        if prev_escape {
            prev_escape = false;
            continue;
        }
        match ch {
            '\\' if !in_single => prev_escape = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => {
                // Only start a comment at BOL or after whitespace (avoid `${#VAR}`).
                let prev = line[..idx].chars().next_back();
                if prev.is_none() || prev.is_some_and(char::is_whitespace) {
                    return line[..idx].to_string();
                }
            }
            _ => {}
        }
    }
    line.to_string()
}

fn strip_single_quoted_segments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_escape = false;
    for ch in line.chars() {
        if prev_escape {
            prev_escape = false;
            if !in_single {
                out.push(ch);
            }
            continue;
        }
        match ch {
            '\\' if !in_single => {
                prev_escape = true;
                out.push(ch);
            }
            '\'' if !in_double => {
                in_single = !in_single;
                out.push(' ');
            }
            '"' if !in_single => {
                in_double = !in_double;
                out.push(ch);
            }
            _ if in_single => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn parse_makefile(
    rel: &str,
    content: &str,
    mtime: &str,
    age: Option<u32>,
    inv: &mut ShellBuildInventory,
) {
    let mut defined_here: HashSet<String> = HashSet::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(caps) = MAKE_ASSIGN_RE.captures(trimmed)
            && let Some(name_m) = caps.name("name")
        {
            let name = name_m.as_str();
            if MAKE_BUILTINS.contains(&name) {
                continue;
            }
            defined_here.insert(name.to_string());
            let val = caps.name("val").map(|m| m.as_str().trim()).unwrap_or("");
            let presence = if val.is_empty() {
                ValuePresence::Empty
            } else {
                ValuePresence::Plain {
                    value_hash: hash_value(val),
                }
            };
            inv.declarations.push((
                name.to_string(),
                EnvSource {
                    kind: EnvSourceKind::Makefile,
                    path: rel.to_string(),
                    line: Some((idx + 1) as u32),
                    mtime: mtime.to_string(),
                    mtime_age_days: age,
                    git_age_days: None,
                    value_present: presence,
                    precedence_rank: 18,
                },
            ));
        }

        for caps in MAKE_VAR_REF_RE.captures_iter(trimmed) {
            if let Some(name_m) = caps.name("name") {
                let name = name_m.as_str();
                if MAKE_BUILTINS.contains(&name) || defined_here.contains(name) {
                    continue;
                }
                inv.reads.push((
                    name.to_string(),
                    EnvReadSite {
                        file: rel.to_string(),
                        line: Some((idx + 1) as u32),
                        symbol: Some("makefile_env_read".to_string()),
                        required_for: Vec::new(),
                    },
                ));
            }
        }
    }
}

fn parse_info_plist(
    rel: &str,
    content: &str,
    mtime: &str,
    age: Option<u32>,
    inv: &mut ShellBuildInventory,
) {
    for (idx, line) in content.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        for caps in PLIST_KEY_RE.captures_iter(line) {
            if let Some(name_m) = caps.name("name") {
                let key = name_m.as_str();
                // Record custom developer/feature Info.plist keys and `$(VAR)` build substitutions.
                if !key.starts_with("CFBundle") && !key.starts_with("LS") && !key.starts_with("NS")
                {
                    inv.declarations.push((
                        key.to_string(),
                        EnvSource {
                            kind: EnvSourceKind::InfoPlist,
                            path: rel.to_string(),
                            line: Some(line_no),
                            mtime: mtime.to_string(),
                            mtime_age_days: age,
                            git_age_days: None,
                            value_present: ValuePresence::Plain {
                                value_hash: hash_value(key),
                            },
                            precedence_rank: 14,
                        },
                    ));
                }
            }
        }
        for caps in PLIST_SUBST_RE.captures_iter(line) {
            if let Some(name_m) = caps.name("name") {
                inv.reads.push((
                    name_m.as_str().to_string(),
                    EnvReadSite {
                        file: rel.to_string(),
                        line: Some(line_no),
                        symbol: Some("info_plist_subst".to_string()),
                        required_for: Vec::new(),
                    },
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_extracts_external_env_and_filters_locals() {
        let script = r#"#!/bin/bash
set -euo pipefail
local _tmp=""
ZIEL="/tmp/out"
WURZEL="/src"
AAB="123"
X=foo
for item in a b; do
  echo "$item" "$_" "$X" "$ZIEL" "$WURZEL" "$AAB"
done
: "${APPLE_SIGNING_IDENTITY:?missing signing id}"
echo "${DEPLOY_TARGET:-prod}"
"#;
        let mut reads = Vec::new();
        collect_shell_script_reads("scripts/release.sh", script, &mut reads);
        let names: Vec<&str> = reads.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"APPLE_SIGNING_IDENTITY"), "{names:?}");
        assert!(names.contains(&"DEPLOY_TARGET"), "{names:?}");
        for local in ["_", "ZIEL", "WURZEL", "AAB", "X", "item"] {
            assert!(
                !names.contains(&local),
                "filtered var {local} leaked: {names:?}"
            );
        }
    }
}
