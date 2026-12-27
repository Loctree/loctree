//! Cross-process & orchestration environment flow analysis for `loct env-truth`.
//!
//! Detects parent->child environment writes across:
//! - Swift `Process.environment["K"] = ...` / `env["K"] = ...`
//! - Rust `Command::env("K", ...)` / `.envs(...)`
//! - Node/JS/TS `spawn(..., { env: { K: ... } })` / `exec` / `execFile` / `fork`
//! - Python `subprocess.Popen(..., env={...})` / `subprocess.run(..., env={...})`
//! - Orchestration manifests (`services.yaml` / `services.yml`: `start: KEY="${VAR:-default}"`, `env:`)
//!
//! Pairs parent writes against child/source reads and surfaces:
//! - `written-by-parent, never-read-by-child`
//! - `read-by-child, never-passed-by-parent`
//!
//! with deterministic near-name pairing (e.g. `COMFY_URL` vs `COMFY_PORT`).
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;
use serde_yaml::Value;
use walkdir::WalkDir;

use super::io_helpers::{hash_value, mtime_info, relativize};
use super::types::{
    CrossProcessEnvFlow, EnvDeclaration, EnvReadSite, EnvSource, EnvSourceKind, EnvWarning,
    ValuePresence,
};
use super::warnings::is_runtime_provided_env;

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

#[derive(Debug, Clone)]
pub(crate) struct ParentEnvWrite {
    pub name: String,
    pub file: String,
    pub line: Option<u32>,
    pub kind: EnvSourceKind,
    pub value_hash: Option<String>,
    pub mtime: String,
    pub mtime_age_days: Option<u32>,
    pub host_ref: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct CrossProcessInventory {
    pub writes: Vec<ParentEnvWrite>,
    pub host_reads: Vec<(String, EnvReadSite)>,
    pub has_spawners: bool,
}

static RUST_CMD_ENV_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"\.\s*env\s*\(\s*\"(?P<name>[A-Z][A-Z0-9_]*)\"\s*,"#).unwrap());

static SWIFT_PROC_ENV_WRITE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:environment|env)\s*\[\s*\"(?P<name>[A-Z][A-Z0-9_]*)\"\s*\]\s*="#).unwrap()
});

static PYTHON_SUBPROCESS_CALL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:subprocess\s*\.\s*(?:Popen|run|call|check_call|check_output)|Popen)\s*\("#)
        .unwrap()
});

static NODE_SPAWN_CALL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\b(?:spawn|spawnSync|exec|execSync|execFile|execFileSync|fork)\s*\("#).unwrap()
});

static ENV_DICT_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"['\"](?P<name>[A-Z][A-Z0-9_]*)['\"]\s*:"#).unwrap());

static JS_OBJECT_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?:^|[{,\s])(?P<name>[A-Z][A-Z0-9_]+)\s*:"#).unwrap());

static SHELL_PREFIX_ASSIGN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:^|\s)(?P<name>[A-Z][A-Z0-9_]*)=(?P<val>\"[^\"]*\"|'[^']*'|[^\s]+)"#).unwrap()
});

static SHELL_INTERP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\$\{(?P<name>[A-Z][A-Z0-9_]*)(?:[:\-=?+][^}]*)?\}|\$(?P<bare>[A-Z][A-Z0-9_]*)"#)
        .unwrap()
});

/// Collect parent->child writes from source files and `services.yaml` manifests.
pub(crate) fn collect_cross_process_env(
    roots: &[PathBuf],
    restricted_paths: &[PathBuf],
) -> CrossProcessInventory {
    let mut inv = CrossProcessInventory::default();
    let scan_root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));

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
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();

            if file_name == "services.yaml" || file_name == "services.yml" {
                parse_services_yaml(path, &scan_root, &mut inv);
                continue;
            }

            if !matches!(
                ext.as_str(),
                "rs" | "swift" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "py"
            ) {
                continue;
            }
            let Ok(content) = crate::fs_utils::read_source_file(path) else {
                continue;
            };
            let rel = relativize(path, &scan_root);
            let (mtime, age) = mtime_info(path);
            let mtime_str = mtime.unwrap_or_default();
            scan_source_cross_process(&rel, &ext, &content, &mtime_str, age, &mut inv);
        }
    }

    inv
}

