//! Handler for `loct doctor` cache identity and scope diagnostics.

#[cfg(test)]
use crate::test_env as env;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Iso8601};

use crate::cli::command::{DoctorOptions, GlobalOptions};
use crate::snapshot::{
    AnalysisGenerationMismatch, Snapshot, SnapshotMetadata, cache_base_dir, is_git_dirty,
    legacy_json_publish_enabled, metadata_commit_is_stale, normalize_roots_for_scope_compare,
    project_cache_dir, resolve_snapshot_root, validate_cache_base_for_root,
    validate_cache_override,
};
use crate::snapshot_db::{
    CHECKOUTS_DIR, CheckoutStore, SNAPSHOT_DB_FILE, StoreInspection, StoreStatus, checkout_dir,
    snapshot_db_generation,
};

use super::super::DispatchResult;
use super::resource_limits::{
    CACHE_ENUM_TIME_CEILING, EnumerationBudget, MAX_SNAPSHOT_METADATA_PARSE_BYTES,
    MAX_WALK_ENTRIES_PER_BUCKET, SnapshotMetadataRead, bounded_dir_size,
    read_snapshot_metadata_bounded,
};

const CACHE_WARNING_THRESHOLD_BYTES: u64 = 5_000_000_000;

/// Stable JSON output schema for `loct doctor`.
///
/// Schema version: `"1.2"`.
///
/// Consumers (CI gates, agent context packs, external tooling) may rely on:
/// - top-level fields: `schema_version`, `generated_at`, `entries`
/// - per-entry fields: `project_id`, `canonical_root`, `last_scan_branch`,
///   `last_scan_commit`, `last_scan_mtime`, `cache_size_bytes`,
///   `scope_state`, `fix_command`
/// - `scope_state` discriminator: `"Fresh" | "StaleCommit" | "DirtyWorktree"
///   | "ScopeMismatch" | "OtherVersion" | "Corrupt" | "NotFound"`
/// - optional top-level `enumeration` (added in `"1.2"`, audit class H):
///   `scope` (`"project-local" | "global"`), `complete`, `notes` — declares
///   what was walked and whether any ceiling truncated the pass
///
/// Schema bumps follow semver: bug fixes don't bump, additive fields are
/// minor (`"1.1"` → `"1.2"`), breaking changes are major (`"2.0"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema_version: String,
    pub generated_at: String,
    pub entries: Vec<CacheEntry>,
    /// Declared enumeration scope + truncation honesty (schema 1.2, audit
    /// class H). `None` for modes that walk nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enumeration: Option<EnumerationInfo>,
    /// One-line advisories that do not change a scope verdict, e.g. a stale
    /// in-tree `.loctree/context-atlas` beside a newer central cache (additive,
    /// omitted when empty, so schema `"1.2"` readers are unaffected).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What the doctor actually walked, and whether it finished. A truncated
/// pass must say so — never a polished "complete" over a partial walk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumerationInfo {
    /// `"project-local"` (default for `--cache`/`--scope`) or `"global"`
    /// (explicit `--list` opt-in).
    pub scope: String,
    /// False when a time/entry/size ceiling stopped the walk early.
    pub complete: bool,
    /// Human-readable notes for every ceiling hit or unreadable snapshot.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub project_id: String,
    pub canonical_root: Option<String>,
    pub last_scan_branch: Option<String>,
    pub last_scan_commit: Option<String>,
    pub last_scan_mtime: Option<String>,
    pub cache_size_bytes: Option<u64>,
    pub scope_state: Option<ScopeState>,
    pub fix_command: Option<String>,
    /// Per-checkout SQLite store summary (`snapshot_db::CheckoutStore::status`),
    /// filled when the entry is validated against a project root. Additive
    /// and omitted when absent, so schema `"1.2"` readers are unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_store: Option<StoreStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeState {
    Fresh,
    StaleCommit,
    DirtyWorktree,
    ScopeMismatch {
        expected: Vec<String>,
        actual: Vec<String>,
    },
    OtherVersion,
    Corrupt(String),
    NotFound,
}

/// Truncation-honesty accumulator for one enumeration pass.
#[derive(Debug, Default)]
struct EnumerationStats {
    incomplete: bool,
    notes: Vec<String>,
}

impl EnumerationStats {
    /// `complete` in report terms.
    fn complete(&self) -> bool {
        !self.incomplete
    }

    /// Informational note that does not invalidate completeness (e.g. one
    /// unreadable snapshot inside an otherwise fully-walked cache).
    fn note(&mut self, note: String) {
        self.notes.push(note);
    }

    /// A ceiling stopped the walk: the pass is no longer complete.
    fn note_truncation(&mut self, note: String) {
        self.incomplete = true;
        self.notes.push(note);
    }
}

pub fn run(opts: &DoctorOptions, global: &GlobalOptions) -> DispatchResult {
    let validation = if let Some(project) = opts.project.as_deref() {
        validate_cache_base_for_root(project)
    } else if opts.list {
        validate_cache_override()
    } else {
        std::env::current_dir().and_then(|root| validate_cache_base_for_root(&root))
    };
    if let Err(err) = validation {
        eprintln!("[loct][doctor] {err}");
        return DispatchResult::Exit(2);
    }

    if uses_legacy_doctor(opts, global) {
        return super::analysis::handle_doctor_command(opts, global);
    }

    // No mode flag picked → pick the right default for *this* invocation.
    // The setup skill instructs operators to call `doctor()` before any
    // edit window to compare fingerprint against the last call. The old
    // default (global cache list of every cached project) made that reflex
    // useless — operators got 9000+ tmp fixtures, not a diagnostic for the
    // current repo. New default: if cwd has a snapshot, report on that
    // project. Otherwise, hint at the available flags and fall back to the
    // historical `--list` so existing scripts that grep the output still
    // work.
    let default_storage;
    let opts_with_default: &DoctorOptions = if needs_default_mode(opts, global) {
        match infer_default_mode(opts) {
            DefaultMode::PerProject(root) => {
                default_storage = DoctorOptions {
                    scope: true,
                    project: Some(root),
                    ..opts.clone()
                };
                &default_storage
            }
            DefaultMode::NoProject { hint } => {
                // Cache limits: no implicit global cache walk. The historical
                // fallback (`--list` over every bucket) is exactly the
                // enumeration that peaked at 20.8 GiB RSS; global inspection
                // now requires the explicit `--list` opt-in.
                eprintln!("{hint}");
                let notice = "No loctree project detected here; nothing was walked. \
                     Global cache inspection requires opt-in: `loct doctor --list`.";
                // `--json` keeps stdout machine-parseable: the prose goes to
                // stderr and stdout carries a valid, empty report whose
                // `warnings` say why nothing was walked.
                if opts.json || global.json {
                    eprintln!("{notice}");
                    let report = DoctorReport {
                        schema_version: "1.2".to_string(),
                        generated_at: now_iso8601(),
                        entries: Vec::new(),
                        enumeration: None,
                        warnings: vec![notice.to_string()],
                    };
                    return match serde_json::to_string_pretty(&report) {
                        Ok(json) => {
                            println!("{json}");
                            DispatchResult::Exit(0)
                        }
                        Err(err) => {
                            eprintln!("[loct][doctor] failed to serialize report: {err}");
                            DispatchResult::Exit(1)
                        }
                    };
                }
                println!("{notice}");
                return DispatchResult::Exit(0);
            }
        }
    } else {
        opts
    };

    // --fix and explicit `--project` (without --list/--cache) need scope_state
    // populated so doctor always performs the same project-local checks in text
    // and `--json` modes (handles `loct doctor --project "$PWD" --json`).
    let effective_storage;
    let opts_for_report: &DoctorOptions = if (opts_with_default.fix
        || (opts_with_default.project.is_some()
            && !opts_with_default.list
            && !opts_with_default.cache))
        && !opts_with_default.scope
    {
        effective_storage = DoctorOptions {
            scope: true,
            ..opts_with_default.clone()
        };
        &effective_storage
    } else {
        opts_with_default
    };

    let mut report = match build_report(opts_for_report) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("[loct][doctor] {err:#}");
            return DispatchResult::Exit(1);
        }
    };

    if opts_with_default.fix {
        match run_fix(&report, opts_with_default) {
            Ok(()) => match build_report(opts_for_report) {
                Ok(refreshed) => report = refreshed,
                Err(err) => {
                    eprintln!("[loct][doctor] post-fix rebuild failed: {err:#}");
                    return DispatchResult::Exit(1);
                }
            },
            Err(FixError::NeedsTty) => {
                eprintln!("{FIX_NEEDS_TTY_MESSAGE}");
                return DispatchResult::Exit(2);
            }
            Err(FixError::Other(err)) => {
                eprintln!("[loct][doctor] {err:#}");
                return DispatchResult::Exit(1);
            }
        }
    }

    report.warnings = stale_atlas_warnings(&report, opts_for_report);

    if opts_with_default.json || global.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("[loct][doctor] failed to serialize report: {err}");
                return DispatchResult::Exit(1);
            }
        }
    } else {
        render_human(&report);
        for warning in &report.warnings {
            println!("warning: {warning}");
        }
    }
    // Exit honesty: a corrupt store is a failed check in text AND json form.
    // The global `--list` inventory stays informational.
    if !opts_for_report.list && has_hard_store_corruption(&report) {
        return DispatchResult::Exit(1);
    }
    DispatchResult::Exit(0)
}

/// True when any validated entry reports a corrupt or unreadable store.
fn has_hard_store_corruption(report: &DoctorReport) -> bool {
    report
        .entries
        .iter()
        .any(|entry| matches!(entry.scope_state, Some(ScopeState::Corrupt(_))))
}

