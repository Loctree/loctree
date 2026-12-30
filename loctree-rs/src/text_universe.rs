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
//! - Files over [`MAX_TEXT_FILE_BYTES`] and binary files are excluded by policy.
//!   I/O and UTF-8 decoding failures make text coverage incomplete.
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
    indexed_skipped: Vec<(String, &'static str)>,
    overlay_skipped: Vec<(String, &'static str)>,
}

impl TrackedCoverage {
    /// Record the outcome of an indexed source read before moving on to the
    /// supplemental candidates. Each indexed path is counted exactly once.
    pub fn read_indexed(
        &mut self,
        path: &str,
        candidate: &Path,
        roots: &[&Path],
    ) -> Option<String> {
        match read_search_text(candidate, roots) {
            Ok(text) => Some(text),
            Err(kind) => {
                self.indexed_skipped.push((path.to_owned(), kind));
                None
            }
        }
    }

    pub(crate) fn read_overlay(
        &mut self,
        path: &str,
        candidate: &Path,
        root: &Path,
    ) -> Option<String> {
        match read_search_text(candidate, &[root]) {
            Ok(text) => Some(text),
            Err(kind) => {
                self.overlay_skipped.push((path.to_owned(), kind));
                None
            }
        }
    }

    /// The snapshot records some excluded names even when Git does not track
    /// them. Private paths are absent from every text scan by policy.
    pub fn record_snapshot_private_paths(&mut self, snapshot: &crate::snapshot::Snapshot) {
        let Some(diagnostics) = &snapshot.scan_diagnostics else {
            return;
        };
        let mut known: HashSet<_> = self
            .skipped
            .iter()
            .chain(&self.indexed_skipped)
            .map(|(path, _)| path.as_str())
            .collect();
        for path in diagnostics.buckets.iter().flat_map(|bucket| &bucket.sample) {
            if crate::fs_utils::is_private_source(Path::new(path)) && known.insert(path) {
                self.overlay_skipped.push((path.clone(), "private"));
            }
        }
    }

    pub fn record_snapshot_nested_repositories(
        snapshot: &crate::snapshot::Snapshot,
        results: &mut crate::analyzer::occurrences::OccurrenceResults,
        scope: crate::analyzer::occurrences::FileScope<'_>,
    ) {
        let Some(bucket) = snapshot.scan_diagnostics.as_ref().and_then(|diagnostics| {
            diagnostics
                .buckets
                .iter()
                .find(|bucket| bucket.reason == crate::fs_utils::GatherExclusionReason::NestedRepo)
        }) else {
            return;
        };
        let paths = bucket.sample.iter().filter(|path| {
            scope.matches(path)
                || scope.file.is_some_and(|selector| {
                    // A request inside the skipped checkout crosses the same boundary.
                    let selector = selector.trim().replace('\\', "/");
                    Path::new(selector.trim_start_matches("./")).starts_with(Path::new(path))
                })
        });
        let count = if scope.file.is_none() {
            bucket.count
        } else {
            paths.clone().count()
        };
        let sample = paths
            .take(crate::fs_utils::GATHER_SAMPLE_CAP)
            .cloned()
            .collect();
        results
            .universe
            .exclusions
            .retain(|entry| entry.kind != "nested_repo");
        if count > 0 {
            results
                .universe
                .exclusions
                .push(crate::analyzer::occurrences::UniverseExclusion {
                    kind: bucket.reason.as_str().to_string(),
                    files: Some(count),
                    reason: bucket.reason.describe().to_string(),
                    sample,
                });
        }
    }

    /// The CLI already has a snapshot denominator. Other callers start from
    /// the scanner's successful reads and add back the indexed omissions.
    pub fn apply_to_text(
        &self,
        results: &mut crate::analyzer::occurrences::OccurrenceResults,
        in_scope: impl Fn(&str) -> bool,
        has_snapshot_denominator: bool,
    ) {
        let universe = &mut results.universe;
        if let Some(total) = self.total {
            universe.tracked.files = Some(total);
            universe.tracked.note = "git ls-files at scan root".into();
            universe.tracked.inclusion = if self.skipped.iter().any(|(path, _)| in_scope(path)) {
                crate::analyzer::occurrences::UniverseInclusion::Conditional
            } else {
                crate::analyzer::occurrences::UniverseInclusion::Included
            };
        }
        let indexed_skipped = self
            .indexed_skipped
            .iter()
            .filter(|(path, _)| in_scope(path));
        let omitted = indexed_skipped.clone().count();
        if has_snapshot_denominator {
            universe.scanned_files = universe.indexed_files.saturating_sub(omitted);
            // Replace the inferred deficit with the recorded read outcomes.
            universe
                .exclusions
                .retain(|entry| entry.kind != "unreadable_or_non_utf8");
        } else {
            universe.indexed_files += omitted;
        }

        let tracked_skipped = self.skipped.iter().filter(|(path, _)| in_scope(path));
        let overlay_skipped = self
            .overlay_skipped
            .iter()
            .filter(|(path, _)| in_scope(path));
        let tracked_count = self.total.map_or(0, |_| tracked_skipped.clone().count());
        Self::add_exclusions(
            universe,
            indexed_skipped
                .chain(overlay_skipped)
                .chain(tracked_skipped),
            tracked_count,
        );
        universe.scan_complete = !universe.exclusions.iter().any(|entry| {
            entry.is_read_failure() || (universe.scanned_files == 0 && entry.kind == "nested_repo")
        });
        if results.total == 0 && universe.scan_complete {
            results.suggested_next.clear();
        }
        results.refresh_coverage_line();
        for note in results.universe.text_coverage_notes() {
            results.coverage_line.push_str("; ");
            results.coverage_line.push_str(&note);
        }
    }

    /// Keep the aggregate for existing clients. The other buckets partition
    /// that total, so a binary input is never counted as unreadable text.
    pub fn apply_to(
        &self,
        universe: &mut crate::analyzer::occurrences::IndexedUniverse,
        in_scope: impl Fn(&str) -> bool,
    ) {
        use crate::analyzer::occurrences::UniverseInclusion;
        let Some(total) = self.total else { return };
        universe.tracked.files = Some(total);
        universe.tracked.note = "git ls-files at scan root".into();
        universe.tracked.inclusion = UniverseInclusion::Included;
        let skipped = self.skipped.iter().filter(|(path, _)| in_scope(path));
        let count = skipped.clone().count();
        if count > 0 {
            universe.scan_complete = false;
            universe.tracked.inclusion = UniverseInclusion::Conditional;
            Self::add_exclusions(universe, skipped, count);
        }
    }

    fn add_exclusions<'a>(
        universe: &mut crate::analyzer::occurrences::IndexedUniverse,
        skipped: impl Iterator<Item = &'a (String, &'static str)>,
        tracked_count: usize,
    ) {
        use crate::analyzer::occurrences::UniverseExclusion;
        if tracked_count > 0 {
            universe.exclusions.push(UniverseExclusion {
                kind: "tracked_not_scanned".into(),
                files: Some(tracked_count),
                reason: "Total across tracked exclusions listed below".into(),
                sample: Vec::new(),
            });
        }
        let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (path, reason) in skipped {
            groups.entry(*reason).or_default().push(path);
        }
        for (kind, paths) in groups {
            let count = paths.len();
            let reason = match kind {
                "private" => "protected filename",
                "gitignored" => "matches Git ignore rules",
                "excluded" => "excluded by scan rules",
                "binary" => "binary file",
                "too_large" => "over 2 MiB",
                "non_regular" => "not a regular file",
                "not_indexed" => "outside the structural index",
                _ => "could not read or decode file",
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
    read_search_text(&full, &[root])
}

fn read_search_text(candidate: &Path, roots: &[&Path]) -> Result<String, &'static str> {
    use crate::fs_utils::{SanitizedPath, is_private_source};
    if is_private_source(candidate) {
        return Err("private");
    }
    let bytes = if roots.is_empty() {
        let resolved = candidate.canonicalize().map_err(|_| "unreadable")?;
        if is_private_source(&resolved) {
            return Err("private");
        }
        std::fs::read(resolved)
    } else {
        let resolved = SanitizedPath::within_any(roots, candidate).map_err(|_| "unreadable")?;
        if is_private_source(resolved.as_path()) {
            return Err("private");
        }
        std::fs::read(resolved.as_path())
    }
    .map_err(|_| "unreadable")?;
    if bytes.contains(&0) {
        return Err("binary");
    }
    String::from_utf8(bytes).map_err(|_| {
        if binary_extension(candidate) {
            "binary"
        } else {
            "unreadable_or_non_utf8"
        }
    })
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
    read_text_supplement_with_coverage(root, already_read, TrackedCoverage::default())
}

pub fn read_text_supplement_with_coverage(
    root: &Path,
    already_read: &HashSet<String>,
    coverage: TrackedCoverage,
) -> TextSupplement {
    // Match the walker: ignore prefixes and candidates must be in the
    // same canonical root even when the CLI was invoked on ".".
    let canonical = root.canonicalize();
    let root = canonical.as_deref().unwrap_or(root);
    let mut result = TextSupplement {
        coverage,
        ..Default::default()
    };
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