/// Collect cross-process parent->child writes for one file (`loct context --file`).
pub(crate) fn collect_cross_process_env_for_file(
    project_root: &Path,
    target: &str,
    language: &str,
) -> Vec<ParentEnvWrite> {
    let full = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        project_root.join(target)
    };
    let Ok(content) = crate::fs_utils::read_source_file(&full) else {
        return Vec::new();
    };
    let ext = Path::new(target)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| language.to_ascii_lowercase());
    let mut inv = CrossProcessInventory::default();
    let (mtime, age) = mtime_info(&full);
    scan_source_cross_process(
        target,
        &ext,
        &content,
        mtime.unwrap_or_default().as_str(),
        age,
        &mut inv,
    );
    inv.writes
}

fn matches_restriction(path: &Path, root: &Path, restricted: &[PathBuf]) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    restricted
        .iter()
        .any(|r| rel.starts_with(r.to_string_lossy().as_ref()))
}

fn scan_source_cross_process(
    rel: &str,
    ext: &str,
    content: &str,
    mtime: &str,
    age: Option<u32>,
    inv: &mut CrossProcessInventory,
) {
    let lines: Vec<&str> = content.lines().collect();
    match ext {
        "rs" => {
            if content.contains("Command::new") || content.contains(".env(") {
                inv.has_spawners = true;
            }
            for (idx, line) in lines.iter().enumerate() {
                for caps in RUST_CMD_ENV_RE.captures_iter(line) {
                    if let Some(name) = caps.name("name") {
                        inv.writes.push(ParentEnvWrite {
                            name: name.as_str().to_string(),
                            file: rel.to_string(),
                            line: Some((idx + 1) as u32),
                            kind: EnvSourceKind::CrossProcessWrite,
                            value_hash: None,
                            mtime: mtime.to_string(),
                            mtime_age_days: age,
                            host_ref: None,
                        });
                    }
                }
            }
        }
        "swift" => {
            if content.contains("Process(") || content.contains("Process.") {
                inv.has_spawners = true;
            }
            for (idx, line) in lines.iter().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for caps in SWIFT_PROC_ENV_WRITE_RE.captures_iter(line) {
                    if let Some(name) = caps.name("name") {
                        inv.writes.push(ParentEnvWrite {
                            name: name.as_str().to_string(),
                            file: rel.to_string(),
                            line: Some((idx + 1) as u32),
                            kind: EnvSourceKind::CrossProcessWrite,
                            value_hash: None,
                            mtime: mtime.to_string(),
                            mtime_age_days: age,
                            host_ref: None,
                        });
                    }
                }
            }
        }
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => {
            if NODE_SPAWN_CALL_RE.is_match(content) {
                inv.has_spawners = true;
            }
            let mut in_spawn_env_window = 0usize;
            for (idx, line) in lines.iter().enumerate() {
                if NODE_SPAWN_CALL_RE.is_match(line) {
                    in_spawn_env_window = 12;
                }
                if in_spawn_env_window > 0 {
                    if line.contains("env:") || in_spawn_env_window < 12 {
                        for caps in JS_OBJECT_KEY_RE.captures_iter(line) {
                            if let Some(name) = caps.name("name") {
                                inv.writes.push(ParentEnvWrite {
                                    name: name.as_str().to_string(),
                                    file: rel.to_string(),
                                    line: Some((idx + 1) as u32),
                                    kind: EnvSourceKind::CrossProcessWrite,
                                    value_hash: None,
                                    mtime: mtime.to_string(),
                                    mtime_age_days: age,
                                    host_ref: None,
                                });
                            }
                        }
                        for caps in ENV_DICT_KEY_RE.captures_iter(line) {
                            if let Some(name) = caps.name("name") {
                                inv.writes.push(ParentEnvWrite {
                                    name: name.as_str().to_string(),
                                    file: rel.to_string(),
                                    line: Some((idx + 1) as u32),
                                    kind: EnvSourceKind::CrossProcessWrite,
                                    value_hash: None,
                                    mtime: mtime.to_string(),
                                    mtime_age_days: age,
                                    host_ref: None,
                                });
                            }
                        }
                    }
                    in_spawn_env_window -= 1;
                }
            }
        }
        "py" => {
            if PYTHON_SUBPROCESS_CALL_RE.is_match(content) {
                inv.has_spawners = true;
            }
            let mut in_subproc_window = 0usize;
            for (idx, line) in lines.iter().enumerate() {
                if PYTHON_SUBPROCESS_CALL_RE.is_match(line) {
                    in_subproc_window = 12;
                }
                if in_subproc_window > 0 {
                    if line.contains("env=") || line.contains("env =") || in_subproc_window < 12 {
                        for caps in ENV_DICT_KEY_RE.captures_iter(line) {
                            if let Some(name) = caps.name("name") {
                                inv.writes.push(ParentEnvWrite {
                                    name: name.as_str().to_string(),
                                    file: rel.to_string(),
                                    line: Some((idx + 1) as u32),
                                    kind: EnvSourceKind::CrossProcessWrite,
                                    value_hash: None,
                                    mtime: mtime.to_string(),
                                    mtime_age_days: age,
                                    host_ref: None,
                                });
                            }
                        }
                    }
                    in_subproc_window -= 1;
                }
            }
        }
        _ => {}
    }
}

