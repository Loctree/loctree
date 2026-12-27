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
//! - Real `.env` files are never part of the universe, only the example, sample and template names.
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
    if name.is_empty() || crate::fs_utils::is_private_source(Path::new(&normalized)) {
        return false;
    }
    if name.starts_with("Caddyfile") {
        return true;
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) || name.ends_with(".env.example")
    {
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
    if matches!(
        name.to_ascii_lowercase().as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) || name.ends_with(".env.example")
    {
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

/// Tracked paths missing from the structural snapshot are text candidates,
/// including files under hidden directories. Keep the non-Git fallback narrow.
#[derive(Default)]
pub struct TextSupplement {
    pub contents: Vec<(String, String)>,
    pub coverage: TrackedCoverage,
}

#[derive(Default)]
pub struct TrackedCoverage {
    total: Option<usize>,
    skipped: Vec<(String, &'static str)>,
}

impl TrackedCoverage {
    pub fn apply(
        &self,
        results: &mut crate::analyzer::occurrences::OccurrenceResults,
        scope: crate::analyzer::occurrences::FileScope<'_>,
    ) {
        self.apply_to(&mut results.universe, |path| scope.matches(path));
        results.refresh_coverage_line();
    }

    /// Keep the aggregate for existing clients. The other buckets partition
    /// that total, so a binary input is never counted as unreadable text.
    pub fn apply_to(
        &self,
        universe: &mut crate::analyzer::occurrences::IndexedUniverse,
        in_scope: impl Fn(&str) -> bool,
    ) {
        use crate::analyzer::occurrences::{UniverseExclusion, UniverseInclusion};
        let Some(total) = self.total else { return };
        universe.tracked.files = Some(total);
        universe.tracked.note = "git ls-files at scan root".into();
        universe.tracked.inclusion = UniverseInclusion::Included;
        let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (path, reason) in &self.skipped {
            if in_scope(path) {
                groups.entry(*reason).or_default().push(path);
            }
        }
        if groups.is_empty() {
            return;
        }
        universe.scan_complete = false;
        universe.tracked.inclusion = UniverseInclusion::Conditional;
        universe.exclusions.push(UniverseExclusion {
            kind: "tracked_not_scanned".into(),
            files: Some(groups.values().map(Vec::len).sum()),
            reason: "Total across tracked exclusions listed below".into(),
            sample: Vec::new(),
        });
        for (kind, paths) in groups {
            let count = paths.len();
            let reason = match kind {
                "private" => "protected filename",
                "gitignored" => "matches Git ignore rules",
                "excluded" => "excluded by scan rules",
                "binary" => "binary or non-UTF-8",
                "too_large" => "over 2 MiB",
                "non_regular" => "not a regular file",
                "not_indexed" => "outside the structural index",
                _ => "could not read file",
            };
            universe.exclusions.push(UniverseExclusion {
                kind: kind.into(),
                files: Some(count),
                reason: reason.into(),
                sample: paths
                    .into_iter()
                    .take(if kind == "private" { count } else { 3 })
                    .cloned()
                    .collect(),
            });
        }
    }
}

fn binary_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            crate::analyzer::scan::BINARY_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        })
}

/// Unlike the directory walker's visibility check, ignore rules also apply to
/// force-added files. Keep the Git handle for one scan, never across requests.
struct SupplementPolicy(Option<git2::Repository>);

impl SupplementPolicy {
    fn new(root: &Path) -> Self {
        Self(git2::Repository::discover(root).ok())
    }

    fn exclusion(&self, path: &Path) -> Option<&'static str> {
        if crate::fs_utils::is_private_source(path) {
            return Some("private");
        }
        let repo = self.0.as_ref()?;
        let relative = path.strip_prefix(repo.workdir()?).ok()?;
        repo.is_path_ignored(relative)
            .unwrap_or(true)
            .then_some("gitignored")
    }
}

fn read_candidate(
    root: &Path,
    rel: &str,
    policy: &SupplementPolicy,
    ignores: &crate::fs_utils::IgnoreMatchers,
) -> Result<String, &'static str> {
    let full = root.join(rel);
    if let Some(reason) = policy.exclusion(&full) {
        return Err(reason);
    }
    if rel
        .split('/')
        .any(|part| matches!(part, ".git" | ".loctree"))
        || crate::fs_utils::matchers_exclude(ignores, &full)
    {
        return Err("excluded");
    }
    let meta = full.symlink_metadata().map_err(|_| "unreadable")?;
    if !meta.is_file() {
        return Err("non_regular");
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        return Err(if binary_extension(&full) {
            "binary"
        } else {
            "too_large"
        });
    }
    match crate::fs_utils::read_to_string_within(root, &full) {
        Ok(text) if text.contains('\0') => Err("binary"),
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Err("binary"),
        Err(_) => Err("unreadable"),
    }
}

/// Compare actual paths, not the size of a filtered result with all of Git.
pub fn symbol_coverage(root: &Path, indexed: &HashSet<&str>) -> TrackedCoverage {
    let Some(paths) = git_tracked_paths(root) else {
        return TrackedCoverage::default();
    };
    let mut coverage = TrackedCoverage {
        total: Some(paths.len()),
        ..Default::default()
    };
    for path in paths {
        if indexed.contains(path.as_str()) {
            continue;
        }
        let full = root.join(&path);
        let reason = if crate::fs_utils::is_private_source(&full) {
            "private"
        } else if binary_extension(&full) {
            "binary"
        } else {
            "not_indexed"
        };
        coverage.skipped.push((path, reason));
    }
    coverage
}

pub fn read_text_supplement(root: &Path, already_read: &HashSet<String>) -> TextSupplement {
    // Match the walker: ignore prefixes and candidates must be in the
    // same canonical root even when the CLI was invoked on ".".
    let canonical = root.canonicalize();
    let root = canonical.as_deref().unwrap_or(root);
    let mut result = TextSupplement::default();
    let mut paths = if let Some(paths) = git_tracked_paths(root) {
        result.coverage.total = Some(paths.len());
        paths
    } else {
        walk_paths(root)
            .into_iter()
            .filter(|p| is_text_universe_path(p))
            .collect()
    };
    paths.sort();
    paths.dedup();
    let ignores =
        crate::fs_utils::build_ignore_matchers(&crate::fs_utils::load_loctreeignore(root), root);
    let policy = SupplementPolicy::new(root);
    for rel in paths {
        if already_read.contains(&rel) {
            continue;
        }
        match read_candidate(root, &rel, &policy, &ignores) {
            Ok(text) => result.contents.push((rel, text)),
            Err(reason) => result.coverage.skipped.push((rel, reason)),
        }
    }
    result
}

/// Compatibility wrapper for callers that only need the scan input.
pub fn read_text_universe(root: &Path, already_indexed: &HashSet<String>) -> Vec<(String, String)> {
    read_text_supplement(root, already_indexed).contents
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
        let Ok(text) = crate::fs_utils::read_to_string_within(&root, &full) else {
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