/// A pre-0.16 in-tree `.loctree/context-atlas` that still sits next to the
/// central cache atlas. Names the active `atlas_dir` so the operator knows
/// which copy `loct context` actually reads. Project-local modes only: the
/// global `--list` inventory does not stat every cached project.
fn stale_atlas_roots(report: &DoctorReport, opts: &DoctorOptions) -> Vec<String> {
    if opts.list {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut roots = Vec::new();
    for entry in &report.entries {
        let Some(root) = entry.canonical_root.as_deref() else {
            continue;
        };
        if !seen.insert(root.to_string()) {
            continue;
        }
        if super::context::atlas::legacy_atlas_staleness_line(std::path::Path::new(root)).is_some()
        {
            roots.push(root.to_string());
        }
    }
    roots
}

fn stale_atlas_warnings(report: &DoctorReport, opts: &DoctorOptions) -> Vec<String> {
    stale_atlas_roots(report, opts)
        .into_iter()
        .filter_map(|root| {
            super::context::atlas::legacy_atlas_staleness_line(std::path::Path::new(&root))
        })
        .collect()
}

fn uses_legacy_doctor(opts: &DoctorOptions, global: &GlobalOptions) -> bool {
    !global.json
        && !opts.cache
        && !opts.scope
        && !opts.list
        && !opts.json
        && !opts.fix
        && !opts.yes
        && opts.project.is_none()
        && (opts.include_tests || opts.apply_suppressions || !opts.roots.is_empty())
}

/// True when the operator did not pick a mode flag and the handler should
/// pick a sensible default. Mode flags are: `--cache`, `--scope`, `--list`,
/// `--fix`, `--project`, `--json`. Anything else (positional roots,
/// `--include-tests`, `--apply-suppressions`) is handled by the legacy
/// doctor path above and never reaches this function in default mode.
fn needs_default_mode(opts: &DoctorOptions, _global: &GlobalOptions) -> bool {
    // `--json` / global `--json` choose the output FORMAT, not the scope. A
    // bare `loct doctor --json` must run the same per-project checks as bare
    // `loct doctor`; treating json as an explicit mode produced `entries: []`
    // while the text form reported an issue for the same checkout.
    !opts.cache
        && !opts.scope
        && !opts.list
        && !opts.fix
        && opts.project.is_none()
        && opts.roots.is_empty()
}

/// What the handler should do when the operator typed bare `loct doctor`.
enum DefaultMode {
    /// The current working directory has a recognizable snapshot; run a
    /// per-project scope diagnostic for it (the Living Tree fingerprint
    /// check that the `setup` skill assumes).
    PerProject(PathBuf),
    /// No snapshot near the cwd. Emit the hint and walk NOTHING — the
    /// historical implicit fallback to the global `--list` violated the
    /// no-global-walk-without-opt-in contract.
    NoProject { hint: String },
}

/// Decide whether the cwd looks like a scanned project (so we can default
/// to per-project diagnostic mode) or whether to keep the historical global
/// list. Detection uses the same `Snapshot::find_loctree_root` walk that
/// every other doctor entry point uses, so all three sources of truth
/// (parser, MCP guard, CLI guard) agree on what counts as "a project here".
fn infer_default_mode(_opts: &DoctorOptions) -> DefaultMode {
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(err) => {
            return DefaultMode::NoProject {
                hint: format!(
                    "[loct][doctor] could not resolve cwd ({err}); \
                     use `loct doctor --list` for the bounded global cache inventory."
                ),
            };
        }
    };

    match Snapshot::find_loctree_root(&cwd) {
        Some(project_root) => DefaultMode::PerProject(project_root),
        None => DefaultMode::NoProject {
            hint: format!(
                "[loct][doctor] no snapshot found near {}.\n\
                 [loct][doctor] hint: run `loct scan` to enable the per-project diagnostic, \
                 use `loct doctor --scope --project <PATH>` for an explicit project, \
                 or opt in to the global cache inventory with `loct doctor --list`.",
                cwd.display()
            ),
        },
    }
}

fn build_report(opts: &DoctorOptions) -> Result<DoctorReport> {
    // Fail closed outside a project when no explicit target was supplied.
    let resolved_project: Option<PathBuf> = if let Some(project) = &opts.project {
        if opts.scope {
            Some(resolve_snapshot_root(std::slice::from_ref(project)))
        } else {
            Some(project.clone())
        }
    } else if (opts.scope || opts.cache) && !opts.list {
        let cwd = std::env::current_dir().context("resolve cwd for project-local doctor")?;
        match Snapshot::find_loctree_root(&cwd) {
            Some(root) => Some(root),
            None => anyhow::bail!(
                "--scope/--cache are project-local by default and no snapshot was found near {}.\n\
                 Pass --project <root>, run `loct scan` first, or opt in to the bounded global \
                 inventory with `loct doctor --list`.",
                cwd.display()
            ),
        }
    } else {
        None
    };

    // `target_id` is the SHA-256-prefix project_id derived from `--project`.
    // We pass it as a plain string to `enumerate_cache_entries` so the
    // operator-supplied path NEVER reaches a filesystem sink — only string
    // equality against `entry.file_name()` of locally-iterated cache dirs.
    let target_id: Option<String> = resolved_project.as_deref().map(project_id_for);

    let (mut entries, corrupt_reasons, enumeration) = if opts.list || opts.cache || opts.scope {
        let (entries, corrupt_reasons, stats) =
            enumerate_cache_entries_detailed(target_id.as_deref())?;
        let scope = if target_id.is_some() {
            "project-local"
        } else {
            "global"
        };
        (
            entries,
            corrupt_reasons,
            Some(EnumerationInfo {
                scope: scope.to_string(),
                complete: stats.complete(),
                notes: stats.notes,
            }),
        )
    } else {
        (Vec::new(), HashMap::new(), None)
    };

    if opts.scope {
        annotate_scope_with_diagnostics(
            &mut entries,
            resolved_project.as_deref(),
            &corrupt_reasons,
        );
    }

    Ok(DoctorReport {
        schema_version: "1.2".to_string(),
        generated_at: now_iso8601(),
        entries,
        enumeration,
        warnings: Vec::new(),
    })
}

/// Populate `scope_state` and `fix_command` for every entry. When
/// `requested_root` is `Some`, all entries are validated against that root
/// (the operator's `--project` choice). Otherwise each entry is validated
/// against its own canonical root.
///
/// If `requested_root` is `Some` but no entry was enumerated for that root
/// (the cache is empty for that project), a synthetic `NotFound` entry is
/// appended so the operator sees the gap rather than a silent empty list.
#[cfg(test)]
fn annotate_scope(entries: &mut Vec<CacheEntry>, requested_root: Option<&Path>) {
    annotate_scope_with_diagnostics(entries, requested_root, &HashMap::new());
}

fn annotate_scope_with_diagnostics(
    entries: &mut Vec<CacheEntry>,
    requested_root: Option<&Path>,
    corrupt_reasons: &HashMap<String, String>,
) {
    for entry in entries.iter_mut() {
        let canonical_path = entry.canonical_root.as_deref().map(PathBuf::from);
        let asked_root: Option<&Path> = requested_root.or(canonical_path.as_deref());
        let corrupt_reason = corrupt_reasons.get(&entry.project_id).map(String::as_str);
        let state = validate_scope_with_reason(entry, asked_root, corrupt_reason);
        if entry.canonical_root.is_none()
            && matches!(state, ScopeState::NotFound | ScopeState::OtherVersion)
            && let Some(root) = asked_root
        {
            entry.canonical_root = Some(root.display().to_string());
        }
        let project_root = asked_root.unwrap_or(Path::new("."));
        entry.fix_command = fix_command_for(&state, project_root);
        entry.scope_state = Some(state);
        // Meta rows + git HEAD only; never hydrates the store's payloads.
        entry.checkout_store = asked_root.and_then(|root| CheckoutStore::status(root).ok());
    }

    if entries.is_empty()
        && let Some(project_root) = requested_root
    {
        entries.push(CacheEntry {
            project_id: project_id_for(project_root),
            canonical_root: Some(project_root.display().to_string()),
            last_scan_branch: None,
            last_scan_commit: None,
            last_scan_mtime: None,
            cache_size_bytes: None,
            scope_state: Some(ScopeState::NotFound),
            fix_command: Some(format!("loct scan {}", project_root.display())),
            checkout_store: CheckoutStore::status(project_root).ok(),
        });
    }
}

/// Classify a single cache entry against the operator's expected scope.
///
/// Validation reuses three existing sources of truth:
/// 1. `resolve_snapshot_root` — same project-root resolution as `loct scan`
/// 2. `normalize_roots_for_scope_compare` — same canonical-form comparator
///    used by the CLI guard (`load_or_create_snapshot_for_roots`) and the
///    MCP guard (`get_snapshot`)
/// 3. `Snapshot::is_commit_stale` + `is_git_dirty` — same staleness gates
///    used elsewhere; we split them so the operator sees *why* something
///    is stale.
fn validate_scope(entry: &CacheEntry, requested_root: Option<&Path>) -> ScopeState {
    let canonical_root = match &entry.canonical_root {
        Some(value) => PathBuf::from(value),
        None => return ScopeState::Corrupt("no canonical_root in cached snapshot".into()),
    };

    let asked_root = requested_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| canonical_root.clone());

    load_and_validate_scope(&asked_root)
}

fn validate_scope_with_reason(
    entry: &CacheEntry,
    requested_root: Option<&Path>,
    corrupt_reason: Option<&str>,
) -> ScopeState {
    if let Some(reason) = corrupt_reason {
        return ScopeState::Corrupt(reason.to_string());
    }
    if entry.canonical_root.is_none()
        && let Some(asked_root) = requested_root
    {
        return load_and_validate_scope(asked_root);
    }
    validate_scope(entry, requested_root)
}