fn parse_services_yaml(path: &Path, root: &Path, inv: &mut CrossProcessInventory) {
    let Ok(raw) = crate::fs_utils::read_source_file(path) else {
        return;
    };
    let Ok(yaml) = serde_yaml::from_str::<Value>(&raw) else {
        return;
    };
    let rel = relativize(path, root);
    let (mtime, age) = mtime_info(path);
    let mtime_str = mtime.unwrap_or_default();

    let services_map = yaml
        .get("services")
        .and_then(Value::as_mapping)
        .or_else(|| yaml.as_mapping());
    let Some(services) = services_map else {
        return;
    };

    inv.has_spawners = true;

    for (_svc_key, svc_val) in services {
        let Some(svc) = svc_val.as_mapping() else {
            continue;
        };
        for cmd_key in ["start", "command", "cmd", "exec"] {
            if let Some(cmd) = svc
                .get(Value::String(cmd_key.into()))
                .and_then(Value::as_str)
            {
                for caps in SHELL_PREFIX_ASSIGN_RE.captures_iter(cmd) {
                    let Some(name) = caps.name("name").map(|m| m.as_str()) else {
                        continue;
                    };
                    let val = caps.name("val").map(|m| m.as_str()).unwrap_or("");
                    let trimmed = val.trim_matches(|c| c == '"' || c == '\'');
                    let mut host_ref = None;
                    for icaps in SHELL_INTERP_RE.captures_iter(trimmed) {
                        let ref_var = icaps
                            .name("name")
                            .or_else(|| icaps.name("bare"))
                            .map(|m| m.as_str().to_string());
                        if let Some(rv) = ref_var {
                            if rv != name {
                                inv.host_reads.push((
                                    rv.clone(),
                                    EnvReadSite {
                                        file: rel.clone(),
                                        line: None,
                                        symbol: Some(format!("services.yaml:{cmd_key}")),
                                        required_for: Vec::new(),
                                    },
                                ));
                            }
                            host_ref = Some(rv);
                        }
                    }
                    inv.writes.push(ParentEnvWrite {
                        name: name.to_string(),
                        file: rel.clone(),
                        line: None,
                        kind: EnvSourceKind::ServicesYaml,
                        value_hash: if trimmed.is_empty() {
                            None
                        } else {
                            Some(hash_value(trimmed))
                        },
                        mtime: mtime_str.clone(),
                        mtime_age_days: age,
                        host_ref,
                    });
                }
            }
        }
        for env_key in ["env", "environment"] {
            if let Some(env_val) = svc.get(Value::String(env_key.into())) {
                collect_yaml_env_block(env_val, &rel, &mtime_str, age, inv);
            }
        }
    }
}

