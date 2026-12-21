//! Text universe: tracked non-AST config/infra files as first-class text.
//!
//! The structural snapshot only holds files an analyzer understands (code). A
//! repository's operational truth also lives in files no AST analyzer parses:
//! nginx `*.conf`, `Caddyfile*`, launchd/Info `*.plist`, `*.entitlements`,
//! `*.xcstrings`, `*.yaml`/`*.yml`, `*.toml` and `.env.example`. Before this
//! module `loct find --literal proxy_pass` returned zero hits while `loct tree`
//! listed the very file that contained it - the index and the tree disagreed
//! about what exists.
//!
//! This module owns ONE decision: which git-tracked paths belong to the text
//! universe, and how to read them. Consumers (`find --literal`, `occurrences`,
//! `find --regex`, `slice` of a config path) call into it instead of
//! re-deriving extension lists, so every surface sees the same files.
//!
//! Boundaries, stated so nobody has to guess:
//! - Tracked files only (`git ls-files`); without a git checkout a bounded
//!   directory walk with the standard ignore set is used instead.
//! - Real `.env` files are never part of the universe, only `.env.example`.
//! - Files over [`MAX_TEXT_FILE_BYTES`] and non-UTF-8 files are skipped, not
//!   truncated: a partial read would turn "no hit" into a lie.
//! - No structure is claimed. These files have no symbols, imports or
//!   consumers; the universe gives exact text and line numbers, nothing more.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use walkdir::WalkDir;

/// Upper bound for one text-universe file. Config/infra files are small; a
/// multi-megabyte `*.yaml` is a data dump, not configuration.
pub const MAX_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// File extensions (lowercase, no dot) that belong to the text universe.
const TEXT_EXTENSIONS: &[&str] = &[
    "conf",
    "caddy",
    "plist",
    "entitlements",
    "xcstrings",
    "yaml",
    "yml",
    "toml",
];

/// Hard cap on directory entries visited by the non-git fallback walk, so a
/// mis-pointed root (a home directory, a huge data tree) cannot stall a query.
const WALK_ENTRY_CAP: usize = 200_000;

/// Directory names never entered by the non-git fallback walk.
const WALK_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "coverage",
    ".loctree",
];

/// A text-universe file resolved on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFile {
    /// Repo-relative path with `/` separators.
    pub path: String,
    /// Line count of the file content.
    pub loc: usize,
    /// Short language label (`conf`, `caddy`, `plist`, `yaml`, ...).
    pub language: String,
}

/// Normalize a path to the repo-relative `/` form used across loctree surfaces.
fn normalize(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("./").to_string()
}

/// Does this repo-relative path belong to the text universe?
///
/// Matches by extension (`*.conf`, `*.yaml`, ...), by the extensionless
/// `Caddyfile*` family, and by `.env.example`. A real `.env` never matches.
pub fn is_text_universe_path(path: &str) -> bool {
    let normalized = normalize(path);
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    if name.is_empty() {
        return false;
    }
    if name.starts_with("Caddyfile") {
        return true;
    }
    if name == ".env.example" || name.ends_with(".env.example") {
        return true;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            let ext = ext.to_ascii_lowercase();
            TEXT_EXTENSIONS.contains(&ext.as_str())
        }
        _ => false,
    }
}

/// Short language label for a text-universe path.
pub fn text_language(path: &str) -> &'static str {
    let normalized = normalize(path);
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    if name.starts_with("Caddyfile") {
        return "caddy";
    }
    if name == ".env.example" || name.ends_with(".env.example") {
        return "env";
    }
    match name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("conf") => "conf",
        Some("caddy") => "caddy",
        Some("plist") => "plist",
        Some("entitlements") => "entitlements",
        Some("xcstrings") => "xcstrings",
        Some("yaml") | Some("yml") => "yaml",
        Some("toml") => "toml",
        _ => "text",
    }
}

/// Repo-relative paths of text-universe files under `root`, sorted.
///
/// Uses `git ls-files -z` so exactly the TRACKED set is listed; falls back to a
/// bounded directory walk when `root` is not inside a git checkout.
pub fn tracked_text_paths(root: &Path) -> Vec<String> {
    let mut paths = git_tracked_paths(root).unwrap_or_else(|| walk_paths(root));
    paths.retain(|path| is_text_universe_path(path));
    paths.sort();
    paths.dedup();
    paths
}

fn git_tracked_paths(root: &Path) -> Option<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| normalize(&String::from_utf8_lossy(chunk)))
            .collect(),
    )
}

fn walk_paths(root: &Path) -> Vec<String> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !(entry.file_type().is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| WALK_SKIP_DIRS.contains(&name)))
        })
        .flatten()
        .take(WALK_ENTRY_CAP)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(root)
                .ok()
                .map(|rel| normalize(&rel.to_string_lossy()))
        })
        .collect()
}

/// Read every text-universe file under `root` that the structural snapshot does
/// not already carry (`already_indexed` holds normalized snapshot paths).
///
/// Returns `(repo-relative path, content)` pairs ready to be appended to the
/// literal-scan input, sorted by path. Unreadable, non-UTF-8 and oversized files
/// are skipped silently - a skipped file is "not scanned", never "scanned clean".
pub fn read_text_universe(root: &Path, already_indexed: &HashSet<String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rel in tracked_text_paths(root) {
        if already_indexed.contains(&rel) {
            continue;
        }
        let full = root.join(&rel);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_TEXT_FILE_BYTES {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&full) {
            out.push((rel, text));
        }
    }
    out
}

/// Resolve one repo-relative path against the snapshot roots and describe it,
/// provided it is a text-universe path that exists as a regular, readable,
/// in-bounds file. `None` means "not a text-universe file", not "empty".
///
/// Used by `slice` / `focus` / `body` so a tracked config file that `loct tree`
/// shows is answered with a text-only result instead of `indexed=false`.
pub fn resolve_text_file(roots: &[String], rel: &str) -> Option<TextFile> {
    let rel = normalize(rel);
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|part| part == "..") {
        return None;
    }
    if !is_text_universe_path(&rel) {
        return None;
    }
    for root in roots {
        let root = PathBuf::from(root);
        let full = root.join(&rel);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_TEXT_FILE_BYTES {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&full) else {
            continue;
        };
        return Some(TextFile {
            language: text_language(&rel).to_string(),
            loc: text.lines().count(),
            path: rel,
        });
    }
    None
}