fn load_and_validate_scope(asked_root: &Path) -> ScopeState {
    // Metadata only: a multi-hundred-MiB payload is never hydrated to
    // answer a scope question.
    let metadata = match Snapshot::load_metadata(asked_root) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return if has_index_from_another_version(asked_root) {
                ScopeState::OtherVersion
            } else {
                ScopeState::NotFound
            };
        }
        Err(err)
            if err
                .get_ref()
                .is_some_and(|source| source.is::<AnalysisGenerationMismatch>()) =>
        {
            return ScopeState::OtherVersion;
        }
        Err(err) => return ScopeState::Corrupt(format!("load failed: {err}")),
    };
    validate_loaded_metadata(&metadata, asked_root)
}

// A versioned filename is enough to identify an incompatible slot. Do not
// open it: readers of older versions use its access time for cache retention.
fn has_index_from_another_version(root: &Path) -> bool {
    let dir = checkout_dir(root);
    if dir.is_symlink() || dir.parent().is_some_and(Path::is_symlink) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .take(MAX_WALK_ENTRIES_PER_BUCKET as usize)
        .flatten()
        .any(|entry| {
            let name = entry.file_name();
            name.to_str().is_some_and(|name| {
                name != SNAPSHOT_DB_FILE
                    && (name == "snapshot.db" || snapshot_db_generation(name).is_some())
            }) && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
}

fn validate_loaded_metadata(metadata: &SnapshotMetadata, asked_root: &Path) -> ScopeState {
    if first_root(metadata).is_none() {
        return ScopeState::Corrupt("no canonical_root in cached snapshot".into());
    }
    let snapshot_root = resolve_snapshot_root(&[asked_root.to_path_buf()]);
    let requested = normalize_roots_for_scope_compare(std::iter::once(asked_root), &snapshot_root);
    let actual =
        normalize_roots_for_scope_compare(metadata.roots.iter().map(Path::new), &snapshot_root);

    if requested != actual {
        return ScopeState::ScopeMismatch {
            expected: requested,
            actual,
        };
    }

    if metadata_commit_is_stale(metadata, &snapshot_root) {
        return ScopeState::StaleCommit;
    }
    if matches!(is_git_dirty(&snapshot_root), Some(true)) {
        return ScopeState::DirtyWorktree;
    }
    ScopeState::Fresh
}

/// Suggested resolution for a non-Fresh scope state. The string is
/// machine-discoverable (looks like a real CLI invocation) and human-readable.
fn fix_command_for(state: &ScopeState, project_root: &Path) -> Option<String> {
    let display = project_root.display();
    match state {
        ScopeState::Fresh => None,
        // `loct scan` takes the project as a positional path (it has no
        // `--project` flag); `--fresh` is a global flag.
        ScopeState::StaleCommit | ScopeState::DirtyWorktree => {
            Some(format!("loct scan --fresh {display}"))
        }
        ScopeState::ScopeMismatch { .. } => Some(format!("loct doctor --fix --project {display}")),
        ScopeState::Corrupt(_) => Some(format!("manual: investigate {display}")),
        ScopeState::OtherVersion | ScopeState::NotFound => Some(format!("loct scan {display}")),
    }
}

/// Compute the project_id (same SHA-256 prefix used by the global cache)
/// for an arbitrary root. `project_cache_dir` returns
/// `<cache>/projects/<project_id>`; the final segment is the id.
fn project_id_for(root: &Path) -> String {
    project_cache_dir(root)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_default()
}

const FIX_NEEDS_TTY_MESSAGE: &str =
    "[loct][doctor] --fix requires either a TTY or --yes flag for non-interactive use";

/// Internal error type for `run_fix`. Distinguishes the "needs a TTY"
/// non-interactive failure (exit code 2 — recoverable by the operator
/// adding `--yes`) from generic IO/parse errors (exit code 1).
#[derive(Debug)]
enum FixError {
    NeedsTty,
    Other(anyhow::Error),
}

impl From<anyhow::Error> for FixError {
    fn from(err: anyhow::Error) -> Self {
        FixError::Other(err)
    }
}

/// Walk the report's scope-mismatched entries and purge each one's flat
/// fallback snapshot, optionally with per-entry interactive confirmation.
///
/// Discipline:
/// - Operates ONLY on entries whose `scope_state == ScopeMismatch`. Fresh,
///   StaleCommit, DirtyWorktree, Corrupt, and NotFound are never touched.
/// - Stale/dirty/corrupt entries get a hint via `render_human`; the operator
///   resolves them with `loct scan --fresh`, not with `--fix`.
/// - Purge action removes only the flat fallback (`<project_id>/snapshot.json`).
///   It does NOT touch the per-scan `<branch>@<commit>/snapshot.json`
///   subdirectories: those are real history, not the contamination class
///   the MCP scope guard catches.
/// - In non-interactive mode (stdin not a TTY) without `--yes`, returns
///   `FixError::NeedsTty` so the caller can exit with code 2 instead of
///   silently auto-purging. No accidental purges in CI.
fn run_fix(report: &DoctorReport, opts: &DoctorOptions) -> std::result::Result<(), FixError> {
    use std::io::Write;

    let mismatches: Vec<&CacheEntry> = report
        .entries
        .iter()
        .filter(|entry| matches!(entry.scope_state, Some(ScopeState::ScopeMismatch { .. })))
        .collect();
    let stale_roots = stale_atlas_roots(report, opts);

    if mismatches.is_empty() && stale_roots.is_empty() {
        eprintln!(
            "[loct][doctor] no scope-mismatched cache entries or stale in-tree atlases to fix."
        );
        return Ok(());
    }

    #[cfg(not(test))]
    let is_tty = crate::cli::stdin_is_interactive_human();
    #[cfg(test)]
    let is_tty = false;
    if !is_tty && !opts.yes {
        return Err(FixError::NeedsTty);
    }

    if opts.yes {
        if !mismatches.is_empty() {
            eprintln!(
                "[loct][doctor] about to purge {} scope-mismatched cache entr{}:",
                mismatches.len(),
                if mismatches.len() == 1 { "y" } else { "ies" }
            );
            for entry in &mismatches {
                eprintln!(
                    "  {} ({})",
                    entry.project_id,
                    entry.canonical_root.as_deref().unwrap_or("?")
                );
            }
            eprintln!("(--yes given; proceeding without per-entry prompt.)");
            for entry in &mismatches {
                purge_flat_fallback(entry).map_err(FixError::from)?;
                eprintln!("  purged {}", entry.project_id);
            }
        }
        for root in &stale_roots {
            let clean = super::context::atlas::clean_legacy_in_tree_atlas(Path::new(root))
                .map_err(|err| FixError::Other(anyhow::Error::from(err)))?;
            eprintln!(
                "[loct][doctor] cleaned stale in-tree context atlas at {} ({} file(s) removed, {} non-loctree item(s) preserved)",
                clean.legacy_dir.display(),
                clean.removed_files.len(),
                clean.preserved_files.len()
            );
        }
        return Ok(());
    }

    for entry in &mismatches {
        eprint!(
            "[loct][doctor] purge scope-mismatched cache for {} ({})? [y/N]: ",
            entry.project_id,
            entry.canonical_root.as_deref().unwrap_or("?")
        );
        std::io::stderr().flush().ok();
        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .map_err(|err| FixError::Other(anyhow::Error::from(err)))?;
        if input.trim().eq_ignore_ascii_case("y") {
            purge_flat_fallback(entry).map_err(FixError::from)?;
            eprintln!("  purged.");
        } else {
            eprintln!("  skipped.");
        }
    }
    for root in &stale_roots {
        eprint!(
            "[loct][doctor] clean stale Loctree files from {}/.loctree/context-atlas? [y/N]: ",
            root
        );
        std::io::stderr().flush().ok();
        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .map_err(|err| FixError::Other(anyhow::Error::from(err)))?;
        if input.trim().eq_ignore_ascii_case("y") {
            let clean = super::context::atlas::clean_legacy_in_tree_atlas(Path::new(root))
                .map_err(|err| FixError::Other(anyhow::Error::from(err)))?;
            eprintln!(
                "  cleaned {} file(s), preserved {} non-loctree item(s).",
                clean.removed_files.len(),
                clean.preserved_files.len()
            );
        } else {
            eprintln!("  skipped.");
        }
    }
    Ok(())
}

/// Remove the flat-fallback snapshot for a cache entry (the file the MCP
/// scope guard treats as untrusted). Per-scan `<branch>@<commit>/`
/// directories are intentionally left alone — they are immutable scan
/// history, not contamination.
fn purge_flat_fallback(entry: &CacheEntry) -> Result<()> {
    let flat_path = cache_base_dir()
        .join("projects")
        .join(&entry.project_id)
        .join("snapshot.json");
    match fs::remove_file(&flat_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", flat_path.display())),
    }
}

/// Walk the on-disk cache and assemble one [`CacheEntry`] per `<cache>/projects/<id>/`
/// directory. When `target_id` is `Some`, only the matching project_id is
/// inspected; the comparison is a plain string equality against
/// `DirEntry::file_name()`, so the operator-supplied `--project` value never
/// reaches a filesystem sink — only a hash-derived id does.
///
/// All filesystem reads use **local-call sources**: the outer `read_dir`
/// targets `cache_base_dir().join("projects")`, every nested path is
/// derived from `DirEntry::path()` (a value produced by the iteration
/// itself, not a function parameter). This is what keeps the
/// path-traversal taint analyzer satisfied without `nosemgrep` annotations.
///
/// Resource discipline: the whole pass carries a
/// wall-clock budget, snapshot metadata is stream-parsed behind a size
/// ceiling instead of whole-file `fs::read`, and per-bucket size walks are
/// entry-capped. Every ceiling or filesystem error lands in
/// [`EnumerationStats`] — a partial walk must never present itself as a
/// complete inventory. An unreadable snapshot degrades that one entry (with a
/// note) instead of aborting the whole diagnostic.
fn size_walk_incomplete_note(project_id: &str) -> String {
    format!(
        "size walk for {project_id} incomplete: entry/time ceiling or \
         filesystem/traversal/metadata error; cache_size_bytes is a lower bound"
    )
}

#[derive(Default)]
struct BucketDirs {
    project_dir: Option<PathBuf>,
    checkout_dir: Option<PathBuf>,
}

enum LegacyMetadataOutcome {
    Absent,
    Healthy {
        metadata: Box<SnapshotMetadata>,
        mtime: SystemTime,
    },
    Corrupt {
        mtime: SystemTime,
        reason: String,
    },
}

fn collect_dir_buckets(
    dir: &Path,
    target_id: Option<&str>,
    buckets: &mut BTreeMap<String, BucketDirs>,
    is_checkout: bool,
) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let entries =
        fs::read_dir(dir).with_context(|| format!("read cache directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read cache entry under {}", dir.display()))?;
        let file_type = entry.file_type().with_context(|| {
            format!("read file type for cache entry {}", entry.path().display())
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let project_id = entry.file_name().to_string_lossy().to_string();
        if let Some(wanted) = target_id
            && project_id != wanted
        {
            continue;
        }
        let slot = buckets.entry(project_id).or_default();
        if is_checkout {
            slot.checkout_dir = Some(entry.path());
        } else {
            slot.project_dir = Some(entry.path());
        }
    }
    Ok(())
}

fn read_legacy_project_metadata(
    project_id: &str,
    project_dir: &Path,
    stats: &mut EnumerationStats,
) -> Result<LegacyMetadataOutcome> {
    let mut candidates: Vec<(PathBuf, SystemTime)> = Vec::new();

    // Conventional snapshot locations we check first.
    for fixed_path in [
        project_dir.join("latest").join("snapshot.json"),
        project_dir.join("snapshot.json"),
    ] {
        if let Ok(metadata) = fs::metadata(&fixed_path)
            && metadata.is_file()
            && let Ok(modified) = metadata.modified()
        {
            candidates.push((fixed_path, modified));
        }
    }

    // Fall back to per-scan `<branch>@<commit>/snapshot.json` subdirs.
    if candidates.is_empty() {
        let children = fs::read_dir(project_dir).with_context(|| {
            format!(
                "read cache project {project_id} directory {}",
                project_dir.display()
            )
        })?;
        for child in children {
            let child = child.with_context(|| {
                format!(
                    "read cache project {project_id} entry under {}",
                    project_dir.display()
                )
            })?;
            let child_type = child.file_type().with_context(|| {
                format!(
                    "read file type for cache project {project_id} entry {}",
                    child.path().display()
                )
            })?;
            if !child_type.is_dir() {
                continue;
            }
            let candidate_path = child.path().join("snapshot.json");
            if let Ok(metadata) = fs::metadata(&candidate_path)
                && metadata.is_file()
                && let Ok(modified) = metadata.modified()
            {
                candidates.push((candidate_path, modified));
            }
        }
    }

    // Pick the most recent snapshot (mtime, tie-break on path).
    candidates.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    let Some((path, mtime)) = candidates.last().cloned() else {
        return Ok(LegacyMetadataOutcome::Absent);
    };

    // The published view carries the served metadata in a few KiB;
    // prefer it so large payloads are not skipped by the parse ceiling.
    if let SnapshotMetadataRead::Parsed(metadata) = read_snapshot_metadata_bounded(
        &path.with_file_name("snapshot.view.json"),
        MAX_SNAPSHOT_METADATA_PARSE_BYTES,
    ) {
        return Ok(LegacyMetadataOutcome::Healthy { metadata, mtime });
    }

    match read_snapshot_metadata_bounded(&path, MAX_SNAPSHOT_METADATA_PARSE_BYTES) {
        SnapshotMetadataRead::Parsed(metadata) => {
            Ok(LegacyMetadataOutcome::Healthy { metadata, mtime })
        }
        SnapshotMetadataRead::OversizeSkipped { size_bytes } => {
            let reason = format!(
                "snapshot metadata skipped: {} is {size_bytes} bytes, above the {MAX_SNAPSHOT_METADATA_PARSE_BYTES}-byte parse ceiling",
                path.display()
            );
            stats.note(format!(
                "snapshot metadata for {project_id} skipped: {reason}"
            ));
            Ok(LegacyMetadataOutcome::Corrupt { mtime, reason })
        }
        SnapshotMetadataRead::Unreadable => {
            let reason = format!(
                "snapshot metadata unreadable or unparseable: {}",
                path.display()
            );
            stats.note(format!(
                "snapshot metadata for {project_id} unreadable: {reason}"
            ));
            Ok(LegacyMetadataOutcome::Corrupt { mtime, reason })
        }
    }
}

#[cfg(test)]
fn enumerate_cache_entries(target_id: Option<&str>) -> Result<(Vec<CacheEntry>, EnumerationStats)> {
    let (entries, _corrupt, stats) = enumerate_cache_entries_detailed(target_id)?;
    Ok((entries, stats))
}

fn enumerate_cache_entries_detailed(
    target_id: Option<&str>,
) -> Result<(Vec<CacheEntry>, HashMap<String, String>, EnumerationStats)> {
    let base = cache_base_dir();
    let projects_dir = base.join("projects");
    let checkouts_dir = base.join(CHECKOUTS_DIR);
    let mut stats = EnumerationStats::default();
    if !projects_dir.exists() && !checkouts_dir.exists() {
        return Ok((Vec::new(), HashMap::new(), stats));
    }

    let budget = EnumerationBudget::start(CACHE_ENUM_TIME_CEILING);
    let mut buckets: BTreeMap<String, BucketDirs> = BTreeMap::new();
    collect_dir_buckets(&projects_dir, target_id, &mut buckets, false)?;
    collect_dir_buckets(&checkouts_dir, target_id, &mut buckets, true)?;

    let prefer_legacy = legacy_json_publish_enabled();
    let mut entries = Vec::new();
    let mut corrupt_reasons = HashMap::new();
    let mut skipped_time_ceiling: usize = 0;

    for (project_id, dirs) in buckets {
        if budget.exceeded() {
            skipped_time_ceiling += 1;
            continue;
        }

        let (db_inspection, db_mtime) = match &dirs.checkout_dir {
            Some(checkout_dir) => {
                let db_path = checkout_dir.join(SNAPSHOT_DB_FILE);
                let inspection = CheckoutStore::inspect_at(&db_path);
                let mtime = fs::metadata(&db_path).and_then(|m| m.modified()).ok();
                (inspection, mtime)
            }
            None => (StoreInspection::Absent, None),
        };

        let legacy_outcome = match &dirs.project_dir {
            Some(project_dir) => {
                read_legacy_project_metadata(&project_id, project_dir, &mut stats)?
            }
            None => LegacyMetadataOutcome::Absent,
        };

        let (metadata, mtime, mut corrupt_reason) = if prefer_legacy {
            match legacy_outcome {
                LegacyMetadataOutcome::Healthy { metadata, mtime } => {
                    (Some(*metadata), Some(mtime), None)
                }
                LegacyMetadataOutcome::Corrupt { mtime, reason } => {
                    (None, Some(mtime), Some(reason))
                }
                LegacyMetadataOutcome::Absent => match db_inspection {
                    StoreInspection::Healthy { metadata } => (Some(*metadata), db_mtime, None),
                    StoreInspection::Corrupt(reason) => {
                        stats.note(format!(
                            "snapshot store for {project_id} corrupt or unreadable: {reason}"
                        ));
                        (None, db_mtime, Some(reason))
                    }
                    StoreInspection::Absent => (None, None, None),
                },
            }
        } else {
            match db_inspection {
                StoreInspection::Healthy { metadata } => (Some(*metadata), db_mtime, None),
                StoreInspection::Corrupt(reason) => {
                    stats.note(format!(
                        "snapshot store for {project_id} corrupt or unreadable: {reason}"
                    ));
                    (None, db_mtime, Some(reason))
                }
                StoreInspection::Absent => match legacy_outcome {
                    LegacyMetadataOutcome::Healthy { metadata, mtime } => {
                        (Some(*metadata), Some(mtime), None)
                    }
                    LegacyMetadataOutcome::Corrupt { mtime, reason } => {
                        (None, Some(mtime), Some(reason))
                    }
                    LegacyMetadataOutcome::Absent => (None, None, None),
                },
            }
        };

        let canonical_root = metadata.as_ref().and_then(first_root);
        if metadata.is_some() && canonical_root.is_none() && corrupt_reason.is_none() {
            stats.note(format!(
                "snapshot metadata for {project_id} has no canonical_root"
            ));
            corrupt_reason = Some("no canonical_root in cached snapshot".to_string());
        }

        let mut total_bytes: u64 = 0;
        let mut size_truncated = false;
        for dir in [dirs.checkout_dir.as_deref(), dirs.project_dir.as_deref()]
            .into_iter()
            .flatten()
        {
            let sample = bounded_dir_size(dir, MAX_WALK_ENTRIES_PER_BUCKET, Some(&budget));
            total_bytes = total_bytes.saturating_add(sample.bytes);
            size_truncated |= sample.truncated;
        }
        if size_truncated {
            stats.note_truncation(size_walk_incomplete_note(&project_id));
        }

        if let Some(reason) = corrupt_reason {
            corrupt_reasons.insert(project_id.clone(), reason);
        }

        entries.push(CacheEntry {
            project_id,
            canonical_root,
            last_scan_branch: metadata.as_ref().and_then(|meta| meta.git_branch.clone()),
            last_scan_commit: metadata.as_ref().and_then(|meta| meta.git_commit.clone()),
            last_scan_mtime: mtime.map(format_system_time),
            cache_size_bytes: Some(total_bytes),
            scope_state: None,
            fix_command: None,
            checkout_store: None,
        });
    }

    if skipped_time_ceiling > 0 {
        stats.note_truncation(format!(
            "enumeration stopped at the {}s time ceiling; {skipped_time_ceiling} bucket(s) \
             not inspected — narrow with --project <root>",
            budget.ceiling_secs()
        ));
    }

    Ok((entries, corrupt_reasons, stats))
}

fn first_root(metadata: &SnapshotMetadata) -> Option<String> {
    metadata
        .roots
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .find(|root| !root.is_empty())
        .map(str::to_string)
}

fn now_iso8601() -> String {
    OffsetDateTime::now_utc()
        .format(&Iso8601::DEFAULT)
        .unwrap_or_else(|_| "unknown".to_string())
}

fn format_system_time(timestamp: SystemTime) -> String {
    OffsetDateTime::from(timestamp)
        .format(&Iso8601::DEFAULT)
        .unwrap_or_else(|_| "unknown".to_string())
}

fn render_human(report: &DoctorReport) {
    let base = cache_base_dir();
    if report.entries.is_empty() {
        println!(
            "No cached projects found at {}",
            base.join("projects").display()
        );
        return;
    }

    let any_scope = report
        .entries
        .iter()
        .any(|entry| entry.scope_state.is_some());

    println!("Cached projects ({} total)", report.entries.len());
    if any_scope {
        println!("project_id | canonical_root | branch@commit | last_scan | scope | fix");
        println!("--- | --- | --- | --- | --- | ---");
    } else {
        println!("project_id | canonical_root | branch@commit | last_scan");
        println!("--- | --- | --- | ---");
    }
    for entry in &report.entries {
        if any_scope {
            println!(
                "{} | {} | {} | {} | {} | {}",
                entry.project_id,
                entry.canonical_root.as_deref().unwrap_or("(unknown root)"),
                format_scan_ref(entry),
                entry.last_scan_mtime.as_deref().unwrap_or("(unknown time)"),
                format_scope_state(entry.scope_state.as_ref()),
                entry.fix_command.as_deref().unwrap_or("-")
            );
            if let Some(hint) = scope_hint(entry.scope_state.as_ref()) {
                println!("    hint:   {hint}");
            }
        } else {
            println!(
                "{} | {} | {} | {}",
                entry.project_id,
                entry.canonical_root.as_deref().unwrap_or("(unknown root)"),
                format_scan_ref(entry),
                entry.last_scan_mtime.as_deref().unwrap_or("(unknown time)")
            );
        }
    }
    if let Some(warning) = cache_size_warning(report) {
        println!();
        println!("{warning}");
        println!(
            "hint:   run `loct cache list --all` or `loct cache clean --max-size 5GB --force`"
        );
    }
    if let Some(info) = &report.enumeration {
        println!();
        println!(
            "enumeration: {} ({})",
            info.scope,
            if info.complete {
                "complete"
            } else {
                "truncated — partial inventory"
            }
        );
        for note in &info.notes {
            println!("  note: {note}");
        }
    }
}

fn cache_size_warning(report: &DoctorReport) -> Option<String> {
    let total: u64 = report
        .entries
        .iter()
        .filter_map(|entry| entry.cache_size_bytes)
        .sum();
    (total > CACHE_WARNING_THRESHOLD_BYTES).then(|| {
        format!(
            "warning: loctree cache is {} total, above the 5GB warning threshold",
            format_bytes(total)
        )
    })
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1_000 {
        format!("{bytes}B")
    } else if bytes < 1_000_000 {
        format!("{:.1}KB", bytes as f64 / 1_000.0)
    } else if bytes < 1_000_000_000 {
        format!("{:.1}MB", bytes as f64 / 1_000_000.0)
    } else {
        format!("{:.1}GB", bytes as f64 / 1_000_000_000.0)
    }
}

/// Operator-facing remediation hint for a non-Fresh scope state. Keep in
/// sync with `fix_command_for`: `fix_command` is machine-discoverable, the
/// hint here is the human-readable explanation of *why* and *how*.
fn scope_hint(state: Option<&ScopeState>) -> Option<String> {
    match state? {
        ScopeState::StaleCommit => {
            Some("stale-commit — rerun `loct scan --fresh` to refresh".to_string())
        }
        ScopeState::DirtyWorktree => {
            Some("dirty-worktree — rerun `loct scan --fresh` to refresh".to_string())
        }
        ScopeState::ScopeMismatch { .. } => {
            Some("scope mismatch — fix with `loct doctor --fix --project <root>`".to_string())
        }
        ScopeState::OtherVersion => Some(
            "The cached index was made by another version of Loctree. Run `loct scan`.".to_string(),
        ),
        ScopeState::Corrupt(reason) => Some(format!(
            "corrupt cache — manual investigation needed ({reason})"
        )),
        ScopeState::NotFound => Some("not-found — run `loct scan <root>` to populate".to_string()),
        ScopeState::Fresh => None,
    }
}

fn format_scope_state(state: Option<&ScopeState>) -> String {
    match state {
        None => "-".to_string(),
        Some(ScopeState::Fresh) => "fresh".to_string(),
        Some(ScopeState::StaleCommit) => "stale-commit".to_string(),
        Some(ScopeState::DirtyWorktree) => "dirty-worktree".to_string(),
        Some(ScopeState::ScopeMismatch { expected, actual }) => format!(
            "scope-mismatch (expected=[{}] actual=[{}])",
            expected.join(","),
            actual.join(",")
        ),
        Some(ScopeState::OtherVersion) => "other-version".to_string(),
        Some(ScopeState::Corrupt(reason)) => format!("corrupt ({reason})"),
        Some(ScopeState::NotFound) => "not-found".to_string(),
    }
}

fn format_scan_ref(entry: &CacheEntry) -> String {
    match (&entry.last_scan_branch, &entry.last_scan_commit) {
        (Some(branch), Some(commit)) => format!("{branch}@{commit}"),
        (Some(branch), None) => branch.clone(),
        (None, Some(commit)) => commit.clone(),
        (None, None) => "(unknown ref)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::ffi::OsString;
    use tempfile::TempDir;

    const CACHE_ENV: &str = "LOCT_CACHE_DIR";

    #[derive(Debug)]
    struct EnvVarGuard {
        key: &'static str,
        original: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set_path(key: &'static str, value: &Path) -> Self {
            let guard = Self {
                key,
                original: env::var_os(key),
            };
            set_env_var(key, value.as_os_str());
            guard
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => set_env_var(self.key, value),
                None => remove_env_var(self.key),
            }
        }
    }

    fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
        {
            crate::test_env::set_var(key, value);
        }
    }

    fn remove_env_var<K: AsRef<std::ffi::OsStr>>(key: K) {
        {
            crate::test_env::remove_var(key);
        }
    }

    #[test]
    #[serial]
    fn empty_cache_returns_empty_entries() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());
        let (entries, stats) = enumerate_cache_entries(None).expect("enumerate cache");

        assert!(entries.is_empty());
        assert!(stats.complete(), "empty cache is a complete enumeration");
        assert!(stats.notes.is_empty());
    }

    #[test]
    #[serial]
    fn loct_cache_dir_override_respected() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        assert_eq!(cache_base_dir(), cache.path());
    }

    // ------------------------------------------------------------------
    // Scope validation tests
    // ------------------------------------------------------------------

    /// Write a minimal cached JSON snapshot.
    ///
    /// `roots` populates `metadata.roots`; `git_commit` populates
    /// `metadata.git_commit`. Both control which `ScopeState` the validator
    /// will produce.
    fn write_snapshot_at(
        root: &Path,
        roots: Vec<String>,
        git_commit: Option<&str>,
    ) -> std::path::PathBuf {
        let snapshot_path = crate::snapshot::Snapshot::snapshot_path(root);
        std::fs::create_dir_all(snapshot_path.parent().unwrap()).expect("create snapshot dir");
        let body = serde_json::json!({
            "metadata": {
                "schema_version": crate::snapshot::SNAPSHOT_SCHEMA_VERSION,
                "analysis_generation": crate::snapshot::ANALYSIS_GENERATION,
                "generated_at": "2026-04-25T18:00:00.000000000Z",
                "roots": roots,
                "languages": [],
                "file_count": 0,
                "total_loc": 0,
                "scan_duration_ms": 0,
                "manifest_summary": [],
                "entrypoints": [],
                "entrypoint_drift": {
                    "declared_missing": [],
                    "declared_without_marker": [],
                    "code_only_entrypoints": [],
                    "declared_unresolved": []
                },
                "git_commit": git_commit,
            },
            "files": [],
            "edges": [],
            "export_index": {},
            "command_bridges": [],
            "event_bridges": [],
            "barrels": [],
        });
        std::fs::write(&snapshot_path, serde_json::to_string_pretty(&body).unwrap())
            .expect("write snapshot.json");
        snapshot_path
    }

    /// Build a `CacheEntry` whose `canonical_root` points at the temp
    /// project. The other fields don't matter for scope validation.
    fn entry_for(root: &Path) -> CacheEntry {
        CacheEntry {
            project_id: project_id_for(root),
            canonical_root: Some(root.display().to_string()),
            last_scan_branch: None,
            last_scan_commit: None,
            last_scan_mtime: None,
            cache_size_bytes: None,
            scope_state: None,
            fix_command: None,
            checkout_store: None,
        }
    }

    #[test]
    #[serial]
    fn scope_validation_fresh_state() {
        // Cache override isolates the migration target so the test never
        // touches the real user cache.
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        write_snapshot_at(
            &canonical_root,
            vec![canonical_root.display().to_string()],
            None,
        );

        let entry = entry_for(&canonical_root);
        let state = validate_scope(&entry, None);

        assert_eq!(state, ScopeState::Fresh);
    }

    #[test]
    #[serial]
    fn scope_validation_scope_mismatch() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        // Snapshot was written from a *sub-tree*, but the operator queries
        // the parent. This is the bug the MCP guard caught — surface it as
        // ScopeMismatch.
        let subtree = canonical_root.join("sub");
        std::fs::create_dir_all(&subtree).expect("create subtree dir");
        write_snapshot_at(&canonical_root, vec![subtree.display().to_string()], None);

        let entry = entry_for(&canonical_root);
        let state = validate_scope(&entry, None);

        match state {
            ScopeState::ScopeMismatch { expected, actual } => {
                assert!(
                    !expected.is_empty(),
                    "expected roots should not be empty: {expected:?}"
                );
                assert!(
                    !actual.is_empty(),
                    "actual roots should not be empty: {actual:?}"
                );
                assert_ne!(expected, actual, "expected and actual must differ");
            }
            other => panic!("expected ScopeMismatch, got {other:?}"),
        }
    }

    #[test]
    #[serial]
    fn scope_validation_not_found_state() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        // No snapshot.json written anywhere — Snapshot::load returns NotFound.

        let entry = entry_for(&canonical_root);
        let state = validate_scope(&entry, None);

        assert_eq!(state, ScopeState::NotFound);
    }

    #[test]
    #[serial]
    fn scope_validation_corrupt_state() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        let snapshot_path = crate::snapshot::Snapshot::snapshot_path(&canonical_root);
        std::fs::create_dir_all(snapshot_path.parent().unwrap()).expect("create snapshot dir");
        std::fs::write(snapshot_path, "{ this is not json").expect("write malformed snapshot");

        let entry = entry_for(&canonical_root);
        let state = validate_scope(&entry, None);

        match state {
            ScopeState::Corrupt(reason) => {
                assert!(
                    reason.contains("load failed"),
                    "expected corrupt reason to mention load failure, got: {reason}"
                );
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }
    }

    #[test]
    fn scope_validation_corrupt_when_canonical_root_missing() {
        let entry = CacheEntry {
            project_id: "abc".to_string(),
            canonical_root: None,
            last_scan_branch: None,
            last_scan_commit: None,
            last_scan_mtime: None,
            cache_size_bytes: None,
            scope_state: None,
            fix_command: None,
            checkout_store: None,
        };

        let state = validate_scope(&entry, None);

        match state {
            ScopeState::Corrupt(reason) => assert!(reason.contains("no canonical_root")),
            other => panic!("expected Corrupt, got {other:?}"),
        }
    }

    #[test]
    fn fix_command_suggestions_match_state() {
        let root = std::path::Path::new("/tmp/foo");

        assert!(fix_command_for(&ScopeState::Fresh, root).is_none());

        let stale = fix_command_for(&ScopeState::StaleCommit, root).expect("stale fix");
        assert!(stale.contains("--fresh"));
        assert!(stale.contains("/tmp/foo"));

        let dirty = fix_command_for(&ScopeState::DirtyWorktree, root).expect("dirty fix");
        assert!(dirty.contains("--fresh"));

        let mismatch = fix_command_for(
            &ScopeState::ScopeMismatch {
                expected: vec!["/tmp/foo".to_string()],
                actual: vec!["/tmp/bar".to_string()],
            },
            root,
        )
        .expect("mismatch fix");
        assert!(mismatch.contains("--fix"));

        let corrupt =
            fix_command_for(&ScopeState::Corrupt("oops".into()), root).expect("corrupt fix");
        assert!(corrupt.contains("manual"));

        let not_found = fix_command_for(&ScopeState::NotFound, root).expect("not-found fix");
        assert!(not_found.contains("loct scan"));
    }

    #[test]
    fn size_walk_incomplete_note_names_ceiling_and_filesystem_causes() {
        let note = size_walk_incomplete_note("project-id");

        assert!(note.contains("entry/time ceiling"));
        assert!(note.contains("filesystem/traversal/metadata error"));
        assert!(note.contains("cache_size_bytes is a lower bound"));
    }

    #[test]
    #[serial]
    fn annotate_scope_synthesizes_not_found_when_filter_misses() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        // The cache is empty for the requested project. We
        // should synthesize a NotFound entry rather than swallow the gap.
        let mut entries: Vec<CacheEntry> = Vec::new();
        annotate_scope(&mut entries, Some(&canonical_root));

        assert_eq!(entries.len(), 1, "expected synthesized NotFound entry");
        let synthesized = &entries[0];
        assert_eq!(synthesized.scope_state, Some(ScopeState::NotFound));
        assert_eq!(synthesized.project_id, project_id_for(&canonical_root));
        let fix = synthesized.fix_command.as_deref().expect("fix command");
        assert!(fix.contains("loct scan"));
        assert!(fix.contains(&*canonical_root.display().to_string()));
    }

    /// Fail closed outside a project when no explicit target was supplied.
    #[test]
    #[serial]
    fn build_report_scope_without_project_fails_closed_outside_repo() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let scratch = TempDir::new().expect("create scratch dir");
        let scratch_root = scratch
            .path()
            .canonicalize()
            .expect("canonicalize scratch dir");

        let original_cwd = std::env::current_dir().expect("current dir");
        std::env::set_current_dir(&scratch_root).expect("cd into scratch dir");
        let opts = DoctorOptions {
            scope: true,
            ..DoctorOptions::default()
        };
        let result = build_report(&opts);
        std::env::set_current_dir(original_cwd).expect("restore cwd");

        let err = result.expect_err("scope without a resolvable project must fail closed");
        let message = format!("{err:#}");
        assert!(
            message.contains("project-local") && message.contains("--list"),
            "error must explain the project-local default and the --list opt-in; got: {message}"
        );
    }

    #[test]
    fn format_scope_state_includes_diff_payload() {
        let rendered = format_scope_state(Some(&ScopeState::ScopeMismatch {
            expected: vec!["/a".to_string(), "/b".to_string()],
            actual: vec!["/c".to_string()],
        }));
        assert!(rendered.contains("scope-mismatch"));
        assert!(rendered.contains("/a"));
        assert!(rendered.contains("/c"));

        assert_eq!(format_scope_state(Some(&ScopeState::Fresh)), "fresh");
        assert_eq!(format_scope_state(None), "-");
    }

    // ------------------------------------------------------------------
    // JSON schema + --fix tests
    // ------------------------------------------------------------------

    /// Build a `CacheEntry` with a fixed scope state for purge-mode tests.
    /// `project_id` matches the on-disk cache layout so `purge_flat_fallback`
    /// can resolve the path.
    fn entry_with_state(project_id: &str, root: &Path, state: ScopeState) -> CacheEntry {
        CacheEntry {
            project_id: project_id.to_string(),
            canonical_root: Some(root.display().to_string()),
            last_scan_branch: Some("develop".to_string()),
            last_scan_commit: Some("abc1234".to_string()),
            last_scan_mtime: Some("2026-04-25T11:00:00Z".to_string()),
            cache_size_bytes: Some(1024),
            scope_state: Some(state),
            fix_command: None,
            checkout_store: None,
        }
    }

    #[test]
    fn json_schema_roundtrip_preserves_all_fields() {
        let report = DoctorReport {
            schema_version: "1.2".to_string(),
            generated_at: "2026-04-25T12:00:00Z".to_string(),
            enumeration: Some(EnumerationInfo {
                scope: "project-local".to_string(),
                complete: false,
                notes: vec!["size walk truncated".to_string()],
            }),
            warnings: Vec::new(),
            entries: vec![
                CacheEntry {
                    project_id: "abc123def4567890".to_string(),
                    canonical_root: Some("/Users/foo/bar".to_string()),
                    last_scan_branch: Some("develop".to_string()),
                    last_scan_commit: Some("abc1234".to_string()),
                    last_scan_mtime: Some("2026-04-25T11:00:00Z".to_string()),
                    cache_size_bytes: Some(1_024),
                    scope_state: Some(ScopeState::Fresh),
                    fix_command: None,
                    checkout_store: None,
                },
                CacheEntry {
                    project_id: "ffff111122223333".to_string(),
                    canonical_root: Some("/Users/foo/baz".to_string()),
                    last_scan_branch: None,
                    last_scan_commit: None,
                    last_scan_mtime: None,
                    cache_size_bytes: Some(5_000_000_001),
                    scope_state: Some(ScopeState::ScopeMismatch {
                        expected: vec!["/Users/foo/baz".to_string()],
                        actual: vec!["/Users/foo/baz/sub".to_string()],
                    }),
                    fix_command: Some("loct doctor --fix --project /Users/foo/baz".to_string()),
                    checkout_store: None,
                },
            ],
        };

        let json = serde_json::to_string_pretty(&report).expect("serialize");
        let back: DoctorReport = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(back.schema_version, "1.2");
        let enumeration = back.enumeration.as_ref().expect("enumeration roundtrips");
        assert_eq!(enumeration.scope, "project-local");
        assert!(!enumeration.complete);
        assert_eq!(enumeration.notes, vec!["size walk truncated".to_string()]);
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.entries[0].cache_size_bytes, Some(1_024));
        assert_eq!(back.entries[0].scope_state, Some(ScopeState::Fresh));
        match &back.entries[1].scope_state {
            Some(ScopeState::ScopeMismatch { expected, actual }) => {
                assert_eq!(expected, &vec!["/Users/foo/baz".to_string()]);
                assert_eq!(actual, &vec!["/Users/foo/baz/sub".to_string()]);
            }
            other => panic!("expected ScopeMismatch, got {other:?}"),
        }
        assert_eq!(
            back.entries[1].fix_command.as_deref(),
            Some("loct doctor --fix --project /Users/foo/baz")
        );
    }

    #[test]
    fn cache_size_warning_triggers_above_threshold_only() {
        let mut report = DoctorReport {
            schema_version: "1.2".to_string(),
            generated_at: "2026-04-25T12:00:00Z".to_string(),
            enumeration: None,
            warnings: Vec::new(),
            entries: vec![CacheEntry {
                project_id: "abc123def4567890".to_string(),
                canonical_root: Some("/Users/foo/bar".to_string()),
                last_scan_branch: None,
                last_scan_commit: None,
                last_scan_mtime: None,
                cache_size_bytes: Some(CACHE_WARNING_THRESHOLD_BYTES),
                scope_state: None,
                fix_command: None,
                checkout_store: None,
            }],
        };

        assert!(cache_size_warning(&report).is_none());

        report.entries[0].cache_size_bytes = Some(CACHE_WARNING_THRESHOLD_BYTES + 1);
        let warning = cache_size_warning(&report).expect("warning above threshold");
        assert!(warning.contains("above the 5GB warning threshold"));
    }

    #[test]
    #[serial]
    fn run_fix_on_fresh_entry_is_noop() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project.path().canonicalize().expect("canonicalize");
        let project_id = project_id_for(&canonical_root);

        // Drop a flat-fallback snapshot in the cache. If --fix wrongly purged
        // it, the file would disappear; we assert it survives.
        let flat_dir = cache.path().join("projects").join(&project_id);
        std::fs::create_dir_all(&flat_dir).expect("create flat fallback dir");
        let flat_snapshot = flat_dir.join("snapshot.json");
        std::fs::write(&flat_snapshot, "{}").expect("write flat snapshot");

        let report = DoctorReport {
            schema_version: "1.0".to_string(),
            generated_at: "now".to_string(),
            enumeration: None,
            warnings: Vec::new(),
            entries: vec![entry_with_state(
                &project_id,
                &canonical_root,
                ScopeState::Fresh,
            )],
        };
        let opts = DoctorOptions {
            yes: true,
            ..DoctorOptions::default()
        };

        run_fix(&report, &opts).expect("run_fix Fresh should be a no-op");
        assert!(
            flat_snapshot.exists(),
            "Fresh entry must NOT delete the flat fallback"
        );
    }

    #[test]
    #[serial]
    fn run_fix_on_scope_mismatch_purges_only_flat_fallback() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project.path().canonicalize().expect("canonicalize");
        let project_id = project_id_for(&canonical_root);

        let cache_dir = cache.path().join("projects").join(&project_id);
        std::fs::create_dir_all(&cache_dir).expect("create cache dir");
        // Flat fallback (the contamination we purge).
        let flat_snapshot = cache_dir.join("snapshot.json");
        std::fs::write(&flat_snapshot, "{}").expect("write flat snapshot");
        // Per-scan history (must remain after --fix).
        let scan_dir = cache_dir.join("develop@abc1234");
        std::fs::create_dir_all(&scan_dir).expect("create scan dir");
        let scan_snapshot = scan_dir.join("snapshot.json");
        std::fs::write(&scan_snapshot, "{}").expect("write scan snapshot");

        let report = DoctorReport {
            schema_version: "1.0".to_string(),
            generated_at: "now".to_string(),
            enumeration: None,
            warnings: Vec::new(),
            entries: vec![entry_with_state(
                &project_id,
                &canonical_root,
                ScopeState::ScopeMismatch {
                    expected: vec![canonical_root.display().to_string()],
                    actual: vec![canonical_root.join("sub").display().to_string()],
                },
            )],
        };
        let opts = DoctorOptions {
            yes: true,
            ..DoctorOptions::default()
        };

        run_fix(&report, &opts).expect("run_fix ScopeMismatch should purge flat fallback");

        assert!(
            !flat_snapshot.exists(),
            "ScopeMismatch entry must purge the flat fallback"
        );
        assert!(
            scan_snapshot.exists(),
            "per-scan history must NOT be touched by --fix"
        );
    }

    #[test]
    #[serial]
    fn run_fix_non_interactive_without_yes_returns_needs_tty() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project.path().canonicalize().expect("canonicalize");
        let project_id = project_id_for(&canonical_root);
        let subtree = canonical_root.join("sub");
        std::fs::create_dir_all(&subtree).expect("create subtree dir");
        let flat_dir = cache.path().join("projects").join(&project_id);
        std::fs::create_dir_all(&flat_dir).expect("create cache bucket");
        let snapshot_path =
            write_snapshot_at(&canonical_root, vec![subtree.display().to_string()], None);
        assert_eq!(snapshot_path, flat_dir.join("snapshot.json"));

        let report = DoctorReport {
            schema_version: "1.0".to_string(),
            generated_at: "now".to_string(),
            enumeration: None,
            warnings: Vec::new(),
            entries: vec![entry_with_state(
                &project_id,
                &canonical_root,
                ScopeState::ScopeMismatch {
                    expected: vec![canonical_root.display().to_string()],
                    actual: vec![subtree.display().to_string()],
                },
            )],
        };
        // Test runners run with stdin not attached to a TTY. With
        // `yes: false`, `run_fix` must refuse rather than silently purge.
        let opts = DoctorOptions {
            yes: false,
            ..DoctorOptions::default()
        };

        let outcome = run_fix(&report, &opts);
        assert!(
            matches!(outcome, Err(FixError::NeedsTty)),
            "non-interactive --fix without --yes must return NeedsTty, got: {outcome:?}"
        );
        assert!(FIX_NEEDS_TTY_MESSAGE.contains("--yes"));

        let command_opts = DoctorOptions {
            fix: true,
            yes: false,
            scope: true,
            project: Some(canonical_root),
            ..DoctorOptions::default()
        };
        assert!(
            matches!(
                run(&command_opts, &GlobalOptions::default()),
                DispatchResult::Exit(2)
            ),
            "doctor --fix without TTY or --yes must exit with code 2 and instruct caller to pass --yes"
        );
    }

    #[test]
    #[serial]
    fn run_fix_no_mismatches_is_noop_even_with_yes() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let report = DoctorReport {
            schema_version: "1.0".to_string(),
            generated_at: "now".to_string(),
            enumeration: None,
            warnings: Vec::new(),
            entries: Vec::new(),
        };
        let opts = DoctorOptions {
            yes: true,
            ..DoctorOptions::default()
        };

        run_fix(&report, &opts).expect("empty report --fix is a no-op");
    }

    #[test]
    fn scope_hint_covers_non_fresh_states() {
        assert!(scope_hint(None).is_none());
        assert!(scope_hint(Some(&ScopeState::Fresh)).is_none());

        let stale = scope_hint(Some(&ScopeState::StaleCommit)).expect("stale hint");
        assert!(stale.contains("loct scan --fresh"));

        let dirty = scope_hint(Some(&ScopeState::DirtyWorktree)).expect("dirty hint");
        assert!(dirty.contains("loct scan --fresh"));

        let mismatch = scope_hint(Some(&ScopeState::ScopeMismatch {
            expected: vec![],
            actual: vec![],
        }))
        .expect("mismatch hint");
        assert!(mismatch.contains("loct doctor --fix"));

        let corrupt =
            scope_hint(Some(&ScopeState::Corrupt("bad json".into()))).expect("corrupt hint");
        assert!(corrupt.contains("bad json"));

        let not_found = scope_hint(Some(&ScopeState::NotFound)).expect("not-found hint");
        assert!(not_found.contains("loct scan"));
    }

    // ------------------------------------------------------------------
    // per-project default mode
    // ------------------------------------------------------------------

    #[test]
    fn needs_default_mode_detects_no_flag_invocation() {
        let opts = DoctorOptions::default();
        let global = GlobalOptions::default();
        assert!(needs_default_mode(&opts, &global));
    }

    #[test]
    fn needs_default_mode_respects_explicit_list() {
        let opts = DoctorOptions {
            list: true,
            ..DoctorOptions::default()
        };
        let global = GlobalOptions::default();
        assert!(
            !needs_default_mode(&opts, &global),
            "--list must skip default-mode injection so behavior stays the historical global list"
        );
    }

    #[test]
    fn needs_default_mode_respects_explicit_scope() {
        let opts = DoctorOptions {
            scope: true,
            ..DoctorOptions::default()
        };
        let global = GlobalOptions::default();
        assert!(!needs_default_mode(&opts, &global));
    }

    #[test]
    fn needs_default_mode_respects_project_argument() {
        let opts = DoctorOptions {
            project: Some(PathBuf::from("/tmp/foo")),
            ..DoctorOptions::default()
        };
        let global = GlobalOptions::default();
        assert!(
            !needs_default_mode(&opts, &global),
            "--project alone is an explicit intent; do not override it"
        );
    }

    #[test]
    fn needs_default_mode_ignores_json_output_format() {
        let global_json = GlobalOptions {
            json: true,
            ..GlobalOptions::default()
        };
        assert!(
            needs_default_mode(&DoctorOptions::default(), &global_json),
            "global --json picks the output format, not a scope: bare `doctor --json` must run \
             the same default checks as bare `doctor`"
        );
        let local_json = DoctorOptions {
            json: true,
            ..DoctorOptions::default()
        };
        assert!(needs_default_mode(&local_json, &GlobalOptions::default()));
    }

    #[test]
    #[serial]
    fn infer_default_mode_per_project_when_snapshot_present() {
        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        std::fs::create_dir_all(canonical_root.join(".loctree"))
            .expect("create .loctree dir for find_loctree_root marker");

        // Run from inside the project so std::env::current_dir() points there.
        let original_cwd = std::env::current_dir().expect("current dir");
        std::env::set_current_dir(&canonical_root).expect("cd into temp project");
        let result = infer_default_mode(&DoctorOptions::default());
        std::env::set_current_dir(original_cwd).expect("restore cwd");

        match result {
            DefaultMode::PerProject(root) => {
                let canon = root.canonicalize().unwrap_or(root);
                assert_eq!(
                    canon, canonical_root,
                    "PerProject root must point at the snapshot-owning directory"
                );
            }
            DefaultMode::NoProject { hint } => panic!(
                "expected PerProject for a directory with .loctree; got NoProject(hint={hint:?})"
            ),
        }
    }

    /// Audit class H: bare `loct doctor` outside a project must NOT fall
    /// back to a global cache walk — it hints and walks nothing.
    #[test]
    #[serial]
    fn infer_default_mode_hints_without_walking_when_no_snapshot_nearby() {
        let scratch = TempDir::new().expect("create scratch dir");
        let scratch_root = scratch
            .path()
            .canonicalize()
            .expect("canonicalize scratch dir");

        let original_cwd = std::env::current_dir().expect("current dir");
        std::env::set_current_dir(&scratch_root).expect("cd into scratch dir");
        let result = infer_default_mode(&DoctorOptions::default());
        std::env::set_current_dir(original_cwd).expect("restore cwd");

        match result {
            DefaultMode::NoProject { hint } => {
                assert!(
                    hint.contains("loct scan") && hint.contains("--list"),
                    "hint should mention both remediations; got: {hint}"
                );
            }
            DefaultMode::PerProject(root) => panic!(
                "expected NoProject in a directory without .loctree; got PerProject({})",
                root.display()
            ),
        }
    }

    // ------------------------------------------------------------------
    // DB-first snapshot.db diagnostics regression tests
    // ------------------------------------------------------------------

    #[test]
    #[serial]
    fn db_first_healthy_snapshot_with_projects_reuse_fence_passes_doctor() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        let mut snapshot = Snapshot::new(vec![canonical_root.display().to_string()]);
        snapshot.metadata.git_branch = Some("main".to_string());
        snapshot.metadata.git_commit = Some("abc1234".to_string());
        crate::snapshot_db::write_snapshot(&canonical_root, &snapshot, None, None, None)
            .expect("write snapshot.db");

        // Reproduce the live failure trigger: projects/<id>/<scan>/snapshot.reuse-fence
        // exists without snapshot.json alongside checkouts/<id>/snapshot.db.
        let project_id = project_id_for(&canonical_root);
        let fence_dir = cache
            .path()
            .join("projects")
            .join(&project_id)
            .join("main@abc1234");
        fs::create_dir_all(&fence_dir).expect("create projects scan dir");
        fs::write(fence_dir.join("snapshot.reuse-fence"), b"fence").expect("write reuse fence");

        let report = build_report(&DoctorOptions {
            cache: true,
            scope: true,
            project: Some(canonical_root.clone()),
            ..DoctorOptions::default()
        })
        .expect("build doctor report");

        assert_eq!(report.entries.len(), 1);
        let entry = &report.entries[0];
        assert_eq!(
            entry.canonical_root.as_deref(),
            Some(canonical_root.to_string_lossy().as_ref())
        );
        assert_eq!(entry.last_scan_branch.as_deref(), Some("main"));
        assert_eq!(entry.last_scan_commit.as_deref(), Some("abc1234"));
        assert!(entry.last_scan_mtime.is_some());
        assert!(entry.cache_size_bytes.unwrap_or(0) > 0);
        assert_eq!(entry.scope_state, Some(ScopeState::Fresh));
        assert!(entry.fix_command.is_none());
        assert!(
            entry
                .checkout_store
                .as_ref()
                .is_some_and(|status| status.exists && !status.stale),
            "expected healthy checkout_store status, got {:?}",
            entry.checkout_store
        );
    }

    #[test]
    #[serial]
    fn db_first_only_snapshot_without_projects_dir_passes_doctor() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        let snapshot = Snapshot::new(vec![canonical_root.display().to_string()]);
        crate::snapshot_db::write_snapshot(&canonical_root, &snapshot, None, None, None)
            .expect("write snapshot.db");

        assert!(
            !cache.path().join("projects").exists(),
            "test precondition: no projects/ dir"
        );

        let report = build_report(&DoctorOptions {
            cache: true,
            scope: true,
            project: Some(canonical_root.clone()),
            ..DoctorOptions::default()
        })
        .expect("build doctor report");

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].scope_state, Some(ScopeState::Fresh));
        assert_eq!(
            report.entries[0].canonical_root.as_deref(),
            Some(canonical_root.to_string_lossy().as_ref())
        );
    }

    #[test]
    #[serial]
    fn db_first_corrupt_and_missing_metadata_caught_honestly() {
        // Case 1: garbage bytes in snapshot.db
        {
            let cache = TempDir::new().expect("create temp cache");
            let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());
            let project = TempDir::new().expect("create temp project");
            let canonical_root = project.path().canonicalize().expect("canonicalize");
            let db_dir = crate::snapshot_db::checkout_dir(&canonical_root);
            fs::create_dir_all(&db_dir).expect("create checkout dir");
            fs::write(db_dir.join(SNAPSHOT_DB_FILE), b"not a sqlite db")
                .expect("write corrupt snapshot.db");

            let report = build_report(&DoctorOptions {
                cache: true,
                scope: true,
                project: Some(canonical_root),
                ..DoctorOptions::default()
            })
            .expect("build report");
            assert_eq!(report.entries.len(), 1);
            assert!(
                matches!(report.entries[0].scope_state, Some(ScopeState::Corrupt(_))),
                "garbage snapshot.db must report Corrupt, got {:?}",
                report.entries[0].scope_state
            );
        }

        // Case 2: 0-byte uninitialized snapshot.db (user_version == 0)
        {
            let cache = TempDir::new().expect("create temp cache");
            let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());
            let project = TempDir::new().expect("create temp project");
            let canonical_root = project.path().canonicalize().expect("canonicalize");
            let db_dir = crate::snapshot_db::checkout_dir(&canonical_root);
            fs::create_dir_all(&db_dir).expect("create checkout dir");
            fs::write(db_dir.join(SNAPSHOT_DB_FILE), b"").expect("write empty snapshot.db");

            let report = build_report(&DoctorOptions {
                cache: true,
                scope: true,
                project: Some(canonical_root),
                ..DoctorOptions::default()
            })
            .expect("build report");
            assert_eq!(report.entries.len(), 1);
            assert!(
                matches!(report.entries[0].scope_state, Some(ScopeState::Corrupt(_))),
                "empty snapshot.db must report Corrupt, got {:?}",
                report.entries[0].scope_state
            );
        }

        // Case 3: committed DB missing metadata section
        {
            let cache = TempDir::new().expect("create temp cache");
            let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());
            let project = TempDir::new().expect("create temp project");
            let canonical_root = project.path().canonicalize().expect("canonicalize");
            let snapshot = Snapshot::new(vec![canonical_root.display().to_string()]);
            crate::snapshot_db::write_snapshot(&canonical_root, &snapshot, None, None, None)
                .expect("write snapshot.db");
            let db_path = crate::snapshot_db::checkout_dir(&canonical_root).join(SNAPSHOT_DB_FILE);
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            conn.execute("DELETE FROM sections WHERE name = 'metadata'", [])
                .expect("delete metadata row");
            drop(conn);

            let report = build_report(&DoctorOptions {
                cache: true,
                scope: true,
                project: Some(canonical_root),
                ..DoctorOptions::default()
            })
            .expect("build report");
            assert_eq!(report.entries.len(), 1);
            assert!(
                matches!(report.entries[0].scope_state, Some(ScopeState::Corrupt(_))),
                "missing metadata section must report Corrupt, got {:?}",
                report.entries[0].scope_state
            );
        }

        // Case 4: valid DB metadata with empty roots (no canonical_root)
        {
            let cache = TempDir::new().expect("create temp cache");
            let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());
            let project = TempDir::new().expect("create temp project");
            let canonical_root = project.path().canonicalize().expect("canonicalize");
            let snapshot = Snapshot::new(Vec::new());
            crate::snapshot_db::write_snapshot(&canonical_root, &snapshot, None, None, None)
                .expect("write snapshot.db with empty roots");

            let report = build_report(&DoctorOptions {
                cache: true,
                scope: true,
                project: Some(canonical_root),
                ..DoctorOptions::default()
            })
            .expect("build report");
            assert_eq!(report.entries.len(), 1);
            match &report.entries[0].scope_state {
                Some(ScopeState::Corrupt(reason)) => {
                    assert!(
                        reason.contains("no canonical_root"),
                        "expected missing canonical_root reason, got: {reason}"
                    );
                }
                other => panic!("expected Corrupt for empty roots, got {other:?}"),
            }
        }
    }

    #[test]
    #[serial]
    fn legacy_json_fallback_works_when_db_store_absent() {
        let cache = TempDir::new().expect("create temp cache");
        let _guard = EnvVarGuard::set_path(CACHE_ENV, cache.path());

        let project = TempDir::new().expect("create temp project");
        let canonical_root = project
            .path()
            .canonicalize()
            .expect("canonicalize project root");
        let project_id = project_id_for(&canonical_root);
        let legacy_path = cache
            .path()
            .join("projects")
            .join(&project_id)
            .join("snapshot.json");
        fs::create_dir_all(legacy_path.parent().expect("legacy snapshot parent"))
            .expect("create legacy dir");
        let written = write_snapshot_at(
            &canonical_root,
            vec![canonical_root.display().to_string()],
            None,
        );
        assert_eq!(written, legacy_path);

        let report = build_report(&DoctorOptions {
            cache: true,
            scope: true,
            project: Some(canonical_root.clone()),
            ..DoctorOptions::default()
        })
        .expect("build report");

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].scope_state, Some(ScopeState::Fresh));
        assert_eq!(
            report.entries[0].canonical_root.as_deref(),
            Some(canonical_root.to_string_lossy().as_ref())
        );
    }
}