fn collect_yaml_env_block(
    val: &Value,
    rel: &str,
    mtime: &str,
    age: Option<u32>,
    inv: &mut CrossProcessInventory,
) {
    match val {
        Value::Mapping(map) => {
            for (k, v) in map {
                let Some(name) = k.as_str() else { continue };
                let val_str = v.as_str().unwrap_or("");
                for caps in SHELL_INTERP_RE.captures_iter(val_str) {
                    if let Some(rv) = caps.name("name").or_else(|| caps.name("bare"))
                        && rv.as_str() != name
                    {
                        inv.host_reads.push((
                            rv.as_str().to_string(),
                            EnvReadSite {
                                file: rel.to_string(),
                                line: None,
                                symbol: Some("services.yaml:env".to_string()),
                                required_for: Vec::new(),
                            },
                        ));
                    }
                }
                inv.writes.push(ParentEnvWrite {
                    name: name.to_string(),
                    file: rel.to_string(),
                    line: None,
                    kind: EnvSourceKind::ServicesYaml,
                    value_hash: if val_str.is_empty() {
                        None
                    } else {
                        Some(hash_value(val_str))
                    },
                    mtime: mtime.to_string(),
                    mtime_age_days: age,
                    host_ref: None,
                });
            }
        }
        Value::Sequence(seq) => {
            for item in seq {
                if let Some(s) = item.as_str() {
                    let (name, rhs) = s.split_once('=').unwrap_or((s, ""));
                    let name = name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    inv.writes.push(ParentEnvWrite {
                        name: name.to_string(),
                        file: rel.to_string(),
                        line: None,
                        kind: EnvSourceKind::ServicesYaml,
                        value_hash: if rhs.is_empty() {
                            None
                        } else {
                            Some(hash_value(rhs))
                        },
                        mtime: mtime.to_string(),
                        mtime_age_days: age,
                        host_ref: None,
                    });
                }
            }
        }
        _ => {}
    }
}

/// Convert parent writes into `(name, EnvSource)` pairs so they participate in
/// the unified declaration map (`ServicesYaml` / `CrossProcessWrite`).
pub(crate) fn writes_to_sources(
    inv: &CrossProcessInventory,
    table: &BTreeMap<EnvSourceKind, u8>,
) -> Vec<(String, EnvSource)> {
    inv.writes
        .iter()
        .map(|w| {
            let rank = *table.get(&w.kind).unwrap_or(&48);
            let value_present = match (&w.value_hash, &w.host_ref) {
                (Some(h), _) => ValuePresence::Plain {
                    value_hash: h.clone(),
                },
                (None, Some(r)) => ValuePresence::EnvFrom {
                    reference: r.clone(),
                },
                (None, None) => ValuePresence::Empty,
            };
            (
                w.name.clone(),
                EnvSource {
                    kind: w.kind,
                    path: w.file.clone(),
                    line: w.line,
                    mtime: w.mtime.clone(),
                    mtime_age_days: w.mtime_age_days,
                    git_age_days: None,
                    value_present,
                    precedence_rank: rank,
                },
            )
        })
        .collect()
}

/// Pair cross-process parent writes against child reads, attaching
/// `WrittenByParentNeverRead` / `ReadByChildNeverPassed` warnings with
/// deterministic near-name pairing (`COMFY_URL` <-> `COMFY_PORT`).
pub(crate) fn evaluate_cross_process_flows(
    inv: &CrossProcessInventory,
    declarations: &mut [EnvDeclaration],
) -> Vec<CrossProcessEnvFlow> {
    let written_sites_by_name: HashMap<String, Vec<String>> = {
        let mut m: HashMap<String, BTreeSet<String>> = HashMap::new();
        for w in &inv.writes {
            let loc = match w.line {
                Some(line) => format!("{}:{}", w.file, line),
                None => w.file.clone(),
            };
            m.entry(w.name.clone()).or_default().insert(loc);
        }
        // Also treat docker-compose declarations as parent-to-container writes
        // when cross-process pairing runs.
        for decl in declarations.iter() {
            for src in &decl.sources {
                if matches!(
                    src.kind,
                    EnvSourceKind::DockerCompose | EnvSourceKind::ServicesYaml
                ) {
                    m.entry(decl.name.clone())
                        .or_default()
                        .insert(src.path.clone());
                }
            }
        }
        m.into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect()
    };

    let unused_parent_writes: Vec<String> = declarations
        .iter()
        .filter(|d| written_sites_by_name.contains_key(&d.name) && d.reads.is_empty())
        .map(|d| d.name.clone())
        .collect();

    let unread_orphans: Vec<String> = declarations
        .iter()
        .filter(|d| {
            d.sources.is_empty() && !d.reads.is_empty() && !is_runtime_provided_env(&d.name)
        })
        .map(|d| d.name.clone())
        .collect();

    let mut flows = Vec::new();

    for decl in declarations.iter_mut() {
        if let Some(write_sites) = written_sites_by_name.get(&decl.name)
            && decl.reads.is_empty()
            && !is_runtime_provided_env(&decl.name)
        {
            let near_matches: Vec<String> = unread_orphans
                .iter()
                .filter(|cand| is_near_env_name(&decl.name, cand))
                .cloned()
                .collect();
            decl.precedence_warnings
                .push(EnvWarning::WrittenByParentNeverRead {
                    write_sites: write_sites.clone(),
                    near_matches: near_matches.clone(),
                });
            flows.push(CrossProcessEnvFlow {
                name: decl.name.clone(),
                direction: "written-by-parent, never-read-by-child".to_string(),
                sites: write_sites.clone(),
                near_matches,
            });
        } else if decl.sources.is_empty()
            && !decl.reads.is_empty()
            && !is_runtime_provided_env(&decl.name)
        {
            let near_matches: Vec<String> = unused_parent_writes
                .iter()
                .filter(|cand| is_near_env_name(&decl.name, cand))
                .cloned()
                .collect();
            if !near_matches.is_empty() || inv.has_spawners {
                let read_sites: Vec<String> = decl
                    .reads
                    .iter()
                    .map(|r| match r.line {
                        Some(l) => format!("{}:{}", r.file, l),
                        None => r.file.clone(),
                    })
                    .collect();
                decl.precedence_warnings
                    .push(EnvWarning::ReadByChildNeverPassed {
                        read_sites: read_sites.clone(),
                        near_matches: near_matches.clone(),
                    });
                flows.push(CrossProcessEnvFlow {
                    name: decl.name.clone(),
                    direction: "read-by-child, never-passed-by-parent".to_string(),
                    sites: read_sites,
                    near_matches,
                });
            }
        }
    }

    flows.sort_by(|a, b| {
        a.direction
            .cmp(&b.direction)
            .then_with(|| a.name.cmp(&b.name))
    });
    flows
}

/// Deterministic near-name pairing (e.g. `COMFY_URL` <-> `COMFY_PORT`).
pub fn is_near_env_name(a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    let ta: Vec<&str> = a.split('_').filter(|t| !t.is_empty()).collect();
    let tb: Vec<&str> = b.split('_').filter(|t| !t.is_empty()).collect();
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let sa: HashSet<&str> = ta.iter().copied().collect();
    let sb: HashSet<&str> = tb.iter().copied().collect();
    let shared: Vec<&str> = sa.intersection(&sb).copied().collect();
    if !shared.is_empty() {
        let has_distinctive_stem = shared
            .iter()
            .any(|tok| tok.len() >= 3 && !matches!(*tok, "APP" | "API" | "ENV" | "MAX" | "MIN"));
        if has_distinctive_stem && (ta[0] == tb[0] || shared.len() * 2 >= sa.len().max(sb.len())) {
            return true;
        }
    }
    edit_distance_at_most(a, b, 3)
}

fn edit_distance_at_most(a: &str, b: &str, max: usize) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        prev = cur;
    }
    prev[b.len()] <= max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_name_pairs_comfy_url_and_comfy_port() {
        assert!(is_near_env_name("COMFY_URL", "COMFY_PORT"));
        assert!(!is_near_env_name("DATABASE_URL", "REDIS_PORT"));
    }
}
